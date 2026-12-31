//! Project-configuration transitions. Discovery and provider I/O run outside
//! the input loop; the UI owns the single compare-and-install point.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProjectChange {
    Workflow(String),
    Trust,
}

pub(super) enum PreparedProject {
    Candidate(Box<PreparedCandidate>),
    Synced {
        result: std::result::Result<(), String>,
        retry: bool,
    },
}

pub(super) struct PreparedCandidate {
    rebuild: app::PreparedRebuild,
    prompts: Vec<String>,
    workflows: Vec<(String, String)>,
    leaf: Option<String>,
    mode: crate::policy::PermissionMode,
}

// A failed write may have left a partial JSONL record. Never blindly append
// again. A failed sync of otherwise complete records can safely be retried.
// Weak identity deliberately does not retain the old session's writer lock.
pub(super) struct WorkflowRetry {
    session: std::sync::Weak<std::sync::Mutex<crate::session::Session>>,
    name: String,
    incomplete: bool,
}

impl WorkflowRetry {
    fn new(core: &Arc<Core>, name: &str, incomplete: bool) -> Self {
        Self {
            session: Arc::downgrade(&core.session),
            name: name.to_owned(),
            incomplete,
        }
    }
}

fn sync_workflow(file: Option<std::fs::File>) -> Result<()> {
    if let Some(file) = file {
        file.sync_data().context("sync workflow history")?;
    }
    Ok(())
}

impl App {
    pub(super) fn project_switch_busy(&self) -> bool {
        self.turn.turn_active
            || self.jobs.switching.is_some()
            || self.talk_media.active()
            || self.talk_media.is_output_open()
            || self.overlay.pending_ask.is_some()
            || self.overlay.pending_mode_confirm.is_some()
            || self.overlay.hunk_edit.is_some()
    }

    pub(super) fn spawn_project_switch(&mut self, change: ProjectChange) {
        if self.project_switch_busy() {
            self.set_notice(
                "Finish current work before changing the project.",
                Role::Warning,
            );
            return;
        }
        let Some(old) = self.core().cloned() else {
            return;
        };
        if let ProjectChange::Workflow(name) = &change
            && let Some(retry) = &self.jobs.workflow_retry
        {
            if retry
                .session
                .upgrade()
                .is_some_and(|session| Arc::ptr_eq(&session, &old.session))
            {
                if retry.incomplete {
                    self.set_notice(
                        "Workflow history has a partial write. Inspect/reopen this session before starting another workflow; nothing was appended again.",
                        Role::Error,
                    );
                    return;
                }
                if &retry.name != name {
                    self.set_notice(
                        format!("History sync for workflow {} is still pending; run /workflow {} to retry without appending.", retry.name, retry.name),
                        Role::Warning,
                    );
                    return;
                }
                self.jobs.project_generation = self.jobs.project_generation.wrapping_add(1);
                let switch = Switch::Project(change.clone(), self.jobs.project_generation);
                self.jobs.switching = Some(switch.clone());
                self.start_workflow_sync(switch, &old, true, sync_workflow);
                return;
            }
            self.jobs.workflow_retry = None;
        }
        // Capture identity at the gesture, not after a slow discovery/probe.
        let Ok(leaf) = old.session.lock().map(|s| s.active_leaf_id()) else {
            self.set_notice("cannot lock session", Role::Error);
            return;
        };
        let mode = old.permissions.mode();
        let config = self.config.clone();
        self.jobs.project_generation = self.jobs.project_generation.wrapping_add(1);
        let switch = Switch::Project(change.clone(), self.jobs.project_generation);
        self.set_notice(switch.label(), Role::Muted);
        self.jobs.switching = Some(switch.clone());
        let tx = self.jobs.bg_tx.clone();
        tokio::spawn(async move {
            let paths = old.paths.clone();
            let result = async {
                let (candidate, prompts, workflows) = tokio::task::spawn_blocking(move || {
                    let (candidate, prompts) = match change {
                        ProjectChange::Trust => (trusted_config(&paths, &config)?, Vec::new()),
                        ProjectChange::Workflow(name) => workflow_config(&paths, config, &name)?,
                    };
                    let workflows = available_workflows(&paths, candidate.trust)
                        .into_iter()
                        .map(|name| {
                            let description = workflow_description(&name);
                            (name, description)
                        })
                        .collect();
                    Ok::<_, anyhow::Error>((candidate, prompts, workflows))
                })
                .await??;
                let rebuild = app::prepare_rebuild(&old, candidate).await?;
                Ok::<_, anyhow::Error>(Box::new(PreparedProject::Candidate(Box::new(
                    PreparedCandidate {
                        rebuild,
                        prompts,
                        workflows,
                        leaf,
                        mode,
                    },
                ))))
            }
            .await
            .map_err(|error| format!("{error:#}"));
            let _ = tx.send(BgEvent::ProjectPrepared { switch, result });
        });
    }

    pub(super) fn finish_project_switch(
        &mut self,
        switch: Switch,
        result: std::result::Result<Box<PreparedProject>, String>,
    ) {
        self.finish_project_switch_with_sync(switch, result, sync_workflow);
    }

    // One injectable disk boundary; production and the failure test take
    // precisely the same prepare/install/write/retry path.
    fn finish_project_switch_with_sync(
        &mut self,
        switch: Switch,
        result: std::result::Result<Box<PreparedProject>, String>,
        sync: impl FnOnce(Option<std::fs::File>) -> Result<()> + Send + 'static,
    ) {
        if self.jobs.switching.as_ref() != Some(&switch) {
            return;
        }
        let Switch::Project(change, _) = &switch else {
            return;
        };
        let result = result.map(|prepared| *prepared);
        let (rebuild, prompts, workflows, leaf, mode) = match result {
            Ok(PreparedProject::Candidate(prepared)) => {
                let PreparedCandidate {
                    rebuild,
                    prompts,
                    workflows,
                    leaf,
                    mode,
                } = *prepared;
                (rebuild, prompts, workflows, leaf, mode)
            }
            Ok(PreparedProject::Synced { result, retry }) => {
                self.jobs.switching = None;
                if let ProjectChange::Workflow(name) = change {
                    match result {
                        Ok(()) => {
                            self.jobs.workflow_retry = None;
                            self.set_notice(
                                if retry {
                                    format!(
                                        "workflow {name} history synced; no prompts added again"
                                    )
                                } else {
                                    format!("workflow {name} started")
                                },
                                Role::Success,
                            );
                        }
                        Err(error) => {
                            // The profile and prompt entries have already
                            // landed. A persistence error is NOT a rollback.
                            self.set_notice(
                                format!("workflow {name} applied in memory; history sync failed: {error}. Run /workflow {name} to retry sync without adding prompts."),
                                Role::Warning,
                            );
                        }
                    }
                }
                self.finish_settings_switch();
                return;
            }
            Err(error) => {
                self.project_switch_failed(change, &error);
                return;
            }
        };

        let result = (|| {
            let current = self.core().context("no running configuration")?;
            if current.permissions.mode() != mode
                || current
                    .session
                    .lock()
                    .map_err(|_| anyhow!("cannot lock session"))?
                    .active_leaf_id()
                    != leaf
            {
                bail!("the session changed while preparing this switch; try again");
            }
            let skills = rebuild.skills().clone();
            let core = rebuild.commit(current)?;
            Ok((core, skills))
        })();

        let (core, skills) = match result {
            Ok(result) => result,
            Err(error) => {
                self.project_switch_failed(change, &format!("{error:#}"));
                return;
            }
        };
        // commit() has already recorded its effects in the shared session.
        // Install the corresponding tool surface now, before the first
        // workflow entry can become visible. Keep the switch gate closed
        // until all required disk work completes.
        self.apply_core(core.clone());
        let sources = &mut self.completion.completion_sources;
        sources.skills = indexed_skill_choices(&skills);
        sources.workflows = workflows;
        sources.profiles = self
            .config
            .profiles
            .iter()
            .map(|(name, p)| (name.clone(), p.description.clone().unwrap_or_default()))
            .collect();
        self.completion.completion_cache.replace(None);
        match change {
            ProjectChange::Trust => {
                self.options.trust = true;
                self.options.skills = skills;
                self.jobs.switching = None;
                self.set_notice(
                    "trusted for this session: project config is loaded",
                    Role::Success,
                );
                self.finish_settings_switch();
            }
            ProjectChange::Workflow(name) => {
                let total = prompts.len();
                let mut written = 0;
                let result = (|| {
                    let mut session = core
                        .session
                        .lock()
                        .map_err(|_| anyhow!("cannot lock session"))?;
                    // On a fresh session the header is the sole leaf and
                    // cannot be checked out; appending creates the branch.
                    if let Some(leaf) = session.active_leaf_id()
                        && session.tree.header().is_none_or(|header| header.id != leaf)
                    {
                        let target = session
                            .tree
                            .resolve_checkout(&leaf)
                            .map_err(|error| anyhow!("{error}"))?;
                        session.checkout(&target, &format!("workflow {name}"))?;
                    }
                    for content in prompts {
                        session.append(EntryKind::User(UserData {
                            attachments: Vec::new(),
                            content,
                        }))?;
                        written += 1;
                    }
                    Ok::<_, anyhow::Error>(())
                })();

                // Refresh the exact entries that landed. The normal refresh
                // also fsyncs the session; explicitly skip that here.
                self.refresh_synced_session_blocks();
                if let Err(error) = result {
                    self.jobs.workflow_retry = Some(WorkflowRetry::new(&core, name, true));
                    self.jobs.switching = None;
                    self.set_notice(
                        format!("workflow {name} profile applied, but history write incomplete ({written}/{total} prompts): {error:#}. Inspect/reopen this session before starting another workflow."),
                        Role::Error,
                    );
                    self.finish_settings_switch();
                    return;
                }
                self.jobs.workflow_retry = Some(WorkflowRetry::new(&core, name, false));
                self.start_workflow_sync(switch, &core, false, sync);
            }
        }
    }

    fn start_workflow_sync(
        &mut self,
        switch: Switch,
        core: &Arc<Core>,
        retry: bool,
        sync: impl FnOnce(Option<std::fs::File>) -> Result<()> + Send + 'static,
    ) {
        self.set_notice("Saving workflow history…", Role::Muted);
        // Clone the exact open session data handle. Do not hold its mutex
        // while syncing: the input loop reads session state for status.
        let file = core
            .session
            .lock()
            .map_err(|_| anyhow!("cannot lock session"))
            .and_then(|session| session.sync_handle().map_err(anyhow::Error::from));
        let tx = self.jobs.bg_tx.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || file.and_then(sync))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result)
                .map_err(|error| format!("{error:#}"));
            let _ = tx.send(BgEvent::ProjectPrepared {
                switch,
                result: Ok(Box::new(PreparedProject::Synced { result, retry })),
            });
        });
    }

    fn project_switch_failed(&mut self, change: &ProjectChange, error: &str) {
        self.jobs.switching = None;
        self.set_notice(
            format!(
                "{}: {error}",
                match change {
                    ProjectChange::Trust => "cannot trust project",
                    ProjectChange::Workflow(_) => "workflow failed",
                }
            ),
            Role::Error,
        );
        self.finish_settings_switch();
    }
}

fn trusted_config(paths: &crate::Paths, current: &Config) -> Result<Config> {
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
    crate::verify_setup::fill_unconfigured(&mut fresh, paths);
    // Keep the runtime selections the user already made on the command line
    // or in this session.
    fresh.model.endpoint = current.model.endpoint.clone();
    fresh.model.model = current.model.model.clone();
    fresh.model.api_key = current.model.api_key.clone();
    fresh.model.context_window = current.model.context_window;
    fresh.profile_name = current.profile_name.clone();
    fresh.model_profile_override = current.model_profile_override.clone();
    fresh.ui.theme = current.ui.theme.clone();
    fresh.session = current.session.clone();
    fresh.trust = true;
    Ok(fresh)
}

fn workflow_config(
    paths: &crate::Paths,
    mut config: Config,
    name: &str,
) -> Result<(Config, Vec<String>)> {
    let global = paths.workflows_dir().join(format!("{name}.toml"));
    let project = paths
        .project_dir()
        .join("workflows")
        .join(format!("{name}.toml"));
    let workflow = if global.is_file() {
        load_workflow_file(&global).map_err(anyhow::Error::msg)?
    } else if project.is_file() {
        if !config.trust {
            bail!("project workflows require trust; type /trust confirm to load them");
        }
        load_workflow_file(&project).map_err(anyhow::Error::msg)?
    } else if let Some(bundled) = workflows::get(name) {
        bundled.clone()
    } else {
        let names = available_workflows(paths, config.trust);
        bail!(
            "unknown workflow {name:?}; available: {}",
            if names.is_empty() {
                "none".into()
            } else {
                names.join(", ")
            }
        );
    };
    if !workflow.steps.is_empty() {
        bail!(
            "workflow {name} has deterministic steps; run it from the shell with `tot workflow run {name}`"
        );
    }
    let skills = SkillIndex::load(paths, config.trust);
    let mut prompts = vec![workflow.prompt];
    for skill_name in &workflow.skills {
        let skill = skills.get(skill_name).with_context(|| {
            format!(
                "workflow {name} uses unknown skill {skill_name:?}; available: {}",
                skills.names().join(", ")
            )
        })?;
        prompts.push(format!(
            "{}\n\n{}",
            crate::tools::skill::skill_marker(&skill.name),
            skill.full_text()
        ));
    }
    if let Some(profile) = &workflow.profile {
        if !config.profiles.contains_key(profile) {
            bail!(
                "workflow {name} uses unknown profile {profile:?}; available: {}",
                config
                    .profiles
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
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
    Ok((config, prompts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_workflow_fsync_keeps_its_profile_and_retries_without_reappending() {
        let (_dir, fixture) = super::super::tests::test_app().await;
        let runtime = app::create_runtime(
            fixture.config.clone(),
            fixture.core().unwrap().paths.clone(),
            RuntimeOptions::default(),
        )
        .await
        .unwrap();
        let mut ui = App::new(runtime, fixture.options.clone()).unwrap();
        let old = ui.core().unwrap().clone();
        let name = "sync-fixture";
        let mut config = ui.config.clone();
        let mut profile = config.profile().clone();
        profile.packs.clear();
        profile.tools = vec!["read".into()];
        config.profile_name = format!("workflow-{name}");
        config.profiles.insert(config.profile_name.clone(), profile);
        let leaf = old.session.lock().unwrap().active_leaf_id();
        let mode = old.permissions.mode();
        let prepared = app::prepare_rebuild(&old, config).await.unwrap();
        let switch = Switch::Project(ProjectChange::Workflow(name.into()), 1);
        ui.jobs.project_generation = 1;
        ui.jobs.switching = Some(switch.clone());
        let prompts = vec![
            "Workflow fixture instructions".into(),
            "[skill: fixture]\n\nSkill instructions".into(),
        ];
        let result = Ok(Box::new(PreparedProject::Candidate(Box::new(
            PreparedCandidate {
                rebuild: prepared,
                prompts,
                workflows: Vec::new(),
                leaf,
                mode,
            },
        ))));
        // A blocked sync must not hold the session mutex or UI. Fail it on
        // the worker, never by damaging a real session or invoking a model.
        let (started, sync_running) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        ui.finish_project_switch_with_sync(switch, result, move |file| {
            assert!(file.is_some());
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            bail!("injected fsync failure")
        });
        tokio::time::timeout(Duration::from_secs(5), sync_running)
            .await
            .unwrap()
            .unwrap();
        assert!(ui.jobs.switching.is_some());
        assert_eq!(ui.config.profile_name(), "workflow-sync-fixture");
        let active = ui.core().unwrap().clone();
        assert!(!Arc::ptr_eq(&old, &active));
        assert!(
            !active
                .surface
                .tools
                .iter()
                .any(|tool| tool.name() == "write")
        );
        let leaf_after_write = active.session.try_lock().unwrap().active_leaf_id();
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(6), ui.settle())
            .await
            .unwrap();
        assert!(ui.notice.as_ref().is_some_and(|(msg, role, ..)| {
            *role == Role::Warning
                && msg.contains("injected fsync failure")
                && msg.contains("retry sync")
        }));
        assert!(Arc::ptr_eq(ui.core().unwrap(), &active));

        // Retry the actual public command; this fixture has no workflow
        // definition on disk, so a new rebuild would necessarily fail.
        ui.run_command("/workflow sync-fixture").await;
        assert!(ui.jobs.switching.is_some());
        tokio::time::timeout(Duration::from_secs(6), ui.settle())
            .await
            .unwrap();
        assert!(
            ui.notice
                .as_ref()
                .is_some_and(|(msg, ..)| msg.contains("no prompts added again"))
        );
        assert!(ui.jobs.workflow_retry.is_none());
        assert!(Arc::ptr_eq(ui.core().unwrap(), &active));
        let session = active.session.lock().unwrap();
        assert_eq!(session.active_leaf_id(), leaf_after_write);
        for prompt in [
            "Workflow fixture instructions",
            "[skill: fixture]\n\nSkill instructions",
        ] {
            assert_eq!(
                session
                    .branch_entries()
                    .iter()
                    .filter(
                        |entry| matches!(&entry.kind, EntryKind::User(u) if u.content == prompt)
                    )
                    .count(),
                1,
                "{prompt}"
            );
        }
    }

    #[tokio::test]
    async fn incomplete_workflow_history_cannot_be_appended_again() {
        let (_dir, mut ui) = super::super::tests::test_app().await;
        let core = ui.core().unwrap().clone();
        core.session
            .lock()
            .unwrap()
            .append(EntryKind::User(UserData {
                attachments: Vec::new(),
                content: "Already written workflow fixture prompt".into(),
            }))
            .unwrap();
        let leaf = core.session.lock().unwrap().active_leaf_id();
        ui.jobs.workflow_retry = Some(WorkflowRetry::new(&core, "coding", true));
        ui.run_command("/workflow coding").await;
        assert!(ui.jobs.switching.is_none());
        assert!(
            ui.notice
                .as_ref()
                .is_some_and(|(msg, ..)| msg.contains("partial write"))
        );
        assert_eq!(core.session.lock().unwrap().active_leaf_id(), leaf);
    }
}
