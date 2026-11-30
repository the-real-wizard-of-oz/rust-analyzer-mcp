//! Tests for what the MCP layer itself answers, before any tool is called.
//!
//! These drive the server binary directly instead of going through the shared test daemon: what
//! matters here is the exact set of lines the server writes, which the daemon's request/response
//! pairing hides. None of these requests starts rust-analyzer.

use anyhow::{anyhow, Result};
use serde_json::Value;
use std::{path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
};

const TIMEOUT: Duration = Duration::from_secs(30);

#[tokio::test]
async fn initialize_reports_the_version_the_binary_was_built_from() -> Result<()> {
    // The version in a host's log is the only way to tell which build a session runs.
    let responses = talk_to_server(
        &[
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#,
        ],
        1,
    )
    .await?;

    assert_eq!(responses.len(), 1, "got: {responses:?}");
    assert_eq!(
        responses[0]["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );

    Ok(())
}

#[tokio::test]
async fn ping_is_answered() -> Result<()> {
    // The host's liveness check, which it may send before `initialize` and at any point after.
    // A host is free to treat a failed ping as a dead server.
    let responses = talk_to_server(&[r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#], 1).await?;

    assert_eq!(responses.len(), 1, "got: {responses:?}");
    assert_eq!(responses[0]["id"], 3);
    assert_eq!(responses[0]["result"], serde_json::json!({}));
    assert!(responses[0].get("error").is_none(), "got: {responses:?}");

    Ok(())
}

#[tokio::test]
async fn a_notification_is_never_answered() -> Result<()> {
    // A message without an id expects no response; one sent all the same is a line on the
    // channel that the host has to match to a request it never made.
    let responses = talk_to_server(
        &[
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","method":"no/such/notification","params":{}}"#,
            r#"{"jsonrpc":"2.0","method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#,
        ],
        1,
    )
    .await?;

    assert_eq!(responses.len(), 1, "got: {responses:?}");
    assert_eq!(responses[0]["id"], 5);

    Ok(())
}

#[tokio::test]
async fn unknown_requests_still_get_an_error() -> Result<()> {
    let responses = talk_to_server(
        &[r#"{"jsonrpc":"2.0","id":7,"method":"no/such/method"}"#],
        1,
    )
    .await?;

    assert_eq!(responses.len(), 1, "got: {responses:?}");
    assert_eq!(responses[0]["id"], 7);
    assert_eq!(responses[0]["error"]["code"], -32601);

    Ok(())
}

/// Feeds `messages` to a fresh server, one per line, and returns the `expected` responses it
/// has to give, plus anything it wrote beyond them.
///
/// Stdin stays open until the expected responses have arrived: the server stops at end of
/// input without waiting for requests still being handled, as a host that hangs up expects.
async fn talk_to_server(messages: &[&str], expected: usize) -> Result<Vec<Value>> {
    let mut server = Command::new(env!("CARGO_BIN_EXE_rust-analyzer-mcp"))
        .arg(workspace())
        // Keep the developer's registered workspaces out of the test.
        .env("RUST_ANALYZER_MCP_STATE_DIR", "")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;

    let mut stdin = server.stdin.take().expect("stdin was piped");
    for message in messages {
        stdin.write_all(message.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
    }
    stdin.flush().await?;

    let mut stdout = BufReader::new(server.stdout.take().expect("stdout was piped"));
    let mut lines = Vec::new();
    tokio::time::timeout(TIMEOUT, async {
        while lines.len() < expected {
            let mut line = String::new();
            if stdout.read_line(&mut line).await? == 0 {
                break;
            }
            lines.push(line);
        }
        drop(stdin);
        let mut rest = String::new();
        stdout.read_to_string(&mut rest).await?;
        lines.extend(rest.lines().map(str::to_string));
        Ok::<(), anyhow::Error>(())
    })
    .await
    .map_err(|_| anyhow!("the server did not answer and exit within {TIMEOUT:?}"))??;

    lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(|e| anyhow!("{e}, in: {line}")))
        .collect()
}

/// The workspace the server is pointed at; no test here gets as far as analysing it.
fn workspace() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-project")
}
