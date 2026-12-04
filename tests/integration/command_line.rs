//! Tests for what the binary does with its command line.
//!
//! Stdin is kept open throughout: a host leaves it open, and an option that only prints must
//! not sit there waiting for requests like a server would.

use anyhow::{anyhow, Result};
use std::{
    process::{Output, Stdio},
    time::Duration,
};
use tokio::process::Command;

/// None of these start rust-analyzer; anything slower than this is a server that is serving.
const TIMEOUT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn version_is_printed_without_serving() -> Result<()> {
    for asked in ["--version", "-V"] {
        let output = run(&[asked]).await?;

        assert!(output.status.success(), "{asked}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("rust-analyzer-mcp {}\n", env!("CARGO_PKG_VERSION")),
            "{asked}"
        );
    }

    Ok(())
}

#[tokio::test]
async fn help_is_printed_without_serving() -> Result<()> {
    for asked in ["--help", "-h"] {
        let output = run(&[asked]).await?;
        let stdout = String::from_utf8_lossy(&output.stdout);

        assert!(output.status.success(), "{asked}: {output:?}");
        assert!(
            stdout.contains("Usage: rust-analyzer-mcp"),
            "{asked}: {stdout}"
        );
        for option in ["--version", "--config", "--features", "--all-features"] {
            assert!(
                stdout.contains(option),
                "{asked} does not mention {option}: {stdout}"
            );
        }
    }

    Ok(())
}

#[tokio::test]
async fn an_unknown_option_is_refused_instead_of_taken_for_a_workspace() -> Result<()> {
    let output = run(&["--no-such-option"]).await?;
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(!output.status.success(), "{output:?}");
    assert!(stderr.contains("--no-such-option"), "{stderr}");
    // Stdout is the MCP channel: a host must not find anything there that is not a message.
    assert!(output.stdout.is_empty(), "{output:?}");

    Ok(())
}

#[tokio::test]
async fn a_setting_that_names_nothing_is_refused() -> Result<()> {
    for (line, named) in [
        (&["--config", "nonsense"][..], "--config"),
        (&["--features"][..], "--features"),
        (
            &["--all-features", "--features", "serde"][..],
            "--all-features",
        ),
    ] {
        let output = run(line).await?;
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert_eq!(output.status.code(), Some(2), "{line:?}: {output:?}");
        assert!(stderr.contains(named), "{line:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{line:?}: {output:?}");
    }

    Ok(())
}

#[tokio::test]
async fn a_forgotten_value_or_a_value_for_a_switch_is_refused() -> Result<()> {
    for (line, named) in [
        (&["--features", "--no-default-features"][..], "--features"),
        (&["--all-features=false"][..], "--all-features"),
    ] {
        let output = run(line).await?;
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert_eq!(output.status.code(), Some(2), "{line:?}: {output:?}");
        assert!(stderr.contains(named), "{line:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{line:?}: {output:?}");
    }

    Ok(())
}

#[tokio::test]
async fn a_second_workspace_is_refused() -> Result<()> {
    let output = run(&["/one", "/two"]).await?;

    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("/two"),
        "{output:?}"
    );

    Ok(())
}

/// The one way to name a workspace whose path starts with `-`: after the options have ended.
#[test]
fn a_workspace_whose_name_starts_with_a_dash_is_served_after_the_options_end() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::create_dir(dir.path().join("-weird")).expect("workspace is creatable");
    let mut server = super::direct::DirectServer::spawn_scripted_with_options(
        dir.path(),
        serde_json::json!({}),
        &["--all-features", "--", "-weird"],
        &[],
    );

    let listed = server.tool_payload("rust_analyzer_list_workspaces", serde_json::json!({}));

    let root = listed["workspaces"][0]["root"].as_str().unwrap_or_default();
    assert!(root.ends_with("/-weird"), "{listed}");
}

/// Runs the binary with `args` and its stdin held open, and waits for it to exit by itself.
async fn run(args: &[&str]) -> Result<Output> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rust-analyzer-mcp"))
        .args(args)
        .env("RUST_ANALYZER_MCP_STATE_DIR", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    // Held, not closed: end of input would make even a server exit.
    let stdin = child.stdin.take().expect("stdin was piped");
    let output = tokio::time::timeout(TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("`rust-analyzer-mcp {}` kept running", args.join(" ")))??;
    drop(stdin);

    Ok(output)
}
