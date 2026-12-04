//! Tenants: the organizations that share one FerrisRBE deployment.
//!
//! Tenancy is on when `FERRIS_TENANT_GROUP_PREFIX` or `FERRIS_TENANT_GROUPS` is
//! set. A user of the OIDC issuer then belongs to the tenant of each of its
//! groups that starts with the prefix (`/tenants/` makes Keycloak's group
//! `/tenants/acme` the tenant `acme`, `ferris-` makes Okta's `ferris-acme`
//! the same) or that `FERRIS_TENANT_GROUPS` names (`<group>=<tenant>`, for an
//! issuer whose groups are ids, like Entra ID's), and a static token to the
//! tenant written before it (`acme:<token>`). A call acts for one tenant: the
//! REAPI `instance_name` it names, which must be one of the caller's, or its
//! only one when it names none. A credential with the role
//! `FERRIS_TENANT_OPERATOR_ROLE` acts for any tenant.
//!
//! Without tenancy every call acts for [`Tenant::shared`], as before tenants
//! existed.
//!
//! The Action Cache and the operations in flight are keyed by
//! [`Tenant::scope`] of the action digest, so one tenant never reads, joins
//! or overwrites another's; the CAS, addressed by content, is shared.

use std::fmt;
use std::sync::Arc;

use sha2::{Digest as _, Sha256};
use tonic::Status;

use crate::types::DigestInfo;

/// Longest tenant name: it becomes a path segment of storage keys.
const MAX_TENANT_LEN: usize = 63;

/// One tenant, by name: lowercase ASCII letters, digits, `-`, `_` and `.`,
/// starting with a letter or digit. The empty name is the namespace shared
/// by every call when tenancy is off.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Tenant(Arc<str>);

impl Tenant {
    /// The namespace of a deployment without tenancy.
    pub fn shared() -> Self {
        Self(Arc::from(""))
    }

    /// `name` as a tenant, or `None` when it is not a valid tenant name.
    pub fn parse(name: &str) -> Option<Self> {
        let valid_start = name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
        let valid = name.len() <= MAX_TENANT_LEN
            && valid_start
            && name.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
            });
        valid.then(|| Self(Arc::from(name)))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_shared(&self) -> bool {
        self.0.is_empty()
    }

    /// The key `digest` has within this tenant: the digest itself for the
    /// shared namespace, so entries from before tenancy keep their keys, and
    /// a SHA-256 of the tenant and the digest otherwise.
    pub fn scope(&self, digest: &DigestInfo) -> DigestInfo {
        if self.is_shared() {
            return *digest;
        }
        let mut hasher = Sha256::new();
        hasher.update(b"ferrisrbe-tenant\0");
        hasher.update(self.0.as_bytes());
        hasher.update(b"\0");
        hasher.update(digest.hash);
        DigestInfo {
            hash: hasher.finalize().into(),
            size: digest.size,
        }
    }
}

impl Default for Tenant {
    fn default() -> Self {
        Self::shared()
    }
}

impl fmt::Display for Tenant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_shared() {
            f.write_str("<shared>")
        } else {
            f.write_str(&self.0)
        }
    }
}

/// How tenants are assigned, from `FERRIS_TENANT_GROUP_PREFIX`,
/// `FERRIS_TENANT_GROUPS` and `FERRIS_TENANT_OPERATOR_ROLE`.
#[derive(Debug, Clone, Default)]
pub struct TenancyConfig {
    /// What a group's name starts with when the rest is a tenant.
    pub group_prefix: Option<String>,
    /// Groups named one by one as tenants; `Some` whenever
    /// `FERRIS_TENANT_GROUPS` is set, even with no valid entry, so a typo there
    /// leaves tenancy on and refusing rather than off and open.
    pub group_tenants: Option<Vec<(String, Tenant)>>,
    /// Role of the platform's operators, who act for any tenant.
    pub operator_role: Option<String>,
}

impl TenancyConfig {
    /// The configuration in the environment, and the `FERRIS_TENANT_GROUPS`
    /// entries that do not parse, for the caller to log.
    pub fn from_env() -> (Self, Vec<String>) {
        let var = crate::env::non_blank;
        let (group_tenants, invalid) = match var("FERRIS_TENANT_GROUPS") {
            Some(spec) => {
                let (named, invalid) = parse_group_tenants(&spec);
                (Some(named), invalid)
            }
            None => (None, Vec::new()),
        };
        let config = Self {
            group_prefix: var("FERRIS_TENANT_GROUP_PREFIX"),
            group_tenants,
            operator_role: var("FERRIS_TENANT_OPERATOR_ROLE"),
        };
        (config, invalid)
    }

    pub fn enabled(&self) -> bool {
        self.group_prefix.is_some() || self.group_tenants.is_some()
    }

    /// What a user with `groups` and `roles`, as [`crate`]'s callers read
    /// them from the issuer's token, may act for.
    pub fn membership_of_user(&self, groups: &[String], roles: &[String]) -> Membership {
        if !self.enabled() {
            return Membership::Unscoped;
        }
        if self
            .operator_role
            .as_ref()
            .is_some_and(|operator| roles.contains(operator))
        {
            return Membership::Operator;
        }
        let prefixed = groups.iter().filter_map(|group| {
            let prefix = self.group_prefix.as_deref()?;
            Tenant::parse(group.strip_prefix(prefix)?)
        });
        let named = groups.iter().flat_map(|group| {
            self.group_tenants
                .iter()
                .flatten()
                .filter(move |(named, _)| named == group)
                .map(|(_, tenant)| tenant.clone())
        });
        let mut tenants: Vec<Tenant> = prefixed.chain(named).collect();
        tenants.sort();
        tenants.dedup();
        Membership::Of(tenants)
    }

    /// A worker token entry split into its token and the tenant its worker
    /// serves: `tenant:token` with tenancy on binds the worker to that tenant,
    /// so it only receives that tenant's actions; any other entry is a
    /// worker of the platform, which receives everyone's.
    pub fn worker_entry<'a>(&self, entry: &'a str) -> (&'a str, Membership) {
        if !self.enabled() {
            return (entry, Membership::Unscoped);
        }
        match entry.split_once(':') {
            Some((tenant, token)) if !token.is_empty() => match Tenant::parse(tenant) {
                Some(tenant) => (token, Membership::Of(vec![tenant])),
                None => (entry, Membership::Unscoped),
            },
            _ => (entry, Membership::Unscoped),
        }
    }

    /// A static token entry split into its token and what it may act for:
    /// `tenant:token` with tenancy on (an entry without a valid tenant acts
    /// for none), the whole entry as the token otherwise.
    pub fn static_entry<'a>(&self, entry: &'a str) -> (&'a str, Membership) {
        if !self.enabled() {
            return (entry, Membership::Unscoped);
        }
        match entry.split_once(':') {
            Some((tenant, token)) if !token.is_empty() => match Tenant::parse(tenant) {
                Some(tenant) => (token, Membership::Of(vec![tenant])),
                None => (entry, Membership::Of(Vec::new())),
            },
            _ => (entry, Membership::Of(Vec::new())),
        }
    }
}

/// The `<group>=<tenant>` entries of `spec`, comma-separated, and those that
/// do not parse: no `=`, an empty group or an invalid tenant name.
fn parse_group_tenants(spec: &str) -> (Vec<(String, Tenant)>, Vec<String>) {
    let mut named = Vec::new();
    let mut invalid = Vec::new();
    for entry in spec.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        match entry.rsplit_once('=').and_then(|(group, tenant)| {
            let group = group.trim();
            (!group.is_empty()).then_some(())?;
            Some((group.to_string(), Tenant::parse(tenant.trim())?))
        }) {
            Some(pair) => named.push(pair),
            None => invalid.push(entry.to_string()),
        }
    }
    (named, invalid)
}

/// How many actions each tenant may run at once, from
/// `FERRIS_TENANT_MAX_RUNNING`: comma-separated `tenant=n` entries, `*=n` for
/// every tenant without its own. The shared namespace, the platform's own
/// builds, has no cap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TenantCaps {
    default: Option<usize>,
    per_tenant: std::collections::HashMap<Tenant, usize>,
}

impl TenantCaps {
    /// The caps in `spec`; an entry that does not parse is skipped and
    /// returned, for the caller to log.
    pub fn parse(spec: &str) -> (Self, Vec<String>) {
        let mut caps = Self::default();
        let mut invalid = Vec::new();
        for entry in spec.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let parsed = entry.split_once('=').and_then(|(name, n)| {
                let n = n.trim().parse::<usize>().ok()?;
                match name.trim() {
                    "*" => Some((None, n)),
                    name => Some((Some(Tenant::parse(name)?), n)),
                }
            });
            match parsed {
                Some((None, n)) => caps.default = Some(n),
                Some((Some(tenant), n)) => {
                    caps.per_tenant.insert(tenant, n);
                }
                None => invalid.push(entry.to_string()),
            }
        }
        (caps, invalid)
    }

    /// The most actions `tenant` may run at once; `None` without a cap.
    pub fn cap(&self, tenant: &Tenant) -> Option<usize> {
        if tenant.is_shared() {
            return None;
        }
        self.per_tenant.get(tenant).copied().or(self.default)
    }
}

/// The tenants a credential may act for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Membership {
    /// Tenancy is off, or the credential is a worker's: every call acts for
    /// [`Tenant::shared`].
    #[default]
    Unscoped,
    /// An operator of the platform: any tenant, named by `instance_name`.
    Operator,
    /// These tenants, sorted.
    Of(Vec<Tenant>),
}

impl Membership {
    /// The tenant a call naming `instance_name` acts for.
    ///
    /// # Errors
    ///
    /// `PERMISSION_DENIED` when the credential may not act for the named
    /// tenant or belongs to none; `INVALID_ARGUMENT` when `instance_name` is
    /// not a tenant name, or is empty and the credential belongs to several.
    pub fn resolve(&self, instance_name: &str) -> Result<Tenant, Status> {
        let named = || {
            Tenant::parse(instance_name).ok_or_else(|| {
                Status::invalid_argument(format!(
                    "instance_name {instance_name:?} is not a tenant name"
                ))
            })
        };
        match self {
            Membership::Unscoped => Ok(Tenant::shared()),
            Membership::Operator if instance_name.is_empty() => Ok(Tenant::shared()),
            Membership::Operator => named(),
            Membership::Of(tenants) if instance_name.is_empty() => match tenants.as_slice() {
                [only] => Ok(only.clone()),
                [] => Err(Status::permission_denied("this credential belongs to no tenant")),
                several => Err(Status::invalid_argument(format!(
                    "this credential belongs to several tenants ({}); choose one with --remote_instance_name",
                    several.iter().map(Tenant::as_str).collect::<Vec<_>>().join(", ")
                ))),
            },
            Membership::Of(tenants) => {
                let tenant = named()?;
                if tenants.contains(&tenant) {
                    Ok(tenant)
                } else {
                    Err(Status::permission_denied(format!(
                        "this credential does not belong to tenant {tenant}"
                    )))
                }
            }
        }
    }
}

impl Membership {
    /// Whether a credential with this membership may see `tenant`'s data.
    pub fn includes(&self, tenant: &Tenant) -> bool {
        match self {
            Membership::Unscoped => tenant.is_shared(),
            Membership::Operator => true,
            Membership::Of(tenants) => tenants.contains(tenant),
        }
    }

    /// [`Self::includes`] for a tenant as a build records it: its name, empty
    /// for the shared namespace.
    pub fn sees(&self, tenant: &str) -> bool {
        if tenant.is_empty() {
            return self.includes(&Tenant::shared());
        }
        Tenant::parse(tenant).is_some_and(|tenant| self.includes(&tenant))
    }

    /// Whether the credential may see what belongs to the whole platform
    /// (workers, the externals cache, histories aggregated over every
    /// tenant): without tenancy everyone does; with it, only operators.
    pub fn sees_platform(&self) -> bool {
        matches!(self, Membership::Unscoped | Membership::Operator)
    }
}

/// What the caller of a gRPC call may act for: the membership of the
/// [`Principal`](crate::principal::Principal) the auth layer attached, or
/// [`Membership::Unscoped`] when gRPC auth is off.
pub fn request_membership<T>(request: &tonic::Request<T>) -> Membership {
    request
        .extensions()
        .get::<crate::principal::Principal>()
        .map_or(Membership::Unscoped, |principal| {
            principal.membership.clone()
        })
}

/// The tenant a gRPC call naming `instance_name` acts for: resolved against
/// the [`Principal`](crate::principal::Principal) the auth layer attached,
/// or [`Tenant::shared`] when gRPC auth is off and none was attached.
///
/// # Errors
///
/// As [`Membership::resolve`].
pub fn request_tenant<T>(
    request: &tonic::Request<T>,
    instance_name: &str,
) -> Result<Tenant, Status> {
    match request.extensions().get::<crate::principal::Principal>() {
        Some(principal) => principal.membership.resolve(instance_name),
        None => Ok(Tenant::shared()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tenants(names: &[&str]) -> Vec<Tenant> {
        names.iter().map(|n| Tenant::parse(n).unwrap()).collect()
    }

    fn enabled() -> TenancyConfig {
        TenancyConfig {
            group_prefix: Some("/tenants/".to_string()),
            group_tenants: None,
            operator_role: Some("ferrisrbe-admin".to_string()),
        }
    }

    #[test]
    fn a_list_with_no_valid_entry_keeps_tenancy_on_and_refusing() {
        let (named, invalid) = parse_group_tenants("5f0c-guid=Acme");
        assert_eq!(invalid, ["5f0c-guid=Acme"]);
        let typo = TenancyConfig {
            group_prefix: None,
            group_tenants: Some(named),
            operator_role: Some("ferrisrbe-admin".to_string()),
        };
        assert!(typo.enabled());
        assert_eq!(
            typo.membership_of_user(&["5f0c-guid".to_string()], &[]),
            Membership::Of(Vec::new())
        );
        assert_eq!(
            typo.static_entry("s3cr3t"),
            ("s3cr3t", Membership::Of(Vec::new()))
        );
        assert_eq!(
            typo.membership_of_user(&[], &["ferrisrbe-admin".to_string()]),
            Membership::Operator
        );
    }

    #[test]
    fn groups_named_one_by_one_are_tenants_like_the_prefixed_ones() {
        let (group_tenants, invalid) = parse_group_tenants(
            " 5f0c-guid=acme, 9a1b-guid = globex ,noequals,=acme,x=Not-A-Tenant",
        );
        assert_eq!(invalid, ["noequals", "=acme", "x=Not-A-Tenant"]);
        let entra = TenancyConfig {
            group_prefix: None,
            group_tenants: Some(group_tenants),
            operator_role: None,
        };
        assert!(entra.enabled());
        let groups = ["5f0c-guid".to_string(), "other-guid".to_string()];
        assert_eq!(
            entra.membership_of_user(&groups, &[]),
            Membership::Of(tenants(&["acme"]))
        );
        let okta = TenancyConfig {
            group_prefix: Some("ferris-".into()),
            group_tenants: Some(vec![("ops-guid".into(), Tenant::parse("globex").unwrap())]),
            operator_role: None,
        };
        let groups = [
            "ferris-acme".to_string(),
            "ops-guid".to_string(),
            "staff".to_string(),
        ];
        assert_eq!(
            okta.membership_of_user(&groups, &[]),
            Membership::Of(tenants(&["acme", "globex"]))
        );
        assert_eq!(
            TenancyConfig::default().membership_of_user(&groups, &[]),
            Membership::Unscoped
        );
    }

    #[test]
    fn tenant_names_are_lowercase_slugs() {
        for valid in ["acme", "acme-labs", "a.b_c", "0day"] {
            assert!(Tenant::parse(valid).is_some(), "{valid}");
        }
        for invalid in ["", "Acme", "-acme", "acme/labs", "a b", &"x".repeat(64)] {
            assert!(Tenant::parse(invalid).is_none(), "{invalid}");
        }
    }

    #[test]
    fn each_tenant_keys_an_action_apart_and_the_shared_one_as_before() {
        let digest = DigestInfo::new(&"a".repeat(64), 140).unwrap();
        let acme = Tenant::parse("acme").unwrap();
        let globex = Tenant::parse("globex").unwrap();
        assert_eq!(Tenant::shared().scope(&digest), digest);
        assert_ne!(acme.scope(&digest), digest);
        assert_ne!(acme.scope(&digest), globex.scope(&digest));
        assert_eq!(acme.scope(&digest), acme.scope(&digest));
        assert_eq!(acme.scope(&digest).size, 140);
    }

    #[test]
    fn a_membership_sees_its_tenants_and_an_operator_every_one() {
        let acme = Tenant::parse("acme").unwrap();
        let globex = Tenant::parse("globex").unwrap();
        let member = Membership::Of(vec![acme.clone()]);
        assert!(member.includes(&acme));
        assert!(!member.includes(&globex));
        assert!(!member.includes(&Tenant::shared()));
        assert!(Membership::Operator.includes(&globex));
        assert!(Membership::Unscoped.includes(&Tenant::shared()));
        assert!(!Membership::Unscoped.includes(&acme));
    }

    #[test]
    fn groups_under_the_prefix_are_tenants() {
        let groups = [
            "/tenants/acme".to_string(),
            "/tenants/globex".to_string(),
            "/tenants/acme".to_string(),
            "/tenants/acme/admins".to_string(),
            "/staff".to_string(),
        ];
        assert_eq!(
            enabled().membership_of_user(&groups, &[]),
            Membership::Of(tenants(&["acme", "globex"]))
        );
        assert_eq!(
            enabled().membership_of_user(&groups, &["ferrisrbe-admin".to_string()]),
            Membership::Operator
        );
        assert_eq!(
            TenancyConfig::default().membership_of_user(&groups, &[]),
            Membership::Unscoped
        );
    }

    #[test]
    fn static_entries_name_their_tenant_only_with_tenancy() {
        assert_eq!(
            enabled().static_entry("acme:s3cr3t"),
            ("s3cr3t", Membership::Of(tenants(&["acme"])))
        );
        assert_eq!(
            enabled().static_entry("s3cr3t"),
            ("s3cr3t", Membership::Of(Vec::new()))
        );
        assert_eq!(
            TenancyConfig::default().static_entry("acme:s3cr3t"),
            ("acme:s3cr3t", Membership::Unscoped)
        );
    }

    #[test]
    fn a_worker_token_binds_its_worker_to_a_tenant_only_with_tenancy() {
        assert_eq!(
            enabled().worker_entry("acme:w"),
            ("w", Membership::Of(tenants(&["acme"])))
        );
        assert_eq!(enabled().worker_entry("w"), ("w", Membership::Unscoped));
        assert_eq!(
            TenancyConfig::default().worker_entry("acme:w"),
            ("acme:w", Membership::Unscoped)
        );
    }

    #[test]
    fn caps_apply_per_tenant_with_a_default_and_never_to_the_shared_namespace() {
        let (caps, invalid) = TenantCaps::parse("*=8, acme=2, Bad=3, globex=x, nocount");
        assert_eq!(invalid, vec!["Bad=3", "globex=x", "nocount"]);
        assert_eq!(caps.cap(&Tenant::parse("acme").unwrap()), Some(2));
        assert_eq!(caps.cap(&Tenant::parse("globex").unwrap()), Some(8));
        assert_eq!(caps.cap(&Tenant::shared()), None);
        assert_eq!(
            TenantCaps::parse("").0.cap(&Tenant::parse("acme").unwrap()),
            None
        );
    }

    #[test]
    fn a_call_acts_for_the_named_tenant_or_the_only_one() {
        let one = Membership::Of(tenants(&["acme"]));
        assert_eq!(one.resolve("").unwrap().as_str(), "acme");
        assert_eq!(one.resolve("acme").unwrap().as_str(), "acme");
        assert_eq!(
            one.resolve("globex").unwrap_err().code(),
            tonic::Code::PermissionDenied
        );

        let two = Membership::Of(tenants(&["acme", "globex"]));
        assert_eq!(
            two.resolve("").unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
        assert_eq!(two.resolve("globex").unwrap().as_str(), "globex");

        let none = Membership::Of(Vec::new());
        assert_eq!(
            none.resolve("").unwrap_err().code(),
            tonic::Code::PermissionDenied
        );

        assert_eq!(
            Membership::Operator.resolve("globex").unwrap().as_str(),
            "globex"
        );
        assert!(Membership::Operator.resolve("").unwrap().is_shared());
        assert_eq!(
            Membership::Operator.resolve("Bad/Name").unwrap_err().code(),
            tonic::Code::InvalidArgument
        );

        assert!(Membership::Unscoped
            .resolve("anything")
            .unwrap()
            .is_shared());
    }
}
