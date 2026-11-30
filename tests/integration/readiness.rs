//! While rust-analyzer loads a workspace it answers from whatever it has:
//! `null` for a hover, `[]` for references or a symbol search — the same
//! answers it gives for code nothing refers to. The tools that need the index
//! therefore wait for the load, and report the loading workspace as an error
//! when the wait runs out, instead of passing such an answer on.
//!
//! These tests run against the scripted rust-analyzer, which loads for exactly
//! as long as a test says.

use super::direct::{scratch_crate, DirectServer};
use serde_json::{json, Value};

const WAIT_ENV: &str = "RUST_ANALYZER_MCP_WORKSPACE_LOAD_WAIT_SECS";
const LOADING: &str = "still loading the workspace";

fn at_origin(file: &str) -> Value {
    json!({ "file_path": file, "line": 0, "character": 7 })
}

/// Index of the first log entry matching `pred`.
fn index_of(log: &[Value], pred: impl Fn(&Value) -> bool) -> Option<usize> {
    log.iter().position(pred)
}

fn saves_of(log: &[Value], file_name: &str) -> usize {
    log.iter()
        .filter(|e| {
            e["received"] == "textDocument/didSave"
                && e["params"]["textDocument"]["uri"]
                    .as_str()
                    .is_some_and(|u| u.ends_with(file_name))
        })
        .count()
}

#[test]
fn tools_that_need_the_index_report_a_loading_workspace_instead_of_an_empty_answer() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({ "quiescent_after_ms": null }),
        &[(WAIT_ENV, "1")],
    );

    for (tool, args) in [
        ("rust_analyzer_hover", at_origin("src/lib.rs")),
        ("rust_analyzer_references", at_origin("src/lib.rs")),
        ("rust_analyzer_explore_symbol", at_origin("src/lib.rs")),
        ("rust_analyzer_impact", at_origin("src/lib.rs")),
        // A formatting worked out before the load can be for the wrong
        // edition, and the caller writes it to the file.
        ("rust_analyzer_format", json!({ "file_path": "src/lib.rs" })),
        (
            "rust_analyzer_workspace_symbol",
            json!({ "query": "answer" }),
        ),
        (
            "rust_analyzer_get_type_by_name",
            json!({ "name": "answer" }),
        ),
    ] {
        let error = server.tool_error(tool, args);
        assert!(error.contains(LOADING), "{tool} answered: {error}");
    }

    // Nothing was asked of rust-analyzer on the callers' behalf.
    let asked: Vec<String> = server
        .received_methods()
        .into_iter()
        .filter(|m| {
            matches!(
                m.as_str(),
                "textDocument/hover"
                    | "textDocument/references"
                    | "textDocument/definition"
                    | "textDocument/formatting"
                    | "workspace/symbol"
                    | "textDocument/prepareCallHierarchy"
            )
        })
        .collect();
    assert_eq!(asked, Vec::<String>::new());

    // What one file alone answers stays available during the load.
    let response = server.call_tool(
        "rust_analyzer_symbols",
        json!({ "file_path": "src/lib.rs" }),
    );
    assert!(
        response.get("error").is_none(),
        "symbols failed: {response}"
    );
    assert_eq!(server.received_count("textDocument/documentSymbol"), 1);
}

#[test]
fn the_wait_ends_with_the_load_and_the_answer_is_passed_on() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({
            "quiescent_after_ms": 400,
            "responses": {
                "textDocument/hover": [
                    { "result": { "contents": { "kind": "markdown", "value": "fn answer() -> u32" } } }
                ]
            }
        }),
        &[],
    );

    let hover = server.tool_payload("rust_analyzer_hover", at_origin("src/lib.rs"));
    assert_eq!(hover["contents"]["value"], "fn answer() -> u32");

    // The request went out only after rust-analyzer reported the load as over.
    let log = server.scripted_log();
    let loaded = index_of(&log, |e| {
        e["sent"] == "serverStatus" && e["quiescent"] == true
    })
    .expect("the scripted rust-analyzer reported quiescent");
    let asked = index_of(&log, |e| e["received"] == "textDocument/hover")
        .expect("hover reached rust-analyzer");
    assert!(loaded < asked, "hover was sent during the load: {log:?}");
}

#[test]
fn a_save_is_held_back_during_the_load_and_sent_once_afterwards() {
    let (dir, _lib) = scratch_crate();
    std::fs::write(dir.path().join("src/late.rs"), "pub fn late() {}\n").unwrap();
    let mut server =
        DirectServer::spawn_scripted(dir.path(), json!({ "quiescent_after_ms": 400 }), &[]);

    // Opened during the load: no save may reach rust-analyzer before it is over.
    server.tool_payload("rust_analyzer_hover", at_origin("src/lib.rs"));
    let log = server.scripted_log();
    let loaded = index_of(&log, |e| {
        e["sent"] == "serverStatus" && e["quiescent"] == true
    })
    .expect("the scripted rust-analyzer reported quiescent");
    let opened = index_of(&log, |e| e["received"] == "textDocument/didOpen")
        .expect("the document was opened");
    assert!(
        opened < loaded,
        "the document was to be opened during the load: {log:?}"
    );
    assert_eq!(
        saves_of(&log[..loaded], "lib.rs"),
        0,
        "saved during the load: {log:?}"
    );

    // The owed save follows on the document's next use, and only once.
    server.tool_payload("rust_analyzer_hover", at_origin("src/lib.rs"));
    server.tool_payload("rust_analyzer_hover", at_origin("src/lib.rs"));
    assert_eq!(saves_of(&server.scripted_log(), "lib.rs"), 1);

    // A document opened in a loaded workspace is saved right away.
    server.call_tool(
        "rust_analyzer_symbols",
        json!({ "file_path": "src/late.rs" }),
    );
    assert_eq!(saves_of(&server.scripted_log(), "late.rs"), 1);
}

#[test]
fn an_edit_is_refused_during_the_load_even_with_the_wait_turned_off() {
    let (dir, lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({ "quiescent_after_ms": null }),
        &[(WAIT_ENV, "0")],
    );

    // With the wait off, a read is answered from whatever is loaded ...
    let hover = server.tool_payload("rust_analyzer_hover", at_origin("src/lib.rs"));
    assert!(hover.is_null());
    assert_eq!(server.received_count("textDocument/hover"), 1);

    // ... but nothing that gets applied is worked out from a partial index.
    let mut rename = at_origin("src/lib.rs");
    rename["new_name"] = json!("reply");
    let error = server.tool_error("rust_analyzer_rename", rename);
    assert!(error.contains(LOADING), "rename answered: {error}");
    assert_eq!(server.received_count("textDocument/rename"), 0);

    let error = server.tool_error(
        "rust_analyzer_move_file",
        json!({ "from": "src/lib.rs", "to": "src/moved.rs" }),
    );
    assert!(error.contains(LOADING), "move_file answered: {error}");
    assert_eq!(server.received_count("workspace/willRenameFiles"), 0);
    assert!(
        lib.exists(),
        "the file was moved although the move was refused"
    );
}

#[test]
fn diagnostics_wait_for_the_load_and_then_report_what_there_is() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({ "quiescent_after_ms": null }),
        &[(WAIT_ENV, "1")],
    );

    let response = server.call_tool(
        "rust_analyzer_diagnostics",
        json!({ "file_path": "src/lib.rs" }),
    );
    assert!(
        response.get("error").is_none(),
        "diagnostics failed: {response}"
    );
}
