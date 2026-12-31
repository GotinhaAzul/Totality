//! Project-configuration transitions. Discovery and provider I/O run outside
//! the input loop; the UI owns the single compare-and-install point.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProjectChange {
    Workflow(String),
    Trust,
}

pub(super) struct PreparedProject {
    rebuild: app::PreparedRebuild,
    prompts: Vec<String>,
    workflows: Vec<(String, String)>,
    leaf: Option<String>,
    mode: crate::policy::PermissionMode,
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
                Ok::<_, anyhow::Error>(Box::new(PreparedProject {
                    rebuild,
                    prompts,
                    workflows,
                    leaf,
                    mode,
                }))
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
        if self.jobs.switching.as_ref() != Some(&switch) {
            return;
        }
        let Switch::Project(change, _) = switch else {
            return;
        };
        self.jobs.switching = None;
        let result = result.map_err(anyhow::Error::msg).and_then(|prepared| {
            let current = self.core().context("no running configuration")?;
            if current.permissions.mode() != prepared.mode
                || current
                    .session
                    .lock()
                    .map_err(|_| anyhow!("cannot lock session"))?
                    .active_leaf_id()
                    != prepared.leaf
            {
                bail!("the session changed while preparing this switch; try again");
            }
            let skills = prepared.rebuild.skills().clone();
            let core = prepared.rebuild.commit(current)?;
            if let ProjectChange::Workflow(name) = &change {
                let mut session = core
                    .session
                    .lock()
                    .map_err(|_| anyhow!("cannot lock session"))?;
                // On a fresh session the header is the sole leaf and is
                // deliberately not a checkout target. Appending the first
                // prompt already creates the initial branch.
                if let Some(leaf) = session.active_leaf_id()
                    && session.tree.header().is_none_or(|header| header.id != leaf)
                {
                    let target = session
                        .tree
                        .resolve_checkout(&leaf)
                        .map_err(|error| anyhow!("{error}"))?;
                    session.checkout(&target, &format!("workflow {name}"))?;
                }
                for content in prepared.prompts {
                    session.append(EntryKind::User(UserData {
                        attachments: Vec::new(),
                        content,
                    }))?;
                }
                session.fsync()?;
            }
            Ok((core, skills, prepared.workflows))
        });
        match result {
            Ok((core, skills, workflows)) => {
                self.apply_core(core);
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
                        self.set_notice(
                            "trusted for this session: project config is loaded",
                            Role::Success,
                        );
                    }
                    ProjectChange::Workflow(name) => {
                        self.refresh_session_blocks();
                        self.set_notice(format!("workflow {name} started"), Role::Success);
                    }
                }
            }
            Err(error) => self.set_notice(
                format!(
                    "{}: {error}",
                    match change {
                        ProjectChange::Trust => "cannot trust project",
                        ProjectChange::Workflow(_) => "workflow failed",
                    }
                ),
                Role::Error,
            ),
        }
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
