//! A history of self-tuning changes: what changed how the harness works,
//! why, and how to undo it.
//!
//! Bonk rule files and installed skills change the agent's behavior without
//! a code change. Every write to one goes through here: the files a change
//! touches are snapshotted before and after (content-addressed blobs under
//! `<data dir>/changes/blobs`), and one line is appended to
//! `<data dir>/changes/ledger.jsonl` with the target, the old and new hash,
//! why, and the result. `tot changes list` shows the history and marks a
//! change stale when its target changed underneath it; `diff` shows what it
//! did; `rollback` restores the old content and records that as a change
//! too.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::paths::Paths;

/// Changes per target whose old and new content stay restorable. Older
/// entries stay in the ledger (list still shows them), but their blobs are
/// pruned, so `diff` and `rollback` on them report the blob as missing.
pub const KEEP_PER_TARGET: usize = 20;

/// What a change is to.
pub const KIND_BONK_RULES: &str = "bonk-rules";
pub const KIND_SKILL: &str = "skill";

/// The ledger and its blobs.
#[derive(Debug, Clone)]
pub struct ChangeLog {
    dir: PathBuf,
}

/// One file or directory a change touched, before and after.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub path: PathBuf,
    /// Combined hash before the change; `None` when it did not exist.
    pub old: Option<String>,
    pub new: Option<String>,
    /// Relative path (empty for a single file) to blob hash.
    #[serde(default)]
    pub old_files: BTreeMap<String, String>,
    #[serde(default)]
    pub new_files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub id: String,
    pub at: String,
    pub kind: String,
    /// What changed, for a person: `rule file`, `skill parser-tips`.
    pub subject: String,
    pub targets: Vec<Target>,
    pub why: String,
    pub result: String,
    /// The change this one rolled back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverts: Option<String>,
}

/// A snapshot taken before a change, completed by [`ChangeLog::record`].
#[derive(Debug, Clone)]
pub struct Pending {
    before: Vec<(PathBuf, Snapshot)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Snapshot {
    files: BTreeMap<String, String>,
    exists: bool,
}

impl Snapshot {
    fn hash(&self) -> Option<String> {
        if !self.exists {
            return None;
        }
        let mut hasher = Sha256::new();
        for (path, blob) in &self.files {
            hasher.update(path.as_bytes());
            hasher.update([0]);
            hasher.update(blob.as_bytes());
            hasher.update([0]);
        }
        Some(hex(&hasher.finalize()))
    }
}

/// A listed change and whether its target still holds what it wrote.
#[derive(Debug, Clone, Serialize)]
pub struct Listed {
    #[serde(flatten)]
    pub change: Change,
    /// The target no longer matches what this change left.
    pub stale: bool,
    /// A later change to the same target replaced it.
    pub superseded: bool,
}

impl ChangeLog {
    pub fn new(paths: &Paths) -> Self {
        Self::at(paths.data_dir.join("changes"))
    }

    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn ledger_path(&self) -> PathBuf {
        self.dir.join("ledger.jsonl")
    }

    fn blob_path(&self, hash: &str) -> PathBuf {
        self.dir.join("blobs").join(hash)
    }

    /// Snapshot `targets` before changing them.
    pub fn begin(&self, targets: &[&Path]) -> Result<Pending, String> {
        let mut before = Vec::new();
        for target in targets {
            before.push((target.to_path_buf(), self.snapshot(target)?));
        }
        Ok(Pending { before })
    }

    /// Snapshot the targets again and append the change. Returns `None` when
    /// nothing changed.
    pub fn record(
        &self,
        pending: Pending,
        kind: &str,
        subject: &str,
        why: &str,
        result: &str,
    ) -> Result<Option<Change>, String> {
        self.record_with(pending, kind, subject, why, result, None)
    }

    fn record_with(
        &self,
        pending: Pending,
        kind: &str,
        subject: &str,
        why: &str,
        result: &str,
        reverts: Option<String>,
    ) -> Result<Option<Change>, String> {
        let mut targets = Vec::new();
        for (path, before) in pending.before {
            let after = self.snapshot(&path)?;
            targets.push(Target {
                old: before.hash(),
                new: after.hash(),
                old_files: before.files,
                new_files: after.files,
                path,
            });
        }
        if targets.iter().all(|target| target.old == target.new) {
            return Ok(None);
        }
        let now = chrono::Utc::now();
        let mut hasher = Sha256::new();
        hasher.update(now.to_rfc3339().as_bytes());
        hasher.update(subject.as_bytes());
        for target in &targets {
            hasher.update(target.new.as_deref().unwrap_or("-").as_bytes());
        }
        let id = format!("ch-{}", &hex(&hasher.finalize())[..10]);
        let change = Change {
            id,
            at: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            kind: kind.to_string(),
            subject: subject.to_string(),
            targets,
            why: why.trim().to_string(),
            result: result.trim().to_string(),
            reverts,
        };
        self.append(&change)?;
        if let Err(error) = self.prune(KEEP_PER_TARGET) {
            tracing::warn!(%error, "change ledger blobs were not pruned");
        }
        Ok(Some(change))
    }

    /// Delete blobs only older changes refer to: for every target, the
    /// latest `keep` changes stay restorable.
    pub fn prune(&self, keep: usize) -> Result<usize, String> {
        let changes = self.load();
        let mut seen: BTreeMap<&Path, usize> = BTreeMap::new();
        let mut referenced: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for change in changes.iter().rev() {
            for target in &change.targets {
                let count = seen.entry(target.path.as_path()).or_insert(0);
                if *count < keep {
                    referenced.extend(target.old_files.values().map(String::as_str));
                    referenced.extend(target.new_files.values().map(String::as_str));
                }
                *count += 1;
            }
        }
        let Ok(entries) = std::fs::read_dir(self.dir.join("blobs")) else {
            return Ok(0);
        };
        let mut removed = 0;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !referenced.contains(name) {
                std::fs::remove_file(entry.path())
                    .map_err(|error| format!("cannot remove blob {name}: {error}"))?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn append(&self, change: &Change) -> Result<(), String> {
        use std::io::Write;
        std::fs::create_dir_all(&self.dir)
            .map_err(|error| format!("cannot create {}: {error}", self.dir.display()))?;
        let line = serde_json::to_string(change)
            .map_err(|error| format!("cannot encode the change: {error}"))?;
        let path = self.ledger_path();
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
        writeln!(file, "{line}")
            .map_err(|error| format!("cannot write {}: {error}", path.display()))
    }

    /// Every recorded change, oldest first. Unreadable lines are skipped.
    pub fn load(&self) -> Vec<Change> {
        let Ok(text) = std::fs::read_to_string(self.ledger_path()) else {
            return Vec::new();
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// Every change, newest first, with stale and superseded marks.
    pub fn list(&self) -> Vec<Listed> {
        let changes = self.load();
        let mut out = Vec::new();
        for (index, change) in changes.iter().enumerate() {
            let superseded = changes[index + 1..].iter().any(|later| {
                later
                    .targets
                    .iter()
                    .any(|target| change.targets.iter().any(|mine| mine.path == target.path))
            });
            let stale = !superseded
                && change.targets.iter().any(|target| {
                    self.snapshot(&target.path)
                        .map(|now| now.hash() != target.new)
                        .unwrap_or(true)
                });
            out.push(Listed {
                change: change.clone(),
                stale,
                superseded,
            });
        }
        out.reverse();
        out
    }

    pub fn get(&self, id: &str) -> Result<Change, String> {
        let changes = self.load();
        let matches: Vec<&Change> = changes
            .iter()
            .filter(|change| change.id == id || change.id.starts_with(id))
            .collect();
        match matches.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(format!(
                "no change {id:?}; `tot changes list` shows recorded changes"
            )),
            _ => Err(format!(
                "{id:?} matches several changes; give more of the id"
            )),
        }
    }

    /// A unified diff of what the change did, file by file.
    pub fn diff(&self, id: &str) -> Result<String, String> {
        let change = self.get(id)?;
        let mut out = format!(
            "{} {} {}: {}\nwhy: {}\nresult: {}\n",
            change.id, change.at, change.kind, change.subject, change.why, change.result
        );
        for target in &change.targets {
            let mut names: Vec<&String> = target
                .old_files
                .keys()
                .chain(target.new_files.keys())
                .collect();
            names.sort();
            names.dedup();
            for name in names {
                let old = target.old_files.get(name);
                let new = target.new_files.get(name);
                if old == new {
                    continue;
                }
                let label = if name.is_empty() {
                    target.path.display().to_string()
                } else {
                    target.path.join(name).display().to_string()
                };
                let old_text = self.blob_text(old)?;
                let new_text = self.blob_text(new)?;
                let diff = similar::TextDiff::from_lines(&old_text, &new_text);
                out.push_str(
                    &diff
                        .unified_diff()
                        .context_radius(3)
                        .header(&format!("a/{label}"), &format!("b/{label}"))
                        .to_string(),
                );
            }
            if self
                .snapshot(&target.path)
                .map(|now| now.hash() != target.new)
                .unwrap_or(true)
            {
                out.push_str(&format!(
                    "note: {} changed since this change; it is stale\n",
                    target.path.display()
                ));
            }
        }
        Ok(out)
    }

    fn blob_text(&self, hash: Option<&String>) -> Result<String, String> {
        match hash {
            None => Ok(String::new()),
            Some(hash) => {
                let bytes = std::fs::read(self.blob_path(hash))
                    .map_err(|error| format!("blob {hash} is missing: {error}"))?;
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            }
        }
    }

    /// Put every target back to what it was before `id`. Refused when a
    /// target changed since the change (it is stale) unless `force`. The
    /// rollback is recorded as its own change.
    pub fn rollback(&self, id: &str, force: bool) -> Result<Change, String> {
        let change = self.get(id)?;
        for target in &change.targets {
            let now = self.snapshot(&target.path)?;
            if now.hash() != target.new && !force {
                return Err(format!(
                    "{} changed since {}; rolling back would discard that. Check `tot changes diff {}` and pass --force to roll back anyway",
                    target.path.display(),
                    change.id,
                    change.id
                ));
            }
        }
        // Every blob must be readable before anything is touched.
        for target in &change.targets {
            for hash in target.old_files.values() {
                if !self.blob_path(hash).is_file() {
                    return Err(format!(
                        "blob {hash} for {} is missing; nothing was rolled back",
                        target.path.display()
                    ));
                }
            }
        }
        let paths: Vec<&Path> = change.targets.iter().map(|t| t.path.as_path()).collect();
        let pending = self.begin(&paths)?;
        for target in &change.targets {
            self.restore(target)?;
        }
        self.record_with(
            pending,
            &change.kind,
            &change.subject,
            &format!("rollback of {}", change.id),
            "rolled back",
            Some(change.id.clone()),
        )?
        .ok_or_else(|| {
            format!(
                "{} already matches its state before {}",
                change.subject, change.id
            )
        })
    }

    fn restore(&self, target: &Target) -> Result<(), String> {
        let path = &target.path;
        let is_file_target = target.old_files.keys().all(String::is_empty)
            && target.new_files.keys().all(String::is_empty);
        if is_file_target {
            match target.old_files.get("") {
                Some(hash) => {
                    let bytes = std::fs::read(self.blob_path(hash))
                        .map_err(|error| format!("cannot read blob {hash}: {error}"))?;
                    write_file(path, &bytes)
                }
                None => match std::fs::remove_file(path) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(format!("cannot remove {}: {error}", path.display())),
                },
            }
        } else {
            if path.exists() {
                std::fs::remove_dir_all(path)
                    .map_err(|error| format!("cannot clear {}: {error}", path.display()))?;
            }
            if target.old.is_none() {
                return Ok(());
            }
            std::fs::create_dir_all(path)
                .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
            for (name, hash) in &target.old_files {
                let bytes = std::fs::read(self.blob_path(hash))
                    .map_err(|error| format!("cannot read blob {hash}: {error}"))?;
                write_file(&path.join(name), &bytes)?;
            }
            Ok(())
        }
    }

    /// Hash and store every file under `target` (or `target` itself).
    fn snapshot(&self, target: &Path) -> Result<Snapshot, String> {
        let meta = match std::fs::symlink_metadata(target) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Snapshot::default());
            }
            Err(error) => return Err(format!("cannot read {}: {error}", target.display())),
        };
        let mut files = BTreeMap::new();
        if meta.is_file() {
            files.insert(String::new(), self.store(target)?);
        } else if meta.is_dir() {
            let mut stack = vec![target.to_path_buf()];
            while let Some(dir) = stack.pop() {
                let entries = std::fs::read_dir(&dir)
                    .map_err(|error| format!("cannot list {}: {error}", dir.display()))?;
                for entry in entries.flatten() {
                    let path = entry.path();
                    let Ok(kind) = entry.file_type() else {
                        continue;
                    };
                    if kind.is_dir() {
                        stack.push(path);
                    } else if kind.is_file() {
                        let relative = path
                            .strip_prefix(target)
                            .unwrap_or(&path)
                            .to_string_lossy()
                            .replace('\\', "/");
                        files.insert(relative, self.store(&path)?);
                    }
                }
            }
        }
        Ok(Snapshot {
            files,
            exists: true,
        })
    }

    fn store(&self, path: &Path) -> Result<String, String> {
        let bytes = std::fs::read(path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        let hash = hex(&Sha256::digest(&bytes));
        let blob = self.blob_path(&hash);
        if !blob.is_file() {
            write_file(&blob, &bytes)?;
        }
        Ok(hash)
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, bytes)
        .and_then(|_| std::fs::rename(&temporary, path))
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `tot changes list` as text.
pub fn render_list(listed: &[Listed]) -> String {
    if listed.is_empty() {
        return "no self-tuning changes recorded\n".into();
    }
    let mut out = String::new();
    for item in listed {
        let change = &item.change;
        let mark = if item.stale {
            " [stale: target changed since]"
        } else if item.superseded {
            " [superseded]"
        } else {
            ""
        };
        out.push_str(&format!(
            "{} {} {} {}{mark}\n  why: {}\n  result: {}\n",
            change.id, change.at, change.kind, change.subject, change.why, change.result
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_change_is_recorded_diffed_and_rolled_back() {
        let dir = tempfile::tempdir().unwrap();
        let log = ChangeLog::at(dir.path().join("changes"));
        let rules = dir.path().join("rules.toml");

        let pending = log.begin(&[rules.as_path()]).unwrap();
        std::fs::write(&rules, "[[rule]]\nid = \"a\"\n").unwrap();
        let first = log
            .record(
                pending,
                KIND_BONK_RULES,
                "rule file",
                "bonk b1",
                "wrote 1 rule",
            )
            .unwrap()
            .unwrap();
        assert_eq!(first.targets[0].old, None);

        let pending = log.begin(&[rules.as_path()]).unwrap();
        std::fs::write(&rules, "[[rule]]\nid = \"a\"\n[[rule]]\nid = \"b\"\n").unwrap();
        let second = log
            .record(
                pending,
                KIND_BONK_RULES,
                "rule file",
                "bonk b2",
                "wrote 1 rule",
            )
            .unwrap()
            .unwrap();

        // Nothing changed: nothing recorded.
        let pending = log.begin(&[rules.as_path()]).unwrap();
        assert!(
            log.record(pending, KIND_BONK_RULES, "x", "y", "z")
                .unwrap()
                .is_none()
        );

        let listed = log.list();
        assert_eq!(listed[0].change.id, second.id);
        assert!(!listed[0].stale && listed[1].superseded);

        let diff = log.diff(&second.id).unwrap();
        assert!(diff.contains("+id = \"b\""), "{diff}");

        // Edited by hand: the change is stale and a rollback needs --force.
        std::fs::write(&rules, "hand edit\n").unwrap();
        assert!(log.list()[0].stale);
        assert!(
            log.rollback(&second.id, false)
                .unwrap_err()
                .contains("--force")
        );
        std::fs::write(&rules, "[[rule]]\nid = \"a\"\n[[rule]]\nid = \"b\"\n").unwrap();

        let rollback = log.rollback(&second.id, false).unwrap();
        assert_eq!(rollback.reverts.as_deref(), Some(second.id.as_str()));
        assert_eq!(
            std::fs::read_to_string(&rules).unwrap(),
            "[[rule]]\nid = \"a\"\n"
        );
        // Rolling back the first removes the file it created.
        let back = log.rollback(&first.id, true).unwrap();
        assert!(!rules.exists());
        assert_eq!(back.targets[0].new, None);
    }

    #[test]
    fn old_blobs_are_pruned_and_recent_ones_kept() {
        let dir = tempfile::tempdir().unwrap();
        let log = ChangeLog::at(dir.path().join("changes"));
        let rules = dir.path().join("rules.toml");
        let mut ids = Vec::new();
        for n in 0..4 {
            let pending = log.begin(&[rules.as_path()]).unwrap();
            std::fs::write(&rules, format!("v{n}\n")).unwrap();
            ids.push(
                log.record(pending, KIND_BONK_RULES, "rule file", "why", "ok")
                    .unwrap()
                    .unwrap()
                    .id,
            );
        }
        let removed = log.prune(2).unwrap();
        assert_eq!(removed, 1, "v0 is only in the oldest changes");
        assert!(log.diff(&ids[3]).is_ok());
        assert!(log.diff(&ids[0]).unwrap_err().contains("missing"));
        assert_eq!(log.load().len(), 4, "entries stay in the ledger");
    }

    #[test]
    fn a_directory_change_restores_every_file() {
        let dir = tempfile::tempdir().unwrap();
        let log = ChangeLog::at(dir.path().join("changes"));
        let skill = dir.path().join("skills").join("tips");
        std::fs::create_dir_all(skill.join("scripts")).unwrap();
        std::fs::write(skill.join("SKILL.md"), "v1\n").unwrap();
        std::fs::write(skill.join("scripts/run.sh"), "echo 1\n").unwrap();

        let pending = log.begin(&[skill.as_path()]).unwrap();
        std::fs::write(skill.join("SKILL.md"), "v2\n").unwrap();
        std::fs::remove_file(skill.join("scripts/run.sh")).unwrap();
        std::fs::write(skill.join("new.md"), "added\n").unwrap();
        let change = log
            .record(pending, KIND_SKILL, "skill tips", "update", "updated")
            .unwrap()
            .unwrap();
        log.rollback(&change.id, false).unwrap();
        assert_eq!(
            std::fs::read_to_string(skill.join("SKILL.md")).unwrap(),
            "v1\n"
        );
        assert_eq!(
            std::fs::read_to_string(skill.join("scripts/run.sh")).unwrap(),
            "echo 1\n"
        );
        assert!(!skill.join("new.md").exists());
    }
}
