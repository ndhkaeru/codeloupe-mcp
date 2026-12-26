use anyhow::{Context, Result};
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, SearcherBuilder};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::limits::{DEFAULT_AST_FILE_SIZE_BYTES, MAX_SKIPPED_FILE_DETAILS};
use crate::tools::{
    ast_support::{
        ParseLimitExceeded, SymbolStrength, can_declare_symbol, detect_language,
        find_symbol_candidates, parse_source, read_source, scan_candidate_code_files,
        symbol_basename, whole_symbol_pattern,
    },
    path_filters::filtered_scope_warnings,
    search_snippet::{LossyMatchSink, render_match_range},
};

const MAX_FILE_SIZE_BYTES: u64 = DEFAULT_AST_FILE_SIZE_BYTES;
const MAX_RESULTS: usize = 20;
const DEFAULT_MAX_LINE_LENGTH: usize = 240;
const MAX_LINE_LENGTH: usize = 4_000;

pub fn schema() -> Value {
    json!({
        "name": "find_definition",
        "title": "Find definition",
        "description": "Find symbol declarations, including types, functions, constants, fields, and enum members but not local variables, with Tree-sitter for Rust, JavaScript/TypeScript, Python, C, C++, Go, Java, C#, PHP, Ruby, Swift, and Objective-C. Unsupported code extensions use a case-sensitive regex fallback labeled as heuristic.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "symbol": { "type": "string", "description": "Case-sensitive symbol name to locate, such as a function, method, type, class, or qualified name." },
                "paths": { "type": "array", "items": { "type": "string" }, "description": "Search roots or files. Defaults to the active workspace. Scope this for large repositories." },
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
        .context("find_definition background task failed to join")?
}

fn execute_blocking(args: Value) -> Result<Value> {
    let symbol = args
        .get("symbol")
        .and_then(|v| v.as_str())
        .context("Missing symbol")?;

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
            "No valid search path found for find_definition"
        ));
    }
    let display_root = crate::common::common_path_root(&search_paths);
    let cancellation = crate::cancellation::token_for_scan(&args, &search_paths);
    let max_line_length = args
        .get("max_line_length")
        .and_then(Value::as_u64)
        .map(|value| (value as usize).clamp(1, MAX_LINE_LENGTH))
        .unwrap_or(DEFAULT_MAX_LINE_LENGTH);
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
    let suppress_filter_hints = args
        .get("_suppress_filter_hints")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let basename = symbol_basename(symbol);
    let escaped_symbol = whole_symbol_pattern(basename, &regex::escape(basename));
    let pattern_str = format!(
        r"(?:\b(?i:fn|pub\s+fn|def|class|struct|enum|trait|interface|protocol|actor|extension|type|function|func|const|let|var|void|int|bool|auto|static)\s+{escaped_symbol}|@(?i:interface|implementation|protocol)\s+{escaped_symbol})"
    );

    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(false)
        .build(&pattern_str)
        .context("Invalid regex pattern")?;
    let mut definitions = Vec::new();
    // Fields, enum members, and similar matches come last and are the first to be dropped.
    let mut details = Vec::new();
    let mut details_dropped = false;
    let mut files_scanned = 0usize;
    let mut files_with_read_errors = 0usize;
    let mut files_skipped_large = 0usize;
    let mut skipped_large_files = Vec::new();
    let mut limit_reached = false;
    let mut ast_files_scanned = 0usize;
    let mut heuristic_files_scanned = 0usize;
    let mut files_skipped_binary = 0usize;

    let display_path =
        |path: &Path| crate::common::display_path_relative_to(path, display_root.as_deref());
    let visit_stats = scan_candidate_code_files(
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
                max_line_length,
                display_root.as_deref(),
            )
        },
        |candidate, scan| {
            if let FileScan::TooLarge(size) = scan {
                files_skipped_large += 1;
                if skipped_large_files.len() < MAX_SKIPPED_FILE_DETAILS {
                    skipped_large_files.push(json!({
                        "path": display_path(candidate),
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
            match scan {
                FileScan::TooLarge(_) => {}
                FileScan::ReadError => files_with_read_errors += 1,
                FileScan::Ast(found) => {
                    ast_files_scanned += 1;
                    for (strength, definition) in found {
                        if strength == SymbolStrength::Detail {
                            if details.len() < MAX_RESULTS {
                                details.push(definition);
                            } else {
                                details_dropped = true;
                            }
                            continue;
                        }
                        definitions.push(definition);
                        if definitions.len() >= MAX_RESULTS {
                            break;
                        }
                    }
                }
                FileScan::Heuristic { found, is_binary } => {
                    heuristic_files_scanned += 1;
                    files_skipped_binary += usize::from(is_binary);
                    let room = MAX_RESULTS - definitions.len();
                    definitions.extend(found.into_iter().take(room));
                }
            }
            limit_reached = definitions.len() >= MAX_RESULTS;
            Ok(!limit_reached)
        },
    )?;
    crate::cancellation::finish_scan_progress(cancellation.as_ref(), files_scanned);
    let room = MAX_RESULTS.saturating_sub(definitions.len());
    limit_reached |= details_dropped || details.len() > room;
    definitions.extend(details.into_iter().take(room));

    let skipped_large_files_omitted = files_skipped_large.saturating_sub(skipped_large_files.len());
    let cancelled = cancellation
        .as_ref()
        .is_some_and(|token| token.is_cancelled());
    let complete =
        !limit_reached && !cancelled && files_with_read_errors == 0 && files_skipped_large == 0;
    let indexed_at = crate::indexer::path_index_ages_for_paths(&search_paths);
    let index_used = visit_stats.indexed_roots_used > 0;
    let index_complete =
        index_used && !indexed_at.is_empty() && indexed_at.iter().all(|item| item.complete);
    let index_age_secs = indexed_at
        .iter()
        .filter_map(|item| item.index_age_secs)
        .max();
    let warnings = if definitions.is_empty() && !suppress_filter_hints {
        filtered_scope_warnings(&search_paths, include_ignored, include_hidden)
    } else {
        Vec::new()
    };
    let mut response = json!({
        "symbol": symbol,
        "root": display_root.as_deref().map(crate::common::normalize_display_path),
        "definitions": definitions,
        "total_returned": definitions.len(),
        "complete": complete,
        "search_strategy": visit_stats.search_strategy(),
        "index_used": index_used,
        "index_complete": index_complete,
        "index_age_secs": index_age_secs,
        "indexed_at": indexed_at,
        "direct_files_considered": visit_stats.direct_files_considered,
        "indexed_roots_used": visit_stats.indexed_roots_used,
        "filesystem_roots_walked": visit_stats.filesystem_roots_walked,
        "include_ignored": include_ignored,
        "include_hidden": include_hidden,
        "files_searched": files_scanned,
        "files_skipped_non_code": 0,
        "files_with_read_errors": files_with_read_errors,
        "files_skipped_large": files_skipped_large,
        "skipped_large_files": skipped_large_files,
        "skipped_large_files_omitted": skipped_large_files_omitted,
        "ast_files_scanned": ast_files_scanned,
        "heuristic_files_scanned": heuristic_files_scanned,
        "cancelled": cancelled,
        "limit_reached": limit_reached,
        "limit_reason": if limit_reached { Some("max_results") } else { None }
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
        "ast_files_scanned",
        "heuristic_files_scanned",
        "search_strategy",
        "index_used",
        "index_complete",
        "index_age_secs",
        "indexed_at",
        "direct_files_considered",
        "indexed_roots_used",
        "filesystem_roots_walked",
        "include_ignored",
        "include_hidden",
        "cancelled",
    ];
    Ok(super::nest_diagnostics(
        response,
        if definitions.is_empty() {
            &diagnostic_fields[1..]
        } else {
            diagnostic_fields
        },
        verbose || !complete,
    ))
}

enum FileScan {
    TooLarge(u64),
    ReadError,
    Ast(Vec<(SymbolStrength, Value)>),
    Heuristic { found: Vec<Value>, is_binary: bool },
}

/// Finds declarations with a pattern, in a file without a syntax tree.
fn scan_file_heuristically(
    path: &Path,
    matcher: &RegexMatcher,
    max_line_length: usize,
    display_path: impl FnOnce() -> String,
) -> FileScan {
    let mut searcher = SearcherBuilder::new()
        .binary_detection(BinaryDetection::quit(0))
        .line_number(true)
        .build();
    let mut sink = LossyMatchSink::new(matcher, MAX_RESULTS, max_line_length);
    if searcher.search_path(matcher, path, &mut sink).is_err() {
        return FileScan::ReadError;
    }
    let is_binary = sink.is_binary;
    let matches = sink.into_matches();
    if matches.is_empty() {
        return FileScan::Heuristic {
            found: Vec::new(),
            is_binary,
        };
    }
    let display_path = display_path();
    let found = matches
        .into_iter()
        .map(|matched| {
            json!({
                "path": display_path,
                "line": matched.line,
                "snippet": matched.text,
                "line_truncated": matched.line_truncated,
                "match_column": matched.match_column,
                "resolution": "heuristic"
            })
        })
        .collect();
    FileScan::Heuristic { found, is_binary }
}

fn scan_file(
    path: &Path,
    symbol: &str,
    matcher: &RegexMatcher,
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
    let display_path = || crate::common::display_path_relative_to(path, display_root);

    if detect_language(path).is_none() {
        return scan_file_heuristically(path, matcher, max_line_length, display_path);
    }

    let Ok(source) = read_source(path) else {
        return FileScan::ReadError;
    };
    if !can_declare_symbol(&source, symbol) {
        return FileScan::Ast(Vec::new());
    }
    let parsed = match parse_source(path, source) {
        Ok(Some(parsed)) => parsed,
        Err(error) if error.is::<ParseLimitExceeded>() => {
            return scan_file_heuristically(path, matcher, max_line_length, display_path);
        }
        _ => return FileScan::ReadError,
    };
    let display_path = display_path();
    let found = find_symbol_candidates(parsed.tree.root_node(), &parsed.source, symbol, None)
        .into_iter()
        .map(|matched| {
            let declaration_start = matched.node.start_byte();
            let line_start = parsed.source[..declaration_start]
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map(|offset| offset + 1)
                .unwrap_or(0);
            let line_end = parsed.source[declaration_start..]
                .iter()
                .position(|byte| *byte == b'\n')
                .map(|offset| declaration_start + offset)
                .unwrap_or(parsed.source.len());
            let line_bytes = &parsed.source[line_start..line_end];
            let relative_declaration_start = declaration_start - line_start;
            let match_start = line_bytes[relative_declaration_start..]
                .windows(matched.name.len())
                .position(|window| window == matched.name.as_bytes())
                .map(|offset| relative_declaration_start + offset)
                .unwrap_or(relative_declaration_start);
            let rendered = render_match_range(
                line_bytes,
                match_start,
                match_start + matched.name.len(),
                max_line_length,
            );
            let definition = json!({
                "path": display_path,
                "line": matched.node.start_position().row + 1,
                "name": matched.name,
                "qualified_name": matched.qualified_name,
                "kind": matched.node.kind(),
                "language": parsed.language_name,
                "snippet": rendered.text,
                "line_truncated": rendered.line_truncated,
                "match_column": rendered.match_column,
                "resolution": "ast"
            });
            (matched.strength, definition)
        })
        .collect();
    FileScan::Ast(found)
}
