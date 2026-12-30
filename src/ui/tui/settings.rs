//! `/settings`: every configurable key in one picker, where each lives, and
//! changes saved to the global config and applied to the running session.

use super::*;
use crate::settings::{self, Apply, Kind, Setting};

impl App {
    /// `/settings` lists everything; `/settings where` shows the files and
    /// collections; `/settings <key>` shows or picks a value; `/settings
    /// <key> <value>` sets it (`-` restores the default).
    pub(super) async fn command_settings(&mut self, rest: &str) {
        // Set by the picker just before it ran this command line, so a change
        // made from the list returns to the list.
        let from_picker = std::mem::take(&mut self.overlay.settings_return);
        let rest = rest.trim();
        if rest.is_empty() {
            self.open_settings_list("");
            return;
        }
        if rest == "omni" {
            self.open_settings_list("omni.protocol");
            return;
        }
        if matches!(rest, "where" | "paths" | "files") {
            self.settings_where();
            return;
        }
        let (key, value) = match rest.find(char::is_whitespace) {
            Some(position) => (&rest[..position], rest[position..].trim()),
            None => (rest, ""),
        };
        let Some(setting) = settings::find(key) else {
            let close: Vec<&str> = settings::SETTINGS
                .iter()
                .map(|setting| setting.key)
                .filter(|candidate| candidate.contains(key))
                .take(6)
                .collect();
            let hint = if close.is_empty() {
                "run /settings to see them all".to_string()
            } else {
                format!("did you mean {}?", close.join(", "))
            };
            self.set_notice(format!("unknown setting {key:?}; {hint}"), Role::Error);
            return;
        };
        // Keys with a richer command of their own go through it, except to
        // restore the default, which only `settings_set` does.
        let rich = if value == "-" { "" } else { setting.key };
        match (rich, value) {
            ("ui.theme", value) => return self.command_theme(value),
            ("model.model", value) => return self.command_model(value).await,
            ("default_profile", value) => return self.command_profile(value).await,
            _ => {}
        }
        if value.is_empty() {
            self.settings_show(setting);
            return;
        }
        // Reopen only when the change was saved; a failed save must leave the
        // warning visible on the normal screen instead of behind the view.
        let saved = self.settings_set(setting, value).await;
        if from_picker && saved {
            self.open_settings_list(setting.key);
        }
    }

    /// The settings screen, preselecting `current` when given.
    fn open_settings_list(&mut self, current: &str) {
        use crate::ui::settings_view::{SettingsModal, SettingsRow, placement};
        let config_path = self
            .core()
            .map(|core| core.paths.config_file().display().to_string())
            .unwrap_or_default();
        let mut rows = Vec::new();
        for setting in settings::SETTINGS {
            let value = settings::current(&self.config, setting);
            let shown = settings::display(setting, value.as_ref());
            let action = match setting.kind {
                Kind::Bool => {
                    let on = value.as_ref().and_then(toml::Value::as_bool) == Some(true);
                    PickAction::Run(format!("/settings {} {}", setting.key, !on))
                }
                Kind::Choice(_) | Kind::Profile | Kind::Theme => {
                    PickAction::Run(format!("/settings {}", setting.key))
                }
                _ if setting.key == "model.model" => PickAction::Run("/model".into()),
                Kind::Secret => PickAction::Fill(format!("/settings {} ", setting.key)),
                _ => {
                    // Prefill the current value so it can be edited in place.
                    let prefill = match &value {
                        Some(toml::Value::String(text)) => text.clone(),
                        Some(toml::Value::Array(items)) if items.is_empty() => String::new(),
                        Some(_) => shown.clone(),
                        None => String::new(),
                    };
                    PickAction::Fill(format!("/settings {} {prefill}", setting.key))
                }
            };
            let (tab, section, label) = placement(setting);
            rows.push(SettingsRow {
                tab,
                section,
                key: setting.key.to_string(),
                label,
                value: shown,
                notes: self.setting_notes(setting),
                about: format!(
                    "{} · takes effect: {}",
                    setting.about,
                    setting.apply.label()
                ),
                action,
            });
        }
        rows.push(SettingsRow {
            tab: "Files",
            section: "Config",
            key: "/settings where".into(),
            label: "Where config lives".into(),
            value: config_path.clone(),
            notes: Vec::new(),
            about: "config files, profiles, MCP servers, hooks, rules, and verify steps; Enter lists them".into(),
            action: PickAction::Run("/settings where".into()),
        });
        let mut view = SettingsModal::new(rows, config_path);
        if !current.is_empty() {
            view.select_key(current);
        }
        self.overlay.modal = Some(ModalData::Settings(view));
    }

    /// Why a saved value might not be what this session uses.
    fn setting_notes(&self, setting: &Setting) -> Vec<String> {
        let mut notes = Vec::new();
        if setting.apply == Apply::Restart {
            notes.push("next launch".to_string());
        }
        if let Some(name) = setting.env
            && crate::paths::env_var(name).is_ok()
        {
            notes.push(format!("TOT_{name} overrides"));
        }
        if let Some(project) = self.trusted_project_config()
            && Config::file_sets_key(&project, setting.key)
        {
            notes.push("project config overrides".to_string());
        }
        notes
    }

    pub(super) fn trusted_project_config(&self) -> Option<PathBuf> {
        let core = self.core()?;
        (self.config.trust || self.options.trust)
            .then(|| core.paths.project_dir().join("config.toml"))
    }

    /// `/settings <key>`: a value picker for fixed choices, otherwise the
    /// value, what it does, and how to change it.
    fn settings_show(&mut self, setting: &'static Setting) {
        let value = settings::current(&self.config, setting);
        let shown = settings::display(setting, value.as_ref());
        let choices = settings::choices(setting, &self.config);
        if !choices.is_empty() {
            let current = shown;
            let items = choices
                .into_iter()
                .map(|choice| PickItem {
                    action: PickAction::Run(format!("/settings {} {choice}", setting.key)),
                    description: if choice == current {
                        "current".into()
                    } else {
                        String::new()
                    },
                    label: choice,
                })
                .collect();
            let picker = PickerModal::new(
                "settings-value",
                format!("{} · {}", setting.key, setting.about),
                items,
                current,
            );
            self.open_picker(picker, "no choices");
            return;
        }
        let mut text = format!(
            "{} = {shown}\n{}\ntakes effect: {}",
            setting.key,
            setting.about,
            setting.apply.label()
        );
        for note in self.setting_notes(setting) {
            text.push_str(&format!("\nnote: {note}"));
        }
        let unset = matches!(setting.kind, Kind::OptInt { .. } | Kind::OptFloat { .. });
        text.push_str(&format!(
            "\nchange: /settings {} <value>   (- restores the default{})",
            setting.key,
            if unset { "; auto = unset" } else { "" }
        ));
        self.transcript
            .push_note(format!("settings · {}", setting.key), text, false);
        self.transcript.scroll_end();
    }

    /// Validate, apply to the running session, then save to the global
    /// config. Nothing is saved when the value cannot be applied.
    pub(super) async fn settings_set(&mut self, setting: &'static Setting, raw: &str) -> bool {
        let value = match settings::parse(setting, raw, &self.config) {
            Ok(value) => value,
            Err(error) => {
                self.set_notice(error.to_string(), Role::Error);
                return false;
            }
        };
        let environment_key = settings::environment_key_is_set();
        if setting.key == "model.endpoint" {
            let default = Config::builtin().model.endpoint;
            let endpoint = value
                .as_ref()
                .and_then(toml::Value::as_str)
                .unwrap_or(&default);
            if let Err(error) = settings::guard_environment_key_destination(
                &self.config.model.endpoint,
                endpoint,
                environment_key,
            ) {
                self.set_notice(error.to_string(), Role::Error);
                return false;
            }
        }
        if let Some(path) = self.core().map(|core| core.paths.config_file())
            && let Err(error) = settings::guard_saved_endpoint_change(
                &path,
                self.trusted_project_config().as_deref(),
                setting.key,
                value.as_ref(),
                false,
                environment_key,
            )
        {
            self.set_notice(error.to_string(), Role::Error);
            return false;
        }
        let previous_connection =
            matches!(setting.key, "model.endpoint" | "model.api_key").then(|| {
                (
                    self.config.model.endpoint.clone(),
                    self.config.model.api_key.clone(),
                )
            });
        let next = match settings::with_value(&self.config, setting, value.clone()) {
            Ok(mut next) => {
                // A profile picked this session outranks the default being
                // restored; one named at startup still wins.
                if setting.key == "default_profile" && !self.profile_override {
                    next.profile_name.clear();
                }
                next
            }
            Err(error) => {
                self.set_notice(format!("{}: {error:#}", setting.key), Role::Error);
                return false;
            }
        };
        match setting.apply {
            Apply::Ui => {
                self.config = next;
                match setting.key {
                    "ui.theme" => {
                        let name = self.config.ui.theme.clone();
                        self.apply_theme_named(&name);
                    }
                    "ui.show_reasoning" => {
                        self.transcript
                            .set_show_reasoning(self.config.ui.show_reasoning);
                    }
                    "ui.color_mode" => {
                        let name = self.theme.name.clone();
                        self.apply_theme_named(&name);
                    }
                    _ => {}
                }
            }
            Apply::Restart => self.config = next,
            Apply::Omni => {
                // Do not invalidate an in-flight provider/permission switch,
                // or apply different media settings to an open audio turn.
                if self.turn.turn_active
                    || self.jobs.switching.is_some()
                    || self.talk_media.active()
                    || self.talk_media.is_output_open()
                    || self.overlay.pending_ask.is_some()
                    || self.overlay.pending_mode_confirm.is_some()
                    || self.overlay.hunk_edit.is_some()
                {
                    self.set_notice(
                        "Finish or cancel current work before changing Omni settings.",
                        Role::Warning,
                    );
                    return false;
                }
                let Some(runtime) = self.runtime.as_mut() else {
                    return false;
                };
                // The same validated Omni configuration must reach both
                // App and Core, without rebuilding the unrelated provider,
                // skills, MCP and metadata. Existing readers of an old
                // shared core keep that immutable snapshot.
                let omni = next.omni;
                if let Some(core) = Arc::get_mut(&mut runtime.core) {
                    core.config.omni = omni.clone();
                } else {
                    runtime.core = Arc::new(runtime.core.with_omni_config(omni.clone()));
                }
                self.config.omni = omni;
                self.reset_talk_media();
            }
            Apply::Rebuild => {
                if let Err(error) = self.rebuild_core_with(next).await {
                    self.set_notice(
                        format!("{}: not applied, not saved: {error:#}", setting.key),
                        Role::Error,
                    );
                    return false;
                }
            }
            Apply::Permission => {
                let mode = next.permissions.mode;
                let Some(core) = self.core().cloned() else {
                    return false;
                };
                let previous = std::mem::replace(&mut self.config, next);
                if core.permissions.mode() != mode {
                    // Entering plan mode also filters the tools.
                    if mode == crate::policy::PermissionMode::Plan {
                        self.command_plan("").await;
                    } else {
                        self.set_permission_mode(mode).await;
                    }
                }
                // Both report their own failure; do not save over it.
                if core.permissions.mode() != mode {
                    self.config = previous;
                    return false;
                }
            }
        }
        if previous_connection.is_some_and(|(endpoint, key)| {
            endpoint != self.config.model.endpoint || key != self.config.model.api_key
        }) {
            // Credentials and endpoint identify the listing. Never offer a
            // cached model ID discovered from a previous connection.
            self.install_models(Vec::new());
            self.spawn_models_refresh();
        }
        let Some(path) = self.core().map(|core| core.paths.config_file()) else {
            return false;
        };
        let applied = settings::display(setting, settings::current(&self.config, setting).as_ref());
        match Config::save_key(&path, setting.key, value, setting.is_secret()) {
            Ok(()) => {
                let mut notice = format!("{} = {applied} (saved", setting.key);
                if setting.apply == Apply::Restart {
                    notice.push_str("; takes effect next launch");
                }
                notice.push(')');
                let notes: Vec<String> = self
                    .setting_notes(setting)
                    .into_iter()
                    .filter(|note| note != "next launch")
                    .collect();
                let role = if notes.is_empty() {
                    Role::Success
                } else {
                    notice.push_str(&format!("; {}", notes.join("; ")));
                    Role::Warning
                };
                self.set_notice(notice, role);
                true
            }
            Err(error) => {
                self.set_notice(
                    format!(
                        "{} = {applied} for this session; not saved: {error:#}",
                        setting.key
                    ),
                    Role::Warning,
                );
                false
            }
        }
    }

    /// `/settings where`: the files behind the settings and the collections
    /// that are edited there or through their own commands.
    fn settings_where(&mut self) {
        let Some(core) = self.core().cloned() else {
            return;
        };
        let paths = &core.paths;
        let trusted = self.config.trust || self.options.trust;
        let project = paths.project_dir();
        let exists = |path: &Path| if path.exists() { "" } else { "  (not created)" };
        let config_file = paths.config_file();
        let project_config = project.join("config.toml");
        let mut lines = vec![
            "Files".to_string(),
            format!(
                "  global config    {}{}",
                config_file.display(),
                exists(&config_file)
            ),
            format!(
                "  project config   {}{}{}",
                project_config.display(),
                exists(&project_config),
                if trusted {
                    ""
                } else {
                    "  (ignored: untrusted, see /trust)"
                }
            ),
            format!(
                "  profiles         {}",
                paths.global_profiles_dir().display()
            ),
            format!("  themes           {}", paths.themes_dir().display()),
            format!("  skills           {}", paths.skills_dir().display()),
            format!("  workflows        {}", paths.workflows_dir().display()),
            format!("  tools            {}", paths.tools_dir().display()),
            format!(
                "  sessions         {}",
                paths.project_sessions_dir().display()
            ),
            format!("  log              {}", paths.log_file().display()),
            String::new(),
            "Collections (edit in the config file)".to_string(),
        ];
        let names = |keys: Vec<&String>| -> String {
            if keys.is_empty() {
                "none".into()
            } else {
                keys.into_iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        };
        lines.push(format!(
            "  [profile.*]        {}  · /profile switches",
            names(self.config.profiles.keys().collect())
        ));
        lines.push(format!(
            "  [model_profile.*]  {}  · /model <name> <profile>",
            names(self.config.model_profiles.keys().collect())
        ));
        lines.push(format!(
            "  [mcp.*]            {}  · /mcp shows status",
            names(self.config.mcp.keys().collect())
        ));
        lines.push(format!(
            "  [hooks.*]          {}",
            names(self.config.hooks.entries.keys().collect())
        ));
        lines.push(format!(
            "  [[permissions.rules]]  {} rule(s)  · /permissions why",
            self.config.permissions.rules.len()
        ));
        let steps: Vec<&str> = self
            .config
            .verify
            .steps
            .iter()
            .map(|step| step.name.as_str())
            .collect();
        lines.push(format!(
            "  verify steps       {}{}  · /verify",
            if steps.is_empty() {
                "none".to_string()
            } else {
                steps.join(", ")
            },
            if self.config.verify.is_detected() {
                " (detected)"
            } else {
                ""
            }
        ));
        lines.push(String::new());
        lines.push(
            "Precedence: CLI flags > TOT_* environment > trusted project config > global config > defaults.\n/settings writes the global config."
                .to_string(),
        );
        self.transcript
            .push_note("settings · where", lines.join("\n"), false);
        self.transcript.scroll_end();
    }
}
