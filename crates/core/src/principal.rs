//! Who is behind a call.

use crate::tenant::Membership;

/// The credential behind a call: its [`Role`], the tenants it may act for,
/// and its name as the audit trail records it: `static:`, `worker:` plus the
/// first 8 hex digits of the token's SHA-256, or the issuer's principal
/// prefix (`keycloak:` by default) plus the user name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub role: Role,
    pub name: String,
    pub membership: Membership,
    /// May manage agent sandboxes: an issuer's token carrying
    /// `AuthConfig::sandbox_role`.
    pub sandboxes: bool,
}

/// What a gRPC credential may call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// CI and other static tokens: all services but the worker stream.
    Client,
    /// A user of the OIDC issuer: as [`Role::Client`], except writing the
    /// Action Cache.
    Developer,
    /// A worker: the worker stream and the CAS only.
    Worker,
}
