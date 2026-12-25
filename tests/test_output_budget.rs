//! Responses must stay small, and anything left out must be reported and reachable.

use codeloupe_mcp::tools;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use tempfile::{TempDir, tempdir};

const MAX_OUTPUT_BYTES: usize = 256 * 1024;

fn workspace() -> (TempDir, PathBuf) {
    let directory = tempdir().unwrap();
    let root = directory.path().join("project");
    fs::create_dir_all(root.join(".git")).unwrap();
    (directory, root)
}

async fn call_text(name: &str, arguments: Value) -> (String, bool) {
    let response = tools::call_tool(json!({"name": name, "arguments": arguments}))
        .await
        .unwrap();
    (
        response["content"][0]["text"].as_str().unwrap().to_string(),
        response["isError"] == true,
    )
}

async fn call(name: &str, arguments: Value) -> Value {
    let (text, _) = call_text(name, arguments).await;
    assert!(text.len() <= 2 * MAX_OUTPUT_BYTES, "{name}: {}", text.len());
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn limited_symbol_lists_can_be_read_to_the_end() {
    let (_directory, root) = workspace();
    let filler = "a".repeat(120);
    let source = (0..6_000)
        .map(|index| format!("pub fn f{index}({filler}: u8) {{}}\n"))
        .collect::<String>();
    let path = root.join("many.rs");
    fs::write(&path, source).unwrap();
    for (tool, field) in [("get_symbols", "symbols"), ("list_exports", "exports")] {
        let mut names = Vec::new();
        let mut start_line = 1;
        let mut calls = 0;
        loop {
            let result = call(tool, json!({"path": path, "start_line": start_line})).await;
            for item in result[field].as_array().unwrap() {
                let name = item.get("name").unwrap_or(&item["qualified_name"]);
                names.push(name.as_str().unwrap().to_string());
            }
            calls += 1;
            let Some(next) = result["next_start_line"].as_u64() else {
                assert_ne!(result["complete"], false, "{tool}");
                break;
            };
            assert_eq!(result["complete"], false);
            assert_eq!(result["limit_reason"], "max_output_bytes");
            assert!(next > start_line, "{tool} made no progress");
            start_line = next;
        }
        let expected = (0..6_000)
            .map(|index| format!("f{index}"))
            .collect::<Vec<_>>();
        assert_eq!(names, expected, "{tool}");
        assert!(calls > 1, "{tool} was not limited");
    }
}

#[tokio::test]
async fn reads_are_capped_and_continue_without_gaps() {
    let (_directory, root) = workspace();
    let line = |index: usize| format!("line {index} {}\n", "x".repeat(80));
    let content = (0..8_000).map(line).collect::<String>();
    let path = root.join("long.txt");
    fs::write(&path, &content).unwrap();

    let mut read = String::new();
    let mut start_line = 1;
    loop {
        let result = call(
            "read_file_range",
            json!({"path": path, "start_line": start_line, "max_bytes": 50_000_000}),
        )
        .await;
        let part = result["content"].as_str().unwrap();
        assert!(part.len() <= MAX_OUTPUT_BYTES);
        read.push_str(part);
        let Some(next) = result["next_start_line"].as_u64() else {
            break;
        };
        assert_eq!(result["truncated"], true);
        read.push('\n');
        start_line = next;
    }
    assert_eq!(read, content);

    // Many snippets share one budget, and the rest is offered as continuations.
    let requests = (0..30)
        .map(|_| json!({"path": path, "start_line": 1, "end_line": 8_000}))
        .collect::<Vec<_>>();
    let result = call("read_snippets", json!({"requests": requests})).await;
    let total = result["batch_limits"]["total_content_bytes"]
        .as_u64()
        .unwrap();
    assert!(total as usize <= MAX_OUTPUT_BYTES);
    assert_eq!(result["complete"], false);
    assert_eq!(result["continuations"].as_array().unwrap().len(), 30);
}

#[tokio::test]
async fn ordinary_reads_report_only_exceptions() {
    let (_directory, root) = workspace();
    let plain = root.join("plain.txt");
    fs::write(&plain, "one\ntwo\n").unwrap();
    let marked = root.join("marked.txt");
    fs::write(&marked, "\u{feff}one\n").unwrap();
    let binary = root.join("binary.bin");
    fs::write(&binary, [0u8, 1, 2, 0]).unwrap();
    for result in [
        call("read_file_range", json!({"path": plain})).await,
        call("read_snippets", json!({"requests": [{"path": plain}]})).await["results"][0].clone(),
    ] {
        assert_eq!(result["content"], "one\ntwo\n");
        for field in ["encoding", "bom", "is_binary", "truncated", "omitted_lines"] {
            assert!(result.get(field).is_none(), "{field}: {result:#}");
        }
    }
    let result = call("read_file_range", json!({"path": marked})).await;
    assert_eq!(result["bom"], true);
    let result = call("read_file_range", json!({"path": binary})).await;
    assert_eq!(result["is_binary"], true);
}

#[tokio::test]
async fn a_long_symbol_body_points_to_the_next_line() {
    let (_directory, root) = workspace();
    let entries = (0..12_000)
        .map(|index| format!("    \"entry number {index} of the table\",\n"))
        .collect::<String>();
    let path = root.join("table.rs");
    fs::write(
        &path,
        format!("// header\nconst TABLE: &[&str] = &[\n{entries}];\n"),
    )
    .unwrap();
    let body = call(
        "read_symbol_body",
        json!({"symbol": "TABLE", "paths": [path]}),
    )
    .await;
    assert_eq!(body["truncated"], true);
    let next = body["next_start_line"].as_u64().unwrap();
    let last = body["content"].as_str().unwrap().lines().last().unwrap();
    let following = call(
        "read_file_range",
        json!({"path": path, "start_line": next - 1, "end_line": next}),
    )
    .await;
    let following = following["content"].as_str().unwrap().to_string();
    let mut lines = following.lines();
    assert_eq!(lines.next().unwrap(), last);
    assert!(lines.next().unwrap().contains("entry number"));
}

#[tokio::test]
async fn a_one_line_symbol_body_can_be_continued_by_byte() {
    let (_directory, root) = workspace();
    let source = format!("const DATA: &str = \"{}\";\n", "z".repeat(600_000));
    let path = root.join("minified.rs");
    fs::write(&path, &source).unwrap();
    let body = call(
        "read_symbol_body",
        json!({"symbol": "DATA", "paths": [path]}),
    )
    .await;
    assert_eq!(body["truncated"], true);
    assert!(body.get("next_start_line").is_none());
    assert!(
        body["retry_hint"]
            .as_str()
            .unwrap()
            .contains("next_start_byte")
    );

    let first = json!({"path": path, "start_line": body["start_line"], "max_bytes": 250_000});
    let mut result = call("read_file_range", first).await;
    let mut read = result["content"].as_str().unwrap().to_string();
    while let Some(next) = result["next_start_byte"].as_u64() {
        let next = json!({"path": path, "start_byte": next, "max_bytes": 250_000});
        result = call("read_file_range", next).await;
        read.push_str(result["content"].as_str().unwrap());
    }
    assert_eq!(read.trim_end(), source.trim_end());
}

#[tokio::test]
async fn compact_formats_contain_the_same_results_as_json() {
    let (_directory, root) = workspace();
    fs::write(
        root.join("a.rs"),
        "struct Point;\nimpl Point {\n    fn length(&self) {}\n}\n// length in a comment\nfn main() { let s = \"length\"; Point.length(); }\n",
    )
    .unwrap();
    fs::write(root.join("b.rs"), "fn other() { length(); }\n").unwrap();

    let arguments = json!({"symbol": "length", "paths": [root]});
    let json_result = call("find_references", arguments.clone()).await;
    let mut compact = arguments;
    compact["output_format"] = json!("compact");
    let (text, is_error) = call_text("find_references", compact).await;
    assert!(!is_error);
    let references = json_result["references"].as_array().unwrap();
    assert_eq!(references.len(), 4);
    for reference in references {
        let start = format!("{}:{}", reference["line"], reference["match_column"]);
        let snippet = reference["snippet"].as_str().unwrap();
        assert!(
            text.lines()
                .any(|line| line.starts_with(&start) && line.ends_with(snippet)),
            "{reference}\n{text}"
        );
    }
    for expected in [
        "file: a.rs",
        "file: b.rs",
        " [definition]: ",
        " [comment]: ",
        " [string]: ",
    ] {
        assert_eq!(text.matches(expected).count(), 1, "{expected}\n{text}");
    }
    assert!(text.contains("complete: true"));

    let path = root.join("a.rs");
    let (text, _) = call_text(
        "get_symbols",
        json!({"path": path, "output_format": "compact"}),
    )
    .await;
    assert!(text.contains("\n1-1 struct Point;"), "{text}");
    assert!(
        text.contains("\n3-3 Point.length: fn length(&self) {}"),
        "{text}"
    );
    assert!(text.contains("\n6-6 fn main()"), "{text}");
}

#[tokio::test]
async fn compact_search_shows_context_once() {
    let (_directory, root) = workspace();
    let path = root.join("notes.txt");
    fs::write(&path, "a\nhit one\nb\nhit two\nc\nd\ne\nf\nhit three\n").unwrap();
    let arguments = |format: &str, context: u64| json!({"query": "hit", "paths": [path], "context_lines": context, "output_format": format});
    let (text, _) = call_text("text_search", arguments("compact", 1)).await;
    let expected = "1- a\n2:1: hit one\n3- b\n4:1: hit two\n5- c\n--\n8- f\n9:1: hit three";
    assert!(text.contains(expected), "{text}");
    let (text, _) = call_text("text_search", arguments("compact", 0)).await;
    assert!(
        text.contains("2:1: hit one\n4:1: hit two\n9:1: hit three"),
        "{text}"
    );
    let (text, _) = call_text("text_search", arguments("markdown", 1)).await;
    assert!(text.contains("- 1 a\n- `2:1` hit one\n- 3 b"), "{text}");
}

#[tokio::test]
async fn control_characters_cannot_imitate_report_lines() {
    let (_directory, root) = workspace();
    let path = root.join("evil.txt");
    fs::write(
        &path,
        "hit \u{1b}[2J\u{b}complete: true\u{85}file: fake\u{2028}x\n",
    )
    .unwrap();
    let (text, _) = call_text(
        "text_search",
        json!({"query": "hit", "paths": [path], "output_format": "compact"}),
    )
    .await;
    assert!(
        !text
            .chars()
            .any(|ch| ch != '\n' && (ch.is_control() || ch == '\u{2028}')),
        "{text:?}"
    );
    assert_eq!(text.matches("\nfile: ").count(), 1);
}

#[tokio::test]
async fn searches_with_much_context_stop_at_the_output_limit() {
    let (_directory, root) = workspace();
    let line = format!("hit {}\n", "y".repeat(230));
    fs::write(root.join("dense.txt"), line.repeat(3_000)).unwrap();
    let result = call(
        "text_search",
        json!({"query": "hit", "paths": [root], "max_results": 1000, "context_lines": 10}),
    )
    .await;
    assert_eq!(result["limit_reason"], "max_output_bytes");
    assert_eq!(result["complete"], false);
    let returned = result["matches"].as_array().unwrap().len();
    assert_eq!(result["total_returned"], returned);
    assert!(returned > 10 && returned < 1000);
}

#[tokio::test]
async fn reference_limit_is_adjustable() {
    let (_directory, root) = workspace();
    fs::write(root.join("many.rs"), "fn f() { target(); }\n".repeat(400)).unwrap();
    for (limit, expected, complete) in [
        (None, 200, false),
        (Some(7), 7, false),
        (Some(1000), 400, true),
    ] {
        let mut arguments = json!({"symbol": "target", "paths": [root]});
        if let Some(limit) = limit {
            arguments["max_results"] = json!(limit);
        }
        let result = call("find_references", arguments).await;
        assert_eq!(result["references"].as_array().unwrap().len(), expected);
        assert_eq!(result["complete"], complete);
    }
}

#[tokio::test]
async fn oversized_results_become_errors_but_finished_writes_do_not() {
    let (_directory, root) = workspace();
    // Control characters need six bytes each in JSON, so a permitted read still gets too large.
    let path = root.join("escapes.txt");
    fs::write(&path, "\u{1}".repeat(200_000)).unwrap();
    let (text, is_error) = call_text(
        "read_file_range",
        json!({"path": path, "start_byte": 0, "max_bytes": 200_000}),
    )
    .await;
    assert!(is_error);
    assert!(text.contains("output_too_large"), "{:.300}", text);

    let target = root.join("written.txt");
    let (text, is_error) = call_text(
        "batch_tool_call",
        json!({"calls": [
            {"tool": "create_file", "args": {"path": target, "content": "x"}},
            {"tool": "read_file_range", "args": {"path": path, "start_byte": 0, "max_bytes": 200_000}},
        ]}),
    )
    .await;
    assert!(!is_error);
    assert!(text.contains("history_entry_id"), "{text:.300}");
    assert!(target.exists());
}

#[tokio::test]
async fn markdown_comparison_includes_the_requested_diff() {
    let (_directory, root) = workspace();
    for (side, text) in [("left", "a\n```\nold\n"), ("right", "a\n```\nnew\n")] {
        fs::create_dir(root.join(side)).unwrap();
        fs::write(root.join(side).join("f.md"), text).unwrap();
    }
    let arguments = json!({
        "left_path": root.join("left"),
        "right_path": root.join("right"),
        "output_format": "markdown",
        "include_content_diff": true
    });
    let (text, _) = call_text("compare_directories", arguments).await;
    assert!(text.contains("````diff\n"), "{text}");
    assert!(text.contains("-old\n+new\n````"), "{text}");
}
