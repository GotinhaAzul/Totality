//! TUI application.

pub(crate) mod art;
pub(crate) mod collection_settings;
pub(crate) mod complete;
pub(crate) mod decision;
pub(crate) mod highlight;
pub(crate) mod input;
pub(crate) mod markdown;
pub(crate) mod provider_setup;
pub mod render;
pub(crate) mod settings_view;
pub(crate) mod talk;
pub(crate) mod theme;
pub mod tree;
pub(crate) mod tui;
pub(crate) mod widgets;

use anyhow::Result;

use crate::app::Runtime;
use crate::skills::SkillIndex;

#[derive(Debug, Clone)]
pub struct UiOptions {
    pub no_color: bool,
    pub trust: bool,
    pub skills: SkillIndex,
}

/// Run the interactive TUI until the user quits.
pub async fn run(runtime: Runtime, options: UiOptions) -> Result<()> {
    tui::run(runtime, options).await
}

/// Flatten rendered lines into plain text, one line per entry.
#[cfg(test)]
pub(crate) fn lines_text(lines: &[ratatui::text::Line<'_>]) -> String {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Everything a test terminal drew, row by row.
#[cfg(test)]
pub(crate) fn buffer_text(terminal: &ratatui::Terminal<ratatui::backend::TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    let area = *buffer.area();
    let mut out = String::new();
    for y in 0..area.height {
        for x in 0..area.width {
            if let Some(cell) = buffer.cell((x, y)) {
                out.push_str(cell.symbol());
            }
        }
        out.push('\n');
    }
    out
}
