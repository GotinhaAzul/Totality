//! `/settings`: every configurable key in one picker, where each lives, and
//! changes saved to the global config and applied to the running session.

use super::*;
use crate::media::audio::{AudioDevice, DeviceDirection};
use crate::media::audio_devices::{self, DeviceScan};
use crate::settings::{self, Apply, Kind, Setting};
use crate::ui::settings_view::{
    SettingChoice, SettingText, SettingsClick, SettingsModal, SettingsPanel, SettingsRow, placement,
};

pub(super) struct PendingSetting {
    value: Option<toml::Value>,
    setting: &'static Setting,
}

pub(super) struct PendingCredential {
    snapshot: crate::settings::credential_binding::Snapshot,
    value: Option<toml::Value>,
    setting: &'static Setting,
}

impl App {
    /// `/settings` lists everything; `/settings where` shows the files and
    /// collections; `/settings <key>` shows or picks a value; `/settings
    /// <key> <value>` sets it (`-` restores the default).
    pub(super) async fn command_settings(&mut self, rest: &str) {
        let rest = rest.trim();
        if rest.is_empty() {
            self.open_settings_list("");
            return;
        }
        if rest == "omni" {
            self.open_settings_list("omni.protocol");
            return;
        }
        if rest == "collections" {
            self.open_settings_list(crate::ui::collection_settings::KEY);
            if let Some(ModalData::Settings(mut view)) = self.overlay.modal.take() {
                self.open_collections(&mut view);
                self.overlay.modal = Some(ModalData::Settings(view));
            }
            return;
        }
        if matches!(rest, "where" | "paths" | "files") {
            self.open_settings_list("/settings where");
            if let Some(ModalData::Settings(mut view)) = self.overlay.modal.take() {
                view.panel = Some(SettingsPanel::Info {
                    text: self.settings_where_text(),
                    scroll: 0,
                });
                self.overlay.modal = Some(ModalData::Settings(view));
            }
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
        let rich = if value == "-" || value.is_empty() {
            ""
        } else {
            setting.key
        };
        match (rich, value) {
            ("ui.theme", value) => return self.command_theme(value),
            ("model.model", value) => return self.command_model(value).await,
            ("default_profile", value) => return self.command_profile(value).await,
            _ => {}
        }
        if value.is_empty() {
            self.open_settings_list(setting.key);
            if let Some(ModalData::Settings(mut view)) = self.overlay.modal.take() {
                self.open_setting_panel(&mut view, setting);
                self.overlay.modal = Some(ModalData::Settings(view));
            }
            return;
        }
        self.settings_set(setting, value).await;
    }

    fn settings_rows(&self) -> Vec<SettingsRow> {
        let config_path = self
            .core()
            .map(|core| core.paths.config_file().display().to_string())
            .unwrap_or_default();
        let mut rows = vec![SettingsRow {
            tab: "Model",
            section: "Endpoint",
            key: "/settings provider".into(),
            label: "Connect a provider".into(),
            value: "Set up…".into(),
            notes: vec![],
            about: "Set an endpoint, test a credential, choose a model, then review and connect."
                .into(),
        }];
        for setting in settings::SETTINGS {
            let value = settings::current(&self.config, setting);
            let shown = if setting.key == "model.model" && self.header.logged_in {
                self.header.model.clone()
            } else if device_direction(setting.key).is_some()
                && value
                    .as_ref()
                    .and_then(toml::Value::as_str)
                    .is_none_or(str::is_empty)
            {
                "Auto · system default".into()
            } else {
                settings::display(setting, value.as_ref())
            };
            let (tab, section, label) = placement(setting);
            rows.push(SettingsRow {
                tab,
                section,
                key: setting.key.to_owned(),
                label,
                value: shown,
                notes: self.setting_notes(setting),
                about: format!(
                    "{} · takes effect: {}",
                    setting.about,
                    setting.apply.label()
                ),
            });
        }
        rows.push(SettingsRow {
            tab: "Files",
            section: "Config",
            key: crate::ui::collection_settings::KEY.into(),
            label: "Manage collections".into(),
            value: "Global definitions".into(),
            notes: Vec::new(),
            about: "Edit global profiles, hooks, MCP limits, rules and verify steps in Settings."
                .into(),
        });
        rows.push(SettingsRow {
            tab: "Files",
            section: "Config",
            key: "/settings where".into(),
            label: "Where config lives".into(),
            value: config_path,
            notes: Vec::new(),
            about: "Config files, profiles, MCP servers, hooks, rules, and verify steps".into(),
        });
        rows
    }

    /// The settings screen, preselecting `current` when given.
    pub(super) fn open_settings_list(&mut self, current: &str) {
        let config_path = self
            .core()
            .map(|core| core.paths.config_file().display().to_string())
            .unwrap_or_default();
        self.overlay.settings_generation = self.overlay.settings_generation.wrapping_add(1);
        let mut view = SettingsModal::new(self.settings_rows(), config_path);
        view.generation = self.overlay.settings_generation;
        if !current.is_empty() {
            view.select_key(current);
        }
        self.overlay.modal = Some(ModalData::Settings(Box::new(view)));
    }

    fn selected_setting_text(&self, setting: &'static Setting) -> SettingText {
        let value = settings::current(&self.config, setting);
        let raw = if setting.is_secret() {
            String::new()
        } else {
            match value {
                Some(toml::Value::String(text)) => text,
                Some(toml::Value::Array(items)) if items.is_empty() => String::new(),
                Some(value) => settings::display(setting, Some(&value)),
                None => String::new(),
            }
        };
        SettingText::new(&raw, setting.is_secret())
    }

    fn open_setting_panel(&mut self, view: &mut SettingsModal, setting: &'static Setting) {
        view.notice = None;
        view.hitboxes.borrow_mut().clear();
        self.overlay.settings_generation = self.overlay.settings_generation.wrapping_add(1);
        view.generation = self.overlay.settings_generation;
        let key = setting.key.to_owned();
        if let Some(direction) = device_direction(setting.key) {
            // Auto is always selectable; only the host's real names are
            // supplied by the optional CPAL backend. No stream is opened.
            let current = self.device_selection(direction).to_owned();
            let (items, selected, _) = device_choices(&current, Ok(Vec::new()));
            view.panel = Some(SettingsPanel::Choices {
                key,
                items,
                selected,
                filter: String::new(),
                detail: "Discovering audio devices…".into(),
                loading: true,
            });
            if let Some(active) = self.overlay.settings_device_scan {
                if active != direction
                    && let Some(SettingsPanel::Choices {
                        loading, detail, ..
                    }) = &mut view.panel
                {
                    *loading = false;
                    *detail = "Another device scan is running; Esc and reopen to retry.".into();
                }
                return;
            }
            self.start_settings_device_scan(direction);
            return;
        }
        let choices = if setting.kind == Kind::Theme {
            self.core()
                .map(|core| available_theme_names(&core.paths))
                .unwrap_or_default()
        } else if setting.key == "model.model" {
            self.completion.completion_sources.models.clone()
        } else {
            settings::choices(setting, &self.config)
        };
        if !choices.is_empty()
            || setting.key == "model.model"
            || setting.kind == Kind::Theme
            || setting.kind == Kind::Profile
        {
            let current = if setting.key == "model.model" {
                self.header.model.clone()
            } else if setting.kind == Kind::Theme {
                self.theme.name.clone()
            } else if setting.kind == Kind::Profile {
                self.config.profile_name().to_owned()
            } else {
                settings::display(setting, settings::current(&self.config, setting).as_ref())
            };
            let mut items: Vec<SettingChoice> = choices
                .into_iter()
                .map(|choice| {
                    let detail = if choice == current { "in use" } else { "" };
                    let raw = choice.clone();
                    SettingChoice::value(choice, detail, raw)
                })
                .collect();
            let selected = items
                .iter()
                .position(|item| item.label == current)
                .unwrap_or(0);
            if setting.key == "model.model" {
                items.push(SettingChoice::manual());
            }
            items.push(SettingChoice::value("Restore default", "", "-"));
            view.panel = Some(SettingsPanel::Choices {
                key,
                items,
                selected,
                filter: String::new(),
                detail: if setting.key == "model.model" {
                    "Refreshing models from the configured endpoint…".into()
                } else {
                    setting.about.into()
                },
                loading: setting.key == "model.model",
            });
            if setting.key == "model.model" {
                self.spawn_models_refresh();
            }
        } else {
            view.panel = Some(SettingsPanel::Text {
                key,
                text: self.selected_setting_text(setting),
            });
        }
    }

    fn device_selection(&self, direction: DeviceDirection) -> &str {
        match direction {
            DeviceDirection::Input => &self.config.omni.input_device,
            DeviceDirection::Output => &self.config.omni.output_device,
        }
    }

    fn start_settings_device_scan(&mut self, direction: DeviceDirection) {
        self.overlay.settings_device_scan = Some(direction);
        let tx = self.jobs.bg_tx.clone();
        let cancel = tokio_util::sync::CancellationToken::new();
        let query_cancel = cancel.clone();
        let job = tokio::spawn(async move {
            let result = audio_devices::query(direction, &query_cancel).await;
            let _ = tx.send(BgEvent::SettingsDevices { direction, result });
        });
        self.jobs.settings_device_job = Some((cancel, job));
    }

    pub(super) fn cancel_settings_device_scan(&self) {
        if let Some((cancel, _)) = &self.jobs.settings_device_job {
            cancel.cancel();
        }
    }

    pub(super) fn finish_settings_devices(
        &mut self,
        direction: DeviceDirection,
        result: Result<DeviceScan, String>,
    ) {
        if self.overlay.settings_device_scan != Some(direction) {
            return;
        }
        self.overlay.settings_device_scan = None;
        let cancelled = self
            .jobs
            .settings_device_job
            .take()
            .is_some_and(|(cancel, _)| cancel.is_cancelled());
        // Native probes finish in an isolated self-process. Repaint Classic
        // completely when the scan finishes, including if the popup was
        // dismissed, so the new list cannot leave stale terminal cells.
        self.repaint = true;
        if cancelled {
            // An Esc followed immediately by another popup can arrive before
            // the old child is reaped. Start that popup's scan only now,
            // rather than showing the cancelled result or probing concurrently.
            let next = match &mut self.overlay.modal {
                Some(ModalData::Settings(view)) => {
                    if let Some(SettingsPanel::Choices {
                        key,
                        detail,
                        loading,
                        ..
                    }) = &mut view.panel
                    {
                        let direction = device_direction(key);
                        if direction.is_some() {
                            *detail = "Discovering audio devices…".into();
                            *loading = true;
                            view.hitboxes.borrow_mut().clear();
                        }
                        direction
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(next) = next {
                self.start_settings_device_scan(next);
            }
            return;
        }
        let current = self.device_selection(direction).to_owned();
        if let Some(ModalData::Settings(view)) = &mut self.overlay.modal
            && let Some(panel @ SettingsPanel::Choices { .. }) = &mut view.panel
            && panel.key().and_then(device_direction) == Some(direction)
            && matches!(panel, SettingsPanel::Choices { loading: true, .. })
        {
            let (devices, diagnostics) = match result {
                Ok(scan) => (Ok(scan.devices), scan.diagnostics),
                Err(error) => (Err(error), false),
            };
            let (items, _, mut detail) = device_choices(&current, devices);
            if diagnostics {
                detail.push_str(" Audio backend reported nonfatal diagnostics while probing.");
            }
            panel.replace_choices(items, detail);
            // The native click ID also binds the exact raw action, label,
            // index and popup generation. Keep an unchanged Auto/model
            // action clickable when asynchronous discovery finishes.
            view.hitboxes.borrow_mut().clear();
        }
    }

    pub(super) fn finish_settings_models(&mut self, result: &Result<Vec<String>, String>) {
        let current = self.header.model.clone();
        if let Some(ModalData::Settings(view)) = &mut self.overlay.modal
            && let Some(panel @ SettingsPanel::Choices { .. }) = &mut view.panel
            && panel.key() == Some("model.model")
        {
            match result {
                Ok(models) => {
                    let mut items: Vec<_> = models
                        .iter()
                        .map(|model| {
                            SettingChoice::value(
                                model.clone(),
                                if model == &current { "in use" } else { "" },
                                model.clone(),
                            )
                        })
                        .collect();
                    items.push(SettingChoice::manual());
                    items.push(SettingChoice::value("Restore default", "", "-"));
                    let detail = if models.is_empty() {
                        "Endpoint reports no models; enter a model ID manually."
                    } else {
                        "Models reported by the configured endpoint · switches this session"
                    };
                    panel.replace_choices(items, detail.into());
                }
                Err(error) => {
                    if let SettingsPanel::Choices {
                        detail, loading, ..
                    } = panel
                    {
                        *detail = format!(
                            "Model discovery failed: {error}. Cached models or manual entry remain available."
                        );
                        *loading = false;
                    }
                }
            }
            // The native click ID also binds the exact raw action, label,
            // index and popup generation. Keep an unchanged Auto/model
            // action clickable when asynchronous discovery finishes.
            view.hitboxes.borrow_mut().clear();
        }
    }

    fn refresh_settings_view(&self, view: &mut SettingsModal, key: &str) {
        let config_path = view.config_path.clone();
        let generation = view.generation;
        let mut refreshed = SettingsModal::new(self.settings_rows(), config_path);
        refreshed.generation = generation;
        refreshed.select_key(key);
        refreshed.notice = self
            .notice
            .as_ref()
            .map(|(text, role, _)| (text.clone(), *role));
        *view = refreshed;
    }

    pub(super) fn finish_settings_switch(&mut self) {
        if !matches!(&self.overlay.modal, Some(ModalData::Settings(_))) {
            return;
        }
        let Some(ModalData::Settings(mut view)) = self.overlay.modal.take() else {
            return;
        };
        let key = view
            .selected_row()
            .map(|r| r.key.clone())
            .unwrap_or_default();
        self.refresh_settings_view(&mut view, &key);
        self.overlay.modal = Some(ModalData::Settings(view));
    }

    pub(super) fn finish_permission_settings_switch(&mut self, saved: bool) {
        if saved {
            self.finish_settings_switch();
        } else if let Some(ModalData::Settings(view)) = &mut self.overlay.modal {
            // Retain the editor and its original draft after a rejected
            // preparation or failed save, just like credential validation.
            view.notice = self
                .notice
                .as_ref()
                .map(|(text, role, _)| (text.clone(), *role));
        }
    }

    async fn save_settings_panel(
        &mut self,
        view: &mut SettingsModal,
        setting: &'static Setting,
        raw: &str,
    ) {
        self.notice = None;
        if setting.key == "ui.theme" {
            self.restore_previewed_theme();
        }
        if setting.key == "model.model" && raw.trim().is_empty() {
            view.notice = Some((
                "Enter a model ID or use Restore default.".into(),
                Role::Warning,
            ));
            return;
        }
        let saved = match (setting.key, raw) {
            ("model.model", raw) if raw != "-" => {
                self.switch_model(raw).await;
                self.jobs.switching.is_some()
                    || self
                        .notice
                        .as_ref()
                        .is_some_and(|(_, role, _)| *role == Role::Muted)
            }
            ("default_profile", raw) if raw != "-" => {
                self.command_profile(raw).await;
                self.jobs.switching.is_some()
                    || self
                        .notice
                        .as_ref()
                        .is_some_and(|(_, role, _)| *role == Role::Success)
            }
            ("ui.theme", raw) if raw != "-" => {
                self.command_theme(raw);
                self.notice
                    .as_ref()
                    .is_some_and(|(_, role, _)| *role == Role::Success)
            }
            _ => self.settings_set(setting, raw).await,
        };
        if self.jobs.switching.is_none()
            && matches!(setting.apply, Apply::Rebuild | Apply::Permission)
            && saved
        {
            self.refresh_completion_sources(false, false);
        }
        // Do not lose the editor on failed validation/save. Keep the original
        // notice in settings even when the global footer expires.
        if saved {
            if device_direction(setting.key).is_some() {
                self.cancel_settings_device_scan();
            }
            self.overlay.settings_generation = self.overlay.settings_generation.wrapping_add(1);
            view.generation = self.overlay.settings_generation;
            self.refresh_settings_view(view, setting.key);
        } else {
            view.notice = self
                .notice
                .as_ref()
                .map(|(text, role, _)| (text.clone(), *role))
                .or_else(|| Some(("Setting could not be applied".into(), Role::Error)));
        }
    }

    fn open_collections(&mut self, view: &mut SettingsModal) {
        let Some(core) = self.core() else {
            view.notice = Some(("No active configuration.".into(), Role::Error));
            return;
        };
        match crate::ui::collection_settings::Editor::open(&core.paths.config_file(), &self.config)
        {
            Ok(e) => e.start(view),
            Err(e) => view.notice = Some((e.to_string(), Role::Error)),
        }
        self.overlay.settings_generation = self.overlay.settings_generation.wrapping_add(1);
        view.generation = self.overlay.settings_generation;
    }
    pub(super) async fn settings_click(&mut self, view: &mut SettingsModal, click: SettingsClick) {
        if self.jobs.switching.is_some() {
            if click == SettingsClick::Back && self.cancel_config_edit() {
                view.notice = self
                    .notice
                    .as_ref()
                    .map(|(text, role, _)| (text.clone(), *role));
                return;
            }
            if click != SettingsClick::Back {
                return;
            }
        }
        view.hitboxes.borrow_mut().clear();
        if crate::ui::collection_settings::click(view, &click) {
            self.overlay.settings_generation = self.overlay.settings_generation.wrapping_add(1);
            view.generation = self.overlay.settings_generation;
            return;
        }
        match click {
            SettingsClick::Tab(tab) if view.panel.is_none() => {
                view.tab = tab;
                view.filter.clear();
                view.selected = 0;
                view.notice = None;
            }
            SettingsClick::Row(key) if view.panel.is_none() => {
                let Some(index) = view.visible().iter().position(|row| row.key == key) else {
                    return;
                };
                view.selected = index;
                if key == "/settings provider" {
                    self.open_provider_setup();
                    return;
                }
                if key == crate::ui::collection_settings::KEY {
                    self.open_collections(view);
                } else if key == "/settings where" {
                    self.overlay.settings_generation =
                        self.overlay.settings_generation.wrapping_add(1);
                    view.generation = self.overlay.settings_generation;
                    view.panel = Some(SettingsPanel::Info {
                        text: self.settings_where_text(),
                        scroll: 0,
                    });
                } else if let Some(setting) = settings::find(&key) {
                    if setting.kind == Kind::Bool {
                        let on = settings::current(&self.config, setting).and_then(|v| v.as_bool())
                            == Some(true);
                        self.save_settings_panel(view, setting, if on { "false" } else { "true" })
                            .await;
                    } else {
                        self.open_setting_panel(view, setting);
                    }
                }
            }
            SettingsClick::Choice(index) => {
                let Some(panel @ SettingsPanel::Choices { key, .. }) = view.panel.as_ref() else {
                    return;
                };
                let Some(setting) = settings::find(key) else {
                    return;
                };
                let Some(choice) = panel.filtered_choices().get(index).cloned().cloned() else {
                    return;
                };
                if choice.edit {
                    self.overlay.settings_generation =
                        self.overlay.settings_generation.wrapping_add(1);
                    view.generation = self.overlay.settings_generation;
                    view.panel = Some(SettingsPanel::Text {
                        key: setting.key.into(),
                        text: self.selected_setting_text(setting),
                    });
                } else if let Some(raw) = choice.raw {
                    self.save_settings_panel(view, setting, &raw).await;
                }
            }
            SettingsClick::Save | SettingsClick::Reset => {
                let Some(SettingsPanel::Text { key, text }) = view.panel.as_ref() else {
                    return;
                };
                let Some(setting) = settings::find(key) else {
                    return;
                };
                if click == SettingsClick::Save && text.secret && text.raw().trim().is_empty() {
                    view.notice = Some((
                        "Enter a replacement key, or use Restore default to clear it.".into(),
                        Role::Warning,
                    ));
                    return;
                }
                let raw = if click == SettingsClick::Reset {
                    "-".into()
                } else if matches!(setting.kind, Kind::Text | Kind::Secret) {
                    let draft = text.raw();
                    if setting.key == "model.model" {
                        draft
                    } else {
                        format!("\"{draft}\"")
                    }
                } else {
                    text.raw()
                };
                self.save_settings_panel(view, setting, &raw).await;
            }
            SettingsClick::Back => {
                if view
                    .panel
                    .as_ref()
                    .and_then(SettingsPanel::key)
                    .and_then(device_direction)
                    .is_some()
                {
                    self.cancel_settings_device_scan();
                }
                self.restore_previewed_theme();
                let key = view
                    .selected_row()
                    .map(|r| r.key.clone())
                    .unwrap_or_default();
                self.overlay.settings_generation = self.overlay.settings_generation.wrapping_add(1);
                view.generation = self.overlay.settings_generation;
                self.refresh_settings_view(view, &key);
                view.notice = None;
            }
            _ => {}
        }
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

    /// Validate, apply to the running session, then save to the global
    /// config. Nothing is saved when the value cannot be applied.
    pub(super) async fn settings_set(&mut self, setting: &'static Setting, raw: &str) -> bool {
        if self.jobs.switching.is_some() {
            self.set_notice(
                "A configuration change is still loading; retry when it finishes.",
                Role::Warning,
            );
            return false;
        }
        let value = match settings::parse(setting, raw, &self.config) {
            Ok(value) => value,
            Err(error) => {
                self.set_notice(error.to_string(), Role::Error);
                return false;
            }
        };
        if setting.apply == Apply::Rebuild
            && (self.turn.turn_active
                || self.talk_media.active()
                || self.talk_media.is_output_open())
        {
            self.set_notice(
                "Finish current work before changing the configuration.",
                Role::Warning,
            );
            return false;
        }
        let bound = settings::credential_binding::is_binding(setting.key);
        if bound && (!self.talk_setup_available() || self.talk_media.is_output_open()) {
            self.set_notice(
                "Finish or cancel current work before changing credential settings.",
                Role::Warning,
            );
            return false;
        }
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
        let binding = if bound {
            let Some(path) = self.core().map(|core| core.paths.config_file()) else {
                return false;
            };
            let result = settings::credential_binding::Snapshot::capture(
                &path,
                self.trusted_project_config().as_deref(),
            )
            .and_then(|snapshot| {
                snapshot.validate_scalar(setting.key, value.as_ref(), &next)?;
                Ok(snapshot)
            });
            match result {
                Ok(snapshot) => Some(snapshot),
                Err(error) => {
                    self.set_notice(error.to_string(), Role::Error);
                    return false;
                }
            }
        } else {
            None
        };
        if setting.apply == Apply::Rebuild
            && let Some(snapshot) = binding.clone()
        {
            // Keep the field editor and masked draft visible while readiness
            // probes run. Nothing is written or installed until the result's CAS.
            self.jobs.credential_edit = Some(PendingCredential {
                snapshot,
                value,
                setting,
            });
            self.jobs.config_edit_generation = self.jobs.config_edit_generation.wrapping_add(1);
            self.spawn_rebuild(
                Switch::Credential(setting.key, self.jobs.config_edit_generation),
                next,
            );
            return false;
        }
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
                if self.runtime.is_none() {
                    return false;
                }
                if let Some(snapshot) = &binding
                    && let Err(error) =
                        snapshot.save_key(setting.key, value.clone(), setting.is_secret())
                {
                    self.set_notice(
                        format!("{}: nothing applied or saved: {error}", setting.key),
                        Role::Error,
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
                // Credential edits already use their stricter CAS path above.
                // Other settings also prepare their provider/surface/prompt
                // away from the event loop, and persist only after commit.
                self.jobs.setting_edit = Some(PendingSetting { value, setting });
                self.jobs.config_edit_generation = self.jobs.config_edit_generation.wrapping_add(1);
                self.spawn_rebuild(
                    Switch::Setting(setting.key, self.jobs.config_edit_generation),
                    next,
                );
                return false;
            }
            Apply::Permission => {
                let mode = next.permissions.mode;
                let Some(core) = self.core().cloned() else {
                    return false;
                };
                let current = core.permissions.mode();
                if current != mode
                    && (current == crate::policy::PermissionMode::Plan
                        || mode == crate::policy::PermissionMode::Plan)
                {
                    self.spawn_permission_switch(ModeChange {
                        mode,
                        plan: (mode == crate::policy::PermissionMode::Plan).then_some("entered"),
                        persist: Some(value.is_none()),
                    });
                    return false;
                }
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
        // Bound Omni fields were saved under the destination CAS before
        // changing the in-memory media configuration above.
        let saved = if binding.is_some() {
            Ok(())
        } else {
            Config::save_key(&path, setting.key, value, setting.is_secret())
        };
        match saved {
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

    pub(super) fn cancel_config_edit(&mut self) -> bool {
        let notice = match self.jobs.switching {
            Some(Switch::Credential(..)) => {
                "Credential check cancelled · draft kept, nothing saved or applied"
            }
            Some(Switch::Setting(..)) => {
                "Setting check cancelled · draft kept, nothing saved or applied"
            }
            Some(Switch::Login(..)) => "Login cancelled · nothing saved or applied",
            _ => return false,
        };
        if let Some(task) = self.jobs.config_edit_task.take() {
            task.abort();
        }
        self.jobs.credential_edit = None;
        self.jobs.setting_edit = None;
        self.jobs.switching = None;
        self.set_notice(notice, Role::Muted);
        if let Some(ModalData::Settings(view)) = &mut self.overlay.modal {
            view.notice = self
                .notice
                .as_ref()
                .map(|(text, role, _)| (text.clone(), *role));
        }
        true
    }

    pub(super) fn finish_setting_edit(
        &mut self,
        key: &str,
        edit: PendingSetting,
        result: std::result::Result<app::PreparedRebuild, String>,
    ) {
        let setting = edit.setting;
        let result = result.and_then(|prepared| {
            let current = self.core().ok_or("No running configuration")?;
            let skills = indexed_skill_choices(prepared.skills());
            let core = prepared
                .commit(current)
                .map_err(|error| format!("{error:#}"))?;
            Ok((core, skills))
        });
        let saved = match result {
            Ok((core, skills)) => {
                self.apply_core(core);
                self.completion.completion_sources.skills = skills;
                self.completion.completion_sources.endpoint = self.config.model.endpoint.clone();
                self.completion.completion_sources.profiles = self
                    .config
                    .profiles
                    .iter()
                    .map(|(name, data)| {
                        (name.clone(), data.description.clone().unwrap_or_default())
                    })
                    .collect();
                self.completion.completion_cache.replace(None);
                let applied =
                    settings::display(setting, settings::current(&self.config, setting).as_ref());
                let path = self.core().unwrap().paths.config_file();
                match Config::save_key(&path, setting.key, edit.value, setting.is_secret()) {
                    Ok(()) => {
                        let notes = self.setting_notes(setting);
                        if notes.is_empty() {
                            self.set_notice(format!("{key} = {applied} (saved)"), Role::Success);
                        } else {
                            self.set_notice(
                                format!("{key} = {applied} (saved; {})", notes.join("; ")),
                                Role::Warning,
                            );
                        }
                        true
                    }
                    Err(error) => {
                        self.set_notice(
                            format!("{key} = {applied} for this session; not saved: {error:#}"),
                            Role::Warning,
                        );
                        false
                    }
                }
            }
            Err(error) => {
                self.set_notice(
                    format!("{key}: not applied, not saved: {error}"),
                    Role::Error,
                );
                false
            }
        };
        self.finish_setting_panel(key, saved);
    }

    pub(super) fn finish_credential_edit(
        &mut self,
        key: &str,
        edit: PendingCredential,
        result: std::result::Result<app::PreparedRebuild, String>,
    ) {
        let setting = edit.setting;
        let result = result.map_err(anyhow::Error::msg).and_then(|prepared| {
            let current = self.core().context("No running configuration")?;
            let skills = indexed_skill_choices(prepared.skills());
            let core = prepared.commit_with(current, || {
                edit.snapshot
                    .save_key(edit.setting.key, edit.value, edit.setting.is_secret())
            })?;
            Ok((core, skills))
        });
        let saved = match result {
            Ok((core, skills)) => {
                let changed = core.config.model.endpoint != self.config.model.endpoint
                    || core.config.model.api_key != self.config.model.api_key;
                self.apply_core(core);
                self.completion.completion_sources.skills = skills;
                self.completion.completion_sources.endpoint = self.config.model.endpoint.clone();
                self.completion.completion_cache.replace(None);
                if changed {
                    self.install_models(Vec::new());
                    self.spawn_models_refresh();
                }
                let applied =
                    settings::display(setting, settings::current(&self.config, setting).as_ref());
                let notes = self.setting_notes(setting);
                if notes.is_empty() {
                    self.set_notice(format!("{key} = {applied} (saved)"), Role::Success);
                } else {
                    self.set_notice(
                        format!("{key} = {applied} (saved; {})", notes.join("; ")),
                        Role::Warning,
                    );
                }
                true
            }
            Err(error) => {
                self.set_notice(
                    format!("{key}: not applied, not saved: {error}"),
                    Role::Error,
                );
                false
            }
        };
        self.finish_setting_panel(key, saved);
    }

    fn finish_setting_panel(&mut self, key: &str, saved: bool) {
        if matches!(&self.overlay.modal, Some(ModalData::Settings(view)) if
            view.panel.as_ref().and_then(SettingsPanel::key) == Some(key) ||
            (view.panel.is_none() && view.selected_row().is_some_and(|row| row.key == key)))
            && let Some(ModalData::Settings(mut view)) = self.overlay.modal.take()
        {
            if saved {
                self.overlay.settings_generation = self.overlay.settings_generation.wrapping_add(1);
                view.generation = self.overlay.settings_generation;
                self.refresh_settings_view(&mut view, key);
            } else {
                view.notice = self
                    .notice
                    .as_ref()
                    .map(|(text, role, _)| (text.clone(), *role));
            }
            self.overlay.modal = Some(ModalData::Settings(view));
        }
    }

    /// `/settings where`: the files behind the settings and the collections
    /// that are edited there or through their own commands.
    fn settings_where_text(&self) -> String {
        let Some(core) = self.core().cloned() else {
            return "No active runtime".into();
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
            "Collections (Settings → Files → Manage collections)".to_string(),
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
        lines.join("\n")
    }
}

fn device_direction(key: &str) -> Option<DeviceDirection> {
    match key {
        "omni.input_device" => Some(DeviceDirection::Input),
        "omni.output_device" => Some(DeviceDirection::Output),
        _ => None,
    }
}

/// A duplicate native name cannot identify one device; never offer it as a
/// selectable explicit override. Auto still follows the OS default.
fn device_choices(
    current: &str,
    result: Result<Vec<AudioDevice>, String>,
) -> (Vec<SettingChoice>, usize, String) {
    let mut items = vec![SettingChoice::value(
        "Auto · system default",
        if current.is_empty() { "in use" } else { "" },
        "\"\"",
    )];
    let mut selected = 0;
    let mut detail = String::new();
    match result {
        Ok(devices) => {
            for device in &devices {
                if device.name.is_empty()
                    || devices
                        .iter()
                        .filter(|candidate| candidate.name == device.name)
                        .count()
                        != 1
                {
                    continue;
                }
                if device.name == current {
                    selected = items.len();
                }
                let note = match (device.is_default, device.name == current) {
                    (true, true) => "system default · in use",
                    (true, false) => "system default",
                    (false, true) => "in use",
                    _ => "",
                };
                items.push(SettingChoice::value(
                    device.name.clone(),
                    note,
                    format!("\"{}\"", device.name),
                ));
            }
            if items.len() == 1 {
                detail.push_str("No uniquely named devices are available. ");
            }
            if devices.iter().any(|d| {
                d.name.is_empty() || devices.iter().filter(|c| c.name == d.name).count() > 1
            }) {
                detail.push_str("Ambiguous device names are omitted. ");
            }
        }
        Err(error) => {
            detail.push_str(&format!("Audio device discovery unavailable: {error}. "));
        }
    }
    if !current.is_empty() && selected == 0 {
        detail.push_str("Saved device is unavailable; choose Auto or another device. ");
    }
    detail.push_str("Selecting a device does not start capture or playback.");
    (items, selected, detail)
}

#[cfg(test)]
mod contained_device_tests {
    use super::*;

    #[test]
    fn device_choices_are_exact_unique_and_auto_survives_absence() {
        let devices = vec![
            AudioDevice {
                name: "default".into(),
                is_default: true,
            },
            AudioDevice {
                name: "  USB mic  ".into(),
                is_default: false,
            },
            AudioDevice {
                name: "duplicate".into(),
                is_default: false,
            },
            AudioDevice {
                name: "duplicate".into(),
                is_default: false,
            },
        ];
        let (items, selected, detail) = device_choices("duplicate", Ok(devices));
        assert_eq!(selected, 0);
        assert_eq!(items.len(), 3);
        assert!(detail.contains("Ambiguous") && detail.contains("unavailable"));
        for item in &items {
            let value = settings::parse(
                settings::find("omni.input_device").unwrap(),
                item.raw.as_ref().unwrap(),
                &Config::builtin(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                value.as_str().unwrap(),
                if item.label.starts_with("Auto") {
                    ""
                } else {
                    &item.label
                }
            );
        }
        let (items, at, detail) = device_choices("missing", Err("feature disabled".into()));
        assert_eq!(items.len(), 1);
        assert_eq!(at, 0);
        assert!(detail.contains("feature disabled") && detail.contains("Saved device"));
    }
}
