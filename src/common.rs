use serde_json::{Map, Value};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const WALK_THREADS_ENV_VARS: &[&str] = &[
    "CODELOUPE_MCP_WALK_THREADS",
    "codeloupe_mcp_WALK_THREADS",
    "CODEBASE_MCP_WALK_THREADS",
];
pub const INDEX_DIR_ENV_VARS: &[&str] = &[
    "CODELOUPE_MCP_INDEX_DIR",
    "codeloupe_mcp_INDEX_DIR",
    "CODEBASE_MCP_INDEX_DIR",
];
pub const TANTIVY_ENABLED_ENV_VARS: &[&str] = &[
    "CODELOUPE_MCP_TANTIVY_ENABLED",
    "codeloupe_mcp_TANTIVY_ENABLED",
    "CODEBASE_MCP_TANTIVY_ENABLED",
];
pub const WRITE_ROOTS_ENV_VARS: &[&str] = &[
    "CODELOUPE_MCP_WRITE_ROOTS",
    "codeloupe_mcp_WRITE_ROOTS",
    "CODEBASE_MCP_WRITE_ROOTS",
];

const VCS_WORKSPACE_MARKERS: &[&str] = &[".git", ".hg", ".svn"];
const PROJECT_WORKSPACE_MARKERS: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pnpm-workspace.yaml",
    "yarn.lock",
    "package-lock.json",
    "pyproject.toml",
    "requirements.txt",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
    "WORKSPACE",
    "WORKSPACE.bazel",
    "global.json",
    "Directory.Build.props",
    "CMakeLists.txt",
    "composer.json",
    "Gemfile",
    "mix.exs",
    "build.sbt",
];
const PROJECT_WORKSPACE_EXTENSIONS: &[&str] = &["sln", "slnx"];
pub const DEFAULT_EXCLUDED_DIRECTORY_NAMES: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".cache",
    ".next",
    ".venv",
    "__pycache__",
    "build",
    "coverage",
    "dist",
    "gen",
    "generated",
    "node_modules",
    "obj",
    "out",
    "target",
    "third_party",
    "vendor",
];
const MANAGED_BUILD_MARKERS: &[&str] = &[
    "global.json",
    "Directory.Build.props",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
];
const MANAGED_BUILD_EXTENSIONS: &[&str] = &["sln", "slnx", "csproj", "fsproj", "vbproj"];

pub fn ensure_object(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }

    match value {
        Value::Object(object) => object,
        _ => unreachable!("value was normalized into an object"),
    }
}

pub fn insert_object_field(target: &mut Value, key: impl Into<String>, value: Value) {
    ensure_object(target).insert(key.into(), value);
}

pub fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn env_var_os(names: &[&str]) -> Option<OsString> {
    env_var_os_with(names, |name| std::env::var_os(name))
}

fn env_var_os_with(
    names: &[&str],
    mut lookup: impl FnMut(&str) -> Option<OsString>,
) -> Option<OsString> {
    names.iter().find_map(|name| lookup(name))
}

pub fn path_from_input(raw: &str) -> PathBuf {
    uri_to_path(raw).unwrap_or_else(|| PathBuf::from(raw))
}

pub fn uri_to_path(raw: &str) -> Option<PathBuf> {
    if let Some(path_str) = raw.strip_prefix("file:///") {
        let decoded = percent_decode_uri_path(path_str);
        // The third slash precedes the drive on Windows. Elsewhere it is the root directory.
        if cfg!(windows) {
            return Some(PathBuf::from(decoded));
        }
        return Some(PathBuf::from(format!(
            "/{}",
            decoded.trim_start_matches('/')
        )));
    }

    if let Some(path_str) = raw.strip_prefix("file://") {
        let decoded = percent_decode_uri_path(path_str);
        if decoded.starts_with('/') || decoded.starts_with('\\') {
            return Some(PathBuf::from(decoded));
        }

        return Some(PathBuf::from(format!("//{}", decoded)));
    }

    None
}

fn percent_decode_uri_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0usize;

    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            decoded.push((high << 4) | low);
            index += 3;
            continue;
        }

        decoded.push(bytes[index]);
        index += 1;
    }

    String::from_utf8(decoded)
        .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }

    if normalized.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        normalized
    }
}

pub fn canonicalize_if_exists(path: PathBuf) -> PathBuf {
    if path.exists() {
        path.canonicalize().unwrap_or(path)
    } else {
        lexical_normalize(&path)
    }
}

pub fn common_path_root(paths: &[PathBuf]) -> Option<PathBuf> {
    let mut bases = paths.iter().map(|path| {
        let canonical = canonicalize_if_exists(path.clone());
        if canonical.is_file() {
            canonical
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or(canonical)
        } else {
            canonical
        }
    });
    let mut common = bases.next()?;
    let remaining = bases.collect::<Vec<_>>();

    while !remaining.iter().all(|path| path_is_within(path, &common)) {
        if !common.pop() {
            return None;
        }
    }

    Some(common)
}

pub fn looks_like_workspace_root(path: &Path) -> bool {
    if !path.exists() || !path.is_dir() {
        return false;
    }

    has_vcs_workspace_marker(path) || has_project_workspace_marker(path)
}

pub fn discover_workspace_root(start: &Path) -> Option<PathBuf> {
    let mut current = if start.is_dir() {
        start.to_path_buf()
    } else {
        start.parent()?.to_path_buf()
    };
    let mut project_root = None;

    loop {
        if has_vcs_workspace_marker(&current) {
            return Some(canonicalize_if_exists(current));
        }
        if project_root.is_none() && has_project_workspace_marker(&current) {
            project_root = Some(canonicalize_if_exists(current.clone()));
        }

        let Some(parent) = current.parent() else {
            break;
        };
        current = parent.to_path_buf();
    }

    project_root
}

/// Does not follow a link, which could name another computer.
fn has_entry(directory: &Path, name: &str) -> bool {
    directory.join(name).symlink_metadata().is_ok()
}

fn has_vcs_workspace_marker(path: &Path) -> bool {
    VCS_WORKSPACE_MARKERS
        .iter()
        .any(|marker| has_entry(path, marker))
}

fn has_project_workspace_marker(path: &Path) -> bool {
    if PROJECT_WORKSPACE_MARKERS
        .iter()
        .any(|marker| has_entry(path, marker))
    {
        return true;
    }

    fs_entries_have_project_extension(path)
}

fn fs_entries_have_project_extension(path: &Path) -> bool {
    std::fs::read_dir(path).ok().is_some_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .file_type()
                .ok()
                .is_some_and(|file_type| file_type.is_file())
                && entry
                    .path()
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| {
                        PROJECT_WORKSPACE_EXTENSIONS
                            .iter()
                            .any(|candidate| extension.eq_ignore_ascii_case(candidate))
                    })
        })
    })
}

pub fn is_default_excluded_directory_name(name: &str, include_managed_bin: bool) -> bool {
    DEFAULT_EXCLUDED_DIRECTORY_NAMES
        .iter()
        .any(|candidate| name.eq_ignore_ascii_case(candidate))
        || (include_managed_bin && name.eq_ignore_ascii_case("bin"))
}

pub fn workspace_uses_managed_build_outputs(path: &Path) -> bool {
    let start = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    let root =
        discover_workspace_root(start).unwrap_or_else(|| canonicalize_if_exists(start.into()));
    if MANAGED_BUILD_MARKERS
        .iter()
        .any(|marker| has_entry(&root, marker))
    {
        return true;
    }

    std::fs::read_dir(root).ok().is_some_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .file_type()
                .ok()
                .is_some_and(|file_type| file_type.is_file())
                && entry
                    .path()
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| {
                        MANAGED_BUILD_EXTENSIONS
                            .iter()
                            .any(|candidate| extension.eq_ignore_ascii_case(candidate))
                    })
        })
    })
}

pub fn preferred_workspace_root() -> Option<(PathBuf, &'static str)> {
    if let Some((root, _)) = crate::workspace_control::active_workspace() {
        let root = canonicalize_if_exists(root);
        if root.exists() && root.is_dir() {
            return Some((root, "active_workspace"));
        }
    }

    if let Some(active_runtime) = crate::indexer::get_active_runtime_snapshot() {
        let root = canonicalize_if_exists(PathBuf::from(active_runtime.workspace_root));
        if root.exists() && root.is_dir() {
            return Some((root, "active_index_workspace"));
        }
    }

    if let Ok(current_dir) = std::env::current_dir()
        && let Some(root) = discover_workspace_root(&current_dir)
    {
        return Some((root, "workspace_root_discovered"));
    }

    std::env::current_dir()
        .ok()
        .map(|cwd| (canonicalize_if_exists(cwd), "current_dir"))
}

pub fn default_tool_root() -> PathBuf {
    preferred_workspace_root()
        .map(|(root, _)| root)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Whether a path argument contains a NUL character. Windows functions end the name there,
/// so they would act on another file than the one that was checked.
pub fn contains_nul(raw: &str) -> bool {
    // `%00` in a file URI becomes a NUL character too.
    raw.contains('\0') || path_from_input(raw).to_string_lossy().contains('\0')
}

/// Converts a path for a Windows function that ends names at the first NUL character.
#[cfg(windows)]
pub fn null_terminated(path: &Path) -> std::io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide = path.as_os_str().encode_wide().collect::<Vec<_>>();
    if wide.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "paths cannot contain NUL characters",
        ));
    }
    wide.push(0);
    Ok(wide)
}

/// Whether a tool argument names a Windows device or pipe instead of a file.
///
/// Windows reports named pipes as regular files, but opening one can block forever.
pub fn is_device_path(raw: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let path = path_from_input(raw);
    let path = std::path::absolute(&path).unwrap_or(path);
    let text = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let share = |rest: &str| {
        rest.split('/')
            .filter(|part| !part.is_empty())
            .nth(1)
            .is_some_and(|share| matches!(share, "pipe" | "ipc$" | "mailslot"))
    };
    let device = text
        .strip_prefix("//./")
        .or_else(|| text.strip_prefix("//?/"));
    match (device, text.strip_prefix("//")) {
        (Some(device), _) => match device.strip_prefix("unc/") {
            Some(rest) => share(rest),
            None => !device.starts_with("volume{") && device.as_bytes().get(1) != Some(&b':'),
        },
        (None, Some(rest)) => share(rest),
        (None, None) => false,
    }
}

pub fn resolve_tool_path(raw: &str) -> PathBuf {
    resolve_tool_path_details(raw).path
}

#[derive(Debug, Clone)]
pub struct ToolPathResolution {
    pub path: PathBuf,
    pub resolution_basis: String,
    pub workspace_root: Option<PathBuf>,
    pub ambiguous_resolutions: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
struct PathResolutionCandidate {
    path: PathBuf,
    resolution_basis: String,
    workspace_root: Option<PathBuf>,
}

pub fn resolve_tool_path_details(raw: &str) -> ToolPathResolution {
    let path = path_from_input(raw);
    if path.is_absolute() {
        let resolved = canonicalize_if_exists(path);
        let workspace_root = crate::workspace_control::workspace_root_for_path(&resolved)
            .or_else(|| crate::indexer::indexed_workspace_root_for_path(&resolved))
            .or_else(|| discover_workspace_root(&resolved));
        return ToolPathResolution {
            path: resolved,
            resolution_basis: if raw.starts_with("file://") {
                "file_uri".to_string()
            } else {
                "absolute_input".to_string()
            },
            workspace_root,
            ambiguous_resolutions: Vec::new(),
        };
    }

    resolve_relative_tool_path(&path)
}

/// Resolves a write target to the absolute path that the operating system will open.
///
/// Resolving the result again returns the same path, so a resolved path can be
/// classified and then handed to a tool without changing its meaning.
pub fn resolve_write_tool_path(raw: &str) -> PathBuf {
    let path = path_from_input(raw);
    if path.is_absolute() {
        return settle_absolute_path(&path);
    }

    match preferred_write_root() {
        Some((root, _)) => settle_absolute_path(&without_verbatim_prefix(root).join(&path)),
        None => settle_absolute_path(&path),
    }
}

/// Drops the trailing dots and spaces that Windows removes when it creates a name.
///
/// `std::path::absolute` does this only for the last component, but creating the parents
/// of `.git \config` makes `.git ` the last component and therefore creates `.git`.
/// Verbatim paths (`\\?\`) are taken literally by Windows and stay unchanged.
fn without_trailing_dots_and_spaces(path: &Path) -> PathBuf {
    let verbatim = matches!(
        path.components().next(),
        Some(Component::Prefix(prefix)) if prefix.kind().is_verbatim()
    );
    if !cfg!(windows) || verbatim {
        return path.to_path_buf();
    }
    path.components()
        .filter_map(|component| match component {
            Component::Normal(name) => match name.to_str() {
                Some(name) => {
                    let kept = name.trim_end_matches(['.', ' ']);
                    (!kept.is_empty()).then(|| kept.into())
                }
                None => Some(name.to_os_string()),
            },
            other => Some(other.as_os_str().to_os_string()),
        })
        .collect()
}

/// Canonical Windows roots start with `\\?\`, which turns off name expansion for everything
/// joined to them: `.git.` would create a directory that ordinary programs cannot open.
/// Keeps the prefix for the rare root whose own name needs it.
fn without_verbatim_prefix(root: PathBuf) -> PathBuf {
    if !cfg!(windows) {
        return root;
    }
    let Some(text) = root.to_str() else {
        return root;
    };
    let plain = PathBuf::from(sanitize_verbatim_path_prefixes(text));
    match std::path::absolute(&plain) {
        Ok(expanded) if expanded == plain => plain,
        _ => root,
    }
}

/// Applies the rules the operating system uses to expand a path before opening it.
/// Repeats until stable because one pass can expose another rewrite.
fn settle_absolute_path(path: &Path) -> PathBuf {
    let mut current = lexical_normalize(path);
    for _ in 0..8 {
        let Ok(absolute) = std::path::absolute(&current) else {
            break;
        };
        let next = lexical_normalize(&without_trailing_dots_and_spaces(&absolute));
        if next == current {
            break;
        }
        current = next;
    }
    local_path_for_admin_share(&current).unwrap_or(current)
}

/// Follows a symbolic link to a file, so that replacing the file keeps the link.
///
/// Classify the write before calling this: the result no longer shows that a link led there.
pub fn follow_file_link(path: PathBuf) -> PathBuf {
    let is_link = std::fs::symlink_metadata(&path).is_ok_and(|data| data.file_type().is_symlink());
    if !is_link {
        return path;
    }
    match path.canonicalize() {
        Ok(target) => without_verbatim_prefix(target),
        Err(_) => path,
    }
}

pub fn resolve_existing_tool_path(raw: &str) -> anyhow::Result<PathBuf> {
    let resolved = resolve_tool_path(raw);
    if !resolved.exists() {
        // Names such as `[id]` are common in web projects, so only a missing path is a glob.
        if raw.contains(['*', '?', '[', ']']) {
            return Err(anyhow::anyhow!(
                "Path does not exist and contains glob syntax: '{raw}' (use includes/excludes for glob filters)"
            ));
        }
        return Err(anyhow::anyhow!(
            "Path does not exist: '{}' (resolved to {})",
            raw,
            normalize_display_path(&resolved)
        ));
    }

    Ok(resolved)
}

/// Whether a path contains wildcards. Brackets are valid in names, such as `app/[id]`.
pub fn contains_path_glob(raw: &str) -> bool {
    // The prefix `\\?\` of a verbatim Windows path is not a wildcard.
    let raw = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix("//?/"))
        .unwrap_or(raw);
    raw.contains(['*', '?'])
}

/// Lists the files that a relative argument can mean, best first, without opening them.
fn relative_tool_path_candidates(path: &Path) -> Vec<PathResolutionCandidate> {
    let mut candidates = Vec::new();

    if let Some((active_root, _)) = crate::workspace_control::active_workspace() {
        push_resolution_root(&mut candidates, active_root, "active_workspace", path);
    }

    if let Some(active_runtime) = crate::indexer::get_active_runtime_snapshot() {
        push_resolution_root(
            &mut candidates,
            PathBuf::from(active_runtime.workspace_root),
            "active_index_workspace",
            path,
        );
    }

    if let Ok(current_dir) = std::env::current_dir() {
        if let Some(root) = discover_workspace_root(&current_dir) {
            push_resolution_root(&mut candidates, root, "workspace_root_discovered", path);
        }
        push_resolution_root(&mut candidates, current_dir, "current_dir", path);
    }

    for root in crate::workspace_control::configured_workspace_roots() {
        push_resolution_root(&mut candidates, root, "configured_workspace", path);
    }

    for runtime in crate::indexer::get_runtime_snapshots() {
        push_resolution_root(
            &mut candidates,
            PathBuf::from(runtime.workspace_root),
            "registered_index_workspace",
            path,
        );
    }

    candidates
}

fn resolve_relative_tool_path(path: &Path) -> ToolPathResolution {
    let candidates = relative_tool_path_candidates(path);
    let selected_index = candidates
        .iter()
        .position(|candidate| candidate.path.exists())
        .unwrap_or(0);
    let selected =
        candidates
            .get(selected_index)
            .cloned()
            .unwrap_or_else(|| PathResolutionCandidate {
                path: PathBuf::from(path),
                resolution_basis: "relative_input".to_string(),
                workspace_root: None,
            });
    let selected_path = canonicalize_if_exists(selected.path);
    let selected_key = normalize_path_key(&selected_path);
    let mut ambiguous_resolutions = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        if index == selected_index || !candidate.path.exists() {
            continue;
        }
        let candidate_path = canonicalize_if_exists(candidate.path.clone());
        if normalize_path_key(&candidate_path) != selected_key {
            push_unique_path(&mut ambiguous_resolutions, candidate_path);
        }
    }

    ToolPathResolution {
        path: selected_path,
        resolution_basis: selected.resolution_basis,
        workspace_root: selected.workspace_root,
        ambiguous_resolutions,
    }
}

fn push_resolution_root(
    candidates: &mut Vec<PathResolutionCandidate>,
    root: PathBuf,
    basis: &str,
    relative_path: &Path,
) {
    let root = canonicalize_if_exists(root);
    push_resolution_candidate(
        candidates,
        PathResolutionCandidate {
            path: root.join(relative_path),
            resolution_basis: basis.to_string(),
            workspace_root: Some(root.clone()),
        },
    );

    let first_component = relative_path
        .components()
        .find_map(|component| match component {
            Component::Normal(value) => Some(value),
            _ => None,
        });
    if first_component == root.file_name()
        && let Some(parent) = root.parent()
    {
        push_resolution_candidate(
            candidates,
            PathResolutionCandidate {
                path: parent.join(relative_path),
                resolution_basis: format!("{basis}_parent"),
                workspace_root: Some(root),
            },
        );
    }
}

fn push_resolution_candidate(
    candidates: &mut Vec<PathResolutionCandidate>,
    candidate: PathResolutionCandidate,
) {
    let candidate_key = normalize_path_key(&candidate.path);
    if candidates
        .iter()
        .any(|existing| normalize_path_key(&existing.path) == candidate_key)
    {
        return;
    }
    candidates.push(candidate);
}

fn push_unique_path(paths: &mut Vec<PathBuf>, candidate: PathBuf) {
    let candidate_key = normalize_path_key(&candidate);
    if paths
        .iter()
        .any(|existing| normalize_path_key(existing) == candidate_key)
    {
        return;
    }

    paths.push(candidate);
}

pub fn preferred_write_root() -> Option<(PathBuf, &'static str)> {
    let writable_roots = crate::workspace_control::writable_workspace_roots();
    let has_declared_workspaces = crate::workspace_control::has_declared_workspace_roots();
    let active_root = crate::workspace_control::active_workspace()
        .map(|(root, _)| canonicalize_if_exists(root))
        .filter(|root| {
            writable_roots
                .iter()
                .any(|allowed| normalize_path_key(allowed) == normalize_path_key(root))
        });

    if let Some(active_root) = active_root.as_ref()
        && writable_roots
            .iter()
            .any(|root| normalize_path_key(root) == normalize_path_key(active_root))
    {
        return Some((active_root.clone(), "configured_active_workspace"));
    }
    if let Ok(current_dir) = std::env::current_dir()
        && let Some(root) = writable_roots
            .iter()
            .find(|root| path_is_within(&current_dir, root))
    {
        return Some((root.clone(), "configured_current_workspace"));
    }
    if writable_roots.len() == 1
        && let Some(root) = writable_roots.first().cloned()
    {
        return Some((root, "configured_workspace"));
    }

    if writable_roots.is_empty()
        && !has_declared_workspaces
        && let Ok(current_dir) = std::env::current_dir()
        && let Some(root) = discover_workspace_root(&current_dir)
        && implicit_write_root_allowed(&root)
    {
        return Some((root, "workspace_root_discovered"));
    }

    None
}

pub fn known_write_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let writable_roots = crate::workspace_control::writable_workspace_roots();
    let has_declared_workspaces = crate::workspace_control::has_declared_workspace_roots();
    if writable_roots.is_empty() && !has_declared_workspaces {
        if let Ok(current_dir) = std::env::current_dir()
            && let Some(root) = discover_workspace_root(&current_dir)
            && implicit_write_root_allowed(&root)
        {
            push_unique_path(&mut roots, root);
        }
    } else {
        for root in writable_roots {
            push_unique_path(&mut roots, root);
        }
    }
    if let Some(value) = env_var_os(WRITE_ROOTS_ENV_VARS) {
        for root in std::env::split_paths(&value) {
            push_unique_path(&mut roots, canonicalize_with_existing_ancestor(&root));
        }
    }
    roots
}

pub fn user_home_directories() -> Vec<PathBuf> {
    let mut homes = Vec::new();
    for variable in ["USERPROFILE", "HOME"] {
        if let Some(home) = std::env::var_os(variable).map(PathBuf::from) {
            push_unique_path(&mut homes, lexical_normalize(&home));
            push_unique_path(&mut homes, canonicalize_with_existing_ancestor(&home));
        }
    }
    homes
}

pub fn implicit_write_root_allowed(path: &Path) -> bool {
    let path = canonicalize_with_existing_ancestor(path);
    if path.parent().is_none() {
        return false;
    }

    !user_home_directories()
        .iter()
        .any(|home| paths_equivalent(&path, home))
}

fn paths_equivalent(left: &Path, right: &Path) -> bool {
    let left = normalize_display_path(&canonicalize_with_existing_ancestor(left));
    let right = normalize_display_path(&canonicalize_with_existing_ancestor(right));
    #[cfg(windows)]
    {
        left.eq_ignore_ascii_case(&right)
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

pub fn canonicalize_with_existing_ancestor(path: &Path) -> PathBuf {
    let local = local_path_for_admin_share(path);
    let canonical = canonicalize_existing_ancestor(local.as_deref().unwrap_or(path));
    // A mapped drive can lead back to a local administrative share. Map it only once:
    // the drive can be mapped to a share of its own name.
    match local_path_for_admin_share(&canonical) {
        Some(local) => canonicalize_existing_ancestor(&local),
        None => canonical,
    }
}

fn canonicalize_existing_ancestor(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }

    // Expand the path as the operating system would, so that components which do not
    // exist yet are compared under the name they will get.
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let absolute = without_trailing_dots_and_spaces(&absolute);
    let path = absolute.as_path();
    let mut missing_components = Vec::new();
    let mut current = path;
    while !current.exists() {
        let Some(name) = current.file_name() else {
            return lexical_normalize(path);
        };
        missing_components.push(name.to_os_string());
        let Some(parent) = current.parent() else {
            return lexical_normalize(path);
        };
        current = parent;
    }

    let mut resolved = current
        .canonicalize()
        .unwrap_or_else(|_| lexical_normalize(current));
    for component in missing_components.into_iter().rev() {
        resolved.push(component);
    }
    lexical_normalize(&resolved)
}

/// Maps `\\localhost\C$\...` and equivalent spellings to `C:\...`.
///
/// Never contacts a network host. A share named after a drive that does not exist is
/// not an administrative share, so it stays a network path.
#[cfg(windows)]
fn local_path_for_admin_share(path: &Path) -> Option<PathBuf> {
    let (server, share, rest) = network_share_parts(path)?;
    if !is_local_host_name(&server) {
        return None;
    }
    let mut local = match share.as_bytes() {
        [drive, b'$'] if drive.is_ascii_alphabetic() => {
            PathBuf::from(format!("{}:\\", char::from(*drive)))
        }
        _ if share.eq_ignore_ascii_case("ADMIN$") => {
            std::env::var_os("SystemRoot").map(PathBuf::from)?
        }
        _ => return None,
    };
    if !local.exists() {
        return None;
    }
    local.push(rest);
    Some(local)
}

#[cfg(not(windows))]
fn local_path_for_admin_share(_path: &Path) -> Option<PathBuf> {
    None
}

/// Whether the path names a network share other than a local administrative share.
#[cfg(windows)]
pub fn is_network_path(path: &Path) -> bool {
    network_share_parts(path).is_some() && local_path_for_admin_share(path).is_none()
}

#[cfg(not(windows))]
pub fn is_network_path(_path: &Path) -> bool {
    false
}

/// Whether opening a path argument would contact a host that nobody declared.
///
/// Windows signs in to a file server with the user's credentials, so a repository must not
/// be able to make a tool open `\\host\share`. Never contacts the host.
pub fn is_undeclared_network_path(raw: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let path = path_from_input(raw);
    if path.is_absolute() {
        return opens_undeclared_share(&path);
    }
    relative_tool_path_candidates(&path)
        .iter()
        .any(|candidate| opens_undeclared_share(&candidate.path))
}

/// Like [`is_undeclared_network_path`], for a resolved path. Follows the links on the path
/// itself, because opening the path would follow them to the host.
pub fn opens_undeclared_share(path: &Path) -> bool {
    const MAX_LINKS: usize = 64;
    if !cfg!(windows) {
        return false;
    }
    let mut path = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        path = std::path::absolute(&path).unwrap_or(path);
        if is_network_path(&path)
            && !is_on_this_computer(&path)
            && !known_write_roots()
                .iter()
                .any(|root| lexical_path_is_within(&path, root))
        {
            return true;
        }
        let Some(target) = follow_first_link(&path) else {
            return false;
        };
        path = target;
    }
    // Windows does not follow this many links either.
    false
}

/// Replaces the first link on the path with its target. `None` if there is no link.
fn follow_first_link(path: &Path) -> Option<PathBuf> {
    let mut current = PathBuf::new();
    let mut components = path.components();
    while let Some(component) = components.next() {
        current.push(component);
        if !matches!(component, Component::Normal(_)) {
            continue;
        }
        if current.symlink_metadata().ok()?.is_symlink() {
            let target = std::fs::read_link(&current).ok()?;
            return Some(current.parent()?.join(target).join(components.as_path()));
        }
    }
    None
}

/// Shares of this computer and of Linux distributions that run on it.
#[cfg(windows)]
fn is_on_this_computer(path: &Path) -> bool {
    network_share_parts(path).is_some_and(|(server, _, _)| {
        server.eq_ignore_ascii_case("wsl$")
            || server.eq_ignore_ascii_case("wsl.localhost")
            || is_local_host_name(&server)
    })
}

#[cfg(not(windows))]
fn is_on_this_computer(_path: &Path) -> bool {
    true
}

/// Whether a canonical path starts at a drive letter. Always true outside Windows.
pub fn is_drive_path(path: &Path) -> bool {
    use std::path::Prefix;
    !cfg!(windows)
        || matches!(
            path.components().next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
}

/// Splits a UNC path into server, share, and the path below the share.
#[cfg(windows)]
fn network_share_parts(path: &Path) -> Option<(String, String, PathBuf)> {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return None;
    };
    let text = |value: &std::ffi::OsStr| value.to_string_lossy().into_owned();
    let (server, share) = match prefix.kind() {
        std::path::Prefix::UNC(server, share) | std::path::Prefix::VerbatimUNC(server, share) => {
            (text(server), text(share))
        }
        // `\\.\UNC\server\share` and `\\?\unc\server\share` reach the same redirector.
        std::path::Prefix::DeviceNS(device) | std::path::Prefix::Verbatim(device)
            if device.eq_ignore_ascii_case("UNC") =>
        {
            let mut next = || {
                components.find_map(|component| match component {
                    Component::Normal(part) => Some(text(part)),
                    _ => None,
                })
            };
            (next()?, next()?)
        }
        _ => return None,
    };
    let rest = components
        .filter(|component| !matches!(component, Component::RootDir))
        .collect();
    Some((server, share, rest))
}

#[cfg(windows)]
fn is_local_host_name(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|address| address.is_loopback())
        || matches!(
            host.as_str(),
            "--1.ipv6-literal.net" | "0--1.ipv6-literal.net"
        )
        // A name with a domain can belong to a foreign host: `this-pc.example.com`.
        || std::env::var("COMPUTERNAME").is_ok_and(|name| host.eq_ignore_ascii_case(&name))
}

pub fn path_is_within(path: &Path, root: &Path) -> bool {
    let path = canonicalize_with_existing_ancestor(path);
    let root = canonicalize_with_existing_ancestor(root);
    if path.starts_with(&root) {
        return true;
    }

    #[cfg(windows)]
    {
        let path = normalize_display_path(&path).to_ascii_lowercase();
        let root = normalize_display_path(&root)
            .trim_end_matches('/')
            .to_ascii_lowercase();
        path == root || path.starts_with(&format!("{root}/"))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn lexical_path_is_within(path: &Path, root: &Path) -> bool {
    let path = lexical_normalize(path);
    let root = lexical_normalize(root);
    if path.starts_with(&root) {
        return true;
    }

    #[cfg(windows)]
    {
        let path = normalize_display_path(&path).to_ascii_lowercase();
        let root = normalize_display_path(&root)
            .trim_end_matches('/')
            .to_ascii_lowercase();
        path == root || path.starts_with(&format!("{root}/"))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn relative_display_path(path: &Path, root: &Path) -> Option<String> {
    // The common case, without building and comparing both complete paths.
    if let Ok(relative) = path.strip_prefix(root)
        && !relative.as_os_str().is_empty()
    {
        return Some(normalize_display_path(relative));
    }
    let normalized_path = normalize_display_path(path);
    let normalized_root = normalize_display_path(root)
        .trim_end_matches('/')
        .to_string();
    #[cfg(windows)]
    let (path_key, root_key) = (
        normalized_path.to_ascii_lowercase(),
        normalized_root.to_ascii_lowercase(),
    );
    #[cfg(not(windows))]
    let (path_key, root_key) = (normalized_path.clone(), normalized_root.clone());
    if path_key == root_key {
        return Some(String::new());
    }
    let prefix = format!("{root_key}/");
    path_key
        .starts_with(&prefix)
        .then(|| normalized_path[normalized_root.len() + 1..].to_string())
}

pub fn display_path_relative_to(path: &Path, root: Option<&Path>) -> String {
    let Some(root) = root else {
        return normalize_display_path(path);
    };
    relative_display_path(path, root)
        .filter(|relative| !relative.is_empty())
        .or_else(|| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| normalize_display_path(path))
}

fn normalize_path_key(path: &Path) -> String {
    let normalized = normalize_display_path(path);
    #[cfg(windows)]
    {
        normalized.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        normalized
    }
}

pub fn normalize_display_path(path: &Path) -> String {
    normalize_display_path_str(&path.to_string_lossy())
}

pub fn normalize_display_path_str(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    sanitize_verbatim_path_prefixes(&normalized)
}

pub fn sanitize_verbatim_path_prefixes(raw: &str) -> String {
    raw.replace("//?/UNC/", "//")
        .replace("//?/unc/", "//")
        .replace("//?/", "")
        .replace(r"\\?\UNC\", r"\\")
        .replace(r"\\?\unc\", r"\\")
        .replace(r"\\?\", "")
}

pub fn bounded_walk_threads() -> usize {
    if let Some(value) = env_var_os(WALK_THREADS_ENV_VARS)
        && let Ok(parsed) = value.to_string_lossy().parse::<usize>()
    {
        return parsed.clamp(1, 6);
    }

    std::thread::available_parallelism()
        .map(|parallelism| parallelism.get().clamp(1, 6))
        .unwrap_or(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::tempdir;

    #[cfg(windows)]
    #[test]
    fn only_other_computers_count_as_undeclared_network_hosts() {
        for (path, undeclared) in [
            (r"\\codeloupe-test.invalid\share\a", true),
            (r"\\?\UNC\codeloupe-test.invalid\share\a", true),
            (r"\\wsl$\Debian\home\a", false),
            (r"\\wsl.localhost\Debian\home\a", false),
            (r"\\localhost\share\a", false),
            (r"C:\share\a", false),
            (r"\\?\C:\share\a", false),
            (r"share\a", false),
        ] {
            assert_eq!(is_undeclared_network_path(path), undeclared, "{path}");
        }
        let directory = tempdir().unwrap();
        let link = |name: &str, target: &str| {
            let link = directory.path().join(name);
            std::os::windows::fs::symlink_dir(target, &link).map(|()| link)
        };
        // Creating links can need a privilege.
        if let Ok(remote) = link("remote", r"\\codeloupe-test.invalid\share") {
            let indirect = link("indirect", "remote").unwrap();
            let local = link("local", r"C:\").unwrap();
            let cycle = link("cycle", "cycle").unwrap();
            for (path, undeclared) in [
                (remote.join("a"), true),
                (remote, true),
                (indirect.join(r"a\b"), true),
                (local.join("a"), false),
                (cycle, false),
            ] {
                assert_eq!(opens_undeclared_share(&path), undeclared, "{path:?}");
            }
        }
        // Declared roots are canonical, so they have the verbatim form.
        assert!(lexical_path_is_within(
            Path::new(r"\\server\share\project\a"),
            Path::new(r"\\?\UNC\server\share\project"),
        ));
    }

    #[test]
    fn configuration_environment_aliases_prioritize_standard_names() {
        let values = HashMap::from([
            ("CODELOUPE_MCP_INDEX_DIR", OsString::from("standard")),
            ("codeloupe_mcp_INDEX_DIR", OsString::from("legacy")),
            ("CODEBASE_MCP_INDEX_DIR", OsString::from("old-name")),
        ]);
        let selected = env_var_os_with(INDEX_DIR_ENV_VARS, |name| values.get(name).cloned());
        assert_eq!(selected, Some(OsString::from("standard")));

        let legacy = HashMap::from([("codeloupe_mcp_TANTIVY_ENABLED", OsString::from("false"))]);
        let selected = env_var_os_with(TANTIVY_ENABLED_ENV_VARS, |name| legacy.get(name).cloned());
        assert_eq!(selected, Some(OsString::from("false")));

        let old_name = HashMap::from([("CODEBASE_MCP_WALK_THREADS", OsString::from("3"))]);
        let selected = env_var_os_with(WALK_THREADS_ENV_VARS, |name| old_name.get(name).cloned());
        assert_eq!(selected, Some(OsString::from("3")));

        let write_roots = HashMap::from([
            ("CODELOUPE_MCP_WRITE_ROOTS", OsString::from("standard")),
            ("codeloupe_mcp_WRITE_ROOTS", OsString::from("legacy")),
        ]);
        let selected = env_var_os_with(WRITE_ROOTS_ENV_VARS, |name| write_roots.get(name).cloned());
        assert_eq!(selected, Some(OsString::from("standard")));
    }

    /// Compares text because `Path` equality ignores repeated separators.
    fn assert_uri_paths(cases: &[(&str, &str)]) {
        for (uri, expected) in cases {
            let path = uri_to_path(uri);
            assert_eq!(
                path.as_deref().and_then(Path::to_str),
                Some(*expected),
                "{uri}"
            );
        }
    }

    #[test]
    #[cfg(not(windows))]
    fn local_file_uris_keep_the_root_slash() {
        assert_uri_paths(&[
            ("file:///home/u/proj", "/home/u/proj"),
            ("file:///home/u/my%20proj", "/home/u/my proj"),
            ("file:///home/u/%C4%91%E1%BB%93%20%C3%A1n", "/home/u/đồ án"),
            ("file:///home/u/100%25", "/home/u/100%"),
            ("file:///%68ome/u", "/home/u"),
            ("file:///C:/x", "/C:/x"),
            ("file:///", "/"),
            // Accepted before standard URIs were, so clients may depend on it.
            ("file:////home/u/proj", "/home/u/proj"),
        ]);
    }

    #[test]
    #[cfg(windows)]
    fn local_file_uris_start_at_the_drive() {
        assert_uri_paths(&[
            ("file:///C:/x", "C:/x"),
            ("file:///c%3A/x", "c:/x"),
            ("file:///C:/my%20proj", "C:/my proj"),
            ("file:///C:/%C4%91%E1%BB%93%20%C3%A1n", "C:/đồ án"),
            ("file:///C:/100%25", "C:/100%"),
        ]);
    }

    #[test]
    fn file_uris_with_a_host_become_network_paths() {
        assert_uri_paths(&[
            ("file://host/share", "//host/share"),
            ("file://host/share/my%20proj", "//host/share/my proj"),
        ]);
    }

    #[test]
    fn other_inputs_are_not_file_uris() {
        for raw in ["/home/u", "C:/x", "src/main.rs", "https://host/x", ""] {
            assert_eq!(uri_to_path(raw), None, "{raw}");
            assert_eq!(path_from_input(raw), PathBuf::from(raw), "{raw}");
        }
    }

    #[test]
    fn workspace_discovery_prefers_vcs_root_over_nested_manifest() {
        let root = tempdir().unwrap();
        let nested = root.path().join("nested");
        let source = nested.join("src/lib.rs");
        std::fs::create_dir(root.path().join(".git")).unwrap();
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(
            nested.join("pyproject.toml"),
            "[project]\nname = 'nested'\n",
        )
        .unwrap();
        std::fs::write(&source, "fn sample() {}\n").unwrap();

        assert_eq!(
            discover_workspace_root(&source),
            Some(root.path().canonicalize().unwrap())
        );
    }

    #[test]
    fn resolved_write_paths_are_absolute_and_stable() {
        for raw in [
            "notes.txt",
            "a/../b/./notes.txt",
            "a /b. ./.. /... /notes.txt",
            "../notes.txt",
            ".bashrc.",
            ".bashrc . .",
            "a./b /c. ",
            "NUL",
            "C:notes.txt",
            r"\\?\C:\a.\b.",
            r"\\localhost\C$\a.",
            "file:///C:/dir/notes.txt",
            "file:///home/u/.bashrc",
            "file:////home/u/.bashrc",
        ] {
            let resolved = resolve_write_tool_path(raw);
            assert!(resolved.is_absolute(), "{raw} -> {}", resolved.display());
            assert_eq!(
                resolve_write_tool_path(resolved.to_str().unwrap()),
                resolved,
                "{raw}"
            );
        }
    }

    #[test]
    #[cfg(windows)]
    fn only_local_administrative_shares_map_to_drives() {
        let system_root = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let drive = system_root.to_str().unwrap()[..1].to_string();
        for (host, local) in [
            ("localhost", true),
            ("LocalHost.", true),
            ("127.0.0.1", true),
            ("127.8.9.10", true),
            ("codeloupe-test.invalid", false),
            ("127.0.0.1.invalid", false),
            ("10.0.0.1", false),
        ] {
            for prefix in [r"\\", r"\\?\UNC\", r"\\.\UNC\"] {
                let share = PathBuf::from(format!(r"{prefix}{host}\{drive}$\dir\file.txt"));
                let expected = local.then(|| PathBuf::from(format!(r"{drive}:\dir\file.txt")));
                assert_eq!(local_path_for_admin_share(&share), expected, "{share:?}");
                assert_eq!(is_network_path(&share), !local, "{share:?}");
            }
        }
        assert_eq!(
            local_path_for_admin_share(Path::new(r"\\localhost\admin$\file.txt")),
            Some(system_root.join("file.txt"))
        );
        let ordinary = Path::new(r"\\localhost\Users\file.txt");
        assert_eq!(local_path_for_admin_share(ordinary), None);
        assert!(is_network_path(ordinary));
        assert!(!is_network_path(&system_root));
    }

    #[test]
    fn filesystem_root_is_not_an_implicit_write_root() {
        let current_dir = std::env::current_dir().unwrap();
        let filesystem_root = current_dir.ancestors().last().unwrap();
        assert!(!implicit_write_root_allowed(filesystem_root));
    }
}
