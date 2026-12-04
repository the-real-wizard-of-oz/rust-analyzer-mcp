//! Server-side application of LSP `WorkspaceEdit`s.
//!
//! Used by `move_file` to materialize the import/mod-decl fixes that
//! `workspace/willRenameFiles` returns. Reads each affected file and applies its
//! `TextEdit`s from the end of the file to its start (so earlier edits stay
//! position-stable). The files are written back only once the edits of every
//! one of them were worked out, so a refused edit leaves all of them as they were;
//! each is written by replacing it whole, and a write that fails puts back the
//! ones written before it.
//!
//! Two safety constraints:
//! - Every edit URI must resolve to a path inside `workspace_root` — guards against an upstream
//!   that returns edits for files outside the project.
//! - An edit must point into the file as it is on disk. A position on a line the file does not
//!   have means the edit was worked out from other content, so it is refused rather than moved to
//!   the nearest place that exists.
//!
//! Columns are UTF-16 code units, as the LSP counts them; see [`crate::position`].

use anyhow::{anyhow, Result};
use serde_json::Value;
use std::path::Path;

use crate::{lsp::RustAnalyzerClient, position::byte_offset};

#[derive(Debug, Default, serde::Serialize)]
pub(super) struct ApplyReport {
    /// Per-file summary entries, in the order they were applied.
    pub files: Vec<FileApplyEntry>,
    pub total_edits: usize,
}

#[derive(Debug, serde::Serialize)]
pub(super) struct FileApplyEntry {
    pub uri: String,
    pub edits_applied: usize,
}

/// The edits of a `WorkspaceEdit` worked out against the files as they are on
/// disk, with nothing written yet.
pub(super) struct PlannedEdit {
    files: Vec<PlannedFile>,
    pub report: ApplyReport,
}

struct PlannedFile {
    path: std::path::PathBuf,
    original: String,
    updated: String,
}

/// Work out a `WorkspaceEdit` value (as returned by an LSP server) for every
/// file it names. Edits are taken from `documentChanges` (preferred) or
/// `changes` (fallback). Other `documentChanges` kinds
/// (`CreateFile`/`RenameFile`/`DeleteFile`) are ignored — `move_file` does the
/// physical rename itself.
///
/// Nothing is written here: an edit that is refused must not leave the files
/// before it rewritten, half a change that fits neither the old place of the
/// moved file nor the new one.
pub(super) fn plan_workspace_edit(edit: &Value, workspace_root: &Path) -> Result<PlannedEdit> {
    let canonical_root = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());

    let ops = collect_edits(edit);
    let mut report = ApplyReport::default();
    let mut files: Vec<PlannedFile> = Vec::new();

    for op in ops {
        let path = crate::uri::uri_to_path(&op.uri)
            .ok_or_else(|| anyhow!("WorkspaceEdit URI is not a file:// URI: {}", op.uri))?;
        let canonical_path = path.canonicalize().unwrap_or_else(|_| path.clone());
        if !canonical_path.starts_with(&canonical_root) {
            return Err(anyhow!(
                "Refusing to apply edit outside workspace: {}",
                op.uri
            ));
        }

        // A file listed a second time is edited as the first entry leaves it.
        match files.iter_mut().find(|file| file.path == canonical_path) {
            Some(file) => file.updated = apply_workspace_edit_str(&file.updated, &op.edits)?,
            None => {
                let original = std::fs::read_to_string(&canonical_path)
                    .map_err(|e| anyhow!("Failed to read {}: {}", canonical_path.display(), e))?;
                let updated = apply_workspace_edit_str(&original, &op.edits)?;
                files.push(PlannedFile {
                    path: canonical_path,
                    original,
                    updated,
                });
            }
        }
        report.total_edits += op.edits.len();
        report.files.push(FileApplyEntry {
            uri: op.uri,
            edits_applied: op.edits.len(),
        });
    }

    Ok(PlannedEdit { files, report })
}

impl PlannedEdit {
    /// Write every file the edits change. When one of them cannot be written,
    /// the ones written before it are put back, so that either all of them hold
    /// the edited text afterwards or none does.
    pub(super) fn write(&self) -> std::result::Result<(), Undone> {
        for (written, file) in self.files.iter().enumerate() {
            if file.updated == file.original {
                continue;
            }
            if let Err(e) = replace_file(&file.path, &file.updated) {
                return Err(Undone {
                    failure: anyhow!("Failed to write {}: {}", file.path.display(), e),
                    left: self.put_back(&self.files[..written]),
                });
            }
        }
        Ok(())
    }

    /// Put every file back as it was before [`Self::write`]. Returns what could
    /// not be put back, one sentence per file.
    pub(super) fn undo(&self) -> Vec<String> {
        self.put_back(&self.files)
    }

    fn put_back(&self, files: &[PlannedFile]) -> Vec<String> {
        files
            .iter()
            .filter(|file| file.updated != file.original)
            .filter_map(|file| {
                replace_file(&file.path, &file.original).err().map(|e| {
                    format!(
                        "{} still holds the edited text ({})",
                        file.path.display(),
                        e
                    )
                })
            })
            .collect()
    }
}

/// A step of a change to the workspace that failed, after which the steps
/// before it were undone.
#[derive(Debug)]
pub(super) struct Undone {
    pub failure: anyhow::Error,
    /// What could not be put back, one sentence each; empty when the
    /// workspace is as it was.
    pub left: Vec<String>,
}

impl Undone {
    /// The failure, saying on top whether the workspace is as it was before,
    /// and if not, what was left in which state.
    pub(super) fn into_error(self) -> anyhow::Error {
        let Undone { failure, left } = self;
        if left.is_empty() {
            anyhow!("{failure}. Nothing was changed.")
        } else {
            anyhow!(
                "{failure}. Not everything could be put back: {}.",
                left.join("; ")
            )
        }
    }
}

/// Give `path` new content by writing a file beside it and renaming that into
/// its place.
///
/// Writing into the file itself empties it first, so a write that fails
/// halfway (a full disk) loses what was there; and it writes through a hard
/// link to whatever else shares the file, which may lie outside the workspace.
/// A rename swaps the whole content at once and leaves other links alone.
fn replace_file(path: &Path, content: &str) -> std::io::Result<()> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(std::io::Error::other("not a file in a directory"));
    };
    let beside = dir.join(format!(
        ".{}.{}-{}.tmp",
        name.to_string_lossy(),
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    replace_file_through(path, &beside, content)
}

/// [`replace_file`], with the file beside `path` named by the caller.
fn replace_file_through(path: &Path, beside: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;

    let mode = std::fs::metadata(path)?.permissions();
    // A rename needs no leave of the file it replaces, so without this a file
    // marked read-only would be rewritten, which writing into it never did.
    if mode.readonly() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the file is read-only",
        ));
    }

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    // Until it has the mode of the file it replaces, nobody else reads it.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    // A name already taken is someone else's file: it fails here, before
    // there is anything of ours to clear away.
    let mut file = options.open(beside)?;

    let replaced = (|| {
        file.write_all(content.as_bytes())?;
        file.set_permissions(mode)?;
        std::fs::rename(beside, path)
    })();
    if replaced.is_err() {
        let _ = std::fs::remove_file(beside);
    }
    replaced
}

/// Work out a `WorkspaceEdit` and write it, as `move_file` does in two steps.
#[cfg(test)]
pub(super) fn apply_workspace_edit(edit: &Value, workspace_root: &Path) -> Result<ApplyReport> {
    let planned = plan_workspace_edit(edit, workspace_root)?;
    planned.write().map_err(Undone::into_error)?;
    Ok(planned.report)
}

/// Apply a list of TextEdit JSON values to the given source string.
///
/// Every range refers to `source` as it is before any of the edits, which is
/// how the LSP defines them. They are applied from the end of the text to its
/// start, so that one edit does not move the place of another. Among edits
/// starting at one position the last listed is applied first, which leaves
/// several inserts at one position in the order they were listed, and an
/// insert at the start of a replaced range in front of the replacement.
/// Ranges that overlap are refused: there is no telling what was meant.
pub(super) fn apply_workspace_edit_str(source: &str, edits: &[Value]) -> Result<String> {
    struct Placed {
        start: usize,
        end: usize,
        index: usize,
        new_text: String,
    }

    let mut placed = Vec::with_capacity(edits.len());
    for (index, e) in edits.iter().enumerate() {
        let edit = parse_text_edit(e)?;
        let start =
            position_to_byte(source, edit.start_line, edit.start_char).ok_or_else(|| {
                anyhow!(
                    "Edit start position {}:{} out of range",
                    edit.start_line,
                    edit.start_char
                )
            })?;
        let end = position_to_byte(source, edit.end_line, edit.end_char).ok_or_else(|| {
            anyhow!(
                "Edit end position {}:{} out of range",
                edit.end_line,
                edit.end_char
            )
        })?;
        if end < start {
            return Err(anyhow!("Inverted TextEdit range"));
        }
        placed.push(Placed {
            start,
            end,
            index,
            new_text: edit.new_text,
        });
    }
    placed.sort_by_key(|edit| std::cmp::Reverse((edit.start, edit.end, edit.index)));
    // Sorted from the back: each edit has to end where the one after it in
    // the text starts, or before.
    for pair in placed.windows(2) {
        if pair[1].end > pair[0].start {
            return Err(anyhow!(
                "Refusing to apply edits whose ranges overlap (edits {} and {})",
                pair[1].index,
                pair[0].index
            ));
        }
    }

    let mut buf = source.to_string();
    for edit in placed {
        buf.replace_range(edit.start..edit.end, &edit.new_text);
    }
    Ok(buf)
}

struct TextEdit {
    start_line: u32,
    start_char: u32,
    end_line: u32,
    end_char: u32,
    new_text: String,
}

fn parse_text_edit(v: &Value) -> Result<TextEdit> {
    let range = v
        .get("range")
        .ok_or_else(|| anyhow!("TextEdit missing range"))?;
    let start = range
        .get("start")
        .ok_or_else(|| anyhow!("range missing start"))?;
    let end = range
        .get("end")
        .ok_or_else(|| anyhow!("range missing end"))?;
    Ok(TextEdit {
        start_line: pos_field(start, "line")?,
        start_char: pos_field(start, "character")?,
        end_line: pos_field(end, "line")?,
        end_char: pos_field(end, "character")?,
        new_text: v
            .get("newText")
            .and_then(|s| s.as_str())
            .ok_or_else(|| anyhow!("TextEdit missing newText"))?
            .to_string(),
    })
}

fn pos_field(p: &Value, key: &str) -> Result<u32> {
    p.get(key)
        .and_then(|v| v.as_u64())
        .map(|n| n as u32)
        .ok_or_else(|| anyhow!("Position missing {}", key))
}

struct EditOp {
    uri: String,
    edits: Vec<Value>,
}

fn collect_edits(edit: &Value) -> Vec<EditOp> {
    if let Some(doc_changes) = edit.get("documentChanges").and_then(|v| v.as_array()) {
        let mut ops = Vec::new();
        for change in doc_changes {
            if change.get("kind").is_some() {
                // CreateFile / RenameFile / DeleteFile — not our concern.
                continue;
            }
            let Some(uri) = change
                .get("textDocument")
                .and_then(|td| td.get("uri"))
                .and_then(|u| u.as_str())
            else {
                continue;
            };
            let Some(arr) = change.get("edits").and_then(|v| v.as_array()) else {
                continue;
            };
            ops.push(EditOp {
                uri: uri.to_string(),
                edits: arr.clone(),
            });
        }
        return ops;
    }

    if let Some(changes) = edit.get("changes").and_then(|v| v.as_object()) {
        return changes
            .iter()
            .filter_map(|(uri, edits)| {
                edits.as_array().map(|arr| EditOp {
                    uri: uri.clone(),
                    edits: arr.clone(),
                })
            })
            .collect();
    }

    Vec::new()
}

/// Make a rename that moves files whole again.
///
/// rust-analyzer answers such a rename -- of a module, whose file is renamed with
/// it -- with the file operation alone when the client has said it sends
/// `workspace/willRenameFiles`: it expects the client to ask that once it
/// carries out the move, and withholds the text edits so they are not made
/// twice. We do send that request (`move_file`), so the edit a caller gets from
/// `rename` would be missing every `mod` declaration and path that has to
/// change. Asking on the caller's behalf puts them back.
pub(super) async fn complete_file_renames(
    client: &RustAnalyzerClient,
    edit: Value,
) -> Result<Value> {
    let moves = file_renames_without_text_edits(&edit);
    if moves.is_empty() {
        return Ok(edit);
    }

    let mut companions = Vec::with_capacity(moves.len());
    for (old_uri, new_uri) in &moves {
        companions.push(client.will_rename_files(old_uri, new_uri).await?);
    }
    Ok(insert_text_edits(edit, &companions))
}

/// The `(oldUri, newUri)` of every file rename in `edit`, if `edit` carries no
/// text edits at all. One that does was worked out in full and is left alone.
fn file_renames_without_text_edits(edit: &Value) -> Vec<(String, String)> {
    let Some(changes) = edit.get("documentChanges").and_then(Value::as_array) else {
        return Vec::new();
    };
    if changes.iter().any(|change| change.get("kind").is_none()) {
        return Vec::new();
    }

    changes
        .iter()
        .filter(|change| change["kind"] == "rename")
        .filter_map(|change| {
            Some((
                change.get("oldUri")?.as_str()?.to_string(),
                change.get("newUri")?.as_str()?.to_string(),
            ))
        })
        .collect()
}

/// `edit` with the text edits of `companions` placed ahead of its first file
/// rename: they name files by the URIs they have before the move.
fn insert_text_edits(mut edit: Value, companions: &[Value]) -> Value {
    // All of them were worked out against the same, unedited files, so the edits
    // to one file belong in one entry however many answers they came from.
    let mut per_file: Vec<EditOp> = Vec::new();
    for op in companions.iter().flat_map(collect_edits) {
        match per_file.iter_mut().find(|known| known.uri == op.uri) {
            Some(known) => known.edits.extend(op.edits),
            None => per_file.push(op),
        }
    }

    let Some(changes) = edit
        .get_mut("documentChanges")
        .and_then(Value::as_array_mut)
    else {
        return edit;
    };
    let first_rename = changes
        .iter()
        .position(|change| change["kind"] == "rename")
        .unwrap_or(changes.len());
    let text_edits = per_file.into_iter().map(|op| {
        serde_json::json!({
            "textDocument": { "uri": op.uri, "version": null },
            "edits": op.edits,
        })
    });
    changes.splice(first_rename..first_rename, text_edits);
    edit
}

/// LSP `Position { line, character }` → byte offset into `text`, with
/// `character` counted in UTF-16 code units. Returns `None` if the position is
/// on a line past the end of the text; a column past the end of its line gives
/// the end of that line.
fn position_to_byte(text: &str, line: u32, character: u32) -> Option<usize> {
    let line_count = text.split_inclusive('\n').count() as u32;
    // One past the last line, column 0, is how a range ending at EOF is spelled.
    let at_eof = line == line_count && character == 0;
    if line >= line_count && !at_eof {
        return None;
    }
    Some(byte_offset(text, line, character))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn position_to_byte_simple() {
        let s = "abc\ndef\nghi";
        assert_eq!(position_to_byte(s, 0, 0), Some(0));
        assert_eq!(position_to_byte(s, 0, 3), Some(3));
        assert_eq!(position_to_byte(s, 1, 0), Some(4));
        assert_eq!(position_to_byte(s, 1, 2), Some(6));
        assert_eq!(position_to_byte(s, 2, 3), Some(11));
        // EOF position
        assert_eq!(position_to_byte(s, 3, 0), Some(11));
    }

    fn edit_at(start: (u32, u32), end: (u32, u32), text: &str) -> Value {
        json!({
            "range": {
                "start": { "line": start.0, "character": start.1 },
                "end": { "line": end.0, "character": end.1 }
            },
            "newText": text
        })
    }

    #[test]
    fn inserts_at_one_position_appear_in_the_order_they_were_listed() {
        let edits = vec![
            edit_at((0, 4), (0, 4), "one "),
            edit_at((0, 4), (0, 4), "two "),
            edit_at((0, 4), (0, 4), "three "),
        ];
        let out = apply_workspace_edit_str("use x;\n", &edits).unwrap();
        assert_eq!(out, "use one two three x;\n");
    }

    #[test]
    fn an_insert_at_the_start_of_a_replaced_range_stays_in_front_of_it() {
        for edits in [
            vec![
                edit_at((0, 4), (0, 4), "pub "),
                edit_at((0, 4), (0, 7), "bar"),
            ],
            vec![
                edit_at((0, 4), (0, 7), "bar"),
                edit_at((0, 4), (0, 4), "pub "),
            ],
        ] {
            let out = apply_workspace_edit_str("mod foo;\n", &edits).unwrap();
            assert_eq!(out, "mod pub bar;\n");
        }
    }

    #[test]
    fn edits_whose_ranges_overlap_are_refused() {
        let edits = vec![
            edit_at((0, 4), (0, 7), "bar"),
            edit_at((0, 6), (0, 8), "z!"),
        ];
        let refused = apply_workspace_edit_str("mod foo;\n", &edits).unwrap_err();
        assert!(refused.to_string().contains("overlap"), "{refused}");

        // Two replacements of the same range are an overlap too.
        let edits = vec![
            edit_at((0, 4), (0, 7), "bar"),
            edit_at((0, 4), (0, 7), "baz"),
        ];
        assert!(apply_workspace_edit_str("mod foo;\n", &edits).is_err());

        // Touching ranges are not.
        let edits = vec![edit_at((0, 0), (0, 3), "use"), edit_at((0, 3), (0, 4), "_")];
        assert_eq!(
            apply_workspace_edit_str("mod foo;\n", &edits).unwrap(),
            "use_foo;\n"
        );
    }

    #[test]
    fn apply_str_single_edit() {
        let src = "mod foo;\nfn main() {}\n";
        let edits = vec![json!({
            "range": {
                "start": { "line": 0, "character": 4 },
                "end": { "line": 0, "character": 7 }
            },
            "newText": "bar"
        })];
        let out = apply_workspace_edit_str(src, &edits).unwrap();
        assert_eq!(out, "mod bar;\nfn main() {}\n");
    }

    #[test]
    fn apply_str_multiple_edits_reverse_order() {
        // Two edits in the same line — applied in reverse order so the second
        // doesn't shift the first.
        let src = "use crate::a; use crate::b;\n";
        let edits = vec![
            json!({
                "range": {
                    "start": { "line": 0, "character": 11 },
                    "end": { "line": 0, "character": 12 }
                },
                "newText": "AA"
            }),
            json!({
                "range": {
                    "start": { "line": 0, "character": 25 },
                    "end": { "line": 0, "character": 26 }
                },
                "newText": "BB"
            }),
        ];
        let out = apply_workspace_edit_str(src, &edits).unwrap();
        assert_eq!(out, "use crate::AA; use crate::BB;\n");
    }

    #[test]
    fn apply_str_counts_columns_in_utf16_code_units() {
        // `ü` is one code unit, `🦀` is two: `foo` starts at column 14, which is
        // character 13 and byte 17.
        let src = "/* ü🦀 */ mod foo;\n";
        let edits = vec![json!({
            "range": {
                "start": { "line": 0, "character": 14 },
                "end": { "line": 0, "character": 17 }
            },
            "newText": "bar"
        })];
        let out = apply_workspace_edit_str(src, &edits).unwrap();
        assert_eq!(out, "/* ü🦀 */ mod bar;\n");
    }

    #[test]
    fn apply_str_refuses_an_edit_on_a_line_the_file_does_not_have() {
        let src = "mod foo;\n";
        let edits = vec![json!({
            "range": {
                "start": { "line": 7, "character": 0 },
                "end": { "line": 7, "character": 3 }
            },
            "newText": "bar"
        })];
        let error = apply_workspace_edit_str(src, &edits)
            .unwrap_err()
            .to_string();
        assert!(error.contains("out of range"), "{error}");
    }

    fn replace(line: u32, from: u32, to: u32, new_text: &str) -> Value {
        json!({
            "range": {
                "start": { "line": line, "character": from },
                "end": { "line": line, "character": to }
            },
            "newText": new_text
        })
    }

    fn module_rename() -> Value {
        json!({
            "documentChanges": [
                { "kind": "rename", "oldUri": "file:///p/src/types.rs", "newUri": "file:///p/src/kinds.rs" }
            ]
        })
    }

    #[test]
    fn a_file_rename_gets_its_text_edits_ahead_of_the_move() {
        let edit = module_rename();
        assert_eq!(
            file_renames_without_text_edits(&edit),
            vec![(
                "file:///p/src/types.rs".to_string(),
                "file:///p/src/kinds.rs".to_string()
            )]
        );

        let companion = json!({
            "documentChanges": [
                {
                    "textDocument": { "uri": "file:///p/src/lib.rs", "version": 3 },
                    "edits": [replace(0, 8, 13, "kinds")]
                },
                {
                    "textDocument": { "uri": "file:///p/src/utils.rs", "version": null },
                    "edits": [replace(0, 11, 16, "kinds")]
                }
            ]
        });
        let whole = insert_text_edits(edit, &[companion]);
        let changes = whole["documentChanges"].as_array().unwrap();

        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0]["textDocument"]["uri"], "file:///p/src/lib.rs");
        assert_eq!(changes[0]["edits"], json!([replace(0, 8, 13, "kinds")]));
        assert_eq!(changes[1]["textDocument"]["uri"], "file:///p/src/utils.rs");
        assert_eq!(changes[2]["kind"], "rename");
    }

    #[test]
    fn edits_to_one_file_from_several_answers_share_one_entry() {
        let edit = json!({
            "documentChanges": [
                { "kind": "rename", "oldUri": "file:///p/src/a.rs", "newUri": "file:///p/src/x.rs" },
                { "kind": "rename", "oldUri": "file:///p/src/b.rs", "newUri": "file:///p/src/y.rs" }
            ]
        });
        // The older `changes` shape, which a server may still answer with.
        let first = json!({ "changes": { "file:///p/src/lib.rs": [replace(0, 4, 5, "x")] } });
        let second = json!({
            "documentChanges": [{
                "textDocument": { "uri": "file:///p/src/lib.rs", "version": null },
                "edits": [replace(1, 4, 5, "y")]
            }]
        });

        let whole = insert_text_edits(edit, &[first, second, Value::Null]);
        let changes = whole["documentChanges"].as_array().unwrap();

        assert_eq!(changes.len(), 3);
        assert_eq!(
            changes[0]["edits"],
            json!([replace(0, 4, 5, "x"), replace(1, 4, 5, "y")])
        );
        assert_eq!(changes[1]["kind"], "rename");
        assert_eq!(changes[2]["kind"], "rename");
    }

    #[test]
    fn an_edit_that_already_has_its_text_edits_is_not_asked_about_again() {
        let whole = json!({
            "documentChanges": [
                {
                    "textDocument": { "uri": "file:///p/src/lib.rs", "version": null },
                    "edits": [replace(0, 8, 13, "kinds")]
                },
                { "kind": "rename", "oldUri": "file:///p/src/types.rs", "newUri": "file:///p/src/kinds.rs" }
            ]
        });
        assert!(file_renames_without_text_edits(&whole).is_empty());

        // Neither is a plain rename, which moves no file, nor "nothing to rename".
        let plain = json!({ "changes": { "file:///p/src/lib.rs": [replace(0, 3, 6, "bar")] } });
        assert!(file_renames_without_text_edits(&plain).is_empty());
        assert!(file_renames_without_text_edits(&Value::Null).is_empty());
    }

    #[test]
    fn collect_edits_prefers_document_changes() {
        let edit = json!({
            "documentChanges": [{
                "textDocument": { "uri": "file:///x.rs", "version": null },
                "edits": [{
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 0 }
                    },
                    "newText": "// new\n"
                }]
            }],
            "changes": {
                "file:///stale.rs": []
            }
        });
        let ops = collect_edits(&edit);
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].uri, "file:///x.rs");
        assert_eq!(ops[0].edits.len(), 1);
    }

    #[test]
    fn collect_edits_skips_create_rename_delete() {
        let edit = json!({
            "documentChanges": [
                { "kind": "create", "uri": "file:///new.rs" },
                {
                    "textDocument": { "uri": "file:///x.rs" },
                    "edits": []
                },
                { "kind": "rename", "oldUri": "file:///a.rs", "newUri": "file:///b.rs" }
            ]
        });
        let ops = collect_edits(&edit);
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].uri, "file:///x.rs");
    }

    #[test]
    fn apply_writes_file_inside_workspace() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("foo.rs");
        fs::write(&target, "mod foo;\n").unwrap();

        let edit = json!({
            "documentChanges": [{
                "textDocument": { "uri": crate::uri::path_to_uri(&target).unwrap() },
                "edits": [{
                    "range": {
                        "start": { "line": 0, "character": 4 },
                        "end": { "line": 0, "character": 7 }
                    },
                    "newText": "bar"
                }]
            }]
        });
        let report = apply_workspace_edit(&edit, dir.path()).unwrap();
        assert_eq!(report.total_edits, 1);
        assert_eq!(report.files.len(), 1);
        assert_eq!(fs::read_to_string(&target).unwrap(), "mod bar;\n");
    }

    #[test]
    fn apply_rejects_path_outside_workspace() {
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let target = outside.path().join("evil.rs");
        fs::write(&target, "x").unwrap();

        let edit = json!({
            "documentChanges": [{
                "textDocument": { "uri": crate::uri::path_to_uri(&target).unwrap() },
                "edits": [{
                    "range": {
                        "start": { "line": 0, "character": 0 },
                        "end": { "line": 0, "character": 1 }
                    },
                    "newText": "Y"
                }]
            }]
        });
        let err = apply_workspace_edit(&edit, dir.path()).unwrap_err();
        assert!(err.to_string().contains("outside workspace"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "x");
    }

    fn replace_first_three(target: &Path, lines: std::ops::Range<u32>, text: &str) -> Value {
        json!({
            "textDocument": { "uri": crate::uri::path_to_uri(target).unwrap() },
            "edits": lines.map(|line| json!({
                "range": {
                    "start": { "line": line, "character": 0 },
                    "end": { "line": line, "character": 3 }
                },
                "newText": text
            })).collect::<Vec<_>>()
        })
    }

    #[test]
    fn no_file_is_written_when_the_edits_of_a_later_one_are_refused() {
        let dir = TempDir::new().unwrap();
        let (first, second) = (dir.path().join("first.rs"), dir.path().join("second.rs"));
        fs::write(&first, "mod foo;\n").unwrap();
        fs::write(&second, "use foo;\n").unwrap();

        // The second file has one line; an edit on its third is refused.
        let edit = json!({
            "documentChanges": [
                replace_first_three(&first, 0..1, "pub"),
                replace_first_three(&second, 2..3, "pub"),
            ]
        });
        let err = apply_workspace_edit(&edit, dir.path()).unwrap_err();

        assert!(err.to_string().contains("out of range"), "{err}");
        assert_eq!(fs::read_to_string(&first).unwrap(), "mod foo;\n");
        assert_eq!(fs::read_to_string(&second).unwrap(), "use foo;\n");
    }

    /// Nothing can be created in, removed from or renamed within `dir`; opened
    /// again when the test is over, so the temp directory can be removed.
    struct ReadOnly(std::path::PathBuf);

    impl ReadOnly {
        fn new(dir: &Path) -> Self {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
            Self(dir.to_path_buf())
        }
    }

    impl Drop for ReadOnly {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_file_that_cannot_be_written_has_the_ones_before_it_put_back() {
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("locked")).unwrap();
        let (first, second) = (
            dir.path().join("first.rs"),
            dir.path().join("locked/second.rs"),
        );
        fs::write(&first, "mod foo;\n").unwrap();
        fs::write(&second, "use foo;\n").unwrap();
        let _locked = ReadOnly::new(&dir.path().join("locked"));

        let edit = json!({
            "documentChanges": [
                replace_first_three(&first, 0..1, "pub"),
                replace_first_three(&second, 0..1, "pub"),
            ]
        });
        let err = apply_workspace_edit(&edit, dir.path()).unwrap_err();

        assert!(err.to_string().contains("Nothing was changed"), "{err}");
        assert_eq!(fs::read_to_string(&first).unwrap(), "mod foo;\n");
        assert_eq!(fs::read_to_string(&second).unwrap(), "use foo;\n");
        assert_eq!(names_in(dir.path()), ["first.rs", "locked"]);
    }

    #[test]
    fn written_edits_can_be_taken_back() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("first.rs");
        fs::write(&file, "mod foo;\n").unwrap();
        let edit = json!({ "documentChanges": [replace_first_three(&file, 0..1, "pub")] });

        let planned = plan_workspace_edit(&edit, dir.path()).unwrap();
        planned.write().unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "pub foo;\n");

        assert_eq!(planned.undo(), Vec::<String>::new());
        assert_eq!(fs::read_to_string(&file).unwrap(), "mod foo;\n");
        assert_eq!(names_in(dir.path()), ["first.rs"]);
    }

    #[test]
    fn what_could_not_be_put_back_is_named() {
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        let file = dir.path().join("src/first.rs");
        fs::write(&file, "mod foo;\n").unwrap();
        let edit = json!({ "documentChanges": [replace_first_three(&file, 0..1, "pub")] });
        let planned = plan_workspace_edit(&edit, dir.path()).unwrap();
        planned.write().unwrap();
        let _locked = ReadOnly::new(&dir.path().join("src"));

        let left = planned.undo();

        assert_eq!(left.len(), 1, "{left:?}");
        assert!(
            left[0].contains("first.rs") && left[0].contains("still holds the edited text"),
            "{left:?}"
        );
    }

    /// A file inside the workspace can share its content with one outside it;
    /// an edit of the one inside must not reach the one outside.
    #[test]
    fn an_edit_does_not_write_through_a_hard_link() {
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let (inside, linked) = (
            dir.path().join("first.rs"),
            outside.path().join("theirs.rs"),
        );
        fs::write(&linked, "mod foo;\n").unwrap();
        fs::hard_link(&linked, &inside).unwrap();
        let edit = json!({ "documentChanges": [replace_first_three(&inside, 0..1, "pub")] });

        apply_workspace_edit(&edit, dir.path()).unwrap();

        assert_eq!(fs::read_to_string(&inside).unwrap(), "pub foo;\n");
        assert_eq!(fs::read_to_string(&linked).unwrap(), "mod foo;\n");
    }

    #[test]
    fn an_edited_file_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("first.rs");
        fs::write(&file, "mod foo;\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        let edit = json!({ "documentChanges": [replace_first_three(&file, 0..1, "pub")] });

        apply_workspace_edit(&edit, dir.path()).unwrap();

        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[test]
    fn a_file_marked_read_only_is_not_written() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("first.rs");
        fs::write(&file, "mod foo;\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        let edit = json!({ "documentChanges": [replace_first_three(&file, 0..1, "pub")] });

        let refused = apply_workspace_edit(&edit, dir.path());

        assert!(refused.is_err(), "a read-only file was replaced");
        assert_eq!(fs::read_to_string(&file).unwrap(), "mod foo;\n");
    }

    #[test]
    fn a_file_that_already_has_the_temporary_name_is_neither_used_nor_removed() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("first.rs");
        let beside = dir.path().join(".first.rs.taken.tmp");
        fs::write(&file, "mod foo;\n").unwrap();
        fs::write(&beside, "someone else's\n").unwrap();

        let refused = replace_file_through(&file, &beside, "pub foo;\n");

        assert!(refused.is_err());
        assert_eq!(fs::read_to_string(&beside).unwrap(), "someone else's\n");
        assert_eq!(fs::read_to_string(&file).unwrap(), "mod foo;\n");
    }

    #[test]
    fn no_file_is_written_when_a_later_one_lies_outside_the_workspace() {
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let (first, second) = (dir.path().join("first.rs"), outside.path().join("evil.rs"));
        fs::write(&first, "mod foo;\n").unwrap();
        fs::write(&second, "use foo;\n").unwrap();

        let edit = json!({
            "documentChanges": [
                replace_first_three(&first, 0..1, "pub"),
                replace_first_three(&second, 0..1, "pub"),
            ]
        });
        let err = apply_workspace_edit(&edit, dir.path()).unwrap_err();

        assert!(err.to_string().contains("outside workspace"), "{err}");
        assert_eq!(fs::read_to_string(&first).unwrap(), "mod foo;\n");
    }
}
