//! The review UI dispatches through the same user commands as the slash
//! interface. It never executes git or GitHub operations by itself.

use super::*;
use crate::ui::decision::{DecisionModal, PendingDecision};

impl App {
    fn pending_decision(&self) -> Option<PendingDecision> {
        let core = self.core()?;
        let session = core.session.lock().ok()?;
        if let Some(preview) = crate::tools::git::pending(&session, "commit") {
            return Some(PendingDecision::Commit(preview));
        }
        if let Some(preview) = crate::tools::git::pending(&session, crate::tools::pr::ACTION) {
            return Some(PendingDecision::Pr(preview));
        }
        if core.permissions.mode() == crate::policy::PermissionMode::Plan {
            let steps = plan_snapshot(&session);
            if !steps.is_empty() {
                return Some(PendingDecision::Plan(steps));
            }
        }
        None
    }

    pub(super) async fn open_decision(&mut self) -> bool {
        if self.turn.turn_active || self.jobs.switching.is_some() {
            return false;
        }
        let Some(attention) = self.attention() else {
            return false;
        };
        if !matches!(
            attention.what.as_str(),
            "Confirm commit" | "Confirm pull request" | "Plan ready"
        ) {
            return false;
        }
        let Some(pending) = self.pending_decision() else {
            return false;
        };
        let cwd = self.cwd_path();
        let view_pending = pending.clone();
        let details = tokio::task::spawn_blocking(move || match view_pending {
            PendingDecision::Commit(payload) => {
                let message = payload.get("message").and_then(serde_json::Value::as_str).unwrap_or("");
                let branch = crate::tools::git::current_branch(&cwd).unwrap_or_else(|| "(detached HEAD)".into());
                format!("Workspace: {}\nLocal branch: {branch}\n\n{}", cwd.display(), crate::tools::git::commit_preview(&cwd, message))
            }
            PendingDecision::Pr(payload) => {
                let text = crate::tools::pr::preview(&payload);
                if payload.get("op").and_then(serde_json::Value::as_str) == Some("comment") {
                    format!("GitHub repository selected by gh in this checkout:\n{}\n\n{text}", cwd.display())
                } else {
                    format!("Workspace: {}\n\n{text}", cwd.display())
                }
            }
            PendingDecision::Plan(steps) => {
                let mut details = format!("Workspace: {}\nApproval restores the previous permission mode.\nIt does not start a turn by itself.\n", cwd.display());
                for (index, (label, _)) in steps.iter().enumerate() {
                    details.push_str(&format!("\n{}. {label}", index + 1));
                }
                details
            }
        }).await;
        match details {
            Ok(details) => {
                self.overlay.modal = Some(ModalData::Decision(Box::new(DecisionModal::new(
                    pending, details,
                ))))
            }
            Err(error) => self.set_notice(
                format!("could not load decision preview: {error}"),
                Role::Warning,
            ),
        }
        true
    }

    pub(super) async fn handle_decision_key(
        &mut self,
        view: &mut DecisionModal,
        key: &KeyEvent,
    ) -> Option<ModalFlow> {
        if view.too_small.get() {
            return (key.code == KeyCode::Esc).then_some(ModalFlow::Close);
        }
        if let Some(editor) = &mut view.editor {
            if key.code == KeyCode::Esc {
                view.editor = None;
                view.selected = 0;
                return None;
            }
            if ctrl_char(key, 's') {
                let message = editor.lines().join("\n");
                if message.trim().is_empty() {
                    self.set_notice("commit message cannot be empty", Role::Warning);
                    return Some(ModalFlow::Close);
                }
                if self.pending_decision().as_ref() != Some(&view.pending) {
                    self.set_notice(
                        "the pending decision changed; review it again",
                        Role::Warning,
                    );
                    return Some(ModalFlow::Close);
                }
                // Call the same preview helper with the real multiline string.
                self.edit_pending_commit(&message).await;
                return Some(ModalFlow::Close);
            }
            editor.input(*key);
            return None;
        }
        match key.code {
            KeyCode::Esc => return Some(ModalFlow::Close),
            KeyCode::Up => view.selected = view.selected.saturating_sub(1),
            KeyCode::Down => {
                view.selected = (view.selected + 1).min(view.pending.choices().len() - 1)
            }
            KeyCode::PageUp => {
                view.scroll = view.scroll.min(view.preview_rows.get()).saturating_sub(6)
            }
            KeyCode::PageDown => view.scroll = (view.scroll + 6).min(view.preview_rows.get()),
            KeyCode::Enter if key.modifiers.is_empty() && key.kind == KeyEventKind::Press => {
                if view.selected == 0 {
                    return Some(ModalFlow::Close);
                }
                if self.pending_decision().as_ref() != Some(&view.pending) {
                    self.set_notice(
                        "the pending decision changed; review it again",
                        Role::Warning,
                    );
                    return Some(ModalFlow::Close);
                }
                let action = match (&view.pending, view.selected) {
                    (PendingDecision::Plan(_), 1) => "/plan approve",
                    (PendingDecision::Plan(_), 2) => "/plan exit",
                    (PendingDecision::Commit(_), 1) => "/commit confirm",
                    (PendingDecision::Commit(_), 2) => {
                        view.edit_commit();
                        return None;
                    }
                    (PendingDecision::Commit(_), 3) => "/commit cancel",
                    (PendingDecision::Pr(_), 1) => "/pr confirm",
                    (PendingDecision::Pr(_), 2) => "/pr cancel",
                    _ => return Some(ModalFlow::Close),
                };
                self.run_command(action).await;
                return Some(ModalFlow::Close);
            }
            _ => {}
        }
        None
    }
}
