//! Config, data, and project paths, plus the stable project id.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// All filesystem locations the harness uses.
#[derive(Debug, Clone)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cwd: PathBuf,
    pub project_id: String,
    /// `[session] dir` override; sessions live directly under this root.
    pub sessions_dir_override: Option<PathBuf>,
    /// The user's home directory, used for the standard skill roots. Tests
    /// construct paths without one so a developer's `~/.claude/skills` cannot
    /// leak into a fixture.
    pub home_dir: Option<PathBuf>,
}

/// The product's directory under `base`, or the pre-0.3 one while only that
/// exists.
#[cfg(any(not(target_os = "macos"), test))]
fn named_dir(base: PathBuf) -> PathBuf {
    let current = base.join(APP_DIR);
    let legacy = base.join(LEGACY_APP_DIR);
    if !current.exists() && legacy.is_dir() {
        legacy
    } else {
        current
    }
}

/// macOS roots under one Application Support tree.
///
/// `dirs::config_dir()` and `dirs::data_dir()` both resolve to
/// `~/Library/Application Support`, so the old [`named_dir`] scheme put config
/// and data in one directory. New installs use `totality/config` and
/// `totality/data`; an existing pre-0.3 `localharness` directory is kept whole
/// so its config and sessions still load.
#[cfg(any(target_os = "macos", test))]
fn macos_roots(base: PathBuf) -> (PathBuf, PathBuf) {
    let current = base.join(APP_DIR);
    let legacy = base.join(LEGACY_APP_DIR);
    // A pre-0.3 tree renamed to `totality` still has config.toml and sessions
    // at its root; keep using it whole until the user splits it.
    if current.exists()
        && !current.join("config").exists()
        && (current.join("config.toml").is_file() || current.join("sessions").is_dir())
    {
        return (current.clone(), current);
    }
    if !current.exists() && legacy.is_dir() {
        (legacy.clone(), legacy)
    } else {
        (current.join("config"), current.join("data"))
    }
}

#[cfg(target_os = "macos")]
fn default_config_dir() -> Option<PathBuf> {
    Some(macos_roots(dirs::config_dir()?).0)
}

#[cfg(target_os = "macos")]
fn default_data_dir() -> Option<PathBuf> {
    Some(macos_roots(dirs::config_dir()?).1)
}

/// On Windows `dirs::config_dir()` and `dirs::data_dir()` both resolve to the
/// roaming `%APPDATA%`, so config and data would collapse into one tree. Keep
/// config in `%APPDATA%\totality` and data in `%LOCALAPPDATA%\totality`, like
/// the platform's own convention for machine-local state.
#[cfg(target_os = "windows")]
fn default_config_dir() -> Option<PathBuf> {
    Some(named_dir(dirs::config_dir()?))
}

#[cfg(target_os = "windows")]
fn default_data_dir() -> Option<PathBuf> {
    Some(named_dir(dirs::data_local_dir()?))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn default_config_dir() -> Option<PathBuf> {
    Some(named_dir(dirs::config_dir()?))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn default_data_dir() -> Option<PathBuf> {
    Some(named_dir(dirs::data_dir()?))
}

/// Directory name under the XDG config and data roots.
pub const APP_DIR: &str = "totality";
/// The name used before 0.3.
pub const LEGACY_APP_DIR: &str = "localharness";

/// Read the environment variable `TOT_<name>`, falling back to the pre-0.3
/// `LH_<name>` so existing shells and scripts keep working.
pub fn env_os(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(format!("TOT_{name}")).or_else(|| std::env::var_os(format!("LH_{name}")))
}

/// [`env_os`] as a `String`, with [`std::env::var`]'s error for a missing or
/// non-Unicode value.
pub fn env_var(name: &str) -> Result<String, std::env::VarError> {
    match std::env::var(format!("TOT_{name}")) {
        Err(std::env::VarError::NotPresent) => std::env::var(format!("LH_{name}")),
        other => other,
    }
}

impl Paths {
    /// Discover paths for `cwd`, honoring `TOT_CONFIG_DIR`/`TOT_DATA_DIR`.
    /// Before 0.3 the directories were named `localharness`; they are used
    /// while the new ones do not exist yet, so an upgrade keeps its config
    /// and sessions.
    pub fn discover(cwd: &Path) -> Result<Self> {
        let config_dir = match env_os("CONFIG_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => default_config_dir().context("no config directory; set TOT_CONFIG_DIR")?,
        };
        let data_dir = match env_os("DATA_DIR") {
            Some(dir) => PathBuf::from(dir),
            None => default_data_dir().context("no data directory; set TOT_DATA_DIR")?,
        };
        let cwd = cwd
            .canonicalize()
            .with_context(|| format!("cannot resolve working directory {}", cwd.display()))?;
        Ok(Self {
            config_dir,
            data_dir,
            project_id: project_id(&cwd),
            cwd,
            sessions_dir_override: None,
            home_dir: env_os("HOME").map(PathBuf::from).or_else(dirs::home_dir),
        })
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn global_profiles_dir(&self) -> PathBuf {
        self.config_dir.join("profiles")
    }

    pub fn skills_dir(&self) -> PathBuf {
        self.config_dir.join("skills")
    }

    /// Lockfile for installed skills: source, resolved commit, and digests.
    pub fn skills_lock_file(&self) -> PathBuf {
        self.config_dir.join("skills.lock")
    }

    /// Replaced skill copies are moved here and never deleted.
    pub fn skills_trash_dir(&self) -> PathBuf {
        self.config_dir.join("skills-trash")
    }

    pub fn workflows_dir(&self) -> PathBuf {
        self.config_dir.join("workflows")
    }

    pub fn tools_dir(&self) -> PathBuf {
        self.config_dir.join("tools")
    }

    pub fn themes_dir(&self) -> PathBuf {
        self.config_dir.join("themes")
    }

    pub fn project_dir(&self) -> PathBuf {
        self.cwd.join(".harness")
    }

    pub fn sessions_root(&self) -> PathBuf {
        self.sessions_dir_override
            .clone()
            .unwrap_or_else(|| self.data_dir.join("sessions"))
    }

    pub fn project_sessions_dir(&self) -> PathBuf {
        self.sessions_root().join(&self.project_id)
    }

    pub fn session_file(&self, session_id: &str) -> PathBuf {
        self.project_sessions_dir()
            .join(format!("{session_id}.jsonl"))
    }

    pub fn artifacts_root(&self) -> PathBuf {
        self.project_sessions_dir().join("artifacts")
    }

    pub fn artifacts_dir(&self, session_id: &str) -> PathBuf {
        self.artifacts_root().join(session_id)
    }

    pub fn engagements_dir(&self) -> PathBuf {
        self.data_dir.join("engagements")
    }

    pub fn engagement_dir(&self, name: &str) -> PathBuf {
        self.engagements_dir().join(name)
    }

    pub fn log_file(&self) -> PathBuf {
        self.data_dir.join("totality.log")
    }

    /// Create the directories the harness writes to, with private permissions.
    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [
            self.config_dir.clone(),
            self.data_dir.clone(),
            self.sessions_root(),
            self.project_sessions_dir(),
            self.artifacts_root(),
            self.engagements_dir(),
        ] {
            crate::platform::fs::create_private_dir(&dir)
                .with_context(|| format!("cannot create {}", dir.display()))?;
        }
        Ok(())
    }
}

/// First 12 hex characters of SHA-256 over the canonical working directory.
///
/// Windows path spellings are case-insensitive, and canonicalization returns
/// verbatim paths for long and UNC paths. Hash the normalized spelling so the
/// same workspace does not split into several session stores.
pub fn project_id(cwd: &Path) -> String {
    let mut hasher = Sha256::new();
    #[cfg(windows)]
    hasher.update(crate::platform::fs::canonical_key(cwd).as_bytes());
    #[cfg(not(windows))]
    hasher.update(cwd.as_os_str().as_encoded_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(12);
    for byte in &digest[..6] {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Whether `text` is an absolute path in another platform's spelling.
///
/// A session created on Unix and resumed on Windows (or the reverse) records
/// its cwd as, say, `/home/me/repo` or `C:\work\repo`. `Path::is_absolute`
/// rejects that spelling on the other platform, so a caller that silently
/// joins it to the current directory resolves the wrong files. Callers use
/// this to warn instead.
pub fn foreign_absolute(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    #[cfg(unix)]
    {
        windows_absolute(text)
    }
    #[cfg(windows)]
    {
        unix_absolute(text)
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// `C:\...`, `C:/...`, or a UNC path. A drive-relative `C:foo` is not
/// absolute and deliberately not matched.
#[cfg(unix)]
fn windows_absolute(text: &str) -> bool {
    let bytes = text.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    drive || text.starts_with(r"\\")
}

#[cfg(windows)]
fn unix_absolute(text: &str) -> bool {
    // `//server/share` is a UNC spelling, not a Unix path.
    text.starts_with('/') && !text.starts_with("//")
}

/// `YYYYMMDD-HHMMSS-<pid>` session id.
pub fn new_session_id() -> String {
    chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string() + &format!("-{}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_id_is_stable_and_short() {
        let a = project_id(Path::new("/tmp/x"));
        let b = project_id(Path::new("/tmp/x"));
        assert_eq!(a, b);
        assert_eq!(a.len(), 12);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn session_id_shape() {
        let id = new_session_id();
        assert_eq!(
            id.len(),
            8 + 1 + 6 + 1 + std::process::id().to_string().len()
        );
    }

    #[test]
    fn foreign_absolute_paths_are_recognized_per_platform() {
        #[cfg(unix)]
        {
            assert!(foreign_absolute(r"C:\work\repo"));
            assert!(foreign_absolute("C:/work/repo"));
            assert!(foreign_absolute(r"\\server\share\repo"));
            assert!(!foreign_absolute("/home/me/repo"));
            assert!(!foreign_absolute("relative/dir"));
            assert!(!foreign_absolute("C:relative"));
        }
        #[cfg(windows)]
        {
            assert!(foreign_absolute("/home/me/repo"));
            assert!(!foreign_absolute(r"C:\work\repo"));
            assert!(!foreign_absolute("C:/work/repo"));
            assert!(!foreign_absolute("C:relative"));
            assert!(!foreign_absolute("relative/dir"));
        }
        assert!(!foreign_absolute(""));
    }
}

#[cfg(test)]
mod rename_tests {
    use super::*;

    #[test]
    fn the_legacy_directory_is_used_only_while_the_new_one_is_missing() {
        let base = tempfile::tempdir().unwrap();
        assert_eq!(
            named_dir(base.path().to_path_buf()),
            base.path().join(APP_DIR)
        );
        std::fs::create_dir(base.path().join(LEGACY_APP_DIR)).unwrap();
        assert_eq!(
            named_dir(base.path().to_path_buf()),
            base.path().join(LEGACY_APP_DIR)
        );
        std::fs::create_dir(base.path().join(APP_DIR)).unwrap();
        assert_eq!(
            named_dir(base.path().to_path_buf()),
            base.path().join(APP_DIR)
        );
    }

    #[test]
    fn macos_roots_are_distinct_and_keep_the_legacy_directory() {
        let base = tempfile::tempdir().unwrap();
        let (config, data) = macos_roots(base.path().to_path_buf());
        assert_eq!(config, base.path().join(APP_DIR).join("config"));
        assert_eq!(data, base.path().join(APP_DIR).join("data"));
        assert_ne!(config, data);

        std::fs::create_dir(base.path().join(LEGACY_APP_DIR)).unwrap();
        let (config, data) = macos_roots(base.path().to_path_buf());
        assert_eq!(config, base.path().join(LEGACY_APP_DIR));
        assert_eq!(data, base.path().join(LEGACY_APP_DIR));

        std::fs::create_dir(base.path().join(APP_DIR)).unwrap();
        let (config, data) = macos_roots(base.path().to_path_buf());
        assert_eq!(config, base.path().join(APP_DIR).join("config"));
        assert_eq!(data, base.path().join(APP_DIR).join("data"));

        // A renamed pre-0.3 tree keeps its old layout.
        std::fs::write(base.path().join(APP_DIR).join("config.toml"), "").unwrap();
        let (config, data) = macos_roots(base.path().to_path_buf());
        assert_eq!(config, base.path().join(APP_DIR));
        assert_eq!(data, base.path().join(APP_DIR));
    }
}
