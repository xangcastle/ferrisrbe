//! The CLI's settings from the environment: each `FERRIS_*` variable, or for
//! one more release the `RBE_*` name rbe-cli read, with a warning.

/// `name`, a `FERRIS_*` variable, from the process environment.
pub fn var(name: &str) -> Option<String> {
    lookup(name, |name| std::env::var(name).ok())
}

/// `name` through `get`, falling back to its `RBE_*` name; unset and blank
/// values count as missing.
pub fn lookup(name: &str, get: impl Fn(&str) -> Option<String>) -> Option<String> {
    let set = |name: &str| get(name).filter(|value| !value.trim().is_empty());
    if let Some(value) = set(name) {
        return Some(value);
    }
    let legacy = format!("RBE_{}", name.strip_prefix("FERRIS_")?);
    let value = set(&legacy)?;
    eprintln!("warning: {legacy} is deprecated; set {name}");
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }

    #[test]
    fn the_ferris_name_wins_over_the_rbe_one() {
        let get = env(&[("FERRIS_MCP_URL", "new"), ("RBE_MCP_URL", "old")]);
        assert_eq!(lookup("FERRIS_MCP_URL", get), Some("new".into()));
    }

    #[test]
    fn the_rbe_name_is_read_when_the_ferris_one_is_missing_or_blank() {
        assert_eq!(
            lookup("FERRIS_MCP_URL", env(&[("RBE_MCP_URL", "old")])),
            Some("old".into())
        );
        assert_eq!(
            lookup(
                "FERRIS_MCP_URL",
                env(&[("FERRIS_MCP_URL", " "), ("RBE_MCP_URL", "old")])
            ),
            Some("old".into())
        );
        assert_eq!(lookup("FERRIS_MCP_URL", env(&[("RBE_MCP_URL", "")])), None);
    }
}
