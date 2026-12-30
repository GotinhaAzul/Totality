//! View model for the connection transaction. Classic and Tern consume the
//! same rows. No credentials are exposed by Debug or either projection.
use std::cell::{Cell, RefCell};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::text::Line;
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};

use crate::ui::markdown::wrap_plain;
use crate::ui::theme::{Role, Theme};
use crate::ui::widgets::clip_end;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Home,
    Endpoint,
    Auth,
    Key,
    Testing,
    Models,
    ModelId,
    Review,
    Saving,
    Done,
}
#[derive(Clone)]
pub enum Credential {
    Keep,
    None,
    New(String),
}
#[derive(Clone, Copy)]
pub enum Action {
    Row(usize),
    Accept,
    Back,
}

static NEXT: AtomicU64 = AtomicU64::new(1);
fn nonce() -> u64 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub fn endpoint(raw: &str) -> Result<String, &'static str> {
    let raw = raw.trim();
    if raw.is_empty()
        || raw.len() > 2048
        || raw.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\')
        || crate::sanitize::needs_cleaning(raw)
    {
        return Err("Enter an HTTP or HTTPS endpoint.");
    }
    let raw = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };
    let url = url::Url::parse(&raw).map_err(|_| "Enter an HTTP or HTTPS endpoint.")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("Use an HTTP or HTTPS server URL without credentials, query or fragment.");
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}
pub fn same_destination(a: &str, b: &str) -> bool {
    match (endpoint(a), endpoint(b)) {
        (Ok(a), Ok(b)) => {
            crate::provider::endpoint_urls(&a).api == crate::provider::endpoint_urls(&b).api
        }
        _ => false,
    }
}

#[derive(Clone)]
pub struct ProviderSetup {
    pub page: Page,
    pub generation: u64,
    pub selected: usize,
    pub endpoint: String,
    original: String,
    had_key: bool,
    pub credential: Credential,
    pub model: String,
    pub models: Vec<String>,
    matched: Vec<usize>,
    pub filter: String,
    pub tested: bool,
    pub saved: bool,
    pub note: String,
    draft: String,
    cursor: usize,
    pub pending: Option<tokio::task::AbortHandle>,
    pub(crate) binding: Option<crate::settings::credential_binding::Snapshot>,
    pub too_small: Cell<bool>,
    hits: RefCell<Vec<(Rect, Action)>>,
}

impl fmt::Debug for ProviderSetup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderSetup")
            .field("page", &self.page)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}
impl ProviderSetup {
    pub fn new(raw: &str, had_key: bool) -> Self {
        let original = endpoint(raw).unwrap_or_default();
        Self {
            page: Page::Home,
            generation: nonce(),
            selected: 0,
            endpoint: original.clone(),
            original,
            had_key,
            credential: Credential::Keep,
            model: String::new(),
            models: vec![],
            matched: vec![],
            filter: String::new(),
            tested: false,
            saved: false,
            note: String::new(),
            draft: String::new(),
            cursor: 0,
            pending: None,
            binding: None,
            too_small: Cell::new(false),
            hits: RefCell::default(),
        }
    }
    pub fn goto(&mut self, page: Page, i: usize) {
        if let Some(task) = self.pending.take() {
            task.abort();
        }
        self.page = page;
        self.selected = i;
        self.generation = nonce();
        self.draft.clear();
        self.cursor = 0;
        self.filter.clear();
        self.matched.clear();
        self.note.clear();
        self.hits.borrow_mut().clear();
        if page == Page::Models {
            self.matched.extend(0..self.models.len());
        }
        if page == Page::Endpoint {
            self.draft.clone_from(&self.endpoint);
            self.cursor = self.draft.len();
        }
    }
    pub fn keep_allowed(&self) -> bool {
        same_destination(&self.original, &self.endpoint)
    }
    pub fn can_pick_keep(&self) -> bool {
        self.had_key && self.keep_allowed()
    }
    pub fn label(&self) -> &'static str {
        match self.credential {
            Credential::Keep if self.can_pick_keep() => "Keep existing key (same endpoint)",
            Credential::New(_) => "New key (hidden)",
            Credential::None => "No API key",
            Credential::Keep => "No API key (keep original source)",
        }
    }
    pub fn invalidate(&mut self) {
        self.tested = false;
        self.binding = None;
        self.models.clear();
        self.matched.clear();
        self.model.clear();
    }
    pub fn set_endpoint(&mut self, value: String) {
        if !same_destination(&self.endpoint, &value) {
            self.invalidate();
            self.credential = Credential::None;
        }
        self.endpoint = value;
    }
    pub fn editing(&self) -> bool {
        matches!(self.page, Page::Key | Page::Endpoint | Page::ModelId)
    }
    pub fn insert(&mut self, text: &str) {
        if text.chars().any(char::is_control) || crate::sanitize::needs_cleaning(text) {
            self.note = "Use a single line without control characters.".into();
            return;
        }
        if self.page == Page::Models {
            if self.filter.len().saturating_add(text.len()) <= 256 {
                self.filter.push_str(text);
                self.refilter();
            }
        } else if self.editing() {
            if self.draft.len().saturating_add(text.len()) > 4096 {
                self.note = "Maximum 4096 bytes; nothing was pasted.".into();
                return;
            }
            self.note.clear();
            self.draft.insert_str(self.cursor, text);
            self.cursor += text.len();
        }
    }
    pub fn refilter(&mut self) {
        let filter = self.filter.to_lowercase();
        self.matched = self
            .models
            .iter()
            .enumerate()
            .filter(|(_, id)| id.to_lowercase().contains(&filter))
            .map(|(i, _)| i)
            .collect();
        self.selected = 0;
        self.generation = nonce();
        self.hits.borrow_mut().clear();
    }
    pub fn listed(&self, i: usize) -> Option<&str> {
        self.matched
            .get(i)
            .and_then(|&i| self.models.get(i))
            .map(String::as_str)
    }
    pub fn draft(&self) -> &str {
        &self.draft
    }
    pub fn take_draft(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.draft)
    }
    pub fn edit_key(&mut self, k: &ratatui::crossterm::event::KeyEvent) -> bool {
        use ratatui::crossterm::event::{KeyCode as K, KeyModifiers as M};
        let plain = k.modifiers.is_empty() || k.modifiers == M::SHIFT;
        if self.page == Page::Models {
            match k.code {
                K::Char('u') if k.modifiers == M::CONTROL => {
                    self.filter.clear();
                    self.refilter();
                }
                K::Backspace => {
                    self.filter.pop();
                    self.refilter();
                }
                K::Char(c) if plain => self.insert(c.encode_utf8(&mut [0; 4])),
                _ => return false,
            }
            return true;
        }
        if !self.editing() {
            return false;
        }
        let left = self.draft[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i);
        let right = self.cursor
            + self.draft[self.cursor..]
                .chars()
                .next()
                .map_or(0, char::len_utf8);
        match k.code {
            K::Char('u') if k.modifiers == M::CONTROL => {
                self.draft.clear();
                self.cursor = 0;
            }
            K::Char(c) if plain => self.insert(c.encode_utf8(&mut [0; 4])),
            K::Backspace => {
                self.draft.replace_range(left..self.cursor, "");
                self.cursor = left;
            }
            K::Delete => self.draft.replace_range(self.cursor..right, ""),
            K::Left => self.cursor = left,
            K::Right => self.cursor = right,
            K::Home => self.cursor = 0,
            K::End => self.cursor = self.draft.len(),
            _ => return false,
        }
        true
    }
    pub fn entry(&self) -> String {
        if self.page == Page::Key {
            return if self.draft.is_empty() {
                "[empty]"
            } else {
                "••••••••"
            }
            .into();
        }
        if self.page == Page::Endpoint && self.draft.contains(['@', '?', '#']) {
            return "[URL hidden: remove credentials, query or fragment]".into();
        }
        format!(
            "{}│{}",
            &self.draft[..self.cursor],
            &self.draft[self.cursor..]
        )
    }
    pub fn summary(&self) -> String {
        match self.page {
            Page::Home => "No change takes effect until you connect and save.".into(),
            Page::Endpoint => "Server URL (for example http://localhost:8080/v1)".into(),
            Page::Auth => format!("Choose a credential for {}", self.endpoint),
            Page::Key => format!("New API key for {} · characters stay hidden", self.endpoint),
            Page::Testing => format!("Listing models at {}…", self.endpoint),
            Page::Models => format!(
                "{}/{} models at {} · Filter: {}",
                self.matched.len(),
                self.models.len(),
                self.endpoint,
                if self.filter.is_empty() {
                    "(all)"
                } else {
                    &self.filter
                }
            ),
            Page::ModelId => "No models advertised. Enter the model ID your server expects.".into(),
            Page::Review => {
                let detail = match self.credential {
                    Credential::Keep => "Existing credential source stays unchanged.",
                    Credential::None => "The global saved key will be cleared.",
                    Credential::New(_) => "The new key will be saved in the private global config.",
                };
                let state = if self.models.is_empty() {
                    " (manual ID, unverified)"
                } else {
                    ""
                };
                format!(
                    "Endpoint: {}\nModel: {}{state}\nCredential: {}\n{detail}",
                    self.endpoint,
                    self.model,
                    self.label()
                )
            }
            Page::Saving => "Preparing the connection… Esc cancels before activation.".into(),
            Page::Done => format!("Active model: {}", self.model),
        }
    }
    pub fn row_count(&self) -> usize {
        match self.page {
            Page::Home => 4,
            Page::Auth => {
                if self.can_pick_keep() {
                    3
                } else {
                    2
                }
            }
            Page::Models => self.matched.len(),
            Page::Review => 2,
            _ => 0,
        }
    }
    pub fn row(&self, i: usize) -> String {
        match self.page {
            Page::Home => match i {
                0 => format!(
                    "Endpoint: {}",
                    if self.endpoint.is_empty() {
                        "Not set"
                    } else {
                        &self.endpoint
                    }
                ),
                1 => format!("Credential: {}", self.label()),
                2 if !self.model.is_empty() => format!("Test & choose model: {}", self.model),
                2 => "Test connection & choose model".into(),
                _ => "Review connection…".into(),
            },
            Page::Auth => match i {
                0 => "No API key".into(),
                1 => "Enter a new API key…".into(),
                _ => "Keep current key (same endpoint)".into(),
            },
            Page::Models => self.listed(i).unwrap_or_default().to_owned(),
            Page::Review => if i == 0 {
                "Back to setup"
            } else {
                "Connect and save"
            }
            .into(),
            _ => String::new(),
        }
    }
    pub fn visible(&self, max: usize) -> std::ops::Range<usize> {
        let end = self.row_count();
        let start = self
            .selected
            .saturating_sub(max / 2)
            .min(end.saturating_sub(max));
        start..(start + max).min(end)
    }
    pub fn keys(&self) -> &'static str {
        match self.page {
            Page::Models => "Type to filter · ↑↓ select · Enter choose · Esc back",
            Page::Testing | Page::Saving => "Esc cancel",
            Page::Done => "Enter / Esc: back to Settings",
            _ if self.editing() => "Type or paste · Ctrl+U clear · Enter accept · Esc back",
            _ => "↑↓ select · Enter choose · Esc back",
        }
    }
    #[cfg(unix)]
    pub fn id(&self, i: usize) -> String {
        format!("provider.{}.{}", self.generation, i)
    }
    pub fn hit(&self, x: u16, y: u16) -> Option<Action> {
        self.hits
            .borrow()
            .iter()
            .find(|(r, _)| r.contains(Position::new(x, y)))
            .map(|(_, a)| *a)
    }
}
pub fn render(frame: &mut Frame, v: &ProviderSetup, area: Rect, theme: &Theme) {
    v.hits.borrow_mut().clear();
    let w = area.width.saturating_sub(2).min(100);
    let h = area.height.min(17);
    v.too_small.set(w < 32 || h < 8);
    if v.too_small.get() {
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new("Resize to use provider setup · Esc back"),
            area,
        );
        return;
    }
    let rect = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .title(" Provider setup ")
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(theme.style(Role::Accent));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let width = usize::from(inner.width);
    let height = usize::from(inner.height);
    let mut lines: Vec<Line<'static>> = v
        .summary()
        .lines()
        .flat_map(|l| wrap_plain(l, width))
        .take(height.saturating_sub(4).clamp(1, 4))
        .map(|l| Line::styled(l, theme.style(Role::Fg)))
        .collect();
    if v.editing() {
        lines.push(Line::styled(
            clip_end(&v.entry(), width),
            theme.style(Role::Accent),
        ));
    }
    let notes = if v.note.is_empty() {
        Vec::new()
    } else {
        wrap_plain(&v.note, width)
    };
    let n = notes.len().min(height.saturating_sub(lines.len() + 2));
    let max = height.saturating_sub(lines.len() + n + 1).max(1);
    for i in v.visible(max) {
        let active = i == v.selected;
        let style = if active {
            theme.bold(Role::Accent)
        } else {
            theme.style(Role::Fg)
        };
        v.hits.borrow_mut().push((
            Rect::new(inner.x, inner.y + lines.len() as u16, inner.width, 1),
            Action::Row(i),
        ));
        lines.push(Line::styled(
            clip_end(
                &format!("{}{}", if active { "› " } else { "  " }, v.row(i)),
                width,
            ),
            style,
        ));
    }
    let note_role = if v.page == Page::Done && v.saved {
        Role::Success
    } else {
        Role::Warning
    };
    lines.extend(
        notes
            .into_iter()
            .take(n)
            .map(|l| Line::styled(l, theme.style(note_role))),
    );
    if lines.len() < height {
        let y = inner.y + lines.len() as u16;
        let label = if v.editing() {
            "[Accept] [Back]"
        } else {
            "[Back]"
        };
        if v.editing() {
            v.hits
                .borrow_mut()
                .push((Rect::new(inner.x, y, 8, 1), Action::Accept));
        }
        v.hits.borrow_mut().push((
            Rect::new(inner.x + if v.editing() { 9 } else { 0 }, y, 6, 1),
            Action::Back,
        ));
        lines.push(Line::styled(
            clip_end(&format!("{label}  {}", v.keys()), width),
            theme.style(Role::Muted),
        ));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guarded_endpoints_invalidate_proofs_and_credentials() {
        assert_eq!(
            endpoint("LOCALHOST:1234/v1/").unwrap(),
            "http://localhost:1234/v1"
        );
        for bad in [
            "file:///a",
            "https://user:key@example.invalid",
            "https://example.invalid/#key",
            "http://example.invalid/?x=key",
            "http://bad\\host/",
            "a\nb",
        ] {
            assert!(endpoint(bad).is_err());
        }
        let mut v = ProviderSetup::new("http://localhost:1234/v1", true);
        v.tested = true;
        v.set_endpoint("http://localhost:1234".into());
        assert!(v.tested && v.can_pick_keep());
        v.set_endpoint("http://localhost:4321".into());
        assert!(!v.tested && !v.can_pick_keep() && matches!(v.credential, Credential::None));
    }

    #[test]
    fn stale_rows_and_secret_projections() {
        let mut v = ProviderSetup::new("http://localhost:1234", false);
        v.goto(Page::Key, 0);
        let key = "disposable-hidden-fixture";
        v.insert(key);
        for visible in [v.entry(), v.summary(), format!("{v:?}")] {
            assert!(!visible.contains(key));
        }
        v.credential = Credential::New(v.take_draft());
        v.models = vec!["alpha".into(), "βeta".into()];
        v.goto(Page::Models, 0);
        let before = v.generation;
        v.insert("β");
        assert_eq!(v.row_count(), 1);
        assert_eq!(v.listed(0), Some("βeta"));
        assert_ne!(v.generation, before);
        v.goto(Page::Review, 0);
        assert!(!v.summary().contains(key));
        assert_eq!(v.row(0), "Back to setup");
    }

    #[test]
    fn retained_effective_key_never_moves_to_global_settings() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("config.toml");
        std::fs::write(
            &file,
            "[model]\nendpoint = 'http://localhost:1234'\n[ui]\nbell = true\n",
        )
        .unwrap();
        let cfg = crate::config::ModelConfig {
            endpoint: "http://localhost:1234".into(),
            model: "b".into(),
            api_key: "private-source-only".into(),
            ..Default::default()
        };
        cfg.save_connection_fields(&file, false).unwrap();
        let s = std::fs::read_to_string(&file).unwrap();
        assert!(!s.contains("private-source-only"));
        assert!(!s.contains("api_key"));
        let value = s.parse::<toml::Value>().unwrap();
        assert_eq!(value["model"]["model"].as_str(), Some("b"));
        assert_eq!(value["ui"]["bell"].as_bool(), Some(true));
    }
}
