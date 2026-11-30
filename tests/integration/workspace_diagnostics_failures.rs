//! `workspace_diagnostics` has a fallback for a rust-analyzer that does not
//! offer `workspace/diagnostic`: the diagnostics of the documents it has open.
//! That fallback must not kick in when the request simply failed — the result
//! would be an empty or outdated report, which reads as "the workspace is
//! clean".

use super::direct::{scratch_crate, DirectServer};
use serde_json::json;

#[test]
fn an_unanswered_request_fails_the_call_instead_of_reporting_a_clean_workspace() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({
            "quiescent_after_ms": 0,
            "responses": { "workspace/diagnostic": [{ "hang": true }] }
        }),
        &[("RUST_ANALYZER_MCP_REQUEST_TIMEOUT_SECS", "1")],
    );

    let error = server.tool_error("rust_analyzer_workspace_diagnostics", json!({}));

    assert!(
        error.contains("timeout"),
        "workspace_diagnostics answered: {error}"
    );
}

#[test]
fn a_rust_analyzer_that_exits_over_the_request_fails_the_call() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({
            "quiescent_after_ms": 0,
            "responses": { "workspace/diagnostic": [{ "die": { "code": 3 } }] }
        }),
        &[],
    );

    let error = server.tool_error("rust_analyzer_workspace_diagnostics", json!({}));

    assert!(
        error.contains("exited"),
        "workspace_diagnostics answered: {error}"
    );
}

/// The report is put together document by document when rust-analyzer does
/// not offer `workspace/diagnostic` — which rust-analyzer does not. A document
/// whose own request failed must fail the call rather than drop out of the
/// report, where its absence would read as "nothing wrong with it".
#[test]
fn a_document_that_cannot_be_asked_about_fails_the_call_instead_of_dropping_out() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({
            "quiescent_after_ms": 0,
            "responses": {
                "workspace/diagnostic": [
                    { "error": { "code": -32601, "message": "unknown request" } }
                ],
                "textDocument/diagnostic": [{ "hang": true }]
            }
        }),
        &[("RUST_ANALYZER_MCP_REQUEST_TIMEOUT_SECS", "1")],
    );
    server.call_tool(
        "rust_analyzer_symbols",
        json!({ "file_path": "src/lib.rs" }),
    );

    let error = server.tool_error("rust_analyzer_workspace_diagnostics", json!({}));

    assert!(
        error.contains("timeout"),
        "workspace_diagnostics answered: {error}"
    );
}

#[test]
fn a_rust_analyzer_without_the_request_still_gets_the_per_document_report() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({
            "quiescent_after_ms": 0,
            "responses": {
                "workspace/diagnostic": [
                    { "error": { "code": -32601, "message": "unknown request" } }
                ]
            }
        }),
        &[],
    );
    server.call_tool(
        "rust_analyzer_symbols",
        json!({ "file_path": "src/lib.rs" }),
    );

    let response = server.call_tool("rust_analyzer_workspace_diagnostics", json!({}));

    assert!(
        response.get("error").is_none(),
        "the fallback failed: {response}"
    );
    assert_eq!(server.received_count("textDocument/diagnostic"), 1);
}
