//! A workspace whose path needs percent-encoding in a `file:` URI.
//!
//! rust-analyzer names such a file `file:///…/w%C3%B6rk%20space/…`. Every place that turns one of
//! its URIs back into a path, or builds the URI it will be asked about, has to agree with that
//! spelling, or the answer silently loses whatever depended on the file being found.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::TempDir;
use test_support::MCPTestClient;

/// A copy of one of the test projects under a directory with a space and a non-ASCII letter.
struct OddlyNamedWorkspace {
    _temp_dir: TempDir,
    root: PathBuf,
}

impl OddlyNamedWorkspace {
    fn copy_of(project: &str) -> Result<Self> {
        let temp_dir = TempDir::new()?;
        let root = temp_dir.path().join("wörk space").join("proj");
        copy_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join(project), &root)?;
        // `TempDir` may hand out a symlinked spelling; the server reports the real one.
        let root = root.canonicalize()?;
        Ok(Self {
            _temp_dir: temp_dir,
            root,
        })
    }
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        if entry.file_name() == "target" {
            continue;
        }
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn tool_json(response: &Value) -> Result<Value> {
    let text = response["content"][0]["text"]
        .as_str()
        .ok_or_else(|| anyhow!("tool answered without text content: {response}"))?;
    Ok(serde_json::from_str(text)?)
}

#[tokio::test]
async fn symbols_in_a_path_with_a_space_and_an_umlaut_keep_their_snippets_and_details() -> Result<()>
{
    let workspace = OddlyNamedWorkspace::copy_of("test-project")?;
    let client = MCPTestClient::start(&workspace.root).await?;
    client.initialize_and_wait().await?;

    let found = tool_json(
        &client
            .call_tool(
                "rust_analyzer_workspace_symbol",
                json!({ "query": "Config" }),
            )
            .await?,
    )?;
    let config = found["symbols"]
        .as_array()
        .and_then(|symbols| symbols.iter().find(|s| s["name"] == "Config"))
        .ok_or_else(|| anyhow!("Config not found: {found}"))?;
    let uri = config["location"]["uri"]
        .as_str()
        .ok_or_else(|| anyhow!("symbol without a URI: {config}"))?;
    assert!(
        uri.contains("w%C3%B6rk%20space"),
        "the test relies on rust-analyzer percent-encoding the path: {uri}"
    );
    let snippet_lines = config["location"]["snippet"]["lines"]
        .as_array()
        .ok_or_else(|| anyhow!("no snippet attached to the location: {config}"))?;
    assert!(
        snippet_lines.iter().any(|line| line
            .as_str()
            .is_some_and(|l| l.contains("pub struct Config"))),
        "{snippet_lines:?}"
    );

    let by_name = tool_json(
        &client
            .call_tool(
                "rust_analyzer_get_type_by_name",
                json!({ "name": "Config" }),
            )
            .await?,
    )?;
    let hover = by_name["primary"]["hover"]["contents"]["value"]
        .as_str()
        .ok_or_else(|| anyhow!("no primary hover for Config: {by_name}"))?;
    assert!(hover.contains("struct Config"), "{hover}");

    Ok(())
}

#[tokio::test]
async fn a_file_uri_from_a_result_is_accepted_where_a_path_is_expected() -> Result<()> {
    let workspace = OddlyNamedWorkspace::copy_of("test-project")?;
    let client = MCPTestClient::start(&workspace.root).await?;
    client.initialize_and_wait().await?;

    let found = tool_json(
        &client
            .call_tool(
                "rust_analyzer_workspace_symbol",
                json!({ "query": "Config", "include_snippets": false }),
            )
            .await?,
    )?;
    let config = found["symbols"]
        .as_array()
        .and_then(|symbols| symbols.iter().find(|s| s["name"] == "Config"))
        .ok_or_else(|| anyhow!("Config not found: {found}"))?;
    let uri = config["location"]["uri"].as_str().unwrap();
    let start = &config["location"]["range"]["start"];

    let hover = tool_json(
        &client
            .call_tool(
                "rust_analyzer_hover",
                json!({ "file_path": uri, "line": start["line"], "character": start["character"] }),
            )
            .await?,
    )?;
    let text = hover["contents"]["value"]
        .as_str()
        .ok_or_else(|| anyhow!("no hover through the URI: {hover}"))?;
    assert!(text.contains("struct Config"), "{text}");

    Ok(())
}

#[tokio::test]
async fn compiler_diagnostics_reach_a_file_in_a_path_with_a_space_and_an_umlaut() -> Result<()> {
    let workspace = OddlyNamedWorkspace::copy_of("test-project-diagnostics")?;
    let client = MCPTestClient::start(&workspace.root).await?;
    client.initialize_and_wait().await?;

    // The compiler's findings arrive once cargo has checked the fresh copy.
    let mut last = Value::Null;
    for _ in 0..90 {
        last = tool_json(
            &client
                .call_tool(
                    "rust_analyzer_diagnostics",
                    json!({ "file_path": "src/errors.rs" }),
                )
                .await?,
        )?;
        let from_rustc = last["diagnostics"]
            .as_array()
            .is_some_and(|all| all.iter().any(|d| d["source"] == "rustc"));
        if from_rustc {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    Err(anyhow!("no diagnostic from rustc arrived: {last}"))
}
