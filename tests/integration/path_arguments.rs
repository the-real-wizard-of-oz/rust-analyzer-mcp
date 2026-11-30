//! What a tool makes of the paths it is given. `move_file` writes to disk, so
//! where its destination really lies has to be settled before anything is
//! created or moved; and an argument that is a `file:` URI either names a
//! local path or is refused, never taken for a relative path.

use super::direct::DirectServer;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const MOVE: &str = "rust_analyzer_move_file";

/// A crate in `<temp>/ws`, so that a destination escaping the workspace lands
/// inside the temp directory where the test can look for it.
struct Nested {
    temp: TempDir,
    workspace: PathBuf,
}

fn nested_crate() -> Nested {
    let temp = TempDir::new().expect("temp dir");
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("src")).expect("src is creatable");
    std::fs::write(
        workspace.join("Cargo.toml"),
        "[package]\nname = \"scratch\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("Cargo.toml is writable");
    std::fs::write(workspace.join("src/lib.rs"), "pub mod a;\n").expect("lib.rs is writable");
    std::fs::write(workspace.join("src/a.rs"), "pub fn a() {}\n").expect("a.rs is writable");
    Nested { temp, workspace }
}

/// A server whose rust-analyzer is loaded and has no edits to suggest for a move.
fn server_in(workspace: &Path) -> DirectServer {
    DirectServer::spawn_scripted(workspace, json!({ "quiescent_after_ms": 0 }), &[])
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("directory is readable")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn move_args(to: &str) -> Value {
    json!({ "from": "src/a.rs", "to": to })
}

#[test]
fn a_destination_that_climbs_out_through_a_directory_yet_to_be_created_is_refused() {
    let nested = nested_crate();
    let mut server = server_in(&nested.workspace);

    let error = server.tool_error(MOVE, move_args("src/../../escaped/new.rs"));

    assert!(
        error.contains("inside the workspace"),
        "move_file answered: {error}"
    );
    assert_eq!(
        names_in(nested.temp.path()),
        ["ws"],
        "something was created outside"
    );
    assert!(
        nested.workspace.join("src/a.rs").is_file(),
        "the file was moved"
    );
}

#[test]
fn a_destination_behind_a_symlink_that_leaves_the_workspace_is_refused() {
    let nested = nested_crate();
    let outside = nested.temp.path().join("outside");
    std::fs::create_dir(&outside).expect("outside is creatable");
    std::os::unix::fs::symlink(&outside, nested.workspace.join("link")).expect("symlink");
    let mut server = server_in(&nested.workspace);

    let error = server.tool_error(MOVE, move_args("link/newdir/x.rs"));

    assert!(
        error.contains("inside the workspace"),
        "move_file answered: {error}"
    );
    assert_eq!(
        names_in(&outside),
        Vec::<String>::new(),
        "something was created outside"
    );
    assert!(
        nested.workspace.join("src/a.rs").is_file(),
        "the file was moved"
    );
}

#[test]
fn a_destination_in_a_new_directory_inside_the_workspace_still_works() {
    let nested = nested_crate();
    let mut server = server_in(&nested.workspace);

    // `..` that stays inside is not the problem; leaving is.
    let moved = server.tool_payload(MOVE, move_args("src/../src/deep/er/b.rs"));

    assert_eq!(moved["moved"]["from"], "src/a.rs", "{moved}");
    assert!(nested.workspace.join("src/deep/er/b.rs").is_file());
    assert!(!nested.workspace.join("src/a.rs").exists());
}

#[test]
fn a_file_uri_that_names_no_local_path_is_refused_rather_than_taken_for_a_relative_path() {
    let nested = nested_crate();
    let mut server = server_in(&nested.workspace);

    let error = server.tool_error(MOVE, move_args("file://elsewhere/src/b.rs"));
    assert!(error.contains("file URI"), "move_file answered: {error}");
    assert_eq!(
        names_in(&nested.workspace),
        ["Cargo.toml", "src"],
        "a directory was made of the URI"
    );
    assert!(
        nested.workspace.join("src/a.rs").is_file(),
        "the file was moved"
    );

    let error = server.tool_error(
        MOVE,
        json!({ "from": "file://elsewhere/src/a.rs", "to": "src/b.rs" }),
    );
    assert!(error.contains("file URI"), "move_file answered: {error}");

    let error = server.tool_error(
        "rust_analyzer_symbols",
        json!({ "file_path": "file://elsewhere/src/lib.rs" }),
    );
    assert!(error.contains("file URI"), "symbols answered: {error}");
}
