//! `move_file` rewrites other files and then moves one. When any of that
//! cannot be done, the workspace has to be left as it was found: a `mod`
//! declaration that names a file which did not move is a crate that no longer
//! builds. And what it cannot do right is refused before anything is touched,
//! or said in the answer.

use super::direct::DirectServer;
use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tempfile::TempDir;

const MOVE: &str = "rust_analyzer_move_file";
const RENAMES: &str = "workspace/willRenameFiles";

/// `src/lib.rs` declares `inner` inline, so the file of `inner::a` lies in
/// `src/inner/` while the declaration that names it lies in `src/lib.rs`: an
/// edit and a move in two directories.
const LIB: &str = "pub mod inner {\n    pub mod a;\n}\n";

struct Crate {
    _temp: TempDir,
    root: PathBuf,
    /// Directories made read-only, to be opened again so the temp directory
    /// can be removed.
    locked: Vec<PathBuf>,
}

impl Crate {
    fn new() -> Self {
        let temp = TempDir::new().expect("temp dir");
        let root = temp.path().canonicalize().expect("temp dir resolves");
        std::fs::create_dir_all(root.join("src/inner")).expect("src/inner is creatable");
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"scratch\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("Cargo.toml is writable");
        std::fs::write(root.join("src/lib.rs"), LIB).expect("lib.rs is writable");
        std::fs::write(root.join("src/inner/a.rs"), "pub fn a() {}\n").expect("a.rs is writable");
        Self {
            _temp: temp,
            root,
            locked: Vec::new(),
        }
    }

    /// Nothing can be created in, removed from or renamed within `dir` any more.
    fn make_read_only(&mut self, dir: &str) {
        let path = self.root.join(dir);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o555))
            .expect("permissions can be set");
        self.locked.push(path);
    }

    fn lib(&self) -> String {
        std::fs::read_to_string(self.root.join("src/lib.rs")).expect("lib.rs is readable")
    }

    /// What rust-analyzer answers a rename of `inner::a` to `inner::b` with.
    fn rename_a_to_b(&self) -> Value {
        json!({
            "documentChanges": [{
                "textDocument": {
                    "uri": format!("file://{}/src/lib.rs", self.root.display()),
                    "version": null
                },
                "edits": [{
                    "range": {
                        "start": { "line": 1, "character": 12 },
                        "end": { "line": 1, "character": 13 }
                    },
                    "newText": "b"
                }]
            }]
        })
    }

    fn server_answering(&self, renames: Value) -> DirectServer {
        DirectServer::spawn_scripted(
            &self.root,
            json!({ "quiescent_after_ms": 0, "responses": { RENAMES: renames } }),
            &[],
        )
    }
}

impl Drop for Crate {
    fn drop(&mut self) {
        for dir in &self.locked {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
        }
    }
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("directory is readable")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn a_move_whose_rename_fails_leaves_the_declaration_as_it_was() {
    let mut krate = Crate::new();
    // The declaration can be rewritten, the file cannot be renamed.
    krate.make_read_only("src/inner");
    let mut server = krate.server_answering(json!([{ "result": krate.rename_a_to_b() }]));

    let error = server.tool_error(
        MOVE,
        json!({ "from": "src/inner/a.rs", "to": "src/inner/b.rs" }),
    );

    assert_eq!(
        krate.lib(),
        LIB,
        "the declaration was rewritten although the file did not move ({error})"
    );
    assert_eq!(
        names_in(&krate.root.join("src/inner")),
        ["a.rs"],
        "the file is not where it was ({error})"
    );
    assert_eq!(
        names_in(&krate.root.join("src")),
        ["inner", "lib.rs"],
        "something was left beside the declaration ({error})"
    );
}

#[test]
fn a_move_whose_edit_cannot_be_written_moves_nothing() {
    let mut krate = Crate::new();
    std::fs::write(krate.root.join("src/a.rs"), "pub fn a() {}\n").expect("a.rs is writable");
    // Nothing can be created in `src`, not even beside `lib.rs`.
    krate.make_read_only("src");
    let mut server = krate.server_answering(json!([{ "result": krate.rename_a_to_b() }]));

    let error = server.tool_error(MOVE, json!({ "from": "src/a.rs", "to": "src/b.rs" }));

    assert_eq!(krate.lib(), LIB, "the declaration was rewritten ({error})");
    assert_eq!(
        names_in(&krate.root.join("src")),
        ["a.rs", "inner", "lib.rs"],
        "src is not as it was ({error})"
    );
}

#[test]
fn a_move_that_fails_leaves_none_of_the_directories_it_created() {
    let mut krate = Crate::new();
    krate.make_read_only("src/inner");
    let mut server = krate.server_answering(json!([{ "result": null }]));

    let error = server.tool_error(
        MOVE,
        json!({ "from": "src/inner/a.rs", "to": "src/new/deep/a.rs" }),
    );

    assert_eq!(
        names_in(&krate.root.join("src")),
        ["inner", "lib.rs"],
        "a directory made for the move was left behind ({error})"
    );
    assert_eq!(names_in(&krate.root.join("src/inner")), ["a.rs"], "{error}");
}

#[test]
fn a_move_into_itself_and_a_move_of_the_workspace_are_refused_before_anything_is_asked() {
    let krate = Crate::new();
    let mut server = krate.server_answering(json!([{ "result": null }]));

    let into_itself = server.tool_error(
        MOVE,
        json!({ "from": "src/inner", "to": "src/inner/deep/inner" }),
    );
    let the_root = server.tool_error(MOVE, json!({ "from": ".", "to": "elsewhere" }));

    assert!(
        into_itself.contains("inside the source"),
        "a move into itself answered: {into_itself}"
    );
    assert!(
        the_root.contains("workspace root"),
        "a move of the workspace answered: {the_root}"
    );
    assert_eq!(
        names_in(&krate.root.join("src/inner")),
        ["a.rs"],
        "a directory was created for a move that cannot be"
    );
    assert_eq!(
        server.received_count(RENAMES),
        0,
        "rust-analyzer was asked about a move that cannot be"
    );
}

#[test]
fn a_link_that_would_point_elsewhere_after_the_move_is_refused() {
    let krate = Crate::new();
    // `src/inner/alias.rs -> a.rs` means `src/inner/a.rs` only where it lies.
    std::os::unix::fs::symlink("a.rs", krate.root.join("src/inner/alias.rs")).expect("symlink");
    let mut server = krate.server_answering(json!([{ "result": null }]));

    let error = server.tool_error(
        MOVE,
        json!({ "from": "src/inner/alias.rs", "to": "src/alias.rs" }),
    );

    assert!(
        error.contains("symlink") && error.contains("a.rs"),
        "move_file answered: {error}"
    );
    assert!(
        krate
            .root
            .join("src/inner/alias.rs")
            .symlink_metadata()
            .is_ok(),
        "the link was moved"
    );
    assert_eq!(names_in(&krate.root.join("src")), ["inner", "lib.rs"]);
}

#[test]
fn a_move_rust_analyzer_had_no_edits_for_says_that_nothing_was_updated() {
    let krate = Crate::new();
    let mut server = krate.server_answering(json!([
        { "result": null },
        { "result": krate.rename_a_to_b() }
    ]));

    // Into another directory: rust-analyzer works out no edits for that.
    let across = server.tool_payload(MOVE, json!({ "from": "src/inner/a.rs", "to": "src/a.rs" }));
    let note = across["note"].as_str().unwrap_or_default();
    assert!(
        note.contains("No reference") && note.contains("directory"),
        "a move rust-analyzer gave no edits for answered: {across}"
    );
    assert_eq!(across["edits"]["total_edits"], 0, "{across}");

    // Within one directory, with edits: nothing to remark on.
    std::fs::rename(
        krate.root.join("src/a.rs"),
        krate.root.join("src/inner/a.rs"),
    )
    .expect("the file can be put back");
    let within = server.tool_payload(
        MOVE,
        json!({ "from": "src/inner/a.rs", "to": "src/inner/b.rs" }),
    );
    assert!(within.get("note").is_none(), "{within}");
    assert_eq!(within["edits"]["total_edits"], 1, "{within}");
}

/// Pins the look at both paths right before writing. Only something other
/// than a move of this server can act while a move waits for rust-analyzer,
/// since moves take turns; here the test itself puts a file where the move
/// was going to.
#[test]
fn a_destination_taken_while_the_move_waited_is_not_written_over() {
    let krate = Crate::new();
    let mut server = krate.server_answering(json!([{ "result": null, "after_ms": 1500 }]));

    let moving = server.start_tool(
        MOVE,
        json!({ "from": "src/inner/a.rs", "to": "src/inner/b.rs" }),
    );
    let asked = Instant::now();
    while server.received_count(RENAMES) == 0 {
        assert!(
            asked.elapsed() < Duration::from_secs(30),
            "the move never reached rust-analyzer"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    std::fs::write(krate.root.join("src/inner/b.rs"), "// someone else's\n")
        .expect("b.rs is writable");
    let answer = server
        .response_within(moving, Duration::from_secs(20))
        .expect("the move was never answered");

    assert!(
        answer.get("error").is_some(),
        "the move went ahead: {answer}"
    );
    assert_eq!(
        std::fs::read_to_string(krate.root.join("src/inner/b.rs")).unwrap(),
        "// someone else's\n",
        "the file that took the destination was written over"
    );
    assert!(krate.root.join("src/inner/a.rs").is_file(), "{answer}");
}

/// Pins the turn moves take: the second is not let in, not even as far as
/// asking rust-analyzer, before the first is done. With both asking at once
/// the two answers would take the time of one.
#[test]
fn a_second_move_waits_for_the_first_to_be_done() {
    let krate = Crate::new();
    std::fs::write(krate.root.join("src/inner/c.rs"), "pub fn c() {}\n").expect("c.rs is writable");
    let each = Duration::from_millis(700);
    let mut server = krate.server_answering(json!([{ "result": null, "after_ms": 700 }]));
    // rust-analyzer is started by the first call that needs it; not timed here.
    server.tool_payload(
        "rust_analyzer_symbols",
        json!({ "file_path": "src/lib.rs" }),
    );

    let asked = Instant::now();
    let first = server.start_tool(
        MOVE,
        json!({ "from": "src/inner/a.rs", "to": "src/inner/b.rs" }),
    );
    let second = server.start_tool(
        MOVE,
        json!({ "from": "src/inner/c.rs", "to": "src/inner/d.rs" }),
    );
    let answers = server.responses_of(&[first, second]);
    let took = asked.elapsed();

    assert!(
        answers.iter().all(|answer| answer.get("error").is_none()),
        "{answers:?}"
    );
    assert!(
        took >= each * 2 - Duration::from_millis(100),
        "two moves were done in {took:?}, less than one after the other takes"
    );
}
