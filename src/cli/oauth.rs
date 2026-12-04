//! OAuth2 Authorization Code + PKCE against an OpenID Connect issuer, its
//! endpoints read from its discovery document: loopback redirect on an
//! ephemeral port, S256 challenge, token exchange and refresh. Any public
//! client of the issuer that allows a loopback redirect works.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};
use base64::Engine;
use serde::Deserialize;

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
const TOKEN_TIMEOUT: Duration = Duration::from_secs(15);

/// Issuer and public client used for login and refresh.
#[derive(Debug, Clone, PartialEq)]
pub struct OAuthConfig {
    /// As the issuer's tokens carry it in `iss`.
    pub issuer: String,
    pub client_id: String,
}

impl OAuthConfig {
    /// The issuer and public client `login` uses, from the environment.
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// `FERRIS_OIDC_ISSUER` and `FERRIS_OIDC_CLIENT_ID`; or, for one more
    /// release, their `RBE_*` names, and `RBE_KEYCLOAK_URL` with
    /// `RBE_KEYCLOAK_REALM` for the issuer and `RBE_KEYCLOAK_CLIENT_ID` for
    /// the client.
    fn from_lookup(var: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let ferris = |name: &str| crate::env::lookup(name, &var);
        let var = |name: &str| var(name).filter(|value| !value.trim().is_empty());
        let issuer = ferris("FERRIS_OIDC_ISSUER")
            .or_else(|| {
                let (url, realm) = (var("RBE_KEYCLOAK_URL")?, var("RBE_KEYCLOAK_REALM")?);
                Some(format!("{}/realms/{realm}", url.trim_end_matches('/')))
            })
            .context("FERRIS_OIDC_ISSUER is not set")?;
        let client_id = ferris("FERRIS_OIDC_CLIENT_ID")
            .or_else(|| var("RBE_KEYCLOAK_CLIENT_ID"))
            .context("FERRIS_OIDC_CLIENT_ID is not set")?;
        Ok(Self { issuer, client_id })
    }

    /// The issuer and client that issued `tokens`, which refreshing them
    /// needs; the environment plays no part after `login`.
    pub fn of(tokens: &crate::store::StoredTokens) -> Self {
        Self {
            issuer: tokens.issuer(),
            client_id: tokens.client_id.clone(),
        }
    }

    /// The tokens of a login with this issuer and client, to keep.
    pub fn stored(&self, output: LoginOutput) -> crate::store::StoredTokens {
        let (keycloak_url, realm) = keycloak_realm(&self.issuer).unwrap_or_default();
        crate::store::StoredTokens {
            issuer: Some(self.issuer.clone()),
            keycloak_url,
            realm,
            client_id: self.client_id.clone(),
            access_token: output.access_token,
            refresh_token: output.refresh_token,
            expires_at: expires_at(output.expires_in),
        }
    }
}

/// Keycloak's base URL and realm when `issuer` is a realm's.
fn keycloak_realm(issuer: &str) -> Option<(String, String)> {
    let (url, realm) = issuer.trim_end_matches('/').rsplit_once("/realms/")?;
    (!url.is_empty() && !realm.is_empty() && !realm.contains('/'))
        .then(|| (url.to_string(), realm.to_string()))
}

/// The endpoints this client needs from the realm's OpenID configuration.
#[derive(Debug, Deserialize)]
pub struct DiscoveryDocument {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default = "default_expires_in")]
    expires_in: u64,
}

/// Token lifetime assumed when the token endpoint omits `expires_in`.
fn default_expires_in() -> u64 {
    300
}

/// Tokens obtained by an interactive login.
pub struct LoginOutput {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Access token lifetime, in seconds.
    pub expires_in: u64,
}

/// Unix time, in seconds, `expires_in` seconds from now.
pub fn expires_at(expires_in: u64) -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|now| now.as_secs() + expires_in)
        .unwrap_or(0)
}

fn http_client() -> anyhow::Result<reqwest::Client> {
    rbe_tls_roots::http_client_builder()
        .timeout(TOKEN_TIMEOUT)
        .build()
        .context("building the HTTP client")
}

/// Fetch the issuer's `.well-known/openid-configuration`, after the issuer
/// without its trailing `/` (OpenID Connect Discovery 1.0, section 4).
pub async fn discover(config: &OAuthConfig) -> anyhow::Result<DiscoveryDocument> {
    let url = format!(
        "{}/.well-known/openid-configuration",
        config.issuer.trim_end_matches('/')
    );
    let body = http_client()?
        .get(url)
        .timeout(DISCOVERY_TIMEOUT)
        .send()
        .await
        .context("openid-configuration unreachable")?
        .error_for_status()
        .context("openid-configuration returned an error")?
        .text()
        .await
        .context("reading openid-configuration")?;
    let document: DiscoveryDocument = serde_json::from_str(&body)
        .with_context(|| format!("invalid openid-configuration: {body}"))?;
    Ok(document)
}

/// `len` hex characters from the operating system's random source: each v4
/// UUID carries 122 bits from `getrandom`, where `fastrand` is seeded for
/// speed and its output can be predicted.
fn random_hex(len: usize) -> String {
    let mut hex = String::with_capacity(len + 32);
    while hex.len() < len {
        hex.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    hex.truncate(len);
    hex
}

/// A PKCE code verifier: 96 hex characters, within RFC 7636's 43..=128.
fn new_verifier() -> String {
    random_hex(96)
}

/// The S256 PKCE challenge for `verifier`: base64url(SHA-256), unpadded.
pub fn pkce_challenge(verifier: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// Percent-encode everything outside the RFC 3986 unreserved set.
fn form_urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn new_state() -> String {
    random_hex(32)
}

/// `offline_access` makes Keycloak issue an offline token: it outlives the
/// realm's 30-minute SSO idle timeout, so a laptop that has not built for an
/// hour still refreshes instead of sending its user back to the browser.
const LOGIN_SCOPE: &str = "openid offline_access";

/// Run the Authorization Code + PKCE flow through the user's browser.
///
/// A one-shot listener on an ephemeral `127.0.0.1` port receives the
/// callback. The redirect URI names `localhost` rather than the address,
/// because that is what the Keycloak client registers
/// (`http://localhost:*`); the browser falls back from `::1` to IPv4 when it
/// follows it. A callback whose `state` does not match is rejected as a
/// possible CSRF.
pub async fn login_interactive(config: &OAuthConfig) -> anyhow::Result<LoginOutput> {
    let discovered = discover(config).await?;
    let verifier = new_verifier();
    let state = new_state();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://localhost:{port}/callback");

    let authorize_url = format!(
        "{}?response_type=code&client_id={}&scope={}&redirect_uri={}&code_challenge={}&code_challenge_method=S256&state={}",
        discovered.authorization_endpoint,
        form_urlencode(&config.client_id),
        form_urlencode(LOGIN_SCOPE),
        form_urlencode(&redirect_uri),
        pkce_challenge(&verifier),
        state,
    );

    println!("Open this URL in the browser to sign in:\n");
    println!("  {authorize_url}\n");
    if let Err(e) = std::process::Command::new("open")
        .arg(&authorize_url)
        .spawn()
    {
        let _ = std::process::Command::new("xdg-open")
            .arg(&authorize_url)
            .spawn();
        eprintln!("(could not open the browser automatically: {e})");
    }

    let (code, returned_state) = await_callback(listener).await?;
    if returned_state.as_deref() != Some(state.as_str()) {
        bail!("the returned state does not match; possible CSRF, aborting");
    }

    let tokens = exchange_code(
        config,
        &discovered.token_endpoint,
        &code,
        &redirect_uri,
        &verifier,
    )
    .await?;
    Ok(LoginOutput {
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
        expires_in: tokens.expires_in,
    })
}

/// Accept the single browser callback, answer it, and return its `code` and
/// `state` query parameters.
/// How long one connection to the loopback redirect may take to send its
/// request: a browser preconnect opens one and sends nothing.
const CALLBACK_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// What one request to the loopback redirect carried: Keycloak's code and
/// state, its error, or neither (a favicon, a preconnect).
#[derive(Debug, Default, PartialEq, Eq)]
struct Callback {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// The parameters of the request line `GET /path?query HTTP/1.1`, decoded.
fn parse_callback(request_line: &str) -> Callback {
    let path = request_line.split_whitespace().nth(1).unwrap_or_default();
    let query = path.split_once('?').map(|(_, q)| q).unwrap_or_default();
    let mut callback = Callback::default();
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let value = Some(percent_decode(value));
        match key {
            "code" => callback.code = value,
            "state" => callback.state = value,
            "error_description" => callback.error = value,
            "error" if callback.error.is_none() => callback.error = value,
            _ => {}
        }
    }
    callback
}

/// Decodes `%XX` escapes and `+` as a space, as a query string carries them;
/// a malformed escape is kept as it is.
fn percent_decode(value: &str) -> String {
    let hex = |byte: u8| (byte as char).to_digit(16).map(|digit| digit as u8);
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%' && i + 2 < bytes.len())
            .then(|| Some(hex(bytes[i + 1])? * 16 + hex(bytes[i + 2])?))
            .flatten();
        match (escaped, bytes[i]) {
            (Some(byte), _) => {
                out.push(byte);
                i += 3;
            }
            (None, b'+') => {
                out.push(b' ');
                i += 1;
            }
            (None, byte) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Serves the loopback redirect until Keycloak's arrives: requests without
/// a code or an error (a favicon, a preconnect that sends nothing) get a 404
/// and the wait goes on.
async fn await_callback(
    listener: tokio::net::TcpListener,
) -> anyhow::Result<(String, Option<String>)> {
    loop {
        let (mut socket, _) = listener.accept().await?;
        let mut buffer = vec![0u8; 16 * 1024];
        let read = match tokio::time::timeout(
            CALLBACK_READ_TIMEOUT,
            tokio::io::AsyncReadExt::read(&mut socket, &mut buffer),
        )
        .await
        {
            Ok(Ok(read)) => read,
            Ok(Err(_)) | Err(_) => continue,
        };
        let request = String::from_utf8_lossy(&buffer[..read]);
        let callback = parse_callback(request.lines().next().unwrap_or_default());

        let (status, body) = match (&callback.code, &callback.error) {
            (Some(_), _) => ("200 OK", "Login complete. You can close this tab."),
            (None, Some(_)) => ("200 OK", "The issuer refused the login. Try again."),
            (None, None) => ("404 Not Found", "No encontrado."),
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut socket).await;

        if let Some(code) = callback.code {
            return Ok((code, callback.state));
        }
        if let Some(error) = callback.error {
            bail!("the issuer refused the login: {error}");
        }
    }
}

/// Exchange an authorization code and its PKCE verifier for tokens.
async fn exchange_code(
    config: &OAuthConfig,
    token_endpoint: &str,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
) -> anyhow::Result<TokenResponse> {
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", config.client_id.as_str()),
        ("redirect_uri", redirect_uri),
        ("code", code),
        ("code_verifier", verifier),
    ];

    let response = http_client()?
        .post(token_endpoint)
        .form(&form)
        .send()
        .await
        .context("token endpoint unreachable")?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        bail!("token exchange failed ({status}): {body}");
    }
    let body = response
        .text()
        .await
        .context("reading the token response")?;
    serde_json::from_str::<TokenResponse>(&body).context("invalid token response")
}

/// Renew `tokens` with their refresh token, discovering the token endpoint.
pub async fn refresh(
    config: &OAuthConfig,
    tokens: &crate::store::StoredTokens,
) -> anyhow::Result<crate::store::StoredTokens> {
    let discovered = discover(config).await?;
    refresh_with_endpoint(config, &discovered.token_endpoint, tokens).await
}

/// Renew `tokens` against a known token endpoint.
///
/// Keycloak may omit a new refresh token; the current one is kept then.
pub async fn refresh_with_endpoint(
    config: &OAuthConfig,
    token_endpoint: &str,
    tokens: &crate::store::StoredTokens,
) -> anyhow::Result<crate::store::StoredTokens> {
    let refresh_token = tokens
        .refresh_token
        .clone()
        .ok_or_else(|| anyhow::anyhow!("no refresh token: run ferris-cli login"))?;

    let response = http_client()?
        .post(token_endpoint)
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", config.client_id.as_str()),
            ("refresh_token", refresh_token.as_str()),
        ])
        .send()
        .await
        .context("token endpoint unreachable during refresh")?;

    if !response.status().is_success() {
        bail!(
            "refresh failed ({}): run ferris-cli login",
            response.status()
        );
    }
    let body = response
        .text()
        .await
        .context("reading the refresh response")?;
    let renewed: TokenResponse = serde_json::from_str(&body).context("invalid refresh response")?;
    Ok(crate::store::StoredTokens {
        issuer: tokens.issuer.clone(),
        keycloak_url: tokens.keycloak_url.clone(),
        realm: tokens.realm.clone(),
        client_id: tokens.client_id.clone(),
        access_token: renewed.access_token,
        refresh_token: renewed.refresh_token.or(Some(refresh_token)),
        expires_at: expires_at(renewed.expires_in),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    #[test]
    fn any_issuer_logs_in_and_the_older_names_still_make_one() {
        assert_eq!(
            OAuthConfig::from_lookup(env(&[
                ("FERRIS_OIDC_ISSUER", "https://acme.okta.com/oauth2/default"),
                ("FERRIS_OIDC_CLIENT_ID", "0oa1"),
                ("RBE_OIDC_ISSUER", "https://old.example.com"),
                ("RBE_KEYCLOAK_CLIENT_ID", "acme-cli"),
            ]))
            .unwrap(),
            OAuthConfig {
                issuer: "https://acme.okta.com/oauth2/default".into(),
                client_id: "0oa1".into()
            }
        );
        assert_eq!(
            OAuthConfig::from_lookup(env(&[
                ("RBE_OIDC_ISSUER", "https://acme.okta.com/oauth2/default"),
                ("RBE_OIDC_CLIENT_ID", "0oa1"),
            ]))
            .unwrap(),
            OAuthConfig {
                issuer: "https://acme.okta.com/oauth2/default".into(),
                client_id: "0oa1".into()
            }
        );
        assert_eq!(
            OAuthConfig::from_lookup(env(&[
                ("RBE_KEYCLOAK_URL", "https://kc/"),
                ("RBE_KEYCLOAK_REALM", "acme"),
                ("RBE_KEYCLOAK_CLIENT_ID", "acme-cli"),
            ]))
            .unwrap(),
            OAuthConfig {
                issuer: "https://kc/realms/acme".into(),
                client_id: "acme-cli".into()
            }
        );
        let error = OAuthConfig::from_lookup(env(&[("FERRIS_OIDC_CLIENT_ID", "c")])).unwrap_err();
        assert!(error.to_string().contains("FERRIS_OIDC_ISSUER"), "{error}");
    }

    #[test]
    fn a_realms_login_keeps_the_realm_for_an_older_rbe_cli() {
        let output = || LoginOutput {
            access_token: "a".into(),
            refresh_token: None,
            expires_in: 60,
        };
        let keycloak = OAuthConfig {
            issuer: "https://kc/realms/acme".into(),
            client_id: "acme-cli".into(),
        }
        .stored(output());
        assert_eq!(
            (keycloak.keycloak_url.as_str(), keycloak.realm.as_str()),
            ("https://kc", "acme")
        );
        let okta = OAuthConfig {
            issuer: "https://acme.okta.com/oauth2/default".into(),
            client_id: "0oa1".into(),
        }
        .stored(output());
        assert!(okta.realm.is_empty());
        assert_eq!(
            OAuthConfig::of(&okta).issuer,
            "https://acme.okta.com/oauth2/default"
        );
    }

    #[test]
    fn challenge_matches_the_rfc_7636_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn verifier_is_long_hex() {
        let verifier = new_verifier();
        assert_eq!(verifier.len(), 96);
        assert!(verifier.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(verifier, new_verifier());
        assert_eq!(new_state().len(), 32);
    }

    #[test]
    fn callback_parameters_are_percent_decoded() {
        assert_eq!(
            parse_callback("GET /callback?state=a%2Bb&code=x.y%2Fz+w HTTP/1.1"),
            Callback {
                code: Some("x.y/z w".to_string()),
                state: Some("a+b".to_string()),
                error: None,
            }
        );
        assert_eq!(
            parse_callback("GET /callback?error=access_denied HTTP/1.1").error,
            Some("access_denied".to_string())
        );
        assert_eq!(
            parse_callback("GET /favicon.ico HTTP/1.1"),
            Callback::default()
        );
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%41"), "%zzA");
    }

    #[tokio::test]
    async fn the_callback_waits_past_a_favicon_and_a_silent_preconnect() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let waiting = tokio::spawn(await_callback(listener));

        let _preconnect = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut favicon = tokio::net::TcpStream::connect(address).await.unwrap();
        favicon
            .write_all(b"GET /favicon.ico HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut redirect = tokio::net::TcpStream::connect(address).await.unwrap();
        redirect
            .write_all(b"GET /callback?code=a%2Fb&state=s HTTP/1.1\r\n\r\n")
            .await
            .unwrap();

        let (code, state) = tokio::time::timeout(std::time::Duration::from_secs(20), waiting)
            .await
            .expect("the redirect is served after the others")
            .unwrap()
            .unwrap();
        assert_eq!(code, "a/b");
        assert_eq!(state.as_deref(), Some("s"));
    }

    #[test]
    fn urlencode_escapes_the_redirect_uri() {
        assert_eq!(
            form_urlencode("http://127.0.0.1:54123/callback"),
            "http%3A%2F%2F127.0.0.1%3A54123%2Fcallback"
        );
        assert_eq!(form_urlencode("rbe-cli"), "rbe-cli");
    }

    #[test]
    fn expires_at_is_in_the_future() {
        assert!(
            expires_at(300)
                > SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
        );
    }
}
