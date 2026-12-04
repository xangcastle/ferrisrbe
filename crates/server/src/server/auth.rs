//! Authentication of the HTTP and gRPC surfaces.
//!
//! Both accept the same credentials: a configured static token, or an RS256
//! access token issued by the OpenID Connect issuer in `FERRIS_OIDC_ISSUER`
//! (or, for one more release, the Keycloak realm in `RBE_KEYCLOAK_URL` and
//! `RBE_KEYCLOAK_REALM`), whose signing keys come from the `jwks_uri` of its
//! discovery document. Without an issuer only static tokens are accepted.
//!
//! - HTTP (`FERRIS_AUTH_ENABLED`): `/api/*` and `/mcp` are protected. Probes
//!   (`/healthz`, `/readyz`, `/metrics`), the pull-through proxy and the SPA
//!   stay open: Bazel's downloader cannot do OIDC, and the SPA is useless
//!   without an authorized API.
//! - gRPC (`FERRIS_GRPC_AUTH_ENABLED`): every call to the REAPI, BES, Remote
//!   Asset and worker services is protected, except load-balancer health
//!   checks. Bazel presents the credential through `--credential_helper`, so
//!   the token never appears on a command line recorded by the BES.
//!
//! Over gRPC a credential has a [`Role`]. Worker tokens
//! (`FERRIS_AUTH_WORKER_TOKENS`) only reach the worker stream and the CAS; every
//! other credential reaches everything but the worker stream, so a client
//! token cannot register as a worker and receive other builds' actions, and
//! a worker token cannot write the Action Cache or read the BES. Keycloak
//! tokens, the developers' laptops, cannot write the Action Cache either:
//! only CI's static tokens publish results that every build then trusts.
//! Read-only static tokens (`FERRIS_AUTH_READONLY_TOKENS`) get the developers'
//! role, for headless clients that run code nobody reviewed, like the agent
//! sandboxes and the ferris-ci runs.
//!
//! A credential also carries the tenants it may act for (see
//! [`rbe_core::tenant`]), on gRPC calls and HTTP requests alike.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::RwLock;
use tonic::body::BoxBody;
use tracing::{debug, info, warn};

use crate::server::audit;
use rbe_core::principal::{Principal, Role};
use rbe_core::tenant::{Membership, TenancyConfig};

/// Minimum spacing between JWKS fetches. A token signed with an unknown key
/// triggers at most one refetch per interval, so a flood of forged `kid`s
/// cannot turn into a flood of requests to Keycloak.
const JWKS_MIN_RETRY: Duration = Duration::from_secs(2);
const JWKS_HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// gRPC paths reachable without credentials: load-balancer health checks,
/// which cannot present a token.
const GRPC_OPEN_PATH_PREFIXES: &[&str] = &["/grpc.health.v1.Health/", "/AWS.ALB/"];

const WORKER_SERVICE_PREFIX: &str = "/ferris.rbe.worker.WorkerService/";

const UPDATE_ACTION_RESULT_PATH: &str =
    "/build.bazel.remote.execution.v2.ActionCache/UpdateActionResult";

/// What a worker calls: its work stream, and the CAS it reads inputs from
/// and writes outputs to.
const WORKER_PATH_PREFIXES: &[&str] = &[
    WORKER_SERVICE_PREFIX,
    "/build.bazel.remote.execution.v2.ContentAddressableStorage/",
    "/google.bytestream.ByteStream/",
];

/// How long a Keycloak token stays trusted after its signature was verified,
/// never beyond its own `exp`. Every gRPC call carries the token, and an RS256
/// verification per CAS read would dominate the latency of small blobs.
const VERIFIED_TOKEN_TTL: Duration = Duration::from_secs(300);
const VERIFIED_TOKEN_CAPACITY: u64 = 10_000;

/// Who may call the protected HTTP surfaces, from the `FERRIS_AUTH_*` and
/// `FERRIS_OIDC_*` environment.
#[derive(Debug, Clone)]
pub struct AuthConfig {
    /// When `false`, every HTTP request passes through unauthenticated.
    pub enabled: bool,
    /// When `false`, every gRPC call passes through unauthenticated.
    pub grpc_enabled: bool,
    /// The OpenID Connect issuer, exactly as its tokens carry it in `iss`;
    /// `None` when none is configured, and then no such token validates.
    pub issuer: Option<String>,
    /// Empty list accepts any `azp`; otherwise the token client must match.
    pub allowed_clients: Vec<String>,
    /// Realm role every Keycloak token must carry (`FERRIS_AUTH_REQUIRED_ROLE`);
    /// `None` accepts any user of the realm.
    pub required_role: Option<String>,
    /// Keycloak group every token must carry in its `groups` claim
    /// (`FERRIS_AUTH_REQUIRED_GROUP`), by name or full path; its subgroups count
    /// too. `None` accepts any group.
    pub required_group: Option<String>,
    /// Long-lived bearer tokens for headless clients that cannot run the
    /// Keycloak flow (e.g. the MCP client in an editor). Compared by SHA-256.
    pub static_tokens: Vec<String>,
    /// Static tokens that may do everything a Keycloak user may, but not write
    /// the Action Cache. A token also listed in `static_tokens` is read-only.
    pub readonly_tokens: Vec<String>,
    /// Bearer tokens of the workers, the only credentials that may open the
    /// worker stream. A token also listed in `static_tokens` is a worker
    /// token only.
    pub worker_tokens: Vec<String>,
    /// How credentials map to tenants; off unless configured.
    pub tenancy: TenancyConfig,
    /// Realm role that lets a Keycloak token manage agent sandboxes
    /// (`FERRIS_SANDBOX_ROLE`); `None` lets no token.
    pub sandbox_role: Option<String>,
    /// Where the issuer's tokens carry roles, groups, client and user.
    pub claims: ClaimMapping,
}

/// Where an issuer's access tokens carry what the server reads, from
/// `FERRIS_OIDC_*_CLAIM`. Each is a claim name, tried whole first and then as a
/// dotted path (`realm_access.roles`), so namespaced claims that are URLs
/// still work; the client and user names take a comma-separated list, the
/// first claim present winning. The defaults read Keycloak's tokens.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimMapping {
    /// `FERRIS_OIDC_ROLES_CLAIM`: Keycloak's realm roles; Entra's `roles`.
    pub roles: String,
    /// `FERRIS_OIDC_GROUPS_CLAIM`: `groups` in Keycloak, Okta and Entra.
    pub groups: String,
    /// `FERRIS_OIDC_CLIENT_CLAIM`: `azp`; Okta's `cid`, Entra v1's `appid`.
    pub client: Vec<String>,
    /// `FERRIS_OIDC_USERNAME_CLAIM`: `preferred_username`; the client stands in
    /// for a token without one, a service account's.
    pub user: Vec<String>,
    /// `FERRIS_OIDC_PRINCIPAL_PREFIX`: what a user's principal name starts with,
    /// `keycloak:` by default, which audit records and sandbox owners keep.
    pub principal_prefix: String,
}

impl Default for ClaimMapping {
    fn default() -> Self {
        Self {
            roles: "realm_access.roles".into(),
            groups: "groups".into(),
            client: vec!["azp".into()],
            user: vec!["preferred_username".into()],
            principal_prefix: "keycloak".into(),
        }
    }
}

impl ClaimMapping {
    fn from_env() -> Self {
        let var = rbe_core::env::non_blank;
        let default = Self::default();
        Self {
            roles: var("FERRIS_OIDC_ROLES_CLAIM").unwrap_or(default.roles),
            groups: var("FERRIS_OIDC_GROUPS_CLAIM").unwrap_or(default.groups),
            client: var("FERRIS_OIDC_CLIENT_CLAIM")
                .map(|list| comma_separated(&list))
                .unwrap_or(default.client),
            user: var("FERRIS_OIDC_USERNAME_CLAIM")
                .map(|list| comma_separated(&list))
                .unwrap_or(default.user),
            principal_prefix: var("FERRIS_OIDC_PRINCIPAL_PREFIX")
                .unwrap_or(default.principal_prefix),
        }
    }

    /// What the server reads from a validated token's claims.
    fn read(&self, raw: &serde_json::Value) -> Claims {
        let first = |names: &[String]| {
            names
                .iter()
                .find_map(|name| claim(raw, name).and_then(serde_json::Value::as_str))
                .map(str::to_string)
        };
        Claims {
            iss: raw["iss"].as_str().unwrap_or_default().to_string(),
            exp: raw["exp"].as_u64().unwrap_or_default(),
            client: first(&self.client),
            user: first(&self.user),
            roles: strings(claim(raw, &self.roles)),
            groups: strings(claim(raw, &self.groups)),
        }
    }
}

/// The claim `name` of `raw`: the key itself, or else a dotted path.
fn claim<'a>(raw: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    raw.get(name)
        .or_else(|| name.split('.').try_fold(raw, |value, key| value.get(key)))
}

/// A claim's strings: the elements of a list, or a single string.
fn strings(value: Option<&serde_json::Value>) -> Vec<String> {
    match value {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect(),
        Some(serde_json::Value::String(one)) => vec![one.clone()],
        _ => Vec::new(),
    }
}

/// The non-empty, trimmed entries of a comma-separated list.
fn comma_separated(list: &str) -> Vec<String> {
    list.split(',')
        .map(|entry| entry.trim().to_string())
        .filter(|entry| !entry.is_empty())
        .collect()
}

impl AuthConfig {
    pub fn from_env() -> Self {
        let flag = |name: &str| {
            rbe_core::env::var(name)
                .map(|v| v == "true" || v == "1")
                .unwrap_or(false)
        };
        let enabled = flag("FERRIS_AUTH_ENABLED");
        let grpc_enabled = flag("FERRIS_GRPC_AUTH_ENABLED");
        let issuer = rbe_core::oidc::issuer(|name| rbe_core::env::var(name).ok());
        if let Some(issuer) = issuer.as_ref().filter(|issuer| issuer.from_keycloak_names) {
            warn!(
                "RBE_KEYCLOAK_URL and RBE_KEYCLOAK_REALM are read as FERRIS_OIDC_ISSUER={}; set it, they stop being read in the next release",
                issuer.url
            );
        }
        let allowed_clients =
            comma_separated(&rbe_core::env::var("FERRIS_AUTH_ALLOWED_CLIENTS").unwrap_or_default());
        let non_blank = rbe_core::env::non_blank;
        let required_role = non_blank("FERRIS_AUTH_REQUIRED_ROLE");
        let required_group = non_blank("FERRIS_AUTH_REQUIRED_GROUP");
        let static_tokens =
            comma_separated(&rbe_core::env::var("FERRIS_AUTH_STATIC_TOKENS").unwrap_or_default());
        let worker_tokens =
            comma_separated(&rbe_core::env::var("FERRIS_AUTH_WORKER_TOKENS").unwrap_or_default());
        let readonly_tokens =
            comma_separated(&rbe_core::env::var("FERRIS_AUTH_READONLY_TOKENS").unwrap_or_default());
        let (tenancy, invalid) = TenancyConfig::from_env();
        if !invalid.is_empty() {
            warn!(
                "FERRIS_TENANT_GROUPS: skipping entries that are not <group>=<tenant>: {invalid:?}"
            );
        }
        Self {
            enabled,
            grpc_enabled,
            issuer: issuer.map(|issuer| issuer.url),
            allowed_clients,
            required_role,
            required_group,
            static_tokens,
            readonly_tokens,
            worker_tokens,
            tenancy,
            sandbox_role: non_blank("FERRIS_SANDBOX_ROLE"),
            claims: ClaimMapping::from_env(),
        }
    }
}

/// Why a request was refused; rendered as the body of the 401 response.
#[derive(Debug, Error)]
pub enum AuthError {
    #[error("missing bearer token")]
    MissingToken,

    #[error("invalid token: {0}")]
    InvalidToken(#[from] jsonwebtoken::errors::Error),

    #[error("token client not allowed")]
    ClientNotAllowed,

    #[error("token lacks the role {0}")]
    RoleMissing(String),

    #[error("token lacks the group {0}")]
    GroupMissing(String),

    #[error("unknown signing key")]
    UnknownKey,

    #[error("failed to fetch JWKS: {0}")]
    JwksFetch(#[from] reqwest::Error),

    #[error("invalid JWKS: {0}")]
    JwksFormat(String),

    #[error("invalid discovery document: {0}")]
    Discovery(String),

    #[error("no OIDC issuer configured (FERRIS_OIDC_ISSUER)")]
    NoIssuer,

    #[error("a {role:?} credential may not call {path}", role = .0.role, path = .1)]
    Forbidden(Principal, String),
}

fn principal_of_token(role: Role, kind: &str, token: &str, membership: Membership) -> Principal {
    let digest = Sha256::digest(token.as_bytes());
    Principal {
        role,
        name: format!("{kind}:{}", hex::encode(&digest[..4])),
        membership,
        sandboxes: false,
    }
}

fn may_call(role: Role, path: &str) -> bool {
    match role {
        Role::Client => !path.starts_with(WORKER_SERVICE_PREFIX),
        Role::Developer => {
            !path.starts_with(WORKER_SERVICE_PREFIX) && path != UPDATE_ACTION_RESULT_PATH
        }
        Role::Worker => WORKER_PATH_PREFIXES
            .iter()
            .any(|prefix| path.starts_with(prefix)),
    }
}

/// The part of an issuer's discovery document the server reads.
#[derive(Debug, Deserialize)]
struct Discovery {
    issuer: String,
    jwks_uri: String,
}

#[derive(Debug, Deserialize)]
struct Jwks {
    keys: Vec<Jwk>,
}

#[derive(Debug, Deserialize)]
struct Jwk {
    kid: Option<String>,
    kty: String,
    alg: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

/// What the server reads from a validated access token, where
/// [`ClaimMapping`] finds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Claims {
    pub iss: String,
    pub exp: u64,
    /// The client the token was issued to.
    pub client: Option<String>,
    pub user: Option<String>,
    pub roles: Vec<String>,
    /// Keycloak sends full group paths when the client scope maps them.
    pub groups: Vec<String>,
}

/// Whether claims carrying `roles` satisfy `required`; no requirement
/// admits every token.
fn role_granted(required: Option<&str>, roles: &[String]) -> bool {
    required.is_none_or(|role| roles.iter().any(|granted| granted == role))
}

/// Whether `groups` holds `required` or one of its subgroups. Keycloak sends
/// `Platform` or `/Platform` depending on the mapper's Full group path, and only
/// the subgroup a user is in, so `/Platform/ops` grants `Platform`.
fn group_granted(required: Option<&str>, groups: &[String]) -> bool {
    required.is_none_or(|group| {
        let wanted = group.trim_matches('/');
        groups.iter().any(|granted| {
            let granted = granted.trim_start_matches('/');
            granted == wanted
                || granted
                    .strip_prefix(wanted)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    })
}

#[derive(Default)]
struct JwksCache {
    by_kid: HashMap<String, Arc<DecodingKey>>,
    last_fetch: Option<Instant>,
}

impl JwksCache {
    /// The cached key for `kid`; `Err(UnknownKey)` when it is absent and the
    /// keys were fetched within [`JWKS_MIN_RETRY`]; `Ok(None)` when absent and
    /// a refetch is due.
    fn lookup(&self, kid: &str) -> Result<Option<Arc<DecodingKey>>, AuthError> {
        if let Some(key) = self.by_kid.get(kid) {
            return Ok(Some(key.clone()));
        }
        match self.last_fetch {
            Some(fetched) if fetched.elapsed() < JWKS_MIN_RETRY => Err(AuthError::UnknownKey),
            _ => Ok(None),
        }
    }
}

/// Whether a token whose authorized party is `azp` may call the server. An
/// empty allowlist admits every client, including tokens without `azp`.
fn client_allowed(allowed_clients: &[String], azp: Option<&str>) -> bool {
    allowed_clients.is_empty()
        || azp.is_some_and(|azp| allowed_clients.iter().any(|client| client == azp))
}

/// Configuration plus the issuer's signing keys, fetched lazily and cached by
/// key id.
pub struct AuthState {
    config: AuthConfig,
    /// Each static token with what it may act for.
    static_members: Vec<(String, Membership)>,
    readonly_members: Vec<(String, Membership)>,
    /// Each worker token with the tenant its worker serves, if any.
    worker_members: Vec<(String, Membership)>,
    http: reqwest::Client,
    /// The issuer's `jwks_uri`, discovered on the first key fetch; a failed
    /// discovery is tried again on the next one.
    jwks_uri: tokio::sync::OnceCell<String>,
    keys: RwLock<JwksCache>,
    /// SHA-256 of Keycloak tokens whose signature was already verified,
    /// mapped to their `exp` and principal; see [`VERIFIED_TOKEN_TTL`].
    verified: moka::future::Cache<[u8; 32], (u64, Arc<Principal>)>,
}

impl AuthState {
    pub fn new(mut config: AuthConfig) -> Self {
        let worker_tokens = config.worker_tokens.clone();
        config
            .static_tokens
            .retain(|token| !worker_tokens.contains(token));
        config
            .readonly_tokens
            .retain(|token| !worker_tokens.contains(token));
        let readonly_tokens = config.readonly_tokens.clone();
        config
            .static_tokens
            .retain(|token| !readonly_tokens.contains(token));
        let worker_members: Vec<(String, Membership)> = config
            .worker_tokens
            .iter()
            .map(|entry| {
                let (token, membership) = config.tenancy.worker_entry(entry);
                (token.to_string(), membership)
            })
            .collect();
        let static_members: Vec<(String, Membership)> = config
            .static_tokens
            .iter()
            .map(|entry| {
                let (token, membership) = config.tenancy.static_entry(entry);
                (token.to_string(), membership)
            })
            .collect();
        let readonly_members: Vec<(String, Membership)> = config
            .readonly_tokens
            .iter()
            .map(|entry| {
                let (token, membership) = config.tenancy.static_entry(entry);
                (token.to_string(), membership)
            })
            .collect();
        if config.tenancy.enabled() {
            if !config.grpc_enabled {
                warn!("Tenancy is configured but gRPC auth is off: every call acts for the shared namespace");
            }
            let tenantless = static_members
                .iter()
                .filter(|(_, membership)| *membership == Membership::Of(Vec::new()))
                .count();
            if tenantless > 0 {
                warn!(
                    "{} static token(s) name no tenant (tenant:token) and are refused on every call",
                    tenantless
                );
            }
        }
        let http = rbe_tls_roots::http_client_builder()
            .timeout(JWKS_HTTP_TIMEOUT)
            .build()
            .expect("reqwest client");
        Self {
            config,
            static_members,
            readonly_members,
            worker_members,
            http,
            jwks_uri: tokio::sync::OnceCell::new(),
            keys: RwLock::new(JwksCache::default()),
            verified: moka::future::Cache::builder()
                .max_capacity(VERIFIED_TOKEN_CAPACITY)
                .time_to_live(VERIFIED_TOKEN_TTL)
                .build(),
        }
    }

    pub fn config(&self) -> &AuthConfig {
        &self.config
    }

    pub fn from_env() -> Self {
        Self::new(AuthConfig::from_env())
    }

    /// The RS256 RSA keys of `jwks` by key id; keys without an id, of another
    /// type or algorithm, or with malformed components are skipped.
    fn parse_jwks(jwks: &Jwks) -> HashMap<String, Arc<DecodingKey>> {
        let mut by_kid = HashMap::new();
        for key in &jwks.keys {
            let (Some(kid), Some(n), Some(e)) = (&key.kid, &key.n, &key.e) else {
                continue;
            };
            if key.kty != "RSA" {
                continue;
            }
            if let Some(alg) = &key.alg {
                if alg != "RS256" {
                    continue;
                }
            }
            if let Ok(decoding_key) = DecodingKey::from_rsa_components(n, e) {
                by_kid.insert(kid.clone(), Arc::new(decoding_key));
            }
        }
        by_kid
    }

    /// The signing key for `kid`, refetching the JWKS when the key is not
    /// cached. The lookup is repeated under the write lock, so concurrent
    /// requests for the same new key trigger a single fetch.
    async fn decoding_key(&self, kid: &str) -> Result<Arc<DecodingKey>, AuthError> {
        if let Some(key) = self.keys.read().await.lookup(kid)? {
            return Ok(key);
        }

        let mut cache = self.keys.write().await;
        if let Some(key) = cache.lookup(kid)? {
            return Ok(key);
        }

        let jwks_uri = self.jwks_uri().await?;
        let body = self.http.get(jwks_uri).send().await?.text().await?;
        let jwks: Jwks =
            serde_json::from_str(&body).map_err(|e| AuthError::JwksFormat(e.to_string()))?;
        cache.by_kid = Self::parse_jwks(&jwks);
        cache.last_fetch = Some(Instant::now());
        cache.by_kid.get(kid).cloned().ok_or(AuthError::UnknownKey)
    }

    /// The `jwks_uri` of the issuer's discovery document, whose `issuer` must
    /// be the configured one (OpenID Connect Discovery 1.0, section 4.3).
    async fn jwks_uri(&self) -> Result<&str, AuthError> {
        let issuer = self.config.issuer.as_deref().ok_or(AuthError::NoIssuer)?;
        self.jwks_uri
            .get_or_try_init(|| async {
                let body = self
                    .http
                    .get(rbe_core::oidc::discovery_url(issuer))
                    .send()
                    .await?
                    .error_for_status()?
                    .text()
                    .await?;
                let discovery: Discovery =
                    serde_json::from_str(&body).map_err(|e| AuthError::Discovery(e.to_string()))?;
                if discovery.issuer != issuer {
                    return Err(AuthError::Discovery(format!(
                        "it names the issuer {}, not {issuer}",
                        discovery.issuer
                    )));
                }
                Ok(discovery.jwks_uri)
            })
            .await
            .map(String::as_str)
    }

    /// Validates an RS256 access token: signature against the issuer's keys,
    /// expiry, issuer, and the `azp` claim against the client allowlist.
    ///
    /// Audience is not checked: Keycloak access tokens carry `aud="account"`,
    /// and the calling client is identified by `azp` instead.
    pub async fn validate(&self, token: &str) -> Result<Claims, AuthError> {
        let Some(issuer) = self.config.issuer.clone() else {
            return Err(AuthError::NoIssuer);
        };
        let header = decode_header(token)?;
        if header.alg != Algorithm::RS256 {
            return Err(AuthError::InvalidToken(
                jsonwebtoken::errors::ErrorKind::InvalidAlgorithm.into(),
            ));
        }
        let kid = header.kid.ok_or(AuthError::UnknownKey)?;
        let key = self.decoding_key(&kid).await?;

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[issuer]);
        validation.validate_aud = false;
        let raw = decode::<serde_json::Value>(token, &key, &validation)?.claims;
        let claims = self.config.claims.read(&raw);

        if !client_allowed(&self.config.allowed_clients, claims.client.as_deref()) {
            return Err(AuthError::ClientNotAllowed);
        }
        let required_role = self.config.required_role.as_deref();
        if !role_granted(required_role, &claims.roles) {
            return Err(AuthError::RoleMissing(
                required_role.unwrap_or_default().to_string(),
            ));
        }
        let required_group = self.config.required_group.as_deref();
        if !group_granted(required_group, &claims.groups) {
            return Err(AuthError::GroupMissing(
                required_group.unwrap_or_default().to_string(),
            ));
        }
        Ok(claims)
    }

    /// The role `token` grants: [`Role::Worker`] for a worker token,
    /// [`Role::Developer`] for a read-only static token, [`Role::Client`] for
    /// any other static token, [`Role::Developer`] for a Keycloak access token
    /// that [`validate`] accepts. A Keycloak token
    /// is verified once and then trusted until the earlier of its `exp` and
    /// [`VERIFIED_TOKEN_TTL`].
    ///
    /// [`validate`]: AuthState::validate
    pub async fn authorize(&self, token: &str) -> Result<Principal, AuthError> {
        if let Some(membership) = member_of(&self.worker_members, token) {
            return Ok(principal_of_token(
                Role::Worker,
                "worker",
                token,
                membership,
            ));
        }
        if let Some(membership) = member_of(&self.readonly_members, token) {
            return Ok(principal_of_token(
                Role::Developer,
                "readonly",
                token,
                membership,
            ));
        }
        if let Some(membership) = self.static_membership(token) {
            return Ok(principal_of_token(
                Role::Client,
                "static",
                token,
                membership,
            ));
        }
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        if let Some((exp, principal)) = self.verified.get(&digest).await {
            if exp > unix_now() {
                return Ok((*principal).clone());
            }
            self.verified.invalidate(&digest).await;
        }
        let claims = self.validate(token).await?;
        let membership = self
            .config
            .tenancy
            .membership_of_user(&claims.groups, &claims.roles);
        let user = claims
            .user
            .or(claims.client)
            .unwrap_or_else(|| "unknown".to_string());
        let sandboxes = self
            .config
            .sandbox_role
            .as_deref()
            .is_some_and(|role| claims.roles.iter().any(|granted| granted == role));
        let principal = Principal {
            role: Role::Developer,
            name: format!("{}:{user}", self.config.claims.principal_prefix),
            membership,
            sandboxes,
        };
        self.verified
            .insert(digest, (claims.exp, Arc::new(principal.clone())))
            .await;
        Ok(principal)
    }

    /// What the static token `token` may act for; `None` when it is not one.
    fn static_membership(&self, token: &str) -> Option<Membership> {
        member_of(&self.static_members, token)
    }

    /// Enforces [`AuthConfig::grpc_enabled`] on one gRPC call to `path`:
    /// open paths and a disabled configuration pass, anything else needs an
    /// `authorization: Bearer` credential that [`authorize`] accepts with a
    /// [`Role`] that may call `path`. The caller's [`Principal`], when a
    /// credential was checked.
    ///
    /// [`authorize`]: AuthState::authorize
    async fn authorize_grpc(
        &self,
        path: &str,
        headers: &HeaderMap,
    ) -> Result<Option<Principal>, AuthError> {
        if !self.config.grpc_enabled
            || GRPC_OPEN_PATH_PREFIXES
                .iter()
                .any(|prefix| path.starts_with(prefix))
        {
            return Ok(None);
        }
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .ok_or(AuthError::MissingToken)?;
        let principal = self.authorize(token).await?;
        if !may_call(principal.role, path) {
            return Err(AuthError::Forbidden(principal, path.to_string()));
        }
        Ok(Some(principal))
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Tower layer applying [`GrpcAuthService`] to every service of the gRPC
/// server.
#[derive(Clone)]
pub struct GrpcAuthLayer {
    state: Arc<AuthState>,
}

impl GrpcAuthLayer {
    pub fn new(state: Arc<AuthState>) -> Self {
        Self { state }
    }
}

impl<S> tower::Layer<S> for GrpcAuthLayer {
    type Service = GrpcAuthService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        GrpcAuthService {
            inner,
            state: self.state.clone(),
        }
    }
}

/// Answers a gRPC call that lacks an accepted credential with
/// `UNAUTHENTICATED`, and one whose credential may not call it with
/// `PERMISSION_DENIED`, as a trailers-only response, before it reaches a
/// service, and records the refusal in the audit trail. Every other call is
/// forwarded with its [`Principal`] in the request extensions.
#[derive(Clone)]
pub struct GrpcAuthService<S> {
    inner: S,
    state: Arc<AuthState>,
}

impl<S> tower::Service<axum::http::Request<BoxBody>> for GrpcAuthService<S>
where
    S: tower::Service<axum::http::Request<BoxBody>, Response = axum::http::Response<BoxBody>>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = axum::http::Response<BoxBody>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: axum::http::Request<BoxBody>) -> Self::Future {
        let ready = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, ready);
        let state = self.state.clone();
        Box::pin(async move {
            match state
                .authorize_grpc(request.uri().path(), request.headers())
                .await
            {
                Ok(Some(principal)) => {
                    request.extensions_mut().insert(principal);
                }
                Ok(None) => {}
                Err(e) => {
                    let principal = match &e {
                        AuthError::Forbidden(principal, _) => principal.name.as_str(),
                        _ => "unauthenticated",
                    };
                    info!(
                        target: audit::TARGET,
                        event = "grpc_denied",
                        principal,
                        path = request.uri().path(),
                        peer = %audit::peer(request.extensions()),
                        reason = %e,
                    );
                    let status = match e {
                        AuthError::Forbidden(..) => tonic::Status::permission_denied(e.to_string()),
                        _ => tonic::Status::unauthenticated(e.to_string()),
                    };
                    return Ok(status.into_http());
                }
            }
            inner.call(request).await
        })
    }
}

/// Whether `path` belongs to a protected surface: the REST API and MCP.
fn needs_auth(path: &str) -> bool {
    path.starts_with("/api/") || path == "/api" || path.starts_with("/mcp")
}

/// The membership of `token` among `members`, or `None` when it is not one
/// of them.
///
/// Tokens are compared by SHA-256 digest: every comparison runs over the
/// same fixed length regardless of how much of the plaintext matches.
fn member_of(members: &[(String, Membership)], token: &str) -> Option<Membership> {
    let presented = Sha256::digest(token.as_bytes());
    members
        .iter()
        .find(|(configured, _)| Sha256::digest(configured.as_bytes())[..] == presented[..])
        .map(|(_, membership)| membership.clone())
}

/// The bearer token of a request: the `Authorization: Bearer` header, or the
/// `token` query parameter, which browser WebSocket handshakes use because
/// they cannot set headers.
fn presented_token(req: &Request) -> Result<&str, AuthError> {
    let from_header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    if let Some(token) = from_header {
        return Ok(token);
    }
    let query = req.uri().query().ok_or(AuthError::MissingToken)?;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("token="))
        .ok_or(AuthError::MissingToken)
}

/// Axum middleware enforcing [`AuthConfig`] on the protected paths: a static
/// token or a valid Keycloak access token is required, anything else gets a
/// `401` with a `WWW-Authenticate: Bearer` challenge. The caller's
/// [`Principal`] goes into the request extensions; worker tokens are refused.
pub async fn auth_middleware(
    State(state): State<Arc<AuthState>>,
    mut req: Request,
    next: Next,
) -> Response {
    if !state.config.enabled || !needs_auth(req.uri().path()) {
        return next.run(req).await;
    }

    let token = match presented_token(&req) {
        Ok(token) => token.to_string(),
        Err(e) => return unauthorized(e),
    };

    match state.authorize(&token).await {
        Ok(principal) if principal.role == Role::Worker => {
            let path = req.uri().path().to_string();
            unauthorized(AuthError::Forbidden(principal, path))
        }
        Ok(principal) => {
            debug!("authorized {} for {}", principal.name, req.uri().path());
            req.extensions_mut().insert(principal);
            next.run(req).await
        }
        Err(e) => unauthorized(e),
    }
}

fn unauthorized(error: AuthError) -> Response {
    debug!("request rejected: {}", error);
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer realm=\"ferris-rbe\"")],
        error.to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request as HttpRequest, routing::get, Router};
    use tower::ServiceExt;

    const SAMPLE_JWKS: &str = r#"{
        "keys": [
            {
                "kid": "rsa-key-1",
                "kty": "RSA",
                "alg": "RS256",
                "use": "sig",
                "n": "oahUIoWw0K0usKNu_O6JuOW77y8fV3d6Va2XYf8WlCUQ",
                "e": "AQAB"
            },
            {
                "kid": "ec-key",
                "kty": "EC",
                "alg": "ES256",
                "crv": "P-256",
                "x": "MKBCTNIcKUSDii11ySs3526iDZ8AiTo7Tu6KPAqv7D4",
                "y": "4Etl6SRW2YiLUrN5vfvVHuhp7x8PxltmWWlbbM4IFyM"
            },
            {
                "kty": "RSA",
                "n": "no-kid-key",
                "e": "AQAB"
            }
        ]
    }"#;

    #[test]
    fn jwks_parsing_keeps_only_rs256_keys_with_kid() {
        let jwks: Jwks = serde_json::from_str(SAMPLE_JWKS).unwrap();
        let by_kid = AuthState::parse_jwks(&jwks);
        assert_eq!(by_kid.len(), 1);
        assert!(by_kid.contains_key("rsa-key-1"));
    }

    #[test]
    fn only_api_and_mcp_paths_require_authentication() {
        for path in ["/api/stats", "/api/builds/abc", "/api", "/mcp", "/mcp/x"] {
            assert!(needs_auth(path), "{path}");
        }
        for path in [
            "/healthz",
            "/readyz",
            "/metrics",
            "/",
            "/builds",
            "/proxy/github.com/foo",
            "/apihealth",
        ] {
            assert!(!needs_auth(path), "{path}");
        }
    }

    #[test]
    fn azp_must_be_in_the_allowlist_unless_it_is_empty() {
        let allowed = vec!["rbe-cli".to_string()];
        assert!(client_allowed(&allowed, Some("rbe-cli")));
        assert!(!client_allowed(&allowed, Some("other-client")));
        assert!(!client_allowed(&allowed, None));

        assert!(client_allowed(&[], Some("anything")));
        assert!(client_allowed(&[], None));
    }

    #[test]
    fn a_required_role_must_be_among_the_realm_roles() {
        let roles = vec!["offline_access".to_string(), "ferrisrbe-user".to_string()];
        assert!(role_granted(Some("ferrisrbe-user"), &roles));
        assert!(!role_granted(
            Some("ferrisrbe-user"),
            &["offline_access".to_string()]
        ));
        assert!(!role_granted(Some("ferrisrbe-user"), &[]));
        assert!(role_granted(None, &[]));
    }

    #[test]
    fn a_required_group_matches_its_name_path_or_subgroups() {
        let groups = |names: &[&str]| names.iter().map(|g| g.to_string()).collect::<Vec<_>>();
        assert!(group_granted(Some("Platform"), &groups(&["/Platform"])));
        assert!(group_granted(Some("Platform"), &groups(&["Platform"])));
        assert!(group_granted(
            Some("/Platform"),
            &groups(&["/Platform/ops"])
        ));
        assert!(!group_granted(
            Some("Platform"),
            &groups(&["/Platform Tech"])
        ));
        assert!(!group_granted(Some("Platform"), &groups(&["/PlatformX"])));
        assert!(!group_granted(
            Some("Platform"),
            &groups(&["/tenants/Platform"])
        ));
        assert!(!group_granted(Some("Platform"), &[]));
        assert!(group_granted(None, &[]));
    }

    #[test]
    fn realm_roles_are_read_from_keycloak_claims_and_default_to_none() {
        let mapping = ClaimMapping::default();
        let with_roles = mapping.read(&serde_json::json!(
            {"iss":"i","exp":1,"realm_access":{"roles":["ferrisrbe-user"]}}
        ));
        assert_eq!(with_roles.roles, vec!["ferrisrbe-user"]);
        let without = mapping.read(&serde_json::json!({"iss":"i","exp":1}));
        assert!(without.roles.is_empty());
    }

    #[test]
    fn a_keycloak_token_reads_as_it_always_did() {
        let claims = ClaimMapping::default().read(&serde_json::json!({
            "iss": "https://kc/realms/acme", "exp": 9, "azp": "acme-cli",
            "preferred_username": "ana", "realm_access": {"roles": ["ferris-sandbox"]},
            "groups": ["/Platform", "/tenants/acme"],
        }));
        assert_eq!(
            claims,
            Claims {
                iss: "https://kc/realms/acme".into(),
                exp: 9,
                client: Some("acme-cli".into()),
                user: Some("ana".into()),
                roles: vec!["ferris-sandbox".into()],
                groups: vec!["/Platform".into(), "/tenants/acme".into()],
            }
        );
    }

    #[test]
    fn okta_and_entra_tokens_read_through_their_mapping() {
        let okta = ClaimMapping {
            roles: "groups".into(),
            client: vec!["cid".into()],
            user: vec!["email".into(), "sub".into()],
            principal_prefix: "okta".into(),
            ..ClaimMapping::default()
        };
        let claims = okta.read(&serde_json::json!({
            "iss": "https://acme.okta.com/oauth2/default", "exp": 9, "cid": "0oa1",
            "sub": "00u1", "groups": ["ferris-users", "acme"],
        }));
        assert_eq!(claims.client.as_deref(), Some("0oa1"));
        assert_eq!(claims.user.as_deref(), Some("00u1"));
        assert_eq!(claims.roles, ["ferris-users", "acme"]);

        let entra = ClaimMapping {
            roles: "roles".into(),
            client: vec!["azp".into(), "appid".into()],
            user: vec!["preferred_username".into()],
            principal_prefix: "entra".into(),
            ..ClaimMapping::default()
        };
        let v1 = entra.read(&serde_json::json!({
            "iss": "https://sts.windows.net/t/", "exp": 9, "appid": "a1",
            "roles": "Ferris.User", "groups": ["5f0c-guid"],
        }));
        assert_eq!(v1.client.as_deref(), Some("a1"));
        assert_eq!(v1.roles, ["Ferris.User"]);
        assert_eq!(v1.groups, ["5f0c-guid"]);
        assert_eq!(v1.user, None);
    }

    #[test]
    fn a_namespaced_claim_is_read_whole_before_as_a_path() {
        let mapping = ClaimMapping {
            roles: "https://ferris.example.com/roles".into(),
            ..ClaimMapping::default()
        };
        let claims = mapping.read(&serde_json::json!({
            "https://ferris.example.com/roles": ["admin"],
        }));
        assert_eq!(claims.roles, ["admin"]);
    }

    #[test]
    fn comma_separated_lists_drop_blank_entries() {
        assert_eq!(
            comma_separated(" rbe-cli, ,ferris-rbe-ui ,"),
            vec!["rbe-cli".to_string(), "ferris-rbe-ui".to_string()]
        );
        assert!(comma_separated("").is_empty());
    }

    #[tokio::test]
    async fn without_a_realm_only_static_tokens_pass() {
        let state = AuthState::new(AuthConfig {
            enabled: true,
            grpc_enabled: true,
            issuer: None,
            allowed_clients: vec![],
            required_role: None,
            required_group: None,
            static_tokens: vec!["s3cret".to_string()],
            readonly_tokens: vec![],
            worker_tokens: vec![],
            tenancy: TenancyConfig::default(),
            sandbox_role: None,
            claims: ClaimMapping::default(),
        });
        assert!(state.authorize("s3cret").await.is_ok());
        assert!(matches!(
            state.authorize("header.payload.signature").await,
            Err(AuthError::NoIssuer)
        ));
    }

    #[tokio::test]
    async fn disabled_auth_passes_everything_through() {
        let state = Arc::new(AuthState::new(AuthConfig {
            enabled: false,
            grpc_enabled: false,
            issuer: Some("https://keycloak.example.com/realms/ferris".to_string()),
            allowed_clients: vec!["rbe-cli".to_string()],
            required_role: None,
            required_group: None,
            static_tokens: vec![],
            readonly_tokens: vec![],
            worker_tokens: vec![],
            tenancy: TenancyConfig::default(),
            sandbox_role: None,
            claims: ClaimMapping::default(),
        }));
        let app = Router::new()
            .route("/api/stats", get(|| async { "stats" }))
            .layer(axum::middleware::from_fn_with_state(state, auth_middleware));

        let response = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/stats")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn enabled_auth_rejects_api_but_not_probes() {
        let state = Arc::new(AuthState::new(AuthConfig {
            enabled: true,
            grpc_enabled: false,
            issuer: Some("https://keycloak.example.com/realms/ferris".to_string()),
            allowed_clients: vec!["rbe-cli".to_string()],
            required_role: None,
            required_group: None,
            static_tokens: vec![],
            readonly_tokens: vec![],
            worker_tokens: vec![],
            tenancy: TenancyConfig::default(),
            sandbox_role: None,
            claims: ClaimMapping::default(),
        }));
        let app = Router::new()
            .route("/api/stats", get(|| async { "stats" }))
            .route("/healthz", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(state, auth_middleware));

        let response = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/stats")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = app
            .oneshot(
                HttpRequest::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn static_token_authorizes_headless_clients() {
        let state = Arc::new(AuthState::new(AuthConfig {
            enabled: true,
            grpc_enabled: false,
            issuer: Some("https://keycloak.example.com/realms/ferris".to_string()),
            allowed_clients: vec!["rbe-cli".to_string()],
            required_role: None,
            required_group: None,
            static_tokens: vec!["opaque-machine-token".to_string()],
            readonly_tokens: vec![],
            worker_tokens: vec![],
            tenancy: TenancyConfig::default(),
            sandbox_role: None,
            claims: ClaimMapping::default(),
        }));
        let app = Router::new()
            .route("/api/stats", get(|| async { "stats" }))
            .layer(axum::middleware::from_fn_with_state(state, auth_middleware));

        let authorized = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/stats")
                    .header(header::AUTHORIZATION, "Bearer opaque-machine-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(authorized.status(), StatusCode::OK);

        let rejected = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/stats")
                    .header(header::AUTHORIZATION, "Bearer opaque-machine-tokfn")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);

        let via_query = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/stats?token=opaque-machine-token")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(via_query.status(), StatusCode::OK);
    }

    fn with_issuer(issuer: Option<String>) -> AuthState {
        AuthState::new(AuthConfig {
            enabled: true,
            grpc_enabled: true,
            issuer,
            allowed_clients: vec![],
            required_role: None,
            required_group: None,
            static_tokens: vec![],
            readonly_tokens: vec![],
            worker_tokens: vec![],
            tenancy: TenancyConfig::default(),
            sandbox_role: None,
            claims: ClaimMapping::default(),
        })
    }

    /// An issuer at `/oidc` whose discovery document names `named` as the
    /// issuer; the URL of the served one.
    async fn serve_discovery(named: impl Fn(&str) -> String + Send + Sync + 'static) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let issuer = format!("{base}/oidc");
        let document = serde_json::json!({
            "issuer": named(&issuer),
            "jwks_uri": format!("{base}/oidc/keys"),
        });
        let app = Router::new().route(
            "/oidc/.well-known/openid-configuration",
            get(move || {
                let document = document.clone();
                async move { axum::Json(document) }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        issuer
    }

    #[tokio::test]
    async fn the_keys_are_where_the_issuers_discovery_document_says() {
        let issuer = serve_discovery(|issuer| issuer.to_string()).await;
        let state = with_issuer(Some(issuer.clone()));
        assert_eq!(state.jwks_uri().await.unwrap(), format!("{issuer}/keys"));

        let trailing = with_issuer(Some(format!("{issuer}/")));
        assert!(matches!(
            trailing.jwks_uri().await,
            Err(AuthError::Discovery(_))
        ));
    }

    #[tokio::test]
    async fn a_discovery_document_of_another_issuer_is_refused() {
        let issuer = serve_discovery(|_| "https://evil.example.com".to_string()).await;
        let error = with_issuer(Some(issuer)).jwks_uri().await.unwrap_err();
        assert!(error.to_string().contains("evil.example.com"), "{error}");
        assert!(matches!(
            with_issuer(None).jwks_uri().await,
            Err(AuthError::NoIssuer)
        ));
    }

    /// A throwaway RSA key made for these tests alone, and its public half
    /// as a JWK modulus.
    const TEST_KEY: &str = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEAzuvhnSpbFsCGQW7YoPP/UZ9MDj7K4tYhnza4Xzqs/RpuThtC\nGULbWvGX1duOsW4o+mWr/W7i3Le+p8g3sEvx8W2FMQYKVJUUt18i8qv+pkuZ0Yk6\nallXlDLvDppRQuT/OD+QhKTeAvo5nYnmGlNYE7cG+sTHIROSJqyR812/bl9gSnrJ\nKnIvYdW1KZkWnkt5SlAqsgJD4dEKhiNnEy2L61yRp1MXfKzTcghGdHM9BicEuuqk\nDvicPER+t/TbeCIXpyAJjTq0MxuChTNtIDlR2Rs0ZWGJfJJI+KIMRkZnZ7Imvky4\nnoxXZXQO/TIKsKyx134AuS4hd6YhHLPoVwairQIDAQABAoIBAQDLLuJmsq2pJLlw\nTQkY2x7tpi9Hma8dmMiBD3lxwSsWibqgpbF9HqJIpgzDKYnvfk1suyNsg1LvCtqC\n5F6SlbBosnNkFRtVvOIPwbKOegdegcPz9f1PapVN58nIHA4JUtWuBPTC2yVJ5S1o\nHX2+gfJtwX5wBYPHXfFYWoIiZ/7Ov8LBfEq4oUJGY1HvO6Lxt1RnmeglaHBjt4sU\nfKYh7tV4vMu/Vtx5/DTn2gko3ZlgBpqSfzie/kyWw47SMgpO9lzZ/HQUwiqLpAqt\nPAbDUchb8w/GuDuRxAQySgkeIQMQxLi4LRWhIv2cloxaqQM49N7ZUuNk3qZAsaXU\n8BmeX0DhAoGBAOlEcv1yxk/4esPdmasQShYq9fWH0fiODnJtGhzQYg6VQ2Sbp4bj\njXHSl0O+SCCWVc7O1X0anlriOfh2HYO1cF5d+WlPsM9Hz0cNngGSvKKbp4GZjTaF\npCQaIQ/u60gU/QMCkmXVeVPvxqkG9FBnqSVsAeYYycuLfpVpHn1f1C61AoGBAOMW\nJ0DhKqVWV3v+YCZf91ysn7mqKx2ZSfXXM1PmwzvHlVVNkXo66VcATKi3ZAAWLwbb\nfa/m/JHW63QXIySI+VJVC0fOq08G0tg0nDoCMXLj1igN6Ky3sFAuWLbWADscVhkM\ndJGjTNXpnwaaXtFQduKYhHeOEJnauyEsuk3dPqcZAoGAM0PSzbaitMKUIGWcNwce\ncR7B7VMLJ0f5DtbBbWGymyfcpsi6mZ9632/7xGyWJ2tCsm+sZZErCig7u0oiFGcU\nqfiXLrjPz84lVKU+e3QHNulkd8wKR9g5CaIgcAL+/Fl4fWfcSrsOrg69JzqbCOyv\nNMU26Z27A5vFlwqCI+WimR0CgYA601VN0EZs2CYHf8jGiBubDTi/Lt7GZxwqrBmm\nxWOTy8racyKZaENj/zbcic1E3HpIK3mupIaO/P63bvryju0PL+qhKl9kNF9QFKjX\nuhO3MGActiWtAFSTIL5odp1OsrN2/6v+wi+4RjGk0z52uIJjhqDiG5IfWPMaz+xf\nGU4OmQKBgQDLSsYoFMrsTd5fmak2Y/8R/Q6MkE1Yf6HAJSK0j5eNglcGx1qg+wE4\nTQ96NZXOLfSqO2iQc81VBqORo5KICpfJBOqKHQKma730CLIZJh5NMSsXwP6WNfmC\nkKUyE0q8BILjt7yaJXHzlsHGYaMHU4HEVPUefAFF8/6A/9PVEboslg==\n-----END RSA PRIVATE KEY-----";
    const TEST_KEY_MODULUS: &str = "zuvhnSpbFsCGQW7YoPP_UZ9MDj7K4tYhnza4Xzqs_RpuThtCGULbWvGX1duOsW4o-mWr_W7i3Le-p8g3sEvx8W2FMQYKVJUUt18i8qv-pkuZ0Yk6allXlDLvDppRQuT_OD-QhKTeAvo5nYnmGlNYE7cG-sTHIROSJqyR812_bl9gSnrJKnIvYdW1KZkWnkt5SlAqsgJD4dEKhiNnEy2L61yRp1MXfKzTcghGdHM9BicEuuqkDvicPER-t_TbeCIXpyAJjTq0MxuChTNtIDlR2Rs0ZWGJfJJI-KIMRkZnZ7Imvky4noxXZXQO_TIKsKyx134AuS4hd6YhHLPoVwairQ";

    /// An issuer at `/oidc` that publishes [`TEST_KEY`] under the id `test`.
    async fn serve_issuer() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}/oidc", listener.local_addr().unwrap());
        let document = serde_json::json!({
            "issuer": issuer,
            "jwks_uri": format!("{issuer}/keys"),
        });
        let keys = serde_json::json!({"keys": [{
            "kid": "test", "kty": "RSA", "alg": "RS256", "use": "sig",
            "n": TEST_KEY_MODULUS, "e": "AQAB",
        }]});
        let app = Router::new()
            .route(
                "/oidc/.well-known/openid-configuration",
                get(move || {
                    let document = document.clone();
                    async move { axum::Json(document) }
                }),
            )
            .route(
                "/oidc/keys",
                get(move || {
                    let keys = keys.clone();
                    async move { axum::Json(keys) }
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        issuer
    }

    fn signed(claims: serde_json::Value) -> String {
        let mut header = jsonwebtoken::Header::new(Algorithm::RS256);
        header.kid = Some("test".into());
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(TEST_KEY.as_bytes()).unwrap();
        jsonwebtoken::encode(&header, &claims, &key).unwrap()
    }

    #[tokio::test]
    async fn a_token_of_the_discovered_issuer_validates_and_one_of_another_does_not() {
        let issuer = serve_issuer().await;
        let state = with_issuer(Some(issuer.clone()));
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 600;
        let claims = state
            .validate(&signed(serde_json::json!({
                "iss": issuer, "exp": exp, "azp": "ferris-rbe-ui",
                "preferred_username": "ana", "groups": ["/Platform"],
            })))
            .await
            .unwrap();
        assert_eq!(claims.user.as_deref(), Some("ana"));
        assert!(state
            .validate(&signed(serde_json::json!({
                "iss": "https://another.example.com", "exp": exp,
            })))
            .await
            .is_err());
    }

    fn grpc_state(grpc_enabled: bool) -> Arc<AuthState> {
        Arc::new(AuthState::new(AuthConfig {
            enabled: false,
            grpc_enabled,
            issuer: Some("http://127.0.0.1:9/realms/ferris".to_string()),
            allowed_clients: vec!["rbe-cli".to_string()],
            required_role: None,
            required_group: None,
            static_tokens: vec![
                "ci-machine-token".to_string(),
                "also-a-worker-token".to_string(),
                "also-read-only-token".to_string(),
            ],
            readonly_tokens: vec![
                "sandbox-token".to_string(),
                "also-read-only-token".to_string(),
            ],
            worker_tokens: vec![
                "worker-token".to_string(),
                "also-a-worker-token".to_string(),
            ],
            tenancy: TenancyConfig::default(),
            sandbox_role: None,
            claims: ClaimMapping::default(),
        }))
    }

    /// A gRPC client of `state` in front of a service that always answers
    /// `200` with an empty body; returns the `grpc-status` of the reply, or
    /// `None` when the call reached the service.
    async fn grpc_status_of(
        state: Arc<AuthState>,
        path: &str,
        authorization: Option<&str>,
    ) -> Option<String> {
        use tower::{Layer as _, Service as _};
        let backend = tower::service_fn(|_: axum::http::Request<BoxBody>| async {
            Ok::<_, std::convert::Infallible>(axum::http::Response::new(tonic::body::empty_body()))
        });
        let mut service = GrpcAuthLayer::new(state).layer(backend);
        let mut request = axum::http::Request::builder().uri(path);
        if let Some(value) = authorization {
            request = request.header(header::AUTHORIZATION, value);
        }
        let response = service
            .call(request.body(tonic::body::empty_body()).unwrap())
            .await
            .unwrap();
        response
            .headers()
            .get("grpc-status")
            .map(|v| v.to_str().unwrap().to_string())
    }

    const CAS_PATH: &str =
        "/build.bazel.remote.execution.v2.ContentAddressableStorage/FindMissingBlobs";

    #[tokio::test]
    async fn grpc_calls_pass_while_grpc_auth_is_disabled() {
        assert_eq!(
            grpc_status_of(grpc_state(false), CAS_PATH, None).await,
            None
        );
    }

    #[tokio::test]
    async fn grpc_calls_without_a_credential_are_unauthenticated() {
        let unauthenticated = Some((tonic::Code::Unauthenticated as i32).to_string());
        assert_eq!(
            grpc_status_of(grpc_state(true), CAS_PATH, None).await,
            unauthenticated
        );
        assert_eq!(
            grpc_status_of(grpc_state(true), CAS_PATH, Some("Basic abc")).await,
            unauthenticated,
            "only bearer credentials are accepted"
        );
        assert_eq!(
            grpc_status_of(grpc_state(true), CAS_PATH, Some("Bearer not-a-jwt")).await,
            unauthenticated
        );
    }

    #[tokio::test]
    async fn grpc_static_token_reaches_the_service() {
        assert_eq!(
            grpc_status_of(grpc_state(true), CAS_PATH, Some("Bearer ci-machine-token")).await,
            None
        );
    }

    const WORKER_PATH: &str = "/ferris.rbe.worker.WorkerService/StreamWork";
    const ACTION_CACHE_PATH: &str =
        "/build.bazel.remote.execution.v2.ActionCache/UpdateActionResult";

    #[tokio::test]
    async fn keycloak_users_read_but_do_not_write_the_action_cache() {
        let state = grpc_state(true);
        let digest: [u8; 32] = Sha256::digest(b"laptop-jwt").into();
        state
            .verified
            .insert(
                digest,
                (unix_now() + 60, Arc::new(developer("laptop-user"))),
            )
            .await;
        let denied = Some((tonic::Code::PermissionDenied as i32).to_string());

        assert_eq!(
            grpc_status_of(state.clone(), ACTION_CACHE_PATH, Some("Bearer laptop-jwt")).await,
            denied
        );
        for path in [
            "/build.bazel.remote.execution.v2.ActionCache/GetActionResult",
            CAS_PATH,
            "/build.bazel.remote.execution.v2.Execution/Execute",
        ] {
            assert_eq!(
                grpc_status_of(state.clone(), path, Some("Bearer laptop-jwt")).await,
                None,
                "{path}"
            );
        }
        assert_eq!(
            grpc_status_of(state, WORKER_PATH, Some("Bearer laptop-jwt")).await,
            denied
        );
    }

    #[tokio::test]
    async fn static_tokens_write_the_action_cache() {
        assert_eq!(
            grpc_status_of(
                grpc_state(true),
                ACTION_CACHE_PATH,
                Some("Bearer ci-machine-token")
            )
            .await,
            None
        );
    }

    #[tokio::test]
    async fn only_worker_tokens_open_the_worker_stream() {
        let denied = Some((tonic::Code::PermissionDenied as i32).to_string());
        assert_eq!(
            grpc_status_of(grpc_state(true), WORKER_PATH, Some("Bearer worker-token")).await,
            None
        );
        assert_eq!(
            grpc_status_of(
                grpc_state(true),
                WORKER_PATH,
                Some("Bearer ci-machine-token")
            )
            .await,
            denied
        );
    }

    #[tokio::test]
    async fn worker_tokens_reach_only_the_cas_besides_their_stream() {
        let denied = Some((tonic::Code::PermissionDenied as i32).to_string());
        for path in [CAS_PATH, "/google.bytestream.ByteStream/Read"] {
            assert_eq!(
                grpc_status_of(grpc_state(true), path, Some("Bearer worker-token")).await,
                None,
                "{path}"
            );
        }
        for path in [
            ACTION_CACHE_PATH,
            "/build.bazel.remote.execution.v2.Execution/Execute",
            "/google.devtools.build.v1.PublishBuildEvent/PublishBuildToolEventStream",
        ] {
            assert_eq!(
                grpc_status_of(grpc_state(true), path, Some("Bearer worker-token")).await,
                denied,
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn read_only_tokens_cannot_write_the_action_cache() {
        let denied = Some((tonic::Code::PermissionDenied as i32).to_string());
        for token in ["Bearer sandbox-token", "Bearer also-read-only-token"] {
            assert_eq!(
                grpc_status_of(grpc_state(true), ACTION_CACHE_PATH, Some(token)).await,
                denied,
                "{token} wrote the Action Cache"
            );
            assert_eq!(
                grpc_status_of(grpc_state(true), CAS_PATH, Some(token)).await,
                None,
                "{token} cannot reach the CAS"
            );
        }
        let state = grpc_state(true);
        assert_eq!(
            state.authorize("also-read-only-token").await.unwrap().role,
            Role::Developer
        );
        assert!(member_of(&state.static_members, "also-read-only-token").is_none());
    }

    #[tokio::test]
    async fn a_token_listed_as_both_static_and_worker_is_a_worker_token() {
        let state = grpc_state(true);
        assert_eq!(
            state.authorize("also-a-worker-token").await.unwrap().role,
            Role::Worker
        );
        assert!(member_of(&state.static_members, "also-a-worker-token").is_none());
    }

    #[tokio::test]
    async fn grpc_health_checks_need_no_credential() {
        for path in ["/grpc.health.v1.Health/Check", "/AWS.ALB/healthcheck"] {
            assert_eq!(
                grpc_status_of(grpc_state(true), path, None).await,
                None,
                "{path}"
            );
        }
    }

    fn tenancy_state() -> Arc<AuthState> {
        Arc::new(AuthState::new(AuthConfig {
            enabled: true,
            grpc_enabled: true,
            issuer: Some("http://127.0.0.1:9/realms/ferris".to_string()),
            allowed_clients: vec![],
            required_role: None,
            required_group: None,
            static_tokens: vec!["acme:acme-ci-token".to_string(), "bare-token".to_string()],
            readonly_tokens: vec![],
            worker_tokens: vec![
                "worker-token".to_string(),
                "acme:acme-worker-token".to_string(),
            ],
            tenancy: TenancyConfig {
                group_prefix: Some("/tenants/".to_string()),
                group_tenants: None,
                operator_role: Some("ferrisrbe-admin".to_string()),
            },
            sandbox_role: None,
            claims: ClaimMapping::default(),
        }))
    }

    #[tokio::test]
    async fn with_tenancy_static_tokens_act_for_the_tenant_written_before_them() {
        let state = tenancy_state();
        let ci = state.authorize("acme-ci-token").await.unwrap();
        assert_eq!(ci.role, Role::Client);
        assert_eq!(ci.membership.resolve("").unwrap().as_str(), "acme");
        assert!(
            state.authorize("acme:acme-ci-token").await.is_err(),
            "the tenant prefix is not part of the token"
        );
        let bare = state.authorize("bare-token").await.unwrap();
        assert_eq!(bare.membership, Membership::Of(Vec::new()));
        let worker = state.authorize("worker-token").await.unwrap();
        assert_eq!(worker.membership, Membership::Unscoped);
        let acme_worker = state.authorize("acme-worker-token").await.unwrap();
        assert_eq!(acme_worker.role, Role::Worker);
        assert_eq!(acme_worker.membership.resolve("").unwrap().as_str(), "acme");
    }

    #[tokio::test]
    async fn http_requests_carry_the_principal_and_refuse_worker_tokens() {
        let app = Router::new()
            .route(
                "/api/whoami",
                get(|req: Request| async move {
                    req.extensions()
                        .get::<Principal>()
                        .map(|p| p.membership.resolve("").unwrap().to_string())
                        .unwrap_or_default()
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                tenancy_state(),
                auth_middleware,
            ));
        let call = |token: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(
                    HttpRequest::builder()
                        .uri("/api/whoami")
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };

        let ci = call("acme-ci-token").await;
        assert_eq!(ci.status(), StatusCode::OK);
        let body = axum::body::to_bytes(ci.into_body(), 1024).await.unwrap();
        assert_eq!(&body[..], b"acme");
        assert_eq!(
            call("worker-token").await.status(),
            StatusCode::UNAUTHORIZED
        );
    }

    fn developer(user: &str) -> Principal {
        Principal {
            role: Role::Developer,
            name: format!("keycloak:{user}"),
            membership: Membership::Unscoped,
            sandboxes: false,
        }
    }

    #[tokio::test]
    async fn verified_keycloak_tokens_are_trusted_until_their_expiry() {
        let state = grpc_state(true);
        let live = "live-token";
        let lapsed = "lapsed-token";
        let digest = |t: &str| -> [u8; 32] { Sha256::digest(t.as_bytes()).into() };
        state
            .verified
            .insert(
                digest(live),
                (unix_now() + 60, Arc::new(developer("alice"))),
            )
            .await;
        state
            .verified
            .insert(digest(lapsed), (unix_now() - 1, Arc::new(developer("bob"))))
            .await;

        assert_eq!(state.authorize(live).await.unwrap(), developer("alice"));
        assert!(
            state.authorize(lapsed).await.is_err(),
            "an expired cached token must be re-verified, and this one cannot be"
        );
        assert!(state.verified.get(&digest(lapsed)).await.is_none());
    }

    #[test]
    fn tokens_are_matched_by_digest() {
        let members = vec![
            ("alpha".to_string(), Membership::Unscoped),
            ("beta".to_string(), Membership::Operator),
        ];
        assert_eq!(member_of(&members, "alpha"), Some(Membership::Unscoped));
        assert_eq!(member_of(&members, "beta"), Some(Membership::Operator));
        assert_eq!(member_of(&members, "alphb"), None);
        assert_eq!(member_of(&members, ""), None);
        assert_eq!(member_of(&[], "alpha"), None);
    }
}
