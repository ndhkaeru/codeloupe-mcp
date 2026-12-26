use codeloupe_mcp::tools::{self, file_hash};
use serde_json::{Value, json};
use std::{fs, path::Path};
use tempfile::tempdir;

async fn hash(path: &Path) -> String {
    file_hash::execute(&json!({"path": path})).await.unwrap()["sha256"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn call(name: &str, arguments: Value) -> (Value, bool) {
    let response = tools::call_tool(json!({"name": name, "arguments": arguments}))
        .await
        .unwrap();
    (
        serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap(),
        response["isError"] == true,
    )
}

/// Applies `steps` to a file with `before`, adding the path, operation, and hash to each.
async fn apply(before: &[u8], steps: &[Value]) -> Result<Vec<u8>, String> {
    let dir = tempdir().unwrap();
    let path = dir.path().join("a.txt");
    fs::write(&path, before).unwrap();
    let expected = hash(&path).await;
    let operations = steps
        .iter()
        .map(|step| {
            let mut step = step.clone();
            step["op"] = json!("replace_lines");
            step["path"] = json!(path);
            step["expected_hash"] = json!(expected);
            step
        })
        .collect::<Vec<_>>();
    let (result, failed) = call("edit_files", json!({"operations": operations})).await;
    let after = fs::read(&path).unwrap();
    if failed {
        assert_eq!(after, before, "a failed call must not change the file");
        return Err(result["error"]["code"].as_str().unwrap().to_string());
    }
    Ok(after)
}

fn lines(start: usize, end: usize, content: &str) -> Value {
    json!({"start_line": start, "end_line": end, "content": content})
}

fn insertion(line: usize, content: &str) -> Value {
    json!({"insert_before_line": line, "content": content})
}

#[tokio::test]
async fn several_steps_use_the_line_numbers_that_were_read() {
    let before = b"1\n2\n3\n4\n5\n6\n";
    let steps = [
        lines(2, 2, "two\ntwo and a half"),
        lines(4, 5, ""),
        insertion(4, "before four"),
        insertion(7, "end"),
        lines(6, 6, "six\n"),
        insertion(1, "start"),
    ];
    let expected = b"start\n1\ntwo\ntwo and a half\n3\nbefore four\nsix\nend\n";
    assert_eq!(apply(before, &steps).await.unwrap(), expected);
    let reversed = steps.iter().rev().cloned().collect::<Vec<_>>();
    assert_eq!(apply(before, &reversed).await.unwrap(), expected);
}

#[tokio::test]
async fn insertions_at_one_line_keep_their_order() {
    assert_eq!(
        apply(b"a\nb\n", &[insertion(2, "x"), insertion(2, "y")])
            .await
            .unwrap(),
        b"a\nx\ny\nb\n"
    );
}

#[tokio::test]
async fn line_breaks_and_the_byte_order_mark_follow_the_file() {
    for (before, step, after) in [
        (
            &b"a\r\nb\r\n"[..],
            lines(1, 1, "x\ny"),
            &b"x\r\ny\r\nb\r\n"[..],
        ),
        (
            b"\xef\xbb\xbfa\nb\n",
            lines(1, 1, "x"),
            b"\xef\xbb\xbfx\nb\n",
        ),
        // The end of the file stays without a line break.
        (b"a\nb", lines(2, 2, "x"), b"a\nx"),
        (b"a\nb", insertion(3, "x"), b"a\nb\nx"),
        (b"a\nb", lines(1, 1, "x"), b"x\nb"),
        (b"a\nb\n", lines(1, 2, ""), b""),
        (b"", insertion(1, "x"), b"x\n"),
        (b"a\nb\n", insertion(2, "\n"), b"a\n\nb\n"),
    ] {
        let actual = apply(before, std::slice::from_ref(&step)).await;
        assert_eq!(actual.as_deref(), Ok(after), "{step}");
    }
}

#[tokio::test]
async fn invalid_ranges_change_nothing() {
    let before = b"1\n2\n3\n";
    for (steps, code) in [
        (
            vec![lines(2, 3, "x"), lines(3, 3, "y")],
            "overlapping_range",
        ),
        (
            vec![lines(1, 3, "x"), insertion(2, "y")],
            "overlapping_range",
        ),
        (vec![lines(3, 4, "x")], "invalid_range"),
        (vec![lines(4, 4, "x")], "invalid_range"),
        (vec![lines(3, 2, "x")], "invalid_range"),
        (vec![insertion(5, "x")], "invalid_range"),
        (vec![insertion(2, "")], "missing_content"),
        (
            vec![json!({"start_line": 1, "end_line": 1, "insert_before_line": 1, "content": "x"})],
            "invalid_range",
        ),
        (
            vec![json!({"start_line": 1, "end_line": 1})],
            "missing_argument",
        ),
    ] {
        assert_eq!(apply(before, &steps).await.unwrap_err(), code, "{steps:?}");
    }
}

/// `read_file_range` shows three lines here and `text_search` two.
#[tokio::test]
async fn files_whose_lines_are_counted_differently_are_not_edited_by_line() {
    for before in [&b"one\rtwo\nthree\n"[..], b"one\rtwo\r", b"one\r\r\ntwo\n"] {
        for step in [lines(2, 2, "x"), insertion(1, "x")] {
            assert_eq!(
                apply(before, &[step]).await.unwrap_err(),
                "ambiguous_line_numbers"
            );
        }
    }

    let dir = tempdir().unwrap();
    let (mixed, plain) = (dir.path().join("mixed.txt"), dir.path().join("plain.txt"));
    fs::write(&mixed, "one\rtwo\nthree\n").unwrap();
    fs::write(&plain, "a\nb\n").unwrap();
    for (source, destination) in [(&mixed, &plain), (&plain, &mixed)] {
        let (result, failed) = call(
            "edit_files",
            json!({"operations": [{
                "op": "transfer", "action": "move", "source": source, "destination": destination,
                "start_line": 2, "end_line": 2, "insert_before_line": 1,
                "expected_hash": hash(source).await,
                "destination_expected_hash": hash(destination).await
            }]}),
        )
        .await;
        assert!(failed);
        assert_eq!(result["error"]["code"], "ambiguous_line_numbers");
    }
    assert_eq!(fs::read(&mixed).unwrap(), b"one\rtwo\nthree\n");
    assert_eq!(fs::read(&plain).unwrap(), b"a\nb\n");
}

/// Failed writes to critical files do not reveal contents.
#[tokio::test]
async fn the_nearest_lines_of_critical_files_are_not_shown() {
    let dir = tempdir().unwrap();
    fs::create_dir(dir.path().join(".git")).unwrap();
    let path = dir.path().join(".git/config");
    fs::write(&path, "token = secret-value\n").unwrap();
    let edit = json!({"find": "token=", "replace": "", "expected_replacements": 1});
    for (tool, arguments) in [
        (
            "edit_file",
            json!({"path": path, "mode": "find_replace", "find": "token=", "replace": ""}),
        ),
        (
            "edit_files",
            json!({"files": [{"path": path, "edits": [edit]}]}),
        ),
        (
            "edit_files",
            json!({"operations": [{"op": "edit", "path": path, "edits": [edit]}]}),
        ),
    ] {
        let mut arguments = arguments;
        arguments["acknowledge_risk"] = json!(true);
        let (result, failed) = call(tool, arguments).await;
        assert!(failed);
        assert!(!result.to_string().contains("secret-value"), "{result}");
    }
}

#[tokio::test]
async fn line_numbers_need_the_hash_of_the_version_they_belong_to() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("a.txt");
    fs::write(&path, "1\n2\n").unwrap();
    let read = hash(&path).await;
    let step = |expected: Option<&str>| {
        let mut step = lines(1, 1, "x");
        step["op"] = json!("replace_lines");
        step["path"] = json!(path);
        if let Some(expected) = expected {
            step["expected_hash"] = json!(expected);
        }
        step
    };
    let (result, failed) = call("edit_files", json!({"operations": [step(None)]})).await;
    assert!(failed);
    assert_eq!(result["error"]["code"], "missing_expected_hash");

    // Another kind of step in between changes what the line numbers refer to.
    let edit = json!({"op": "edit", "path": path, "edits": [
        {"find": "2", "replace": "two", "expected_replacements": 1}
    ]});
    let mut second = step(Some(&read));
    second["start_line"] = json!(2);
    second["end_line"] = json!(2);
    let (result, failed) = call(
        "edit_files",
        json!({"operations": [step(Some(&read)), edit, second]}),
    )
    .await;
    assert!(failed);
    assert_eq!(result["error"]["code"], "hash_mismatch");
    assert_eq!(result["operation_index"], 2);

    fs::write(&path, "0\n1\n2\n").unwrap();
    let (result, failed) = call("edit_files", json!({"operations": [step(Some(&read))]})).await;
    assert!(failed);
    assert_eq!(result["error"]["code"], "hash_mismatch");
    assert_eq!(fs::read_to_string(&path).unwrap(), "0\n1\n2\n");
}

#[tokio::test]
async fn line_edits_support_preview_syntax_checks_and_undo() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("a.rs");
    let before = "fn a() {\n    1;\n}\n";
    fs::write(&path, before).unwrap();
    let expected = hash(&path).await;
    let arguments = |line: usize, content: &str| {
        json!({"operations": [{
            "op": "replace_lines", "path": path, "expected_hash": expected,
            "start_line": line, "end_line": line, "content": content
        }]})
    };

    let mut preview = arguments(2, "    2;");
    preview["dry_run"] = json!(true);
    let (result, failed) = call("edit_files", preview).await;
    assert!(!failed, "{result}");
    assert_eq!(fs::read_to_string(&path).unwrap(), before);

    let (result, failed) = call("edit_files", arguments(3, "")).await;
    assert!(failed);
    assert_eq!(result["error"]["code"], "syntax_validation_failed");

    let (result, failed) = call("edit_files", arguments(2, "    2;")).await;
    assert!(!failed, "{result}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "fn a() {\n    2;\n}\n");
    let (result, failed) = call(
        "undo_change",
        json!({"change_set_id": result["change_set_id"]}),
    )
    .await;
    assert!(!failed, "{result}");
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
}

/// The errors of both edit tools for a text that is not in the file.
async fn nearest(content: &str, find: &str) -> Value {
    let dir = tempdir().unwrap();
    let path = dir.path().join("a.txt");
    fs::write(&path, content).unwrap();
    let (many, failed) = call(
        "edit_files",
        json!({"files": [{"path": path, "edits": [
            {"find": find, "replace": "", "expected_replacements": 1}
        ]}]}),
    )
    .await;
    assert!(failed);
    let (one, failed) = call(
        "edit_file",
        json!({"path": path, "mode": "find_replace", "find": find, "replace": ""}),
    )
    .await;
    assert!(failed);
    assert_eq!(one["nearest_match"], many["nearest_match"]);
    one["nearest_match"].clone()
}

#[tokio::test]
async fn a_missing_text_is_answered_with_the_nearest_lines() {
    let content = "fn a() {\n    let x = 1;\n    call(x);\n}\n";
    let found = nearest(content, "let x=1;").await;
    assert_eq!(found["line"], 2);
    assert_eq!(found["text"], "    let x = 1;");

    let found = nearest(content, "    let x = 1;\n    call(y);\n}").await;
    assert_eq!(found["line"], 2);
    assert_eq!(found["first_difference"]["line"], 3);
    assert_eq!(found["first_difference"]["expected"], "    call(y);");
    assert_eq!(found["first_difference"]["actual"], "    call(x);");

    let found = nearest(content, "  let x = 1;\n  call(x);\n}").await;
    assert_eq!(found["first_difference"]["line"], 3);

    // One wrong character, as part of a line, as a whole line, and in a text of several lines.
    for (find, line) in [("fn b(", 1), ("cal(x)", 3), ("    let x = 2;", 2)] {
        let found = nearest(content, find).await;
        assert_eq!(found["line"], line, "{find}: {found}");
        assert_eq!(found["reason"], "similar text");
    }
    let found = nearest(content, "    let y = 1;\n    cal(x);").await;
    assert_eq!(found["line"], 2, "{found}");
    assert_eq!(found["first_difference"]["actual"], "    let x = 1;");
    // The shown part of a long line contains the match.
    let long = format!("{}SERVER_VERSION{}", "é ".repeat(5000), " z".repeat(5000));
    let found = nearest(&long, "SERVER VERSION").await;
    assert!(found["text"].as_str().unwrap().contains("SERVER_VERSION"));

    assert!(nearest(content, "unrelated").await.is_null());
    assert!(nearest(content, "unrelated\nlines").await.is_null());
    assert!(nearest("", "a\nb").await.is_null());
    // Long lines are cut between characters.
    let long = format!("é {}", "é".repeat(500));
    let found = nearest(&long, &format!("é{}", "é".repeat(500))).await;
    assert_eq!(found["text"].as_str().unwrap().len(), 199);
}

#[tokio::test]
async fn a_single_replacement_reports_the_occurrences_it_left() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("a.txt");
    fs::write(&path, "a a a\nb\n").unwrap();
    let edit = |find: &str, replace: &str, all: bool| {
        json!({"files": [{"path": path, "edits": [{
            "find": find, "replace": replace, "replace_all": all,
            "expected_replacements": if all { 2 } else { 1 }
        }]}]})
    };
    let (result, _) = call("edit_files", edit("a", "x", false)).await;
    assert_eq!(result["files"][0]["other_matches"], 2);
    let (result, _) = call(
        "edit_file",
        json!({"path": path, "mode": "find_replace", "find": "a", "replace": "a"}),
    )
    .await;
    assert_eq!(result["other_matches"], 1);
    let (result, _) = call("edit_files", edit("a", "y", true)).await;
    assert!(result["files"][0].get("other_matches").is_none());
    let (result, _) = call(
        "edit_file",
        json!({"path": path, "mode": "find_replace", "find": "b", "replace": "c"}),
    )
    .await;
    assert!(result.get("other_matches").is_none());
    assert_eq!(fs::read_to_string(&path).unwrap(), "x y y\nc\n");
}

#[tokio::test]
async fn steps_after_a_deletion_of_every_line_keep_the_file_format() {
    let steps = [lines(1, 2, ""), insertion(1, "th\u{e9}\nend")];
    assert_eq!(
        apply(b"caf\xe9\r\nb\r\n", &steps).await.unwrap(),
        b"th\xe9\r\nend\r\n"
    );
}

#[tokio::test]
async fn edit_operations_report_other_matches_and_differing_line_breaks() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("a.txt");
    fs::write(&path, "x\nx\nx\n").unwrap();
    let edit = |find: &str| json!([{"find": find, "replace": "y", "expected_replacements": 1}]);
    let operation =
        |find: &str| json!({"operations": [{"op": "edit", "path": path, "edits": edit(find)}]});
    let (result, failed) = call("edit_files", operation("x")).await;
    assert!(!failed, "{result:#}");
    assert_eq!(result["files"][0]["other_matches"], 2, "{result:#}");
    // As with `files`, the paths are relative to `root`.
    assert_eq!(result["files"][0]["path"], "a.txt", "{result:#}");
    assert!(result["root"].is_string(), "{result:#}");

    // With both kinds of line breaks in the file, the text is searched as it is.
    fs::write(&path, "a\r\nb\nc\r\n").unwrap();
    let (result, failed) = call("edit_files", operation("a\nb\nc")).await;
    assert!(failed);
    assert_eq!(
        result["nearest_match"],
        json!({"line": 1, "reason": "differs only in line breaks"}),
        "{result:#}"
    );
}
