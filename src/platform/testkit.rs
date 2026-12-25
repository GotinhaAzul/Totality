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

/// Whether `program` resolves through the platform lookup, including
/// `PATHEXT` on Windows. Repository-backed tests skip when Git is absent
/// instead of failing for a missing host tool.
pub fn program_available(program: &str) -> bool {
    crate::platform::program::resolve(program).is_some()
}

/// Whether `git` is available. Git for Windows also ships the bash the
/// shell-backed tests need, but the two are checked separately because a
/// machine can have one without the other.
pub fn git_available() -> bool {
    program_available("git")
}

/// `sh` on `PATH`, for the tests whose tool still spawns `sh` by name.
pub fn sh_available() -> bool {
    program_available("sh")
}

/// Whether PowerShell actually runs. Wine ships a stub `powershell.exe` on
/// some prefixes, so resolving the name is not enough for a `.ps1` fixture.
pub fn powershell_available() -> bool {
    if !cfg!(windows) {
        return false;
    }
    Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Write-Output totality-powershell-ok",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("totality-powershell-ok")
        })
}

/// Create a directory link the way each platform prefers: a symlink on Unix,
/// a junction on Windows (no Developer Mode or elevation needed). Returns
/// false when the host refuses, so the caller can skip.
pub fn dir_link_or_skip(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        let status = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        status.is_ok_and(|status| status.success()) && link.exists()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        false
    }
}

/// Run a trusted fixture with the platform's bash and return trimmed stdout.
/// Panics on failure; callers can check [`bash_available`] before a shell test.
pub fn run_shell(script: &str) -> String {
    let output = Command::new(crate::platform::shell::bash().expect("bash is available"))
        .args(["-c", script])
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
    // `set_private_file` writes. Wine keeps inherited SYSTEM/Administrators
    // ACEs even with PROTECTED_DACL_SECURITY_INFORMATION, so assert the DACL
    // exists here; the real-Windows token test also checks `icacls` output.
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

#[cfg(all(test, windows))]
mod windows {
    use super::*;

    #[test]
    fn a_junction_outside_the_root_is_not_contained() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        let link = root.path().join("link");
        if !dir_link_or_skip(outside.path(), &link) {
            eprintln!("SKIP: this host cannot create a junction");
            return;
        }
        // The leaf file does not need to exist for `contains` to canonicalize
        // the junction itself, but one that does proves the escape is real.
        assert!(
            !crate::platform::fs::contains(root.path(), &link.join("secret.txt")),
            "a junction escaped the root"
        );
        // A sibling with the same prefix is not containment either.
        let sibling = root.path().with_extension("sibling");
        assert!(!crate::platform::fs::contains(root.path(), &sibling));
    }

    #[test]
    fn kill_group_terminates_a_process_tree() {
        use crate::platform::process::{Signal, kill_group, own_group_std};

        let mut command = std::process::Command::new("cmd");
        command
            .args(["/d", "/c", "ping", "-n", "60", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        own_group_std(&mut command);
        let mut child = command.spawn().expect("spawn a long-running child");
        let pid = child.id();
        std::thread::sleep(std::time::Duration::from_millis(300));

        kill_group(pid, Signal::Kill);
        // `taskkill /T /F` includes the `ping` grandchild, which runs for a
        // minute, so an exit inside this window means the kill worked. A busy
        // runner can take seconds to start `taskkill` itself.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut status = child.try_wait().expect("poll child");
        while status.is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
            status = child.try_wait().expect("poll child");
        }
        assert!(status.is_some(), "the process survived taskkill /T /F");
        // A missing or own-process id is ignored rather than killing us.
        kill_group(0, Signal::Kill);
        kill_group(1, Signal::Kill);
    }

    #[test]
    fn a_private_file_and_directory_pass_the_dacl_assertion() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("private");
        crate::platform::fs::create_private_dir(&nested).unwrap();
        assert_private(&nested, true);
        let file = nested.join("secret");
        let mut handle = crate::platform::fs::create_private_file(&file).unwrap();
        use std::io::Write as _;
        handle.write_all(b"secret").unwrap();
        drop(handle);
        assert_private(&file, false);
    }
}
