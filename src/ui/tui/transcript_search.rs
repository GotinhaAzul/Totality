//! Find text in the already-rendered transcript without borrowing the composer.
use super::*;
use std::collections::HashSet;
use unicode_width::UnicodeWidthStr;

const MAX_QUERY_CHARS: usize = 200;

pub(super) struct Search {
    pub(super) query: String,
    matches: Vec<render::TranscriptHit>,
    index: usize,
    origin: Viewport,
    dirty: bool,
    reveal: bool,
    expanded_tool: Option<String>,
    toggled_tools: HashSet<String>,
}

struct Viewport {
    scroll: usize,
    follow: bool,
    new_output: bool,
}

impl Search {
    fn new(transcript: &Transcript) -> Self {
        Self {
            query: String::new(),
            matches: Vec::new(),
            index: 0,
            origin: Viewport {
                scroll: transcript.scroll_for(transcript.viewport),
                follow: transcript.follow,
                new_output: transcript.new_output,
            },
            dirty: true,
            reveal: false,
            expanded_tool: None,
            toggled_tools: HashSet::new(),
        }
    }

    pub(super) fn row(&self) -> Option<usize> {
        self.matches.get(self.index).map(|hit| hit.row)
    }

    pub(super) fn fragments(&self) -> &[String] {
        self.matches
            .get(self.index)
            .map_or(&[], |hit| hit.fragments.as_slice())
    }

    pub(super) fn cursor_x(&self) -> u16 {
        7 + UnicodeWidthStr::width(self.shown_query().as_str()) as u16
    }

    fn shown_query(&self) -> String {
        // Keep what the user is editing in view, not the beginning of a long paste.
        let mut width = 0;
        let mut from = 0;
        for (offset, ch) in self.query.char_indices().rev() {
            width += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if width > 30 {
                from = offset + ch.len_utf8();
                break;
            }
        }
        if from == 0 {
            self.query.clone()
        } else {
            format!("…{}", &self.query[from..])
        }
    }

    pub(super) fn footer(&self) -> String {
        let count = match (self.row(), self.query.is_empty()) {
            (_, true) => "type to find".into(),
            (None, false) => "no matches".into(),
            (Some(_), false) => {
                let folded = self.matches[self.index].folded;
                format!(
                    "{}/{}{}",
                    self.index + 1,
                    self.matches.len(),
                    if folded { " · folded" } else { "" }
                )
            }
        };
        format!(
            "Find: {} [{count}]  ↵ next · ↑ prev · Tab keep · Esc back · Ctrl+O tool",
            self.shown_query()
        )
    }

    fn append(&mut self, text: &str) {
        let n = MAX_QUERY_CHARS.saturating_sub(self.query.chars().count());
        self.query
            .extend(text.chars().filter(|ch| !ch.is_control()).take(n));
        self.dirty = true;
        self.reveal = true;
    }

    fn refresh(&mut self, transcript: &mut Transcript, changed: bool) {
        if self.dirty || changed || self.expanded_tool.is_some() {
            let previous = self.row();
            let anchor = self
                .expanded_tool
                .take()
                .and_then(|id| transcript.tool_range(&id));
            let query = self.query.to_lowercase();
            self.matches = if query.is_empty() {
                Vec::new()
            } else {
                transcript.search_hits(&query)
            };
            let from = anchor
                .as_ref()
                .map(|range| range.start)
                .or(previous)
                .unwrap_or(self.origin.scroll);
            self.index = self
                .matches
                .iter()
                .position(|hit| hit.row >= from)
                .unwrap_or(0);
            self.dirty = false;
            if let Some(range) = anchor {
                let row = self
                    .row()
                    .filter(|row| range.contains(row))
                    .unwrap_or(range.start);
                transcript.reveal_line(row);
                self.reveal = false;
                return;
            }
            self.reveal |= previous != self.row();
        }
        if self.reveal {
            if let Some(row) = self.row() {
                transcript.reveal_line(row);
            }
            self.reveal = false;
        }
    }

    fn step(&mut self, reverse: bool) {
        let len = self.matches.len();
        if len > 0 {
            self.index = (self.index + if reverse { len - 1 } else { 1 }) % len;
            self.reveal = true;
        }
    }
}

impl App {
    pub(super) fn refresh_transcript_search(&mut self, changed: bool) {
        if let Some(search) = &mut self.transcript_search {
            search.refresh(&mut self.transcript, changed);
        }
    }

    pub(super) fn cancel_transcript_search(&mut self) {
        if let Some(search) = self.transcript_search.take() {
            for tool in search.toggled_tools {
                self.transcript.toggle_tool(&tool);
            }
            self.transcript.scroll = search.origin.scroll;
            self.transcript.follow = search.origin.follow;
            // If new lines arrived while we searched, preserve that reminder.
            self.transcript.new_output =
                !search.origin.follow && (self.transcript.new_output || search.origin.new_output);
        }
    }

    pub(super) fn paste_transcript_query(&mut self, text: &str) -> bool {
        let Some(search) = &mut self.transcript_search else {
            return false;
        };
        search.append(&text.split_whitespace().collect::<Vec<_>>().join(" "));
        true
    }

    pub(super) fn handle_transcript_search(&mut self, key: &KeyEvent) -> bool {
        let find = key.code == KeyCode::Char('/') && key.modifiers.contains(KeyModifiers::ALT);
        if self.transcript_search.is_none() {
            if find {
                self.transcript_search = Some(Search::new(&self.transcript));
            }
            return find;
        }
        let search = self.transcript_search.as_mut().expect("search is open");
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        // The event loop can drain a paste and its next key before painting.
        // Select against the new query, not against the previous paint's matches.
        if search.expanded_tool.is_none()
            && (matches!(
                key.code,
                KeyCode::Enter | KeyCode::Tab | KeyCode::Up | KeyCode::Down
            ) || key.code == KeyCode::Char('o') && ctrl && !alt)
        {
            search.refresh(&mut self.transcript, false);
        }
        match key.code {
            KeyCode::Esc => self.cancel_transcript_search(),
            KeyCode::Tab | KeyCode::Enter if ctrl || key.code == KeyCode::Tab => {
                if search.row().is_some() {
                    self.transcript_search = None;
                }
            }
            KeyCode::Up => search.step(true),
            KeyCode::Down => search.step(false),
            KeyCode::Enter if !alt => search.step(key.modifiers.contains(KeyModifiers::SHIFT)),
            KeyCode::Backspace if !ctrl && !alt => {
                search.query.pop();
                search.dirty = true;
                search.reveal = true;
            }
            KeyCode::Char('o') if ctrl && !alt => {
                if let Some(row) = search.row()
                    && let Some(tool) = self.transcript.toggle_tool_on_line(row)
                {
                    if !search.toggled_tools.remove(&tool) {
                        search.toggled_tools.insert(tool.clone());
                    }
                    search.expanded_tool = Some(tool);
                }
            }
            KeyCode::Char(ch) if !ctrl && !alt => search.append(ch.encode_utf8(&mut [0; 4])),
            _ => {}
        }
        true
    }
}
