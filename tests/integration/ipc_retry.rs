//! The IPC test client retries a tool call that failed on the server's LSP request timeout.
//! It recognises that failure by the error the server answers with, so this pins the client's
//! idea of that error to what the server really sends.

use std::{fs, os::unix::fs::PermissionsExt, path::Path, time::Duration};

use anyhow::Result;
use serde_json::json;
use test_support::{ipc::McpError, IsolatedProject, MCPTestClient};

/// A stand-in for rust-analyzer that completes the LSP handshake, reports itself ready and
/// then never answers again, so every later request runs into the server's timeout.
const SILENT_RUST_ANALYZER: &str = r#"#!/bin/sh
send() {
    printf 'Content-Length: %s\r\n\r\n%s' "${#1}" "$1"
}
# Read the `initialize` request frame, so the answer carries its id and cannot overtake it.
read -r header
read -r blank
length=$(printf '%s' "$header" | tr -dc '0-9')
body=$(dd bs=1 count="$length" 2>/dev/null)
id=$(printf '%s' "$body" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
send "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{}}}"
send '{"jsonrpc":"2.0","method":"experimental/serverStatus","params":{"health":"ok","quiescent":true,"message":null}}'
exec cat >/dev/null
"#;

fn install_silent_rust_analyzer(dir: &Path) -> Result<()> {
    let path = dir.join("rust-analyzer");
    fs::write(&path, SILENT_RUST_ANALYZER)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[tokio::test]
async fn the_servers_lsp_timeout_is_what_the_ipc_client_retries() -> Result<()> {
    let bin_dir = tempfile::tempdir()?;
    install_silent_rust_analyzer(bin_dir.path())?;
    let path = format!(
        "{}:{}",
        bin_dir.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let project = IsolatedProject::new()?;
    let client = MCPTestClient::start_with_env(
        project.path(),
        &[
            ("PATH", &path),
            ("RUST_ANALYZER_MCP_REQUEST_TIMEOUT_SECS", "2"),
        ],
    )
    .await?;
    client.initialize().await?;

    let response = client
        .send_request_for_response(
            "tools/call",
            Some(json!({
                "name": "rust_analyzer_workspace_symbol",
                "arguments": { "query": "main" }
            })),
            Duration::from_secs(60),
        )
        .await?;
    client.shutdown().await?;

    let error = response
        .get("error")
        .unwrap_or_else(|| panic!("a request nobody answers must fail, got {response}"));
    let error = McpError {
        code: error["code"].as_i64().unwrap_or_default(),
        message: error["message"].as_str().unwrap_or_default().to_string(),
    };
    assert!(
        error.message.contains("workspace/symbol"),
        "expected the LSP timeout of the symbol request, got {error}"
    );
    assert!(
        error.is_transient_timeout(),
        "the IPC client would not retry the server's timeout error: {error}"
    );

    Ok(())
}
