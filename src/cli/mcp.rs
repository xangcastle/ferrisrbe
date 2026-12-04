//! `ferris-cli mcp`: a stdio MCP server that relays to FerrisRBE's public MCP.
//!
//! MCP clients spawn it as a local server and speak newline-delimited
//! JSON-RPC on its stdin and stdout. Each message is POSTed to the
//! streamable-HTTP endpoint in `FERRIS_MCP_URL`, or the one `install` kept in
//! `~/.ferris/config.json` for clients that start it without that variable,
//! with the user's OIDC token, refreshed as needed, so a laptop needs neither cluster credentials nor a static
//! token in the client's config. Replies, plain JSON or an SSE stream, are
//! written back one message per line.

use std::sync::Arc;

use anyhow::Context as _;
use futures::StreamExt as _;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::StatusCode;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, Mutex, RwLock};

const SESSION_HEADER: &str = "mcp-session-id";

struct Bridge {
    client: reqwest::Client,
    url: String,
    session: RwLock<Option<String>>,
    /// Serializes refreshes: Keycloak may rotate the refresh token, and two
    /// concurrent refreshes with the old one would invalidate the session.
    token_lock: Mutex<()>,
    out: mpsc::UnboundedSender<String>,
}

/// The MCP endpoint: `FERRIS_MCP_URL`, else the one `install` kept.
fn url(configured: Option<String>, kept: Option<String>) -> anyhow::Result<String> {
    configured.or(kept).ok_or_else(|| {
        anyhow::anyhow!(
            "no MCP endpoint: set FERRIS_MCP_URL (e.g. https://ferris.example.com/mcp), or install ferris-cli with it set so that it is saved"
        )
    })
}

pub async fn run() -> anyhow::Result<()> {
    let url = url(
        crate::env::var("FERRIS_MCP_URL"),
        crate::store::load_settings()?.mcp_url,
    )?;
    crate::valid_access_token(false).await?;

    let (out, mut lines) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = lines.recv().await {
            if stdout
                .write_all(format!("{line}\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
            let _ = stdout.flush().await;
        }
    });

    let bridge = Arc::new(Bridge {
        client: rbe_tls_roots::http_client_builder().build()?,
        url,
        session: RwLock::new(None),
        token_lock: Mutex::new(()),
        out,
    });

    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut pending = Vec::new();
    while let Some(line) = stdin.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        match bridge.send(&line).await {
            Ok(response) => {
                let bridge = bridge.clone();
                pending.push(tokio::spawn(async move {
                    if let Err(e) = bridge.relay(response).await {
                        bridge.fail(&line, &e);
                    }
                }));
            }
            Err(e) => bridge.fail(&line, &e),
        }
    }
    for task in pending {
        let _ = task.await;
    }
    drop(bridge);
    let _ = writer.await;
    Ok(())
}

impl Bridge {
    /// POSTs one message, retrying once with a forced refresh on 401. The
    /// caller awaits it before reading the next message, so the server sees
    /// `initialized` before the next request; only the replies stream
    /// concurrently.
    async fn send(&self, message: &str) -> anyhow::Result<reqwest::Response> {
        let mut force_refresh = false;
        loop {
            let token = {
                let _guard = self.token_lock.lock().await;
                crate::valid_access_token(force_refresh).await?
            };
            let mut request = self
                .client
                .post(&self.url)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header(CONTENT_TYPE, "application/json")
                .header(ACCEPT, "application/json, text/event-stream")
                .body(message.to_string());
            if let Some(session) = self.session.read().await.clone() {
                request = request.header(SESSION_HEADER, session);
            }
            let response = request
                .send()
                .await
                .context("connecting to the MCP endpoint")?;
            if response.status() == StatusCode::UNAUTHORIZED && !force_refresh {
                force_refresh = true;
                continue;
            }
            if let Some(session) = response.headers().get(SESSION_HEADER) {
                *self.session.write().await = session.to_str().ok().map(str::to_string);
            }
            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                anyhow::bail!("the MCP endpoint answered {status}: {}", body.trim());
            }
            return Ok(response);
        }
    }

    /// Writes the messages of one reply: a JSON body, or each `data:` event
    /// of an SSE stream. A 202 without a body (notifications) writes nothing.
    async fn relay(&self, response: reqwest::Response) -> anyhow::Result<()> {
        let is_stream = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        if !is_stream {
            let body = response.text().await?;
            if !body.trim().is_empty() {
                self.emit(&body);
            }
            return Ok(());
        }
        let mut events = SseParser::default();
        let mut pending = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            pending.extend_from_slice(&chunk?);
            for data in events.push(&take_utf8(&mut pending)) {
                self.emit(&data);
            }
        }
        Ok(())
    }

    /// Writes `message` as one line, compacting it if it spans several.
    fn emit(&self, message: &str) {
        let line = serde_json::from_str::<Value>(message)
            .map(|value| value.to_string())
            .unwrap_or_else(|_| message.replace('\n', " "));
        let _ = self.out.send(line);
    }

    /// Answers a request that could not be relayed with a JSON-RPC error, so
    /// the client does not wait forever; notifications get only a log line.
    fn fail(&self, message: &str, error: &anyhow::Error) {
        eprintln!("ferris-cli mcp: {error:#}");
        let Ok(request) = serde_json::from_str::<Value>(message) else {
            return;
        };
        if let Some(id) = request
            .get("id")
            .filter(|_| request.get("method").is_some())
        {
            let reply = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32000, "message": format!("{error:#}") },
            });
            let _ = self.out.send(reply.to_string());
        }
    }
}

/// The complete UTF-8 at the front of `bytes`, taken out of it: a character
/// split across two network chunks stays until the rest arrives. Invalid
/// bytes are replaced, as `String::from_utf8_lossy` does.
fn take_utf8(bytes: &mut Vec<u8>) -> String {
    let complete = match std::str::from_utf8(bytes) {
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        _ => bytes.len(),
    };
    let rest = bytes.split_off(complete);
    let text = String::from_utf8_lossy(bytes).into_owned();
    *bytes = rest;
    text
}

/// Incremental parser of `text/event-stream`: yields the joined `data:`
/// lines of every complete event.
#[derive(Default)]
struct SseParser {
    buffer: String,
    data: Vec<String>,
}

impl SseParser {
    fn push(&mut self, chunk: &str) -> Vec<String> {
        self.buffer.push_str(chunk);
        let mut events = Vec::new();
        while let Some(end) = self.buffer.find('\n') {
            let line: String = self.buffer.drain(..=end).collect();
            let line = line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                if !self.data.is_empty() {
                    events.push(self.data.join("\n"));
                    self.data.clear();
                }
            } else if let Some(value) = line.strip_prefix("data:") {
                self.data
                    .push(value.strip_prefix(' ').unwrap_or(value).to_string());
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_variable_wins_over_the_kept_url_and_neither_means_an_error() {
        let kept = || Some("https://kept.example.com/mcp".to_string());
        assert_eq!(
            url(Some("https://env.example.com/mcp".into()), kept()).unwrap(),
            "https://env.example.com/mcp"
        );
        assert_eq!(url(None, kept()).unwrap(), "https://kept.example.com/mcp");
        let error = url(None, None).unwrap_err().to_string();
        assert!(error.contains("FERRIS_MCP_URL"), "{error}");
    }

    #[test]
    fn sse_events_split_across_chunks_are_joined() {
        let mut parser = SseParser::default();
        assert!(parser.push("event: message\ndata: {\"a\":").is_empty());
        assert_eq!(
            parser.push("1}\n\ndata: {\"b\":2}\r\n\r\n"),
            vec!["{\"a\":1}".to_string(), "{\"b\":2}".to_string()]
        );
    }

    #[test]
    fn a_character_split_across_chunks_arrives_whole() {
        let text = "data: {\"n\":\"Peña\"}\n\n".as_bytes();
        let split = text.iter().position(|&b| b == 0xc3).unwrap() + 1;
        let mut pending = text[..split].to_vec();
        let mut parser = SseParser::default();

        assert!(parser.push(&take_utf8(&mut pending)).is_empty());
        assert_eq!(pending, vec![0xc3]);
        pending.extend_from_slice(&text[split..]);
        assert_eq!(
            parser.push(&take_utf8(&mut pending)),
            vec!["{\"n\":\"Peña\"}".to_string()]
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn sse_comments_and_ids_are_ignored() {
        let mut parser = SseParser::default();
        assert_eq!(
            parser.push(": keepalive\nid: 7\ndata: {}\n\n"),
            vec!["{}".to_string()]
        );
    }
}
