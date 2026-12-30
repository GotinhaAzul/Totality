//! A nested form inside the existing Settings screen. Both renderers use its
//! typed actions; drafts never touch the slash-command parser or transcript.
use super::settings_view::{
    SettingChoice, SettingText, SettingsClick, SettingsModal, SettingsPanel,
};
use crate::{
    config::{
        Config,
        collections::{Draft, Entry, Format, Group, Snapshot},
    },
    ui::theme::Role,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::path::{Path, PathBuf};
pub(crate) const KEY: &str = "collections.manage";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Groups,
    Entries,
    Builtins,
    Name,
    Fields,
    Field(&'static str),
    Review(bool),
}
#[derive(Clone, Debug)]
pub(crate) struct Editor {
    file: PathBuf,
    snap: Snapshot,
    page: Page,
    group: Group,
    entries: Vec<Entry>,
    draft: Option<Draft>,
    profiles: Vec<String>,
    models: Vec<String>,
    hooks: Vec<String>,
    builtin_profiles: Vec<String>,
    builtin_models: Vec<String>,
}
enum Event {
    Back,
    Token(String),
    Set(String),
    Clear,
}
fn option(
    label: impl Into<String>,
    detail: impl Into<String>,
    token: impl Into<String>,
) -> SettingChoice {
    SettingChoice::value(label, detail, token)
}
fn menu(
    title: impl Into<String>,
    detail: impl Into<String>,
    items: Vec<SettingChoice>,
) -> SettingsPanel {
    SettingsPanel::Choices {
        key: title.into(),
        detail: detail.into(),
        items,
        selected: 0,
        filter: String::new(),
        loading: false,
    }
}
fn index(s: &str, p: &str) -> Result<usize> {
    s.strip_prefix(p)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("Expired selection."))
}
impl Editor {
    pub fn open(path: &Path, live: &Config) -> Result<Self> {
        let builtin = Config::builtin();
        Ok(Self {
            file: path.into(),
            snap: Snapshot::read(path)?,
            page: Page::Groups,
            group: Group::Profile,
            entries: vec![],
            draft: None,
            profiles: live.profiles.keys().cloned().collect(),
            models: live.model_profiles.keys().cloned().collect(),
            hooks: live.hooks.entries.keys().cloned().collect(),
            builtin_profiles: builtin.profiles.into_keys().collect(),
            builtin_models: builtin.model_profiles.into_keys().collect(),
        })
    }
    pub fn text_hint(&self) -> Option<&'static str> {
        match self.page {
            Page::Name => Some("Global entry name. Cancel to discard."),
            Page::Field(k) => self.group.field(k).ok().map(|(_, f)| f.hint()),
            _ => None,
        }
    }
    fn draft(&self) -> &Draft {
        self.draft.as_ref().expect("a form page owns its draft")
    }
    fn builtin_names(&self) -> Vec<&str> {
        let all = match self.group {
            Group::Profile => &self.builtin_profiles,
            Group::Model => &self.builtin_models,
            _ => return vec![],
        };
        all.iter()
            .filter(|n| {
                !self
                    .entries
                    .iter()
                    .any(|e| matches!(e, Entry::Key(k) if k == *n))
            })
            .map(String::as_str)
            .collect()
    }
    fn panel(&self) -> SettingsPanel {
        use Page::*;
        match self.page {
            Groups => menu(
                "Collections",
                "Global source only · preview before writing.",
                Group::ALL
                    .iter()
                    .enumerate()
                    .map(|(i, g)| option(g.label(), "", format!("g:{i}")))
                    .collect(),
            ),
            Entries => {
                let mut rows = vec![];
                if self.group != Group::Mcp {
                    rows.push(option("Add entry", "New draft", "new"));
                }
                if !self.builtin_names().is_empty() {
                    rows.push(option(
                        "Override a built-in",
                        "Save only the fields you choose",
                        "builtins",
                    ));
                }
                rows.extend(self.entries.iter().enumerate().map(|(i, e)| {
                    option(self.snap.label(self.group, e), "Global", format!("e:{i}"))
                }));
                rows.push(option(
                    "Reload global file",
                    "Refresh this snapshot",
                    "reload",
                ));
                menu(self.group.label(), self.group.note(), rows)
            }
            Builtins => menu(
                "Override a built-in",
                "Creates a sparse global override. No effective or project values are copied.",
                self.builtin_names()
                    .iter()
                    .enumerate()
                    .map(|(i, n)| option(*n, "Built-in", format!("b:{i}")))
                    .collect(),
            ),
            Name => SettingsPanel::Text {
                key: format!("New {} · name", self.group.label()),
                text: SettingText::new("", false),
            },
            Fields => {
                let d = self.draft();
                let mut rows: Vec<_> = self
                    .group
                    .fields()
                    .iter()
                    .map(|(k, _)| {
                        option(
                            k.replace('_', " "),
                            d.shown(&self.snap, k),
                            format!("f:{k}"),
                        )
                    })
                    .collect();
                rows.push(option("Review changes", "No changes written yet", "review"));
                if d.entry.is_some() && self.group != Group::Mcp {
                    rows.push(option("Remove saved entry", "Requires review", "remove"));
                }
                menu(
                    format!("{} · {}", self.group.label(), d.title(&self.snap)),
                    "Editing a draft. Esc discards this entry; unchanged fields stay intact.",
                    rows,
                )
            }
            Field(k) => {
                let (_, format) = self.group.field(k).expect("valid form field");
                let d = self.draft();
                let title = format!("{} · {k}", d.title(&self.snap));
                if let Format::Choice(opts) = format {
                    let mut rows: Vec<_> = opts
                        .iter()
                        .enumerate()
                        .map(|(i, x)| {
                            option(
                                *x,
                                if d.shown(&self.snap, k) == *x {
                                    "Current draft"
                                } else {
                                    ""
                                },
                                format!("v:{i}"),
                            )
                        })
                        .collect();
                    if self.group.may_clear(k) {
                        rows.push(option(
                            "Clear override",
                            "Remove this field from the global entry",
                            "clear",
                        ));
                    }
                    menu(title, "Select a draft value (not yet saved).", rows)
                } else {
                    SettingsPanel::Text {
                        key: title,
                        text: SettingText::new(&d.text(&self.snap, k), format.hidden()),
                    }
                }
            }
            Review(remove) => {
                let d = self.draft();
                let mut rows = vec![
                    option("Back to editing", "No file changes", "back"),
                    option(
                        if remove {
                            "Confirm removal"
                        } else {
                            "Confirm save"
                        },
                        "Global source · next config load",
                        "confirm",
                    ),
                ];
                rows.extend(
                    d.review(&self.snap, remove)
                        .into_iter()
                        .map(|label| SettingChoice {
                            label,
                            detail: String::new(),
                            raw: None,
                            edit: false,
                        }),
                );
                let detail = match self.group {
                    Group::Rule => {
                        "This can change access on next load. Live permissions are unchanged."
                    }
                    Group::Hook => "Hooks may run on future events after reload, not now.",
                    Group::Verify => {
                        "Future verification may execute this command. Nothing runs now."
                    }
                    Group::Mcp => {
                        "Running servers are unchanged. A trusted project may override global settings."
                    }
                    _ => {
                        "Only the global definition changes. Other configuration layers still apply."
                    }
                };
                menu(format!("Review · {}", d.title(&self.snap)), detail, rows)
            }
        }
    }
    pub fn start(self, view: &mut SettingsModal) {
        view.panel = Some(self.panel());
        view.collection = Some(self);
        view.notice = None;
    }
    fn list(&mut self) -> Result<()> {
        self.entries = self.snap.entries(self.group)?;
        self.draft = None;
        self.page = Page::Entries;
        Ok(())
    }
    /// true: stay inside Collections; false: go back to the Settings list.
    fn action(&mut self, event: Event) -> Result<(bool, Option<&'static str>)> {
        use Page::*;
        if matches!(event, Event::Back) {
            match self.page {
                Groups => return Ok((false, None)),
                Entries => self.page = Groups,
                Fields | Builtins | Name => self.list()?,
                Field(_) | Review(_) => self.page = Fields,
            }
            return Ok((true, None));
        }
        match (self.page, event) {
            (Groups, Event::Token(t)) => {
                self.group = *Group::ALL
                    .get(index(&t, "g:")?)
                    .context("Group unavailable.")?;
                self.list()?;
            }
            (Entries, Event::Token(t)) if t == "reload" => {
                self.snap = Snapshot::read(&self.file)?;
                self.list()?;
                return Ok((true, Some("Global file reloaded.")));
            }
            (Entries, Event::Token(t)) if t == "builtins" && !self.builtin_names().is_empty() => {
                self.page = Builtins
            }
            (Builtins, Event::Token(t)) => {
                let name = self
                    .builtin_names()
                    .get(index(&t, "b:")?)
                    .context("Preset unavailable.")?
                    .to_string();
                let mut d = Draft::new(self.group, None);
                d.name = name;
                self.draft = Some(d);
                self.page = Fields;
            }
            (Entries, Event::Token(t)) if t == "new" && self.group != Group::Mcp => {
                self.draft = Some(Draft::new(self.group, None));
                self.page = if self.group.named() { Name } else { Fields };
            }
            (Entries, Event::Token(t)) => {
                let e = self
                    .entries
                    .get(index(&t, "e:")?)
                    .context("Entry unavailable.")?
                    .clone();
                self.draft = Some(Draft::new(self.group, Some(e)));
                self.page = Fields;
            }
            (Name, Event::Set(name)) => {
                ensure!(
                    self.group.valid_name(&name),
                    "Invalid or reserved name. Use letters, digits, _ or -; profiles also accept internal dots."
                );
                let inherited = match self.group {
                    Group::Profile => &self.profiles,
                    Group::Model => &self.models,
                    Group::Hook => &self.hooks,
                    _ => bail!("Invalid group."),
                };
                ensure!(
                    !inherited.contains(&name) && !self.entries.contains(&Entry::Key(name.clone())),
                    "Name already exists. Edit its global entry or use Override a built-in for a preset."
                );
                self.draft.as_mut().unwrap().name = name;
                self.page = Fields;
            }
            (Name, Event::Clear) => bail!("Name is required."),
            (Fields, Event::Token(t)) if t == "review" || t == "remove" => {
                let rm = t == "remove";
                self.snap.prepare(self.draft(), rm)?;
                self.page = Review(rm);
            }
            (Fields, Event::Token(t)) => {
                let (k, _) = self
                    .group
                    .field(t.strip_prefix("f:").context("Invalid selection.")?)?;
                self.page = Field(k);
            }
            (Field(k), Event::Set(s)) => {
                self.draft.as_mut().unwrap().change(k, Some(&s))?;
                self.page = Fields;
            }
            (Field(k), Event::Clear) => {
                self.draft.as_mut().unwrap().change(k, None)?;
                self.page = Fields;
            }
            (Field(k), Event::Token(t)) => {
                let (_, Format::Choice(opts)) = self.group.field(k)? else {
                    bail!("Not a choice field.")
                };
                let raw = if t == "clear" {
                    None
                } else {
                    Some(*opts.get(index(&t, "v:")?).context("Unknown choice.")?)
                };
                self.draft.as_mut().unwrap().change(k, raw)?;
                self.page = Fields;
            }
            (Review(_), Event::Token(t)) if t == "back" => self.page = Fields,
            (Review(rm), Event::Token(t)) if t == "confirm" => {
                self.snap = self.snap.save(&self.file, self.draft(), rm)?;
                self.list()?;
                return Ok((
                    true,
                    Some("Saved for the next configuration load. This session was not changed."),
                ));
            }
            _ => bail!("Expired action."),
        }
        Ok((true, None))
    }
}
pub(crate) fn click(view: &mut SettingsModal, click: &SettingsClick) -> bool {
    if view.collection.is_none() {
        return false;
    }
    let event = match (click, view.panel.as_ref()) {
        (SettingsClick::Back, _) => Event::Back,
        (SettingsClick::Choice(i), Some(p @ SettingsPanel::Choices { .. })) => {
            let Some(t) = p.filtered_choices().get(*i).and_then(|c| c.raw.clone()) else {
                return true;
            };
            Event::Token(t)
        }
        (SettingsClick::Save, Some(SettingsPanel::Text { text, .. })) => Event::Set(text.raw()),
        (SettingsClick::Reset, Some(SettingsPanel::Text { .. })) => Event::Clear,
        _ => return true,
    };
    let mut editor = view.collection.take().unwrap();
    match editor.action(event) {
        Ok((false, _)) => {
            view.panel = None;
            view.notice = None;
        }
        Ok((true, note)) => {
            view.panel = Some(editor.panel());
            view.collection = Some(editor);
            view.notice = note.map(|s| (s.into(), Role::Success));
        }
        Err(e) => {
            view.collection = Some(editor);
            view.notice = Some((e.to_string(), Role::Error));
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn builtin_override_is_explicit_sparse_and_keeps_live_or_project_only_values_private() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("config.toml");
        let mut live = Config::builtin();
        live.profiles.get_mut("coding").unwrap().description = Some("project-only".into());
        live.profiles
            .insert("workspace-source".into(), live.profiles["coding"].clone());
        let mut e = Editor::open(&f, &live).unwrap();
        let token = |s: &str| Event::Token(s.into());
        e.action(token("g:0")).unwrap();
        e.action(token("new")).unwrap();
        assert!(e.action(Event::Set("workspace-source".into())).is_err());
        assert!(e.action(Event::Set("coding".into())).is_err());
        e.action(Event::Back).unwrap();
        e.action(token("builtins")).unwrap();
        let i = e
            .builtin_names()
            .iter()
            .position(|n| *n == "coding")
            .unwrap();
        e.action(token(&format!("b:{i}"))).unwrap();
        assert_eq!(e.draft().shown(&e.snap, "description"), "Not set");
        e.action(token("f:description")).unwrap();
        e.action(Event::Set("My local note".into())).unwrap();
        e.action(token("review")).unwrap();
        assert!(!f.exists());
        e.action(token("confirm")).unwrap();
        let raw = std::fs::read_to_string(f).unwrap();
        assert!(!raw.contains("project-only") && !raw.contains("packs"));
        assert_eq!(
            toml::from_str::<toml::Value>(&raw).unwrap()["profile"]["coding"]
                .as_table()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            live.profiles["coding"].description.as_deref(),
            Some("project-only")
        );
    }
}
