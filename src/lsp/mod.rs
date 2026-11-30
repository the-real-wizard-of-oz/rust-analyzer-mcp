mod checks;
pub(crate) mod client;
mod connection;
pub mod error;
mod handlers;

pub use checks::{Coverage, FreshDiagnostics};
pub use client::RustAnalyzerClient;
pub use error::LspError;
