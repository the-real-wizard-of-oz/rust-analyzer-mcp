use std::time::Duration;

/// Default timeout for LSP requests in seconds. On a large workspace the first
/// `workspace/symbol` after a start builds rust-analyzer's symbol index and
/// alone takes longer than half a minute, so the default leaves room for it.
pub const LSP_REQUEST_TIMEOUT_SECS: u64 = 120;

/// Overrides [`LSP_REQUEST_TIMEOUT_SECS`] (whole seconds, greater than zero).
pub const REQUEST_TIMEOUT_ENV: &str = "RUST_ANALYZER_MCP_REQUEST_TIMEOUT_SECS";

/// Default upper bound, in seconds, on how long a tool call that needs the
/// index waits for rust-analyzer to report the workspace as loaded. Until then
/// rust-analyzer answers such a query with an empty result, which is
/// indistinguishable from "no such symbol"; when the wait runs out the tool
/// reports the loading workspace as an error instead.
pub const WORKSPACE_LOAD_WAIT_SECS: u64 = 120;

/// Overrides [`WORKSPACE_LOAD_WAIT_SECS`] (whole seconds; `0` turns the wait
/// off, so tools answer from whatever is loaded).
pub const WORKSPACE_LOAD_WAIT_ENV: &str = "RUST_ANALYZER_MCP_WORKSPACE_LOAD_WAIT_SECS";

/// How often a request is sent before giving up when rust-analyzer keeps
/// abandoning it because the code changed while it was working on it.
pub const REQUEST_ATTEMPTS: u32 = 3;

/// How long to wait for a cargo check to start after asking rust-analyzer for
/// one. Long enough to cover a running check being cancelled to make way for
/// the one asked for, which means waiting for a cargo process to go away.
pub const FLYCHECK_START_TIMEOUT_SECS: u64 = 2;

/// How many times to ask for a cargo check that never starts. rust-analyzer
/// works out which checks to restart on a task it abandons whenever its
/// analysis is superseded — by the very change being asked about, among other
/// things — so a request can go nowhere through no fault of its own.
pub const FLYCHECK_REQUEST_ATTEMPTS: usize = 5;

/// How long after its last reason to start a cargo check an idle rust-analyzer
/// is taken to have none left to start. rust-analyzer answers a check request,
/// and the end of a workspace load, by ending the running check and beginning
/// another a moment later;
/// seen from outside, that pause is indistinguishable from a finished check.
/// Measured from the request, so it only covers a rust-analyzer that gets
/// round to the request in that time; for one that does not, see
/// [`FLYCHECK_RESTART_WINDOW_MILLIS`].
pub const FLYCHECK_RESTART_GRACE_MILLIS: u64 = 500;

/// How long after a check was seen to end it is taken to have run to its end.
/// A check that was cancelled to make way for another ends the same way, and
/// the other begins a moment later: rust-analyzer collects the reasons to
/// check for 50 ms before it starts one. Several times that, so that a busy
/// machine does not turn a cancelled check into a finished one.
pub const FLYCHECK_RESTART_WINDOW_MILLIS: u64 = 300;

/// Key in the progress map under which rust-analyzer's
/// `experimental/serverStatus` `quiescent` flag is tracked.
pub const QUIESCENT_TOKEN: &str = "rust-analyzer-mcp/quiescent";

/// The longest wait a limit read from the environment can stand for. Whoever
/// turns a limit into a deadline adds it to the clock, and that addition
/// overflows for a value no wait could be meant to last.
pub const MAX_WAIT_SECS: u64 = 7 * 24 * 60 * 60;

/// Parse a whole number of seconds from an environment value, falling back to
/// `default` when it is unset, not a number, or below `min`, and capping it at
/// [`MAX_WAIT_SECS`].
pub fn parse_secs(raw: Option<&str>, default: u64, min: u64) -> Duration {
    let secs = raw
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|n| *n >= min)
        .unwrap_or(default)
        .min(MAX_WAIT_SECS);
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

/// How long a tool call that needs the index waits for the workspace to be
/// loaded. Zero means: do not wait.
pub fn workspace_load_wait() -> Duration {
    parse_secs(
        std::env::var(WORKSPACE_LOAD_WAIT_ENV).ok().as_deref(),
        WORKSPACE_LOAD_WAIT_SECS,
        0,
    )
}

/// How long a rust-analyzer that is being shut down gets to answer the
/// `shutdown` request. It is killed afterwards either way, and the workspace
/// it served stays locked until then.
pub const GRACEFUL_SHUTDOWN_TIMEOUT_SECS: u64 = 5;

/// How long telling rust-analyzer to stop working on a request may take. The
/// one who asks is done waiting (a caller whose time is up, a cancelled call
/// about to be aborted) and is held for it, behind whatever is being written.
pub const CANCEL_WRITE_LIMIT_MILLIS: u64 = 1000;

/// How many of rust-analyzer's last stderr lines are kept to explain an exit.
pub const STDERR_TAIL_LINES: usize = 20;

/// How many stderr lines after a panic it still counts as what rust-analyzer
/// is dying of. A backtrace follows a panic, two lines to a frame and a
/// hundred frames deep on rust-analyzer's stacks; a panic of another thread
/// inside that span is that thread dying of the first, and a panic with more
/// than that written after it was survived.
pub const PANIC_BACKTRACE_LINES: usize = 256;

/// How long after a panic an exit still counts as caused by it. A process that
/// dies of a panic is gone once the backtrace is written, which takes seconds
/// at most; one that is killed later writes nothing, so only the time tells.
pub const PANIC_TO_EXIT_LIMIT_SECS: u64 = 30;

/// How long the report on an exit waits for the end of rust-analyzer's stderr,
/// so that what it wrote on its way out is in it. A limit, because a process
/// rust-analyzer started can keep the pipe open after it.
pub const STDERR_DRAIN_LIMIT_MILLIS: u64 = 500;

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
    fn parse_secs_caps_a_value_no_wait_could_be_meant_to_last() {
        let capped = parse_secs(Some(&u64::MAX.to_string()), 120, 1);
        assert_eq!(capped, Duration::from_secs(MAX_WAIT_SECS));
        // A deadline that far off can still be worked out.
        assert!(std::time::Instant::now().checked_add(capped).is_some());
    }

    #[test]
    fn parse_secs_accepts_zero_when_the_minimum_allows_it() {
        assert_eq!(parse_secs(Some("0"), 120, 0), Duration::ZERO);
    }
}
