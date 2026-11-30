pub mod client;
pub mod server;

pub use client::{IpcClient, McpError};
pub use server::start_server;
