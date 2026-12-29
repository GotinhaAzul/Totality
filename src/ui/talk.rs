//! Compact conversation view. All meter samples and tool states come from the
//! real media and agent paths. Opening the view alone never opens a device.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::tools::todo::PlanStatus;
use crate::ui::render::{Block, BlockKind, ToolStatus};
use crate::ui::theme::{Role, Theme};
use crate::ui::widgets::clip_end;

const METER_STEPS: u8 = 24;
const METER_STALE: Duration = Duration::from_millis(120);
const CAPTION_CHARS: usize = 4096;
const RECENT_TOOLS: usize = 12;

/// Only the current level and the timestamp of its last sample are retained.
/// A short exponential attack/release smooths real PCM energy; zero or stale
/// samples reset immediately. No PCM, scrolling history or invented motion.
#[derive(Default)]
pub(crate) struct LiveMeter {
    smoothed: f32,
    step: u8,
    observed: Option<Instant>,
}

impl LiveMeter {
    pub fn observe(&mut self, rms: f32) -> bool {
        self.observe_at(rms, Instant::now())
    }

    fn observe_at(&mut self, rms: f32, now: Instant) -> bool {
        let before = self.step;
        if !rms.is_finite() || rms <= 0.0 {
            self.clear();
            return before != 0;
        }
        // Root compresses the dynamic range to make normal speech readable;
        // the source is still normalized RMS, not a synthesized animation.
        let target = rms.clamp(0.0, 1.0).sqrt();
        if self
            .observed
            .is_none_or(|when| now.saturating_duration_since(when) >= METER_STALE)
        {
            self.smoothed = target;
        } else {
            let gain = if target > self.smoothed { 0.72 } else { 0.45 };
            self.smoothed += (target - self.smoothed) * gain;
        }
        self.observed = Some(now);
        self.step = (self.smoothed * f32::from(METER_STEPS)).round() as u8;
        self.step != before
    }

    pub fn clear(&mut self) -> bool {
        let changed = self.step != 0;
        *self = Self::default();
        changed
    }

    pub fn expire(&mut self) -> bool {
        self.expire_at(Instant::now())
    }

    fn expire_at(&mut self, now: Instant) -> bool {
        if self
            .observed
            .is_some_and(|when| now.saturating_duration_since(when) >= METER_STALE)
        {
            return self.clear();
        }
        false
    }

    pub fn level(&self) -> f32 {
        f32::from(self.step) / f32::from(METER_STEPS)
    }
}

#[derive(Debug, Clone)]
struct ToolRow {
    id: String,
    name: String,
    detail: String,
    status: ToolStatus,
}

#[derive(Default)]
pub(crate) struct TalkView {
    pub enabled: bool,
    pub mic: LiveMeter,
    pub speaker: LiveMeter,
    caption: String,
    live_caption: String,
    user_caption: String,
    tools: VecDeque<ToolRow>,
}

fn append_bounded(target: &mut String, text: &str) {
    // The view is a recent caption, not the session's canonical transcript.
    // Keep the tail on a Unicode character boundary, bounded even on an
    // extremely large response. The transcript still retains its full text.
    // A restore can supply an entire long turn. Copying it and then
    // draining the prefix keeps the large allocation alive across turns.
    // Slice at a UTF-8 boundary before copying when old text cannot remain.
    if text.len() >= CAPTION_CHARS
        && let Some((start, _)) = text.char_indices().rev().nth(CAPTION_CHARS - 1)
    {
        target.clear();
        target.push_str(&text[start..]);
        return;
    }
    target.push_str(text);
    let excess = target.chars().count().saturating_sub(CAPTION_CHARS);
    if excess > 0 {
        let byte = target
            .char_indices()
            .nth(excess)
            .map(|(at, _)| at)
            .unwrap_or(target.len());
        target.drain(..byte);
    }
}

impl TalkView {
    pub fn begin(&mut self, text: &str) {
        self.caption.clear();
        self.live_caption.clear();
        self.user_caption.clear();
        append_bounded(&mut self.user_caption, text);
        self.tools.clear();
        self.mic.clear();
        self.speaker.clear();
    }

    pub fn text_delta(&mut self, delta: &str) {
        // The harness emits canonical committed text separately. A live
        // audio caption is never appended to that durable/settled caption.
        self.live_caption.clear();
        append_bounded(&mut self.caption, delta);
    }

    pub fn live_delta(&mut self, delta: &str) {
        append_bounded(&mut self.live_caption, delta);
    }

    pub(crate) fn caption(&self) -> (&'static str, &str) {
        if self.live_caption.is_empty() {
            ("Model", &self.caption)
        } else {
            ("Live", &self.live_caption)
        }
    }

    pub(crate) fn user_text(&self) -> &str {
        &self.user_caption
    }

    pub(crate) fn recent_tools(&self) -> impl Iterator<Item = (&str, &str, ToolStatus)> {
        self.tools
            .iter()
            .filter(|tool| tool.status == ToolStatus::Running)
            .chain(
                self.tools
                    .iter()
                    .rev()
                    .filter(|tool| tool.status != ToolStatus::Running),
            )
            .map(|tool| (tool.name.as_str(), tool.detail.as_str(), tool.status))
    }

    pub fn user_caption(&mut self, text: &str) {
        self.user_caption.clear();
        append_bounded(&mut self.user_caption, text);
    }

    pub fn discard_text(&mut self, chars: usize) {
        self.live_caption.clear();
        crate::turn_text::discard_suffix(&mut self.caption, chars);
    }

    pub fn tool_start(&mut self, id: &str, name: &str, detail: &str) {
        if let Some(row) = self.tools.iter_mut().find(|row| row.id == id) {
            row.status = ToolStatus::Running;
            row.name = clip_label(name, 80);
            row.detail = clip_label(detail, 160);
            return;
        }
        self.tool_row(ToolRow {
            id: id.into(),
            name: clip_label(name, 80),
            detail: clip_label(detail, 160),
            status: ToolStatus::Running,
        });
    }

    pub fn tool_finish(&mut self, id: &str, name: &str, failed: bool) {
        let status = if failed {
            ToolStatus::Error
        } else {
            ToolStatus::Ok
        };
        if let Some(row) = self.tools.iter_mut().find(|row| row.id == id) {
            row.status = status;
            return;
        }
        self.tool_row(ToolRow {
            id: id.into(),
            name: clip_label(name, 80),
            detail: String::new(),
            status,
        });
    }

    fn tool_row(&mut self, row: ToolRow) {
        if self.tools.len() == RECENT_TOOLS {
            // Prefer evicting settled rows while a multi-call batch runs.
            if let Some(index) = self
                .tools
                .iter()
                .position(|tool| tool.status != ToolStatus::Running)
            {
                self.tools.remove(index);
            } else {
                self.tools.pop_front();
            }
        }
        self.tools.push_back(row);
    }

    /// Rebuild from the active branch on resume/rewind/turn completion, so
    /// this view cannot retain another session's caption or tool details.
    pub fn restore(&mut self, blocks: &[Block]) {
        let start = blocks
            .iter()
            .rposition(|block| matches!(block.kind, BlockKind::User(_)))
            .unwrap_or(blocks.len());
        self.restore_from(blocks[start..].iter());
    }

    pub fn restore_from<'a>(&mut self, blocks: impl IntoIterator<Item = &'a Block>) {
        self.caption.clear();
        self.live_caption.clear();
        self.user_caption.clear();
        self.tools.clear();
        for block in blocks {
            match &block.kind {
                BlockKind::User(text) => {
                    self.caption.clear();
                    self.user_caption(text);
                }
                BlockKind::Assistant { text, .. } => {
                    self.caption.clear();
                    append_bounded(&mut self.caption, text);
                }
                BlockKind::Tool {
                    call_id,
                    name,
                    summary,
                    status,
                    ..
                } => self.tool_row(ToolRow {
                    id: call_id.clone().unwrap_or_default(),
                    name: clip_label(name, 80),
                    detail: clip_label(summary, 160),
                    status: *status,
                }),
                _ => {}
            }
        }
    }
}

/// Device/action statuses are declarative, not inferred from the model name.
pub(crate) struct Presentation<'a> {
    pub view: &'a TalkView,
    pub plan: &'a [(String, PlanStatus)],
    pub state: &'a str,
    pub state_role: Role,
    pub protocol: Option<&'a str>,
    pub destination: Option<&'a str>,
    pub unavailable: Option<&'a str>,
    pub mic_available: bool,
    pub mic_opening: bool,
    pub mic_on: bool,
    pub speaker_available: bool,
    pub speaker_on: bool,
    pub playback_buffering: bool,
    pub playback_active: bool,
    pub attention: Option<&'a str>,
    pub active_tools: usize,
    pub audio_error: Option<&'a str>,
}

impl Presentation<'_> {
    /// Both sides can be live in a duplex session. Device flags also mask
    /// any residual value immediately when the mic/speaker is closed.
    pub(crate) fn meter_lanes(&self) -> impl Iterator<Item = (bool, f32)> {
        [
            (
                true,
                if self.mic_on {
                    self.view.mic.level()
                } else {
                    0.0
                },
            ),
            (
                false,
                if self.playback_active {
                    self.view.speaker.level()
                } else {
                    0.0
                },
            ),
        ]
        .into_iter()
        .filter(|(_, level)| *level > 0.0)
    }

    pub(crate) fn meter_idle_text(&self) -> &'static str {
        if self.mic_on || self.playback_active {
            "Audio quiet"
        } else {
            "No active audio"
        }
    }
}

/// Source identity does not depend on a user's theme's accent palette.
/// ANSI16 has no exact orange; its closest visible warm color is yellow.
pub(crate) fn meter_color(theme: &Theme, user: bool) -> Color {
    if theme.no_color {
        return Color::Reset;
    }
    let rgb = if user {
        Color::Rgb(96, 165, 250)
    } else {
        Color::Rgb(251, 146, 60)
    };
    crate::ui::theme::convert(rgb, theme.color_mode)
}

/// Fixed odd width keeps the center column unambiguous at every level.
/// Only terminal resize may change the width, not speech.
pub(crate) fn meter_width(available: usize) -> usize {
    let width = available.min(21);
    if width == 0 { 0 } else { (width - 1) | 1 }
}

/// A stationary, symmetric spatial taper of the current measured level.
/// Columns do not encode time or frequency. The center has full weight;
/// outer columns taper to a permanent thin rail. No generated audio motion.
pub(crate) fn meter_column_radius(level: f32, column: usize, width: usize, radius: usize) -> usize {
    if width == 0 || column >= width || !level.is_finite() || level <= 0.0 {
        return 0;
    }
    let half = (width - 1) as f32 / 2.0;
    let taper = if half == 0.0 {
        1.0
    } else {
        (1.0 - ((column as f32 - half).abs() / half)).max(0.0)
    };
    (level.clamp(0.0, 1.0) * taper * taper * radius as f32).round() as usize
}

/// Each terminal cell represents two horizontal by four vertical pixels.
/// Half-cell symmetry uses a two-pixel stationary rail; every added dot
/// above it has a matching dot below it. This is resolution, not history.
fn meter_raster(level: f32, width: usize, rows: usize) -> Vec<String> {
    const PAIR: [u32; 4] = [0x09, 0x12, 0x24, 0xc0];
    if rows == 0 {
        return Vec::new();
    }
    let half = rows * 2;
    let radii: Vec<_> = (0..width)
        .map(|x| meter_column_radius(level, x, width, half - 1))
        .collect();
    (0..rows)
        .map(|row| {
            radii
                .iter()
                .map(|radius| {
                    let lo = half - 1 - radius;
                    let hi = half + radius;
                    let mut dots = 0;
                    for (sub, pair) in PAIR.iter().enumerate() {
                        let y = row * 4 + sub;
                        if (lo..=hi).contains(&y) {
                            dots |= pair;
                        }
                    }
                    char::from_u32(0x2800 + dots).unwrap_or(' ')
                })
                .collect()
        })
        .collect()
}

fn at(area: Rect, offset: u16, height: u16) -> Rect {
    Rect::new(
        area.x,
        area.y.saturating_add(offset),
        area.width,
        height.min(area.height.saturating_sub(offset)),
    )
}

fn inset(area: Rect, horizontal: u16) -> Rect {
    let inset = horizontal.min(area.width / 2);
    Rect::new(
        area.x.saturating_add(inset),
        area.y,
        area.width.saturating_sub(inset * 2),
        area.height,
    )
}

fn clip_label(text: &str, width: usize) -> String {
    clip_end(&crate::text::one_line(text, CAPTION_CHARS), width)
}

fn line(frame: &mut Frame, area: Rect, text: &str, role: Role, theme: &Theme) {
    if area.width > 0 && area.height > 0 {
        frame.render_widget(
            Paragraph::new(clip_label(text, area.width as usize)).style(theme.style(role)),
            at(area, 0, 1),
        );
    }
}

fn render_lane(
    frame: &mut Frame,
    area: Rect,
    source: Option<bool>,
    level: f32,
    theme: &Theme,
) -> (u16, u16) {
    if area.width == 0 || area.height == 0 {
        return (0, 0);
    }
    let rows = area.height.min(3);
    let y = (area.height - rows) / 2;
    let label = match source {
        Some(true) => "You",
        Some(false) => "Model",
        None => "Idle",
    };
    let prefix = usize::from(area.width >= 9) * 7;
    let width = meter_width((area.width as usize).saturating_sub(prefix));
    let style = match source {
        Some(user) if level > 0.0 => Style::default().fg(meter_color(theme, user)),
        _ => theme.style(Role::Muted),
    };
    let lines = meter_raster(level, width, rows as usize)
        .into_iter()
        .enumerate()
        .map(|(i, pixels)| {
            let text = if prefix > 0 && i == (rows as usize - 1) / 2 {
                format!("{label:>5}  ")
            } else {
                " ".repeat(prefix)
            };
            Line::from(vec![
                Span::styled(text, theme.style(Role::Muted)),
                Span::styled(pixels, style),
            ])
            .centered()
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), at(area, y, rows));
    (y, rows)
}

fn render_meter(frame: &mut Frame, area: Rect, p: &Presentation<'_>, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let mut lanes = p.meter_lanes();
    let Some((user, level)) = lanes.next() else {
        let (y, rows) = render_lane(frame, area, None, 0.0, theme);
        let status_row = if y + rows < area.height {
            Some(y + rows)
        } else if y > 0 {
            Some(y - 1)
        } else {
            None
        };
        if let Some(row) = status_row {
            frame.render_widget(
                Paragraph::new(p.meter_idle_text())
                    .centered()
                    .style(theme.style(Role::Muted)),
                at(area, row, 1),
            );
        }
        return;
    };
    if let Some((other, other_level)) = lanes.next() {
        if area.height >= 2 {
            let first = area.height / 2;
            render_lane(frame, at(area, 0, first), Some(user), level, theme);
            render_lane(
                frame,
                at(area, first, area.height - first),
                Some(other),
                other_level,
                theme,
            );
        } else {
            let half = area.width / 2;
            for (x, width, speaker, energy) in [
                (0, half, user, level),
                (half, area.width - half, other, other_level),
            ] {
                render_lane(
                    frame,
                    Rect::new(area.x + x, area.y, width, 1),
                    Some(speaker),
                    energy,
                    theme,
                );
            }
        }
    } else {
        render_lane(frame, area, Some(user), level, theme);
    }
}

fn tail(text: &str, count: usize) -> &str {
    let bytes = text
        .char_indices()
        .rev()
        .nth(count.saturating_sub(1))
        .map(|(at, _)| at)
        .unwrap_or(0);
    &text[bytes..]
}

fn caption_block(frame: &mut Frame, area: Rect, label: &str, text: &str, theme: &Theme) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    if area.height == 1 {
        // Even the smallest visible live caption must show its newest
        // text, not a permanently empty speaker label or a stale prefix.
        let width = area.width as usize;
        let clean = crate::sanitize::display(text);
        let rows = crate::ui::markdown::wrap_plain(
            clean.trim_end().rsplit('\n').next().unwrap_or_default(),
            width,
        );
        if let Some(latest) = rows.last() {
            line(frame, area, latest, Role::Fg, theme);
        }
        return;
    }
    line(frame, area, label, Role::Muted, theme);
    let target = at(area, 1, area.height.saturating_sub(1));
    if target.height == 0 {
        return;
    }
    let sanitized = crate::sanitize::display(text);
    let rows: Vec<String> = tail(
        sanitized.as_ref(),
        target.width as usize * target.height as usize * 2,
    )
    .split('\n')
    .flat_map(|line| crate::ui::markdown::wrap_plain(line, target.width as usize))
    .collect();
    let start = rows.len().saturating_sub(target.height as usize);
    let lines: Vec<Line> = rows[start..]
        .iter()
        .map(|s| Line::styled(s.clone(), theme.style(Role::Fg)))
        .collect();
    frame.render_widget(Paragraph::new(lines), target);
}

fn conversation(frame: &mut Frame, area: Rect, p: &Presentation<'_>, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let area = inset(area, u16::from(area.width > 12));
    let protocol = p.protocol.unwrap_or("not configured");
    line(
        frame,
        area,
        &format!("CONVERSATION · {protocol}"),
        Role::Accent,
        theme,
    );
    line(frame, at(area, 1, 1), p.state, p.state_role, theme);

    if area.height < 5 {
        if area.height > 2 {
            let status = p.attention.or(p.audio_error).or(p.unavailable);
            if let Some(status) = status {
                line(frame, at(area, 2, 1), status, Role::Warning, theme);
            } else if let Some(destination) = p.destination {
                line(
                    frame,
                    at(area, 2, 1),
                    &format!("Audio to {destination}"),
                    Role::Warning,
                    theme,
                );
            } else {
                render_meter(frame, at(area, 2, 1), p, theme);
                if area.height > 3 {
                    let (label, text) = p.view.caption();
                    let (label, text) = if text.is_empty() {
                        ("You", p.view.user_text())
                    } else {
                        (label, text)
                    };
                    caption_block(frame, at(area, 3, 1), label, text, theme);
                }
            }
        }
        return;
    }

    let mut cursor = 2;
    if let Some(destination) = p.destination {
        line(
            frame,
            at(area, cursor, 1),
            &format!("Audio to {destination}"),
            Role::Warning,
            theme,
        );
        cursor += 1;
    }
    if let Some(error) = p.audio_error.or(p.unavailable) {
        line(frame, at(area, cursor, 1), error, Role::Warning, theme);
        cursor += 1;
    }
    let mic = if p.mic_on {
        "Mic ON · Alt+M send"
    } else if p.mic_opening {
        "Mic opening · Alt+M cancel"
    } else if p.mic_available {
        "Mic off · Alt+M record"
    } else {
        "Mic unavailable"
    };
    let speaker = if p.playback_active {
        "Speaker playing"
    } else if p.playback_buffering {
        "Speaker starting"
    } else if !p.speaker_available {
        "Speaker unavailable/off"
    } else if p.speaker_on {
        "Speaker ready"
    } else {
        "Speaker idle"
    };
    let controls = format!("{mic} | {speaker}");
    line(
        frame,
        at(area, cursor, 1),
        &controls,
        if p.mic_on { Role::Success } else { Role::Muted },
        theme,
    );
    cursor += 1;

    let remaining = area.height.saturating_sub(cursor);
    let footer_rows = u16::from(remaining >= 3);
    let reserved_meter_row = u16::from(remaining > 0);
    let caption_rows = if remaining >= 5 {
        (remaining / 2).clamp(3, 7)
    } else {
        remaining.saturating_sub(footer_rows + reserved_meter_row)
    };
    let wave_rows = remaining.saturating_sub(caption_rows + footer_rows);
    if wave_rows > 0 {
        render_meter(frame, at(area, cursor, wave_rows), p, theme);
        cursor += wave_rows;
    }
    if caption_rows > 0 {
        if p.view.caption().1.is_empty() && p.view.user_caption.is_empty() {
            cursor += caption_rows;
        } else if !p.view.user_caption.is_empty()
            && !p.view.caption().1.is_empty()
            && caption_rows >= 5
        {
            caption_block(
                frame,
                at(area, cursor, 2),
                "You",
                &p.view.user_caption,
                theme,
            );
            cursor += 2;
            caption_block(
                frame,
                at(area, cursor, caption_rows - 2),
                p.view.caption().0,
                p.view.caption().1,
                theme,
            );
            cursor += caption_rows - 2;
        } else {
            let caption = p.view.caption();
            let (label, text) = if caption.1.is_empty() {
                ("You", p.view.user_text())
            } else {
                caption
            };
            caption_block(frame, at(area, cursor, caption_rows), label, text, theme);
            cursor += caption_rows;
        }
    }
    if footer_rows > 0 {
        line(
            frame,
            at(area, cursor, 1),
            "Alt+C chat · live screen unavailable",
            Role::Muted,
            theme,
        );
    }
}

fn harness(frame: &mut Frame, area: Rect, p: &Presentation<'_>, theme: &Theme) {
    let area = inset(area, u16::from(area.width > 12));
    if area.width == 0 || area.height == 0 {
        return;
    }
    let title = if p.active_tools > 0 {
        format!("HARNESS · {} active", p.active_tools)
    } else {
        "HARNESS".into()
    };
    line(frame, area, &title, Role::Moon, theme);
    let mut lines = Vec::<Line<'static>>::new();
    let width = area.width as usize;

    if let Some(attention) = p.attention {
        lines.push(Line::styled(
            clip_label(&format!("! {attention}"), width),
            theme.bold(Role::Warning),
        ));
    }
    // Running calls before finished history. Status is legible without color.
    for (name, detail, status) in p.view.recent_tools() {
        let (symbol, role) = match status {
            ToolStatus::Running => ("…", Role::ToolRunning),
            ToolStatus::Ok => ("✓", Role::ToolOk),
            ToolStatus::Error => ("×", Role::ToolError),
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{symbol} "), theme.bold(role)),
            Span::styled(
                clip_end(
                    &if detail.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{name} · {detail}")
                    },
                    width.saturating_sub(2),
                ),
                theme.style(Role::Fg),
            ),
        ]));
    }
    for (title, status) in p.plan {
        let (symbol, role) = match status {
            PlanStatus::Pending => ("○", Role::Muted),
            PlanStatus::InProgress => ("▸", Role::Accent),
            PlanStatus::Completed => ("✓", Role::Success),
        };
        lines.push(Line::styled(
            clip_label(&format!("{symbol} {title}"), width),
            theme.style(role),
        ));
    }
    if lines.is_empty() {
        lines.push(Line::styled("No tool activity", theme.style(Role::Muted)));
    }
    let limit = area.height.saturating_sub(1) as usize;
    if limit == 0 {
        return;
    }
    if lines.len() > limit && limit > 1 {
        let hidden = lines.len() - limit + 1;
        lines.truncate(limit - 1);
        lines.push(Line::styled(
            clip_end(&format!("+{hidden} · Alt+C details"), width),
            theme.style(Role::Muted),
        ));
    }
    lines.truncate(limit);
    frame.render_widget(Paragraph::new(lines), at(area, 1, limit as u16));
}

pub(crate) fn draw(frame: &mut Frame, area: Rect, p: &Presentation<'_>, theme: &Theme) {
    // Large screens match the sketch: voice at left, narrow harness at right.
    // Small terminals stack, keeping state and actual pending approvals visible.
    if area.width >= 76 {
        let harness_width = (area.width / 3).clamp(26, 40);
        let voice_width = area.width.saturating_sub(harness_width + 1);
        let voice = Rect::new(area.x, area.y, voice_width, area.height);
        let split = Rect::new(area.x + voice_width, area.y, 1, area.height);
        for y in split.top()..split.bottom() {
            line(frame, Rect::new(split.x, y, 1, 1), "│", Role::Border, theme);
        }
        conversation(frame, voice, p, theme);
        harness(
            frame,
            Rect::new(split.right(), area.y, harness_width, area.height),
            p,
            theme,
        );
    } else if area.height >= 10 {
        let rows = (area.height / 3).clamp(3, 7);
        let voice = at(area, 0, area.height.saturating_sub(rows));
        conversation(frame, voice, p, theme);
        harness(frame, at(area, voice.height, rows), p, theme);
    } else if p.attention.is_some() && area.height > 1 {
        conversation(frame, at(area, 0, area.height - 1), p, theme);
        line(
            frame,
            at(area, area.height - 1, 1),
            p.attention.unwrap_or_default(),
            Role::Warning,
            theme,
        );
    } else {
        conversation(frame, area, p, theme);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn meter_retains_only_current_energy_and_expires() {
        let mut meter = LiveMeter::default();
        let now = Instant::now();
        assert_eq!(meter.level(), 0.0);
        assert!(meter.observe_at(0.64, now));
        let high = meter.level();
        assert!(high > 0.7);
        assert!(meter.observe_at(0.04, now + Duration::from_millis(20)));
        assert!(meter.level() < high && meter.level() > 0.2);
        for i in 2..11 {
            meter.observe_at(0.04, now + Duration::from_millis(i * 20));
        }
        assert!((meter.level() - 0.2).abs() < 0.05);
        assert!(!meter.expire_at(now + Duration::from_millis(319)));
        assert!(meter.expire_at(now + Duration::from_millis(320)));
        assert_eq!(meter.level(), 0.0);
        assert!(meter.observe_at(1.2, now + Duration::from_millis(400)));
        assert_eq!(meter.level(), 1.0);
        assert!(meter.observe_at(0.0, now + Duration::from_millis(420)));
        assert_eq!(meter.level(), 0.0);
        assert!(!meter.observe_at(f32::NAN, now + Duration::from_millis(440)));
        assert_eq!(meter.level(), 0.0);
    }

    #[test]
    fn large_caption_never_retains_a_whole_turn_allocation() {
        for text in [
            "a".repeat(1 << 20),
            "🐾".repeat(1 << 18),
            "a犬".repeat(1 << 18),
        ] {
            let expected: String = text
                .chars()
                .rev()
                .take(CAPTION_CHARS)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let mut view = "old".to_owned();
            append_bounded(&mut view, &text);
            assert_eq!(view, expected);
            assert!(view.capacity() <= 4 * CAPTION_CHARS);
            append_bounded(&mut view, "end");
            assert!(view.ends_with("end"));
            assert_eq!(view.chars().count(), CAPTION_CHARS);
        }
        // The byte threshold is only a fast check: fewer than 4096
        // multibyte characters still preserve the old tail.
        let mut view = "prior ".to_owned();
        append_bounded(&mut view, &"🐾".repeat(1030));
        assert_eq!(view.chars().count(), 1036);
        assert!(view.starts_with("prior "));
    }

    #[test]
    fn caption_bound_unicode_and_branch_restore() {
        let mut view = TalkView::default();
        view.begin("old prompt");
        view.text_delta(&"🐾".repeat(CAPTION_CHARS + 50));
        assert_eq!(view.caption.chars().count(), CAPTION_CHARS);
        view.tool_start("id", "bash", "old");
        view.restore(&[
            Block::user("new prompt"),
            Block::assistant("new reply", None),
        ]);
        assert_eq!(view.caption, "new reply");
        assert_eq!(view.user_caption, "new prompt");
        assert!(view.tools.is_empty());
        view.discard_text(5);
        assert_eq!(view.caption, "new ");
    }

    #[test]
    fn live_caption_is_not_duplicated_in_the_canonical_text() {
        let mut view = TalkView::default();
        view.begin("user");
        view.live_delta("hello");
        view.live_delta(" world");
        assert_eq!(view.caption(), ("Live", "hello world"));
        view.text_delta("hello world");
        assert_eq!(view.caption(), ("Model", "hello world"));
        view.text_delta("\nnew line");
        assert_eq!(view.caption(), ("Model", "hello world\nnew line"));
    }

    #[test]
    fn wide_and_narrow_layouts_have_tools_and_no_fake_audio() {
        let mut view = TalkView::default();
        view.begin("Hello");
        view.text_delta("Ready");
        view.tool_start("one", "read", "src/main.rs");
        view.tool_finish("one", "read", false);
        let p = Presentation {
            view: &view,
            plan: &[],
            state: "Ready",
            state_role: Role::Success,
            protocol: Some("llama.cpp"),
            destination: None,
            unavailable: None,
            mic_available: true,
            mic_opening: false,
            mic_on: false,
            speaker_available: true,
            speaker_on: false,
            playback_buffering: false,
            playback_active: false,
            attention: Some("Approve command"),
            active_tools: 0,
            audio_error: None,
        };
        for (width, height) in [(120, 30), (80, 22), (55, 24), (1, 2), (9, 4)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| draw(frame, frame.area(), &p, &Theme::bundled("default")))
                .unwrap();
            let text = crate::ui::buffer_text(&terminal);
            if width >= 55 {
                assert!(text.contains("CONVERSATION"), "{text}");
                assert!(text.contains("HARNESS"), "{text}");
                assert!(text.contains("Approve command"), "{text}");
                assert!(text.contains("No active audio"), "{text}");
            }
            assert!(!text.contains('┃'));
        }
    }

    #[test]
    fn one_row_caption_shows_recent_words_not_just_a_speaker_label() {
        let mut terminal = Terminal::new(TestBackend::new(22, 1)).unwrap();
        terminal
            .draw(|f| {
                caption_block(
                    f,
                    f.area(),
                    "Model",
                    "old\nanswer: 42",
                    &Theme::bundled("default"),
                )
            })
            .unwrap();
        let text = crate::ui::buffer_text(&terminal);
        assert!(text.contains("answer: 42"), "{text}");
        assert!(!text.contains("old"), "{text}");
    }

    #[test]
    fn live_meter_is_centered_with_source_colors_and_neutral_silence() {
        let theme = Theme::bundled("default");
        assert_eq!(meter_width(80), 21);
        assert_eq!(meter_width(18), 17);
        assert_eq!(meter_width(0), 0);
        for w in [1, 7, 21] {
            for radius in [1, 3, 5] {
                for i in 0..w {
                    let height = |level| meter_column_radius(level, i, w, radius);
                    assert_eq!(height(0.0), 0);
                    assert_eq!(height(f32::INFINITY), 0);
                    assert!(height(0.2) <= height(0.8));
                    assert_eq!(height(0.8), meter_column_radius(0.8, w - 1 - i, w, radius));
                }
            }
        }
        let high = meter_raster(0.8, 21, 3);
        let low = meter_raster(0.2, 21, 3);
        let zero = meter_raster(0.0, 21, 3);
        for grid in [&high, &low, &zero] {
            assert_eq!(grid.len(), 3);
            assert!(grid.iter().all(|row| row.chars().count() == 21));
            let decoded = |x: usize, y: usize| {
                let bits = grid[y / 4].chars().nth(x).unwrap() as u32 - 0x2800;
                bits & [0x09, 0x12, 0x24, 0xc0][y % 4] != 0
            };
            for x in 0..21 {
                for y in 0..12 {
                    assert_eq!(decoded(x, y), decoded(20 - x, y));
                    assert_eq!(decoded(x, y), decoded(x, 11 - y));
                }
            }
            assert!((0..21).all(|x| decoded(x, 5) && decoded(x, 6)));
        }
        let dot_count = |grid: &[String]| {
            grid.iter()
                .flat_map(|r| r.chars())
                .map(|c| (c as u32 - 0x2800).count_ones())
                .sum::<u32>()
        };
        assert!(dot_count(&high) > dot_count(&low) && dot_count(&low) > dot_count(&zero));
        assert_eq!(dot_count(&zero), 21 * 4);
        let mut view = TalkView::default();
        view.mic
            .observe(crate::media::audio::AudioLevel::from_pcm(&[16_384; 320]).rms);
        view.speaker
            .observe(crate::media::audio::AudioLevel::from_pcm(&[8_192; 480]).rms);
        let mut p = Presentation {
            view: &view,
            plan: &[],
            state: "Speaking",
            state_role: Role::Muted,
            protocol: Some("test"),
            destination: None,
            unavailable: None,
            mic_available: true,
            mic_opening: false,
            mic_on: true,
            speaker_available: true,
            speaker_on: true,
            playback_buffering: false,
            playback_active: true,
            attention: None,
            active_tools: 0,
            audio_error: None,
        };
        assert_eq!(p.meter_lanes().count(), 2);
        let mut terminal = Terminal::new(TestBackend::new(44, 6)).unwrap();
        terminal
            .draw(|f| render_meter(f, f.area(), &p, &theme))
            .unwrap();
        let text = crate::ui::buffer_text(&terminal);
        assert!(
            text.contains("You")
                && text.contains("Model")
                && text.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c)),
            "{text}"
        );
        let buffer = terminal.backend().buffer();
        let colors: Vec<_> = buffer
            .content()
            .iter()
            .filter(|c| {
                c.symbol()
                    .chars()
                    .next()
                    .is_some_and(|ch| ('\u{2801}'..='\u{28ff}').contains(&ch))
            })
            .map(|c| c.fg)
            .collect();
        assert!(
            colors.contains(&Color::Rgb(96, 165, 250))
                && colors.contains(&Color::Rgb(251, 146, 60))
        );
        let mut narrow = Terminal::new(TestBackend::new(54, 1)).unwrap();
        narrow
            .draw(|f| render_meter(f, f.area(), &p, &theme))
            .unwrap();
        let compact = crate::ui::buffer_text(&narrow);
        assert!(
            compact.contains("You") && compact.contains("Model"),
            "{compact}"
        );
        let mut tiny = Terminal::new(TestBackend::new(48, 7)).unwrap();
        tiny.draw(|f| conversation(f, f.area(), &p, &theme))
            .unwrap();
        let compact = crate::ui::buffer_text(&tiny);
        assert!(
            compact.contains("You") && compact.contains("Model"),
            "{compact}"
        );
        p.mic_on = false;
        p.playback_active = false;
        terminal
            .draw(|f| render_meter(f, f.area(), &p, &theme))
            .unwrap();
        let text = crate::ui::buffer_text(&terminal);
        assert!(text.contains("No active audio"), "{text}");
        let buffer = terminal.backend().buffer();
        assert!(
            buffer
                .content()
                .iter()
                .all(|c| c.fg != Color::Rgb(96, 165, 250) && c.fg != Color::Rgb(251, 146, 60))
        );
        let mut mono = theme.clone();
        mono.no_color = true;
        assert_eq!(meter_color(&mono, true), Color::Reset);
        assert_eq!(meter_color(&mono, false), Color::Reset);
    }
}
