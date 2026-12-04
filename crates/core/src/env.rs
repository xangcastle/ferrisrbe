//! Reading configuration from environment variables. The functions differ in
//! what counts as set and in what an invalid value does; each caller picks.

use std::str::FromStr;

/// The value of `name`, unless it is unset or empty.
pub fn non_empty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// The value of `name` without surrounding whitespace, unless it is unset or
/// blank.
pub fn non_blank(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// The value of `name` parsed; `None` when it is unset or does not parse.
pub fn parsed<T: FromStr>(name: &str) -> Option<T> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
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
