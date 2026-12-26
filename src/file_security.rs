//! Who may access a file, kept so that a file that is written again stays as private.

use std::io;
use std::path::Path;

/// The mode bits of a file on Unix and its access control list on Windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSecurity(Option<imp::Security>);

impl FileSecurity {
    pub fn capture(path: &Path) -> io::Result<Self> {
        imp::capture(path).map(|security| Self(Some(security)))
    }

    /// Access rights that could not be read. A file that is created again with them is
    /// reported as not having its permissions preserved.
    pub(crate) const UNKNOWN: Self = Self(None);

    pub(crate) fn is_unknown(&self) -> bool {
        self.0.is_none()
    }

    /// Restricts a file that was just created, before anything is written to it.
    #[cfg(windows)]
    pub(crate) fn apply(&self, path: &Path) -> io::Result<()> {
        self.0
            .as_ref()
            .map_or(Ok(()), |security| imp::apply(security, path))
    }

    #[cfg(unix)]
    pub(crate) fn permissions(&self) -> Option<std::fs::Permissions> {
        self.0.map(std::os::unix::fs::PermissionsExt::from_mode)
    }
}

#[cfg(unix)]
mod imp {
    use std::os::unix::fs::PermissionsExt;

    pub(super) type Security = u32;

    pub(super) fn capture(path: &std::path::Path) -> std::io::Result<Security> {
        Ok(std::fs::metadata(path)?.permissions().mode() & 0o7777)
    }
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    /// A self-relative security descriptor. The element type gives it the alignment that
    /// the Windows functions require.
    pub(super) type Security = Vec<u32>;

    const DACL_SECURITY_INFORMATION: u32 = 0x4;
    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
    const UNPROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x2000_0000;
    const SE_DACL_PROTECTED: u32 = 0x1000;
    const SE_DACL_AUTO_INHERITED: u32 = 0x0400;
    const SE_DACL_AUTO_INHERIT_REQ: u32 = 0x0100;
    const ERROR_INSUFFICIENT_BUFFER: i32 = 122;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn GetFileSecurityW(
            file_name: *const u16,
            requested_information: u32,
            security_descriptor: *mut u32,
            length: u32,
            length_needed: *mut u32,
        ) -> i32;
        fn SetFileSecurityW(
            file_name: *const u16,
            security_information: u32,
            security_descriptor: *const u32,
        ) -> i32;
    }

    pub(super) fn capture(path: &Path) -> io::Result<Security> {
        let path = wide_path(path);
        let mut descriptor = Vec::<u32>::new();
        // The first call returns the size. Repeat if the list grows in between.
        for _ in 0..4 {
            let mut needed = 0u32;
            let length = u32::try_from(descriptor.len() * 4).map_err(io::Error::other)?;
            // SAFETY: `path` ends with NUL, and `length` is the size of `descriptor`.
            let ok = unsafe {
                GetFileSecurityW(
                    path.as_ptr(),
                    DACL_SECURITY_INFORMATION,
                    descriptor.as_mut_ptr(),
                    length,
                    &mut needed,
                )
            };
            if ok != 0 {
                return Ok(descriptor);
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER) {
                return Err(error);
            }
            descriptor = vec![0; needed.div_ceil(4) as usize];
        }
        Err(io::Error::other("the access control list keeps changing"))
    }

    pub(super) fn apply(descriptor: &Security, path: &Path) -> io::Result<()> {
        let path = wide_path(path);
        let mut descriptor = descriptor.clone();
        // The control flags are the upper half of the first element.
        let control = descriptor.first().copied().unwrap_or(0) >> 16;
        // Windows keeps the "inherited automatically" flag only if this one asks for it.
        if control & SE_DACL_AUTO_INHERITED != 0 {
            descriptor[0] |= SE_DACL_AUTO_INHERIT_REQ << 16;
        }
        let inheritance = if control & SE_DACL_PROTECTED != 0 {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
        // SAFETY: `path` ends with NUL, and `descriptor` came from `GetFileSecurityW`.
        let ok = unsafe {
            SetFileSecurityW(
                path.as_ptr(),
                DACL_SECURITY_INFORMATION | inheritance,
                descriptor.as_ptr(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        // The canonical form is not subject to the length limit of these functions.
        path.canonicalize()
            .unwrap_or_else(|_| path.to_path_buf())
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect()
    }
}
