//! The harness's small JSON caches: one file per store under the data
//! directory, written through a temporary file so a crash never leaves a
//! half-written store.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::paths::Paths;

/// `paths.data_dir/<file>`.
pub fn path_in_data_dir(paths: &Paths, file: &str) -> PathBuf {
    paths.data_dir.join(file)
}

/// The key a per-project store uses: the canonical path of `cwd`.
pub fn project_key(cwd: &Path) -> String {
    cwd.canonicalize()
        .unwrap_or_else(|_| cwd.to_path_buf())
        .display()
        .to_string()
}

/// Read `path` as JSON, or the default when it is missing or unreadable.
pub fn load_or_default<T: Default + DeserializeOwned>(path: &Path) -> T {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Write `value` as pretty JSON to `path`, creating parent directories and
/// replacing the file through a temporary.
pub fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path)
}
