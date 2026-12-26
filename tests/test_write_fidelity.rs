//! Writing a file must not damage what the caller did not ask to change: other bytes,
//! access rights, and named streams.

use codeloupe_mcp::file_security::FileSecurity;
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

/// Every tool that decodes a file, changes the text, and writes it back.
fn edits(path: &Path) -> Vec<(&'static str, Value)> {
    let edit = json!([{"find": "old", "replace": "new", "expected_replacements": 1}]);
    vec![
        (
            "edit_file",
            json!({"path": path, "mode": "find_replace", "find": "old", "replace": "new"}),
        ),
        (
            "edit_files",
            json!({"files": [{"path": path, "edits": edit}]}),
        ),
        (
            "edit_files",
            json!({"operations": [{"op": "edit", "path": path, "edits": edit}]}),
        ),
    ]
}

fn utf16le(text: &str) -> Vec<u8> {
    [0xfeff]
        .into_iter()
        .chain(text.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect()
}

#[tokio::test]
async fn malformed_text_is_refused_instead_of_damaged() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("text.txt");
    let mut lone_surrogate = utf16le("old\n");
    lone_surrogate.extend([0x00, 0xd8, b'x', 0]);
    let mut odd_length = utf16le("old\n");
    odd_length.push(b'x');
    for bytes in [lone_surrogate, odd_length] {
        fs::write(&path, &bytes).unwrap();
        let mut calls = edits(&path);
        calls.push((
            "edit_file",
            json!({"path": path, "mode": "append", "content": "x"}),
        ));
        calls.push((
            "convert_file_format",
            json!({"path": path, "target_encoding": "UTF-8"}),
        ));
        for (name, arguments) in calls {
            let result = call(name, arguments.clone()).await;
            assert_eq!(
                result["error"]["code"], "lossy_encoding",
                "{name} {arguments}: {result}"
            );
            assert_eq!(fs::read(&path).unwrap(), bytes, "{name} {arguments}");
        }
        let replaced = call(
            "edit_file",
            json!({"path": path, "mode": "replace", "content": "fresh"}),
        )
        .await;
        assert!(replaced.get("error").is_none(), "{replaced}");
    }
}

#[tokio::test]
async fn bytes_that_are_not_utf8_survive_an_edit() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("text.txt");
    // The last word has a Windows-1252 apostrophe, with and without a UTF-8 mark in front.
    for mark in [&b""[..], b"\xef\xbb\xbf"] {
        let original = [mark, b"name=old\ncaf\x92s \x81\n"].concat();
        let expected = [mark, b"name=new\ncaf\x92s \x81\n"].concat();
        for (name, arguments) in edits(&path) {
            fs::write(&path, &original).unwrap();
            let result = call(name, arguments).await;
            assert!(result.get("error").is_none(), "{name}: {result}");
            assert_eq!(fs::read(&path).unwrap(), expected, "{name}");
        }
    }
}

#[tokio::test]
async fn the_byte_order_mark_stays_at_the_start() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("text.txt");
    let mark = b"\xef\xbb\xbf";
    for (mode, content, expected) in [
        ("prepend", "first\n", "first\nold\n"),
        ("append", "last\n", "old\nlast\n"),
        ("replace", "fresh\n", "fresh\n"),
    ] {
        for encoding in [None, Some("UTF-8")] {
            fs::write(&path, [&mark[..], b"old\n"].concat()).unwrap();
            let mut arguments = json!({"path": path, "mode": mode, "content": content});
            if let Some(encoding) = encoding {
                arguments["target_encoding"] = json!(encoding);
            }
            call("edit_file", arguments).await;
            assert_eq!(
                fs::read(&path).unwrap(),
                [&mark[..], expected.as_bytes()].concat(),
                "{mode} {encoding:?}"
            );
        }
    }
    fs::write(&path, [&mark[..], b"old\n"].concat()).unwrap();
    call(
        "convert_file_format",
        json!({"path": path, "target_encoding": "UTF-16LE"}),
    )
    .await;
    assert_eq!(fs::read(&path).unwrap(), utf16le("old\n"));
}

/// Gives the file access rights that a new file in the same directory would not get.
fn restrict(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    #[cfg(windows)]
    {
        let user = std::env::var("USERNAME").unwrap();
        let output = std::process::Command::new("icacls")
            .arg(path)
            .args(["/inheritance:r", "/grant:r", &format!("{user}:F")])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let fresh = path.with_file_name("fresh.tmp");
    fs::write(&fresh, "").unwrap();
    assert_ne!(
        FileSecurity::capture(path).unwrap(),
        FileSecurity::capture(&fresh).unwrap()
    );
    fs::remove_file(fresh).unwrap();
}

#[tokio::test]
async fn access_rights_survive_edits_undo_and_moves() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("secret.env");
    let moved = directory.path().join("moved.env");
    fs::write(&path, "old\n").unwrap();
    restrict(&path);
    let expected = FileSecurity::capture(&path).unwrap();

    for (name, arguments) in edits(&path) {
        fs::write(&path, "old\n").unwrap();
        let result = call(name, arguments).await;
        assert!(result.get("permissions_preserved").is_none(), "{result}");
        assert_eq!(FileSecurity::capture(&path).unwrap(), expected, "{name}");
    }

    let deleted = call("delete_file", json!({"path": path})).await;
    assert!(!path.exists());
    let undone = call(
        "undo_change",
        json!({"entry_id": deleted["history_entry_id"]}),
    )
    .await;
    assert!(undone.get("permissions_preserved").is_none(), "{undone}");
    assert_eq!(FileSecurity::capture(&path).unwrap(), expected);

    // Edited and moved in one group, then undone as a group.
    fs::write(&path, "old\n").unwrap();
    let group = call(
        "edit_files",
        json!({"operations": [
            {"op": "edit", "path": path,
             "edits": [{"find": "old", "replace": "new", "expected_replacements": 1}]},
            {"op": "move", "source": path, "destination": moved},
        ]}),
    )
    .await;
    assert_eq!(fs::read_to_string(&moved).unwrap(), "new\n", "{group}");
    assert_eq!(FileSecurity::capture(&moved).unwrap(), expected);
    call(
        "undo_change",
        json!({"change_set_id": group["change_set_id"]}),
    )
    .await;
    assert_eq!(fs::read_to_string(&path).unwrap(), "old\n");
    assert_eq!(FileSecurity::capture(&path).unwrap(), expected);
}

#[cfg(windows)]
#[tokio::test]
async fn named_streams_survive_an_edit() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("downloaded.txt");
    let stream = directory.path().join("downloaded.txt:Zone.Identifier");
    let mark = "[ZoneTransfer]\r\nZoneId=3\r\n";
    for (name, arguments) in edits(&path) {
        fs::write(&path, "old\n").unwrap();
        fs::write(&stream, mark).unwrap();
        let result = call(name, arguments).await;
        assert!(result.get("streams_preserved").is_none(), "{result}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "new\n");
        assert_eq!(fs::read_to_string(&stream).unwrap(), mark, "{name}");
    }
}

#[cfg(windows)]
#[tokio::test]
async fn a_failed_conversion_leaves_no_history_entry() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("locked-conversion.txt");
    fs::write(&path, "a\nb\n").unwrap();
    use std::os::windows::fs::OpenOptionsExt;
    // Allows reading but not replacing the file.
    let reader = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&path)
        .unwrap();
    let arguments = json!({"path": path, "target_line_ending": "crlf"});
    call("convert_file_format", arguments.clone()).await;
    let history = call("list_history", json!({})).await.to_string();
    assert!(!history.contains("locked-conversion"), "{history}");
    drop(reader);
    call("convert_file_format", arguments).await;
    assert_eq!(fs::read(&path).unwrap(), b"a\r\nb\r\n");
    let history = call("list_history", json!({})).await.to_string();
    assert!(history.contains("locked-conversion"), "{history}");
}

#[cfg(windows)]
#[tokio::test]
async fn copies_keep_named_streams_and_a_restored_file_reports_their_loss() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("downloaded.txt");
    let copy = directory.path().join("copy.txt");
    let mark = "[ZoneTransfer]\r\nZoneId=3\r\n";
    fs::write(&path, "text\n").unwrap();
    fs::write(
        directory.path().join("downloaded.txt:Zone.Identifier"),
        mark,
    )
    .unwrap();
    let result = call("copy_file", json!({"source": path, "destination": copy})).await;
    assert!(result.get("streams_preserved").is_none(), "{result}");
    let copied = directory.path().join("copy.txt:Zone.Identifier");
    assert_eq!(fs::read_to_string(copied).unwrap(), mark);

    let deleted = call("delete_file", json!({"path": path})).await;
    let undone = call(
        "undo_change",
        json!({"entry_id": deleted["history_entry_id"]}),
    )
    .await;
    assert_eq!(fs::read_to_string(&path).unwrap(), "text\n", "{undone}");
    assert_eq!(undone["streams_preserved"], false, "{undone}");
}
