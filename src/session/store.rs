//! Append-only JSONL store with an advisory lock.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use fs2::FileExt;

use super::entry::Entry;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("cannot open session store {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("session {} is locked by {holder}", path.display())]
    Busy { path: PathBuf, holder: String },
    #[error("invalid entry on line {line} of {}: {message}", path.display())]
    Malformed {
        path: PathBuf,
        line: usize,
        message: String,
    },
}

pub struct SessionStore {
    path: PathBuf,
    file: File,
    lock_path: PathBuf,
    lock: File,
    recovery_warning: Option<String>,
}

impl std::fmt::Debug for SessionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionStore")
            .field("path", &self.path)
            .field("lock_path", &self.lock_path)
            .finish()
    }
}

impl SessionStore {
    /// Take the session's advisory lock, returning where it lives.
    fn lock(path: &Path) -> Result<(PathBuf, File), StoreError> {
        let io_err = |source| StoreError::Io {
            path: path.to_path_buf(),
            source,
        };
        let lock_path = lock_path_for(path);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(io_err)?;
        acquire(&lock, path, &lock_path)?;
        Ok((lock_path, lock))
    }

    pub fn create(path: &Path) -> Result<Self, StoreError> {
        let io_err = |source| StoreError::Io {
            path: path.to_path_buf(),
            source,
        };
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            crate::platform::fs::create_private_dir(parent).map_err(io_err)?;
        }
        let (lock_path, lock) = Self::lock(path)?;
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        crate::platform::fs::apply_private_mode(&mut options);
        let file = options.open(path).map_err(io_err)?;
        let _ = crate::platform::fs::set_private_file(path);
        Ok(Self {
            path: path.to_path_buf(),
            file,
            lock_path,
            lock,
            recovery_warning: None,
        })
    }

    pub fn open(path: &Path) -> Result<(Self, Vec<Entry>), StoreError> {
        let io_err = |source| StoreError::Io {
            path: path.to_path_buf(),
            source,
        };
        let (lock_path, lock) = Self::lock(path)?;
        // Repair the tail before allowing appends. A write handle without
        // append-only access is needed for truncation on Windows.
        let recovery_warning = {
            let mut repair_file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .map_err(io_err)?;
            recover_tail(&mut repair_file).map_err(io_err)?
        };
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(path)
            .map_err(io_err)?;
        let entries = read_entries(path)?;
        Ok((
            Self {
                path: path.to_path_buf(),
                file,
                lock_path,
                lock,
                recovery_warning,
            },
            entries,
        ))
    }

    pub(crate) fn take_recovery_warning(&mut self) -> Option<String> {
        self.recovery_warning.take()
    }

    pub fn append(&mut self, entry: &Entry) -> Result<(), StoreError> {
        let mut line = serde_json::to_string(entry).expect("entry serializes");
        line.push('\n');
        self.file
            .write_all(line.as_bytes())
            .and_then(|_| self.file.flush())
            .map_err(|source| StoreError::Io {
                path: self.path.clone(),
                source,
            })
    }

    /// Duplicate the open data file (not its advisory lock). The caller can
    /// synchronize this exact file without holding the application mutex.
    pub(super) fn sync_handle(&self) -> std::io::Result<File> {
        self.file.try_clone()
    }

    pub fn sync(&mut self) -> Result<(), StoreError> {
        self.file.sync_data().map_err(|source| StoreError::Io {
            path: self.path.clone(),
            source,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SessionStore {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.lock);
        let _ = &self.lock_path;
    }
}

/// Heal only the unterminated last record, with the caller holding the
/// session lock. Complete earlier records are never rewritten.
fn recover_tail(file: &mut File) -> std::io::Result<Option<String>> {
    let end = file.metadata()?.len();
    if end == 0 {
        return Ok(None);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(None);
    }

    // Find the last complete line with bounded-size backwards reads; normal
    // (newline-terminated) sessions never scan their history here.
    let mut start = end;
    let mut buf = [0u8; 8192];
    while start > 0 {
        let size = start.min(buf.len() as u64) as usize;
        start -= size as u64;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf[..size])?;
        if let Some(index) = buf[..size].iter().rposition(|b| *b == b'\n') {
            start += index as u64 + 1;
            break;
        }
    }
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let complete = std::str::from_utf8(&tail).is_ok_and(|text| {
        let trimmed = text.trim();
        // Preserve intact JSON from an unrecognized/newer record kind too.
        trimmed.is_empty() || serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_ok()
    });
    if complete {
        // A crash may have happened after writing the JSON but before its
        // newline. Keep that record, including trailing whitespace.
        file.write_all(b"\n")?;
        file.sync_data()?;
        Ok(None)
    } else {
        // This also handles a crash halfway through a UTF-8 code point.
        file.set_len(start)?;
        file.sync_data()?;
        Ok(Some(format!(
            "recovered session after an incomplete write: discarded {} bytes of the malformed final record",
            end - start
        )))
    }
}

fn lock_path_for(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    path.with_file_name(name)
}

/// Whether a failed `try_lock_exclusive` means another process holds the
/// lock. Windows reports `ERROR_LOCK_VIOLATION` (33), which does not always
/// map to `WouldBlock`; Unix reports `EWOULDBLOCK`.
fn lock_conflict(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
        || (cfg!(windows) && error.raw_os_error() == Some(33))
}

fn acquire(lock: &File, path: &Path, lock_path: &Path) -> Result<(), StoreError> {
    match lock.try_lock_exclusive() {
        Ok(()) => {
            let holder = format!("pid {}\n", std::process::id());
            let mut file = lock.try_clone().map_err(|source| StoreError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            let _ = file.set_len(0);
            let _ = file.write_all(holder.as_bytes());
            let _ = file.flush();
            let _ = lock_path;
            Ok(())
        }
        Err(source) if lock_conflict(&source) => {
            // Windows can deny reads of the locked bytes. The holder's PID is
            // advisory; refusal to open a second writer does not depend on it.
            let mut holder = String::new();
            if let Ok(mut file) = File::open(lock_path) {
                let _ = file.read_to_string(&mut holder);
            }
            let holder = holder.trim().to_string();
            let holder = if holder.is_empty() {
                "another totality process".to_string()
            } else {
                format!("totality ({holder})")
            };
            Err(StoreError::Busy {
                path: path.to_path_buf(),
                holder,
            })
        }
        Err(source) => Err(StoreError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Parse a session file. A malformed final line is ignored; other malformed
/// lines are skipped with a warning.
pub fn read_entries(path: &Path) -> Result<Vec<Entry>, StoreError> {
    let file = File::open(path).map_err(|source| StoreError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut entries = Vec::new();
    let reader = BufReader::new(file);
    let mut lines = reader.lines().enumerate().peekable();
    while let Some((i, line)) = lines.next() {
        let line = match line {
            Ok(line) => line,
            Err(source) => {
                return Err(StoreError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Entry>(trimmed) {
            Ok(entry) => entries.push(entry),
            Err(err) => {
                let is_last = lines.peek().is_none();
                if is_last {
                    tracing::warn!(line = i + 1, %err, "ignoring malformed final session line");
                } else {
                    tracing::warn!(line = i + 1, %err, "skipping malformed session line");
                }
            }
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::entry::{EntryKind, UserData};
    use chrono::Utc;

    fn entry(seq: u64, parent: Option<&str>, content: &str) -> Entry {
        Entry {
            v: 1,
            seq,
            id: format!("e{seq}"),
            parent: parent.map(str::to_string),
            ts: Utc::now(),
            provenance: None,
            kind: EntryKind::User(UserData {
                attachments: Vec::new(),
                content: content.into(),
            }),
        }
    }

    #[test]
    fn append_open_and_ignore_bad_final_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        {
            let mut store = SessionStore::create(&path).unwrap();
            store.append(&entry(1, None, "hello")).unwrap();
            store.sync().unwrap();
        }
        {
            let mut store = SessionStore::open(&path).unwrap().0;
            store.append(&entry(2, Some("e1"), "world")).unwrap();
        }
        {
            use std::io::Write;
            let mut f = OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{\"truncated\":").unwrap();
        }
        let (_store, entries) = SessionStore::open(&path).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].parent.as_deref(), Some("e1"));
    }

    #[test]
    fn a_broken_tail_is_repaired_under_the_lock_before_two_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut store = SessionStore::create(&path).unwrap();
        store.append(&entry(1, None, "first")).unwrap();
        let good = std::fs::read(&path).unwrap();
        // Force the backwards search across multiple buffers and truncate
        // halfway through a UTF-8 sequence.
        let mut broken = good.clone();
        broken.extend_from_slice(b"{\"content\":\"");
        broken.extend(std::iter::repeat_n(b'x', 16_384));
        broken.extend_from_slice(&[0xc3]);
        std::fs::write(&path, &broken).unwrap();
        assert!(matches!(
            SessionStore::open(&path),
            Err(StoreError::Busy { .. })
        ));
        assert_eq!(std::fs::read(&path).unwrap(), broken);
        drop(store);
        let (mut resumed, entries) = SessionStore::open(&path).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(
            resumed
                .take_recovery_warning()
                .unwrap()
                .contains("malformed final record")
        );
        assert_eq!(std::fs::read(&path).unwrap(), good);
        resumed.append(&entry(2, Some("e1"), "second")).unwrap();
        drop(resumed);
        let (mut resumed, entries) = SessionStore::open(&path).unwrap();
        assert!(resumed.take_recovery_warning().is_none());
        assert_eq!(entries.len(), 2);
        resumed.append(&entry(3, Some("e2"), "third")).unwrap();
        drop(resumed);
        let (_, entries) = SessionStore::open(&path).unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["e1", "e2", "e3"]
        );
    }

    #[test]
    fn valid_json_without_a_newline_is_not_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut store = SessionStore::create(&path).unwrap();
        store.append(&entry(1, None, "first")).unwrap();
        drop(store);
        let mut original = std::fs::read(&path).unwrap();
        assert_eq!(original.pop(), Some(b'\n'));
        std::fs::write(&path, &original).unwrap();
        let (mut store, entries) = SessionStore::open(&path).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(store.take_recovery_warning().is_none());
        let restored = std::fs::read(&path).unwrap();
        assert_eq!(restored, [original.as_slice(), b"\n"].concat());
        store.append(&entry(2, Some("e1"), "second")).unwrap();
        drop(store);
        assert_eq!(SessionStore::open(&path).unwrap().1.len(), 2);
    }

    #[test]
    fn a_complete_but_unrecognized_record_is_not_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let record = b"{\"v\":2,\"kind\":\"future-format\"}";
        std::fs::write(&path, record).unwrap();
        let (mut store, entries) = SessionStore::open(&path).unwrap();
        assert!(entries.is_empty());
        assert!(store.take_recovery_warning().is_none());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            [record.as_slice(), b"\n"].concat()
        );
    }

    #[test]
    fn second_writer_is_refused_with_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let _first = SessionStore::create(&path).unwrap();
        let err = SessionStore::open(&path).unwrap_err();
        let StoreError::Busy {
            path: locked,
            holder,
        } = err
        else {
            panic!("expected a busy session, got {err}");
        };
        assert_eq!(locked, path);
        let expected = format!("totality (pid {})", std::process::id());
        if cfg!(windows) {
            assert!(
                holder == expected || holder == "another totality process",
                "{holder}"
            );
        } else {
            assert_eq!(holder, expected);
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_session_file_and_its_lock_get_a_private_dacl() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("sessions");
        let path = nested.join("s.jsonl");
        let _store = SessionStore::create(&path).unwrap();
        crate::platform::testkit::assert_private(&nested, true);
        crate::platform::testkit::assert_private(&path, false);
        crate::platform::testkit::assert_private(&lock_path_for(&path), false);
    }

    #[test]
    fn create_does_not_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let first = SessionStore::create(&path).unwrap();
        drop(first);
        let err = SessionStore::create(&path).unwrap_err();
        assert!(matches!(err, StoreError::Io { .. }));
    }

    #[test]
    fn streaming_reader_preserves_entries_around_malformed_and_blank_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let before = entry(1, None, "first");
        let after = entry(2, Some("e1"), "second");
        let jsonl = format!(
            "{}\nnot json\n\n{}\n{{\"truncated\":",
            serde_json::to_string(&before).unwrap(),
            serde_json::to_string(&after).unwrap()
        );
        std::fs::write(&path, jsonl).unwrap();
        let read = read_entries(&path).unwrap();
        assert_eq!(
            read.iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["e1", "e2"]
        );
        std::fs::write(&path, b"\xff\n").unwrap();
        assert!(matches!(read_entries(&path), Err(StoreError::Io { .. })));
    }
}
