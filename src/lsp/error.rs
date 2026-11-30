use thiserror::Error;

#[derive(Debug, Clone, Error)]
pub enum LspError {
    #[error("LSP method '{method}' not found: {message}")]
    MethodNotFound { method: String, message: String },
    #[error("invalid LSP params: {0}")]
    InvalidParams(String),
    #[error("LSP internal error {code}: {message}")]
    InternalError { code: i64, message: String },
    /// rust-analyzer abandoned the request because the code changed while it was
    /// working on it, on every attempt.
    #[error(
        "rust-analyzer abandoned the request because the code changed while it was \
         working on it, {attempts} times in a row. That says nothing about the \
         result; ask again."
    )]
    ContentModified { attempts: u32 },
    #[error(
        "rust-analyzer cancelled the request ({0}). That says nothing about the \
         result; ask again."
    )]
    ServerCancelled(String),
    #[error("rust-analyzer could not carry out the request: {0}")]
    RequestFailed(String),
    #[error("rust-analyzer failed while working on the request: {0}")]
    HandlerPanicked(String),
    #[error("LSP request cancelled")]
    Cancelled,
    #[error("LSP request timeout: {0}")]
    Timeout(String),
    /// `detail` is empty or starts with a space: how rust-analyzer exited and
    /// what it wrote last, as far as known. Build it with [`LspError::process_died`].
    #[error("rust-analyzer process exited{detail}")]
    ProcessDied { detail: String },
    #[error("LSP transport error: {0}")]
    Transport(String),
}

impl LspError {
    /// The error for a rust-analyzer that is gone, carrying the only account
    /// there is of why: its exit status, the panic it was dying of if that is
    /// no longer among its last lines, and the last lines it wrote to stderr.
    pub fn process_died(status: Option<&str>, panic: &[String], last_output: &[String]) -> Self {
        let mut detail = String::new();
        if let Some(status) = status {
            detail.push_str(&format!(" ({status})"));
        }
        let indented = |lines: &[String]| -> String {
            lines.iter().map(|line| format!("\n  {line}")).collect()
        };
        if !panic.is_empty() {
            detail.push_str(". It panicked:");
            detail.push_str(&indented(panic));
        }
        if !last_output.is_empty() {
            // After the panic's lines a new line, not a new sentence.
            detail.push_str(if panic.is_empty() { ". " } else { "\n" });
            detail.push_str("Its last output:");
            detail.push_str(&indented(last_output));
        }
        LspError::ProcessDied { detail }
    }

    pub fn from_lsp_error(method: &str, error: &serde_json::Value) -> Self {
        let code = error.get("code").and_then(|c| c.as_i64()).unwrap_or(-32603);
        let message = error
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown LSP error")
            .to_string();
        match code {
            -32601 => LspError::MethodNotFound {
                method: method.to_string(),
                message,
            },
            -32602 => LspError::InvalidParams(message),
            -32800 => LspError::Cancelled,
            -32801 => LspError::ContentModified { attempts: 1 },
            -32802 => LspError::ServerCancelled(message),
            -32803 => LspError::RequestFailed(message),
            // rust-analyzer reports a panic in one of its handlers as a plain
            // internal error; only the message tells it from "nothing here".
            -32603 if message.starts_with(HANDLER_PANICKED) => LspError::HandlerPanicked(message),
            _ => LspError::InternalError { code, message },
        }
    }

    /// Whether the error means "nothing here" rather than "no answer".
    ///
    /// rust-analyzer signals a position that is off any symbol, out of range or
    /// in a file it does not know with a generic internal error (`Invalid
    /// offset`, `no rust file`) or with MethodNotFound, where the LSP would have
    /// it answer `null`; lookup tools pass those on as `null`.
    ///
    /// Everything that is no statement about the code is excluded and stays an
    /// error: a request rust-analyzer abandoned, cancelled or failed, and a
    /// panic in its handler. A caller acts on "nothing found".
    ///
    /// Callers that want to distinguish a real internal bug from a lookup miss
    /// should rely on the `tracing` logs — `lsp/connection.rs` logs every
    /// non-zero LSP error at `error!` level before this coercion runs.
    pub fn is_no_result(&self) -> bool {
        matches!(
            self,
            LspError::MethodNotFound { .. } | LspError::InternalError { .. }
        )
    }

    /// rust-analyzer signals "no renamable symbol at this position" via
    /// InvalidParams (-32602) instead of returning null; that is a lookup miss
    /// for rename/prepareRename callers. Its other refusals of a rename (an
    /// invalid new name, a symbol that cannot be renamed) use the same code
    /// and are not: they tell the caller what to change.
    pub fn is_no_rename_target(&self) -> bool {
        self.is_no_result()
            || matches!(self, LspError::InvalidParams(m) if m.contains(NO_RENAME_TARGET))
    }
}

/// How rust-analyzer's message for a panicked request handler begins.
const HANDLER_PANICKED: &str = "request handler panicked";

/// rust-analyzer's message when a rename is asked for where no symbol is.
const NO_RENAME_TARGET: &str = "No references found at position";

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn from(code: i64, message: &str) -> LspError {
        LspError::from_lsp_error(
            "textDocument/hover",
            &json!({ "code": code, "message": message }),
        )
    }

    #[test]
    fn a_dead_rust_analyzer_is_reported_with_its_status_and_last_output() {
        let died = LspError::process_died(
            Some("exit status: 101"),
            &[],
            &[
                "thread 'main' panicked".to_string(),
                "index out of bounds".to_string(),
            ],
        );
        assert_eq!(
            died.to_string(),
            "rust-analyzer process exited (exit status: 101). Its last output:\n  \
             thread 'main' panicked\n  index out of bounds"
        );

        assert_eq!(
            LspError::process_died(None, &[], &[]).to_string(),
            "rust-analyzer process exited"
        );
    }

    #[test]
    fn a_panic_that_scrolled_out_of_the_last_output_is_reported_ahead_of_it() {
        let died = LspError::process_died(
            Some("exit status: 101"),
            &[
                "thread 'main' panicked at lib.rs:1:1:".to_string(),
                "oops".to_string(),
            ],
            &["  59: frame".to_string()],
        );
        assert_eq!(
            died.to_string(),
            "rust-analyzer process exited (exit status: 101). It panicked:\n  \
             thread 'main' panicked at lib.rs:1:1:\n  oops\nIts last output:\n    59: frame"
        );
    }

    #[test]
    fn only_statements_about_the_code_count_as_no_result() {
        assert!(from(-32603, "Invalid offset").is_no_result());
        assert!(from(-32601, "unknown request").is_no_result());

        assert!(!from(-32801, "content modified").is_no_result());
        assert!(!from(-32802, "server cancelled the request").is_no_result());
        assert!(!from(-32803, "request failed").is_no_result());
        assert!(!from(-32603, "request handler panicked: oops").is_no_result());
    }

    #[test]
    fn of_a_rename_s_refusals_only_the_missing_symbol_is_a_miss() {
        assert!(from(-32602, "No references found at position").is_no_rename_target());
        assert!(!from(-32602, "Invalid name `1`: not an identifier").is_no_rename_target());
        assert!(!from(-32602, "Cannot rename builtin type").is_no_rename_target());
    }
}
