//! Persistence of OIDC tokens in ~/.ferris/token.json (mode 0600), and of
//! the settings `install` keeps in ~/.ferris/config.json. Until the next
//! release each file is read from ~/.rbe, where rbe-cli kept it, while
//! ~/.ferris has none; writes always go to ~/.ferris.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

/// Seconds before `expires_at` at which a token already counts as expired,
/// so a request never leaves with a token that lapses in flight.
const EXPIRY_LEEWAY_SECS: u64 = 60;

/// The persisted login: where the tokens came from and the tokens themselves.
/// A login before any issuer kept only the Keycloak realm; a login now also
/// writes the realm, when the issuer is one, so an older rbe-cli still
/// refreshes it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredTokens {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(default)]
    pub keycloak_url: String,
    #[serde(default)]
    pub realm: String,
    pub client_id: String,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// Unix seconds after which the access token must be refreshed.
    pub expires_at: u64,
}

impl StoredTokens {
    /// The issuer of the tokens: the one kept, or the realm's.
    pub fn issuer(&self) -> String {
        self.issuer.clone().unwrap_or_else(|| {
            format!(
                "{}/realms/{}",
                self.keycloak_url.trim_end_matches('/'),
                self.realm
            )
        })
    }

    /// Whether the access token expires within [`EXPIRY_LEEWAY_SECS`].
    pub fn expired(&self) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        now + EXPIRY_LEEWAY_SECS >= self.expires_at
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `$HOME/.ferris`, read from the environment on every call.
pub fn ferris_dir() -> PathBuf {
    home().join(".ferris")
}

/// The file `name` to read: under `dir`, or under `legacy` when only the
/// latter has it.
fn readable_in(dir: &Path, legacy: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    if !path.exists() && legacy.join(name).exists() {
        legacy.join(name)
    } else {
        path
    }
}

fn readable(name: &str) -> PathBuf {
    readable_in(&ferris_dir(), &home().join(".rbe"), name)
}

/// `$HOME/.ferris/token.json`, where a login is written.
pub fn path() -> PathBuf {
    ferris_dir().join("token.json")
}

/// The stored tokens, or `None` when no login has been saved.
pub fn load() -> anyhow::Result<Option<StoredTokens>> {
    let path = readable("token.json");
    if !path.exists() {
        return Ok(None);
    }
    let contents =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let tokens = serde_json::from_str(&contents)
        .with_context(|| format!("invalid token file: {}", path.display()))?;
    Ok(Some(tokens))
}

/// What `install` keeps from its environment for later runs, which MCP
/// clients start without it.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_url: Option<String>,
}

/// `$HOME/.ferris/config.json`.
pub fn settings_path() -> PathBuf {
    ferris_dir().join("config.json")
}

/// The kept settings, empty when `install` kept none.
pub fn load_settings() -> anyhow::Result<Settings> {
    read_settings(&readable("config.json"))
}

/// Keep `settings` for later runs.
pub fn save_settings(settings: &Settings) -> anyhow::Result<()> {
    write_settings(&settings_path(), settings)
}

fn read_settings(path: &Path) -> anyhow::Result<Settings> {
    if !path.exists() {
        return Ok(Settings::default());
    }
    let contents =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&contents)
        .with_context(|| format!("invalid configuration: {}", path.display()))
}

fn write_settings(path: &Path, settings: &Settings) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let contents =
        serde_json::to_string_pretty(settings).context("serializing the configuration")?;
    std::fs::write(path, format!("{contents}\n"))
        .with_context(|| format!("writing {}", path.display()))
}

/// Write `tokens`, creating `~/.ferris` if needed. On Unix the file is created
/// with mode `0600`.
pub fn save(tokens: &StoredTokens) -> anyhow::Result<()> {
    let path = path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let contents = serde_json::to_string_pretty(tokens).context("serializing the tokens")?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    file.write_all(contents.as_bytes())?;
    file.write_all(b"\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> StoredTokens {
        StoredTokens {
            issuer: None,
            keycloak_url: "https://keycloak.example.com".to_string(),
            realm: "ferris".to_string(),
            client_id: "rbe-cli".to_string(),
            access_token: "token".to_string(),
            refresh_token: Some("refresh".to_string()),
            expires_at: 0,
        }
    }

    #[test]
    fn settings_are_empty_until_kept_and_read_back_as_written() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("rbe").join("config.json");
        assert_eq!(read_settings(&path).unwrap(), Settings::default());
        let kept = Settings {
            mcp_url: Some("https://rbe.example.com/mcp".into()),
        };
        write_settings(&path, &kept).unwrap();
        assert_eq!(read_settings(&path).unwrap(), kept);
    }

    #[test]
    fn a_login_from_before_issuers_still_names_its_realms_issuer() {
        let before: StoredTokens = serde_json::from_str(
            r#"{"keycloak_url":"https://kc/","realm":"acme","client_id":"acme-cli","access_token":"a","expires_at":0}"#,
        )
        .unwrap();
        assert_eq!(before.issuer(), "https://kc/realms/acme");
        let now: StoredTokens = serde_json::from_str(
            r#"{"issuer":"https://acme.okta.com/oauth2/default","client_id":"c","access_token":"a","expires_at":0}"#,
        )
        .unwrap();
        assert_eq!(now.issuer(), "https://acme.okta.com/oauth2/default");
        assert!(now.keycloak_url.is_empty());
    }

    #[test]
    fn a_file_only_rbe_cli_kept_is_read_from_the_old_directory() {
        let home = tempfile::tempdir().unwrap();
        let (dir, legacy) = (home.path().join(".ferris"), home.path().join(".rbe"));
        assert_eq!(
            readable_in(&dir, &legacy, "token.json"),
            dir.join("token.json")
        );
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("token.json"), "{}").unwrap();
        assert_eq!(
            readable_in(&dir, &legacy, "token.json"),
            legacy.join("token.json")
        );
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("token.json"), "{}").unwrap();
        assert_eq!(
            readable_in(&dir, &legacy, "token.json"),
            dir.join("token.json")
        );
    }

    #[test]
    fn zero_expiry_counts_as_expired() {
        assert!(sample().expired());
    }

    #[test]
    fn roundtrip_preserves_fields() {
        let dir = tempfile::TempDir::new().unwrap();
        let home = dir.path().to_path_buf();
        let saved = std::env::var("HOME");
        std::env::set_var("HOME", &home);
        save(&sample()).unwrap();
        let loaded = load().unwrap().unwrap();
        assert_eq!(loaded.client_id, "rbe-cli");
        assert_eq!(loaded.refresh_token.as_deref(), Some("refresh"));
        match saved {
            Ok(previous) => std::env::set_var("HOME", previous),
            Err(_) => std::env::remove_var("HOME"),
        }
    }
}
