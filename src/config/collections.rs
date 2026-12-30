//! Transactional forms for individual definitions in the global source file.
//! Never persist the merged configuration or call a runtime to preview a change.
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    collections::BTreeMap,
    fmt,
    io::{ErrorKind, Read, Write},
    path::Path,
    sync::Arc,
};
use toml::Value;
use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, TableLike, Value as EditValue};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Group {
    Profile,
    Model,
    Mcp,
    Hook,
    Rule,
    Verify,
}
use Group::*;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Format {
    Name,
    Text,
    Mask,
    Lines,
    Argv,
    Integer,
    Positive,
    Sampler(&'static str),
    Choice(&'static [&'static str]),
}
use Format::*;
pub(crate) type Field = (&'static str, Format);
// Refuse an unreviewably large change instead of truncating meaningful differences.
const MAX_REVIEW_LINES: usize = 1024;
const BOOL: Format = Choice(&["true", "false"]);
impl Group {
    pub const ALL: [Self; 6] = [Profile, Model, Mcp, Hook, Rule, Verify];
    pub fn label(self) -> &'static str {
        match self {
            Profile => "Agent profiles",
            Model => "Model profiles",
            Mcp => "MCP servers",
            Hook => "Lifecycle hooks",
            Rule => "Permission rules",
            Verify => "Verification steps",
        }
    }
    pub fn note(self) -> &'static str {
        match self {
            Profile => {
                "Global definitions only. Profile directories and trusted projects may override them."
            }
            Model => "Global sampler and tool settings. Structured request bodies are preserved.",
            Mcp => {
                "Saved servers: limits or disable only. Transport and credentials are never rebound here."
            }
            Hook => {
                "Saved hook definitions. Programs may run on future events, never in this editor."
            }
            Rule => {
                "Global rules in order. Author Ask/Deny only; removing or narrowing a rule can broaden access."
            }
            Verify => {
                "Configured steps. No command is executed here; detected and project steps are not edited."
            }
        }
    }
    fn path(self) -> &'static [&'static str] {
        match self {
            Profile => &["profile"],
            Model => &["model_profile"],
            Mcp => &["mcp"],
            Hook => &["hooks"],
            Rule => &["permissions", "rules"],
            Verify => &["verify", "steps"],
        }
    }
    pub fn named(self) -> bool {
        self.path().len() == 1
    }
    pub fn fields(self) -> &'static [Field] {
        match self {
            Profile => &[
                ("description", Text),
                ("packs", Lines),
                ("tools", Lines),
                ("model_profile", Name),
            ],
            Model => &[
                ("match", Lines),
                ("context_window", Positive),
                ("strip_reasoning", BOOL),
                ("reasoning_field", Name),
                ("tool_mode", Choice(&["auto", "native", "repair"])),
                ("parallel_tool_calls", BOOL),
                ("tool_choice", Choice(&["auto", "none", "required"])),
                ("one_call", BOOL),
                ("edit_mode", Choice(&["text", "hash"])),
                ("short_tool_schemas", Choice(&["auto", "short", "full"])),
                ("stop", Lines),
                ("temperature", Sampler("model.temperature")),
                ("top_p", Sampler("model.top_p")),
                ("top_k", Sampler("model.top_k")),
                ("min_p", Sampler("model.min_p")),
                ("repeat_penalty", Sampler("model.repeat_penalty")),
                ("dry_multiplier", Sampler("model.dry_multiplier")),
                ("dry_base", Sampler("model.dry_base")),
                ("xtc_probability", Sampler("model.xtc_probability")),
                ("seed", Integer),
                ("vision", BOOL),
                ("thinking", Choice(&["auto", "on", "off"])),
                ("thinking_breaks_tools", BOOL),
            ],
            // Inherited project secrets may be bound to this transport even if the
            // global entry contains no headers. A generic endpoint editor is unsafe.
            Mcp => &[
                ("enabled", Choice(&["false"])),
                ("startup_timeout_secs", Positive),
                ("timeout_secs", Positive),
                ("instructions", Choice(&["false"])),
            ],
            Hook => &[
                (
                    "event",
                    Choice(&[
                        "session_start",
                        "user_prompt",
                        "pre_tool",
                        "post_tool",
                        "pre_compact",
                        "stop",
                    ]),
                ),
                ("command", Argv),
                ("timeout_secs", Integer),
                ("on_error", Choice(&["block", "warn"])),
            ],
            Rule => &[
                ("id", Name),
                ("action", Choice(&["ask", "deny"])),
                ("tool", Text),
                ("path", Text),
                ("command", Mask),
                ("network", BOOL),
            ],
            Verify => &[
                ("name", Name),
                ("command", Argv),
                ("timeout_secs", Positive),
            ],
        }
    }
    pub fn field(self, k: &str) -> Result<Field> {
        self.fields()
            .iter()
            .copied()
            .find(|(f, _)| *f == k)
            .context("Unknown form field.")
    }
    pub fn valid_name(self, n: &str) -> bool {
        if !identifier(n) || (matches!(self, Hook | Mcp) && n.contains('.')) {
            return false;
        }
        !(self == Hook && matches!(n, "timeout_secs" | "max_output_bytes"))
    }
    pub fn may_clear(self, k: &str) -> bool {
        self != Mcp || !matches!(k, "enabled" | "instructions")
    }
}
fn identifier(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && !s.starts_with('.')
        && !s.ends_with('.')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}
impl Format {
    pub fn hidden(self) -> bool {
        matches!(self, Argv | Mask)
    }
    pub fn hint(self) -> &'static str {
        match self {
            Argv => {
                "Masked. One argument per line, executable first. Shift+Enter inserts a newline."
            }
            Mask => "Masked replacement. Blank never removes a value; use Clear override.",
            Lines => "One item per line. Empty sets []; Clear override removes the key.",
            Name => "Use letters, numbers, _, - or internal dots.",
            Integer => "Enter a whole number.",
            Positive => "Enter a positive whole number.",
            Sampler(_) => "Enter a numeric sampler value.",
            _ => "Set a draft value. Nothing is written until review.",
        }
    }
    fn parse(self, s: &str) -> Result<EditValue> {
        // An explicit [] override is different from removing the key:
        // inherited tool packs, for example, would otherwise reappear.
        if matches!(self, Lines) && s.is_empty() {
            return Ok(EditValue::Array(Array::new()));
        }
        ensure!(
            !s.trim().is_empty(),
            "Blank does not remove a field. Use Clear override."
        );
        ensure!(
            s.len() <= 16 * 1024 && !s.chars().any(|c| c.is_control() && c != '\n'),
            "Input is too large or contains control characters."
        );
        Ok(match self {
            Name => {
                ensure!(
                    identifier(s),
                    "Use 1–80 letters, numbers, _, - or internal dots."
                );
                s.into()
            }
            Text | Mask => {
                ensure!(!s.contains('\n'), "Use a single line.");
                s.into()
            }
            Lines | Argv => {
                let lines = s.split('\n').collect::<Vec<_>>();
                ensure!(lines.len() <= 128, "At most 128 items.");
                if matches!(self, Argv) {
                    ensure!(!lines[0].trim().is_empty(), "Executable required.");
                }
                EditValue::Array(lines.into_iter().collect::<Array>())
            }
            Integer | Positive => {
                let n = s
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| anyhow!("Enter a whole number."))?;
                if matches!(self, Positive) {
                    ensure!(n > 0, "Value must be positive.");
                }
                n.into()
            }
            Sampler(k) => {
                let set = crate::settings::find(k).context("Unknown sampler.")?;
                let value = crate::settings::parse(set, s, &super::Config::default())
                    .map_err(|_| anyhow!("Invalid sampler value."))?;
                match value {
                    Some(Value::Float(n)) if n.is_finite() => n.into(),
                    Some(Value::Integer(n)) => n.into(),
                    _ => bail!("Enter a finite number."),
                }
            }
            Choice(opts) => {
                ensure!(opts.contains(&s), "Not an available choice.");
                match s {
                    "true" => true.into(),
                    "false" => false.into(),
                    _ => s.into(),
                }
            }
        })
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    Key(String),
    Index(usize),
}
impl Entry {
    pub fn label(&self) -> String {
        match self {
            Self::Key(s) if identifier(s) => s.clone(),
            Self::Key(_) => "(custom name)".into(),
            Self::Index(i) => format!("Entry {}", i + 1),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Snapshot {
    source: Arc<str>,
    parsed: Arc<Value>,
    exists: bool,
}
impl fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Snapshot(<private>)")
    }
}
impl Snapshot {
    fn parse(raw: String, exists: bool) -> Result<Self> {
        let parsed = toml::from_str(&raw)
            .map_err(|_| anyhow!("Invalid global TOML. Nothing was changed."))?;
        Ok(Self {
            source: raw.into(),
            parsed: Arc::new(parsed),
            exists,
        })
    }
    pub fn read(path: &Path) -> Result<Self> {
        let m = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return Self::parse(String::new(), false),
            Err(_) => bail!("Cannot inspect global configuration."),
        };
        ensure!(
            m.file_type().is_file(),
            "Global source must be a regular file, not a link or device."
        );
        let mut op = std::fs::OpenOptions::new();
        op.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            op.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        }
        let file = op.open(path).context("Cannot open global config.")?;
        ensure!(
            file.metadata()?.is_file(),
            "Global source is not a regular file."
        );
        let mut raw = String::new();
        file.take(1_048_577)
            .read_to_string(&mut raw)
            .map_err(|_| anyhow!("Cannot read global config as UTF-8."))?;
        ensure!(
            raw.len() <= 1_048_576,
            "Global config exceeds the 1 MiB editor limit."
        );
        Self::parse(raw, true)
    }
    fn group(&self, g: Group) -> Result<Option<&Value>> {
        let mut v = self.parsed.as_ref();
        for &k in g.path() {
            let Some(n) = v.as_table().context("Invalid collection path.")?.get(k) else {
                return Ok(None);
            };
            v = n;
        }
        Ok(Some(v))
    }
    pub fn entries(&self, g: Group) -> Result<Vec<Entry>> {
        let Some(v) = self.group(g)? else {
            return Ok(vec![]);
        };
        if g.named() {
            Ok(v.as_table()
                .context("Expected a table of definitions.")?
                .iter()
                .filter(|(k, v)| {
                    v.is_table()
                        && !(g == Hook && matches!(k.as_str(), "timeout_secs" | "max_output_bytes"))
                })
                .map(|(k, _)| Entry::Key(k.clone()))
                .collect())
        } else {
            let a = v.as_array().context("Expected a list of definitions.")?;
            ensure!(a.iter().all(Value::is_table), "Invalid list entry.");
            Ok((0..a.len()).map(Entry::Index).collect())
        }
    }
    fn current(&self, g: Group, e: &Entry) -> Option<&toml::Table> {
        let v = self.group(g).ok()??;
        match e {
            Entry::Key(k) => v.get(k),
            Entry::Index(i) => v.get(*i),
        }?
        .as_table()
    }
    pub fn label(&self, g: Group, e: &Entry) -> String {
        if let Entry::Index(i) = e
            && let Some(v) = self.current(g, e)
        {
            let name = v
                .get(if g == Rule { "id" } else { "name" })
                .and_then(Value::as_str)
                .filter(|s| identifier(s));
            let act = v
                .get("action")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "allow" | "deny" | "ask"));
            return std::iter::once(format!("#{}", i + 1))
                .chain(name.map(str::to_owned))
                .chain(act.map(str::to_owned))
                .collect::<Vec<_>>()
                .join(" · ");
        }
        e.label()
    }
    pub fn prepare(&self, d: &Draft, rm: bool) -> Result<String> {
        d.check(self, rm)?;
        ensure!(
            d.review(self, rm).len() <= MAX_REVIEW_LINES,
            "This change is too large to review safely. Save a smaller change."
        );
        let mut doc = self
            .source
            .parse::<DocumentMut>()
            .map_err(|_| anyhow!("Invalid source document."))?;
        d.patch(&mut doc, rm)?;
        let next = doc.to_string();
        ensure!(
            next.len() <= 1_048_576,
            "Edit would exceed the 1 MiB config editor limit."
        );
        ensure!(next != self.source.as_ref(), "No changes to save.");
        let mut raw: Value =
            toml::from_str(&next).map_err(|_| anyhow!("Invalid candidate configuration."))?;
        // Same in-memory migration used when loading an existing v0.8
        // configuration. Preserve the original spelling/comments on disk.
        super::migrate_budgets(&mut raw, Path::new("global configuration preview"));
        let mut base = Value::try_from(super::Config::builtin())?;
        super::deep_merge(&mut base, raw);
        let cfg: super::Config = base.try_into().map_err(|_| {
            anyhow!("Check required fields and types: entry does not match the config schema.")
        })?;
        cfg.validate().map_err(|_| {
            anyhow!("Configuration is invalid. Check arguments, timeouts and rule matchers.")
        })?;
        if d.group == Verify && !rm {
            let idx = match &d.entry {
                Some(Entry::Index(i)) => *i,
                _ => cfg.verify.steps.len().saturating_sub(1),
            };
            let step = cfg.verify.steps.get(idx).context("Missing verify step.")?;
            ensure!(
                !step.name.trim().is_empty()
                    && step.command.first().is_some_and(|s| !s.trim().is_empty()),
                "A name and executable are required."
            );
        }
        Ok(next)
    }
    pub fn save(&self, path: &Path, d: &Draft, rm: bool) -> Result<Self> {
        let next = self.prepare(d, rm)?;
        let _lock = super::config_edit_lock(path)?;
        let now = Self::read(path)?;
        ensure!(
            self.exists == now.exists && self.source == now.source,
            "Global config changed. Nothing saved; reload the file and retry."
        );
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut tmp = tempfile::NamedTempFile::new_in(parent)
            .context("Cannot create private transaction.")?;
        crate::platform::fs::set_private_file(tmp.path())?;
        tmp.write_all(next.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)
            .map_err(|_| anyhow!("Cannot replace global configuration."))?;
        Self::parse(next, true)
    }
}
#[derive(Clone)]
pub(crate) struct Draft {
    pub group: Group,
    pub entry: Option<Entry>,
    pub name: String,
    changes: BTreeMap<&'static str, Option<EditValue>>,
}
impl fmt::Debug for Draft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Draft").field(&self.group).finish()
    }
}
impl Draft {
    pub fn new(group: Group, entry: Option<Entry>) -> Self {
        Self {
            group,
            entry,
            name: String::new(),
            changes: BTreeMap::new(),
        }
    }
    pub fn change(&mut self, key: &str, raw: Option<&str>) -> Result<()> {
        let (k, kind) = self.group.field(key)?;
        ensure!(
            raw.is_some() || self.group.may_clear(k),
            "Removing this value could enable it. This editor can only disable it."
        );
        self.changes
            .insert(k, raw.map(|s| kind.parse(s)).transpose()?);
        Ok(())
    }
    pub fn title(&self, s: &Snapshot) -> String {
        self.entry
            .as_ref()
            .map(|e| s.label(self.group, e))
            .unwrap_or_else(|| {
                if self.name.is_empty() {
                    "New entry".into()
                } else {
                    self.name.clone()
                }
            })
    }
    fn old<'a>(&self, s: &'a Snapshot, key: &str) -> Option<&'a Value> {
        s.current(self.group, self.entry.as_ref()?)?.get(key)
    }
    fn value(&self, s: &Snapshot, key: &str) -> Option<Value> {
        self.changes
            .get(key)
            .map(|v| v.as_ref().map(as_toml))
            .unwrap_or_else(|| self.old(s, key).cloned())
    }
    pub fn shown(&self, s: &Snapshot, k: &str) -> String {
        self.value(s, k)
            .as_ref()
            .map(|v| {
                present(
                    v,
                    self.group.field(k).map(|(_, f)| f.hidden()).unwrap_or(true),
                )
            })
            .unwrap_or_else(|| "Not set".into())
    }
    pub fn text(&self, s: &Snapshot, k: &str) -> String {
        if self.group.field(k).map(|(_, f)| f.hidden()).unwrap_or(true) {
            return String::new();
        }
        self.value(s, k)
            .map(|v| match v {
                Value::String(s) => s,
                Value::Array(a) => a
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n"),
                v => v.to_string(),
            })
            .unwrap_or_default()
    }
    pub fn review(&self, s: &Snapshot, rm: bool) -> Vec<String> {
        if rm {
            return vec![format!(
                "Remove the entire global entry {}, including hidden fields. Other layers are unchanged.",
                self.title(s)
            )];
        }
        let mut rows = vec![];
        for &k in self.changes.keys() {
            let old = self.old(s, k);
            let new = self.value(s, k);
            if old == new.as_ref() {
                continue;
            }
            let hidden = self.group.field(k).map(|(_, f)| f.hidden()).unwrap_or(true);
            if hidden {
                let before = old
                    .map(|v| present(v, true))
                    .unwrap_or_else(|| "Not set".into());
                rows.push(format!(
                    "{k} (private change): {before} → {}",
                    self.shown(s, k)
                ));
            } else if old.is_some_and(Value::is_array) || new.as_ref().is_some_and(Value::is_array)
            {
                let a = old
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let b = new
                    .as_ref()
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                // At equal lengths, the item-level swap below is the entire
                // useful change. Keep presence (missing vs []) visible.
                if old.is_none() || new.is_none() || a.len() != b.len() {
                    rows.push(format!(
                        "{k}: {} → {}",
                        old.map(|_| item_count(a.len()))
                            .unwrap_or_else(|| "Not set".into()),
                        new.as_ref()
                            .map(|_| item_count(b.len()))
                            .unwrap_or_else(|| "Not set".into())
                    ));
                }
                for i in 0..a.len().max(b.len()) {
                    if a.get(i) != b.get(i) {
                        review_pair(&mut rows, &format!("{k}[{}]", i + 1), a.get(i), b.get(i));
                    }
                    if rows.len() > MAX_REVIEW_LINES {
                        break;
                    }
                }
            } else {
                review_pair(&mut rows, k, old, new.as_ref());
            }
            if rows.len() > MAX_REVIEW_LINES {
                break;
            }
        }
        rows
    }
    fn check(&self, s: &Snapshot, rm: bool) -> Result<()> {
        let g = self.group;
        if let Some(e) = &self.entry {
            ensure!(s.current(g, e).is_some(), "Entry not found.");
            if let Entry::Key(k) = e {
                ensure!(g.valid_name(k), "Unsupported entry name; nothing changed.");
            }
        } else {
            ensure!(
                !rm && g != Mcp,
                "New MCP transports cannot be authored here."
            );
            if g.named() {
                ensure!(g.valid_name(&self.name), "Invalid or reserved entry name.");
                ensure!(
                    s.group(g)?.is_none_or(|v| v.get(&self.name).is_none()),
                    "Name already exists."
                );
            }
        }
        ensure!(
            !(g == Mcp && rm),
            "Removing a saved server could expose an inherited transport. Disable it instead."
        );
        if !rm {
            ensure!(
                self.changes
                    .keys()
                    .any(|k| self.old(s, k) != self.value(s, k).as_ref()),
                "Change a field before review."
            );
            if g == Rule {
                ensure!(
                    self.value(s, "action")
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .is_some_and(|a| matches!(a.as_str(), "ask" | "deny")),
                    "Choose Ask or Deny: this editor cannot create or widen an Allow grant."
                );
            }
        }
        Ok(())
    }
    fn fields_to(&self, table: &mut dyn TableLike) {
        for (&k, v) in &self.changes {
            match v {
                Some(v) => {
                    if let Some(entry) = table.get_mut(k).and_then(Item::as_value_mut) {
                        let mut next = v.clone();
                        *next.decor_mut() = entry.decor().clone();
                        *entry = next;
                    } else {
                        table.insert(k, Item::Value(v.clone()));
                    }
                }
                None => {
                    table.remove(k);
                }
            }
        }
    }
    fn patch(&self, doc: &mut DocumentMut, rm: bool) -> Result<()> {
        let path = self.group.path();
        if !doc.contains_key(path[0]) {
            let mut t = Table::new();
            t.set_implicit(true);
            doc[path[0]] = Item::Table(t);
        }
        let parent = doc
            .get_mut(path[0])
            .and_then(Item::as_table_like_mut)
            .context("Unsupported collection shape.")?;
        if self.group.named() {
            let key = match &self.entry {
                Some(Entry::Key(k)) => k,
                None => &self.name,
                _ => bail!("Invalid key."),
            };
            if rm {
                parent.remove(key);
            } else if self.entry.is_some() {
                self.fields_to(
                    parent
                        .get_mut(key)
                        .and_then(Item::as_table_like_mut)
                        .context("Invalid entry shape.")?,
                );
            } else {
                let mut t = Table::new();
                self.fields_to(&mut t);
                parent.insert(key, Item::Table(t));
            }
        } else {
            if !parent.contains_key(path[1]) {
                parent.insert(path[1], Item::ArrayOfTables(ArrayOfTables::new()));
            }
            let a = parent.get_mut(path[1]).context("Missing collection.")?;
            let i = match &self.entry {
                Some(Entry::Index(i)) => Some(*i),
                None => None,
                _ => bail!("Invalid entry."),
            };
            if let Some(list) = a.as_array_of_tables_mut() {
                match (i, rm) {
                    (Some(i), true) => {
                        ensure!(i < list.len(), "Entry moved.");
                        list.remove(i);
                    }
                    (Some(i), false) => self.fields_to(list.get_mut(i).context("Entry moved.")?),
                    (None, false) => {
                        let mut t = Table::new();
                        self.fields_to(&mut t);
                        list.push(t);
                    }
                    _ => bail!("Invalid deletion."),
                }
            } else if let Some(list) = a.as_array_mut() {
                match (i, rm) {
                    (Some(i), true) => {
                        ensure!(i < list.len(), "Entry moved.");
                        list.remove(i);
                    }
                    (Some(i), false) => self.fields_to(
                        list.get_mut(i)
                            .and_then(EditValue::as_inline_table_mut)
                            .context("Invalid entry shape.")?,
                    ),
                    (None, false) => {
                        let mut t = toml_edit::InlineTable::new();
                        self.fields_to(&mut t);
                        list.push(EditValue::InlineTable(t));
                    }
                    _ => bail!("Invalid deletion."),
                }
            } else {
                bail!("Expected an ordered list of definitions.");
            }
        }
        Ok(())
    }
}
fn as_toml(v: &EditValue) -> Value {
    match v {
        EditValue::String(x) => x.value().clone().into(),
        EditValue::Integer(x) => (*x.value()).into(),
        EditValue::Boolean(x) => (*x.value()).into(),
        EditValue::Float(x) => (*x.value()).into(),
        EditValue::Array(a) => Value::Array(a.iter().map(as_toml).collect()),
        _ => unreachable!("only forms create changes"),
    }
}
fn item_count(n: usize) -> String {
    format!("{n} item{}", if n == 1 { "" } else { "s" })
}
/// Use escaped characters for untrusted controls, and show every nonsecret
/// difference (including equal-length tool swaps and arbitrarily late edits).
/// Long common prefixes/suffixes are summarized by lengths; actual differing
/// characters are split into terminal-sized rows, never silently clipped.
fn review_pair(rows: &mut Vec<String>, field: &str, old: Option<&Value>, new: Option<&Value>) {
    let repr = |v: Option<&Value>| match v {
        None => "Not set".into(),
        Some(Value::String(s)) => format!("“{}”", s.escape_debug()),
        Some(v) => v.to_string(),
    };
    let a = repr(old);
    let b = repr(new);
    if a.chars().count() + b.chars().count() + field.len() <= 68 {
        rows.push(format!("{field}: {a} → {b}"));
        return;
    }
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    rows.push(format!(
        "{field}: at character {} ({} removed, {} added)",
        prefix + 1,
        a.len() - prefix - suffix,
        b.len() - prefix - suffix
    ));
    for (mark, v) in [("−", &a), ("+", &b)] {
        for chunk in v[prefix..v.len() - suffix].chunks(32) {
            rows.push(format!("{mark} {}", chunk.iter().collect::<String>()));
            if rows.len() > MAX_REVIEW_LINES {
                return;
            }
        }
    }
}
fn present(v: &Value, hidden: bool) -> String {
    if hidden {
        return v.as_array().map_or_else(
            || "Set (hidden)".into(),
            |a| format!("{} argument(s), hidden", a.len()),
        );
    }
    let s = match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => {
            let names = a
                .iter()
                .take(3)
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            if a.len() > 3 {
                format!("{names} … (+{})", a.len() - 3)
            } else {
                format!("[{names}]")
            }
        }
        v => v.to_string(),
    };
    let escaped = s.escape_debug().to_string();
    let display = crate::sanitize::display(&escaped);
    let mut chars = display.chars();
    let mut compact = chars.by_ref().take(80).collect::<String>();
    if chars.next().is_some() {
        compact.push('…');
    }
    compact
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;
    fn start(contents: &str) -> (tempfile::TempDir, std::path::PathBuf, Snapshot) {
        let dir = tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(&file, contents).unwrap();
        let s = Snapshot::read(&file).unwrap();
        (dir, file, s)
    }
    fn named(g: Group, n: &str) -> Draft {
        let mut d = Draft::new(g, None);
        d.name = n.into();
        d
    }

    #[test]
    fn preview_preserves_global_comments_unknown_fields_and_modes_without_runtime_edits() {
        let (_dir, file, s) = start(
            "# header\n[ui]\nbell = false # preserved\n[profile.lab]\ntools = ['read'] # tools\ndescription = 'before' # original comment\n",
        );
        let old = std::fs::read(&file).unwrap();
        let mut d = Draft::new(Profile, Some(Entry::Key("lab".into())));
        d.change("description", Some("after")).unwrap();
        let preview = s.prepare(&d, false).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), old);
        let saved = s.save(&file, &d, false).unwrap();
        assert_eq!(saved.source.as_ref(), preview);
        for original in [
            "# header",
            "bell = false # preserved",
            "tools = ['read'] # tools",
            "# original comment",
        ] {
            assert!(preview.contains(original));
        }
        let cfg = super::super::Config::load(&file, None).unwrap();
        assert_eq!(cfg.profiles["lab"].description.as_deref(), Some("after"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn typed_definitions_round_trip_through_the_actual_loader_and_preserve_order() {
        let (_dir, file, mut s) =
            start("[permissions]\nrules=[{tool='write',id='first',action='ask'}]\n");
        let mut m = named(Model, "tiny");
        m.change("match", Some("tiny\nlocal-tiny")).unwrap();
        m.change("temperature", Some("0.5")).unwrap();
        m.change("tool_mode", Some("repair")).unwrap();
        s = s.save(&file, &m, false).unwrap();
        let mut h = named(Hook, "audit");
        h.change("event", Some("pre_tool")).unwrap();
        h.change("command", Some("echo\nliteral arg with spaces"))
            .unwrap();
        s = s.save(&file, &h, false).unwrap();
        let mut r = Draft::new(Rule, None);
        r.change("action", Some("deny")).unwrap();
        r.change("path", Some("private/**")).unwrap();
        s = s.save(&file, &r, false).unwrap();
        let mut v = Draft::new(Verify, None);
        v.change("name", Some("lint")).unwrap();
        v.change("command", Some("tool\n--flag=no split")).unwrap();
        s = s.save(&file, &v, false).unwrap();
        let cfg = super::super::Config::load(&file, None).unwrap();
        assert_eq!(cfg.permissions.rules.len(), 2);
        assert_eq!(cfg.permissions.rules[0].id.as_deref(), Some("first"));
        assert_eq!(cfg.permissions.rules[1].path.as_deref(), Some("private/**"));
        assert_eq!(cfg.verify.steps[0].command, ["tool", "--flag=no split"]);
        assert_eq!(
            cfg.hooks.entries["audit"].command,
            ["echo", "literal arg with spaces"]
        );
        assert_eq!(cfg.model_profiles["tiny"].temperature, Some(0.5));
        let remove = Draft::new(Rule, Some(Entry::Index(1)));
        s.save(&file, &remove, true).unwrap();
        assert_eq!(
            super::super::Config::load(&file, None)
                .unwrap()
                .permissions
                .rules
                .len(),
            1
        );
    }

    #[test]
    fn reject_invalid_matchers_incomplete_entries_and_unsafe_transitions_without_writes() {
        let (_dir, file, s) = start(
            "[mcp.safe]\nurl='http://localhost:1234'\nenabled=false\nheaders={Authorization='private-marker'}\n",
        );
        let original = std::fs::read(&file).unwrap();
        let mut r = Draft::new(Rule, None);
        assert!(r.change("action", Some("allow")).is_err());
        r.change("action", Some("deny")).unwrap();
        assert!(s.prepare(&r, false).is_err());
        r.change("command", Some("[invalid-private-marker"))
            .unwrap();
        let err = s.save(&file, &r, false).unwrap_err();
        assert!(!format!("{err:#}").contains("private-marker"));
        let m = Draft::new(Mcp, Some(Entry::Key("safe".into())));
        for k in ["url", "headers", "env", "command", "args", "cwd"] {
            assert!(m.clone().change(k, Some("new")).is_err());
        }
        let mut m = m;
        assert!(m.change("enabled", None).is_err());
        assert!(m.change("enabled", Some("true")).is_err());
        assert!(s.prepare(&m, true).is_err());
        let mut bad = named(Hook, "timeout_secs");
        bad.change("event", Some("stop")).unwrap();
        assert!(s.prepare(&bad, false).is_err());
        let mut v = Draft::new(Verify, None);
        v.change("name", Some("lint")).unwrap();
        assert!(s.prepare(&v, false).is_err());
        let mut p = named(Profile, "bad/path");
        p.change("description", Some("text")).unwrap();
        assert!(s.prepare(&p, false).is_err());
        assert_eq!(std::fs::read(file).unwrap(), original);
    }
    #[test]
    fn cooperative_lock_refuses_immediately_and_stale_drafts_cannot_overwrite_other_writers() {
        use std::{sync::mpsc, thread, time::Duration};
        let (_dir, file, s) = start("# byte-for-byte original\n");
        let mut a = named(Profile, "A");
        a.change("description", Some("draft")).unwrap();
        let lock = super::super::config_edit_lock(&file).unwrap();
        let (tx, rx) = mpsc::channel();
        let (f, s1, a1) = (file.clone(), s.clone(), a.clone());
        let worker = thread::spawn(move || {
            let collection_busy = s1.save(&f, &a1, false).is_err();
            let scalar_busy =
                super::super::Config::save_key(&f, "ui.bell", Some(false.into()), false).is_err();
            tx.send((collection_busy, scalar_busy)).unwrap();
        });
        let immediate = rx.recv_timeout(Duration::from_secs(2));
        drop(lock);
        worker.join().unwrap();
        assert_eq!(immediate.unwrap(), (true, true));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), s.source.as_ref());
        let mut b = named(Profile, "B");
        b.change("description", Some("concurrent")).unwrap();
        let winning = s.save(&file, &b, false).unwrap();
        assert!(s.save(&file, &a, false).is_err());
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            winning.source.as_ref()
        );
    }

    #[test]
    fn capture_only_global_and_do_not_echo_stored_or_new_arguments() {
        let (_dir, file, s) =
            start("[hooks.audit]\nevent='pre_tool'\ncommand=['echo','ALREADY-PRIVATE']\n");
        let mut h = Draft::new(Hook, Some(Entry::Key("audit".into())));
        assert!(h.text(&s, "command").is_empty());
        assert!(!h.shown(&s, "command").contains("ALREADY"));
        h.change("command", Some("echo\nNEW-PRIVATE")).unwrap();
        let displayed = format!("{s:?}{h:?}{:?}", h.review(&s, false));
        for marker in ["ALREADY-PRIVATE", "NEW-PRIVATE"] {
            assert!(!displayed.contains(marker));
        }
        assert!(s.entries(Profile).unwrap().is_empty());
        assert!(
            !std::fs::read_to_string(&file)
                .unwrap()
                .contains("NEW-PRIVATE")
        );
        // A failed preview must not create files or execute providers/programs.
        assert!(!file.with_extension("toml.edit.lock").exists());
    }

    #[test]
    fn preview_names_equal_count_tool_swaps_and_late_text_changes() {
        let old = format!("{}OLD{}", "a".repeat(96), "z".repeat(32));
        let new = format!("{}NEW{}", "a".repeat(96), "z".repeat(32));
        let (_d, _f, s) = start(&format!(
            "[profile.fixture]\ntools=['read']\ndescription='{old}'\n"
        ));
        let mut d = Draft::new(Profile, Some(Entry::Key("fixture".into())));
        d.change("tools", Some("grep")).unwrap();
        d.change("description", Some(&new)).unwrap();
        let lines = d.review(&s, false).join("\n");
        for signal in ["tools[1]", "read", "grep", "OLD", "NEW"] {
            assert!(lines.contains(signal), "{signal}");
        }
    }

    #[test]
    fn legacy_budget_migration_is_effective_not_written_and_last_aot_can_be_removed() {
        let (_d, f, s) = start(
            "[budgets]\nstall_calls=4 # legacy\n[[permissions.rules]]\nid='r'\ntool='read'\naction='ask'\n[[verify.steps]]\nname='lint'\ncommand=['echo']\n",
        );
        assert_eq!(
            super::super::Config::load(&f, None)
                .unwrap()
                .budgets
                .idle_budget,
            4
        );
        let mut p = named(Profile, "new");
        p.change("description", Some("x")).unwrap();
        let saved = s.save(&f, &p, false).unwrap();
        let no_rules = saved
            .save(&f, &Draft::new(Rule, Some(Entry::Index(0))), true)
            .unwrap();
        let no_steps = no_rules
            .save(&f, &Draft::new(Verify, Some(Entry::Index(0))), true)
            .unwrap();
        assert!(
            no_steps.source.contains("stall_calls=4 # legacy")
                && !no_steps.source.contains("idle_budget")
        );
        let loaded = super::super::Config::load(&f, None).unwrap();
        assert!(loaded.verify.steps.is_empty() && loaded.permissions.rules.is_empty());
        assert_eq!(loaded.budgets.idle_budget, 4);
    }
    #[test]
    fn dotted_model_names_are_one_literal_key_and_hook_names_remain_strict() {
        let (_d, f, s) = start("# global\n");
        let mut model = named(Model, "family.1");
        model.change("vision", Some("true")).unwrap();
        let res = s.save(&f, &model, false).unwrap();
        assert!(res.parsed["model_profile"].get("family.1").is_some());
        assert!(res.parsed["model_profile"].get("family").is_none());
        assert!(!Hook.valid_name("family.1"));
    }
    #[test]
    fn first_save_does_not_materialize_defaults_and_empty_list_is_distinct_from_inherit() {
        let home = tempdir().unwrap();
        let path = home.path().join("fresh").join("config.toml");
        let snap = Snapshot::read(&path).unwrap();
        let mut base = named(Profile, "local");
        base.change("tools", Some("")).unwrap();
        assert!(!path.parent().unwrap().exists());
        let saved = snap.save(&path, &base, false).unwrap();
        assert_eq!(saved.parsed.as_table().unwrap().len(), 1);
        assert!(
            saved.parsed["profile"]["local"]["tools"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let mut inherit = Draft::new(Profile, Some(Entry::Key("local".into())));
        inherit.change("tools", None).unwrap();
        let inheriting = saved.save(&path, &inherit, false).unwrap();
        assert!(inheriting.parsed["profile"]["local"].get("tools").is_none());
    }
    #[test]
    fn opaque_model_request_fields_survive_and_cannot_be_authored_by_this_editor() {
        let (_d, f, s) = start(
            "[model_profile.private]\nvision=true\n[model_profile.private.extra_body]\nopaque='secret-marker' # retain this too\n",
        );
        let mut m = Draft::new(Model, Some(Entry::Key("private".into())));
        assert!(m.change("extra_body", Some("bad")).is_err());
        m.change("vision", Some("false")).unwrap();
        let res = s.save(&f, &m, false).unwrap();
        assert!(
            res.source
                .contains("opaque='secret-marker' # retain this too")
        );
        assert!(!m.review(&s, false).join(" ").contains("secret-marker"));
    }

    #[cfg(unix)]
    #[test]
    fn refuses_dangling_or_existing_source_symlinks_and_nonregular_sources() {
        use std::os::unix::fs::symlink;
        let dir = tempdir().unwrap();
        let path = dir.path().join("link");
        let target = dir.path().join("other");
        symlink(&target, &path).unwrap();
        assert!(Snapshot::read(&path).is_err());
        std::fs::write(&target, "# sensitive").unwrap();
        assert!(Snapshot::read(&path).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "# sensitive");
        assert!(Snapshot::read(dir.path()).is_err());
    }
}
