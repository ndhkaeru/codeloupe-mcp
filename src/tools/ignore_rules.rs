//! Checks ignore files before a directory walk loads them.
//!
//! The `ignore` crate reads every `.gitignore` and `.ignore` completely and compiles each line,
//! which needs several hundred times the size of the file. It also follows links, so that a
//! repository could point one at an endless device or at another computer.

use anyhow::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::limits::KIB;

/// Largest total size of the ignore files that apply in one directory.
const MAX_IGNORE_RULES_BYTES: u64 = 512 * KIB;

/// Give a clone to the entry filter of a walk and call [`IgnoreRulesGuard::finish`] after it.
#[derive(Clone)]
pub struct IgnoreRulesGuard {
    enabled: bool,
    /// Size of the ignore files in the root and its parents.
    root_bytes: u64,
    /// Total for the directories in which it differs from `root_bytes`.
    totals: Arc<Mutex<HashMap<PathBuf, u64>>>,
    rejection: Arc<Mutex<Option<String>>>,
}

impl IgnoreRulesGuard {
    /// `applied` tells whether the walk uses ignore files at all.
    pub fn new(root: &Path, applied: bool) -> Result<Self> {
        let mut root_bytes = 0;
        if applied {
            // The walk also applies the rules of the parents.
            for directory in root.ancestors() {
                root_bytes += rule_bytes(directory).map_err(anyhow::Error::msg)?;
            }
            if root_bytes > MAX_IGNORE_RULES_BYTES {
                return Err(anyhow::Error::msg(too_large(root)));
            }
        }
        Ok(Self {
            enabled: applied,
            root_bytes,
            totals: Arc::default(),
            rejection: Arc::default(),
        })
    }

    /// Whether the walk may enter this entry. The walk asks for a directory before it loads
    /// the ignore files in it, and after it entered the parent.
    pub fn allows(&self, entry: &ignore::DirEntry) -> bool {
        if !self.enabled || !entry.file_type().is_some_and(|kind| kind.is_dir()) {
            return true;
        }
        let directory = entry.path();
        let own = match rule_bytes(directory) {
            Ok(own) => own,
            Err(message) => return self.reject(message),
        };
        let Ok(mut totals) = self.totals.lock() else {
            return false;
        };
        let inherited = directory
            .parent()
            .and_then(|parent| totals.get(parent))
            .copied()
            .unwrap_or(self.root_bytes);
        let total = inherited + own;
        if total != self.root_bytes {
            totals.insert(directory.to_path_buf(), total);
        }
        drop(totals);
        total <= MAX_IGNORE_RULES_BYTES || self.reject(too_large(directory))
    }

    fn reject(&self, message: String) -> bool {
        if let Ok(mut rejection) = self.rejection.lock() {
            rejection.get_or_insert(message);
        }
        false
    }

    /// Fails if the walk left out a directory, because the result would look complete.
    pub fn finish(&self) -> Result<()> {
        match self.rejection.lock().ok().and_then(|reason| reason.clone()) {
            Some(message) => Err(anyhow::Error::msg(message)),
            None => Ok(()),
        }
    }
}

/// Whether the rules in one ignore file can be loaded on their own.
pub fn can_load_rules(path: &Path) -> bool {
    rule_file_bytes(path).is_ok_and(|bytes| bytes <= MAX_IGNORE_RULES_BYTES)
}

fn too_large(directory: &Path) -> String {
    format!(
        "The ignore files (.gitignore, .ignore) that apply in '{}' are too large: more than {MAX_IGNORE_RULES_BYTES} bytes. {ADVICE}",
        crate::common::normalize_display_path(directory)
    )
}

const ADVICE: &str =
    "Exclude that directory, or set include_ignored=true if the tool has this argument";

fn rule_bytes(directory: &Path) -> Result<u64, String> {
    let mut bytes = rule_file_bytes(&directory.join(".gitignore"))?
        + rule_file_bytes(&directory.join(".ignore"))?;
    if directory.join(".git").symlink_metadata().is_ok() {
        bytes += rule_file_bytes(&directory.join(".git/info/exclude"))?;
    }
    Ok(bytes)
}

fn rule_file_bytes(path: &Path) -> Result<u64, String> {
    let unsupported = || {
        format!(
            "Unsupported ignore file '{}': it must be a regular file on this computer. {ADVICE}",
            crate::common::normalize_display_path(path)
        )
    };
    // `.git/info/exclude` is reached through directories that can be links as well.
    let nested = path.ends_with(".git/info/exclude");
    if nested && crate::common::opens_undeclared_share(path) {
        return Err(unsupported());
    }
    let Ok(mut metadata) = path.symlink_metadata() else {
        return Ok(0);
    };
    if metadata.is_symlink() {
        if crate::common::opens_undeclared_share(path) {
            return Err(unsupported());
        }
        match path.metadata() {
            Ok(target) => metadata = target,
            Err(_) => return Ok(0),
        }
    }
    if metadata.is_dir() {
        return Ok(0);
    }
    // Reading a device or a named pipe may never end.
    if !metadata.is_file() {
        return Err(unsupported());
    }
    Ok(metadata.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn walk(root: &Path) -> (usize, Result<()>) {
        let guard = IgnoreRulesGuard::new(root, true).unwrap();
        let mut walk = ignore::WalkBuilder::new(root);
        walk.require_git(false);
        let filter = guard.clone();
        walk.filter_entry(move |entry| filter.allows(entry));
        (walk.build().flatten().count(), guard.finish())
    }

    #[test]
    fn rules_of_nested_directories_add_up() {
        let root = tempfile::tempdir().unwrap();
        let rules = "#".repeat(300 * KIB as usize);
        let below = root.path().join("a/b/c");
        fs::create_dir_all(&below).unwrap();
        fs::create_dir_all(root.path().join("d")).unwrap();
        fs::write(root.path().join("a/.gitignore"), &rules).unwrap();
        fs::write(root.path().join("d/.gitignore"), &rules).unwrap();
        assert!(walk(root.path()).1.is_ok(), "siblings do not add up");

        fs::write(below.join(".ignore"), &rules).unwrap();
        let (_, result) = walk(root.path());
        let message = result.unwrap_err().to_string();
        assert!(message.contains("a/b/c"), "{message}");

        // The rules of the parents apply as well.
        assert!(IgnoreRulesGuard::new(&below, true).is_err());
        assert!(IgnoreRulesGuard::new(&below, false).is_ok());
    }
}
