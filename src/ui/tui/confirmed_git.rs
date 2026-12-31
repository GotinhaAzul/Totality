//! An explicit /commit or /pr confirmation is single-use. The input loop
//! must stay live even while a hook, push, or gh command is stalled.
use super::*;
use crate::tools::{git, pr};
use std::sync::atomic::{AtomicU8, Ordering};

const CHECKING: u8 = 0;
const CANCELLED: u8 = 1;
const CLAIMED: u8 = 2;

pub(super) struct Job {
    action: &'static str,
    phase: Arc<AtomicU8>,
}

impl Job {
    fn cancel(&self) -> bool {
        self.phase
            .compare_exchange(CHECKING, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(super) struct Completion {
    phase: Arc<AtomicU8>,
    result: Result<String, String>,
}

/// The compare-and-swap is the cancellation/dispatch boundary. The retained
/// leaf also rejects replacing a preview with identical text (ABA).
fn claim_preview(
    session: &mut crate::session::Session,
    action: &str,
    leaf: Option<&str>,
    open: &serde_json::Map<String, serde_json::Value>,
    ticket: &AtomicU8,
) -> Result<Option<String>, String> {
    if session.active_leaf_id().as_deref() != leaf
        || git::pending(session, action).as_ref() != Some(open)
    {
        return Err("preview changed; nothing was dispatched".into());
    }
    ticket
        .compare_exchange(CHECKING, CLAIMED, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| "confirmation cancelled; nothing was dispatched")?;
    // gh can succeed remotely and still return an error. Never retry such
    // a result on the same approval, even after restarting a saved session.
    git::resolve(session, action, "dispatched").map_err(|e| e.to_string())?;
    Ok(session.active_leaf_id())
}

impl App {
    pub(super) fn start_confirmed_git(&mut self, action: &'static str) {
        if self.jobs.switching.is_some()
            || self.turn.turn_active
            || self.talk_media.busy_for_switch()
        {
            self.set_notice(
                "finish the active operation before confirming",
                Role::Warning,
            );
            return;
        }
        let Some(runtime) = &self.runtime else {
            self.set_notice("not connected", Role::Warning);
            return;
        };
        let session = runtime.session.clone();
        let cwd = runtime.core.paths.cwd.clone();
        // Capture the exact leaf and preview the user confirmed before yielding.
        let (leaf, open) = match session.try_lock() {
            Ok(s) => (s.active_leaf_id(), git::pending(&s, action)),
            Err(_) => {
                self.set_notice("session busy; confirmation not started", Role::Warning);
                return;
            }
        };
        let Some(open) = open else {
            self.set_notice(
                if action == "commit" {
                    "no commit is waiting for approval; run /commit to draft one"
                } else {
                    "no pull request action is waiting for approval"
                },
                Role::Warning,
            );
            return;
        };
        let phase = Arc::new(AtomicU8::new(CHECKING));
        self.jobs.confirmed_git = Some(Job {
            action,
            phase: phase.clone(),
        });
        self.jobs.switching = Some(Switch::Git(action));
        self.set_notice(
            format!("/{action}: checking approved preview…"),
            Role::Muted,
        );
        let tx = self.jobs.bg_tx.clone();
        let subject_max = self.config.git.subject_max;
        tokio::spawn(async move {
            let ticket = phase.clone();
            let result = tokio::task::spawn_blocking(move || {
                let mut claimed_leaf = None;
                let claim = || {
                    let mut s = session.lock().map_err(|_| "session lock unavailable")?;
                    claimed_leaf = claim_preview(&mut s, action, leaf.as_deref(), &open, &ticket)?;
                    // Clone this exact file under lock, then release the UI's
                    // mutex before the potentially slow durability barrier.
                    let file = s.sync_handle().map_err(|e| e.to_string())?;
                    drop(s);
                    if let Some(file) = file { file.sync_data().map_err(|e| e.to_string())?; }
                    Ok(())
                };
                let (text, undo, outcome) = if action == "commit" {
                    let commit = git::commit_approved_payload(&cwd, &open, subject_max, claim)?;
                    (commit.transcript, Some(commit.entry), "committed")
                } else {
                    (pr::execute_approved(&cwd, &open, claim)?, None, "done")
                };
                let mut s = session.lock().map_err(|_| "action succeeded, but could not record its outcome")?;
                if s.active_leaf_id() != claimed_leaf {
                    return Err("action succeeded, but the session branch changed; its receipt was not recorded".into());
                }
                git::resolve(&mut s, action, outcome).map_err(|e| format!("action succeeded, but could not save its receipt: {e}"))?;
                if let Some(entry) = undo {
                    git::record_committed(&mut s, entry).map_err(|e| format!("committed, but could not record undo: {e}"))?;
                }
                let file = s.sync_handle().map_err(|e| format!("action succeeded, but could not duplicate its receipt file: {e}"))?;
                drop(s);
                if let Some(file) = file { file.sync_data().map_err(|e| format!("action succeeded, but could not sync its receipt: {e}"))?; }
                Ok(text)
            })
            .await
            .unwrap_or_else(|e| Err(format!("confirmation worker failed: {e}")));
            let _ = tx.send(BgEvent::ConfirmedGit(Completion { phase, result }));
        });
    }

    pub(super) fn finish_confirmed_git(&mut self, completion: Completion) {
        let Some(job) = &self.jobs.confirmed_git else {
            return;
        };
        if !Arc::ptr_eq(&job.phase, &completion.phase) {
            return;
        }
        let action = job.action;
        let claimed = job.phase.load(Ordering::Acquire) == CLAIMED;
        self.jobs.confirmed_git = None;
        self.jobs.switching = None;
        match completion.result {
            Ok(text) => {
                self.transcript.push_note(action, text, false);
                self.set_notice(
                    if action == "commit" {
                        "committed"
                    } else {
                        "pull request action done"
                    },
                    Role::Success,
                );
            }
            Err(error) => {
                let error = if claimed {
                    format!(
                        "{error}\nCheck the actual outcome before creating a new preview; this confirmation will not be retried."
                    )
                } else {
                    error
                };
                self.transcript.push_note(action, error.clone(), true);
                self.set_notice(error, Role::Error);
            }
        }
        self.refresh_synced_session_blocks();
    }

    pub(super) fn git_cancel_matches(&self, text: &str) -> bool {
        let mut parts = text
            .trim_start()
            .strip_prefix('/')
            .unwrap_or("")
            .split_whitespace();
        self.jobs.confirmed_git.as_ref().is_some_and(|job| {
            parts.next() == Some(job.action)
                && parts.next() == Some("cancel")
                && parts.next().is_none()
        })
    }

    pub(super) async fn cancel_git_command(&mut self, name: &str, rest: &str) -> bool {
        if !self
            .jobs
            .confirmed_git
            .as_ref()
            .is_some_and(|job| job.action == name && rest == "cancel")
        {
            return false;
        }
        self.interrupt_confirmed_git();
        if self.jobs.confirmed_git.is_none() {
            if name == "commit" {
                self.command_commit("cancel").await;
            } else {
                self.command_pr("cancel").await;
            }
        }
        true
    }

    pub(super) fn interrupt_confirmed_git(&mut self) -> bool {
        let Some(job) = &self.jobs.confirmed_git else {
            return false;
        };
        if job.cancel() {
            self.jobs.confirmed_git = None;
            self.jobs.switching = None;
            self.set_notice("confirmation stopped; preview kept", Role::Muted);
        } else {
            self.set_notice(
                "already dispatching the approved action; wait for its result",
                Role::Warning,
            );
        }
        true
    }

    pub(super) fn request_git_safe_quit(&mut self) {
        self.interrupt_confirmed_git();
        if self.jobs.confirmed_git.is_none() {
            self.quit = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{CustomData, EntryKind};
    use serde_json::json;

    #[test]
    fn stale_identical_replacement_and_cancelled_claim_leave_current_preview_untouched() {
        let root = tempfile::tempdir().unwrap();
        let mut session = crate::context::test_session(root.path(), "http://example.invalid");
        let payload = json!({"action":"pr","op":"comment","body":"fixture"})
            .as_object()
            .unwrap()
            .clone();
        let pending = || {
            EntryKind::Custom(CustomData {
                kind: git::PENDING_KIND.into(),
                payload: payload.clone(),
            })
        };
        session.append(pending()).unwrap();
        let previous = session.active_leaf_id();
        git::resolve(&mut session, "pr", "cancelled").unwrap();
        session.append(pending()).unwrap();
        let current = session.active_leaf_id();
        let phase = Arc::new(AtomicU8::new(CHECKING));
        assert!(
            claim_preview(&mut session, "pr", previous.as_deref(), &payload, &phase)
                .unwrap_err()
                .contains("changed")
        );
        assert_eq!(phase.load(Ordering::Acquire), CHECKING);
        drop(Job {
            action: "pr",
            phase: phase.clone(),
        }); // closing the UI invalidates a checker
        assert!(
            claim_preview(&mut session, "pr", current.as_deref(), &payload, &phase)
                .unwrap_err()
                .contains("cancelled")
        );
        assert_eq!(session.active_leaf_id(), current);
        assert_eq!(git::pending(&session, "pr"), Some(payload.clone()));
        let once = AtomicU8::new(CHECKING);
        let claimed =
            claim_preview(&mut session, "pr", current.as_deref(), &payload, &once).unwrap();
        assert_eq!(session.active_leaf_id(), claimed);
        assert_eq!(once.load(Ordering::Acquire), CLAIMED);
        assert!(git::pending(&session, "pr").is_none());
        assert!(claim_preview(&mut session, "pr", current.as_deref(), &payload, &once).is_err());
    }
}
