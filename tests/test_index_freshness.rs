//! Results that come from the path index must match the file system at the time of the call.

use codeloupe_mcp::{indexer, tools};
use ignore::WalkBuilder;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};
use tempfile::{TempDir, tempdir};

fn workspace() -> (TempDir, PathBuf) {
    let directory = tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap().join("project");
    // Tools reject the `?` of verbatim Windows paths as glob syntax.
    let root = PathBuf::from(root.to_str().unwrap().trim_start_matches(r"\\?\"));
    fs::create_dir_all(root.join(".git")).unwrap();
    (directory, root)
}

fn write(root: &Path, relative: &str, content: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn build_index(root: &Path) {
    indexer::ensure_workspace_index(root.to_path_buf(), "freshness_test".into());
    let started = Instant::now();
    while !indexer::is_path_index_ready(root) {
        assert!(started.elapsed() < Duration::from_secs(20), "no path index");
        std::thread::sleep(Duration::from_millis(20));
    }
}

async fn call(name: &str, arguments: Value) -> Value {
    let response = tools::call_tool(json!({"name": name, "arguments": arguments}))
        .await
        .unwrap();
    serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap()
}

async fn glob(scope: &Path, pattern: &str) -> (Vec<String>, Value) {
    let result = call("fuzzy_find", json!({"pattern": pattern, "paths": [scope]})).await;
    let mut paths = result["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{result:#}"))
        .iter()
        .map(|item| item["path"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    paths.sort();
    assert_eq!(result["complete"], true, "{result:#}");
    (paths, result)
}

#[tokio::test]
async fn indexed_globs_match_parts_of_words() {
    let (_directory, root) = workspace();
    for name in ["foo.rs", "foobar.rs", "foobaz.rs", "myfoo.rs", "other.rs"] {
        write(&root, &format!("src/{name}"), "");
    }
    build_index(&root);
    for (pattern, expected) in [
        (
            "foo*.rs",
            vec!["src/foo.rs", "src/foobar.rs", "src/foobaz.rs"],
        ),
        (
            "**/*foo*",
            vec![
                "src/foo.rs",
                "src/foobar.rs",
                "src/foobaz.rs",
                "src/myfoo.rs",
            ],
        ),
        (
            "src/{foobar,other}.rs",
            vec!["src/foobar.rs", "src/other.rs"],
        ),
        ("*[xyz].rs", vec!["src/foobaz.rs"]),
    ] {
        let (paths, result) = glob(&root, pattern).await;
        assert_eq!(paths, expected, "{pattern}");
        assert_eq!(result["index_used"], true, "{pattern}: {result:#}");
    }
}

#[tokio::test]
async fn ignored_scopes_are_read_from_the_file_system() {
    let (_directory, root) = workspace();
    write(&root, ".gitignore", "generated/\n");
    write(&root, "src/foo.rs", "");
    write(&root, "generated/foo_a.rs", "");
    write(&root, "generated/deep/foo_b.rs", "");
    build_index(&root);
    let (paths, result) = glob(&root.join("generated"), "foo*.rs").await;
    assert_eq!(paths, ["deep/foo_b.rs", "foo_a.rs"]);
    assert_ne!(result["index_used"], true, "{result:#}");
    assert_eq!(glob(&root, "foo*.rs").await.0, ["src/foo.rs"]);
}

#[tokio::test]
async fn indexed_tools_see_changes_made_after_the_scan() {
    let (_directory, root) = workspace();
    for name in ["keep.py", "gone.py", "old_name.py", "sub/inner.py"] {
        write(&root, &format!("src/{name}"), "x = 1\n");
    }
    build_index(&root);
    fs::remove_file(root.join("src/gone.py")).unwrap();
    fs::rename(root.join("src/old_name.py"), root.join("src/new_name.py")).unwrap();
    write(&root, "src/added/one/two.py", "y = 1\ny = 2\n");
    fs::write(root.join("src/keep.py"), "x = 1\n".repeat(100)).unwrap();

    let expected = [
        "src/added/one/two.py",
        "src/keep.py",
        "src/new_name.py",
        "src/sub/inner.py",
    ];
    let (paths, result) = glob(&root, "*.py").await;
    assert_eq!(paths, expected);
    assert_eq!(result["index_used"], true);
    let keep = result["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["path"] == "src/keep.py")
        .unwrap();
    assert_eq!(keep["size_bytes"], 600);

    let map = call("project_map", json!({"path": root, "max_depth": 6}))
        .await
        .to_string();
    assert!(
        map.contains("new_name.py") && map.contains("two.py"),
        "{map}"
    );
    assert!(
        !map.contains("gone.py") && !map.contains("old_name.py"),
        "{map}"
    );

    let stats = call("workspace_stats", json!({"path": root, "verbose": true})).await;
    assert_eq!(stats["total_files"], 4, "{stats:#}");
    assert_eq!(stats["total_lines"], 104, "{stats:#}");
}

#[tokio::test]
async fn ignore_rule_changes_apply_to_the_whole_directory() {
    let (_directory, root) = workspace();
    write(&root, ".gitignore", "nothing\n");
    write(&root, "a/deep/secret.log", "");
    write(&root, "a/deep/code.rs", "");
    write(&root, "b/other.log", "");
    build_index(&root);
    assert_eq!(glob(&root, "*.log").await.0.len(), 2);
    // Rewriting a file in place leaves the time of its directory unchanged.
    fs::write(root.join(".gitignore"), "*.log\n").unwrap();
    assert!(glob(&root, "*.log").await.0.is_empty());
    fs::remove_file(root.join(".gitignore")).unwrap();
    assert_eq!(glob(&root, "*.log").await.0.len(), 2);
    write(&root, "a/.ignore", "*.log\n");
    assert_eq!(glob(&root, "*.log").await.0, ["b/other.log"]);
}

fn set_directory_time(path: &Path, time: SystemTime) {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    let times = fs::FileTimes::new().set_modified(time);
    #[cfg(windows)]
    let times = {
        use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
        // Windows opens a directory only with FILE_FLAG_BACKUP_SEMANTICS.
        options.write(true).custom_flags(0x0200_0000);
        // Directories that are created together can share this time as well.
        times.set_created(time)
    };
    options.open(path).unwrap().set_times(times).unwrap();
}

#[tokio::test]
async fn a_directory_replaced_by_another_with_the_same_time_is_read_again() {
    let (_directory, root) = workspace();
    write(&root, "api/old.rs", "");
    write(&root, "api/v1/old_nested.rs", "");
    write(&root, "api_v2/new.rs", "");
    write(&root, "api_v2/v1/new_nested.rs", "");
    // Extracted archives give many directories the same time.
    let time = SystemTime::now() - Duration::from_secs(86_400);
    for directory in ["api/v1", "api", "api_v2/v1", "api_v2"] {
        set_directory_time(&root.join(directory), time);
    }
    build_index(&root);
    let (before, _) = glob(&root, "*.rs").await;
    assert_eq!(before.len(), 4);

    fs::remove_dir_all(root.join("api")).unwrap();
    fs::rename(root.join("api_v2"), root.join("api")).unwrap();
    let (after, result) = glob(&root, "*.rs").await;
    assert_eq!(after, ["api/new.rs", "api/v1/new_nested.rs"], "{result:#}");
}

fn walk(root: &Path, scope: &Path) -> BTreeSet<String> {
    WalkBuilder::new(scope)
        .require_git(false)
        .build()
        .flatten()
        .filter(|entry| entry.path() != scope)
        .map(|entry| relative(root, entry.path()))
        .collect()
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/")
}

#[test]
fn random_changes_keep_the_index_equal_to_the_file_system() {
    let (_directory, root) = workspace();
    let root = root.canonicalize().unwrap();
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move |limit: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % limit as u64) as usize
    };
    for index in 0..40 {
        write(
            &root,
            &format!("d{}/s{}/f{index}.txt", index % 4, index % 3),
            "",
        );
    }
    build_index(&root);
    let mut used = 0;
    for step in 0..400 {
        for _ in 0..=random(3) {
            let directory = root.join(format!("d{}/s{}", random(4), random(3)));
            let file = directory.join(format!("f{}.txt", random(40)));
            // Failures, such as deleting a missing file, are part of the mix.
            match random(9) {
                0..=2 => {
                    let _ = fs::create_dir_all(&directory);
                    let _ = fs::write(&file, "");
                }
                3 => {
                    let _ = fs::remove_file(&file);
                }
                4 => {
                    let _ = fs::rename(&file, directory.join(format!("F{}.md", random(9))));
                }
                5 => {
                    let _ = fs::rename(&directory, root.join(format!("d{}/m{step}", random(4))));
                }
                6 => {
                    let _ = fs::remove_dir_all(&directory);
                }
                7 => {
                    let place = [root.clone(), root.join("d0"), directory][random(3)].clone();
                    let name = [".gitignore", ".ignore"][random(2)];
                    let rules = ["", "*.md\n", "s1/\n", "f1*\n", "!f12.txt\n"][random(5)];
                    let _ = fs::write(place.join(name), rules);
                }
                _ => {
                    let _ = fs::remove_file(root.join(".gitignore"));
                    let _ = fs::remove_file(root.join("d0/.ignore"));
                }
            }
        }
        let scope = match random(3) {
            0 => root.clone(),
            1 => root.join(format!("d{}", random(4))),
            _ => root.join(format!("d{}/s{}", random(4), random(3))),
        };
        let expected = walk(&root, &scope);
        if !indexer::sync_path_index(&scope) {
            // The index does not answer for paths that are missing or ignored.
            assert!(
                !scope.is_dir() || !walk(&root, &root).contains(&relative(&root, &scope)),
                "step {step}: the index refused {}",
                scope.display()
            );
            continue;
        }
        used += 1;
        let mut indexed = BTreeSet::new();
        indexer::visit_indexed_entries_under(&scope, |entry| {
            if entry.path != scope {
                indexed.insert(relative(&root, &entry.path));
            }
            true
        });
        assert_eq!(indexed, expected, "step {step}: {}", scope.display());
    }
    assert!(used > 200, "the index was used only {used} times");
}

struct Server {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl Server {
    fn start(root: &Path, mode: Option<&str>, arguments: &[&str]) -> Self {
        let state = root.join("../state");
        fs::create_dir_all(&state).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_codeloupe-mcp"));
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy().to_ascii_uppercase();
            if name.starts_with("CODELOUPE_MCP_") || name.starts_with("CODEBASE_MCP_") {
                command.env_remove(key);
            }
        }
        if let Some(mode) = mode {
            command.env("CODELOUPE_MCP_INDEX_MODE", mode);
        }
        let mut child = command
            .args(arguments)
            .current_dir(&state)
            .env("CODELOUPE_MCP_INDEX_DIR", state.join("index"))
            .env("LOCALAPPDATA", &state)
            .env("APPDATA", &state)
            .env("USERPROFILE", &state)
            .env("HOME", &state)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = Self {
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
            child,
            next_id: 0,
        };
        server.request("initialize", json!({}));
        writeln!(
            server.stdin,
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .unwrap();
        server
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        writeln!(
            self.stdin,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(self.stdout.read_line(&mut line).unwrap(), 0);
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id && message.get("method").is_none() {
                return message;
            }
        }
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let params = json!({"name":name,"arguments":arguments});
        let response = loop {
            let response = self.request("tools/call", params.clone());
            if response["error"]["data"]["retry_after_ms"].is_null() {
                break response;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    fn wait_for_index(&mut self) -> Value {
        for _ in 0..200 {
            let health = self.call("server_health", json!({}));
            if health["index_workspaces"][0]["path_index"]["status"] == "complete"
                && health["index_workspaces"][0]["refresh_running"] != true
            {
                return health;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the index did not become ready");
    }

    fn stop(mut self) {
        drop(self.stdin);
        assert!(self.child.wait().unwrap().success());
    }
}

#[test]
fn an_index_from_an_earlier_session_is_brought_up_to_date() {
    let (_directory, root) = workspace();
    write(&root, "src/keep.rs", "");
    write(&root, "src/gone.rs", "");
    write(&root, "src/sub/hidden.rs", "");
    let workspace = root.to_str().unwrap().to_string();
    let mut server = Server::start(&root, Some("auto"), &["--workspace", &workspace]);
    server.wait_for_index();
    server.stop();

    fs::remove_file(root.join("src/gone.rs")).unwrap();
    write(&root, "src/new/added.rs", "");
    write(&root, "src/.gitignore", "sub/\n");
    let mut server = Server::start(&root, Some("auto"), &["--workspace", &workspace]);
    server.wait_for_index();
    let result = server.call("fuzzy_find", json!({"pattern": "*.rs", "paths": [root]}));
    let mut paths = result["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{result:#}"))
        .iter()
        .map(|item| item["path"].as_str().unwrap())
        .collect::<Vec<_>>();
    paths.sort_unstable();
    assert_eq!(paths, ["src/keep.rs", "src/new/added.rs"], "{result:#}");
    server.stop();
}

#[test]
fn tool_calls_keep_refreshing_a_workspace_approved_on_the_command_line() {
    let (_directory, root) = workspace();
    write(&root, "src/keep.rs", "");
    let workspace = root.to_str().unwrap().to_string();
    let mut server = Server::start(&root, None, &["--workspace", &workspace]);
    server.wait_for_index();
    // The refresh is requested in the background.
    let mut health = Value::Null;
    for _ in 0..100 {
        server.call("fuzzy_find", json!({"pattern": "*.rs", "paths": [root]}));
        health = server.call("server_health", json!({}));
        if health["index_workspaces"][0]["last_request_source"] != "cli" {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // A plain candidate is never scheduled again after startup.
    for candidate in health["index_candidates"].as_array().into_iter().flatten() {
        assert_ne!(candidate["status"], "candidate", "{health:#}");
    }
    let source = &health["index_workspaces"][0]["last_request_source"];
    assert_eq!(source, "tool_call:fuzzy_find", "{health:#}");
    server.stop();
}
