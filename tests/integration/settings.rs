//! Tests that the rust-analyzer settings named on the command line reach rust-analyzer.
//!
//! The observable is a cargo feature: a feature-gated function is either analysed or invisible,
//! and which of the two it is shows in whether rust-analyzer has anything to say about it. A
//! setting that got lost on the way, or an answer to rust-analyzer's own configuration request
//! that replaced it with something else, leaves the function invisible.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
};

/// Long enough for a cold rust-analyzer to load a one-file crate.
const TIMEOUT: Duration = Duration::from_secs(120);

/// A crate whose only function is behind a feature gate. The name starts at 1:7, zero-based.
const CRATE: &str = "#[cfg(feature = \"extra\")]\npub fn only_with_extra() -> i32 {\n    1\n}\n";

#[tokio::test]
async fn feature_gated_code_is_invisible_by_default() -> Result<()> {
    let project = feature_gated_crate()?;

    let hover = hover_on_gated_function(project.path(), &[]).await?;

    assert!(
        !hover.contains("only_with_extra"),
        "without the feature the function is not part of the crate: {hover}"
    );

    Ok(())
}

#[tokio::test]
async fn a_named_feature_is_analysed() -> Result<()> {
    let project = feature_gated_crate()?;

    let hover = hover_on_gated_function(project.path(), &["--features", "extra"]).await?;

    assert!(hover.contains("only_with_extra"), "{hover}");

    Ok(())
}

#[tokio::test]
async fn all_features_are_analysed_when_asked_for() -> Result<()> {
    let project = feature_gated_crate()?;

    let hover = hover_on_gated_function(project.path(), &["--all-features"]).await?;

    assert!(hover.contains("only_with_extra"), "{hover}");

    Ok(())
}

#[tokio::test]
async fn a_setting_named_outright_reaches_rust_analyzer() -> Result<()> {
    let project = feature_gated_crate()?;

    let hover =
        hover_on_gated_function(project.path(), &["--config", r#"cargo.features=["extra"]"#])
            .await?;

    assert!(hover.contains("only_with_extra"), "{hover}");

    Ok(())
}

#[tokio::test]
async fn a_later_setting_wins_over_an_option_before_it() -> Result<()> {
    let project = feature_gated_crate()?;

    // The same key twice: what the user wrote last is what rust-analyzer runs with.
    let hover = hover_on_gated_function(
        project.path(),
        &["--features", "extra", "--config", "cargo.features=[]"],
    )
    .await?;

    assert!(!hover.contains("only_with_extra"), "{hover}");

    Ok(())
}

/// What a server started with `options` says when asked to hover over the gated function.
async fn hover_on_gated_function(workspace: &Path, options: &[&str]) -> Result<String> {
    let mut server = Command::new(env!("CARGO_BIN_EXE_rust-analyzer-mcp"))
        .args(options)
        .arg(workspace)
        // Keep the developer's registered workspaces out of the test.
        .env("RUST_ANALYZER_MCP_STATE_DIR", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;

    let hover = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "rust_analyzer_hover",
            "arguments": { "file_path": "src/lib.rs", "line": 1, "character": 7 }
        }
    });
    let mut stdin = server.stdin.take().expect("stdin was piped");
    for message in [
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}"#.to_string(),
        hover.to_string(),
    ] {
        stdin.write_all(message.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
    }
    stdin.flush().await?;

    let mut stdout = BufReader::new(server.stdout.take().expect("stdout was piped"));
    let response = tokio::time::timeout(TIMEOUT, async {
        // Responses come in the order their requests finish; pick ours by its id.
        loop {
            let mut line = String::new();
            if stdout.read_line(&mut line).await? == 0 {
                return Err(anyhow!("the server exited without answering the hover"));
            }
            let response: Value = serde_json::from_str(&line)?;
            if response["id"] == 1 {
                return Ok(response);
            }
        }
    })
    .await
    .map_err(|_| anyhow!("the server did not answer the hover within {TIMEOUT:?}"))??;

    response["result"]["content"][0]["text"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("no hover text in response: {response}"))
}

/// A crate with an `extra` feature, in a directory of its own.
fn feature_gated_crate() -> Result<tempfile::TempDir> {
    let project = tempfile::TempDir::new()?;
    std::fs::write(
        project.path().join("Cargo.toml"),
        "[package]\nname = \"features\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [features]\nextra = []\n\n[workspace]\n",
    )?;
    std::fs::create_dir(project.path().join("src"))?;
    std::fs::write(project.path().join("src/lib.rs"), CRATE)?;

    Ok(project)
}
