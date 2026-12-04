//! Renames that move a file as well as editing text.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use test_support::{IsolatedProject, MCPTestClient};

/// Renaming a module declared as `mod types;` renames `types.rs` too. rust-analyzer only works
/// such a rename out for a client that says it understands file operations in a `WorkspaceEdit`.
#[tokio::test]
async fn renaming_a_module_returns_the_file_rename_with_the_text_edits() -> Result<()> {
    let project = IsolatedProject::new()?;
    let lib_before = std::fs::read_to_string(project.file_path("src/lib.rs"))?;
    let client = MCPTestClient::start(project.path()).await?;
    client.initialize_and_wait().await?;

    // `pub mod types;` is the first line of lib.rs; the name starts at column 8.
    let response = client
        .call_tool(
            "rust_analyzer_rename",
            json!({ "file_path": "src/lib.rs", "line": 0, "character": 8, "new_name": "kinds" }),
        )
        .await?;
    let text = response["content"][0]["text"]
        .as_str()
        .ok_or_else(|| anyhow!("rename answered without text: {response}"))?;
    let edit: Value = serde_json::from_str(text)?;

    let changes = edit["documentChanges"]
        .as_array()
        .ok_or_else(|| anyhow!("no documentChanges in the rename result: {edit}"))?;

    let file_rename = changes
        .iter()
        .find(|change| change["kind"] == "rename")
        .ok_or_else(|| anyhow!("the rename of types.rs is missing: {edit}"))?;
    assert!(
        file_rename["oldUri"]
            .as_str()
            .is_some_and(|uri| uri.ends_with("/src/types.rs")),
        "{file_rename}"
    );
    assert!(
        file_rename["newUri"]
            .as_str()
            .is_some_and(|uri| uri.ends_with("/src/kinds.rs")),
        "{file_rename}"
    );

    let is_lib = |change: &Value| {
        change["textDocument"]["uri"]
            .as_str()
            .is_some_and(|uri| uri.ends_with("/src/lib.rs"))
    };
    let lib_edits = changes
        .iter()
        .find(|change| is_lib(change))
        .and_then(|change| change["edits"].as_array())
        .ok_or_else(|| anyhow!("no text edits for lib.rs: {edit}"))?;
    // The edits name lib.rs and its neighbours as they are before the move.
    assert!(
        changes.iter().position(is_lib) < changes.iter().position(|c| c["kind"] == "rename"),
        "{edit}"
    );
    assert!(
        lib_edits.iter().any(|e| e["newText"] == "kinds"),
        "{lib_edits:?}"
    );

    // The edit is for the caller to apply; the tool itself changes nothing.
    assert_eq!(
        std::fs::read_to_string(project.file_path("src/lib.rs"))?,
        lib_before
    );
    assert!(project.file_path("src/types.rs").is_file());
    assert!(!project.file_path("src/kinds.rs").exists());

    Ok(())
}
