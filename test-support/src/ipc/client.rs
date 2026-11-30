use anyhow::Result;
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::Duration,
};

use super::server::socket_path;

/// Maximum attempts for a tool call whose previous attempts failed on a transient timeout.
const TOOL_CALL_ATTEMPTS: u32 = 3;

/// JSON-RPC's "internal error", the code the MCP server gives every failed tool call.
const JSONRPC_INTERNAL_ERROR: i64 = -32603;

/// How the MCP server's message for a timed-out LSP request starts; the LSP method follows.
const LSP_TIMEOUT_PREFIX: &str = "LSP request timeout: ";

/// Size past which a daemon's log file is rotated before launching another daemon.
const MAX_DAEMON_LOG_BYTES: u64 = 8 * 1024 * 1024;

/// Client that connects to the IPC MCP server
pub struct IpcClient {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    request_id: AtomicU64,
    workspace_path: PathBuf,
}

impl IpcClient {
    /// Connect to a server listening on the given socket path.
    fn connect(sock_path: &Path, workspace_path: PathBuf) -> Result<Self> {
        let stream = UnixStream::connect(sock_path)?;
        let reader = BufReader::new(stream.try_clone()?);
        Ok(Self {
            stream,
            reader,
            request_id: AtomicU64::new(1),
            workspace_path,
        })
    }

    /// Connect to the daemon at `sock_path` and make sure it answers.
    ///
    /// A daemon that has decided to stop keeps its socket for a moment, and a connection made
    /// then lands in its backlog and is dropped unanswered. One round trip tells such a
    /// connection from a live one before a test is handed it.
    async fn connect_verified(sock_path: &Path, workspace_path: &Path) -> Result<Self> {
        let mut client = Self::connect(sock_path, workspace_path.to_path_buf())?;
        client.send_request("ping", None).await?;
        Ok(client)
    }

    /// Connect to or start an IPC MCP server.
    ///
    /// There is one daemon per project type, shared by every client that asks for that type,
    /// and it serves its clients side by side. Several types map to the same workspace so that
    /// tests which change daemon-wide state can have a daemon apart from the others.
    pub async fn get_or_create(project_type: &str) -> Result<Self> {
        let workspace_path = workspace_of(project_type)?;
        let sock_path = socket_path(project_type, &workspace_path);

        // Try to connect to existing server
        match Self::connect_verified(&sock_path, &workspace_path).await {
            Ok(client) => {
                eprintln!("Connected to existing MCP server for {}", project_type);
                return Ok(client);
            }
            // Reached, but not answering: a daemon on its way out. A daemon started now would
            // find the socket still taken and stand down, so wait for the socket to go first.
            Err(_) if UnixStream::connect(&sock_path).is_ok() => {
                for _ in 0..50 {
                    if !sock_path.exists() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
            Err(_) => {}
        }

        // Server not running, start it
        eprintln!("Starting new MCP server for {}", project_type);

        // Always build the server - cargo will handle locking and skip if already built
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
        let project_root = Path::new(&manifest_dir);

        eprintln!("Ensuring test-support-server is built...");

        // Determine build mode based on current profile
        let (build_args, binary_path) = if cfg!(debug_assertions) {
            (
                vec![
                    "build",
                    "-p",
                    "test-support",
                    "--bin",
                    "test-support-server",
                ],
                project_root.join("target/debug/test-support-server"),
            )
        } else {
            (
                vec![
                    "build",
                    "--release",
                    "-p",
                    "test-support",
                    "--bin",
                    "test-support-server",
                ],
                project_root.join("target/release/test-support-server"),
            )
        };

        let output = Command::new("cargo")
            .current_dir(project_root)
            .args(&build_args)
            .output()?;

        if !output.status.success() {
            return Err(anyhow::anyhow!(
                "Failed to build test-support-server: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }

        let binary = binary_path;

        // Start the server in background, keeping its stderr in a log file next to the socket
        // for post-mortem debugging. Append so racing daemon generations don't truncate each
        // other's logs, but rotate once the file has grown large: the MCP server's own logs land
        // in it too, and nothing else ever trims it.
        let log_path = sock_path.with_extension("log");
        if std::fs::metadata(&log_path).is_ok_and(|meta| meta.len() > MAX_DAEMON_LOG_BYTES) {
            std::fs::rename(&log_path, log_path.with_extension("log.old"))?;
        }
        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        Command::new(&binary)
            .arg("--workspace")
            .arg(workspace_path.to_str().unwrap())
            .arg("--project-type")
            .arg(project_type)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file))
            .spawn()?;

        // Wait for server to start
        let mut attempts = 0;
        loop {
            if let Ok(client) = Self::connect_verified(&sock_path, &workspace_path).await {
                eprintln!("Connected to new MCP server for {}", project_type);
                return Ok(client);
            }

            attempts += 1;
            // The daemon binds its socket first and only then starts rust-analyzer, so an early
            // connection queues until rust-analyzer is ready, which can take well over 5
            // seconds on a cold start. Be patient.
            if attempts > 600 {
                return Err(anyhow::anyhow!(
                    "Failed to connect to MCP server after starting; see {}",
                    log_path.display()
                ));
            }

            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Send a request to the server
    pub async fn send_request(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        let id = self.request_id.fetch_add(1, Ordering::SeqCst);

        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });

        // Send request
        let request_str = serde_json::to_string(&request)?;
        self.stream.write_all(request_str.as_bytes())?;
        self.stream.write_all(b"\n")?;
        self.stream.flush()?;

        // Read response
        let mut line = String::new();
        let bytes_read = self.reader.read_line(&mut line)?;
        if bytes_read == 0 {
            return Err(anyhow::anyhow!("Server disconnected"));
        }

        let response: Value = serde_json::from_str(&line)?;

        // The connection is lockstep (one request in flight), so a mismatched id means the
        // shared daemon pipe lost sync; failing fast beats returning someone else's answer.
        if response["id"] != json!(id) {
            return Err(anyhow::anyhow!(
                "Response id {} does not match request id {}",
                response["id"],
                id
            ));
        }

        // Extract result or error
        if let Some(error) = response.get("error") {
            return Err(anyhow::Error::new(McpError {
                code: error["code"].as_i64().unwrap_or_default(),
                message: error["message"].as_str().unwrap_or_default().to_string(),
            }));
        }

        Ok(response.get("result").cloned().unwrap_or(json!(null)))
    }

    /// Call a tool on the server
    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let params = json!({
            "name": name,
            "arguments": arguments
        });

        // The MCP server bounds every LSP request with its own timeout, which can fire even
        // though rust-analyzer is healthy when a loaded machine (CI especially) starves it of
        // CPU. Such timeouts are transient, so retry a few times before declaring failure.
        let mut attempt = 1;
        loop {
            match self.send_request("tools/call", Some(params.clone())).await {
                Err(e)
                    if attempt < TOOL_CALL_ATTEMPTS
                        && e.downcast_ref::<McpError>()
                            .is_some_and(McpError::is_transient_timeout) =>
                {
                    eprintln!(
                        "Tool call {name} timed out (attempt {attempt}/{TOOL_CALL_ATTEMPTS}); \
                         retrying"
                    );
                    tokio::time::sleep(crate::timeouts::tool_retry_delay() * attempt).await;
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    /// Get the workspace path
    pub fn workspace_path(&self) -> &Path {
        &self.workspace_path
    }
}

/// The workspace the daemon for `project_type` serves.
fn workspace_of(project_type: &str) -> Result<PathBuf> {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
    let checkout = Path::new(&manifest_dir);
    match project_type {
        "test-project"
        | "test-project-singleton"
        | "test-project-concurrent"
        | "test-project-registry"
        | "test-project-set-root" => Ok(checkout.join("test-project")),
        "test-project-diagnostics" => Ok(checkout.join("test-project-diagnostics")),
        _ => Err(anyhow::anyhow!("Unknown project type: {}", project_type)),
    }
}

/// A test's turn on a daemon whose state it changes for everyone: its list of workspaces, the
/// root of its default one. Held for the whole test and given up when dropped.
///
/// A lock on a file next to the daemon's socket, not a mutex in the test process: the daemon is
/// shared by every test process of the checkout, and two runs side by side would otherwise each
/// see the other's changes.
pub struct DaemonTurn(std::fs::File);

impl DaemonTurn {
    /// Wait for the turn on the daemon for `project_type`.
    pub fn take(project_type: &str) -> Result<Self> {
        let sock_path = socket_path(project_type, &workspace_of(project_type)?);
        Self::take_at(&sock_path.with_extension("lock"))
    }

    fn take_at(lock_path: &Path) -> Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_path)?;
        file.lock()?;
        Ok(Self(file))
    }
}

impl Drop for DaemonTurn {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl Drop for IpcClient {
    fn drop(&mut self) {
        // Just disconnect, server will auto-shutdown after 15 seconds
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

/// A JSON-RPC error response from the MCP server.
#[derive(Debug)]
pub struct McpError {
    pub code: i64,
    pub message: String,
}

impl McpError {
    /// Whether this is the MCP server's LSP request timeout, which is transient under load.
    ///
    /// The server reports every failed tool call as a JSON-RPC internal error and puts the
    /// cause in the message, so the message has to tell a timeout from a failure that a
    /// retry cannot help, such as rust-analyzer having exited.
    pub fn is_transient_timeout(&self) -> bool {
        self.code == JSONRPC_INTERNAL_ERROR && self.message.starts_with(LSP_TIMEOUT_PREFIX)
    }
}

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MCP error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for McpError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    /// Spawn a fake daemon that answers each incoming request line with the next canned
    /// response (echoing the request id back unless the response carries its own) until the
    /// client disconnects, then returns the requests it served.
    fn fake_daemon(
        listener: UnixListener,
        responses: Vec<Value>,
    ) -> thread::JoinHandle<Vec<Value>> {
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let mut served = Vec::new();
            for mut response in responses {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let request: Value = serde_json::from_str(&line).unwrap();
                if response.get("id").is_none() {
                    response["id"] = request["id"].clone();
                }
                writer
                    .write_all(serde_json::to_string(&response).unwrap().as_bytes())
                    .unwrap();
                writer.write_all(b"\n").unwrap();
                writer.flush().unwrap();
                served.push(request);
            }
            served
        })
    }

    /// The error the MCP server answers a tool call with when its LSP request timed out.
    fn timeout_error() -> Value {
        json!({
            "jsonrpc": "2.0",
            "error": {
                "code": -32603,
                "message": "LSP request timeout: textDocument/documentSymbol",
                "data": null
            }
        })
    }

    fn fake_client(
        dir: &Path,
        responses: Vec<Value>,
    ) -> (IpcClient, thread::JoinHandle<Vec<Value>>) {
        let sock_path = dir.join("daemon.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();
        let server = fake_daemon(listener, responses);
        let client = IpcClient::connect(&sock_path, dir.to_path_buf()).unwrap();
        (client, server)
    }

    #[tokio::test]
    async fn a_daemon_that_answers_is_reached_and_one_on_its_way_out_is_not() {
        let dir = tempfile::tempdir().unwrap();

        // A daemon that has decided to stop still has its socket for a moment: the connection
        // lands in its backlog and is dropped unanswered.
        let leaving = dir.path().join("leaving.sock");
        let listener = UnixListener::bind(&leaving).unwrap();
        let daemon = thread::spawn(move || drop(listener.accept().unwrap()));
        let refused = IpcClient::connect_verified(&leaving, dir.path()).await;
        assert!(refused.is_err(), "a dead connection was handed out");
        daemon.join().unwrap();

        let serving = dir.path().join("serving.sock");
        let listener = UnixListener::bind(&serving).unwrap();
        let daemon = fake_daemon(listener, vec![json!({ "jsonrpc": "2.0", "result": {} })]);
        let client = IpcClient::connect_verified(&serving, dir.path()).await;
        assert!(client.is_ok(), "{:?}", client.err());
        drop(client);
        let served = daemon.join().unwrap();
        assert_eq!(served[0]["method"], "ping");
    }

    #[test]
    fn a_turn_on_a_daemon_is_one_holder_at_a_time_even_from_separate_opens() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("daemon.lock");

        let held = DaemonTurn::take_at(&lock).unwrap();
        // What a second test process does: its own open of the same file.
        let (tx, rx) = std::sync::mpsc::channel();
        let second = lock.clone();
        let waiter = thread::spawn(move || {
            let _turn = DaemonTurn::take_at(&second).unwrap();
            tx.send(()).unwrap();
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "two holders at once"
        );

        drop(held);
        rx.recv_timeout(Duration::from_secs(10))
            .expect("the turn passes on once it is given up");
        waiter.join().unwrap();
    }

    #[tokio::test]
    async fn call_tool_retries_transient_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let success = json!({
            "jsonrpc": "2.0",
            "result": { "content": [{ "type": "text", "text": "[]" }] }
        });
        let (mut client, server) = fake_client(dir.path(), vec![timeout_error(), success]);

        let response = client
            .call_tool("rust_analyzer_symbols", json!({"file_path": "src/lib.rs"}))
            .await
            .unwrap();
        assert!(response.get("content").is_some());
        drop(client);

        // The retry must be a fresh request with a new id but an unchanged payload.
        let served = server.join().unwrap();
        assert_eq!(served.len(), 2);
        assert_ne!(served[0]["id"], served[1]["id"]);
        assert_eq!(served[0]["method"], served[1]["method"]);
        assert_eq!(served[0]["params"], served[1]["params"]);
    }

    #[tokio::test]
    async fn call_tool_gives_up_after_repeated_timeouts() {
        let dir = tempfile::tempdir().unwrap();
        let responses = (0..TOOL_CALL_ATTEMPTS).map(|_| timeout_error()).collect();
        let (mut client, server) = fake_client(dir.path(), responses);

        let error = client
            .call_tool("rust_analyzer_symbols", json!({"file_path": "src/lib.rs"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("LSP request timeout"));
        drop(client);
        assert_eq!(server.join().unwrap().len(), TOOL_CALL_ATTEMPTS as usize);
    }

    #[tokio::test]
    async fn call_tool_does_not_retry_other_errors() {
        let dir = tempfile::tempdir().unwrap();
        let invalid = json!({
            "jsonrpc": "2.0",
            "error": { "code": -32602, "message": "Missing tool name", "data": null }
        });
        let (mut client, server) = fake_client(dir.path(), vec![invalid]);

        let error = client
            .call_tool("rust_analyzer_symbols", json!({"file_path": "src/lib.rs"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Missing tool name"));
        drop(client);
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn call_tool_does_not_retry_other_internal_errors() {
        let dir = tempfile::tempdir().unwrap();
        let died = json!({
            "jsonrpc": "2.0",
            "error": { "code": -32603, "message": "rust-analyzer process exited", "data": null }
        });
        let (mut client, server) = fake_client(dir.path(), vec![died]);

        let error = client
            .call_tool("rust_analyzer_symbols", json!({"file_path": "src/lib.rs"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("process exited"));
        drop(client);
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn send_request_rejects_mismatched_response_id() {
        let dir = tempfile::tempdir().unwrap();
        let desynced = json!({
            "jsonrpc": "2.0",
            "id": 999,
            "result": { "content": [] }
        });
        let (mut client, server) = fake_client(dir.path(), vec![desynced]);

        let error = client
            .call_tool("rust_analyzer_symbols", json!({"file_path": "src/lib.rs"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("does not match request id"));
        drop(client);
        assert_eq!(server.join().unwrap().len(), 1);
    }
}
