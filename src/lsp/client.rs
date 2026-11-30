use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::{
    collections::{hash_map::DefaultHasher, HashMap, HashSet},
    hash::{Hash, Hasher},
    path::PathBuf,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, SystemTime},
};
use tokio::{
    io::{AsyncWriteExt, BufWriter},
    process::{Child, Command},
    sync::{oneshot, Mutex},
};
use tracing::{debug, info, warn};

use crate::{
    config::{
        request_timeout, CANCEL_WRITE_LIMIT_MILLIS, GRACEFUL_SHUTDOWN_TIMEOUT_SECS,
        PROCESS_MONITOR_INTERVAL_MILLIS, QUIESCENT_TOKEN, REQUEST_ATTEMPTS,
        STDERR_DRAIN_LIMIT_MILLIS,
    },
    lsp::{
        checks::FinishedChecks,
        connection::{
            ExitReport, Flycheck, FlycheckProgress, PendingEntry, PendingRequests, PendingTracker,
            ProgressMap, SharedStdin, StderrTail,
        },
        error::LspError,
    },
    protocol::lsp::LSPRequest,
    uri,
    util::canonicalize_path,
};

/// How long a failure that an exit would explain waits for the monitor task's
/// verdict: one poll interval, plus the longest it waits for stderr to drain,
/// plus some room.
const EXIT_VERDICT_GRACE: Duration =
    Duration::from_millis(PROCESS_MONITOR_INTERVAL_MILLIS + STDERR_DRAIN_LIMIT_MILLIS + 250);

tokio::task_local! {
    /// MCP request id (canonical key form) of the request handler that owns
    /// the current task. `send_request` reads this so each LSP call can be
    /// indexed back to the originating MCP call for cancellation.
    pub(crate) static CURRENT_MCP_REQUEST_ID: String;
}

/// Why a message could not be written to rust-analyzer.
enum WriteFailure {
    /// There is no connection (any more).
    NoStdin,
    Io(std::io::Error),
    /// Its turn to write did not come in time; nothing was written.
    TimedOut,
    /// The write itself did not get through in time; rust-analyzer was ended.
    StoppedReading,
}

fn stopped_reading() -> LspError {
    LspError::Transport(
        "rust-analyzer has stopped reading its input and was ended; the next call starts it anew"
            .to_string(),
    )
}

/// Tracks state of a document opened in rust-analyzer so we can avoid
/// redundant disk reads and emit `didChange` only when content actually
/// differs.
#[derive(Debug, Clone)]
pub(super) struct OpenDocState {
    pub(super) version: i32,
    /// File mtime at the time we last (re-)synced. Lets us skip even hashing
    /// when the file hasn't been touched.
    pub(super) mtime: Option<SystemTime>,
    pub(super) content_hash: u64,
}

/// Shared state for an LSP client. All methods take `&self` so the client can be wrapped in
/// `Arc<RustAnalyzerClient>` and reused concurrently across spawned MCP request handlers.
pub struct RustAnalyzerClient {
    pub(super) process: Arc<Mutex<Option<Child>>>,
    pub(super) request_id: AtomicU64,
    pub(super) workspace_root: PathBuf,
    /// The settings rust-analyzer is started with, and the answer to its configuration
    /// requests afterwards.
    pub(super) settings: Arc<Value>,
    pub(super) stdin: SharedStdin,
    pub(super) pending_requests: PendingRequests,
    pub(super) initialized: AtomicBool,
    pub(super) open_documents: Mutex<HashMap<String, OpenDocState>>,
    pub(super) diagnostics: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    pub(super) progress: ProgressMap,
    /// Documents opened while rust-analyzer was still loading the workspace,
    /// whose `didSave` is owed: rust-analyzer 1.97 and 1.98 exit on a save
    /// that arrives during the load. Sent on the document's next use once the
    /// load is over.
    pub(super) held_back_saves: parking_lot::Mutex<HashSet<String>>,
    /// The cargo checks rust-analyzer reports, fed by the connection task.
    pub(super) flycheck: FlycheckProgress,
    /// Set when a check was asked for and rust-analyzer has never reported
    /// one: a version too old to report them. Spares every later diagnostics
    /// call the wait for a check to start.
    pub(super) gave_up_on_checks: AtomicBool,
    /// Numbers the cargo checks asked for on behalf of a diagnostics call.
    pub(super) checks_asked: AtomicU64,
    /// Counts the times the code was seen to change under rust-analyzer: a
    /// document found changed or gone on disk. A cargo check that was under
    /// way then has not seen the code as it is now.
    pub(super) code_changes: AtomicU64,
    /// Held by the one caller that is asking for a cargo check and waiting for
    /// it: a second request would end the first caller's check to start its
    /// own. Holds what the checks that ran to their end covered, so a caller
    /// that waited its turn can tell whether one of them saw its code.
    pub(super) check_turn: Mutex<FinishedChecks>,
    /// Set by the monitor task when rust-analyzer's process has exited. The MCP
    /// server polls this to decide whether to restart the client.
    pub(super) process_died: Arc<AtomicBool>,
    /// The last lines rust-analyzer wrote to stderr; with its exit status the
    /// only account of why it exited.
    pub(super) stderr_tail: StderrTail,
    /// How rust-analyzer exited, set by the monitor task before `process_died`.
    pub(super) exit_report: ExitReport,
}

impl RustAnalyzerClient {
    pub fn new(workspace_root: PathBuf, settings: Arc<Value>) -> Self {
        let workspace_root = canonicalize_path(workspace_root);

        Self {
            process: Arc::new(Mutex::new(None)),
            request_id: AtomicU64::new(1),
            workspace_root,
            settings,
            stdin: Arc::new(Mutex::new(None)),
            pending_requests: Arc::new(PendingTracker::default()),
            initialized: AtomicBool::new(false),
            open_documents: Mutex::new(HashMap::new()),
            diagnostics: Arc::new(Mutex::new(HashMap::new())),
            progress: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            held_back_saves: parking_lot::Mutex::new(HashSet::new()),
            flycheck: Arc::new(tokio::sync::watch::channel(Flycheck::default()).0),
            gave_up_on_checks: AtomicBool::new(false),
            checks_asked: AtomicU64::new(0),
            code_changes: AtomicU64::new(0),
            check_turn: Mutex::new(FinishedChecks::default()),
            process_died: Arc::new(AtomicBool::new(false)),
            stderr_tail: StderrTail::default(),
            exit_report: Arc::new(parking_lot::Mutex::new(None)),
        }
    }

    pub fn workspace_root(&self) -> &std::path::Path {
        &self.workspace_root
    }

    /// Returns `true` once the monitor has detected that rust-analyzer's
    /// process exited. The MCP server uses this to decide when to restart.
    pub fn is_dead(&self) -> bool {
        self.process_died.load(Ordering::Acquire)
    }

    /// The error to report for a rust-analyzer that has exited: how it exited
    /// and what it wrote last, as far as the monitor task got hold of it.
    pub fn died_error(&self) -> LspError {
        self.exit_report
            .lock()
            .clone()
            .unwrap_or_else(|| LspError::process_died(None, &[], &[]))
    }

    /// Whether rust-analyzer turns out to have exited within `grace`. Used
    /// after a failure that an exit would explain (a broken pipe, a failed
    /// handshake): the monitor task notices an exit only at its next poll.
    async fn exited_within(&self, grace: Duration) -> bool {
        let deadline = std::time::Instant::now() + grace;
        while !self.is_dead() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        true
    }

    /// Start rust-analyzer and complete the LSP handshake.
    ///
    /// A rust-analyzer that exits right away (not installed for the toolchain,
    /// a broken wrapper) fails the handshake with a broken pipe or a dropped
    /// request. What it wrote before exiting is the useful part, so that is
    /// what a failed start reports when the process is gone.
    pub async fn start(&self) -> Result<()> {
        match self.start_and_initialize().await {
            Ok(()) => Ok(()),
            Err(e) if self.exited_within(EXIT_VERDICT_GRACE).await => {
                debug!("rust-analyzer start failed with: {}", e);
                Err(anyhow::Error::new(self.died_error()))
            }
            Err(e) => Err(e),
        }
    }

    async fn start_and_initialize(&self) -> Result<()> {
        info!(
            "Starting rust-analyzer process in workspace: {}",
            self.workspace_root.display()
        );

        // Clear any existing diagnostics from previous sessions.
        self.diagnostics.lock().await.clear();

        // Find rust-analyzer executable.
        let rust_analyzer_path = find_rust_analyzer()?;
        info!("Using rust-analyzer at: {}", rust_analyzer_path.display());

        let mut cmd = Command::new(rust_analyzer_path);
        cmd.current_dir(&self.workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Backstop for the `Drop` impl: if the client is ever dropped without an
            // explicit `shutdown()` (panic, abandoned future, ctrl-c after a select! race),
            // tokio reaps the child instead of leaving it as a zombie.
            .kill_on_drop(true);

        // Pass through isolation environment variables if they're set.
        if let Ok(cache_home) = std::env::var("XDG_CACHE_HOME") {
            cmd.env("XDG_CACHE_HOME", cache_home);
        }
        if let Ok(target_dir) = std::env::var("CARGO_TARGET_DIR") {
            cmd.env("CARGO_TARGET_DIR", target_dir);
        }
        if let Ok(tmpdir) = std::env::var("TMPDIR") {
            cmd.env("TMPDIR", tmpdir);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| anyhow!("Failed to start rust-analyzer: {}", e))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("Failed to get stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("Failed to get stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("Failed to get stderr"))?;

        *self.stdin.lock().await = Some(BufWriter::new(stdin));

        // Start connection handlers. The shared `stdin` lets the response loop
        // reply to server-initiated requests like `window/workDoneProgress/create`.
        let stderr_reader =
            super::connection::spawn_stderr_reader(stderr, Arc::clone(&self.stderr_tail));
        super::connection::start_handlers(
            stdout,
            super::connection::ServerRequestAnswers {
                stdin: Arc::clone(&self.stdin),
                settings: Arc::clone(&self.settings),
            },
            Arc::clone(&self.pending_requests),
            Arc::clone(&self.diagnostics),
            Arc::clone(&self.progress),
            Arc::clone(&self.flycheck),
        );

        *self.process.lock().await = Some(child);

        // Spawn monitor task — flips `process_died` and drains pending requests
        // when rust-analyzer exits unexpectedly.
        super::connection::spawn_process_monitor(
            Arc::clone(&self.process),
            Arc::clone(&self.process_died),
            Arc::clone(&self.pending_requests),
            Arc::clone(&self.stderr_tail),
            stderr_reader,
            Arc::clone(&self.exit_report),
        );

        // Initialize LSP.
        self.initialize().await?;
        self.initialized.store(true, Ordering::Release);

        // Tell rust-analyzer its configuration changed. It ignores what comes with the
        // notification and asks for the settings itself, which the reader task answers.
        let config_params = json!({ "settings": { "rust-analyzer": &*self.settings } });
        let _ = self
            .send_notification("workspace/didChangeConfiguration", Some(config_params))
            .await;

        info!("rust-analyzer client started and initialized");
        Ok(())
    }

    /// Whether rust-analyzer last reported itself quiescent, i.e. with the
    /// workspace loaded and no load in flight. A client that has heard nothing
    /// yet counts as loading.
    pub fn is_loaded(&self) -> bool {
        self.progress
            .lock()
            .get(QUIESCENT_TOKEN)
            .is_some_and(|tx| *tx.borrow())
    }

    /// Wait until rust-analyzer reports the workspace as loaded, the process
    /// dies, or `timeout` elapses. Returns `true` only in the first case.
    ///
    /// Per call, not per start: rust-analyzer goes back to loading whenever
    /// the workspace changes shape (a `Cargo.toml` edit, a reload), and a
    /// request sent then is answered from a partial index just like one sent
    /// during the first load.
    pub async fn wait_until_loaded(&self, timeout: Duration) -> bool {
        // No deadline for a limit too long to put a date on, instead of the
        // panic the plain addition ends in.
        let deadline = std::time::Instant::now().checked_add(timeout);
        loop {
            if self.is_loaded() {
                return true;
            }
            if self.is_dead() {
                return false;
            }
            let remaining = deadline.map_or(Duration::MAX, |deadline| {
                deadline.saturating_duration_since(std::time::Instant::now())
            });
            if remaining.is_zero() {
                return false;
            }
            // Short slices, so a process that exits while loading ends the wait.
            let slice = remaining.min(Duration::from_millis(500));
            self.wait_for_progress_end(QUIESCENT_TOKEN, slice).await;
        }
    }

    pub(super) async fn send_notification(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<()> {
        let notification = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params.unwrap_or(json!({}))
        });

        let content = serde_json::to_string(&notification)?;
        let message = format!("Content-Length: {}\r\n\r\n{}", content.len(), content);

        debug!("Sending LSP notification: {}", method);

        let deadline = tokio::time::Instant::now() + request_timeout();
        match self.write_message(&message, deadline).await {
            Ok(()) => Ok(()),
            Err(WriteFailure::NoStdin) => Err(anyhow!("No stdin available")),
            Err(WriteFailure::Io(e)) => Err(e.into()),
            Err(WriteFailure::TimedOut) => Err(LspError::Timeout(method.to_string()).into()),
            Err(WriteFailure::StoppedReading) => Err(stopped_reading().into()),
        }
    }

    /// Write one framed message to rust-analyzer, by `deadline` at the latest.
    ///
    /// rust-analyzer reads its input on a thread of its own, so a write that
    /// does not get through means it has stopped reading altogether: stopped,
    /// frozen, or stuck. Every writer behind this one would wait as long, and
    /// so would whoever waits for a lock a writer holds. Past the deadline the
    /// message may be in the pipe in part, and nothing written after it would
    /// be understood, so the connection is given up: rust-analyzer is killed,
    /// the monitor reports it gone, and the next call starts a new one.
    async fn write_message(
        &self,
        message: &str,
        deadline: tokio::time::Instant,
    ) -> Result<(), WriteFailure> {
        // Under the stdin lock so concurrent senders don't interleave headers/bodies.
        let Ok(mut stdin_lock) = tokio::time::timeout_at(deadline, self.stdin.lock()).await else {
            // Nothing of this message was written: the stream is still in step.
            return Err(WriteFailure::TimedOut);
        };
        let Some(stdin) = stdin_lock.as_mut() else {
            return Err(WriteFailure::NoStdin);
        };
        let writing = async {
            stdin.write_all(message.as_bytes()).await?;
            stdin.flush().await
        };
        match tokio::time::timeout_at(deadline, writing).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(WriteFailure::Io(e)),
            Err(_) => {
                *stdin_lock = None;
                drop(stdin_lock);
                warn!("rust-analyzer has stopped reading its input; ending it");
                if let Some(process) = self.process.lock().await.as_mut() {
                    if let Err(e) = process.start_kill() {
                        warn!("Failed to kill rust-analyzer process: {}", e);
                    }
                }
                Err(WriteFailure::StoppedReading)
            }
        }
    }

    /// Ask rust-analyzer something and wait for its answer.
    ///
    /// rust-analyzer abandons a request whose analysis is superseded while it
    /// works on it ("content modified"), and every `didChange` this server
    /// sends — for any tool call, on any file — can do that to a request in
    /// flight. It means "ask again", so that is done here, for every caller.
    pub(super) async fn send_request(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, LspError> {
        self.send_request_within(method, params, request_timeout())
            .await
    }

    /// As [`Self::send_request`], with `limit` in place of the request
    /// timeout. The limit is on the request as its caller sees it, so the
    /// attempts share it.
    async fn send_request_within(
        &self,
        method: &str,
        params: Option<Value>,
        limit: Duration,
    ) -> Result<Value, LspError> {
        let deadline = tokio::time::Instant::now() + limit;
        let mut attempt = 1;
        loop {
            match self
                .send_request_once(method, params.clone(), deadline)
                .await
            {
                Err(LspError::ContentModified { .. }) if attempt < REQUEST_ATTEMPTS => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(LspError::Timeout(method.to_string()));
                    }
                    info!(
                        "rust-analyzer abandoned {} (content modified), asking again ({}/{})",
                        method, attempt, REQUEST_ATTEMPTS
                    );
                    attempt += 1;
                }
                Err(LspError::ContentModified { .. }) => {
                    return Err(LspError::ContentModified { attempts: attempt });
                }
                answer => return answer,
            }
        }
    }

    async fn send_request_once(
        &self,
        method: &str,
        params: Option<Value>,
        deadline: tokio::time::Instant,
    ) -> Result<Value, LspError> {
        let id = self.request_id.fetch_add(1, Ordering::Relaxed);

        let request = LSPRequest {
            jsonrpc: "2.0".to_string(),
            id,
            method: method.to_string(),
            params: params.clone(),
        };

        let content = serde_json::to_string(&request)
            .map_err(|e| LspError::Transport(format!("serialize: {}", e)))?;
        let message = format!("Content-Length: {}\r\n\r\n{}", content.len(), content);

        debug!("Sending LSP request: {} with params: {:?}", method, params);

        // Register the pending request *before* writing, so a fast response can't race past us.
        // Inherit the current MCP request id (if any) so cancel_mcp can find this LSP call later.
        let mcp_request_id = CURRENT_MCP_REQUEST_ID.try_with(|s| s.clone()).ok();
        let (tx, rx) = oneshot::channel();
        self.pending_requests.insert(
            id,
            PendingEntry {
                method: method.to_string(),
                sender: tx,
                mcp_request_id,
            },
        );

        match self.write_message(&message, deadline).await {
            Ok(()) => {}
            Err(failure) => {
                self.pending_requests.take(id);
                return Err(match failure {
                    WriteFailure::NoStdin => LspError::Transport("no stdin available".to_string()),
                    WriteFailure::TimedOut => LspError::Timeout(method.to_string()),
                    WriteFailure::StoppedReading => stopped_reading(),
                    // Writing to a rust-analyzer that just exited fails before
                    // the monitor task has noticed the exit; say that it
                    // exited, and why, rather than "broken pipe".
                    WriteFailure::Io(_) if self.exited_within(EXIT_VERDICT_GRACE).await => {
                        self.died_error()
                    }
                    WriteFailure::Io(e) => LspError::Transport(format!("write: {}", e)),
                });
            }
        }

        // Wait for the response until the deadline.
        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(LspError::Cancelled),
            Err(_) => {
                self.pending_requests.take(id);
                // Nobody waits for the answer any more; without this
                // rust-analyzer works it out all the same, and the caller's
                // next try is queued behind it.
                // Within a limit of its own: the caller's time is up, and a
                // rust-analyzer that has stopped reading takes no more writes.
                // A notification this small is either still to be written or
                // in the write buffer whole when the limit cuts in, so the
                // stream stays in step.
                let params = json!({ "id": id });
                let cancel = self.send_notification("$/cancelRequest", Some(params));
                match tokio::time::timeout(Duration::from_millis(CANCEL_WRITE_LIMIT_MILLIS), cancel)
                    .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => debug!("Failed to send $/cancelRequest for {}: {}", id, e),
                    Err(_) => debug!("$/cancelRequest for {} could not be written in time", id),
                }
                Err(LspError::Timeout(method.to_string()))
            }
        }
    }

    /// Cancel every LSP request that was issued under the given MCP request id.
    /// For each outstanding LSP call we (a) resolve its waiting sender with
    /// `LspError::Cancelled` so the in-flight handler unblocks immediately, and
    /// (b) send `$/cancelRequest` to rust-analyzer so it can stop the work
    /// instead of computing a result we'll throw away. Any late response
    /// rust-analyzer eventually delivers finds no entry in the tracker and is
    /// silently dropped.
    pub async fn cancel_mcp(&self, mcp_request_id: &str) {
        let entries = self.pending_requests.take_for_mcp(mcp_request_id);
        if entries.is_empty() {
            return;
        }

        debug!(
            "Cancelling {} LSP requests for MCP request {}",
            entries.len(),
            mcp_request_id
        );

        for (lsp_id, entry) in entries {
            let _ = entry.sender.send(Err(LspError::Cancelled));
            let params = json!({ "id": lsp_id });
            if let Err(e) = self
                .send_notification("$/cancelRequest", Some(params))
                .await
            {
                warn!("Failed to send $/cancelRequest for {}: {}", lsp_id, e);
            }
        }
    }

    async fn initialize(&self) -> Result<()> {
        let init_params = json!({
            "processId": std::process::id(),
            "rootUri": uri::path_to_uri(&self.workspace_root)?,
            "initializationOptions": &*self.settings,
            "capabilities": {
                "textDocument": {
                    "hover": {
                        "contentFormat": ["markdown", "plaintext"]
                    },
                    "completion": {
                        "completionItem": {
                            "snippetSupport": true
                        }
                    },
                    "definition": {
                        "linkSupport": true
                    },
                    "typeDefinition": {
                        "linkSupport": true
                    },
                    "implementation": {
                        "linkSupport": true
                    },
                    "callHierarchy": {
                        "dynamicRegistration": false
                    },
                    "typeHierarchy": {
                        "dynamicRegistration": false
                    },
                    "references": {},
                    // Without this rust-analyzer answers in the flat shape, whose
                    // only position is the item's full range: it starts at the doc
                    // comment or attribute, not at the name, and loses nesting.
                    "documentSymbol": {
                        "hierarchicalDocumentSymbolSupport": true
                    },
                    "codeAction": {
                        "codeActionLiteralSupport": {
                            "codeActionKind": {
                                "valueSet": [
                                    "quickfix",
                                    "refactor",
                                    "refactor.extract",
                                    "refactor.inline",
                                    "refactor.rewrite",
                                    "source",
                                    "source.organizeImports"
                                ]
                            }
                        },
                        "resolveSupport": {
                            "properties": ["edit"]
                        }
                    },
                    "publishDiagnostics": {
                        "relatedInformation": true,
                        "tagSupport": {
                            "valueSet": [1, 2]
                        }
                    },
                    "formatting": {},
                    "rename": {
                        "dynamicRegistration": false,
                        "prepareSupport": true
                    },
                    "signatureHelp": {
                        "dynamicRegistration": false,
                        "signatureInformation": {
                            "documentationFormat": ["markdown", "plaintext"],
                            "parameterInformation": {
                                "labelOffsetSupport": true
                            },
                            "activeParameterSupport": true
                        }
                    },
                    "inlayHint": {
                        "dynamicRegistration": false
                    }
                },
                "workspace": {
                    "didChangeConfiguration": {
                        "dynamicRegistration": false
                    },
                    "symbol": {
                        "dynamicRegistration": false
                    },
                    "fileOperations": {
                        "willRename": true
                    },
                    // Renaming a module renames its file, which rust-analyzer refuses to work
                    // out at all for a client that has not said it understands file operations.
                    "workspaceEdit": {
                        "documentChanges": true,
                        "resourceOperations": ["create", "rename", "delete"],
                        "failureHandling": "abort"
                    }
                },
                "window": {
                    "workDoneProgress": true
                },
                "experimental": {
                    "serverStatusNotification": true
                }
            }
        });

        self.send_request("initialize", Some(init_params)).await?;
        self.send_notification("initialized", Some(json!({})))
            .await?;

        // Request workspace reload to trigger cargo check.
        self.send_request("rust-analyzer/reloadWorkspace", None)
            .await
            .ok();

        Ok(())
    }

    /// Wait until rust-analyzer reports `$/progress` `end` for the given token, or
    /// the timeout elapses. If the token has already ended (or never been seen and
    /// then quickly ends), this returns immediately. Returns whether it ended.
    pub async fn wait_for_progress_end(&self, token: &str, timeout: Duration) -> bool {
        let mut rx = {
            let mut map = self.progress.lock();
            let sender = map.entry(token.to_string()).or_insert_with(|| {
                let (tx, _) = tokio::sync::watch::channel(false);
                tx
            });
            sender.subscribe()
        };

        if *rx.borrow() {
            return true;
        }

        tokio::time::timeout(timeout, async {
            while !*rx.borrow_and_update() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .is_ok()
    }

    pub async fn is_open(&self, uri: &str) -> bool {
        self.open_documents.lock().await.contains_key(uri)
    }

    /// Cheap freshness check: returns true if the document is open *and* the
    /// caller's mtime matches what we have on file. Lets the server skip even
    /// reading the file from disk when nothing has changed.
    pub async fn is_open_and_fresh(&self, uri: &str, mtime: Option<SystemTime>) -> bool {
        match self.open_documents.lock().await.get(uri) {
            Some(state) => match (state.mtime, mtime) {
                (Some(stored), Some(observed)) => stored == observed,
                _ => false,
            },
            None => false,
        }
    }

    /// Sync `content` to rust-analyzer if it differs from what we last sent.
    /// Sends `textDocument/didChange` (full-text variant) when the content
    /// hash changes, otherwise just refreshes the recorded mtime so future
    /// freshness checks short-circuit. Caller must already have established
    /// that the document is open.
    pub async fn update_document(
        &self,
        uri: &str,
        content: &str,
        mtime: Option<SystemTime>,
    ) -> Result<()> {
        let new_hash = hash_content(content);

        let mut open_docs = self.open_documents.lock().await;
        let Some(state) = open_docs.get_mut(uri) else {
            // Lost open state somehow — fall back to opening fresh.
            drop(open_docs);
            return self.open_document(uri, content).await;
        };

        if state.content_hash == new_hash {
            // No textual change; just record the new mtime so we can skip the
            // disk read next time.
            state.mtime = mtime;
            return Ok(());
        }

        let new_version = state.version.saturating_add(1);
        state.version = new_version;
        state.content_hash = new_hash;
        state.mtime = mtime;
        drop(open_docs);

        self.code_changes.fetch_add(1, Ordering::AcqRel);

        // Old diagnostics are now stale for this content.
        self.diagnostics.lock().await.remove(uri);

        debug!("Updating document {} to version {}", uri, new_version);
        let params = json!({
            "textDocument": { "uri": uri, "version": new_version },
            "contentChanges": [ { "text": content } ]
        });
        self.send_notification("textDocument/didChange", Some(params))
            .await?;
        Ok(())
    }

    pub async fn open_document(&self, uri: &str, content: &str) -> Result<()> {
        self.open_document_with_mtime(uri, content, None).await
    }

    /// Variant of `open_document` that records the file's mtime so subsequent
    /// freshness checks can short-circuit before reading from disk.
    pub async fn open_document_with_mtime(
        &self,
        uri: &str,
        content: &str,
        mtime: Option<SystemTime>,
    ) -> Result<()> {
        // Hold the open_documents lock across the didOpen send so check-then-insert is atomic
        // per-URI. Concurrent callers for the same URI either bail out early ("already open")
        // or wait their turn here.
        let mut open_docs = self.open_documents.lock().await;
        if open_docs.contains_key(uri) {
            debug!("Document already open: {}", uri);
            return Ok(());
        }

        self.diagnostics.lock().await.remove(uri);

        debug!("Opening document: {}", uri);
        let params = json!({
            "textDocument": {
                "uri": uri,
                "languageId": "rust",
                "version": 1,
                "text": content
            }
        });

        self.send_notification("textDocument/didOpen", Some(params))
            .await?;

        open_docs.insert(
            uri.to_string(),
            OpenDocState {
                version: 1,
                mtime,
                content_hash: hash_content(content),
            },
        );

        // A save makes rust-analyzer run its cargo check for the document. Not
        // during a workspace load, though: rust-analyzer 1.97 and 1.98 exit on a
        // save for a freshly opened document then. The save is owed instead and
        // follows on the document's next use; the check rust-analyzer runs on
        // its own once loaded covers the document until then.
        //
        // Noted while the document's entry is still locked: a close that got
        // in between would leave a save owed to a document that is not open.
        let loaded = self.is_loaded();
        if !loaded {
            self.held_back_saves.lock().insert(uri.to_string());
        }
        drop(open_docs);

        if loaded {
            self.send_did_save(uri).await?;
        }

        Ok(())
    }

    async fn send_did_save(&self, uri: &str) -> Result<()> {
        // A save makes rust-analyzer restart its cargo check; whoever is
        // waiting for a check has to know that one may be about to begin.
        self.flycheck
            .send_modify(|flycheck| flycheck.saved(uri, tokio::time::Instant::now()));
        let params = json!({ "textDocument": { "uri": uri } });
        self.send_notification("textDocument/didSave", Some(params))
            .await
    }

    /// Send the `didSave` owed to a document that was opened during a
    /// workspace load, if one is owed and the load is over. No-op otherwise.
    pub async fn send_held_back_save(&self, uri: &str) -> Result<()> {
        if !self.is_loaded() || !self.held_back_saves.lock().remove(uri) {
            return Ok(());
        }
        self.send_did_save(uri).await
    }

    /// Re-sync every already-open document whose on-disk state moved since we
    /// last pushed it.
    ///
    /// rust-analyzer keeps `didOpen`ed files as in-memory overlays and
    /// deliberately discards its own file-watcher events for them — the client
    /// is assumed to own their content. Our "client" is an MCP tool call, which
    /// owns nothing: every edit happens on disk, behind our back. Without this
    /// sweep, any file we ever opened stays frozen at the content we last sent,
    /// which silently corrupts workspace-wide queries *and* the cross-file
    /// resolution of the one file a request does re-read.
    ///
    /// Cheap in the common case: one `stat` per open document, no reads. Files
    /// that vanished from disk are closed so rust-analyzer falls back to its own
    /// view of them. Returns the number of documents that were re-read or closed.
    pub async fn resync_open_documents(&self) -> usize {
        // Snapshot first — the disk I/O and the `update_document` /
        // `close_document` calls below all re-take this lock.
        let snapshot: Vec<(String, Option<SystemTime>)> = self
            .open_documents
            .lock()
            .await
            .iter()
            .map(|(uri, state)| (uri.clone(), state.mtime))
            .collect();

        if snapshot.is_empty() {
            return 0;
        }

        let checks = snapshot.into_iter().map(|(uri, known_mtime)| async move {
            let path = uri::uri_to_path(&uri)?;
            let current_mtime = tokio::fs::metadata(&path)
                .await
                .ok()
                .and_then(|m| m.modified().ok());

            // Unchanged mtime is the overwhelmingly common case — skip the read.
            if let (Some(known), Some(current)) = (known_mtime, current_mtime) {
                if known == current {
                    return None;
                }
            }

            match tokio::fs::read_to_string(&path).await {
                Ok(content) => Some(Resync::Changed {
                    uri,
                    content,
                    mtime: current_mtime,
                }),
                // Gone or unreadable: drop the overlay rather than keep serving
                // content that no longer exists on disk.
                Err(_) => Some(Resync::Vanished { uri }),
            }
        });

        let mut resynced = 0;
        for action in futures::future::join_all(checks)
            .await
            .into_iter()
            .flatten()
        {
            let outcome = match &action {
                Resync::Changed {
                    uri,
                    content,
                    mtime,
                } => self.update_document(uri, content, *mtime).await,
                Resync::Vanished { uri } => self.close_document(uri).await,
            };
            match outcome {
                Ok(()) => resynced += 1,
                Err(e) => warn!("Failed to re-sync {} from disk: {}", action.uri(), e),
            }
        }

        if resynced > 0 {
            debug!("Re-synced {} externally modified document(s)", resynced);
        }
        resynced
    }

    /// Send `textDocument/didClose` and forget the document. No-op if the
    /// URI was not open. Used after a file move so rust-analyzer drops its
    /// stale view of the old path.
    pub async fn close_document(&self, uri: &str) -> Result<()> {
        // The owed save goes with the entry, under the same lock: taken off
        // afterwards, it could be the one of a document opened again since.
        let removed = {
            let mut open_docs = self.open_documents.lock().await;
            let removed = open_docs.remove(uri).is_some();
            if removed {
                self.held_back_saves.lock().remove(uri);
            }
            removed
        };
        if !removed {
            return Ok(());
        }
        self.code_changes.fetch_add(1, Ordering::AcqRel);
        self.diagnostics.lock().await.remove(uri);
        let params = json!({
            "textDocument": { "uri": uri }
        });
        self.send_notification("textDocument/didClose", Some(params))
            .await?;
        Ok(())
    }

    pub async fn shutdown(&self) -> Result<()> {
        if self.initialized.swap(false, Ordering::AcqRel) {
            // Its own short limit: the caller holds the workspace locked for
            // as long as this takes, and the process is killed below anyway.
            // The limit is on the asking as a whole, writes included: nothing
            // can be written to a rust-analyzer that has stopped reading, and
            // the kill below has to be reached all the same.
            let limit = Duration::from_secs(GRACEFUL_SHUTDOWN_TIMEOUT_SECS);
            let asking = async {
                if let Err(e) = self.send_request_within("shutdown", None, limit).await {
                    debug!(
                        "LSP shutdown request failed (process may already be gone): {}",
                        e
                    );
                }
                if let Err(e) = self.send_notification("exit", None).await {
                    debug!("LSP exit notification failed: {}", e);
                }
            };
            if tokio::time::timeout(limit, asking).await.is_err() {
                debug!("rust-analyzer could not be asked to shut down within {limit:?}");
            }
        }

        if let Some(mut process) = self.process.lock().await.take() {
            if let Err(e) = process.kill().await {
                warn!("Failed to kill rust-analyzer process: {}", e);
            }
            if let Err(e) = process.wait().await {
                warn!("Failed to reap rust-analyzer process: {}", e);
            }
        }

        // Drop stdin so the BufWriter releases the FD.
        *self.stdin.lock().await = None;

        // Clear open documents and diagnostics.
        self.open_documents.lock().await.clear();
        self.held_back_saves.lock().clear();
        self.diagnostics.lock().await.clear();
        Ok(())
    }
}

impl Drop for RustAnalyzerClient {
    /// Backstop for callers that drop the client without `shutdown()`.
    /// `kill_on_drop(true)` on the spawned `Command` already arranges for
    /// tokio to reap the child as soon as the `Child` value drops; here we
    /// just make sure that happens by taking the `Child` out of its mutex.
    /// We intentionally don't `await` anything — `Drop` is sync.
    fn drop(&mut self) {
        // Best effort: try to grab the child without blocking. If the mutex
        // is contended (e.g. shutdown is in flight on another task), the
        // owner of that lock is responsible for cleanup.
        if let Ok(mut guard) = self.process.try_lock() {
            if let Some(mut child) = guard.take() {
                // start_kill is sync; the kernel-level reap happens via the
                // tokio runtime's child-reaper.
                let _ = child.start_kill();
            }
        }
    }
}

/// What `resync_open_documents` decided to do with one open document.
enum Resync {
    Changed {
        uri: String,
        content: String,
        mtime: Option<SystemTime>,
    },
    Vanished {
        uri: String,
    },
}

impl Resync {
    fn uri(&self) -> &str {
        match self {
            Resync::Changed { uri, .. } | Resync::Vanished { uri } => uri,
        }
    }
}

fn hash_content(content: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    hasher.finish()
}

fn find_rust_analyzer() -> Result<PathBuf> {
    if let Ok(p) = which::which("rust-analyzer") {
        return Ok(p);
    }
    // Fallback: ~/.cargo/bin install location, in case PATH wasn't inherited
    // (e.g. when this binary is launched from a GUI on macOS/Linux).
    if let Some(home) = std::env::var_os("HOME") {
        let cargo_bin = PathBuf::from(home).join(".cargo/bin/rust-analyzer");
        if cargo_bin.exists() {
            return Ok(cargo_bin);
        }
    }
    Err(anyhow!(
        "Failed to find rust-analyzer in PATH or ~/.cargo/bin. Please ensure rust-analyzer is installed."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::connection::handle_server_status;

    fn report_quiescent(client: &RustAnalyzerClient, quiescent: bool) {
        handle_server_status(
            &json!({
                "method": "experimental/serverStatus",
                "params": { "health": "ok", "quiescent": quiescent }
            }),
            &client.progress,
            &client.flycheck,
        );
    }

    #[tokio::test]
    async fn a_client_counts_as_loaded_only_while_rust_analyzer_says_so() {
        let client = RustAnalyzerClient::new(PathBuf::from("."), Arc::new(Value::Null));
        // A client that has heard nothing yet, as after every (re)start.
        assert!(!client.wait_until_loaded(Duration::from_millis(20)).await);

        report_quiescent(&client, true);
        assert!(client.wait_until_loaded(Duration::ZERO).await);

        // A reload makes rust-analyzer busy again, and the wait applies again.
        report_quiescent(&client, false);
        assert!(!client.wait_until_loaded(Duration::from_millis(20)).await);
    }

    #[tokio::test]
    async fn the_wait_ends_as_soon_as_the_workspace_is_loaded() {
        let client = Arc::new(RustAnalyzerClient::new(
            PathBuf::from("."),
            Arc::new(Value::Null),
        ));
        let reporter = Arc::clone(&client);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            report_quiescent(&reporter, true);
        });

        let started = std::time::Instant::now();
        assert!(client.wait_until_loaded(Duration::from_secs(30)).await);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn the_wait_ends_when_rust_analyzer_exits_while_loading() {
        let client = Arc::new(RustAnalyzerClient::new(
            PathBuf::from("."),
            Arc::new(Value::Null),
        ));
        let monitor = Arc::clone(&client);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            monitor.process_died.store(true, Ordering::Release);
        });

        let started = std::time::Instant::now();
        assert!(!client.wait_until_loaded(Duration::from_secs(30)).await);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_limit_too_long_to_put_a_date_on_is_a_wait_without_one() {
        let client = RustAnalyzerClient::new(PathBuf::from("."), Arc::new(Value::Null));
        report_quiescent(&client, true);
        assert!(client.wait_until_loaded(Duration::MAX).await);

        // Still ended by what ends any wait.
        report_quiescent(&client, false);
        client.process_died.store(true, Ordering::Release);
        assert!(!client.wait_until_loaded(Duration::MAX).await);
    }
}
