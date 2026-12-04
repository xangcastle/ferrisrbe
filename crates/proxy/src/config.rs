//! Pull-through cache proxy configuration.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rbe_core::env::parsed_or;

/// Environment variables read by [`ProxyConfig::from_env`].
pub const ENV_ENABLED: &str = "FERRIS_PROXY_ENABLED";
pub const ENV_DIR: &str = "FERRIS_PROXY_DIR";
pub const ENV_MAX_SIZE_GB: &str = "FERRIS_PROXY_MAX_SIZE_GB";
pub const ENV_MUTABLE_TTL_SECS: &str = "FERRIS_PROXY_MUTABLE_TTL_SECS";
pub const ENV_UPSTREAM_TIMEOUT_SECS: &str = "FERRIS_PROXY_UPSTREAM_TIMEOUT_SECS";
pub const ENV_ALLOWED_HOSTS: &str = "FERRIS_PROXY_ALLOWED_HOSTS";
pub const ENV_PRIVATE_HOSTS: &str = "FERRIS_PROXY_PRIVATE_HOSTS";
pub const ENV_MAX_BLOB_SIZE_MB: &str = "FERRIS_PROXY_MAX_BLOB_SIZE_MB";

const DEFAULT_MAX_SIZE_GB: u64 = 50;
const DEFAULT_MUTABLE_TTL_SECS: u64 = 300;
const DEFAULT_UPSTREAM_TIMEOUT_SECS: u64 = 600;
const DEFAULT_MAX_BLOB_SIZE_MB: u64 = 8 * 1024;
const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

/// Configuration for the pull-through cache proxy.
#[derive(Debug, Clone)]
pub struct ProxyConfig {
    /// Whether the `/proxy/*` routes and the Remote Asset service are served.
    pub enabled: bool,
    /// Root directory for cached blobs and their sidecars.
    pub dir: PathBuf,
    /// Disk budget for cached blobs. Zero means unlimited.
    pub max_size_bytes: u64,
    /// Retention for assets classified as mutable.
    pub mutable_ttl: Duration,
    /// Deadline for a single upstream fetch.
    pub upstream_timeout: Duration,
    /// Upstream hosts the proxy is willing to contact. Empty means any public host.
    pub allowed_hosts: Vec<String>,
    /// Exact hosts that may resolve to private addresses, such as a forge
    /// reached through the VPC's private DNS; any other host whose name
    /// resolves into a private range is refused at connect time.
    pub private_hosts: Vec<String>,
    /// Blobs larger than this are streamed through but never cached.
    pub max_blob_size_bytes: u64,
}

impl ProxyConfig {
    /// Load configuration from environment variables.
    ///
    /// Unset or unparsable numeric values fall back to their defaults. The
    /// proxy is enabled unless `FERRIS_PROXY_ENABLED` is `0`, `false` or `no`.
    pub fn from_env() -> Self {
        let enabled = rbe_core::env::var(ENV_ENABLED)
            .ok()
            .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"))
            .unwrap_or(true);
        let dir = rbe_core::env::var(ENV_DIR)
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/data/proxy"));
        let allowed_hosts = rbe_core::env::var(ENV_ALLOWED_HOSTS)
            .map(|v| parse_host_list(&v))
            .unwrap_or_default();
        let private_hosts = rbe_core::env::var(ENV_PRIVATE_HOSTS)
            .map(|v| parse_host_list(&v))
            .unwrap_or_default();

        Self {
            enabled,
            dir,
            max_size_bytes: parsed_or(ENV_MAX_SIZE_GB, DEFAULT_MAX_SIZE_GB) * GIB,
            mutable_ttl: Duration::from_secs(parsed_or(
                ENV_MUTABLE_TTL_SECS,
                DEFAULT_MUTABLE_TTL_SECS,
            )),
            upstream_timeout: Duration::from_secs(parsed_or(
                ENV_UPSTREAM_TIMEOUT_SECS,
                DEFAULT_UPSTREAM_TIMEOUT_SECS,
            )),
            allowed_hosts,
            private_hosts,
            max_blob_size_bytes: parsed_or(ENV_MAX_BLOB_SIZE_MB, DEFAULT_MAX_BLOB_SIZE_MB) * MIB,
        }
    }

    /// Directory holding cached blobs, sharded two levels deep.
    pub fn blobs_dir(&self) -> PathBuf {
        self.dir.join("blobs")
    }

    /// Directory for partially written blobs.
    pub fn temp_dir(&self) -> PathBuf {
        self.dir.join(".tmp")
    }

    /// Whether the proxy may contact `host`.
    ///
    /// An empty allow-list permits any host that is not loopback, link-local or
    /// RFC1918. Without that floor the proxy is an SSRF pivot into the cluster:
    /// anything that can reach `/proxy/` could reach the Kubernetes API or the
    /// cloud metadata endpoint through it.
    pub fn is_host_allowed(&self, host: &str) -> bool {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return false;
        }
        if is_private_host(&host) {
            return false;
        }
        if self.allowed_hosts.is_empty() {
            return true;
        }
        self.allowed_hosts
            .iter()
            .any(|allowed| host == *allowed || host.ends_with(&format!(".{allowed}")))
    }
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            dir: PathBuf::from("/data/proxy"),
            max_size_bytes: DEFAULT_MAX_SIZE_GB * GIB,
            mutable_ttl: Duration::from_secs(DEFAULT_MUTABLE_TTL_SECS),
            upstream_timeout: Duration::from_secs(DEFAULT_UPSTREAM_TIMEOUT_SECS),
            allowed_hosts: Vec::new(),
            private_hosts: Vec::new(),
            max_blob_size_bytes: DEFAULT_MAX_BLOB_SIZE_MB * MIB,
        }
    }
}

/// Comma-separated hosts, normalized to lowercase without a trailing dot.
fn parse_host_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .collect()
}

/// Whether `host` names the local machine or something inside the cluster.
///
/// The check applies to the literal host: local and cluster-internal DNS
/// suffixes, and private, loopback, link-local or reserved IP literals
/// (bracketed IPv6 included). A public hostname whose DNS record points at a
/// private address is caught when the upstream client resolves it, by
/// [`is_private_ip`] on every address.
pub fn is_private_host(host: &str) -> bool {
    const LOCAL_SUFFIXES: &[&str] = &[".localhost", ".local", ".internal", ".cluster.local"];
    if host == "localhost" || LOCAL_SUFFIXES.iter().any(|suffix| host.ends_with(suffix)) {
        return true;
    }

    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse::<IpAddr>().is_ok_and(is_private_ip)
}

/// Whether `ip` is loopback, private, link-local, reserved or carrier-grade
/// NAT: an address the proxy must not connect to.
pub(crate) fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_ipv4(v4),
        IpAddr::V6(v6) => is_private_ipv6(v6),
    }
}

/// Loopback, RFC 1918, link-local (which includes the `169.254.169.254`
/// cloud metadata endpoint), broadcast, `0.0.0.0/8` and RFC 6598
/// carrier-grade NAT (`100.64.0.0/10`).
fn is_private_ipv4(v4: Ipv4Addr) -> bool {
    let [first, second, ..] = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_unspecified()
        || first == 0
        || (first == 100 && (64..128).contains(&second))
}

/// Loopback, unspecified, unique-local (`fc00::/7`), link-local (`fe80::/10`)
/// and IPv4-mapped addresses of a private IPv4 host.
fn is_private_ipv6(v6: Ipv6Addr) -> bool {
    let first_segment = v6.segments()[0];
    v6.is_loopback()
        || v6.is_unspecified()
        || (first_segment & 0xfe00) == 0xfc00
        || (first_segment & 0xffc0) == 0xfe80
        || v6.to_ipv4_mapped().is_some_and(is_private_ipv4)
}

/// Path to a blob given its cache key, sharded `<aa>/<bb>/<rest>` to keep
/// directory fanout bounded. Mirrors the layout of the CAS `DiskBackend`.
pub fn blob_path(blobs_dir: &Path, key: &str) -> PathBuf {
    if key.len() < 4 {
        return blobs_dir.join(key);
    }
    blobs_dir.join(&key[0..2]).join(&key[2..4]).join(&key[4..])
}

/// Path to the sidecar metadata file for a blob.
pub fn meta_path(blobs_dir: &Path, key: &str) -> PathBuf {
    let blob = blob_path(blobs_dir, key);
    let mut name = blob.file_name().unwrap_or_default().to_os_string();
    name.push(".meta");
    blob.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapped_ipv6_addresses_are_judged_by_their_ipv4() {
        for private in [
            "::ffff:100.64.0.1",
            "::ffff:169.254.169.254",
            "::ffff:0.0.0.1",
        ] {
            assert!(is_private_ip(private.parse().unwrap()), "{private}");
        }
        assert!(!is_private_ip("::ffff:8.8.8.8".parse().unwrap()));
        assert!(!is_private_ip("1.1.1.1".parse().unwrap()));
    }

    fn config_with_hosts(hosts: &[&str]) -> ProxyConfig {
        ProxyConfig {
            allowed_hosts: hosts.iter().map(|h| h.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn empty_allow_list_permits_public_hosts() {
        let cfg = config_with_hosts(&[]);
        assert!(cfg.is_host_allowed("github.com"));
        assert!(cfg.is_host_allowed("files.pythonhosted.org"));
    }

    #[test]
    fn private_targets_are_refused_even_with_empty_allow_list() {
        let cfg = config_with_hosts(&[]);
        for host in [
            "localhost",
            "127.0.0.1",
            "10.0.0.5",
            "192.168.1.1",
            "172.16.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "[::1]",
            "[fd00::1]",
            "rbe-cache.ci.svc.cluster.local",
            "metadata.internal",
        ] {
            assert!(!cfg.is_host_allowed(host), "{host} should be refused");
        }
    }

    #[test]
    fn allow_list_matches_host_and_subdomains_only() {
        let cfg = config_with_hosts(&["github.com", "pythonhosted.org"]);
        assert!(cfg.is_host_allowed("github.com"));
        assert!(cfg.is_host_allowed("objects.github.com"));
        assert!(cfg.is_host_allowed("files.pythonhosted.org"));
        assert!(!cfg.is_host_allowed("evil.com"));
        assert!(
            !cfg.is_host_allowed("notgithub.com"),
            "a bare suffix match is not a subdomain"
        );
    }

    #[test]
    fn host_matching_ignores_case_and_trailing_dot() {
        let cfg = config_with_hosts(&["github.com"]);
        assert!(cfg.is_host_allowed("GitHub.com."));
    }

    #[test]
    fn blob_and_meta_paths_are_sharded_and_adjacent() {
        let dir = Path::new("/data/proxy/blobs");
        let key = "abcdef0123456789";
        assert_eq!(
            blob_path(dir, key),
            dir.join("ab").join("cd").join("ef0123456789")
        );
        assert_eq!(
            meta_path(dir, key),
            dir.join("ab").join("cd").join("ef0123456789.meta")
        );
    }
}
