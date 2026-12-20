//! Focused review for optional workflow decisions. It owns its editor so
//! reviewing or editing a commit message never overwrites the chat draft.

use std::cell::Cell;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui_textarea::{TextArea, WrapMode};
use serde_json::{Map, Value};

use crate::tools::todo::PlanStatus;
use crate::ui::theme::{Role, Theme};
use crate::ui::widgets::clip_end;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingDecision {
    Plan(Vec<(String, PlanStatus)>),
    Commit(Map<String, Value>),
    Pr(Map<String, Value>),
}

impl PendingDecision {
    pub fn title(&self) -> &'static str {
        match self {
            Self::Plan(_) => "Review plan",
            Self::Commit(_) => "Review staged commit",
            Self::Pr(payload) if payload.get("op").and_then(Value::as_str) == Some("comment") => {
                "Review pull request comment"
            }
            Self::Pr(_) => "Review draft pull request",
        }
    }

    pub fn choices(&self) -> &'static [&'static str] {
        match self {
            Self::Plan(_) => &["Keep reviewing", "Approve plan", "Discard plan"],
            Self::Commit(_) => &[
                "Keep reviewing",
                "Commit staged changes",
                "Edit commit message",
                "Drop commit preview",
            ],
            Self::Pr(payload) if payload.get("op").and_then(Value::as_str) == Some("comment") => {
                &["Keep reviewing", "Post comment", "Drop comment preview"]
            }
            Self::Pr(_) => &[
                "Keep reviewing",
                "Push branch and create draft PR",
                "Drop PR preview",
            ],
        }
    }
}

#[derive(Debug, Clone)]
pub struct DecisionModal {
    pub pending: PendingDecision,
    pub details: String,
    pub selected: usize,
    pub scroll: usize,
    pub editor: Option<TextArea<'static>>,
    pub too_small: Cell<bool>,
    pub preview_rows: Cell<usize>,
}

impl DecisionModal {
    pub fn new(pending: PendingDecision, details: String) -> Self {
        Self {
            pending,
            details,
            selected: 0,
            scroll: 0,
            editor: None,
            // Do not accept a keystroke on a review that has not been drawn.
            too_small: Cell::new(true),
            preview_rows: Cell::new(0),
        }
    }

    pub fn edit_commit(&mut self) {
        let PendingDecision::Commit(payload) = &self.pending else {
            return;
        };
        let message = payload.get("message").and_then(Value::as_str).unwrap_or("");
        let message = crate::sanitize::paste(message);
        let mut editor = TextArea::new(message.split('\n').map(str::to_string).collect());
        editor.set_wrap_mode(WrapMode::WordOrGlyph);
        self.editor = Some(editor);
        self.too_small.set(true);
    }
}

pub(crate) fn render(frame: &mut Frame, view: &DecisionModal, area: Rect, theme: &Theme) {
    let choices = view.pending.choices();
    let width = area.width.saturating_sub(4).min(112);
    let height = area.height.saturating_sub(4).min(28);
    let too_small = width < 36 || (height as usize) < choices.len() + 6;
    view.too_small.set(too_small);
    if too_small {
        frame.render_widget(
            Paragraph::new("Resize to review this decision · Esc closes")
                .style(theme.style(Role::Warning)),
            area,
        );
        return;
    }

    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    let title = if view.editor.is_some() {
        "Edit commit message"
    } else {
        view.pending.title()
    };
    let border = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.style(Role::AccentDim))
        .title(Span::styled(format!(" {title} "), theme.bold(Role::Accent)));
    let inner = border.inner(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(border, rect);

    let footer = Rect::new(inner.x, inner.bottom() - 1, inner.width, 1);
    if let Some(editor) = &view.editor {
        let mut editor = editor.clone();
        editor.set_style(theme.style(Role::Fg));
        editor.set_cursor_line_style(theme.style(Role::Fg));
        editor.set_cursor_style(theme.style(Role::Accent).add_modifier(Modifier::REVERSED));
        frame.render_widget(
            &editor,
            Rect::new(inner.x, inner.y, inner.width, inner.height - 1),
        );
        frame.render_widget(
            Paragraph::new(clip_end(
                "Ctrl+S save preview · Esc discard edit",
                inner.width as usize,
            ))
            .style(theme.style(Role::Muted)),
            footer,
        );
        return;
    }

    let preview_height = inner.height - choices.len() as u16 - 2;
    let preview_width = inner.width as usize;
    let details = crate::sanitize::display(&view.details);
    let lines: Vec<_> = details
        .split('\n')
        .flat_map(|line| crate::ui::markdown::wrap_plain(line, preview_width))
        .collect();
    let last = lines.len().saturating_sub(preview_height as usize);
    view.preview_rows.set(last);
    let start = view.scroll.min(last);
    frame.render_widget(
        Paragraph::new(
            lines
                .into_iter()
                .skip(start)
                .take(preview_height as usize)
                .map(Line::from)
                .collect::<Vec<_>>(),
        )
        .style(theme.style(Role::Fg)),
        Rect::new(inner.x, inner.y, inner.width, preview_height),
    );
    for (index, label) in choices.iter().enumerate() {
        let selected = view.selected == index;
        let marker = if selected { "▸ " } else { "  " };
        let style = if selected {
            theme.bold(Role::Accent)
        } else {
            theme.style(Role::Fg)
        };
        let line = clip_end(&format!("{marker}{}. {label}", index + 1), preview_width);
        frame.render_widget(
            Paragraph::new(line).style(style),
            Rect::new(
                inner.x,
                inner.y + preview_height + 1 + index as u16,
                inner.width,
                1,
            ),
        );
    }
    let controls = if last == 0 {
        "↑↓ choose · Enter select · Esc close".to_string()
    } else {
        format!(
            "PgUp/PgDn details ({}/{}) · ↑↓ choose · Enter select · Esc close",
            start + 1,
            last + 1
        )
    };
    frame.render_widget(
        Paragraph::new(clip_end(&controls, preview_width)).style(theme.style(Role::Muted)),
        footer,
    );
}
