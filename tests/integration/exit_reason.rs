//! When rust-analyzer exits, what it wrote last and how it exited is the only
//! account of why. A bare "rust-analyzer process exited" in the tool result
//! sends the reader to a log that, at the default log level, does not have it
//! either.

use super::direct::{scratch_crate, DirectServer};
use serde_json::json;

#[test]
fn a_rust_analyzer_that_dies_over_a_request_is_reported_with_its_last_words() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({
            "quiescent_after_ms": 0,
            "responses": { "textDocument/hover": [{ "die": {
                "stderr": "thread 'main' panicked at crates/hir/src/lib.rs:1:1:\nindex out of bounds\n",
                "code": 101
            }}]}
        }),
        &[],
    );

    let error = server.tool_error(
        "rust_analyzer_hover",
        json!({ "file_path": "src/lib.rs", "line": 0, "character": 7 }),
    );

    assert!(
        error.contains("index out of bounds"),
        "hover answered: {error}"
    );
    assert!(
        error.contains("exit status: 101"),
        "hover answered: {error}"
    );
}

#[test]
fn a_rust_analyzer_that_cannot_even_start_is_reported_with_its_last_words() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({
            "responses": { "initialize": [{ "die": {
                "stderr": "rust-analyzer is not installed on toolchain 1.99.0\n",
                "code": 1
            }}]}
        }),
        &[],
    );

    let error = server.tool_error(
        "rust_analyzer_symbols",
        json!({ "file_path": "src/lib.rs" }),
    );

    assert!(
        error.contains("rust-analyzer is not installed on toolchain 1.99.0"),
        "symbols answered: {error}"
    );
    assert!(
        error.contains("exit status: 1"),
        "symbols answered: {error}"
    );
}
