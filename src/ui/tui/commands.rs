//! Slash commands: `/model`, `/login`, `/theme`, `/resume`, `/workflow`,
//! `/sec`, and the rest. Each `command_*` method runs one command.

use super::*;

// Never Debug this value: the proposed connection and the CAS snapshot
// contain credentials. It travels only through the private background event.
pub(super) struct PreparedLogin {
    prepared: app::PreparedRebuild,
    models: Vec<String>,
    connection: crate::config::ModelConfig,
    binding: crate::settings::credential_binding::Snapshot,
    write_key: bool,
}

impl App {
    pub(super) async fn run_command(&mut self, text: &str) {
        let body = text.trim().trim_start_matches('/');
        let (name, rest) = match body.find(char::is_whitespace) {
            Some(position) => (&body[..position], body[position..].trim()),
            None => (body, ""),
        };
        if self.turn.turn_active && !runs_during_turn(text) {
            self.set_notice(
                "cancel the running turn first (Esc) before using this command",
                Role::Warning,
            );
            return;
        }

        if self.cancel_git_command(name, rest).await {
            return;
        }
        if self.jobs.switching.is_some() && command_waits_for_switch(text) {
            self.set_notice(
                "a switch is still loading; try again when it finishes",
                Role::Warning,
            );
            return;
        }

        // Commands other than view switches operate on the ordinary chat
        // transcript (notes, pickers, settings). Do not hide the command's
        // output or leave a microphone running when invoking them.
        if !matches!(complete::canonical_command(name), "talk" | "chat") {
            self.leave_talk();
        }
        match complete::canonical_command(name) {
            "talk" if rest.is_empty() => self.command_talk(),
            // The setup picker is read-only; neither opening it nor changing
            // only the Omni transport changes command completion sources.
            // Keep the explicit configuration rebuild/save in settings_set,
            // but do not rescan skills/themes/workflows on the input thread.
            "talk" if rest == "setup" => return self.command_talk_setup(),
            "talk" if rest.starts_with("setup ") => {
                return self
                    .command_talk_protocol(rest["setup ".len()..].trim())
                    .await;
            }
            "talk" if rest == "vision" => return self.command_vision(),
            "talk" => self.command_talk_media(rest),
            "chat" => self.leave_talk(),
            "help" => self.command_help(rest),
            "quit" => self.request_git_safe_quit(),
            "model" => {
                // Opening the picker is read-only; choosing a model starts
                // an async rebuild. Neither should scan unrelated completion
                // sources on the key path before displaying its feedback.
                self.command_model(rest).await;
                return;
            }
            "login" if rest == "setup" => return self.open_provider_setup(),
            "settings" if rest == "provider" => return self.open_provider_setup(),
            "login" => {
                self.command_login(rest).await;
                if rest.is_empty() {
                    // Showing connection status does not change any
                    // completion source. Never scan unrelated skills/themes/
                    // workflows just to display this read-only command.
                    return;
                }
            }
            "profile" => self.command_profile(rest).await,
            "theme" => self.command_theme(rest),
            "settings" => {
                self.command_settings(rest).await;
                // The Omni options and focused list are local settings.
                // They do not change unrelated completion sources, and
                // refreshing those could block while reading skills.
                if self.jobs.switching.is_some()
                    || self
                        .overlay
                        .modal
                        .as_ref()
                        .is_some_and(|modal| matches!(modal, ModalData::Settings(_)))
                    || rest == "omni"
                    || rest
                        .split_whitespace()
                        .next()
                        .and_then(crate::settings::find)
                        .is_some_and(|setting| setting.apply == crate::settings::Apply::Omni)
                {
                    return;
                }
            }
            "tree" => self.command_tree(),
            "bonk" => self.command_bonk(rest),
            "rewind" => self.command_rewind(rest),
            "fork" => self.command_fork(),
            "init" => self.command_init(),
            "new" => self.command_new().await,
            "resume" => self.command_resume(rest).await,
            "sessions" => self.command_sessions(),
            "compact" => self.command_compact(),
            "commit" => self.command_commit(rest).await,
            "pr" => self.command_pr(rest).await,
            "plan" => self.command_plan(rest).await,
            "permissions" => self.command_permissions(rest).await,
            "tools" => self.command_tools(),
            "mcp" => self.command_mcp(),
            "skill" => self.command_skill(rest),
            "workflow" => self.command_workflow(rest).await,
            "sec" => self.command_sec(rest),
            "trust" => self.command_trust(rest).await,
            "verify" => self.command_verify(rest).await,
            "export" => self.command_export(rest),
            "clear" => self.command_clear(),
            "copy" => self.command_copy(rest),
            "scrollback" => self.command_scrollback(),
            "debug" => {
                self.debug = !self.debug;
                self.set_notice(
                    if self.debug {
                        "debug panel on"
                    } else {
                        "debug panel off"
                    },
                    Role::Muted,
                );
            }
            other => self.unknown_command(other),
        }
        // Read-only commands, unknown commands and permission decisions do
        // not discover new themes/workflows/skills. A successful background
        // rebuild installs the skill index it actually used.
        if self.jobs.switching.is_none()
            && matches!(
                complete::canonical_command(name),
                "new"
                    | "resume"
                    | "sessions"
                    | "trust"
                    | "workflow"
                    | "profile"
                    | "settings"
                    | "login"
                    | "init"
                    | "theme"
                    | "skill"
            )
        {
            self.refresh_completion_sources(matches!(name, "new" | "resume" | "sessions"), false);
        }
    }

    pub(super) fn command_help(&mut self, topic: &str) {
        let topic = complete::canonical_command(topic.trim().trim_start_matches('/'));
        if topic.is_empty() {
            self.transcript.push_note("help", help_text(), false);
            return;
        }
        match find_command(topic) {
            Some(command) => {
                self.transcript.push_note(
                    "help",
                    format!(
                        "/{} — {}\nusage: {}",
                        command.name,
                        command.summary,
                        command.usage()
                    ),
                    false,
                );
            }
            None => self.unknown_command(topic),
        }
    }

    /// Open a picker modal, or say there is nothing to pick.
    pub(super) fn open_picker(&mut self, picker: PickerModal, empty: &str) {
        if picker.items.is_empty() {
            self.set_notice(empty.to_string(), Role::Muted);
            return;
        }
        let mut modal = ModalData::Picker(picker);
        modal.ensure_visible(15);
        self.overlay.modal = Some(modal);
    }

    pub(super) fn unknown_command(&mut self, name: &str) {
        let available: Vec<String> = COMMANDS
            .iter()
            .map(|command| format!("/{}", command.name))
            .collect();
        self.transcript.push_note(
            "unknown command",
            format!(
                "/{name} is not a command.\nAvailable: {}",
                available.join(" ")
            ),
            true,
        );
        self.set_notice(format!("unknown command /{name}; try /help"), Role::Error);
    }

    pub(super) async fn command_model(&mut self, name: &str) {
        let name = name.trim();
        if !name.is_empty() {
            let mut parts = name.split_whitespace();
            let model = parts.next().unwrap_or_default();
            let preset = parts.next();
            if parts.next().is_some() {
                self.set_notice("usage: /model <name> [model-profile]", Role::Error);
                return;
            }
            if let Some(preset) = preset {
                if !self.config.model_profiles.contains_key(preset) {
                    let available: Vec<&str> = self
                        .config
                        .model_profiles
                        .keys()
                        .map(String::as_str)
                        .collect();
                    self.set_notice(
                        format!(
                            "unknown model profile {preset:?}; available: {}",
                            available.join(", ")
                        ),
                        Role::Error,
                    );
                    return;
                }
                self.switch_model_with(model, Some(preset)).await;
            } else {
                self.switch_model(model).await;
            }
            return;
        }
        let Some(core) = self.core() else {
            return;
        };
        let current = if core.logged_in() {
            core.model.provider.model().to_string()
        } else {
            String::new()
        };
        // Even a cold picker accepts filtering and Esc while the request runs.
        let picker = PickerModal::new(
            "model",
            "Models",
            model_items(&self.completion.completion_sources.models),
            current,
        )
        .with_subtitle(core.config.model.endpoint.clone());
        let mut modal = ModalData::Picker(picker);
        modal.ensure_visible(15);
        self.overlay.modal = Some(modal);
        self.spawn_models_refresh();
    }

    pub(super) fn finish_models_refresh(
        &mut self,
        result: std::result::Result<Vec<String>, String>,
    ) {
        let error = match result {
            Ok(models) => {
                if models == self.completion.completion_sources.models && !models.is_empty() {
                    return;
                }
                self.install_models(models);
                None
            }
            Err(error) => Some(error),
        };
        let Some(modal) = &mut self.overlay.modal else {
            return;
        };
        let ModalData::Picker(view) = modal else {
            return;
        };
        if view.command != "model" {
            return;
        }
        let models = &self.completion.completion_sources.models;
        if !models.is_empty() {
            // Failed refreshes leave usable cached rows and selection intact.
            if error.is_none() {
                let items = model_items(models);
                if view.items.is_empty() && view.filter.is_empty() {
                    view.selected = items
                        .iter()
                        .position(|item| item.label == view.current)
                        .unwrap_or(0);
                    view.items = items;
                } else {
                    view.replace_items(items);
                }
                modal.ensure_visible(15);
            }
            return;
        }

        let current = if view.current.is_empty() {
            "(not set)"
        } else {
            &view.current
        };
        let mut lines = vec![
            format!("endpoint: {}", view.subtitle),
            format!("model: {current}"),
        ];
        if let Some(error) = error {
            lines.push(format!("cannot list models: {error}"));
            lines
                .push("Start the server, or open /login setup to connect another provider.".into());
        } else {
            lines.push("available models: (the endpoint reports none)".into());
            lines.push("load a model, then run /model again".into());
        }
        self.overlay.modal = None;
        self.transcript.push_note("models", lines.join("\n"), false);
    }

    /// Switch the active model for this session; the saved config is
    /// untouched. The rebuild (which may wait for the server to load the
    /// model) runs in the background.
    pub(super) async fn switch_model(&mut self, name: &str) {
        self.switch_model_with(name, None).await;
    }

    /// Switch model and optionally pin a sampler preset (`/model <name>
    /// <model-profile>`). Auto matching still applies when no preset is given.
    pub(super) async fn switch_model_with(&mut self, name: &str, preset: Option<&str>) {
        if self
            .core()
            .is_some_and(|core| core.logged_in() && core.model.provider.model() == name)
            && preset.is_none()
        {
            self.set_notice(format!("model: {name} (unchanged)"), Role::Muted);
            return;
        }
        let mut config = self.config.clone();
        config.model.model = name.to_string();
        if let Some(preset) = preset {
            config.model_profile_override = Some(preset.to_string());
        }
        self.spawn_rebuild(Switch::Model(name.to_string()), config);
    }

    pub(super) async fn command_login(&mut self, rest: &str) {
        let Some(core) = self.core().cloned() else {
            return;
        };
        let mut parts = rest.split_whitespace();
        let Some(endpoint) = parts.next() else {
            self.transcript
                .push_note("login", login_status(&core), false);
            return;
        };
        let model = parts.next();
        let api_key = parts.next();
        if parts.next().is_some() {
            self.set_notice(
                "Open /login setup for a guided connection, or /help login for advanced syntax.",
                Role::Error,
            );
            return;
        }
        if self.jobs.switching.is_some() || self.turn.turn_active || self.talk_media.active() {
            self.set_notice(
                "Finish current work before changing the connection.",
                Role::Warning,
            );
            return;
        }
        // Same credential-free URL validation as the provider wizard. Do not
        // include an invalid URL (which may itself contain a key) in notices.
        let endpoint = match crate::ui::provider_setup::endpoint(endpoint) {
            Ok(endpoint) => endpoint,
            Err(error) => {
                self.set_notice(error, Role::Error);
                return;
            }
        };
        let mut candidate = self.config.clone();
        let endpoint_changed = crate::provider::endpoint_urls(&candidate.model.endpoint).api
            != crate::provider::endpoint_urls(&endpoint).api;
        candidate.model.endpoint = endpoint.clone();
        if endpoint_changed && model.is_none() {
            candidate.model.model.clear();
        }
        if endpoint_changed && api_key.is_none() {
            candidate.model.api_key.clear();
        }
        if let Some(model) = model {
            candidate.model.model = model.to_string();
        }
        if let Some(api_key) = api_key {
            candidate.model.api_key = if api_key == "-" {
                String::new()
            } else {
                api_key.to_string()
            };
        }

        // Ordinary credentials are replaced above, but an optional vision
        // key can inherit this endpoint independently of the chat key.
        // Keeping the same connection never flattens an environment or
        // trusted-project key into global TOML. An explicit replacement, or
        // an endpoint switch which clears the key, writes the complete pair.
        let write_key = api_key.is_some() || endpoint_changed;
        let path = core.paths.config_file();
        let project = self.trusted_project_config();
        let binding = crate::settings::guard_connection_transition(
            &self.config,
            &candidate,
            &path,
            project.as_deref(),
            write_key,
        )
        .and_then(|()| {
            let snapshot =
                crate::settings::credential_binding::Snapshot::capture(&path, project.as_deref())?;
            snapshot.validate_connection(&candidate, write_key)?;
            Ok(snapshot)
        });
        let binding = match binding {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.set_notice(error.to_string(), Role::Error);
                return;
            }
        };

        if !candidate.model.model.is_empty()
            && !super::provider_setup::valid_model(&candidate.model.model, &candidate.model.api_key)
        {
            self.set_notice(
                "Invalid model ID. Nothing was saved or applied.",
                Role::Error,
            );
            return;
        }

        // The endpoint probe and rebuild are deliberately both off the UI
        // thread. Candidate listing, config, and session receipts are never
        // published until the original destination snapshot commits.
        self.jobs.config_edit_generation = self.jobs.config_edit_generation.wrapping_add(1);
        let generation = self.jobs.config_edit_generation;
        let switch = Switch::Login(generation);
        self.set_notice(switch.label(), Role::Muted);
        self.jobs.switching = Some(switch);
        let tx = self.jobs.bg_tx.clone();
        let task = tokio::spawn(async move {
            let result = async {
                // Do not surface arbitrary server-controlled error text.
                binding.check_current().map_err(|error| format!("{error:#}"))?;
                let models = probe_endpoint_models(&candidate.model).await
                    .map_err(|_| "Cannot list models. Check the server URL, credential and connectivity.".to_owned())?;
                if models.iter().any(|id| !super::provider_setup::valid_model(id, &candidate.model.api_key)) {
                    return Err("The server returned an invalid model listing. Nothing changed.".into());
                }
                if candidate.model.model.trim().is_empty() {
                    match models.as_slice() {
                        [only] => candidate.model.model = only.clone(),
                        [] => return Err("Endpoint reports no models. Load a model or pass its ID.".into()),
                        _ => return Err(format!("Endpoint exposes multiple models:\n{}\nChoose one with /login <endpoint> <model>.", models.join("\n"))),
                    }
                } else if !models.is_empty() && !models.iter().any(|id| id == candidate.model.model.trim()) {
                    return Err(format!("Model not found. Available models:\n{}", models.join("\n")));
                }
                let connection = candidate.model.clone();
                let prepared = app::prepare_rebuild(&core, candidate).await
                    .map_err(|_| "Could not prepare the connection. Nothing was saved or applied.".to_owned())?;
                Ok(Box::new(PreparedLogin { prepared, models, connection, binding, write_key }))
            }.await;
            let _ = tx.send(BgEvent::LoginPrepared { generation, result });
        });
        self.jobs.config_edit_task = Some(task.abort_handle());
    }

    pub(super) fn finish_explicit_login(
        &mut self,
        result: std::result::Result<Box<PreparedLogin>, String>,
    ) {
        let result = result.and_then(|candidate| {
            let current = self.core().ok_or("No running configuration")?;
            let PreparedLogin {
                prepared,
                models,
                connection,
                binding,
                write_key,
            } = *candidate;
            let skills = indexed_skill_choices(prepared.skills());
            let rebuilt = prepared
                .commit_with(current, || binding.save_connection(&connection, write_key))
                .map_err(|error| format!("{error:#}"))?;
            Ok((rebuilt, models, skills))
        });
        let (rebuilt, models, skills) = match result {
            Ok(result) => result,
            Err(error) => {
                self.transcript.push_note(
                    "login",
                    format!("login failed · not applied, not saved: {error}"),
                    true,
                );
                self.set_notice(
                    "Login failed · not applied, not saved; see login details",
                    Role::Error,
                );
                return;
            }
        };
        self.apply_core(rebuilt);
        self.install_models(models);
        self.completion.completion_sources.endpoint = self.config.model.endpoint.clone();
        self.completion.completion_sources.skills = skills;
        self.completion.completion_sources.profiles = self
            .config
            .profiles
            .iter()
            .map(|(name, data)| (name.clone(), data.description.clone().unwrap_or_default()))
            .collect();
        self.completion.completion_cache.replace(None);
        let endpoint = &self.config.model.endpoint;
        let model = self.config.model.model.clone();
        let path = self.core().unwrap().paths.config_file();
        let key_state = if self.config.model.api_key.is_empty() {
            "not set"
        } else {
            "set"
        };
        self.transcript.push_note(
            "login",
            format!(
                "endpoint: {endpoint}\nmodel: {model}\napi key: {key_state}\nsaved: {}",
                path.display()
            ),
            false,
        );
        self.set_notice(format!("logged in · {model} · saved"), Role::Success);
    }

    /// Persist one `[ui]` setting to the global config.
    pub(super) fn persist_ui_setting(&self, key: &str, value: toml::Value) -> Result<PathBuf> {
        let core = self.core().context("no runtime")?;
        let path = core.paths.config_file();
        Config::save_ui_setting(&path, key, value)?;
        Ok(path)
    }

    /// Persist the profile a later run starts with; `--profile` and
    /// `TOT_PROFILE` still win for this run.
    pub(super) fn persist_default_profile(&self, name: &str) -> Result<PathBuf> {
        let core = self.core().context("no runtime")?;
        let path = core.paths.config_file();
        Config::save_default_profile(&path, name)?;
        Ok(path)
    }

    /// Success notice for a saved `default_profile`, naming a startup
    /// override that still applies to this run.
    pub(super) fn profile_saved_notice(&self, name: &str) -> String {
        if self.profile_override {
            format!("profile: {name} (saved; --profile/TOT_PROFILE wins this run)")
        } else {
            format!("profile: {name} (saved)")
        }
    }

    pub(super) async fn command_profile(&mut self, name: &str) {
        if name.is_empty() {
            let items = self
                .config
                .profiles
                .iter()
                .map(|(profile, data)| {
                    PickItem::run(
                        "profile",
                        profile.clone(),
                        data.description.clone().unwrap_or_default(),
                    )
                })
                .collect();
            let picker = PickerModal::new(
                "profile",
                "Profiles",
                items,
                self.config.profile_name().to_string(),
            );
            self.open_picker(picker, "no profiles are configured");
            return;
        }
        if !self.config.profiles.contains_key(name) {
            let available: Vec<String> = self.config.profiles.keys().cloned().collect();
            let message = format!(
                "unknown profile {name:?}; available: {}",
                available.join(", ")
            );
            self.set_notice(message, Role::Error);
            return;
        }
        if self.config.profile_name() == name {
            match self.persist_default_profile(name) {
                Ok(_) => {
                    self.config.default_profile = name.to_string();
                    let notice = self.profile_saved_notice(name);
                    self.set_notice(notice, Role::Success);
                }
                Err(error) => self.set_notice(
                    format!("profile: {name}; not saved: {error}"),
                    Role::Warning,
                ),
            }
            return;
        }
        let mut config = self.config.clone();
        config.profile_name = name.to_string();
        self.spawn_rebuild(Switch::Profile(name.to_string()), config);
    }

    /// `/plan`: enter plan mode, or show the plan; `/plan approve` restores
    /// the previous mode and tool set; `/plan exit` discards the plan.
    pub(super) async fn command_plan(&mut self, rest: &str) {
        let Some(core) = self.core().cloned() else {
            return;
        };
        let permissions = core.permissions.clone();
        let in_plan = permissions.mode() == crate::policy::PermissionMode::Plan;
        let (mode, plan) = match rest.trim() {
            "" if in_plan => {
                let plan = core
                    .session
                    .lock()
                    .ok()
                    .and_then(|session| crate::tools::todo::latest_plan(&session));
                let text = match plan {
                    Some((status, tasks)) if !tasks.is_empty() => {
                        let mut text = format!("{status}:");
                        for (index, task) in tasks.iter().enumerate() {
                            text.push_str(&format!("\n{}. {task}", index + 1));
                        }
                        text.push_str("\n\n/plan approve applies it · /plan exit discards it");
                        text
                    }
                    _ => "plan mode is active; no plan yet. Describe the task; the model must answer with a todo plan.".into(),
                };
                self.transcript.push_note("plan", text, false);
                return;
            }
            "" => (crate::policy::PermissionMode::Plan, Some("entered")),
            "approve" | "exit" if !in_plan => {
                self.set_notice("plan mode is not active; /plan enters it", Role::Muted);
                return;
            }
            "approve" => (permissions.mode_after_plan(), Some("approved")),
            "exit" => (permissions.mode_after_plan(), Some("discarded")),
            _ => {
                self.set_notice(
                    find_command("plan")
                        .map(SlashCommand::usage)
                        .unwrap_or_default(),
                    Role::Error,
                );
                return;
            }
        };
        self.spawn_permission_switch(ModeChange {
            mode,
            plan,
            persist: None,
        });
    }

    pub(super) fn spawn_permission_switch(&mut self, change: ModeChange) {
        if self.turn.turn_active || self.jobs.switching.is_some() {
            self.set_notice(
                "Finish current work before changing permission mode.",
                Role::Warning,
            );
            return;
        }
        let mut config = self.config.clone();
        config.permissions.mode = change.mode;
        self.spawn_rebuild(Switch::Permission(change), config);
    }

    pub(super) fn finish_permission_switch(
        &mut self,
        change: ModeChange,
        result: std::result::Result<app::PreparedRebuild, String>,
    ) {
        use crate::policy::PermissionMode;
        let result = result.and_then(|prepared| {
            let current = self.core().ok_or("no running configuration")?;
            let skills = indexed_skill_choices(prepared.skills());
            prepared
                .commit(current)
                .map(|core| (core, skills))
                .map_err(|e| format!("{e:#}"))
        });
        let (core, skills) = match result {
            Ok(result) => result,
            Err(error) => {
                self.set_notice(format!("permission change failed: {error}"), Role::Error);
                self.finish_permission_settings_switch(false);
                return;
            }
        };
        // Candidate and session were validated. Mode and tool surface become
        // visible together, with no await or event processing between them.
        let permissions = &core.permissions;
        if change.mode == PermissionMode::Plan {
            permissions.enter_plan();
        } else {
            if permissions.mode() == PermissionMode::Plan {
                permissions.leave_plan();
            }
            permissions.set_mode(change.mode);
        }
        if let Ok(mut session) = core.session.lock() {
            let entry = match change.plan {
                Some("approved" | "discarded") => {
                    crate::tools::todo::plan_entry(&session, change.plan.unwrap())
                }
                _ => crate::session::CustomData::new("permission-mode")
                    .with("mode", change.mode.label())
                    .with(
                        "source",
                        if change.plan.is_some() {
                            "/plan"
                        } else {
                            "/permissions"
                        },
                    ),
            };
            if let Err(error) = session.append(EntryKind::Custom(entry)) {
                tracing::warn!(%error, "cannot record the permission-mode change");
            }
        }
        self.apply_core(core);
        self.completion.completion_sources.skills = skills;
        self.completion.completion_cache.replace(None);
        if change.mode.explicit_only() && change.plan.is_none() {
            self.transcript.push_note(
                "session warning",
                format!("{}: {}", change.mode.label(), change.mode.description()),
                false,
            );
        }
        let notice = match change.plan {
            Some("entered") => {
                "plan mode: read-only tools; the next turn must produce a todo plan".to_owned()
            }
            Some("approved") => "plan approved: the previous mode and tools are back".to_owned(),
            Some("discarded") => "plan discarded: the previous mode and tools are back".to_owned(),
            _ => format!(
                "permissions: {} — {}",
                change.mode.label(),
                change.mode.description()
            ),
        };
        self.set_notice(
            notice,
            if change.mode.explicit_only() && change.plan.is_none() {
                Role::Warning
            } else {
                Role::Success
            },
        );
        let mut saved = true;
        if let Some(reset) = change.persist {
            let path = self.core().unwrap().paths.config_file();
            let value = (!reset).then(|| toml::Value::String(change.mode.label().to_owned()));
            match Config::save_key(&path, "permissions.mode", value, false) {
                Ok(()) => self.set_notice(
                    format!("permissions.mode = {} (saved)", change.mode.label()),
                    Role::Success,
                ),
                Err(error) => {
                    saved = false;
                    self.set_notice(
                        format!(
                            "permissions.mode = {} for this session; not saved: {error:#}",
                            change.mode.label()
                        ),
                        Role::Warning,
                    );
                }
            }
        }
        self.finish_permission_settings_switch(saved);
    }

    /// `/permissions`: pick or set what runs without asking. Levels are
    /// `normal`, `accept-edits`, `deny-all`, `skip-ask`, and `yolo`; plan
    /// mode keeps its own command.
    pub(super) async fn command_permissions(&mut self, rest: &str) {
        use crate::policy::PermissionMode;

        let argument = rest.trim();
        if argument.is_empty() {
            let Some(core) = self.core().cloned() else {
                return;
            };
            let current = core.permissions.mode();
            let items = PermissionMode::LEVELS
                .iter()
                .map(|mode| PickItem::run("permissions", mode.label(), mode.description()))
                .collect();
            let picker = PickerModal::new(
                "permissions",
                "Permissions · what runs without asking",
                items,
                current.label(),
            );
            self.open_picker(picker, "no permission levels");
            return;
        }
        if argument == "rules" {
            let Some(core) = self.core().cloned() else {
                return;
            };
            let text = permission_rules_text(
                &core.permissions.policy().summaries(),
                &core.permissions.session_rules(),
                &core.paths.config_file(),
            );
            self.transcript
                .push_note("permissions · rules".to_string(), text, false);
            self.transcript.scroll_end();
            return;
        }
        if let Some(which) = argument.strip_prefix("forget") {
            let Some(core) = self.core().cloned() else {
                return;
            };
            let which = which.trim();
            if which == "all" {
                let count = core.permissions.forget_session_approvals();
                self.set_notice(
                    format!("forgot {count} session pattern(s) and every approval this session"),
                    Role::Success,
                );
                return;
            }
            match which
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|index| core.permissions.forget_session_rule(index))
            {
                Some(rule) => self.set_notice(
                    format!("no longer allowed this session: {}", rule.label()),
                    Role::Success,
                ),
                None => self.set_notice(
                    "usage: /permissions forget <n|all> (numbers from /permissions rules)",
                    Role::Error,
                ),
            }
            return;
        }
        if argument == "why" {
            let Some(core) = self.core().cloned() else {
                return;
            };
            let text = permission_log_text(&core.permissions.recent());
            self.transcript
                .push_note("permissions · why".to_string(), text, false);
            self.transcript.scroll_end();
            return;
        }
        let Some(mode) = PermissionMode::parse(argument) else {
            self.set_notice(
                "permissions: normal, accept-edits, deny-all, skip-ask, yolo, why, rules, or forget <n|all>",
                Role::Error,
            );
            return;
        };
        if mode == PermissionMode::Plan {
            self.set_notice("plan mode has its own command: /plan", Role::Muted);
            return;
        }
        let already = self
            .core()
            .is_some_and(|core| core.permissions.mode() == mode);
        if mode.explicit_only() && !already {
            self.overlay.pending_mode_confirm = Some(mode);
            self.set_notice(
                if mode.unrestricted() {
                    "yolo removes every restriction (approvals, deny rules, provenance, destructive git guard): press y to confirm, any other key cancels"
                } else {
                    "skip-ask allows every call without asking (deny rules and guards still apply): press y to confirm, any other key cancels"
                },
                Role::Warning,
            );
            return;
        }
        self.set_permission_mode(mode).await;
    }

    /// Switch the session's permission level. The config file is never
    /// touched, and `skip-ask` / `yolo` are recorded in the session like
    /// their flags.
    pub(super) async fn set_permission_mode(&mut self, mode: crate::policy::PermissionMode) {
        // Direct confirmation keys cannot bypass the same fence as commands,
        // even if a stale frontend event survives a switch.
        if self.turn.turn_active || self.jobs.switching.is_some() {
            self.set_notice(
                "Finish current work before changing permission mode.",
                Role::Warning,
            );
            return;
        }
        let Some(core) = self.core().cloned() else {
            return;
        };
        let permissions = core.permissions.clone();
        let previous = permissions.mode();
        if previous == mode {
            self.set_notice(
                format!("permissions: {} (unchanged)", mode.label()),
                Role::Muted,
            );
            return;
        }
        if previous == crate::policy::PermissionMode::Plan
            || mode == crate::policy::PermissionMode::Plan
        {
            self.spawn_permission_switch(ModeChange {
                mode,
                plan: None,
                persist: None,
            });
            return;
        }
        permissions.set_mode(mode);
        if let Ok(mut session) = core.session.lock() {
            let entry = crate::session::CustomData::new("permission-mode")
                .with("mode", mode.label())
                .with("source", "/permissions");
            if let Err(error) = session.append(EntryKind::Custom(entry)) {
                tracing::warn!(%error, "cannot record the permission-mode change");
            }
        }
        if mode.explicit_only() {
            self.transcript.push_note(
                "session warning",
                format!("{}: {}", mode.label(), mode.description()),
                false,
            );
        }
        self.set_notice(
            format!("permissions: {} — {}", mode.label(), mode.description()),
            if mode.explicit_only() {
                Role::Warning
            } else {
                Role::Success
            },
        );
    }

    pub(super) async fn rebuild_core_with(&mut self, config: Config) -> Result<()> {
        let Some(old) = self.core().cloned() else {
            bail!("no runtime");
        };
        let core = app::rebuild_core(&old, config).await?;
        self.apply_core(core);
        Ok(())
    }

    /// Install a rebuilt core and refresh everything derived from it.
    pub(super) fn apply_core(&mut self, core: Arc<Core>) {
        if let Some(runtime) = &mut self.runtime {
            runtime.core = core.clone();
        }
        self.config = core.config.clone();
        self.header.model = core.model.provider.model().to_string();
        self.header.logged_in = core.logged_in();
        self.header.profile = self.config.profile_name().to_string();
        self.header.tool_mode = core.tool_mode_label().unwrap_or_default();
        self.header.trust = self.config.trust || self.options.trust;
        self.telemetry.window = core.effective_window().0;
        self.header.window = self.telemetry.window;
        self.telemetry.used_tokens = estimate_used(&core);
        self.header.used = self.telemetry.used_tokens;
        self.sync_banner();
    }

    pub(super) fn apply_theme_named(&mut self, name: &str) {
        let Some(paths) = self.core().map(|core| core.paths.clone()) else {
            return;
        };
        self.theme = Theme::load(
            name,
            &paths.themes_dir(),
            self.config.ui.color_mode,
            self.no_color,
        );
        self.config.ui.theme = name.to_string();
        self.input.apply_theme(&self.theme);
    }

    /// Undo a `/theme` picker's live preview when it closes without a pick.
    pub(super) fn restore_previewed_theme(&mut self) {
        if let Some(name) = self.overlay.theme_before_preview.take()
            && name != self.theme.name
        {
            self.apply_theme_named(&name);
        }
    }

    pub(super) fn command_theme(&mut self, argument: &str) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let paths = runtime.core.paths.clone();
        match argument {
            "" => {
                let current = self.theme.name.clone();
                let mut items = vec![PickItem::run(
                    "theme",
                    "save",
                    format!("write {current} to the config"),
                )];
                items.extend(
                    available_theme_names(&paths)
                        .into_iter()
                        .map(|name| PickItem::run("theme", name, "")),
                );
                self.overlay.theme_before_preview = Some(current.clone());
                let picker = PickerModal::new("theme", "Themes · live preview", items, current);
                self.open_picker(picker, "no themes found");
            }
            "save" => {
                let path = paths.config_file();
                match save_theme(&path, &self.theme.name) {
                    Ok(()) => {
                        self.set_notice(
                            format!("theme saved to {}", path.display()),
                            Role::Success,
                        );
                    }
                    Err(error) => {
                        self.set_notice(format!("cannot save theme: {error}"), Role::Error);
                    }
                }
            }
            name => {
                let names = available_theme_names(&paths);
                if !names.iter().any(|candidate| candidate == name) {
                    self.set_notice(
                        format!("unknown theme {name:?}; available: {}", names.join(", ")),
                        Role::Error,
                    );
                    return;
                }
                self.apply_theme_named(name);
                // An explicit pick (a typed `/theme <name>` or a confirmed
                // picker selection) becomes the saved default; preview
                // navigation never reaches here.
                match save_theme(&paths.config_file(), name) {
                    Ok(()) => self.set_notice(format!("theme: {name} (saved)"), Role::Success),
                    Err(error) => {
                        self.set_notice(format!("theme: {name}; not saved: {error}"), Role::Warning)
                    }
                }
            }
        }
    }

    pub(super) fn command_tree(&mut self) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let mut view = match runtime.session.lock() {
            Ok(session) => TreeView::new(&session),
            Err(poison) => TreeView::new(&poison.into_inner()),
        };
        // Open scrolled to the current step; keys use the same 15-row window.
        view.ensure_visible(15);
        if view.is_empty() {
            self.set_notice("the session tree is empty", Role::Muted);
            return;
        }
        self.overlay.modal = Some(ModalData::Tree(view));
    }

    /// `/rewind` with no argument opens a picker of the user messages on the
    /// active branch; `/rewind [turns] [force]` rewinds directly.
    pub(super) fn command_rewind(&mut self, argument: &str) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        if argument.trim().is_empty() {
            let items = match runtime.session.lock() {
                Ok(session) => rewind_items(&session),
                Err(poison) => rewind_items(&poison.into_inner()),
            };
            if items.is_empty() {
                self.set_notice("no user message on this branch to rewind to", Role::Warning);
                return;
            }
            let picker = PickerModal::new("rewind", "Rewind to before…", items, "").with_subtitle(
                "restores files and the conversation; the old branch stays in /tree",
            );
            self.overlay.modal = Some(ModalData::Picker(picker));
            return;
        }
        let mut turns = 1usize;
        let mut force = false;
        for word in argument.split_whitespace() {
            if word.eq_ignore_ascii_case("force") || word == "--force" {
                force = true;
            } else if let Ok(turns_parsed) = word.parse::<usize>() {
                turns = turns_parsed;
            } else {
                self.set_notice(
                    format!("usage: /rewind [turns] [force] (got {word:?})"),
                    Role::Error,
                );
                return;
            }
        }
        let found = {
            let session = match runtime.session.lock() {
                Ok(session) => session,
                Err(poison) => poison.into_inner(),
            };
            crate::session::rewind::user_before_turn(&session, turns).and_then(|user| {
                crate::ui::tree::destination_for(&session.tree, &user.id)
                    .map_err(|error| error.to_string())
            })
        };
        match found {
            Ok(destination) => {
                self.rewind_to(&destination.target, force, destination.prefill);
            }
            Err(message) => {
                self.set_notice(message.clone(), Role::Warning);
                self.transcript.push_note("rewind", message, true);
            }
        }
    }

    /// Save an annotation without checking anything out or touching files.
    pub(super) fn tree_label(&mut self, id: &str, draft: &str) -> anyhow::Result<Option<String>> {
        let core = self.core().ok_or_else(|| anyhow::anyhow!("no session"))?;
        let mut session = core
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("session is unavailable"))?;
        anyhow::ensure!(
            session.tree.get(id).is_some(),
            "tree entry is no longer available"
        );
        let label: String = crate::sanitize::display(draft)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .filter(|ch| !ch.is_control())
            .take(crate::ui::tree::MAX_LABEL_CHARS)
            .collect();
        let label = (!label.is_empty()).then_some(label);
        session.append(EntryKind::Custom(
            crate::session::CustomData::new("tree-label")
                .with("entry", id)
                .with("label", label.clone()),
        ))?;
        session.fsync()?;
        Ok(label)
    }

    /// Choose a `/tree` row: move the conversation there, and with
    /// `Some(force)` restore the harness-written files too. A user message
    /// row goes to just before it and puts its text back in an empty prompt.
    /// Returns true when the conversation moved.
    pub(super) fn tree_go(&mut self, row: &str, rewind: Option<bool>) -> bool {
        let Some(runtime) = &self.runtime else {
            return false;
        };
        let destination = match runtime.session.lock() {
            Ok(session) => crate::ui::tree::destination_for(&session.tree, row),
            Err(poison) => crate::ui::tree::destination_for(&poison.into_inner().tree, row),
        };
        let destination = match destination {
            Ok(destination) => destination,
            Err(error) => {
                self.set_notice(error.to_string(), Role::Error);
                return false;
            }
        };
        if let Some(force) = rewind {
            return self.rewind_to(&destination.target, force, destination.prefill);
        }
        if let Err(error) = self.checkout_target(&destination.target, "tree") {
            self.set_notice(error, Role::Error);
            return false;
        }
        let message = match destination.prefill {
            Some(text) if self.prefill_prompt(&text) => {
                "back before that message; edit it and press Enter to resend"
            }
            Some(_) => "back before that message (your draft was kept)",
            None => "checked out; the next message continues from here",
        };
        self.set_notice(message, Role::Success);
        true
    }

    /// Put `text` in the prompt when it is empty, so a draft is never lost.
    fn prefill_prompt(&mut self, text: &str) -> bool {
        if !self.input.is_empty() {
            return false;
        }
        self.input.set_text(text);
        true
    }

    /// Rewind files and the conversation to `target`. Returns true on success.
    pub(super) fn rewind_to(&mut self, target: &str, force: bool, prefill: Option<String>) -> bool {
        let Some(runtime) = &self.runtime else {
            return false;
        };
        let core = runtime.core.clone();
        let session_handle = runtime.session.clone();
        let mut session = match session_handle.lock() {
            Ok(session) => session,
            Err(poison) => poison.into_inner(),
        };
        let plan = match crate::session::rewind::plan(&session, target) {
            Ok(plan) => plan,
            Err(error) => {
                drop(session);
                let message = format!("{error:#}");
                self.set_notice(message.clone(), Role::Error);
                self.transcript.push_note("rewind", message, true);
                return false;
            }
        };
        let paths: Vec<_> = plan
            .files
            .iter()
            .filter(|file| file.content.is_some())
            .map(|file| file.path.clone())
            .collect();
        let report = match crate::session::rewind::apply(&mut session, &plan, force) {
            Ok(report) => report,
            Err(error) => {
                drop(session);
                let message = format!("{error:#}");
                self.set_notice(
                    message.lines().next().unwrap_or(&message).to_string(),
                    Role::Error,
                );
                self.transcript.push_note("rewind", message, true);
                return false;
            }
        };
        let _ = session.fsync();
        drop(session);
        // Restored bytes are what the harness itself wrote now; the model does
        // not have to re-read them before the next edit.
        let ctx = core.tool_context();
        for path in &paths {
            crate::tools::write::record_own_write(&ctx, path);
        }
        self.refresh_session_blocks();
        let mut message = format!("rewound to {}: {}", report.target, report.summary());
        self.transcript.push_note("rewind", message.clone(), false);
        if let Some(text) = prefill
            && self.prefill_prompt(&text)
        {
            message.push_str(" · message back in the prompt");
        }
        self.set_notice(message, Role::Success);
        true
    }

    /// `/init`: draft `AGENTS.md` and verify steps in the background. The
    /// model gets no tools and nothing runs; the review modal opens when the
    /// draft lands, and only approved files are written.
    pub(super) fn command_init(&mut self) {
        let Some(core) = self.core().cloned() else {
            return;
        };
        if self.jobs.init_job.is_some() {
            self.set_notice(
                "an init draft is already running (Esc cancels it)",
                Role::Warning,
            );
            return;
        }
        let cancel = tokio_util::sync::CancellationToken::new();
        self.jobs.init_job = Some(cancel.clone());
        self.set_notice(
            format!(
                "init: {} is drafting AGENTS.md and verify steps (no tools; nothing runs) · Esc cancels",
                core.model.provider.model()
            ),
            Role::Muted,
        );
        let tx = self.jobs.bg_tx.clone();
        tokio::spawn(async move {
            let proposal = crate::init::draft(&core, cancel.clone()).await;
            if !cancel.is_cancelled() {
                let _ = tx.send(BgEvent::Init(proposal));
            }
        });
    }

    /// The draft landed: show every file in full (or as a diff) in the
    /// transcript, then the accept/reject modal.
    pub(super) fn show_init_proposal(&mut self, proposal: crate::init::Proposal) {
        if self.jobs.init_job.take().is_none() {
            return;
        }
        self.transcript
            .push_note("init", crate::init::report(&proposal), false);
        if proposal.files.is_empty() {
            self.set_notice("init: nothing to change", Role::Muted);
            return;
        }
        if self.overlay.modal.is_some() || self.turn.turn_active {
            self.set_notice(
                "init: the proposal is in the transcript; run /init again to review it",
                Role::Warning,
            );
            return;
        }
        self.overlay.modal = Some(ModalData::Init(InitReview::new(proposal)));
        self.set_notice(
            "init: review the files above, then Enter writes the accepted ones",
            Role::Muted,
        );
    }

    pub(super) fn apply_init(&mut self, review: &InitReview) {
        let Some(cwd) = self.core().map(|core| core.paths.cwd.clone()) else {
            return;
        };
        let chosen = review.chosen();
        if chosen.is_empty() {
            self.set_notice("init: no file accepted; nothing was written", Role::Muted);
            return;
        }
        match crate::init::apply(&cwd, &chosen) {
            Ok(written) => {
                let mut message = format!("wrote {}.", written.join(", "));
                if written.iter().any(|path| path.starts_with(".harness/")) {
                    message.push(' ');
                    message.push_str(&crate::init::trust_note(review.proposal.trusted));
                }
                message.push_str(" Start a new session (/new) to load them.");
                self.transcript.push_note("init", message, false);
                self.set_notice(format!("init: wrote {}", written.join(", ")), Role::Success);
                self.spawn_files_refresh();
            }
            Err(error) => {
                self.transcript.push_note("init", error.clone(), true);
                self.set_notice(error, Role::Error);
            }
        }
    }

    /// `/bonk`: record a complaint, list bonks or rules, or distill.
    pub(super) fn command_bonk(&mut self, rest: &str) {
        let Some(core) = self.core().cloned() else {
            return;
        };
        let log = crate::bonk::log_path(&core.paths);
        match rest {
            "" | "list" | "all" => {
                let all = rest == "all";
                let bonks: Vec<crate::bonk::Bonk> = crate::bonk::load(&log)
                    .into_iter()
                    .filter(|bonk| all || bonk.status == crate::bonk::Status::Pending)
                    .collect();
                let mut text = if bonks.is_empty() {
                    format!(
                        "no {}bonks. /bonk <complaint> records what the agent did wrong.\n",
                        if all { "" } else { "pending " }
                    )
                } else {
                    crate::bonk::render_list(&bonks)
                };
                let rules = crate::bonk::rules::load(&core.paths, core.config.trust);
                text.push_str(&format!(
                    "\n{} rule(s) in force (/bonk rules). /bonk distill drafts rules from pending bonks.",
                    rules.rules.len()
                ));
                self.transcript.push_note("bonk", text, false);
            }
            "rules" => {
                let rules = crate::bonk::rules::load(&core.paths, core.config.trust);
                let mut text = crate::bonk::rules::render(&rules);
                if !core.config.trust {
                    text.push_str(&format!(
                        "{} is not loaded: this project is untrusted.\n",
                        crate::bonk::rules::project_file(&core.paths).display()
                    ));
                }
                self.transcript
                    .push_note("bonk rules", text, !rules.errors.is_empty());
            }
            "distill" => {
                if self.jobs.bonk_job.is_some() {
                    self.set_notice(
                        "a distill is already running (Esc cancels it)",
                        Role::Warning,
                    );
                    return;
                }
                let pending = crate::bonk::pending(&log).len();
                if pending == 0 {
                    self.set_notice(
                        "no pending bonks; /bonk <complaint> records one",
                        Role::Muted,
                    );
                    return;
                }
                let cancel = tokio_util::sync::CancellationToken::new();
                self.jobs.bonk_job = Some(cancel.clone());
                self.set_notice(
                    format!(
                        "bonk: {} is turning {pending} bonk(s) into rules (fresh context, no tools) · Esc cancels",
                        core.model.provider.model()
                    ),
                    Role::Muted,
                );
                let tx = self.jobs.bg_tx.clone();
                tokio::spawn(async move {
                    let result = crate::bonk::distill::draft(&core, cancel.clone()).await;
                    if !cancel.is_cancelled() {
                        let _ = tx.send(BgEvent::BonkDistill(result));
                    }
                });
            }
            "apply" => {
                let Some(proposal) = self.jobs.bonk_proposal.take() else {
                    self.set_notice(
                        "nothing to apply; /bonk distill drafts rules first",
                        Role::Muted,
                    );
                    return;
                };
                match crate::bonk::distill::apply(&proposal, &log) {
                    Ok(message) => {
                        self.transcript.push_note("bonk", message.clone(), false);
                        self.set_notice(format!("bonk: {message}"), Role::Success);
                    }
                    Err(error) => {
                        self.transcript.push_note("bonk", error.clone(), true);
                        self.set_notice(error, Role::Error);
                    }
                }
            }
            "discard" => {
                if self.jobs.bonk_proposal.take().is_some() {
                    self.set_notice(
                        "bonk: proposal discarded; the bonks stay pending",
                        Role::Muted,
                    );
                } else {
                    self.set_notice("no distill proposal to discard", Role::Muted);
                }
            }
            complaint => {
                let entry = match &self.runtime {
                    Some(runtime) => match runtime.session.lock() {
                        Ok(session) => {
                            crate::bonk::Bonk::new(complaint, &core.paths.cwd, Some(&session))
                        }
                        Err(_) => crate::bonk::Bonk::new(complaint, &core.paths.cwd, None),
                    },
                    None => crate::bonk::Bonk::new(complaint, &core.paths.cwd, None),
                };
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        self.set_notice(error, Role::Error);
                        return;
                    }
                };
                match crate::bonk::append(&log, &entry) {
                    Ok(pending) => {
                        let calls = entry.context.calls.len();
                        self.transcript.push_note(
                            "bonk",
                            format!(
                                "marked {} with {calls} recent call(s) as evidence. {pending} pending; /bonk distill turns them into rules.",
                                entry.id
                            ),
                            false,
                        );
                        self.set_notice(format!("bonked · {pending} pending"), Role::Success);
                    }
                    Err(error) => self.set_notice(error, Role::Error),
                }
            }
        }
    }

    /// A distill finished: show the report and keep it for `/bonk apply`.
    pub(super) fn show_bonk_proposal(
        &mut self,
        result: std::result::Result<crate::bonk::distill::Proposal, String>,
    ) {
        if self.jobs.bonk_job.take().is_none() {
            return;
        }
        match result {
            Ok(proposal) => {
                self.transcript.push_note(
                    "bonk distill",
                    crate::bonk::distill::report(&proposal),
                    false,
                );
                if proposal.is_empty() {
                    self.set_notice("bonk: nothing to apply", Role::Muted);
                    return;
                }
                self.jobs.bonk_proposal = Some(proposal);
                self.set_notice(
                    "bonk: review the rules above, then /bonk apply writes them (/bonk discard drops them)",
                    Role::Muted,
                );
            }
            Err(error) => {
                self.transcript
                    .push_note("bonk distill", error.clone(), true);
                self.set_notice(format!("bonk: {error}"), Role::Error);
            }
        }
    }

    pub(super) fn command_fork(&mut self) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let target = match runtime.session.lock() {
            Ok(session) => session
                .branch_entries()
                .into_iter()
                .rev()
                .find(|entry| entry.is_assistant())
                .map(|entry| entry.id.clone()),
            Err(poison) => poison
                .into_inner()
                .branch_entries()
                .into_iter()
                .rev()
                .find(|entry| entry.is_assistant())
                .map(|entry| entry.id.clone()),
        };
        let Some(target) = target else {
            self.set_notice("no assistant step to fork from", Role::Warning);
            return;
        };
        match self.checkout_target(&target, "fork") {
            Ok(()) => {
                self.set_notice("forked from the latest assistant step", Role::Success);
            }
            Err(error) => self.set_notice(error, Role::Error),
        }
    }

    pub(super) async fn command_new(&mut self) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let untouched = match runtime.session.lock() {
            Ok(session) => session.is_untouched(),
            Err(poison) => poison.into_inner().is_untouched(),
        };
        if untouched {
            self.set_notice("already in a fresh session", Role::Muted);
            return;
        }
        self.open_session(None).await;
    }

    pub(super) async fn command_resume(&mut self, argument: &str) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let current = match runtime.session.lock() {
            Ok(session) => session.path.clone(),
            Err(poison) => poison.into_inner().path.clone(),
        };
        let Some(current) = current else {
            self.set_notice("sessions are disabled (--no-session)", Role::Warning);
            return;
        };
        let items: Vec<SessionItem> = scan_sessions(&runtime.core.paths)
            .into_iter()
            .filter(|item| item.path != current)
            .collect();
        if items.is_empty() {
            self.set_notice("no other sessions to resume for this project", Role::Muted);
            return;
        }
        let argument = argument.trim();
        if argument.is_empty() {
            self.overlay.modal = Some(ModalData::Sessions(SessionsModal {
                items,
                selected: 0,
                scroll: 0,
            }));
            return;
        }
        let path = if argument == "last" {
            Ok(items[0].path.clone())
        } else {
            match_session(&items, argument)
        };
        match path {
            Ok(path) => self.switch_session(path).await,
            Err(message) => {
                self.transcript.push_note("resume", message, true);
                self.set_notice(format!("no session matches {argument:?}"), Role::Error);
            }
        }
    }

    pub(super) fn command_sessions(&mut self) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let ephemeral = match runtime.session.lock() {
            Ok(session) => session.path.is_none(),
            Err(poison) => poison.into_inner().path.is_none(),
        };
        if ephemeral {
            self.set_notice("sessions are disabled (--no-session)", Role::Warning);
            return;
        }
        let items = scan_sessions(&runtime.core.paths);
        if items.is_empty() {
            self.set_notice("no sessions for this project", Role::Muted);
            return;
        }
        self.overlay.modal = Some(ModalData::Sessions(SessionsModal {
            items,
            selected: 0,
            scroll: 0,
        }));
    }

    pub(super) fn command_compact(&mut self) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let findings = runtime.core.findings_summary();
        let result = {
            let mut session = match runtime.session.lock() {
                Ok(session) => session,
                Err(poison) => poison.into_inner(),
            };
            let budget = context::compact::summary_budget(&runtime.core.model.budget);
            let summary = context::build_summary(&session, findings.as_ref(), budget);
            let result = session
                .append(EntryKind::Compaction(CompactionData {
                    summary: summary.summary.clone(),
                    tokens_before: summary.tokens_before,
                    reason: "manual".into(),
                    thread_id: None,
                    keep_from: None,
                    sources: summary.sources.clone(),
                    note: summary.note.clone(),
                }))
                .map(|_| summary.tokens_before);
            let _ = session.fsync();
            result
        };
        match result {
            Ok(tokens) => {
                self.refresh_session_blocks();
                self.set_notice(format!("compacted ({tokens} tokens before)"), Role::Success);
            }
            Err(error) => self.set_notice(format!("compaction failed: {error}"), Role::Error),
        }
    }

    pub(super) fn command_tools(&mut self) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let items: Vec<ToolItem> = runtime
            .core
            .surface
            .tools
            .iter()
            .map(|tool| ToolItem {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
            })
            .collect();
        if items.is_empty() {
            self.set_notice("no tools are active in this profile", Role::Warning);
            return;
        }
        self.overlay.modal = Some(ModalData::Tools(ToolsModal {
            items,
            selected: 0,
            scroll: 0,
        }));
    }

    pub(super) fn command_mcp(&mut self) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let statuses = runtime.core.mcp.status();
        if statuses.is_empty() {
            self.transcript.push_note(
                "mcp",
                "no MCP servers configured; add an [mcp.<name>] table to config.toml (see docs/mcp.md)",
                false,
            );
            return;
        }
        let lines: Vec<String> = statuses.iter().map(|status| status.summary()).collect();
        let failed = statuses
            .iter()
            .any(|status| matches!(status.state, crate::mcp::ServerState::Failed(_)));
        self.transcript.push_note("mcp", lines.join("\n"), failed);
    }

    pub(super) fn command_skill(&mut self, name: &str) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let skills = SkillIndex::load(&runtime.core.paths, self.config.trust);
        let advertised =
            skills.advertised_for(&crate::tools::active_packs(&runtime.core.surface.tools));
        if name.is_empty() {
            let items = indexed_skill_choices(&advertised)
                .into_iter()
                .map(|(name, description)| PickItem::run("skill", name, description))
                .collect();
            let picker = PickerModal::new("skill", "Skills · appends instructions", items, "");
            self.open_picker(picker, "no skills are available in this profile");
            return;
        }
        let Some(skill) = skills.get(name) else {
            self.set_notice(
                format!(
                    "unknown skill {name:?}; available: {}",
                    advertised.names().join(", ")
                ),
                Role::Error,
            );
            return;
        };
        let content = format!(
            "{}\n\n{}",
            crate::tools::skill::skill_marker(&skill.name),
            skill.full_text()
        );
        let result = {
            let mut session = match runtime.session.lock() {
                Ok(session) => session,
                Err(poison) => poison.into_inner(),
            };
            let result = session
                .append(EntryKind::User(UserData {
                    attachments: Vec::new(),
                    content,
                }))
                .map(|entry| entry.id);
            let _ = session.fsync();
            result
        };
        match result {
            Ok(entry) => {
                self.refresh_session_blocks();
                self.set_notice(format!("skill {name} added as {entry}"), Role::Success);
            }
            Err(error) => self.set_notice(format!("cannot add skill: {error}"), Role::Error),
        }
    }

    pub(super) async fn command_workflow(&mut self, name: &str) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let paths = runtime.core.paths.clone();
        let trust = self.config.trust;
        if name.is_empty() {
            let items = available_workflows(&paths, trust)
                .into_iter()
                .map(|name| {
                    let description = workflow_description(&name);
                    PickItem::run("workflow", name, description)
                })
                .collect();
            let picker = PickerModal::new("workflow", "Workflows · starts a branch", items, "");
            let empty = format!("no workflows in {}", paths.workflows_dir().display());
            self.open_picker(picker, &empty);
            return;
        }
        let global = paths.workflows_dir().join(format!("{name}.toml"));
        let project = paths
            .project_dir()
            .join("workflows")
            .join(format!("{name}.toml"));
        let workflow: WorkflowSpec = if global.is_file() {
            match load_workflow_file(&global) {
                Ok(workflow) => workflow,
                Err(message) => {
                    self.set_notice(message, Role::Error);
                    return;
                }
            }
        } else if project.is_file() {
            if !trust {
                self.set_notice(
                    "project workflows require --trust; restart with --trust to load them",
                    Role::Error,
                );
                return;
            }
            match load_workflow_file(&project) {
                Ok(workflow) => workflow,
                Err(message) => {
                    self.set_notice(message, Role::Error);
                    return;
                }
            }
        } else if let Some(bundled) = workflows::get(name) {
            bundled.clone()
        } else {
            let names = available_workflows(&paths, trust);
            self.set_notice(
                format!(
                    "unknown workflow {name:?}; available: {}",
                    if names.is_empty() {
                        "none".to_string()
                    } else {
                        names.join(", ")
                    }
                ),
                Role::Error,
            );
            return;
        };
        let skills = SkillIndex::load(&paths, trust);
        if !workflow.steps.is_empty() {
            self.set_notice(
                format!(
                    "workflow {name} has deterministic steps; run it from the shell with `tot workflow run {name}`"
                ),
                Role::Error,
            );
            return;
        }
        for skill in &workflow.skills {
            if skills.get(skill).is_none() {
                self.set_notice(
                    format!(
                        "workflow {name} uses unknown skill {skill:?}; available: {}",
                        skills.names().join(", ")
                    ),
                    Role::Error,
                );
                return;
            }
        }
        let mut config = self.config.clone();
        if let Some(profile) = &workflow.profile {
            if !config.profiles.contains_key(profile) {
                let available: Vec<&str> = config.profiles.keys().map(String::as_str).collect();
                self.set_notice(
                    format!(
                        "workflow {name} uses unknown profile {profile:?}; available: {}",
                        available.join(", ")
                    ),
                    Role::Error,
                );
                return;
            }
            config.profile_name = profile.clone();
        }
        if !workflow.tools.is_empty() {
            let base = config.profile().clone();
            let derived_name = format!("workflow-{}", crate::text::slug(name, '-'));
            let mut derived = base;
            // A workflow's tool list is an allowlist: drop the base profile's
            // packs so unlisted tools in those packs are not silently enabled.
            derived.packs.clear();
            derived.tools = workflow.tools.clone();
            derived.description = workflow
                .description
                .clone()
                .or_else(|| Some(workflow.name.clone()));
            config.profiles.insert(derived_name.clone(), derived);
            config.profile_name = derived_name;
        }
        let previous = self.config.clone();
        if let Err(error) = self.rebuild_core_with(config).await {
            self.config = previous;
            self.set_notice(format!("workflow profile failed: {error}"), Role::Error);
            return;
        }
        let result = {
            let Some(runtime) = &self.runtime else {
                return;
            };
            let mut session = match runtime.session.lock() {
                Ok(session) => session,
                Err(poison) => poison.into_inner(),
            };
            let mut result = Ok(());
            if let Some(leaf) = session.active_leaf_id() {
                match session.tree.resolve_checkout(&leaf) {
                    Ok(target) => {
                        if let Err(error) = session.checkout(&target, &format!("workflow {name}")) {
                            result = Err(error);
                        }
                    }
                    Err(error) => result = Err(anyhow!("{error}")),
                }
            }
            if result.is_ok()
                && let Err(error) = session.append(EntryKind::User(UserData {
                    attachments: Vec::new(),
                    content: workflow.prompt.clone(),
                }))
            {
                result = Err(error);
            }
            if result.is_ok() {
                for skill_name in &workflow.skills {
                    if let Some(skill) = skills.get(skill_name) {
                        let content = format!(
                            "{}\n\n{}",
                            crate::tools::skill::skill_marker(&skill.name),
                            skill.full_text()
                        );
                        if let Err(error) = session.append(EntryKind::User(UserData {
                            attachments: Vec::new(),
                            content,
                        })) {
                            result = Err(error);
                            break;
                        }
                    }
                }
            }
            let _ = session.fsync();
            result
        };
        match result {
            Ok(()) => {
                self.refresh_session_blocks();
                self.set_notice(format!("workflow {name} started"), Role::Success);
            }
            Err(error) => self.set_notice(format!("workflow failed: {error}"), Role::Error),
        }
    }

    pub(super) fn command_sec(&mut self, rest: &str) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let paths = runtime.core.paths.clone();
        let security = runtime.core.services.security.clone();
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.is_empty() {
            let fill = |label: &str, description: &str, text: &str| PickItem {
                label: label.into(),
                description: description.into(),
                action: PickAction::Fill(text.into()),
            };
            let picker = PickerModal::new(
                "sec",
                "Security",
                vec![
                    PickItem::run("sec", "summary", "show the engagement summary"),
                    PickItem::run("sec", "report", "write the engagement report"),
                    fill(
                        "scope add",
                        "add a target to scope (type it next)",
                        "/sec scope add ",
                    ),
                    fill(
                        "scope remove",
                        "remove a target from scope (type it next)",
                        "/sec scope remove ",
                    ),
                    PickItem {
                        label: "scope clear".into(),
                        description: "clear the scope".into(),
                        action: PickAction::Run("/sec scope clear".into()),
                    },
                ],
                "",
            );
            self.open_picker(picker, "");
            return;
        }
        if parts == ["summary"] {
            let summary = match security.lock() {
                Ok(state) => state.summary(),
                Err(poison) => poison.into_inner().summary(),
            };
            self.transcript.push_note("security", summary, false);
            return;
        }
        match parts[0] {
            "scope" => {
                let Some(action) = parts.get(1).copied() else {
                    self.command_sec_usage();
                    return;
                };
                match action {
                    "add" => {
                        let target = parts[2..].join(" ");
                        if target.is_empty() {
                            self.set_notice("usage: /sec scope add <target>", Role::Warning);
                            return;
                        }
                        let result = match security.lock() {
                            Ok(mut state) => state.add_scope(&paths, &target),
                            Err(poison) => poison.into_inner().add_scope(&paths, &target),
                        };
                        match result {
                            Ok(()) => {
                                self.set_notice(format!("scope added: {target}"), Role::Success);
                            }
                            Err(error) => {
                                self.set_notice(format!("scope add failed: {error}"), Role::Error);
                            }
                        }
                    }
                    "remove" => {
                        let target = parts[2..].join(" ");
                        if target.is_empty() {
                            self.set_notice("usage: /sec scope remove <target>", Role::Warning);
                            return;
                        }
                        let result = match security.lock() {
                            Ok(mut state) => state.remove_scope(&paths, &target),
                            Err(poison) => poison.into_inner().remove_scope(&paths, &target),
                        };
                        match result {
                            Ok(true) => {
                                self.set_notice(format!("scope removed: {target}"), Role::Success);
                            }
                            Ok(false) => {
                                self.set_notice(
                                    format!("scope did not contain {target}"),
                                    Role::Warning,
                                );
                            }
                            Err(error) => {
                                self.set_notice(
                                    format!("scope remove failed: {error}"),
                                    Role::Error,
                                );
                            }
                        }
                    }
                    "clear" => {
                        let result = match security.lock() {
                            Ok(mut state) => state.clear_scope(&paths),
                            Err(poison) => poison.into_inner().clear_scope(&paths),
                        };
                        match result {
                            Ok(()) => {
                                self.set_notice("scope cleared", Role::Success);
                            }
                            Err(error) => {
                                self.set_notice(
                                    format!("scope clear failed: {error}"),
                                    Role::Error,
                                );
                            }
                        }
                    }
                    other => {
                        self.set_notice(
                            format!("unknown scope action {other:?}; use add, remove, or clear"),
                            Role::Error,
                        );
                    }
                }
            }
            "report" => {
                let rendered = {
                    let mut state = match security.lock() {
                        Ok(state) => state,
                        Err(poison) => poison.into_inner(),
                    };
                    let name = state.engagement_name.clone();
                    let redact = state.redact;
                    match state.ensure_engagement(&paths) {
                        Ok(engagement) => Some((
                            name,
                            crate::security::render_report_with(engagement, redact),
                        )),
                        Err(error) => {
                            self.set_notice(
                                format!("cannot open engagement: {error}"),
                                Role::Error,
                            );
                            None
                        }
                    }
                };
                if let Some((name, markdown)) = rendered {
                    let path = paths.engagement_dir(&name).join("report.md");
                    let result = (|| -> std::io::Result<()> {
                        crate::platform::fs::create_private_dir(
                            path.parent().unwrap_or(Path::new(".")),
                        )?;
                        std::fs::write(&path, markdown)?;
                        crate::platform::fs::set_private_file(&path)?;
                        Ok(())
                    })();
                    match result {
                        Ok(()) => {
                            self.set_notice(
                                format!("report written to {}", path.display()),
                                Role::Success,
                            );
                        }
                        Err(error) => {
                            self.set_notice(format!("cannot write report: {error}"), Role::Error);
                        }
                    }
                }
            }
            _ => self.command_sec_usage(),
        }
    }

    pub(super) fn command_sec_usage(&mut self) {
        self.transcript.push_note(
            "security",
            "usage:\n/sec  (pick from a list)\n/sec summary\n/sec scope add|remove <target>\n/sec scope clear\n/sec report",
            false,
        );
    }

    pub(super) async fn command_verify(&mut self, rest: &str) {
        let Some(old) = self.core().cloned() else {
            self.set_notice("no runtime", Role::Error);
            return;
        };
        if rest.trim() == "accept" {
            match crate::verify_setup::accept_detected(&old.paths) {
                Ok((detected, _)) if detected.steps.is_empty() => {
                    self.set_notice(
                        "no verify steps detected; add [[steps]] to a [verify] config section",
                        Role::Warning,
                    );
                }
                Ok((detected, path)) => {
                    let mut fresh = self.config.clone();
                    fresh.verify.steps =
                        detected.steps.iter().map(|step| step.to_config()).collect();
                    fresh.verify.detected_from.clear();
                    match app::rebuild_core(&old, fresh).await {
                        Ok(core) => {
                            if let Some(runtime) = &mut self.runtime {
                                runtime.core = core.clone();
                            }
                            self.config = core.config.clone();
                            self.sync_banner();
                            self.set_notice(
                                format!(
                                    "verify: saved {} in {}; the verify gate is active from the next turn",
                                    crate::verify_setup::describe(&detected),
                                    path.display()
                                ),
                                Role::Success,
                            );
                        }
                        Err(error) => {
                            self.set_notice(
                                format!("saved the steps, but the runtime did not reload: {error}"),
                                Role::Error,
                            );
                        }
                    }
                }
                Err(error) => {
                    self.set_notice(
                        format!("cannot save the verify steps: {error}"),
                        Role::Error,
                    );
                }
            }
            return;
        }
        let text = if self.config.verify.is_detected() {
            crate::verify_setup::detected_notice(
                &self.config.verify,
                "Type /verify accept to save them for this project.",
            )
        } else if self.config.verify.steps.is_empty() {
            crate::verify_setup::unconfigured_notice(
                &crate::tools::project::detect_verify_steps(&old.paths.cwd),
                "Type /verify accept to save them for this project.",
            )
        } else {
            let steps: Vec<String> = self
                .config
                .verify
                .steps
                .iter()
                .map(|step| format!("  {}: {}", step.name, step.command.join(" ")))
                .collect();
            format!(
                "verify: {} step(s) configured\n{}",
                steps.len(),
                steps.join("\n")
            )
        };
        self.transcript.push_note("verify", text, false);
    }

    pub(super) async fn command_trust(&mut self, rest: &str) {
        let trust = self.config.trust || self.options.trust;
        if !trust && rest.trim() == "confirm" {
            match self.accept_trust().await {
                Ok(()) => {
                    self.set_notice(
                        "trusted for this session: project config is loaded",
                        Role::Success,
                    );
                }
                Err(error) => {
                    self.set_notice(format!("cannot trust project: {error}"), Role::Error);
                }
            }
            return;
        }
        let text = if trust {
            "trusted: project .harness config, profiles, skills, workflows, and tools are loaded"
                .to_string()
        } else {
            format!(
                "untrusted: project .harness config, profiles, skills, workflows, and tools are ignored.\nType /trust confirm to load them for this session, or restart with --trust (TOT_TRUST=1). The global config is always trusted.\nProject directory: {}",
                self.config_paths_project()
            )
        };
        self.transcript.push_note("trust", text, false);
        self.set_notice(
            if trust {
                "trusted"
            } else {
                "untrusted; /trust confirm loads project config"
            },
            if trust { Role::Success } else { Role::Warning },
        );
    }

    pub(super) fn config_paths_project(&self) -> String {
        self.runtime
            .as_ref()
            .map(|runtime| runtime.core.paths.project_dir().display().to_string())
            .unwrap_or_else(|| ".harness".into())
    }

    pub(super) async fn accept_trust(&mut self) -> Result<()> {
        let Some(old) = self.core().cloned() else {
            bail!("no runtime");
        };
        let paths = old.paths.clone();
        let global = paths.config_file();
        let project = paths.project_dir().join("config.toml");
        let mut fresh = Config::load(&global, Some(&project))?;
        fresh.load_profile_dirs(
            &paths.global_profiles_dir(),
            Some(&paths.project_dir().join("profiles")),
        )?;
        let verify_path = paths.project_dir().join("verify.toml");
        if verify_path.exists() {
            fresh.verify = crate::config::VerifyConfig::load(&verify_path)?;
        }
        crate::verify_setup::fill_unconfigured(&mut fresh, &paths);
        // Keep the runtime selections the user already made on the command line
        // or in this session.
        fresh.model.endpoint = self.config.model.endpoint.clone();
        fresh.model.model = self.config.model.model.clone();
        fresh.model.api_key = self.config.model.api_key.clone();
        fresh.model.context_window = self.config.model.context_window;
        fresh.profile_name = self.config.profile_name.clone();
        fresh.model_profile_override = self.config.model_profile_override.clone();
        fresh.ui.theme = self.config.ui.theme.clone();
        fresh.session = self.config.session.clone();
        fresh.trust = true;
        let core = app::rebuild_core(&old, fresh.clone()).await?;
        if let Some(runtime) = &mut self.runtime {
            runtime.core = core.clone();
        }
        self.config = core.config.clone();
        self.options.trust = true;
        self.options.skills = SkillIndex::load(&paths, true)
            .advertised_for(&crate::tools::active_packs(&core.surface.tools));
        self.header.trust = true;
        // A trusted project may bring its own .harness/verify.toml.
        self.header.profile = self.config.profile_name().to_string();
        self.header.tool_mode = core.tool_mode_label().unwrap_or_default();
        self.telemetry.window = core.effective_window().0;
        self.header.window = self.telemetry.window;
        self.telemetry.used_tokens = estimate_used(&core);
        self.header.used = self.telemetry.used_tokens;
        self.sync_banner();
        Ok(())
    }

    pub(super) fn command_export(&mut self, argument: &str) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let (markdown, id) = match runtime.session.lock() {
            Ok(session) => (session.export_markdown(), session.id.clone()),
            Err(poison) => {
                let session = poison.into_inner();
                (session.export_markdown(), session.id.clone())
            }
        };
        let cwd = runtime.core.paths.cwd.clone();
        let path = if argument.is_empty() {
            cwd.join(format!("totality-{id}.md"))
        } else {
            let requested = PathBuf::from(argument);
            if requested.is_absolute() || requested.has_root() {
                requested
            } else {
                cwd.join(requested)
            }
        };
        match std::fs::write(&path, markdown) {
            Ok(()) => {
                self.transcript
                    .push_note("export", format!("wrote {}", path.display()), false);
                self.set_notice(format!("exported {}", path.display()), Role::Success);
            }
            Err(error) => {
                self.set_notice(
                    format!("cannot write {}: {error}", path.display()),
                    Role::Error,
                );
            }
        }
    }

    pub(super) fn command_clear(&mut self) {
        if let Some(runtime) = &self.runtime {
            let floor = match runtime.session.lock() {
                Ok(session) => session
                    .tree
                    .entries()
                    .last()
                    .map(|entry| entry.seq)
                    .unwrap_or(0),
                Err(poison) => poison
                    .into_inner()
                    .tree
                    .entries()
                    .last()
                    .map(|entry| entry.seq)
                    .unwrap_or(0),
            };
            self.turn.floor_seq = floor;
        }
        self.transcript.clear_view();
        self.set_notice("transcript cleared", Role::Muted);
    }

    pub(super) fn checkout_target(&mut self, target: &str, reason: &str) -> Result<(), String> {
        let result = {
            let Some(runtime) = &self.runtime else {
                return Err("no runtime".into());
            };
            let mut session = match runtime.session.lock() {
                Ok(session) => session,
                Err(poison) => poison.into_inner(),
            };
            // The header means "before the first message": move there
            // directly, since it is not a step `resolve_checkout` accepts.
            if session
                .tree
                .header()
                .is_some_and(|header| header.id == target)
            {
                session
                    .move_leaf(target, reason)
                    .map_err(|error| error.to_string())?;
            } else {
                let resolved = session
                    .tree
                    .resolve_checkout(target)
                    .map_err(|error| error.to_string())?;
                session
                    .checkout(&resolved, reason)
                    .map_err(|error| error.to_string())?;
            }
            let _ = session.fsync();
            Ok(())
        };
        if result.is_ok() {
            self.refresh_session_blocks();
        }
        result
    }

    pub(super) async fn switch_session(&mut self, path: PathBuf) {
        self.open_session(Some(path)).await;
    }

    /// Replace the runtime with one on `target`, or on a fresh session when
    /// `target` is `None`. On failure the previous session is reopened.
    pub(super) async fn open_session(&mut self, target: Option<PathBuf>) {
        if self.turn.turn_active {
            self.set_notice(
                "cancel the running turn before switching sessions",
                Role::Warning,
            );
            return;
        }
        let Some(runtime) = &self.runtime else {
            return;
        };
        let config = self.config.clone();
        let paths = runtime.core.paths.clone();
        let path_jail = runtime.core.path_jail;
        let engagement = match runtime.core.services.security.lock() {
            Ok(security) => Some(security.engagement_name.clone()),
            Err(poison) => Some(poison.into_inner().engagement_name.clone()),
        };
        let old_resume = match runtime.session.lock() {
            Ok(session) => session.path.clone(),
            Err(poison) => poison.into_inner().path.clone(),
        };
        // An ephemeral (--no-session) run can start a new ephemeral session,
        // but cannot resume one from disk.
        let ephemeral = old_resume.is_none();
        if ephemeral && target.is_some() {
            self.set_notice("sessions are disabled (--no-session)", Role::Warning);
            return;
        }
        if let Some(runtime) = &self.runtime
            && let Ok(mut session) = runtime.session.lock()
        {
            let _ = session.fsync();
        }
        let old = self.runtime.take();
        drop(old);

        let options = RuntimeOptions {
            path_jail,
            engagement: engagement.clone(),
            no_session: ephemeral,
            no_redact: !config.session.redact,
            resume: target.clone(),
            continue_last: false,
            approver: None,
        };
        match app::create_runtime(config.clone(), paths.clone(), options).await {
            Ok(runtime) => {
                self.runtime = Some(runtime);
                self.after_session_switch();
                let notice = match &target {
                    Some(path) => format!("session: {}", path.display()),
                    None => format!("new session {}", self.header.session),
                };
                self.set_notice(notice, Role::Success);
            }
            Err(error) => {
                self.set_notice(
                    format!("cannot switch session: {error}; reopening the previous session"),
                    Role::Error,
                );
                let options = RuntimeOptions {
                    path_jail,
                    engagement,
                    no_session: ephemeral,
                    no_redact: !config.session.redact,
                    resume: old_resume,
                    continue_last: false,
                    approver: None,
                };
                match app::create_runtime(config, paths, options).await {
                    Ok(runtime) => {
                        self.runtime = Some(runtime);
                        self.after_session_switch();
                    }
                    Err(recover_error) => {
                        self.runtime = None;
                        self.quit = true;
                        self.fatal = Some(format!(
                            "cannot switch session ({error}) and cannot reopen the previous session ({recover_error})"
                        ));
                    }
                }
            }
        }
    }

    pub(super) fn after_session_switch(&mut self) {
        self.config = self
            .runtime
            .as_ref()
            .map(|runtime| runtime.core.config.clone())
            .unwrap_or_else(|| self.config.clone());
        self.turn.floor_seq = 0;
        self.transcript = Transcript::new(self.config.ui.show_reasoning);
        self.update_from_core();
        self.warm_models();
        self.refresh_session_blocks();
        let warnings = self
            .runtime
            .as_ref()
            .and_then(|runtime| {
                runtime
                    .session
                    .lock()
                    .ok()
                    .map(|session| session.warnings.clone())
            })
            .unwrap_or_default();
        for warning in warnings {
            self.transcript.push_note("session warning", warning, false);
        }
    }
}

/// `/permissions rules`: saved rules (read-only here; edit the config to
/// change them) and the session's allow patterns, numbered for `forget`.
pub(super) fn permission_rules_text(
    saved: &[(String, &'static str, String)],
    session: &[crate::policy::SessionRule],
    config: &Path,
) -> String {
    let mut text = String::from("This session (in memory; /permissions forget <n|all>):\n");
    if session.is_empty() {
        text.push_str("  none yet. Pick \"allow … for this session\" when asked.\n");
    }
    for (index, rule) in session.iter().enumerate() {
        text.push_str(&format!("  {}. {}\n", index + 1, rule.label()));
    }
    text.push_str(&format!(
        "\nSaved rules ([[permissions.rules]], last matching rule wins; edit {}):\n",
        config.display()
    ));
    if saved.is_empty() {
        text.push_str("  none\n");
    }
    for (id, action, matches) in saved {
        text.push_str(&format!("  {action:<5} {id}: {matches}\n"));
    }
    text.trim_end().to_string()
}

/// Calls shown by `/permissions why`.
const WHY_CALLS: usize = 15;

/// The last calls that needed a decision (read-only calls are always allowed
/// and left out), newest last, each with the layer that decided it.
pub(super) fn permission_log_text(log: &[crate::policy::LoggedDecision]) -> String {
    let shown: Vec<&crate::policy::LoggedDecision> =
        log.iter().filter(|entry| !entry.read_only).collect();
    if shown.is_empty() {
        return "No calls that change files or run commands yet. Read-only calls always run."
            .into();
    }
    let skip = shown.len().saturating_sub(WHY_CALLS);
    let mut out = String::new();
    for entry in &shown[skip..] {
        let subject: String = entry.subject.chars().take(80).collect();
        out.push_str(&format!(
            "{} {} `{}` — {}\n",
            entry.outcome, entry.tool, subject, entry.layer
        ));
    }
    out.push_str("Layers: `rule <id>` and `<mode> mode default` come from [permissions]; `session approval` and `you` are your answers; `hook`, `provenance`, and `frontend` are checks that run after the policy.");
    out
}

/// Rows for the `/rewind` picker: the user messages on the active branch,
/// newest first, each running `/rewind <turns>`.
fn rewind_items(session: &crate::session::Session) -> Vec<PickItem> {
    let users = crate::session::rewind::branch_user_messages(session);
    let preview = crate::session::rewind::Preview::new(session);
    let total = users.len();
    users
        .iter()
        .rev()
        .enumerate()
        .map(|(index, user)| {
            let turns = index + 1;
            // Files a rewind to just before this message puts back. Ask the
            // planner, so a write a later undo reverted is not promised here.
            let files = crate::ui::tree::destination_for(&session.tree, &user.id)
                .ok()
                .and_then(|destination| preview.files(&destination.target).ok())
                .unwrap_or_default();
            let ago = match turns {
                1 => "last message".to_string(),
                n => format!("{n} messages back"),
            };
            let changes = match files.len() {
                0 => "no file changes".to_string(),
                1 => format!("restores {}", files[0]),
                n => format!("restores {n} files"),
            };
            let when = user.ts.with_timezone(&chrono::Local).format("%H:%M");
            PickItem {
                label: format!("#{} {}", total - index, user.preview(60)),
                description: format!("{when} · {ago} · {changes}"),
                action: PickAction::Run(format!("/rewind {turns}")),
            }
        })
        .collect()
}
