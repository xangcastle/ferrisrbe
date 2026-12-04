//! The node's events: its control socket answers `{"command": "subscribe"}`
//! with one JSON event per line, `{"type": "refsFetched", "rid", "updated":
//! [...]}` among them (what `rad node events` prints).

use std::path::Path;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;

const PATCH_REFS: &str = "refs/cobs/xyz.radicle.patch/";

/// The node's event stream, one line per event.
pub async fn subscribe(socket: &Path) -> anyhow::Result<Lines<BufReader<UnixStream>>> {
    let mut stream = UnixStream::connect(socket).await?;
    stream.write_all(b"{\"command\":\"subscribe\"}\n").await?;
    Ok(BufReader::new(stream).lines())
}

/// The patches whose COB the node fetched in the event `line`, as
/// `(rid, patch id)`, each once; deleted refs are left out.
pub fn fetched_patches(line: &str) -> Vec<(String, String)> {
    let Ok(event) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    if event["type"] != "refsFetched" {
        return Vec::new();
    }
    let Some(rid) = event["rid"].as_str() else {
        return Vec::new();
    };
    let mut patches: Vec<(String, String)> = Vec::new();
    for update in event["updated"].as_array().into_iter().flatten() {
        let name = ["updated", "created"]
            .iter()
            .find_map(|kind| update[kind]["name"].as_str());
        let Some(id) = name
            .and_then(|n| n.split_once(PATCH_REFS))
            .map(|(_, id)| id)
        else {
            continue;
        };
        let patch = (rid.to_string(), id.to_string());
        if !id.is_empty() && !patches.contains(&patch) {
            patches.push(patch);
        }
    }
    patches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fetch_names_the_patches_whose_cob_changed() {
        let line = r#"{"type": "refsFetched", "remote": "z6MkiniF", "rid": "rad:z4B9", "updated": [
            {"updated": {"name": "refs/namespaces/z6Mkup/refs/cobs/xyz.radicle.patch/4429806a", "old": "a", "new": "b"}},
            {"created": {"name": "refs/namespaces/z6Mkup/refs/heads/patches/4429806a", "oid": "c"}},
            {"created": {"name": "refs/namespaces/z6Mkzz/refs/cobs/xyz.radicle.patch/4429806a", "oid": "d"}},
            {"created": {"name": "refs/namespaces/z6Mkup/refs/cobs/xyz.radicle.patch/77aa", "oid": "e"}},
            {"deleted": {"name": "refs/namespaces/z6Mkup/refs/cobs/xyz.radicle.patch/dead", "oid": "f"}},
            {"skipped": {"name": "refs/namespaces/z6Mkup/refs/cobs/xyz.radicle.issue/1", "oid": "g"}}
        ]}"#;
        assert_eq!(
            fetched_patches(line),
            vec![
                ("rad:z4B9".to_string(), "4429806a".to_string()),
                ("rad:z4B9".to_string(), "77aa".to_string())
            ]
        );
    }

    #[test]
    fn other_events_and_noise_name_no_patch() {
        assert!(fetched_patches(r#"{"type": "peerConnected", "nid": "z6Mk"}"#).is_empty());
        assert!(fetched_patches(
            r#"{"type": "refsAnnounced", "nid": "z6Mk", "rid": "rad:z4B9", "refs": [], "timestamp": 1}"#
        )
        .is_empty());
        assert!(fetched_patches("not json").is_empty());
    }
}
