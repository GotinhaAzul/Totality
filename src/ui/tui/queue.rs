//! Separate instructions for this turn from follow-ups that wait for a new one.
use super::*;

#[derive(Default)]
pub(super) struct QueueState {
    follow_ups: VecDeque<String>,
    editing: Option<QueueEdit>,
}

struct QueueEdit {
    item: PickAction,
    draft: InputState,
}

impl QueueState {
    pub(super) fn is_editing(&self) -> bool {
        self.editing.is_some()
    }
}

impl App {
    pub(super) fn sync_queue(&mut self) {
        let steering = self
            .core()
            .map(|core| core.queued_steering())
            .unwrap_or_default();
        self.transcript
            .set_queued(&steering, self.queue.follow_ups.make_contiguous());
    }

    pub(super) fn queue_message(&mut self, text: String) {
        let Some(core) = self.core().cloned() else {
            return;
        };
        core.steer(text);
        self.sync_queue();
        self.set_notice(
            "queued for this turn · after the current step · Alt+Q manages queue",
            Role::Muted,
        );
    }

    pub(super) fn queue_follow_up(&mut self, text: String) {
        self.queue.follow_ups.push_back(text);
        self.sync_queue();
        self.set_notice(
            "queued for the next turn · Alt+Q manages queue",
            Role::Muted,
        );
    }

    /// Compatibility shortcut for bringing the most recent steer back to an empty composer.
    pub(super) fn unqueue_message(&mut self) -> bool {
        let Some(text) = self.core().and_then(|core| core.unqueue_last()) else {
            return false;
        };
        self.input.set_text(&text);
        self.sync_queue();
        true
    }

    fn queue_items(&self) -> Vec<PickItem> {
        let steering = self
            .core()
            .map(|core| core.queued_steering())
            .unwrap_or_default();
        let row = |follow_up, (index, text): (usize, String)| PickItem {
            label: text.split_whitespace().collect::<Vec<_>>().join(" "),
            description: if follow_up { "next turn" } else { "this turn" }.into(),
            action: PickAction::EditQueue {
                follow_up,
                index,
                expected: text,
            },
        };
        steering
            .into_iter()
            .enumerate()
            .map(|item| row(false, item))
            .chain(
                self.queue
                    .follow_ups
                    .iter()
                    .cloned()
                    .enumerate()
                    .map(|item| row(true, item)),
            )
            .collect()
    }

    pub(super) fn open_queue(&mut self) {
        let items = self.queue_items();
        let picker = PickerModal::new("queue", "Pending messages", items, "")
            .with_keys("Enter edit · Del remove · Esc close");
        self.open_picker(picker, "no pending messages");
    }

    pub(super) fn open_queue_after_removal(&mut self) {
        if self.queue_items().is_empty() {
            self.overlay.modal = None;
        } else {
            self.open_queue();
        }
    }

    /// Revalidate the visible selection under the queue lock. A stale picker must
    /// never edit/remove a different message after the agent takes the queue.
    fn change_queued(&mut self, item: &PickAction, replacement: Option<String>) -> bool {
        let PickAction::EditQueue {
            follow_up,
            index,
            expected,
        } = item
        else {
            return false;
        };
        let apply = |queue: &mut VecDeque<String>| {
            if queue.get(*index) != Some(expected) {
                return false;
            }
            if let Some(text) = replacement {
                queue[*index] = text;
            } else {
                queue.remove(*index);
            }
            true
        };
        let changed = if *follow_up {
            apply(&mut self.queue.follow_ups)
        } else {
            self.core()
                .and_then(|core| core.steering.lock().ok().map(|mut queue| apply(&mut queue)))
                .unwrap_or(false)
        };
        self.sync_queue();
        changed
    }

    pub(super) fn remove_queued(&mut self, item: PickAction) {
        let message = if self.change_queued(&item, None) {
            "removed queued message"
        } else {
            "that message is no longer pending"
        };
        self.set_notice(message, Role::Muted);
    }

    pub(super) fn begin_queue_edit(&mut self, item: PickAction) {
        let PickAction::EditQueue { expected, .. } = &item else {
            return;
        };
        if !self.queue_items().iter().any(|row| row.action == item) {
            self.set_notice("that message is no longer pending", Role::Warning);
            return;
        }
        let mut editor = InputState::new();
        editor.set_text(expected);
        let draft = std::mem::replace(&mut self.input, editor);
        self.queue.editing = Some(QueueEdit { item, draft });
        self.set_notice(
            "editing queued message · Enter saves · Esc cancels",
            Role::Accent,
        );
    }

    pub(super) fn handle_queue_edit_key(&mut self, key: KeyEvent) -> bool {
        if !self.queue.is_editing() {
            return false;
        }
        match key.code {
            KeyCode::Esc => {
                let edit = self.queue.editing.take().unwrap();
                self.input = edit.draft;
                self.set_notice("queue edit cancelled · draft restored", Role::Muted);
            }
            KeyCode::Enter if !shift(&key) && !alt(&key) => {
                let text = self.input.expanded_text();
                if text.trim().is_empty()
                    || text.trim_start().starts_with('/')
                    || self.input.has_broken_paste()
                {
                    self.set_notice(
                        "queued messages must contain text, not a slash command or broken paste",
                        Role::Warning,
                    );
                    return true;
                }
                let edit = self.queue.editing.take().unwrap();
                self.input = edit.draft;
                if self.change_queued(&edit.item, Some(text.clone())) {
                    self.set_notice("queued message updated · draft restored", Role::Success);
                } else {
                    self.input.stash_in_history_keep_draft(&text);
                    self.set_notice(
                        "message already sent · edited text kept in prompt history",
                        Role::Warning,
                    );
                }
            }
            KeyCode::Enter => self.input.insert_newline(),
            _ => {
                self.input.handle_key(key);
            }
        }
        true
    }

    pub(super) fn close_queue_for_turn_control(&mut self) {
        if matches!(&self.overlay.modal, Some(ModalData::Picker(view)) if view.command == "queue") {
            self.overlay.modal = None;
        }
        if let Some(edit) = self.queue.editing.take() {
            let text = self.input.expanded_text();
            self.input = edit.draft;
            if matches!(&edit.item, PickAction::EditQueue { expected, .. } if expected != &text) {
                self.input.stash_in_history_keep_draft(&text);
                self.transcript.push_note(
                    "queue",
                    "Unfinished queue edit kept in prompt history.",
                    false,
                );
            }
        }
    }

    /// Preserve existing late-steer delivery, then run follow-ups as individual
    /// turns, in order. A failed/cancelled turn never auto-sends anything.
    pub(super) fn finish_queue(&mut self, mut late_steers: Vec<String>, finished_cleanly: bool) {
        if finished_cleanly {
            let next = if late_steers.is_empty() {
                self.queue.follow_ups.pop_front()
            } else {
                Some(late_steers.join("\n\n"))
            };
            if let Some(text) = next {
                // Use the model entry point directly, never slash dispatch.
                self.start_text_turn(text);
                self.sync_queue();
            }
            return;
        }
        late_steers.extend(self.queue.follow_ups.drain(..));
        if late_steers.is_empty() {
            return;
        }
        let draft = self.input.expanded_text();
        if !draft.trim().is_empty() {
            late_steers.push(draft);
        }
        self.input.set_text(&late_steers.join("\n\n"));
        self.set_notice(
            "unsent queued messages restored to the prompt · nothing sent automatically",
            Role::Warning,
        );
    }
}
