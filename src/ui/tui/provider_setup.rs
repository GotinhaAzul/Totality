//! Prepare off-thread; accept only the latest transaction, on the UI thread.
use super::*;
use crate::ui::provider_setup::{
    Action, Credential, Page, ProviderSetup, endpoint, same_destination,
};

pub(super) enum ProviderEvent {
    Listed(u64, Result<Vec<String>, String>),
    Prepared(u64, Result<Box<app::PreparedRebuild>, String>),
}

struct Binding {
    global: PathBuf,
    project: Option<PathBuf>,
    before: Config,
    snapshot: crate::settings::credential_binding::Snapshot,
}
impl Binding {
    fn check(&self, cfg: &Config, choice: &Credential) -> Result<()> {
        self.snapshot.check_current()?;
        self.snapshot
            .validate_connection(cfg, !matches!(choice, Credential::Keep))?;
        crate::settings::guard_connection_transition(
            &self.before,
            cfg,
            &self.global,
            self.project.as_deref(),
            !matches!(choice, Credential::Keep),
        )?;
        // A different endpoint in the higher-precedence launch layers would
        // consume the newly saved global key. Never write that pairing.
        if matches!(choice, Credential::New(_)) {
            if let Ok(value) = crate::paths::env_var("ENDPOINT")
                && !value.trim().is_empty()
                && !same_destination(&value, &cfg.model.endpoint)
            {
                bail!(
                    "An environment endpoint overrides this connection. Remove the override before saving a new key."
                );
            }
            if let Some(path) = self.project.as_deref()
                && Config::file_sets_key(path, "model.endpoint")
            {
                let raw = std::fs::read_to_string(path)
                    .ok()
                    .and_then(|s| s.parse::<toml::Value>().ok())
                    .and_then(|v| {
                        v.get("model")?
                            .get("endpoint")?
                            .as_str()
                            .map(str::to_string)
                    });
                if !raw.is_some_and(|s| same_destination(&s, &cfg.model.endpoint)) {
                    bail!(
                        "A trusted project overrides the endpoint. Align it before saving a new key."
                    );
                }
            }
        }
        Ok(())
    }
}

fn candidate(current: &Config, v: &ProviderSetup) -> Result<Config> {
    let mut cfg = current.clone();
    cfg.model.endpoint = endpoint(&v.endpoint).map_err(anyhow::Error::msg)?;
    match &v.credential {
        Credential::Keep => {
            if !v.keep_allowed() || !same_destination(&current.model.endpoint, &cfg.model.endpoint)
            {
                bail!("This key belongs to another endpoint; select a new key or no key.");
            }
        }
        Credential::New(key) => cfg.model.api_key.clone_from(key),
        Credential::None => cfg.model.api_key.clear(),
    }
    cfg.model.model.clone_from(&v.model);
    Ok(cfg)
}

pub(super) fn valid_model(id: &str, key: &str) -> bool {
    !id.is_empty()
        && id.len() <= 4096
        && id.trim() == id
        && !id.chars().any(char::is_control)
        && !crate::sanitize::needs_cleaning(id)
        && (key.is_empty() || !id.contains(key))
}

async fn list_models(cfg: &crate::config::ModelConfig) -> Result<Vec<String>, String> {
    let provider = OpenAiCompatProvider::new(cfg, cfg.model.clone())
        .map_err(|_| "Invalid provider configuration.".to_string())?;
    let api = crate::provider::endpoint_urls(&cfg.endpoint).api;
    let listing =
        probe::get_json_with_timeout(&provider, &format!("{api}/models"), LOGIN_PROBE_TIMEOUT)
            .await;
    let body = match listing {
        Ok(value) => value,
        Err(err) => match err.status {
            Some(404 | 405 | 501) => return Ok(Vec::new()),
            Some(401 | 403) => {
                return Err("Authentication rejected. Check the credential and test again.".into());
            }
            Some(_) => {
                return Err(
                    "The server rejected the model listing. Check the endpoint and retry.".into(),
                );
            }
            None => {
                return Err(
                    "Cannot list models. Check the server URL and connectivity, then retry.".into(),
                );
            }
        },
    };
    let invalid = "The server returned an invalid model listing. Nothing was changed.";
    let rows = body.get("data").and_then(|v| v.as_array()).ok_or(invalid)?;
    rows.iter()
        .map(|row| {
            row.get("id")
                .and_then(|v| v.as_str())
                .filter(|id| valid_model(id, &cfg.api_key))
                .map(str::to_owned)
                .ok_or_else(|| invalid.to_string())
        })
        .collect()
}

impl App {
    pub(super) fn open_provider_setup(&mut self) {
        if !self.talk_setup_available() {
            self.set_notice(
                "Finish or cancel the current work before connecting a provider.",
                Role::Warning,
            );
            return;
        }
        self.overlay.modal = Some(ModalData::Provider(Box::new(ProviderSetup::new(
            &self.config.model.endpoint,
            !self.config.model.api_key.is_empty(),
        ))));
    }

    fn provider_binding(
        &self,
        snapshot: Option<crate::settings::credential_binding::Snapshot>,
    ) -> Result<Binding> {
        let global = self
            .core()
            .context("No running configuration.")?
            .paths
            .config_file();
        let project = self.trusted_project_config();
        let snapshot = match snapshot {
            Some(snapshot) => snapshot,
            None => {
                crate::settings::credential_binding::Snapshot::capture(&global, project.as_deref())?
            }
        };
        Ok(Binding {
            global,
            project,
            before: self.config.clone(),
            snapshot,
        })
    }
    fn provider_test(&self, v: &mut ProviderSetup) -> Result<()> {
        let cfg = candidate(&self.config, v)?;
        let binding = self.provider_binding(None)?;
        let choice = v.credential.clone();
        v.invalidate();
        v.goto(Page::Testing, 0);
        v.binding = Some(binding.snapshot.clone());
        let id = v.generation;
        let tx = self.jobs.bg_tx.clone();
        let task = tokio::spawn(async move {
            let result = match binding.check(&cfg, &choice) {
                Ok(()) => list_models(&cfg.model).await,
                Err(err) => Err(err.to_string()),
            };
            let _ = tx.send(BgEvent::Provider(ProviderEvent::Listed(id, result)));
        });
        v.pending = Some(task.abort_handle());
        Ok(())
    }
    fn prepare_provider(&self, v: &mut ProviderSetup) -> Result<()> {
        if !v.tested || v.model.is_empty() {
            bail!("Test the connection and choose a model first.");
        }
        let cfg = candidate(&self.config, v)?;
        let binding = self.provider_binding(Some(
            v.binding.clone().context("Test the connection again.")?,
        ))?;
        let choice = v.credential.clone();
        let old = self.core().context("No running configuration.")?.clone();
        v.goto(Page::Saving, 0);
        let id = v.generation;
        let tx = self.jobs.bg_tx.clone();
        let task = tokio::spawn(async move {
            let result = match binding.check(&cfg, &choice) {
                Ok(()) => app::prepare_rebuild(&old, cfg)
                    .await
                    .map(Box::new)
                    .map_err(|_| {
                        "Could not prepare the connection. Nothing was changed.".to_owned()
                    }),
                Err(err) => Err(err.to_string()),
            };
            let _ = tx.send(BgEvent::Provider(ProviderEvent::Prepared(id, result)));
        });
        v.pending = Some(task.abort_handle());
        Ok(())
    }
    fn accept_provider(
        &mut self,
        v: &mut ProviderSetup,
        prepared: app::PreparedRebuild,
    ) -> Result<()> {
        let cfg = candidate(&self.config, v)?;
        let binding = self.provider_binding(Some(
            v.binding.clone().context("Test the connection again.")?,
        ))?;
        binding.check(&cfg, &v.credential)?;
        let skills = indexed_skill_choices(prepared.skills());
        let current = self.core().context("No running configuration.")?;
        let write_key = !matches!(v.credential, Credential::Keep);
        let core = prepared.commit_with(current, || {
            binding.snapshot.save_connection(&cfg.model, write_key)
        })?;
        self.apply_core(core);
        self.completion.completion_sources.skills = skills;
        self.completion.completion_sources.endpoint = self.config.model.endpoint.clone();
        self.completion.models_scan = self.completion.models_scan.wrapping_add(1);
        self.install_models(std::mem::take(&mut v.models));
        v.credential = Credential::Keep;
        v.binding = None;
        v.goto(Page::Done, 0);
        v.saved = true;
        v.note = "Connected and saved to global settings. Launch overrides still take precedence."
            .into();
        Ok(())
    }

    pub(super) fn provider_event(&mut self, event: ProviderEvent) {
        let (id, expected) = match &event {
            ProviderEvent::Listed(id, _) => (*id, Page::Testing),
            ProviderEvent::Prepared(id, _) => (*id, Page::Saving),
        };
        if !matches!(self.overlay.modal.as_ref(),Some(ModalData::Provider(v)) if v.generation==id && v.page==expected)
        {
            return;
        }
        let Some(ModalData::Provider(mut v)) = self.overlay.modal.take() else {
            return;
        };
        v.pending = None;
        match event {
            ProviderEvent::Listed(_, Ok(list)) => {
                v.tested = true;
                v.models = list;
                if v.models.is_empty() {
                    v.goto(Page::ModelId, 0);
                    v.note =
                        "Manual selection is unverified: the server did not advertise model IDs."
                            .into();
                } else {
                    let i = v
                        .models
                        .iter()
                        .position(|s| s == &self.config.model.model)
                        .unwrap_or(0);
                    v.goto(Page::Models, i);
                }
            }
            ProviderEvent::Prepared(_, Ok(prepared)) => {
                if let Err(err) = self.accept_provider(&mut v, *prepared) {
                    v.invalidate();
                    v.goto(Page::Home, 2);
                    v.note = err.to_string();
                }
            }
            ProviderEvent::Listed(_, Err(err)) | ProviderEvent::Prepared(_, Err(err)) => {
                v.invalidate();
                v.goto(Page::Home, 2);
                v.note = err;
            }
        }
        self.overlay.modal = Some(ModalData::Provider(v));
    }

    fn provider_back(&mut self, v: &mut ProviderSetup) -> Option<ModalFlow> {
        let (page, i) = match v.page {
            Page::Home | Page::Done => {
                v.goto(Page::Home, 0);
                self.open_settings_list("/settings provider");
                return Some(ModalFlow::Consumed);
            }
            Page::Endpoint => (Page::Home, 0),
            Page::Auth => (Page::Home, 1),
            Page::Key => (Page::Auth, 1),
            Page::Testing | Page::Models | Page::ModelId => (Page::Home, 2),
            Page::Saving => (Page::Review, 0),
            Page::Review => (Page::Home, 3),
        };
        v.goto(page, i);
        None
    }
    fn provider_select(&mut self, v: &mut ProviderSetup) -> Result<Option<ModalFlow>> {
        match v.page {
            Page::Home => match v.selected {
                0 => v.goto(Page::Endpoint, 0),
                1 => {
                    let idx = match v.credential {
                        Credential::New(_) => 1,
                        Credential::Keep if v.can_pick_keep() => 2,
                        _ => 0,
                    };
                    v.goto(Page::Auth, idx);
                }
                2 => self.provider_test(v)?,
                3 if v.tested && !v.model.is_empty() => v.goto(Page::Review, 0),
                _ => bail!("Test the connection and choose a model first."),
            },
            Page::Endpoint => {
                let value = endpoint(v.draft()).map_err(anyhow::Error::msg)?;
                v.set_endpoint(value);
                v.goto(Page::Home, 1);
            }
            Page::Auth if v.selected == 1 => v.goto(Page::Key, 0),
            Page::Auth => {
                v.credential = if v.selected == 2 && v.can_pick_keep() {
                    Credential::Keep
                } else {
                    Credential::None
                };
                v.invalidate();
                v.goto(Page::Home, 2);
            }
            Page::Key => {
                if v.draft().is_empty() || !v.draft().bytes().all(|b| b.is_ascii_graphic()) {
                    bail!("Enter a nonempty API key without spaces or control characters.");
                }
                v.credential = Credential::New(v.take_draft());
                v.invalidate();
                v.goto(Page::Home, 2);
            }
            Page::Models => {
                let id = v
                    .listed(v.selected)
                    .context("No matching models.")?
                    .to_owned();
                v.model = id;
                v.goto(Page::Home, 3);
            }
            Page::ModelId => {
                let cfg = candidate(&self.config, v)?;
                if !valid_model(v.draft(), &cfg.model.api_key) {
                    bail!("Enter a valid model ID.");
                }
                v.model = v.take_draft();
                v.goto(Page::Home, 3);
                v.note = "Model ID entered manually (unverified).".into();
            }
            Page::Review if v.selected == 1 => self.prepare_provider(v)?,
            Page::Review | Page::Done => return Ok(self.provider_back(v)),
            Page::Testing | Page::Saving => {}
        }
        Ok(None)
    }
    pub(super) fn handle_provider_key(
        &mut self,
        v: &mut ProviderSetup,
        key: &KeyEvent,
    ) -> Option<ModalFlow> {
        if key.code == KeyCode::Esc {
            return self.provider_back(v);
        }
        if v.too_small.get() {
            return None;
        }
        if key.code == KeyCode::Enter {
            // A held Enter must not advance through multiple stages.
            if key.kind == KeyEventKind::Press {
                return self.provider_accept(v);
            }
            return None;
        }
        if !v.edit_key(key) {
            match key.code {
                KeyCode::Up | KeyCode::BackTab => v.selected = v.selected.saturating_sub(1),
                KeyCode::Down | KeyCode::Tab => {
                    v.selected = (v.selected + 1).min(v.row_count().saturating_sub(1))
                }
                KeyCode::Home => v.selected = 0,
                KeyCode::End => v.selected = v.row_count().saturating_sub(1),
                _ => {}
            }
        }
        None
    }
    fn provider_accept(&mut self, v: &mut ProviderSetup) -> Option<ModalFlow> {
        match self.provider_select(v) {
            Ok(flow) => flow,
            Err(err) => {
                v.note = err.to_string();
                None
            }
        }
    }
    pub(super) fn provider_action(&mut self, action: Action) {
        if !matches!(self.overlay.modal, Some(ModalData::Provider(_))) {
            return;
        }
        let Some(ModalData::Provider(mut v)) = self.overlay.modal.take() else {
            return;
        };
        let flow = match action {
            Action::Back => self.provider_back(&mut v),
            Action::Accept if v.editing() && !v.too_small.get() => self.provider_accept(&mut v),
            Action::Row(i) if i < v.row_count() && !v.too_small.get() => {
                v.selected = i;
                self.provider_accept(&mut v)
            }
            _ => None,
        };
        if flow.is_none() {
            self.overlay.modal = Some(ModalData::Provider(v));
        }
    }
}
