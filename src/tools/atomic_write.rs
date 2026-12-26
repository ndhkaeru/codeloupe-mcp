use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::file_security::FileSecurity;

#[cfg(windows)]
const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
#[cfg(windows)]
const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
#[cfg(windows)]
const FILE_ATTRIBUTE_ENCRYPTED: u32 = 0x4000;

#[cfg(windows)]
unsafe extern "system" {
    fn MoveFileExW(existing_file_name: *const u16, new_file_name: *const u16, flags: u32) -> i32;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Publication {
    pub(crate) atomic: bool,
    pub(crate) permissions_preserved: bool,
    /// Whether the named NTFS streams of a replaced, copied, or restored file were kept.
    pub(crate) streams_preserved: bool,
}

impl Publication {
    pub(crate) const ATOMIC: Self = Self {
        atomic: true,
        permissions_preserved: true,
        streams_preserved: true,
    };

    pub(crate) fn attach(self, response: &mut serde_json::Value) {
        if !self.atomic {
            response["publication_atomic"] = serde_json::json!(false);
        }
        if !self.permissions_preserved {
            response["permissions_preserved"] = serde_json::json!(false);
        }
        if !self.streams_preserved {
            response["streams_preserved"] = serde_json::json!(false);
        }
    }
}

#[cfg(test)]
pub fn write_bytes(path: &Path, bytes: &[u8], replace_existing: bool) -> io::Result<()> {
    write_bytes_with_status(path, bytes, replace_existing).map(|_| ())
}

pub(crate) fn write_bytes_with_status(
    path: &Path,
    bytes: &[u8],
    replace_existing: bool,
) -> io::Result<Publication> {
    write_bytes_with_permissions(path, bytes, replace_existing, None, |file, permissions| {
        file.set_permissions(permissions)
    })
}

/// Creates a file that existed before, with the access rights it had.
pub(crate) fn recreate_bytes(
    path: &Path,
    bytes: &[u8],
    security: Option<&FileSecurity>,
) -> io::Result<Publication> {
    write_bytes_with_permissions(path, bytes, false, security, |file, permissions| {
        file.set_permissions(permissions)
    })
}

fn write_bytes_with_permissions<P>(
    path: &Path,
    bytes: &[u8],
    replace_existing: bool,
    saved_security: Option<&FileSecurity>,
    set_permissions: P,
) -> io::Result<Publication>
where
    P: FnOnce(&File, fs::Permissions) -> io::Result<()>,
{
    let permissions = if replace_existing {
        Some(fs::metadata(path)?.permissions())
    } else {
        #[cfg(unix)]
        {
            saved_security.and_then(FileSecurity::permissions)
        }
        #[cfg(not(unix))]
        None
    };
    let security_known = !saved_security.is_some_and(FileSecurity::is_unknown);
    #[cfg(windows)]
    let security = if replace_existing {
        FileSecurity::capture(path).map(Some)
    } else {
        Ok(saved_security.cloned())
    };
    let temp_path = unique_temp_path(parent(path));
    let cleanup = TempCleanup(temp_path.clone());
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut streams_preserved = !saved_security.is_some_and(|security| security.has_streams);
    let permissions_preserved = {
        let encrypted = replace_existing && is_encrypted(path);
        let mut file = open_new_file(&temp_path, permissions.as_ref(), encrypted)?;
        // Restrict access while the file is still empty.
        #[cfg(windows)]
        let security_preserved = restrict_access(&temp_path, security, replace_existing)?;
        #[cfg(not(windows))]
        let security_preserved = true;
        file.write_all(bytes)?;
        #[cfg(windows)]
        if replace_existing {
            streams_preserved = streams::copy_named(path, &temp_path).is_ok();
        }
        let preserved = permissions
            .as_ref()
            .is_none_or(|mode| set_permissions(&file, mode.clone()).is_ok());
        file.sync_all()?;
        preserved && security_preserved && security_known
    };
    let new_permissions = permissions.as_ref().filter(|_| !replace_existing);
    let mut publication = publish(&temp_path, path, replace_existing, new_permissions)?;
    publication.permissions_preserved &= permissions_preserved;
    publication.streams_preserved = streams_preserved;
    drop(cleanup);
    notify(path);
    Ok(publication)
}

/// Streams into a sibling temporary file, verifies it, and publishes without
/// replacing an existing destination. Returns whether publication was atomic.
pub(crate) fn copy_verified(
    source: &Path,
    target: &Path,
    expected_hash: &str,
) -> io::Result<Publication> {
    let source_canonical = crate::security::path_guard::GUARD.check_path(source);
    let target_canonical = crate::security::path_guard::GUARD.check_path(target);
    let temp_path = unique_temp_path(parent(target));
    let cleanup = TempCleanup(temp_path.clone());
    let mut input = File::open(source)?;
    let permissions = if cfg!(windows) {
        None
    } else {
        Some(input.metadata()?.permissions())
    };
    let temp_permissions_preserved = {
        let mut output = open_new_file(&temp_path, permissions.as_ref(), is_encrypted(source))?;
        io::copy(&mut input, &mut output)?;
        let preserved = permissions
            .as_ref()
            .is_none_or(|mode| output.set_permissions(mode.clone()).is_ok());
        output.sync_all()?;
        preserved
    };
    #[cfg(windows)]
    let streams_preserved = streams::copy_named(source, &temp_path).is_ok();
    #[cfg(not(windows))]
    let streams_preserved = true;
    if super::file_hash::sha256_file(&temp_path)? != expected_hash
        || super::file_hash::sha256_file(source)? != expected_hash
    {
        return Err(io::Error::other("source changed while copying"));
    }
    if crate::security::path_guard::GUARD.check_path(source) != source_canonical
        || crate::security::path_guard::GUARD.check_path(target) != target_canonical
    {
        return Err(io::Error::other("canonical path changed while copying"));
    }
    let mut publication = publish(&temp_path, target, false, permissions.as_ref())?;
    if publication.atomic {
        publication.permissions_preserved = temp_permissions_preserved;
    }
    publication.streams_preserved = streams_preserved;
    drop(cleanup);
    notify(target);
    Ok(publication)
}

/// Set the desired Unix mode before any bytes are written. Umask can narrow
/// these bits; a later best-effort fchmod may restore them, but its failure
/// must never expose bytes with broader mode bits.
fn open_new_file(
    path: &Path,
    permissions: Option<&fs::Permissions>,
    encrypted: bool,
) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(permissions) = permissions {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(permissions.mode() & 0o7777);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Encryption has to be requested here. The other attributes are set later.
        if encrypted {
            options.attributes(FILE_ATTRIBUTE_ENCRYPTED);
        }
        let _ = permissions;
    }
    #[cfg(not(windows))]
    let _ = encrypted;
    options.open(path)
}

/// Whether the file system reports that it has no access control lists to keep.
#[cfg(windows)]
fn lacks_access_control(error: &io::Error) -> bool {
    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_NOT_SUPPORTED: i32 = 50;
    matches!(
        error.raw_os_error(),
        Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED)
    )
}

/// Whether Windows stores the file encrypted, so that a copy must be encrypted as well.
fn is_encrypted(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        fs::metadata(path)
            .is_ok_and(|metadata| metadata.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn publish(
    temp_path: &Path,
    path: &Path,
    replace_existing: bool,
    permissions: Option<&fs::Permissions>,
) -> io::Result<Publication> {
    #[cfg(not(unix))]
    let _ = permissions;
    if !replace_existing {
        #[cfg(windows)]
        {
            return rename_windows(temp_path, path, false).map(|_| Publication::ATOMIC);
        }
        #[cfg(unix)]
        {
            return publish_no_replace_with(
                temp_path,
                path,
                permissions,
                native_rename_no_replace,
                |a, b| fs::hard_link(a, b),
            );
        }
        #[cfg(not(any(windows, unix)))]
        {
            return fs::hard_link(temp_path, path).map(|_| Publication::ATOMIC);
        }
    }
    match fs::rename(temp_path, path) {
        Ok(()) => Ok(Publication::ATOMIC),
        Err(err) => {
            #[cfg(windows)]
            {
                let _ = err;
                rename_windows(temp_path, path, true).map(|_| Publication::ATOMIC)
            }
            #[cfg(not(windows))]
            {
                Err(err)
            }
        }
    }
}

/// Linux uses a syscall so an old libc does not require a renameat2 symbol.
/// All native variants decide no-replace in the OS operation itself.
#[cfg(unix)]
pub(crate) fn native_rename_no_replace(source: &Path, target: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let source = CString::new(source.as_os_str().as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let target = CString::new(target.as_os_str().as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                target.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        #[cfg(target_os = "macos")]
        let result =
            unsafe { libc::renamex_np(source.as_ptr(), target.as_ptr(), libc::RENAME_EXCL) };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (source, target);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "native no-replace rename unavailable",
        ))
    }
}

/// EPERM may mean that vfat/FUSE does not implement links or rename flags.
/// Retrying with O_EXCL does not bypass permissions and still cannot overwrite.
#[cfg(unix)]
pub(crate) fn publication_fallback_allowed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Unsupported
            | io::ErrorKind::PermissionDenied
            | io::ErrorKind::InvalidInput
            | io::ErrorKind::CrossesDevices
    ) || error.raw_os_error() == Some(libc::ENOSYS)
}

#[cfg(unix)]
fn publish_no_replace_with<R, L>(
    temp: &Path,
    target: &Path,
    permissions: Option<&fs::Permissions>,
    rename: R,
    link: L,
) -> io::Result<Publication>
where
    R: FnOnce(&Path, &Path) -> io::Result<()>,
    L: FnOnce(&Path, &Path) -> io::Result<()>,
{
    match rename(temp, target) {
        Ok(()) => return Ok(Publication::ATOMIC),
        Err(e) if publication_fallback_allowed(&e) => {}
        Err(e) => return Err(e),
    }
    match link(temp, target) {
        Ok(()) => return Ok(Publication::ATOMIC),
        Err(e) if publication_fallback_allowed(&e) => {}
        Err(e) => return Err(e),
    }
    exclusive_create_with(temp, target, permissions, |input, output| {
        copy_exclusive_contents_with(input, output, permissions, |file, mode| {
            file.set_permissions(mode)
        })
    })
}

/// New byte writes keep default creation permissions. Copies attempt to retain
/// the source mode, but unsupported chmod must not prevent publishing bytes.
#[cfg(unix)]
fn copy_exclusive_contents_with<P>(
    input: &mut File,
    output: &mut File,
    permissions: Option<&fs::Permissions>,
    set_permissions: P,
) -> io::Result<bool>
where
    P: FnOnce(&File, fs::Permissions) -> io::Result<()>,
{
    io::copy(input, output)?;
    let permissions_preserved =
        permissions.is_none_or(|mode| set_permissions(output, mode.clone()).is_ok());
    output.sync_all()?;
    Ok(permissions_preserved)
}

#[cfg(unix)]
fn exclusive_create_with<F>(
    source: &Path,
    target: &Path,
    permissions: Option<&fs::Permissions>,
    writer: F,
) -> io::Result<Publication>
where
    F: FnOnce(&mut File, &mut File) -> io::Result<bool>,
{
    let mut input = File::open(source)?;
    // No precheck. Existing files, including dangling symlinks, fail here.
    let mut output = open_new_file(target, permissions, false)?;
    let owned = output.metadata()?;
    match writer(&mut input, &mut output) {
        Ok(permissions_preserved) => Ok(Publication {
            atomic: false,
            permissions_preserved,
            streams_preserved: true,
        }),
        Err(error) => {
            // Keep the descriptor open so the owned inode cannot be recycled.
            if let Err(cleanup) = remove_owned_file(target, &owned) {
                return Err(io::Error::new(
                    error.kind(),
                    format!("{error}; exclusive-create cleanup incomplete: {cleanup}"),
                ));
            }
            Err(error)
        }
    }
}

#[cfg(unix)]
fn remove_owned_file(path: &Path, owned: &fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(current) if current.dev() == owned.dev() && current.ino() == owned.ino() => {
            fs::remove_file(path)
        }
        Ok(_) => Err(io::Error::other(
            "target was replaced; refusing to remove another file",
        )),
    }
}

#[cfg(windows)]
pub(crate) fn rename_windows(source: &Path, target: &Path, replace: bool) -> io::Result<()> {
    let source_wide = wide_path(source)?;
    let target_wide = wide_path(target)?;
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    let ok = unsafe { MoveFileExW(source_wide.as_ptr(), target_wide.as_ptr(), flags) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn has_named_streams(path: &Path) -> bool {
    #[cfg(windows)]
    {
        streams::named_streams(path).is_ok_and(|names| !names.is_empty())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Named NTFS streams, for example the mark that a file was downloaded.
#[cfg(windows)]
mod streams {
    use std::ffi::{OsString, c_void};
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};

    const INVALID_HANDLE_VALUE: isize = -1;
    /// No more streams, or a file system without streams.
    const EXPECTED_END: [i32; 5] = [38, 1, 50, 87, 120];

    #[repr(C)]
    struct FindStreamData {
        size: i64,
        name: [u16; 296],
    }

    unsafe extern "system" {
        fn FindFirstStreamW(
            file_name: *const u16,
            info_level: i32,
            data: *mut FindStreamData,
            flags: u32,
        ) -> *mut c_void;
        fn FindNextStreamW(find: *mut c_void, data: *mut FindStreamData) -> i32;
        fn FindClose(find: *mut c_void) -> i32;
    }

    struct FindHandle(*mut c_void);

    impl Drop for FindHandle {
        fn drop(&mut self) {
            // SAFETY: the handle came from `FindFirstStreamW` and is closed once.
            unsafe { FindClose(self.0) };
        }
    }

    pub(super) fn copy_named(source: &Path, target: &Path) -> io::Result<()> {
        for name in named_streams(source)? {
            let mut input = File::open(stream_path(source, &name))?;
            let mut output = File::create(stream_path(target, &name))?;
            io::copy(&mut input, &mut output)?;
            output.sync_all()?;
        }
        Ok(())
    }

    fn stream_path(file: &Path, name: &OsString) -> PathBuf {
        let mut path = file.as_os_str().to_os_string();
        path.push(name);
        PathBuf::from(path)
    }

    /// Returns names such as `:Zone.Identifier:$DATA`, without the content of the file.
    pub(super) fn named_streams(path: &Path) -> io::Result<Vec<OsString>> {
        let ended = |error: io::Error| match error.raw_os_error() {
            Some(code) if EXPECTED_END.contains(&code) => Ok(()),
            _ => Err(error),
        };
        let wide = super::wide_path(path)?;
        let mut data = FindStreamData {
            size: 0,
            name: [0; 296],
        };
        // SAFETY: `wide` ends with NUL, and `data` has the layout for info level 0.
        let handle = unsafe { FindFirstStreamW(wide.as_ptr(), 0, &mut data, 0) };
        let mut names = Vec::new();
        if handle as isize == INVALID_HANDLE_VALUE {
            return ended(io::Error::last_os_error()).map(|()| names);
        }
        let handle = FindHandle(handle);
        loop {
            let length = data.name.iter().position(|unit| *unit == 0).unwrap_or(296);
            let name = OsString::from_wide(&data.name[..length]);
            if name != "::$DATA" {
                names.push(name);
            }
            // SAFETY: the handle is open, and `data` is valid for writing.
            if unsafe { FindNextStreamW(handle.0, &mut data) } == 0 {
                return ended(io::Error::last_os_error()).map(|()| names);
            }
        }
    }
}

/// The Windows functions called here reject longer paths unless they are in canonical form.
#[cfg(windows)]
const MAX_PLAIN_PATH: usize = 247;

/// Gives the empty file the access rights in `security`. Returns whether it has them.
#[cfg(windows)]
fn restrict_access(
    path: &Path,
    security: io::Result<Option<FileSecurity>>,
    replaces_file: bool,
) -> io::Result<bool> {
    match security.and_then(|security| security.map_or(Ok(()), |security| security.apply(path))) {
        Ok(()) => Ok(true),
        // The existing file is still complete, so do not replace it with one that more
        // people may be able to read.
        Err(error) if replaces_file && !lacks_access_control(&error) => Err(io::Error::new(
            error.kind(),
            format!("cannot keep the access rights of the existing file: {error}"),
        )),
        Err(_) => Ok(false),
    }
}

#[cfg(windows)]
fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let long_form = (path.as_os_str().len() > MAX_PLAIN_PATH)
        .then(|| {
            // The file may not exist, and a link must not be followed.
            let path = std::path::absolute(path).ok()?;
            Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?))
        })
        .flatten();
    crate::common::null_terminated(long_form.as_deref().unwrap_or(path))
}

pub(crate) fn notify(path: &Path) {
    if let Some(parent) = path.parent() {
        crate::indexer::notify_content_directory_changed(parent);
    }
}

/// The name does not contain the target's name, which can already have the maximum length.
fn unique_temp_path(parent: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    parent.join(format!(".codeloupe.{}.{nanos}.{count}.tmp", process::id()))
}

struct TempCleanup(PathBuf);
impl Drop for TempCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_access_rights_are_reported_when_a_file_is_created_again() {
        let dir = tempfile::tempdir().unwrap();
        for (name, security, preserved) in [
            ("new", None, true),
            ("unknown", Some(FileSecurity::UNKNOWN), false),
        ] {
            let path = dir.path().join(name);
            let publication = recreate_bytes(&path, b"text", security.as_ref()).unwrap();
            assert_eq!(publication.permissions_preserved, preserved, "{name}");
            assert_eq!(fs::read(&path).unwrap(), b"text");
        }
    }

    #[cfg(windows)]
    #[test]
    fn unknown_access_rights_prevent_only_a_replacement() {
        const ACCESS_DENIED: i32 = 5;
        const INVALID_FUNCTION: i32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new");
        fs::write(&path, b"").unwrap();
        let restrict = |code, replaces_file| {
            restrict_access(
                &path,
                Err(io::Error::from_raw_os_error(code)),
                replaces_file,
            )
            .ok()
        };
        assert_eq!(restrict(ACCESS_DENIED, true), None);
        assert_eq!(restrict(ACCESS_DENIED, false), Some(false));
        // The file system has no access rights that could be lost.
        assert_eq!(restrict(INVALID_FUNCTION, true), Some(false));
        assert!(restrict_access(&path, FileSecurity::capture(&path).map(Some), true).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn a_file_is_not_replaced_when_its_access_rights_cannot_be_kept() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::write(&target, b"old").unwrap();
        // Everyone may read and write the file, but not read its access rights. The entry for
        // OWNER RIGHTS (S-1-3-4) takes that right away from the owner as well.
        let output = process::Command::new("icacls")
            .arg(&target)
            .args(["/inheritance:r", "/grant:r"])
            .args(["*S-1-1-0:(RD,WD,AD,RA,WA,S,DE)", "*S-1-3-4:(RA,DE)"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        // An administrator can hold a privilege to read them anyway, as on the CI machines.
        if FileSecurity::capture(&target).is_ok() {
            let publication = write_bytes_with_status(&target, b"new", true).unwrap();
            assert!(publication.permissions_preserved);
            return;
        }

        let error = write_bytes_with_status(&target, b"new", true).unwrap_err();
        assert!(error.to_string().contains("access rights"), "{error}");
        let names = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(names, ["target"]);
        assert_eq!(fs::metadata(&target).unwrap().len(), 3);
    }

    #[test]
    fn no_replace_is_enforced_at_publication() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::write(&target, b"concurrent writer").unwrap();
        let err = write_bytes(&target, b"replacement", false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"concurrent writer");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn replacing_existing_bytes_survives_permission_copy_failure() {
        for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::Unsupported] {
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("target");
            fs::write(&target, b"old").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
            }
            let publication = write_bytes_with_permissions(&target, b"new", true, None, |_, _| {
                Err(io::Error::new(kind, "injected chmod failure"))
            })
            .unwrap();
            assert!(publication.atomic);
            assert!(!publication.permissions_preserved);
            assert_eq!(fs::read(&target).unwrap(), b"new");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(&target).unwrap().permissions().mode() & 0o077,
                    0
                );
            }
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn no_replace_creates_complete_file_and_replace_updates_it() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        write_bytes(&target, b"first", false).unwrap();
        write_bytes(&target, b"second", true).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[cfg(all(test, unix))]
mod unix_publication_tests {
    use super::*;

    #[test]
    fn unsupported_native_and_eperm_links_fall_back_to_exclusive_create() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("temp");
        let target = dir.path().join("target");
        fs::write(&source, b"complete bytes").unwrap();
        let publication = publish_no_replace_with(
            &source,
            &target,
            None,
            |_, _| Err(io::Error::from_raw_os_error(libc::ENOSYS)),
            |_, _| Err(io::Error::from_raw_os_error(libc::EPERM)),
        )
        .unwrap();
        assert!(!publication.atomic);
        assert!(publication.permissions_preserved);
        assert_eq!(fs::read(&target).unwrap(), b"complete bytes");
        let mut response = serde_json::json!({});
        publication.attach(&mut response);
        assert_eq!(response["publication_atomic"], false);
    }

    #[test]
    fn exclusive_create_retains_bytes_when_chmod_is_denied_or_unsupported() {
        for errno in [libc::EPERM, libc::ENOTSUP] {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("source");
            let target = dir.path().join("target");
            use std::os::unix::fs::PermissionsExt;
            let permissions = fs::Permissions::from_mode(0o600);
            open_new_file(&source, Some(&permissions), false)
                .unwrap()
                .write_all(b"complete bytes")
                .unwrap();
            let publication =
                exclusive_create_with(&source, &target, Some(&permissions), |input, output| {
                    assert_eq!(output.metadata()?.permissions().mode() & 0o077, 0);
                    copy_exclusive_contents_with(input, output, Some(&permissions), |_, _| {
                        Err(io::Error::from_raw_os_error(errno))
                    })
                })
                .unwrap();
            assert!(!publication.atomic);
            assert!(!publication.permissions_preserved);
            assert_eq!(fs::read(&target).unwrap(), b"complete bytes");
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o077,
                0
            );
            assert_eq!(fs::read(&source).unwrap(), b"complete bytes");
            let mut response = serde_json::json!({});
            publication.attach(&mut response);
            assert_eq!(response["publication_atomic"], false);
            assert_eq!(response["permissions_preserved"], false);
        }
    }

    #[test]
    fn exclusive_byte_creation_does_not_attempt_chmod() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let target = dir.path().join("target");
        fs::write(&source, b"new bytes").unwrap();
        let publication = exclusive_create_with(&source, &target, None, |input, output| {
            copy_exclusive_contents_with(input, output, None, |_, _| {
                panic!("new byte creation must keep its default permissions")
            })
        })
        .unwrap();
        assert!(publication.permissions_preserved);
        assert_eq!(fs::read(&target).unwrap(), b"new bytes");
    }

    #[test]
    fn unsupported_native_can_publish_by_link_without_exclusive_create() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("temp");
        let target = dir.path().join("target");
        fs::write(&source, b"complete bytes").unwrap();
        let publication = publish_no_replace_with(
            &source,
            &target,
            None,
            |_, _| Err(io::Error::from_raw_os_error(libc::ENOSYS)),
            |a, b| fs::hard_link(a, b),
        )
        .unwrap();
        assert_eq!(publication, Publication::ATOMIC);
        assert_eq!(fs::read(&target).unwrap(), b"complete bytes");
    }

    #[test]
    fn existing_target_stops_the_ladder_at_native_rename() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("temp");
        let target = dir.path().join("target");
        fs::write(&source, b"replacement").unwrap();
        fs::write(&target, b"independent writer").unwrap();
        let error = publish_no_replace_with(
            &source,
            &target,
            None,
            |_, _| Err(io::Error::from_raw_os_error(libc::EEXIST)),
            |_, _| panic!("must not retry an existing destination"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"independent writer");
    }

    #[test]
    fn exclusive_create_also_refuses_a_target_created_after_unsupported_errors() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("temp");
        let target = dir.path().join("target");
        fs::write(&source, b"replacement").unwrap();
        let error = publish_no_replace_with(
            &source,
            &target,
            None,
            |_, _| Err(io::Error::from_raw_os_error(libc::ENOSYS)),
            |_, path| {
                fs::write(path, b"concurrent writer").unwrap();
                Err(io::Error::from_raw_os_error(libc::EPERM))
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&target).unwrap(), b"concurrent writer");
    }

    #[test]
    fn partial_exclusive_write_failure_removes_only_the_owned_file() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("temp");
        let target = dir.path().join("target");
        fs::write(&source, b"complete bytes").unwrap();
        exclusive_create_with(&source, &target, None, |_, output| {
            output.write_all(b"partial")?;
            Err(io::Error::other("injected copy failure"))
        })
        .unwrap_err();
        assert!(!target.exists());
        assert_eq!(fs::read(&source).unwrap(), b"complete bytes");
    }

    #[test]
    fn exclusive_cleanup_retains_a_replacement_created_by_another_writer() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("temp");
        let target = dir.path().join("target");
        fs::write(&source, b"complete bytes").unwrap();
        let error = exclusive_create_with(&source, &target, None, |_, output| {
            output.write_all(b"partial")?;
            fs::remove_file(&target)?;
            fs::write(&target, b"other writer")?;
            Err(io::Error::other("injected copy failure"))
        })
        .unwrap_err();
        assert!(error.to_string().contains("cleanup incomplete"));
        assert_eq!(fs::read(&target).unwrap(), b"other writer");
    }

    #[test]
    fn exclusive_cleanup_does_not_follow_a_replacement_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("temp");
        let target = dir.path().join("target");
        fs::write(&source, b"complete bytes").unwrap();
        exclusive_create_with(&source, &target, None, |_, _| {
            fs::remove_file(&target)?;
            std::os::unix::fs::symlink(&source, &target)?;
            Err(io::Error::other("injected sync failure"))
        })
        .unwrap_err();
        assert!(
            fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&source).unwrap(), b"complete bytes");
    }
}
