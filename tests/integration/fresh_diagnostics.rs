//! Diagnostics have to be about the code as it is now, and say so when they
//! could not be: an empty list reads as "compiles".
//!
//! The compiler's diagnostics only ever arrive as the results of a cargo check,
//! so a diagnostics call asks rust-analyzer for one, waits for it, and marks
//! the answer when the wait was cut short.

use super::direct::{scratch_crate, DirectServer};
use serde_json::{json, Value};

/// Two mutable borrows alive at once: an error only the compiler's borrow
/// checker finds, which rust-analyzer's own analysis says nothing about.
const DOUBLE_BORROW: &str = "\npub fn double_borrow() {\n    let mut numbers = vec![1];\n    \
     let first = &mut numbers;\n    let second = &mut numbers;\n    first.push(2);\n    \
     second.push(3);\n}\n";

const CLEAN: &str = "pub fn answer() -> u32 {\n    42\n}\n";

fn error_codes(diagnostics: &Value) -> Vec<String> {
    diagnostics["diagnostics"]
        .as_array()
        .expect("a diagnostics list")
        .iter()
        .filter(|diagnostic| diagnostic["severity"] == "error")
        .map(|diagnostic| diagnostic["code"].as_str().unwrap_or("").to_string())
        .collect()
}

/// A compiler error as rust-analyzer would publish it.
fn published_error(code: &str) -> Value {
    json!({
        "severity": 1,
        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 3 } },
        "message": "the compiler objects",
        "code": code,
        "source": "rustc"
    })
}

#[test]
fn diagnostics_are_about_the_file_as_it_is_on_disk_now() {
    let (dir, lib) = scratch_crate();
    let mut server = DirectServer::spawn(dir.path(), &[]);
    let ask = json!({ "file_path": "src/lib.rs" });

    let clean = server.tool_payload("rust_analyzer_diagnostics", ask.clone());
    assert_eq!(error_codes(&clean), Vec::<String>::new(), "{clean}");
    assert_eq!(clean["complete"], true, "{clean}");
    assert!(clean.get("note").is_none(), "{clean}");

    std::fs::write(&lib, format!("{CLEAN}{DOUBLE_BORROW}")).unwrap();
    let broken = server.tool_payload("rust_analyzer_diagnostics", ask.clone());
    assert!(
        error_codes(&broken).contains(&"E0499".to_string()),
        "one call after the edit must show the compiler's error: {broken}"
    );
    assert_eq!(broken["complete"], true, "{broken}");
    let from_the_compiler = broken["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|diagnostic| diagnostic["code"] == "E0499")
        .unwrap();
    assert_eq!(from_the_compiler["source"], "rustc");
    assert!(
        from_the_compiler["data"]["rendered"]
            .as_str()
            .is_some_and(|rendered| rendered.contains("E0499")),
        "the compiler's own rendering is passed on: {from_the_compiler}"
    );

    std::fs::write(&lib, CLEAN).unwrap();
    let fixed = server.tool_payload("rust_analyzer_diagnostics", ask);
    assert_eq!(error_codes(&fixed), Vec::<String>::new(), "{fixed}");
    assert_eq!(fixed["complete"], true, "{fixed}");
}

#[test]
fn workspace_diagnostics_show_a_crate_that_does_not_build_without_a_file_opened() {
    let (dir, lib) = scratch_crate();
    std::fs::write(&lib, format!("{CLEAN}{DOUBLE_BORROW}")).unwrap();
    let mut server = DirectServer::spawn(dir.path(), &[]);

    let report = server.tool_payload("rust_analyzer_workspace_diagnostics", json!({}));

    assert_eq!(report["complete"], true, "{report}");
    assert!(
        report["summary"]["total_errors"].as_u64().unwrap_or(0) >= 1,
        "a crate that does not build must not look clean: {report}"
    );
    let files = report["files"].as_object().expect("files by URI");
    assert!(
        files.keys().any(|uri| uri.ends_with("/src/lib.rs")),
        "the file with the error is listed although nobody opened it: {report}"
    );
}

#[test]
fn workspace_diagnostics_follow_an_edit_to_a_file_nobody_opened() {
    let (dir, lib) = scratch_crate();
    let mut server = DirectServer::spawn(dir.path(), &[]);

    let clean = server.tool_payload("rust_analyzer_workspace_diagnostics", json!({}));
    assert_eq!(clean["summary"]["total_errors"], 0, "{clean}");
    assert_eq!(clean["complete"], true, "{clean}");

    std::fs::write(&lib, format!("{CLEAN}{DOUBLE_BORROW}")).unwrap();
    let broken = server.tool_payload("rust_analyzer_workspace_diagnostics", json!({}));
    assert!(
        broken["summary"]["total_errors"].as_u64().unwrap_or(0) >= 1,
        "one call after the edit must show the compiler's error: {broken}"
    );

    std::fs::write(&lib, CLEAN).unwrap();
    let fixed = server.tool_payload("rust_analyzer_workspace_diagnostics", json!({}));
    assert_eq!(fixed["summary"]["total_errors"], 0, "{fixed}");
    assert_eq!(fixed["complete"], true, "{fixed}");
}

#[test]
fn a_check_that_does_not_end_in_time_marks_the_answer_incomplete() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({
            "quiescent_after_ms": 0,
            "checks": { "runs": [{ "begin_after_ms": 10, "end_after_ms": null }] }
        }),
        &[("RUST_ANALYZER_MCP_REQUEST_TIMEOUT_SECS", "1")],
    );

    let report = server.tool_payload(
        "rust_analyzer_diagnostics",
        json!({ "file_path": "src/lib.rs" }),
    );

    assert_eq!(report["complete"], false, "{report}");
    assert!(
        report["note"]
            .as_str()
            .is_some_and(|note| note.contains("had not finished")),
        "an unfinished check must be named: {report}"
    );

    let workspace = server.tool_payload("rust_analyzer_workspace_diagnostics", json!({}));
    assert_eq!(workspace["complete"], false, "{workspace}");
    assert!(workspace["note"].is_string(), "{workspace}");
}

#[test]
fn a_check_that_never_starts_marks_the_answer_incomplete_and_is_not_waited_for_twice() {
    let (dir, _lib) = scratch_crate();
    let mut server =
        DirectServer::spawn_scripted(dir.path(), json!({ "quiescent_after_ms": 0 }), &[]);
    let ask = json!({ "file_path": "src/lib.rs" });

    let report = server.tool_payload("rust_analyzer_diagnostics", ask.clone());
    assert_eq!(report["complete"], false, "{report}");
    assert!(
        report["note"]
            .as_str()
            .is_some_and(|note| note.contains("did not start")),
        "a check that never started must be named: {report}"
    );
    let asked_first = server.received_count("rust-analyzer/runFlycheck");
    assert!(
        asked_first > 1,
        "a check that does not start is asked for again, got {asked_first} request(s)"
    );

    // A rust-analyzer that has never reported a check is not waited for again.
    let again = server.tool_payload("rust_analyzer_diagnostics", ask);
    assert_eq!(again["complete"], false, "{again}");
    assert_eq!(
        server.received_count("rust-analyzer/runFlycheck"),
        asked_first + 1
    );
}

#[test]
fn a_workspace_still_loading_marks_the_answer_incomplete_and_is_not_asked_to_check() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({ "quiescent_after_ms": null }),
        &[("RUST_ANALYZER_MCP_WORKSPACE_LOAD_WAIT_SECS", "1")],
    );

    let report = server.tool_payload(
        "rust_analyzer_diagnostics",
        json!({ "file_path": "src/lib.rs" }),
    );

    assert_eq!(report["complete"], false, "{report}");
    assert!(
        report["note"]
            .as_str()
            .is_some_and(|note| note.contains("still loading")),
        "a loading workspace must be named: {report}"
    );
    assert_eq!(server.received_count("rust-analyzer/runFlycheck"), 0);
    assert_eq!(server.received_count("textDocument/didSave"), 0);
}

#[test]
fn a_cancelled_check_is_not_taken_for_the_one_that_follows_it() {
    let (dir, _lib) = scratch_crate();
    // The first check ends at once, the way a check ends that is cancelled to
    // make way for another; the one that follows it finds the error.
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({
            "quiescent_after_ms": 0,
            "checks": { "runs": [
                { "begin_after_ms": 10, "end_after_ms": 10 },
                { "begin_after_ms": 150, "end_after_ms": 150, "publish": [published_error("E0499")] }
            ] }
        }),
        &[],
    );

    let report = server.tool_payload(
        "rust_analyzer_diagnostics",
        json!({ "file_path": "src/lib.rs" }),
    );

    assert_eq!(error_codes(&report), ["E0499"], "{report}");
    assert_eq!(report["complete"], true, "{report}");
}

#[test]
fn checks_turned_off_are_not_asked_for_and_the_answer_says_what_is_missing() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted_with_options(
        dir.path(),
        json!({
            "quiescent_after_ms": 0,
            "checks": { "runs": [{ "begin_after_ms": 10, "end_after_ms": 10 }] }
        }),
        &["--config", "checkOnSave=false"],
        &[],
    );

    let report = server.tool_payload(
        "rust_analyzer_diagnostics",
        json!({ "file_path": "src/lib.rs" }),
    );

    assert_eq!(server.received_count("rust-analyzer/runFlycheck"), 0);
    assert!(
        report["note"]
            .as_str()
            .is_some_and(|note| note.contains("turned off")),
        "an answer without the compiler's diagnostics must say so: {report}"
    );
}

/// With `check.workspace=false` rust-analyzer checks the package of a file it
/// is given and nothing when it is given none, so there is no check to wait
/// for on behalf of the whole workspace.
#[test]
fn a_workspace_report_without_a_workspace_wide_check_says_so_and_does_not_wait_for_one() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted_with_options(
        dir.path(),
        json!({ "quiescent_after_ms": 0 }),
        &["--config", "check.workspace=false"],
        &[],
    );

    let report = server.tool_payload("rust_analyzer_workspace_diagnostics", json!({}));

    assert_eq!(report["complete"], false, "{report}");
    assert!(
        report["note"]
            .as_str()
            .is_some_and(|note| note.contains("check.workspace")),
        "the setting that keeps the whole workspace from being checked must be named: {report}"
    );
    assert_eq!(server.received_count("rust-analyzer/runFlycheck"), 0);
}

#[test]
fn callers_that_arrive_together_do_not_cancel_each_others_checks() {
    let (dir, _lib) = scratch_crate();
    let mut server = DirectServer::spawn_scripted(
        dir.path(),
        json!({
            "quiescent_after_ms": 0,
            "checks": { "runs": [
                { "begin_after_ms": 20, "end_after_ms": 300, "publish": [published_error("E0499")] }
            ] }
        }),
        &[],
    );
    let ask = (
        "rust_analyzer_diagnostics",
        json!({ "file_path": "src/lib.rs" }),
    );

    let reports = server.tool_payloads_at_once(&[ask.clone(), ask.clone(), ask.clone(), ask]);

    for report in &reports {
        assert_eq!(error_codes(report), ["E0499"], "{report}");
        assert_eq!(report["complete"], true, "{report}");
    }
    // One check for whoever asked first, and at most one more for those who
    // arrived while it was already under way and so may postdate its start.
    let asked = server.received_count("rust-analyzer/runFlycheck");
    assert!(
        (1..=2).contains(&asked),
        "four callers set off {asked} check requests"
    );
}
