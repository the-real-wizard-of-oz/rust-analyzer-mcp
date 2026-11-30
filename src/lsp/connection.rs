use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, BufWriter},
    process::{Child, ChildStdin},
    sync::{oneshot, watch, Mutex},
    time::Instant,
};
use tracing::{debug, error, info, warn};

use crate::{
    config::{
        PANIC_BACKTRACE_LINES, PANIC_TO_EXIT_LIMIT_SECS, PROCESS_MONITOR_INTERVAL_MILLIS,
        QUIESCENT_TOKEN, STDERR_DRAIN_LIMIT_MILLIS, STDERR_TAIL_LINES,
    },
    lsp::error::LspError,
    protocol::lsp::LSPResponse,
};

pub type ResponseSender = oneshot::Sender<Result<Value, LspError>>;
/// Watch channels for states of rust-analyzer a caller can wait on, by key. The
/// only one kept is `QUIESCENT_TOKEN`, `true` while the workspace is loaded.
/// Stored as `watch::Sender` so late subscribers see the latest value
/// (level-triggered).
pub type ProgressMap = Arc<parking_lot::Mutex<HashMap<String, watch::Sender<bool>>>>;
pub type SharedStdin = Arc<Mutex<Option<BufWriter<ChildStdin>>>>;
/// What rust-analyzer wrote to stderr that can explain an exit.
pub type StderrTail = Arc<parking_lot::Mutex<StderrMemory>>;

/// The part of rust-analyzer's stderr that is kept.
#[derive(Debug, Default)]
pub struct StderrMemory {
    /// The panic rust-analyzer may be dying of: its `panicked at` line and the
    /// line after it, which is the message. A backtrace of dozens of frames
    /// follows a panic, so the last lines alone are frames and no longer say
    /// what went wrong.
    panic: Vec<String>,
    /// When that panic was written, and how many lines were written after its
    /// first. rust-analyzer survives a panic in a request handler, which is
    /// written here all the same; such a panic must not be passed off as the
    /// cause of an exit that came later.
    panic_at: Option<Instant>,
    lines_since_panic: usize,
    /// The last lines, oldest first.
    tail: VecDeque<String>,
}

impl StderrMemory {
    fn remember(&mut self, line: &str) {
        let line: String = line.chars().take(STDERR_TAIL_LINE_CHARS).collect();
        if line.contains("panicked at") && self.panic_was_survived() {
            // A panic that follows another closely is left out here: it is a
            // thread dying of the first, and the first is the cause.
            self.panic = vec![line.clone()];
            self.panic_at = Some(Instant::now());
            self.lines_since_panic = 0;
        } else if !self.panic.is_empty() {
            self.lines_since_panic += 1;
            if self.panic.len() == 1 {
                self.panic.push(line.clone());
            }
        }
        if self.tail.len() == STDERR_TAIL_LINES {
            self.tail.pop_front();
        }
        self.tail.push_back(line);
    }

    /// Whether there is no panic rust-analyzer could still be dying of: none
    /// was written, or more than a backtrace was written since, or too long
    /// ago for an exit now to be its doing.
    fn panic_was_survived(&self) -> bool {
        let limit = Duration::from_secs(PANIC_TO_EXIT_LIMIT_SECS);
        self.panic_at
            .is_none_or(|at| self.lines_since_panic > PANIC_BACKTRACE_LINES || at.elapsed() > limit)
    }

    /// The panic rust-analyzer is dying of, unless the last lines still show
    /// it, and the last lines.
    fn panic_and_tail(&self) -> (Vec<String>, Vec<String>) {
        let tail: Vec<String> = self.tail.iter().cloned().collect();
        let shown = self.panic.first().is_none_or(|first| tail.contains(first));
        let panic = if shown || self.panic_was_survived() {
            Vec::new()
        } else {
            self.panic.clone()
        };
        (panic, tail)
    }
}
/// Set once rust-analyzer has exited: the `ProcessDied` error that says how.
pub type ExitReport = Arc<parking_lot::Mutex<Option<LspError>>>;
/// The cargo checks rust-analyzer reports, shared between the connection task
/// that hears of them and the callers that wait for one.
pub type FlycheckProgress = Arc<watch::Sender<Flycheck>>;

/// The progress token prefix rust-analyzer reports its cargo checks under; one
/// token per workspace it checks.
const FLYCHECK_TOKEN: &str = "rust-analyzer/flycheck/";

/// How many saves are remembered for telling whose check a check was.
const SAVES_REMEMBERED: usize = 32;

/// What rust-analyzer has reported about its cargo checks, and when it was
/// last given a reason to start one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Flycheck {
    /// The checks in flight, by the progress token each reports under.
    running: HashSet<String>,
    /// How many checks have begun, counted so that a check started after some
    /// point in time can be told from one that was already running.
    started: u64,
    /// How many checks have begun under each token heard of since the
    /// workspace was last loaded: one token per workspace rust-analyzer checks.
    begun: HashMap<String, u64>,
    /// When rust-analyzer was last given a reason to start a check: a save or
    /// a check request of ours, or the end of a workspace load.
    last_stir: Option<Instant>,
    /// When a check was last seen to end.
    last_end: Option<Instant>,
    /// The last saves sent, oldest first. A save makes rust-analyzer check the
    /// saved document's package, in place of whatever it was checking.
    saves: VecDeque<(Instant, String)>,
    /// How many checks were asked for outright.
    asks: u64,
}

impl Flycheck {
    /// Records a check beginning under `token`.
    pub fn begin(&mut self, token: &str) {
        self.running.insert(token.to_string());
        self.started += 1;
        *self.begun.entry(token.to_string()).or_default() += 1;
    }

    /// Records the check under `token` ending, whether it ran out or was
    /// cancelled to make way for another.
    pub fn end(&mut self, token: &str, now: Instant) {
        self.running.remove(token);
        self.last_end = Some(now);
    }

    /// Records that rust-analyzer was just given a reason to start a check.
    pub fn stir(&mut self, now: Instant) {
        self.last_stir = Some(now);
    }

    /// Records that a workspace load just ended. rust-analyzer starts a check
    /// of its own then, and the workspaces it checks may no longer be the ones
    /// it checked before the load.
    pub fn loaded(&mut self, now: Instant) {
        self.stir(now);
        self.begun.clear();
    }

    /// Records that a check was just asked for outright.
    pub fn asked(&mut self, now: Instant) {
        self.stir(now);
        self.asks += 1;
    }

    /// How many checks were asked for outright so far.
    #[cfg(test)]
    pub fn asks(&self) -> u64 {
        self.asks
    }

    /// Records that `uri` was just saved, which is a reason to start a check
    /// and says of which package.
    pub fn saved(&mut self, uri: &str, now: Instant) {
        self.stir(now);
        if self.saves.len() == SAVES_REMEMBERED {
            self.saves.pop_front();
        }
        self.saves.push_back((now, uri.to_string()));
    }

    /// Whether a document other than `uri` was saved after `since`.
    pub fn saved_another_since(&self, since: Instant, uri: &str) -> bool {
        self.saves
            .iter()
            .any(|(at, saved)| *at > since && saved != uri)
    }

    /// Whether a check has begun since `earlier`.
    pub fn started_since(&self, earlier: &Self) -> bool {
        self.started > earlier.started
    }

    /// Whether a check has begun since `earlier` under every token heard of.
    ///
    /// For a request to check everything: rust-analyzer then starts one check
    /// per workspace, and a check of one of them — begun for a reason of its
    /// own — is not yet the whole of what was asked for.
    pub fn every_check_started_since(&self, earlier: &Self) -> bool {
        self.started_since(earlier)
            && self
                .begun
                .iter()
                .all(|(token, begun)| *begun > earlier.begun.get(token).copied().unwrap_or(0))
    }

    /// Whether no check is in flight.
    pub fn idle(&self) -> bool {
        self.running.is_empty()
    }

    /// Whether a check begun since `earlier` has ended, with none still going
    /// under any token.
    ///
    /// Not yet proof that the check ran to completion: rust-analyzer answers a
    /// new reason to check by ending the running check and beginning another
    /// a moment later, and in between this holds too. See [`Self::quiet_from`].
    pub fn caught_up_with(&self, earlier: &Self) -> bool {
        self.started > earlier.started && self.running.is_empty()
    }

    /// From when on an idle rust-analyzer can be taken to have nothing left to
    /// start: `grace` after it was last given a reason to check, and `restart`
    /// after a check was last seen to end. `None` when neither ever happened.
    ///
    /// The two cover different delays. The first is rust-analyzer getting
    /// round to a reason it was given while nothing has ended yet. The second
    /// is the pause between a cancelled check's end and the beginning of the
    /// check it made way for, however late rust-analyzer got round to the
    /// reason for it: measured from the request alone, a cancellation acted on
    /// late would pass for a check that ran to its end.
    pub fn quiet_from(&self, grace: Duration, restart: Duration) -> Option<Instant> {
        let after_stir = self.last_stir.map(|at| at + grace);
        let after_end = self.last_end.map(|at| at + restart);
        after_stir.max(after_end)
    }

    /// Whether rust-analyzer has yet to report a single check.
    pub fn never_ran_one(&self) -> bool {
        self.started == 0
    }
}

pub struct PendingEntry {
    pub method: String,
    pub sender: ResponseSender,
    /// MCP request id (canonical key form) that originated this LSP call, when
    /// available. Used so a `notifications/cancelled` for that MCP id can find
    /// every LSP request it spawned and forward `$/cancelRequest` for each.
    pub mcp_request_id: Option<String>,
}

/// Two-way index over LSP requests we've sent but haven't received a response
/// for: by LSP id (the standard lookup) and by the originating MCP request id
/// (so we can fan out `$/cancelRequest` on `notifications/cancelled`). Both
/// maps live behind a single mutex so they can never disagree.
#[derive(Default)]
pub struct PendingTracker {
    inner: parking_lot::Mutex<PendingTrackerInner>,
}

#[derive(Default)]
struct PendingTrackerInner {
    by_lsp_id: HashMap<u64, PendingEntry>,
    by_mcp_id: HashMap<String, HashSet<u64>>,
}

impl PendingTracker {
    pub fn insert(&self, lsp_id: u64, entry: PendingEntry) {
        let mut inner = self.inner.lock();
        if let Some(mcp_id) = entry.mcp_request_id.clone() {
            inner.by_mcp_id.entry(mcp_id).or_default().insert(lsp_id);
        }
        inner.by_lsp_id.insert(lsp_id, entry);
    }

    pub fn take(&self, lsp_id: u64) -> Option<PendingEntry> {
        let mut inner = self.inner.lock();
        let entry = inner.by_lsp_id.remove(&lsp_id)?;
        if let Some(mcp_id) = &entry.mcp_request_id {
            let drop_outer = match inner.by_mcp_id.get_mut(mcp_id) {
                Some(set) => {
                    set.remove(&lsp_id);
                    set.is_empty()
                }
                None => false,
            };
            if drop_outer {
                inner.by_mcp_id.remove(mcp_id);
            }
        }
        Some(entry)
    }

    /// Drains every pending entry. Used when rust-analyzer dies — every
    /// outstanding sender needs to be released before callers time out.
    pub fn drain(&self) -> Vec<(u64, PendingEntry)> {
        let mut inner = self.inner.lock();
        inner.by_mcp_id.clear();
        inner.by_lsp_id.drain().collect()
    }

    /// Atomically remove every LSP request that belongs to the given MCP
    /// request id. Returned in (lsp_id, entry) pairs so the caller can both
    /// notify rust-analyzer (`$/cancelRequest`) and resolve the senders.
    pub fn take_for_mcp(&self, mcp_id: &str) -> Vec<(u64, PendingEntry)> {
        let mut inner = self.inner.lock();
        let lsp_ids = inner.by_mcp_id.remove(mcp_id).unwrap_or_default();
        lsp_ids
            .into_iter()
            .filter_map(|lsp_id| inner.by_lsp_id.remove(&lsp_id).map(|e| (lsp_id, e)))
            .collect()
    }
}

pub type PendingRequests = Arc<PendingTracker>;

/// What it takes to answer the requests rust-analyzer makes of us: where the answer is written,
/// and the settings its configuration requests are answered with.
pub struct ServerRequestAnswers {
    pub stdin: SharedStdin,
    pub settings: Arc<Value>,
}

/// Log rust-analyzer's stderr in the background and keep what can explain an
/// exit. The task ends at the end of the stream; the handle lets the process
/// monitor wait for that before it reports an exit.
pub fn spawn_stderr_reader(
    stderr: tokio::process::ChildStderr,
    stderr_tail: StderrTail,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(handle_stderr(stderr, stderr_tail))
}

pub fn start_handlers(
    stdout: tokio::process::ChildStdout,
    answers: ServerRequestAnswers,
    pending_requests: PendingRequests,
    diagnostics: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    progress: ProgressMap,
    flycheck: FlycheckProgress,
) {
    // Start response handler task.
    tokio::spawn(handle_stdout(
        stdout,
        answers,
        pending_requests,
        diagnostics,
        progress,
        flycheck,
    ));
}

/// Longest stderr line kept for an exit report; a longer one is cut.
const STDERR_TAIL_LINE_CHARS: usize = 500;

fn remember_stderr_line(tail: &StderrTail, line: &str) {
    tail.lock().remember(line);
}

async fn handle_stderr(stderr: tokio::process::ChildStderr, tail: StderrTail) {
    let mut reader = BufReader::new(stderr);
    let mut buffer = String::new();

    loop {
        buffer.clear();
        let bytes_read = match reader.read_line(&mut buffer).await {
            Ok(n) => n,
            Err(e) => {
                error!("Error reading rust-analyzer stderr: {}", e);
                break;
            }
        };

        if bytes_read == 0 {
            break; // EOF
        }

        let trimmed = buffer.trim();
        if !trimmed.is_empty() {
            // Not `debug!`: rust-analyzer says little here, and when it exits,
            // this is where it said why. The log runs at info by default.
            info!("rust-analyzer stderr: {}", trimmed);
            remember_stderr_line(&tail, trimmed);
        }
    }
}

async fn handle_stdout(
    stdout: tokio::process::ChildStdout,
    answers: ServerRequestAnswers,
    pending: PendingRequests,
    diagnostics: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    progress: ProgressMap,
    flycheck: FlycheckProgress,
) {
    let mut reader = BufReader::new(stdout);
    let mut buffer = String::new();

    loop {
        buffer.clear();
        let Ok(bytes_read) = reader.read_line(&mut buffer).await else {
            error!("Error reading from rust-analyzer stdout");
            break;
        };

        if bytes_read == 0 {
            break; // EOF
        }

        if buffer.trim().is_empty() {
            continue;
        }

        if !buffer.starts_with("Content-Length: ") {
            continue;
        }

        let Some(length) = parse_content_length(&buffer) else {
            continue;
        };

        // Read the empty line.
        buffer.clear();
        let _ = reader.read_line(&mut buffer).await;

        // Read the JSON content.
        let mut json_buffer = vec![0u8; length];
        let Ok(_) = reader.read_exact(&mut json_buffer).await else {
            continue;
        };

        let response_str = String::from_utf8_lossy(&json_buffer);
        debug!("Received LSP message: {}", response_str);

        handle_lsp_message(
            &json_buffer,
            &answers,
            &pending,
            &diagnostics,
            &progress,
            &flycheck,
        )
        .await;
    }
}

fn parse_content_length(header: &str) -> Option<usize> {
    header
        .strip_prefix("Content-Length: ")
        .and_then(|s| s.trim().parse().ok())
}

async fn handle_lsp_message(
    json_buffer: &[u8],
    answers: &ServerRequestAnswers,
    pending: &PendingRequests,
    diagnostics: &Arc<Mutex<HashMap<String, Vec<Value>>>>,
    progress: &ProgressMap,
    flycheck: &FlycheckProgress,
) {
    let Ok(json_value) = serde_json::from_slice::<Value>(json_buffer) else {
        error!(
            "Failed to parse LSP message: {}",
            String::from_utf8_lossy(json_buffer)
        );
        return;
    };

    let has_method = json_value.get("method").is_some();
    let has_id = json_value.get("id").is_some();

    // Notification (method, no id).
    if has_method && !has_id {
        handle_notification(json_value, diagnostics, progress, flycheck).await;
        return;
    }

    // Server-initiated request (method + id). We must respond.
    if has_method && has_id {
        handle_server_request(json_value, answers).await;
        return;
    }

    // Otherwise: response to a request we sent.
    let Ok(response) = serde_json::from_value::<LSPResponse>(json_value) else {
        return;
    };

    let Some(id) = response.id else {
        return;
    };

    let entry = pending.take(id);
    let Some(PendingEntry {
        method,
        sender,
        mcp_request_id: _,
    }) = entry
    else {
        return;
    };

    if let Some(error) = response.error {
        error!("LSP error for request {} ({}): {}", id, method, error);
        let _ = sender.send(Err(LspError::from_lsp_error(&method, &error)));
    } else {
        let result = response.result.unwrap_or(serde_json::json!(null));
        info!(
            "Sending result for request {} ({}): {:?}",
            id, method, result
        );
        let _ = sender.send(Ok(result));
    }
}

/// Record rust-analyzer's `quiescent` flag under [`QUIESCENT_TOKEN`], so a start
/// can wait until the workspace is loaded. `send_replace` stores the value even
/// while nobody is subscribed, which a plain `send` would not.
pub(super) fn handle_server_status(
    json_value: &Value,
    progress: &ProgressMap,
    flycheck: &FlycheckProgress,
) {
    let Some(quiescent) = json_value
        .pointer("/params/quiescent")
        .and_then(Value::as_bool)
    else {
        return;
    };

    debug!("Server status quiescent={}", quiescent);

    let mut map = progress.lock();
    let sender = map.entry(QUIESCENT_TOKEN.to_string()).or_insert_with(|| {
        let (tx, _) = watch::channel(false);
        tx
    });
    let was_quiescent = sender.send_replace(quiescent);
    drop(map);

    // rust-analyzer starts a cargo check of its own right after a load. A
    // caller that asks for one at that moment must not take the end of this
    // one, cancelled to make way for its own, for the end of the check it
    // asked for.
    if quiescent && !was_quiescent {
        flycheck.send_modify(|flycheck| flycheck.loaded(Instant::now()));
    }
}

async fn handle_notification(
    json_value: Value,
    diagnostics: &Arc<Mutex<HashMap<String, Vec<Value>>>>,
    progress: &ProgressMap,
    flycheck: &FlycheckProgress,
) {
    let Some(method) = json_value.get("method").and_then(|m| m.as_str()) else {
        return;
    };

    debug!("Received notification: {}", method);

    match method {
        "textDocument/publishDiagnostics" => {
            handle_publish_diagnostics(&json_value, diagnostics).await;
        }
        "$/progress" => {
            handle_progress(&json_value, flycheck);
        }
        "experimental/serverStatus" => {
            handle_server_status(&json_value, progress, flycheck);
        }
        _ => {}
    }
}

async fn handle_publish_diagnostics(
    json_value: &Value,
    diagnostics: &Arc<Mutex<HashMap<String, Vec<Value>>>>,
) {
    let Some(params) = json_value.get("params") else {
        return;
    };

    let Some(uri) = params.get("uri").and_then(|u| u.as_str()) else {
        return;
    };

    let Some(diags) = params.get("diagnostics").and_then(|d| d.as_array()) else {
        return;
    };

    let mut diag_lock = diagnostics.lock().await;
    diag_lock.insert(uri.to_string(), diags.clone());
    drop(diag_lock);

    debug!("Stored {} diagnostics for {}", diags.len(), uri);
}

/// rust-analyzer's `$/progress` reports. Only its cargo checks are followed:
/// whether the workspace is loaded comes from `experimental/serverStatus`.
fn handle_progress(json_value: &Value, flycheck: &FlycheckProgress) {
    let Some(params) = json_value.get("params") else {
        return;
    };

    // Token may be string or number per LSP spec; rust-analyzer uses strings.
    let token = match params.get("token") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => return,
    };

    let Some(kind) = params.pointer("/value/kind").and_then(|k| k.as_str()) else {
        return;
    };

    debug!("Progress {} kind={}", token, kind);

    if token.starts_with(FLYCHECK_TOKEN) {
        match kind {
            "begin" => flycheck.send_modify(|flycheck| flycheck.begin(&token)),
            "end" => flycheck.send_modify(|flycheck| flycheck.end(&token, Instant::now())),
            _ => {}
        }
    }
}

/// Watches the rust-analyzer subprocess. When the process exits — for any
/// reason other than an explicit shutdown that already removed it from the
/// mutex — records how in `exit_report`, flips `process_died`, clears the
/// `Child` slot, and fails every pending request with that report so callers
/// don't hang on a dead transport.
pub fn spawn_process_monitor(
    process: Arc<Mutex<Option<Child>>>,
    process_died: Arc<AtomicBool>,
    pending: PendingRequests,
    stderr_tail: StderrTail,
    stderr_reader: tokio::task::JoinHandle<()>,
    exit_report: ExitReport,
) {
    tokio::spawn(async move {
        let interval = Duration::from_millis(PROCESS_MONITOR_INTERVAL_MILLIS);
        loop {
            tokio::time::sleep(interval).await;

            let mut guard = process.lock().await;
            let Some(child) = guard.as_mut() else {
                // Either never started or shutdown() took it. Either way, our
                // job is done.
                return;
            };

            let status = match child.try_wait() {
                Ok(None) => continue, // still running
                Ok(Some(status)) => {
                    warn!("rust-analyzer process exited: {:?}", status);
                    Some(status.to_string())
                }
                Err(e) => {
                    warn!("Error polling rust-analyzer status: {}", e);
                    None
                }
            };
            *guard = None;
            drop(guard);

            // The stderr reader is a task of its own; what rust-analyzer wrote
            // on its way out is in only once that task has reached the end.
            let drain_limit = Duration::from_millis(STDERR_DRAIN_LIMIT_MILLIS);
            if tokio::time::timeout(drain_limit, stderr_reader)
                .await
                .is_err()
            {
                debug!("rust-analyzer's stderr was still open {drain_limit:?} after its exit");
            }
            let (panic, last_output) = stderr_tail.lock().panic_and_tail();
            let report = LspError::process_died(status.as_deref(), &panic, &last_output);

            // The report first: whoever sees `process_died` reads it next.
            *exit_report.lock() = Some(report.clone());
            process_died.store(true, Ordering::Release);
            for (_id, entry) in pending.drain() {
                let _ = entry.sender.send(Err(report.clone()));
            }
            return;
        }
    });
}

/// The answer to a request rust-analyzer made of us.
///
/// `workspace/configuration` is asked after every `workspace/didChangeConfiguration`, and what
/// comes back replaces the configuration rust-analyzer started with. It is therefore answered
/// with all of `settings`, once per item asked about; anything less would undo the settings the
/// server was started with.
///
/// Everything else is acknowledged with `null`. `window/workDoneProgress/create` is the common
/// case — rust-analyzer may also send `client/registerCapability` etc. We don't actually
/// register anything, but a successful empty reply keeps the server happy.
fn server_request_response(request: &Value, settings: &Value) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let result = match request.get("method").and_then(Value::as_str) {
        Some("workspace/configuration") => {
            let items = request
                .pointer("/params/items")
                .and_then(Value::as_array)
                .map_or(1, Vec::len);
            Value::Array(vec![settings.clone(); items])
        }
        _ => Value::Null,
    };

    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

async fn handle_server_request(json_value: Value, answers: &ServerRequestAnswers) {
    let method = json_value
        .get("method")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();

    let id = json_value.get("id").cloned().unwrap_or(Value::Null);

    debug!("Server request: {} (id={})", method, id);

    let response = server_request_response(&json_value, &answers.settings);

    let content = match serde_json::to_string(&response) {
        Ok(s) => s,
        Err(e) => {
            warn!("Failed to serialize server-request response: {}", e);
            return;
        }
    };
    let message = format!("Content-Length: {}\r\n\r\n{}", content.len(), content);

    let mut guard = answers.stdin.lock().await;
    let Some(writer) = guard.as_mut() else {
        warn!("Cannot reply to server request {}: no stdin", method);
        return;
    };
    if let Err(e) = writer.write_all(message.as_bytes()).await {
        warn!("Failed to write server-request response: {}", e);
        return;
    }
    if let Err(e) = writer.flush().await {
        warn!("Failed to flush server-request response: {}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configuration_request_is_answered_with_the_settings_once_per_item() {
        let settings = json!({ "check": { "workspace": false }, "cargo": { "features": "all" } });
        let request = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "workspace/configuration",
            "params": { "items": [{ "section": "rust-analyzer" }, { "section": "rust-analyzer" }] }
        });

        let answer = server_request_response(&request, &settings);

        assert_eq!(answer["id"], 7);
        assert_eq!(answer["result"], json!([settings, settings]));
        assert!(answer.get("error").is_none());
    }

    #[test]
    fn a_configuration_request_without_items_still_gets_the_settings() {
        let settings = json!({ "cachePriming": { "enable": false } });
        let request = json!({ "jsonrpc": "2.0", "id": "a", "method": "workspace/configuration" });

        let answer = server_request_response(&request, &settings);

        assert_eq!(answer["id"], "a");
        assert_eq!(answer["result"], json!([settings]));
    }

    #[test]
    fn other_server_requests_are_acknowledged_with_null() {
        let settings = json!({ "check": { "workspace": false } });
        for method in [
            "window/workDoneProgress/create",
            "client/registerCapability",
        ] {
            let request = json!({ "jsonrpc": "2.0", "id": 3, "method": method, "params": {} });

            let answer = server_request_response(&request, &settings);

            assert_eq!(answer["id"], 3, "{method}");
            assert_eq!(answer["result"], Value::Null, "{method}");
            assert!(answer.get("error").is_none(), "{method}");
        }
    }

    fn status(quiescent: bool) -> Value {
        json!({
            "jsonrpc": "2.0",
            "method": "experimental/serverStatus",
            "params": { "health": "ok", "quiescent": quiescent, "message": null }
        })
    }

    fn quiescent_state(progress: &ProgressMap) -> Option<bool> {
        progress.lock().get(QUIESCENT_TOKEN).map(|tx| *tx.borrow())
    }

    fn no_checks() -> FlycheckProgress {
        Arc::new(watch::channel(Flycheck::default()).0)
    }

    fn check_progress(token: &str, kind: &str, flycheck: &FlycheckProgress) {
        handle_progress(
            &json!({
                "method": "$/progress",
                "params": { "token": token, "value": { "kind": kind } }
            }),
            flycheck,
        );
    }

    #[test]
    fn a_check_counts_once_every_check_begun_since_has_ended() {
        let flycheck = no_checks();
        let idle = flycheck.borrow().clone();
        assert!(idle.never_ran_one());

        check_progress("rust-analyzer/flycheck/0", "begin", &flycheck);
        assert!(flycheck.borrow().started_since(&idle));
        assert!(!flycheck.borrow().caught_up_with(&idle));
        assert!(!flycheck.borrow().never_ran_one());

        // One check per workspace: all of them have to be over.
        check_progress("rust-analyzer/flycheck/1", "begin", &flycheck);
        check_progress("rust-analyzer/flycheck/0", "end", &flycheck);
        assert!(!flycheck.borrow().caught_up_with(&idle));

        check_progress("rust-analyzer/flycheck/1", "end", &flycheck);
        assert!(flycheck.borrow().caught_up_with(&idle));
    }

    #[test]
    fn a_check_already_running_when_asked_does_not_count() {
        let flycheck = no_checks();
        check_progress("rust-analyzer/flycheck/0", "begin", &flycheck);
        let when_asked = flycheck.borrow().clone();

        // It is cancelled to make way for the one asked for.
        check_progress("rust-analyzer/flycheck/0", "end", &flycheck);
        assert!(!flycheck.borrow().caught_up_with(&when_asked));

        check_progress("rust-analyzer/flycheck/0", "begin", &flycheck);
        assert!(!flycheck.borrow().caught_up_with(&when_asked));

        check_progress("rust-analyzer/flycheck/0", "end", &flycheck);
        assert!(flycheck.borrow().caught_up_with(&when_asked));
    }

    #[test]
    fn progress_of_anything_but_a_check_is_not_taken_for_one() {
        let flycheck = no_checks();
        check_progress("rustAnalyzer/cachePriming", "begin", &flycheck);
        check_progress("rustAnalyzer/cachePriming", "end", &flycheck);
        assert_eq!(*flycheck.borrow(), Flycheck::default());
    }

    #[test]
    fn a_request_for_everything_has_started_once_every_workspace_s_check_has_begun() {
        let flycheck = no_checks();
        check_progress("rust-analyzer/flycheck/0", "begin", &flycheck);
        check_progress("rust-analyzer/flycheck/1", "begin", &flycheck);
        check_progress("rust-analyzer/flycheck/0", "end", &flycheck);
        check_progress("rust-analyzer/flycheck/1", "end", &flycheck);
        let when_asked = flycheck.borrow().clone();

        check_progress("rust-analyzer/flycheck/1", "begin", &flycheck);
        assert!(flycheck.borrow().started_since(&when_asked));
        assert!(!flycheck.borrow().every_check_started_since(&when_asked));

        check_progress("rust-analyzer/flycheck/0", "begin", &flycheck);
        assert!(flycheck.borrow().every_check_started_since(&when_asked));
    }

    #[tokio::test(start_paused = true)]
    async fn a_load_forgets_the_workspaces_that_were_checked_before_it() {
        let progress: ProgressMap = Arc::new(parking_lot::Mutex::new(HashMap::new()));
        let flycheck = no_checks();
        check_progress("rust-analyzer/flycheck/0", "begin", &flycheck);
        check_progress("rust-analyzer/flycheck/1", "begin", &flycheck);
        check_progress("rust-analyzer/flycheck/0", "end", &flycheck);
        check_progress("rust-analyzer/flycheck/1", "end", &flycheck);

        // The workspace changed shape: one workspace is left.
        handle_server_status(&status(false), &progress, &flycheck);
        handle_server_status(&status(true), &progress, &flycheck);
        let when_asked = flycheck.borrow().clone();

        check_progress("rust-analyzer/flycheck/0", "begin", &flycheck);
        assert!(
            flycheck.borrow().every_check_started_since(&when_asked),
            "a workspace that is gone must not be waited for"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_check_is_only_over_some_time_after_both_its_end_and_the_last_reason_for_one() {
        let grace = Duration::from_millis(500);
        let restart = Duration::from_millis(300);
        let mut flycheck = Flycheck::default();
        let asked = Instant::now();
        flycheck.asked(asked);
        flycheck.begin("rust-analyzer/flycheck/0");

        // Ended soon: the time rust-analyzer has to act on the request decides.
        flycheck.end(
            "rust-analyzer/flycheck/0",
            asked + Duration::from_millis(100),
        );
        assert_eq!(flycheck.quiet_from(grace, restart), Some(asked + grace));

        // Ended late: the time another check has to follow the end decides.
        let ended = asked + Duration::from_secs(5);
        flycheck.end("rust-analyzer/flycheck/0", ended);
        assert_eq!(flycheck.quiet_from(grace, restart), Some(ended + restart));
    }

    #[tokio::test(start_paused = true)]
    async fn a_save_counts_against_a_check_only_if_it_is_another_document_s_and_recent() {
        let mut flycheck = Flycheck::default();
        let start = Instant::now();
        flycheck.saved("file:///a.rs", start);
        flycheck.saved("file:///b.rs", start + Duration::from_secs(1));

        assert!(flycheck.saved_another_since(start, "file:///a.rs"));
        assert!(!flycheck.saved_another_since(start + Duration::from_secs(1), "file:///a.rs"));
        // The document's own save asks for the very check that is wanted.
        assert!(!flycheck.saved_another_since(start, "file:///b.rs"));
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_of_a_load_counts_as_a_reason_to_check_and_a_repeat_of_it_does_not() {
        let progress: ProgressMap = Arc::new(parking_lot::Mutex::new(HashMap::new()));
        let flycheck = no_checks();
        let grace = Duration::from_millis(500);
        assert_eq!(flycheck.borrow().quiet_from(grace, grace), None);

        handle_server_status(&status(false), &progress, &flycheck);
        assert_eq!(flycheck.borrow().quiet_from(grace, grace), None);

        let loaded_at = Instant::now();
        handle_server_status(&status(true), &progress, &flycheck);
        assert_eq!(
            flycheck.borrow().quiet_from(grace, grace),
            Some(loaded_at + grace)
        );

        // rust-analyzer repeats its status; only the change starts a check.
        tokio::time::advance(Duration::from_secs(3)).await;
        handle_server_status(&status(true), &progress, &flycheck);
        assert_eq!(
            flycheck.borrow().quiet_from(grace, grace),
            Some(loaded_at + grace)
        );
    }

    #[test]
    fn only_the_last_stderr_lines_are_kept_and_long_ones_are_cut() {
        let tail = StderrTail::default();
        for n in 0..STDERR_TAIL_LINES + 5 {
            remember_stderr_line(&tail, &format!("line {n}"));
        }
        remember_stderr_line(&tail, &"x".repeat(STDERR_TAIL_LINE_CHARS + 100));

        let (panic, kept) = tail.lock().panic_and_tail();
        assert!(panic.is_empty());
        assert_eq!(kept.len(), STDERR_TAIL_LINES);
        assert_eq!(kept.first().map(String::as_str), Some("line 6"));
        assert_eq!(kept.last().map(String::len), Some(STDERR_TAIL_LINE_CHARS));
    }

    #[test]
    fn a_panic_is_kept_apart_only_once_the_last_lines_no_longer_show_it() {
        let tail = StderrTail::default();
        remember_stderr_line(&tail, "thread 'main' panicked at lib.rs:1:1:");
        remember_stderr_line(&tail, "index out of bounds");
        remember_stderr_line(&tail, "stack backtrace:");
        // Still among the last lines: reporting it twice would only add noise.
        assert!(tail.lock().panic_and_tail().0.is_empty());

        for frame in 0..STDERR_TAIL_LINES {
            remember_stderr_line(&tail, &format!("{frame}: frame"));
        }
        // A second panic, of a thread that died of the first, is not the cause.
        remember_stderr_line(&tail, "thread 'worker' panicked at pool.rs:9:9:");

        let (panic, kept) = tail.lock().panic_and_tail();
        assert_eq!(
            panic,
            [
                "thread 'main' panicked at lib.rs:1:1:",
                "index out of bounds"
            ]
        );
        assert_eq!(kept.len(), STDERR_TAIL_LINES);
    }

    fn remember_panic(tail: &StderrTail, thread: &str, message: &str) {
        remember_stderr_line(tail, &format!("thread '{thread}' panicked at lib.rs:1:1:"));
        remember_stderr_line(tail, message);
        remember_stderr_line(tail, "stack backtrace:");
        for frame in 0..STDERR_TAIL_LINES {
            remember_stderr_line(tail, &format!("{frame}: frame"));
        }
    }

    #[test]
    fn a_panic_that_was_survived_is_not_the_cause_once_more_than_a_backtrace_followed_it() {
        let tail = StderrTail::default();
        remember_panic(&tail, "worker", "a request went wrong");
        assert!(!tail.lock().panic_and_tail().0.is_empty());

        for n in 0..PANIC_BACKTRACE_LINES {
            remember_stderr_line(&tail, &format!("later output {n}"));
        }

        assert!(tail.lock().panic_and_tail().0.is_empty());
    }

    #[test]
    fn a_later_panic_takes_the_place_of_one_that_was_survived() {
        let tail = StderrTail::default();
        remember_panic(&tail, "worker", "a request went wrong");
        for n in 0..PANIC_BACKTRACE_LINES {
            remember_stderr_line(&tail, &format!("later output {n}"));
        }

        remember_panic(&tail, "main", "the loop gave up");

        assert_eq!(
            tail.lock().panic_and_tail().0,
            ["thread 'main' panicked at lib.rs:1:1:", "the loop gave up"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_panic_long_before_an_exit_without_a_word_is_not_given_as_its_cause() {
        let tail = StderrTail::default();
        remember_panic(&tail, "worker", "a request went wrong");

        tokio::time::advance(Duration::from_secs(PANIC_TO_EXIT_LIMIT_SECS - 1)).await;
        assert!(!tail.lock().panic_and_tail().0.is_empty());

        // Killed for its memory, say: nothing more is written.
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(tail.lock().panic_and_tail().0.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_panic_after_one_survived_long_ago_is_the_one_reported() {
        let tail = StderrTail::default();
        remember_panic(&tail, "worker", "a request went wrong");

        // Little was written since, but long ago: not the same event.
        tokio::time::advance(Duration::from_secs(600)).await;
        remember_panic(&tail, "main", "the loop gave up");

        assert_eq!(
            tail.lock().panic_and_tail().0,
            ["thread 'main' panicked at lib.rs:1:1:", "the loop gave up"]
        );
    }

    #[test]
    fn server_status_is_recorded_without_a_subscriber_and_follows_later_changes() {
        let progress: ProgressMap = Arc::new(parking_lot::Mutex::new(HashMap::new()));
        assert_eq!(quiescent_state(&progress), None);

        handle_server_status(&status(false), &progress, &no_checks());
        assert_eq!(quiescent_state(&progress), Some(false));

        handle_server_status(&status(true), &progress, &no_checks());
        assert_eq!(quiescent_state(&progress), Some(true));

        // A reload makes rust-analyzer busy again.
        handle_server_status(&status(false), &progress, &no_checks());
        assert_eq!(quiescent_state(&progress), Some(false));
    }

    #[test]
    fn server_status_without_a_quiescent_flag_changes_nothing() {
        let progress: ProgressMap = Arc::new(parking_lot::Mutex::new(HashMap::new()));
        handle_server_status(
            &json!({ "method": "experimental/serverStatus", "params": { "health": "ok" } }),
            &progress,
            &no_checks(),
        );
        assert_eq!(quiescent_state(&progress), None);
    }

    fn entry(
        method: &str,
        mcp: Option<&str>,
    ) -> (PendingEntry, oneshot::Receiver<Result<Value, LspError>>) {
        let (tx, rx) = oneshot::channel();
        (
            PendingEntry {
                method: method.to_string(),
                sender: tx,
                mcp_request_id: mcp.map(str::to_string),
            },
            rx,
        )
    }

    #[test]
    fn take_for_mcp_evicts_every_lsp_id_for_that_mcp_only() {
        let tracker = PendingTracker::default();

        let (e1, _r1) = entry("textDocument/hover", Some("n:1"));
        let (e2, _r2) = entry("textDocument/definition", Some("n:1"));
        let (e3, _r3) = entry("textDocument/hover", Some("n:2"));
        let (e4, _r4) = entry("workspace/symbol", None);

        tracker.insert(10, e1);
        tracker.insert(11, e2);
        tracker.insert(12, e3);
        tracker.insert(13, e4);

        let cancelled = tracker.take_for_mcp("n:1");
        let cancelled_ids: Vec<u64> = cancelled.iter().map(|(id, _)| *id).collect();
        assert_eq!(
            cancelled.len(),
            2,
            "both LSP calls under n:1 must come back"
        );
        assert!(cancelled_ids.contains(&10));
        assert!(cancelled_ids.contains(&11));

        // Other MCP requests and unscoped calls survive.
        assert!(tracker.take(12).is_some());
        assert!(tracker.take(13).is_some());
        assert!(tracker.take(10).is_none(), "n:1 entries already evicted");
        assert!(tracker.take(11).is_none());

        // Asking for n:1 again yields nothing.
        assert!(tracker.take_for_mcp("n:1").is_empty());
    }

    #[test]
    fn take_keeps_the_two_indexes_consistent() {
        let tracker = PendingTracker::default();
        let (e1, _r1) = entry("textDocument/hover", Some("n:7"));
        let (e2, _r2) = entry("textDocument/references", Some("n:7"));
        tracker.insert(20, e1);
        tracker.insert(21, e2);

        // Removing one LSP id by lsp_id must not strand the mcp -> lsp side.
        assert!(tracker.take(20).is_some());
        let leftover = tracker.take_for_mcp("n:7");
        assert_eq!(leftover.len(), 1);
        assert_eq!(leftover[0].0, 21);
    }

    #[test]
    fn drain_clears_both_indexes() {
        let tracker = PendingTracker::default();
        let (e1, _r1) = entry("textDocument/hover", Some("n:1"));
        let (e2, _r2) = entry("workspace/symbol", None);
        tracker.insert(30, e1);
        tracker.insert(31, e2);

        let drained = tracker.drain();
        assert_eq!(drained.len(), 2);
        assert!(tracker.take(30).is_none());
        assert!(tracker.take_for_mcp("n:1").is_empty());
    }
}
