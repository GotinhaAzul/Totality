//! Git status for the TUI header.
//!
//! The status is refreshed immediately on request and with bounded idle
//! backoff by [`watch`]. Blocking git calls never run on the UI loop.

use std::path::{Path, PathBuf};
use std::process::Command;

use tokio::sync::mpsc::UnboundedSender;

/// What the header needs to know about the working tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitStatus {
    /// Inside a work tree (a repository with a readable HEAD).
    pub in_repo: bool,
    /// Current branch name. `None` when detached or outside a repository.
    pub branch: Option<String>,
    /// HEAD is detached.
    pub detached: bool,
    /// Tracked or untracked changes exist.
    pub dirty: bool,
}

impl GitStatus {
    /// Short label for the header: `(main*)`, `(detached)`, or `no git`.
    pub fn label(&self) -> String {
        if !self.in_repo {
            return "no git".to_string();
        }
        if self.detached {
            return "(detached)".to_string();
        }
        let branch = self.branch.as_deref().unwrap_or("?");
        let marker = if self.dirty { "*" } else { "" };
        format!("({branch}{marker})")
    }

    /// A status that means "not inside a repository".
    pub fn none() -> Self {
        Self::default()
    }
}

fn git_output(cwd: &Path, args: &[&str]) -> Option<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()
}

/// Read the git status. Never fails: outside a repository, or when `git` is
/// missing, the result is a plain "no git" status.
pub fn status(cwd: &Path) -> GitStatus {
    let Some(output) = git_output(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]) else {
        return GitStatus::none();
    };
    if !output.status.success() {
        return GitStatus::none();
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if branch.is_empty() {
        return GitStatus::none();
    }
    let detached = branch == "HEAD";
    let dirty = git_output(cwd, &["status", "--porcelain"])
        .filter(|out| out.status.success())
        .map(|out| !String::from_utf8_lossy(&out.stdout).trim().is_empty())
        .unwrap_or(false);
    GitStatus {
        in_repo: true,
        branch: if detached { None } else { Some(branch) },
        detached,
        dirty,
    }
}

/// Allow an external change to stay invisible for at most this idle interval.
const MIN_POLL: std::time::Duration = std::time::Duration::from_secs(2);
const MAX_POLL: std::time::Duration = std::time::Duration::from_secs(30);

fn next_poll_delay(
    previous: std::time::Duration,
    changed: bool,
    cost: std::time::Duration,
) -> std::time::Duration {
    let delay = if changed {
        MIN_POLL
    } else {
        previous.saturating_mul(2)
    };
    // Keep costly repositories from polling at a high duty cycle, even
    // if an external writer is changing them frequently.
    delay
        .max(cost.saturating_mul(100))
        .clamp(MIN_POLL, MAX_POLL)
}

/// Refresh the status now, after a turn/write notification, and with idle
/// backoff between changes. Requests coalesce while a refresh is in flight.
pub async fn watch(
    cwd: PathBuf,
    tx: UnboundedSender<GitStatus>,
    refresh: std::sync::Arc<tokio::sync::Notify>,
) {
    let mut previous = None;
    let mut delay = MIN_POLL;
    loop {
        let start = std::time::Instant::now();
        let dir = cwd.clone();
        let next = tokio::task::spawn_blocking(move || status(&dir))
            .await
            .unwrap_or_default();
        let changed = previous.as_ref() != Some(&next);
        if changed {
            if tx.send(next.clone()).is_err() {
                break;
            }
            previous = Some(next);
        }
        delay = next_poll_delay(delay, changed, start.elapsed());
        tokio::select! {
            _ = tx.closed() => break,
            _ = refresh.notified() => { delay = MIN_POLL; }
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_cover_repo_detached_and_plain() {
        assert_eq!(GitStatus::none().label(), "no git");
        assert_eq!(
            GitStatus {
                in_repo: true,
                branch: Some("main".into()),
                detached: false,
                dirty: true,
            }
            .label(),
            "(main*)"
        );
        assert_eq!(
            GitStatus {
                in_repo: true,
                branch: Some("main".into()),
                detached: false,
                dirty: false,
            }
            .label(),
            "(main)"
        );
        assert_eq!(
            GitStatus {
                in_repo: true,
                branch: None,
                detached: true,
                dirty: false,
            }
            .label(),
            "(detached)"
        );
    }

    #[test]
    fn outside_a_repository_reports_no_git() {
        let dir = tempfile::tempdir().unwrap();
        // A fresh temporary directory is not inside a work tree.
        assert_eq!(status(dir.path()), GitStatus::none());
    }

    #[test]
    fn idle_polling_backs_off_and_recovers_on_change() {
        let cheap = std::time::Duration::from_millis(5);
        let expensive = std::time::Duration::from_millis(200);
        assert_eq!(next_poll_delay(MIN_POLL, true, cheap), MIN_POLL);
        assert_eq!(next_poll_delay(MIN_POLL, false, cheap).as_secs(), 4);
        assert_eq!(next_poll_delay(MAX_POLL, false, cheap), MAX_POLL);
        assert_eq!(next_poll_delay(MAX_POLL, true, cheap), MIN_POLL);
        assert_eq!(next_poll_delay(MIN_POLL, true, expensive).as_secs(), 20);
    }
}
