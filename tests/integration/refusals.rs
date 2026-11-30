//! rust-analyzer has several ways of not answering a request: it abandons it
//! because the code changed underneath ("content modified"), cancels it, fails
//! it, or its handler panics. None of these says anything about the code, so
//! none of them may come back as `null` or an empty list, which a caller reads
//! as "nothing there". A real miss — a position that is not on a symbol —
//! stays `null`.
//!
//! These tests run against the scripted rust-analyzer, which refuses on cue.

use super::direct::{scratch_crate, DirectServer};
use serde_json::{json, Value};

fn at_origin() -> Value {
    json!({ "file_path": "src/lib.rs", "line": 0, "character": 7 })
}

fn refusal(code: i64, message: &str) -> Value {
    json!({ "error": { "code": code, "message": message } })
}

/// A server whose rust-analyzer is loaded at once and answers as scripted.
fn server_answering(dir: &std::path::Path, responses: Value) -> DirectServer {
    DirectServer::spawn_scripted(
        dir,
        json!({ "quiescent_after_ms": 0, "responses": responses }),
        &[],
    )
}

#[test]
fn a_request_abandoned_because_the_code_changed_is_asked_again() {
    let (dir, _lib) = scratch_crate();
    let mut server = server_answering(
        dir.path(),
        json!({ "textDocument/hover": [
            refusal(-32801, "content modified"),
            refusal(-32801, "content modified"),
            { "result": { "contents": { "kind": "markdown", "value": "fn answer() -> u32" } } }
        ]}),
    );

    let hover = server.tool_payload("rust_analyzer_hover", at_origin());

    assert_eq!(hover["contents"]["value"], "fn answer() -> u32");
    assert_eq!(server.received_count("textDocument/hover"), 3);
}

#[test]
fn a_request_abandoned_every_time_is_an_error_after_three_attempts() {
    let (dir, _lib) = scratch_crate();
    let mut server = server_answering(
        dir.path(),
        json!({ "textDocument/references": [refusal(-32801, "content modified")] }),
    );

    let error = server.tool_error("rust_analyzer_references", at_origin());

    assert!(
        error.contains("code changed"),
        "references answered: {error}"
    );
    assert_eq!(server.received_count("textDocument/references"), 3);
}

#[test]
fn a_cancelled_a_failed_and_a_panicked_request_are_errors() {
    let (dir, _lib) = scratch_crate();
    let mut server = server_answering(
        dir.path(),
        json!({
            "textDocument/references": [refusal(-32802, "server cancelled the request")],
            "textDocument/definition": [refusal(-32803, "the request could not be carried out")],
            "textDocument/hover": [refusal(-32603, "request handler panicked: index out of bounds")]
        }),
    );

    let error = server.tool_error("rust_analyzer_references", at_origin());
    assert!(error.contains("cancelled"), "references answered: {error}");

    let error = server.tool_error("rust_analyzer_definition", at_origin());
    assert!(
        error.contains("the request could not be carried out"),
        "definition answered: {error}"
    );

    let error = server.tool_error("rust_analyzer_hover", at_origin());
    assert!(
        error.contains("index out of bounds"),
        "hover answered: {error}"
    );
}

#[test]
fn a_position_that_is_not_on_a_symbol_stays_a_miss() {
    let (dir, _lib) = scratch_crate();
    let mut server = server_answering(
        dir.path(),
        json!({
            "textDocument/hover": [refusal(-32603, "Invalid offset")],
            "rust-analyzer/expandMacro": [refusal(-32601, "unknown request")]
        }),
    );

    assert!(server
        .tool_payload("rust_analyzer_hover", at_origin())
        .is_null());
    assert!(server
        .tool_payload("rust_analyzer_expand_macro", at_origin())
        .is_null());
}

#[test]
fn a_refused_rename_says_why_and_a_position_without_a_symbol_stays_a_miss() {
    let (dir, _lib) = scratch_crate();
    let mut server = server_answering(
        dir.path(),
        json!({ "textDocument/rename": [
            refusal(-32602, "Invalid name `1`: not an identifier"),
            refusal(-32602, "No references found at position")
        ]}),
    );
    let mut args = at_origin();
    args["new_name"] = json!("1");

    let error = server.tool_error("rust_analyzer_rename", args.clone());
    assert!(
        error.contains("Invalid name `1`: not an identifier"),
        "rename answered: {error}"
    );

    assert!(server.tool_payload("rust_analyzer_rename", args).is_null());
}

#[test]
fn a_composite_names_the_part_that_failed_instead_of_showing_it_empty() {
    let (dir, _lib) = scratch_crate();
    let mut server = server_answering(
        dir.path(),
        json!({
            "textDocument/hover": [refusal(-32802, "server cancelled the request")],
            "textDocument/references": [refusal(-32803, "the request could not be carried out")]
        }),
    );

    let explored = server.tool_payload("rust_analyzer_explore_symbol", at_origin());
    assert!(
        explored["errors"]["hover"]
            .as_str()
            .is_some_and(|e| e.contains("cancelled")),
        "explore_symbol hid the failed hover: {explored}"
    );
    // A part that merely found nothing is not listed.
    assert!(explored["errors"].get("definition").is_none(), "{explored}");

    let impact = server.tool_payload("rust_analyzer_impact", at_origin());
    assert!(
        impact["references"]["error"]
            .as_str()
            .is_some_and(|e| e.contains("the request could not be carried out")),
        "impact hid the failed references: {impact}"
    );
    assert!(impact["tests"].get("error").is_none(), "{impact}");
}

#[test]
fn get_type_by_name_says_why_it_has_no_detail_on_a_match_it_could_not_open() {
    let (dir, _lib) = scratch_crate();
    let gone = format!("file://{}/src/gone.rs", dir.path().display());
    let mut server = server_answering(
        dir.path(),
        json!({
            "workspace/symbol": [{ "result": [{
                "name": "Gone",
                "kind": 23,
                "location": {
                    "uri": gone,
                    "range": {
                        "start": { "line": 0, "character": 11 },
                        "end": { "line": 0, "character": 15 }
                    }
                }
            }]}]
        }),
    );

    let found = server.tool_payload("rust_analyzer_get_type_by_name", json!({ "name": "Gone" }));

    assert_eq!(
        found["primary"]["location"]["uri"],
        gone.as_str(),
        "{found}"
    );
    assert!(
        found["primary"]["errors"]["open"]
            .as_str()
            .is_some_and(|e| e.contains("gone.rs")),
        "get_type_by_name hid why there is no detail: {found}"
    );
}
