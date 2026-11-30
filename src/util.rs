use std::path::PathBuf;

/// Best-effort path absolutization, see [`crate::uri::absolute`].
///
/// Used by both the LSP client (workspace root passed to rust-analyzer) and
/// the workspace registry — keep them in lockstep so a `set_workspace` and
/// the freshly-spawned client see the same path.
pub fn canonicalize_path(path: PathBuf) -> PathBuf {
    crate::uri::absolute(&path)
}
