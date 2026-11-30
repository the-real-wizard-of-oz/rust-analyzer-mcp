//! Drives the server binary directly over stdio, without the shared test
//! daemon: one server per test, started cold, with its own environment.
//!
//! Two flavours. [`DirectServer::spawn`] runs against the real rust-analyzer.
//! [`DirectServer::spawn_scripted`] puts a scripted stand-in first on `PATH`
//! (`fake_rust_analyzer.py`, needs `python3`), for behaviour the real one
//! cannot be made to show on demand: a workspace that never finishes loading,
//! a refused request, a request that is never answered, a sudden exit.

use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::Duration,
};
use tempfile::TempDir;

/// Longest a single request may take before the test gives up on the server.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(90);

pub struct DirectServer {
    child: Child,
    stdin: ChildStdin,
    responses: Receiver<Value>,
    next_id: u64,
    /// Where the scripted rust-analyzer records what it received.
    log: Option<PathBuf>,
    /// Responses read while waiting for another one.
    set_aside: Vec<Value>,
    _scratch: Option<TempDir>,
}

impl DirectServer {
    /// Start the server in `workspace` against the real rust-analyzer.
    pub fn spawn(workspace: &Path, envs: &[(&str, &str)]) -> Self {
        Self::start(workspace, &[], envs, None)
    }

    /// Start the server in `workspace` against the scripted rust-analyzer,
    /// which follows `scenario` (see `fake_rust_analyzer.py`).
    pub fn spawn_scripted(workspace: &Path, scenario: Value, envs: &[(&str, &str)]) -> Self {
        Self::spawn_scripted_with_options(workspace, scenario, &[], envs)
    }

    /// As [`Self::spawn_scripted`], with command-line options for the server.
    pub fn spawn_scripted_with_options(
        workspace: &Path,
        scenario: Value,
        options: &[&str],
        envs: &[(&str, &str)],
    ) -> Self {
        let scratch = TempDir::new().expect("temp dir for the scripted rust-analyzer");
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/integration/fake_rust_analyzer.py");
        let launcher = scratch.path().join("rust-analyzer");
        std::fs::write(
            &launcher,
            format!("#!/bin/sh\nexec python3 '{}' \"$@\"\n", script.display()),
        )
        .expect("launcher is writable");
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))
            .expect("launcher can be made executable");

        let log = scratch.path().join("received.jsonl");
        let path = format!(
            "{}:{}",
            scratch.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let scenario = scenario.to_string();
        let log_str = log.display().to_string();
        let mut all: Vec<(&str, &str)> = vec![
            ("PATH", &path),
            ("FAKE_RA_SCENARIO", &scenario),
            ("FAKE_RA_LOG", &log_str),
        ];
        all.extend_from_slice(envs);
        let mut server = Self::start(workspace, options, &all, Some(log.clone()));
        server._scratch = Some(scratch);
        server
    }

    fn start(
        workspace: &Path,
        options: &[&str],
        envs: &[(&str, &str)],
        log: Option<PathBuf>,
    ) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rust-analyzer-mcp"));
        cmd.args(options)
            .current_dir(workspace)
            // Keep the workspace list of the developer's own sessions out of it.
            .env("RUST_ANALYZER_MCP_STATE_DIR", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (key, value) in envs {
            cmd.env(key, value);
        }
        let mut child = cmd.spawn().expect("server binary starts");
        let stdin = child.stdin.take().expect("server stdin");
        let stdout = child.stdout.take().expect("server stdout");

        let (tx, responses) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if tx.send(message).is_err() {
                    break;
                }
            }
        });

        let mut server = Self {
            child,
            stdin,
            responses,
            next_id: 0,
            log,
            set_aside: Vec::new(),
            _scratch: None,
        };
        server.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "direct-test", "version": "0" }
            }),
        );
        server.notify("notifications/initialized");
        server
    }

    fn write(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").expect("server accepts input");
        self.stdin.flush().expect("server accepts input");
    }

    pub fn notify(&mut self, method: &str) {
        self.write(&json!({ "jsonrpc": "2.0", "method": method }));
    }

    /// Send a request and return the whole JSON-RPC response.
    pub fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let message = self
                .responses
                .recv_timeout(RESPONSE_TIMEOUT)
                .unwrap_or_else(|_| panic!("no response to {method} within {RESPONSE_TIMEOUT:?}"));
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                return message;
            }
        }
    }

    /// Call several tools at once and return their payloads in the order
    /// asked, each of which must be a success.
    pub fn tool_payloads_at_once(&mut self, calls: &[(&str, Value)]) -> Vec<Value> {
        let ids: Vec<u64> = calls
            .iter()
            .map(|(name, arguments)| self.start_tool(name, arguments.clone()))
            .collect();
        self.finish_tools(&ids)
    }

    /// Send a tool call without waiting for its answer; [`Self::finish_tools`]
    /// collects it. For calls that have to overlap in a set order.
    pub fn start_tool(&mut self, name: &str, arguments: Value) -> u64 {
        self.next_id += 1;
        self.write(&json!({
            "jsonrpc": "2.0",
            "id": self.next_id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }));
        self.next_id
    }

    /// The payloads of the calls started under `ids`, in that order, each of
    /// which must be a success.
    pub fn finish_tools(&mut self, ids: &[u64]) -> Vec<Value> {
        let mut answers: Vec<Option<Value>> = vec![None; ids.len()];
        while answers.iter().any(Option::is_none) {
            let message = self
                .responses
                .recv_timeout(RESPONSE_TIMEOUT)
                .unwrap_or_else(|_| panic!("not every call answered within {RESPONSE_TIMEOUT:?}"));
            let Some(at) = message
                .get("id")
                .and_then(Value::as_u64)
                .and_then(|id| ids.iter().position(|asked| *asked == id))
            else {
                continue;
            };
            assert!(
                message.get("error").is_none(),
                "call {} failed: {}",
                ids[at],
                message["error"]
            );
            let text = message["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("call {} returned no text content: {message}", ids[at]));
            answers[at] = Some(
                serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string())),
            );
        }
        answers.into_iter().flatten().collect()
    }

    /// The whole JSON-RPC response of the call started under `id`, error or
    /// not, or `None` when none arrives within `limit`.
    pub fn response_within(&mut self, id: u64, limit: Duration) -> Option<Value> {
        let until = std::time::Instant::now() + limit;
        loop {
            let left = until.checked_duration_since(std::time::Instant::now())?;
            let message = self.responses.recv_timeout(left).ok()?;
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                return Some(message);
            }
            self.set_aside.push(message);
        }
    }

    /// The whole JSON-RPC responses of the calls started under `ids`, in that
    /// order, errors included.
    pub fn responses_of(&mut self, ids: &[u64]) -> Vec<Value> {
        let mut answers: Vec<Option<Value>> = vec![None; ids.len()];
        let mut waiting = std::mem::take(&mut self.set_aside).into_iter();
        while answers.iter().any(Option::is_none) {
            let message = waiting.next().unwrap_or_else(|| {
                self.responses
                    .recv_timeout(RESPONSE_TIMEOUT)
                    .unwrap_or_else(|_| {
                        panic!("not every call answered within {RESPONSE_TIMEOUT:?}")
                    })
            });
            let at = message
                .get("id")
                .and_then(Value::as_u64)
                .and_then(|id| ids.iter().position(|asked| *asked == id));
            if let Some(at) = at {
                answers[at] = Some(message);
            }
        }
        answers.into_iter().flatten().collect()
    }

    /// Call a tool and return the whole JSON-RPC response, error or not.
    pub fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
    }

    /// Call a tool that must succeed and return its payload, parsed.
    pub fn tool_payload(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.call_tool(name, arguments);
        assert!(
            response.get("error").is_none(),
            "{name} failed: {}",
            response["error"]
        );
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{name} returned no text content: {response}"));
        serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
    }

    /// Call a tool that must fail and return its error message.
    pub fn tool_error(&mut self, name: &str, arguments: Value) -> String {
        let response = self.call_tool(name, arguments);
        response["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("{name} was expected to fail but answered: {response}"))
            .to_string()
    }

    /// Everything the scripted rust-analyzer has logged so far, in order.
    pub fn scripted_log(&self) -> Vec<Value> {
        let log = self.log.as_ref().expect("only a scripted server has a log");
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// The LSP methods the scripted rust-analyzer received, in order.
    pub fn received_methods(&self) -> Vec<String> {
        self.scripted_log()
            .iter()
            .filter_map(|entry| entry["received"].as_str().map(str::to_string))
            .collect()
    }

    /// How often the scripted rust-analyzer received `method`.
    pub fn received_count(&self, method: &str) -> usize {
        self.received_methods()
            .iter()
            .filter(|m| m.as_str() == method)
            .count()
    }
}

impl Drop for DirectServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A minimal crate on disk for the scripted rust-analyzer's server to open
/// files from. Returns the directory and the path of its `src/lib.rs`.
pub fn scratch_crate() -> (TempDir, PathBuf) {
    let dir = TempDir::new().expect("temp dir for a scratch crate");
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"scratch\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("Cargo.toml is writable");
    std::fs::create_dir(dir.path().join("src")).expect("src is creatable");
    let lib = dir.path().join("src/lib.rs");
    std::fs::write(&lib, "pub fn answer() -> u32 {\n    42\n}\n").expect("lib.rs is writable");
    (dir, lib)
}
