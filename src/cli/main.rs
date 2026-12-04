//! ferris-cli — OpenID Connect login and local access to a private FerrisRBE.
//!
//! `login` runs the OAuth2 Authorization Code + PKCE loopback flow against
//! the issuer and client in `FERRIS_OIDC_*` and persists tokens to
//! ~/.ferris/token.json, which later refreshes reuse. `connect` keeps a kubectl
//! port-forward to the in-cluster server alive: HTTP goes through a local reverse proxy that injects the
//! Bearer token and refreshes it on expiry or 401, so MCP clients and curl can
//! just talk to http://localhost:<port>; gRPC is forwarded as is, and Bazel
//! authenticates it through `credential-helper`.

mod env;
mod mcp;
mod oauth;
mod proxy;
mod store;

use std::io::Read as _;

use anyhow::Context as _;
use oauth::OAuthConfig;

/// Help text printed by `help`, `--help`, `-h` and a bare invocation.
const USAGE: &str = "ferris-cli — authenticated access to FerrisRBE

USAGE:
  ferris-cli login             OAuth2 login (PKCE, loopback) against the OIDC issuer
  ferris-cli token [--refresh] Print the current access token
  ferris-cli connect [OPTIONS] Port-forward to the cluster + local proxy with a Bearer token
  ferris-cli mcp               Stdio MCP server in front of the public MCP endpoint
                               (FERRIS_MCP_URL, or the one install saved)
  ferris-cli install           Copy this binary to ~/.ferris/bin/ferris-cli and save
                               FERRIS_MCP_URL, if set, in ~/.ferris/config.json
  ferris-cli credential-helper get
                               Bazel credential helper (--credential_helper)

CONNECT OPTIONS:
  --port <PORT>             Local port of the HTTP proxy (default 18080)
  --grpc-port <PORT>        Local port of the forwarded gRPC (default 19094)
  --namespace <NS>          Namespace of the service (default $FERRIS_CONNECT_NAMESPACE or default)
  --service <SVC>           Service to forward (default $FERRIS_CONNECT_SERVICE or rbe-cache)
  --remote-port <P>         HTTP port of the server in the pod (default 8080)
  --remote-grpc-port <P>    gRPC port of the server in the pod (default 9094)

ENV (login):
  FERRIS_OIDC_ISSUER / FERRIS_OIDC_CLIENT_ID

Each FERRIS_* variable is also read as RBE_* (rbe-cli's name), and the issuer
as RBE_KEYCLOAK_URL / RBE_KEYCLOAK_REALM / RBE_KEYCLOAK_CLIENT_ID, until the
next release; ~/.rbe is read when ~/.ferris has no login yet.";

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

/// Dispatch the subcommand in the first argument.
async fn run() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("login") => login().await,
        Some("token") => print_token(&args[1..]).await,
        Some("connect") => proxy::connect(&args[1..]).await,
        Some("mcp") => mcp::run().await,
        Some("install") => install(),
        Some("credential-helper") => credential_helper(&args[1..]).await,
        Some("--help" | "-h" | "help") | None => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => anyhow::bail!("unknown command: {other}\n\n{USAGE}"),
    }
}

/// `ferris-cli login`: interactive login, then persist the tokens.
async fn login() -> anyhow::Result<()> {
    let config = OAuthConfig::from_env()?;
    let output = oauth::login_interactive(&config).await?;
    store::save(&config.stored(output))?;
    println!("Login OK. Tokens in {}", store::path().display());
    Ok(())
}

/// `ferris-cli token`: print a valid access token, refreshing it when it is
/// about to expire or when `--refresh` is given.
async fn print_token(args: &[String]) -> anyhow::Result<()> {
    let force_refresh = args.iter().any(|a| a == "--refresh");
    println!("{}", valid_access_token(force_refresh).await?);
    Ok(())
}

/// The stored access token, refreshed and persisted first when it is about
/// to expire or when `force_refresh` is set.
async fn valid_access_token(force_refresh: bool) -> anyhow::Result<String> {
    let mut tokens = store::load()?
        .ok_or_else(|| anyhow::anyhow!("no FerrisRBE session: run ferris-cli login"))?;
    if force_refresh || tokens.expired() {
        tokens = oauth::refresh(&OAuthConfig::of(&tokens), &tokens).await?;
        store::save(&tokens)?;
    }
    Ok(tokens.access_token)
}

/// `ferris-cli credential-helper get`: the Bazel credential helper protocol.
///
/// Bazel writes `{"uri": ...}` on stdin and reads the headers to attach to
/// every remote cache, BES and remote downloader call for that URI. The
/// token is the same for every URI, so the request is only drained. Bazel
/// reuses the answer for `--credential_helper_cache_duration`, which must
/// stay below the refresh leeway of [`store::StoredTokens::expired`].
async fn credential_helper(args: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(
        args.first().map(String::as_str) == Some("get"),
        "usage: ferris-cli credential-helper get"
    );
    let mut request = String::new();
    std::io::stdin()
        .read_to_string(&mut request)
        .context("reading the request from Bazel")?;
    let token = valid_access_token(false).await?;
    println!("{}", credential_response(&token));
    Ok(())
}

fn credential_response(token: &str) -> serde_json::Value {
    serde_json::json!({ "headers": { "Authorization": [format!("Bearer {token}")] } })
}

/// `ferris-cli install`: copy the running binary to
/// `~/.ferris/bin/ferris-cli`, the fixed path a `--credential_helper` wrapper
/// can point at, and keep `FERRIS_MCP_URL`, when set, for `mcp`. The copy is staged and renamed so a
/// running helper is never overwritten in place.
fn install() -> anyhow::Result<()> {
    if let Some(mcp_url) = env::var("FERRIS_MCP_URL") {
        store::save_settings(&store::Settings {
            mcp_url: Some(mcp_url),
        })?;
    }
    let source = std::env::current_exe().context("locating the current binary")?;
    let bin = store::ferris_dir().join("bin");
    std::fs::create_dir_all(&bin).with_context(|| format!("creating {}", bin.display()))?;
    let staged = bin.join(".ferris-cli.partial");
    std::fs::copy(&source, &staged).with_context(|| format!("copying {}", source.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
    }
    let target = bin.join("ferris-cli");
    std::fs::rename(&staged, &target)
        .with_context(|| format!("installing {}", target.display()))?;
    println!("Installed in {}", target.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_response_follows_the_bazel_protocol() {
        assert_eq!(
            credential_response("abc").to_string(),
            r#"{"headers":{"Authorization":["Bearer abc"]}}"#
        );
    }
}
