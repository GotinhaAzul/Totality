//! Filesystem differences: private data, atomic replacement, path identity.
//!
//! Unix keeps mode bits (`0700` directories, `0600` sensitive files). Windows
//! has no modes, so a protected DACL that grants only the current user is the
//! equivalent: it is applied to the config file, sessions, artifacts, the
//! serve token, and the security ledgers. Disposable caches may treat a DACL
//! failure as best effort; sensitive files propagate the error.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};

/// Create `path` and every missing parent, then make the final directory
/// private (`0700` on Unix, a current-user-only DACL on Windows).
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    set_private_dir(path)
}

/// Make an existing directory private. Best effort: callers that need the
/// guarantee should use [`create_private_dir`].
pub fn set_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(windows)]
    {
        win::set_private(path, true)
    }
}

/// Make an existing file private (`0600` on Unix, a current-user-only DACL on
/// Windows).
pub fn set_private_file(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(windows)]
    {
        win::set_private(path, false)
    }
}

/// Apply the private creation mode to caller-built options. Windows applies
/// the DACL after the file exists, so callers that need it before any write
/// should use [`create_private_file`].
pub fn apply_private_mode(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    {
        let _ = options;
    }
}

/// Open options for a new file that will hold sensitive data.
pub fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    apply_private_mode(&mut options);
    options
}

/// Create a new sensitive file with a private mode or DACL from the moment it
/// exists. Fails when the path already exists.
pub fn create_private_file(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        win::create_private(path)
    }
    #[cfg(not(windows))]
    {
        private_options().open(path)
    }
}

/// `path` with a Windows verbatim prefix removed for display.
pub fn display_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        strip_verbatim(path)
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// Remove a `\\?\` or `\\?\UNC\` prefix. Operations keep the verbatim path so
/// long paths still work; only display, prompts, and ids use this.
pub fn strip_verbatim(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.as_os_str().to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path.to_path_buf()
}

/// A normalized spelling used for ids and containment checks: verbatim prefix
/// removed, `/` as the separator, and case-folded on Windows.
pub fn canonical_key(path: &Path) -> String {
    #[cfg(windows)]
    {
        let mut text = strip_verbatim(path).to_string_lossy().replace('/', "\\");
        while text.ends_with('\\') && text.len() > 3 {
            text.pop();
        }
        text.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy().into_owned()
    }
}

/// Whether `child` is `parent` or below it. Both sides are canonicalized when
/// they exist, so symlinks and Windows junctions cannot escape; the Windows
/// comparison is case-insensitive.
pub fn contains(parent: &Path, child: &Path) -> bool {
    let parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    let child = std::fs::canonicalize(child).unwrap_or_else(|_| child.to_path_buf());
    // Unix compares path components exactly; a lossy string would collapse
    // distinct non-UTF-8 paths and could widen the jail. Windows has no such
    // byte paths and needs a case-folded comparison.
    #[cfg(not(windows))]
    {
        child.starts_with(&parent)
    }
    #[cfg(windows)]
    {
        let parent = canonical_key(&parent);
        let child = canonical_key(&child);
        if child == parent {
            return true;
        }
        let prefix = if parent.ends_with('\\') {
            parent
        } else {
            format!("{parent}\\")
        };
        child.starts_with(&prefix)
    }
}

/// Replace `to` with `from` atomically. On Unix this is `rename`; Windows uses
/// `MoveFileExW` with replace and write-through so a crash cannot leave a
/// truncated file.
pub fn atomic_replace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        win::move_replace(from, to)
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(from, to)
    }
}

/// Permission bits used when copying a file back during rewind. Windows has no
/// mode to preserve, so the caller skips the restore step.
pub fn file_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .ok()
            .map(|meta| meta.permissions().mode() & 0o7777)
    }
    #[cfg(windows)]
    {
        let _ = path;
        None
    }
}

/// Restore permission bits captured by [`file_mode`].
pub fn set_file_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// Whether `path` can be executed directly. Windows has no mode bits; its
/// executable programs are `.exe`, `.com`, `.bat`, `.cmd`, and `.ps1` files.
pub fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    {
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        matches!(extension.as_str(), "exe" | "com" | "bat" | "cmd" | "ps1")
    }
}

/// The user's home directory, honoring `TOT_HOME` and `USERPROFILE`.
pub fn home_dir() -> Option<PathBuf> {
    crate::paths::env_os("HOME")
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
}

/// Lexically normalize `.` and `..` without touching the filesystem.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// One path component for display: native separators are shown as `/`.
pub fn slash_path(path: &Path) -> String {
    display_path(path).to_string_lossy().replace('\\', "/")
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn private_files_and_directories_get_a_current_user_dacl() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("nested");
        create_private_dir(&nested).unwrap();
        crate::platform::testkit::assert_private(&nested, true);
        let file = nested.join("secret");
        let mut handle = create_private_file(&file).unwrap();
        use std::io::Write as _;
        handle.write_all(b"secret").unwrap();
        drop(handle);
        crate::platform::testkit::assert_private(&file, false);
        // A second create is refused instead of truncating the secret.
        assert!(create_private_file(&file).is_err());
    }

    #[test]
    fn containment_is_case_insensitive_and_prefix_safe() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let inside = root.join("src").join("main.rs");
        std::fs::write(&inside, "fn main() {}").unwrap();
        assert!(contains(&root, &inside));
        let upper = PathBuf::from(root.to_string_lossy().to_uppercase());
        assert!(contains(&upper, &inside), "case-folded root");
        let sibling = dir.path().join("Repository");
        std::fs::create_dir_all(&sibling).unwrap();
        assert!(
            !contains(&root, &sibling.join("x")),
            "prefix is not containment"
        );
    }

    #[test]
    fn verbatim_prefixes_are_stripped_for_display() {
        assert_eq!(
            strip_verbatim(Path::new(r"\\?\C:\work\a.rs")),
            PathBuf::from(r"C:\work\a.rs")
        );
        assert_eq!(
            strip_verbatim(Path::new(r"\\?\UNC\server\share\a.rs")),
            PathBuf::from(r"\\server\share\a.rs")
        );
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW};
    use windows_sys::Win32::Security::{
        ACL, ACL_REVISION, AddAccessAllowedAceEx, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION,
        GetLengthSid, GetTokenInformation, InitializeAcl, OBJECT_INHERIT_ACE,
        PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL, MOVEFILE_REPLACE_EXISTING,
        MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    struct PrivateAcl {
        words: Vec<u32>,
    }

    impl PrivateAcl {
        fn new(directory: bool) -> io::Result<Self> {
            let (_user, sid) = current_user_sid()?;
            // Lay out ACL, one ACCESS_ALLOWED_ACE, and the SID in one buffer.
            let sid_len = unsafe { GetLengthSid(sid) } as usize;
            let size = std::mem::size_of::<ACL>() + std::mem::size_of::<u32>() * 2 + sid_len;
            let words = size.div_ceil(4);
            let mut acl = PrivateAcl {
                words: vec![0u32; words],
            };
            let ptr = acl.ptr();
            let ok = unsafe { InitializeAcl(ptr, (acl.words.len() * 4) as u32, ACL_REVISION) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let flags = if directory {
                CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE
            } else {
                0
            };
            let ok =
                unsafe { AddAccessAllowedAceEx(ptr, ACL_REVISION, flags, FILE_ALL_ACCESS, sid) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(acl)
        }

        fn ptr(&mut self) -> *mut ACL {
            self.words.as_mut_ptr().cast()
        }
    }

    /// The buffer and a pointer to the SID inside it. Both are returned so the
    /// buffer outlives every use of the pointer.
    fn current_user_sid() -> io::Result<(Vec<u8>, *mut c_void)> {
        let mut token = ptr::null_mut();
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut needed = 0u32;
        // The first call only asks for the size; the expected failure is
        // ERROR_INSUFFICIENT_BUFFER.
        unsafe {
            GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
        }
        let mut buffer = vec![0u8; needed as usize];
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(token);
        }
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let user = unsafe { &*(buffer.as_ptr().cast::<TOKEN_USER>()) };
        Ok((buffer, user.User.Sid))
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub(super) fn set_private(path: &Path, directory: bool) -> io::Result<()> {
        let mut acl = PrivateAcl::new(directory)?;
        let path = wide(path);
        let code = unsafe {
            SetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                acl.ptr(),
                ptr::null(),
            )
        };
        if code != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        Ok(())
    }

    pub(super) fn create_private(path: &Path) -> io::Result<File> {
        // Creating with `CreateFileW` and a private DACL avoids the window in
        // which a newly created file would inherit a broader parent DACL.
        use windows_sys::Win32::Security::{
            InitializeSecurityDescriptor, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
            SetSecurityDescriptorDacl,
        };

        let mut acl = PrivateAcl::new(false)?;
        let mut sd: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
        let sd_ptr: *mut c_void = (&mut sd as *mut SECURITY_DESCRIPTOR).cast();
        const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
        let ok = unsafe { InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let ok = unsafe { SetSecurityDescriptorDacl(sd_ptr, 1, acl.ptr(), 0) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd_ptr,
            bInheritHandle: 0,
        };
        let path = wide(path);
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_WRITE,
                0,
                &attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { File::from_raw_handle(handle as _) })
    }

    pub(super) fn move_replace(from: &Path, to: &Path) -> io::Result<()> {
        let from = wide(from);
        let to = wide(to);
        let ok = unsafe {
            MoveFileExW(
                from.as_ptr(),
                to.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
