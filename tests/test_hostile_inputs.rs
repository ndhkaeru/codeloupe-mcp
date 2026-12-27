//! Repository content must not be able to crash, stall or exhaust the server.
//!
//! These tests drive the server binary, because a stack overflow ends the whole process.

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::{TempDir, tempdir};

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Server {
    fn start(workspace: &Path) -> Self {
        let state = workspace.join("../state");
        fs::create_dir_all(&state).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_codeloupe-mcp"));
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy().to_ascii_uppercase();
            if name.starts_with("CODELOUPE_MCP_") || name.starts_with("CODEBASE_MCP_") {
                command.env_remove(key);
            }
        }
        let mut child = command
            .current_dir(workspace)
            .env("CODELOUPE_MCP_INDEX_DIR", state.join("index"))
            .env("CODELOUPE_MCP_INDEX_MODE", "off")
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
            stdin: child.stdin.take(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
            child,
            next_id: 0,
        };
        server.request("initialize", json!({}));
        server.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        server
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn send_request(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        id
    }

    fn response(&mut self, id: u64, context: &str) -> Value {
        loop {
            let mut line = String::new();
            let read = self.stdout.read_line(&mut line).unwrap();
            assert_ne!(read, 0, "the server exited during {context}");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id && message.get("method").is_none() {
                return message;
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params);
        self.response(id, method)
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let context = format!("{name} {arguments}");
        let params = json!({"name":name,"arguments":arguments});
        let response = loop {
            let id = self.send_request("tools/call", params.clone());
            let response = self.response(id, &context);
            if response["error"]["data"]["retry_after_ms"].is_null() {
                break response;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{context}: {response:#}"));
        serde_json::from_str(text).unwrap()
    }

    /// Closes stdin and returns how long the process needs to exit.
    fn close(mut self) -> Duration {
        let started = Instant::now();
        drop(self.stdin.take());
        while self.child.try_wait().unwrap().is_none() {
            if started.elapsed() > Duration::from_secs(60) {
                self.child.kill().unwrap();
                panic!("the server did not exit after its input was closed");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        started.elapsed()
    }
}

fn workspace() -> (TempDir, PathBuf) {
    let root = tempdir().unwrap();
    let workspace = root.path().join("project");
    fs::create_dir_all(workspace.join(".git")).unwrap();
    (root, workspace)
}

fn nested(open: &str, middle: &str, close: &str, depth: usize) -> String {
    format!("{}{middle}{}", open.repeat(depth), close.repeat(depth))
}

#[test]
fn deeply_nested_sources_do_not_end_the_server() {
    const DEPTH: usize = 20_000;
    let (_root, workspace) = workspace();
    let list = nested("[", "", "]", DEPTH);
    let group = nested("(", "1", ")", DEPTH);
    for (name, source) in [
        ("a.rs", format!("fn target() {{ let x = {list}; }}\n")),
        ("b.js", format!("function target() {{ let x = {list}; }}\n")),
        ("c.ts", format!("function target() {{ let x = {list}; }}\n")),
        ("d.py", format!("def target():\n    x = {group}\n")),
        (
            "e.go",
            format!("package p\nfunc target() {{ x := {group} }}\n"),
        ),
        ("f.c", format!("int target(void) {{ return {group}; }}\n")),
        ("g.cpp", format!("int target() {{ return {group}; }}\n")),
        (
            "h.java",
            format!("class A {{ int target() {{ return {group}; }} }}\n"),
        ),
        (
            "i.cs",
            format!("class A {{ int target() {{ return {group}; }} }}\n"),
        ),
        (
            "j.php",
            format!("<?php function target() {{ return {group}; }}\n"),
        ),
        ("k.rb", format!("def target\n  {list}\nend\n")),
        // The nesting is in the declarations themselves.
        ("l.rs", nested("mod a{", "fn target(){}", "}", DEPTH)),
        (
            "m.c",
            format!(
                "int {}(void) {{ return 0; }}\n",
                nested("(", "target", ")", DEPTH)
            ),
        ),
        (
            "n.js",
            format!(
                "function target() {{ {} }}\n",
                "f".to_string() + &"()".repeat(DEPTH)
            ),
        ),
    ] {
        fs::write(workspace.join(name), source).unwrap();
        let path = workspace.join(name);
        let mut server = Server::start(&workspace);
        for (tool, arguments) in [
            ("get_symbols", json!({"path": path})),
            ("list_imports", json!({"path": path})),
            ("list_exports", json!({"path": path})),
            (
                "get_call_graph",
                json!({"file_path": path, "symbol": "target"}),
            ),
            (
                "find_definition",
                json!({"symbol": "target", "paths": [path]}),
            ),
            (
                "find_references",
                json!({"symbol": "target", "paths": [path]}),
            ),
            (
                "read_symbol_body",
                json!({"symbol": "target", "paths": [path]}),
            ),
            (
                "search_workspace",
                json!({"query": "target", "paths": [path]}),
            ),
        ] {
            server.call(tool, arguments);
        }
        let found = server.call(
            "find_definition",
            json!({"symbol": "target", "paths": [path]}),
        );
        // The search for the name inside a declarator is bounded.
        if name != "m.c" {
            assert!(found.to_string().contains(name), "{name}: {found:#}");
        }
        server.close();
    }
}

#[test]
fn nested_glob_alternates_do_not_end_the_server() {
    let (_root, workspace) = workspace();
    let pattern = nested("{a,", "a", "}", 20_000);
    fs::create_dir(workspace.join("sub")).unwrap();
    fs::write(workspace.join("sub/found.txt"), "needle\n").unwrap();
    fs::write(workspace.join(".gitignore"), format!("{pattern}\n")).unwrap();
    fs::write(workspace.join("sub/.ignore"), format!("{pattern}\n")).unwrap();
    let mut server = Server::start(&workspace);
    for (tool, arguments) in [
        ("project_map", json!({"path": workspace})),
        ("workspace_stats", json!({"path": workspace})),
        (
            "fuzzy_find",
            json!({"pattern": "found", "paths": [workspace]}),
        ),
        (
            "text_search",
            json!({"query": "needle", "paths": [workspace]}),
        ),
    ] {
        let result = server.call(tool, arguments);
        assert!(result.get("error").is_none(), "{tool}: {result:#}");
    }
    let rejected = server.call(
        "text_search",
        json!({"query": "needle", "paths": [workspace], "includes": [pattern]}),
    );
    assert_eq!(rejected["error"]["code"], "invalid_argument");
    server.close();
}

#[test]
fn long_symbol_names_do_not_multiply_the_output() {
    let (_root, workspace) = workspace();
    let long_name = "a".repeat(200_000);
    let functions = (0..2_000)
        .map(|i| format!("fn f{i}(){{}}"))
        .collect::<String>();
    fs::write(
        workspace.join("long.rs"),
        format!("mod {long_name}{{ {functions} }}\n"),
    )
    .unwrap();
    fs::write(
        workspace.join("nested.rs"),
        nested("mod a{mod b{", "fn inner(){}", "}}", 1_500),
    )
    .unwrap();
    fs::write(
        workspace.join("chain.js"),
        format!(
            "function target() {{ start{}; }}\n",
            ".next()".repeat(5_000)
        ),
    )
    .unwrap();
    let mut server = Server::start(&workspace);

    let symbols = server.call("get_symbols", json!({"path": workspace.join("long.rs")}));
    // 2,000 functions times a 200,000-byte module name would be 400 MB.
    assert!(symbols.to_string().len() < 4_000_000);
    let found = server.call(
        "find_definition",
        json!({"symbol": "f1999", "paths": [workspace]}),
    );
    assert!(found.to_string().contains("long.rs"), "{found:#}");

    let nested = server.call(
        "find_definition",
        json!({"symbol": "a.b.inner", "paths": [workspace.join("nested.rs")]}),
    );
    assert!(nested.to_string().contains("nested.rs"), "{nested:#}");

    let calls = server.call(
        "get_call_graph",
        json!({"file_path": workspace.join("chain.js"), "symbol": "target"}),
    );
    assert!(calls.to_string().len() < 1_000_000);
    server.close();
}

/// Builds a GNU long-name record followed by a file with that name.
fn tar_with_long_name(name_bytes: usize) -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_path("././@LongLink").unwrap();
    header.set_entry_type(tar::EntryType::GNULongName);
    header.set_size(name_bytes as u64);
    header.set_mode(0o644);
    header.set_cksum();
    archive
        .append(&header, std::io::repeat(b'n').take_bytes(name_bytes))
        .unwrap();
    let mut header = tar::Header::new_gnu();
    header.set_path("short").unwrap();
    header.set_size(5);
    header.set_mode(0o644);
    header.set_cksum();
    archive.append(&header, &b"hello"[..]).unwrap();
    archive.into_inner().unwrap()
}

trait TakeBytes: std::io::Read + Sized {
    fn take_bytes(self, bytes: usize) -> std::io::Take<Self> {
        std::io::Read::take(self, bytes as u64)
    }
}

impl<R: std::io::Read> TakeBytes for R {}

#[test]
fn archive_metadata_is_bounded_but_large_files_are_listed() {
    let (_root, workspace) = workspace();
    let oversized = workspace.join("oversized.tar");
    fs::write(&oversized, tar_with_long_name(9 * 1024 * 1024)).unwrap();
    let ordinary = workspace.join("ordinary.tar");
    fs::write(&ordinary, tar_with_long_name(300)).unwrap();

    // File data between entries is larger than the metadata limit.
    let large = workspace.join("large.tar");
    let mut archive = tar::Builder::new(fs::File::create(&large).unwrap());
    for name in ["first.bin", "second.bin", "third.txt"] {
        let size = if name == "third.txt" {
            5
        } else {
            9 * 1024 * 1024
        };
        let mut header = tar::Header::new_gnu();
        header.set_size(size as u64);
        header.set_mode(0o644);
        archive
            .append_data(&mut header, name, std::io::repeat(b'x').take_bytes(size))
            .unwrap();
    }
    archive.finish().unwrap();

    let mut server = Server::start(&workspace);
    for arguments in [
        json!({"archive_path": oversized}),
        json!({"archive_path": oversized, "inner_path": "missing"}),
    ] {
        let response = server.call("peek_archive", arguments);
        assert!(
            response["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("metadata is larger than")),
            "{response:.300}"
        );
    }
    let listed = server.call("peek_archive", json!({"archive_path": ordinary}));
    assert_eq!(listed["entries"][0]["name"], "n".repeat(300));
    let listed = server.call("peek_archive", json!({"archive_path": large}));
    assert_eq!(listed["total_entries"], 3, "{listed:#}");
    let read = server.call(
        "peek_archive",
        json!({"archive_path": large, "inner_path": "third.txt"}),
    );
    assert_eq!(read["content"], "xxxxx");
    server.close();
}

#[test]
fn dense_searches_return_the_first_matches_in_order() {
    let (_root, workspace) = workspace();
    for name in ["c.txt", "a.txt", "b.txt"] {
        fs::write(workspace.join(name), "hit\n".repeat(50_000)).unwrap();
    }
    fs::write(workspace.join("0.txt"), "miss\nhit\nmiss\n").unwrap();
    let mut server = Server::start(&workspace);
    for _ in 0..3 {
        let result = server.call(
            "text_search",
            json!({"query": "hit", "paths": [workspace], "max_results": 5}),
        );
        let matches = result["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                (
                    item["file"].as_str().unwrap().to_string(),
                    item["line"].as_u64().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        let expected = [
            ("0.txt", 2),
            ("a.txt", 1),
            ("a.txt", 2),
            ("a.txt", 3),
            ("a.txt", 4),
        ]
        .map(|(file, line)| (file.to_string(), line));
        assert_eq!(matches, expected);
        assert_eq!(result["limit_reached"], true);
        assert_eq!(result["complete"], false);
    }
    // Lines after the last returned match are context even if they match as well.
    let result = server.call(
        "text_search",
        json!({"query": "hit", "paths": [workspace.join("a.txt")], "max_results": 2, "context_lines": 2}),
    );
    assert_eq!(result["matches"][1]["line"], 2);
    assert_eq!(result["matches"][1]["context_after"], json!(["hit", "hit"]));
    server.close();
}

#[test]
fn unrelated_large_files_do_not_stall_directory_comparison() {
    let (_root, workspace) = workspace();
    for (side, prefix) in [("left", "l"), ("right", "r")] {
        let directory = workspace.join(side);
        fs::create_dir(&directory).unwrap();
        // A plain Myers diff of these two needs billions of steps.
        let lines = (0..60_000)
            .map(|i| format!("{prefix}{i}\n"))
            .collect::<String>();
        fs::write(directory.join("same_name.txt"), lines).unwrap();
        for file in 0..150 {
            let text = (0..60)
                .map(|line| format!("{prefix} {file} {line}\n"))
                .collect::<String>();
            fs::write(directory.join(format!("{prefix}{file}.txt")), text).unwrap();
        }
    }
    let moved = "moved without changes\n".repeat(20);
    fs::write(workspace.join("left/old_place.txt"), &moved).unwrap();
    fs::write(workspace.join("right/new_place.txt"), &moved).unwrap();
    let edited = (0..40).map(|i| format!("line {i}\n")).collect::<String>();
    fs::write(workspace.join("left/before.txt"), &edited).unwrap();
    fs::write(
        workspace.join("right/after.txt"),
        edited.replace("line 7\n", "line seven\n"),
    )
    .unwrap();

    let mut server = Server::start(&workspace);
    let started = Instant::now();
    let result = server.call(
        "compare_directories",
        json!({"left_path": workspace.join("left"), "right_path": workspace.join("right")}),
    );
    assert!(started.elapsed() < Duration::from_secs(30));
    let renames = result["renamed_files"].as_array().unwrap();
    let renamed = |old: &str| {
        renames
            .iter()
            .find(|rename| rename["old_path"] == old)
            .unwrap_or_else(|| panic!("{old} is missing: {renames:#?}"))
    };
    assert_eq!(renames.len(), 2, "{renames:#?}");
    assert_eq!(renamed("old_place.txt")["new_path"], "new_place.txt");
    assert_eq!(renamed("old_place.txt")["similarity"], 1.0);
    assert_eq!(renamed("before.txt")["new_path"], "after.txt");
    assert_eq!(renamed("before.txt")["modified_after_rename"], true);
    server.close();
}

#[tokio::test]
async fn reads_stop_when_cancelled_but_writes_finish() {
    let (_root, workspace) = workspace();
    let source = workspace.join("source.rs");
    fs::write(&source, "use std::fs;\npub fn target() { helper(); }\n").unwrap();
    let json_file = workspace.join("data.json");
    fs::write(&json_file, "{}\n").unwrap();
    let archive = workspace.join("ordinary.tar");
    fs::write(&archive, tar_with_long_name(10)).unwrap();
    let copy = workspace.join("copy");
    fs::create_dir(&copy).unwrap();
    fs::write(copy.join("source.rs"), "pub fn other() {}\n").unwrap();

    let call = async |name: &str, arguments: Value| {
        let key = format!("hostile-inputs-{name}");
        let _token = codeloupe_mcp::cancellation::register(key.clone());
        codeloupe_mcp::cancellation::cancel(&key);
        let result = codeloupe_mcp::tools::call_tool_with_cancellation(
            json!({"name": name, "arguments": arguments}),
            Some(key.clone()),
        )
        .await;
        codeloupe_mcp::cancellation::remove(&key);
        match result {
            Ok(response) => response.to_string(),
            Err(error) => format!("{error:#}"),
        }
    };
    for (name, arguments) in [
        ("file_hash", json!({"path": source})),
        ("read_file_range", json!({"path": source})),
        ("count_file_lines", json!({"path": source})),
        ("validate_json", json!({"path": json_file})),
        ("peek_archive", json!({"archive_path": archive})),
        ("get_symbols", json!({"path": source})),
        ("list_imports", json!({"path": source})),
        ("list_exports", json!({"path": source})),
        (
            "get_call_graph",
            json!({"file_path": source, "symbol": "target"}),
        ),
        (
            "compare_directories",
            json!({"left_path": workspace, "right_path": copy}),
        ),
    ] {
        let outcome = call(name, arguments).await;
        assert!(outcome.contains("operation cancelled"), "{name}: {outcome}");
    }

    let written = workspace.join("written.txt");
    let outcome = call("create_file", json!({"path": written, "content": "done\n"})).await;
    assert!(outcome.contains("sha256_after"), "{outcome}");
    assert_eq!(fs::read_to_string(written).unwrap(), "done\n");
}

/// Creates a `.tar.gz` that takes far longer to unpack than the test waits.
fn write_slow_archive(path: &Path) {
    let mut encoder =
        flate2::write::GzEncoder::new(fs::File::create(path).unwrap(), flate2::Compression::fast());
    let mut header = tar::Header::new_gnu();
    header.set_path("zeros").unwrap();
    header.set_size(1 << 40);
    header.set_mode(0o644);
    header.set_cksum();
    encoder.write_all(header.as_bytes()).unwrap();
    encoder.write_all(&vec![0u8; 64 * 1024 * 1024]).unwrap();
    let one_member = encoder.finish().unwrap();
    drop(one_member);
}

#[test]
fn cancelled_work_does_not_keep_the_server_running() {
    let (_root, workspace) = workspace();
    let archive = workspace.join("slow.tar.gz");
    write_slow_archive(&archive);
    let mut server = Server::start(&workspace);
    for _ in 0..40 {
        let id = server.send_request(
            "tools/call",
            json!({"name": "peek_archive", "arguments": {"archive_path": archive}}),
        );
        server.send(
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}}),
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    // More calls were cancelled than there are slots, so the slots must be free again.
    let result = server.call("file_hash", json!({"path": archive}));
    assert!(result["sha256"].is_string(), "{result:#}");
    assert!(server.close() < Duration::from_secs(5));
}

/// Every tool that walks a directory and applies its ignore files.
fn directory_calls(directory: &Path) -> Vec<(&'static str, Value)> {
    let mut calls = vec![
        ("project_map", json!({"path": directory})),
        ("workspace_stats", json!({"path": directory})),
        (
            "compare_directories",
            json!({"left_path": directory, "right_path": directory}),
        ),
    ];
    for (tool, key, value) in [
        ("fuzzy_find", "pattern", "found"),
        ("fuzzy_find", "pattern", "**/found*"),
        ("text_search", "query", "needle"),
        ("find_definition", "symbol", "needle"),
        ("find_references", "symbol", "needle"),
        ("read_symbol_body", "symbol", "needle"),
    ] {
        calls.push((tool, json!({key: value, "paths": [directory]})));
    }
    calls
}

/// Asserts that every tool refuses the ignore file in `workspace/sub` and says so, and that
/// `include_ignored` gets around it.
fn assert_ignore_file_is_refused(workspace: &Path, reason: &str) {
    fs::write(workspace.join("sub/found.rs"), "fn needle() {}\n").unwrap();
    let mut server = Server::start(workspace);
    let started = Instant::now();
    // The walk meets the file below its root, or uses it for the root itself.
    for directory in [workspace.to_path_buf(), workspace.join("sub")] {
        for (tool, arguments) in directory_calls(&directory) {
            let response = server.call(tool, arguments.clone()).to_string();
            assert!(response.contains(reason), "{tool} {arguments}: {response}");
        }
    }
    let found = server.call(
        "text_search",
        json!({"query": "needle", "paths": [workspace], "include_ignored": true}),
    );
    assert!(found.to_string().contains("found.rs"), "{found:#}");
    let excluded = server.call(
        "text_search",
        json!({"query": "needle", "paths": [workspace], "excludes": ["sub"]}),
    );
    assert_eq!(excluded["complete"], true, "{excluded:#}");
    assert!(started.elapsed() < Duration::from_secs(30));
    server.close();
}

/// Loading ignore rules takes several hundred times the size of the file.
#[test]
fn large_ignore_files_are_refused() {
    let (_root, workspace) = workspace();
    fs::create_dir(workspace.join("sub")).unwrap();
    fs::write(workspace.join("sub/.gitignore"), "#\n".repeat(300_000)).unwrap();
    assert_ignore_file_is_refused(&workspace, "too large");
}

/// Reading `/dev/zero` as a list of rules never ends and fills the memory.
#[cfg(unix)]
#[test]
fn ignore_files_that_link_to_devices_are_refused() {
    let (_root, workspace) = workspace();
    fs::create_dir(workspace.join("sub")).unwrap();
    std::os::unix::fs::symlink("/dev/zero", workspace.join("sub/.gitignore")).unwrap();
    assert_ignore_file_is_refused(&workspace, "must be a regular file");
}

/// Git can store these links. Opening one would send the user's credentials to the host.
#[cfg(windows)]
#[test]
fn files_with_fixed_names_do_not_open_network_links() {
    use std::os::windows::fs::symlink_file;
    let (_root, workspace) = workspace();
    let sub = workspace.join("sub");
    fs::create_dir(&sub).unwrap();
    let target = r"\\codeloupe-test.invalid\share\file";
    if let Err(error) = symlink_file(target, sub.join(".gitignore")) {
        // Creating links can need a privilege, which the CI runners have.
        assert!(std::env::var_os("CI").is_none(), "{error}");
        return;
    }
    assert_ignore_file_is_refused(&workspace, "must be a regular file");

    fs::remove_file(sub.join(".gitignore")).unwrap();
    for name in ["Cargo.toml", "package.json", ".hg", "found.sln"] {
        symlink_file(target, sub.join(name)).unwrap();
    }
    let mut server = Server::start(&workspace);
    let started = Instant::now();
    for (tool, arguments) in directory_calls(&sub) {
        let response = server.call(tool, arguments);
        assert!(response.get("error").is_none(), "{tool}: {response:#}");
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    server.close();
}

/// The time grew with the third power of the depth.
#[test]
fn searches_in_deep_directories_stay_fast() {
    let (_root, workspace) = workspace();
    let deep = workspace.join("a/".repeat(300));
    // Long paths need the verbatim prefix on Windows.
    let deep = match cfg!(windows) {
        true => PathBuf::from(format!(r"\\?\{}", deep.display()).replace('/', "\\")),
        false => deep,
    };
    fs::create_dir_all(&deep).unwrap();
    fs::write(deep.join("found.rs"), "fn needle() {}\n").unwrap();
    let mut server = Server::start(&workspace);
    let started = Instant::now();
    let found = server.call(
        "text_search",
        json!({"query": "needle", "paths": [workspace]}),
    );
    assert!(found.to_string().contains("found.rs"), "{found:#}");
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    server.close();
}

/// Each open comment makes the parser read to the end of the file again.
#[test]
fn unterminated_nested_comments_are_abandoned_quickly() {
    let (_root, workspace) = workspace();
    let path = workspace.join("a.swift");
    fs::write(&path, "/*".repeat(50 * 1024)).unwrap();
    let mut server = Server::start(&workspace);
    let started = Instant::now();
    let symbols = server.call("get_symbols", json!({"path": path}));
    assert_eq!(symbols["error"]["code"], "too_large", "{symbols:#}");
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
    server.close();
}

/// The host does not exist, so a tool that tried to open the share would wait for it.
#[cfg(windows)]
#[test]
fn read_tools_do_not_contact_undeclared_network_hosts() {
    let (_root, workspace) = workspace();
    let link = workspace.join("docs");
    // Creating links can need a privilege.
    let has_link =
        std::os::windows::fs::symlink_dir(r"\\codeloupe-test.invalid\share", &link).is_ok();
    let absolute_link = link.join("file.txt").to_string_lossy().into_owned();
    let mut server = Server::start(&workspace);
    let started = Instant::now();
    let mut paths = vec![
        r"\\codeloupe-test.invalid\share\file.txt",
        r"\\?\UNC\codeloupe-test.invalid\share\file.txt",
        r"\\?\unc\codeloupe-test.invalid\share\file.txt",
        "//codeloupe-test.invalid/share/file.txt",
        "file://codeloupe-test.invalid/share/file.txt",
    ];
    if has_link {
        paths.extend(["docs/file.txt", absolute_link.as_str()]);
    }
    for path in paths {
        for (tool, arguments) in [
            ("read_file_range", json!({"path": path})),
            ("resolve_path", json!({"path": path})),
            ("text_search", json!({"query": "x", "paths": [path]})),
            ("read_snippets", json!({"requests": [{"path": path}]})),
            (
                "batch_tool_call",
                json!({"calls": [{"tool": "file_hash", "args": {"path": path}}]}),
            ),
            (
                "move_file",
                json!({"source": "a.txt", "destination": "b.txt", "dry_run": true, "reference_hints": {"paths": [path]}}),
            ),
        ] {
            let response = server.call(tool, arguments).to_string();
            assert!(
                response.contains("network host"),
                "{tool} {path}: {response}"
            );
        }
        // A write asks for a confirmation, also without contacting the host. A preview would
        // contact it too.
        let copy = json!({"source": path, "destination": "b.txt", "dry_run": true});
        for (tool, arguments) in [
            ("create_file", json!({"path": path, "content": "x"})),
            ("copy_file", copy.clone()),
            ("move_file", copy.clone()),
            (
                "edit_files",
                json!({"operations": [{"op": "delete", "path": path}], "dry_run": true}),
            ),
            (
                "batch_tool_call",
                json!({"calls": [{"tool": "copy_file", "args": copy}]}),
            ),
        ] {
            let response = server.call(tool, arguments);
            assert_eq!(
                response["error"]["code"], "risk_confirmation_required",
                "{tool} {path}: {response:#}"
            );
        }
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    server.close();
}

/// `gitdir:` can name a network share. Here it names a local directory whose exclude file
/// would hide a file, which shows whether a tool followed it.
#[test]
fn searches_do_not_follow_the_gitdir_of_a_git_file() {
    let (root, workspace) = workspace();
    let elsewhere = root.path().join("elsewhere");
    fs::create_dir_all(elsewhere.join("info")).unwrap();
    fs::write(
        elsewhere.join("commondir"),
        format!("{}\n", elsewhere.display()),
    )
    .unwrap();
    fs::write(elsewhere.join("info/exclude"), "probe.rs\n").unwrap();
    let gitdir = format!("gitdir: {}\n", elsewhere.display());
    let vendor = workspace.join("vendor");
    let module = vendor.join("module");
    fs::create_dir_all(&module).unwrap();
    fs::write(module.join(".git"), gitdir).unwrap();
    fs::write(module.join("probe.rs"), "fn probe_symbol() {}\n").unwrap();
    let mut server = Server::start(&workspace);
    // The file can be in the searched directory, below it, or above it.
    fs::create_dir(module.join("inner")).unwrap();
    fs::copy(module.join("probe.rs"), module.join("inner/probe.rs")).unwrap();
    for scope in [&vendor, &module, &module.join("inner")] {
        for (tool, arguments) in [
            (
                "text_search",
                json!({"query": "probe_symbol", "paths": [scope]}),
            ),
            (
                "find_definition",
                json!({"symbol": "probe_symbol", "paths": [scope]}),
            ),
            (
                "find_references",
                json!({"symbol": "probe_symbol", "paths": [scope]}),
            ),
            (
                "fuzzy_find",
                json!({"pattern": "probe.rs", "paths": [scope]}),
            ),
            ("project_map", json!({"path": scope})),
            ("workspace_stats", json!({"path": scope})),
            (
                "compare_directories",
                json!({"left_path": scope, "right_path": elsewhere}),
            ),
        ] {
            let response = server.call(tool, arguments).to_string();
            assert!(
                response.contains("probe.rs"),
                "{tool} {}: {response}",
                scope.display()
            );
        }
    }
    server.close();
}

#[test]
fn a_stray_line_does_not_hide_the_next_message() {
    let (_root, workspace) = workspace();
    let mut server = Server::start(&workspace);
    let stdin = server.stdin.as_mut().unwrap();
    writeln!(stdin, "warning: this line is not a message").unwrap();
    writeln!(stdin, "my-app: started").unwrap();
    stdin.flush().unwrap();
    let response = server.request("tools/list", json!({}));
    assert!(response["result"]["tools"].is_array(), "{response:#}");
    server.close();
}

#[cfg(windows)]
#[test]
fn pipes_and_devices_are_rejected_before_they_are_opened() {
    let (_root, workspace) = workspace();
    let mut server = Server::start(&workspace);
    for path in [
        r"\\.\pipe\codeloupe-test",
        r"\\?\pipe\codeloupe-test",
        "//./pipe/codeloupe-test",
        r"\\localhost\pipe\codeloupe-test",
        r"\\localhost\IPC$\codeloupe-test",
        r"\\127.0.0.1\\PIPE\codeloupe-test",
        r"\\?\UNC\localhost\pipe\codeloupe-test",
        r"\\?\GLOBALROOT\Device\NamedPipe\codeloupe-test",
        r"\\.\PhysicalDrive0",
        "NUL",
    ] {
        for (tool, arguments) in [
            ("read_file_range", json!({"path": path})),
            ("file_hash", json!({"path": path})),
            ("resolve_path", json!({"path": path})),
            ("text_search", json!({"query": "x", "paths": [path]})),
            (
                "read_snippets",
                json!({"requests": [{"path": path, "start_line": 1, "end_line": 1}]}),
            ),
        ] {
            let response = server.call(tool, arguments);
            assert_eq!(
                response["error"]["code"], "invalid_argument",
                "{tool} {path}: {response:#}"
            );
        }
    }
    let plain = workspace.join("pipe");
    fs::create_dir(&plain).unwrap();
    fs::write(plain.join("file.txt"), "text\n").unwrap();
    for path in [
        plain.join("file.txt").display().to_string(),
        format!(r"\\?\{}", plain.join("file.txt").display()),
    ] {
        let response = server.call("file_hash", json!({"path": path}));
        assert!(response["sha256"].is_string(), "{path}: {response:#}");
    }
    server.close();
}
