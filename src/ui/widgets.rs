//! Header, footer, and modal widgets.

use std::borrow::Cow;
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::git::GitStatus;
use crate::ui::theme::{Role, Theme};
use crate::ui::tree::TreeView;

#[derive(Debug, Clone, Default)]
pub struct HeaderData {
    pub cwd: String,
    pub git: GitStatus,
    pub profile: String,
    pub model: String,
    /// Effective tool mode from the conformance probe (`tools:native` or
    /// `tools:repair`); empty when unknown.
    pub tool_mode: String,
    /// False until a model is selected; the header then shows `not logged in`.
    pub logged_in: bool,
    pub used: u32,
    pub window: u32,
    /// Completion tokens streamed in the current turn, shown separately.
    pub completion: u32,
    /// Reasoning tokens in the last reply (reported or estimated).
    pub reasoning: u32,
    pub tok_s: f32,
    /// Cached and total prompt tokens for the last call, when the engine
    /// reported a prefix-cache hit.
    pub cache: Option<(u32, u32)>,
    pub session: String,
    pub trust: bool,
    /// The context window is a fallback or an upper bound, not a measurement.
    pub window_guess: bool,
}

#[derive(Debug, Clone)]
pub struct FooterData {
    pub hints: String,
    /// `Muted` for key hints; `Warning` when the hints answer something that
    /// waits on the user.
    pub hints_role: Role,
    pub status: String,
    pub status_role: Role,
    /// Draw the status as a reversed badge (something waits on the user).
    pub status_badge: bool,
    pub notice: Option<String>,
    pub notice_role: Role,
}

impl Default for FooterData {
    fn default() -> Self {
        Self {
            hints: String::new(),
            hints_role: Role::Muted,
            status: String::new(),
            status_role: Role::Muted,
            status_badge: false,
            notice: None,
            notice_role: Role::Warning,
        }
    }
}

impl FooterData {
    /// Nothing to say: the footer row folds away.
    pub fn is_empty(&self) -> bool {
        self.notice.is_none() && self.hints.is_empty() && self.status.is_empty()
    }
}

/// `cache 94%`: the share of the prompt the engine reused. Below 70% the
/// engine re-evaluated most of the prompt, which is worth noticing.
pub fn cache_label(cached: u32, prompt: u32) -> Option<(String, Role)> {
    if prompt == 0 {
        return None;
    }
    let percent = (f64::from(cached) / f64::from(prompt) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u32;
    let role = if percent < 70 {
        Role::Warning
    } else {
        Role::Muted
    };
    Some((format!("cache {percent}%"), role))
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum()
}

/// Flatten untrusted labels to one paint-safe line, before measuring columns.
fn paint_line(text: &str) -> Cow<'_, str> {
    let text = crate::sanitize::display(text);
    if text.contains('\n') {
        Cow::Owned(text.replace('\n', " "))
    } else {
        text
    }
}

fn single_line(text: &str) -> String {
    crate::sanitize::display(text).replace('\n', " ")
}

/// Clip a styled row without losing its colours or writing past the viewport.
/// Most rows already fit; only the final overflowing span is reallocated.
fn fit_row(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let mut remaining = width;
    let mut fitted = Vec::with_capacity(spans.len());
    for span in spans {
        if remaining == 0 {
            break;
        }
        let used = UnicodeWidthStr::width(span.content.as_ref());
        if used <= remaining {
            remaining -= used;
            fitted.push(span);
            continue;
        }
        fitted.push(Span::styled(
            clip_end(span.content.as_ref(), remaining),
            span.style,
        ));
        break;
    }
    fitted
}

/// Format a token count as `999`, `12.4k`, or `128k`.
pub fn format_tokens(value: u32) -> String {
    if value < 1000 {
        return value.to_string();
    }
    let k = value as f64 / 1000.0;
    if k < 100.0 {
        let mut text = format!("{k:.1}");
        if text.ends_with(".0") {
            text.truncate(text.len() - 2);
        }
        format!("{text}k")
    } else {
        format!("{k:.0}k")
    }
}

/// Replace the home directory with `~`. Windows has no `HOME`; use
/// `USERPROFILE`/`dirs::home_dir` and compare `\` and `/` alike.
pub fn display_cwd(cwd: &str) -> String {
    let Some(home) = crate::platform::fs::home_dir() else {
        return cwd.to_string();
    };
    display_cwd_under(cwd, &home.to_string_lossy())
}

/// [`display_cwd`] with an explicit home. Comparison is case-insensitive on
/// Windows, but the path that comes back keeps the spelling the caller gave.
fn display_cwd_under(cwd: &str, home: &str) -> String {
    let home = home.replace('\\', "/");
    let home = home.trim_end_matches('/');
    let cwd = cwd.replace('\\', "/");
    if home.is_empty() {
        return cwd;
    }
    if cwd.len() == home.len() {
        #[cfg(windows)]
        if cwd.eq_ignore_ascii_case(home) {
            return "~".to_string();
        }
        #[cfg(not(windows))]
        if cwd == home {
            return "~".to_string();
        }
    }
    if cwd.len() > home.len() && cwd.is_char_boundary(home.len()) {
        let (head, tail) = cwd.split_at(home.len());
        #[cfg(windows)]
        let same = head.eq_ignore_ascii_case(home);
        #[cfg(not(windows))]
        let same = head == home;
        if same && tail.starts_with('/') {
            return format!("~/{}", &tail[1..]);
        }
    }
    cwd.to_string()
}

/// Middle-truncate to at most `max` display columns, keeping both ends.
pub fn middle_truncate(text: &str, max: usize) -> String {
    if UnicodeWidthStr::width(text) <= max {
        return text.to_string();
    }
    if max == 0 {
        return String::new();
    }
    if max == 1 {
        return "…".to_string();
    }
    let target = max - 1;
    let left_budget = target / 2;
    let right_budget = target - left_budget;
    let mut left = String::new();
    let mut width = 0;
    for ch in text.chars() {
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + char_width > left_budget {
            break;
        }
        left.push(ch);
        width += char_width;
    }
    let mut right_chars: Vec<char> = Vec::new();
    let mut width = 0;
    for ch in text.chars().rev() {
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + char_width > right_budget {
            break;
        }
        right_chars.push(ch);
        width += char_width;
    }
    right_chars.reverse();
    let right: String = right_chars.into_iter().collect();
    format!("{left}…{right}")
}

/// Clip from the end to at most `max` display columns.
pub fn clip_end(text: &str, max: usize) -> String {
    // Everything clipped here is painted; keep it free of text that would
    // desynchronize the screen (escapes, tabs, emoji selectors).
    let text = crate::sanitize::display(text);
    let text = text.as_ref();
    if UnicodeWidthStr::width(text) <= max {
        return text.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut width = 0;
    for ch in text.chars() {
        let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + char_width > max.saturating_sub(1) {
            break;
        }
        out.push(ch);
        width += char_width;
    }
    out.push('…');
    out
}

struct HeaderFlags {
    profile: bool,
    throughput: bool,
    cache: bool,
    live_counts: bool,
    compact: bool,
}

/// The profile used when none is chosen; naming it adds nothing.
const DEFAULT_PROFILE: &str = "coding";

fn dot(theme: &Theme, compact: bool) -> Span<'static> {
    Span::styled(if compact { "·" } else { " · " }, theme.style(Role::Border))
}

fn join(groups: Vec<Vec<Span<'static>>>, theme: &Theme, compact: bool) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for group in groups.into_iter().filter(|group| !group.is_empty()) {
        if !out.is_empty() {
            out.push(dot(theme, compact));
        }
        out.extend(group);
    }
    out
}

/// `12.4k/64k`, quiet until the window fills: warning at 70%, error at 85%.
fn context_spans(data: &HeaderData, theme: &Theme, live_counts: bool) -> Vec<Span<'static>> {
    let ratio = if data.window == 0 {
        0.0
    } else {
        f64::from(data.used) / f64::from(data.window)
    };
    let role = if ratio >= 0.85 {
        Role::Error
    } else if ratio >= 0.70 {
        Role::Warning
    } else {
        Role::Muted
    };
    let mut spans = vec![Span::styled(
        format!(
            "{}/{}",
            format_tokens(data.used),
            format_tokens(data.window)
        ),
        if matches!(role, Role::Error | Role::Warning) {
            // Pressure remains visible with NO_COLOR and on monochrome terminals.
            theme.bold(role)
        } else {
            theme.style(role)
        },
    )];
    if data.window_guess {
        spans.push(Span::styled("?", theme.bold(Role::Warning)));
    }
    if live_counts {
        let mut live = String::new();
        if data.completion > 0 {
            live.push_str(" +");
            live.push_str(&format_tokens(data.completion));
        }
        if data.reasoning > 0 {
            live.push_str(" think ");
            live.push_str(&format_tokens(data.reasoning));
        }
        if !live.is_empty() {
            spans.push(Span::styled(live, theme.style(Role::Muted)));
        }
    }
    spans
}

/// Only what is worth a glance. Keep the warnings independent of path/model
/// labels so long identifiers cannot conceal the workspace's trust state.
fn header_warnings(data: &HeaderData, theme: &Theme, compact: bool) -> Vec<Vec<Span<'static>>> {
    let mut groups = Vec::new();
    if !data.trust {
        groups.push(vec![Span::styled("untrusted", theme.bold(Role::Warning))]);
    }
    if data.tool_mode.ends_with("repair") {
        groups.push(vec![Span::styled(
            if compact {
                "repair".to_string()
            } else {
                single_line(&data.tool_mode)
            },
            theme.bold(Role::Warning),
        )]);
    }
    groups
}

fn header_sides(
    data: &HeaderData,
    cwd: &str,
    git: &str,
    model: &str,
    flags: &HeaderFlags,
    theme: &Theme,
) -> (Vec<Span<'static>>, Vec<Span<'static>>) {
    let mut left = Vec::new();
    if !cwd.is_empty() {
        left.push(vec![Span::styled(cwd.to_string(), theme.style(Role::Fg))]);
    }
    if !git.is_empty() {
        let role = if data.git.dirty {
            Role::Warning
        } else {
            Role::Muted
        };
        left.push(vec![Span::styled(git.to_string(), theme.style(role))]);
    }
    if flags.profile && !data.profile.is_empty() && data.profile != DEFAULT_PROFILE {
        left.push(vec![Span::styled(
            single_line(&data.profile),
            theme.style(Role::Muted),
        )]);
    }
    left.extend(header_warnings(data, theme, flags.compact));

    let model_role = if data.logged_in {
        Role::Assistant
    } else {
        Role::Warning
    };
    let mut right = Vec::new();
    if !model.is_empty() {
        right.push(vec![Span::styled(
            model.to_string(),
            theme.bold(model_role),
        )]);
    }
    right.push(context_spans(data, theme, flags.live_counts));
    if flags.throughput && data.tok_s > 0.0 {
        right.push(vec![Span::styled(
            format!("{:.0} tok/s", data.tok_s),
            theme.style(Role::Muted),
        )]);
    }
    if flags.cache
        && let Some((cached, prompt)) = data.cache
        && let Some((label, role)) = cache_label(cached, prompt)
    {
        right.push(vec![Span::styled(label, theme.style(role))]);
    }
    (
        join(left, theme, flags.compact),
        join(right, theme, flags.compact),
    )
}

/// Build the one-line info bar: workspace on the left, model/context on the
/// right. The order below is deliberate: auxiliary telemetry yields first,
/// then long identifiers, never a hidden warning just because a name is long.
pub fn header_line(data: &HeaderData, width: usize, theme: &Theme) -> Line<'static> {
    if width == 0 {
        return Line::default();
    }
    let mut flags = HeaderFlags {
        profile: width >= 70,
        throughput: width >= 90,
        cache: width >= 90,
        live_counts: true,
        compact: false,
    };
    let mut cwd = single_line(&display_cwd(&data.cwd));
    let mut git = if data.git.in_repo {
        single_line(&data.git.label())
    } else {
        String::new()
    };
    let mut model = if data.logged_in {
        single_line(&data.model)
    } else {
        "not logged in".to_string()
    };
    let measure = |left: &[Span<'static>], right: &[Span<'static>]| {
        // One leading space plus two between nonempty sides.
        1 + spans_width(left)
            + usize::from(!left.is_empty() && !right.is_empty()) * 2
            + spans_width(right)
    };
    let (mut left, mut right) = header_sides(data, &cwd, &git, &model, &flags, theme);
    while measure(&left, &right) > width {
        if flags.throughput {
            flags.throughput = false;
        } else if flags.cache {
            flags.cache = false;
        } else if flags.profile {
            flags.profile = false;
        } else if flags.live_counts && (data.completion > 0 || data.reasoning > 0) {
            flags.live_counts = false;
        } else if !flags.compact {
            flags.compact = true;
        } else {
            // Subtract the actual deficit, not one column at a time; huge
            // CWD/model values used to trigger repeated full allocations.
            let excess = measure(&left, &right) - width;
            let cwd_width = UnicodeWidthStr::width(cwd.as_str());
            let git_width = UnicodeWidthStr::width(git.as_str());
            let model_width = UnicodeWidthStr::width(model.as_str());
            if cwd_width > 6 {
                cwd = middle_truncate(&cwd, cwd_width.saturating_sub(excess).max(6));
            } else if git_width > 7 {
                git = middle_truncate(&git, git_width.saturating_sub(excess).max(7));
            } else if data.logged_in && model_width > 10 {
                model = middle_truncate(&model, model_width.saturating_sub(excess).max(10));
            } else if !git.is_empty() && data.git.dirty && git != "git*" {
                // A short dirty badge can preserve the workspace path too.
                git = "git*".to_string();
            } else if !cwd.is_empty() && !git.is_empty() && !data.git.dirty {
                git.clear();
            } else if !cwd.is_empty() {
                cwd.clear();
            } else if !git.is_empty() {
                git.clear();
            } else {
                break;
            }
        }
        (left, right) = header_sides(data, &cwd, &git, &model, &flags, theme);
    }
    if measure(&left, &right) > width {
        // In very small splits, keep the reason the harness is constrained
        // (trust, tool repair or login) ahead of ordinary chrome. Finish with
        // a width-bounded context meter where space permits.
        let mut groups = header_warnings(data, theme, true);
        if !data.logged_in {
            groups.push(vec![Span::styled(
                "not logged in",
                theme.bold(Role::Warning),
            )]);
        }
        groups.push(context_spans(data, theme, false));
        if data.logged_in {
            groups.push(vec![Span::styled(model, theme.bold(Role::Assistant))]);
        }
        return Line::from(fit_row(join(groups, theme, true), width));
    }
    let gap = width.saturating_sub(1 + spans_width(&left) + spans_width(&right));
    let mut spans = vec![Span::raw(" ")];
    spans.extend(left);
    spans.push(Span::raw(" ".repeat(gap)));
    spans.extend(right);
    Line::from(spans)
}

/// Build the footer line: status is never wholly omitted just because a
/// terminal is narrow. Give warnings/action badges precedence over key hints.
pub fn footer_line(data: &FooterData, width: usize, theme: &Theme) -> Line<'static> {
    let (left, left_role) = match &data.notice {
        Some(notice) => (notice.as_str(), data.notice_role),
        None => (data.hints.as_str(), data.hints_role),
    };
    if width == 0 {
        return Line::default();
    }
    let margin = usize::from(width > 2);
    let content_width = width - margin;
    let mut status = single_line(&data.status);
    let left = single_line(left);
    if data.status_badge
        && content_width
            < UnicodeWidthStr::width(left.as_str()) + UnicodeWidthStr::width(status.as_str()) + 1
        && content_width < 55
    {
        status = match status.trim() {
            "WAITING FOR YOU" => "WAITING".to_string(),
            "ACTION NEEDED" => "ACTION".to_string(),
            _ => status,
        };
    }
    if !data.status_badge
        && !left.is_empty()
        && content_width
            < UnicodeWidthStr::width(left.as_str()) + UnicodeWidthStr::width(status.as_str()) + 1
    {
        // Persistent permission messages can be verbose. When they compete
        // with a transient notice, keep their mode label and restore room
        // for the notice (especially errors); never show an unsafe mode as
        // though it were the default.
        if status.starts_with("accept-edits:") {
            status = "accept-edits".into();
        } else if status.starts_with("plan mode ·") {
            status = "plan mode".into();
        } else if status.starts_with("deny-all:") {
            status = "deny-all".into();
        } else if status.starts_with("skip-ask:") {
            status = "skip-ask!".into();
        } else if status.starts_with("yolo:") {
            status = "yolo!".into();
        }
        if !matches!(data.status_role, Role::Error | Role::Warning)
            && matches!(left_role, Role::Error | Role::Warning)
            && content_width < UnicodeWidthStr::width(status.as_str()) + 6
        {
            status.clear();
        }
    }
    let status_width = UnicodeWidthStr::width(status.as_str());
    let left_style = if data.status_badge {
        theme.bold(left_role)
    } else {
        theme.style(left_role)
    };
    let status_style = if data.status_badge {
        theme
            .bold(data.status_role)
            .add_modifier(Modifier::REVERSED)
    } else if matches!(data.status_role, Role::Warning | Role::Error) {
        theme.bold(data.status_role)
    } else {
        theme.style(data.status_role)
    };
    let mut spans = vec![Span::raw(" ".repeat(margin))];
    if status.is_empty() {
        spans.push(Span::styled(clip_end(&left, content_width), left_style));
        return Line::from(spans);
    }
    if status_width >= content_width {
        spans.push(Span::styled(
            clip_end(status.trim_start(), content_width),
            status_style,
        ));
        return Line::from(spans);
    }
    let left = clip_end(&left, content_width.saturating_sub(status_width + 1));
    let gap = content_width - UnicodeWidthStr::width(left.as_str()) - status_width;
    spans.push(Span::styled(left, left_style));
    spans.push(Span::raw(" ".repeat(gap)));
    spans.push(Span::styled(status, status_style));
    Line::from(spans)
}

#[derive(Debug, Clone)]
pub struct SessionItem {
    pub id: String,
    pub preview: String,
    pub when: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ToolItem {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Default)]
pub struct SessionsModal {
    pub items: Vec<SessionItem>,
    pub selected: usize,
    pub scroll: usize,
}

#[derive(Debug, Clone, Default)]
pub struct ToolsModal {
    pub items: Vec<ToolItem>,
    pub selected: usize,
    pub scroll: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TalkAction {
    SetupVoice,
    Voice,
    Finish,
    Mute,
    ShowCaptions,
    HideCaptions,
    Stop,
    Send,
    Vision,
    Settings,
    Chat,
}

/// What choosing a picker row does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickAction {
    Talk(TalkAction),
    Share(crate::media::live_vision::Source),
    /// Run this slash command line, for example `/model qwen3`.
    Run(String),
    /// Put this text in the prompt so the user can finish it, for example
    /// `/sec scope add `.
    Fill(String),
    EditQueue {
        follow_up: bool,
        index: usize,
        expected: String,
    },
}

/// One row of a [`PickerModal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickItem {
    pub label: String,
    pub description: String,
    pub action: PickAction,
}

impl PickItem {
    /// A row that runs `/{command} {label}`.
    pub fn run(command: &str, label: impl Into<String>, description: impl Into<String>) -> Self {
        let label = label.into();
        PickItem {
            action: PickAction::Run(format!("/{command} {label}")),
            label,
            description: description.into(),
        }
    }
}

/// Confirmation menus need a visible selection, not just a queued Enter.
/// Each change gets a fresh ID for the native host and invalidates its grant.
#[derive(Debug, Clone)]
pub(crate) struct PickerConsent {
    epoch: u64,
    visible: Cell<bool>,
}

impl PickerConsent {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            epoch: NEXT.fetch_add(1, Ordering::Relaxed),
            visible: Cell::new(false),
        }
    }
}

/// A filterable menu behind every slash command that chooses from a list
/// (`/model`, `/theme`, `/profile`, `/skill`, `/workflow`, `/sec`). Typing
/// narrows the list with a case-insensitive match on the label and the
/// description; arrows move; Enter picks.
#[derive(Debug, Clone, Default)]
pub struct PickerModal {
    /// The command that opened the picker, for example `model`.
    pub command: String,
    pub title: String,
    /// Extra context for the title, for example the endpoint.
    pub subtitle: String,
    /// Key hints for the title, replacing the default select/close hints
    /// when the picker's keys do something other than choose a row.
    pub keys: String,
    pub items: Vec<PickItem>,
    /// Label of the active choice, marked with `*` and preselected.
    pub current: String,
    pub filter: String,
    /// Index into [`PickerModal::filtered`].
    pub selected: usize,
    pub scroll: usize,
    consent: Option<PickerConsent>,
}

impl PickerModal {
    pub fn new(
        command: impl Into<String>,
        title: impl Into<String>,
        items: Vec<PickItem>,
        current: impl Into<String>,
    ) -> Self {
        let current = current.into();
        let selected = items
            .iter()
            .position(|item| item.label == current)
            .unwrap_or(0);
        let command = command.into();
        let consent =
            matches!(command.as_str(), "talk-actions" | "talk-vision").then(PickerConsent::new);
        PickerModal {
            command,
            title: title.into(),
            subtitle: String::new(),
            keys: String::new(),
            items,
            current,
            filter: String::new(),
            selected,
            scroll: 0,
            consent,
        }
    }

    pub(crate) fn consent_epoch(&self) -> Option<u64> {
        self.consent.as_ref().map(|c| c.epoch)
    }

    pub(crate) fn consent_visible(&self) -> bool {
        self.consent.as_ref().is_none_or(|c| c.visible.get())
    }

    pub(crate) fn mark_consent_visible(&self, visible: bool) {
        if let Some(c) = &self.consent {
            c.visible.set(visible);
        }
    }

    pub(crate) fn revoke_consent(&mut self) {
        if self.consent.is_some() {
            self.consent = Some(PickerConsent::new());
        }
    }

    pub fn with_subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.subtitle = subtitle.into();
        self
    }

    pub fn with_keys(mut self, keys: impl Into<String>) -> Self {
        self.keys = keys.into();
        self
    }

    /// Rows matching the filter: label prefix matches first, then label
    /// substrings, then description matches.
    pub fn filtered(&self) -> Vec<&PickItem> {
        let needle = self.filter.to_lowercase();
        if needle.is_empty() {
            return self.items.iter().collect();
        }
        let mut ranked: Vec<(u8, &PickItem)> = self
            .items
            .iter()
            .filter_map(|item| {
                let label = item.label.to_lowercase();
                let rank = if label.starts_with(&needle) {
                    0
                } else if label.contains(&needle) {
                    1
                } else if item.description.to_lowercase().contains(&needle) {
                    2
                } else {
                    return None;
                };
                Some((rank, item))
            })
            .collect();
        ranked.sort_by_key(|(rank, _)| *rank);
        ranked.into_iter().map(|(_, item)| item).collect()
    }

    pub fn selected_item(&self) -> Option<&PickItem> {
        self.filtered().get(self.selected).copied()
    }

    pub fn selected_label(&self) -> Option<String> {
        self.selected_item().map(|item| item.label.clone())
    }

    pub fn move_by(&mut self, delta: isize) {
        let count = self.filtered().len();
        if count == 0 {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected as isize + delta).clamp(0, count as isize - 1) as usize;
    }

    pub fn push_filter(&mut self, ch: char) {
        self.filter.push(ch);
        self.selected = 0;
        self.scroll = 0;
    }

    pub fn pop_filter(&mut self) {
        self.filter.pop();
        self.selected = 0;
        self.scroll = 0;
    }

    /// Replace the rows (a background refresh), keeping the filter and the
    /// highlighted row when it still exists.
    pub fn replace_items(&mut self, items: Vec<PickItem>) {
        let keep = self.selected_label();
        self.items = items;
        let filtered = self.filtered();
        self.selected = keep
            .and_then(|label| filtered.iter().position(|item| item.label == label))
            .unwrap_or(0);
    }
}

#[derive(Debug, Clone)]
pub enum ModalData {
    Provider(Box<crate::ui::provider_setup::ProviderSetup>),
    Tree(TreeView),
    Sessions(SessionsModal),
    Tools(ToolsModal),
    Picker(PickerModal),
    Decision(Box<crate::ui::decision::DecisionModal>),
    HunkReview(HunkReviewModal),
    Init(InitReview),
    /// `/settings`, drawn by [`crate::ui::settings_view`].
    Settings(Box<crate::ui::settings_view::SettingsModal>),
}

/// The `/init` proposal, one row per file to accept or reject. The content
/// or diff of each file is in the transcript above.
#[derive(Debug, Clone)]
pub struct InitReview {
    pub proposal: crate::init::Proposal,
    pub accepted: Vec<bool>,
    pub selected: usize,
    pub scroll: usize,
}

impl InitReview {
    /// Every file starts accepted except one carrying a warning.
    pub fn new(proposal: crate::init::Proposal) -> Self {
        let accepted = proposal
            .files
            .iter()
            .map(|file| file.warnings.is_empty())
            .collect();
        Self {
            proposal,
            accepted,
            selected: 0,
            scroll: 0,
        }
    }

    pub fn move_by(&mut self, delta: isize) {
        let count = self.proposal.files.len();
        if count == 0 {
            return;
        }
        self.selected = (self.selected as isize + delta).clamp(0, count as isize - 1) as usize;
    }

    pub fn set(&mut self, accept: Option<bool>) {
        if let Some(slot) = self.accepted.get_mut(self.selected) {
            *slot = accept.unwrap_or(!*slot);
        }
    }

    pub fn chosen(&self) -> Vec<&crate::init::ProposedFile> {
        self.proposal
            .files
            .iter()
            .zip(&self.accepted)
            .filter(|(_, accepted)| **accepted)
            .map(|(file, _)| file)
            .collect()
    }
}

/// The hunk list shown before the second file mutation of a turn lands.
#[derive(Debug, Clone)]
pub struct HunkReviewModal {
    pub id: u64,
    pub hunks: Vec<crate::tools::hunk::HunkView>,
    pub choices: Vec<crate::tools::hunk::HunkChoice>,
    pub selected: usize,
    pub scroll: usize,
}

impl HunkReviewModal {
    pub fn new(id: u64, hunks: Vec<crate::tools::hunk::HunkView>) -> Self {
        let choices = vec![crate::tools::hunk::HunkChoice::Accept; hunks.len()];
        Self {
            id,
            hunks,
            choices,
            selected: 0,
            scroll: 0,
        }
    }

    pub fn move_by(&mut self, delta: isize) {
        if self.hunks.is_empty() {
            return;
        }
        self.selected = (self.selected as isize + delta)
            .clamp(0, self.hunks.len().saturating_sub(1) as isize) as usize;
    }

    pub fn set_selected(&mut self, choice: crate::tools::hunk::HunkChoice) {
        if let Some(slot) = self.choices.get_mut(self.selected) {
            *slot = choice;
        }
    }

    pub fn set_choice(&mut self, index: usize, choice: crate::tools::hunk::HunkChoice) {
        if let Some(slot) = self.choices.get_mut(index) {
            *slot = choice;
        }
    }

    pub fn accept_all(&mut self) {
        self.choices.fill(crate::tools::hunk::HunkChoice::Accept);
    }

    pub fn reject_all(&mut self) {
        self.choices.fill(crate::tools::hunk::HunkChoice::Reject);
    }

    pub fn decision(&self) -> crate::tools::hunk::HunkDecision {
        crate::tools::hunk::HunkDecision {
            choices: self.choices.clone(),
        }
    }
}

impl ModalData {
    pub fn title(&self) -> String {
        let (title, keys) = self.popup_chrome();
        if keys.is_empty() {
            format!(" {title} ")
        } else {
            format!(" {title} · {keys} ")
        }
    }

    /// Keep the popup's state/title separate from its navigation hints. This
    /// lets both edges of the box do useful work instead of one clipped title.
    pub(super) fn popup_chrome(&self) -> (String, String) {
        self.popup_chrome_count(None)
    }

    /// Reuse the current filtered rows' exact count when rendering a picker.
    pub(super) fn popup_chrome_count(&self, picker_count: Option<usize>) -> (String, String) {
        match self {
            ModalData::Tree(view) => {
                use crate::ui::tree::TreeEditor;
                match &view.editor {
                    Some(TreeEditor::Search { .. }) => {
                        let found = match view.rows.len() {
                            1 => "1 match".to_string(),
                            count => format!("{count} matches"),
                        };
                        (
                            format!("Search: {}▏ · {found}", view.query),
                            "Esc cancel · Enter keep".into(),
                        )
                    }
                    Some(TreeEditor::Label { draft, .. }) => (
                        format!("Label: {draft}▏"),
                        "Esc cancel · Enter save (empty clears)".into(),
                    ),
                    None => {
                        let title = if view.query.is_empty() {
                            format!("Tree · {}", view.filter.title())
                        } else {
                            format!("Tree · {} · /{}", view.filter.title(), view.query)
                        };
                        (
                            title,
                            "Esc close · Enter go · r rewind · / search · Tab filter · L label"
                                .into(),
                        )
                    }
                }
            }
            ModalData::Sessions(_) => (
                "Sessions".into(),
                "Esc close · Enter resume · ↑↓ move".into(),
            ),
            ModalData::Tools(_) => ("Tools".into(), "Esc close · ↑↓ move".into()),
            ModalData::Picker(view) => {
                if view.consent_epoch().is_some() {
                    let title = if view.command == "talk-vision" {
                        view.title.clone()
                    } else {
                        view.selected_item()
                            .map_or_else(|| view.title.clone(), |item| item.description.clone())
                    };
                    let retention = if view.command == "talk-vision"
                        || view
                            .selected_item()
                            .is_some_and(|item| item.action == PickAction::Talk(TalkAction::Voice))
                    {
                        " · server may retain"
                    } else {
                        ""
                    };
                    return (title, format!("{}{retention} · ↑↓ move", view.keys));
                }
                let shown = picker_count.unwrap_or_else(|| view.filtered().len());
                let filter = if view.filter.is_empty() {
                    "type to filter".to_string()
                } else {
                    format!("filter: {}▏", view.filter)
                };
                let subtitle = if view.subtitle.is_empty() {
                    String::new()
                } else {
                    format!(" · {}", view.subtitle)
                };
                let keys = if view.keys.is_empty() {
                    "Esc close · Enter select".to_string()
                } else {
                    view.keys.clone()
                };
                (
                    format!(
                        "{} · {shown}/{} · {filter}{subtitle}",
                        view.title,
                        view.items.len()
                    ),
                    format!("{keys} · ↑↓ move"),
                )
            }
            ModalData::Decision(view) => (view.pending.title().into(), String::new()),
            ModalData::Provider(_) => ("Provider setup".into(), String::new()),
            ModalData::Settings(_) => ("Settings".into(), String::new()),
            ModalData::Init(view) => (
                format!(
                    "Init · {}/{} files",
                    view.chosen().len(),
                    view.proposal.files.len()
                ),
                "Esc cancel · Enter write · Space toggle · a accept · r reject".into(),
            ),
            ModalData::HunkReview(view) => {
                let accepted = view
                    .choices
                    .iter()
                    .filter(|choice| !matches!(choice, crate::tools::hunk::HunkChoice::Reject))
                    .count();
                (
                    format!("Review {}/{}", accepted, view.hunks.len()),
                    "Esc reject all · Enter apply · a accept · r reject · e edit".into(),
                )
            }
        }
    }

    /// Source row corresponding to the highlighted item. Init displays
    /// evidence below each file, so the selected file index is not a row.
    pub(super) fn selected_row_index(&self) -> Option<usize> {
        match self {
            ModalData::Tree(view) => Some(view.selected),
            ModalData::Sessions(view) => Some(view.selected),
            ModalData::Tools(view) => Some(view.selected),
            ModalData::Picker(view) => Some(view.selected),
            ModalData::HunkReview(view) => Some(view.selected),
            ModalData::Init(view) => init_rows(view)
                .iter()
                .position(|(index, _, _)| *index == Some(view.selected)),
            ModalData::Provider(_) | ModalData::Decision(_) | ModalData::Settings(_) => None,
        }
    }

    /// Number of rows the modal displays, for sizing the popup.
    pub fn row_count(&self) -> usize {
        match self {
            ModalData::Tree(view) => view.rows.len(),
            ModalData::Sessions(view) => view.items.len(),
            ModalData::Tools(view) => view.items.len(),
            ModalData::Picker(view) => view.filtered().len().max(1),
            ModalData::HunkReview(view) => view.hunks.len().max(1),
            ModalData::Init(view) => init_rows(view).len().max(1),
            ModalData::Decision(_) => 0,
            ModalData::Provider(_) => 0,
            ModalData::Settings(view) => view.visible().len().max(1),
        }
    }

    pub fn scroll(&self) -> usize {
        match self {
            ModalData::Tree(view) => view.scroll,
            ModalData::Sessions(view) => view.scroll,
            ModalData::Tools(view) => view.scroll,
            ModalData::Picker(view) => view.scroll,
            ModalData::HunkReview(view) => view.scroll,
            ModalData::Init(view) => view.scroll,
            ModalData::Provider(_) | ModalData::Decision(_) | ModalData::Settings(_) => 0,
        }
    }

    pub fn ensure_visible(&mut self, height: usize) {
        let height = height.max(1);
        match self {
            ModalData::Tree(view) => view.ensure_visible(height),
            ModalData::Sessions(view) => {
                if view.selected < view.scroll {
                    view.scroll = view.selected;
                } else if view.selected >= view.scroll + height {
                    view.scroll = view.selected + 1 - height;
                }
                view.scroll = view.scroll.min(view.items.len().saturating_sub(height));
            }
            ModalData::Tools(view) => {
                if view.selected < view.scroll {
                    view.scroll = view.selected;
                } else if view.selected >= view.scroll + height {
                    view.scroll = view.selected + 1 - height;
                }
                view.scroll = view.scroll.min(view.items.len().saturating_sub(height));
            }
            ModalData::Picker(view) => {
                let count = view.filtered().len();
                view.selected = view.selected.min(count.saturating_sub(1));
                if view.selected < view.scroll {
                    view.scroll = view.selected;
                } else if view.selected >= view.scroll + height {
                    view.scroll = view.selected + 1 - height;
                }
                view.scroll = view.scroll.min(count.saturating_sub(height));
            }
            ModalData::HunkReview(view) => {
                if view.selected < view.scroll {
                    view.scroll = view.selected;
                } else if view.selected >= view.scroll + height {
                    view.scroll = view.selected + 1 - height;
                }
                view.scroll = view.scroll.min(view.hunks.len().saturating_sub(height));
            }
            // A handful of files with their detail lines: always fits.
            ModalData::Init(view) => view.scroll = 0,
            // Scrolls itself to the selection when drawn.
            ModalData::Provider(_) | ModalData::Decision(_) | ModalData::Settings(_) => {}
        }
    }

    /// Rows to display, already styled for selection.
    pub fn lines(&self, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        match self {
            ModalData::Tree(view) => tree_lines(view, width, theme),
            ModalData::Sessions(view) => sessions_lines(view, width, theme),
            ModalData::Tools(view) => tools_lines(view, width, theme),
            ModalData::Picker(view) => picker_lines(view, width, theme),
            ModalData::HunkReview(view) => hunk_review_lines(view, width, theme),
            ModalData::Init(view) => init_lines(view, width, theme),
            ModalData::Provider(_) | ModalData::Decision(_) | ModalData::Settings(_) => Vec::new(),
        }
    }
}

/// `(file index, text, role)` rows: a file line, then its evidence and
/// warnings indented under it.
fn init_rows(view: &InitReview) -> Vec<(Option<usize>, String, Role)> {
    let mut rows = Vec::new();
    for (index, file) in view.proposal.files.iter().enumerate() {
        let mark = if view.accepted.get(index).copied().unwrap_or(false) {
            "[x]"
        } else {
            "[ ]"
        };
        rows.push((
            Some(index),
            format!("{mark} {}  {}", file.path, file.summary()),
            Role::Fg,
        ));
        for line in &file.evidence {
            rows.push((None, format!("      + {line}"), Role::Muted));
        }
        for warning in &file.warnings {
            rows.push((None, format!("      ! {warning}"), Role::Warning));
        }
    }
    if view
        .proposal
        .files
        .iter()
        .any(|file| file.path.starts_with(".harness/"))
    {
        rows.push((None, String::new(), Role::Muted));
        rows.push((
            None,
            crate::init::trust_note(view.proposal.trusted),
            Role::Muted,
        ));
    }
    rows
}

fn init_lines(view: &InitReview, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let rows = init_rows(view);
    if view.proposal.files.is_empty() {
        return vec![Line::styled("nothing to change", theme.style(Role::Muted))];
    }
    rows.into_iter()
        .map(|(index, text, role)| {
            row_line(
                vec![Span::styled(
                    clip_end(&single_line(&text), width),
                    theme.style(role),
                )],
                width,
                index == Some(view.selected),
                theme,
            )
        })
        .collect()
}

fn hunk_review_lines(view: &HunkReviewModal, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    use crate::tools::hunk::HunkChoice;

    if view.hunks.is_empty() {
        return vec![Line::styled(
            clip_end("no proposed changes", width),
            theme.style(Role::Muted),
        )];
    }
    view.hunks
        .iter()
        .enumerate()
        .map(|(index, hunk)| {
            let (marker, marker_role) = match view.choices.get(index) {
                Some(HunkChoice::Reject) => ("reject", Role::Error),
                Some(HunkChoice::Edit(_)) => ("edit  ", Role::Warning),
                _ => ("accept", Role::Success),
            };
            let selected = index == view.selected;
            let range = single_line(&hunk.range_label());
            let counts = format!("+{} -{}", hunk.added, hunk.removed);
            let file = single_line(&hunk.file);
            let fixed = 12 + UnicodeWidthStr::width(counts.as_str());
            let range_width = UnicodeWidthStr::width(range.as_str()) + 2;
            let space = if width.saturating_sub(fixed + range_width) >= 8 {
                width.saturating_sub(fixed + range_width)
            } else {
                width.saturating_sub(fixed)
            };
            // Show less rationale in a narrow pane, but do not hide the affected
            // filename, accepted/rejected choice, or diff counts behind a long path.
            let file_budget = if width > 65 {
                (space / 2).max(10).min(space)
            } else {
                space
            };
            let file = middle_truncate(&file, file_budget);
            let mut spans = vec![
                Span::styled(if selected { "› " } else { "  " }, theme.bold(Role::Accent)),
                Span::styled(marker, theme.bold(marker_role)),
            ];
            if !file.is_empty() {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(file, theme.style(Role::Accent)));
            }
            if width.saturating_sub(spans_width(&spans))
                >= UnicodeWidthStr::width(counts.as_str()) + 2
            {
                let available = width.saturating_sub(
                    spans_width(&spans) + UnicodeWidthStr::width(counts.as_str()) + 2,
                );
                let range_label = format!("  {range}");
                if UnicodeWidthStr::width(range_label.as_str()) <= available {
                    spans.push(Span::styled(range_label, theme.style(Role::Muted)));
                }
                let rationale_room = width.saturating_sub(
                    spans_width(&spans) + UnicodeWidthStr::width(counts.as_str()) + 4,
                );
                if rationale_room >= 8 {
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled(
                        clip_end(&single_line(&hunk.rationale), rationale_room),
                        theme.style(Role::Fg),
                    ));
                }
                spans.push(Span::raw(" ".repeat(width.saturating_sub(
                    spans_width(&spans) + UnicodeWidthStr::width(counts.as_str()),
                ))));
                spans.push(Span::styled(counts, theme.style(Role::Muted)));
            }
            row_line(spans, width, selected, theme)
        })
        .collect()
}

fn selected_style(theme: &Theme) -> Style {
    if theme.no_color || theme.color(Role::Selection) == Color::Reset {
        Style::default().add_modifier(Modifier::REVERSED)
    } else {
        Style::default().bg(theme.color(Role::Selection))
    }
}

fn row_line(
    spans: Vec<Span<'static>>,
    width: usize,
    selected: bool,
    theme: &Theme,
) -> Line<'static> {
    let mut spans = fit_row(spans, width);
    if selected {
        let pad = width.saturating_sub(spans_width(&spans));
        if pad > 0 {
            spans.push(Span::raw(" ".repeat(pad)));
        }
        Line::from(spans).style(selected_style(theme))
    } else {
        Line::from(spans)
    }
}

fn role_style(role: char, theme: &Theme) -> Style {
    let role = match role {
        'U' => Role::User,
        'A' => Role::Assistant,
        'R' => Role::Tool,
        'C' => Role::Accent,
        'E' => Role::Error,
        _ => Role::Muted,
    };
    theme.style(role)
}

pub fn tree_lines(view: &TreeView, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for (index, row) in view.rows.iter().enumerate() {
        let selected = index == view.selected;
        let here = if row.active { " ← here" } else { "" };
        // Reserve the active-branch marker and current destination first.
        // Deep branches, IDs and timestamps yield to legible message text.
        let prefix_budget = width
            .saturating_sub(6 + UnicodeWidthStr::width(here))
            .min(width / 3);
        let prefix = middle_truncate(&single_line(&row.prefix), prefix_budget);
        let marker = if row.on_path { "● " } else { "  " };
        let mut spans = vec![
            Span::styled(prefix, theme.style(Role::Border)),
            Span::styled(marker, theme.style(Role::Accent)),
            Span::styled(format!("{}  ", row.role), role_style(row.role, theme)),
        ];
        let label = row
            .label
            .as_ref()
            .map(|label| format!("[{}] ", clip_end(&single_line(label), width / 4)))
            .unwrap_or_default();
        let mut available =
            width.saturating_sub(spans_width(&spans) + UnicodeWidthStr::width(here));
        // Extra metadata stays right aligned on wide terminals, rather than
        // consuming the preview column on a split.
        let mut tail = String::new();
        if width >= 70 {
            if row.tools > 0 {
                tail.push_str(&format!(
                    "  {} tool{}",
                    row.tools,
                    if row.tools == 1 { "" } else { "s" }
                ));
            }
            if let Some(ts) = row.ts {
                tail.push_str(&format!(
                    "  {}",
                    ts.with_timezone(&chrono::Local).format("%H:%M")
                ));
            }
            if row.tokens > 0 {
                tail.push_str(&format!("  ~{}t", row.tokens));
            }
            if width >= 100 {
                tail.push_str(&format!("  {}", single_line(&row.id)));
            }
            tail = clip_end(&tail, available / 2);
            available = available.saturating_sub(UnicodeWidthStr::width(tail.as_str()));
        }
        let label = clip_end(&label, available / 2);
        available = available.saturating_sub(UnicodeWidthStr::width(label.as_str()));
        spans.push(Span::styled(label, theme.bold(Role::Accent)));
        spans.push(Span::styled(
            clip_end(&single_line(&row.preview), available),
            theme.style(if row.on_path { Role::Fg } else { Role::Muted }),
        ));
        let gap = width.saturating_sub(
            spans_width(&spans)
                + UnicodeWidthStr::width(tail.as_str())
                + UnicodeWidthStr::width(here),
        );
        if !tail.is_empty() || !here.is_empty() {
            spans.push(Span::raw(" ".repeat(gap)));
        }
        spans.push(Span::styled(tail, theme.style(Role::Muted)));
        if row.active {
            spans.push(Span::styled(here, theme.bold(Role::Accent)));
        }
        lines.push(row_line(spans, width, selected, theme));
    }
    if lines.is_empty() {
        let empty = match (view.filter, view.query.trim().is_empty()) {
            (crate::ui::tree::TreeFilter::Labeled, true) => {
                "No labeled steps yet · Shift+L labels the selected step · Tab filter"
            }
            (_, false) => "No steps match the search · / edit search · Tab filter",
            _ => "No steps here · Tab filter",
        };
        lines.push(Line::styled(
            clip_end(empty, width),
            theme.style(Role::Muted),
        ));
    }
    lines
}

pub fn sessions_lines(view: &SessionsModal, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    // What the session was about leads; when it ran sits on the right.
    let mut lines = Vec::new();
    for (index, item) in view.items.iter().enumerate() {
        let selected = index == view.selected;
        let mut when = single_line(&item.when);
        if width < 20 {
            when.clear();
        } else {
            when = clip_end(&when, width / 3);
        }
        let when_width = UnicodeWidthStr::width(when.as_str());
        let room = width.saturating_sub(2 + when_width + usize::from(!when.is_empty()) * 2);
        let title = clip_end(&single_line(&item.preview), room);
        let gap = width.saturating_sub(2 + UnicodeWidthStr::width(title.as_str()) + when_width);
        let mut spans = vec![
            Span::styled(if selected { "› " } else { "  " }, theme.bold(Role::Accent)),
            Span::styled(
                title,
                if selected {
                    theme.bold(Role::Fg)
                } else {
                    theme.style(Role::Fg)
                },
            ),
        ];
        if !when.is_empty() {
            spans.push(Span::raw(" ".repeat(gap)));
            spans.push(Span::styled(when, theme.style(Role::Muted)));
        }
        lines.push(row_line(spans, width, selected, theme));
    }
    if lines.is_empty() {
        lines.push(Line::styled(
            clip_end("(no sessions)", width),
            theme.style(Role::Muted),
        ));
    }
    lines
}

pub fn picker_lines(view: &PickerModal, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    picker_lines_window(view, &view.filtered(), width, theme, 0, usize::MAX)
}

/// Only produce spans for the visible rows. Compute column widths from the
/// *entire filtered inventory* so scrolling doesn't shift descriptions.
pub(super) fn picker_lines_window(
    view: &PickerModal,
    rows: &[&PickItem],
    width: usize,
    theme: &Theme,
    start: usize,
    count: usize,
) -> Vec<Line<'static>> {
    let available = width.saturating_sub(3);
    // Use the full row in a narrow split. In a normal pane, align the second
    // column and keep some room for the description of a long model name.
    // Don't reserve a description column for a model-only inventory: a
    // clipped center can erase the very identifier distinguishing two models.
    // Rows without a description may use the whole line even in mixed lists.
    let descriptions = rows.iter().any(|item| !item.description.trim().is_empty());
    let label_cap = if width < 30 || !descriptions {
        available
    } else {
        (available * 3 / 5).min(48)
    };
    let label_width = rows
        .iter()
        .map(|item| UnicodeWidthStr::width(paint_line(&item.label).as_ref()))
        .max()
        .unwrap_or(0)
        .min(label_cap);
    let mut lines = Vec::new();
    for (index, item) in rows.iter().copied().enumerate().skip(start).take(count) {
        let current = !view.current.is_empty() && item.label == view.current;
        let selected = index == view.selected;
        let label_budget = if item.description.trim().is_empty() {
            available
        } else {
            label_width
        };
        let label = middle_truncate(&single_line(&item.label), label_budget);
        let label_used = UnicodeWidthStr::width(label.as_str());
        let column = label_width.max(label_used);
        let pad = column.saturating_sub(label_used);
        let mut spans = vec![
            Span::styled(if selected { "›" } else { " " }, theme.bold(Role::Accent)),
            Span::styled(if current { "* " } else { "  " }, theme.bold(Role::Success)),
            Span::styled(
                label,
                if current || selected {
                    theme.bold(Role::Fg)
                } else {
                    theme.style(Role::Fg)
                },
            ),
        ];
        let mut description = single_line(&item.description);
        if current {
            description = if description.is_empty() {
                "current".into()
            } else {
                format!("current · {description}")
            };
        }
        if !description.is_empty() {
            let room = available.saturating_sub(column + 2);
            if room > 3 {
                spans.push(Span::raw(" ".repeat(pad + 2)));
                spans.push(Span::styled(
                    clip_end(&description, room),
                    theme.style(Role::Muted),
                ));
            }
        }
        lines.push(row_line(spans, width, selected, theme));
    }
    if rows.is_empty() && start == 0 && count > 0 {
        lines.push(Line::styled(
            clip_end(
                if view.command == "model" && view.items.is_empty() {
                    "Loading models…"
                } else if view.items.is_empty() {
                    "(nothing to choose from)"
                } else {
                    "(nothing matches the filter · Backspace to widen)"
                },
                width,
            ),
            theme.style(Role::Muted),
        ));
    }
    lines
}

pub fn tools_lines(view: &ToolsModal, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let available = width.saturating_sub(2);
    let cap = if width < 30 {
        available
    } else {
        (available * 2 / 5).min(36)
    };
    let label_width = view
        .items
        .iter()
        .map(|item| UnicodeWidthStr::width(single_line(&item.name).as_str()))
        .max()
        .unwrap_or(0)
        .min(cap);
    let mut lines = Vec::new();
    for (index, item) in view.items.iter().enumerate() {
        let selected = index == view.selected;
        let name = middle_truncate(&single_line(&item.name), label_width);
        let used = UnicodeWidthStr::width(name.as_str());
        let mut spans = vec![
            Span::styled(if selected { "› " } else { "  " }, theme.bold(Role::Accent)),
            Span::styled(name, theme.bold(Role::Tool)),
        ];
        let room = available.saturating_sub(label_width + 2);
        if room > 3 {
            spans.push(Span::raw(" ".repeat(label_width.saturating_sub(used) + 2)));
            spans.push(Span::styled(
                clip_end(&single_line(&item.description), room),
                theme.style(Role::Muted),
            ));
        }
        lines.push(row_line(spans, width, selected, theme));
    }
    if lines.is_empty() {
        lines.push(Line::styled(
            clip_end("(no active tools)", width),
            theme.style(Role::Muted),
        ));
    }
    lines
}

#[cfg(test)]
mod reasoning_meter_tests {
    use super::*;

    #[test]
    fn paint_line_preserves_original_sanitized_width() {
        for text in [
            "",
            "plain ASCII",
            "日本語",
            "é e\u{301}",
            "one\ntwo",
            "one\rreplace",
            "a\tb",
            "a\u{2028}b",
            "a\x1b[31mgreen\x1b[0m",
            "👨\u{200d}👩",
        ] {
            let old = single_line(text);
            let new = paint_line(text);
            assert_eq!(old.as_str(), new.as_ref());
            assert_eq!(
                UnicodeWidthStr::width(old.as_str()),
                UnicodeWidthStr::width(new.as_ref())
            );
        }
        assert!(matches!(paint_line("local/model-123"), Cow::Borrowed(_)));
    }

    #[test]
    fn token_meter_shows_reasoning_tokens() {
        let theme = Theme::bundled("default");
        let mut data = HeaderData {
            cwd: "/tmp/p".into(),
            model: "m".into(),
            logged_in: true,
            used: 1200,
            window: 8000,
            completion: 900,
            ..HeaderData::default()
        };
        let text = |data: &HeaderData| -> String {
            header_line(data, 160, &theme)
                .spans
                .iter()
                .map(|span| span.content.to_string())
                .collect()
        };
        assert!(!text(&data).contains("think"));
        data.reasoning = 640;
        let line = text(&data);
        assert!(line.contains("think 640"), "{line}");
    }

    fn painted(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn narrow_header_keeps_warnings_and_context_even_with_huge_names() {
        let theme = Theme::bundled("default");
        let header = HeaderData {
            cwd: format!("/root/{}/project", "非常に長い".repeat(200)),
            model: format!("vendor/{}-omni", "long-model".repeat(100)),
            git: GitStatus {
                in_repo: true,
                branch: Some("feature/".repeat(100)),
                dirty: true,
                detached: false,
            },
            profile: "long-profile".repeat(100),
            tool_mode: "tools:repair".into(),
            used: 58000,
            window: 64000,
            completion: 1200,
            reasoning: 1800,
            cache: Some((1, 100)),
            tok_s: 16.0,
            window_guess: true,
            logged_in: true,
            trust: false,
            ..HeaderData::default()
        };
        for width in 0..=150 {
            let line = header_line(&header, width, &theme);
            assert!(line.width() <= width, "{width}: {}", painted(&line));
            if width >= 40 {
                let text = painted(&line);
                for required in ["untrusted", "repair", "58k/64k?"] {
                    assert!(
                        text.contains(required),
                        "width {width}: missing {required}: {text}"
                    );
                }
            }
        }
    }

    #[test]
    fn chrome_flattens_unsafe_labels_before_measuring_them() {
        let theme = Theme::bundled("default");
        let data = HeaderData {
            cwd: "/tmp/a\nb\t🇧🇷".into(),
            model: "model\x1b[31m-red\nname".into(),
            logged_in: true,
            trust: true,
            ..HeaderData::default()
        };
        let rendered = painted(&header_line(&data, 100, &theme));
        assert!(!rendered.contains(['\n', '\t', '\x1b']));
        assert!(rendered.contains("BR"));
        assert!(rendered.contains("model-red name"));
    }

    #[test]
    fn footer_badges_survive_small_splits_and_are_not_colour_only() {
        let mut theme = Theme::bundled("default");
        theme.no_color = true;
        let footer = FooterData {
            hints: "↑↓ choose · Enter confirm · Esc deny".into(),
            hints_role: Role::Warning,
            status: " WAITING FOR YOU ".into(),
            status_role: Role::Warning,
            status_badge: true,
            ..FooterData::default()
        };
        for width in 0..=100 {
            let line = footer_line(&footer, width, &theme);
            assert!(line.width() <= width, "{width}: {}", painted(&line));
            if width >= 10 {
                assert!(painted(&line).contains("WAITING"));
                assert!(
                    line.spans
                        .iter()
                        .any(|span| span.style.add_modifier.contains(Modifier::REVERSED))
                );
            }
        }
        let short = painted(&footer_line(&footer, 36, &theme));
        assert!(short.contains("Enter confirm"), "{short}");
        let mut footer = footer;
        footer.status_badge = false;
        footer.status = "yolo: no restrictions".into();
        footer.status_role = Role::Error;
        let text = painted(&footer_line(&footer, 16, &theme));
        assert!(text.contains("yolo!"), "{text}");
    }

    #[test]
    fn urgent_notice_survives_a_verbose_permission_mode() {
        let theme = Theme::bundled("default");
        let mut footer = FooterData {
            notice: Some("model offline".into()),
            notice_role: Role::Error,
            status: "accept-edits: edits run, commands ask".into(),
            status_role: Role::Muted,
            ..FooterData::default()
        };
        let text = painted(&footer_line(&footer, 32, &theme));
        assert!(text.contains("model offline"), "{text}");
        assert!(text.contains("accept-edits"), "{text}");
        let text = painted(&footer_line(&footer, 16, &theme));
        assert!(text.contains("model offline"), "{text}");
        footer.status = "yolo: no restrictions".into();
        footer.status_role = Role::Error;
        let text = painted(&footer_line(&footer, 24, &theme));
        assert!(text.contains("model offline"), "{text}");
        assert!(text.contains("yolo!"), "{text}");
    }

    #[test]
    fn picker_highlight_and_active_choice_are_visibly_distinct() {
        let mut theme = Theme::bundled("default");
        theme.no_color = true;
        let mut view = PickerModal::new(
            "model",
            "Choose model",
            vec![
                PickItem::run("model", "current/model", "Selected now"),
                PickItem::run(
                    "model",
                    format!("{}/target", "モデル".repeat(50)),
                    "Available alternative",
                ),
            ],
            "current/model",
        );
        view.selected = 1;
        for width in 0..=120 {
            let rows = picker_lines(&view, width, &theme);
            assert!(rows.iter().all(|line| line.width() <= width));
            if width >= 3 {
                assert!(painted(&rows[0]).starts_with(" * "));
                assert!(painted(&rows[1]).starts_with("›  "));
                assert!(rows[1].style.add_modifier.contains(Modifier::REVERSED));
                assert_eq!(rows[1].width(), width);
            }
        }
    }

    #[test]
    fn model_only_rows_preserve_distinguishing_names_in_splits() {
        let theme = Theme::bundled("default");
        let labels = [
            "local/demo-model-01-long-variant",
            "local/demo-model-02-long-variant",
        ];
        let view = PickerModal::new(
            "model",
            "Models",
            vec![
                PickItem::run(
                    "model",
                    "provider/a-model-id-so-long-that-it-needs-truncation",
                    "",
                ),
                PickItem::run("model", labels[0], ""),
                PickItem::run("model", labels[1], ""),
            ],
            "",
        );
        let lines = picker_lines(&view, 48, &theme);
        for (index, label) in labels.iter().enumerate() {
            assert!(
                painted(&lines[index + 1]).contains(label),
                "{}",
                painted(&lines[index + 1])
            );
            assert!(lines[index + 1].width() <= 48);
        }
    }

    #[test]
    fn long_tool_and_session_labels_do_not_eat_layout() {
        let theme = Theme::bundled("default");
        let tools = ToolsModal {
            items: vec![ToolItem {
                name: "very_long工具_".repeat(100),
                description: "Tool desc".into(),
            }],
            ..ToolsModal::default()
        };
        let sessions = SessionsModal {
            items: vec![SessionItem {
                id: "session".into(),
                preview: "Long title 📁".repeat(100),
                when: "Monday 09:05".into(),
                path: PathBuf::new(),
            }],
            ..SessionsModal::default()
        };
        for width in 0..=80 {
            for lines in [
                tools_lines(&tools, width, &theme),
                sessions_lines(&sessions, width, &theme),
            ] {
                assert!(lines.iter().all(|line| line.width() <= width));
            }
        }
        let tool = painted(&tools_lines(&tools, 70, &theme)[0]);
        assert!(tool.contains("Tool desc"), "{tool}");
        let session = painted(&sessions_lines(&sessions, 70, &theme)[0]);
        assert!(session.contains("Monday 09:05"), "{session}");
    }

    #[test]
    fn review_row_keeps_change_counts_and_choice_visible_in_splits() {
        let theme = Theme::bundled("default");
        let view = HunkReviewModal::new(
            1,
            vec![crate::tools::hunk::HunkView {
                file: format!("src/{}/file.rs", "long/".repeat(50)),
                start_line: 10,
                end_line: 20,
                added: 120,
                removed: 12,
                rationale: "change the implementation".into(),
                text: "".into(),
            }],
        );
        for width in 0..=100 {
            let lines = hunk_review_lines(&view, width, &theme);
            assert!(lines.iter().all(|line| line.width() <= width));
            if width >= 35 {
                let text = painted(&lines[0]);
                assert!(text.contains("accept"), "{text}");
                assert!(text.contains("+120 -12"), "{text}");
                assert!(text.contains("rs"), "{text}");
            }
        }
    }

    #[test]
    fn home_directory_is_abbreviated_without_lowercasing_the_tail() {
        let home = "C:/Users/Me";
        assert_eq!(display_cwd_under("C:/Users/Me", home), "~");
        assert_eq!(display_cwd_under("C:/Users/Me/Repo", home), "~/Repo");
        assert_eq!(display_cwd_under(r"C:\Users\Me\Repo", home), "~/Repo");
        #[cfg(windows)]
        assert_eq!(display_cwd_under("c:/users/me/repo", home), "~/repo");
        assert_eq!(display_cwd_under("C:/Users/Other", home), "C:/Users/Other");
    }
}
