//! Fresh diagnostics against the real rust-analyzer, on a crate whose every
//! cargo check takes a fixed time: what callers do to each other while a check
//! is under way cannot be seen on a crate that checks in an instant.
//!
//! Each test here waits for real checks. With a check of [`CHECK_SECS`] seconds
//! a test takes between two and seven of them, under twenty seconds.

use super::direct::DirectServer;
use serde_json::{json, Value};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const DIAGNOSTICS: &str = "rust_analyzer_diagnostics";
const SYMBOLS: &str = "rust_analyzer_symbols";

/// How long one cargo check of the crate takes at least.
const CHECK_SECS: u64 = 2;

/// Modules beside `a` and `b` that a test can open one after the other.
const EXTRA_MODULES: usize = 12;

/// A crate whose build script sleeps and names a file that does not exist as
/// what it depends on: cargo then runs it again for every check, so every
/// check takes that long, however little there is to compile.
fn slow_crate() -> TempDir {
    let dir = TempDir::new().expect("temp dir");
    let root = dir.path();
    std::fs::create_dir(root.join("src")).expect("src is creatable");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"slow\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n",
    )
    .expect("Cargo.toml is writable");
    std::fs::write(
        root.join("build.rs"),
        format!(
            "fn main() {{\n    std::thread::sleep(std::time::Duration::from_secs({CHECK_SECS}));\n    \
             println!(\"cargo:rerun-if-changed=no-such-file\");\n}}\n"
        ),
    )
    .expect("build.rs is writable");
    let mut lib = String::from("pub mod a;\npub mod b;\n");
    for n in 0..EXTRA_MODULES {
        lib.push_str(&format!("pub mod m{n};\n"));
        write(
            root,
            &format!("src/m{n}.rs"),
            &format!("pub fn m{n}() {{}}\n"),
        );
    }
    write(root, "src/lib.rs", &lib);
    write(root, "src/a.rs", "pub fn a() -> u32 {\n    1\n}\n");
    write(root, "src/b.rs", "pub fn b() -> u32 {\n    2\n}\n");
    dir
}

fn write(root: &Path, file: &str, content: &str) {
    std::fs::write(root.join(file), content).unwrap_or_else(|e| panic!("{file}: {e}"));
}

fn payload_of(response: &Value) -> Value {
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no tool result in {response}"));
    serde_json::from_str(text).expect("the tool result is JSON")
}

/// A first diagnostics call, so that what is timed afterwards is neither the
/// load nor the compiling of the build script.
fn warmed_up(dir: &TempDir, envs: &[(&str, &str)]) -> DirectServer {
    let mut server = DirectServer::spawn(dir.path(), envs);
    let first = server.tool_payload(DIAGNOSTICS, json!({ "file_path": "src/a.rs" }));
    assert_eq!(first["complete"], true, "{first}");
    server
}

#[test]
fn callers_on_different_files_are_both_served_by_the_checks_that_run() {
    let dir = slow_crate();
    let mut server = warmed_up(&dir, &[]);

    let asked = Instant::now();
    let on_a = server.start_tool(DIAGNOSTICS, json!({ "file_path": "src/a.rs" }));
    let on_b = server.start_tool(DIAGNOSTICS, json!({ "file_path": "src/b.rs" }));
    let answers = server.responses_of(&[on_a, on_b]);
    let took = asked.elapsed();

    for answer in &answers {
        let report = payload_of(answer);
        assert_eq!(report["complete"], true, "{report}");
    }
    // One check serves both, or the second caller has one of its own; a check
    // each that the other cancels would take far longer, or never complete.
    assert!(
        took < Duration::from_secs(CHECK_SECS * 5 + 5),
        "two callers were served in {took:?}"
    );
}

/// Opening a document must not start the check over: a caller waiting for its
/// check would wait for as long as other calls keep opening files.
#[test]
fn a_check_is_not_started_over_by_calls_that_open_other_files() {
    let dir = slow_crate();
    // Less time than the opening below goes on for, and several times what
    // one check takes, so that a loaded machine does not fail the test.
    let mut server = warmed_up(&dir, &[("RUST_ANALYZER_MCP_REQUEST_TIMEOUT_SECS", "10")]);

    let waiting = server.start_tool(DIAGNOSTICS, json!({ "file_path": "src/a.rs" }));
    // A new file every second, closer together than a check takes.
    let mut calls = vec![waiting];
    for n in 0..EXTRA_MODULES {
        std::thread::sleep(Duration::from_secs(1));
        calls.push(server.start_tool(SYMBOLS, json!({ "file_path": format!("src/m{n}.rs") })));
    }
    let answers = server.responses_of(&calls);

    let report = payload_of(&answers[0]);
    assert_eq!(
        report["complete"], true,
        "the check never got to its end while files were being opened: {report}"
    );
}

/// A file of its own changing is a reason to distrust a report; another file
/// changing is another caller at work, and no reason at all.
#[test]
fn a_change_to_another_file_during_the_check_does_not_unsettle_the_report() {
    let dir = slow_crate();
    let mut server = warmed_up(&dir, &[]);
    server.tool_payload(SYMBOLS, json!({ "file_path": "src/b.rs" }));

    let waiting = server.start_tool(DIAGNOSTICS, json!({ "file_path": "src/a.rs" }));
    std::thread::sleep(Duration::from_millis(700));
    write(dir.path(), "src/b.rs", "pub fn b() -> u32 {\n    22\n}\n");
    // The next call finds `b.rs` changed on disk and tells rust-analyzer.
    let other = server.start_tool(SYMBOLS, json!({ "file_path": "src/b.rs" }));
    let answers = server.responses_of(&[waiting, other]);

    let report = payload_of(&answers[0]);
    assert_eq!(
        report["complete"], true,
        "an edit to another file was held against the report: {report}"
    );
}
