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
