# rust-analyzer MCP Server

This is a Model Context Protocol (MCP) server that provides integration with rust-analyzer, allowing
AI assistants to analyze Rust code, get hover information, find definitions, references, and more.
Written in Rust for optimal performance and native integration.

## Prerequisites

1. **rust-analyzer**: Make sure rust-analyzer is installed and available in your PATH
   ```bash
   # Install via rustup (recommended)
   rustup component add rust-analyzer
   
   # Or install directly
   cargo install rust-analyzer
   
   # Verify installation
   rust-analyzer --version
   ```

2. **Rust**: a current stable toolchain with Cargo (built and tested with 1.99)
3. **A Rust project**: The server works best with a valid Rust workspace (containing `Cargo.toml`)

## Why Rust?

This Rust implementation offers several advantages over alternative implementations:

- **Performance**: Native Rust binary with minimal overhead
- **Memory Safety**: No runtime errors from memory issues
- **Ecosystem Integration**: Perfect fit for Rust development workflows
- **Small Binary Size**: Optimized release builds with LTO
- **Concurrent Safety**: Tokio async runtime handles multiple requests efficiently
- **Native LSP Handling**: Direct integration with rust-analyzer's protocol

## Installation

This is a fork of [zeenix/rust-analyzer-mcp](https://github.com/zeenix/rust-analyzer-mcp). The
`rust-analyzer-mcp` package on crates.io is that original project, a different code base with
other tools, so `cargo install rust-analyzer-mcp` does not install what this document describes.

### With cargo, from this repository

```bash
cargo install --locked --git https://github.com/the-real-wizard-of-oz/rust-analyzer-mcp --branch better-mcp-series rust-analyzer-mcp
```

Pass `--rev <commit>` instead of `--branch` to pin a revision. The binary is installed to your
Cargo bin directory (usually `~/.cargo/bin/rust-analyzer-mcp`); `rust-analyzer-mcp --version`
prints the version it was built from.

### From Source

1. Clone the repository:
   ```bash
   git clone https://github.com/the-real-wizard-of-oz/rust-analyzer-mcp.git
   cd rust-analyzer-mcp
   git switch better-mcp-series
   ```

2. Build the project:
   ```bash
   cargo build --release
   ```

3. The binary will be available at `target/release/rust-analyzer-mcp`

## Configuration

### Claude Code Configuration

Add an MCP server configuration to one of these locations:

**Option 1: Project-specific** (`.mcp.json` in your Rust project root):
```json
{
  "mcpServers": {
    "rust-analyzer": {
      "command": "rust-analyzer-mcp"
    }
  }
}
```

**Option 2: User-wide** (`~/.claude.json` or `~/.claude/settings.json`):
```json
{
  "mcpServers": {
    "rust-analyzer": {
      "command": "rust-analyzer-mcp"
    }
  }
}
```

**Note:** If you installed with `cargo install`, the command will be in your PATH. If you built
from source, use the full path to the binary. You can also configure servers using Claude Code's
CLI wizard too.

### Command Line and rust-analyzer Settings

```
rust-analyzer-mcp [OPTIONS] [--] [WORKSPACE]
```

`WORKSPACE` is the workspace root and defaults to the current directory. An option the server
does not know, or a second workspace, is an error (exit status 2); nothing is taken for a path
by accident. Write `--` before a path that starts with a dash. A value is never taken from the
next option either: `--features --all-features` is an error. What follows an option as its
value must not start with a dash; where it has to, write it after an `=` (`--features=-x`).
`--config KEY=-1` needs no such care, since what follows the option there is `KEY=-1`. An
option that takes no value refuses one (`--all-features=false`).

| Option | Meaning |
|---|---|
| `--features <LIST>` | Cargo features to analyse and check with, comma- or space-separated; may be repeated. Code behind a feature that is not enabled is not part of the crate for rust-analyzer; a hover there answers nothing. |
| `--all-features` | Every cargo feature. Cannot be combined with the two other feature options. |
| `--no-default-features` | Leave the manifest's default features out. |
| `--config <KEY=VALUE>` | Set any rust-analyzer setting by its dotted name, as in rust-analyzer's own documentation; the `rust-analyzer.` prefix an editor's settings file puts in front may be left on or off. `VALUE` is read as JSON, or taken for a string if it is not JSON. May be repeated; a later one wins over an earlier one, and over the feature options. |
| `-V`, `--version` | Print the version and exit. |
| `-h`, `--help` | Print help and exit. |

The settings are sent to rust-analyzer when it starts and again whenever it asks for its
configuration. They belong to the server process, not to one workspace: every workspace it
analyses runs with them, including those added with `rust_analyzer_add_workspace` and those
restored from the persisted list. rust-analyzer says nothing about a setting it does not
recognise; with `RUST_LOG=rust_analyzer_mcp=info` the server logs the settings it sends.

Without options the server asks for build scripts, proc macros, experimental diagnostics and
`cargo check` over all targets. rust-analyzer runs that check once the workspace is loaded and
whenever a diagnostics call asks for it; the server never tells it that a file was saved.

Example: a large workspace where a check should cover only the package of the file a
diagnostics call asks about, and test code behind an `integration` feature should be analysed:

```json
{
  "mcpServers": {
    "rust-analyzer": {
      "command": "rust-analyzer-mcp",
      "args": ["--config", "check.workspace=false", "--features", "integration"]
    }
  }
}
```

### Workspace Persistence

When `rust_analyzer_add_workspace` registers a new workspace, the root path is mirrored to
`workspaces.json` so the next server boot replays it automatically. The state directory is
chosen in this order:

1. `$RUST_ANALYZER_MCP_STATE_DIR` if set (empty value disables persistence entirely).
2. `$XDG_STATE_HOME/rust-analyzer-mcp/` if `XDG_STATE_HOME` is set.
3. `$HOME/.local/state/rust-analyzer-mcp/` otherwise.

If the MCP host (Claude Code, Claude Desktop, etc.) spawns the server with a sanitized
environment that drops `HOME` / `XDG_STATE_HOME`, persistence silently no-ops — verify by
running `add_workspace` once and checking that `workspaces.json` exists in the chosen
directory. Set `RUST_ANALYZER_MCP_STATE_DIR` explicitly in the host config if your spawn
environment doesn't preserve `HOME`.

### Start-up and Timeouts

rust-analyzer is started on the first tool call and then loads the workspace. While it
loads, it answers from whatever it has: `null` for a hover, an empty list for references or
a symbol search — the same answers it gives for code that nothing refers to. So every tool
that needs the index waits for the load to finish, and reports
`rust-analyzer is still loading the workspace` as an error if it does not finish in time,
rather than passing such an answer on. The wait applies again whenever rust-analyzer goes
back to loading, for instance after a `Cargo.toml` change.

- Tools that answer from one file alone are never held up: `symbols` and `syntax_tree`.
  They are what is left to ask while a large workspace loads. `format` is not among them:
  asked during the load, rust-analyzer can answer "nothing to change" for a file that does
  need formatting.
- `diagnostics` and `workspace_diagnostics` wait, then report what there is, marked
  `"complete": false` with a `note` that says why.
- `rename` and `move_file` produce edits; they refuse during a load even when the wait is
  turned off.

On a large workspace the first `workspace_symbol` (or a tool built on it) after the load
builds the symbol index, which alone can take longer than half a minute; later calls answer
in milliseconds.

| Variable | Default | Meaning |
|---|---|---|
| `RUST_ANALYZER_MCP_REQUEST_TIMEOUT_SECS` | `120` | Longest one request to rust-analyzer may take, the times it is asked again after "content modified" included. A request that runs out of time is cancelled in rust-analyzer. Also the longest a diagnostics call waits for its cargo check, the wait for the checks of the callers before it included; with the wait for the workspace to load before that and rust-analyzer's own analysis asked for after it, one diagnostics call can take up to the load wait plus twice this while rust-analyzer is running. A call that has to start or restart rust-analyzer first waits for that on top. |
| `RUST_ANALYZER_MCP_WORKSPACE_LOAD_WAIT_SECS` | `120` | Longest a tool call waits for the workspace to load. `0` turns the wait off: tools answer from whatever is loaded. |

Both are whole seconds and capped at one week. Shutting a rust-analyzer down on
`set_workspace` or `remove_workspace` has its own limit: it gets 5 seconds to answer before
the process is killed.

Writing a message to rust-analyzer has no limit of its own. rust-analyzer takes nothing in
during a long turn of its main loop, so a write that waits is no sign of a dead process, and
the call waits with it. Two things do not wait: telling rust-analyzer to stop working on a
request that timed out or was cancelled is given one second, and a shutdown reaches the kill
after its 5 seconds whatever could be written.

### Claude Desktop Configuration

Add this to your Claude Desktop configuration (`claude_desktop_config.json`):

```json
{
  "mcpServers": {
    "rust-analyzer": {
      "command": "rust-analyzer-mcp"
    }
  }
}
```

**Note:** If installed with `cargo install`, the command will be in your PATH. For Claude Desktop, you
may want to specify a `cwd` parameter if you want to analyze a specific project by default.

### Other MCP Clients

For other MCP clients, run the server with:
```bash
./target/release/rust-analyzer-mcp
```

Or during development:
```bash
cargo run
```

The server communicates via stdio and follows the MCP protocol.

## Available Tools

The server exposes **36 tools**, grouped below. Every tool is prefixed `rust_analyzer_`.
All tools that take `line`/`character` use **0-based** coordinates per LSP — if you copy a line
number from a 1-based source (editor, `Read`-style file viewer, `grep -n`), subtract 1. Tools
that emit locations (definition, references, etc.) come pre-enriched with surrounding source
snippets by default; pass `include_snippets: false` to skip the read.

In a multi-workspace setup every tool accepts an optional `workspace_id` argument
(see [Workspace Management](#workspace-management) below).

Wherever a tool takes a file path it accepts a path relative to the workspace root, an absolute
path, or a `file:` URI, which is how tool results name files. A `file:` URI that names no local
path (one with a host other than `localhost`) is refused.

### Diagnostics & hover

- **`diagnostics`** — Per-file diagnostics of the file as it is on disk now: the call makes
  rust-analyzer run its cargo check, waits for it, and reports the compiler's diagnostics
  together with rust-analyzer's own. Each item carries the LSP fields plus rust-analyzer's
  extensions: `data.rendered` (cargo-formatted error block with ASCII pointers, read this first
  when fixing a bug), `codeDescription.href` (link to the error-index doc), and `tags` (e.g.
  `[1]` for unused code).
- **`workspace_diagnostics`** — The same for the whole workspace: every file the check had
  something to say about, opened or not. Files paginated (default 50 per page); `summary`
  totals always cover the full workspace.

Both answers carry `complete`. It is `false`, with a `note` saying why, when the report may be
missing something: the workspace was still loading, the cargo check had not finished within the
request timeout, rust-analyzer never started it, cargo checks are turned off, or the code was
seen to change while the check ran. For `diagnostics` that is the file asked about changing or
going away; other files changing, as they do while another caller is at work, are not held
against it. For `workspace_diagnostics` it is any file. An empty list with `"complete": false`
does not mean the code compiles; ask again.

What the check costs is rust-analyzer's `check.*` settings' to decide, and on a large workspace
worth deciding (see [Command Line and rust-analyzer Settings](#command-line-and-rust-analyzer-settings)):

- The check is `cargo check` run by rust-analyzer in the workspace's own target directory. It
  takes cargo's build lock, so it waits for a build that is running there and a build started
  meanwhile waits for it. `--config cargo.targetDir=true` gives rust-analyzer a directory of
  its own, at the price of a second set of build artifacts.
- By default it covers everything: a `diagnostics` call has every workspace rust-analyzer
  holds checked, whatever the file asked about, and that one check also serves the callers
  that were waiting for other files. `--config check.workspace=false` narrows a `diagnostics`
  call to the package of the file asked about. rust-analyzer then checks one package at a
  time and has no check of the whole workspace to offer, so `workspace_diagnostics` runs
  none: it reports what the checks of single packages said so far, with `"complete": false`.
- `--config checkOnSave=false` turns cargo checks off altogether. No check is asked for then;
  the answers hold only what rust-analyzer works out itself, with `"complete": false` and a
  `note` that says so.
- Opening a file starts no check. Only a diagnostics call asks for one, besides the check
  rust-analyzer runs by itself once the workspace is loaded.
- Callers that arrive while a check is under way wait for it instead of restarting it; one
  more check follows only for those whose code it may not have seen. A caller's time runs
  from its arrival, not from its turn: behind a check that outlasts it, it answers
  `"complete": false` when its own time is up, and leaves the check running for those after
  it.
- A check counts as over 0.3 s after it was last seen to end, and no sooner than 0.5 s after
  rust-analyzer was last given a reason to start one. rust-analyzer ends a running check
  whenever it has a reason for a new one and begins that a moment later, and only the pause
  tells the two apart. Every diagnostics call therefore takes at least half a second.
  `"complete": true` rests on rust-analyzer reacting within those windows (it took 63 to
  65 ms between such an end and the following beginning on an idle machine); the assumptions
  and what each costs when it fails are listed at the top of `src/lsp/checks.rs`.
- **`hover`** — Hover documentation/type info. Markdown capped at ~5 KB by default,
  `verbose=true` removes the cap.
- **`inlay_hints`** — Inferred-type and parameter-name hints for a range.

### Navigation

- **`definition`** — Go to definition.
- **`references`** — All references to a symbol.
- **`type_definition`** — Jump to the *type* of a binding (`let x: Foo` → `Foo`).
- **`implementation`** — Locate `impl` blocks for a trait or item.
- **`parent_module`** — `Location`s of the `mod foo;` declarations that pull in the current
  file/module (often returns multiple for lib + bin crates).

### Search & discovery

- **`workspace_symbol`** — Fuzzy name search across the workspace. Output:
  `{ symbols, total, returned, next_cursor? }`. Default page size 100, cap 1000. Identical
  entries are deduplicated on `(name, containerName, location)`. It is for finding a
  symbol you can name, not for proving one absent or counting anything: the match is fuzzy,
  rust-analyzer answers with only its best-scoring matches (128 unless configured otherwise),
  and it searches its index, not the text of the files. `get_type_by_name` is built on it and
  shares these limits.
- **`symbols`** — Document symbols for a single file. By default flattens nested members to
  `child_count` and paginates the top-level list (default 100, cap 1000); `verbose=true` keeps
  full subtrees. Output: `{ symbols, total_top_level, returned, verbose, next_cursor? }`.
- **`get_type_by_name`** — Look up a type by name path without a position. Accepts
  `"Calculator"`, `"crate::auth::User"`, `"serde_json::Value"`. Returns up to 10 candidates plus
  a `primary` block (hover + type_definition) for the first match. A part of it that could not
  be answered is `null` and named in its `errors`; when the match's file could not be opened
  the block holds only `location` and `errors.open`.

### Composite tools (one-shot)

- **`explore_symbol`** — In a single round-trip: hover + definition + type_definition +
  parent_module + a sample of up to 5 references for the symbol at a position. Replaces the
  typical 4-5 follow-up tool calls. References sample wraps as `{ items, total, shown }`; if
  references take longer than 2 s, the rest still returns and `references_timed_out: true` is
  added. A part rust-analyzer failed to answer is `null` and named in `errors`.
- **`impact`** — Blast-radius estimate before a refactor. Aggregates four buckets:
  `references` (textual usages), `callers` (semantic incoming calls), `implementors` (trait
  subtypes), `tests` (related test items, each with ready-to-run `cargo_args`). Per-bucket 2 s
  timeout and 10-item sample; `total` reflects the full count. A bucket that ran out of time
  or whose request failed carries `timed_out: true` or `error`, and its `total` is then not a
  count.

### Hierarchy

- **`call_hierarchy_incoming`** — Every caller of the function at a position, with the actual
  call expressions inside each caller. Filters out comment/string noise that `references` would
  surface.
- **`call_hierarchy_outgoing`** — Every function called by the function at a position.
- **`type_hierarchy`** — Walk supertypes/subtypes. `direction` ∈ `"supertypes" | "subtypes" |
  "both"` (default `"both"`). Use this for trait introspection ("who implements this?") —
  `implementation` targets a specific impl block.

### Refactoring & edits

- **`rename`** — Rename a symbol; returns a `WorkspaceEdit` to apply, `null` when there is no
  symbol at the position, and fails with rust-analyzer's reason when it refuses the rename.
  Renaming a module also returns the rename of its file, after the text edits that go with it.
- **`prepare_rename`** — Check whether a symbol is renameable; returns the renameable range,
  or `null` when there is no symbol at the position.
- **`code_actions`** — Available quick fixes/refactorings for a range. rust-analyzer's own are
  always on offer; the quick fixes that come with the compiler's diagnostics are on offer for
  a file after a `diagnostics` call on it.
- **`move_file`** — Move a file or directory inside the workspace; rust-analyzer computes the
  `WorkspaceEdit` (fixing up `mod`-decls and `use`-imports), the server applies it on disk and
  then physically renames the file. Both paths must lie inside the workspace once symlinks and
  `..` are resolved; a destination in a directory that does not exist yet is created there.
  A source that is a symlink is moved as the link it is; what it points to stays where it is
  and has to lie inside the workspace too, and a link to a relative path is refused when the
  move takes it to another directory, from where it would point somewhere else. The workspace
  root cannot be moved, nor anything into itself. The edits of every file are worked out
  before any file is written: if one of them is refused (ranges that overlap, a position the
  file does not have, a file outside the workspace), nothing is written and nothing is moved.
  If a later step fails (an edited file cannot be written, the rename is refused), the files
  already written are put back and the directories created for the move are removed; the
  error says "Nothing was changed", or names what could not be put back. An edited file is
  replaced whole, not written into; a file marked read-only is not edited, and the move fails.
  A replaced file keeps its mode but not its owner or extended attributes. rust-analyzer works out edits only for a rename within
  one directory: a move into another directory is carried out without any, and the result
  then carries a `note` saying that no reference was updated. Moves run one at a time, and
  where both paths lie is settled again right before anything is written, so that one move
  cannot redirect another that is waiting for rust-analyzer. That holds against this
  server's own calls; another process rearranging the workspace during a move is not guarded
  against.
- **`format`** — `rustfmt` via rust-analyzer; returns text edits to apply, or `null` when
  nothing changes. Nothing is written to disk.

### Runnables (test/bench/run/build/clippy)

- **`runnables`** — Reshaped runnable list for a file (or single position). Each entry has
  `kind`, `label`, optional `fq_name`, `cargo_args` (flat argv), `location`, and
  `can_run_via_mcp`. Pass `cargo_args` straight into `run_runnable`.
- **`run_runnable`** — Execute the `cargo_args` from `runnables` inside the workspace root.
  **Disabled by default** — set `RUST_ANALYZER_MCP_ALLOW_RUN=1` in the host environment to
  enable. Allowed subcommands: `test`, `bench`, `run`, `build`, `check`, `clippy`, `doc`,
  `nextest`. Stdout/stderr each capped at 5 KiB; default timeout 60 s, hard cap 600 s.
  Cancelling the MCP request kills the cargo subprocess (`kill_on_drop`).
- **`related_tests`** — Tests that exercise the function/item at a position.

### Compiler internals (debug / introspection)

- **`expand_macro`** — Expand the macro invocation at a position to its source.
- **`syntax_tree`** — rust-analyzer's parsed syntax tree, whole-file or for a range.
- **`view_hir`** — High-level IR for the function at a position.
- **`view_mir`** — Mid-level IR for the function at a position.

### Other

- **`completion`** — Code completion. Items sorted by `sortText`, capped at 50 by default;
  `verbose=true` removes the cap, `limit=N` overrides.
- **`signature_help`** — Parameter info for a function call at a position.
- **`open_docs`** — Resolve the docs.rs / local-docs URL for the symbol at a position.

### Workspace management

The server holds a registry of workspaces; the first one registered is the default. Every
non-management tool accepts an optional `workspace_id` to target a specific workspace; if
omitted the default is used.

- **`add_workspace`** — Register an additional workspace. Returns `{ workspace_id, root }`.
  Roots are mirrored to `workspaces.json` for replay on the next server boot
  (see [Workspace Persistence](#workspace-persistence)).
- **`list_workspaces`** — Every registered workspace with `id`, `root`, `default` flag.
- **`remove_workspace`** — Unregister and shut down a workspace's rust-analyzer subprocess.
- **`set_workspace`** — Replace the default workspace's root in place (legacy single-workspace
  flow). Prefer `add_workspace` + explicit `workspace_id` for multi-workspace setups.

## Resources

The server exposes three MCP resource URIs for cheap, no-LSP discovery:

- **`workspace://files`** — Recursive file tree of the default workspace root, with size and
  type per entry. Cheap (no rust-analyzer round-trip).
- **`workspace://crates`** — Cargo workspace overview from `cargo metadata`: package list with
  manifest paths and dependency summaries.
- **`workspace://crate/<name>/Cargo.toml`** — Per-crate manifest content. The crate name is
  resolved through `cargo metadata`, which blocks path-traversal — paths outside the workspace
  return an error.

In a multi-workspace setup the resource list also advertises per-workspace variants:
`workspace://<workspace_id>/files`, `workspace://<workspace_id>/crates`, etc. The default
workspace keeps the un-prefixed form for backwards compatibility.

## Operational features

- **Concurrency.** Tool calls run in parallel; an in-flight tracker maps MCP request IDs to
  rust-analyzer request IDs. MCP-side `notifications/cancelled` aborts the tool future *and*
  forwards `$/cancelRequest` to rust-analyzer, freeing the index for other queries. A request
  that runs out of time is cancelled in rust-analyzer the same way.
- **Misses versus refusals.** `null` (or an empty list) from a lookup tool means rust-analyzer
  found nothing at that position. Everything that is no statement about the code fails the
  call instead: a request rust-analyzer abandoned because the code changed underneath it
  (asked again up to three times first), cancelled, failed or panicked on, and a workspace
  that is still loading. `rename` and `prepare_rename` fail with rust-analyzer's reason when
  it refuses (an invalid new name, a symbol that cannot be renamed) and return `null` only
  when there is no symbol at the position.
- **Subprocess auto-restart.** If rust-analyzer crashes mid-session the server detects the
  exit and, on the next tool call, starts a new one and repeats the handshake; documents are
  opened again as tools ask for them, and the workspace loads anew. After three restarts
  within a minute further calls fail instead. A call that rust-analyzer's exit cost its answer
  fails with `rust-analyzer process exited`, followed by the exit status, the panic message if
  it reported one, and the last lines it wrote to stderr — also when it cannot be started at
  all. Its stderr goes to the server's log at `info` level.
- **External-edit sync.** When a tool is called for a file that has changed on disk (e.g.
  edited via the host's filesystem tools), the server forwards `textDocument/didChange` so
  rust-analyzer sees the new content. `diagnostics` and `workspace_diagnostics` go further and
  have the code checked as it is at the time of the call; see the Diagnostics section.
- **Snippet enrichment.** Every location-emitting tool (definition, references, hierarchy,
  composites, …) attaches a `snippet` field with a few lines of surrounding source so a
  follow-up file read isn't needed. Disable per-call with `include_snippets: false`; control
  context size with `snippet_context_lines` (default 2).
- **Token-cost guardrails.** Hover, completion, workspace_symbol, workspace_diagnostics, and
  symbols all paginate or truncate by default to stay under the MCP host's response cap.
  `verbose=true` removes the per-tool default cap (still respects a 1000-item absolute cap);
  explicit `limit` and `cursor` are accepted.
- **Cargo-metadata cache.** Each workspace caches `cargo metadata` for 30 s, keyed on the
  mtimes of `Cargo.toml` and `Cargo.lock`; manual invalidation on `set_workspace` and
  shutdown. Resource reads (`workspace://crates`, per-crate manifests) hit this cache.
- **Test daemon.** The integration tests share one daemon per project type, which runs the
  server binary of its own build profile. Its socket is named after the workspace and that
  binary (path, modification time, size), so a rebuild is tested against a daemon running the
  new build, never against one left over from the previous run.

## Usage Examples

Here are some example prompts you can use with Claude when this MCP server is configured:

1. **Code Analysis:**
   ```
   Can you analyze the main function in src/main.rs and tell me what it does? 
   Use the rust analyzer tools to get hover information and symbols.
   ```

2. **Finding Definitions:**
   ```
   I'm looking at a function call on line 25 of src/lib.rs at character position 10. 
   Can you find its definition using rust-analyzer?
   ```

3. **Code Completion:**
   ```
   I'm writing code at line 15, character 8 in src/main.rs. 
   What completion suggestions are available?
   ```

4. **Refactoring Help:**
   ```
   What code actions are available for the code between line 10-15 in src/utils.rs?
   ```

5. **Error Checking:**
   ```
   Can you get the diagnostics for src/main.rs and tell me about any errors or warnings?
   ```

6. **Workspace Analysis:**
   ```
   Show me all the diagnostics across the entire workspace using rust-analyzer.
   ```

## Project Structure

```
rust-analyzer-mcp/
├── src/
│   ├── main.rs              # Binary entry point
│   ├── cli.rs               # command-line options
│   ├── settings.rs          # rust-analyzer settings built from the command line
│   ├── config.rs            # timeouts and limits, with their environment variables
│   ├── uri.rs               # paths <-> file: URIs
│   ├── position.rs          # LSP positions (UTF-16 columns) -> byte offsets
│   ├── lsp/                 # rust-analyzer subprocess + LSP client
│   │   ├── client.rs        # capabilities, initialize handshake, didOpen/didChange, requests
│   │   ├── connection.rs    # reader tasks, pending requests, process monitor
│   │   ├── checks.rs        # cargo checks on behalf of diagnostics calls
│   │   ├── error.rs         # LSP errors and which of them mean "nothing here"
│   │   └── handlers.rs      # one thin wrapper per LSP method
│   ├── mcp/                 # MCP server logic
│   │   ├── server.rs        # request dispatch, in-flight tracker, cancellation
│   │   ├── handlers.rs      # tool handlers (one match-arm per tool)
│   │   ├── tools.rs         # tool/schema definitions exposed to MCP
│   │   ├── workspace.rs     # multi-workspace registry, per-ws subprocess
│   │   ├── persistence.rs   # workspaces.json mirror for cross-restart replay
│   │   ├── resources.rs     # workspace:// resource implementations
│   │   ├── snippets.rs      # location → source-snippet enrichment
│   │   ├── truncate.rs      # response shaping (pagination, dedup, hover/completion caps)
│   │   ├── runnables.rs     # runnable reshape + run_runnable subprocess
│   │   └── workspace_edit.rs # WorkspaceEdit application for move_file/rename
│   ├── diagnostics/         # diagnostics formatting (raw RA → MCP shape)
│   └── protocol/            # MCP/JSON-RPC types
├── tests/
│   ├── integration/         # end-to-end MCP server tests
│   ├── stress/              # concurrency and rapid-fire tests
│   ├── unit/                # protocol tests
│   └── property/            # property-based fuzzing
├── test-support/            # IPC test daemon + MCPTestClient helper
├── Cargo.toml
└── README.md
```

## Development

To run in development mode:
```bash
cargo run
```

To build for release:
```bash
cargo build --release
```

To run tests:
```bash
cargo test
```

To check code without building:
```bash
cargo check
```

For verbose logging during development:
```bash
RUST_LOG=debug cargo run
```

To run with release optimizations in dev:
```bash
cargo run --release
```

## Troubleshooting

### rust-analyzer not found
- Ensure rust-analyzer is in your PATH: `which rust-analyzer`
- Try reinstalling: `rustup component add rust-analyzer`

### Connection errors
- Make sure you're running the server in a valid Rust workspace (with Cargo.toml)
- Check that the file paths are correct and relative to the workspace root

### Permission issues
- Make sure the server has read access to your Rust files
- Check that rust-analyzer has permission to analyze your project

### LSP communication issues
- The server handles LSP protocol automatically
- Check console output for any rust-analyzer errors (use `RUST_LOG=debug` for verbose logging)
- Ensure your Rust project compiles successfully

### Build issues
- Make sure you have a current stable Rust installed: `rustc --version`
- Try `cargo clean` and rebuild if you encounter dependency issues

### Performance
- rust-analyzer may take time to initially index large projects
- Subsequent requests should be much faster
- Consider excluding large target/ directories if needed

### External edits

rust-analyzer keeps every file an LSP client opens as an in-memory overlay and deliberately
ignores its own file-watcher events for it — the client is assumed to own that buffer. An MCP
tool call owns nothing: every edit lands on disk, from the Edit tool, another editor, or a git
checkout. So before dispatching a tool call the server compares each open document's mtime
against disk and pushes a `didChange` for anything that moved (and a `didClose` for anything
that vanished). Cost in the steady state is one `stat` per open document.

Two consequences worth knowing:

- A file the server has **already touched** is always answered from current disk content — this
  holds for workspace-wide tools and for cross-file resolution, not just for the file named in
  the request.
- A file the server has **never opened** is left to rust-analyzer's own watcher, which picks such
  changes up promptly: a function added to a never-opened file shows up in `workspace_symbol`
  right away.

Detection relies on mtime changing. On filesystems with coarse (1-second) timestamp granularity
an edit made within the same tick as the previous sync can be missed.

One caveat that is **not** about file syncing, but is easy to mistake for it: after a file
changes on disk, reference-style queries (`references`, and the tools built on it) keep
returning the pre-edit answer for roughly 5 seconds. That delay is internal to rust-analyzer —
no protocol traffic happens during it, and the VFS is demonstrably already current, since
`workspace_symbol` sees the change immediately. It cannot be shortened from the client side:
sending `workspace/didChangeWatchedFiles` for the path makes no difference (measured: 5.01s
either way). If you need a certain answer right after an edit, `cargo check` remains the
ground truth.

## Contributing

The 36-tool surface covers the LSP standards plus rust-analyzer's specials, server-side
composites (`explore_symbol`, `impact`, `get_type_by_name`, `move_file`), and a multi-workspace
registry. Contributions welcome for:

- Finding out where rust-analyzer's ~5s lag on reference-style queries after an on-disk edit
  comes from, and whether a client can influence it at all. A `notify`-based watcher sending
  `workspace/didChangeWatchedFiles` was tried and made no measurable difference — see
  [External edits](#external-edits) before reaching for that again.
- A null-result hint for position tools when the position points at whitespace/a keyword
  rather than an identifier.
- More configuration knobs (snippet context lines per workspace, additional `cargo` subcommand
  whitelist entries) via CLI args or a config file.
- Property-based and stress tests for the new composite tools.
- Better triage of crash recovery (after a restart the workspace loads anew and every
  document is opened again only when a tool next asks for it).

### Development Guidelines

- Use `cargo fmt` for consistent formatting
- Run `cargo clippy` for linting
- Add tests for new functionality  
- Update documentation for new tools
- Follow Rust async best practices with Tokio

## License

This project is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.

