use anyhow::{anyhow, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path, sync::Arc};

use crate::{
    config::workspace_load_wait,
    diagnostics::format_diagnostics,
    lsp::{Coverage, RustAnalyzerClient},
    protocol::mcp::{ContentItem, ToolResult},
};

use super::{
    runnables::{
        cap_output, reshape_runnables, run_gate_enabled, validate_cargo_args,
        DEFAULT_RUN_TIMEOUT_SECS, MAX_RUN_TIMEOUT_SECS, RUN_GATE_ENV,
    },
    server::RustAnalyzerMCPServer,
    snippets::{
        enrich_locations, enrich_workspace_diagnostics, EnrichOpts, SNIPPET_DEFAULT_CONTEXT_LINES,
        SNIPPET_DEFAULT_MAX_HITS,
    },
    truncate::{
        dedup_workspace_symbols, paginate_workspace_diagnostics, paginate_workspace_symbol,
        parse_cursor, resolve_limit, shape_document_symbols, truncate_completion, truncate_hover,
        COMPLETION_DEFAULT_LIMIT, DOCUMENT_SYMBOLS_DEFAULT_LIMIT, HOVER_MAX_BYTES,
        WORKSPACE_DIAGNOSTICS_DEFAULT_LIMIT, WORKSPACE_SYMBOL_DEFAULT_LIMIT,
    },
    workspace::WorkspaceEntry,
    workspace_edit::{complete_file_renames, plan_workspace_edit, Undone},
};

/// Tool-argument extractors. Each one validates a single named argument and
/// returns a typed value, with stable error messages the LLM can correct against.
mod params {
    use super::*;

    pub fn file_path(args: &Value) -> Result<String> {
        args["file_path"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow!("Missing file_path"))
    }

    fn coord(args: &Value, key: &str) -> Result<u32> {
        let n = args[key]
            .as_u64()
            .ok_or_else(|| anyhow!("Missing {}", key))?;
        u32::try_from(n).map_err(|_| anyhow!("{} out of u32 range: {}", key, n))
    }

    pub fn position(args: &Value) -> Result<(u32, u32)> {
        Ok((coord(args, "line")?, coord(args, "character")?))
    }

    pub fn range(args: &Value) -> Result<(u32, u32, u32, u32)> {
        let (line, character) = position(args)?;
        Ok((
            line,
            character,
            coord(args, "end_line")?,
            coord(args, "end_character")?,
        ))
    }

    /// Range coords are all-or-nothing: every coord set or none set. Partial
    /// ranges (e.g. only `line`) are a tool-call error so the LLM can't
    /// silently send an under-specified range and get back the whole-file
    /// fallback.
    pub fn optional_range(args: &Value) -> Result<Option<(u32, u32, u32, u32)>> {
        let coords = ["line", "character", "end_line", "end_character"];
        let present: Vec<bool> = coords.iter().map(|k| args.get(*k).is_some()).collect();
        let any = present.iter().any(|p| *p);
        let all = present.iter().all(|p| *p);
        if !any {
            return Ok(None);
        }
        if !all {
            return Err(anyhow!(
                "Range is all-or-nothing: provide line, character, end_line, end_character together — or omit all four for a whole-file query"
            ));
        }
        range(args).map(Some)
    }

    pub fn verbose(args: &Value) -> bool {
        args.get("verbose")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub fn limit(args: &Value) -> Option<usize> {
        args.get("limit")
            .and_then(|v| v.as_u64())
            .and_then(|n| usize::try_from(n).ok())
    }

    pub fn cursor(args: &Value) -> Option<&str> {
        args.get("cursor").and_then(|v| v.as_str())
    }

    /// Resolve snippet-enrichment opts: `None` means "skip enrichment".
    /// Default behavior is "enrich" — LLM consumers benefit from inline
    /// context, and `include_snippets=false` stays available as the opt-out.
    pub fn snippet_opts(args: &Value) -> Option<EnrichOpts> {
        let include = args
            .get("include_snippets")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if !include {
            return None;
        }
        let ctx_lines = args
            .get("snippet_context_lines")
            .and_then(|v| v.as_u64())
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(SNIPPET_DEFAULT_CONTEXT_LINES);
        Some(EnrichOpts {
            ctx_lines,
            max_hits: SNIPPET_DEFAULT_MAX_HITS,
        })
    }
}

/// Apply snippet enrichment if opts are set, otherwise return the value
/// unchanged. Lives at module scope so closures inside `with_doc` can use it.
fn maybe_enrich_locations(value: Value, opts: Option<EnrichOpts>) -> Value {
    match opts {
        Some(o) => enrich_locations(value, o),
        None => value,
    }
}

fn wrap(value: Value) -> Result<ToolResult> {
    Ok(ToolResult {
        content: vec![ContentItem::text(serde_json::to_string_pretty(&value)?)],
    })
}

/// Refuse to answer from a partial index.
///
/// While rust-analyzer loads a workspace it answers what it is asked from
/// whatever it has: `null` for a hover, `[]` for references or a symbol
/// search. Those are also its answers for a position that is not on a symbol
/// and for a symbol nothing refers to, and nothing in the response tells them
/// apart, so "not loaded yet" reads as "this code is unused". Wait for the
/// load instead, and say so when the wait runs out.
async fn ensure_index_ready(client: &RustAnalyzerClient) -> Result<()> {
    ensure_index_ready_within(client, workspace_load_wait()).await
}

async fn ensure_index_ready_within(
    client: &RustAnalyzerClient,
    limit: std::time::Duration,
) -> Result<()> {
    // A limit of zero turns the gate off: answer from whatever is loaded.
    if limit.is_zero() || client.wait_until_loaded(limit).await {
        return Ok(());
    }
    Err(still_loading(
        client,
        limit,
        "An answer worked out now would be from a partial index, and an empty \
         or null result would not mean that nothing is there.",
    ))
}

/// The gate for tools whose result is applied rather than read: a rename
/// computed from a partial index misses references, and applying it leaves
/// the code half renamed. Turning the wait off does not open this gate; it
/// only stops it from waiting.
async fn ensure_index_ready_for_edit(client: &RustAnalyzerClient) -> Result<()> {
    ensure_index_ready_for_edit_within(client, workspace_load_wait()).await
}

async fn ensure_index_ready_for_edit_within(
    client: &RustAnalyzerClient,
    limit: std::time::Duration,
) -> Result<()> {
    if client.wait_until_loaded(limit).await {
        return Ok(());
    }
    Err(still_loading(
        client,
        limit,
        "An edit worked out now could miss references, and applying it would \
         leave the code half changed.",
    ))
}

fn still_loading(
    client: &RustAnalyzerClient,
    limit: std::time::Duration,
    consequence: &str,
) -> anyhow::Error {
    // The wait also ends when rust-analyzer exits; that is the thing to report then.
    if client.is_dead() {
        return anyhow::Error::new(client.died_error());
    }
    let waited = if limit.is_zero() {
        String::new()
    } else {
        format!(" after {}s", limit.as_secs())
    };
    anyhow!(
        "rust-analyzer is still loading the workspace{waited}. {consequence} Ask \
         again once it has settled; rust_analyzer_symbols on a single file works \
         in the meantime."
    )
}

/// Common path for tools that need the index: resolve workspace from args,
/// extract file_path, ensure the document is open, wait for the workspace to
/// be loaded, then run the LSP call.
async fn with_doc<F, Fut>(
    server: &Arc<RustAnalyzerMCPServer>,
    args: &Value,
    f: F,
) -> Result<ToolResult>
where
    F: FnOnce(Arc<RustAnalyzerClient>, String) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let (client, uri) = open_doc(server, args).await?;
    ensure_index_ready(&client).await?;
    let value = f(client, uri).await?;
    wrap(value)
}

/// Like [`with_doc`], for tools whose answer is worked out from the one file
/// alone (its symbols, its syntax tree). They answer while the workspace is
/// still loading, and are what is left to ask then.
async fn with_doc_from_file_alone<F, Fut>(
    server: &Arc<RustAnalyzerMCPServer>,
    args: &Value,
    f: F,
) -> Result<ToolResult>
where
    F: FnOnce(Arc<RustAnalyzerClient>, String) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let (client, uri) = open_doc(server, args).await?;
    let value = f(client, uri).await?;
    wrap(value)
}

async fn open_doc(
    server: &Arc<RustAnalyzerMCPServer>,
    args: &Value,
) -> Result<(Arc<RustAnalyzerClient>, String)> {
    let ws = server.resolve_workspace(args).await?;
    let file_path = params::file_path(args)?;
    let uri = ws.open_document_if_needed(&file_path).await?;
    let client = ws.current_client().await?;
    Ok((client, uri))
}

pub async fn handle_tool_call(
    server: &Arc<RustAnalyzerMCPServer>,
    tool_name: &str,
    args: Value,
) -> Result<ToolResult> {
    // Before dispatching: reconcile every document rust-analyzer already holds
    // open with what is actually on disk. Files are edited behind our back
    // (Edit tool, another editor, git checkout) and rust-analyzer ignores its
    // own file watcher for anything it considers client-owned, so a document we
    // opened three tool calls ago would otherwise keep answering from stale
    // content — for workspace-wide queries and for cross-file resolution alike.
    // An unresolvable workspace_id is left to the individual arm to report.
    if let Ok(ws) = server.resolve_workspace(&args).await {
        ws.resync_open_documents().await;
    }

    match tool_name {
        "rust_analyzer_hover" => {
            let (line, ch) = params::position(&args)?;
            let verbose = params::verbose(&args);
            let file_path = params::file_path(&args)?;
            let ws = server.resolve_workspace(&args).await?;
            let uri = ws.open_document_if_needed(&file_path).await?;
            let client = ws.current_client().await?;
            ensure_index_ready(&client).await?;
            let value = client.hover(&uri, line, ch).await?;
            wrap(truncate_hover(value, HOVER_MAX_BYTES, verbose))
        }
        "rust_analyzer_definition" => {
            let (line, ch) = params::position(&args)?;
            let opts = params::snippet_opts(&args);
            with_doc(server, &args, move |c, uri| async move {
                let value = c.definition(&uri, line, ch).await?;
                Ok(maybe_enrich_locations(value, opts))
            })
            .await
        }
        "rust_analyzer_references" => {
            let (line, ch) = params::position(&args)?;
            let opts = params::snippet_opts(&args);
            with_doc(server, &args, move |c, uri| async move {
                let value = c.references(&uri, line, ch).await?;
                Ok(maybe_enrich_locations(value, opts))
            })
            .await
        }
        "rust_analyzer_completion" => {
            let (line, ch) = params::position(&args)?;
            let verbose = params::verbose(&args);
            let limit = resolve_limit(params::limit(&args), verbose, COMPLETION_DEFAULT_LIMIT);
            let file_path = params::file_path(&args)?;
            let ws = server.resolve_workspace(&args).await?;
            let uri = ws.open_document_if_needed(&file_path).await?;
            let client = ws.current_client().await?;
            ensure_index_ready(&client).await?;
            let value = client.completion(&uri, line, ch).await?;
            wrap(truncate_completion(value, limit, verbose))
        }
        "rust_analyzer_symbols" => {
            let verbose = params::verbose(&args);
            let cursor = parse_cursor(params::cursor(&args));
            let limit = resolve_limit(
                params::limit(&args),
                verbose,
                DOCUMENT_SYMBOLS_DEFAULT_LIMIT,
            );
            with_doc_from_file_alone(server, &args, move |c, uri| async move {
                let value = c.document_symbols(&uri).await?;
                Ok(shape_document_symbols(value, cursor, limit, verbose))
            })
            .await
        }
        // Gated although it reads one file: asked before the workspace is
        // loaded, rust-analyzer 1.99 answers `null`, "nothing to change", for
        // a file that does need formatting (seen on one with an `async fn`).
        // The edition to format for is a property of the file's crate.
        "rust_analyzer_format" => {
            with_doc(server, &args, move |c, uri| async move {
                c.formatting(&uri).await
            })
            .await
        }
        "rust_analyzer_code_actions" => {
            let (l1, c1, l2, c2) = params::range(&args)?;
            with_doc(server, &args, move |c, uri| async move {
                c.code_actions(&uri, l1, c1, l2, c2).await
            })
            .await
        }
        "rust_analyzer_rename" => {
            let (line, ch) = params::position(&args)?;
            let new_name = args["new_name"]
                .as_str()
                .ok_or_else(|| anyhow!("Missing new_name"))?
                .to_string();
            let (client, uri) = open_doc(server, &args).await?;
            ensure_index_ready_for_edit(&client).await?;
            let edit = client.rename(&uri, line, ch, &new_name).await?;
            wrap(complete_file_renames(&client, edit).await?)
        }
        "rust_analyzer_prepare_rename" => {
            let (line, ch) = params::position(&args)?;
            with_doc(server, &args, move |c, uri| async move {
                c.prepare_rename(&uri, line, ch).await
            })
            .await
        }
        "rust_analyzer_signature_help" => {
            let (line, ch) = params::position(&args)?;
            with_doc(server, &args, move |c, uri| async move {
                c.signature_help(&uri, line, ch).await
            })
            .await
        }
        "rust_analyzer_inlay_hints" => {
            let (l1, c1, l2, c2) = params::range(&args)?;
            with_doc(server, &args, move |c, uri| async move {
                c.inlay_hints(&uri, l1, c1, l2, c2).await
            })
            .await
        }
        "rust_analyzer_workspace_symbol" => handle_workspace_symbol(server, args).await,
        "rust_analyzer_set_workspace" => handle_set_workspace(server, args).await,
        "rust_analyzer_diagnostics" => handle_diagnostics(server, args).await,
        "rust_analyzer_workspace_diagnostics" => handle_workspace_diagnostics(server, args).await,
        "rust_analyzer_type_definition" => {
            let (line, ch) = params::position(&args)?;
            let opts = params::snippet_opts(&args);
            with_doc(server, &args, move |c, uri| async move {
                let value = c.type_definition(&uri, line, ch).await?;
                Ok(maybe_enrich_locations(value, opts))
            })
            .await
        }
        "rust_analyzer_implementation" => {
            let (line, ch) = params::position(&args)?;
            let opts = params::snippet_opts(&args);
            with_doc(server, &args, move |c, uri| async move {
                let value = c.implementation(&uri, line, ch).await?;
                Ok(maybe_enrich_locations(value, opts))
            })
            .await
        }
        "rust_analyzer_expand_macro" => {
            let (line, ch) = params::position(&args)?;
            with_doc(server, &args, move |c, uri| async move {
                c.expand_macro(&uri, line, ch).await
            })
            .await
        }
        "rust_analyzer_parent_module" => {
            let (line, ch) = params::position(&args)?;
            let opts = params::snippet_opts(&args);
            with_doc(server, &args, move |c, uri| async move {
                let value = c.parent_module(&uri, line, ch).await?;
                Ok(maybe_enrich_locations(value, opts))
            })
            .await
        }
        "rust_analyzer_runnables" => {
            let position = params::position(&args).ok();
            let opts = params::snippet_opts(&args);
            let can_run = run_gate_enabled();
            with_doc(server, &args, move |c, uri| async move {
                let value = c.runnables(&uri, position).await?;
                let reshaped = reshape_runnables(value, can_run);
                Ok(maybe_enrich_locations(reshaped, opts))
            })
            .await
        }
        "rust_analyzer_run_runnable" => handle_run_runnable(server, args).await,
        "rust_analyzer_related_tests" => {
            let (line, ch) = params::position(&args)?;
            let opts = params::snippet_opts(&args);
            with_doc(server, &args, move |c, uri| async move {
                let value = c.related_tests(&uri, line, ch).await?;
                Ok(maybe_enrich_locations(value, opts))
            })
            .await
        }
        "rust_analyzer_open_docs" => {
            let (line, ch) = params::position(&args)?;
            with_doc(server, &args, move |c, uri| async move {
                c.open_docs(&uri, line, ch).await
            })
            .await
        }
        "rust_analyzer_syntax_tree" => {
            let range = params::optional_range(&args)?;
            with_doc_from_file_alone(server, &args, move |c, uri| async move {
                c.syntax_tree(&uri, range).await
            })
            .await
        }
        "rust_analyzer_view_hir" => {
            let (line, ch) = params::position(&args)?;
            with_doc(server, &args, move |c, uri| async move {
                c.view_hir(&uri, line, ch).await
            })
            .await
        }
        "rust_analyzer_view_mir" => {
            let (line, ch) = params::position(&args)?;
            with_doc(server, &args, move |c, uri| async move {
                c.view_mir(&uri, line, ch).await
            })
            .await
        }
        "rust_analyzer_explore_symbol" => handle_explore_symbol(server, args).await,
        "rust_analyzer_call_hierarchy_incoming" => {
            handle_call_hierarchy(server, args, CallDirection::Incoming).await
        }
        "rust_analyzer_call_hierarchy_outgoing" => {
            handle_call_hierarchy(server, args, CallDirection::Outgoing).await
        }
        "rust_analyzer_type_hierarchy" => handle_type_hierarchy(server, args).await,
        "rust_analyzer_impact" => handle_impact(server, args).await,
        "rust_analyzer_get_type_by_name" => handle_get_type_by_name(server, args).await,
        "rust_analyzer_move_file" => handle_move_file(server, args).await,
        "rust_analyzer_add_workspace" => handle_add_workspace(server, args).await,
        "rust_analyzer_remove_workspace" => handle_remove_workspace(server, args).await,
        "rust_analyzer_list_workspaces" => handle_list_workspaces(server, args).await,
        _ => Err(anyhow!("Unknown tool: {}", tool_name)),
    }
}

/// Composite handler that fans out the five most common follow-up calls a
/// caller would make after locating a symbol — hover, definition,
/// type_definition, parent_module, and a sample of references — in a single
/// round-trip. Drives them concurrently via `tokio::join!`; the document is
/// opened once and the workspace is resolved once. References are wrapped
/// in a 2 s timeout so a single slow workspace-wide search can't block the
/// rest of the composite.
async fn handle_explore_symbol(
    server: &Arc<RustAnalyzerMCPServer>,
    args: Value,
) -> Result<ToolResult> {
    let (line, ch) = params::position(&args)?;
    let snippet_opts = params::snippet_opts(&args);
    let file_path = params::file_path(&args)?;

    let ws = server.resolve_workspace(&args).await?;
    let uri = ws.open_document_if_needed(&file_path).await?;
    let client = ws.current_client().await?;
    // Before the buckets: during a load every one of them would come back
    // null or run out of its two seconds, and the composite would read as
    // "nothing known about this symbol".
    ensure_index_ready(&client).await?;

    let refs_timeout = std::time::Duration::from_secs(2);

    let (hover_res, def_res, type_def_res, parent_res, refs_res) = tokio::join!(
        client.hover(&uri, line, ch),
        client.definition(&uri, line, ch),
        client.type_definition(&uri, line, ch),
        client.parent_module(&uri, line, ch),
        tokio::time::timeout(refs_timeout, client.references(&uri, line, ch)),
    );

    // One failed part must not cost the caller the others, so a part that
    // failed is left `null` — and named under `errors`, because on its own that
    // `null` would read as "rust-analyzer found nothing". A part that really
    // found nothing arrives here as `Ok(null)` and is not listed.
    let mut errors = serde_json::Map::new();
    let mut part = |name: &str, res: Result<Value>| match res {
        Ok(value) => value,
        Err(e) => {
            errors.insert(name.to_string(), json!(e.to_string()));
            Value::Null
        }
    };
    let hover = part("hover", hover_res);
    let definition = maybe_enrich_locations(part("definition", def_res), snippet_opts);
    let type_definition =
        maybe_enrich_locations(part("type_definition", type_def_res), snippet_opts);
    let parent_module = maybe_enrich_locations(part("parent_module", parent_res), snippet_opts);

    let (refs_value, refs_timed_out) = match refs_res {
        Ok(res) => (part("references_sample", res), false),
        Err(_) => (Value::Null, true),
    };

    let references_sample = sample_references(refs_value);
    let references_sample = maybe_enrich_locations(references_sample, snippet_opts);

    let mut out = json!({
        "hover": hover,
        "definition": definition,
        "type_definition": type_definition,
        "parent_module": parent_module,
        "references_sample": references_sample,
    });
    let fields = out.as_object_mut().expect("just constructed");
    if refs_timed_out {
        fields.insert("references_timed_out".to_string(), json!(true));
    }
    if !errors.is_empty() {
        fields.insert("errors".to_string(), Value::Object(errors));
    }
    wrap(out)
}

/// Trim a references response to a small sample plus a `total` count, so the
/// LLM gets enough to navigate without blowing token budget on every consumer
/// of the symbol. The shape mirrors paginate_workspace_symbol's wrapper.
fn sample_references(value: Value) -> Value {
    const SAMPLE_SIZE: usize = 5;
    match value {
        Value::Array(items) => {
            let total = items.len();
            let shown = total.min(SAMPLE_SIZE);
            let sample: Vec<Value> = items.into_iter().take(SAMPLE_SIZE).collect();
            json!({
                "items": sample,
                "total": total,
                "shown": shown,
            })
        }
        Value::Null => Value::Null,
        other => other,
    }
}

/// Name-based symbol lookup. Splits the input on `::`, fuzzy-searches the
/// workspace by the last segment, then narrows to entries whose
/// `containerName` agrees with the path prefix. Drives `hover` +
/// `type_definition` on the first surviving match for the `primary` detail
/// block; the rest are reported in `matches` without enrichment beyond the
/// snippet walker.
async fn handle_get_type_by_name(
    server: &Arc<RustAnalyzerMCPServer>,
    args: Value,
) -> Result<ToolResult> {
    const SAMPLE_SIZE: usize = 10;
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Missing name"))?
        .to_string();
    let path_parts: Vec<&str> = name.split("::").filter(|s| !s.is_empty()).collect();
    if path_parts.is_empty() {
        return Err(anyhow!("name must contain at least one non-empty segment"));
    }
    let last_segment = *path_parts.last().expect("non-empty per check above");
    let snippet_opts = params::snippet_opts(&args);

    let ws = server.resolve_workspace(&args).await?;
    let client = ws.ensure_client_started().await?;
    ensure_index_ready(&client).await?;

    let raw = client.workspace_symbol(last_segment).await?;
    let all_symbols: Vec<Value> = match raw {
        Value::Array(items) => dedup_workspace_symbols(items),
        _ => Vec::new(),
    };

    let matches: Vec<Value> = all_symbols
        .into_iter()
        .filter(|s| symbol_matches_path(s, &path_parts))
        .collect();

    let total = matches.len();
    let shown = total.min(SAMPLE_SIZE);
    let matches_sample: Vec<Value> = matches.iter().take(SAMPLE_SIZE).cloned().collect();

    let primary = match matches.first() {
        Some(first) => primary_detail(&ws, &client, first).await,
        None => Value::Null,
    };

    let mut out = json!({
        "matches": matches_sample,
        "total": total,
        "shown": shown,
    });
    if !primary.is_null() {
        out.as_object_mut()
            .expect("just constructed")
            .insert("primary".to_string(), primary);
    }
    wrap(maybe_enrich_locations(out, snippet_opts))
}

/// Decide whether a `WorkspaceSymbol`/`SymbolInformation` JSON object satisfies
/// the user-supplied path. Last segment must equal `name`; for multi-segment
/// paths the `containerName` either matches the prefix exactly, ends with it,
/// or contains every prefix segment as a substring (so "auth::User" still
/// matches `containerName: "crate::auth"` even when rust-analyzer reports a
/// shortened container).
fn symbol_matches_path(symbol: &Value, path_parts: &[&str]) -> bool {
    let Some(name) = symbol.get("name").and_then(Value::as_str) else {
        return false;
    };
    let Some(last) = path_parts.last() else {
        return false;
    };
    if name != *last {
        return false;
    }
    if path_parts.len() == 1 {
        return true;
    }
    let prefix_parts = &path_parts[..path_parts.len() - 1];
    let container = symbol
        .get("containerName")
        .and_then(Value::as_str)
        .unwrap_or("");
    let full_prefix = prefix_parts.join("::");
    if container == full_prefix || container.ends_with(&full_prefix) {
        return true;
    }
    prefix_parts.iter().all(|seg| container.contains(seg))
}

/// Open the document for the first match's location and run hover +
/// type_definition concurrently. A sub-call that fails does not cost the
/// caller the other one.
async fn primary_detail(
    ws: &Arc<WorkspaceEntry>,
    client: &Arc<RustAnalyzerClient>,
    symbol: &Value,
) -> Value {
    let Some(location) = symbol.get("location") else {
        return Value::Null;
    };
    let Some(uri_str) = location.get("uri").and_then(Value::as_str) else {
        return Value::Null;
    };
    let Some(range) = location.get("range") else {
        return Value::Null;
    };
    let Some(line) = range
        .get("start")
        .and_then(|s| s.get("line"))
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
    else {
        return Value::Null;
    };
    let Some(character) = range
        .get("start")
        .and_then(|s| s.get("character"))
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
    else {
        return Value::Null;
    };

    let opened_uri = match ws.open_document_if_needed(uri_str).await {
        Ok(u) => u,
        // Where the match is, and why there is no more to say about it:
        // without the block the caller would read "no match".
        Err(e) => {
            return json!({
                "location": location.clone(),
                "errors": { "open": e.to_string() },
            })
        }
    };

    let (hover_res, type_def_res) = tokio::join!(
        client.hover(&opened_uri, line, character),
        client.type_definition(&opened_uri, line, character),
    );

    // As in `handle_explore_symbol`: a part that failed is `null` and named
    // under `errors`, so it cannot be taken for "nothing known".
    let mut errors = serde_json::Map::new();
    let mut part = |name: &str, res: Result<Value>| match res {
        Ok(value) => value,
        Err(e) => {
            errors.insert(name.to_string(), json!(e.to_string()));
            Value::Null
        }
    };
    let mut detail = json!({
        "hover": part("hover", hover_res),
        "type_definition": part("type_definition", type_def_res),
        "location": location.clone(),
    });
    if !errors.is_empty() {
        detail["errors"] = Value::Object(errors);
    }
    detail
}

/// Move a file or directory inside the workspace, fixing up `mod`-decls and
/// `use`-imports along the way. Sequence: (1) ask rust-analyzer for the
/// `WorkspaceEdit` via `workspace/willRenameFiles`, (2) work that edit out for
/// every file, (3) create the destination's missing directories, write the
/// edited files and rename, undoing what was done if a step fails, (4) drop
/// the old URI from rust-analyzer's open-doc state and any modified files so
/// the next tool call sees fresh content.
async fn handle_move_file(server: &Arc<RustAnalyzerMCPServer>, args: Value) -> Result<ToolResult> {
    let from = args["from"]
        .as_str()
        .ok_or_else(|| anyhow!("Missing from"))?
        .to_string();
    let to = args["to"]
        .as_str()
        .ok_or_else(|| anyhow!("Missing to"))?
        .to_string();
    if from.is_empty() || to.is_empty() {
        return Err(anyhow!("from and to must be non-empty"));
    }

    let ws = server.resolve_workspace(&args).await?;

    // One move at a time. Where the endpoints lie is settled below, and then
    // rust-analyzer is asked for the edits, which takes a while; a second move
    // let in meanwhile could turn a directory on the checked path into a way
    // out of the workspace. One turn for every workspace of this process,
    // since two of them can lie one inside the other. This holds the line
    // against this server's own calls only: another process that rearranges
    // the workspace during a move is not guarded against.
    let _turn = DISK_WRITES.lock().await;

    let workspace_root = ws.root_clone();
    let canonical_root = workspace_root.canonicalize().map_err(|e| {
        anyhow!(
            "Workspace root {} cannot be resolved: {}",
            workspace_root.display(),
            e
        )
    })?;

    let from_given = resolve_under_workspace(&workspace_root, &from)?;
    let to_given = resolve_under_workspace(&workspace_root, &to)?;

    // Both endpoints must stay inside the workspace; we never want
    // willRenameFiles or the physical mv to escape. Where each really lies is
    // settled before anything is created or moved.
    let from_path = settle_source(&from_given, &canonical_root, &from)?;
    let to_path = settle_destination(&to_given, &canonical_root, &to)?;

    // What cannot be done right is refused here, before rust-analyzer is
    // waited for and before anything is created.
    if from_path == canonical_root {
        return Err(anyhow!("The workspace root cannot be moved: {}", from));
    }
    if to_path.starts_with(&from_path) {
        return Err(anyhow!(
            "Destination must not lie inside the source: {} → {}",
            from,
            to
        ));
    }
    // A link to a relative path means something else from another directory.
    if let Ok(target) = std::fs::read_link(&from_path) {
        if target.is_relative() && from_path.parent() != to_path.parent() {
            return Err(anyhow!(
                "Source {} is a symlink to the relative path {}, which would point somewhere \
                 else from {}; nothing was moved",
                from,
                target.display(),
                to
            ));
        }
    }

    let from_uri = crate::uri::path_to_uri(&from_path)?;
    let to_uri = crate::uri::path_to_uri(&to_path)?;

    // Ensure rust-analyzer is up so it can compute the edit. We don't need to
    // didOpen the moving file — willRenameFiles is workspace-level.
    let client = ws.ensure_client_started().await?;
    ensure_index_ready_for_edit(&client).await?;
    let edit = client.will_rename_files(&from_uri, &to_uri).await?;

    // Settled again now that the waiting is over, and nothing is written
    // unless both still lie where they were found to lie.
    if settle_source(&from_given, &canonical_root, &from)? != from_path
        || settle_destination(&to_given, &canonical_root, &to)? != to_path
    {
        return Err(anyhow!(
            "The workspace changed under the move of {} to {}; nothing was moved",
            from,
            to
        ));
    }

    // Every file's edits are worked out before anything is written.
    let planned = if edit.is_null() {
        None
    } else {
        Some(plan_workspace_edit(&edit, &canonical_root)?)
    };

    // From here on the workspace is changed, in three steps: directories,
    // edits, the move. A step that fails undoes the ones before it, since a
    // declaration rewritten for a file that then did not move is a crate that
    // no longer builds.
    let created = match to_path.parent() {
        Some(parent) => create_missing_dirs(&canonical_root, parent).map_err(|undone| {
            Undone {
                failure: anyhow!("Failed to create destination dir: {}", undone.failure),
                left: undone.left,
            }
            .into_error()
        })?,
        None => Vec::new(),
    };
    let moved = (|| {
        if let Some(planned) = &planned {
            planned.write()?;
        }
        std::fs::rename(&from_path, &to_path).map_err(|e| Undone {
            failure: anyhow!("Failed to rename {} → {}: {}", from, to, e),
            left: planned.as_ref().map(|p| p.undo()).unwrap_or_default(),
        })
    })();
    if let Err(mut undone) = moved {
        undone.left.extend(remove_created_dirs(&created));
        return Err(undone.into_error());
    }
    let report = planned.map(|planned| planned.report).unwrap_or_default();

    // Refresh rust-analyzer's view: drop the old URI plus every modified URI
    // so the next tool call reloads fresh content from disk.
    let _ = client.close_document(&from_uri).await;
    for entry in &report.files {
        let _ = client.close_document(&entry.uri).await;
    }

    let mut result = json!({
        "moved": { "from": from, "to": to },
        "edits": {
            "files_changed": report.files,
            "total_edits": report.total_edits,
        }
    });
    // A move without edits reads like one that needed none. rust-analyzer
    // limits itself to renames within one directory and answers anything else
    // with no edits at all.
    if report.total_edits == 0 {
        result["note"] = json!(if from_path.parent() != to_path.parent() {
            "No reference to what was moved was updated: rust-analyzer works out the edits for \
             a rename within one directory only, and this move leaves the directory. `mod` \
             declarations and `use` paths that name the old place have to be changed by hand."
        } else {
            "No reference to what was moved was updated: rust-analyzer returned no edits for \
             this move."
        });
    }
    wrap(result)
}

/// Remove the directories a failed move created, the deepest first. Returns
/// what could not be removed, one sentence per directory.
fn remove_created_dirs(created: &[std::path::PathBuf]) -> Vec<String> {
    created
        .iter()
        .rev()
        .filter_map(|dir| {
            std::fs::remove_dir(dir)
                .err()
                .map(|e| format!("the new directory {} ({})", dir.display(), e))
        })
        .collect()
}

/// Held by a tool for as long as it settles where to write and writes there.
static DISK_WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The path `move_file` moves: the directory `given` lies in with symlinks and
/// `..` resolved, and its name in there. Resolving the name as well would move
/// the file a symlink points to and leave the link behind, pointing at nothing.
///
/// Both have to lie inside the workspace: the entry that moves, and for a
/// symlink what it points to, which is the code rust-analyzer's edits are about.
fn settle_source(
    given: &Path,
    canonical_root: &Path,
    as_asked: &str,
) -> Result<std::path::PathBuf> {
    let outside = || anyhow!("Source must be inside the workspace: {}", as_asked);
    if given.symlink_metadata().is_err() {
        return Err(anyhow!("Source path does not exist: {}", as_asked));
    }
    let target = given
        .canonicalize()
        .map_err(|e| anyhow!("Source path {} cannot be resolved: {}", as_asked, e))?;
    if !target.starts_with(canonical_root) {
        return Err(outside());
    }
    // A path with no name of its own (`src/..`, the root) is what it resolves to.
    let (Some(parent), Some(name)) = (given.parent(), given.file_name()) else {
        return Ok(target);
    };
    let entry = parent
        .canonicalize()
        .map_err(|e| anyhow!("Source path {} cannot be resolved: {}", as_asked, e))?
        .join(name);
    if !entry.starts_with(canonical_root) {
        return Err(outside());
    }
    Ok(entry)
}

/// Where `move_file` moves to: `given` as far as it exists with symlinks and
/// `..` resolved, the rest as named. It has to lie inside the workspace and
/// must not be there yet, not even as a symlink to nothing.
fn settle_destination(
    given: &Path,
    canonical_root: &Path,
    as_asked: &str,
) -> Result<std::path::PathBuf> {
    let resolved = resolve_as_far_as_it_exists(given).map_err(|e| {
        anyhow!(
            "Destination must be inside the workspace: {} ({})",
            as_asked,
            e
        )
    })?;
    if !resolved.starts_with(canonical_root) {
        return Err(anyhow!(
            "Destination must be inside the workspace: {}",
            as_asked
        ));
    }
    if resolved.symlink_metadata().is_ok() {
        return Err(anyhow!("Destination already exists: {}", as_asked));
    }
    Ok(resolved)
}

/// Create the directories of `dir` below `canonical_root` that are missing, one
/// at a time, each only after the one above it was looked at.
///
/// `create_dir_all` follows whatever it finds on the way, so a symlink put
/// where a directory was expected would have it create directories wherever
/// the link points. Here a symlink on the way is refused, and nothing is
/// created below it.
///
/// Returns the directories it created, the outermost first, for a move that
/// fails later to remove again; when it fails itself it removes them itself.
fn create_missing_dirs(
    canonical_root: &Path,
    dir: &Path,
) -> std::result::Result<Vec<std::path::PathBuf>, Undone> {
    let mut created = Vec::new();
    match create_missing_dirs_into(canonical_root, dir, &mut created) {
        Ok(()) => Ok(created),
        Err(failure) => Err(Undone {
            failure,
            left: remove_created_dirs(&created),
        }),
    }
}

fn create_missing_dirs_into(
    canonical_root: &Path,
    dir: &Path,
    created: &mut Vec<std::path::PathBuf>,
) -> Result<()> {
    let below = dir
        .strip_prefix(canonical_root)
        .map_err(|_| anyhow!("{} is not inside the workspace", dir.display()))?;
    let mut at = canonical_root.to_path_buf();
    for component in below.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(anyhow!("{} is not a plain path", dir.display()));
        };
        at.push(name);
        // Looked at again after creating: if something else got there first,
        // what it put there is judged like anything found there.
        for _ in 0..2 {
            match at.symlink_metadata() {
                Ok(found) if found.file_type().is_symlink() => {
                    return Err(anyhow!("{} is a symlink", at.display()));
                }
                Ok(found) if found.is_dir() => break,
                Ok(_) => return Err(anyhow!("{} is not a directory", at.display())),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    match std::fs::create_dir(&at) {
                        Ok(()) => {
                            created.push(at.clone());
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                        Err(e) => return Err(anyhow!("{}: {}", at.display(), e)),
                    }
                }
                Err(e) => return Err(anyhow!("{}: {}", at.display(), e)),
            }
        }
        if !at.symlink_metadata().is_ok_and(|found| found.is_dir()) {
            return Err(anyhow!("{} is not a directory", at.display()));
        }
    }
    Ok(())
}

/// Resolve a tool-supplied path against the workspace root. Absolute paths and
/// `file:` URIs are kept; relative paths are joined to `workspace_root`.
fn resolve_under_workspace(workspace_root: &Path, p: &str) -> Result<std::path::PathBuf> {
    // Joining an absolute path onto the root yields that path.
    Ok(workspace_root.join(crate::uri::path_argument(p)?))
}

/// Where `path` really lies: its longest part that exists with symlinks and
/// `..` resolved, and the components that do not exist yet behind it.
///
/// A path that does not exist cannot be canonicalized whole, and comparing it
/// unresolved says nothing: `ws/new/../../out` starts with `ws` component by
/// component, and `ws/link/new` does too wherever `link` points. A `..` among
/// the components that do not exist yet is refused, since what it would step
/// out of is not there to be looked at; so is a component that exists but
/// cannot be resolved, such as a symlink to nowhere.
fn resolve_as_far_as_it_exists(path: &Path) -> Result<std::path::PathBuf> {
    let mut existing = path;
    let mut yet_to_exist = Vec::new();
    let resolved = loop {
        if let Ok(resolved) = existing.canonicalize() {
            break resolved;
        }
        if existing.symlink_metadata().is_ok() {
            return Err(anyhow!("{} cannot be resolved", existing.display()));
        }
        // No file name: the path ends in `..`, or there is nothing left of it.
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            return Err(anyhow!(
                "`..` behind a directory that does not exist in {}",
                path.display()
            ));
        };
        yet_to_exist.push(name);
        existing = parent;
    };
    Ok(yet_to_exist
        .into_iter()
        .rev()
        .fold(resolved, |path, name| path.join(name)))
}

/// Execute a cargo runnable (typically the `cargo_args` returned by
/// `rust_analyzer_runnables`) as a subprocess inside the workspace root.
///
/// Gated behind the `RUST_ANALYZER_MCP_ALLOW_RUN=1` env var: hosts that don't
/// want LLM-driven cargo execution simply leave it unset and the tool refuses.
/// First arg of `cargo_args` is constrained to the cargo subcommands we
/// know we emit from runnables — anything else (`uninstall`, `+toolchain`)
/// is rejected before spawning. `kill_on_drop(true)` lets the existing MCP
/// cancellation path (which aborts the host task) tear down the cargo child
/// without extra plumbing.
async fn handle_run_runnable(
    server: &Arc<RustAnalyzerMCPServer>,
    args: Value,
) -> Result<ToolResult> {
    if !run_gate_enabled() {
        return Err(anyhow!(
            "run_runnable is disabled in this MCP host. Set {}=1 to opt in.",
            RUN_GATE_ENV
        ));
    }

    let cargo_args: Vec<String> = args
        .get("cargo_args")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Missing cargo_args (array of strings)"))?
        .iter()
        .map(|v| {
            v.as_str()
                .ok_or_else(|| anyhow!("cargo_args entries must be strings"))
                .map(str::to_string)
        })
        .collect::<Result<Vec<_>>>()?;

    validate_cargo_args(&cargo_args).map_err(|e| anyhow!("{}", e))?;

    let timeout_secs = args
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_RUN_TIMEOUT_SECS)
        .min(MAX_RUN_TIMEOUT_SECS);

    let ws = server.resolve_workspace(&args).await?;
    let workspace_root = ws.root_clone();

    // The Tokio task running this future is the same one the MCP server
    // tracks via `in_flight`; aborting it drops the Child and SIGKILLs cargo
    // because of `kill_on_drop`.
    let mut cmd = tokio::process::Command::new("cargo");
    cmd.args(&cargo_args)
        .current_dir(&workspace_root)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let started_at = std::time::Instant::now();
    let child = cmd
        .spawn()
        .map_err(|e| anyhow!("Failed to spawn cargo: {}", e))?;

    let wait = child.wait_with_output();
    let timeout = tokio::time::Duration::from_secs(timeout_secs);
    let result = tokio::time::timeout(timeout, wait).await;
    let elapsed = started_at.elapsed().as_secs_f64();

    match result {
        Ok(Ok(output)) => {
            let exit_code = output.status.code();
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let (stdout, stdout_trunc) = cap_output(stdout);
            let (stderr, stderr_trunc) = cap_output(stderr);
            let mut out = json!({
                "exit_code": exit_code,
                "stdout": stdout,
                "stderr": stderr,
                "elapsed_secs": elapsed,
                "timed_out": false,
            });
            if stdout_trunc {
                out["stdout_truncated"] = json!(true);
            }
            if stderr_trunc {
                out["stderr_truncated"] = json!(true);
            }
            wrap(out)
        }
        Ok(Err(e)) => Err(anyhow!("cargo subprocess failed: {}", e)),
        Err(_) => {
            // Timeout: the Child was consumed by `wait_with_output`, so the
            // owning future is dropped here, kill_on_drop fires, cargo dies.
            wrap(json!({
                "exit_code": Value::Null,
                "stdout": "",
                "stderr": format!(
                    "cargo timed out after {} seconds and was killed",
                    timeout_secs
                ),
                "elapsed_secs": elapsed,
                "timed_out": true,
            }))
        }
    }
}

/// Composite that estimates the blast radius of changing a symbol. Fans out
/// four LSP queries in parallel — references, prepareCallHierarchy +
/// incomingCalls (callers), prepareTypeHierarchy + subtypes (implementors),
/// and relatedTests — and packages each as a `{ items, total, shown,
/// timed_out? }` bucket so the LLM sees a stable shape regardless of which
/// queries were productive. Items are sampled (cap 10) to keep the response
/// scan-able; `total` always reflects the full count.
async fn handle_impact(server: &Arc<RustAnalyzerMCPServer>, args: Value) -> Result<ToolResult> {
    const SAMPLE_SIZE: usize = 10;
    let bucket_timeout = std::time::Duration::from_secs(2);

    let (line, ch) = params::position(&args)?;
    let snippet_opts = params::snippet_opts(&args);
    let file_path = params::file_path(&args)?;

    let ws = server.resolve_workspace(&args).await?;
    let uri = ws.open_document_if_needed(&file_path).await?;
    let client = ws.current_client().await?;
    // Before the buckets, for the same reason as in `handle_explore_symbol`:
    // an impact of zero during a load would read as "safe to change".
    ensure_index_ready(&client).await?;

    // Stage 1: four parallel queries — three direct lookups plus the two
    // hierarchy `prepare*` calls. The hierarchy fan-outs in stage 2 depend
    // on stage-1 prepared items, but everything else can race.
    let (refs_res, prep_call_res, prep_type_res, tests_res) = tokio::join!(
        tokio::time::timeout(bucket_timeout, client.references(&uri, line, ch)),
        tokio::time::timeout(
            bucket_timeout,
            client.prepare_call_hierarchy(&uri, line, ch)
        ),
        tokio::time::timeout(
            bucket_timeout,
            client.prepare_type_hierarchy(&uri, line, ch)
        ),
        tokio::time::timeout(bucket_timeout, client.related_tests(&uri, line, ch)),
    );

    let prep_call = Prepared::from(prep_call_res);
    let prep_type = Prepared::from(prep_type_res);

    // Stage 2: fan out hierarchy children. A single prepared item is the
    // common case; trait methods with multiple impls return more.
    let callers_fut = collect_caller_items(&client, prep_call, bucket_timeout);
    let implementors_fut = collect_subtype_items(&client, prep_type, bucket_timeout);
    let (callers_collected, implementors_collected) = tokio::join!(callers_fut, implementors_fut);

    let references_bucket = bucket_from_locations(refs_res, SAMPLE_SIZE);
    let callers_bucket = bucket_from_collected(callers_collected, SAMPLE_SIZE);
    let implementors_bucket = bucket_from_collected(implementors_collected, SAMPLE_SIZE);
    let tests_bucket = bucket_from_locations(tests_res, SAMPLE_SIZE);

    let value = json!({
        "references": references_bucket,
        "callers": callers_bucket,
        "implementors": implementors_bucket,
        "tests": tests_bucket,
    });
    wrap(maybe_enrich_locations(value, snippet_opts))
}

/// What a bucket could not find out. A bucket that ran out of time or whose
/// request failed has `total: 0` like one that found nothing, so it says which
/// it was: `timed_out: true`, or `error` with rust-analyzer's reason.
#[derive(Default)]
struct BucketGaps {
    timed_out: bool,
    error: Option<String>,
}

impl BucketGaps {
    fn failed(&mut self, e: &anyhow::Error) {
        // The first reason is enough to tell the bucket is not a census.
        self.error.get_or_insert_with(|| e.to_string());
    }
}

/// The outcome of a timed `prepareXxx` call: the items stage 2 fans out over,
/// and whether there are none because the call timed out or failed.
struct Prepared {
    items: Vec<Value>,
    gaps: BucketGaps,
}

impl From<std::result::Result<Result<Value>, tokio::time::error::Elapsed>> for Prepared {
    fn from(res: std::result::Result<Result<Value>, tokio::time::error::Elapsed>) -> Self {
        let mut gaps = BucketGaps::default();
        let items = match res {
            Ok(Ok(Value::Array(items))) => items,
            Ok(Ok(_)) => Vec::new(),
            Ok(Err(e)) => {
                gaps.failed(&e);
                Vec::new()
            }
            Err(_) => {
                gaps.timed_out = true;
                Vec::new()
            }
        };
        Prepared { items, gaps }
    }
}

/// Outcome of a per-bucket fan-out: collected items plus what could not be
/// found out along the way.
struct CollectedBucket {
    items: Vec<Value>,
    gaps: BucketGaps,
}

async fn collect_caller_items(
    client: &Arc<RustAnalyzerClient>,
    prepared: Prepared,
    timeout: std::time::Duration,
) -> CollectedBucket {
    let mut items = Vec::new();
    let mut gaps = prepared.gaps;
    for item in &prepared.items {
        match tokio::time::timeout(timeout, client.call_hierarchy_incoming(item)).await {
            Ok(Ok(Value::Array(calls))) => {
                for call in calls {
                    if let Some(from) = call.get("from").cloned() {
                        items.push(from);
                    }
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => gaps.failed(&e),
            Err(_) => gaps.timed_out = true,
        }
    }
    CollectedBucket { items, gaps }
}

async fn collect_subtype_items(
    client: &Arc<RustAnalyzerClient>,
    prepared: Prepared,
    timeout: std::time::Duration,
) -> CollectedBucket {
    let mut items = Vec::new();
    let mut gaps = prepared.gaps;
    for item in &prepared.items {
        match tokio::time::timeout(timeout, client.type_hierarchy_subtypes(item)).await {
            Ok(Ok(Value::Array(subs))) => items.extend(subs),
            Ok(Ok(_)) => {}
            Ok(Err(e)) => gaps.failed(&e),
            Err(_) => gaps.timed_out = true,
        }
    }
    CollectedBucket { items, gaps }
}

/// Wrap a timed `references`/`related_tests`-style result (Vec<Location>)
/// into the bucket shape.
fn bucket_from_locations(
    res: std::result::Result<Result<Value>, tokio::time::error::Elapsed>,
    sample_size: usize,
) -> Value {
    let Prepared { items, gaps } = Prepared::from(res);
    sample_to_bucket(items, sample_size, gaps)
}

fn bucket_from_collected(collected: CollectedBucket, sample_size: usize) -> Value {
    sample_to_bucket(collected.items, sample_size, collected.gaps)
}

fn sample_to_bucket(items: Vec<Value>, sample_size: usize, gaps: BucketGaps) -> Value {
    let total = items.len();
    let shown = total.min(sample_size);
    let sample: Vec<Value> = items.into_iter().take(sample_size).collect();
    let mut out = json!({ "items": sample, "total": total, "shown": shown });
    let fields = out.as_object_mut().expect("just constructed");
    if gaps.timed_out {
        fields.insert("timed_out".to_string(), json!(true));
    }
    if let Some(error) = gaps.error {
        fields.insert("error".to_string(), json!(error));
    }
    out
}

#[derive(Clone, Copy)]
enum CallDirection {
    Incoming,
    Outgoing,
}

/// Composite for `callHierarchy/{incoming,outgoing}Calls`. Drives
/// `prepareCallHierarchy` first, then fans out one call per prepared item
/// (typically 1; trait methods with multiple impls return more). Each
/// `fromRanges` entry is reshaped into a self-contained `{uri, range}` so
/// the snippet walker enriches every call site, not just the caller header.
async fn handle_call_hierarchy(
    server: &Arc<RustAnalyzerMCPServer>,
    args: Value,
    direction: CallDirection,
) -> Result<ToolResult> {
    let (line, ch) = params::position(&args)?;
    let snippet_opts = params::snippet_opts(&args);
    let file_path = params::file_path(&args)?;

    let ws = server.resolve_workspace(&args).await?;
    let uri = ws.open_document_if_needed(&file_path).await?;
    let client = ws.current_client().await?;
    ensure_index_ready(&client).await?;

    let prepared = client.prepare_call_hierarchy(&uri, line, ch).await?;
    let prepared_items: Vec<Value> = match prepared {
        Value::Array(items) => items,
        Value::Null => Vec::new(),
        // rust-analyzer should always return an array per spec; treat anything
        // else as empty so the LLM gets a stable shape.
        _ => Vec::new(),
    };

    let mut out_items: Vec<Value> = Vec::with_capacity(prepared_items.len());
    for item in prepared_items {
        let calls_raw = match direction {
            CallDirection::Incoming => client.call_hierarchy_incoming(&item).await?,
            CallDirection::Outgoing => client.call_hierarchy_outgoing(&item).await?,
        };
        let calls = reshape_call_hierarchy_calls(&item, calls_raw, direction);
        out_items.push(match direction {
            CallDirection::Incoming => json!({ "item": item, "incoming": calls }),
            CallDirection::Outgoing => json!({ "item": item, "outgoing": calls }),
        });
    }

    let total = out_items.len();
    let value = json!({ "items": out_items, "total": total });
    wrap(maybe_enrich_locations(value, snippet_opts))
}

/// Convert `{ from|to: Item, fromRanges: [Range] }` to
/// `{ from|to: Item, call_sites: [{uri, range}] }`.
///
/// For incoming calls each `fromRanges[i]` lives in `from.uri` (the caller's
/// file). For outgoing calls they live in the *current* item's file (the
/// place doing the calling), not in `to.uri`.
fn reshape_call_hierarchy_calls(
    current_item: &Value,
    calls: Value,
    direction: CallDirection,
) -> Value {
    let Value::Array(arr) = calls else {
        return json!([]);
    };
    let current_uri = current_item.get("uri").and_then(Value::as_str);
    let reshaped: Vec<Value> = arr
        .into_iter()
        .filter_map(|entry| {
            let mut obj = entry.as_object()?.clone();
            let ranges = obj.remove("fromRanges").unwrap_or(Value::Null);
            let site_uri = match direction {
                CallDirection::Incoming => obj
                    .get("from")
                    .and_then(|v| v.get("uri"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                CallDirection::Outgoing => current_uri.map(str::to_string),
            };
            let call_sites = match (site_uri, ranges) {
                (Some(u), Value::Array(rs)) => rs
                    .into_iter()
                    .map(|r| json!({ "uri": u, "range": r }))
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            };
            obj.insert("call_sites".to_string(), Value::Array(call_sites));
            Some(Value::Object(obj))
        })
        .collect();
    Value::Array(reshaped)
}

/// Composite for `typeHierarchy/{super,sub}types`. Drives
/// `prepareTypeHierarchy`, then fans out the requested directions per
/// prepared item.
async fn handle_type_hierarchy(
    server: &Arc<RustAnalyzerMCPServer>,
    args: Value,
) -> Result<ToolResult> {
    let (line, ch) = params::position(&args)?;
    let snippet_opts = params::snippet_opts(&args);
    let file_path = params::file_path(&args)?;
    let direction = args
        .get("direction")
        .and_then(|v| v.as_str())
        .unwrap_or("both");
    let (want_super, want_sub) = match direction {
        "supertypes" => (true, false),
        "subtypes" => (false, true),
        "both" => (true, true),
        other => {
            return Err(anyhow!(
                "Invalid direction: {other:?} (expected one of: supertypes, subtypes, both)"
            ))
        }
    };

    let ws = server.resolve_workspace(&args).await?;
    let uri = ws.open_document_if_needed(&file_path).await?;
    let client = ws.current_client().await?;
    ensure_index_ready(&client).await?;

    let prepared = client.prepare_type_hierarchy(&uri, line, ch).await?;
    let prepared_items: Vec<Value> = match prepared {
        Value::Array(items) => items,
        Value::Null => Vec::new(),
        _ => Vec::new(),
    };

    let mut out_items: Vec<Value> = Vec::with_capacity(prepared_items.len());
    for item in prepared_items {
        let (super_res, sub_res) = tokio::join!(
            async {
                if want_super {
                    Some(client.type_hierarchy_supertypes(&item).await)
                } else {
                    None
                }
            },
            async {
                if want_sub {
                    Some(client.type_hierarchy_subtypes(&item).await)
                } else {
                    None
                }
            },
        );
        let mut entry = serde_json::Map::new();
        entry.insert("item".to_string(), item);
        if let Some(res) = super_res {
            entry.insert("supertypes".to_string(), res?);
        }
        if let Some(res) = sub_res {
            entry.insert("subtypes".to_string(), res?);
        }
        out_items.push(Value::Object(entry));
    }

    let total = out_items.len();
    let value = json!({ "items": out_items, "total": total });
    wrap(maybe_enrich_locations(value, snippet_opts))
}

async fn handle_workspace_symbol(
    server: &Arc<RustAnalyzerMCPServer>,
    args: Value,
) -> Result<ToolResult> {
    let query = args["query"]
        .as_str()
        .ok_or_else(|| anyhow!("Missing query"))?;
    let verbose = params::verbose(&args);
    let cursor = parse_cursor(params::cursor(&args));
    let limit = resolve_limit(
        params::limit(&args),
        verbose,
        WORKSPACE_SYMBOL_DEFAULT_LIMIT,
    );
    let snippet_opts = params::snippet_opts(&args);
    let ws = server.resolve_workspace(&args).await?;
    let client = ws.ensure_client_started().await?;
    ensure_index_ready(&client).await?;
    let value = client.workspace_symbol(query).await?;
    let paginated = paginate_workspace_symbol(value, cursor, limit, verbose);
    wrap(maybe_enrich_locations(paginated, snippet_opts))
}

async fn handle_set_workspace(
    server: &Arc<RustAnalyzerMCPServer>,
    args: Value,
) -> Result<ToolResult> {
    let Some(workspace_path) = args["workspace_path"].as_str() else {
        return Err(anyhow!("Missing workspace_path"));
    };

    server
        .set_workspace_root(std::path::PathBuf::from(workspace_path))
        .await?;

    // Start the new default client automatically.
    let ws = server.default_workspace().await?;
    ws.ensure_client_started().await?;

    let new_root = ws.root_clone();

    Ok(ToolResult {
        content: vec![ContentItem::text(format!(
            "Workspace set to: {}",
            new_root.display()
        ))],
    })
}

async fn handle_diagnostics(
    server: &Arc<RustAnalyzerMCPServer>,
    args: Value,
) -> Result<ToolResult> {
    let file_path = params::file_path(&args)?;
    let ws = server.resolve_workspace(&args).await?;
    let uri = ws.open_document_if_needed(&file_path).await?;
    let client = ws.current_client().await?;

    let fresh = client.fresh_diagnostics(&uri).await?;
    let mut diagnostics = format_diagnostics(&file_path, &fresh.items);
    report_coverage(&mut diagnostics, fresh.coverage);
    wrap(diagnostics)
}

/// Says in the report itself how far it can be relied on. Unlike a lookup, a
/// diagnostics list is still worth having when it is incomplete — but only if
/// it cannot be mistaken for the whole of it, least of all when it is empty.
fn report_coverage(report: &mut Value, coverage: Coverage) {
    report["complete"] = json!(coverage.is_complete());
    if let Some(note) = coverage.note() {
        report["note"] = json!(note);
    }
}

async fn handle_workspace_diagnostics(
    server: &Arc<RustAnalyzerMCPServer>,
    args: Value,
) -> Result<ToolResult> {
    let verbose = params::verbose(&args);
    let cursor = parse_cursor(params::cursor(&args));
    let limit = resolve_limit(
        params::limit(&args),
        verbose,
        WORKSPACE_DIAGNOSTICS_DEFAULT_LIMIT,
    );
    let snippet_opts = params::snippet_opts(&args);
    let ws = server.resolve_workspace(&args).await?;
    let client = ws.ensure_client_started().await?;
    let fresh = client.fresh_workspace_diagnostics().await?;
    let workspace_root = ws.root_clone();
    let formatted = format_workspace_diagnostics(&workspace_root, &fresh.items);
    let paginated = paginate_workspace_diagnostics(formatted, cursor, limit, verbose);
    let mut enriched = match snippet_opts {
        Some(o) => enrich_workspace_diagnostics(paginated, o),
        None => paginated,
    };
    report_coverage(&mut enriched, fresh.coverage);
    wrap(enriched)
}

async fn handle_add_workspace(
    server: &Arc<RustAnalyzerMCPServer>,
    args: Value,
) -> Result<ToolResult> {
    let Some(path) = args["path"].as_str() else {
        return Err(anyhow!("Missing path"));
    };

    let ws = server.add_workspace(std::path::PathBuf::from(path)).await;
    // Start the client eagerly so the next tool call doesn't pay the boot cost.
    ws.ensure_client_started().await?;

    wrap(json!({
        "workspace_id": ws.id(),
        "root": ws.root_clone().display().to_string(),
    }))
}

async fn handle_remove_workspace(
    server: &Arc<RustAnalyzerMCPServer>,
    args: Value,
) -> Result<ToolResult> {
    let Some(id) = args["workspace_id"].as_str() else {
        return Err(anyhow!("Missing workspace_id"));
    };
    let removed = server.remove_workspace(id).await;
    if !removed {
        return Err(anyhow!("Unknown workspace_id: {}", id));
    }
    wrap(json!({ "removed": id }))
}

async fn handle_list_workspaces(
    server: &Arc<RustAnalyzerMCPServer>,
    _args: Value,
) -> Result<ToolResult> {
    let entries = server.list_workspaces().await;
    let default_id = entries.first().map(|e| e.id().to_string());
    let list: Vec<Value> = entries
        .iter()
        .map(|e| describe_workspace(e, default_id.as_deref()))
        .collect();
    wrap(json!({ "workspaces": list }))
}

fn describe_workspace(ws: &Arc<WorkspaceEntry>, default_id: Option<&str>) -> Value {
    json!({
        "workspace_id": ws.id(),
        "root": ws.root_clone().display().to_string(),
        "default": default_id == Some(ws.id()),
    })
}

#[derive(Serialize, Default, Clone, Copy)]
struct SeverityCounts {
    errors: u64,
    warnings: u64,
    information: u64,
    hints: u64,
}

impl SeverityCounts {
    fn count(&mut self, severity: u64) {
        match severity {
            1 => self.errors += 1,
            2 => self.warnings += 1,
            3 => self.information += 1,
            4 => self.hints += 1,
            _ => {}
        }
    }

    fn merge(&mut self, other: &Self) {
        self.errors += other.errors;
        self.warnings += other.warnings;
        self.information += other.information;
        self.hints += other.hints;
    }
}

#[derive(Serialize)]
struct FileDiagnostics<'a> {
    diagnostics: &'a Value,
    summary: SeverityCounts,
}

#[derive(Serialize)]
struct WorkspaceDiagnosticsSummary {
    total_files: u64,
    #[serde(flatten)]
    severity: TotalSeverity,
}

/// Wire-compatible flattened total fields (`total_errors`, `total_warnings`, …).
#[derive(Serialize, Default)]
struct TotalSeverity {
    total_errors: u64,
    total_warnings: u64,
    total_information: u64,
    total_hints: u64,
}

#[derive(Serialize)]
struct WorkspaceDiagnostics<'a> {
    workspace: String,
    files: BTreeMap<String, FileDiagnostics<'a>>,
    summary: WorkspaceDiagnosticsSummary,
}

fn format_workspace_diagnostics(workspace_root: &Path, result: &Value) -> Value {
    let workspace = workspace_root.display().to_string();

    if !result.is_object() {
        // Handle unexpected format. Items shape (`{ items: [...] }`) is the
        // pull-model fallback; everything else is "unknown".
        if let Some(items) = result.get("items") {
            return json!({
                "workspace": workspace,
                "diagnostics": items,
                "summary": {
                    "total_diagnostics": items.as_array().map(|a| a.len()).unwrap_or(0),
                    "by_severity": {}
                }
            });
        }

        return json!({
            "workspace": workspace,
            "diagnostics": result,
            "summary": { "note": "Unexpected response format from rust-analyzer" }
        });
    }

    // The expected shape: a map of `uri -> [diagnostic]`.
    let Some(obj) = result.as_object() else {
        return json!({
            "workspace": workspace,
            "files": {},
            "summary": WorkspaceDiagnosticsSummary {
                total_files: 0,
                severity: TotalSeverity::default(),
            }
        });
    };

    let mut files = BTreeMap::new();
    let mut totals = SeverityCounts::default();

    for (uri, diagnostics) in obj {
        let Some(diag_array) = diagnostics.as_array() else {
            continue;
        };
        if diag_array.is_empty() {
            continue;
        }

        let mut counts = SeverityCounts::default();
        for diag in diag_array {
            if let Some(severity) = diag.get("severity").and_then(|s| s.as_u64()) {
                counts.count(severity);
            }
        }
        totals.merge(&counts);
        files.insert(
            uri.clone(),
            FileDiagnostics {
                diagnostics,
                summary: counts,
            },
        );
    }

    let summary = WorkspaceDiagnosticsSummary {
        total_files: files.len() as u64,
        severity: TotalSeverity {
            total_errors: totals.errors,
            total_warnings: totals.warnings,
            total_information: totals.information,
            total_hints: totals.hints,
        },
    };

    serde_json::to_value(WorkspaceDiagnostics {
        workspace,
        files,
        summary,
    })
    .expect("WorkspaceDiagnostics always serializes to JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_directories_are_created_below_what_is_there() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();

        create_missing_dirs(&root, &root.join("src/deep/er")).unwrap();

        assert!(root.join("src/deep/er").is_dir());
    }

    #[test]
    fn no_directory_is_created_through_a_symlink_found_on_the_way() {
        let temp = tempfile::tempdir().unwrap();
        let temp = temp.path().canonicalize().unwrap();
        let (root, outside) = (temp.join("ws"), temp.join("outside"));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        // Where the path was settled this was no symlink, or it would have
        // been resolved; it became one afterwards.
        std::os::unix::fs::symlink(&outside, root.join("new")).unwrap();

        let refused = create_missing_dirs(&root, &root.join("new/deep/er"))
            .unwrap_err()
            .into_error();

        assert!(refused.to_string().contains("is a symlink"), "{refused}");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[test]
    fn a_file_where_a_directory_is_needed_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        std::fs::write(root.join("taken"), "").unwrap();

        let refused = create_missing_dirs(&root, &root.join("taken/below"))
            .unwrap_err()
            .into_error();

        assert!(
            refused.to_string().contains("is not a directory"),
            "{refused}"
        );
    }

    #[test]
    fn a_directory_outside_the_root_is_not_created() {
        let temp = tempfile::tempdir().unwrap();
        let temp = temp.path().canonicalize().unwrap();
        let root = temp.join("ws");
        std::fs::create_dir(&root).unwrap();

        assert!(create_missing_dirs(&root, &temp.join("elsewhere/below")).is_err());
        assert!(!temp.join("elsewhere").exists());
    }
}
