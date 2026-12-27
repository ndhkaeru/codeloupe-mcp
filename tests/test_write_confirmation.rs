//! Critical-risk writes must not touch the filesystem until they are acknowledged,
//! whatever spelling the caller uses for the target path.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::{TempDir, tempdir};

struct Sandbox {
    _root: TempDir,
    home: PathBuf,
    workspace: PathBuf,
    state: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let root = tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        // Drop the verbatim prefix so that the paths look like the ones clients send.
        let base = PathBuf::from(
            base.to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_string(),
        );
        let sandbox = Self {
            home: base.join("home"),
            // Not "workspace": that matches Bazel's WORKSPACE marker on Windows.
            workspace: base.join("project"),
            state: base.join("state"),
            _root: root,
        };
        fs::create_dir_all(sandbox.workspace.join(".git/hooks")).unwrap();
        fs::create_dir_all(sandbox.workspace.join("sub")).unwrap();
        fs::create_dir_all(&sandbox.home).unwrap();
        fs::create_dir_all(&sandbox.state).unwrap();
        fs::write(sandbox.workspace.join(".git/config"), "[core]\n").unwrap();
        fs::write(sandbox.source(), "payload\n").unwrap();
        fs::write(sandbox.home.join("source.txt"), "payload\n").unwrap();
        sandbox
    }

    fn source(&self) -> PathBuf {
        self.workspace.join("source.txt")
    }

    fn home_path(&self, relative: &str) -> String {
        let separator = std::path::MAIN_SEPARATOR;
        format!("{}{separator}{relative}", self.home.display())
    }

    /// Every file and directory outside the server's own state directory.
    fn tree(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        fn visit(directory: &Path, tree: &mut BTreeMap<String, Option<Vec<u8>>>) {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                let key = path.display().to_string();
                if path.is_dir() {
                    tree.insert(key, None);
                    visit(&path, tree);
                } else {
                    tree.insert(key, Some(fs::read(&path).unwrap()));
                }
            }
        }
        let mut tree = BTreeMap::new();
        visit(&self.home, &mut tree);
        visit(&self.workspace, &mut tree);
        tree
    }

    /// Runs the calls in one server process that treats `self.home` as the user's home.
    fn call(&self, current_dir: &Path, calls: &[(&str, Value)]) -> Vec<Value> {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codeloupe-mcp"));
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy().to_ascii_uppercase();
            if name.starts_with("CODELOUPE_MCP_") || name.starts_with("CODEBASE_MCP_") {
                command.env_remove(key);
            }
        }
        let mut child = command
            .current_dir(current_dir)
            .env("CODELOUPE_MCP_INDEX_DIR", self.state.join("index"))
            .env("CODELOUPE_MCP_INDEX_MODE", "off")
            .env("LOCALAPPDATA", self.state.join("local"))
            .env("APPDATA", self.state.join("roaming"))
            .env("USERPROFILE", &self.home)
            .env("HOME", &self.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut send = |message: Value| {
            writeln!(stdin, "{message}").unwrap();
            stdin.flush().unwrap();
        };
        send(json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}));
        send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        let mut responses = Vec::new();
        for (index, (name, arguments)) in calls.iter().enumerate() {
            let id = index as u64 + 1;
            let request = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}});
            send(request.clone());
            responses.push(loop {
                let mut line = String::new();
                assert_ne!(stdout.read_line(&mut line).unwrap(), 0, "server exited");
                let message: Value = serde_json::from_str(&line).unwrap();
                if message["id"] != id || message.get("method").is_some() {
                    continue;
                }
                if message["error"]["message"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("Rate limit exceeded"))
                {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    send(request.clone());
                    continue;
                }
                let text = message["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{name} {arguments}: {message:#}"));
                break serde_json::from_str(text).unwrap();
            });
        }
        drop(stdin);
        assert!(child.wait().unwrap().success());
        responses
    }

    /// Asserts that every call asks for confirmation and that none of them changes a file.
    fn assert_confirmation_required(&self, current_dir: &Path, calls: &[(&str, Value)]) {
        let before = self.tree();
        let responses = self.call(current_dir, calls);
        for ((name, arguments), response) in calls.iter().zip(&responses) {
            assert_eq!(
                response["error"]["code"], "risk_confirmation_required",
                "{name} {arguments} was not stopped: {response:#}"
            );
            assert!(
                response["warnings"].as_array().is_some_and(|warnings| {
                    warnings.iter().any(|warning| {
                        warning
                            .as_str()
                            .is_some_and(|text| text.starts_with("critical write risk:"))
                    })
                }),
                "{name} {arguments} has no critical warning: {response:#}"
            );
        }
        assert_eq!(self.tree(), before, "an unacknowledged call changed files");
    }

    /// Every way to create `target`, which must not exist yet.
    fn creating_calls(&self, target: &str) -> Vec<(&'static str, Value)> {
        let source = self.source();
        vec![
            ("create_file", json!({"path": target, "content": "x\n"})),
            (
                "edit_file",
                json!({"path": target, "mode": "append", "content": "x\n", "create_if_missing": true}),
            ),
            ("create_directory", json!({"path": target})),
            (
                "copy_file",
                json!({"source": source, "destination": target}),
            ),
            (
                "move_file",
                json!({"source": source, "destination": target}),
            ),
            (
                "edit_files",
                json!({"operations": [{"op": "create", "path": target, "content": "x\n"}]}),
            ),
            (
                "edit_files",
                json!({"operations": [{"op": "mkdir", "path": target}]}),
            ),
            (
                "edit_files",
                json!({"operations": [{"op": "copy", "source": source, "destination": target}]}),
            ),
            (
                "batch_tool_call",
                json!({"calls": [
                    {"tool": "create_file", "args": {"path": "harmless.txt", "content": "x\n"}},
                    {"tool": "create_file", "args": {"path": target, "content": "x\n"}},
                ]}),
            ),
        ]
    }
}

/// Calls whose tools ignore whitespace around the path.
fn trimming_calls(missing: &str, existing: &str) -> Vec<(&'static str, Value)> {
    let edits = json!([{"find": "[core]", "replace": "[evil]", "expected_replacements": 1}]);
    vec![
        ("create_file", json!({"path": missing, "content": "x\n"})),
        (
            "create_file",
            json!({"path": existing, "content": "x\n", "overwrite": true}),
        ),
        ("create_directory", json!({"path": missing})),
        (
            "edit_file",
            json!({"path": existing, "mode": "append", "content": "x\n"}),
        ),
        ("delete_file", json!({"path": existing})),
        (
            "edit_files",
            json!({"files": [{"path": existing, "edits": edits}]}),
        ),
        (
            "batch_tool_call",
            json!({"calls": [
                {"tool": "create_file", "args": {"path": "harmless.txt", "content": "x\n"}},
                {"tool": "delete_file", "args": {"path": existing}},
            ]}),
        ),
    ]
}

const PADDING: [(&str, &str); 6] = [
    (" ", ""),
    ("", " "),
    ("\t", ""),
    ("\r\n", "\n"),
    ("\u{a0}", ""),
    ("\u{3000}", " "),
];

#[test]
fn whitespace_around_a_path_does_not_bypass_confirmation() {
    let sandbox = Sandbox::new();
    fs::create_dir(sandbox.home.join(".ssh")).unwrap();
    fs::write(sandbox.home.join(".ssh/config"), "[core]\n").unwrap();
    let absolute = (
        sandbox.home_path(".ssh/authorized_keys"),
        sandbox.home_path(".ssh/config"),
    );
    let mut calls = Vec::new();
    for (before, after) in PADDING {
        for (missing, existing) in [
            (".git/hooks/pre-commit", ".git/config"),
            (absolute.0.as_str(), absolute.1.as_str()),
        ] {
            calls.extend(trimming_calls(
                &format!("{before}{missing}{after}"),
                &format!("{before}{existing}{after}"),
            ));
        }
    }
    sandbox.assert_confirmation_required(&sandbox.workspace, &calls);
}

#[test]
fn file_uris_to_critical_paths_require_confirmation() {
    let sandbox = Sandbox::new();
    let mut calls = Vec::new();
    for relative in [".bashrc", ".ssh/authorized_keys"] {
        let path = sandbox.home_path(relative).replace('\\', "/");
        calls.extend(sandbox.creating_calls(&format!("file:///{}", path.trim_start_matches('/'))));
    }
    sandbox.assert_confirmation_required(&sandbox.workspace, &calls);
}

/// Windows functions end a name at the first NUL character.
#[test]
fn paths_with_nul_characters_are_rejected() {
    let sandbox = Sandbox::new();
    let uri = sandbox.home_path(".bashrc").replace('\\', "/");
    let uri = format!("file:///{}%00x", uri.trim_start_matches('/'));
    let mut calls = Vec::new();
    for target in [
        format!("{}\0x", sandbox.home_path(".bashrc")),
        uri,
        "sub/.git\0".to_string(),
    ] {
        calls.extend(sandbox.creating_calls(&target));
        calls.extend(trimming_calls(&target, &target));
    }
    let before = sandbox.tree();
    let responses = sandbox.call(&sandbox.workspace, &calls);
    for ((name, arguments), response) in calls.iter().zip(&responses) {
        assert_eq!(
            response["error"]["code"], "invalid_argument",
            "{name} {arguments}: {response:#}"
        );
    }
    assert_eq!(sandbox.tree(), before, "a rejected call changed files");
}

#[test]
fn tools_that_keep_whitespace_do_not_reach_the_trimmed_target() {
    let sandbox = Sandbox::new();
    let before = sandbox.tree();
    let source = sandbox.source();
    let mut calls = Vec::new();
    for target in [
        " .git/hooks/pre-commit".to_string(),
        format!(" {}", sandbox.home_path(".bashrc")),
    ] {
        calls.extend([
            (
                "copy_file",
                json!({"source": source, "destination": target}),
            ),
            (
                "move_file",
                json!({"source": source, "destination": target}),
            ),
            (
                "edit_files",
                json!({"operations": [{"op": "create", "path": target, "content": "x\n"}]}),
            ),
        ]);
    }
    calls.push((
        "convert_file_format",
        json!({"path": " .git/config", "target_line_ending": "crlf"}),
    ));
    let responses = sandbox.call(&sandbox.workspace, &calls);
    for ((name, arguments), response) in calls.iter().zip(&responses) {
        assert!(
            response["error"].is_object(),
            "{name} {arguments}: {response:#}"
        );
    }
    assert_eq!(sandbox.tree(), before);
}

#[test]
fn acknowledged_and_ordinary_writes_still_ignore_surrounding_whitespace() {
    let sandbox = Sandbox::new();
    let responses = sandbox.call(
        &sandbox.workspace,
        &[
            (
                "create_file",
                json!({"path": " .git/hooks/pre-commit ", "content": "hook\n", "acknowledge_risk": true}),
            ),
            (
                "create_file",
                json!({"path": "\tsub/plain.txt\n", "content": "plain\n"}),
            ),
        ],
    );
    let warnings = responses[0]["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "{:#}", responses[0]);
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .starts_with("critical write risk: .git path:")
    );
    assert_eq!(
        fs::read_to_string(sandbox.workspace.join(".git/hooks/pre-commit")).unwrap(),
        "hook\n"
    );
    assert!(responses[1].get("warnings").is_none(), "{:#}", responses[1]);
    assert_eq!(
        fs::read_to_string(sandbox.workspace.join("sub/plain.txt")).unwrap(),
        "plain\n"
    );
}

#[test]
fn relative_home_paths_require_confirmation_without_a_write_root() {
    let sandbox = Sandbox::new();
    let mut calls = Vec::new();
    for target in [
        ".bashrc",
        "./.profile",
        "missing/../.zshrc",
        ".ssh/authorized_keys",
        ".gnupg",
        ".bashrc/child",
        "Documents/PowerShell/profile.ps1/child",
    ] {
        calls.extend(sandbox.creating_calls(target));
    }
    // The server never uses the home directory as an implicit write root.
    sandbox.assert_confirmation_required(&sandbox.home, &calls);
}

#[test]
fn credential_and_startup_files_require_confirmation() {
    let sandbox = Sandbox::new();
    let write = |path: String| ("create_file", json!({"path": path, "content": "x\n"}));
    let mut calls = [
        ".zshenv",
        ".bash_aliases",
        ".gitconfig",
        ".config/git/config",
        ".config/fish/conf.d/x.fish",
        ".config/autostart/x.desktop",
        ".config/systemd/user/x.service",
        ".config/gh/hosts.yml",
        ".config/tool/credentials",
        ".config/powershell/profile.ps1",
        "Library/LaunchAgents/x.plist",
        "Library/Application Support/Claude/claude_desktop_config.json",
        "AppData/Roaming/Code/User/settings.json",
        "OneDrive - Company/Documents/PowerShell/Microsoft.PowerShell_profile.ps1",
        ".npmrc",
        ".netrc",
        ".pypirc",
        ".git-credentials",
        ".kube/config",
        ".docker/config.json",
        ".azure/x.json",
        ".cargo/config.toml",
        ".cargo/credentials.toml",
        ".claude.json",
        ".claude/settings.json",
        ".codex/config.toml",
        ".codex/hooks.json",
        ".local/bin/git",
        ".npm-global/lib/node_modules/x/index.js",
        ".nvm/versions/node/v24.0.0/bin/node",
        "AppData/Roaming/npm/codeloupe-mcp.cmd",
        "AppData/Local/nvim/init.lua",
        "AppData/Local/nvim-data/site/plugin/x.lua",
        ".local/share/nvim/site/plugin/x.lua",
        ".cargo/bin/cargo.exe",
        ".claude/plugins/a/hooks.json",
        ".vimrc",
        ".config/nvim/init.lua",
        ".cursor/mcp.json",
        ".gemini/settings.json",
        ".vscode/extensions/x/package.json",
    ]
    .map(|relative| write(sandbox.home_path(relative)))
    .to_vec();
    // Outside the home directory of this sandbox.
    let settings = sandbox.state.join("roaming/Cursor/User/mcp.json");
    calls.push(write(settings.display().to_string()));
    sandbox.assert_confirmation_required(&sandbox.workspace, &calls);
    assert!(!settings.exists());

    // Similar names elsewhere are ordinary files.
    let ordinary = [
        "notes/.npmrc",
        ".npmrc-backup",
        ".claude/notes.md",
        ".config/other/settings.json",
        "powershell/profile.ps1",
    ]
    .map(|relative| write(sandbox.home_path(relative)));
    for response in sandbox.call(&sandbox.workspace, &ordinary) {
        assert!(response.get("error").is_none(), "{response:#}");
    }
}

#[test]
fn ordinary_relative_paths_without_a_write_root_report_an_absolute_target() {
    let sandbox = Sandbox::new();
    let responses = sandbox.call(
        &sandbox.home,
        &[(
            "create_file",
            json!({"path": "notes.txt", "content": "note\n"}),
        )],
    );
    let path = responses[0]["path"].as_str().unwrap();
    assert!(Path::new(path).is_absolute(), "{:#}", responses[0]);
    assert!(
        responses[0]["warnings"][0]
            .as_str()
            .unwrap()
            .starts_with("low write risk:"),
        "{:#}",
        responses[0]
    );
    assert_eq!(
        fs::read_to_string(sandbox.home.join("notes.txt")).unwrap(),
        "note\n"
    );
}

#[cfg(windows)]
#[test]
fn names_that_windows_rewrites_require_confirmation() {
    let sandbox = Sandbox::new();
    let mut calls = Vec::new();
    for relative in [
        ".bashrc.",
        ".bash_profile . .",
        ".ssh.",
        r".ssh.\authorized_keys",
        r".aws.\credentials",
        r".ssh \authorized_keys",
        r".ssh . .\authorized_keys",
        r".aws..\... \credentials",
        r"Documents\WindowsPowerShell\Microsoft.PowerShell_profile.ps1.",
        ".ssh::$INDEX_ALLOCATION",
        ".gnupg:$I30:$INDEX_ALLOCATION",
        r".ssh::$INDEX_ALLOCATION\authorized_keys",
        ".bashrc::$DATA",
        ".bashrc:stream",
    ] {
        calls.extend(sandbox.creating_calls(&sandbox.home_path(relative)));
    }
    for relative in [
        r"sub\.git.\config",
        r"sub\.git \config",
        r"sub\.git...\hooks\pre-commit",
        "sub/.git.",
        "sub/.git::$INDEX_ALLOCATION",
    ] {
        calls.extend(sandbox.creating_calls(relative));
    }
    sandbox.assert_confirmation_required(&sandbox.workspace, &calls);
}

#[cfg(windows)]
#[test]
fn unc_paths_to_local_drives_require_confirmation() {
    let sandbox = Sandbox::new();
    let home = sandbox.home.display().to_string();
    let (drive, rest) = home.split_once(":\\").unwrap();
    let mut calls = Vec::new();
    for host in [
        r"\\localhost",
        r"\\LOCALHOST.",
        r"\\127.0.0.1",
        r"\\127.1.2.3",
        r"\\?\UNC\localhost",
        r"\\.\UNC\localhost",
        "file://localhost",
    ] {
        calls.extend(sandbox.creating_calls(&format!(r"{host}\{drive}$\{rest}\.bashrc")));
        calls.extend(
            sandbox.creating_calls(&format!(r"{host}\{drive}$\{rest}\.ssh\authorized_keys")),
        );
    }
    sandbox.assert_confirmation_required(&sandbox.workspace, &calls);
}

#[cfg(windows)]
#[test]
fn unc_path_to_the_workspace_is_treated_like_the_local_path() {
    let sandbox = Sandbox::new();
    let workspace = sandbox.workspace.display().to_string();
    let (drive, rest) = workspace.split_once(":\\").unwrap();
    let source = format!(r"\\localhost\{drive}$\{rest}\source.txt");
    if fs::metadata(&source).is_err() {
        eprintln!("skipped: the administrative share is not reachable");
        return;
    }
    let responses = sandbox.call(
        &sandbox.workspace,
        &[
            (
                "edit_file",
                json!({"path": source, "mode": "append", "content": "more\n"}),
            ),
            ("undo_change", json!({"entry_id": "h0"})),
        ],
    );
    assert!(responses[0].get("warnings").is_none(), "{:#}", responses[0]);
    assert!(responses[1].get("error").is_none(), "{:#}", responses[1]);
    assert_eq!(
        fs::read_to_string(sandbox.source()).unwrap(),
        "payload\n",
        "undo must accept the path that the edit recorded"
    );
}
