//! The worker's connection to the scheduler: its `FERRIS_*` configuration, whether
//! it can take work, and the delay between reconnection attempts.

use std::fmt::Display;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;
use tracing::{error, info, warn};

/// Tunables of the worker connection, each from its `FERRIS_*` variable.
#[derive(Debug, Clone)]
pub struct ConnectionConfig {
    /// Period of the heartbeats sent to the scheduler, in seconds.
    pub keepalive_interval_secs: u64,
    /// TCP-level keepalive, independent of HTTP/2 keepalive, in seconds.
    pub tcp_keepalive_secs: u64,
    /// Time allowed to establish the TCP connection, in seconds.
    pub connection_timeout_secs: u64,
    /// Consecutive reconnection attempts before the worker gives up.
    pub max_reconnect_attempts: u32,
    /// Backoff delay of the first reconnection attempt, in milliseconds.
    pub reconnect_base_delay_ms: u64,
    /// Upper bound of the backoff delay, in milliseconds.
    pub reconnect_max_delay_ms: u64,
    /// Fraction of each backoff delay randomized in either direction, `0.0..=1.0`.
    pub reconnect_jitter_factor: f64,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            keepalive_interval_secs: 20,
            tcp_keepalive_secs: 30,
            connection_timeout_secs: 30,
            max_reconnect_attempts: 10,
            reconnect_base_delay_ms: 100,
            reconnect_max_delay_ms: 30_000,
            reconnect_jitter_factor: 0.25,
        }
    }
}

impl ConnectionConfig {
    /// An unset variable takes its default; an unparsable one takes its
    /// default and logs a warning.
    pub fn from_env() -> Self {
        let d = Self::default();
        let config = Self {
            keepalive_interval_secs: parse_env(
                "FERRIS_KEEPALIVE_INTERVAL_SECS",
                d.keepalive_interval_secs,
            ),
            tcp_keepalive_secs: parse_env("FERRIS_TCP_KEEPALIVE_SECS", d.tcp_keepalive_secs),
            connection_timeout_secs: parse_env(
                "FERRIS_CONNECTION_TIMEOUT_SECS",
                d.connection_timeout_secs,
            ),
            max_reconnect_attempts: parse_env(
                "FERRIS_MAX_RECONNECT_ATTEMPTS",
                d.max_reconnect_attempts,
            ),
            reconnect_base_delay_ms: parse_env(
                "FERRIS_RECONNECT_BASE_DELAY_MS",
                d.reconnect_base_delay_ms,
            ),
            reconnect_max_delay_ms: parse_env(
                "FERRIS_RECONNECT_MAX_DELAY_MS",
                d.reconnect_max_delay_ms,
            ),
            reconnect_jitter_factor: parse_env(
                "FERRIS_RECONNECT_JITTER_FACTOR",
                d.reconnect_jitter_factor,
            ),
        };
        info!(
            "Connection configuration: keepalive={}s, timeout={}s, max_reconnects={}",
            config.keepalive_interval_secs,
            config.connection_timeout_secs,
            config.max_reconnect_attempts
        );
        config
    }
}

fn parse_env<T: FromStr + Display>(var: &str, default: T) -> T {
    match rbe_core::env::var(var) {
        Ok(val) => val.parse::<T>().unwrap_or_else(|_| {
            warn!(
                "Invalid value for {}: '{}', using default {}",
                var, val, default
            );
            default
        }),
        Err(_) => default,
    }
}

/// Whether the worker is connected, and its reconnection accounting, shared
/// between its work loop and background tasks.
pub struct Connection {
    config: ConnectionConfig,
    connected: AtomicBool,
    /// Consecutive reconnection attempts since the last established connection.
    reconnect_attempts: AtomicU32,
    /// Connections established since the worker started.
    connections: AtomicU64,
}

impl Connection {
    pub fn new(config: ConnectionConfig) -> Self {
        Self {
            config,
            connected: AtomicBool::new(false),
            reconnect_attempts: AtomicU32::new(0),
            connections: AtomicU64::new(0),
        }
    }

    /// Whether the connection can accept work assignments.
    pub fn is_operational(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    /// The heartbeat period: `FERRIS_KEEPALIVE_INTERVAL_SECS`.
    pub fn keepalive_interval(&self) -> Duration {
        Duration::from_secs(self.config.keepalive_interval_secs)
    }

    /// Connections established after the first.
    pub fn reconnections(&self) -> u64 {
        self.connections.load(Ordering::Relaxed).saturating_sub(1)
    }

    /// Marks that a new connection is being attempted.
    pub fn begin_connecting(&self) {
        self.connected.store(false, Ordering::Release);
    }

    /// Marks the connection established and resets the reconnection counter.
    pub fn record_connected(&self) {
        self.reconnect_attempts.store(0, Ordering::Relaxed);
        self.connections.fetch_add(1, Ordering::Relaxed);
        self.connected.store(true, Ordering::Release);
        info!("Connection established and operational");
    }

    /// Marks the connection lost; the worker reconnects after any loss until
    /// [`Self::is_max_reconnect_exceeded`].
    pub fn record_disconnected(&self, reason: &str) {
        self.connected.store(false, Ordering::Release);
        warn!("Connection lost: {}", reason);
    }

    /// Marks the connection given up for good, once reconnecting failed too
    /// many times.
    pub fn record_failed(&self, reason: &str) {
        self.connected.store(false, Ordering::Release);
        error!("Connection lost permanently: {}", reason);
    }

    /// Counts a new reconnection attempt and returns how long to wait before
    /// it: exponential backoff from `reconnect_base_delay_ms`, doubling per
    /// previous attempt up to `reconnect_max_delay_ms`, with jitter.
    pub fn begin_reconnect_attempt(&self) -> Duration {
        let attempt = self.reconnect_attempts.fetch_add(1, Ordering::Relaxed) + 1;
        let delay = exponential_backoff(
            attempt - 1,
            self.config.reconnect_base_delay_ms,
            self.config.reconnect_max_delay_ms,
            self.config.reconnect_jitter_factor,
        );
        info!(
            "Reconnection attempt {}/{} with delay {:?}",
            attempt, self.config.max_reconnect_attempts, delay
        );
        delay
    }

    /// Whether `max_reconnect_attempts` consecutive attempts have been made.
    pub fn is_max_reconnect_exceeded(&self) -> bool {
        self.reconnect_attempts.load(Ordering::Relaxed) >= self.config.max_reconnect_attempts
    }
}

/// Doublings after which the backoff stops growing, independent of the cap.
const MAX_BACKOFF_EXPONENT: u32 = 10;

/// `base_ms * 2^exponent`, capped at `max_ms`, then shifted by a uniformly
/// random amount within `±jitter_factor` of itself and clamped at zero.
///
/// The exponent saturates at [`MAX_BACKOFF_EXPONENT`]. Jitter draws from the
/// thread-local `fastrand` generator, which the worker seeds from its id so
/// that a fleet restarting together does not reconnect in lockstep.
fn exponential_backoff(exponent: u32, base_ms: u64, max_ms: u64, jitter_factor: f64) -> Duration {
    let capped = base_ms
        .saturating_mul(1_u64 << exponent.min(MAX_BACKOFF_EXPONENT))
        .min(max_ms);
    let jitter_range = (capped as f64 * jitter_factor.max(0.0)) as u64;
    let jitter = if jitter_range > 0 {
        fastrand::u64(0..jitter_range * 2) as i64 - jitter_range as i64
    } else {
        0
    };
    Duration::from_millis((capped as i64 + jitter).max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connection() -> Connection {
        Connection::new(ConnectionConfig {
            max_reconnect_attempts: 2,
            reconnect_jitter_factor: 0.0,
            ..ConnectionConfig::default()
        })
    }

    #[test]
    fn reconnection_attempts_back_off_and_reset_on_connect() {
        let connection = connection();
        assert_eq!(
            connection.begin_reconnect_attempt(),
            Duration::from_millis(100)
        );
        assert!(!connection.is_max_reconnect_exceeded());
        assert_eq!(
            connection.begin_reconnect_attempt(),
            Duration::from_millis(200)
        );
        assert!(connection.is_max_reconnect_exceeded());

        connection.record_connected();
        assert!(!connection.is_max_reconnect_exceeded());
    }

    #[test]
    fn only_connections_after_the_first_count_as_reconnections() {
        let connection = connection();
        connection.record_connected();
        assert_eq!(connection.reconnections(), 0);
        connection.record_disconnected("gone");
        connection.record_connected();
        assert_eq!(connection.reconnections(), 1);
    }

    #[test]
    fn it_accepts_work_only_while_connected() {
        let connection = connection();
        assert!(!connection.is_operational());
        connection.record_connected();
        assert!(connection.is_operational());
        connection.record_disconnected("gone");
        assert!(!connection.is_operational());
        connection.record_connected();
        connection.begin_connecting();
        assert!(!connection.is_operational());
    }

    #[test]
    fn the_delay_doubles_per_attempt() {
        for (exponent, expected_ms) in [(0, 100), (1, 200), (2, 400), (3, 800), (4, 1600)] {
            assert_eq!(
                exponential_backoff(exponent, 100, 10_000, 0.0),
                Duration::from_millis(expected_ms)
            );
        }
    }

    #[test]
    fn the_delay_stops_at_the_cap() {
        for (exponent, expected_ms) in [(0, 1000), (1, 2000), (2, 4000), (3, 4000), (30, 4000)] {
            assert_eq!(
                exponential_backoff(exponent, 1000, 4000, 0.0),
                Duration::from_millis(expected_ms)
            );
        }
    }

    #[test]
    fn jittered_backoff_stays_within_the_jitter_band() {
        for _ in 0..100 {
            let delay = exponential_backoff(2, 100, 10_000, 0.25).as_millis();
            assert!(
                (300..=500).contains(&delay),
                "{delay}ms outside 400ms ± 25%"
            );
        }
    }
}
