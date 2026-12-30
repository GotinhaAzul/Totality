//! Interactive permission prompts: the TUI side of a policy `ask`.
//!
//! The turn task sends the request over the background channel and waits; the
//! transcript shows the exact command or path (and a diff when one exists),
//! and a vertical list shows the answers. Arrows and Enter select, or use
//! Alt+Y / Alt+N. Bare letters and digits still edit the draft, so typing
//! cannot approve anything. Cancelling the turn or closing the TUI denies.

use super::*;

use crate::policy::{AskAnswer, AskRequest, Asker, PermissionMode};

/// A pending question and the channel its answer goes back on.
pub(super) struct PendingAsk {
    pub request: AskRequest,
    pub provenance: bool,
    pub reply: tokio::sync::oneshot::Sender<AskAnswer>,
}

/// Forwards policy questions from the turn task to the event loop.
pub(super) struct TuiAsker {
    pub tx: UnboundedSender<BgEvent>,
}

#[async_trait::async_trait]
impl Asker for TuiAsker {
    async fn ask(&self, request: AskRequest) -> AskAnswer {
        self.send_request(request, false).await
    }

    async fn ask_provenance(&self, request: AskRequest) -> AskAnswer {
        self.send_request(request, true).await
    }
}

impl TuiAsker {
    async fn send_request(&self, request: AskRequest, provenance: bool) -> AskAnswer {
        let (reply, answer) = tokio::sync::oneshot::channel();
        if self
            .tx
            .send(BgEvent::Permission(PendingAsk {
                request,
                provenance,
                reply,
            }))
            .is_err()
        {
            return AskAnswer::Deny;
        }
        answer.await.unwrap_or(AskAnswer::Deny)
    }
}

/// One answer the user can pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Choice {
    Allow,
    AllowSession,
    AllowAlways,
    Deny,
    DenyWithNote,
}

/// Selection state for the open question.
#[derive(Debug, Clone, Default)]
pub(super) struct AskUi {
    pub selected: usize,
    /// The user moved the selection; a draft no longer re-selects the
    /// "tell the model" answer.
    pub moved: bool,
}

/// Preserve the exact subject and preview in the transcript.
pub(super) fn ask_text(request: &AskRequest, provenance: bool) -> String {
    if provenance {
        return format!(
            "{}\n\n{}: {}",
            request.preview.as_deref().unwrap_or_default(),
            request.tool,
            request.subject
        );
    }
    let mut text = match request.tool.as_str() {
        "bash" | "bg" => format!("$ {}", request.subject),
        _ => format!("{}: {}", request.tool, request.subject),
    };
    if let Some(rule) = &request.rule {
        text.push_str(&format!("\n(asked by rule {rule})"));
    }
    if let Some(preview) = &request.preview {
        text.push_str("\n\n");
        text.push_str(preview);
    }
    if let Some(suggestion) = &request.suggestion {
        text.push_str(&format!(
            "\n\nYou approved this exact command {} times before in this project. \"Always\" saves this rule to your global config:\n{}",
            suggestion.times,
            suggestion.toml()
        ));
    }
    text
}

/// The answers for `request`, with their long labels.
fn choices_for(request: &AskRequest, draft: bool) -> Vec<(Choice, String)> {
    let mut choices = vec![
        (Choice::Allow, "Yes".to_string()),
        (Choice::Deny, "No".to_string()),
    ];
    if let Some(rule) = &request.session_rule {
        choices.push((
            Choice::AllowSession,
            format!("Yes, and allow {} for this session", rule.label()),
        ));
    }
    if request.suggestion.is_some() {
        choices.push((
            Choice::AllowAlways,
            "Yes, always (save the rule)".to_string(),
        ));
    }
    if draft {
        choices.push((
            Choice::DenyWithNote,
            "No, and send my message as the reason".to_string(),
        ));
    }
    choices
}

impl App {
    /// Let the current core's turns ask through this TUI.
    pub(super) fn install_asker(&self) {
        if let Some(core) = self.core() {
            core.permissions.set_asker(Arc::new(TuiAsker {
                tx: self.jobs.bg_tx.clone(),
            }));
        }
    }

    pub(super) fn show_permission_request(&mut self, pending: PendingAsk) {
        if pending.reply.is_closed() {
            return;
        }
        self.close_talk_actions();
        // A newer question replaces an unanswered one; the old one is denied.
        if let Some(previous) = self.overlay.pending_ask.take() {
            let _ = previous.reply.send(AskAnswer::Deny);
        }
        // Search Esc restores its old viewport. Do that before focusing this
        // new question, or the next frame can scroll its diff off screen.
        self.cancel_transcript_search();
        self.transcript.push_note(
            format!(
                "{} · {}",
                if pending.provenance {
                    "untrusted instructions"
                } else {
                    "permission"
                },
                pending.request.tool
            ),
            ask_text(&pending.request, pending.provenance),
            false,
        );
        self.transcript.scroll_end();
        self.overlay.ask_generation = self.overlay.ask_generation.saturating_add(1);
        self.overlay.pending_ask = Some(pending);
        self.overlay.ask_ui = AskUi::default();
    }

    /// The open question's answers, given the prompt's draft.
    pub(super) fn ask_choices(&self) -> Vec<(Choice, String)> {
        self.overlay
            .pending_ask
            .as_ref()
            .map(|pending| {
                if pending.provenance {
                    return vec![
                        (Choice::Allow, "Yes, just this once".into()),
                        (
                            Choice::AllowSession,
                            "Allow this exact action for this session".into(),
                        ),
                        (Choice::Deny, "No".into()),
                    ];
                }
                choices_for(&pending.request, !self.input.is_empty())
            })
            .unwrap_or_default()
    }

    /// The highlighted answer. Without an explicit move the default is
    /// fail-closed: "tell the model" once a draft exists, otherwise "no".
    /// A stray Enter therefore denies instead of allowing the call.
    pub(super) fn ask_selected(&self) -> usize {
        let choices = self.ask_choices();
        if !self.overlay.ask_ui.moved {
            let default = if self.input.is_empty() {
                Choice::Deny
            } else {
                Choice::DenyWithNote
            };
            // Provenance gates never offer "deny with note". A preserved
            // draft must not turn Enter into the first answer (Allow).
            return choices
                .iter()
                .position(|(choice, _)| *choice == default)
                .or_else(|| {
                    choices
                        .iter()
                        .position(|(choice, _)| *choice == Choice::Deny)
                })
                .unwrap_or(0);
        }
        self.overlay
            .ask_ui
            .selected
            .min(choices.len().saturating_sub(1))
    }

    /// Live choice rows and their selection; separate from the one-line key hint.
    pub(super) fn permission_choices(&self) -> Vec<(String, bool)> {
        let selected = self.ask_selected();
        self.ask_choices()
            .into_iter()
            .enumerate()
            .map(|(index, (_, label))| (format!("{}. {label}", index + 1), index == selected))
            .collect()
    }

    /// Answer the pending question. Returns false when there is none.
    pub(super) fn answer_permission(&mut self, answer: AskAnswer) -> bool {
        let Some(pending) = self.overlay.pending_ask.take() else {
            return false;
        };
        let verdict = match &answer {
            AskAnswer::Allow => "allowed".to_string(),
            AskAnswer::AllowAlways => "allowed and saved the rule".to_string(),
            AskAnswer::AllowSession if pending.provenance => {
                "allowed this exact action for this session".into()
            }
            AskAnswer::AllowSession => format!(
                "allowed {} for this session",
                pending
                    .request
                    .session_rule
                    .as_ref()
                    .map(|rule| rule.label())
                    .unwrap_or_default()
            ),
            AskAnswer::Deny => "denied".to_string(),
            AskAnswer::DenyWithNote(_) => "denied and sent your message".to_string(),
        };
        self.set_notice(
            format!("{verdict}: {}", pending.request.subject),
            if answer.allows() {
                Role::Success
            } else {
                Role::Warning
            },
        );
        let _ = pending.reply.send(answer);
        true
    }

    pub(super) fn answer_choice(&mut self, choice: Choice) {
        let answer = match choice {
            Choice::Allow => AskAnswer::Allow,
            Choice::AllowSession => AskAnswer::AllowSession,
            Choice::AllowAlways => AskAnswer::AllowAlways,
            Choice::Deny => AskAnswer::Deny,
            Choice::DenyWithNote => match self.input.submit(true) {
                Some(note) => AskAnswer::DenyWithNote(note),
                None => AskAnswer::Deny,
            },
        };
        self.answer_permission(answer);
    }

    /// Keys while a question is open. Up/Down move the selection, Enter
    /// picks it, Esc denies (keeping any draft). `Alt+y`/`Alt+n` allow or
    /// deny, `Alt+s` allows the session pattern, and `Alt+a` saves the
    /// suggested rule. Bare letters, digits, and every other key edit the
    /// prompt as usual (returns false), so a message that starts with a
    /// shortcut letter is never mistaken for an answer.
    pub(super) fn handle_permission_key(&mut self, key: &KeyEvent) -> bool {
        if self.overlay.pending_ask.is_none() {
            return false;
        }
        let modified = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
        let choices = self.ask_choices();
        match key.code {
            KeyCode::Up | KeyCode::Down if !modified => {
                let selected = self.ask_selected() as isize;
                let delta = if key.code == KeyCode::Up { -1 } else { 1 };
                let len = choices.len() as isize;
                self.overlay.ask_ui.selected = (selected + delta).rem_euclid(len.max(1)) as usize;
                self.overlay.ask_ui.moved = true;
                true
            }
            KeyCode::Enter if !modified => {
                if let Some((choice, _)) = choices.get(self.ask_selected()) {
                    self.answer_choice(*choice);
                }
                true
            }
            KeyCode::Esc => {
                self.answer_permission(AskAnswer::Deny);
                true
            }
            KeyCode::Char(ch) if key.modifiers.contains(KeyModifiers::ALT) => {
                let has = |wanted: Choice| choices.iter().any(|(choice, _)| *choice == wanted);
                let picked = match ch.to_ascii_lowercase() {
                    'y' => Some(Choice::Allow),
                    'n' => Some(Choice::Deny),
                    'a' if has(Choice::AllowAlways) => Some(Choice::AllowAlways),
                    's' if has(Choice::AllowSession) => Some(Choice::AllowSession),
                    _ => None,
                };
                match picked {
                    Some(choice) => {
                        self.answer_choice(choice);
                        true
                    }
                    // Leave other Alt chords (Alt+E, Alt+P) to their handlers.
                    None => false,
                }
            }
            _ => {
                // Typing is a stronger signal than an earlier arrow: the
                // draft becomes Enter's fail-closed "no + send message"
                // answer again.
                if matches!(
                    key.code,
                    KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
                ) && !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT)
                {
                    self.overlay.ask_ui.moved = false;
                }
                false
            }
        }
    }

    /// Keys while a `skip-ask` or `yolo` switch waits for confirmation: `y`
    /// enables it, any other key cancels so a stray keystroke cannot remove
    /// approvals.
    pub(super) async fn handle_mode_confirm(&mut self, key: &KeyEvent) -> bool {
        let Some(mode) = self.overlay.pending_mode_confirm.take() else {
            return false;
        };
        let chord = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('y' | 'Y') if !chord => self.set_permission_mode(mode).await,
            _ => self.set_notice(
                format!("{} not enabled; permissions unchanged", mode.label()),
                Role::Muted,
            ),
        }
        true
    }

    /// Footer status for a non-default mode.
    pub(super) fn permission_status(&self) -> Option<(String, Role)> {
        if let Some(mode) = self.overlay.pending_mode_confirm {
            return Some((
                format!("{}: press y to confirm · any key cancels", mode.label()),
                Role::Warning,
            ));
        }
        let mode = self.core()?.permissions.mode();
        match mode {
            // `normal` is the default, so it adds nothing to the footer.
            PermissionMode::Ask => None,
            PermissionMode::Plan => Some((
                "plan mode · /plan approve to apply · /plan exit to discard".into(),
                Role::Warning,
            )),
            PermissionMode::AcceptEdits => {
                Some(("accept-edits: edits run, commands ask".into(), Role::Muted))
            }
            PermissionMode::DenyAll => Some((
                "deny-all: anything that would ask is denied".into(),
                Role::Warning,
            )),
            PermissionMode::SkipAsk => Some((
                "skip-ask: no approvals; deny rules and guards apply".into(),
                Role::Error,
            )),
            PermissionMode::Yolo => Some(("yolo: no restrictions".into(), Role::Error)),
        }
    }
}
