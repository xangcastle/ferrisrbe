//! Retention policy heuristics for cached assets.
//!
//! Package ecosystems split cleanly in two: versioned artifacts are sealed
//! forever, and the index files that point at them are rewritten constantly.
//! Caching both under one TTL means either serving stale indexes or re-fetching
//! immutable tarballs, so the class drives retention instead.

/// How long a cached asset stays valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetClass {
    /// Versioned, content-sealed artifact. Evicted only under disk pressure.
    Immutable,
    /// Index or manifest that upstream rewrites. Expires on a short TTL.
    Mutable,
    /// A registry's bearer token: it expires within minutes, so a cached copy
    /// is never served, not even when the origin fails.
    Volatile,
}

impl AssetClass {
    /// Prometheus label for this class.
    pub fn as_str(self) -> &'static str {
        match self {
            AssetClass::Immutable => "immutable",
            AssetClass::Mutable => "mutable",
            AssetClass::Volatile => "volatile",
        }
    }
}

/// Suffixes that identify a sealed, versioned artifact.
const IMMUTABLE_SUFFIXES: &[&str] = &[
    ".whl", ".jar", ".war", ".aar", ".egg", ".gem", ".crate", ".deb", ".rpm", ".apk", ".nupkg",
    ".zip", ".tgz", ".tbz2", ".txz", ".tar", ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".exe",
    ".msi", ".dmg", ".bin", ".so", ".dylib", ".wasm", ".pom", ".sha256", ".sha512", ".asc", ".sig",
];

/// Filenames that are always indexes, whatever their extension.
const MUTABLE_FILENAMES: &[&str] = &[
    "maven-metadata.xml",
    "packages.gz",
    "packages.xz",
    "packages",
    "release",
    "inrelease",
    "release.gpg",
    "sources.gz",
    "repomd.xml",
    "index.html",
    "index.json",
    "index.yaml",
];

/// Whether `url` asks a container registry's token service for a bearer token
/// (`auth.docker.io/token`, `ghcr.io/token`, `quay.io/v2/auth`, GitLab's
/// `jwt/auth`, ...): the distribution spec's token request carries both a
/// `service` and a `scope=repository:` parameter, whatever the host or path.
fn is_registry_token_request(url: &str) -> bool {
    let Some((_, query)) = url.split('#').next().unwrap_or(url).split_once('?') else {
        return false;
    };
    let mut service = false;
    let mut repository_scope = false;
    for pair in query.split('&') {
        service |= pair.starts_with("service=");
        let lowered = pair.to_ascii_lowercase();
        repository_scope |=
            lowered.starts_with("scope=repository:") || lowered.starts_with("scope=repository%3a");
    }
    service && repository_scope
}

/// Classify an asset from its URL.
///
/// A registry token request is volatile. Otherwise query strings and
/// fragments are ignored and matching is case-insensitive.
/// Known index filenames, and every `maven-metadata.*` checksum or signature
/// (which tracks the index rather than an artifact), are mutable; a filename
/// with a sealed-artifact suffix is immutable.
///
/// Anything unrecognised is mutable. That is the safe default: a short TTL on
/// an artifact that is really immutable only costs a revalidation, while a
/// perpetual TTL on an index that is really mutable serves a stale index to
/// every build until the entry is evicted.
pub fn classify(url_path: &str) -> AssetClass {
    if is_registry_token_request(url_path) {
        return AssetClass::Volatile;
    }
    let path = url_path.split(['?', '#']).next().unwrap_or(url_path);
    let filename = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();

    let is_index = filename.is_empty()
        || MUTABLE_FILENAMES.contains(&filename.as_str())
        || filename.starts_with("maven-metadata.");
    if !is_index
        && IMMUTABLE_SUFFIXES
            .iter()
            .any(|suffix| filename.ends_with(suffix))
    {
        return AssetClass::Immutable;
    }
    AssetClass::Mutable
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versioned_artifacts_are_immutable() {
        for path in [
            "/org/repo/releases/download/v1.2.3/tool-linux-arm64.tar.gz",
            "/packages/py3/d/django/Django-5.0.1-py3-none-any.whl",
            "/maven2/com/google/guava/guava/33.0.0/guava-33.0.0.jar",
            "/api/v1/crates/serde/1.0.197/download.crate",
            "/pool/main/c/curl/curl_8.5.0-1_arm64.deb",
            "/archive/refs/tags/v9.tar.xz",
        ] {
            assert_eq!(classify(path), AssetClass::Immutable, "{path}");
        }
    }

    #[test]
    fn indexes_and_manifests_are_mutable() {
        for path in [
            "/maven2/com/google/guava/guava/maven-metadata.xml",
            "/maven2/com/google/guava/guava/maven-metadata.xml.sha1",
            "/simple/django/",
            "/django",
            "/dists/bookworm/main/binary-arm64/Packages.gz",
            "/dists/bookworm/InRelease",
            "/index.html",
        ] {
            assert_eq!(classify(path), AssetClass::Mutable, "{path}");
        }
    }

    #[test]
    fn query_strings_and_fragments_are_ignored() {
        assert_eq!(
            classify("/download/tool.tar.gz?token=abc&expires=1"),
            AssetClass::Immutable
        );
        assert_eq!(
            classify("/download/tool.tar.gz#frag"),
            AssetClass::Immutable
        );
    }

    #[test]
    fn classification_is_case_insensitive() {
        assert_eq!(
            classify("/Downloads/Tool-1.0.TAR.GZ"),
            AssetClass::Immutable
        );
        assert_eq!(classify("/repo/Maven-Metadata.xml"), AssetClass::Mutable);
    }

    #[test]
    fn registry_token_requests_are_volatile() {
        for url in [
            "https://auth.docker.io/token?scope=repository:library/ubuntu:pull&service=registry.docker.io",
            "https://ghcr.io/token?service=ghcr.io&scope=repository:owner/image:pull",
            "https://quay.io/v2/auth?service=quay.io&scope=repository%3Akeycloak%2Fkeycloak%3Apull",
            "https://quay.io/v2/auth?service=quay.io&scope=repository%3akeycloak%2fkeycloak%3apull",
            "https://code.example.org/jwt/auth?service=container_registry&scope=repository:group/app:pull",
        ] {
            assert_eq!(classify(url), AssetClass::Volatile, "{url}");
        }
    }

    #[test]
    fn a_scope_or_a_service_alone_is_not_a_token_request() {
        assert_eq!(
            classify("https://example.com/token?service=registry.docker.io"),
            AssetClass::Mutable
        );
        assert_eq!(
            classify("https://example.com/tool.tar.gz?scope=repository:x:pull"),
            AssetClass::Immutable
        );
    }

    #[test]
    fn unknown_extensions_default_to_mutable() {
        assert_eq!(classify("/some/thing.weird"), AssetClass::Mutable);
        assert_eq!(classify("/no-extension-at-all"), AssetClass::Mutable);
    }
}
