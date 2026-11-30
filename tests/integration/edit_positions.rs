//! Edits the server applies itself have to land where rust-analyzer meant them.
//!
//! An LSP column counts UTF-16 code units. Counted as characters or bytes it is the same number
//! on an ASCII line and a different one after an emoji or an accented letter.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use test_support::{IsolatedProject, MCPTestClient};

#[tokio::test]
async fn move_file_edits_the_right_columns_after_non_ascii_text() -> Result<()> {
    let project = IsolatedProject::new()?;
    let lib_path = project.file_path("src/lib.rs");
    let lib = std::fs::read_to_string(&lib_path)?;
    // `ü` is one UTF-16 code unit and two bytes, `🦀` two code units and four bytes.
    let lib = lib
        .replace("pub mod utils;", "/* ü🦀 */ pub mod utils;")
        .replace(
            "pub use utils::process;",
            "/* 🦀🦀 */ pub use utils::process;",
        );
    assert!(lib.contains("/* ü🦀 */ pub mod utils;"), "{lib}");
    std::fs::write(&lib_path, lib)?;

    let client = MCPTestClient::start(project.path()).await?;
    client.initialize_and_wait().await?;

    let response = client
        .call_tool(
            "rust_analyzer_move_file",
            json!({ "from": "src/utils.rs", "to": "src/helpers.rs" }),
        )
        .await?;
    let text = response["content"][0]["text"]
        .as_str()
        .ok_or_else(|| anyhow!("move_file answered without text: {response}"))?;
    let moved: Value = serde_json::from_str(text)?;
    assert!(
        moved["edits"]["total_edits"].as_u64().unwrap_or(0) >= 2,
        "the module declaration and the re-export both need an edit: {moved}"
    );

    let lib = std::fs::read_to_string(&lib_path)?;
    assert!(lib.contains("/* ü🦀 */ pub mod helpers;"), "{lib}");
    assert!(
        lib.contains("/* 🦀🦀 */ pub use helpers::process;"),
        "{lib}"
    );

    Ok(())
}
