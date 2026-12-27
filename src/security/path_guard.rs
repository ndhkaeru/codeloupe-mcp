use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Tier {
    Allowed,
    LowRiskWarn,
    MediumRiskWarn,
    HighRiskWarn,
    CriticalRiskWarn,
}

#[derive(Debug, Clone)]
pub struct PathClassification {
    pub canonical: PathBuf,
    pub tier: Tier,
    pub warning: Option<String>,
    pub outside_declared: bool,
}

pub struct PathGuard {
    pub risk_patterns: Vec<glob::Pattern>,
}

impl PathGuard {
    pub fn new(patterns: Vec<String>) -> Self {
        let patterns = patterns
            .iter()
            .filter_map(|p| glob::Pattern::new(p).ok())
            .collect();
        Self {
            risk_patterns: patterns,
        }
    }

    pub fn check_path(&self, raw_path: impl AsRef<Path>) -> PathBuf {
        crate::common::canonicalize_with_existing_ancestor(raw_path.as_ref())
    }

    pub fn classify_path(&self, raw_path: impl AsRef<Path>) -> PathClassification {
        let path = raw_path.as_ref();
        let allowed_roots = crate::common::known_write_roots();
        // Decide this before canonicalizing: opening a network path contacts the host.
        if crate::common::opens_undeclared_share(path)
            || crate::common::is_network_path(path)
                && !allowed_roots
                    .iter()
                    .any(|root| crate::common::lexical_path_is_within(path, root))
        {
            return network_warning(crate::common::lexical_normalize(path));
        }
        let canonical = crate::common::canonicalize_with_existing_ancestor(path);
        let canonical_str = crate::common::normalize_display_path(&canonical);
        let display_str =
            crate::common::normalize_display_path(&crate::common::lexical_normalize(path));
        let inside_declared = allowed_roots
            .iter()
            .any(|root| crate::common::path_is_within(&canonical, root));

        if contains_git_component(path) || contains_git_component(&canonical) {
            return warned(
                canonical,
                Tier::CriticalRiskWarn,
                format!("critical write risk: .git path: {canonical_str}"),
                !inside_declared,
            );
        }

        if sensitive_write_reason(path).is_some() || sensitive_write_reason(&canonical).is_some() {
            return warned(
                canonical,
                Tier::CriticalRiskWarn,
                format!("critical write risk: sensitive home path: {canonical_str}"),
                !inside_declared,
            );
        }

        if system_write_reason(path).is_some() || system_write_reason(&canonical).is_some() {
            return warned(
                canonical,
                Tier::CriticalRiskWarn,
                format!("critical write risk: operating-system path: {canonical_str}"),
                !inside_declared,
            );
        }

        if names_alternate_stream(path) || names_alternate_stream(&canonical) {
            return warned(
                canonical,
                Tier::CriticalRiskWarn,
                format!("critical write risk: alternate data stream syntax: {canonical_str}"),
                !inside_declared,
            );
        }

        if !canonical.is_absolute() {
            return warned(
                canonical,
                Tier::CriticalRiskWarn,
                format!("critical write risk: unresolved relative path: {canonical_str}"),
                !inside_declared,
            );
        }

        if !inside_declared && !crate::common::is_drive_path(&canonical) {
            return network_warning(canonical);
        }

        for pattern in &self.risk_patterns {
            let raw_str = path.to_string_lossy().replace('\\', "/");
            if pattern.matches(&raw_str) || pattern.matches(&canonical_str) {
                return warned(
                    canonical,
                    Tier::HighRiskWarn,
                    format!(
                        "high write risk: matched configured risk pattern {}: {canonical_str}",
                        pattern
                    ),
                    !inside_declared,
                );
            }
        }

        if inside_declared {
            return allowed(canonical);
        }

        if allowed_roots
            .iter()
            .any(|root| crate::common::lexical_path_is_within(path, root))
        {
            return warned(
                canonical,
                Tier::CriticalRiskWarn,
                format!(
                    "critical write risk: symlink or junction escapes write root: {canonical_str}"
                ),
                true,
            );
        }

        if let Some(lexical_scope) =
            crate::workspace_control::write_workspace_scope_for_lexical_path(path)
            && !crate::common::path_is_within(&canonical, &lexical_scope.workspace_root)
        {
            return warned(
                canonical,
                Tier::CriticalRiskWarn,
                format!(
                    "critical write risk: symlink or junction escapes repository: {canonical_str}"
                ),
                true,
            );
        }

        if path_resolves_through_link(path) && !same_display_path(path, &canonical) {
            return warned(
                canonical,
                Tier::HighRiskWarn,
                format!(
                    "high write risk: symlink or junction resolves outside the requested path: requested {display_str}; canonical target {canonical_str}"
                ),
                true,
            );
        }

        if crate::workspace_control::write_workspace_scope_for_path(&canonical).is_some() {
            return warned(
                canonical,
                Tier::MediumRiskWarn,
                format!("medium write risk: outside declared roots: {canonical_str}"),
                true,
            );
        }

        let warning = format!("low write risk: outside write roots: {canonical_str}");
        warned(canonical, Tier::LowRiskWarn, warning, true)
    }
}

fn allowed(canonical: PathBuf) -> PathClassification {
    PathClassification {
        canonical,
        tier: Tier::Allowed,
        warning: None,
        outside_declared: false,
    }
}

fn warned(
    canonical: PathBuf,
    tier: Tier,
    warning: impl Into<String>,
    outside_declared: bool,
) -> PathClassification {
    PathClassification {
        canonical,
        tier,
        warning: Some(warning.into()),
        outside_declared,
    }
}

/// The local risk checks compare drive paths, so they cannot tell whether a network or
/// device path leads to a sensitive directory.
fn network_warning(canonical: PathBuf) -> PathClassification {
    let display = crate::common::normalize_display_path(&canonical);
    warned(
        canonical,
        Tier::CriticalRiskWarn,
        format!("critical write risk: network or device path outside write roots: {display}"),
        true,
    )
}

/// `name:stream` syntax can address the file or directory itself, for example
/// `.ssh::$INDEX_ALLOCATION`.
fn names_alternate_stream(path: &Path) -> bool {
    cfg!(windows)
        && path.components().any(|component| {
            matches!(component, std::path::Component::Normal(name)
                if name.to_string_lossy().contains(':'))
        })
}

fn system_write_reason(path: &Path) -> Option<&'static str> {
    system_write_roots()
        .iter()
        .any(|root| crate::common::path_is_within(path, root))
        .then_some("system_directory")
}

fn system_write_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(windows)]
    for variable in [
        "SystemRoot",
        "WINDIR",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "ProgramData",
    ] {
        if let Some(root) = std::env::var_os(variable).map(PathBuf::from) {
            roots.push(crate::common::canonicalize_with_existing_ancestor(&root));
        }
    }
    #[cfg(not(windows))]
    roots.extend(
        [
            "/etc",
            "/usr",
            "/bin",
            "/sbin",
            "/lib",
            "/lib32",
            "/lib64",
            "/boot",
            "/proc",
            "/sys",
            "/dev",
            "/run",
            "/System",
            "/var/spool/cron",
            "/Library/LaunchAgents",
            "/Library/LaunchDaemons",
        ]
        .into_iter()
        .map(PathBuf::from),
    );
    roots
}

/// Files and directories below the home directory that hold credentials or that a program
/// runs or loads by itself. Everything below an entry counts as well.
const SENSITIVE_HOME_PATHS: &[&str] = &[
    // Credentials
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".password-store",
    ".docker/config.json",
    ".netrc",
    "_netrc",
    ".git-credentials",
    ".pgpass",
    ".my.cnf",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".m2/settings.xml",
    ".m2/settings-security.xml",
    ".gradle/gradle.properties",
    ".codex/auth.json",
    ".claude/.credentials.json",
    // Shell and session startup
    ".profile",
    ".bashrc",
    ".bash_profile",
    ".bash_login",
    ".bash_logout",
    ".bash_aliases",
    ".zshenv",
    ".zshrc",
    ".zprofile",
    ".zlogin",
    ".zlogout",
    ".cshrc",
    ".tcshrc",
    ".login",
    ".logout",
    ".kshrc",
    ".xprofile",
    ".xinitrc",
    ".xsession",
    ".xsessionrc",
    ".pam_environment",
    "library/launchagents",
    // Programs and plugins that other programs find here
    ".local/bin",
    ".local/lib/node_modules",
    ".local/share/nvim",
    ".local/share/pnpm",
    ".cargo/bin",
    ".dotnet/tools",
    ".npm-global",
    ".npm-packages",
    ".nvm",
    ".volta",
    ".yarn/bin",
    ".bun/bin",
    ".bun/install/global",
    ".deno/bin",
    "go/bin",
    "library/pnpm",
    ".claude/plugins",
    ".vimrc",
    "_vimrc",
    ".vim",
    // Settings that can start commands or redirect downloads
    ".gitconfig",
    ".npmrc",
    ".yarnrc",
    ".yarnrc.yml",
    ".cargo/config",
    ".cargo/config.toml",
    ".gradle/init.gradle",
    ".gradle/init.gradle.kts",
    ".gradle/init.d",
    ".pip/pip.conf",
    ".vscode/extensions",
    ".claude.json",
    ".claude/settings.json",
    ".claude/settings.local.json",
    ".claude/hooks",
    ".codex/config.toml",
    ".codex/hooks.json",
    ".cursor/mcp.json",
    ".cursor/hooks.json",
    ".codeium/windsurf/mcp_config.json",
    ".gemini/settings.json",
];

/// Where programs keep their settings below the home directory.
const CONFIG_DIRECTORIES: &[&str] = &[".config", "appdata/roaming", "library/application support"];

/// Like [`SENSITIVE_HOME_PATHS`], but below one of the [`CONFIG_DIRECTORIES`].
const SENSITIVE_CONFIG_PATHS: &[&str] = &[
    "git",
    "gh",
    "github cli",
    "gcloud",
    "fish/config.fish",
    "fish/conf.d",
    "fish/functions",
    "nvim",
    "npm",
    "autostart",
    "systemd/user",
    "environment.d",
    "pip/pip.conf",
    "pip/pip.ini",
    "claude/claude_desktop_config.json",
    "zed/settings.json",
];

/// Programs and plugins below `%LOCALAPPDATA%`.
const SENSITIVE_LOCAL_APPDATA_PATHS: &[&str] = &[
    "nvim",
    "nvim-data",
    "npm",
    "nvm",
    "pnpm",
    "volta",
    "yarn/bin",
    "microsoft/windowsapps",
];

/// Editors that keep their settings in `<name>/User`.
const EDITORS: &[&str] = &["code", "code - insiders", "vscodium", "cursor", "windsurf"];
const EDITOR_SETTINGS: &[&str] = &[
    "settings.json",
    "mcp.json",
    "tasks.json",
    "keybindings.json",
];

fn sensitive_write_reason(path: &Path) -> Option<&'static str> {
    for home in crate::common::user_home_directories() {
        if crate::common::relative_display_path(path, &home)
            .is_some_and(|relative| is_sensitive_home_path(&relative.to_lowercase()))
        {
            return Some("home_path");
        }
    }
    // These can point outside the home directory.
    let config: fn(&str) -> bool = is_sensitive_config_path;
    for (variable, is_sensitive) in [
        ("APPDATA", config),
        ("XDG_CONFIG_HOME", config),
        ("LOCALAPPDATA", is_sensitive_local_appdata_path),
    ] {
        let Some(directory) = std::env::var_os(variable).map(PathBuf::from) else {
            continue;
        };
        let canonical = crate::common::canonicalize_with_existing_ancestor(&directory);
        if [directory, canonical].iter().any(|directory| {
            crate::common::relative_display_path(path, directory)
                .is_some_and(|relative| is_sensitive(&relative.to_lowercase()))
        }) {
            return Some("config_path");
        }
    }

    if windows_startup_directories()
        .iter()
        .any(|root| crate::common::path_is_within(path, root))
    {
        return Some("startup_directory");
    }

    None
}

/// Whether `path` is `entry` or lies below it.
fn is_same_or_below(path: &str, entry: &str) -> bool {
    path.strip_prefix(entry)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn is_sensitive_home_path(relative: &str) -> bool {
    SENSITIVE_HOME_PATHS
        .iter()
        .any(|entry| is_same_or_below(relative, entry))
        || CONFIG_DIRECTORIES.iter().any(|directory| {
            relative
                .strip_prefix(directory)
                .and_then(|rest| rest.strip_prefix('/'))
                .is_some_and(is_sensitive_config_path)
        })
        || relative
            .strip_prefix("appdata/local/")
            .is_some_and(is_sensitive_local_appdata_path)
        || is_powershell_profile(relative)
}

fn is_sensitive_local_appdata_path(relative: &str) -> bool {
    SENSITIVE_LOCAL_APPDATA_PATHS
        .iter()
        .any(|entry| is_same_or_below(relative, entry))
}

fn is_sensitive_config_path(relative: &str) -> bool {
    let components = relative.split('/').collect::<Vec<_>>();
    let editor_settings = matches!(components.as_slice(), [editor, "user", file, ..]
        if EDITORS.contains(editor) && EDITOR_SETTINGS.contains(file));
    editor_settings
        || components.last() == Some(&"credentials")
        || matches!(components.as_slice(), ["powershell", file, ..] if is_powershell_profile_name(file))
        || SENSITIVE_CONFIG_PATHS
            .iter()
            .any(|entry| is_same_or_below(relative, entry))
}

/// Matches `Documents/PowerShell/*profile.ps1`, also when OneDrive holds the documents.
fn is_powershell_profile(relative: &str) -> bool {
    let components = relative.split('/').collect::<Vec<_>>();
    (0..components.len().min(2)).any(|start| {
        matches!(&components[start..], ["documents", "powershell" | "windowspowershell", file, ..]
            if is_powershell_profile_name(file))
    })
}

fn is_powershell_profile_name(name: &str) -> bool {
    name == "profile.ps1" || name.ends_with("_profile.ps1")
}

fn windows_startup_directories() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for variable in ["APPDATA", "ProgramData"] {
        if let Some(base) = std::env::var_os(variable).map(PathBuf::from) {
            roots.push(crate::common::canonicalize_with_existing_ancestor(
                &base.join("Microsoft/Windows/Start Menu/Programs/Startup"),
            ));
        }
    }
    roots
}

fn contains_git_component(path: &Path) -> bool {
    path.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|value| value.eq_ignore_ascii_case(".git"))
    })
}

fn same_display_path(left: &Path, right: &Path) -> bool {
    let left = crate::common::normalize_display_path(&crate::common::lexical_normalize(left));
    let right = crate::common::normalize_display_path(right);
    #[cfg(windows)]
    {
        left.eq_ignore_ascii_case(&right)
    }
    #[cfg(target_os = "macos")]
    {
        normalize_macos_system_alias(&left) == normalize_macos_system_alias(&right)
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        left == right
    }
}

#[cfg(target_os = "macos")]
fn normalize_macos_system_alias(path: &str) -> String {
    for (canonical, alias) in [
        ("/private/var", "/var"),
        ("/private/tmp", "/tmp"),
        ("/private/etc", "/etc"),
    ] {
        if path == canonical {
            return alias.to_string();
        }
        if let Some(suffix) = path.strip_prefix(canonical)
            && suffix.starts_with('/')
        {
            return format!("{alias}{suffix}");
        }
    }
    path.to_string()
}

fn path_resolves_through_link(path: &Path) -> bool {
    let absolute = crate::common::lexical_normalize(path);
    let mut current = PathBuf::new();
    for component in absolute.components() {
        current.push(component.as_os_str());
        let Ok(metadata) = std::fs::symlink_metadata(&current) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            return true;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return true;
            }
        }
    }
    false
}

lazy_static::lazy_static! {
    pub static ref GUARD: PathGuard = PathGuard::new(vec![
        "**/node_modules/**".to_string(),
    ]);
}

#[cfg(test)]
mod tests {
    use super::same_display_path;
    #[cfg(windows)]
    use super::{GUARD, Tier};
    use std::path::Path;

    #[test]
    #[cfg(windows)]
    fn network_and_device_paths_outside_write_roots_are_critical() {
        // The first two hosts do not exist: classification must not wait for them.
        let started = std::time::Instant::now();
        for path in [
            r"\\codeloupe-test.invalid\share\notes.txt",
            r"\\?\UNC\codeloupe-test.invalid\C$\notes.txt",
            r"\\.\pipe\codeloupe-test",
            r"\\.\NUL",
        ] {
            let classification = GUARD.classify_path(path);
            assert_eq!(classification.tier, Tier::CriticalRiskWarn, "{path}");
            assert!(classification.outside_declared, "{path}");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    #[cfg(windows)]
    fn device_spelling_of_a_drive_path_keeps_its_ordinary_tier() {
        let directory = tempfile::tempdir().unwrap();
        let plain = directory.path().join("notes.txt");
        let device = format!(r"\\.\{}", plain.display());
        assert_eq!(
            GUARD.classify_path(&device).tier,
            GUARD.classify_path(&plain).tier
        );
        assert_ne!(GUARD.classify_path(&device).tier, Tier::CriticalRiskWarn);
    }

    #[test]
    #[cfg(windows)]
    fn display_path_comparison_is_case_insensitive_on_windows() {
        assert!(same_display_path(
            Path::new(r"C:\Temp\Link"),
            Path::new(r"c:\temp\link")
        ));
    }

    #[test]
    #[cfg(not(windows))]
    fn display_path_comparison_is_case_sensitive_off_windows() {
        assert!(!same_display_path(
            Path::new("/tmp/Link"),
            Path::new("/tmp/link")
        ));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn display_path_comparison_accepts_standard_macos_aliases() {
        assert!(same_display_path(
            Path::new("/var/folders/example/file.txt"),
            Path::new("/private/var/folders/example/file.txt")
        ));
        assert!(same_display_path(
            Path::new("/tmp/example/file.txt"),
            Path::new("/private/tmp/example/file.txt")
        ));
        assert!(same_display_path(
            Path::new("/etc/example.conf"),
            Path::new("/private/etc/example.conf")
        ));
    }
}
