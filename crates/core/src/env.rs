//! Reading configuration from environment variables. The functions differ in
//! what counts as set and in what an invalid value does; each caller picks.
//!
//! Every read goes through [`raw`]: a `FERRIS_*` variable that is not set
//! falls back, for one more release, to the `RBE_*` name it replaces, or to
//! the unprefixed name the worker read before, with a warning.

use std::collections::HashSet;
use std::str::FromStr;
use std::sync::{Mutex, OnceLock};

/// The worker's settings that had no prefix before `FERRIS_*`.
const UNPREFIXED: &[&str] = &[
    "CAS_ENDPOINT",
    "DRAIN_TIMEOUT_SECS",
    "MAX_CONCURRENT",
    "SERVER_ENDPOINT",
    "WORKDIR",
    "WORKER_ID",
    "WORKER_LABELS",
    "WORKER_TYPE",
];

/// The value of `name` as the process environment has it, or, when `name`
/// is a `FERRIS_*` variable that is not set, the value of the name it
/// replaces. An empty value counts as set.
pub fn raw(name: &str) -> Option<String> {
    raw_with(name, |name| std::env::var(name).ok(), warn_once)
}

/// [`raw`] with the signature of [`std::env::var`], for callers written
/// against it.
pub fn var(name: &str) -> Result<String, std::env::VarError> {
    raw(name).ok_or(std::env::VarError::NotPresent)
}

/// [`raw`] over `get`, calling `warn(old, new)` when the value comes from
/// the old name.
pub fn raw_with(
    name: &str,
    get: impl Fn(&str) -> Option<String>,
    warn: impl Fn(&str, &str),
) -> Option<String> {
    if let Some(value) = get(name) {
        return Some(value);
    }
    let legacy = legacy(name)?;
    let value = get(&legacy)?;
    warn(&legacy, name);
    Some(value)
}

/// The name `name` replaces, if it replaces one.
fn legacy(name: &str) -> Option<String> {
    let rest = name.strip_prefix("FERRIS_")?;
    if UNPREFIXED.contains(&rest) {
        Some(rest.to_string())
    } else {
        Some(format!("RBE_{rest}"))
    }
}

/// Warns on stderr the first time the process reads `old` in place of `new`.
fn warn_once(old: &str, new: &str) {
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let first = WARNED
        .get_or_init(Default::default)
        .lock()
        .map(|mut warned| warned.insert(old.to_string()))
        .unwrap_or(false);
    if first {
        eprintln!("warning: {old} is deprecated; set {new}");
    }
}

/// The value of `name`, unless it is unset or empty.
pub fn non_empty(name: &str) -> Option<String> {
    raw(name).filter(|value| !value.is_empty())
}

/// The value of `name` without surrounding whitespace, unless it is unset or
/// blank.
pub fn non_blank(name: &str) -> Option<String> {
    raw(name)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// The value of `name` parsed; `None` when it is unset or does not parse.
pub fn parsed<T: FromStr>(name: &str) -> Option<T> {
    raw(name).and_then(|value| value.parse().ok())
}

/// The value of `name` parsed, or `default` when it is unset or does not
/// parse.
pub fn parsed_or<T: FromStr>(name: &str, default: T) -> T {
    parsed(name).unwrap_or(default)
}

/// The value of `name` parsed, or `default` when it is unset or empty. A value
/// that does not parse is an error.
pub fn checked_or<T: FromStr>(name: &str, default: T) -> Result<T, T::Err> {
    match non_empty(name) {
        Some(value) => value.parse(),
        None => Ok(default),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sets a variable no other test uses, since the environment is shared.
    fn set(name: &str, value: &str) {
        std::env::set_var(name, value);
    }

    fn table(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        }
    }

    fn read(
        name: &str,
        pairs: &'static [(&'static str, &'static str)],
    ) -> (Option<String>, Vec<String>) {
        let warned = std::cell::RefCell::new(Vec::new());
        let value = raw_with(name, table(pairs), |old, new| {
            warned.borrow_mut().push(format!("{old}->{new}"))
        });
        (value, warned.into_inner())
    }

    #[test]
    fn a_ferris_name_falls_back_to_the_rbe_name_it_replaces_with_a_warning() {
        assert_eq!(
            read("FERRIS_PORT", &[("RBE_PORT", "9094")]),
            (Some("9094".into()), vec!["RBE_PORT->FERRIS_PORT".into()])
        );
        assert_eq!(
            read("FERRIS_PORT", &[("FERRIS_PORT", "1"), ("RBE_PORT", "2")]),
            (Some("1".into()), vec![])
        );
        assert_eq!(read("FERRIS_PORT", &[]), (None, vec![]));
    }

    #[test]
    fn an_empty_ferris_value_is_kept_over_the_old_name() {
        assert_eq!(
            read(
                "FERRIS_CAS_S3_BUCKET",
                &[("FERRIS_CAS_S3_BUCKET", ""), ("RBE_CAS_S3_BUCKET", "b")]
            ),
            (Some(String::new()), vec![])
        );
    }

    #[test]
    fn the_worker_settings_without_a_prefix_are_the_old_names_of_theirs() {
        assert_eq!(
            read(
                "FERRIS_SERVER_ENDPOINT",
                &[
                    ("SERVER_ENDPOINT", "http://s"),
                    ("RBE_SERVER_ENDPOINT", "x")
                ]
            ),
            (
                Some("http://s".into()),
                vec!["SERVER_ENDPOINT->FERRIS_SERVER_ENDPOINT".into()]
            )
        );
        assert_eq!(
            read("FERRIS_WORKER_NETWORK", &[("WORKER_NETWORK", "off")]),
            (None, vec![])
        );
    }

    #[test]
    fn other_names_have_no_fallback() {
        assert_eq!(read("HOME", &[("RBE_HOME", "/x")]), (None, vec![]));
        assert_eq!(
            read("RBE_KEYCLOAK_URL", &[("RBE_KEYCLOAK_URL", "k")]),
            (Some("k".into()), vec![])
        );
    }

    #[test]
    fn the_helpers_read_the_old_name_too() {
        set("RBE_CORE_ENV_LEGACY", "5");
        assert_eq!(parsed_or("FERRIS_CORE_ENV_LEGACY", 7u64), 5);
        assert_eq!(non_empty("FERRIS_CORE_ENV_LEGACY").as_deref(), Some("5"));
    }

    #[test]
    fn an_empty_value_counts_as_unset_only_where_it_says_so() {
        set("RBE_CORE_ENV_EMPTY", "");
        assert_eq!(non_empty("RBE_CORE_ENV_EMPTY"), None);
        assert_eq!(checked_or("RBE_CORE_ENV_EMPTY", 7u64), Ok(7));
        assert_eq!(parsed::<u64>("RBE_CORE_ENV_EMPTY"), None);
        assert_eq!(parsed::<String>("RBE_CORE_ENV_EMPTY"), Some(String::new()));
        assert_eq!(non_empty("RBE_CORE_ENV_UNSET"), None);
    }

    #[test]
    fn whitespace_is_trimmed_only_by_non_blank() {
        set("RBE_CORE_ENV_BLANK", "  ");
        set("RBE_CORE_ENV_PADDED", " value ");
        assert_eq!(non_blank("RBE_CORE_ENV_BLANK"), None);
        assert_eq!(non_empty("RBE_CORE_ENV_BLANK").as_deref(), Some("  "));
        assert_eq!(non_blank("RBE_CORE_ENV_PADDED").as_deref(), Some("value"));
        assert_eq!(non_empty("RBE_CORE_ENV_PADDED").as_deref(), Some(" value "));
    }

    #[test]
    fn an_invalid_number_is_the_default_or_an_error() {
        set("RBE_CORE_ENV_INVALID", "many");
        set("RBE_CORE_ENV_VALID", "3");
        assert_eq!(parsed_or("RBE_CORE_ENV_INVALID", 7u64), 7);
        assert!(checked_or("RBE_CORE_ENV_INVALID", 7u64).is_err());
        assert_eq!(parsed_or("RBE_CORE_ENV_VALID", 7u64), 3);
        assert_eq!(checked_or("RBE_CORE_ENV_VALID", 7u64), Ok(3));
    }
}
