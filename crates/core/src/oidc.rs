//! The OpenID Connect issuer FerrisRBE trusts: `FERRIS_OIDC_ISSUER`, or, for one
//! more release, the Keycloak realm in `RBE_KEYCLOAK_URL` and
//! `RBE_KEYCLOAK_REALM`, which is the issuer `<url>/realms/<realm>`.

/// Where the issuer came from, so the caller can warn about the old names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issuer {
    /// The issuer exactly as tokens carry it in `iss`.
    pub url: String,
    /// Read from `RBE_KEYCLOAK_URL` and `RBE_KEYCLOAK_REALM`.
    pub from_keycloak_names: bool,
}

/// The issuer `var` configures, if any.
pub fn issuer(var: impl Fn(&str) -> Option<String>) -> Option<Issuer> {
    let var = |name: &str| var(name).filter(|value| !value.trim().is_empty());
    if let Some(url) = var("FERRIS_OIDC_ISSUER") {
        return Some(Issuer {
            url: url.trim().to_string(),
            from_keycloak_names: false,
        });
    }
    let (url, realm) = (var("RBE_KEYCLOAK_URL")?, var("RBE_KEYCLOAK_REALM")?);
    Some(Issuer {
        url: format!(
            "{}/realms/{}",
            url.trim().trim_end_matches('/'),
            realm.trim()
        ),
        from_keycloak_names: true,
    })
}

/// The issuer's discovery document, `/.well-known/openid-configuration`
/// after the issuer without its trailing `/` (OpenID Connect Discovery 1.0,
/// section 4).
pub fn discovery_url(issuer: &str) -> String {
    format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    )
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
    fn the_issuer_wins_over_the_keycloak_names_that_still_make_one() {
        assert_eq!(issuer(env(&[])), None);
        assert_eq!(issuer(env(&[("RBE_KEYCLOAK_URL", "https://kc")])), None);
        assert_eq!(
            issuer(env(&[
                ("RBE_KEYCLOAK_URL", "https://kc/"),
                ("RBE_KEYCLOAK_REALM", "acme")
            ])),
            Some(Issuer {
                url: "https://kc/realms/acme".into(),
                from_keycloak_names: true
            })
        );
        assert_eq!(
            issuer(env(&[
                (
                    "FERRIS_OIDC_ISSUER",
                    "https://tenant.okta.com/oauth2/default"
                ),
                ("RBE_KEYCLOAK_URL", "https://kc"),
                ("RBE_KEYCLOAK_REALM", "acme")
            ])),
            Some(Issuer {
                url: "https://tenant.okta.com/oauth2/default".into(),
                from_keycloak_names: false
            })
        );
    }

    #[test]
    fn an_issuer_keeps_its_trailing_slash_but_its_discovery_url_does_not() {
        let auth0 = issuer(env(&[("FERRIS_OIDC_ISSUER", "https://acme.auth0.com/")])).unwrap();
        assert_eq!(auth0.url, "https://acme.auth0.com/");
        assert_eq!(
            discovery_url(&auth0.url),
            "https://acme.auth0.com/.well-known/openid-configuration"
        );
    }
}
