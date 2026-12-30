//! Compact conversation view. All meter samples and tool states come from the
//! real media and agent paths. Opening the view alone never opens a device.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::config::ColorMode;
use crate::media::audio::AudioLevel;
use crate::tools::todo::PlanStatus;
use crate::ui::render::{Block, BlockKind, ToolStatus};
use crate::ui::theme::{Role, Theme};
use crate::ui::widgets::{TalkAction, clip_end};

const METER_STEPS: u8 = 24;
pub(crate) const METER_MAX_WIDTH: usize = 43;
const METER_STALE: Duration = Duration::from_millis(120);
const CAPTION_CHARS: usize = 4096;
const RECENT_TOOLS: usize = 12;

/// Instantaneous spectral + dynamic snapshot from a live PCM stream.
/// Strictly zeroed at silence. Equal settled PCM yields the same shape.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct MeterSnapshot {
    pub level: f32,
    pub peak: f32,
    pub bands: [f32; 4],
}

impl MeterSnapshot {
    #[cfg(test)]
    pub(crate) fn from_level(level: f32) -> Self {
        let level = if level.is_finite() {
            level.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if level <= 0.0 {
            return Self::default();
        }
        Self {
            level,
            peak: level,
            bands: [level, level * 0.9, level * 0.78, level * 0.62],
        }
    }
}

/// Only the current smoothed energy, spectral bands, peak transient and last
/// sample timestamp are retained. Zero or stale samples clear immediately.
/// No PCM history or idle motion.
#[derive(Default)]
pub(crate) struct LiveMeter {
    smoothed: f32,
    peak: f32,
    bands: [f32; 4],
    step: u8,
    band_steps: [u8; 4],
    observed: Option<Instant>,
}

impl LiveMeter {
    #[cfg(test)]
    pub fn observe(&mut self, rms: f32) -> bool {
        self.observe_at(rms, Instant::now())
    }

    pub fn observe_level(&mut self, level: AudioLevel) -> bool {
        self.observe_level_at(level, Instant::now())
    }

    #[cfg(test)]
    fn observe_at(&mut self, rms: f32, now: Instant) -> bool {
        let clean = if rms.is_finite() && rms > 0.0 {
            rms.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.observe_level_at(
            AudioLevel {
                rms: clean,
                peak: clean,
                bands: [clean, clean * 0.85, clean * 0.7, clean * 0.55],
            },
            now,
        )
    }

    fn observe_level_at(&mut self, level: AudioLevel, now: Instant) -> bool {
        let before_step = self.step;
        let before_bands = self.band_steps;
        let before_peak = (self.peak * f32::from(METER_STEPS)).round() as u8;
        if !level.rms.is_finite() || level.rms <= 0.0 {
            return self.clear();
        }
        // Root compresses the dynamic range to make normal speech readable;
        // the source is still normalized PCM energy, not synthesized motion.
        let target = level.rms.clamp(0.0, 1.0).sqrt();
        let peak_target = if level.peak.is_finite() {
            level.peak.clamp(0.0, 1.0).sqrt()
        } else {
            target
        };
        const BAND_GAIN: [f32; 4] = [1.05, 1.45, 1.75, 1.9];
        const BAND_ATTACK: [f32; 4] = [0.64, 0.72, 0.80, 0.86];
        const BAND_RELEASE: [f32; 4] = [0.34, 0.42, 0.48, 0.54];
        let band_targets = std::array::from_fn(|i| {
            let raw = level.bands[i];
            if raw.is_finite() && raw > 0.0 {
                (raw.clamp(0.0, 1.0).sqrt() * BAND_GAIN[i]).clamp(0.0, 1.0)
            } else {
                0.0
            }
        });
        let stale = self
            .observed
            .is_none_or(|when| now.saturating_duration_since(when) >= METER_STALE);
        if stale {
            self.smoothed = target;
            self.peak = peak_target;
            self.bands = band_targets;
        } else {
            let gain = if target > self.smoothed { 0.72 } else { 0.45 };
            self.smoothed += (target - self.smoothed) * gain;
            let peak_gain = if peak_target > self.peak { 0.85 } else { 0.22 };
            self.peak += (peak_target - self.peak) * peak_gain;
            for i in 0..4 {
                let g = if band_targets[i] > self.bands[i] {
                    BAND_ATTACK[i]
                } else {
                    BAND_RELEASE[i]
                };
                self.bands[i] += (band_targets[i] - self.bands[i]) * g;
            }
        }
        self.observed = Some(now);
        self.step = (self.smoothed * f32::from(METER_STEPS)).round() as u8;
        self.band_steps = self
            .bands
            .map(|b| (b * f32::from(METER_STEPS)).round() as u8);
        self.step != before_step
            || self.band_steps != before_bands
            || (self.peak * f32::from(METER_STEPS)).round() as u8 != before_peak
    }

    pub fn clear(&mut self) -> bool {
        let changed = self.step != 0 || self.band_steps.iter().any(|&s| s != 0);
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

    pub(crate) fn snapshot(&self) -> MeterSnapshot {
        let level = self.level();
        if level <= 0.0 {
            return MeterSnapshot::default();
        }
        MeterSnapshot {
            level,
            peak: self.peak.clamp(level, 1.0),
            bands: self.bands,
        }
    }
}

#[derive(Debug, Clone)]
struct ToolRow {
    id: String,
    name: String,
    detail: String,
    status: ToolStatus,
    started_at: Option<Instant>,
    duration_ms: Option<u64>,
}

#[derive(Default)]
pub(crate) struct TalkView {
    // Only the cells actually painted by Classic are clickable.
    buttons: std::cell::RefCell<Vec<(Rect, TalkAction)>>,
    pressed: Option<(Rect, TalkAction)>,
    pub enabled: bool,
    pub mic: LiveMeter,
    pub speaker: LiveMeter,
    caption: String,
    live_caption: String,
    user_caption: String,
    voice_input: bool,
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

fn media_turn_label(text: &str) -> bool {
    matches!(
        text,
        crate::agent::omni::VOICE_INPUT_LABEL
            | "[Video/audio input; media is not saved in this session]"
    ) || (text.starts_with("[Live ") && text.ends_with(" + microphone]"))
        || text.starts_with("Selected audio file: ")
        || text.starts_with("Selected video file: ")
}

impl TalkView {
    pub(crate) fn set_voice_input(&mut self, voice: bool) {
        self.voice_input = voice;
    }

    pub(crate) fn is_voice_input(&self) -> bool {
        self.voice_input
    }

    pub(crate) fn invalidate_buttons(&mut self) {
        self.buttons.get_mut().clear();
        self.pressed = None;
    }

    pub(crate) fn pointer(&mut self, x: u16, y: u16, down: bool) -> Option<TalkAction> {
        let hit = self
            .buttons
            .get_mut()
            .iter()
            .find(|(r, _)| r.contains((x, y).into()))
            .copied();
        if down {
            self.pressed = hit;
            return None;
        }
        let pressed = self.pressed.take()?;
        if hit != Some(pressed) {
            return None;
        }
        self.invalidate_buttons();
        Some(pressed.1)
    }

    pub(crate) fn empty_conversation(&self) -> bool {
        self.user_text().is_empty() && self.caption().1.is_empty() && self.tools.is_empty()
    }

    pub fn begin(&mut self, text: &str) {
        self.voice_input = false;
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

    pub(crate) fn recent_tools(
        &self,
    ) -> impl Iterator<Item = (&str, &str, ToolStatus, Option<u64>)> {
        self.tools
            .iter()
            .filter(|tool| tool.status == ToolStatus::Running)
            .chain(
                self.tools
                    .iter()
                    .rev()
                    .filter(|tool| tool.status != ToolStatus::Running),
            )
            .map(|tool| {
                let elapsed = match tool.status {
                    ToolStatus::Running => tool
                        .started_at
                        .map(|s| s.elapsed().as_millis().min(u128::from(u64::MAX)) as u64),
                    _ => tool.duration_ms,
                };
                (
                    tool.name.as_str(),
                    tool.detail.as_str(),
                    tool.status,
                    elapsed,
                )
            })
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
            row.started_at = Some(Instant::now());
            row.duration_ms = None;
            return;
        }
        self.tool_row(ToolRow {
            id: id.into(),
            name: clip_label(name, 80),
            detail: clip_label(detail, 160),
            status: ToolStatus::Running,
            started_at: Some(Instant::now()),
            duration_ms: None,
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
            if row.duration_ms.is_none() {
                row.duration_ms = row
                    .started_at
                    .map(|s| s.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
            }
            return;
        }
        self.tool_row(ToolRow {
            id: id.into(),
            name: clip_label(name, 80),
            detail: String::new(),
            status,
            started_at: None,
            duration_ms: None,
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
        self.voice_input = false;
        self.caption.clear();
        self.live_caption.clear();
        self.user_caption.clear();
        self.tools.clear();
        for block in blocks {
            match &block.kind {
                BlockKind::User(text) => {
                    self.voice_input = media_turn_label(text);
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
                    duration_ms,
                    ..
                } => self.tool_row(ToolRow {
                    id: call_id.clone().unwrap_or_default(),
                    name: clip_label(name, 80),
                    detail: clip_label(summary, 160),
                    status: *status,
                    started_at: None,
                    duration_ms: *duration_ms,
                }),
                _ => {}
            }
        }
    }
}

/// Device/action statuses are declarative, not inferred from the model name.
pub(crate) struct Presentation<'a> {
    pub view: &'a TalkView,
    pub voice_captions: bool,
    pub plan: &'a [(String, PlanStatus)],
    pub state: &'a str,
    pub state_role: Role,
    pub protocol: Option<&'a str>,
    pub destination: Option<&'a str>,
    pub unavailable: Option<&'a str>,
    pub setup_needed: bool,
    pub mic_available: bool,
    pub mic_opening: bool,
    pub mic_on: bool,
    pub speaker_muted: bool,
    pub speaker_available: bool,
    pub speaker_on: bool,
    pub playback_buffering: bool,
    pub playback_active: bool,
    pub attention: Option<&'a str>,
    pub active_tools: usize,
    pub audio_error: Option<&'a str>,
    pub spinner: &'static str,
    pub animating: bool,
    pub streaming: bool,
    pub recording_elapsed: Option<Duration>,
    pub max_audio_seconds: u32,
    pub turn_elapsed: Option<Duration>,
}

impl Presentation<'_> {
    // Display policy only. Canonical transcript and the accumulated live
    // text are unchanged; turning captions back on reveals them immediately.
    pub(crate) fn visible_caption(&self) -> (&'static str, &str) {
        if self.voice_captions
            || !self.view.is_voice_input()
            || !self.speaker_available
            || self.speaker_muted
            || self.audio_error.is_some()
        {
            self.view.caption()
        } else {
            ("Model", "")
        }
    }

    pub(crate) fn welcome(&self) -> bool {
        !self.animating
            && !self.playback_active
            && !self.mic_on
            && self.attention.is_none()
            && self.view.empty_conversation()
            && self.plan.is_empty()
            && self.active_tools == 0
            && self.unavailable.is_none()
            && self.audio_error.is_none()
    }

    /// Both sides can be live in a duplex session. Device flags also mask
    /// any residual value immediately when the mic/speaker is closed.
    pub(crate) fn meter_lanes(&self) -> impl Iterator<Item = (bool, MeterSnapshot)> {
        [
            (
                true,
                if self.mic_on {
                    self.view.mic.snapshot()
                } else {
                    MeterSnapshot::default()
                },
            ),
            (
                false,
                if self.playback_active {
                    self.view.speaker.snapshot()
                } else {
                    MeterSnapshot::default()
                },
            ),
        ]
        .into_iter()
        .filter(|(_, snapshot)| snapshot.level > 0.0)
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

/// Slightly softened tint for outer vertical meter rows in TrueColor mode,
/// giving the active waveform depth while keeping the center rail pure.
fn meter_row_color(theme: &Theme, user: bool, distance_ratio: f32) -> Color {
    if theme.no_color {
        return Color::Reset;
    }
    if theme.color_mode != ColorMode::Truecolor || distance_ratio <= 0.15 {
        return meter_color(theme, user);
    }
    let (r, g, b) = if user {
        (96.0_f32, 165.0, 250.0)
    } else {
        (251.0_f32, 146.0, 60.0)
    };
    let scale = (1.0 - distance_ratio * 0.28).clamp(0.68, 1.0);
    Color::Rgb(
        (r * scale).round() as u8,
        (g * scale).round() as u8,
        (b * scale).round() as u8,
    )
}

/// Only a viewport resize changes the rail's odd, centered width.
/// The active portion grows and shrinks *inside* this fixed rail.
pub(crate) fn meter_width(available: usize) -> usize {
    let width = available.min(METER_MAX_WIDTH);
    if width == 0 { 0 } else { (width - 1) | 1 }
}

/// Shared instantaneous geometry for native Tern squares and Classic
/// Braille subpixels. Frequency bands influence both the horizontal extent
/// and the outline within that extent. No clock, waveform history, or
/// generated phase is involved. The short PCM envelope already smooths it.
#[derive(Clone, Copy)]
pub(crate) struct MeterShape {
    level: f32,
    peak: f32,
    bands: [f32; 4],
    width: usize,
    center: f32,
    reach: f32,
    centroid: f32,
}

impl MeterShape {
    pub(crate) fn new(snapshot: MeterSnapshot, width: usize) -> Self {
        let clean = |value: f32| {
            if value.is_finite() {
                value.clamp(0.0, 1.0)
            } else {
                0.0
            }
        };
        let level = clean(snapshot.level);
        let bands = if level > 0.0 {
            snapshot.bands.map(clean)
        } else {
            [0.0; 4]
        };
        let peak = if level > 0.0 {
            clean(snapshot.peak).max(level)
        } else {
            0.0
        };
        let center = width.saturating_sub(1) as f32 / 2.0;
        // High-frequency presence/air broadens the shoulders; all four
        // bands contribute, alongside the measured RMS and crest. The
        // bounded mapping has a little room for soft speech at the center.
        let spread = bands[0] * 0.14 + bands[1] * 0.20 + bands[2] * 0.28 + bands[3] * 0.38;
        let drive = (level * 0.52 + spread * 0.38 + peak * 0.10).clamp(0.0, 1.0);
        let reach = if level > 0.0 {
            ((0.10 + drive * 0.90) * center).max(if width & 1 == 0 { 0.5 } else { 0.0 })
        } else {
            0.0
        };
        let sum = bands.iter().sum::<f32>();
        let centroid = if sum > 0.0 {
            (bands[1] + 2.0 * bands[2] + 3.0 * bands[3]) / (3.0 * sum)
        } else {
            0.0
        };
        Self {
            level,
            peak,
            bands,
            width,
            center,
            reach,
            centroid,
        }
    }

    pub(crate) fn active(&self, column: usize) -> bool {
        self.level > 0.0 && column < self.width && (column as f32 - self.center).abs() <= self.reach
    }

    pub(crate) fn radius(&self, column: usize, maximum: usize) -> usize {
        if maximum == 0 || !self.active(column) {
            return 0;
        }
        let d = if self.reach > 0.0 {
            ((column as f32 - self.center).abs() / self.reach).clamp(0.0, 1.0)
        } else {
            0.0
        };
        // Smooth band interpolation spans the *current* active footprint.
        // Bass contributes the center, presence and air lift the outer wings.
        let position = d * 3.0;
        let lo = (position.floor() as usize).min(3);
        let hi = (lo + 1).min(3);
        let frac = position - lo as f32;
        let band = self.bands[lo] * (1.0 - frac) + self.bands[hi] * frac;
        let blended = band * 0.68 + self.level * 0.32;
        let cosine = 0.5 * (1.0 + (d * std::f32::consts::PI).cos());
        let envelope = 0.22 + 0.78 * cosine.powf(0.75);
        // A subtle stationary shoulder texture follows the real spectral
        // centroid, not time. Constant PCM cannot pulse by itself.
        let shoulder = 0.5 + 0.5 * (d * std::f32::consts::TAU * (1.0 + self.centroid)).cos();
        let profile = 1.0 - (0.10 + 0.08 * self.centroid) * d * shoulder;
        let crest = (self.peak - self.level).max(0.0) * (1.0 - d).powi(2) * 0.45;
        let amplitude = ((blended * profile + crest) * envelope).clamp(0.0, 1.0);
        (amplitude * maximum as f32).round() as usize
    }
}

#[cfg(test)]
pub(crate) fn meter_snapshot_radius(
    snapshot: MeterSnapshot,
    column: usize,
    width: usize,
    radius: usize,
) -> usize {
    MeterShape::new(snapshot, width).radius(column, radius)
}

/// Scalar-level convenience wrapper used when only RMS is supplied.
#[cfg(test)]
pub(crate) fn meter_column_radius(level: f32, column: usize, width: usize, radius: usize) -> usize {
    meter_snapshot_radius(MeterSnapshot::from_level(level), column, width, radius)
}

/// Each terminal cell represents two horizontal by four vertical Braille pixels
/// (up to 86 horizontal subpixels across 43 cells). Every added dot above the
/// central rail has a matching dot below it.
fn meter_raster_snapshot(snapshot: MeterSnapshot, width: usize, rows: usize) -> Vec<String> {
    const LEFT: [u32; 4] = [0x01, 0x02, 0x04, 0x40];
    const RIGHT: [u32; 4] = [0x08, 0x10, 0x20, 0x80];
    if rows == 0 || width == 0 {
        return Vec::new();
    }
    let half = rows * 2;
    let sub_width = width * 2;
    let shape = MeterShape::new(snapshot, sub_width);
    let radii: Vec<_> = (0..sub_width)
        .map(|sx| shape.radius(sx, half - 1))
        .collect();
    (0..rows)
        .map(|row| {
            (0..width)
                .map(|col| {
                    let r_left = radii[col * 2];
                    let r_right = radii[col * 2 + 1];
                    let lo_l = half - 1 - r_left;
                    let hi_l = half + r_left;
                    let lo_r = half - 1 - r_right;
                    let hi_r = half + r_right;
                    let mut dots = 0u32;
                    for sub in 0..4 {
                        let y = row * 4 + sub;
                        if (lo_l..=hi_l).contains(&y) {
                            dots |= LEFT[sub];
                        }
                        if (lo_r..=hi_r).contains(&y) {
                            dots |= RIGHT[sub];
                        }
                    }
                    char::from_u32(0x2800 + dots).unwrap_or(' ')
                })
                .collect()
        })
        .collect()
}

#[cfg(test)]
fn meter_raster(level: f32, width: usize, rows: usize) -> Vec<String> {
    meter_raster_snapshot(MeterSnapshot::from_level(level), width, rows)
}

pub(crate) fn format_recording_timer(elapsed: Duration, max_seconds: u32) -> String {
    let secs = elapsed.as_secs();
    let cur = format!("{}:{:02}", secs / 60, secs % 60);
    if max_seconds > 0 {
        let cap = format!("{}:{:02}", max_seconds / 60, max_seconds % 60);
        format!("{cur} / {cap}")
    } else {
        cur
    }
}

pub(crate) fn format_tool_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        let s = ms / 1_000;
        format!("{}m{:02}s", s / 60, s % 60)
    }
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

fn divider(frame: &mut Frame, area: Rect, theme: &Theme) {
    if area.width > 0 && area.height > 0 {
        frame.render_widget(
            Paragraph::new("─".repeat(area.width as usize)).style(theme.style(Role::Border)),
            at(area, 0, 1),
        );
    }
}

fn render_lane(
    frame: &mut Frame,
    area: Rect,
    source: Option<bool>,
    snapshot: MeterSnapshot,
    theme: &Theme,
) -> (u16, u16) {
    if area.width == 0 || area.height == 0 {
        return (0, 0);
    }
    let max_rows = if area.height >= 7 { 5 } else { 3 };
    let rows = area.height.min(max_rows);
    let y = (area.height - rows) / 2;
    let label = match source {
        Some(true) => "You",
        Some(false) => "Model",
        None => "Idle",
    };
    let prefix = usize::from(area.width >= 9) * 7;
    let width = meter_width((area.width as usize).saturating_sub(prefix));
    let center_row = (rows as usize - 1) / 2;
    let shape = MeterShape::new(snapshot, width * 2);
    let lines = meter_raster_snapshot(snapshot, width, rows as usize)
        .into_iter()
        .enumerate()
        .map(|(i, pixels)| {
            let text = if prefix > 0 && i == center_row {
                format!("{label:>5}  ")
            } else {
                " ".repeat(prefix)
            };
            let label_style = match source {
                Some(user) if snapshot.level > 0.0 => Style::default().fg(meter_color(theme, user)),
                _ => theme.style(Role::Muted),
            };
            let mut spans = vec![Span::styled(text, label_style)];
            if let Some(user) = source
                && snapshot.level > 0.0
            {
                let dist = if center_row == 0 {
                    0.0
                } else {
                    i.abs_diff(center_row) as f32 / center_row as f32
                };
                let source_style = Style::default().fg(meter_row_color(theme, user, dist));
                let neutral = theme.style(Role::Muted);
                // A terminal applies one foreground to each Braille cell.
                // Group the symmetric active subpixels into cell-level spans;
                // no distant rail cell becomes colored just because it exists.
                let mut run = String::new();
                let mut previous = None;
                for (x, ch) in pixels.chars().enumerate() {
                    let style = if shape.active(x * 2) || shape.active(x * 2 + 1) {
                        source_style
                    } else {
                        neutral
                    };
                    if let Some(old) = previous
                        && old != style
                    {
                        spans.push(Span::styled(std::mem::take(&mut run), old));
                    }
                    previous = Some(style);
                    run.push(ch);
                }
                if let Some(style) = previous {
                    spans.push(Span::styled(run, style));
                }
            } else {
                spans.push(Span::styled(pixels, theme.style(Role::Muted)));
            }
            Line::from(spans).centered()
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
    let Some((user, snapshot)) = lanes.next() else {
        let (y, rows) = render_lane(frame, area, None, MeterSnapshot::default(), theme);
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
    if let Some((other, other_snapshot)) = lanes.next() {
        if area.height >= 2 {
            let first = area.height / 2;
            render_lane(frame, at(area, 0, first), Some(user), snapshot, theme);
            render_lane(
                frame,
                at(area, first, area.height - first),
                Some(other),
                other_snapshot,
                theme,
            );
        } else {
            let half = area.width / 2;
            for (x, width, speaker, energy) in [
                (0, half, user, snapshot),
                (half, area.width - half, other, other_snapshot),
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
        render_lane(frame, area, Some(user), snapshot, theme);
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

fn caption_block(
    frame: &mut Frame,
    area: Rect,
    label: &str,
    text: &str,
    user: bool,
    streaming: bool,
    theme: &Theme,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let accent = Style::default().fg(meter_color(theme, user));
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
    let header_spans = if streaming {
        vec![
            Span::styled("▎ ", accent),
            Span::styled(label.to_owned(), accent),
            Span::styled(" ●", theme.style(Role::Sun)),
        ]
    } else {
        vec![
            Span::styled("▎ ", accent),
            Span::styled(label.to_owned(), theme.style(Role::Muted)),
        ]
    };
    frame.render_widget(Paragraph::new(Line::from(header_spans)), at(area, 0, 1));
    let target = at(area, 1, area.height.saturating_sub(1));
    if target.height == 0 {
        return;
    }
    let gutter = target.width >= 20;
    let body_width = if gutter {
        (target.width as usize).saturating_sub(2)
    } else {
        target.width as usize
    };
    if body_width == 0 {
        return;
    }
    let sanitized = crate::sanitize::display(text);
    let mut rows: Vec<String> = tail(sanitized.as_ref(), body_width * target.height as usize * 2)
        .split('\n')
        .flat_map(|line| crate::ui::markdown::wrap_plain(line, body_width))
        .collect();
    if streaming
        && let Some(last) = rows.last_mut()
        && last.chars().count() < body_width
    {
        last.push('▍');
    }
    let start = rows.len().saturating_sub(target.height as usize);
    let lines: Vec<Line> = rows[start..]
        .iter()
        .map(|s| {
            if gutter {
                Line::from(vec![
                    Span::styled("▎ ", theme.style(Role::Border)),
                    Span::styled(s.clone(), theme.style(Role::Fg)),
                ])
            } else {
                Line::styled(s.clone(), theme.style(Role::Fg))
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), target);
}

fn render_header(frame: &mut Frame, area: Rect, p: &Presentation<'_>, theme: &Theme) {
    let protocol = p.protocol.unwrap_or("not configured");
    let title = format!("CONVERSATION · {protocol}");
    let width = area.width as usize;
    let badge = if let Some(elapsed) = p.recording_elapsed {
        let timer = format_recording_timer(elapsed, p.max_audio_seconds);
        let near_limit = p.max_audio_seconds > 0
            && elapsed.as_secs().saturating_add(5) >= u64::from(p.max_audio_seconds);
        Some((
            format!("● REC {timer}"),
            if near_limit {
                theme.bold(Role::Warning)
            } else {
                Style::default().fg(meter_color(theme, true))
            },
        ))
    } else if let Some(elapsed) = p.turn_elapsed
        && elapsed >= Duration::from_millis(200)
    {
        Some((
            format!("{:.1}s", elapsed.as_secs_f64()),
            theme.style(Role::Muted),
        ))
    } else {
        None
    };
    if let Some((badge_text, badge_style)) = badge {
        let needed = title.chars().count() + badge_text.chars().count() + 2;
        if width >= needed {
            let pad = width - title.chars().count() - badge_text.chars().count();
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(title, theme.bold(Role::Accent)),
                    Span::raw(" ".repeat(pad)),
                    Span::styled(badge_text, badge_style),
                ])),
                at(area, 0, 1),
            );
            return;
        }
    }
    line(frame, area, &title, Role::Accent, theme);
}

fn render_state_line(frame: &mut Frame, area: Rect, p: &Presentation<'_>, theme: &Theme) {
    let (glyph, glyph_style) = if p.mic_on {
        ("● ", Style::default().fg(meter_color(theme, true)))
    } else if p.playback_active {
        ("◈ ", Style::default().fg(meter_color(theme, false)))
    } else if p.animating {
        (
            match p.spinner {
                "" => "◌ ",
                s => s,
            },
            theme.style(p.state_role),
        )
    } else {
        ("○ ", theme.style(Role::Muted))
    };
    let sep = if glyph.ends_with(' ') { "" } else { " " };
    let speaker = if p.speaker_muted {
        " · Speaker muted"
    } else if !p.speaker_available {
        " · Speaker off"
    } else if p.speaker_on {
        " · Speaker ready"
    } else {
        " · Speaker idle"
    };
    let available = (area.width as usize).saturating_sub(glyph.chars().count() + sep.len());
    let state = if p.state.chars().count() + speaker.chars().count() <= available {
        format!("{}{speaker}", p.state)
    } else {
        p.state.to_owned()
    };
    let text = clip_label(&state, available);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(format!("{glyph}{sep}"), glyph_style),
            Span::styled(text, theme.style(p.state_role)),
        ])),
        at(area, 0, 1),
    );
}

/// Draw a row and register exactly the same cells for pointer input.
/// No partial target on a terminal too small for a whole label.
fn controls(frame: &mut Frame, area: Rect, p: &Presentation<'_>, theme: &Theme) {
    use TalkAction::*;
    if area.height == 0 || area.width == 0 {
        return;
    }
    let mut buttons = Vec::new();
    if p.mic_on {
        buttons.push((Finish, "End live input", Role::Success));
    }
    if (p.playback_active || p.playback_buffering) && !p.speaker_muted {
        buttons.push((Mute, "Mute reply", Role::Sun));
    }
    if p.animating || p.playback_active || p.mic_on {
        buttons.push((
            Stop,
            if p.mic_opening { "Cancel" } else { "End turn" },
            Role::Warning,
        ));
    } else {
        if p.mic_available {
            buttons.push((Voice, "Start microphone", Role::Accent));
        } else {
            buttons.push((SetupVoice, "Set up voice", Role::Accent));
        }
        buttons.push((Vision, "Share vision", Role::Moon));
        buttons.push((Chat, "Back to chat", Role::Fg));
    }
    let tall = area.height >= 3;
    let padding = if tall { 6 } else { 4 };
    let total = |items: &[(TalkAction, &str, Role)]| {
        items
            .iter()
            .map(|(_, s, _)| s.len() as u16 + padding + 2)
            .sum::<u16>()
            .saturating_sub(2)
    };
    while total(&buttons) > area.width && !buttons.is_empty() {
        buttons.pop();
    }
    if buttons.is_empty() {
        line(frame, area, "Tab actions", Role::Muted, theme);
        return;
    }
    let mut x = area.x + (area.width - total(&buttons)) / 2;
    for (action, label, role) in buttons {
        let width = label.len() as u16 + padding;
        let rect = Rect::new(x, area.y, width, if tall { 3 } else { 1 });
        let mut text = Paragraph::new(if tall {
            label.to_string()
        } else {
            format!("[ {label} ]")
        })
        .centered()
        .style(theme.bold(role));
        if tall {
            text = text.block(
                ratatui::widgets::Block::bordered()
                    .border_type(ratatui::widgets::BorderType::Rounded)
                    .border_style(theme.style(role)),
            );
        }
        frame.render_widget(text, rect);
        p.view.buttons.borrow_mut().push((rect, action));
        x += width + 2;
    }
}

fn welcome(frame: &mut Frame, area: Rect, p: &Presentation<'_>, theme: &Theme) {
    let area = inset(area, 1);
    let y = if area.height >= 22 {
        let top = (area.height - 20) / 2;
        frame.render_widget(
            Paragraph::new(crate::ui::art::welcome(area.width as usize, theme)),
            at(area, top + 1, 8),
        );
        top + 9
    } else {
        (area.height - 11) / 2
    };
    let mut put = |y, text: &str, style| {
        frame.render_widget(
            Paragraph::new(text.to_owned()).centered().style(style),
            at(area, y, 1),
        );
    };
    put(0, "CONVERSATION", theme.bold(Role::Accent));
    put(y + 1, "How can I help?", theme.bold(Role::Fg));
    put(
        y + 3,
        "Type a message, speak or share what you see.",
        theme.style(Role::Muted),
    );
    let status = if p.setup_needed {
        "Text chat  ·  Microphone and vision off"
    } else {
        "Ready  ·  Microphone and vision off"
    };
    put(y + 9, status, theme.style(Role::Muted));
    if let Some(origin) = p.destination {
        put(
            area.height - 1,
            &format!("Live media to {origin}"),
            theme.style(Role::Warning),
        );
    }
    controls(frame, at(area, y + 5, 3), p, theme);
}

fn conversation(frame: &mut Frame, area: Rect, p: &Presentation<'_>, theme: &Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let area = inset(area, u16::from(area.width > 12));
    render_header(frame, at(area, 0, 1), p, theme);
    render_state_line(frame, at(area, 1, 1), p, theme);

    if area.height < 5 {
        if area.height > 2 {
            let status = p.attention.or(p.audio_error).or(p.unavailable);
            if let Some(status) = status {
                line(frame, at(area, 2, 1), status, Role::Warning, theme);
            } else if let Some(destination) = p.destination {
                line(
                    frame,
                    at(area, 2, 1),
                    &format!("Media to {destination}"),
                    Role::Warning,
                    theme,
                );
            } else {
                render_meter(frame, at(area, 2, 1), p, theme);
                if area.height > 3 {
                    let (label, text) = p.visible_caption();
                    let (label, text, user) = if text.is_empty() {
                        ("You", p.view.user_text(), true)
                    } else {
                        (label, text, false)
                    };
                    caption_block(
                        frame,
                        at(area, 3, 1),
                        label,
                        text,
                        user,
                        p.streaming && !user,
                        theme,
                    );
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
            &format!("Media to {destination}"),
            Role::Warning,
            theme,
        );
        cursor += 1;
    }
    if let Some(error) = p.audio_error.or(p.unavailable) {
        line(frame, at(area, cursor, 1), error, Role::Warning, theme);
        cursor += 1;
    }
    controls(frame, at(area, cursor, 1), p, theme);
    cursor += 1;

    if area.height.saturating_sub(cursor) >= 9 {
        divider(frame, at(area, cursor, 1), theme);
        cursor += 1;
    }

    let remaining = area.height.saturating_sub(cursor);
    let footer_rows = u16::from(remaining >= 3);
    let reserved_meter_row = u16::from(remaining > 0);
    let caption_rows = if p.view.is_voice_input() && p.visible_caption().1.is_empty() {
        remaining
            .saturating_sub(footer_rows + reserved_meter_row)
            .min(2)
    } else if remaining >= 5 {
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
        if p.visible_caption().1.is_empty() && p.view.user_caption.is_empty() {
            if caption_rows >= 2 && p.protocol.is_some() {
                let hint = if p.mic_available {
                    "Tab for voice, vision and settings"
                } else {
                    "Type a message or choose an action"
                };
                line(
                    frame,
                    at(area, cursor + caption_rows.saturating_sub(2), 1),
                    hint,
                    Role::Muted,
                    theme,
                );
            }
            cursor += caption_rows;
        } else if !p.view.user_caption.is_empty()
            && !p.visible_caption().1.is_empty()
            && caption_rows >= 5
        {
            caption_block(
                frame,
                at(area, cursor, 2),
                "You",
                &p.view.user_caption,
                true,
                false,
                theme,
            );
            cursor += 2;
            caption_block(
                frame,
                at(area, cursor, caption_rows - 2),
                p.visible_caption().0,
                p.visible_caption().1,
                false,
                p.streaming,
                theme,
            );
            cursor += caption_rows - 2;
        } else {
            let caption = p.visible_caption();
            let (label, text, user) = if caption.1.is_empty() {
                ("You", p.view.user_text(), true)
            } else {
                (caption.0, caption.1, false)
            };
            caption_block(
                frame,
                at(area, cursor, caption_rows),
                label,
                text,
                user,
                p.streaming && !user,
                theme,
            );
            cursor += caption_rows;
        }
    }
    if footer_rows > 0 {
        let footer = if p.mic_on || p.playback_active || p.animating {
            "Tab actions · Esc stop"
        } else {
            "Enter on empty prompt · Conversation actions"
        };
        line(frame, at(area, cursor, 1), footer, Role::Muted, theme);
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
    frame.render_widget(
        Paragraph::new(clip_label(&title, area.width as usize)).style(theme.bold(Role::Moon)),
        at(area, 0, 1),
    );
    let mut lines = Vec::<Line<'static>>::new();
    let width = area.width as usize;

    if let Some(attention) = p.attention {
        lines.push(Line::styled(
            clip_label(&format!("! {attention}"), width),
            theme.bold(Role::Warning),
        ));
    }
    // Running calls before finished history. Status is legible without color.
    for (name, detail, status, timing_ms) in p.view.recent_tools() {
        let (symbol, role) = match status {
            ToolStatus::Running => (
                if p.animating && !p.spinner.is_empty() {
                    p.spinner
                } else {
                    "…"
                },
                Role::ToolRunning,
            ),
            ToolStatus::Ok => ("✓", Role::ToolOk),
            ToolStatus::Error => ("×", Role::ToolError),
        };
        let timing = timing_ms.map(format_tool_ms);
        let timing_width = timing.as_ref().map_or(0, |t| t.len() + 1);
        let body = if detail.is_empty() {
            name.to_owned()
        } else {
            format!("{name} · {detail}")
        };
        let mut spans = vec![
            Span::styled(format!("{symbol} "), theme.bold(role)),
            Span::styled(
                clip_end(&body, width.saturating_sub(2 + timing_width)),
                theme.style(Role::Fg),
            ),
        ];
        if let Some(timing) = timing
            && width > timing_width + 6
        {
            spans.push(Span::styled(format!(" {timing}"), theme.style(Role::Muted)));
        }
        lines.push(Line::from(spans));
    }
    if !p.plan.is_empty() {
        let done = p
            .plan
            .iter()
            .filter(|(_, s)| *s == PlanStatus::Completed)
            .count();
        let total = p.plan.len();
        let bar_cells = 6usize;
        let filled = (done * bar_cells + total / 2) / total.max(1);
        let bar = format!("{}{}", "━".repeat(filled), "─".repeat(bar_cells - filled));
        lines.push(Line::from(vec![
            Span::styled(format!("PLAN {done}/{total} "), theme.style(Role::Muted)),
            Span::styled(bar, theme.style(Role::Accent)),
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
            clip_end(&format!("+{hidden} · Chat details"), width),
            theme.style(Role::Muted),
        ));
    }
    lines.truncate(limit);
    frame.render_widget(Paragraph::new(lines), at(area, 1, limit as u16));
}

pub(crate) fn draw(frame: &mut Frame, area: Rect, p: &Presentation<'_>, theme: &Theme) {
    p.view.buttons.borrow_mut().clear();
    if p.welcome() && area.width >= 46 && area.height >= 14 {
        welcome(frame, area, p, theme);
        return;
    }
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
            voice_captions: false,
            plan: &[],
            state: "Ready",
            state_role: Role::Success,
            protocol: Some("llama.cpp"),
            destination: None,
            unavailable: None,
            setup_needed: false,
            mic_available: true,
            mic_opening: false,
            mic_on: false,
            speaker_muted: false,
            speaker_available: true,
            speaker_on: false,
            playback_buffering: false,
            playback_active: false,
            attention: Some("Approve command"),
            active_tools: 0,
            audio_error: None,
            spinner: "●",
            animating: false,
            streaming: false,
            recording_elapsed: None,
            max_audio_seconds: 30,
            turn_elapsed: None,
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
                    false,
                    false,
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
        assert_eq!(meter_width(80), 43);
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
            voice_captions: false,
            plan: &[],
            state: "Speaking",
            state_role: Role::Muted,
            protocol: Some("test"),
            destination: None,
            unavailable: None,
            setup_needed: false,
            mic_available: true,
            mic_opening: false,
            mic_on: true,
            speaker_muted: false,
            speaker_available: true,
            speaker_on: true,
            playback_buffering: false,
            playback_active: true,
            attention: None,
            active_tools: 0,
            audio_error: None,
            spinner: "●",
            animating: false,
            streaming: false,
            recording_elapsed: None,
            max_audio_seconds: 30,
            turn_elapsed: None,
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

    #[test]
    fn wider_fixed_rail_expands_in_both_axes_from_measured_pcm() {
        let pcm = |gain: f32| {
            (0..320)
                .map(|i| {
                    let t = i as f32 * std::f32::consts::TAU / 16_000.0;
                    ((0.75 * (280.0 * t).sin() + 0.25 * (1600.0 * t).sin()) * gain) as i16
                })
                .collect::<Vec<_>>()
        };
        let snapshot = |gain| {
            let mut meter = LiveMeter::default();
            meter.observe_level(AudioLevel::from_pcm(&pcm(gain)));
            meter.snapshot()
        };
        let high = snapshot(24_000.0);
        let low = snapshot(2_400.0);
        let zero = snapshot(0.0);
        let width = meter_width(100);
        assert_eq!(width, METER_MAX_WIDTH);
        let extent = |snapshot| {
            let shape = MeterShape::new(snapshot, width);
            (0..width).filter(|&x| shape.active(x)).count()
        };
        assert!(extent(high) > extent(low) && extent(low) > 0 && extent(zero) == 0);
        for requested in 0..=92 {
            let w = meter_width(requested);
            assert!(w <= requested && w <= METER_MAX_WIDTH);
            if w > 0 {
                assert_eq!(w & 1, 1);
            }
            for current in [zero, low, high] {
                let shape = MeterShape::new(current, w * 2);
                for x in 0..w * 2 {
                    assert_eq!(shape.active(x), shape.active(w * 2 - 1 - x));
                    assert_eq!(shape.radius(x, 9), shape.radius(w * 2 - 1 - x, 9));
                    assert!(shape.radius(x, 9) <= 9);
                    if !shape.active(x) {
                        assert_eq!(shape.radius(x, 9), 0);
                    }
                }
            }
        }
        // Actual classic cells share the same fixed center and grow vertically
        // and horizontally. Both source colors leave the outer rail neutral.
        let theme = Theme::bundled("default");
        for user in [true, false] {
            let mut term = Terminal::new(TestBackend::new(80, 9)).unwrap();
            let mut stats = Vec::new();
            for current in [high, low, zero] {
                term.draw(|f| {
                    render_lane(f, f.area(), Some(user), current, &theme);
                })
                .unwrap();
                let buf = term.backend().buffer();
                let rail_y = 4;
                let rail = (0..80)
                    .filter(|&x| {
                        buf[(x, rail_y)]
                            .symbol()
                            .chars()
                            .next()
                            .is_some_and(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
                    })
                    .collect::<Vec<_>>();
                assert_eq!(rail.len(), METER_MAX_WIDTH);
                let colored = rail
                    .iter()
                    .filter(|&&x| buf[(x, rail_y)].fg == meter_color(&theme, user))
                    .count();
                let dots = buf
                    .content()
                    .iter()
                    .filter_map(|cell| {
                        cell.symbol()
                            .chars()
                            .next()
                            .filter(|ch| ('\u{2801}'..='\u{28ff}').contains(ch))
                    })
                    .map(|ch| (ch as u32 - 0x2800).count_ones())
                    .sum::<u32>();
                stats.push((rail, colored, dots));
            }
            assert_eq!(stats[0].0, stats[1].0);
            assert_eq!(stats[1].0, stats[2].0);
            assert!(stats[0].1 > stats[1].1 && stats[1].1 > stats[2].1 && stats[2].1 == 0);
            assert!(stats[0].2 > stats[1].2 && stats[1].2 > stats[2].2);
        }
    }

    #[test]
    fn dynamic_spectrum_responds_to_frequency_bands_and_stays_symmetric() {
        let low_heavy = MeterSnapshot {
            level: 0.65,
            peak: 0.8,
            bands: [0.95, 0.4, 0.15, 0.05],
        };
        let high_heavy = MeterSnapshot {
            level: 0.65,
            peak: 0.8,
            bands: [0.08, 0.2, 0.55, 0.95],
        };
        let width = 31;
        let low_profile: Vec<_> = (0..width)
            .map(|c| meter_snapshot_radius(low_heavy, c, width, 12))
            .collect();
        let high_profile: Vec<_> = (0..width)
            .map(|c| meter_snapshot_radius(high_heavy, c, width, 12))
            .collect();

        // Both profiles remain strictly horizontally symmetric.
        for c in 0..width {
            assert_eq!(low_profile[c], low_profile[width - 1 - c]);
            assert_eq!(high_profile[c], high_profile[width - 1 - c]);
        }
        // Distinct frequency spectra produce visibly different column shapes.
        assert_ne!(low_profile, high_profile);
        // Bass concentrates near center; treble broadens the real footprint.
        assert!(low_profile[width / 2] > high_profile[width / 2]);
        let count = |snapshot| {
            let shape = MeterShape::new(snapshot, width);
            (0..width).filter(|&x| shape.active(x)).count()
        };
        assert!(count(high_heavy) > count(low_heavy));

        // Repeated identical PCM settles rather than advancing a clock phase.
        let mut meter = LiveMeter::default();
        let t0 = Instant::now();
        meter.observe_level_at(
            AudioLevel {
                rms: 0.5,
                peak: 0.8,
                bands: [0.6, 0.4, 0.3, 0.2],
            },
            t0,
        );
        let s1 = meter.snapshot();
        meter.observe_level_at(
            AudioLevel {
                rms: 0.5,
                peak: 0.8,
                bands: [0.6, 0.4, 0.3, 0.2],
            },
            t0 + Duration::from_millis(25),
        );
        let s2 = meter.snapshot();
        assert_eq!(s2, s1);
        meter.observe_level_at(AudioLevel::default(), t0 + Duration::from_millis(50));
        assert_eq!(meter.snapshot(), MeterSnapshot::default());
    }

    #[test]
    fn recording_timer_tool_timing_and_plan_progress_render_cleanly() {
        assert_eq!(
            format_recording_timer(Duration::from_secs(4), 30),
            "0:04 / 0:30"
        );
        assert_eq!(format_tool_ms(85), "85ms");
        assert_eq!(format_tool_ms(1460), "1.5s");

        let mut view = TalkView::default();
        view.begin("check status");
        view.text_delta("All good");
        view.tool_start("t1", "shell", "git status");
        view.tool_finish("t1", "shell", false);
        if let Some(entry) = view.tools.back_mut() {
            entry.duration_ms = Some(120);
        }
        view.mic.observe(0.5);
        let plan = vec![
            ("Inspect code".into(), PlanStatus::Completed),
            ("Ship polish".into(), PlanStatus::InProgress),
        ];
        let p = Presentation {
            view: &view,
            voice_captions: false,
            plan: &plan,
            state: "Recording",
            state_role: Role::Warning,
            protocol: Some("realtime"),
            destination: None,
            unavailable: None,
            audio_error: None,
            spinner: "⠋",
            animating: true,
            streaming: true,
            recording_elapsed: Some(Duration::from_secs(4)),
            max_audio_seconds: 30,
            turn_elapsed: None,
            setup_needed: false,
            mic_available: true,
            mic_opening: false,
            mic_on: true,
            speaker_muted: false,
            speaker_available: true,
            speaker_on: true,
            playback_buffering: false,
            playback_active: false,
            active_tools: 0,
            attention: None,
        };
        let mut terminal = Terminal::new(TestBackend::new(110, 24)).unwrap();
        let theme = Theme::bundled("default");
        terminal.draw(|f| draw(f, f.area(), &p, &theme)).unwrap();
        let text = crate::ui::buffer_text(&terminal);
        assert!(text.contains("0:04 / 0:30"), "{text}");
        assert!(text.contains("120ms"), "{text}");
        assert!(text.contains("PLAN 1/2"), "{text}");
    }
}
