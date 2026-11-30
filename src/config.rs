use std::time::Duration;

/// Default timeout for LSP requests in seconds. On a large workspace the first
/// `workspace/symbol` after a start builds rust-analyzer's symbol index and
/// alone takes longer than half a minute, so the default leaves room for it.
pub const LSP_REQUEST_TIMEOUT_SECS: u64 = 120;

/// Overrides [`LSP_REQUEST_TIMEOUT_SECS`] (whole seconds, greater than zero).
pub const REQUEST_TIMEOUT_ENV: &str = "RUST_ANALYZER_MCP_REQUEST_TIMEOUT_SECS";

/// Default upper bound, in seconds, on how long a start waits for rust-analyzer
/// to report the workspace as loaded before the first request is sent. Until
/// then rust-analyzer answers workspace-wide queries with an empty result,
/// which is indistinguishable from "no such symbol". On timeout the start
/// continues best-effort.
pub const WORKSPACE_LOAD_WAIT_SECS: u64 = 180;

/// Overrides [`WORKSPACE_LOAD_WAIT_SECS`] (whole seconds; `0` skips the wait).
pub const WORKSPACE_LOAD_WAIT_ENV: &str = "RUST_ANALYZER_MCP_WORKSPACE_LOAD_WAIT_SECS";

/// Key in the progress map under which rust-analyzer's
/// `experimental/serverStatus` `quiescent` flag is tracked.
pub const QUIESCENT_TOKEN: &str = "rust-analyzer-mcp/quiescent";

/// Parse a whole number of seconds from an environment value, falling back to
/// `default` when it is unset, not a number, or below `min`.
pub fn parse_secs(raw: Option<&str>, default: u64, min: u64) -> Duration {
    let secs = raw
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|n| *n >= min)
        .unwrap_or(default);
    Duration::from_secs(secs)
}

/// Timeout applied to every LSP request.
pub fn request_timeout() -> Duration {
    parse_secs(
        std::env::var(REQUEST_TIMEOUT_ENV).ok().as_deref(),
        LSP_REQUEST_TIMEOUT_SECS,
        1,
    )
}

/// How long a start waits for the workspace to be loaded.
pub fn workspace_load_wait() -> Duration {
    parse_secs(
        std::env::var(WORKSPACE_LOAD_WAIT_ENV).ok().as_deref(),
        WORKSPACE_LOAD_WAIT_SECS,
        0,
    )
}

/// Maximum time to wait for rust-analyzer's `cachePriming` progress to end after
/// opening a document. Falls back to "best effort" on timeout (operations may
/// briefly return null while indexing is still in flight).
pub const INDEXING_WAIT_TIMEOUT_SECS: u64 = 5;

/// How often the process monitor task checks whether rust-analyzer is still alive.
pub const PROCESS_MONITOR_INTERVAL_MILLIS: u64 = 500;

/// Maximum number of automatic restarts allowed within `RESTART_WINDOW_SECS`. If
/// rust-analyzer crashes more often than this in the window, further requests
/// fail rather than spinning up a new doomed process.
pub const MAX_RESTART_COUNT: usize = 3;
pub const RESTART_WINDOW_SECS: u64 = 60;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_secs_takes_a_valid_override() {
        assert_eq!(parse_secs(Some("45"), 120, 1), Duration::from_secs(45));
        assert_eq!(parse_secs(Some(" 300 "), 120, 1), Duration::from_secs(300));
    }

    #[test]
    fn parse_secs_falls_back_on_unset_garbage_or_too_small() {
        assert_eq!(parse_secs(None, 120, 1), Duration::from_secs(120));
        assert_eq!(parse_secs(Some("soon"), 120, 1), Duration::from_secs(120));
        assert_eq!(parse_secs(Some("-3"), 120, 1), Duration::from_secs(120));
        assert_eq!(parse_secs(Some("0"), 120, 1), Duration::from_secs(120));
    }

    #[test]
    fn parse_secs_accepts_zero_when_the_minimum_allows_it() {
        assert_eq!(parse_secs(Some("0"), 180, 0), Duration::ZERO);
    }
}
