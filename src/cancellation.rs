use dashmap::DashMap;
use serde_json::Value;
use std::cell::RefCell;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub const ARG_KEY: &str = "__codeloupe_cancel_key";

lazy_static::lazy_static! {
    static ref TOKENS: DashMap<String, Arc<CancellationState>> = DashMap::new();
}

thread_local! {
    static CURRENT: RefCell<Option<CancellationToken>> = const { RefCell::new(None) };
}

#[derive(Debug, Default)]
struct CancellationState {
    cancelled: AtomicBool,
    entries_processed: AtomicUsize,
    workspace_root: RwLock<Option<String>>,
    parent: Option<CancellationToken>,
    #[cfg(debug_assertions)]
    test_delay_applied: AtomicBool,
}

#[derive(Clone, Debug)]
pub struct CancellationToken {
    state: Arc<CancellationState>,
}

#[derive(Clone, Debug, Default)]
pub struct ProgressSnapshot {
    pub entries_processed: usize,
    pub workspace_root: Option<String>,
}

impl CancellationToken {
    pub fn is_cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Relaxed)
            || self
                .state
                .parent
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
    }

    pub fn report_progress(&self, entries_processed: usize, workspace_root: Option<&str>) {
        if let Some(parent) = &self.state.parent {
            parent.report_progress(entries_processed, workspace_root);
        }
        self.state
            .entries_processed
            .fetch_max(entries_processed, Ordering::Relaxed);
        if let Some(workspace_root) = workspace_root
            && let Ok(mut current) = self.state.workspace_root.write()
        {
            *current = Some(workspace_root.to_string());
        }
        #[cfg(debug_assertions)]
        if entries_processed > 0
            && !self.state.test_delay_applied.swap(true, Ordering::Relaxed)
            && let Some(delay_ms) = std::env::var("CODELOUPE_MCP_TEST_SCAN_DELAY_MS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| *value > 0)
        {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
    }
}

pub fn register(key: String) -> CancellationToken {
    let state = Arc::new(CancellationState::default());
    TOKENS.insert(key, Arc::clone(&state));
    CancellationToken { state }
}

/// Registers a token that also stops when `parent_key` is cancelled. Cancelling it leaves
/// the parent running.
pub fn register_child(parent_key: &str, key: String) {
    let state = Arc::new(CancellationState {
        parent: token(parent_key),
        ..CancellationState::default()
    });
    TOKENS.insert(key, state);
}

pub fn token(key: &str) -> Option<CancellationToken> {
    TOKENS.get(key).map(|state| CancellationToken {
        state: Arc::clone(state.value()),
    })
}

/// Restores the previous token of this thread when dropped.
pub struct CancellationScope {
    previous: Option<CancellationToken>,
}

impl Drop for CancellationScope {
    fn drop(&mut self) {
        CURRENT.set(self.previous.take());
    }
}

/// Makes `token` the one that [`stop_requested`] and [`check`] consult on this thread, so
/// deep loops can stop without passing it through every call. `None` makes the work
/// uninterruptible, which write tools need to avoid stopping halfway.
pub fn enter(token: Option<CancellationToken>) -> CancellationScope {
    CancellationScope {
        previous: CURRENT.replace(token),
    }
}

/// Like [`tokio::task::spawn_blocking`], but keeps the caller's cancellation scope.
pub fn spawn_blocking<F, R>(work: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let token = current();
    tokio::task::spawn_blocking(move || {
        let _scope = enter(token);
        work()
    })
}

/// The token of this thread, for passing it to a helper thread.
pub fn current() -> Option<CancellationToken> {
    CURRENT.with_borrow(Clone::clone)
}

pub fn stop_requested() -> bool {
    CURRENT.with_borrow(|token| token.as_ref().is_some_and(CancellationToken::is_cancelled))
}

pub fn check() -> io::Result<()> {
    if stop_requested() {
        // Not `Interrupted`: readers retry that kind.
        return Err(io::Error::other("operation cancelled"));
    }
    Ok(())
}

/// A reader that fails once the current operation is cancelled.
pub struct CancellableReader<R> {
    inner: R,
}

impl<R> CancellableReader<R> {
    pub fn new(inner: R) -> Self {
        Self { inner }
    }
}

impl<R: Read> Read for CancellableReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        check()?;
        self.inner.read(buffer)
    }
}

impl<R: Seek> Seek for CancellableReader<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.inner.seek(position)
    }
}

pub fn open_file(path: &std::path::Path) -> io::Result<CancellableReader<std::fs::File>> {
    check()?;
    std::fs::File::open(path).map(CancellableReader::new)
}

pub fn cancel(key: &str) -> bool {
    let Some(token) = TOKENS.get(key) else {
        return false;
    };
    token.cancelled.store(true, Ordering::Relaxed);
    true
}

pub fn is_cancelled(key: &str) -> bool {
    token(key).is_some_and(|token| token.is_cancelled())
}

pub fn remove(key: &str) {
    TOKENS.remove(key);
}

pub fn token_from_args(args: &Value) -> Option<CancellationToken> {
    let key = args.get(ARG_KEY).and_then(Value::as_str)?;
    token(key)
}

pub fn token_for_scan(args: &Value, paths: &[PathBuf]) -> Option<CancellationToken> {
    let token = token_from_args(args)?;
    let workspace_root = paths
        .iter()
        .find_map(|path| crate::common::discover_workspace_root(path))
        .or_else(|| crate::workspace_control::active_workspace().map(|(root, _)| root))
        .map(|root| crate::common::normalize_display_path(&root));
    token.report_progress(0, workspace_root.as_deref());
    Some(token)
}

pub fn report_scan_progress(token: Option<&CancellationToken>, entries_processed: usize) -> bool {
    let Some(token) = token else {
        return false;
    };
    if entries_processed == 1 || entries_processed.is_multiple_of(64) {
        token.report_progress(entries_processed, None);
    }
    token.is_cancelled()
}

pub fn finish_scan_progress(token: Option<&CancellationToken>, entries_processed: usize) {
    if let Some(token) = token {
        token.report_progress(entries_processed, None);
    }
}

pub fn progress(key: &str) -> ProgressSnapshot {
    let Some(state) = TOKENS.get(key) else {
        return ProgressSnapshot::default();
    };
    ProgressSnapshot {
        entries_processed: state.entries_processed.load(Ordering::Relaxed),
        workspace_root: state
            .workspace_root
            .read()
            .ok()
            .and_then(|workspace| workspace.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_cancellation_does_not_reach_the_parent() {
        let parent = register("test-parent".to_string());
        register_child("test-parent", "test-child".to_string());
        register_child("test-parent", "test-sibling".to_string());

        cancel("test-child");
        assert!(is_cancelled("test-child"));
        assert!(!is_cancelled("test-sibling"));
        assert!(!parent.is_cancelled());

        cancel("test-parent");
        assert!(is_cancelled("test-sibling"));
        for key in ["test-parent", "test-child", "test-sibling"] {
            remove(key);
        }
    }

    #[test]
    fn scopes_nest_and_stop_readers() {
        let token = register("test-scope".to_string());
        let mut reader = CancellableReader::new(io::repeat(0));
        let mut buffer = [0u8; 8];
        let _outer = enter(Some(token));
        assert!(reader.read(&mut buffer).is_ok());

        cancel("test-scope");
        assert!(stop_requested());
        let error = reader.read(&mut buffer).unwrap_err();
        assert_ne!(error.kind(), io::ErrorKind::Interrupted);
        {
            let _uninterruptible = enter(None);
            assert!(!stop_requested());
            assert!(reader.read(&mut buffer).is_ok());
        }
        assert!(stop_requested());
        remove("test-scope");
    }

    #[tokio::test]
    async fn blocking_tasks_keep_the_scope() {
        let token = register("test-spawn".to_string());
        cancel("test-spawn");
        let _scope = enter(Some(token));
        assert!(spawn_blocking(stop_requested).await.unwrap());
        remove("test-spawn");
    }
}
