//! How much of an action's output travels inline or is kept at all.

/// Environment variable overriding [`inline_output_threshold`], in bytes.
pub const ENV_INLINE_OUTPUT_THRESHOLD: &str = "FERRIS_INLINE_OUTPUT_THRESHOLD";

/// Environment variable overriding [`max_capture_size`], in bytes.
pub const ENV_MAX_CAPTURE_SIZE: &str = "FERRIS_MAX_CAPTURE_SIZE";

/// Size in bytes below which an output is returned inline. Default 1 MiB.
pub fn inline_output_threshold() -> usize {
    crate::env::parsed_or(ENV_INLINE_OUTPUT_THRESHOLD, 1024 * 1024)
}

/// Size in bytes beyond which an output is truncated. Default 100 MiB.
pub fn max_capture_size() -> usize {
    crate::env::parsed_or(ENV_MAX_CAPTURE_SIZE, 100 * 1024 * 1024)
}
