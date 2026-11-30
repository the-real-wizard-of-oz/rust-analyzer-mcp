//! The limits on a single request to rust-analyzer: how long it may take, what
//! happens to it in rust-analyzer when the wait is given up, and how long a
//! rust-analyzer that no longer answers can hold up its own shutdown.

use super::direct::{scratch_crate, DirectServer};
use serde_json::json;
use std::time::{Duration, Instant};

const HOVER: &str = "rust_analyzer_hover";

fn hover_args() -> serde_json::Value {
    json!({ "file_path": "src/lib.rs", "line": 0, "character": 7 })
}

/// rust-analyzer goes on computing an answer nobody waits for unless it is
/// told to stop; on a large workspace that is the half minute a first symbol
/// search takes, stacked once more for every caller that asks again.
#[test]
fn a_request_that_timed_out_is_cancelled_in_rust_analyzer() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({
            "quiescent_after_ms": 0,
            "responses": { "textDocument/hover": [{ "hang": true }] }
        }),
        &[("RUST_ANALYZER_MCP_REQUEST_TIMEOUT_SECS", "1")],
    );

    let error = server.tool_error(HOVER, hover_args());
    assert!(
        error.contains("LSP request timeout: textDocument/hover"),
        "hover answered: {error}"
    );

    let cancelled = server
        .scripted_log()
        .iter()
        .any(|entry| entry["received"] == "$/cancelRequest" && entry["params"]["id"].is_u64());
    assert!(
        cancelled,
        "rust-analyzer was never told to stop: {:?}",
        server.received_methods()
    );
}

/// The limit is on the request as its caller sees it. Asking again after
/// "content modified" must not turn it into a limit per attempt.
#[test]
fn asking_again_after_content_modified_stays_within_the_one_request_timeout() {
    let (dir, _lib) = scratch_crate();
    let abandoned = json!({
        "error": { "code": -32801, "message": "content modified" },
        "after_ms": 700
    });
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({
            "quiescent_after_ms": 0,
            "responses": { "textDocument/hover": [abandoned] }
        }),
        &[("RUST_ANALYZER_MCP_REQUEST_TIMEOUT_SECS", "1")],
    );
    // Start rust-analyzer first, so the clock below is on the request alone.
    server.tool_payload(
        "rust_analyzer_symbols",
        json!({ "file_path": "src/lib.rs" }),
    );

    let started = Instant::now();
    let error = server.tool_error(HOVER, hover_args());
    let took = started.elapsed();

    // Three attempts of 700 ms each would take 2.1 s.
    assert!(
        took < Duration::from_millis(1700),
        "the request took {took:?}: {error}"
    );
    assert!(
        error.contains("LSP request timeout: textDocument/hover"),
        "hover answered: {error}"
    );
}

/// Changing the workspace root shuts the old rust-analyzer down while every
/// other call on that workspace waits. One that no longer answers is killed
/// anyway, so it gets a few seconds for a clean exit, not a request timeout.
#[test]
fn a_rust_analyzer_that_ignores_shutdown_does_not_hold_up_a_change_of_workspace() {
    let (dir, _lib) = scratch_crate();
    let (other, _other_lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({
            "quiescent_after_ms": 0,
            "responses": { "shutdown": [{ "hang": true }] }
        }),
        &[("RUST_ANALYZER_MCP_REQUEST_TIMEOUT_SECS", "25")],
    );
    server.tool_payload(
        "rust_analyzer_symbols",
        json!({ "file_path": "src/lib.rs" }),
    );

    let started = Instant::now();
    let response = server.call_tool(
        "rust_analyzer_set_workspace",
        json!({ "workspace_path": other.path().display().to_string() }),
    );
    let took = started.elapsed();

    assert!(
        response.get("error").is_none(),
        "set_workspace failed: {response}"
    );
    assert!(
        took < Duration::from_secs(12),
        "changing the workspace took {took:?}"
    );
}

/// A rust-analyzer that is alive and has stopped reading, with a second call
/// stuck writing more to it than a pipe holds, and holding the way in.
struct Deaf {
    server: DirectServer,
    /// The hover that reached rust-analyzer before it stopped reading.
    heard: u64,
    /// The call whose write cannot get through.
    stuck: u64,
    /// The process id of that rust-analyzer.
    process: u64,
    _dir: tempfile::TempDir,
}

/// What the stuck call is writing.
enum Stuck {
    /// A document being opened; the call holds the list of open documents too.
    Document,
    /// A request.
    Request,
}

fn a_rust_analyzer_that_stopped_reading(request_timeout_secs: &str, stuck: Stuck) -> Deaf {
    let (dir, _lib) = scratch_crate();
    std::fs::write(dir.path().join("src/big.rs"), "// filler\n".repeat(200_000))
        .expect("big.rs is writable");
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({ "quiescent_after_ms": 0, "stop_reading_after": "textDocument/hover" }),
        &[(
            "RUST_ANALYZER_MCP_REQUEST_TIMEOUT_SECS",
            request_timeout_secs,
        )],
    );
    server.tool_payload(
        "rust_analyzer_symbols",
        json!({ "file_path": "src/lib.rs" }),
    );
    let process = server.scripted_log()[0]["started"]
        .as_u64()
        .expect("the scripted rust-analyzer logs its process id first");

    let heard = server.start_tool(HOVER, hover_args());
    let asked = Instant::now();
    while server.received_count("textDocument/hover") == 0 {
        assert!(
            asked.elapsed() < Duration::from_secs(30),
            "the hover never reached rust-analyzer"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let stuck = match stuck {
        Stuck::Document => server.start_tool(
            "rust_analyzer_symbols",
            json!({ "file_path": "src/big.rs" }),
        ),
        Stuck::Request => server.start_tool(
            "rust_analyzer_workspace_symbol",
            json!({ "query": "q".repeat(2_000_000) }),
        ),
    };
    // Long enough for that call to have got as far as writing.
    std::thread::sleep(Duration::from_millis(300));
    Deaf {
        server,
        heard,
        stuck,
        process,
        _dir: dir,
    }
}

fn error_of(response: Option<serde_json::Value>, what: &str) -> String {
    let response = response.unwrap_or_else(|| panic!("{what} was never answered"));
    response["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("{what} was expected to fail but answered: {response}"))
        .to_string()
}

fn is_running(process: u64) -> bool {
    std::path::Path::new(&format!("/proc/{process}")).exists()
}

/// The limit on a request holds for its caller whatever rust-analyzer does,
/// also when telling it to stop, or asking it at all, means waiting behind a
/// write that does not get through.
#[test]
fn a_caller_is_let_go_when_its_time_is_up_though_rust_analyzer_stopped_reading() {
    let mut deaf = a_rust_analyzer_that_stopped_reading("2", Stuck::Document);
    // Asked for now, this one cannot even be written.
    let unheard = deaf.server.start_tool(HOVER, hover_args());

    let limit = Duration::from_secs(15);
    let heard = error_of(
        deaf.server.response_within(deaf.heard, limit),
        "the hover rust-analyzer heard",
    );
    assert!(
        heard.contains("LSP request timeout: textDocument/hover"),
        "the hover rust-analyzer heard answered: {heard}"
    );
    error_of(
        deaf.server.response_within(unheard, limit),
        "the hover that could not be written",
    );
}

/// A write that does not get through means rust-analyzer no longer reads. The
/// call fails, and since what was written in part cannot be taken back, that
/// rust-analyzer is ended and the next call gets a new one.
#[test]
fn a_document_that_cannot_be_written_fails_its_call_and_rust_analyzer_is_started_anew() {
    let mut deaf = a_rust_analyzer_that_stopped_reading("2", Stuck::Document);

    let stuck = error_of(
        deaf.server
            .response_within(deaf.stuck, Duration::from_secs(15)),
        "the call that opened the large document",
    );
    assert!(
        stuck.contains("stopped reading"),
        "the call that opened the large document answered: {stuck}"
    );

    // The exit is noticed within the monitor's next look.
    let ended = Instant::now();
    while is_running(deaf.process) {
        assert!(
            ended.elapsed() < Duration::from_secs(10),
            "the rust-analyzer that stopped reading is still running"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    std::thread::sleep(Duration::from_secs(1));
    deaf.server.tool_payload(
        "rust_analyzer_symbols",
        json!({ "file_path": "src/lib.rs" }),
    );
}

/// Shutting rust-analyzer down ends with killing it, and has to get there
/// also when nothing can be written to it any more: here a request is stuck
/// in the way in, with far longer to go than a shutdown is given.
#[test]
fn a_rust_analyzer_that_stopped_reading_is_killed_all_the_same_on_a_change_of_workspace() {
    let mut deaf = a_rust_analyzer_that_stopped_reading("60", Stuck::Request);
    let (other, _other_lib) = scratch_crate();

    let change = deaf.server.start_tool(
        "rust_analyzer_set_workspace",
        json!({ "workspace_path": other.path().display().to_string() }),
    );
    let response = deaf
        .server
        .response_within(change, Duration::from_secs(20))
        .expect("the change of workspace was never answered");

    assert!(
        response.get("error").is_none(),
        "set_workspace failed: {response}"
    );
    assert!(
        !is_running(deaf.process),
        "the rust-analyzer that stopped reading is still running"
    );
}
