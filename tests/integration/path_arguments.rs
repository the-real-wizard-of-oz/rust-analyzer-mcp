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
fn a_destination_that_climbs_out_into_a_directory_yet_to_be_created_is_refused() {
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
fn a_destination_that_climbs_out_of_a_directory_yet_to_be_created_is_refused() {
    let nested = nested_crate();
    let mut server = server_in(&nested.workspace);

    // What `..` steps out of is not there to be looked at, so where the path
    // ends up cannot be settled.
    let error = server.tool_error(MOVE, move_args("new/../../escaped/x.rs"));

    assert!(
        error.contains("inside the workspace"),
        "move_file answered: {error}"
    );
    assert_eq!(
        names_in(nested.temp.path()),
        ["ws"],
        "something was created outside"
    );
    assert_eq!(
        names_in(&nested.workspace),
        ["Cargo.toml", "src"],
        "something was created on the way"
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

/// The outcome that matters, whichever guard brings it about: taking turns
/// alone keeps the second move out until the first is done, and so does the
/// second look at both paths alone. Each has a test of its own in
/// `move_failures`: `a_second_move_waits_for_the_first_to_be_done` and
/// `a_destination_taken_while_the_move_waited_is_not_written_over`.
#[test]
fn a_move_that_another_move_redirects_while_it_waits_stays_inside_the_workspace() {
    let nested = nested_crate();
    let outside = nested.temp.path().join("outside");
    std::fs::create_dir(&outside).expect("outside is creatable");
    // A directory that is harmless where it is, and a way out once it is
    // called `newdir`: then `newdir/x` is the directory outside.
    std::fs::create_dir(nested.workspace.join("d")).expect("d is creatable");
    std::os::unix::fs::symlink(&outside, nested.workspace.join("d/x")).expect("symlink");
    // rust-analyzer takes its time over the first move's edits, long enough
    // for the second move to be asked for meanwhile.
    let mut server = DirectServer::spawn_scripted(
        &nested.workspace,
        json!({
            "quiescent_after_ms": 0,
            "responses": {
                "workspace/willRenameFiles": [
                    { "result": null, "after_ms": 1500 },
                    { "result": null }
                ]
            }
        }),
        &[],
    );

    let first = server.start_tool(MOVE, move_args("newdir/x/a.rs"));
    let asked = std::time::Instant::now();
    while server.received_count("workspace/willRenameFiles") == 0 {
        assert!(
            asked.elapsed() < std::time::Duration::from_secs(30),
            "the first move never reached rust-analyzer"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let second = server.start_tool(MOVE, json!({ "from": "d", "to": "newdir" }));
    let answers = server.responses_of(&[first, second]);

    assert_eq!(
        names_in(&outside),
        Vec::<String>::new(),
        "a file left the workspace; the moves answered {answers:?}"
    );
    let inside = [
        nested.workspace.join("src/a.rs"),
        nested.workspace.join("newdir/x/a.rs"),
    ];
    assert!(
        inside.iter().any(|path| path.is_file()),
        "the file is neither where it was nor where it was to go: {answers:?}"
    );
}

#[test]
fn a_symlink_given_as_the_source_is_what_moves_not_the_file_it_points_to() {
    let nested = nested_crate();
    std::os::unix::fs::symlink("a.rs", nested.workspace.join("src/alias.rs")).expect("symlink");
    let mut server = server_in(&nested.workspace);

    let moved = server.tool_payload(
        MOVE,
        json!({ "from": "src/alias.rs", "to": "src/moved.rs" }),
    );

    assert_eq!(moved["moved"]["from"], "src/alias.rs", "{moved}");
    assert!(
        nested.workspace.join("src/a.rs").is_file(),
        "the file the link points to was moved"
    );
    assert!(
        nested
            .workspace
            .join("src/moved.rs")
            .symlink_metadata()
            .expect("the destination exists")
            .file_type()
            .is_symlink(),
        "the destination is not the link"
    );
    assert!(
        nested
            .workspace
            .join("src/alias.rs")
            .symlink_metadata()
            .is_err(),
        "the link is still where it was"
    );
}

#[test]
fn a_link_outside_the_workspace_is_not_moved_in_through_a_link_to_its_directory() {
    let nested = nested_crate();
    let outside = nested.temp.path().join("outside");
    std::fs::create_dir(&outside).expect("outside is creatable");
    // `out/back.rs` is a link that lies outside, to a file that lies inside.
    std::os::unix::fs::symlink(nested.workspace.join("src/a.rs"), outside.join("back.rs"))
        .expect("symlink");
    std::os::unix::fs::symlink(&outside, nested.workspace.join("out")).expect("symlink");
    let mut server = server_in(&nested.workspace);

    let error = server.tool_error(MOVE, json!({ "from": "out/back.rs", "to": "src/b.rs" }));

    assert!(
        error.contains("inside the workspace"),
        "move_file answered: {error}"
    );
    assert_eq!(
        names_in(&outside),
        ["back.rs"],
        "the link outside was moved"
    );
    assert!(
        nested.workspace.join("src/a.rs").is_file(),
        "the file was moved"
    );
}
