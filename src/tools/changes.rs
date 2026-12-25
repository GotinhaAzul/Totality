//! Files a `bash` command changed, found by looking at the workspace before
//! and after it ran.
//!
//! The verify gate, the review nudge, and undo all key on `fs-change`
//! session entries. `edit`, `patch`, and `write` record one for every file
//! they touch, and `bash` records one for each file a destructive command
//! names (see [`crate::tools::undo::bash_snapshots`]). A `python` script, a
//! code generator, or `git checkout -- file` names nothing the harness can
//! parse, so without this the run would look as if no file changed and the
//! gates would never fire.
//!
//! In a git repository the capture is `git status` plus the size and mtime
//! of every listed path; a path that was clean before and dirty after, dirty
//! before and different after, or moved by a HEAD change counts. Elsewhere
//! it is a bounded walk of sizes and mtimes. Nothing is read or hashed until
//! a path is known to have changed.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Paths compared outside a repository, and changes reported per command.
const MAX_WALK_ENTRIES: usize = 5_000;
pub(crate) const MAX_OBSERVED: usize = 200;

/// Directories that hold build output, dependencies, or harness state.
const SKIPPED_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".harness",
    "target",
    "node_modules",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
    ".next",
    ".cache",
    "vendor",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".gradle",
    ".turbo",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stat {
    len: u64,
    mtime: Option<SystemTime>,
    exists: bool,
}

impl Stat {
    fn of(path: &Path) -> Self {
        match std::fs::symlink_metadata(path) {
            Ok(meta) => Self {
                len: meta.len(),
                mtime: meta.modified().ok(),
                exists: true,
            },
            Err(_) => Self {
                len: 0,
                mtime: None,
                exists: false,
            },
        }
    }
}

/// Whether git has the path in HEAD, as far as one status line tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum New {
    No,
    Untracked,
    /// Added to the index and not in HEAD.
    Staged,
}

/// A cheap, bounded inventory used only to prove that a path was absent.
/// Git status omits ignored and clean paths, and a new inode is not proof of
/// a new path: a generator may replace an existing file by rename. Remember
/// directory entries even when ignored, but never infer absence in an unread,
/// skipped or partially scanned directory. No file contents are read.
#[derive(Debug)]
struct PriorPaths {
    present: BTreeSet<PathBuf>,
    complete: BTreeSet<PathBuf>,
}

impl PriorPaths {
    fn key(path: &Path) -> PathBuf {
        #[cfg(windows)]
        {
            PathBuf::from(crate::platform::fs::canonical_key(path))
        }
        #[cfg(not(windows))]
        {
            path.to_path_buf()
        }
    }

    fn capture(root: &Path) -> Self {
        Self::capture_bounded(root, MAX_WALK_ENTRIES)
    }

    fn capture_bounded(root: &Path, budget: usize) -> Self {
        let mut result = Self {
            present: BTreeSet::new(),
            complete: BTreeSet::new(),
        };
        let mut dirs = VecDeque::from([root.to_path_buf()]);
        let mut seen = 0;
        'walk: while let Some(dir) = dirs.pop_front() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut complete = true;
            for entry in entries {
                let Ok(entry) = entry else {
                    complete = false;
                    continue;
                };
                if seen >= budget {
                    break 'walk;
                }
                seen += 1;
                result.present.insert(Self::key(&entry.path()));
                if entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && !SKIPPED_DIRS.contains(&entry.file_name().to_string_lossy().as_ref())
                {
                    dirs.push_back(entry.path());
                }
            }
            if complete {
                result.complete.insert(Self::key(&dir));
            }
        }
        result
    }

    fn absent(&self, path: &Path) -> bool {
        // A new directory, too, may be proof of absence for a nested file.
        // An existing symlink or skipped directory stops the walk: its
        // contents were never enumerated.
        let mut current = Self::key(path);
        loop {
            if self.present.contains(&current) {
                return false;
            }
            let Some(parent) = current.parent() else {
                return false;
            };
            if self.complete.contains(parent) {
                return true;
            }
            if !current.pop() {
                return false;
            }
        }
    }
}

/// One file a command changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Observed {
    pub path: PathBuf,
    /// The file did not exist before the command.
    pub created: bool,
    /// The file no longer exists.
    pub removed: bool,
}

#[derive(Debug)]
enum Mode {
    /// Listed paths keyed by absolute path, plus HEAD.
    Git {
        top: PathBuf,
        head: Option<String>,
        listed: BTreeMap<PathBuf, (Stat, New)>,
    },
    Walk {
        files: BTreeMap<PathBuf, Stat>,
    },
}

/// The workspace as it was before a command ran.
#[derive(Debug)]
pub(crate) struct WorkspaceWatch {
    root: PathBuf,
    started: SystemTime,
    mode: Mode,
    prior: PriorPaths,
}

impl WorkspaceWatch {
    /// Capture `root`. `None` when it cannot be read.
    pub fn capture(root: &Path) -> Option<Self> {
        let started = SystemTime::now();
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let root = root.as_path();
        // Asking for the work-tree root and HEAD together replaces the
        // is_repo, top-level and HEAD calls. A fresh repository reports only
        // the top-level path with exit 1; its unborn HEAD is still None.
        let repo = crate::tools::git::git(
            root,
            &[
                "rev-parse",
                "--show-toplevel",
                "--verify",
                "--quiet",
                "HEAD",
            ],
        );
        let mut lines = repo.stdout.lines();
        let mode = if let Some(top) = lines.next().filter(|line| !line.is_empty()) {
            // Git reports a regular path, while the canonical workspace
            // uses a verbatim prefix on Windows. Compare like with like.
            let top = std::fs::canonicalize(top).ok()?;
            let head = repo.ok.then(|| lines.next().map(str::to_string)).flatten();
            Mode::Git {
                head,
                listed: git_listed(root, &top)?,
                top,
            }
        } else if root.is_dir() {
            Mode::Walk { files: walk(root) }
        } else {
            return None;
        };
        Some(Self {
            root: root.to_path_buf(),
            started,
            mode,
            prior: PriorPaths::capture(root),
        })
    }

    /// Files that changed since the capture, sorted, at most [`MAX_OBSERVED`].
    pub fn changes(&self) -> Vec<Observed> {
        let mut out: BTreeMap<PathBuf, Observed> = BTreeMap::new();
        match &self.mode {
            Mode::Git {
                top,
                head: before_head,
                listed,
            } => {
                let Some(now) = git_listed(&self.root, top) else {
                    return Vec::new();
                };
                for (path, (after, new)) in &now {
                    match listed.get(path) {
                        Some((before, _)) if before == after => {}
                        Some((before, _)) => note(
                            &mut out,
                            path,
                            !before.exists && after.exists && self.prior.absent(path),
                            !after.exists,
                        ),
                        // Clean before, listed now: changed on disk, unless
                        // only the index moved (`git add` of an untouched
                        // file cannot happen: a clean file is not listed).
                        None => {
                            let created = !matches!(new, New::No) && self.prior.absent(path);
                            note(&mut out, path, created, !after.exists);
                        }
                    }
                }
                for (path, (before, _)) in listed {
                    if now.contains_key(path) {
                        continue;
                    }
                    // Listed before, clean now. A commit or `git add`
                    // leaves the file as it was; a checkout or stash
                    // rewrites it.
                    let after = Stat::of(path);
                    if &after != before {
                        note(
                            &mut out,
                            path,
                            !before.exists && after.exists,
                            !after.exists,
                        );
                    }
                }
                // A HEAD move (checkout, reset, pull) rewrites clean files
                // that neither listing shows. Only ones written during the
                // command count: `reset --soft` moves HEAD and leaves files.
                let after_head = head(&self.root);
                if let (Some(before), Some(after)) = (before_head, &after_head)
                    && before != after
                {
                    let diff = crate::tools::git::git(
                        &self.root,
                        &["diff", "--name-only", "-z", before, after, "--", "."],
                    );
                    if diff.ok {
                        for name in diff.stdout.split('\0').filter(|name| !name.is_empty()) {
                            let path = top.join(name);
                            if listed.contains_key(&path) || out.contains_key(&path) {
                                continue;
                            }
                            let after = Stat::of(&path);
                            if !after.exists || after.mtime.is_some_and(|time| time >= self.started)
                            {
                                note(&mut out, &path, false, !after.exists);
                            }
                        }
                    }
                }
            }
            Mode::Walk { files } => {
                let now = walk(&self.root);
                for (path, after) in &now {
                    match files.get(path) {
                        Some(before) if before == after => {}
                        Some(_) => note(&mut out, path, false, false),
                        None => note(&mut out, path, self.prior.absent(path), false),
                    }
                }
                // A walk capped at its bound cannot tell a deleted file from
                // one past the bound, so only a file that is really gone counts.
                for path in files.keys() {
                    if !now.contains_key(path) && !path.exists() {
                        note(&mut out, path, false, true);
                    }
                }
            }
        }
        out.into_values()
            .filter(|observed| !skipped(&self.root, &observed.path))
            .take(MAX_OBSERVED)
            .collect()
    }
}

fn note(out: &mut BTreeMap<PathBuf, Observed>, path: &Path, created: bool, removed: bool) {
    out.entry(path.to_path_buf()).or_insert(Observed {
        path: path.to_path_buf(),
        created: created && !removed,
        removed,
    });
}

fn skipped(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        // Outside the session directory.
        return true;
    };
    relative
        .components()
        .any(|component| SKIPPED_DIRS.contains(&component.as_os_str().to_string_lossy().as_ref()))
}

fn head(root: &Path) -> Option<String> {
    let run = crate::tools::git::git(root, &["rev-parse", "--verify", "--quiet", "HEAD"]);
    let line = run.stdout.trim();
    (run.ok && !line.is_empty()).then(|| line.to_string())
}

/// Paths `git status` lists under `root`, with their stat and whether they
/// are new. Porcelain paths are relative to the repository top level.
fn git_listed(root: &Path, top: &Path) -> Option<BTreeMap<PathBuf, (Stat, New)>> {
    let status = crate::tools::git::git(
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--",
            ".",
        ],
    );
    if !status.ok {
        return None;
    }
    let mut listed = BTreeMap::new();
    let mut entries = status.stdout.split('\0').filter(|entry| !entry.is_empty());
    while let Some(entry) = entries.next() {
        if entry.len() <= 3 {
            continue;
        }
        let code = &entry[..2];
        let path = top.join(&entry[3..]);
        let new = match code {
            "??" => New::Untracked,
            "A " | "AM" => New::Staged,
            _ => New::No,
        };
        listed.insert(path.clone(), (Stat::of(&path), new));
        if code.contains('R') || code.contains('C') {
            // The source path of a rename or copy follows.
            if let Some(source) = entries.next() {
                let source = top.join(source);
                listed.insert(source.clone(), (Stat::of(&source), New::No));
            }
        }
    }
    Some(listed)
}

/// Sizes and mtimes of the files under `root`, bounded, honouring
/// `.gitignore` and skipping build output.
fn walk(root: &Path) -> BTreeMap<PathBuf, Stat> {
    let mut builder = ignore::WalkBuilder::new(root);
    // Hidden paths are skipped like the progress fingerprint skips them:
    // outside a repository they are mostly tool state, not source.
    builder
        .hidden(true)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .parents(false)
        .follow_links(false)
        // A fixed order keeps the bound picking the same files both times.
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|entry| {
            !SKIPPED_DIRS.contains(&entry.file_name().to_string_lossy().as_ref())
        });
    let mut files = BTreeMap::new();
    for entry in builder.build().flatten() {
        if files.len() >= MAX_WALK_ENTRIES {
            break;
        }
        if entry.file_type().is_some_and(|kind| kind.is_file()) {
            files.insert(entry.path().to_path_buf(), Stat::of(entry.path()));
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    macro_rules! require_git {
        () => {
            if !crate::platform::testkit::git_available() {
                eprintln!("SKIP: git is not installed");
                return;
            }
        };
    }

    fn git(dir: &Path, args: &[&str]) {
        let run = crate::tools::git::git(dir, args);
        assert!(run.ok, "git {args:?}: {}", run.stderr);
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.email", "t@example.invalid"]);
        git(dir.path(), &["config", "user.name", "t"]);
        std::fs::write(dir.path().join("a.rs"), "one\n").unwrap();
        std::fs::write(dir.path().join("b.rs"), "two\n").unwrap();
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-qm", "init"]);
        dir
    }

    fn names(dir: &Path, changes: &[Observed]) -> Vec<(String, bool, bool)> {
        changes
            .iter()
            .map(|change| {
                (
                    change.path.strip_prefix(dir).unwrap().display().to_string(),
                    change.created,
                    change.removed,
                )
            })
            .collect()
    }

    #[test]
    fn a_repository_reports_edits_creations_and_deletions() {
        require_git!();
        let dir = repo();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let watch = WorkspaceWatch::capture(&root).unwrap();
        std::fs::write(root.join("a.rs"), "edited\n").unwrap();
        std::fs::write(root.join("new.rs"), "x\n").unwrap();
        std::fs::remove_file(root.join("b.rs")).unwrap();
        std::fs::create_dir_all(root.join("target")).unwrap();
        std::fs::write(root.join("target/out"), "x").unwrap();
        assert_eq!(
            names(&root, &watch.changes()),
            [
                ("a.rs".into(), false, false),
                ("b.rs".into(), false, true),
                ("new.rs".into(), true, false),
            ]
        );
    }

    #[test]
    fn a_commit_is_not_a_change_but_a_checkout_is() {
        require_git!();
        let dir = repo();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(root.join("a.rs"), "edited\n").unwrap();
        let watch = WorkspaceWatch::capture(&root).unwrap();
        git(&root, &["commit", "-qam", "edit"]);
        assert!(watch.changes().is_empty(), "{:?}", watch.changes());

        std::fs::write(root.join("b.rs"), "dirty\n").unwrap();
        let watch = WorkspaceWatch::capture(&root).unwrap();
        // Make sure the restored file gets a different mtime from the edit.
        std::thread::sleep(std::time::Duration::from_millis(20));
        git(&root, &["checkout", "--", "b.rs"]);
        assert_eq!(
            names(&root, &watch.changes()),
            [("b.rs".into(), false, false)]
        );
    }

    #[test]
    fn a_reset_that_rewrites_files_reports_them() {
        require_git!();
        let dir = repo();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(root.join("a.rs"), "second\n").unwrap();
        git(&root, &["commit", "-qam", "second"]);
        let watch = WorkspaceWatch::capture(&root).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        git(&root, &["reset", "-q", "--hard", "HEAD~1"]);
        assert_eq!(
            names(&root, &watch.changes()),
            [("a.rs".into(), false, false)]
        );
    }

    #[test]
    fn a_plain_directory_is_walked() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        std::fs::write(root.join("gone.txt"), "x\n").unwrap();
        let watch = WorkspaceWatch::capture(&root).unwrap();
        std::fs::write(root.join("a.txt"), "one more\n").unwrap();
        std::fs::write(root.join("b.txt"), "new\n").unwrap();
        std::fs::remove_file(root.join("gone.txt")).unwrap();
        assert_eq!(
            names(&root, &watch.changes()),
            [
                ("a.txt".into(), false, false),
                ("b.txt".into(), true, false),
                ("gone.txt".into(), false, true),
            ]
        );
    }

    #[test]
    fn a_staged_new_file_is_created_but_a_force_added_old_one_is_not() {
        require_git!();
        let dir = repo();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(root.join("old.log"), "kept\n").unwrap();
        git(&root, &["add", ".gitignore"]);
        git(&root, &["commit", "-qm", "ignore"]);
        let watch = WorkspaceWatch::capture(&root).unwrap();
        std::fs::write(root.join("new.rs"), "x\n").unwrap();
        git(&root, &["add", "new.rs"]);
        git(&root, &["add", "-f", "old.log"]);
        assert_eq!(
            names(&root, &watch.changes()),
            [
                ("new.rs".into(), true, false),
                ("old.log".into(), false, false),
            ]
        );
    }
    #[test]
    fn replacing_an_ignored_file_does_not_make_it_new() {
        require_git!();
        let dir = repo();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(root.join("old.log"), "kept\n").unwrap();
        git(&root, &["add", ".gitignore"]);
        git(&root, &["commit", "-qm", "ignore"]);
        let watch = WorkspaceWatch::capture(&root).unwrap();
        std::fs::write(root.join("replacement"), "kept\n").unwrap();
        crate::platform::fs::atomic_replace(&root.join("replacement"), &root.join("old.log"))
            .unwrap();
        git(&root, &["add", "-f", "old.log"]);
        assert_eq!(
            names(&root, &watch.changes()),
            [("old.log".into(), false, false)]
        );
    }

    #[test]
    fn absence_requires_a_complete_directory_listing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("target")).unwrap();
        std::fs::write(root.join("present.txt"), "x").unwrap();
        let complete = PriorPaths::capture(root);
        assert!(complete.absent(&root.join("new/file.txt")));
        assert!(!complete.absent(&root.join("present.txt")));
        assert!(!complete.absent(&root.join("target/maybe.txt")));
        let partial = PriorPaths::capture_bounded(root, 1);
        assert!(!partial.absent(&root.join("unseen.txt")));
    }

    #[test]
    fn an_unborn_worktree_still_uses_git_status_and_reports_new_files() {
        require_git!();
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        git(&root, &["init", "-q"]);
        std::fs::write(root.join(".hidden"), "old").unwrap();
        let watch = WorkspaceWatch::capture(&root).unwrap();
        assert!(matches!(&watch.mode, Mode::Git { head: None, .. }));
        std::fs::write(root.join(".hidden"), "changed").unwrap();
        assert_eq!(
            names(&root, &watch.changes()),
            [(".hidden".into(), false, false)]
        );
    }
}
