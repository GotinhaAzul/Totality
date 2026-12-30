//! Keyboard, mouse, and paste handling, including modal pickers.

use super::*;
use crate::ui::settings_view::{SettingsClick, SettingsModal, SettingsPanel};

/// A modal key handler's decision: `None` parks the modal for the next key.
type ModalKey = Option<ModalFlow>;

impl App {
    pub(super) async fn handle_event(&mut self, event: Event) {
        match event {
            Event::Key(key) => self.handle_key(key).await,
            // Terminals send CRLF or lone CRs, and copied output can carry
            // escapes; either would leave the editor's cursor out of step
            // with the screen.
            Event::Paste(text) => self.handle_paste(&text),
            Event::Mouse(mouse) => self.handle_mouse(mouse).await,
            // Some terminals reflow the old contents on resize; start clean.
            Event::Resize(_, _) => {
                self.repaint = true;
                if let Some(ModalData::Settings(view)) = &mut self.overlay.modal {
                    view.hitboxes.borrow_mut().clear();
                }
            }
            // The screen may have been redrawn by someone else meanwhile
            // (a multiplexer reattaching, a terminal restoring a tab).
            Event::FocusGained => self.repaint = true,
            _ => {}
        }
    }

    /// A paste: cleaned, and collapsed to a chip when large (except while a
    /// hunk is open for editing, where the text itself is what is edited).
    pub(super) fn handle_paste(&mut self, text: &str) {
        use crate::ui::tree::{MAX_LABEL_CHARS, MAX_QUERY_CHARS, TreeEditor};
        if let Some(ModalData::Settings(view)) = &mut self.overlay.modal {
            if !view.too_small.get() {
                let clean = crate::sanitize::paste(text);
                match &mut view.panel {
                    Some(SettingsPanel::Text { text, .. }) => {
                        text.editor.insert_str(clean.as_ref());
                    }
                    Some(SettingsPanel::Choices {
                        filter, selected, ..
                    }) => {
                        filter.extend(
                            clean
                                .split_whitespace()
                                .collect::<Vec<_>>()
                                .join(" ")
                                .chars(),
                        );
                        *selected = 0;
                    }
                    None => {
                        view.filter.extend(
                            clean
                                .split_whitespace()
                                .collect::<Vec<_>>()
                                .join(" ")
                                .chars(),
                        );
                        view.selected = 0;
                    }
                    _ => {}
                }
                view.hitboxes.borrow_mut().clear();
            }
            return;
        }
        if let Some(ModalData::Tree(view)) = &mut self.overlay.modal {
            let text = crate::sanitize::display(text);
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            match view.editor.as_mut() {
                Some(TreeEditor::Search { .. }) => {
                    let mut query = view.query.clone();
                    query.extend(
                        text.chars()
                            .take(MAX_QUERY_CHARS.saturating_sub(query.chars().count())),
                    );
                    view.set_query(query);
                }
                Some(TreeEditor::Label { draft, .. }) => {
                    draft.extend(
                        text.chars()
                            .take(MAX_LABEL_CHARS.saturating_sub(draft.chars().count())),
                    );
                }
                None => {}
            }
            return;
        }
        let text = crate::sanitize::paste(text);
        if self.paste_transcript_query(&text) {
            return;
        }
        if let Some(ModalData::Decision(view)) = &mut self.overlay.modal {
            if !view.too_small.get()
                && let Some(editor) = &mut view.editor
            {
                editor.insert_str(text.as_ref());
            }
            return;
        }
        if self.overlay.hunk_edit.is_some() {
            self.input.insert_text(&text);
            return;
        }
        if let Some(chip) = self.input.insert_paste(&text) {
            self.set_notice(
                format!("pasted as {chip}; the full text is sent · Alt+E expands it here"),
                Role::Muted,
            );
        }
    }

    /// Ctrl+R: a filterable picker over sent prompts, newest first; Enter
    /// puts the chosen one in the prompt to edit or send. A draft in the
    /// prompt stays one Up away.
    pub(super) fn open_history_search(&mut self) {
        let mut seen = std::collections::HashSet::new();
        let items: Vec<PickItem> = self
            .input
            .history()
            .iter()
            .rev()
            .filter(|text| seen.insert(text.as_str()))
            .map(|text| {
                let rows = text.lines().count();
                PickItem {
                    label: text.split_whitespace().collect::<Vec<_>>().join(" "),
                    description: if rows > 1 {
                        format!("{rows} lines")
                    } else {
                        String::new()
                    },
                    action: PickAction::Fill(text.clone()),
                }
            })
            .collect();
        // Keep a real draft one Up away without discarding the draft saved by
        // Up/Down browsing. A recalled entry is already in history.
        if !self.input.is_empty() && !self.input.on_recalled_entry() {
            let draft = self.input.expanded_text();
            self.input.stash_in_history_keep_draft(&draft);
        }
        self.open_picker(
            PickerModal::new("history", "Prompt history", items, ""),
            "no prompt history yet",
        );
    }

    /// Ctrl+G: edit the draft (collapsed pastes expanded) in `$VISUAL` or
    /// `$EDITOR`, then load the result back into the prompt.
    pub(super) fn edit_prompt_externally(&mut self) {
        let Some(editor) = external_editor() else {
            self.set_notice(
                "set $VISUAL or $EDITOR to edit the prompt in an editor",
                Role::Warning,
            );
            return;
        };
        let draft = self.input.expanded_text();
        let result = suspend_terminal(|| edit_in_editor(&editor, &draft));
        self.repaint = true;
        // The terminal restore popped the title stack; send ours again.
        self.title.clear();
        match result {
            Ok(text) => {
                self.input.set_text(&text);
                self.set_notice("prompt loaded from the editor", Role::Muted);
            }
            Err(error) => self.set_notice(format!("editor: {error:#}"), Role::Warning),
        }
    }

    pub(super) async fn handle_mouse(&mut self, mouse: MouseEvent) {
        if let Some(ModalData::Settings(view)) = &mut self.overlay.modal {
            if view.too_small.get() {
                return;
            }
            let click = match mouse.kind {
                MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left) => view
                    .hitboxes
                    .borrow()
                    .iter()
                    .find(|(rect, _)| {
                        rect.contains(ratatui::layout::Position::new(mouse.column, mouse.row))
                    })
                    .map(|(_, click)| click.clone()),
                _ => None,
            };
            if let Some(click) = click {
                self.handle_settings_click(click).await;
            } else if matches!(
                mouse.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) {
                let direction = if mouse.kind == MouseEventKind::ScrollUp {
                    KeyCode::Up
                } else {
                    KeyCode::Down
                };
                self.handle_modal_key(KeyEvent::new(direction, KeyModifiers::NONE))
                    .await;
            }
            return;
        }
        if self.overlay.modal.is_some() || self.transcript_search.is_some() || self.talk_compact() {
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => self.transcript.scroll_up(WHEEL_LINES),
            MouseEventKind::ScrollDown => self.transcript.scroll_down(WHEEL_LINES),
            _ => {}
        }
    }

    pub(super) async fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }

        // Ctrl+C still interrupts active turns/media; in an idle settings
        // editor it cancels the local edit rather than clearing the chat draft.
        if !self.turn.turn_active
            && !self.talk_media.active()
            && self.overlay.pending_ask.is_none()
            && self.overlay.pending_mode_confirm.is_none()
            && matches!(&self.overlay.modal, Some(ModalData::Settings(_)))
            && ctrl_char(&key, 'c')
        {
            self.handle_modal_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
                .await;
            return;
        }
        // Turn control comes before everything: Ctrl+C must always reach it.
        if self.handle_interrupt_key(&key) {
            return;
        }
        // Any other key disarms a pending Ctrl+C and clears its prompt.
        self.quit_armed = None;
        if self
            .notice
            .as_ref()
            .is_some_and(|(text, ..)| text == "press Ctrl+C again to exit")
        {
            self.notice = None;
        }

        // Then quitting, modals, and the editing keys, each in this order.
        if self.handle_quit_key(&key) {
            return;
        }
        if self.handle_mode_confirm(&key).await {
            return;
        }
        if self.handle_permission_key(&key) {
            return;
        }
        // A modal owns every key while it is open.
        if self.overlay.modal.is_some() {
            self.handle_modal_key(key).await;
            return;
        }
        if self.overlay.hunk_edit.is_some() {
            self.handle_hunk_edit_key(key);
            return;
        }
        if self.handle_queue_edit_key(key) {
            return;
        }
        if self.talk_hotkey(&key) {
            return;
        }
        if self.handle_transcript_search(&key) {
            return;
        }
        if alt_char(&key, 'q') && self.turn.turn_active && self.overlay.pending_ask.is_none() {
            if self.turn.omni_turn {
                self.set_notice(
                    "follow-up queue is not available in a realtime turn",
                    Role::Muted,
                );
            } else {
                self.open_queue();
            }
            return;
        }
        if self.turn.turn_active && alt_char(&key, 'j') {
            self.submit_prompt(true).await;
            return;
        }
        if alt_char(&key, 'd') && self.open_decision().await {
            return;
        }
        if self.handle_history_key(&key) {
            return;
        }
        if self.handle_toggle_key(&key) {
            return;
        }
        if self.handle_scroll_key(&key) {
            return;
        }
        if self.handle_insert_key(&key) {
            return;
        }
        self.handle_edit_key(key).await;
    }

    /// Ctrl+C: cancel a turn, else clear the draft, else quit on a second press.
    fn handle_interrupt_key(&mut self, key: &KeyEvent) -> bool {
        if !ctrl_char(key, 'c') {
            return false;
        }
        if self.turn.turn_active {
            if self.turn.cancelling {
                self.quit = true;
            } else {
                self.cancel_turn();
            }
        } else if self.talk.enabled && self.talk_media.active() {
            self.cancel_talk_media();
            self.set_notice("audio stopped", Role::Muted);
        } else if !self.input.is_empty() {
            // The shell reflex: clear the line, not the program. The
            // draft stays one Up away.
            let draft = self.input.expanded_text();
            self.input.stash_in_history(&draft);
            self.input.set_text("");
            self.quit_armed = None;
            self.set_notice("draft cleared · Up recalls it", Role::Muted);
        } else if self
            .quit_armed
            .is_some_and(|at| at.elapsed() <= QUIT_CONFIRM_WINDOW)
        {
            self.quit = true;
        } else {
            self.quit_armed = Some(Instant::now());
            self.set_notice("press Ctrl+C again to exit", Role::Warning);
        }
        true
    }

    /// Ctrl+D quits on an empty prompt between turns; Ctrl+L redraws.
    fn handle_quit_key(&mut self, key: &KeyEvent) -> bool {
        if ctrl_char(key, 'd') {
            if self.input.is_empty() && !self.turn.turn_active {
                self.quit = true;
            }
            true
        } else if ctrl_char(key, 'l') {
            self.repaint = true;
            true
        } else {
            false
        }
    }

    /// While a hunk is open in the prompt editor, keys edit it: Enter saves, Esc reverts.
    fn handle_hunk_edit_key(&mut self, key: KeyEvent) {
        let Some(mut edit) = self.overlay.hunk_edit.take() else {
            return;
        };
        match key.code {
            KeyCode::Esc => {
                self.input.set_text("");
                self.overlay.modal = Some(ModalData::HunkReview(edit.modal));
            }
            KeyCode::Enter if !shift(&key) => {
                let text = self.input.text();
                self.input.set_text("");
                if let Some(hunk) = edit.modal.hunks.get_mut(edit.hunk) {
                    hunk.text = text.clone();
                }
                edit.modal
                    .set_choice(edit.hunk, crate::tools::hunk::HunkChoice::Edit(text));
                self.overlay.modal = Some(ModalData::HunkReview(edit.modal));
            }
            _ => {
                self.input.handle_key(key);
                self.overlay.hunk_edit = Some(edit);
            }
        }
    }

    /// Ctrl+R history search and Ctrl+G external editor.
    fn handle_history_key(&mut self, key: &KeyEvent) -> bool {
        if ctrl_char(key, 'r') {
            self.open_history_search();
            return true;
        }
        if ctrl_char(key, 'g') {
            self.edit_prompt_externally();
            return true;
        }
        false
    }

    /// View toggles: Ctrl+T reasoning, Ctrl+O tool output, Alt+P plan.
    fn handle_toggle_key(&mut self, key: &KeyEvent) -> bool {
        if ctrl_char(key, 't') {
            let show = !self.config.ui.show_reasoning;
            self.config.ui.show_reasoning = show;
            self.transcript.set_show_reasoning(show);
            let state = if show {
                "reasoning expanded"
            } else {
                "reasoning collapsed"
            };
            match self.persist_ui_setting("show_reasoning", toml::Value::Boolean(show)) {
                Ok(_) => self.set_notice(format!("{state} (saved)"), Role::Muted),
                Err(error) => {
                    self.set_notice(format!("{state}; not saved: {error}"), Role::Warning)
                }
            }
            return true;
        }
        if ctrl_char(key, 'o') {
            let expand = !self.transcript.expand_tools();
            self.transcript.set_expand_tools(expand);
            self.set_notice(
                if expand {
                    "tool output expanded"
                } else {
                    "tool output collapsed"
                },
                Role::Muted,
            );
            return true;
        }
        if alt_char(key, 'p') {
            self.show_plan = !self.show_plan;
            self.set_notice(
                if self.show_plan {
                    "plan shown"
                } else {
                    "plan hidden"
                },
                Role::Muted,
            );
            return true;
        }
        false
    }

    /// Esc and scrolling: Esc cancels a turn, a pending job, or a half-typed command.
    fn handle_scroll_key(&mut self, key: &KeyEvent) -> bool {
        if self.talk_compact()
            && match key.code {
                KeyCode::PageUp | KeyCode::PageDown => true,
                KeyCode::Up | KeyCode::Down => shift(key),
                KeyCode::Home | KeyCode::End => ctrl(key) || self.input.is_empty(),
                _ => false,
            }
        {
            self.set_notice("Alt+C opens the full scrollback", Role::Muted);
            return true;
        }
        match key.code {
            KeyCode::Esc => {
                if self.turn.turn_active {
                    self.cancel_turn();
                } else if let Some(job) = self.jobs.init_job.take() {
                    job.cancel();
                    self.set_notice("init draft cancelled; nothing was written", Role::Muted);
                } else if let Some(job) = self.jobs.bonk_job.take() {
                    job.cancel();
                    self.set_notice("bonk distill cancelled; nothing was written", Role::Muted);
                } else if self.input.text().trim_start().starts_with('/')
                    && !self.input.text().contains('\n')
                {
                    // Abandon a half-typed command (and its popup).
                    self.input.set_text("");
                } else if self.current_completion().is_some() {
                    // Dismiss the live `@` popup without touching the text.
                    self.dismiss_completion();
                } else if self.input.popup_open() {
                    self.input.reset_completion();
                }
            }
            KeyCode::PageUp => self.transcript.scroll_up(self.transcript.page()),
            KeyCode::PageDown => self.transcript.scroll_down(self.transcript.page()),
            KeyCode::Up if shift(key) => self.transcript.scroll_up(1),
            KeyCode::Down if shift(key) => self.transcript.scroll_down(1),
            // Home/End edit the prompt when it has text; Ctrl always scrolls.
            KeyCode::Home if ctrl(key) || self.input.is_empty() => self.transcript.scroll_home(),
            KeyCode::End if ctrl(key) || self.input.is_empty() => self.transcript.scroll_end(),
            _ => return false,
        }
        true
    }

    /// Ctrl+J inserts a newline; Alt+E expands a collapsed paste.
    fn handle_insert_key(&mut self, key: &KeyEvent) -> bool {
        if ctrl_char(key, 'j') {
            self.input.insert_newline();
            true
        } else if alt_char(key, 'e') {
            if !self.input.expand_pastes() {
                self.set_notice("no collapsed paste to expand", Role::Muted);
            }
            true
        } else {
            false
        }
    }

    /// The editing keys proper: Enter submits, Up/Down walk completions and
    /// history, Tab completes, everything else edits the prompt.
    async fn handle_edit_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => {
                if shift(&key) || alt(&key) {
                    self.input.insert_newline();
                } else {
                    self.submit_prompt(self.turn.turn_active && ctrl(&key))
                        .await;
                }
            }
            KeyCode::Up | KeyCode::Down => self.handle_completion_or_history(key),
            KeyCode::Tab => {
                // A tab character never belongs in a slash command.
                if !self.tab_complete() && !self.input.text().trim_start().starts_with('/') {
                    self.input.handle_key(key);
                }
            }
            KeyCode::BackTab => {
                if let Some(completion) = self.current_completion() {
                    self.input.cycle_completion(-1, completion.candidates.len());
                }
            }
            _ => {
                self.input.handle_key(key);
            }
        }
    }

    /// Up/Down: the completion popup, then unqueuing, then history, then lines.
    fn handle_completion_or_history(&mut self, key: KeyEvent) {
        if let Some(completion) = self.current_completion() {
            let delta = if matches!(key.code, KeyCode::Up) {
                -1
            } else {
                1
            };
            self.input
                .cycle_completion(delta, completion.candidates.len());
            return;
        }
        let up = matches!(key.code, KeyCode::Up);
        if up && self.turn.turn_active && self.input.is_empty() && self.unqueue_message() {
            return;
        }
        let walks = if up {
            self.input.walks_history_up()
        } else {
            self.input.walks_history_down()
        };
        if walks {
            let moved = if up {
                self.input.history_prev()
            } else {
                self.input.history_next()
            };
            if moved {
                return;
            }
        }
        self.input.handle_key(key);
    }

    /// Enter with no modifiers: complete a partial command, then run or send.
    async fn submit_prompt(&mut self, follow_up: bool) {
        if follow_up && self.overlay.pending_ask.is_some() {
            return;
        }
        if follow_up && self.input.expanded_text().trim_start().starts_with('/') {
            self.set_notice("commands are not queued · draft kept", Role::Warning);
            return;
        }
        // A partial command or argument runs as its highlighted
        // completion: `/the dr` + Enter runs `/theme dracula`.
        if let Some(completion) = self.current_completion()
            && completion.kind != complete::Kind::Path
            && self.input.cursor_at_end()
            && (self.input.completion_selected
                || (!completion.token.is_empty()
                    && !completion
                        .candidates
                        .iter()
                        .any(|candidate| candidate.value == completion.token)))
        {
            let index = self
                .input
                .completion_index
                .min(completion.candidates.len() - 1);
            let value = completion.candidates[index].value.clone();
            self.input.replace_before_cursor(completion.start, &value);
        }
        // Never send a chip marker whose text is no longer attached.
        // Recover the text and make the user press Enter again.
        if self.input.has_broken_paste() {
            let recovered = self.input.repair_pastes();
            self.set_notice(
                if recovered {
                    "the edited paste was expanded; press Enter again to send"
                } else {
                    "a paste chip was edited beyond recovery; clear the prompt and paste again"
                },
                Role::Warning,
            );
            return;
        }
        // While a switch loads, prose stays in the prompt (commands
        // still run) so nothing typed ahead is lost.
        let text = self.input.text();
        let command = text.trim_start().starts_with('/');
        if self.turn.omni_turn && !command {
            self.set_notice(
                "realtime turn is active; draft kept until it finishes",
                Role::Muted,
            );
            return;
        }
        let waiting = self.jobs.switching.is_some() && !command;
        // `/permissions why`, `/help`, and the like run mid-turn; anything
        // else waits so a prompt is never sent into a running turn.
        let busy_ok = command && !text.contains('\n') && runs_during_turn(&text);
        // Prose sent mid-turn is queued for the turn's next step.
        let queues = self.turn.turn_active && !command && !waiting;
        let idle = (!self.turn.turn_active && !waiting) || busy_ok || queues;
        match self.input.submit(idle) {
            Some(text) => {
                let trimmed = text.trim().to_string();
                if trimmed.starts_with('/') {
                    self.run_command(&trimmed).await;
                } else if self.turn.turn_active && !trimmed.is_empty() {
                    if follow_up {
                        self.queue_follow_up(text);
                    } else {
                        self.queue_message(text);
                    }
                } else if !trimmed.is_empty() {
                    self.start_turn(text);
                }
            }
            None if waiting => {
                let label = self
                    .jobs
                    .switching
                    .as_ref()
                    .map(Switch::label)
                    .unwrap_or_default();
                self.set_notice(
                    format!("{label} press Enter again when it finishes"),
                    Role::Warning,
                );
            }
            None if !idle => {
                self.set_notice(
                    "that command waits for the turn; prose is queued for the model (/permissions why and /help work now)",
                    Role::Warning,
                );
            }
            None => {}
        }
    }

    pub(super) async fn handle_modal_key(&mut self, key: KeyEvent) {
        let Some(mut modal) = self.overlay.modal.take() else {
            return;
        };

        // The screen is not drawn at this size; do not let keys act on it.
        if let ModalData::Settings(view) = &modal
            && view.too_small.get()
        {
            if key.code != KeyCode::Esc {
                self.overlay.modal = Some(modal);
            }
            return;
        }

        let flow = match &mut modal {
            ModalData::Tree(view) => self.handle_tree_key(view, &key),
            ModalData::Settings(view) => self.handle_settings_key(view, &key).await,
            ModalData::Init(view) => self.handle_init_key(view, &key),
            ModalData::Sessions(view) => self.handle_sessions_key(view, &key).await,
            ModalData::Tools(view) => self.handle_tools_key(view, &key),
            ModalData::HunkReview(view) => self.handle_review_key(view, &key),
            ModalData::Picker(view) => self.handle_picker_key(view, &key).await,
            ModalData::Decision(view) => self.handle_decision_key(view, &key).await,
        };

        match flow {
            Some(ModalFlow::Close) => {
                if matches!(modal, ModalData::Init(_)) {
                    self.set_notice("init cancelled; nothing was written", Role::Muted);
                }
                self.overlay.modal = None;
                self.restore_previewed_theme();
            }
            Some(ModalFlow::Consumed) => {}
            None => {
                modal.ensure_visible(15);
                self.overlay.modal = Some(modal);
            }
        }
    }

    /// Tree: movement, then jumping to the highlighted row (or rewinding it).
    fn handle_tree_key(&mut self, view: &mut TreeView, key: &KeyEvent) -> ModalKey {
        use crate::ui::tree::{MAX_LABEL_CHARS, MAX_QUERY_CHARS, TreeEditor};
        if let Some(mut editor) = view.editor.take() {
            match (&mut editor, key.code) {
                (TreeEditor::Search { prior }, KeyCode::Esc | KeyCode::Enter) => {
                    view.finish_search((key.code == KeyCode::Esc).then(|| std::mem::take(prior)));
                }
                (_, KeyCode::Esc | KeyCode::Enter) => {
                    if key.code == KeyCode::Enter
                        && let TreeEditor::Label { id, draft } = editor
                    {
                        match self.tree_label(&id, &draft) {
                            Ok(label) => view.set_label(&id, label),
                            Err(error) => {
                                self.set_notice(format!("cannot save label: {error}"), Role::Error);
                                view.editor = Some(TreeEditor::Label { id, draft });
                            }
                        }
                    }
                }
                (TreeEditor::Search { .. }, code) => {
                    let mut query = view.query.clone();
                    if edit_tree_text(&mut query, code, key.modifiers, MAX_QUERY_CHARS) {
                        view.set_query(query);
                    }
                    view.editor = Some(editor);
                }
                (TreeEditor::Label { draft, .. }, code) => {
                    edit_tree_text(draft, code, key.modifiers, MAX_LABEL_CHARS);
                    view.editor = Some(editor);
                }
            }
            return None;
        }
        match key.code {
            KeyCode::Char('/') if key.modifiers.is_empty() => {
                view.start_search();
            }
            KeyCode::Char('L') => {
                if let Some(row) = view.selected_row() {
                    view.editor = Some(TreeEditor::Label {
                        id: row.id.clone(),
                        draft: row.label.clone().unwrap_or_default(),
                    });
                }
            }
            KeyCode::Tab => view.cycle_filter(false),
            KeyCode::BackTab => view.cycle_filter(true),
            KeyCode::Esc | KeyCode::Char('q') => return Some(ModalFlow::Close),
            KeyCode::Up | KeyCode::Char('k') => view.move_by(-1),
            KeyCode::Down | KeyCode::Char('j') => view.move_by(1),
            KeyCode::PageUp => view.page(-1, 15),
            KeyCode::PageDown => view.page(1, 15),
            KeyCode::Home | KeyCode::Char('g') => view.home(),
            KeyCode::End | KeyCode::Char('G') => view.end(),
            KeyCode::Char('[') => view.jump_user(-1),
            KeyCode::Char(']') => view.jump_user(1),
            KeyCode::Char('.') => view.select_active(),
            KeyCode::Enter => return self.tree_go_row(view, None),
            KeyCode::Char('r') => return self.tree_go_row(view, Some(false)),
            KeyCode::Char('R') => return self.tree_go_row(view, Some(true)),
            _ => {}
        }
        None
    }

    fn tree_go_row(&mut self, view: &TreeView, rewind: Option<bool>) -> ModalKey {
        let row = view.selected_row()?;
        self.tree_go(&row.id, rewind).then_some(ModalFlow::Close)
    }

    pub(super) async fn handle_settings_click(&mut self, click: SettingsClick) {
        if self.overlay.pending_ask.is_some() || self.overlay.pending_mode_confirm.is_some() {
            return;
        }
        if !matches!(&self.overlay.modal, Some(ModalData::Settings(_))) {
            return;
        }
        let Some(ModalData::Settings(mut view)) = self.overlay.modal.take() else {
            return;
        };
        if view.too_small.get() {
            self.overlay.modal = Some(ModalData::Settings(view));
            return;
        }
        if click == SettingsClick::Back && view.panel.is_none() {
            self.restore_previewed_theme();
            return;
        }
        self.settings_click(&mut view, click).await;
        self.overlay.modal = Some(ModalData::Settings(view));
    }

    async fn handle_settings_key(&mut self, view: &mut SettingsModal, key: &KeyEvent) -> ModalKey {
        view.hitboxes.borrow_mut().clear();
        if self.jobs.switching.is_some() {
            if key.code == KeyCode::Esc && view.panel.is_none() {
                return Some(ModalFlow::Close);
            }
            return None;
        }
        if key.code == KeyCode::Esc && view.panel.is_some() {
            self.settings_click(view, SettingsClick::Back).await;
            return None;
        }
        match &mut view.panel {
            Some(SettingsPanel::Text { text, .. }) => {
                if ctrl_char(key, 'r') {
                    self.settings_click(view, SettingsClick::Reset).await;
                } else if key.code == KeyCode::Enter && !shift(key) {
                    if key.kind == KeyEventKind::Press {
                        self.settings_click(view, SettingsClick::Save).await;
                    }
                } else if ctrl_char(key, 'u') {
                    *text = crate::ui::settings_view::SettingText::new("", text.secret);
                } else if key.code == KeyCode::Enter && shift(key) {
                    text.editor.insert_newline();
                } else {
                    text.editor.input(*key);
                }
                return None;
            }
            Some(SettingsPanel::Info { scroll, .. }) => {
                match key.code {
                    KeyCode::Up => *scroll = scroll.saturating_sub(1),
                    KeyCode::Down => *scroll = scroll.saturating_add(1),
                    KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
                    KeyCode::PageDown => *scroll = scroll.saturating_add(10),
                    KeyCode::Home => *scroll = 0,
                    _ => {}
                }
                return None;
            }
            Some(SettingsPanel::Choices { .. }) => {
                let count = view
                    .panel
                    .as_ref()
                    .map_or(0, |panel| panel.filtered_choices().len());
                if let Some(SettingsPanel::Choices {
                    selected,
                    filter,
                    key: setting_key,
                    ..
                }) = &mut view.panel
                {
                    if key.code == KeyCode::Enter {
                        if key.kind == KeyEventKind::Press {
                            let at = *selected;
                            self.settings_click(view, SettingsClick::Choice(at)).await;
                        }
                    } else {
                        let theme = setting_key == "ui.theme";
                        filter_nav(filter, selected, None, count, 10, key);
                        if theme
                            && let Some(SettingsPanel::Choices { selected, .. }) = &view.panel
                            && let Some(choice) = view
                                .panel
                                .as_ref()
                                .and_then(|p| p.filtered_choices().get(*selected).copied())
                            && let Some(raw) = &choice.raw
                            && raw != "-"
                        {
                            if self.overlay.theme_before_preview.is_none() {
                                self.overlay.theme_before_preview = Some(self.theme.name.clone());
                            }
                            self.apply_theme_named(raw);
                        }
                    }
                }
                return None;
            }
            None => {}
        }
        view.notice = None;
        match key.code {
            KeyCode::Left => view.switch_tab(-1),
            KeyCode::Right => view.switch_tab(1),
            KeyCode::Tab => view.jump_section(1),
            KeyCode::BackTab => view.jump_section(-1),
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                if let Some(row) = view.selected_row() {
                    let click = SettingsClick::Row(row.key.clone());
                    self.settings_click(view, click).await;
                }
            }
            _ => {
                let count = view.visible().len();
                return filter_nav(&mut view.filter, &mut view.selected, None, count, 10, key);
            }
        }
        None
    }

    fn handle_init_key(&mut self, view: &mut InitReview, key: &KeyEvent) -> ModalKey {
        match key.code {
            KeyCode::Esc => return Some(ModalFlow::Close),
            KeyCode::Up | KeyCode::Char('k') => view.move_by(-1),
            KeyCode::Down | KeyCode::Char('j') => view.move_by(1),
            KeyCode::Char(' ') => view.set(None),
            KeyCode::Char('a') | KeyCode::Char('y') => view.set(Some(true)),
            KeyCode::Char('r') | KeyCode::Char('n') => view.set(Some(false)),
            KeyCode::Enter => {
                let review = view.clone();
                self.apply_init(&review);
                return Some(ModalFlow::Consumed);
            }
            _ => {}
        }
        None
    }

    async fn handle_sessions_key(&mut self, view: &mut SessionsModal, key: &KeyEvent) -> ModalKey {
        if key.code == KeyCode::Esc {
            return Some(ModalFlow::Close);
        }
        move_list_selection(&mut view.selected, view.items.len(), key);
        if key.code == KeyCode::Enter
            && let Some(item) = view.items.get(view.selected)
        {
            let path = item.path.clone();
            self.switch_session(path).await;
            return Some(ModalFlow::Consumed);
        }
        None
    }

    fn handle_tools_key(&mut self, view: &mut ToolsModal, key: &KeyEvent) -> ModalKey {
        if key.code == KeyCode::Esc {
            return Some(ModalFlow::Close);
        }
        move_list_selection(&mut view.selected, view.items.len(), key);
        None
    }

    fn handle_review_key(&mut self, view: &mut HunkReviewModal, key: &KeyEvent) -> ModalKey {
        match key.code {
            // Esc rejects the whole batch: the tree is untouched and the
            // model gets the rejection instead of a silent turn cancel.
            KeyCode::Esc => {
                view.reject_all();
                return Some(self.submit_review(view));
            }
            KeyCode::Up | KeyCode::Char('k') => view.move_by(-1),
            KeyCode::Down | KeyCode::Char('j') => view.move_by(1),
            KeyCode::PageUp => view.move_by(-15),
            KeyCode::PageDown => view.move_by(15),
            KeyCode::Char('a') => view.set_selected(crate::tools::hunk::HunkChoice::Accept),
            KeyCode::Char('r') => view.set_selected(crate::tools::hunk::HunkChoice::Reject),
            KeyCode::Char('A') => view.accept_all(),
            KeyCode::Char('R') => view.reject_all(),
            KeyCode::Char('e') => {
                let index = view.selected;
                let text = view.hunks.get(index).map(|hunk| hunk.text.clone());
                let text = text.unwrap_or_default();
                let mut edit = view.clone();
                if let Some(hunk) = edit.hunks.get_mut(index) {
                    hunk.text = text.clone();
                }
                self.input.set_text(&text);
                self.overlay.hunk_edit = Some(HunkEdit {
                    modal: edit,
                    hunk: index,
                });
                return Some(ModalFlow::Consumed);
            }
            KeyCode::Enter => return Some(self.submit_review(view)),
            _ => {}
        }
        None
    }

    fn submit_review(&mut self, view: &HunkReviewModal) -> ModalFlow {
        self.reviewer.submit(view.id, view.decision());
        self.set_notice("hunk review submitted", Role::Success);
        ModalFlow::Consumed
    }

    async fn handle_picker_key(&mut self, view: &mut PickerModal, key: &KeyEvent) -> ModalKey {
        let mut flow = None;
        match key.code {
            KeyCode::Up | KeyCode::BackTab => view.move_by(-1),
            KeyCode::Down | KeyCode::Tab => view.move_by(1),
            KeyCode::Delete if view.command == "queue" => {
                if let Some(action) = view.selected_item().map(|item| item.action.clone()) {
                    self.remove_queued(action);
                    self.open_queue_after_removal();
                    return Some(ModalFlow::Consumed);
                }
            }
            KeyCode::Enter => {
                let picked = view.selected_item().map(|item| item.action.clone());
                if let Some(action) = picked {
                    self.apply_pick(action).await;
                    flow = Some(ModalFlow::Consumed);
                }
            }
            _ => {
                let count = view.filtered().len();
                let PickerModal {
                    filter,
                    selected,
                    scroll,
                    ..
                } = view;
                flow = filter_nav(filter, selected, Some(scroll), count, 15, key);
            }
        }
        // The theme picker previews the highlighted theme live.
        if flow.is_none()
            && view.command == "theme"
            && let Some(name) = view
                .selected_item()
                .filter(|item| item.label != "save")
                .map(|item| item.label.clone())
            && name != self.theme.name
        {
            self.apply_theme_named(&name);
        }
        flow
    }

    /// Run a chosen picker or settings row.
    async fn apply_pick(&mut self, action: PickAction) {
        match action {
            PickAction::Run(command) => {
                // A confirmed theme keeps the preview's base for `save`.
                self.overlay.theme_before_preview = None;
                self.run_command(&command).await;
            }
            PickAction::Fill(text) => {
                self.restore_previewed_theme();
                self.input.fill_history_entry(&text);
            }
            action @ PickAction::EditQueue { .. } => self.begin_queue_edit(action),
        }
    }
}

fn edit_tree_text(text: &mut String, code: KeyCode, modifiers: KeyModifiers, limit: usize) -> bool {
    match code {
        KeyCode::Backspace => text.pop().is_some(),
        KeyCode::Char('u') if modifiers == KeyModifiers::CONTROL => {
            text.clear();
            true
        }
        KeyCode::Char(ch)
            if !modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL)
                && !crate::sanitize::needs_cleaning(ch.encode_utf8(&mut [0; 4]))
                && text.chars().count() < limit =>
        {
            text.push(ch);
            true
        }
        _ => false,
    }
}
