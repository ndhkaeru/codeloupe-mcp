//! What the tools accept, and what their responses claim.

use std::fs;
use std::path::Path;

use codeloupe_mcp::tools;
use serde_json::{Value, json};
use tempfile::tempdir;

async fn call(name: &str, arguments: Value) -> (Value, bool) {
    let (text, is_error) = call_text(name, arguments).await;
    (
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
        is_error,
    )
}

async fn call_text(name: &str, arguments: Value) -> (String, bool) {
    match tools::call_tool(json!({ "name": name, "arguments": arguments })).await {
        Ok(response) => (
            response["content"][0]["text"].as_str().unwrap().to_string(),
            response["isError"] == true,
        ),
        Err(error) => (format!("{error:#}"), true),
    }
}

async fn matched_lines(path: &Path, query: &str, mode: &str) -> Vec<u64> {
    let (found, is_error) = call(
        "text_search",
        json!({ "query": query, "mode": mode, "paths": [path] }),
    )
    .await;
    assert!(!is_error, "{query:?}: {found}");
    found["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["line"].as_u64().unwrap())
        .collect()
}

async fn exports(path: &Path) -> Vec<(String, Option<String>)> {
    let (found, is_error) = call("list_exports", json!({ "path": path })).await;
    assert!(!is_error, "{found}");
    found["exports"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["kind"].as_str().unwrap().to_string(),
                item["name"].as_str().map(str::to_string),
            )
        })
        .collect()
}

fn expected(items: &[(&str, &str)]) -> Vec<(String, Option<String>)> {
    items
        .iter()
        .map(|(kind, name)| {
            (
                kind.to_string(),
                (!name.is_empty()).then(|| name.to_string()),
            )
        })
        .collect()
}

#[tokio::test]
async fn text_search_anchors_match_at_the_ends_of_crlf_lines() {
    let dir = tempdir().unwrap();
    for (name, ending) in [("lf.txt", "\n"), ("crlf.txt", "\r\n")] {
        let path = dir.path().join(name);
        fs::write(&path, ["let a = 1;", "let b", "", "b let;"].join(ending)).unwrap();
        for (query, lines) in [
            (";$", vec![1, 4]),
            ("^let", vec![1, 2]),
            ("^$", vec![3]),
            (r"b$", vec![2]),
            (r"\s+$", vec![]),
            (r"b\s*let", vec![4]),
        ] {
            assert_eq!(
                matched_lines(&path, query, "regex").await,
                lines,
                "{name}: {query}"
            );
        }
        let carriage_returns = if ending == "\n" {
            vec![]
        } else {
            vec![1, 2, 3]
        };
        assert_eq!(
            matched_lines(&path, r"\r$", "regex").await,
            carriage_returns,
            "{name}"
        );
    }
    // The Windows-1252 reader must split lines in the same way.
    let legacy = dir.path().join("legacy.txt");
    fs::write(&legacy, b"caf\xe9;\r\nth\xe9\r\n").unwrap();
    assert_eq!(matched_lines(&legacy, "é;$", "regex").await, [1]);
    assert_eq!(matched_lines(&legacy, "é$", "regex").await, [2]);
}

#[tokio::test]
async fn text_search_keeps_trailing_spaces_and_rejects_line_breaks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("a.txt");
    fs::write(&path, "return value\nreturning\nreturn\n").unwrap();
    assert_eq!(matched_lines(&path, "return ", "literal").await, [1]);
    assert_eq!(
        matched_lines(&path, "return\r\n", "literal").await,
        [1, 2, 3]
    );

    for (query, mode) in [
        ("value\nreturning", "literal"),
        ("value\nreturning", "regex"),
        (r"value\nreturning", "regex"),
        (" \t", "literal"),
    ] {
        let (error, is_error) = call_text(
            "text_search",
            json!({ "query": query, "mode": mode, "paths": [path] }),
        )
        .await;
        assert!(is_error, "{mode} {query:?}: {error}");
    }
}

#[tokio::test]
async fn text_search_reports_files_that_it_cannot_search_as_text() {
    let dir = tempdir().unwrap();
    let binary = dir.path().join("data.bin");
    fs::write(&binary, b"\x00\x01needle\n").unwrap();
    fs::write(dir.path().join("a.txt"), "nothing\n").unwrap();

    let (found, _) = call(
        "text_search",
        json!({ "query": "needle", "paths": [binary] }),
    )
    .await;
    assert_eq!(found["total_returned"], 0, "{found}");
    let text = found.to_string();
    assert!(text.contains("\"files_skipped_binary\":1"), "{text}");
    assert!(text.contains("contains NUL bytes"), "{text}");

    let (found, _) = call(
        "text_search",
        json!({ "query": "needle", "paths": [dir.path()], "verbose": true }),
    )
    .await;
    let text = found.to_string();
    assert!(text.contains("\"files_skipped_binary\":1"), "{text}");
    assert!(!text.contains("contains NUL bytes"), "{text}");
}

#[tokio::test]
async fn list_exports_names_every_javascript_export() {
    let dir = tempdir().unwrap();
    let module = dir.path().join("module.ts");
    fs::write(
        &module,
        r#"export const a = 1, b = 2;
export const { c, d: renamed, ...others } = value;
export const [first, , second = 3] = list;
export async function* stream() { return "from 'nowhere'"; }
export abstract class Shape { export: string; }
export declare function declared(): void;
export namespace Outer { export const inner = 1; export namespace Deep { export type T = 1; } }
export { a as z, b } from "./other";
export * from './star';
export { a };
export default class Main {}
"#,
    )
    .unwrap();
    assert_eq!(
        exports(&module).await,
        expected(&[
            ("declaration", "a"),
            ("declaration", "b"),
            ("declaration", "c"),
            ("declaration", "renamed"),
            ("declaration", "others"),
            ("declaration", "first"),
            ("declaration", "second"),
            ("declaration", "stream"),
            ("declaration", "Shape"),
            ("declaration", "declared"),
            ("declaration", "Outer"),
            ("declaration", "Outer.inner"),
            ("declaration", "Outer.Deep"),
            ("declaration", "Outer.Deep.T"),
            ("reexport", ""),
            ("reexport", ""),
            ("named", ""),
            ("default", "Main"),
        ])
    );
    let (found, _) = call("list_exports", json!({ "path": module })).await;
    let sources = found["exports"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["source"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(sources, ["./other", "./star"]);

    let value = dir.path().join("value.js");
    fs::write(&value, "const main = 1;\nexport default main;\n").unwrap();
    assert_eq!(exports(&value).await, expected(&[("default", "")]));
}

#[tokio::test]
async fn list_exports_finds_commonjs_exports() {
    let dir = tempdir().unwrap();
    let module = dir.path().join("module.cjs");
    fs::write(
        &module,
        r#"module.exports = { a, b: 1, c() {} };
exports.d = 1;
module.exports.e = exports.f = 2;
exports = module.exports = main;
other.exports.g = 3;
function setup() { exports.hidden = 1; }
"#,
    )
    .unwrap();
    assert_eq!(
        exports(&module).await,
        expected(&[
            ("commonjs", "a"),
            ("commonjs", "b"),
            ("commonjs", "c"),
            ("commonjs", "d"),
            ("commonjs", "e"),
            ("commonjs", "f"),
            ("commonjs", ""),
        ])
    );
}

#[tokio::test]
async fn list_exports_reads_swift_visibility_after_attributes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("Api.swift");
    fs::write(
        &path,
        "@available(iOS 13, *)\n@objc\npublic class Api {}\npublic typealias Id = Int\nfunc label(public: Int) {}\n",
    )
    .unwrap();
    let (found, _) = call("list_exports", json!({ "path": path })).await;
    assert_eq!(
        exports(&path).await,
        expected(&[("public_class", "Api"), ("public_typealias", "Id")])
    );
    assert_eq!(
        found["exports"][0]["statement"], "public class Api {}",
        "{found}"
    );
}

#[tokio::test]
async fn a_missing_file_is_not_reported_as_an_unsupported_language() {
    let dir = tempdir().unwrap();
    for name in ["list_exports", "list_imports", "get_symbols"] {
        let (error, is_error) =
            call_text(name, json!({ "path": dir.path().join("missing.rs") })).await;
        assert!(is_error);
        assert!(error.contains("does not exist"), "{name}: {error}");
    }
}

#[tokio::test]
async fn arguments_that_can_only_be_mistakes_are_rejected() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("a.txt");
    fs::write(&path, "a\n").unwrap();
    for (name, arguments) in [
        ("text_search", json!({ "query": "a", "paths": [] })),
        ("fuzzy_find", json!({ "query": "a", "paths": [] })),
        ("fuzzy_find", json!({ "query": "a", "max_results": -1 })),
        (
            "project_map",
            json!({ "path": dir.path(), "max_depth": -1 }),
        ),
        (
            "project_map",
            json!({ "path": dir.path(), "max_children_per_dir": 0 }),
        ),
        (
            "workspace_stats",
            json!({ "path": dir.path(), "max_files": 0 }),
        ),
        ("read_file_range", json!({ "path": path, "max_lines": -5 })),
        ("read_file_range", json!({ "path": path, "end_line": 0 })),
        (
            "read_snippets",
            json!({ "requests": [{ "path": path, "max_bytes": -1 }] }),
        ),
    ] {
        let (response, is_error) = call(name, arguments.clone()).await;
        assert!(is_error, "{name} {arguments}: {response}");
    }
}

#[tokio::test]
async fn read_snippets_reports_the_batch_limit_only_where_it_cut_a_result() {
    let dir = tempdir().unwrap();
    let short = dir.path().join("short.txt");
    let long = dir.path().join("long.txt");
    fs::write(&short, "one\n").unwrap();
    fs::write(&long, "0123456789\n".repeat(200)).unwrap();
    let (found, is_error) = call(
        "read_snippets",
        json!({ "requests": [{ "path": short }, { "path": long }], "max_total_bytes": 1000 }),
    )
    .await;
    assert!(!is_error, "{found}");
    assert!(
        found["results"][0].get("batch_limit_applied").is_none(),
        "{found}"
    );
    assert_eq!(found["results"][1]["batch_limit_applied"], true, "{found}");
}

#[tokio::test]
async fn edit_file_counts_replacements_only_when_it_replaces_text() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("a.txt");
    fs::write(&path, "a a\n").unwrap();
    let (appended, _) = call(
        "edit_file",
        json!({ "path": path, "mode": "append", "content": "b\n" }),
    )
    .await;
    assert!(appended["sha256_after"].is_string(), "{appended}");
    assert!(appended.get("replacements").is_none(), "{appended}");
    let (replaced, _) = call(
        "edit_file",
        json!({ "path": path, "mode": "find_replace", "find": "a", "replace": "c", "replace_all": true }),
    )
    .await;
    assert_eq!(replaced["replacements"], 2, "{replaced}");
}

#[tokio::test]
async fn one_low_risk_warning_covers_every_path_of_a_call() {
    let dir = tempdir().unwrap();
    let steps = (0..3)
        .map(|index| {
            json!({ "op": "create", "path": dir.path().join(format!("{index}.txt")), "content": "x" })
        })
        .collect::<Vec<_>>();
    let (created, is_error) = call("edit_files", json!({ "operations": steps })).await;
    assert!(!is_error, "{created}");
    let warnings = created["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{created}");
    let warning = warnings[0].as_str().unwrap();
    assert!(warning.starts_with("low write risk:"), "{warning}");
    assert!(warning.ends_with("0.txt and 2 more paths"), "{warning}");
}

#[tokio::test]
async fn search_paths_can_contain_brackets_and_the_verbatim_prefix() {
    let dir = tempdir().unwrap();
    let route = dir.path().join("app").join("[id]");
    fs::create_dir_all(&route).unwrap();
    fs::write(route.join("page.tsx"), "needle\n").unwrap();
    let mut paths = vec![route.display().to_string()];
    if cfg!(windows) {
        paths.push(route.canonicalize().unwrap().display().to_string());
    }
    for path in paths {
        assert_eq!(
            matched_lines(Path::new(&path), "needle", "literal").await,
            [1],
            "{path}"
        );
    }
    let (error, is_error) = call_text(
        "text_search",
        json!({ "query": "needle", "paths": [dir.path().join("*.tsx")] }),
    )
    .await;
    assert!(is_error && error.contains("glob syntax"), "{error}");
}

#[tokio::test]
async fn writing_through_a_link_keeps_the_link() {
    let dir = tempdir().unwrap();
    let target = dir.path().join("target.txt");
    let link = dir.path().join("link.txt");
    fs::write(&target, "zero\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &link).unwrap();
    #[cfg(windows)]
    if std::os::windows::fs::symlink_file(&target, &link).is_err() {
        // Creating links needs a privilege that not every Windows account has.
        return;
    }
    for (name, arguments, expected) in [
        (
            "edit_file",
            json!({ "path": link, "mode": "replace", "content": "one\n" }),
            "one\n",
        ),
        (
            "create_file",
            json!({ "path": link, "overwrite": true, "content": "two\n" }),
            "two\n",
        ),
        (
            "edit_files",
            json!({ "files": [{ "path": link, "edits": [
                { "find": "two", "replace": "three", "expected_replacements": 1 }
            ] }] }),
            "three\n",
        ),
        (
            "convert_file_format",
            json!({ "path": link, "target_encoding": "UTF-8", "target_line_ending": "crlf" }),
            "three\r\n",
        ),
    ] {
        let (response, is_error) = call(name, arguments).await;
        assert!(!is_error, "{name}: {response}");
        assert!(
            response["warnings"].to_string().contains("symlink"),
            "{name}: {response}"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), expected, "{name}");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "{name}"
        );
    }
}

#[tokio::test]
async fn files_with_the_longest_possible_name_can_be_written() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("n".repeat(255));
    let (created, is_error) = call("create_file", json!({ "path": path, "content": "a\n" })).await;
    if fs::write(&path, "a\n").is_err() {
        // The whole path is too long for this computer's settings.
        return;
    }
    assert!(!is_error, "{created}");
    let (edited, is_error) = call(
        "edit_file",
        json!({ "path": path, "mode": "append", "content": "b\n" }),
    )
    .await;
    assert!(!is_error, "{edited}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "a\nb\n");
    for field in ["streams_preserved", "permissions_preserved"] {
        assert_ne!(edited[field], false, "{edited}");
    }
}

/// Files up to 512 KiB are read once, larger ones in pieces.
#[tokio::test]
async fn text_search_treats_small_and_large_files_alike() {
    let dir = tempdir().unwrap();
    let line = b"padding padding padding padding\n";
    for (size, count) in [("small", 10), ("large", 40_000)] {
        let padding = line.repeat(count);
        let files: [(&str, &[u8], &[u64]); 4] = [
            ("utf8", "caf\u{e9}\n".as_bytes(), &[1]),
            ("latin1", b"caf\xe9\n", &[1]),
            ("utf16", b"\xff\xfec\0a\0f\0\xe9\0\n\0", &[1]),
            ("binary", b"\0caf\xe9\n", &[]),
        ];
        for (name, start, expected) in files {
            let path = dir.path().join(format!("{name}-{size}.txt"));
            let mut content = start.to_vec();
            if name == "utf16" {
                content.extend(padding.iter().flat_map(|byte| [*byte, 0]));
            } else {
                content.extend_from_slice(&padding);
            }
            fs::write(&path, content).unwrap();
            let lines = matched_lines(&path, "caf\u{e9}", "literal").await;
            assert_eq!(lines, expected, "{name} {size}");
        }
    }
}

#[tokio::test]
async fn workspace_stats_lists_the_largest_files() {
    let dir = tempdir().unwrap();
    let sizes = (0..12).chain([100, 90, 95, 90]).collect::<Vec<usize>>();
    for (index, size) in sizes.iter().enumerate() {
        fs::write(
            dir.path().join(format!("{index:02}.txt")),
            "x".repeat(*size),
        )
        .unwrap();
    }
    let (stats, is_error) = call("workspace_stats", json!({ "path": dir.path() })).await;
    assert!(!is_error, "{stats}");
    let largest = stats["largest_files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        largest,
        [
            "12.txt", "14.txt", "13.txt", "15.txt", "11.txt", "10.txt", "09.txt", "08.txt",
            "07.txt", "06.txt"
        ]
    );
}

/// The files are read by several threads.
#[tokio::test]
async fn limited_symbol_results_are_the_first_ones_in_path_order() {
    let dir = tempdir().unwrap();
    for index in 0..600 {
        let path = dir.path().join(format!("f{index:03}.rs"));
        fs::write(path, "fn other() {}\nfn target() {}\n").unwrap();
    }
    for (tool, field, limit) in [
        ("find_definition", "definitions", 20),
        ("find_references", "references", 200),
    ] {
        let (found, is_error) =
            call(tool, json!({ "symbol": "target", "paths": [dir.path()] })).await;
        assert!(!is_error, "{found}");
        let paths = found[field]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["path"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        let expected = (0..limit)
            .map(|index| format!("f{index:03}.rs"))
            .collect::<Vec<_>>();
        assert_eq!(paths, expected, "{tool}");
        assert_eq!(found["complete"], false, "{tool}");
    }
}

#[tokio::test]
async fn a_transfer_names_the_hash_that_is_missing() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("a.txt");
    let destination = dir.path().join("b.txt");
    fs::write(&source, "a\n").unwrap();
    fs::write(&destination, "b\n").unwrap();
    let (hash, _) = call("file_hash", json!({ "path": source })).await;
    let (failed, is_error) = call(
        "edit_files",
        json!({ "operations": [{
            "op": "transfer", "action": "copy", "source": source, "destination": destination,
            "start_line": 1, "end_line": 1, "insert_before_line": 1, "expected_hash": hash["sha256"]
        }] }),
    )
    .await;
    assert!(is_error, "{failed}");
    assert!(
        failed
            .to_string()
            .contains("require destination_expected_hash"),
        "{failed}"
    );
}
