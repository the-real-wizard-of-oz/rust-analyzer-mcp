use anyhow::Result;
use std::{process::ExitCode, sync::Arc};

use rust_analyzer_mcp::{
    cli::{self, Action, USAGE},
    settings::Settings,
    RustAnalyzerMCPServer,
};
use tracing_subscriber::{fmt, EnvFilter};

fn main() -> Result<ExitCode> {
    // The command line is settled before anything is started: an option that only prints must
    // not leave a server behind, and a mistyped one must not be taken for a workspace path.
    // `args_os()` rather than `args()`, so a workspace path that is not valid UTF-8 is passed
    // through instead of panicking.
    let (workspace, settings) = match cli::parse(std::env::args_os().skip(1)) {
        Ok(Action::Help) => {
            print!("{USAGE}");
            return Ok(ExitCode::SUCCESS);
        }
        Ok(Action::Version) => {
            println!("rust-analyzer-mcp {}", env!("CARGO_PKG_VERSION"));
            return Ok(ExitCode::SUCCESS);
        }
        Ok(Action::Serve {
            workspace,
            settings,
        }) => (workspace, settings),
        Err(e) => {
            // Stderr only: stdout is the MCP channel.
            eprintln!("rust-analyzer-mcp: {e}\nTry 'rust-analyzer-mcp --help'.");
            return Ok(ExitCode::from(2));
        }
    };

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(serve(workspace, settings))
}

async fn serve(workspace: Option<std::path::PathBuf>, settings: Settings) -> Result<ExitCode> {
    // Default to `warn` so routine startup/shutdown INFO doesn't pollute the
    // MCP client's stderr-as-error log channel. Set `RUST_LOG=info` (or
    // `debug`) to opt into verbose logging.
    fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let workspace_path = workspace
        .unwrap_or_else(|| std::env::current_dir().expect("Failed to get current directory"));

    let server = Arc::new(RustAnalyzerMCPServer::with_workspace_and_settings(
        workspace_path,
        &settings,
    ));
    server.run().await?;

    // `run()` has already torn down LSP subprocesses. We can't return normally
    // here because `tokio::io::stdin()` is backed by a blocking thread that
    // sits in a `read(2)` syscall on a pipe the parent hasn't closed; the
    // tokio runtime's `Drop` would block forever waiting for it to finish.
    // Exiting explicitly avoids that hang and lets us return SIGINT-cleanly
    // inside the MCP client's ~100ms grace window.
    std::process::exit(0);
}
