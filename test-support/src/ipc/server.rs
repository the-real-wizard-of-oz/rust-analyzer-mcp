use anyhow::Result;
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::{ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

/// Shared handle to the MCP server's stdio, keeping each request write paired with its
/// response read.
type SharedPipes = Arc<Mutex<(ChildStdin, BufReader<ChildStdout>)>>;

/// Start a standalone MCP server process that listens on Unix socket
pub fn start_server(workspace_path: &Path, project_type: &str) -> Result<()> {
    let socket_path = socket_path(project_type, workspace_path);

    // Bind before the expensive rust-analyzer startup: the bound socket is what arbitrates
    // between daemons racing to serve the same project type. Losers exit quietly, and clients'
    // connect attempts simply queue in the backlog until the accept loop starts.
    let listener = match UnixListener::bind(&socket_path) {
        Ok(listener) => listener,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            if UnixStream::connect(&socket_path).is_ok() {
                // Another daemon already serves this project type.
                return Ok(());
            }
            // Stale socket left behind by a dead daemon.
            fs::remove_file(&socket_path)?;
            UnixListener::bind(&socket_path)?
        }
        Err(e) => return Err(e.into()),
    };
    if let Some(socket_dir) = socket_path.parent() {
        prune_old_logs(socket_dir, DAEMON_LOG_KEPT);
    }
    // The socket's name does not say whose it is, so the log has to.
    eprintln!(
        "MCP server for {project_type} on {} listening on {}",
        workspace_path.display(),
        socket_path.display()
    );

    // Start rust-analyzer process
    let binary = server_binary()?;

    // Isolate cargo state per project type: several daemons (and other tests) share the same
    // workspace, and serializing on one target-directory lock starves them into LSP timeouts on
    // slow CI runners.
    let isolation_dir = std::env::temp_dir().join(format!("rust-analyzer-mcp-ipc-{project_type}"));
    fs::create_dir_all(isolation_dir.join("target"))?;
    fs::create_dir_all(isolation_dir.join("cache"))?;

    let mut rust_analyzer = Command::new(&binary)
        .arg(workspace_path.to_str().unwrap())
        .env("CARGO_TARGET_DIR", isolation_dir.join("target"))
        .env("XDG_CACHE_HOME", isolation_dir.join("cache"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Keep the MCP server's logs in this daemon's log file for post-mortem debugging.
        .stderr(Stdio::inherit())
        // Disable workspace-registry persistence — tests must not write to
        // the user's real ~/.local/state/rust-analyzer-mcp/.
        .env("RUST_ANALYZER_MCP_STATE_DIR", "")
        .spawn()?;

    let mut stdin = rust_analyzer.stdin.take().unwrap();
    let mut stdout = BufReader::new(rust_analyzer.stdout.take().unwrap());

    // Initialize rust-analyzer
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "0.1.0",
            "capabilities": {},
            "clientInfo": {
                "name": "ipc-server",
                "version": "1.0.0"
            }
        }
    });

    let request_str = serde_json::to_string(&request)?;
    stdin.write_all(request_str.as_bytes())?;
    stdin.write_all(b"\n")?;
    stdin.flush()?;

    let mut line = String::new();
    stdout.read_line(&mut line)?;

    let response: Value = serde_json::from_str(&line)?;
    if response.get("error").is_some() {
        return Err(anyhow::anyhow!("Failed to initialize: {:?}", response));
    }

    // Wait for rust-analyzer to be ready
    wait_for_ready(&mut stdin, &mut stdout, workspace_path)?;

    let last_activity = Arc::new(Mutex::new(Instant::now()));
    let shutdown = Arc::new(AtomicBool::new(false));
    let request_id = Arc::new(AtomicU64::new(100)); // Start at 100 to avoid conflicts
    let pipes = Arc::new(Mutex::new((stdin, stdout)));
    let active_clients = Arc::new(AtomicUsize::new(0));

    // Spawn idle timeout checker. Only shut down while no client is connected, so a slow
    // in-flight request or a briefly quiet client cannot get the server killed under them.
    let timeout_activity = last_activity.clone();
    let timeout_shutdown = shutdown.clone();
    let timeout_active = active_clients.clone();
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(1));

        if timeout_shutdown.load(Ordering::SeqCst) {
            break;
        }

        let last = timeout_activity.lock().unwrap();
        if last.elapsed() > Duration::from_secs(15) && timeout_active.load(Ordering::SeqCst) == 0 {
            eprintln!("Server idle for 15 seconds, shutting down");
            timeout_shutdown.store(true, Ordering::SeqCst);
            break;
        }
    });

    // Main server loop
    while !shutdown.load(Ordering::SeqCst) {
        // Set timeout for accept to check shutdown periodically
        listener.set_nonblocking(true)?;

        match listener.accept() {
            Ok((stream, _)) => {
                // The listener is non-blocking so that the accept above can poll for shutdown,
                // and on the BSDs -- macOS among them -- an accepted connection inherits that
                // from its listener, where on Linux it does not. Everything below treats the
                // connection as blocking: left inherited, a response larger than the socket's
                // send buffer comes back as a partial write and the client is handed a line that
                // stops mid-JSON.
                stream.set_nonblocking(false)?;

                // Update last activity
                *last_activity.lock().unwrap() = Instant::now();

                // Handle each client on its own thread: a client keeps its connection open for
                // as long as it lives, so serving it inline would starve every later client.
                let pipes = Arc::clone(&pipes);
                let last_activity = Arc::clone(&last_activity);
                let request_id = Arc::clone(&request_id);
                let shutdown = Arc::clone(&shutdown);
                let active_clients = Arc::clone(&active_clients);
                active_clients.fetch_add(1, Ordering::SeqCst);
                thread::spawn(move || {
                    if let Err(e) =
                        handle_client(stream, pipes, last_activity, request_id, &shutdown)
                    {
                        eprintln!("Client connection error: {}", e);
                    }
                    active_clients.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // No connection, check if we should shutdown
                thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                eprintln!("Accept error: {}", e);
                break;
            }
        }
    }

    // Cleanup. Remove the socket first so a retrying client spawns a fresh daemon instead of
    // reaching this dying one.
    let _ = fs::remove_file(&socket_path);
    let _ = rust_analyzer.kill();
    eprintln!("MCP server shutdown");

    Ok(())
}

/// Serve one client connection until it disconnects.
fn handle_client(
    mut stream: UnixStream,
    pipes: SharedPipes,
    last_activity: Arc<Mutex<Instant>>,
    request_id: Arc<AtomicU64>,
    shutdown: &AtomicBool,
) -> Result<()> {
    let mut stream_reader = BufReader::new(stream.try_clone()?);

    loop {
        let mut request_line = String::new();
        let bytes = stream_reader.read_line(&mut request_line)?;

        if bytes == 0 {
            return Ok(()); // Client disconnected.
        }

        // Update last activity.
        *last_activity.lock().unwrap() = Instant::now();

        // Parse request.
        let request: Value = serde_json::from_str(&request_line)?;

        // Refuse requests the MCP server would not answer, instead of wedging the shared pipe
        // waiting for a response that never comes.
        if !request["method"].is_string() {
            let error = json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "error": { "code": -32600, "message": "Invalid request: missing method" }
            });
            stream.write_all(serde_json::to_string(&error)?.as_bytes())?;
            stream.write_all(b"\n")?;
            stream.flush()?;
            continue;
        }

        // Forward to rust-analyzer.
        let id = request_id.fetch_add(1, Ordering::SeqCst);
        let mut forward_request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": request["method"],
        });

        if let Some(params) = request.get("params") {
            forward_request["params"] = params.clone();
        }

        let forward_str = serde_json::to_string(&forward_request)?;

        // All clients share the single rust-analyzer-mcp pipe, so the request write and the
        // response read must stay paired under one critical section.
        let mut response_line = String::new();
        let forwarded = {
            let mut pipes = pipes.lock().unwrap();
            let (stdin, stdout) = &mut *pipes;
            stdin
                .write_all(forward_str.as_bytes())
                .and_then(|_| stdin.write_all(b"\n"))
                .and_then(|_| stdin.flush())
                .and_then(|_| stdout.read_line(&mut response_line))
        };

        // A pipe failure or EOF means the MCP server is gone; shut the whole IPC server down so
        // it cannot linger as a zombie accepting clients it can no longer serve.
        match forwarded {
            Ok(0) => {
                shutdown.store(true, Ordering::SeqCst);
                anyhow::bail!("MCP server closed its stdout");
            }
            Err(e) => {
                shutdown.store(true, Ordering::SeqCst);
                return Err(anyhow::anyhow!("MCP server pipe error: {}", e));
            }
            Ok(_) => {}
        }

        // An unparseable frame means the shared pipe is corrupt; every client on it would be
        // affected, so retire the whole daemon rather than just this connection.
        let mut response: Value = match serde_json::from_str(&response_line) {
            Ok(response) => response,
            Err(e) => {
                shutdown.store(true, Ordering::SeqCst);
                anyhow::bail!("Unparseable MCP response on the shared pipe: {e}");
            }
        };

        // Refuse to relabel a frame that is not the response to the request just forwarded: a
        // stale or unsolicited frame means the pipe is desynced, and relabeling it would hand
        // this client (and everyone after it) someone else's answers.
        if response["id"] != json!(id) {
            shutdown.store(true, Ordering::SeqCst);
            anyhow::bail!(
                "MCP response id {} does not match forwarded id {}; shutting down desynced pipe",
                response["id"],
                id
            );
        }

        // Forward the response to the client with its original request id restored: the daemon
        // rewrites ids on the shared pipe, and the client correlates responses by the id it
        // sent.
        response["id"] = request["id"].clone();
        stream.write_all(serde_json::to_string(&response)?.as_bytes())?;
        stream.write_all(b"\n")?;
        stream.flush()?;

        // Update activity.
        *last_activity.lock().unwrap() = Instant::now();
    }
}

fn wait_for_ready(
    stdin: &mut std::process::ChildStdin,
    stdout: &mut BufReader<std::process::ChildStdout>,
    workspace_path: &Path,
) -> Result<()> {
    let test_file = workspace_path.join("src/lib.rs");
    if !test_file.exists() {
        return Ok(());
    }

    let start = Instant::now();
    // Cold rust-analyzer starts routinely exceed 10 seconds in CI, especially with several
    // instances contending for the same target directory.
    let timeout = Duration::from_secs(60);
    let mut request_id = 10;

    loop {
        if start.elapsed() > timeout {
            return Err(anyhow::anyhow!("Timeout waiting for rust-analyzer"));
        }

        let request = json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "tools/call",
            "params": {
                "name": "rust_analyzer_symbols",
                "arguments": {
                    "file_path": test_file.to_str().unwrap()
                }
            }
        });

        request_id += 1;

        let request_str = serde_json::to_string(&request)?;
        stdin.write_all(request_str.as_bytes())?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;

        let mut line = String::new();
        stdout.read_line(&mut line)?;

        let response: Value = serde_json::from_str(&line)?;

        // Check if we have a valid response with non-null content.
        let Some(result) = response.get("result") else {
            thread::sleep(Duration::from_millis(200));
            continue;
        };

        let Some(content) = result.get("content") else {
            thread::sleep(Duration::from_millis(200));
            continue;
        };

        let Some(array) = content.as_array() else {
            thread::sleep(Duration::from_millis(200));
            continue;
        };

        if array.is_empty() {
            thread::sleep(Duration::from_millis(200));
            continue;
        }

        let Some(text) = array[0].get("text") else {
            thread::sleep(Duration::from_millis(200));
            continue;
        };

        if text.as_str() != Some("null") {
            break;
        }

        thread::sleep(Duration::from_millis(200));
    }

    // Give it more time to stabilize
    thread::sleep(Duration::from_secs(1));
    Ok(())
}

/// The MCP server binary a daemon of this build runs.
///
/// The one of the daemon's own build profile, so that a developer iterating in debug mode does
/// not get a stale release binary (or the other way round); whichever exists if that profile
/// has not been built yet.
pub fn server_binary() -> Result<PathBuf> {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string());
    let project_root = Path::new(&manifest_dir);

    let release_binary = project_root.join("target/release/rust-analyzer-mcp");
    let debug_binary = project_root.join("target/debug/rust-analyzer-mcp");
    let (preferred, fallback) = if cfg!(debug_assertions) {
        (debug_binary, release_binary)
    } else {
        (release_binary, debug_binary)
    };

    if preferred.exists() {
        Ok(preferred)
    } else if fallback.exists() {
        Ok(fallback)
    } else {
        Err(anyhow::anyhow!("rust-analyzer-mcp binary not found"))
    }
}

/// What tells one build of the server binary at `binary` from another: where it is, when it was
/// written and how large it is. Empty for a binary that is not there.
fn binary_stamp(binary: &Path) -> Vec<u8> {
    let Ok(meta) = fs::metadata(binary) else {
        return Vec::new();
    };
    let written = meta
        .modified()
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_nanos());

    let mut stamp = binary.as_os_str().as_encoded_bytes().to_vec();
    stamp.push(0);
    stamp.extend_from_slice(&written.to_le_bytes());
    stamp.extend_from_slice(&meta.len().to_le_bytes());
    stamp
}

/// How long a daemon's log is kept after its last line.
const DAEMON_LOG_KEPT: Duration = Duration::from_secs(3 * 24 * 60 * 60);

/// Remove the logs in `socket_dir` that nothing has written to for `kept`.
///
/// The server binary is part of a socket's name, so every rebuild starts a
/// log under a new name and nothing ever comes back to the old one. The lock
/// files beside them are left alone: they are empty, and removing one that a
/// test run holds would let a second run in beside it.
fn prune_old_logs(socket_dir: &Path, kept: Duration) {
    let Ok(entries) = fs::read_dir(socket_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // `<key>.log`, and `<key>.log.old` it is rotated to.
        let is_log = path
            .extension()
            .is_some_and(|extension| extension == "log" || extension == "old");
        let untouched_for_long = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > kept);
        if is_log && untouched_for_long {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Where the daemon for `project_type` on `workspace_path` listens.
///
/// A unix socket's path has to fit in `sun_path`: 108 bytes on Linux and 104 on macOS, both
/// including the terminator, and a temporary directory on macOS is already about half of that
/// (`/var/folders/xx/<26 characters>/T/`). So the directory is named as briefly as it can
/// stand being, and the file is named by a fixed-length key instead of by the project type,
/// whose length would otherwise decide which tests can reach a daemon at all.
///
/// The workspace is part of the key because the directory is shared by everything on the
/// machine: two checkouts running their tests at the same time must each get a daemon that
/// runs their own server on their own workspace, not whichever started first.
///
/// The server binary is part of it because a daemon outlives the test run that started it by
/// its idle time: after a quick rebuild the next run would otherwise reach a daemon still
/// running the previous build, and pass or fail on code that is no longer the code under test.
/// A debug and a release run of one checkout are kept apart the same way.
pub fn socket_path(project_type: &str, workspace_path: &Path) -> PathBuf {
    let socket_dir = std::env::temp_dir().join("ra-mcp-socks");
    let _ = fs::create_dir_all(&socket_dir);
    let stamp = server_binary().map_or_else(|_| Vec::new(), |binary| binary_stamp(&binary));
    socket_dir.join(format!(
        "{:012x}.sock",
        socket_key(project_type, workspace_path, &stamp)
    ))
}

/// 48 bits of FNV-1a over the project type, the workspace path and the server binary's stamp.
/// Written out rather than taken from `std::hash`, whose output is not promised to agree
/// between the test binary and the daemon, and both have to arrive at the same path.
fn socket_key(project_type: &str, workspace_path: &Path, binary_stamp: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    let workspace = workspace_path.as_os_str().as_encoded_bytes();
    // The zero bytes keep ("ab", "c") and ("a", "bc") apart.
    let bytes = project_type
        .bytes()
        .chain([0])
        .chain(workspace.iter().copied())
        .chain([0])
        .chain(binary_stamp.iter().copied());
    let hash = bytes.fold(OFFSET_BASIS, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(PRIME)
    });
    hash & 0xffff_ffff_ffff
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, process::Child};

    #[test]
    fn logs_nothing_wrote_to_for_long_are_removed_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(4 * 24 * 60 * 60);
        let file = |name: &str, old: bool| {
            let path = dir.path().join(name);
            let file = fs::File::create(&path).unwrap();
            if old {
                file.set_modified(long_ago).unwrap();
            }
            path
        };
        let old_log = file("0123456789ab.log", true);
        let old_rotated = file("0123456789ab.log.old", true);
        let old_lock = file("0123456789ab.lock", true);
        let recent_log = file("ba9876543210.log", false);

        prune_old_logs(dir.path(), Duration::from_secs(3 * 24 * 60 * 60));

        assert!(!old_log.exists(), "the old log is still there");
        assert!(!old_rotated.exists(), "the old rotated log is still there");
        assert!(old_lock.exists(), "a lock file was removed");
        assert!(recent_log.exists(), "a log still written to was removed");
    }

    #[test]
    fn socket_path_is_one_per_project_type_and_workspace() {
        let here = Path::new("/checkouts/one/test-project");
        let there = Path::new("/checkouts/two/test-project");

        assert_eq!(
            socket_path("test-project", here),
            socket_path("test-project", here)
        );
        assert_ne!(
            socket_path("test-project", here),
            socket_path("test-project", there),
            "two checkouts must not share a daemon"
        );
        assert_ne!(
            socket_path("test-project", here),
            socket_path("test-project-diagnostics", here),
            "two project types must not share a daemon"
        );
    }

    #[test]
    fn the_socket_changes_with_the_server_binary_it_would_reach() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Path::new("/somewhere/checkout/test-project");
        let debug = dir.path().join("debug-server");
        let release = dir.path().join("release-server");
        fs::write(&debug, "one build").unwrap();
        fs::write(&release, "one build").unwrap();

        let key = |binary: &Path| socket_key("test-project", workspace, &binary_stamp(binary));
        let first_build = key(&debug);
        assert_eq!(first_build, key(&debug));
        // Two profiles of one checkout are two binaries.
        assert_ne!(first_build, key(&release));

        // A rebuild: same path, same size, built later.
        let later = std::time::SystemTime::now() + Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(&debug)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert_ne!(first_build, key(&debug));
    }

    #[test]
    fn socket_path_length_does_not_depend_on_the_project_type() {
        let workspace = Path::new("/checkouts/one/test-project");
        let short = socket_path("a", workspace);
        let long = socket_path(
            "a-project-type-far-longer-than-any-socket-path-could-hold-next-to-a-long-tmpdir",
            &workspace.join("nested/deeper/and/deeper/still"),
        );

        assert_eq!(
            short.as_os_str().len(),
            long.as_os_str().len(),
            "{} vs {}",
            short.display(),
            long.display()
        );
    }

    /// Spawn a shell standing in for the MCP server on the shared pipe: `script` reads request
    /// lines on stdin and writes response lines on stdout.
    fn fake_mcp_server(script: &str) -> (Child, SharedPipes) {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        (child, Arc::new(Mutex::new((stdin, stdout))))
    }

    /// Run one request through `handle_client` against the given fake MCP server script and
    /// return the handler's result, the shutdown flag, and what the client received.
    fn forward_one_request(script: &str) -> (Result<()>, bool, String) {
        let (mut child, pipes) = fake_mcp_server(script);
        let (daemon_side, client_side) = UnixStream::pair().unwrap();

        // Write the request up front and close the write half so the handler sees a client
        // that sends one request and disconnects.
        (&client_side)
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\",\"params\":{}}\n")
            .unwrap();
        client_side.shutdown(std::net::Shutdown::Write).unwrap();

        let shutdown = AtomicBool::new(false);
        let result = handle_client(
            daemon_side,
            pipes,
            Arc::new(Mutex::new(Instant::now())),
            Arc::new(AtomicU64::new(100)),
            &shutdown,
        );

        let mut received = String::new();
        BufReader::new(client_side)
            .read_to_string(&mut received)
            .unwrap();

        let _ = child.kill();
        let _ = child.wait();

        (result, shutdown.load(Ordering::SeqCst), received)
    }

    #[test]
    fn restores_client_id_on_forwarded_response() {
        // The echo server answers with the forwarded request itself, so the response carries
        // the daemon's rewritten id; the client must get its own id back.
        let (result, shutdown, received) =
            forward_one_request(r#"while IFS= read -r line; do printf '%s\n' "$line"; done"#);

        result.unwrap();
        assert!(!shutdown);
        let response: Value = serde_json::from_str(&received).unwrap();
        assert_eq!(response["id"], json!(7));
    }

    #[test]
    fn shuts_down_on_desynced_response_id() {
        // A frame that is not the response to the forwarded request must not be relabeled as
        // one; the daemon has to treat the pipe as desynced and retire itself.
        let (result, shutdown, received) = forward_one_request(
            r#"while IFS= read -r line; do printf '{"jsonrpc":"2.0","id":424242,"result":null}\n'; done"#,
        );

        let error = result.unwrap_err();
        assert!(error.to_string().contains("does not match forwarded id"));
        assert!(shutdown);
        assert!(received.is_empty());
    }

    #[test]
    fn shuts_down_on_unparseable_response() {
        let (result, shutdown, received) =
            forward_one_request(r#"while IFS= read -r line; do printf 'not json\n'; done"#);

        assert!(result.is_err());
        assert!(shutdown);
        assert!(received.is_empty());
    }
}
