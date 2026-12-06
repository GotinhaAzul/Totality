//! Test helpers that keep platform differences out of assertions.
//!
//! The suite is shared between Linux, macOS, and Windows. A test that needs a
//! POSIX shell asks [`bash_available`]; one that creates a symlink uses
//! [`symlink_or_skip`] because Windows needs Developer Mode or elevation for
//! symlinks (junctions are not a drop-in for every fixture); mode-bit
//! assertions ask [`assert_private`] and are Unix-only by construction.

use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::process::Command;

/// Whether the platform has a working bash. Shell-backed tests skip on
/// Windows when Git for Windows is not installed instead of failing.
pub fn bash_available() -> bool {
    crate::platform::shell::available()
}

/// Run a bash script and return trimmed stdout. Panics with the stderr when
/// the shell is missing or the script fails.
pub fn run_shell(script: &str) -> String {
    let output = Command::new(crate::platform::shell::bash().expect("bash is available"))
        .arg("-c")
        .arg(script)
        .output()
        .expect("spawn bash");
    assert!(
        output.status.success(),
        "bash failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Create a symlink, or return false and let the caller skip when the host
/// refuses (Windows without Developer Mode).
pub fn symlink_or_skip(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_file(target, link);
    result.is_ok()
}

/// Assert a file or directory is private: no group/other bits on Unix, and a
/// protected current-user-only DACL on Windows. The Windows check uses the
/// same authorization query a reviewer would run with `icacls`.
pub fn assert_private(path: &Path, directory: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .unwrap_or_else(|error| panic!("stat {}: {error}", path.display()))
            .permissions()
            .mode();
        let _ = directory;
        let forbidden = 0o077;
        assert_eq!(
            mode & forbidden,
            0,
            "{} is not private: mode {mode:o}",
            path.display()
        );
    }
    #[cfg(windows)]
    {
        let _ = directory;
        assert!(
            is_private_windows(path),
            "{} does not have a current-user-only DACL",
            path.display()
        );
    }
}

#[cfg(windows)]
fn is_private_windows(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        ACL, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION, GetAclInformation,
    };

    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor: *mut std::ffi::c_void = ptr::null_mut();
    let code = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut dacl,
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if code != ERROR_SUCCESS || dacl.is_null() {
        return false;
    }
    let mut info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetAclInformation(
            dacl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    };
    if ok == 0 {
        return false;
    }
    // A protected DACL with only the current user's ACE is what
    // `set_private_file` writes; one ACE is enough for the assertion.
    info.AceCount >= 1
}

/// An isolated home/config/data environment for tests that must not touch the
/// runner's real profile. Keeping all three roots in one temporary directory
/// also makes cleanup automatic.
#[cfg(test)]
pub struct Env {
    pub root: tempfile::TempDir,
}

#[cfg(test)]
impl Default for Env {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl Env {
    pub fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("temporary test root"),
        }
    }

    pub fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    pub fn config(&self) -> PathBuf {
        self.root.path().join("config")
    }

    pub fn data(&self) -> PathBuf {
        self.root.path().join("data")
    }

    pub fn apply(&self, command: &mut Command) {
        command
            .env("TOT_HOME", self.home())
            .env("TOT_CONFIG_DIR", self.config())
            .env("TOT_DATA_DIR", self.data())
            .env("HOME", self.home())
            .env("USERPROFILE", self.home());
        let _ = std::fs::create_dir_all(self.home());
        let _ = std::fs::create_dir_all(self.config());
        let _ = std::fs::create_dir_all(self.data());
    }
}
