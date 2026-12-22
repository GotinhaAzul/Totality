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
    pub page_step: Cell<usize>,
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
            page_step: Cell::new(1),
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

/// Style one preview line: `Key: value` facts get a muted key, bare
/// `section:` headings are muted and bold, and plan steps get an accent
/// number, so the eye finds the decision's facts before its prose.
fn detail_line(line: String, theme: &Theme) -> Line<'static> {
    let indented = line.starts_with(char::is_whitespace);
    if !indented && line.ends_with(':') && line.len() <= 40 {
        return Line::styled(line, theme.bold(Role::Muted));
    }
    if !indented
        && let Some((key, value)) = line.split_once(": ")
        && key.len() <= 32
        && !key.contains(['.', '`'])
    {
        return Line::from(vec![
            Span::styled(format!("{key}: "), theme.style(Role::Muted)),
            Span::styled(value.to_string(), theme.style(Role::Fg)),
        ]);
    }
    if !indented
        && let Some((number, step)) = line.split_once(". ")
        && !number.is_empty()
        && number.chars().all(|ch| ch.is_ascii_digit())
    {
        return Line::from(vec![
            Span::styled(format!("{number}. "), theme.bold(Role::Accent)),
            Span::styled(step.to_string(), theme.style(Role::Fg)),
        ]);
    }
    Line::styled(line, theme.style(Role::Fg))
}

/// Choices that throw away the pending work read as a warning.
fn is_destructive(label: &str) -> bool {
    label.starts_with("Drop") || label.starts_with("Discard")
}

pub(crate) fn render(frame: &mut Frame, view: &DecisionModal, area: Rect, theme: &Theme) {
    let choices = view.pending.choices();
    let width = area.width.saturating_sub(4).min(100);
    let max_height = area.height.saturating_sub(4).min(30);
    // Border, top padding, a gap and the divider, the gap above the hint,
    // and the hint.
    let chrome: u16 = 7;
    let too_small = width < 36 || (max_height as usize) < choices.len() + chrome as usize + 1;
    view.too_small.set(too_small);
    if too_small {
        frame.render_widget(
            Paragraph::new("Resize to review this decision · Esc closes")
                .style(theme.style(Role::Warning)),
            area,
        );
        return;
    }

    // One column of padding on each side, inside the border.
    let text_width = width.saturating_sub(4) as usize;
    let details = crate::sanitize::display(&view.details);
    let lines: Vec<String> = details
        .trim_end()
        .split('\n')
        .flat_map(|line| crate::ui::markdown::wrap_plain(line, text_width))
        .collect();
    // Fit the panel to its content; the editor keeps the full height.
    let height = if let Some(editor) = &view.editor {
        // Room to grow a body below the subject line without filling the screen.
        (editor.lines().len() as u16 + 10).max(16).min(max_height)
    } else {
        (lines.len() as u16 + choices.len() as u16 + chrome)
            .max(14)
            .min(max_height)
    };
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
    let inner = Rect::new(
        inner.x + 1,
        inner.y + 1,
        inner.width.saturating_sub(2),
        inner.height.saturating_sub(1),
    );

    let footer = Rect::new(inner.x, inner.bottom() - 1, inner.width, 1);
    let hint = |frame: &mut Frame, text: &str| {
        frame.render_widget(
            Paragraph::new(clip_end(text, inner.width as usize)).style(theme.style(Role::Muted)),
            footer,
        );
    };
    if let Some(editor) = &view.editor {
        let mut editor = editor.clone();
        editor.set_style(theme.style(Role::Fg));
        editor.set_cursor_line_style(theme.style(Role::Fg));
        editor.set_cursor_style(theme.style(Role::Accent).add_modifier(Modifier::REVERSED));
        frame.render_widget(
            &editor,
            Rect::new(inner.x, inner.y, inner.width, inner.height - 2),
        );
        hint(frame, "Ctrl+S save preview · Esc discard edit");
        return;
    }

    let preview_height = inner.height - choices.len() as u16 - 4;
    let last = lines.len().saturating_sub(preview_height as usize);
    view.preview_rows.set(last);
    // Overlap one row for context, but always advance in a one-row split.
    view.page_step
        .set(usize::from(preview_height).saturating_sub(1).max(1));
    let start = view.scroll.min(last);
    frame.render_widget(
        Paragraph::new(
            lines
                .into_iter()
                .skip(start)
                .take(preview_height as usize)
                .map(|line| detail_line(line, theme))
                .collect::<Vec<_>>(),
        ),
        Rect::new(inner.x, inner.y, inner.width, preview_height),
    );

    // A divider between what is being decided and the decision itself, with
    // the scroll position on it when the details do not fit.
    let divider_y = inner.y + preview_height + 1;
    let position = if last == 0 {
        String::new()
    } else {
        format!(" {}/{} ", start + 1, last + 1)
    };
    let rule = (inner.width as usize).saturating_sub(position.chars().count());
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("─".repeat(rule), theme.style(Role::Border)),
            Span::styled(position, theme.style(Role::Muted)),
        ])),
        Rect::new(inner.x, divider_y, inner.width, 1),
    );

    for (index, label) in choices.iter().enumerate() {
        let selected = view.selected == index;
        let number = format!("{}. ", index + 1);
        let role = if is_destructive(label) {
            Role::Warning
        } else {
            Role::Fg
        };
        let line = if selected {
            Line::from(vec![
                Span::styled("▸ ", theme.bold(Role::Accent)),
                Span::styled(number, theme.bold(Role::Accent)),
                Span::styled(
                    clip_end(label, (inner.width as usize).saturating_sub(5)),
                    theme.bold(if role == Role::Warning {
                        Role::Warning
                    } else {
                        Role::Accent
                    }),
                ),
            ])
        } else {
            Line::from(vec![
                Span::raw("  "),
                Span::styled(number, theme.style(Role::Muted)),
                Span::styled(
                    clip_end(label, (inner.width as usize).saturating_sub(5)),
                    theme.style(role),
                ),
            ])
        };
        frame.render_widget(
            // The selected choice is a full-width bar, like the pickers.
            Paragraph::new(line).style(if selected {
                ratatui::style::Style::default().bg(theme.color(Role::Selection))
            } else {
                ratatui::style::Style::default()
            }),
            Rect::new(inner.x, divider_y + 1 + index as u16, inner.width, 1),
        );
    }
    let controls = if last == 0 {
        "↑↓ choose · Enter select · Esc close"
    } else {
        "↑↓ choose · Enter select · PgUp/PgDn details · Esc close"
    };
    hint(frame, controls);
}
