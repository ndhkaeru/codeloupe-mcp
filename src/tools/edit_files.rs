use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::history::{
    PathSnapshot, SnapshotState, capture_snapshot, file_snapshot, no_history, record_change_set,
    snapshots_match_contents,
};
use crate::limits::MAX_IN_MEMORY_TEXT_FILE_BYTES;
use crate::security::path_guard::GUARD;
use crate::tools::ast_support::source_has_parse_error;
use crate::tools::read_file::{
    LOSSY_ENCODING_MESSAGE, decode_fuzzy, decodes_losslessly, is_probably_binary,
};
use crate::tools::text_encoding::TextEncoding;

const MAX_TRANSACTION_FILES: usize = 50;
const MAX_TRANSACTION_EDITS: usize = 100;
const MAX_TRANSACTION_FILE_BYTES: usize = MAX_IN_MEMORY_TEXT_FILE_BYTES as usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineEndings {
    None,
    Lf,
    Crlf,
    Mixed,
}

pub(crate) struct PreparedFile {
    pub(crate) path: PathBuf,
    pub(crate) canonical_path: PathBuf,
    pub(crate) before: PathSnapshot,
    pub(crate) after: PathSnapshot,
    pub(crate) previous_encoding: String,
    pub(crate) target_encoding: String,
    pub(crate) encoding_changed: bool,
    pub(crate) replacements: usize,
    /// Places that also contain `find` but were left alone.
    pub(crate) other_matches: usize,
    pub(crate) changed: bool,
    pub(crate) validation: &'static str,
    pub(crate) sha256_before: String,
    pub(crate) sha256_after: String,
}

pub fn schema() -> Value {
    json!({
        "name": "edit_files",
        "title": "Edit multiple files",
        "description": "Apply exact edits (files) or ordered operations to up to 50 paths in 100 steps. replace_lines edits by line number and needs the expected_hash of the version read. Checks all steps before writing, rolls back on failure, and can be undone as a group. dry_run returns diffs without writes.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "files": {
                    "type": "array",
                    "description": "Existing text files and their ordered edits. Paths must be unique.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "expected_hash": { "type": "string", "description": "Optional SHA-256 precondition for this file. The transaction is rejected during preflight if the current file does not match." },
                            "edits": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "find": { "type": "string" },
                                        "replace": { "type": "string" },
                                        "replace_all": { "type": "boolean" },
                                        "expected_replacements": { "type": "integer", "minimum": 0 }
                                    },
                                    "required": ["find", "replace", "expected_replacements"]
                                }
                            },
                            "target_encoding": { "type": "string", "enum": ["UTF-8", "UTF-16LE", "UTF-16BE", "Windows-1252"] },
                            "target_line_ending": { "type": "string", "enum": ["preserve", "lf", "crlf"] }
                        },
                        "required": ["path", "edits"]
                    }
                },
                "operations": super::file_operations::operations_schema(),
                "base_path": { "type": "string", "description": "Directory that relative paths start from. Defaults to the write root of the active workspace." },
                "dry_run": { "type": "boolean" },
                "validate_syntax": { "type": "boolean", "description": "Reject newly introduced JSON or Tree-sitter parse errors before writing. Defaults to true." }
            },
            "oneOf": [{"required":["files"]},{"required":["operations"]}]
        }
    })
}

pub async fn execute(args: &Value) -> Result<Value> {
    if args.get("operations").is_some() {
        if args.get("files").is_some() {
            return Ok(error_response(
                "ambiguous_operations",
                "use files or operations, not both",
            ));
        }
        return super::file_operations::execute(args);
    }
    let files = match args.get("files").and_then(Value::as_array) {
        Some(files) if !files.is_empty() => files,
        _ => {
            return Ok(error_response(
                "invalid_files",
                "files must be a non-empty array",
            ));
        }
    };
    if files.len() > MAX_TRANSACTION_FILES {
        return Ok(error_response(
            "too_many_files",
            format!("edit_files accepts at most {MAX_TRANSACTION_FILES} files"),
        ));
    }
    let validate_syntax = args
        .get("validate_syntax")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut prepared = Vec::with_capacity(files.len());
    let mut seen_paths = HashSet::new();
    let mut total_edits = 0usize;

    for (file_index, file) in files.iter().enumerate() {
        match prepare_file(
            file,
            file_index,
            validate_syntax,
            &mut total_edits,
            &mut seen_paths,
        ) {
            Ok(prepared_file) => prepared.push(prepared_file),
            Err(error) => return Ok(error),
        }
    }

    if args
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        let files: Vec<Value> = prepared.iter().map(|file| {
            let before = decode_fuzzy(file.before.bytes.as_deref().unwrap_or_default()).0;
            let after = decode_fuzzy(file.after.bytes.as_deref().unwrap_or_default()).0;
            json!({"path":crate::common::normalize_display_path(&file.path), "changed":file.changed,
                "sha256_before":file.sha256_before,"sha256_after":file.sha256_after,
                "diff": super::diff_files::bounded_diff(&before, &after, "before", "after", 2048)})
        }).collect();
        return Ok(
            json!({"success":true,"dry_run":true,"files":files,"files_changed":prepared.iter().filter(|f| f.changed).count(),"history_recorded":false}),
        );
    }

    let changes = prepared
        .iter()
        .filter(|f| f.changed)
        .map(|f| {
            (
                f.path.clone(),
                f.before.clone(),
                f.after.clone(),
                format!("apply {} exact edits", f.replacements),
            )
        })
        .collect();

    let mut publications = BTreeMap::new();
    let mut writer = |path: &Path, bytes: &[u8], replace_existing: bool| {
        let publication =
            super::atomic_write::write_bytes_with_status(path, bytes, replace_existing)?;
        publications.insert(path.to_path_buf(), publication);
        Ok(())
    };
    if let Err(error) = commit_prepared_with_writer(&prepared, &mut writer) {
        return Ok(error);
    }

    let outcomes = record_change_set("edit_files", changes);
    let change_set_id = outcomes.first().and_then(|o| o.change_set_id.clone());
    let mut outcomes = outcomes.into_iter();
    let mut file_results = Vec::with_capacity(prepared.len());
    let mut files_changed = 0usize;
    for file in prepared {
        let history = if file.changed {
            files_changed += 1;
            outcomes
                .next()
                .unwrap_or_else(|| no_history("history unavailable"))
        } else {
            no_history("no filesystem change")
        };
        let mut result = json!({
            "path": crate::common::normalize_display_path(&file.path),
            "canonical_path": crate::common::normalize_display_path(&file.canonical_path),
            "changed": file.changed,
            "replacements": file.replacements,
            "previous_encoding": file.previous_encoding,
            "target_encoding": file.target_encoding,
            "encoding_changed": file.encoding_changed,
            "syntax_validation": file.validation,
            "sha256_before": file.sha256_before,
            "sha256_after": file.sha256_after,
            "history_recorded": history.recorded,
            "history_entry_id": history.entry_id,
            "history_reason": history.reason
        });
        if file.other_matches > 0 {
            result["other_matches"] = json!(file.other_matches);
        }
        if let Some(publication) = publications.get(&file.path) {
            publication.attach(&mut result);
        }
        file_results.push(result);
    }

    Ok(json!({
        "success": true,
        "files": file_results,
        "change_set_id": change_set_id,
        "files_total": file_results.len(),
        "files_changed": files_changed,
        "edits_total": total_edits,
        "rollback_performed": false,
        "atomicity": "preflight plus per-file atomic writes with rollback"
    }))
}

fn commit_prepared_with_writer<F>(
    prepared: &[PreparedFile],
    writer: &mut F,
) -> std::result::Result<Vec<usize>, Value>
where
    F: FnMut(&Path, &[u8], bool) -> std::io::Result<()>,
{
    let mut written = Vec::new();
    for (index, file) in prepared.iter().enumerate() {
        if !file.changed {
            continue;
        }
        let current_canonical = GUARD.check_path(&file.path);
        if current_canonical != file.canonical_path {
            let rollback_performed = !written.is_empty();
            let rollback_errors = rollback_files_with_writer(prepared, &written, writer);
            return Err(commit_error(
                "path_changed",
                "file now resolves to a different canonical path",
                index,
                rollback_performed,
                rollback_errors,
            ));
        }
        let current = match capture_snapshot(&file.path) {
            Ok(snapshot) => snapshot,
            Err(message) => {
                let rollback_performed = !written.is_empty();
                let rollback_errors = rollback_files_with_writer(prepared, &written, writer);
                return Err(commit_error(
                    "snapshot_failed",
                    message,
                    index,
                    rollback_performed,
                    rollback_errors,
                ));
            }
        };
        if !snapshots_match_contents(&current, &file.before) {
            let rollback_performed = !written.is_empty();
            let rollback_errors = rollback_files_with_writer(prepared, &written, writer);
            return Err(commit_error(
                "concurrent_change",
                "file changed after preflight; transaction was not applied",
                index,
                rollback_performed,
                rollback_errors,
            ));
        }
        let bytes = file.after.bytes.as_deref().unwrap_or_default();
        if let Err(error) = writer(&file.path, bytes, true) {
            let rollback_performed = !written.is_empty();
            let rollback_errors = rollback_files_with_writer(prepared, &written, writer);
            return Err(commit_error(
                "write_failed",
                format!("atomic write failed: {error}"),
                index,
                rollback_performed,
                rollback_errors,
            ));
        }
        written.push(index);
    }
    Ok(written)
}

fn prepare_file(
    file: &Value,
    file_index: usize,
    validate_syntax: bool,
    total_edits: &mut usize,
    seen_paths: &mut HashSet<PathBuf>,
) -> std::result::Result<PreparedFile, Value> {
    let path_str = file.get("path").and_then(Value::as_str).unwrap_or("");
    if path_str.trim().is_empty() {
        return Err(file_error("invalid_path", "path is required", file_index));
    }
    let path = crate::common::follow_file_link(crate::common::resolve_write_tool_path(path_str));
    let canonical_path = GUARD.check_path(&path);
    if !path.is_file() {
        return Err(file_error(
            "file_not_found",
            "edit_files only accepts existing files",
            file_index,
        ));
    }
    let canonical_key = std::fs::canonicalize(&path).unwrap_or_else(|_| canonical_path.clone());
    if !seen_paths.insert(canonical_key) {
        return Err(file_error(
            "duplicate_path",
            "each transaction path must be unique",
            file_index,
        ));
    }
    let before = capture_snapshot(&path)
        .map_err(|message| file_error("snapshot_failed", message, file_index))?;
    prepare_snapshot(
        file,
        file_index,
        validate_syntax,
        total_edits,
        path,
        canonical_path,
        before,
    )
}

pub(crate) fn prepare_snapshot(
    file: &Value,
    file_index: usize,
    validate_syntax: bool,
    total_edits: &mut usize,
    path: PathBuf,
    canonical_path: PathBuf,
    before: PathSnapshot,
) -> std::result::Result<PreparedFile, Value> {
    let before_bytes = match (&before.state, before.bytes.as_deref()) {
        (SnapshotState::File, Some(bytes)) => bytes,
        _ => {
            return Err(file_error(
                "invalid_snapshot",
                "expected a file snapshot",
                file_index,
            ));
        }
    };
    let sha256_before = super::file_hash::sha256_bytes(before_bytes);
    if let Some(raw_expected_hash) = file.get("expected_hash").and_then(Value::as_str) {
        let expected_hash = super::file_hash::normalize_expected_hash(raw_expected_hash)
            .map_err(|message| file_error("invalid_hash", message, file_index))?;
        if sha256_before != expected_hash {
            let mut error = file_error(
                "hash_mismatch",
                "file contents changed since the expected SHA-256 digest was captured",
                file_index,
            );
            error["expected_hash"] = json!(expected_hash);
            error["actual_hash"] = json!(sha256_before);
            return Err(error);
        }
    }
    if is_probably_binary(before_bytes) {
        return Err(file_error(
            "binary_file",
            "edit_files only accepts text files",
            file_index,
        ));
    }
    let (mut content, detected_encoding) = decode_fuzzy(before_bytes);
    if !decodes_losslessly(before_bytes, &content, detected_encoding) {
        return Err(file_error(
            "lossy_encoding",
            LOSSY_ENCODING_MESSAGE,
            file_index,
        ));
    }
    let previous_encoding = TextEncoding::parse(detected_encoding)
        .map(TextEncoding::canonical_name)
        .unwrap_or(detected_encoding)
        .to_string();
    let existing_line_endings = detect_line_endings(&content);
    let edits = file
        .get("edits")
        .and_then(Value::as_array)
        .ok_or_else(|| file_error("invalid_edits", "edits must be an array", file_index))?;
    if edits.is_empty() {
        return Err(file_error(
            "invalid_edits",
            "each file must contain at least one edit",
            file_index,
        ));
    }
    *total_edits = total_edits.saturating_add(edits.len());
    if *total_edits > MAX_TRANSACTION_EDITS {
        return Err(error_response(
            "too_many_edits",
            format!("edit_files accepts at most {MAX_TRANSACTION_EDITS} edits"),
        ));
    }

    let mut replacements = 0usize;
    let mut other_matches = 0usize;
    for (edit_index, edit) in edits.iter().enumerate() {
        let find = edit.get("find").and_then(Value::as_str).unwrap_or("");
        if find.is_empty() {
            return Err(edit_error(
                "invalid_find",
                "find must not be empty",
                file_index,
                edit_index,
            ));
        }
        let replace = edit.get("replace").and_then(Value::as_str).unwrap_or("");
        let replace_all = edit
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let expected = edit
            .get("expected_replacements")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| {
                edit_error(
                    "missing_expected_replacements",
                    "expected_replacements is required",
                    file_index,
                    edit_index,
                )
            })?;
        let find = normalize_fragment(find, existing_line_endings);
        let replace = normalize_fragment(replace, existing_line_endings);
        let matches = content.match_indices(&find).count();
        if matches > 1 && !replace_all {
            other_matches += matches - 1;
        }
        let actual = if replace_all {
            matches
        } else {
            usize::from(matches > 0)
        };
        if actual != expected {
            let mut error = json!({
                "success": false,
                "error_code": "replacement_mismatch",
                "message": format!("expected {expected} replacements but got {actual}"),
                "file_index": file_index,
                "edit_index": edit_index,
                "expected_replacements": expected,
                "actual_replacements": actual
            });
            if matches == 0
                && let Some(nearest) = nearest_match(&content, &find)
            {
                error["nearest_match"] = nearest;
            }
            return Err(error);
        }
        content = if replace_all {
            content.replace(&find, &replace)
        } else {
            content.replacen(&find, &replace, 1)
        };
        replacements += actual;
    }

    let target_line_ending = file
        .get("target_line_ending")
        .and_then(Value::as_str)
        .unwrap_or("preserve")
        .to_ascii_lowercase();
    content = match target_line_ending.as_str() {
        "preserve" => content,
        "lf" => content.replace("\r\n", "\n"),
        "crlf" => content.replace("\r\n", "\n").replace('\n', "\r\n"),
        _ => {
            return Err(file_error(
                "invalid_line_ending",
                "target_line_ending must be preserve, lf, or crlf",
                file_index,
            ));
        }
    };
    let target_encoding = match file.get("target_encoding").and_then(Value::as_str) {
        Some(raw) => TextEncoding::parse(raw)
            .map_err(|message| file_error("invalid_encoding", message, file_index))?,
        None => TextEncoding::parse(&previous_encoding).unwrap_or(TextEncoding::Utf8),
    };
    let final_bytes = target_encoding
        .encode(&content)
        .map_err(|message| file_error("encoding_error", message, file_index))?;
    if final_bytes.len() > MAX_TRANSACTION_FILE_BYTES {
        return Err(file_error(
            "file_too_large",
            format!(
                "edited file exceeds {} byte transaction limit",
                MAX_TRANSACTION_FILE_BYTES
            ),
            file_index,
        ));
    }
    let validation = if validate_syntax {
        validate_new_syntax(&path, &decode_fuzzy(before_bytes).0, &content)
            .map_err(|message| file_error("syntax_validation_failed", message, file_index))?
    } else {
        "disabled"
    };
    let target_encoding_name = target_encoding.canonical_name().to_string();
    let sha256_after = super::file_hash::sha256_bytes(&final_bytes);
    let after = file_snapshot(
        final_bytes,
        Some(target_encoding_name.clone()),
        line_ending_metadata(&content),
    );
    let changed = !snapshots_match_contents(&before, &after);

    Ok(PreparedFile {
        path,
        canonical_path,
        before,
        after,
        previous_encoding: previous_encoding.clone(),
        target_encoding: target_encoding_name.clone(),
        encoding_changed: previous_encoding != target_encoding_name,
        replacements,
        other_matches,
        changed,
        validation,
        sha256_before,
        sha256_after,
    })
}

/// Finds the lines that differ least from a text that was not found, so that the caller
/// can correct it without reading the file again.
pub(crate) fn nearest_match(content: &str, find: &str) -> Option<Value> {
    const MAX_FIND_LINES: usize = 64;
    const MAX_CONTENT_LINES: usize = 50_000;
    const MAX_LINE_BYTES: usize = 200;
    let find = find.trim_matches(['\r', '\n']);
    let wanted = find.lines().take(MAX_FIND_LINES).collect::<Vec<_>>();
    let lines = content.lines().take(MAX_CONTENT_LINES).collect::<Vec<_>>();
    let without_spaces =
        |line: &str| -> String { line.chars().filter(|ch| !ch.is_whitespace()).collect() };
    let shown = |line: &str| super::read_file::utf8_prefix(line, MAX_LINE_BYTES).to_string();

    if let [wanted] = wanted.as_slice() {
        let compared = without_spaces(wanted);
        if compared.is_empty() {
            return None;
        }
        if let Some(found) = lines
            .iter()
            .position(|line| without_spaces(line).contains(&compared))
        {
            return Some(json!({
                "line": found + 1,
                "text": shown(lines[found]),
                "reason": "differs only in whitespace"
            }));
        }
        let (found, end) = most_similar_line(&lines, wanted)?;
        return Some(json!({
            "line": found + 1,
            "text": shown(before_match(lines[found], end)),
            "reason": "similar text"
        }));
    }

    let score = |start: usize| {
        wanted
            .iter()
            .zip(&lines[start..])
            .filter(|(wanted, line)| {
                let wanted = wanted.trim();
                !wanted.is_empty() && wanted == line.trim()
            })
            .count()
    };
    let (start, equal) = (0..lines.len())
        .map(|start| (start, score(start)))
        .max_by_key(|(start, score)| (*score, std::cmp::Reverse(*start)))?;
    if equal == 0 {
        let (index, longest) = wanted
            .iter()
            .enumerate()
            .max_by_key(|(index, line)| (line.trim().len(), std::cmp::Reverse(*index)))?;
        let (found, end) = most_similar_line(&lines, longest)?;
        return Some(json!({
            "line": found.saturating_sub(index) + 1,
            "first_difference": {
                "line": found + 1,
                "expected": shown(longest),
                "actual": shown(before_match(lines[found], end))
            }
        }));
    }
    // The first line that has to be corrected.
    let Some(differing) = (0..wanted.len()).find(|index| {
        let Some(line) = lines.get(start + index) else {
            return true;
        };
        // The text may start or end inside a line.
        if *index == 0 {
            !line.ends_with(wanted[*index])
        } else if *index == wanted.len() - 1 {
            !line.starts_with(wanted[*index])
        } else {
            *line != wanted[*index]
        }
    }) else {
        return Some(json!({
            "line": start + 1,
            "reason": "differs only in line breaks"
        }));
    };
    Some(json!({
        "line": start + 1,
        "first_difference": {
            "line": start + differing + 1,
            "expected": shown(wanted[differing]),
            "actual": lines.get(start + differing).map(|line| shown(line))
        }
    }))
}

/// The part of a long line that contains a match with this end.
fn before_match(line: &str, end: usize) -> &str {
    const CONTEXT_BYTES: usize = 160;
    if end <= CONTEXT_BYTES {
        return line;
    }
    let mut start = end - CONTEXT_BYTES;
    while !line.is_char_boundary(start) {
        start += 1;
    }
    &line[start..]
}

/// The line with the part that needs the fewest character changes to become `wanted`, and the
/// end of that part. At most a quarter of the characters may differ.
///
/// This is the bit-parallel algorithm of Myers for approximate search, which takes one step for
/// each character of the lines. Only the first 128 characters of `wanted` are compared.
fn most_similar_line(lines: &[&str], wanted: &str) -> Option<(usize, usize)> {
    let wanted = wanted
        .trim()
        .chars()
        .take(u128::BITS as usize)
        .collect::<Vec<_>>();
    let allowed = wanted.len() / 4;
    if allowed == 0 {
        return None;
    }
    let mut ascii = [0u128; 128];
    let mut others = HashMap::new();
    for (index, ch) in wanted.iter().enumerate() {
        let positions = match ascii.get_mut(*ch as usize) {
            Some(positions) => positions,
            None => others.entry(*ch).or_insert(0),
        };
        *positions |= 1u128 << index;
    }
    let last = 1u128 << (wanted.len() - 1);

    let mut best = None;
    let mut best_distance = allowed + 1;
    for (number, line) in lines.iter().enumerate() {
        let (mut increases, mut decreases) = (u128::MAX, 0u128);
        let mut distance = wanted.len();
        for (offset, ch) in line.char_indices() {
            let equal = match ascii.get(ch as usize) {
                Some(positions) => *positions,
                None => others.get(&ch).copied().unwrap_or(0),
            };
            let vertical = equal | decreases;
            let horizontal = ((equal & increases).wrapping_add(increases) ^ increases) | equal;
            let mut up = decreases | !(horizontal | increases);
            let mut down = increases & horizontal;
            if up & last != 0 {
                distance += 1;
            } else if down & last != 0 {
                distance -= 1;
            }
            up <<= 1;
            down <<= 1;
            increases = down | !(vertical | up);
            decreases = up & vertical;
            if distance < best_distance {
                best_distance = distance;
                best = Some((number, offset + ch.len_utf8()));
            }
        }
        if best_distance == 0 {
            break;
        }
    }
    best
}

pub(crate) fn validate_new_syntax(
    path: &Path,
    before: &str,
    after: &str,
) -> std::result::Result<&'static str, String> {
    if path
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
    {
        let before_error = serde_json::from_str::<Value>(before).is_err();
        let after_error = serde_json::from_str::<Value>(after).is_err();
        if !before_error && after_error {
            return Err("edit introduces invalid JSON".to_string());
        }
        return Ok(if after_error {
            "preexisting_errors"
        } else {
            "passed"
        });
    }
    let before_error =
        source_has_parse_error(path, before.as_bytes()).map_err(|error| error.to_string())?;
    let after_error =
        source_has_parse_error(path, after.as_bytes()).map_err(|error| error.to_string())?;
    match (before_error, after_error) {
        (Some(false), Some(true)) => Err("edit introduces Tree-sitter parse errors".to_string()),
        (Some(true), Some(true)) => Ok("preexisting_errors"),
        (_, Some(false)) => Ok("passed"),
        _ => Ok("skipped"),
    }
}

fn rollback_files_with_writer<F>(
    prepared: &[PreparedFile],
    written: &[usize],
    writer: &mut F,
) -> Vec<String>
where
    F: FnMut(&Path, &[u8], bool) -> std::io::Result<()>,
{
    let mut errors = Vec::new();
    for index in written.iter().rev().copied() {
        let file = &prepared[index];
        let current_canonical = GUARD.check_path(&file.path);
        if current_canonical != file.canonical_path {
            errors.push(format!(
                "{}: path resolves to a different canonical location",
                crate::common::normalize_display_path(&file.path)
            ));
            continue;
        }
        match capture_snapshot(&file.path) {
            Ok(current) if snapshots_match_contents(&current, &file.after) => {}
            _ => {
                errors.push(format!(
                    "{}: changed since commit; refusing rollback",
                    crate::common::normalize_display_path(&file.path)
                ));
                continue;
            }
        }
        let bytes = file.before.bytes.as_deref().unwrap_or_default();
        if let Err(error) = writer(&file.path, bytes, true) {
            errors.push(format!(
                "{}: {}",
                crate::common::normalize_display_path(&file.path),
                error
            ));
        }
    }
    errors
}

fn commit_error(
    error_code: &str,
    message: impl Into<String>,
    file_index: usize,
    rollback_performed: bool,
    rollback_errors: Vec<String>,
) -> Value {
    json!({
        "success": false,
        "error_code": error_code,
        "message": message.into(),
        "file_index": file_index,
        "rollback_performed": rollback_performed,
        "rollback_complete": rollback_errors.is_empty(),
        "rollback_errors": rollback_errors
    })
}

fn detect_line_endings(content: &str) -> LineEndings {
    let bytes = content.as_bytes();
    let mut crlf = false;
    let mut lf = false;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            if index > 0 && bytes[index - 1] == b'\r' {
                crlf = true;
            } else {
                lf = true;
            }
        }
    }
    match (crlf, lf) {
        (false, false) => LineEndings::None,
        (false, true) => LineEndings::Lf,
        (true, false) => LineEndings::Crlf,
        (true, true) => LineEndings::Mixed,
    }
}

fn normalize_fragment(fragment: &str, existing: LineEndings) -> String {
    match existing {
        LineEndings::Lf => fragment.replace("\r\n", "\n"),
        LineEndings::Crlf => fragment.replace("\r\n", "\n").replace('\n', "\r\n"),
        LineEndings::None | LineEndings::Mixed => fragment.to_string(),
    }
}

fn line_ending_metadata(content: &str) -> Option<String> {
    match detect_line_endings(content) {
        LineEndings::None => None,
        LineEndings::Lf => Some("lf".to_string()),
        LineEndings::Crlf => Some("crlf".to_string()),
        LineEndings::Mixed => Some("mixed".to_string()),
    }
}

fn error_response(error_code: &str, message: impl Into<String>) -> Value {
    json!({
        "success": false,
        "error_code": error_code,
        "message": message.into(),
        "rollback_performed": false
    })
}

fn file_error(error_code: &str, message: impl Into<String>, file_index: usize) -> Value {
    let mut response = error_response(error_code, message);
    response["file_index"] = json!(file_index);
    response
}

fn edit_error(
    error_code: &str,
    message: impl Into<String>,
    file_index: usize,
    edit_index: usize,
) -> Value {
    let mut response = file_error(error_code, message, file_index);
    response["edit_index"] = json!(edit_index);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io;
    use tempfile::tempdir;

    /// The same search with a full table: the least distance of `wanted` to any part of `line`,
    /// and the first end of such a part.
    fn reference_distance(line: &str, wanted: &[char]) -> (usize, usize) {
        let mut column = (0..=wanted.len()).collect::<Vec<_>>();
        let mut best = (usize::MAX, 0);
        for (offset, ch) in line.char_indices() {
            let mut diagonal = 0;
            for row in 1..=wanted.len() {
                let replaced = diagonal + usize::from(wanted[row - 1] != ch);
                diagonal = column[row];
                column[row] = replaced.min(diagonal + 1).min(column[row - 1] + 1);
            }
            if column[wanted.len()] < best.0 {
                best = (column[wanted.len()], offset + ch.len_utf8());
            }
        }
        best
    }

    #[test]
    fn the_most_similar_line_agrees_with_a_full_comparison() {
        let mut state = 7u64;
        let mut random = |limit: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as usize % limit
        };
        let mut found = 0;
        for round in 0..4_000 {
            let letters = ['a', 'b', 'c', '\u{e9}', '\u{1f600}'];
            let mut text = |length: usize| -> String {
                (0..length)
                    .map(|_| letters[random(letters.len())])
                    .collect()
            };
            // Lengths up to and above the 128 characters that are compared.
            let wanted = text([4, 9, 31, 64, 127, 128, 140][round % 7]);
            let mut lines = (0..4).map(|_| text(150)).collect::<Vec<_>>();
            let mut similar = wanted.chars().collect::<Vec<_>>();
            for _ in 0..1 + round % 3 {
                let position = random(similar.len());
                match random(3) {
                    0 => similar[position] = 'x',
                    1 => similar.insert(position, 'y'),
                    _ => drop(similar.remove(position)),
                }
            }
            lines[2].push_str(&similar.iter().collect::<String>());

            let compared = wanted.chars().take(128).collect::<Vec<_>>();
            let expected = lines
                .iter()
                .enumerate()
                .map(|(number, line)| (reference_distance(line, &compared), number))
                .min_by_key(|((distance, _), number)| (*distance, *number))
                .filter(|((distance, _), _)| *distance <= compared.len() / 4)
                .map(|((_, end), number)| (number, end));
            let lines = lines.iter().map(String::as_str).collect::<Vec<_>>();
            assert_eq!(
                most_similar_line(&lines, &wanted),
                expected,
                "{wanted:?} {lines:?}"
            );
            found += usize::from(expected.is_some());
        }
        assert!(found > 3_000, "{found}");
    }

    #[test]
    fn commit_failure_rolls_back_already_written_files() {
        let dir = tempdir().unwrap();
        crate::indexer::ensure_workspace_index(dir.path().to_path_buf(), "edit_files_test".into());
        crate::workspace_control::register_configured_workspace(
            dir.path().to_path_buf(),
            "edit_files_test",
            true,
        );
        let first_path = dir.path().join("first.txt");
        let second_path = dir.path().join("second.txt");
        std::fs::write(&first_path, "alpha").unwrap();
        std::fs::write(&second_path, "beta").unwrap();

        let files = json!([
            {
                "path": first_path.to_str().unwrap(),
                "edits": [{"find": "alpha", "replace": "changed-alpha", "expected_replacements": 1}]
            },
            {
                "path": second_path.to_str().unwrap(),
                "edits": [{"find": "beta", "replace": "changed-beta", "expected_replacements": 1}]
            }
        ]);
        let mut prepared = Vec::new();
        let mut total_edits = 0;
        let mut seen_paths = HashSet::new();
        for (index, file) in files.as_array().unwrap().iter().enumerate() {
            prepared
                .push(prepare_file(file, index, true, &mut total_edits, &mut seen_paths).unwrap());
        }

        let mut write_count = 0;
        let mut writer = |path: &Path, bytes: &[u8], replace_existing: bool| {
            write_count += 1;
            if write_count == 2 {
                return Err(io::Error::other("injected write failure"));
            }
            super::super::atomic_write::write_bytes(path, bytes, replace_existing)
        };
        let error = commit_prepared_with_writer(&prepared, &mut writer).unwrap_err();

        assert_eq!(
            error.get("error_code").and_then(Value::as_str),
            Some("write_failed")
        );
        assert_eq!(
            error.get("rollback_performed").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            error.get("rollback_complete").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(std::fs::read_to_string(&first_path).unwrap(), "alpha");
        assert_eq!(std::fs::read_to_string(&second_path).unwrap(), "beta");
    }
}
