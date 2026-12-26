use anyhow::{Context, Result};
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, SearcherBuilder};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::limits::{FIND_REFERENCES_FILE_SIZE_BYTES, MAX_SKIPPED_FILE_DETAILS};
use crate::tools::{
    ast_support::{
        ParseLimitExceeded, classify_reference_match, detect_language, is_symbol_definition_match,
        parse_source, read_source, scan_candidate_code_files, symbol_segments,
        whole_symbol_pattern,
    },
    path_filters::filtered_scope_warnings,
    search_snippet::LossyMatchSink,
};

use super::output_format::{OutputFormat, parse_compact_format};
use super::output_limit::{items_that_fit, single_line};
use crate::limits::MAX_OUTPUT_BYTES;

const MAX_FILE_SIZE_BYTES: u64 = FIND_REFERENCES_FILE_SIZE_BYTES;
const DEFAULT_MAX_RESULTS: usize = 200;
const MAX_RESULTS_LIMIT: usize = 1_000;
const DEFAULT_MAX_LINE_LENGTH: usize = 240;
const MAX_LINE_LENGTH: usize = 4_000;

pub fn schema() -> Value {
    json!({
        "name": "find_references",
        "title": "Find references",
        "description": "Find token matches for a symbol across code files. Rust, JavaScript/TypeScript, Python, C, C++, Go, Java, C#, PHP, Ruby, Swift, and Objective-C matches are classified with Tree-sitter as code, comment, or string; unsupported code extensions use an explicitly labeled text fallback, not semantic reference resolution.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "symbol": { "type": "string", "description": "Symbol text/name to search for token references. AST-supported languages classify each textual match but do not perform type or binding resolution." },
                "paths": { "type": "array", "items": { "type": "string" }, "description": "Search roots or files. Defaults to the active workspace. Scope this for large repositories." },
                "max_results": { "type": "integer", "minimum": 1, "maximum": 1000, "description": "Maximum references to return. Defaults to 200." },
                "output_format": { "type": "string", "enum": ["json", "compact"], "description": "compact groups references by file, one line each. Defaults to json." },
                "max_line_length": { "type": "integer", "minimum": 1, "maximum": 4000, "description": "Maximum snippet characters before ellipsis markers. Defaults to 240." },
                "include_ignored": { "type": "boolean", "description": "Include files filtered by ignore rules. Uses a filesystem walk instead of the path index." },
                "include_hidden": { "type": "boolean", "description": "Include hidden files and directories except VCS metadata directories. Uses a filesystem walk instead of the path index." },
                "verbose": { "type": "boolean", "description": "Include detailed scan diagnostics even when the result is complete. Defaults to false." }
            },
            "required": ["symbol"]
        }
    })
}

pub async fn execute(args: &Value) -> Result<Value> {
    let args_owned = args.clone();
    crate::cancellation::spawn_blocking(move || execute_blocking(args_owned))
        .await
        .context("find_references background task failed to join")?
}

enum FileScan {
    TooLarge(u64),
    ReadError,
    Ast(Vec<Value>),
    Text { found: Vec<Value>, is_binary: bool },
}

fn scan_file(
    path: &Path,
    symbol: &str,
    matcher: &RegexMatcher,
    max_results: usize,
    max_line_length: usize,
    display_root: Option<&Path>,
) -> FileScan {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.len() > MAX_FILE_SIZE_BYTES => {
            return FileScan::TooLarge(metadata.len());
        }
        Ok(_) if !crate::cancellation::stop_requested() => {}
        _ => return FileScan::ReadError,
    }
    let Ok(source) = read_source(path) else {
        return FileScan::ReadError;
    };
    let has_language = detect_language(path).is_some();
    // Source code can contain a NUL byte, for example in a string.
    let binary_detection = if has_language {
        BinaryDetection::none()
    } else {
        BinaryDetection::quit(0)
    };
    let mut searcher = SearcherBuilder::new()
        .binary_detection(binary_detection)
        .line_number(true)
        .build();
    let mut sink = LossyMatchSink::new(matcher, max_results, max_line_length);
    if searcher
        .search_reader(matcher, source.as_slice(), &mut sink)
        .is_err()
    {
        return FileScan::ReadError;
    }
    let is_binary = sink.is_binary;
    let matches = sink.into_matches();
    if matches.is_empty() && has_language {
        return FileScan::Ast(Vec::new());
    }
    // Only files with a match need a syntax tree, which classifies the match.
    let parsed = match parse_source(path, source) {
        Ok(parsed) => parsed,
        Err(error) if error.is::<ParseLimitExceeded>() => None,
        Err(_) => return FileScan::ReadError,
    };
    let classified = parsed.is_some();
    let display_path = crate::common::display_path_relative_to(path, display_root);
    let found = matches
        .into_iter()
        .map(|matched| {
            let offset = matched.absolute_byte_offset as usize;
            let mut reference = json!({
                "path": display_path,
                "line": matched.line,
                "snippet": matched.text,
                "match_column": matched.match_column,
                "language": parsed.as_ref().map(|parsed| parsed.language_name)
            });
            let mut insert = |field: &str, value: Value| {
                crate::common::insert_object_field(&mut reference, field, value);
            };
            if matched.line_truncated {
                insert("line_truncated", Value::Bool(true));
            }
            let Some(parsed) = parsed.as_ref() else {
                insert("match_kind", json!("unknown"));
                insert("classification", json!("text_fallback"));
                return reference;
            };
            let root = parsed.tree.root_node();
            let match_kind = classify_reference_match(root, offset);
            if match_kind != "code" {
                insert("match_kind", json!(match_kind));
            }
            if is_symbol_definition_match(root, &parsed.source, symbol, offset) {
                insert("is_definition", Value::Bool(true));
            }
            reference
        })
        .collect();
    if classified {
        FileScan::Ast(found)
    } else {
        FileScan::Text { found, is_binary }
    }
}

fn execute_blocking(args: Value) -> Result<Value> {
    let symbol = args
        .get("symbol")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|symbol| !symbol.is_empty())
        .context("Missing/empty symbol")?;

    let search_paths: Vec<PathBuf> =
        if let Some(paths) = args.get("paths").and_then(|v| v.as_array()) {
            paths
                .iter()
                .filter_map(|path| path.as_str())
                .map(crate::common::resolve_existing_tool_path)
                .collect::<Result<Vec<_>>>()?
        } else {
            vec![crate::common::default_tool_root()]
        };

    if !search_paths.iter().any(|path| path.exists()) {
        return Err(anyhow::anyhow!(
            "No valid search path found for find_references"
        ));
    }
    let display_root = crate::common::common_path_root(&search_paths);
    let cancellation = crate::cancellation::token_for_scan(&args, &search_paths);
    let max_line_length = args
        .get("max_line_length")
        .and_then(Value::as_u64)
        .map(|value| (value as usize).clamp(1, MAX_LINE_LENGTH))
        .unwrap_or(DEFAULT_MAX_LINE_LENGTH);
    let max_results = args
        .get("max_results")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_MAX_RESULTS, |value| {
            (value as usize).clamp(1, MAX_RESULTS_LIMIT)
        });
    let output_format = parse_compact_format(args.get("output_format"))?;
    let verbose = args
        .get("verbose")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_ignored = args
        .get("include_ignored")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_hidden = args
        .get("include_hidden")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let segments = symbol_segments(symbol);
    let reference = if segments.len() > 1 {
        segments
            .iter()
            .map(|segment| regex::escape(segment))
            .collect::<Vec<_>>()
            .join(r"(?:::|\.)")
    } else {
        regex::escape(symbol)
    };
    let pattern_str = whole_symbol_pattern(symbol, &reference);
    let matcher = RegexMatcherBuilder::new()
        .build(&pattern_str)
        .context("Invalid regex pattern")?;
    let mut references = Vec::new();
    let mut files_scanned = 0usize;
    let mut files_with_read_errors = 0usize;
    let mut files_skipped_large = 0usize;
    let mut skipped_large_files = Vec::new();
    let mut limit_reached = false;
    let mut ast_classified_files = 0usize;
    let mut text_fallback_files = 0usize;
    let mut files_skipped_binary = 0usize;

    scan_candidate_code_files(
        &search_paths,
        None,
        None,
        include_ignored,
        include_hidden,
        |candidate| {
            scan_file(
                candidate,
                symbol,
                &matcher,
                max_results,
                max_line_length,
                display_root.as_deref(),
            )
        },
        |candidate, scan| {
            if let FileScan::TooLarge(size) = scan {
                files_skipped_large += 1;
                if skipped_large_files.len() < MAX_SKIPPED_FILE_DETAILS {
                    skipped_large_files.push(json!({
                        "path": crate::common::display_path_relative_to(candidate, display_root.as_deref()),
                        "size_bytes": size,
                        "limit_bytes": MAX_FILE_SIZE_BYTES
                    }));
                }
                return Ok(true);
            }
            files_scanned += 1;
            if crate::cancellation::report_scan_progress(cancellation.as_ref(), files_scanned) {
                return Ok(false);
            }
            let found = match scan {
                FileScan::TooLarge(_) => Vec::new(),
                FileScan::ReadError => {
                    files_with_read_errors += 1;
                    Vec::new()
                }
                FileScan::Ast(found) => {
                    ast_classified_files += 1;
                    found
                }
                FileScan::Text { found, is_binary } => {
                    text_fallback_files += 1;
                    files_skipped_binary += usize::from(is_binary);
                    found
                }
            };
            let room = max_results - references.len();
            references.extend(found.into_iter().take(room));
            limit_reached = references.len() >= max_results;
            Ok(!limit_reached)
        },
    )?;
    crate::cancellation::finish_scan_progress(cancellation.as_ref(), files_scanned);

    let skipped_large_files_omitted = files_skipped_large.saturating_sub(skipped_large_files.len());
    let cancelled = cancellation
        .as_ref()
        .is_some_and(|token| token.is_cancelled());
    let complete =
        !limit_reached && !cancelled && files_with_read_errors == 0 && files_skipped_large == 0;
    let warnings = if references.is_empty() {
        filtered_scope_warnings(&search_paths, include_ignored, include_hidden)
    } else {
        Vec::new()
    };
    let mut limit_reason = limit_reached.then_some("max_results");
    let kept = items_that_fit(&references, MAX_OUTPUT_BYTES);
    if kept < references.len() {
        references.truncate(kept);
        limit_reached = true;
        limit_reason = Some("max_output_bytes");
    }
    let complete = complete && !limit_reached;
    let mut response = json!({
        "symbol": symbol,
        "root": display_root.as_deref().map(crate::common::normalize_display_path),
        "references": references,
        "reference_defaults": {
            "classification": "ast",
            "match_kind": "code",
            "line_truncated": false
        },
        "total_returned": references.len(),
        "complete": complete,
        "files_searched": files_scanned,
        "files_skipped_non_code": 0,
        "files_with_read_errors": files_with_read_errors,
        "files_skipped_large": files_skipped_large,
        "skipped_large_files": skipped_large_files,
        "skipped_large_files_omitted": skipped_large_files_omitted,
        "ast_classified_files": ast_classified_files,
        "text_fallback_files": text_fallback_files,
        "include_ignored": include_ignored,
        "include_hidden": include_hidden,
        "cancelled": cancelled,
        "limit_reached": limit_reached,
        "limit_reason": limit_reason
    });
    if !warnings.is_empty() {
        crate::common::insert_object_field(&mut response, "warnings", json!(warnings));
    }
    if files_skipped_binary > 0 {
        crate::common::insert_object_field(
            &mut response,
            "files_skipped_binary",
            json!(files_skipped_binary),
        );
    }
    let diagnostic_fields = &[
        "files_searched",
        "files_skipped_non_code",
        "files_with_read_errors",
        "files_skipped_large",
        "skipped_large_files",
        "skipped_large_files_omitted",
        "ast_classified_files",
        "text_fallback_files",
        "include_ignored",
        "include_hidden",
        "cancelled",
    ];
    let response = super::nest_diagnostics(
        response,
        if references.is_empty() {
            &diagnostic_fields[1..]
        } else {
            diagnostic_fields
        },
        verbose || !complete,
    );
    if output_format == OutputFormat::Compact {
        return Ok(json!({ "__mcp_raw_text": render_compact(&response) }));
    }
    Ok(response)
}

fn render_compact(response: &Value) -> String {
    let text = |value: &Value, key: &str| single_line(value[key].as_str().unwrap_or_default());
    let mut lines = vec![
        format!("root: {}", text(response, "root")),
        format!("total_returned: {}", response["total_returned"]),
        format!("complete: {}", response["complete"]),
    ];
    if let Some(reason) = response["limit_reason"].as_str() {
        lines.push(format!("limit_reason: {reason}"));
    }
    let mut current_file = None;
    for reference in response["references"].as_array().into_iter().flatten() {
        let file = reference["path"].as_str();
        if current_file != file {
            lines.push(format!("file: {}", text(reference, "path")));
            current_file = file;
        }
        let mut position = format!("{}:{}", reference["line"], reference["match_column"]);
        if reference["is_definition"] == true {
            position.push_str(" [definition]");
        }
        // Comments, strings, and matches in languages that cannot be classified.
        if let Some(kind) = reference["match_kind"].as_str() {
            position.push_str(&format!(" [{kind}]"));
        }
        lines.push(format!("{position}: {}", text(reference, "snippet")));
    }
    for field in ["warnings", "diagnostics"] {
        if let Some(value) = response.get(field) {
            lines.push(format!("{field}: {value}"));
        }
    }
    lines.join("\n")
}
