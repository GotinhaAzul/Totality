//! Transcript model, block rendering, layout, and the frame painter.

mod contact;
pub(crate) use contact::ComposerContact;
mod search;
pub(super) use search::TranscriptHit;

use std::collections::HashMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block as WidgetBlock, BorderType, Borders, Clear, Paragraph};
use ratatui_textarea::TextArea;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::session::{EntryKind, Session};
use crate::text::one_line;
use crate::tools::todo::PlanStatus;
use crate::ui::markdown::{render_diff, render_markdown, wrap_plain};
use crate::ui::theme::{Role, Theme};
use crate::ui::widgets::{FooterData, HeaderData, ModalData, clip_end, footer_line, header_line};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolStatus {
    Running,
    Ok,
    Error,
}

#[derive(Debug, Clone, Hash)]
pub enum BlockKind {
    User(String),
    Assistant {
        text: String,
        reasoning: Option<String>,
    },
    Tool {
        call_id: Option<String>,
        name: String,
        summary: String,
        status: ToolStatus,
        duration_ms: Option<u64>,
        preview: String,
        artifact: Option<String>,
    },
    Error {
        code: String,
        message: String,
    },
    Compaction {
        reason: String,
        summary: String,
        tokens_before: Option<u64>,
    },
    Note {
        title: String,
        body: String,
        is_error: bool,
    },
    /// Recap after a finished turn: how long it took and what it touched.
    TurnSummary {
        seconds: Option<i64>,
        tools: usize,
        failed: usize,
        edited: usize,
    },
    /// Welcome card at the top of the transcript.
    Banner {
        title: String,
        rows: Vec<(String, String, bool)>,
        hint: String,
    },
}

#[derive(Debug, Clone)]
pub struct Block {
    pub kind: BlockKind,
    pub ts: Option<DateTime<Utc>>,
}

impl Block {
    pub fn user(text: impl Into<String>) -> Self {
        Block {
            kind: BlockKind::User(text.into()),
            ts: Some(Utc::now()),
        }
    }

    pub fn assistant(text: impl Into<String>, reasoning: Option<String>) -> Self {
        Block {
            kind: BlockKind::Assistant {
                text: text.into(),
                reasoning,
            },
            ts: Some(Utc::now()),
        }
    }

    pub fn tool(
        call_id: Option<String>,
        name: impl Into<String>,
        summary: impl Into<String>,
        status: ToolStatus,
        duration_ms: Option<u64>,
        preview: impl Into<String>,
        artifact: Option<String>,
    ) -> Self {
        Block {
            kind: BlockKind::Tool {
                call_id,
                name: name.into(),
                summary: summary.into(),
                status,
                duration_ms,
                preview: preview.into(),
                artifact,
            },
            ts: None,
        }
    }

    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Block {
            kind: BlockKind::Error {
                code: code.into(),
                message: message.into(),
            },
            ts: Some(Utc::now()),
        }
    }

    pub fn note(title: impl Into<String>, body: impl Into<String>, is_error: bool) -> Self {
        Block {
            kind: BlockKind::Note {
                title: title.into(),
                body: body.into(),
                is_error,
            },
            ts: None,
        }
    }
}

fn block_tool_id(block: &Block) -> Option<&str> {
    match &block.kind {
        BlockKind::Tool { call_id, .. } => call_id.as_deref(),
        _ => None,
    }
}

fn assistant_is_empty(block: &Block) -> bool {
    match &block.kind {
        BlockKind::Assistant { text, reasoning } => {
            text.trim().is_empty()
                && reasoning
                    .as_deref()
                    .map(str::trim)
                    .map(str::is_empty)
                    .unwrap_or(true)
        }
        _ => false,
    }
}

/// Scrolling transcript with a cached, pre-wrapped line buffer.
pub struct Transcript {
    session: Vec<Block>,
    /// Local notes, each anchored before the session block at that index so
    /// later turns render below them.
    extra: Vec<(usize, Block)>,
    banner: Option<Block>,
    session_has_chat: bool,
    compact_banner: bool,
    turn: Vec<Block>,
    /// Indices into `turn` of notes pushed with [`Transcript::push_note`]
    /// during the live turn; they outlive it in `extra`.
    turn_notes: Vec<usize>,
    /// Indices into `turn` of harness notes that are also session blocks
    /// (a recorded notice or a compaction). They must count when a local
    /// note is anchored, or the note lands above the step it followed.
    turn_session_notes: Vec<usize>,
    /// `session.len()` when the live turn began.
    turn_base: usize,
    live_user: Option<Block>,
    live_assistant: Option<Block>,
    /// Messages queued for the running turn, shown after it until delivered.
    queued: Vec<Block>,
    queued_text: Vec<String>,
    follow_up_text: Vec<String>,
    /// Wrapped lines: the stable prefix (banner, session, notes) followed by
    /// the live turn. Only the turn is rebuilt while a reply streams.
    lines: Vec<Line<'static>>,
    /// How many of `lines` belong to the stable prefix.
    prefix_len: usize,
    // One range per source block (not the banner); no text is copied while
    // streaming. Search uses these to resolve wraps within the same block.
    block_rows: Vec<std::ops::Range<usize>>,
    /// The last block in the stable prefix, so the live tail knows whether
    /// it continues a group of tool rows.
    prefix_last: Option<Block>,
    /// Rendered lines per finished block of `turn`, reused across frames.
    turn_cache: Vec<Option<Vec<Line<'static>>>>,
    /// Rendered `live_user`, reused while the reply streams.
    live_user_cache: Option<Vec<Line<'static>>>,
    /// The streaming reply's settled Markdown.
    live_markdown: LiveMarkdown,
    built_width: usize,
    /// Identifies the theme the cached lines were styled with.
    built_theme: String,
    show_reasoning: bool,
    expand_tools: bool,
    tool_expansion: HashMap<String, bool>,
    tool_rows: Vec<(std::ops::Range<usize>, String)>,
    /// Something changed in the stable prefix (or layout), so everything is
    /// rebuilt.
    dirty: bool,
    /// Only the live turn changed.
    tail_dirty: bool,
    /// Native views must distinguish two transcripts with the same revision.
    #[cfg(unix)]
    generation: u64,
    /// Counts every change, so a view that keeps its own copy of the blocks
    /// can tell whether it is stale without reading them.
    revision: u64,
    pub scroll: usize,
    pub follow: bool,
    pub new_output: bool,
    pub viewport: usize,
}

impl Transcript {
    pub fn new(show_reasoning: bool) -> Self {
        Transcript {
            session: Vec::new(),
            extra: Vec::new(),
            banner: None,
            session_has_chat: false,
            compact_banner: false,
            turn: Vec::new(),
            turn_notes: Vec::new(),
            turn_session_notes: Vec::new(),
            turn_base: 0,
            live_user: None,
            live_assistant: None,
            queued: Vec::new(),
            queued_text: Vec::new(),
            follow_up_text: Vec::new(),
            lines: Vec::new(),
            prefix_len: 0,
            block_rows: Vec::new(),
            prefix_last: None,
            turn_cache: Vec::new(),
            live_user_cache: None,
            live_markdown: LiveMarkdown::default(),
            built_width: 0,
            built_theme: String::new(),
            show_reasoning,
            expand_tools: false,
            tool_expansion: HashMap::new(),
            tool_rows: Vec::new(),
            dirty: true,
            tail_dirty: true,
            #[cfg(unix)]
            generation: {
                use std::sync::atomic::{AtomicU64, Ordering};
                static NEXT: AtomicU64 = AtomicU64::new(0);
                NEXT.fetch_add(1, Ordering::Relaxed)
            },
            revision: 0,
            scroll: 0,
            follow: true,
            new_output: false,
            viewport: 0,
        }
    }

    fn ordered_prefix<'a>(session: &'a [Block], extra: &'a [(usize, Block)]) -> Vec<&'a Block> {
        let mut extra = extra.iter().peekable();
        let mut ordered: Vec<&Block> = Vec::with_capacity(session.len() + extra.len());
        for (index, block) in session.iter().enumerate() {
            while let Some((_, note)) = extra.next_if(|(anchor, _)| *anchor <= index) {
                ordered.push(note);
            }
            ordered.push(block);
        }
        ordered.extend(extra.map(|(_, note)| note));
        ordered
    }

    /// The same source blocks as the terminal view, before cell layout.
    pub(super) fn surface_blocks(&self) -> Vec<&Block> {
        let mut visible = Self::ordered_prefix(&self.session, &self.extra);
        visible.extend(self.live_user.iter());
        visible.extend(self.turn.iter());
        visible.extend(self.live_assistant.iter());
        visible.extend(self.queued.iter());
        visible
    }

    /// Only the current live turn (without undelivered queue entries), or
    /// the most recent committed turn. A compact alternate view can rebuild
    /// its own limited caption without scanning/cloning the full transcript.
    pub(super) fn talk_blocks(&self) -> impl Iterator<Item = &Block> {
        let start = if self.live_user.is_some() {
            self.session.len()
        } else {
            self.session
                .iter()
                .rposition(|block| matches!(block.kind, BlockKind::User(_)))
                .unwrap_or(self.session.len())
        };
        self.session[start..]
            .iter()
            .chain(self.live_user.iter())
            .chain(self.turn.iter())
            .chain(self.live_assistant.iter())
    }

    pub fn set_session(&mut self, blocks: Vec<Block>) {
        self.session_has_chat = blocks.iter().any(|b| {
            matches!(
                b.kind,
                BlockKind::User(_) | BlockKind::Assistant { .. } | BlockKind::Tool { .. }
            )
        });
        self.session = blocks;
        self.mark_dirty();
    }

    pub fn shows_reasoning(&self) -> bool {
        self.show_reasoning
    }

    pub fn set_show_reasoning(&mut self, show: bool) {
        if self.show_reasoning != show {
            self.show_reasoning = show;
            self.mark_dirty();
        }
    }

    pub fn set_banner(&mut self, banner: Option<Block>) {
        self.banner = banner;
        self.mark_dirty();
    }

    pub fn expand_tools(&self) -> bool {
        self.expand_tools
    }

    pub fn set_expand_tools(&mut self, expand: bool) {
        if self.expand_tools != expand {
            self.expand_tools = expand;
            self.tool_expansion.clear();
            self.mark_dirty();
        }
    }

    /// Toggle the output of just the tool owning a rendered transcript line.
    pub fn toggle_tool_on_line(&mut self, row: usize) -> Option<String> {
        let id = self
            .tool_rows
            .iter()
            .find(|(range, _)| range.contains(&row))?
            .1
            .clone();
        self.toggle_tool(&id);
        Some(id)
    }

    pub fn toggle_tool(&mut self, id: &str) {
        let expanded = self
            .tool_expansion
            .get(id)
            .copied()
            .unwrap_or(self.expand_tools);
        if expanded == self.expand_tools {
            self.tool_expansion.insert(id.to_owned(), !expanded);
        } else {
            self.tool_expansion.remove(id);
        }
        let new_output = self.new_output;
        self.mark_dirty();
        self.new_output = new_output;
    }

    pub fn tool_range(&self, id: &str) -> Option<std::ops::Range<usize>> {
        self.tool_rows
            .iter()
            .find(|(_, tool)| tool == id)
            .map(|(range, _)| range.clone())
    }

    /// Put a match near the middle without re-entering follow mode at the end.
    pub fn reveal_line(&mut self, row: usize) {
        self.follow = false;
        self.scroll = row.saturating_sub(self.viewport / 2).min(self.max_scroll());
    }

    /// True while nothing but the banner would render.
    pub fn is_empty(&self) -> bool {
        self.session.is_empty()
            && self.extra.is_empty()
            && self.turn.is_empty()
            && self.live_user.is_none()
            && self.live_assistant.is_none()
    }

    pub fn clear_view(&mut self) {
        self.session.clear();
        self.session_has_chat = false;
        self.extra.clear();
        self.turn.clear();
        self.turn_notes.clear();
        self.turn_session_notes.clear();
        self.live_user = None;
        self.live_assistant = None;
        self.tool_expansion.clear();
        self.follow = true;
        self.new_output = false;
        self.scroll = 0;
        self.mark_dirty();
    }

    /// A local note. During a live turn it renders in the turn, where it
    /// happened (a permission question below the prompt and the running
    /// tool, not above them), and stays there once the turn is committed.
    pub fn push_note(&mut self, title: impl Into<String>, body: impl Into<String>, is_error: bool) {
        let note = Block::note(title, body, is_error);
        if self.live_user.is_some() {
            self.turn_notes.push(self.turn.len());
            self.turn.push(note);
            self.mark_tail_dirty();
            return;
        }
        let anchor = self.session.len();
        self.insert_extra(anchor, note);
        self.mark_dirty();
    }

    /// Keep `extra` ordered by anchor (stable, so equal anchors keep their
    /// push order).
    fn insert_extra(&mut self, anchor: usize, note: Block) {
        let at = self.extra.partition_point(|(other, _)| *other <= anchor);
        self.extra.insert(at, (anchor, note));
    }

    /// Move the live turn's notes into `extra`, anchored after the turn's
    /// user message and the blocks that preceded each note, which is where
    /// the committed session will show the same steps.
    fn keep_turn_notes(&mut self) {
        let notes = std::mem::take(&mut self.turn_notes);
        for index in notes {
            let Some(note) = self.turn.get(index).cloned() else {
                continue;
            };
            // Local notes are not session blocks. Harness notes that were
            // also recorded are, and must count, or the local note lands
            // above the step it followed.
            let before = self.turn[..index]
                .iter()
                .enumerate()
                .filter(|(position, block)| {
                    !matches!(block.kind, BlockKind::Note { .. })
                        || self.turn_session_notes.contains(position)
                })
                .count();
            let anchor = self.turn_base + usize::from(self.live_user.is_some()) + before;
            self.insert_extra(anchor, note);
        }
        self.turn_session_notes.clear();
    }

    pub fn begin_turn(&mut self, user_text: &str) {
        self.keep_turn_notes();
        self.turn.clear();
        self.turn_cache.clear();
        self.turn_base = self.session.len();
        self.live_assistant = None;
        self.live_user = Some(Block::user(user_text));
        self.live_user_cache = None;
        self.follow = true;
        self.new_output = false;
        self.mark_tail_dirty();
    }

    pub fn text_delta(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let block = self
            .live_assistant
            .get_or_insert_with(|| Block::assistant(String::new(), None));
        if let BlockKind::Assistant { text, .. } = &mut block.kind {
            text.push_str(delta);
        }
        self.mark_tail_dirty();
    }

    /// Drop the last `chars` characters of the streaming reply (a failed
    /// model call that is being retried).
    pub fn discard_text(&mut self, chars: usize) {
        if let Some(block) = self.live_assistant.as_mut()
            && let BlockKind::Assistant { text, .. } = &mut block.kind
        {
            crate::turn_text::discard_suffix(text, chars);
            self.mark_tail_dirty();
        }
    }

    pub fn reasoning_delta(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let block = self
            .live_assistant
            .get_or_insert_with(|| Block::assistant(String::new(), None));
        if let BlockKind::Assistant { reasoning, .. } = &mut block.kind {
            reasoning.get_or_insert_with(String::new).push_str(delta);
        }
        self.mark_tail_dirty();
    }

    fn flush_live_assistant(&mut self) {
        if let Some(block) = self.live_assistant.take()
            && !assistant_is_empty(&block)
        {
            self.turn.push(block);
        }
    }

    pub fn tool_started(&mut self, call_id: &str, name: &str, summary: &str) {
        self.flush_live_assistant();
        self.turn.push(Block::tool(
            Some(call_id.to_string()),
            name,
            summary,
            ToolStatus::Running,
            None,
            String::new(),
            None,
        ));
        self.mark_tail_dirty();
    }

    /// The latest output of a running call, shown under its row.
    pub fn tool_progress(&mut self, call_id: &str, tail: &str) {
        let Some(index) = self.turn.iter().rposition(|block| {
            matches!(&block.kind, BlockKind::Tool { call_id: Some(id), status: ToolStatus::Running, .. } if id == call_id)
        }) else {
            return;
        };
        if let BlockKind::Tool { preview, .. } = &mut self.turn[index].kind {
            if preview == tail {
                return;
            }
            *preview = tail.to_string();
        }
        if let Some(slot) = self.turn_cache.get_mut(index) {
            *slot = None;
        }
        self.mark_tail_dirty();
    }

    pub fn tool_finished(
        &mut self,
        call_id: &str,
        name: &str,
        is_error: bool,
        duration_ms: u64,
        preview: &str,
        artifact: Option<String>,
    ) {
        let status = if is_error {
            ToolStatus::Error
        } else {
            ToolStatus::Ok
        };
        let existing = self.turn.iter().rposition(|block| {
            matches!(&block.kind, BlockKind::Tool { call_id: Some(id), .. } if id == call_id)
        });
        if let Some(index) = existing {
            if let Some(slot) = self.turn_cache.get_mut(index) {
                *slot = None;
            }
            let block = &mut self.turn[index];
            if let BlockKind::Tool {
                status: slot,
                duration_ms: duration,
                preview: preview_slot,
                artifact: artifact_slot,
                ..
            } = &mut block.kind
            {
                *slot = status;
                *duration = Some(duration_ms);
                *preview_slot = preview.to_string();
                *artifact_slot = artifact;
            }
        } else {
            self.turn.push(Block::tool(
                Some(call_id.to_string()),
                name,
                "",
                status,
                Some(duration_ms),
                preview,
                artifact,
            ));
        }
        self.mark_tail_dirty();
    }

    /// Show unsent instructions and their two separate destinations.
    pub fn set_queued(&mut self, steering: &[String], follow_up: &[String]) {
        if self.queued_text == steering && self.follow_up_text == follow_up {
            return;
        }
        self.queued_text = steering.to_vec();
        self.follow_up_text = follow_up.to_vec();
        // One note per destination, so several pending messages read as a
        // list under a single header instead of a header per message.
        let lane = |when: &str, texts: &[String]| {
            let body = if texts.len() == 1 {
                texts[0].clone()
            } else {
                texts
                    .iter()
                    .enumerate()
                    .map(|(index, text)| format!("{}. {}", index + 1, text.trim()))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let count = if texts.len() > 1 {
                format!(" ({})", texts.len())
            } else {
                String::new()
            };
            Block::note(format!("queued · {when}{count} · Alt+Q"), body, false)
        };
        self.queued = [("this turn", steering), ("next turn", follow_up)]
            .into_iter()
            .filter(|(_, texts)| !texts.is_empty())
            .map(|(when, texts)| lane(when, texts))
            .collect();
        self.mark_tail_dirty();
    }

    /// A queued message reached the model: it becomes a user message in the
    /// running turn.
    pub fn steered(&mut self, text: &str) {
        self.flush_live_assistant();
        self.turn.push(Block::user(text));
        self.mark_tail_dirty();
    }

    pub fn turn_error(&mut self, code: &str, message: &str) {
        self.turn.push(Block::error(code, message));
        self.mark_tail_dirty();
    }

    pub fn turn_note(&mut self, title: &str, body: &str, is_error: bool) {
        self.turn.push(Block::note(title, body, is_error));
        self.mark_tail_dirty();
    }

    /// A harness note that is also written to the session (a recorded notice
    /// or a compaction). It occupies a session block, so a later local note
    /// must count it when choosing its anchor.
    pub fn turn_note_recorded(&mut self, title: &str, body: &str, is_error: bool) {
        self.turn_session_notes.push(self.turn.len());
        self.turn.push(Block::note(title, body, is_error));
        self.mark_tail_dirty();
    }

    pub fn finish_turn(&mut self) {
        if !self.turn_notes.is_empty() {
            self.keep_turn_notes();
            self.mark_dirty();
        }
        self.turn_session_notes.clear();
        self.turn.clear();
        self.turn_cache.clear();
        self.live_user = None;
        self.live_user_cache = None;
        self.live_assistant = None;
        self.mark_tail_dirty();
    }

    /// The stable prefix changed: rebuild everything on the next frame.
    pub fn mark_dirty(&mut self) {
        self.revision += 1;
        self.dirty = true;
        self.tail_dirty = true;
        if !self.follow {
            self.new_output = true;
        }
    }

    /// Only the live turn changed: the prefix lines are reused.
    fn mark_tail_dirty(&mut self) {
        self.revision += 1;
        self.tail_dirty = true;
        if !self.follow {
            self.new_output = true;
        }
    }

    /// Read by the native Tern view, which exists only on Unix.
    #[cfg(unix)]
    pub(super) fn revision(&self) -> (u64, u64) {
        (self.generation, self.revision)
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty || self.tail_dirty
    }

    /// Rebuild wrapped lines when anything changed. The stable prefix is only
    /// re-rendered when it (or the width, theme, or display switches)
    /// changed; while a reply streams only the live turn is rebuilt, and the
    /// turn's finished blocks come from a per-block cache.
    pub fn prepare(&mut self, width: usize, theme: &Theme, show_reasoning: bool) {
        if width == 0 {
            return;
        }
        if show_reasoning != self.show_reasoning {
            self.show_reasoning = show_reasoning;
            self.dirty = true;
        }
        let theme_key = theme_key(theme);
        if width != self.built_width || theme_key != self.built_theme {
            self.dirty = true;
        }
        // The welcome illustration is not a historical message. Rebuild the
        // stable prefix once at the transition, never per streamed delta.
        let compact = self.session_has_chat || self.live_user.is_some();
        if self.compact_banner != compact {
            self.compact_banner = compact;
            self.dirty = true;
        }
        if !self.dirty && !self.tail_dirty {
            return;
        }
        let opts = RenderOpts {
            show_reasoning: self.show_reasoning,
            expand_tools: self.expand_tools,
            live: false,
        };
        let tool_opts = |block: &Block| {
            let expand_tools = block_tool_id(block)
                .and_then(|id| self.tool_expansion.get(id))
                .copied()
                .unwrap_or(opts.expand_tools);
            RenderOpts {
                expand_tools,
                ..opts
            }
        };
        if self.dirty {
            self.tool_rows.clear();
            self.block_rows.clear();
            let mut lines = Vec::new();
            if let Some(banner) = &self.banner {
                if compact && let BlockKind::Banner { rows, .. } = &banner.kind {
                    // Preserve actual setup facts; surrender art and general help.
                    for (_, value, warn) in rows {
                        let role = if *warn { Role::Warning } else { Role::Muted };
                        let value = crate::sanitize::display(value);
                        lines.extend(
                            wrap_plain(&value, width)
                                .into_iter()
                                .map(|s| Line::styled(s, theme.style(role))),
                        );
                    }
                } else {
                    lines.extend(render_block(banner, width, theme, opts));
                }
            }
            // Session blocks in order, with notes placed at their anchors.
            let ordered = Self::ordered_prefix(&self.session, &self.extra);
            let mut previous: Option<&Block> = None;
            for block in &ordered {
                if !lines.is_empty() && !groups_with(previous, block) {
                    lines.push(Line::raw(""));
                }
                let start = lines.len();
                lines.extend(render_block(block, width, theme, tool_opts(block)));
                self.block_rows.push(start..lines.len());
                if let Some(id) = block_tool_id(block) {
                    self.tool_rows.push((start..lines.len(), id.to_owned()));
                }
                previous = Some(block);
            }
            self.prefix_last = previous.cloned();
            self.prefix_len = lines.len();
            self.lines = lines;
            self.turn_cache.clear();
            self.live_user_cache = None;
        } else {
            self.lines.truncate(self.prefix_len);
            self.block_rows
                .truncate(self.session.len() + self.extra.len());
            self.tool_rows
                .retain(|(range, _)| range.start < self.prefix_len);
        }

        // The live user message precedes the turn's tool and text blocks.
        let mut lines = std::mem::take(&mut self.lines);
        let mut previous = self.prefix_last.as_ref();
        let separate = |lines: &mut Vec<Line<'static>>, previous: Option<&Block>, block: &Block| {
            if !lines.is_empty() && !groups_with(previous, block) {
                lines.push(Line::raw(""));
            }
        };
        if let Some(user) = &self.live_user {
            let rendered = self
                .live_user_cache
                .get_or_insert_with(|| render_block(user, width, theme, opts));
            separate(&mut lines, previous, user);
            let start = lines.len();
            lines.extend(rendered.iter().cloned());
            self.block_rows.push(start..lines.len());
            previous = Some(user);
        }
        self.turn_cache.resize(self.turn.len(), None);
        for (block, cached) in self.turn.iter().zip(self.turn_cache.iter_mut()) {
            let rendered =
                cached.get_or_insert_with(|| render_block(block, width, theme, tool_opts(block)));
            separate(&mut lines, previous, block);
            let start = lines.len();
            lines.extend(rendered.iter().cloned());
            self.block_rows.push(start..lines.len());
            if let Some(id) = block_tool_id(block) {
                self.tool_rows.push((start..lines.len(), id.to_owned()));
            }
            previous = Some(block);
        }
        if let Some(block) = &self.live_assistant {
            separate(&mut lines, previous, block);
            let start = lines.len();
            lines.extend(render_live_assistant(
                block,
                width,
                theme,
                &theme_key,
                RenderOpts { live: true, ..opts },
                &mut self.live_markdown,
            ));
            self.block_rows.push(start..lines.len());
            previous = Some(block);
        }
        for block in &self.queued {
            separate(&mut lines, previous, block);
            let start = lines.len();
            lines.extend(render_block(block, width, theme, opts));
            self.block_rows.push(start..lines.len());
            previous = Some(block);
        }
        let _ = previous;
        self.lines = lines;
        self.built_width = width;
        self.built_theme = theme_key;
        self.dirty = false;
        self.tail_dirty = false;
        if self.follow {
            self.scroll = self.max_scroll();
        } else {
            self.scroll = self.scroll.min(self.max_scroll());
        }
    }

    pub fn width(&self) -> usize {
        self.built_width
    }

    pub fn lines(&self) -> &[Line<'static>] {
        &self.lines
    }

    pub fn set_viewport(&mut self, height: usize) {
        self.viewport = height;
    }

    fn max_scroll(&self) -> usize {
        self.lines.len().saturating_sub(self.viewport.max(1))
    }

    pub fn scroll_for(&self, viewport: usize) -> usize {
        let max = self.lines.len().saturating_sub(viewport.max(1));
        if self.follow {
            max
        } else {
            self.scroll.min(max)
        }
    }

    pub fn scroll_up(&mut self, lines: usize) {
        let top = self.scroll_for(self.viewport);
        self.follow = false;
        self.scroll = top.saturating_sub(lines);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        let top = self.scroll_for(self.viewport);
        let max = self.max_scroll();
        let next = (top + lines).min(max);
        self.scroll = next;
        if next >= max {
            self.follow = true;
            self.new_output = false;
        }
    }

    /// Half a viewport, the step for PgUp/PgDn.
    pub fn page(&self) -> usize {
        (self.viewport / 2).max(3)
    }

    /// Lines above and below the visible window.
    pub fn hidden_lines(&self) -> (usize, usize) {
        let top = self.scroll_for(self.viewport);
        let below = self.lines.len().saturating_sub(top + self.viewport.max(1));
        (top, below)
    }

    pub fn scroll_home(&mut self) {
        self.follow = false;
        self.scroll = 0;
    }

    pub fn scroll_end(&mut self) {
        self.follow = true;
        self.new_output = false;
        self.scroll = self.max_scroll();
    }
}

/// Build display blocks for the active branch, hiding entries at or before
/// `floor_seq` (`/clear`).
pub fn blocks_from_session_after(session: &Session, floor_seq: u64) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut calls: HashMap<String, (String, String)> = HashMap::new();
    let mut recap: Option<TurnRecap> = None;
    for entry in session.branch_entries() {
        if entry.seq <= floor_seq {
            continue;
        }
        match &entry.kind {
            // A gate or guard instruction is the harness speaking, not the
            // user: it shows as a harness note inside the running turn.
            EntryKind::User(data) if crate::context::compact::is_harness_message(&data.content) => {
                let text = data.content.trim_start();
                let text = text
                    .strip_prefix(crate::context::compact::HARNESS_PREFIX)
                    .or_else(|| text.strip_prefix(crate::context::compact::LEGACY_HARNESS_PREFIX))
                    .unwrap_or(text)
                    .trim();
                let (title, body) = text.split_once(": ").unwrap_or(("harness", text));
                blocks.push(Block {
                    kind: BlockKind::Note {
                        title: title.to_string(),
                        body: body.to_string(),
                        is_error: false,
                    },
                    ts: Some(entry.ts),
                });
            }
            EntryKind::User(data) => {
                if let Some(done) = recap.take() {
                    done.push_into(&mut blocks);
                }
                recap = Some(TurnRecap::new(entry.ts));
                // Images show as name and size, never bytes.
                let mut text = data.content.clone();
                for attachment in &data.attachments {
                    if let Some(image) = &attachment.image {
                        let how = match &attachment.described_by {
                            Some(model) => format!(" · described by {model}"),
                            None => String::new(),
                        };
                        text.push_str(&format!(
                            "\n[image {} · {}{how}]",
                            attachment.path,
                            image.summary()
                        ));
                    }
                }
                blocks.push(Block {
                    kind: BlockKind::User(text),
                    ts: Some(entry.ts),
                });
            }
            EntryKind::Assistant(data) => {
                if let Some(list) = &data.tool_calls {
                    for call in list {
                        calls.insert(
                            call.id.clone(),
                            (call.name.clone(), summarize_arguments(&call.arguments)),
                        );
                    }
                }
                let text = data.content.clone().unwrap_or_default();
                let reasoning = data.reasoning.clone().filter(|r| !r.trim().is_empty());
                if !text.trim().is_empty() || reasoning.is_some() {
                    blocks.push(Block {
                        kind: BlockKind::Assistant { text, reasoning },
                        ts: Some(entry.ts),
                    });
                }
            }
            EntryKind::ToolResult(data) => {
                let (name, summary) = calls
                    .get(&data.call_id)
                    .cloned()
                    .unwrap_or_else(|| ("tool".to_string(), data.call_id.clone()));
                if let Some(recap) = &mut recap {
                    recap.tools += 1;
                    if data.is_error {
                        recap.failed += 1;
                    } else if is_edit_tool(&name) {
                        recap.edited.insert(summary.clone());
                    }
                }
                blocks.push(Block {
                    kind: BlockKind::Tool {
                        call_id: Some(data.call_id.clone()),
                        name,
                        summary,
                        status: if data.is_error {
                            ToolStatus::Error
                        } else {
                            ToolStatus::Ok
                        },
                        duration_ms: None,
                        preview: preview_text(crate::text::tool_body(&data.content), 2000, 40),
                        artifact: data.artifact.clone(),
                    },
                    ts: None,
                });
            }
            EntryKind::Compaction(data) => blocks.push(Block {
                kind: BlockKind::Compaction {
                    reason: data.reason.clone(),
                    summary: data.summary.clone(),
                    tokens_before: Some(data.tokens_before),
                },
                ts: Some(entry.ts),
            }),
            EntryKind::Error(data) => blocks.push(Block {
                kind: BlockKind::Error {
                    code: data.code.clone(),
                    message: data.message.clone(),
                },
                ts: Some(entry.ts),
            }),
            EntryKind::Session(_) | EntryKind::Checkout(_) | EntryKind::Custom(_) => {}
        }
        if let Some(recap) = &mut recap {
            recap.last = entry.ts;
        }
    }
    if let Some(done) = recap {
        done.push_into(&mut blocks);
    }
    blocks
}

/// A block that is only collapsed reasoning: one line, part of the work.
fn is_bare_thought(block: &Block) -> bool {
    matches!(&block.kind, BlockKind::Assistant { text, .. } if text.trim().is_empty())
}

/// Tool rows and the thoughts between them read as one group of work, so
/// they sit on consecutive lines; everything else gets a blank line.
fn groups_with(previous: Option<&Block>, next: &Block) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    let is_work =
        |block: &Block| matches!(block.kind, BlockKind::Tool { .. }) || is_bare_thought(block);
    is_work(previous) && is_work(next)
}

fn is_edit_tool(name: &str) -> bool {
    matches!(name, "edit" | "write" | "patch")
}

/// Accumulates one user turn while building blocks from the session.
struct TurnRecap {
    start: DateTime<Utc>,
    last: DateTime<Utc>,
    tools: usize,
    failed: usize,
    edited: std::collections::HashSet<String>,
}

impl TurnRecap {
    fn new(start: DateTime<Utc>) -> Self {
        TurnRecap {
            start,
            last: start,
            tools: 0,
            failed: 0,
            edited: Default::default(),
        }
    }

    /// Only turns that did work get a recap; a plain question and answer
    /// needs none.
    fn push_into(self, blocks: &mut Vec<Block>) {
        if self.tools == 0 {
            return;
        }
        let seconds = (self.last - self.start).num_seconds();
        blocks.push(Block {
            kind: BlockKind::TurnSummary {
                seconds: (seconds >= 0).then_some(seconds),
                tools: self.tools,
                failed: self.failed,
                edited: self.edited.len(),
            },
            ts: None,
        });
    }
}

pub fn blocks_from_session(session: &Session) -> Vec<Block> {
    blocks_from_session_after(session, 0)
}

/// A short label for a call's arguments: the one argument that says what
/// the call is about (a path, a command, a pattern), plus a line range when
/// there is one. Falls back to `key=value` pairs.
fn summarize_arguments(value: &serde_json::Value) -> String {
    let serde_json::Value::Object(map) = value else {
        return one_line(&value.to_string(), 90);
    };
    let text = |key: &str| map.get(key).and_then(|value| value.as_str());
    let number = |key: &str| map.get(key).and_then(|value| value.as_u64());
    if let Some(name) = text("name")
        && map.keys().all(|key| key == "name" || key == "reference")
    {
        return one_line(
            &match text("reference") {
                Some(reference) => format!("{name} › {reference}"),
                None => name.to_string(),
            },
            90,
        );
    }
    let primary = [
        "path", "command", "pattern", "query", "url", "action", "artifact", "text",
    ]
    .iter()
    .find_map(|key| text(key));
    let Some(primary) = primary else {
        let pairs = map
            .iter()
            .map(|(key, value)| match value {
                serde_json::Value::String(text) => format!("{key}={text}"),
                other => format!("{key}={other}"),
            })
            .collect::<Vec<_>>()
            .join(" ");
        return one_line(&pairs, 90);
    };
    let range = match (
        number("start").or(number("offset")),
        number("end"),
        number("limit"),
    ) {
        (Some(start), Some(end), _) => format!(" · lines {start}–{end}"),
        (Some(start), None, Some(limit)) => {
            format!(" · lines {start}–{}", start + limit.saturating_sub(1))
        }
        (None, None, Some(limit)) => format!(" · first {limit} lines"),
        _ => String::new(),
    };
    one_line(&format!("{primary}{range}"), 90)
}

fn preview_text(text: &str, max_chars: usize, max_lines: usize) -> String {
    let mut out = String::new();
    for (index, line) in text.lines().enumerate() {
        if index >= max_lines {
            out.push('…');
            break;
        }
        if index > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }
    if out.chars().count() > max_chars {
        out = out.chars().take(max_chars).collect::<String>() + "…";
    }
    out
}

/// Render a slice of blocks into wrapped lines. Public for tests.
/// Cache key for the theme the transcript was styled with.
fn theme_key(theme: &Theme) -> String {
    format!(
        "{}:{:?}:{:?}",
        theme.name,
        theme.color(Role::Fg),
        theme.color(Role::Accent)
    )
}

pub fn blocks_to_lines(
    blocks: &[Block],
    width: usize,
    theme: &Theme,
    show_reasoning: bool,
) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut lines = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        if index > 0 {
            lines.push(Line::raw(""));
        }
        let opts = RenderOpts {
            show_reasoning,
            expand_tools: false,
            live: false,
        };
        lines.extend(render_block(block, width, theme, opts));
    }
    lines
}

/// Rendering switches shared by every block.
#[derive(Debug, Clone, Copy)]
struct RenderOpts {
    show_reasoning: bool,
    expand_tools: bool,
    /// The block is still streaming.
    live: bool,
}

/// Width of the glyph column every block starts with.
const GUTTER: usize = 2;
/// Collapsed tool output: lines shown for successes, failures, and diffs.
const PREVIEW_OK: usize = 3;
const PREVIEW_ERROR: usize = 6;
const PREVIEW_DIFF: usize = 12;

/// Prefix the first line with `marker` and indent the rest to match.
fn with_gutter(marker: Span<'static>, body: Vec<Line<'static>>) -> Vec<Line<'static>> {
    if body.is_empty() {
        return vec![Line::from(vec![marker])];
    }
    body.into_iter()
        .enumerate()
        .map(|(index, line)| {
            let lead = if index == 0 {
                marker.clone()
            } else {
                Span::raw(" ".repeat(GUTTER))
            };
            let style = line.style;
            let mut spans = vec![lead];
            spans.extend(line.spans);
            Line::from(spans).style(style)
        })
        .collect()
}

/// Hang `body` under a block's head line with the `⎿` connector.
fn hang(body: Vec<Line<'static>>, theme: &Theme) -> Vec<Line<'static>> {
    let connector = Span::styled("⎿ ", theme.style(Role::Border));
    with_gutter(connector, body)
        .into_iter()
        .map(|line| {
            let style = line.style;
            let mut spans = vec![Span::raw(" ".repeat(GUTTER))];
            spans.extend(line.spans);
            Line::from(spans).style(style)
        })
        .collect()
}

fn plain_lines(text: &str, width: usize, style: ratatui::style::Style) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for raw in text.lines() {
        for wrapped in wrap_plain(raw, width) {
            lines.push(Line::styled(wrapped, style));
        }
    }
    lines
}

/// A copy of `block` with every string made safe to paint, or `None` when it
/// already is (the common case, which then costs one scan and no clone).
fn sanitized(block: &Block) -> Option<Block> {
    use crate::sanitize::{display, needs_cleaning as dirty};
    use std::borrow::Cow;
    fn clean(text: &mut String) {
        if let Cow::Owned(fixed) = display(text) {
            *text = fixed;
        }
    }
    let needs = match &block.kind {
        BlockKind::User(text) => dirty(text),
        BlockKind::Assistant { text, reasoning } => {
            dirty(text) || reasoning.as_deref().is_some_and(dirty)
        }
        BlockKind::Tool {
            name,
            summary,
            preview,
            artifact,
            ..
        } => {
            dirty(name)
                || dirty(summary)
                || dirty(preview)
                || artifact.as_deref().is_some_and(dirty)
        }
        BlockKind::Error { code, message } => dirty(code) || dirty(message),
        BlockKind::Compaction {
            reason, summary, ..
        } => dirty(reason) || dirty(summary),
        BlockKind::Note { title, body, .. } => dirty(title) || dirty(body),
        BlockKind::TurnSummary { .. } => false,
        BlockKind::Banner { title, rows, hint } => {
            dirty(title)
                || dirty(hint)
                || rows
                    .iter()
                    .any(|(key, value, _)| dirty(key) || dirty(value))
        }
    };
    if !needs {
        return None;
    }
    let mut block = block.clone();
    match &mut block.kind {
        BlockKind::User(text) => clean(text),
        BlockKind::Assistant { text, reasoning } => {
            clean(text);
            if let Some(reasoning) = reasoning {
                clean(reasoning);
            }
        }
        BlockKind::Tool {
            name,
            summary,
            preview,
            artifact,
            ..
        } => {
            clean(name);
            clean(summary);
            clean(preview);
            if let Some(artifact) = artifact {
                clean(artifact);
            }
        }
        BlockKind::Error { code, message } => {
            clean(code);
            clean(message);
        }
        BlockKind::Compaction {
            reason, summary, ..
        } => {
            clean(reason);
            clean(summary);
        }
        BlockKind::Note { title, body, .. } => {
            clean(title);
            clean(body);
        }
        BlockKind::TurnSummary { .. } => {}
        BlockKind::Banner { title, rows, hint } => {
            clean(title);
            clean(hint);
            for (key, value, _) in rows {
                clean(key);
                clean(value);
            }
        }
    }
    Some(block)
}

fn render_block(
    block: &Block,
    width: usize,
    theme: &Theme,
    opts: RenderOpts,
) -> Vec<Line<'static>> {
    let cleaned = sanitized(block);
    let block = cleaned.as_ref().unwrap_or(block);
    let width = width.max(GUTTER + 1);
    let inner = width - GUTTER;
    match &block.kind {
        BlockKind::User(text) => {
            let bar = Span::styled("▌ ", theme.style(Role::User));
            let mut lines = Vec::new();
            for raw in text.lines() {
                for wrapped in wrap_plain(raw, inner) {
                    lines.push(Line::from(vec![
                        bar.clone(),
                        Span::styled(wrapped, theme.style(Role::Fg)),
                    ]));
                }
            }
            if lines.is_empty() {
                lines.push(Line::from(vec![bar]));
            }
            lines
        }
        BlockKind::Assistant { text, reasoning } => {
            assistant_lines(text, reasoning.as_deref(), inner, theme, opts, |text| {
                assistant_markdown(text, inner, theme)
            })
        }
        BlockKind::Tool {
            name,
            summary,
            status,
            duration_ms,
            preview,
            artifact,
            ..
        } => tool_lines(
            ToolView {
                name,
                summary,
                status: *status,
                duration_ms: *duration_ms,
                preview,
                artifact: artifact.as_deref(),
            },
            width,
            theme,
            opts.expand_tools,
        ),
        BlockKind::Error { code, message } => {
            let head = Line::from(vec![
                Span::styled("Error", theme.bold(Role::Error)),
                Span::styled(format!(" · {code}"), theme.style(Role::Muted)),
            ]);
            let mut lines = with_gutter(Span::styled("✗ ", theme.bold(Role::Error)), vec![head]);
            let body = plain_lines(
                message,
                inner.saturating_sub(GUTTER).max(1),
                theme.style(Role::Error),
            );
            lines.extend(hang(body, theme));
            lines
        }
        BlockKind::Compaction {
            reason,
            summary,
            tokens_before,
        } => {
            let mut head = vec![
                Span::styled("Context compacted", theme.bold(Role::Accent)),
                Span::styled(format!(" · {reason}"), theme.style(Role::Muted)),
            ];
            if let Some(tokens) = tokens_before {
                head.push(Span::styled(
                    format!(
                        " · {} before",
                        crate::ui::widgets::format_tokens(*tokens as u32)
                    ),
                    theme.style(Role::Muted),
                ));
            }
            let mut lines = with_gutter(
                Span::styled("≡ ", theme.style(Role::Accent)),
                vec![Line::from(head)],
            );
            let limit = if opts.expand_tools { 12 } else { 2 };
            let body: Vec<Line<'static>> = plain_lines(
                summary,
                inner.saturating_sub(GUTTER).max(1),
                theme.style(Role::Muted),
            );
            lines.extend(hang(
                truncate_body(
                    body,
                    limit,
                    inner.saturating_sub(GUTTER).max(1),
                    false,
                    theme,
                ),
                theme,
            ));
            lines
        }
        BlockKind::Note {
            title,
            body,
            is_error,
        } => {
            // Notes are the harness speaking: Hati's color.
            let (glyph, role) = if *is_error {
                ("✗ ", Role::Error)
            } else {
                ("◑ ", Role::Moon)
            };
            let mut content = vec![Line::styled(title.clone(), theme.bold(role))];
            content.extend(plain_lines(body, inner, theme.style(Role::Fg)));
            with_gutter(Span::styled(glyph, theme.style(role)), content)
        }
        BlockKind::TurnSummary {
            seconds,
            tools,
            failed,
            edited,
        } => {
            let mut parts = Vec::new();
            if let Some(seconds) = seconds {
                parts.push(format!("Worked for {}", elapsed_label(*seconds as u64)));
            }
            parts.push(format!(
                "{tools} tool call{}",
                if *tools == 1 { "" } else { "s" }
            ));
            if *edited > 0 {
                parts.push(format!(
                    "{edited} file{} changed",
                    if *edited == 1 { "" } else { "s" }
                ));
            }
            let mut spans = vec![Span::styled(parts.join(" · "), theme.style(Role::Muted))];
            if *failed > 0 {
                spans.push(Span::styled(" · ", theme.style(Role::Muted)));
                spans.push(Span::styled(
                    format!("{failed} failed"),
                    theme.style(Role::Warning),
                ));
            }
            with_gutter(
                Span::styled("◑ ", theme.style(Role::Moon)),
                vec![Line::from(spans)],
            )
        }
        BlockKind::Banner { title, rows, hint } => banner_lines(title, rows, hint, width, theme),
    }
}

fn assistant_lines(
    text: &str,
    reasoning: Option<&str>,
    inner: usize,
    theme: &Theme,
    opts: RenderOpts,
    markdown: impl FnOnce(&str) -> Vec<Line<'static>>,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(reasoning) = reasoning.filter(|r| !r.trim().is_empty()) {
        // Still thinking: no answer text yet on a streaming block.
        let thinking = opts.live && text.trim().is_empty();
        lines.extend(reasoning_lines(
            reasoning,
            thinking,
            opts.show_reasoning,
            inner,
            theme,
        ));
    }
    if !text.trim().is_empty() {
        // Skoll's voice: the model speaks under the sun.
        let marker = Span::styled("● ", theme.style(Role::Sun));
        lines.extend(with_gutter(marker, markdown(text)));
    }
    lines
}

/// The streaming assistant block, with its settled Markdown reused.
fn render_live_assistant(
    block: &Block,
    width: usize,
    theme: &Theme,
    theme_key: &str,
    opts: RenderOpts,
    cache: &mut LiveMarkdown,
) -> Vec<Line<'static>> {
    let cleaned = sanitized(block);
    let block = cleaned.as_ref().unwrap_or(block);
    let BlockKind::Assistant { text, reasoning } = &block.kind else {
        return render_block(block, width, theme, opts);
    };
    let inner = width.max(GUTTER + 1) - GUTTER;
    assistant_lines(text, reasoning.as_deref(), inner, theme, opts, |text| {
        cache.render(text, inner, theme, theme_key)
    })
}

/// Markdown for a reply that is still streaming.
///
/// Re-parsing the whole reply every frame makes a long answer cost more the
/// longer it gets. Instead the reply is split at the last settled block
/// boundary: a blank line followed by a line that can only start a new
/// top-level block (a heading, a paragraph, or a code fence) outside any
/// fence. Text appended later can no longer change how the part before such
/// a boundary renders, so that head is rendered once and only the tail is
/// re-rendered per frame. `streamed_markdown_matches_a_full_render` checks
/// the result against `assistant_markdown` at every byte of a sample reply.
#[derive(Debug, Default, Clone)]
pub(crate) struct LiveMarkdown {
    width: usize,
    theme: String,
    /// The settled source; every call's text starts with it.
    head: String,
    /// `assistant_markdown(head)`, without trailing blank lines.
    lines: Vec<Line<'static>>,
    /// Whether `head` ends with a code fence.
    ends_with_fence: bool,
}

impl LiveMarkdown {
    fn render(
        &mut self,
        text: &str,
        width: usize,
        theme: &Theme,
        theme_key: &str,
    ) -> Vec<Line<'static>> {
        if self.width != width || self.theme != theme_key || !text.starts_with(self.head.as_str()) {
            *self = LiveMarkdown {
                width,
                theme: theme_key.to_string(),
                ..LiveMarkdown::default()
            };
        }
        if let Some(at) = settled_boundary(text, self.head.len()) {
            let segment = &text[self.head.len()..at];
            let mut rendered = assistant_markdown(segment, width, theme);
            trim_blank_tail(&mut rendered);
            join_segments(&mut self.lines, self.ends_with_fence, segment);
            self.lines.extend(rendered);
            self.ends_with_fence = ends_with_fence(segment);
            self.head.push_str(segment);
        }
        let tail = &text[self.head.len()..];
        let rendered = assistant_markdown(tail, width, theme);
        let mut out = self.lines.clone();
        // A tail that shows nothing yet (a lone `#`) adds no separator.
        if !tail.is_empty() && rendered.iter().all(|line| line.width() == 0) {
            return out;
        }
        join_segments(&mut out, self.ends_with_fence, tail);
        out.extend(rendered);
        out
    }
}

/// Add what `assistant_markdown` puts between two segments: one blank line
/// between prose blocks or between two fences, nothing between prose and a
/// fence.
fn join_segments(lines: &mut Vec<Line<'static>>, after_fence: bool, next: &str) {
    if !lines.is_empty() && after_fence == starts_with_fence(next) {
        lines.push(Line::raw(""));
    }
}

fn trim_blank_tail(lines: &mut Vec<Line<'static>>) {
    while lines.last().is_some_and(|line| line.width() == 0) {
        lines.pop();
    }
}

fn is_fence_line(line: &str) -> bool {
    line.trim_start().starts_with("```")
}

fn starts_with_fence(text: &str) -> bool {
    text.split('\n').next().is_some_and(is_fence_line)
}

/// Whether the last non-blank line of a balanced segment closes a fence.
fn ends_with_fence(text: &str) -> bool {
    text.split('\n')
        .rev()
        .find(|line| !line.trim().is_empty())
        .is_some_and(is_fence_line)
}

/// The latest offset after `from` where the reply can be split without
/// changing how either side renders (see [`LiveMarkdown`]). `from` is itself
/// such a boundary (or 0), so scanning starts outside any fence.
fn settled_boundary(text: &str, from: usize) -> Option<usize> {
    let mut best = None;
    let mut in_fence = false;
    let mut previous_blank = false;
    let mut content = false;
    let mut offset = from;
    for line in text[from..].split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let body = line.strip_suffix('\n').unwrap_or(line);
        let fence = is_fence_line(body);
        if !in_fence && previous_blank && content && starts_top_level_block(body, fence) {
            best = Some(start);
        }
        if fence {
            in_fence = !in_fence;
        }
        let blank = body.trim().is_empty();
        content |= !blank;
        previous_blank = blank;
    }
    best
}

/// Whether a line after a blank line can only begin a new top-level block:
/// a fence, a heading, or a paragraph. Lists, quotes, tables, indented code,
/// HTML, and link definitions are excluded, since they can continue or
/// reinterpret what came before.
fn starts_top_level_block(line: &str, fence: bool) -> bool {
    if fence {
        return true;
    }
    line.chars()
        .next()
        .is_some_and(|c| c.is_alphabetic() || matches!(c, '#' | '"' | '(' | '\''))
}

fn reasoning_lines(
    reasoning: &str,
    thinking: bool,
    expanded: bool,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let tokens = (reasoning.chars().count() as u64).div_ceil(4);
    let italic = theme.style(Role::Reasoning).add_modifier(Modifier::ITALIC);
    let label = if thinking { "thinking…" } else { "thought" };
    let head = vec![
        Span::styled(label, italic),
        Span::styled(format!(" · {tokens} tokens"), theme.style(Role::Muted)),
    ];
    let mut content = vec![Line::from(head)];
    if expanded {
        for raw in reasoning.trim().lines() {
            for wrapped in wrap_plain(raw, width.saturating_sub(2).max(1)) {
                content.push(Line::from(vec![
                    Span::styled("│ ", theme.style(Role::Border)),
                    Span::styled(wrapped, italic),
                ]));
            }
        }
    }
    with_gutter(Span::styled("∴ ", theme.style(Role::Reasoning)), content)
}

pub fn elapsed_label(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {:02}m", seconds / 3600, (seconds % 3600) / 60)
    }
}

fn duration_label(ms: u64) -> String {
    if ms >= 1000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

fn artifact_note(artifact: &str) -> String {
    let stem = Path::new(artifact)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(artifact);
    format!("[{stem}]")
}

/// Display name for a tool: `read` → `Read`, `repo_map` → `Repo map`.
fn tool_title(name: &str) -> String {
    let spaced = name.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

struct ToolView<'a> {
    name: &'a str,
    summary: &'a str,
    status: ToolStatus,
    duration_ms: Option<u64>,
    preview: &'a str,
    artifact: Option<&'a str>,
}

/// Tools whose successful output stays folded until ctrl+o.
fn quiet_when_collapsed(name: &str) -> bool {
    matches!(name, "read" | "recall" | "skill" | "todo" | "repo_map")
}

pub(crate) fn looks_like_diff(preview: &str) -> bool {
    let multi = preview.lines().nth(1).is_some();
    preview.lines().take(6).any(|line| {
        line.starts_with("@@")
            || line.starts_with("+++ ")
            || line.starts_with("--- ")
            || multi && (line.starts_with('+') || line.starts_with('-'))
    })
}

/// Fold a long body without losing the last line of a successful command
/// (typically the compiler/test summary). All output remains expandable.
fn truncate_body(
    mut body: Vec<Line<'static>>,
    limit: usize,
    width: usize,
    keep_tail: bool,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if body.len() > limit {
        let hidden = body.len() - limit;
        // A single short overflow stays an ordinary prefix preview, so
        // stepping through a folded command never exposes one extra line
        // just because it happened to be last. Keep the actual tail when
        // a long command has at least twice the normal preview's length.
        let end = if keep_tail && limit > 1 && body.len() >= limit.saturating_mul(2) {
            body.pop()
        } else {
            None
        };
        body.truncate(limit.saturating_sub(usize::from(end.is_some())));
        let label = format!(
            "… +{hidden} line{} · ctrl+o to expand",
            if hidden == 1 { "" } else { "s" }
        );
        let label = if UnicodeWidthStr::width(label.as_str()) > width {
            format!("… +{hidden} · ctrl+o")
        } else {
            label
        };
        body.push(Line::styled(
            clip_end(&label, width),
            theme.style(Role::Muted),
        ));
        body.extend(end);
    }
    body
}

fn tool_lines(tool: ToolView<'_>, width: usize, theme: &Theme, expand: bool) -> Vec<Line<'static>> {
    let inner = width.saturating_sub(GUTTER).max(1);
    let (glyph, role) = match tool.status {
        ToolStatus::Running => ("◐ ", Role::ToolRunning),
        ToolStatus::Ok => ("✓ ", Role::ToolOk),
        ToolStatus::Error => ("✗ ", Role::ToolError),
    };
    let title = tool_title(tool.name).replace('\n', " ");
    let summary = tool.summary.replace('\n', " ");
    let preview = tool.preview.trim_matches('\n');
    let diff = looks_like_diff(preview);
    let mut meta = String::new();
    match tool.status {
        ToolStatus::Running => meta.push_str(" · running…"),
        _ => {
            if let Some(ms) = tool.duration_ms {
                meta.push_str(&format!(" · {}", duration_label(ms)));
            }
        }
    }
    // Show the size of a file change at a glance, as in the Tern tool cards;
    // diff contents are still shown in the preview and expanded form.
    if diff && matches!(tool.name, "edit" | "write" | "patch" | "hunk") {
        let (mut added, mut removed) = (0, 0);
        for line in preview.lines() {
            if line.starts_with("+++") || line.starts_with("---") {
                continue;
            }
            if line.starts_with('+') {
                added += 1;
            }
            if line.starts_with('-') {
                removed += 1;
            }
        }
        if added + removed > 0 {
            let stat = format!(" · +{added} −{removed}");
            if inner
                > UnicodeWidthStr::width(meta.as_str()) + UnicodeWidthStr::width(stat.as_str()) + 16
            {
                meta.push_str(&stat);
            }
        }
    }
    // Archive IDs belong to the expanded view. If the header doesn't have
    // room, place the ID under it instead of hiding the call's target.
    let mut archive = None;
    if expand && let Some(artifact) = tool.artifact {
        let artifact = format!(" · {}", artifact_note(artifact)).replace('\n', " ");
        if inner
            > UnicodeWidthStr::width(meta.as_str()) + UnicodeWidthStr::width(artifact.as_str()) + 16
        {
            meta.push_str(&artifact);
        } else {
            archive = Some(artifact);
        }
    }
    // Reserve the state/duration at a normal width, but keep both the verb
    // and target legible if an MCP tool has a very long name.
    let meta_width = UnicodeWidthStr::width(meta.as_str());
    if meta_width + 6 > inner {
        meta.clear();
    }
    let room = inner.saturating_sub(UnicodeWidthStr::width(meta.as_str()));
    let title_width = UnicodeWidthStr::width(title.as_str());
    let title_budget = if summary.is_empty() || title_width + 4 <= room {
        room
    } else {
        (room / 2).max(1)
    };
    let title = clip_end(&title, title_budget);
    let mut head = vec![Span::styled(title, theme.bold(Role::Moon))];
    let left = room.saturating_sub(UnicodeWidthStr::width(head[0].content.as_ref()) + 1);
    if !summary.is_empty() && left > 0 {
        head.push(Span::raw(" "));
        head.push(Span::styled(
            clip_end(&summary, left),
            theme.style(Role::Fg),
        ));
    }
    head.push(Span::styled(meta, theme.style(Role::Muted)));
    let mut lines = with_gutter(
        Span::styled(glyph, theme.bold(role)),
        vec![Line::from(head)],
    );
    if let Some(archive) = archive {
        lines.extend(hang(
            vec![Line::styled(
                clip_end(
                    archive.trim_start_matches(" · "),
                    inner.saturating_sub(GUTTER).max(1),
                ),
                theme.style(Role::Muted),
            )],
            theme,
        ));
    }
    if tool.status == ToolStatus::Running {
        // A live tail of what the command prints, so a slow build does not
        // look hung.
        let tail = tool.preview.trim_matches('\n');
        if !tail.trim().is_empty() {
            let body_width = inner.saturating_sub(GUTTER + 2).max(1);
            let body = plain_lines(tail, body_width, theme.style(Role::Muted));
            let start = body.len().saturating_sub(crate::tools::live::TAIL_LINES);
            let body = body[start..]
                .iter()
                .cloned()
                .map(|line| {
                    let mut spans = vec![Span::styled("⇣ ", theme.style(Role::Muted))];
                    spans.extend(line.spans);
                    Line::from(spans)
                })
                .collect();
            lines.extend(hang(body, theme));
        }
        return lines;
    }

    if preview.trim().is_empty() {
        return lines;
    }
    // A file the model read is already on disk; its text is noise until
    // asked for. Failures always show.
    if !expand && tool.status == ToolStatus::Ok && quiet_when_collapsed(tool.name) {
        return lines;
    }
    let body_width = inner.saturating_sub(GUTTER).max(1);
    let (body, limit) = if diff {
        (render_diff(preview, body_width, theme), PREVIEW_DIFF)
    } else if tool.status == ToolStatus::Error {
        (
            plain_lines(preview, body_width, theme.style(Role::Error)),
            PREVIEW_ERROR,
        )
    } else {
        (
            plain_lines(preview, body_width, theme.style(Role::Muted)),
            PREVIEW_OK,
        )
    };
    let body = if expand {
        body
    } else {
        let keep_tail = !diff
            && tool.status == ToolStatus::Ok
            && matches!(tool.name, "bash" | "bg" | "test" | "verify");
        truncate_body(body, limit, body_width, keep_tail, theme)
    };
    lines.extend(hang(body, theme));
    lines
}

fn banner_lines(
    title: &str,
    rows: &[(String, String, bool)],
    hint: &str,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let (name, version) = title.rsplit_once(' ').unwrap_or((title, ""));
    let span_width = |spans: &[Span<'static>]| -> usize {
        spans
            .iter()
            .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
            .sum()
    };
    let center = |spans: Vec<Span<'static>>| -> Line<'static> {
        let pad = width.saturating_sub(span_width(&spans)) / 2;
        let mut out = vec![Span::raw(" ".repeat(pad))];
        out.extend(spans);
        Line::from(out)
    };
    let mark = crate::ui::art::wordmark(name, theme);
    if width < span_width(&mark) + 2 {
        return vec![Line::styled(title.to_string(), theme.bold(Role::Accent))];
    }

    let mut lines = vec![Line::raw("")];
    let art = crate::ui::art::welcome(width, theme);
    if !art.is_empty() {
        lines.extend(art);
        lines.push(Line::raw(""));
    }
    lines.push(center(mark));
    let tagline = if version.is_empty() {
        "the loop, enforced".to_string()
    } else {
        format!("the loop, enforced · v{version}")
    };
    lines.push(center(vec![Span::styled(
        tagline,
        theme.style(Role::Muted).add_modifier(Modifier::ITALIC),
    )]));
    lines.push(Line::raw(""));

    // Only what needs attention reaches the card, one fact per line.
    for (_, value, warn) in rows {
        lines.push(center(vec![Span::styled(
            clip_end(value, width.saturating_sub(2).max(1)),
            theme.style(if *warn { Role::Warning } else { Role::Muted }),
        )]));
    }
    if !rows.is_empty() {
        lines.push(Line::raw(""));
    }
    if !hint.is_empty() {
        lines.push(center(vec![Span::styled(
            clip_end(hint, width.saturating_sub(2).max(1)),
            theme.style(Role::Muted),
        )]));
    }
    lines
}

fn fence_looks_like_diff(language: &str, lines: &[&str]) -> bool {
    let language = language.to_ascii_lowercase();
    if language == "diff" || language == "patch" {
        return true;
    }
    lines
        .iter()
        .take(8)
        .any(|line| line.starts_with("@@ ") || line.starts_with("+++ ") || line.starts_with("--- "))
}

fn render_fence(
    language: &str,
    content: &[&str],
    width: usize,
    theme: &Theme,
    out: &mut Vec<Line<'static>>,
) {
    let border = theme.style(Role::Border);
    let label = if language.is_empty() {
        "code"
    } else {
        language
    };
    let label_width = UnicodeWidthStr::width(label);
    let dashes = width.saturating_sub(5 + label_width);
    out.push(Line::from(vec![
        Span::styled("╭─ ", border),
        Span::styled(label.to_string(), theme.style(Role::Muted)),
        Span::raw(" "),
        Span::styled("─".repeat(dashes), border),
        Span::styled("╮", border),
    ]));
    if fence_looks_like_diff(language, content) {
        for line in render_diff(&content.join("\n"), width.saturating_sub(2).max(1), theme) {
            let mut spans = vec![Span::styled("│ ", border)];
            spans.extend(line.spans);
            out.push(Line::from(spans));
        }
    } else {
        for raw in content {
            let spans = crate::ui::highlight::highlight_line(raw, language, theme);
            let line = Line::from(spans);
            for wrapped in wrap_styled(line, width.saturating_sub(2).max(1)) {
                let mut spans = vec![Span::styled("│ ", border)];
                spans.extend(wrapped.spans);
                out.push(Line::from(spans));
            }
        }
    }
    out.push(Line::from(vec![
        Span::styled("╰", border),
        Span::styled("─".repeat(width.saturating_sub(2)), border),
        Span::styled("╯", border),
    ]));
}

/// Markdown rendering with diff fences routed through `render_diff`.
fn assistant_markdown(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::new();
    let mut prose: Vec<&str> = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if let Some(info) = line.trim_start().strip_prefix("```") {
            if !prose.is_empty() {
                let segment = prose.join("\n");
                out.extend(render_markdown(&segment, width, theme));
                prose.clear();
            }
            let language = info.trim();
            let start = index + 1;
            let end = (start..lines.len())
                .find(|candidate| lines[*candidate].trim_start().starts_with("```"));
            match end {
                Some(end) => {
                    render_fence(language, &lines[start..end], width, theme, &mut out);
                    index = end + 1;
                }
                None => {
                    // Incomplete fences render as plain text until closed.
                    let rest = lines[index..].join("\n");
                    out.extend(render_markdown(&rest, width, theme));
                    return out;
                }
            }
        } else {
            prose.push(line);
            index += 1;
        }
    }
    if !prose.is_empty() {
        let segment = prose.join("\n");
        out.extend(render_markdown(&segment, width, theme));
    }
    out
}

/// Wrap one styled line to `width` display columns, breaking long words.
pub fn wrap_styled(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    let mut current_width = 0usize;
    for span in line.spans {
        let style = span.style;
        let mut chunk = String::new();
        for ch in span.content.chars() {
            let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if current_width + char_width > width && current_width > 0 {
                if !chunk.is_empty() {
                    current.push(Span::styled(std::mem::take(&mut chunk), style));
                }
                out.push(Line::from(std::mem::take(&mut current)));
                current_width = 0;
            }
            chunk.push(ch);
            current_width += char_width;
        }
        if !chunk.is_empty() {
            current.push(Span::styled(chunk, style));
        }
    }
    if !current.is_empty() || out.is_empty() {
        out.push(Line::from(current));
    }
    out
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LayoutRects {
    pub transcript: Rect,
    pub activity: Rect,
    pub plan: Rect,
    pub permission: Rect,
    pub input: Rect,
    pub debug: Rect,
    /// Working directory, git, model, and context.
    pub header: Rect,
    /// Hints or a transient notice, plus the trust state.
    pub footer: Rect,
}

/// What the bottom panels need, so the app and the painter agree on sizes.
#[derive(Debug, Clone, Copy, Default)]
pub struct LayoutSpec {
    /// Wrapped prompt rows.
    pub input_lines: usize,
    pub debug_lines: usize,
    pub activity: bool,
    pub plan_rows: usize,
    pub permission_rows: usize,
    /// The footer has a notice, a question, or a mode to show.
    pub footer: bool,
}

/// Plan rows shown above the input at most.
pub const PLAN_MAX_ROWS: usize = 6;

/// Split the screen top to bottom: transcript, activity line, plan, input,
/// optional debug panel, info bar, and (when it has something) the footer.
pub fn split(area: Rect, input_lines: usize, debug_lines: usize) -> LayoutRects {
    split_with(
        area,
        LayoutSpec {
            input_lines,
            debug_lines,
            ..LayoutSpec::default()
        },
    )
}

/// Prompt rows shown before the input scrolls internally.
pub const INPUT_MAX_ROWS: usize = 8;
/// Columns taken by the prompt glyph.
pub const PROMPT_WIDTH: u16 = 3;

pub fn split_with(area: Rect, spec: LayoutSpec) -> LayoutRects {
    // Text rows plus the rules above and below.
    let input_height = spec.input_lines.clamp(1, INPUT_MAX_ROWS) as u16 + 2;
    let debug_height = spec.debug_lines.min(8) as u16;
    // The activity line sits under a blank spacer so it never touches text.
    let activity_height = if spec.activity { 2 } else { 0 };
    let plan_height = spec.plan_rows.min(PLAN_MAX_ROWS) as u16;
    let footer_height = u16::from(spec.footer);
    let chunks = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(activity_height),
        Constraint::Length(plan_height),
        Constraint::Length(spec.permission_rows.min(5) as u16),
        Constraint::Length(input_height),
        Constraint::Length(debug_height),
        Constraint::Length(1),
        Constraint::Length(footer_height),
    ])
    .split(area);
    let mut activity = chunks[1];
    if activity.height > 1 {
        activity.y += 1;
        activity.height = 1;
    }
    LayoutRects {
        transcript: chunks[0],
        activity,
        plan: chunks[2],
        permission: chunks[3],
        input: chunks[4],
        debug: chunks[5],
        header: chunks[6],
        footer: chunks[7],
    }
}

/// The live status line shown while a turn runs.
#[derive(Debug, Clone)]
pub struct ActivityData {
    pub spinner: &'static str,
    /// What the agent is doing, e.g. `Running bash`.
    pub label: String,
    /// The subject, e.g. a command or path.
    pub detail: String,
    /// Elapsed time, tokens, and the interrupt hint.
    pub meta: String,
    pub role: Role,
    /// The line says the user is needed: the label is a reversed block.
    pub attention: bool,
}

pub struct Scene<'a> {
    pub header: HeaderData,
    pub transcript: &'a Transcript,
    pub transcript_match: Option<usize>,
    /// The lowercase search query, so only the matched text is marked.
    pub transcript_query: String,
    pub input: &'a TextArea<'static>,
    pub debug_lines: Vec<String>,
    pub footer: FooterData,
    /// Completion popup rows: label and description.
    pub completions: Vec<(String, String)>,
    pub completion_index: usize,
    pub completion_title: &'static str,
    pub permission_choices: &'a [(String, bool)],
    pub modal: Option<&'a ModalData>,
    pub activity: Option<ActivityData>,
    pub plan: Vec<(String, PlanStatus)>,
    /// A turn is running: the prompt dims and cannot send.
    pub busy: bool,
}

#[cfg(test)]
impl<'a> Scene<'a> {
    /// A scene with empty chrome, for tests that render one element.
    pub fn bare(
        header: HeaderData,
        transcript: &'a Transcript,
        input: &'a TextArea<'static>,
        footer: FooterData,
    ) -> Self {
        Self {
            header,
            transcript,
            transcript_match: None,
            transcript_query: String::new(),
            input,
            debug_lines: Vec::new(),
            footer,
            completions: Vec::new(),
            completion_index: 0,
            completion_title: "",
            permission_choices: &[],
            modal: None,
            activity: None,
            plan: Vec::new(),
            busy: false,
        }
    }
}

impl Scene<'_> {
    pub fn layout_spec(&self, width: u16) -> LayoutSpec {
        let text_width = width.saturating_sub(PROMPT_WIDTH + 1) as usize;
        let input_lines = self
            .input
            .lines()
            .iter()
            .map(|line| wrap_plain(line, text_width.max(1)).len().max(1))
            .sum();
        LayoutSpec {
            input_lines,
            debug_lines: self.debug_lines.len(),
            activity: self.activity.is_some(),
            plan_rows: plan_rows(&self.plan),
            permission_rows: self.permission_choices.len(),
            footer: !self.footer.is_empty(),
        }
    }
}

/// Rows the plan panel needs.
pub fn plan_rows(plan: &[(String, PlanStatus)]) -> usize {
    plan.len().min(PLAN_MAX_ROWS)
}

/// Plan lines: in-progress first-class, finished steps dimmed and, when the
/// plan is longer than the panel, folded into one count.
pub fn plan_lines(
    plan: &[(String, PlanStatus)],
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let done = plan
        .iter()
        .filter(|(_, status)| *status == PlanStatus::Completed)
        .count();
    let mut items: Vec<(String, PlanStatus)> = plan.to_vec();
    let mut folded = None;
    if items.len() > PLAN_MAX_ROWS && done > 0 {
        items.retain(|(_, status)| *status != PlanStatus::Completed);
        folded = Some(done);
        items.truncate(PLAN_MAX_ROWS - 1);
    } else {
        items.truncate(PLAN_MAX_ROWS);
    }
    let text_width = width.saturating_sub(6).max(1);
    let mut lines = Vec::new();
    if let Some(done) = folded {
        lines.push(Line::from(vec![
            Span::styled("✓ ", theme.style(Role::Success)),
            Span::styled(format!("{done} done"), theme.style(Role::Muted)),
        ]));
    }
    for (text, status) in items {
        let (glyph, glyph_style, text_style) = match status {
            PlanStatus::Completed => (
                "✓ ",
                theme.style(Role::Success),
                theme.style(Role::Muted).add_modifier(Modifier::CROSSED_OUT),
            ),
            PlanStatus::InProgress => ("▸ ", theme.bold(Role::Accent), theme.bold(Role::Fg)),
            PlanStatus::Pending => ("○ ", theme.style(Role::Muted), theme.style(Role::Fg)),
        };
        lines.push(Line::from(vec![
            Span::styled(glyph, glyph_style),
            Span::styled(clip_end(&text, text_width), text_style),
        ]));
    }
    hang(lines, theme)
}

fn activity_line(activity: &ActivityData, width: usize, theme: &Theme) -> Line<'static> {
    let label_style = if activity.attention {
        theme
            .bold(activity.role)
            .add_modifier(ratatui::style::Modifier::REVERSED)
    } else {
        theme.bold(activity.role)
    };
    let label = if activity.attention {
        format!(" {} ", activity.label)
    } else {
        activity.label.clone()
    };
    let mut spans = vec![
        Span::styled(format!("{} ", activity.spinner), theme.bold(activity.role)),
        Span::styled(label.clone(), label_style),
    ];
    let label_width = 2 + UnicodeWidthStr::width(label.as_str());
    let meta = format!("  ({})", activity.meta);
    let meta_width = UnicodeWidthStr::width(meta.as_str());
    // The approval footer already carries the keys. Never hide the
    // actual path/command just to reserve space for a duplicate key hint.
    // Keep both ends of a long target and an explicit omission marker.
    if activity.attention && !activity.detail.is_empty() {
        let detail = crate::sanitize::display(&activity.detail);
        let room = width.saturating_sub(label_width + 1);
        if UnicodeWidthStr::width(detail.as_ref()) + meta_width > room && room > 0 {
            spans.push(Span::styled(
                format!(
                    " {}",
                    crate::ui::widgets::middle_truncate(detail.as_ref(), room)
                ),
                theme.style(Role::Fg),
            ));
            return Line::from(spans);
        }
    }
    let room = width.saturating_sub(label_width + meta_width + 1);
    if !activity.detail.is_empty() && room > 6 {
        spans.push(Span::styled(
            format!(" {}", clip_end(&activity.detail, room)),
            theme.style(Role::Fg),
        ));
    }
    if label_width + meta_width <= width {
        spans.push(Span::styled(meta, theme.style(Role::Muted)));
    }
    Line::from(spans)
}

/// Paint the whole UI. The caller prepares the transcript and input styling.
pub fn draw(frame: &mut Frame, scene: &Scene<'_>, theme: &Theme) {
    let fragments = scene
        .transcript_match
        .and_then(|row| {
            scene
                .transcript
                .search_hits(&scene.transcript_query)
                .into_iter()
                .find(|hit| hit.row == row)
                .map(|hit| hit.fragments)
        })
        .unwrap_or_default();
    draw_with_fragments(frame, scene, theme, &fragments, None, None);
}

// The live TUI already has the selected fragments from its last search.
pub(super) fn draw_with_fragments(
    frame: &mut Frame,
    scene: &Scene<'_>,
    theme: &Theme,
    fragments: &[String],
    talk: Option<&crate::ui::talk::Presentation<'_>>,
    contact: Option<ComposerContact>,
) {
    let area = frame.area();
    frame.render_widget(WidgetBlock::default().style(theme.style(Role::Fg)), area);
    let rects = split_with(area, scene.layout_spec(area.width));

    if let Some(talk) = talk {
        if talk.welcome() && scene.modal.is_some() {
            // Keep the picker clear of welcome art and inactive click targets.
            frame.render_widget(
                Paragraph::new("CONVERSATION")
                    .centered()
                    .style(theme.bold(Role::Accent)),
                rects.transcript,
            );
        } else {
            crate::ui::talk::draw(frame, rects.transcript, talk, theme);
        }
    } else if rects.transcript.height > 0 {
        // Hand the widget only the visible window: the transcript is already
        // wrapped, so cloning (and scrolling through) every line each frame
        // is wasted work, and a `u16` scroll offset overflows on long
        // sessions.
        let height = rects.transcript.height as usize;
        let scroll = scene.transcript.scroll_for(height);
        let all = scene.transcript.lines();
        let start = scroll.min(all.len());
        let end = (start + height).min(all.len());
        let mut lines = all[start..end].to_vec();
        if let Some(row) = scene.transcript_match {
            let count = fragments.len().max(1);
            for target in row.max(start)..row.saturating_add(count).min(end) {
                let line = &mut lines[target - start];
                let query = fragments
                    .get(target - row)
                    .unwrap_or(&scene.transcript_query);
                *line = highlight_match(
                    std::mem::take(line),
                    query,
                    Style::default().bg(theme.color(Role::Selection)),
                    theme.bold(Role::Accent).add_modifier(Modifier::REVERSED),
                );
            }
        }
        frame.render_widget(Paragraph::new(lines), rects.transcript);
    }

    if rects.activity.height > 0
        && let Some(activity) = &scene.activity
    {
        frame.render_widget(
            Paragraph::new(activity_line(
                activity,
                rects.activity.width as usize,
                theme,
            )),
            rects.activity,
        );
    }

    if rects.plan.height > 0 {
        frame.render_widget(
            Paragraph::new(plan_lines(&scene.plan, rects.plan.width as usize, theme)),
            rects.plan,
        );
    }

    if rects.permission.height > 0 {
        // Muted numbers, and the selection as a full-width bar, matching
        // the pickers so the answer under the cursor is unmistakable.
        let width = rects.permission.width as usize;
        for (index, (label, selected)) in scene.permission_choices.iter().enumerate() {
            let y = rects.permission.y + index as u16;
            if y >= rects.permission.bottom() {
                break;
            }
            let (number, text) = label
                .split_once(". ")
                .map(|(number, text)| (format!("{number}. "), text))
                .unwrap_or_default();
            let text = clip_end(text, width.saturating_sub(3 + number.len()));
            let (line, style) = if *selected {
                (
                    Line::from(vec![
                        Span::styled(" ▸ ", theme.bold(Role::Accent)),
                        Span::styled(number, theme.bold(Role::Accent)),
                        Span::styled(text, theme.bold(Role::Accent)),
                    ]),
                    ratatui::style::Style::default().bg(theme.color(Role::Selection)),
                )
            } else {
                (
                    Line::from(vec![
                        Span::raw("   "),
                        Span::styled(number, theme.style(Role::Muted)),
                        Span::styled(text, theme.style(Role::Fg)),
                    ]),
                    ratatui::style::Style::default(),
                )
            };
            frame.render_widget(
                Paragraph::new(line).style(style),
                Rect::new(rects.permission.x, y, rects.permission.width, 1),
            );
        }
    }

    if rects.input.height > 0 {
        render_input(frame, scene, rects.input, talk.is_none(), contact, theme);
    }

    if rects.debug.height > 0 && !scene.debug_lines.is_empty() {
        let lines: Vec<Line<'static>> = scene
            .debug_lines
            .iter()
            .take(rects.debug.height as usize)
            .map(|line| {
                Line::styled(
                    clip_end(line, rects.debug.width as usize),
                    theme.style(Role::Muted),
                )
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), rects.debug);
    }

    if rects.header.height > 0 {
        frame.render_widget(
            Paragraph::new(header_line(
                &scene.header,
                rects.header.width as usize,
                theme,
            )),
            rects.header,
        );
    }

    if rects.footer.height > 0 {
        frame.render_widget(
            Paragraph::new(footer_line(
                &scene.footer,
                rects.footer.width as usize,
                theme,
            )),
            rects.footer,
        );
    }

    if !scene.completions.is_empty() && scene.modal.is_none() && scene.permission_choices.is_empty()
    {
        let above = Rect {
            height: rects.input.y.saturating_sub(area.y),
            ..area
        };
        render_completions(frame, scene, above, theme);
    }

    if let Some(modal) = scene.modal {
        render_modal(frame, modal, area, theme);
    }
}

/// The message bar: thin rules above and below, a `›` prompt, and soft-wrapped
/// text. The glyph turns into `↑` when earlier lines are scrolled off.
fn render_input(
    frame: &mut Frame,
    scene: &Scene<'_>,
    area: Rect,
    show_history: bool,
    contact: Option<ComposerContact>,
    theme: &Theme,
) {
    if area.height < 3 || area.width < PROMPT_WIDTH + 2 {
        return;
    }
    let rule = Line::styled("─".repeat(area.width as usize), theme.style(Role::Border));
    let empty = scene.input.lines().iter().all(|line| line.is_empty());
    let history = (show_history && !scene.transcript.follow)
        .then(|| {
            let (_, below) = scene.transcript.hidden_lines();
            (below, scene.transcript.new_output)
        })
        .filter(|(below, _)| *below > 0);
    frame.render_widget(
        Paragraph::new(contact::rail(
            contact,
            history,
            !empty,
            area.width as usize,
            theme,
        )),
        Rect { height: 1, ..area },
    );
    frame.render_widget(
        Paragraph::new(rule),
        Rect {
            y: area.bottom() - 1,
            height: 1,
            ..area
        },
    );
    let body = Rect {
        y: area.y + 1,
        height: area.height - 2,
        ..area
    };
    let [prompt, text] =
        Layout::horizontal([Constraint::Length(PROMPT_WIDTH), Constraint::Min(1)]).areas(body);
    // Leave one column of air on the right.
    let text = Rect {
        width: text.width.saturating_sub(1),
        ..text
    };

    if empty {
        // Draw the placeholder ourselves with the cursor on its first letter.
        let placeholder = scene.input.placeholder_text();
        let mut chars = placeholder.chars();
        let first = chars.next().map(String::from).unwrap_or_else(|| " ".into());
        let cursor = ratatui::style::Style::default()
            .fg(theme.color(Role::Bg))
            .bg(theme.color(if scene.busy {
                Role::Muted
            } else {
                Role::Cursor
            }));
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(first, cursor),
                Span::styled(chars.as_str().to_string(), theme.style(Role::Muted)),
            ])),
            Rect { height: 1, ..text },
        );
    } else {
        frame.render_widget(scene.input, text);
    }

    let scrolled = !empty && scene.input.scroll_offset().0 > 0;
    let (glyph, style) = if scrolled {
        (" ↑", theme.style(Role::Muted))
    } else if scene.busy {
        (" ›", theme.style(Role::Muted))
    } else {
        (" ›", theme.bold(Role::Accent))
    };
    frame.render_widget(
        Paragraph::new(Line::styled(glyph, style)),
        Rect {
            height: 1,
            ..prompt
        },
    );
}

fn render_completions(frame: &mut Frame, scene: &Scene<'_>, area: Rect, theme: &Theme) {
    if area.height < 3 || area.width < 12 {
        return;
    }
    let rows = scene.completions.len().min(8);
    let height = (rows as u16 + 2).min(area.height);
    let visible = height.saturating_sub(2) as usize;
    let width = area.width.min(76);
    let popup = Rect::new(area.x, area.bottom().saturating_sub(height), width, height);
    frame.render_widget(Clear, popup);
    let title = if scene.completion_title.is_empty() {
        " commands · tab accept "
    } else {
        scene.completion_title
    };
    let mut block = WidgetBlock::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.style(Role::Border))
        .title(Span::styled(title, theme.style(Role::Muted)));
    if scene.completions.len() > visible {
        block = block.title_bottom(Span::styled(
            format!(
                " {}/{} ",
                scene.completion_index + 1,
                scene.completions.len()
            ),
            theme.style(Role::Muted),
        ));
    }
    // The name column fits the longest visible label, within reason.
    let label_width = scene
        .completions
        .iter()
        .map(|(label, _)| label.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(10, 32);
    let description_width = (width as usize).saturating_sub(label_width + 5);
    // Keep the selection in view when the list is longer than the popup.
    let first = scene
        .completion_index
        .saturating_sub(visible.saturating_sub(1));
    let mut lines = Vec::new();
    for (index, (label, description)) in scene
        .completions
        .iter()
        .enumerate()
        .skip(first)
        .take(visible)
    {
        let selected = index == scene.completion_index;
        let marker = if selected { "› " } else { "  " };
        let is_dir = label.ends_with('/');
        let label = clip_end(label, label_width);
        let mut line = Line::from(vec![
            Span::styled(marker, theme.bold(Role::Accent)),
            Span::styled(
                format!("{label:<label_width$}"),
                match (selected, is_dir) {
                    (true, _) => theme.bold(Role::Accent),
                    (false, true) => theme.style(Role::Moon),
                    (false, false) => theme.style(Role::Fg),
                },
            ),
            Span::styled(
                format!(" {}", fit_description(description, description_width)),
                theme.style(Role::Muted),
            ),
        ]);
        if selected {
            line = line.style(ratatui::style::Style::default().bg(theme.color(Role::Selection)));
        }
        lines.push(line);
    }
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

/// A directory keeps its end, where the distinguishing part is
/// (`…/security-red-references`); prose keeps its start.
fn fit_description(description: &str, width: usize) -> String {
    let count = description.chars().count();
    if count <= width || !description.contains('/') || width < 2 {
        return clip_end(description, width);
    }
    let tail: String = description.chars().skip(count - (width - 1)).collect();
    format!("…{tail}")
}

/// Mark the current search hit: a soft background on its line and the
/// matched text itself in reverse accent, the way `less` and vim do. A match
/// found only in folded output lands on the tool heading, which has no
/// visible hit, so that whole line becomes the accent bar instead.
fn highlight_match(line: Line<'static>, query: &str, row: Style, hit: Style) -> Line<'static> {
    let text: String = line
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    let lower = text.to_lowercase();
    // Lowercasing can change byte lengths; then offsets would not line up.
    let hits: Vec<_> = if query.is_empty() || lower.len() != text.len() {
        Vec::new()
    } else {
        lower
            .match_indices(query)
            .map(|(at, found)| at..at + found.len())
            .collect()
    };
    if hits.is_empty() {
        // One solid accent bar, rather than reversing each span's own color.
        let mut line = line;
        for span in &mut line.spans {
            span.style = Style::default().patch(hit);
        }
        return line;
    }
    let mut spans = Vec::new();
    let mut offset = 0;
    for span in line.spans {
        let content = span.content.as_ref();
        let end = offset + content.len();
        let mut cuts = vec![offset, end];
        for range in &hits {
            cuts.extend(
                [range.start, range.end]
                    .into_iter()
                    .filter(|at| (offset..end).contains(at)),
            );
        }
        cuts.sort_unstable();
        cuts.dedup();
        for pair in cuts.windows(2) {
            let (from, to) = (pair[0], pair[1]);
            if from == to
                || !content.is_char_boundary(from - offset)
                || !content.is_char_boundary(to - offset)
            {
                continue;
            }
            let inside = hits
                .iter()
                .any(|range| range.start <= from && to <= range.end);
            let style = span.style.patch(if inside { hit } else { row });
            spans.push(Span::styled(
                content[from - offset..to - offset].to_string(),
                style,
            ));
        }
        offset = end;
    }
    Line::from(spans).style(line.style.patch(row))
}

fn render_modal(frame: &mut Frame, modal: &ModalData, area: Rect, theme: &Theme) {
    if let ModalData::Decision(view) = modal {
        crate::ui::decision::render(frame, view, area, theme);
        return;
    }
    if let ModalData::Provider(view) = modal {
        return crate::ui::provider_setup::render(frame, view, area, theme);
    }
    if let ModalData::Settings(view) = modal {
        crate::ui::settings_view::render(frame, view, area, theme);
        return;
    }
    // The picker filters ranks once and paints only its visible rows.
    // All other modal paths intentionally retain their existing render.
    let picker_rows = match modal {
        ModalData::Picker(view) => Some(view.filtered()),
        _ => None,
    };
    let picker_count = picker_rows.as_ref().map(Vec::len);
    let line_count = picker_count
        .map(|count| count.max(1))
        .unwrap_or_else(|| modal.row_count());
    let width = area
        .width
        .saturating_sub(4)
        .min(110)
        .max(area.width.min(20));
    let height = (line_count.saturating_add(2).min(u16::MAX as usize) as u16)
        .min(area.height.saturating_sub(2))
        .max(area.height.min(5));
    if width == 0 || height == 0 {
        return;
    }
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    let rect = Rect::new(x, y, width, height);
    frame.render_widget(Clear, rect);
    let inner_width = width.saturating_sub(2) as usize;
    let full_lines = picker_rows
        .is_none()
        .then(|| modal.lines(inner_width, theme));
    let rendered_count = full_lines.as_ref().map_or(line_count, Vec::len);
    // Key navigation uses a nominal page size; a split can show fewer rows.
    // Re-anchor to the actual viewport so the highlight never disappears.
    let inner_height = height.saturating_sub(2) as usize;
    let max_scroll = rendered_count.saturating_sub(inner_height.max(1));
    let mut scroll = modal.scroll().min(max_scroll);
    if let Some(selected) = modal
        .selected_row_index()
        .filter(|row| *row < rendered_count)
    {
        if selected < scroll {
            scroll = selected;
        } else if selected >= scroll + inner_height.max(1) {
            scroll = selected + 1 - inner_height.max(1);
        }
        scroll = scroll.min(max_scroll);
    }
    let (lines, scroll) = match (modal, picker_rows, full_lines) {
        (ModalData::Picker(view), Some(rows), _) => (
            crate::ui::widgets::picker_lines_window(
                view,
                &rows,
                inner_width,
                theme,
                scroll,
                inner_height,
            ),
            0,
        ),
        (_, _, Some(lines)) => (lines, scroll as u16),
        _ => unreachable!("a non-picker modal must have full lines"),
    };
    let (mut title, keys) = modal.popup_chrome_count(picker_count);
    if let ModalData::Picker(view) = modal
        && view.consent_epoch().is_some()
    {
        // Do not confirm a clipped destination or a hidden source. The
        // selected row is re-anchored above even in a short split.
        let visible = inner_height > 0
            && view.selected_item().is_some_and(|item| {
                UnicodeWidthStr::width(title.as_str()) + 2 <= inner_width
                    && keys
                        .split(" · ↑↓ move")
                        .next()
                        .is_some_and(|required| UnicodeWidthStr::width(required) + 2 <= inner_width)
                    && lines.iter().any(|line| {
                        let text = line
                            .spans
                            .iter()
                            .map(|span| span.content.as_ref())
                            .collect::<String>();
                        text.contains(&item.label)
                    })
            });
        view.mark_consent_visible(visible);
        if !visible && view.selected_item().is_some() {
            title = "Widen window to confirm".into();
        }
    }
    let title = clip_end(&format!(" {} ", title.replace('\n', " ")), inner_width);
    let keys = clip_end(&format!(" {} ", keys.replace('\n', " ")), inner_width);
    let block = WidgetBlock::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.style(Role::AccentDim))
        .title(Span::styled(title, theme.bold(Role::Accent)))
        .title_bottom(Span::styled(keys, theme.style(Role::Muted)));
    frame.render_widget(Paragraph::new(lines).block(block).scroll((scroll, 0)), rect);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn joined(lines: &[Line<'static>]) -> String {
        crate::ui::lines_text(lines)
    }

    /// Reference renderer deliberately paints every old Picker row before
    /// the Paragraph handles vertical scrolling, as the original UI did.
    fn render_full_picker_reference(frame: &mut Frame, modal: &ModalData, theme: &Theme) {
        let area = frame.area();
        let width = area
            .width
            .saturating_sub(4)
            .min(110)
            .max(area.width.min(20));
        let height = (modal.row_count() as u16 + 2)
            .min(area.height.saturating_sub(2))
            .max(area.height.min(5));
        if width == 0 || height == 0 {
            return;
        }
        let rect = Rect::new(
            area.x + area.width.saturating_sub(width) / 2,
            area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        );
        frame.render_widget(Clear, rect);
        let inner_width = width.saturating_sub(2) as usize;
        let lines = modal.lines(inner_width, theme);
        let viewport = usize::from(height.saturating_sub(2)).max(1);
        let max_scroll = lines.len().saturating_sub(viewport);
        let mut scroll = modal.scroll().min(max_scroll);
        if let Some(selected) = modal.selected_row_index().filter(|row| *row < lines.len()) {
            if selected < scroll {
                scroll = selected;
            } else if selected >= scroll + viewport {
                scroll = selected + 1 - viewport;
            }
            scroll = scroll.min(max_scroll);
        }
        let (title, keys) = modal.popup_chrome();
        let block = WidgetBlock::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme.style(Role::AccentDim))
            .title(Span::styled(
                clip_end(&format!(" {} ", title.replace('\n', " ")), inner_width),
                theme.bold(Role::Accent),
            ))
            .title_bottom(Span::styled(
                clip_end(&format!(" {} ", keys.replace('\n', " ")), inner_width),
                theme.style(Role::Muted),
            ));
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .scroll((scroll as u16, 0)),
            rect,
        );
    }

    #[test]
    fn picker_viewport_matches_full_paragraph_cells_on_scroll_and_filter() {
        use crate::ui::widgets::{PickItem, PickerModal};
        let theme = Theme::bundled("default");
        let items: Vec<_> = (0..1_001)
            .map(|n| {
                let (label, desc) = match n % 4 {
                    0 => (
                        format!("MODEL/模型-{n:04}-e\u{301}-variant"),
                        "local endpoint 日本語".to_owned(),
                    ),
                    1 => (
                        format!("provider/variant-{n:04}-\x1b[31mwide字\x1b[0m"),
                        String::new(),
                    ),
                    2 => (
                        format!("provider/{n:04}\tlocal\u{2028}wide字"),
                        "variant\nsecond line".to_owned(),
                    ),
                    _ => (
                        format!("provider/{n:04}-long-model-suffix"),
                        "variant \u{200d}e\u{301}".to_owned(),
                    ),
                };
                PickItem::run("model", label, desc)
            })
            .collect();
        let current = items[500].label.clone();
        let mut view = PickerModal::new("model", "Models", items, current)
            .with_subtitle("Local endpoint")
            .with_keys("Enter select · Esc cancel");
        for (filter, selected, scroll) in [
            ("", 500, 0),
            ("", 1_000, 995),
            ("VARIANT", 252, 900),
            ("VARIANT", 998, 996),
            ("no results possible", 0, 0),
        ] {
            view.filter = filter.into();
            view.selected = selected;
            view.scroll = scroll;
            let modal = ModalData::Picker(view.clone());
            for (width, height) in [(2, 2), (18, 5), (29, 7), (48, 10), (120, 24)] {
                let mut old = Terminal::new(TestBackend::new(width, height)).unwrap();
                old.draw(|frame| render_full_picker_reference(frame, &modal, &theme))
                    .unwrap();
                let mut new = Terminal::new(TestBackend::new(width, height)).unwrap();
                new.draw(|frame| render_modal(frame, &modal, frame.area(), &theme))
                    .unwrap();
                assert_eq!(
                    new.backend().buffer(),
                    old.backend().buffer(),
                    "filter={filter:?}, selected={selected}, scroll={scroll}, {width}x{height}"
                );
            }
        }
    }

    #[test]
    fn popup_selection_and_actions_stay_visible_in_short_splits() {
        use crate::ui::widgets::{PickItem, PickerModal};
        let theme = Theme::bundled("default");
        let mut view = PickerModal::new(
            "model",
            "Models",
            (0..30)
                .map(|n| PickItem::run("model", format!("model-{n:02}"), "local endpoint"))
                .collect(),
            "model-01",
        );
        view.selected = 13;
        view.scroll = 0; // Nominal 15-row navigation still has not scrolled.
        let modal = ModalData::Picker(view);
        let mut terminal = Terminal::new(TestBackend::new(48, 10)).unwrap();
        terminal
            .draw(|frame| render_modal(frame, &modal, frame.area(), &theme))
            .unwrap();
        let rendered = crate::ui::buffer_text(&terminal);
        assert!(rendered.contains("›  model-13"), "{rendered}");
        assert!(rendered.contains("Models · 30/30"), "{rendered}");
        assert!(rendered.contains("Esc close · Enter select"), "{rendered}");
    }

    #[test]
    fn search_highlight_marks_only_the_matched_text_across_spans() {
        let row = Style::default().bg(ratatui::style::Color::Blue);
        let hit = Style::default().add_modifier(Modifier::REVERSED);
        let line = Line::from(vec![Span::raw("Bash "), Span::raw("cargo test --doc")]);
        let marked = highlight_match(line, "bash cargo", row, hit);
        let parts: Vec<_> = marked
            .spans
            .iter()
            .map(|span| {
                let reversed = span.style.add_modifier.contains(Modifier::REVERSED);
                (span.content.as_ref(), reversed)
            })
            .collect();
        assert_eq!(
            parts,
            [("Bash ", true), ("cargo", true), (" test --doc", false)]
        );
        assert_eq!(marked.style.bg, Some(ratatui::style::Color::Blue));
        // A heading matched only through folded output becomes one solid bar.
        let heading = highlight_match(Line::raw("Bash cargo test"), "E0308", row, hit);
        assert!(heading.spans.iter().all(|span| span.style == hit));
    }

    #[test]
    fn tool_line_has_glyph_name_summary_duration_preview_and_artifact() {
        let theme = Theme::bundled("default");
        let block = Block::tool(
            Some("call-1".into()),
            "bash",
            "cargo test",
            ToolStatus::Ok,
            Some(1200),
            "12 passed\n0 failed",
            Some("out-1.txt".into()),
        );
        let lines = blocks_to_lines(&[block], 80, &theme, false);
        let text = joined(&lines);
        assert!(text.starts_with("✓ Bash cargo test · 1.2s"), "{text}");
        assert!(text.contains("  ⎿ 12 passed"), "{text}");
        assert!(text.contains("0 failed"), "{text}");
        assert!(!text.contains("[out-1]"), "{text}");
        assert_eq!(lines.len(), 3);
        let opts = RenderOpts {
            show_reasoning: false,
            expand_tools: true,
            live: false,
        };
        let block = Block::tool(
            Some("call-1".into()),
            "bash",
            "cargo test",
            ToolStatus::Ok,
            Some(1200),
            "12 passed",
            Some("out-1.txt".into()),
        );
        let expanded = joined(&render_block(&block, 80, &theme, opts));
        assert!(expanded.contains("· [out-1]"), "{expanded}");
    }

    #[test]
    fn harness_instructions_replay_as_notes_not_user_turns() {
        use crate::session::entry::{EntryKind, UserData};
        let dir = tempfile::tempdir().unwrap();
        let mut paths = crate::paths::Paths::discover(dir.path()).unwrap();
        paths.data_dir = dir.path().join("data");
        paths.config_dir = dir.path().join("config");
        let header = crate::session::entry::SessionData {
            cwd: "/tmp".into(),
            endpoint: "http://127.0.0.1:8080".into(),
            model: "test".into(),
            profile: "coding".into(),
            app: crate::session::APP_VERSION.into(),
            redact: true,
            context: None,
            permissions: None,
        };
        let mut session = crate::session::Session::create(&paths, header, true).unwrap();
        for content in [
            "fix it",
            "[totality] verify gate: files changed after the last passing verification.",
            "[localharness] review nudge: changes are in the working tree.",
        ] {
            session
                .append(EntryKind::User(UserData {
                    attachments: Vec::new(),
                    content: content.into(),
                }))
                .unwrap();
        }
        let blocks = blocks_from_session(&session);
        let users = blocks
            .iter()
            .filter(|block| matches!(block.kind, BlockKind::User(_)))
            .count();
        assert_eq!(users, 1);
        let theme = Theme::bundled("default");
        let text = joined(&blocks_to_lines(&blocks, 80, &theme, false));
        assert!(text.contains("◑ verify gate"), "{text}");
        assert!(text.contains("◑ review nudge"), "{text}");
        assert!(!text.contains("[totality]"), "{text}");
    }

    #[test]
    fn reads_fold_their_text_until_expanded_but_failures_show() {
        let theme = Theme::bundled("default");
        let read = Block::tool(
            None,
            "read",
            "a.rs",
            ToolStatus::Ok,
            None,
            "1 fn main() {}",
            None,
        );
        let text = joined(&blocks_to_lines(&[read], 80, &theme, false));
        assert_eq!(text, "✓ Read a.rs");
        let failed = Block::tool(
            None,
            "read",
            "b.rs",
            ToolStatus::Error,
            None,
            "no such file",
            None,
        );
        let text = joined(&blocks_to_lines(&[failed], 80, &theme, false));
        assert!(text.contains("⎿ no such file"), "{text}");
    }

    #[test]
    fn tool_rows_and_thoughts_group_without_blank_lines() {
        let theme = Theme::bundled("default");
        let blocks = [
            Block::user("go"),
            Block::assistant("", Some("plan".into())),
            Block::tool(None, "read", "a.rs", ToolStatus::Ok, None, "", None),
            Block::tool(None, "read", "b.rs", ToolStatus::Ok, None, "", None),
            Block::assistant("done", None),
        ];
        let mut transcript = Transcript::new(false);
        transcript.set_session(blocks.to_vec());
        transcript.prepare(80, &theme, false);
        let text = joined(transcript.lines());
        assert!(
            text.contains("tokens\n✓ Read a.rs\n✓ Read b.rs\n\n● done"),
            "{text}"
        );
        assert!(text.starts_with("▌ go\n\n∴ thought"), "{text}");
    }

    #[test]
    fn long_tool_output_collapses_until_expanded() {
        let theme = Theme::bundled("default");
        let output: Vec<String> = (1..=10).map(|n| format!("line {n}")).collect();
        let block = Block::tool(
            None,
            "bash",
            "ls",
            ToolStatus::Ok,
            None,
            output.join("\n"),
            None,
        );
        let collapsed = joined(&blocks_to_lines(
            std::slice::from_ref(&block),
            80,
            &theme,
            false,
        ));
        assert!(collapsed.contains("line 2"));
        assert!(!collapsed.contains("line 3"));
        assert!(
            collapsed.contains("line 10"),
            "command summary at the tail must remain visible"
        );
        assert!(collapsed.contains("+7 lines · ctrl+o"), "{collapsed}");

        let opts = RenderOpts {
            show_reasoning: false,
            expand_tools: true,
            live: false,
        };
        let expanded = joined(&render_block(&block, 80, &theme, opts));
        assert!(expanded.contains("line 10"));
        assert!(!expanded.contains("ctrl+o"));
    }

    #[test]
    fn short_successful_command_overflow_keeps_its_extra_line_folded() {
        let theme = Theme::bundled("default");
        let block = Block::tool(
            None,
            "bash",
            "cargo test --doc",
            ToolStatus::Ok,
            None,
            "test one ok\ntest two ok\ntest three ok\nfolded fourth line",
            None,
        );
        let collapsed = joined(&blocks_to_lines(
            std::slice::from_ref(&block),
            80,
            &theme,
            false,
        ));
        assert!(collapsed.contains("test three ok"), "{collapsed}");
        assert!(!collapsed.contains("folded fourth line"), "{collapsed}");
        assert!(collapsed.contains("+1 line · ctrl+o"), "{collapsed}");
        let expanded = joined(&render_block(
            &block,
            80,
            &theme,
            RenderOpts {
                show_reasoning: false,
                expand_tools: true,
                live: false,
            },
        ));
        assert!(expanded.contains("folded fourth line"), "{expanded}");
    }

    #[test]
    fn long_tool_targets_fit_and_keep_the_duration() {
        let theme = Theme::bundled("default");
        let block = Block::tool(
            None,
            "mcp_this_is_a_very_long_tool_name",
            "/path/to/target/文件.rs",
            ToolStatus::Running,
            None,
            "",
            None,
        );
        for width in [16, 28, 40, 80] {
            let lines = blocks_to_lines(std::slice::from_ref(&block), width, &theme, false);
            assert!(
                lines.iter().all(|line| line.width() <= width),
                "{width}: {}",
                joined(&lines)
            );
            let text = joined(&lines);
            assert!(text.contains("◐"));
            if width >= 28 {
                assert!(text.contains("running…"), "{text}");
                assert!(text.contains("/path"), "{text}");
            }
        }
    }

    #[test]
    fn edit_tools_show_change_counts_without_losing_the_diff() {
        let theme = Theme::bundled("default");
        let block = Block::tool(
            None,
            "edit",
            "src/file.rs",
            ToolStatus::Ok,
            Some(5),
            "--- a/file\n+++ b/file\n@@ -1 +1,2 @@\n-old\n+new\n+added",
            None,
        );
        let text = joined(&blocks_to_lines(&[block], 80, &theme, false));
        assert!(text.contains("+2 −1"), "{text}");
        assert!(text.contains("src/file.rs"), "{text}");
        assert!(text.contains("+added"), "{text}");
    }

    #[test]
    fn running_and_failed_tools_use_distinct_glyphs() {
        let theme = Theme::bundled("default");
        let running = Block::tool(None, "read", "a.rs", ToolStatus::Running, None, "", None);
        let failed = Block::tool(
            None,
            "edit",
            "b.rs",
            ToolStatus::Error,
            Some(5),
            "no match",
            None,
        );
        let text = joined(&blocks_to_lines(&[running, failed], 80, &theme, false));
        assert!(text.contains("◐ Read a.rs · running…"), "{text}");
        assert!(text.contains("✗ Edit b.rs · 5ms"), "{text}");
        assert!(text.contains("⎿ no match"), "{text}");
    }

    #[test]
    fn diff_fences_use_diff_colors() {
        let theme = Theme::bundled("default");
        let block = Block::assistant(
            "Patch:\n```diff\n--- a/x.rs\n+++ b/x.rs\n@@ -1 +1 @@\n-old\n+new\n```",
            None,
        );
        let lines = blocks_to_lines(&[block], 80, &theme, false);
        let text = joined(&lines);
        assert!(text.contains("+new"));
        let add = theme.color(Role::DiffAdd);
        let del = theme.color(Role::DiffDel);
        let mut saw_add = false;
        let mut saw_del = false;
        for line in &lines {
            for span in &line.spans {
                if span.content.contains("+new") && span.style.fg == Some(add) {
                    saw_add = true;
                }
                if span.content.contains("-old") && span.style.fg == Some(del) {
                    saw_del = true;
                }
            }
        }
        assert!(saw_add, "diff addition should use the DiffAdd role");
        assert!(saw_del, "diff deletion should use the DiffDel role");
    }

    #[test]
    fn reasoning_is_collapsed_by_default_and_expanded_with_ctrl_r() {
        let theme = Theme::bundled("default");
        let block = Block::assistant("answer", Some("secret thought".into()));
        let collapsed = joined(&blocks_to_lines(
            std::slice::from_ref(&block),
            80,
            &theme,
            false,
        ));
        assert!(collapsed.contains("∴ thought · 4 tokens"), "{collapsed}");
        assert!(!collapsed.contains("secret thought"));
        assert!(collapsed.contains("● answer"), "{collapsed}");

        let expanded = joined(&blocks_to_lines(&[block], 80, &theme, true));
        assert!(expanded.contains("secret thought"));
        assert!(!expanded.contains("ctrl+r"));
    }

    #[test]
    fn errors_render_with_a_cross_and_hanging_message() {
        let theme = Theme::bundled("default");
        let block = Block::error("timeout", "the request timed out");
        let lines = blocks_to_lines(&[block], 60, &theme, false);
        let text = joined(&lines);
        assert!(text.starts_with("✗ Error · timeout"), "{text}");
        assert!(text.contains("⎿ the request timed out"), "{text}");
    }

    #[test]
    fn live_user_message_renders_above_the_turns_tools() {
        let theme = Theme::bundled("default");
        let mut transcript = Transcript::new(false);
        transcript.begin_turn("fix the bug");
        transcript.text_delta("Looking.");
        transcript.tool_started("c1", "read", "src/lib.rs");
        transcript.set_viewport(40);
        transcript.prepare(80, &theme, false);
        let text = joined(transcript.lines());
        let user = text.find("fix the bug").unwrap();
        let tool = text.find("Read src/lib.rs").unwrap();
        let reply = text.find("Looking.").unwrap();
        assert!(user < reply && reply < tool, "{text}");
    }

    #[test]
    fn a_note_raised_mid_turn_renders_below_the_prompt_that_caused_it() {
        let theme = Theme::bundled("default");
        let mut transcript = Transcript::new(false);
        transcript.set_session(vec![Block::user("earlier")]);
        transcript.begin_turn("run touch new.txt");
        // A guard nudge is also written to the session, between the prompt
        // and the tool. The local note must count it when choosing an anchor.
        transcript.turn_note_recorded("notice", "one_call reminder", false);
        transcript.tool_started("c1", "bash", "touch new.txt");
        transcript.push_note("permission · bash", "$ touch new.txt", false);
        transcript.prepare(80, &theme, false);
        let text = joined(transcript.lines());
        let prompt = text.find("run touch new.txt").unwrap();
        let reminder = text.find("one_call reminder").unwrap();
        let tool = text.find("Bash").unwrap();
        let note = text.find("permission · bash").unwrap();
        assert!(
            prompt < reminder && reminder < tool && tool < note,
            "{text}"
        );

        // Committed: the note stays after the prompt and the tool row.
        transcript.finish_turn();
        transcript.set_session(vec![
            Block::user("earlier"),
            Block::user("run touch new.txt"),
            Block::note("notice", "one_call reminder", false),
            Block::tool(
                Some("c1".into()),
                "bash",
                "touch new.txt",
                ToolStatus::Ok,
                Some(5),
                "",
                None,
            ),
            Block::assistant("done".to_string(), None),
        ]);
        transcript.push_note("later", "after the turn", false);
        transcript.prepare(80, &theme, false);
        let text = joined(transcript.lines());
        let prompt = text.find("run touch new.txt").unwrap();
        let tool = text.find("Bash").unwrap();
        let note = text.find("permission · bash").unwrap();
        let done = text.find("done").unwrap();
        let later = text.find("after the turn").unwrap();
        assert!(
            prompt < tool && tool < note && note < done && done < later,
            "{text}"
        );
    }

    #[test]
    fn notes_stay_where_they_were_pushed() {
        let theme = Theme::bundled("default");
        let mut transcript = Transcript::new(false);
        transcript.set_session(vec![Block::user("first")]);
        transcript.push_note("help", "the help text", false);
        transcript.set_session(vec![Block::user("first"), Block::user("second")]);
        transcript.prepare(80, &theme, false);
        let text = joined(transcript.lines());
        let note = text.find("the help text").unwrap();
        assert!(text.find("first").unwrap() < note);
        assert!(note < text.find("second").unwrap(), "{text}");
    }

    #[test]
    fn turn_summary_reports_time_tools_failures_and_edits() {
        let theme = Theme::bundled("default");
        let block = Block {
            kind: BlockKind::TurnSummary {
                seconds: Some(75),
                tools: 4,
                failed: 1,
                edited: 2,
            },
            ts: None,
        };
        let text = joined(&blocks_to_lines(&[block], 80, &theme, false));
        assert_eq!(
            text,
            "◑ Worked for 1m 15s · 4 tool calls · 2 files changed · 1 failed"
        );
    }

    #[test]
    fn plan_folds_finished_steps_when_long() {
        let theme = Theme::bundled("default");
        let mut plan: Vec<(String, PlanStatus)> = (1..=5)
            .map(|n| (format!("done {n}"), PlanStatus::Completed))
            .collect();
        plan.push(("current".into(), PlanStatus::InProgress));
        plan.push(("next".into(), PlanStatus::Pending));
        let text = joined(&plan_lines(&plan, 60, &theme));
        assert!(text.starts_with("  ⎿ ✓ 5 done"), "{text}");
        assert!(text.contains("▸ current"));
        assert!(text.contains("○ next"));
        assert!(!text.contains("done 1"));

        let short = vec![
            ("a".to_string(), PlanStatus::Completed),
            ("b".to_string(), PlanStatus::InProgress),
        ];
        let text = joined(&plan_lines(&short, 60, &theme));
        assert!(text.contains("✓ a") && text.contains("▸ b"), "{text}");
    }

    #[test]
    fn long_words_are_broken_not_clipped() {
        let lines = wrap_styled(Line::raw("abcdefghij"), 4);
        assert_eq!(lines.len(), 3);
        assert_eq!(joined(&lines).replace('\n', ""), "abcdefghij");
    }

    #[test]
    fn test_backend_renders_tool_card() {
        let theme = Theme::bundled("default");
        let mut transcript = Transcript::new(false);
        transcript.set_session(vec![Block::tool(
            None,
            "read",
            "src/main.rs",
            ToolStatus::Running,
            None,
            "42 lines",
            None,
        )]);
        let input = TextArea::new(vec![String::new()]);
        let header = HeaderData {
            cwd: "/tmp/project".into(),
            model: "test".into(),
            logged_in: true,
            window: 1000,
            ..HeaderData::default()
        };
        let footer = FooterData::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let rects = split(frame_area(&terminal), 1, 0);
        transcript.set_viewport(rects.transcript.height as usize);
        transcript.prepare(80, &theme, false);
        terminal
            .draw(|frame| {
                let scene = Scene::bare(header.clone(), &transcript, &input, footer.clone());
                draw(frame, &scene, &theme);
            })
            .unwrap();
        let text = buffer_text(&terminal);
        assert!(text.contains("◐ Read src/main.rs · running…"), "{text}");
        assert!(text.contains("›"), "prompt glyph missing:\n{text}");
        assert!(text.contains("──────"), "input rule missing:\n{text}");
    }

    #[test]
    fn activity_line_and_plan_render_above_the_input() {
        let theme = Theme::bundled("default");
        let mut transcript = Transcript::new(false);
        let input = TextArea::new(vec![String::new()]);
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        transcript.set_viewport(10);
        transcript.prepare(100, &theme, false);
        terminal
            .draw(|frame| {
                let mut scene = Scene::bare(
                    HeaderData {
                        cwd: "/tmp/p".into(),
                        model: "m".into(),
                        logged_in: true,
                        window: 1000,
                        ..HeaderData::default()
                    },
                    &transcript,
                    &input,
                    FooterData::default(),
                );
                scene.activity = Some(ActivityData {
                    spinner: "⠋",
                    label: "Running bash".into(),
                    detail: "cargo test".into(),
                    meta: "12s · esc to interrupt".into(),
                    role: Role::Accent,
                    attention: false,
                });
                scene.plan = vec![("write tests".into(), PlanStatus::InProgress)];
                scene.busy = true;
                draw(frame, &scene, &theme);
            })
            .unwrap();
        let text = buffer_text(&terminal);
        let rows: Vec<&str> = text.lines().collect();
        let activity = rows
            .iter()
            .position(|row| row.contains("⠋ Running bash cargo test  (12s · esc to interrupt)"))
            .expect(&text);
        let plan = rows
            .iter()
            .position(|row| row.contains("▸ write tests"))
            .expect(&text);
        let input_top = rows
            .iter()
            .position(|row| row.starts_with("───"))
            .expect(&text);
        assert!(activity < plan && plan < input_top, "{text}");
    }

    fn frame_area(terminal: &Terminal<TestBackend>) -> Rect {
        Rect::new(
            0,
            0,
            terminal.backend().buffer().area().width,
            terminal.backend().buffer().area().height,
        )
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        crate::ui::buffer_text(terminal)
    }
}

#[cfg(test)]
mod perf_bench {
    use super::*;

    pub(crate) fn big_session(turns: usize) -> Vec<Block> {
        let mut blocks = Vec::new();
        for n in 0..turns {
            blocks.push(Block::user(format!(
                "please fix bug number {n} in the parser"
            )));
            blocks.push(Block::tool(
                Some(format!("c{n}")),
                "read",
                "src/lib.rs",
                ToolStatus::Ok,
                Some(12),
                "fn main() {}\nline two\nline three\nline four",
                None,
            ));
            blocks.push(Block::assistant(format!(
                "## Fix {n}\n\nHere is the **change** with `code` and a list:\n\n- one\n- two\n- three\n\n```rust\nfn parse(input: &str) -> Result<Ast, Error> {{\n    let tokens = lex(input)?;\n    let mut parser = Parser::new(tokens);\n    parser.expression()\n}}\n```\n\nThat should resolve it. {}", "lorem ipsum dolor sit amet ".repeat(20)), Some("thinking about it".into())));
        }
        blocks
    }

    fn text(lines: &[Line<'static>]) -> String {
        crate::ui::lines_text(lines)
    }

    #[test]
    fn welcome_collapses_to_diagnostics_without_touching_the_conversation() {
        let mut t = Transcript::new(false);
        let theme = Theme::bundled("default");
        t.set_banner(Some(Block {
            kind: BlockKind::Banner {
                title: "Totality 0.8.1".into(),
                hint: "/help".into(),
                rows: vec![
                    ("verify".into(), "verify not configured".into(), false),
                    ("window".into(), "context is a guess".into(), true),
                ],
            },
            ts: None,
        }));
        t.prepare(64, &theme, false);
        assert!(text(t.lines()).contains("the loop, enforced"));
        t.begin_turn("Where are the tests?");
        for width in [64, 37, 100] {
            t.prepare(width, &theme, false);
            let lines = text(t.lines());
            assert!(
                lines.contains("Where are the tests?")
                    && lines.contains("context is a guess")
                    && lines.contains("verify not configured")
            );
            assert!(!lines.contains("the loop, enforced"));
        }
        t.set_session(vec![Block::user("Where are the tests?")]);
        t.finish_turn();
        t.prepare(64, &theme, false);
        let lines = text(t.lines());
        assert_eq!(lines.matches("Where are the tests?").count(), 1);
        assert!(!lines.contains("the loop, enforced"));
        t.clear_view();
        t.prepare(64, &theme, false);
        assert!(text(t.lines()).contains("the loop, enforced"));
    }

    /// The incremental rebuild must paint exactly what a from-scratch build
    /// paints, through streaming, tool updates, notes, and a width change.
    #[test]
    fn incremental_prepare_matches_a_full_rebuild() {
        let theme = Theme::bundled("default");
        let fresh = |t: &Transcript, width: usize| {
            let mut copy = Transcript::new(false);
            copy.set_session(t.session.clone());
            copy.extra = t.extra.clone();
            copy.banner = t.banner.clone();
            copy.turn = t.turn.clone();
            copy.live_user = t.live_user.clone();
            copy.live_assistant = t.live_assistant.clone();
            copy.queued = t.queued.clone();
            copy.expand_tools = t.expand_tools;
            copy.prepare(width, &theme, false);
            text(copy.lines())
        };
        let mut t = Transcript::new(false);
        t.set_session(big_session(3));
        t.prepare(80, &theme, false);
        assert_eq!(text(t.lines()), fresh(&t, 80));

        t.begin_turn("next question");
        t.prepare(80, &theme, false);
        t.text_delta("thinking out **loud**");
        t.prepare(80, &theme, false);
        assert_eq!(text(t.lines()), fresh(&t, 80));
        t.tool_started("t1", "bash", "cargo test");
        t.prepare(80, &theme, false);
        t.tool_finished("t1", "bash", false, 1500, "ok\n3 passed", None);
        t.prepare(80, &theme, false);
        assert!(text(t.lines()).contains("3 passed"));
        assert_eq!(text(t.lines()), fresh(&t, 80));
        t.push_note("note", "a local note", false);
        t.text_delta("more text");
        t.prepare(80, &theme, false);
        assert_eq!(text(t.lines()), fresh(&t, 80));
        t.prepare(50, &theme, false);
        assert_eq!(text(t.lines()), fresh(&t, 50));
        t.finish_turn();
        t.prepare(50, &theme, false);
        assert_eq!(text(t.lines()), fresh(&t, 50));
    }

    #[test]
    fn retry_retracts_unicode_from_live_text_not_a_settled_tool_segment() {
        let theme = Theme::bundled("default");
        let mut transcript = Transcript::new(false);
        transcript.text_delta("kept 🦀");
        transcript.tool_started("read-1", "read", "example.txt");
        transcript.text_delta("rejected é🙂");
        transcript.discard_text("rejected é🙂".chars().count());
        transcript.text_delta("replacement");
        transcript.prepare(80, &theme, false);
        let rendered = crate::ui::lines_text(transcript.lines());
        assert!(rendered.contains("kept 🦀"), "{rendered}");
        assert!(rendered.contains("replacement"), "{rendered}");
        assert!(!rendered.contains("rejected"), "{rendered}");
    }

    /// Streaming through the settled-head cache paints exactly what a full
    /// render of the same text paints, at every byte.
    #[test]
    fn streamed_markdown_matches_a_full_render() {
        let theme = Theme::bundled("default");
        let key = theme_key(&theme);
        let sample = "Intro paragraph with **bold** and `code`.\n\n\
            # Heading\n\nText right after.\n\n\
            - one\n- two\n\n  continued item\n\nAfter the list.\n\n\
            1. first\n2. second\n\n\
            > quoted\n> more\n\nPlain again.\n\n\
            | a | b |\n|---|---|\n| 1 | 2 |\n\nTable done.\n\n\
            ```rust\nfn main() {\n\n    println!(\"hi\");\n}\n```\n\n\
            ```diff\n-old\n+new\n```\nDirectly after a fence.\n\n\n\
            ```\nbare fence\n```\n\n\
            Setext title\n============\n\n\
                indented code\n\n\
            \"Quoted\" start and (paren) start.\n\n\
            'single' start\n\n## Done\n\nlast words";
        for width in [30, 80] {
            let mut cache = LiveMarkdown::default();
            for (end, _) in sample.char_indices().chain([(sample.len(), ' ')]) {
                let prefix = &sample[..end];
                let streamed = cache.render(prefix, width, &theme, &key);
                let full = assistant_markdown(prefix, width, &theme);
                assert_eq!(
                    text(&streamed),
                    text(&full),
                    "width {width}, after {end} bytes: {:?}",
                    &prefix[prefix.len().saturating_sub(40)..]
                );
                assert_eq!(streamed, full, "styles differ after {end} bytes");
            }
            assert!(
                cache.head.len() > sample.len() / 2,
                "the head should settle"
            );
        }
    }
}
