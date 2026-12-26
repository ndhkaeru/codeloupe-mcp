//! A result must not look complete when the tool could not read or parse part of its input.

use codeloupe_mcp::tools;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use tempfile::tempdir;

async fn call(name: &str, arguments: Value) -> Value {
    let response = tools::call_tool(json!({"name": name, "arguments": arguments}))
        .await
        .unwrap();
    serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn utf16(text: &str) -> Vec<u8> {
    let mut bytes = vec![0xff, 0xfe];
    bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    bytes
}

fn count(result: &Value, field: &str) -> usize {
    result[field]
        .as_array()
        .unwrap_or_else(|| panic!("{result:#}"))
        .len()
}

#[tokio::test]
async fn an_impl_block_does_not_hide_the_type_it_implements() {
    let directory = tempdir().unwrap();
    fs::write(
        directory.path().join("a.rs"),
        "pub struct Unit;\npub struct Tuple(u8);\nimpl Unit { fn a() {} }\nimpl Tuple { fn b() {} }\n",
    )
    .unwrap();
    for (symbol, line) in [("Unit", 1), ("Tuple", 2)] {
        let result = call(
            "find_definition",
            json!({"symbol": symbol, "paths": [directory.path()]}),
        )
        .await;
        let lines = result["definitions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|definition| definition["line"].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert!(lines.contains(&line), "{symbol}: {result:#}");
    }
}

#[tokio::test]
async fn symbol_tools_read_files_with_a_byte_order_mark() {
    let source = "struct first {};\nint compute(int value) { return value; }\nint used = compute(1); // compute\n";
    for (name, bytes) in [
        ("utf8", [b"\xef\xbb\xbf", source.as_bytes()].concat()),
        ("utf16", utf16(source)),
    ] {
        let directory = tempdir().unwrap();
        let path = directory.path().join("a.cpp");
        fs::write(&path, bytes).unwrap();
        let definition = call(
            "find_definition",
            json!({"symbol": "compute", "paths": [directory.path()]}),
        )
        .await;
        assert_eq!(
            count(&definition, "definitions"),
            1,
            "{name}: {definition:#}"
        );
        assert_eq!(definition["definitions"][0]["line"], 2, "{name}");
        assert_eq!(definition["definitions"][0]["match_column"], 5, "{name}");

        let first = call(
            "find_definition",
            json!({"symbol": "first", "paths": [directory.path()]}),
        )
        .await;
        assert_eq!(first["definitions"][0]["match_column"], 8, "{name}");

        let references = call(
            "find_references",
            json!({"symbol": "compute", "paths": [directory.path()]}),
        )
        .await;
        assert_eq!(
            count(&references, "references"),
            2,
            "{name}: {references:#}"
        );
        let declaration = &references["references"][0];
        assert_eq!(declaration["is_definition"], true, "{name}: {references:#}");

        let body = call(
            "read_symbol_body",
            json!({"symbol": "compute", "paths": [directory.path()]}),
        )
        .await;
        assert_eq!(
            body["content"], "int compute(int value) { return value; }",
            "{name}: {body:#}"
        );
        let symbols = call("get_symbols", json!({"path": path})).await;
        assert!(
            symbols.to_string().contains("compute"),
            "{name}: {symbols:#}"
        );
    }
}

#[tokio::test]
async fn a_nul_byte_does_not_hide_references() {
    let directory = tempdir().unwrap();
    let source = "const a = \"\0\";\nfunction target() {}\ntarget();\n";
    fs::write(directory.path().join("a.js"), source).unwrap();
    let result = call(
        "find_references",
        json!({"symbol": "target", "paths": [directory.path()]}),
    )
    .await;
    assert_eq!(count(&result, "references"), 2, "{result:#}");

    // Without a parser, a NUL byte marks the file as binary, and the result says so.
    fs::rename(
        directory.path().join("a.js"),
        directory.path().join("a.lua"),
    )
    .unwrap();
    for tool in ["find_references", "find_definition"] {
        let result = call(
            tool,
            json!({"symbol": "target", "paths": [directory.path()]}),
        )
        .await;
        assert_eq!(result["files_skipped_binary"], 1, "{tool}: {result:#}");
    }
}

#[tokio::test]
async fn cut_lines_that_cannot_be_continued_are_incomplete() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("long.txt");
    fs::write(&path, utf16(&"a".repeat(5_000))).unwrap();
    let result = call(
        "read_snippets",
        json!({"requests": [{"path": path, "start_line": 1, "end_line": 1, "max_bytes": 100}]}),
    )
    .await;
    assert_eq!(result["results"][0]["truncated"], true, "{result:#}");
    assert_eq!(result["complete"], false, "{result:#}");
    assert_eq!(result["truncated_results"], 1, "{result:#}");
}

#[cfg(windows)]
#[tokio::test]
async fn workspace_stats_reports_files_it_cannot_read() {
    use std::os::windows::fs::OpenOptionsExt;

    let directory = tempdir().unwrap();
    fs::write(directory.path().join("a.rs"), "a\nb\n").unwrap();
    fs::write(directory.path().join("b.rs"), "a\nb\n").unwrap();
    let _exclusive = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(directory.path().join("b.rs"))
        .unwrap();
    let result = call("workspace_stats", json!({"path": directory.path()})).await;
    assert_eq!(result["total_lines"], 2, "{result:#}");
    assert_eq!(result["line_counts_complete"], false, "{result:#}");
}

/// Nested comment openers make the Swift grammar follow hundreds of readings at once.
fn costly_swift(path: &Path) {
    let source = format!("func target() {{}}\n{}", "/*".repeat(1_500));
    fs::write(path, source).unwrap();
}

#[tokio::test]
async fn files_that_need_too_many_parse_steps_are_searched_as_text() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("a.swift");
    costly_swift(&path);
    let symbols = call("get_symbols", json!({"path": path})).await;
    assert_eq!(symbols["error"]["code"], "too_large", "{symbols:#}");

    let arguments = json!({"symbol": "target", "paths": [directory.path()]});
    let definition = call("find_definition", arguments.clone()).await;
    assert_eq!(
        definition["definitions"][0]["resolution"], "heuristic",
        "{definition:#}"
    );
    let references = call("find_references", arguments.clone()).await;
    assert_eq!(
        references["references"][0]["classification"], "text_fallback",
        "{references:#}"
    );
    let body = call("read_symbol_body", arguments).await;
    assert_eq!(body["match_source"], "heuristic", "{body:#}");

    // The response leaves out a validation that was skipped.
    let edited = call(
        "edit_files",
        json!({
            "files": [{
                "path": path,
                "edits": [{"find": "target", "replace": "renamed", "expected_replacements": 1}]
            }]
        }),
    )
    .await;
    assert_eq!(edited["files"][0]["replacements"], 1, "{edited:#}");
    assert_eq!(
        edited["files"][0]["syntax_validation"],
        Value::Null,
        "{edited:#}"
    );
}
