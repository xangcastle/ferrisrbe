//! The edition the server runs as, from `FERRIS_EDITION`: `pro`, the default,
//! or `community`. The community edition is the cache and remote execution;
//! warm images (the producer and prefetch Jobs) are the pro edition's, and a
//! community server leaves them off even when they are configured, saying
//! so in the log. A switch, not a licence check: nothing is verified.

use tracing::warn;

/// What `FERRIS_EDITION` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edition {
    Community,
    Pro,
}

impl Edition {
    /// The edition in the environment; an unknown name is an error, so a typo
    /// does not turn features off or on.
    pub fn from_env() -> anyhow::Result<Self> {
        Self::parse(rbe_core::env::non_blank("FERRIS_EDITION").as_deref())
    }

    fn parse(value: Option<&str>) -> anyhow::Result<Self> {
        match value {
            None | Some("pro") => Ok(Self::Pro),
            Some("community") => Ok(Self::Community),
            Some(other) => anyhow::bail!("FERRIS_EDITION must be community or pro, not {other:?}"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Community => "community",
            Self::Pro => "pro",
        }
    }

    /// `config` when this edition has warm images, else `None` with a
    /// warning naming `what` when it was configured.
    pub fn warm_images<T>(
        self,
        what: &str,
        config: anyhow::Result<Option<T>>,
    ) -> anyhow::Result<Option<T>> {
        match (self, config) {
            (Self::Community, Ok(Some(_))) => {
                warn!(
                    "{what} disabled: warm images are not in the community edition (FERRIS_EDITION)"
                );
                Ok(None)
            }
            (_, config) => config,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_or_pro_is_pro_and_anything_else_but_community_is_refused() {
        assert_eq!(Edition::parse(None).unwrap(), Edition::Pro);
        assert_eq!(Edition::parse(Some("pro")).unwrap(), Edition::Pro);
        assert_eq!(
            Edition::parse(Some("community")).unwrap(),
            Edition::Community
        );
        let error = Edition::parse(Some("Pro")).unwrap_err();
        assert!(error.to_string().contains("FERRIS_EDITION"), "{error}");
    }

    #[test]
    fn the_community_edition_drops_warm_images_and_keeps_errors() {
        let configured = || -> anyhow::Result<Option<u8>> { Ok(Some(1)) };
        assert_eq!(
            Edition::Pro.warm_images("x", configured()).unwrap(),
            Some(1)
        );
        assert_eq!(
            Edition::Community.warm_images("x", configured()).unwrap(),
            None
        );
        assert_eq!(
            Edition::Community.warm_images("x", Ok(None::<u8>)).unwrap(),
            None
        );
        assert!(Edition::Community
            .warm_images("x", Err::<Option<u8>, _>(anyhow::anyhow!("bad")))
            .is_err());
    }
}
