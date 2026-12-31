//! Prepare a distinct runtime without dropping the current session or
//! blocking the input loop. Failed handoffs retain the active runtime, writer and draft.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Action {
    New,
    Resume(String),
    List,
    Pick(PathBuf),
}

impl Action {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::New => "Opening a new session…",
            Self::List => "Reading session list…",
            Self::Resume(s) if s.is_empty() => "Reading session list…",
            _ => "Opening session…",
        }
    }
}

struct Candidate {
    runtime: Runtime,
    plan: Vec<(String, PlanStatus)>,
    blocks: Vec<render::Block>,
    used: u32,
    target: Option<PathBuf>,
}

enum Outcome {
    Note(String, Role),
    NoMatch(String, String),
    Picker(Vec<SessionItem>),
    Ready(Box<Candidate>),
}

pub(super) struct Completion {
    source: Arc<Core>,
    action: Action,
    result: Result<Outcome>,
    // Same snapshot drives the picker and /resume argument completion.
    choices: Option<Vec<(String, String)>>,
}

impl App {
    pub(super) fn start_session_job(&mut self, action: Action) {
        if self.turn.turn_active
            || self.jobs.switching.is_some()
            || self.talk_media.busy_for_switch()
        {
            self.set_notice(
                "finish current work before switching sessions",
                Role::Warning,
            );
            return;
        }
        let Some(source) = self.core().cloned() else {
            return;
        };
        let config = self.config.clone();
        self.jobs.switching = Some(Switch::Session(action.clone()));
        self.set_notice(action.label(), Role::Muted);
        let tx = self.jobs.bg_tx.clone();
        let task_source = source.clone();
        let task_action = action.clone();
        let cancel = tokio_util::sync::CancellationToken::new();
        self.jobs.session_task = Some(cancel.clone());
        let executor = tokio::runtime::Handle::current();
        // create_runtime uses async HTTP as well as synchronous startup,
        // session repair, and file I/O. Keep both off the input executor.
        let job = tokio::task::spawn_blocking(move || {
            let mut choices = None;
            let result = executor.block_on(async {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(anyhow!("session change cancelled")),
                    result = prepare(&task_source, config, task_action, &mut choices) => result,
                }
            });
            (result, choices)
        });
        tokio::spawn(async move {
            let (result, choices) = job.await.unwrap_or_else(|e| (Err(e.into()), None));
            let _ = tx.send(BgEvent::Session(Completion {
                source,
                action,
                result,
                choices,
            }));
        });
    }

    pub(super) fn finish_session_job(&mut self, done: Completion) {
        if self.jobs.switching.as_ref() != Some(&Switch::Session(done.action)) {
            return;
        }
        self.jobs.switching = None;
        self.jobs.session_task = None;
        if !self.core().is_some_and(|c| Arc::ptr_eq(c, &done.source)) {
            self.set_notice(
                "session changed while loading; result discarded",
                Role::Warning,
            );
            return;
        }
        if let Some(choices) = done.choices {
            self.completion.completion_sources.sessions = choices;
            self.completion.completion_cache.replace(None);
        }
        match done.result {
            Err(error) => self.set_notice(
                format!("cannot switch session: {error:#}; current session kept"),
                Role::Error,
            ),
            Ok(Outcome::Note(text, role)) => self.set_notice(text, role),
            Ok(Outcome::NoMatch(argument, why)) => {
                self.transcript.push_note("resume", why, true);
                self.set_notice(format!("no session matches {argument:?}"), Role::Error);
            }
            Ok(Outcome::Picker(items)) => {
                // A read-only hotkey may have opened a different view during
                // the scan. Do not take its focus to display stale choices.
                if self.overlay.modal.is_some() {
                    self.set_notice(
                        "session list ready; reopen it when finished here",
                        Role::Muted,
                    );
                    return;
                }
                self.notice = None;
                self.overlay.modal = Some(ModalData::Sessions(SessionsModal {
                    items,
                    selected: 0,
                    scroll: 0,
                }));
            }
            Ok(Outcome::Ready(candidate)) => {
                let Candidate {
                    runtime,
                    plan,
                    blocks,
                    used,
                    target,
                } = *candidate;
                self.completion.completion_sources.skills =
                    indexed_skill_choices(&runtime.startup_skills);
                self.completion.completion_cache.replace(None);
                self.runtime = Some(runtime);
                self.turn.floor_seq = 0;
                self.transcript = Transcript::new(self.config.ui.show_reasoning);
                self.plan = plan;
                self.transcript.set_session(blocks);
                self.update_from_core(used);
                self.warm_models();
                self.warnings_seen = 0;
                self.sync_session_warnings();
                let text = match target {
                    Some(path) => format!("session: {}", path.display()),
                    None => format!("new session {}", self.header.session),
                };
                self.set_notice(text, Role::Success);
            }
        }
    }
}

async fn prepare(
    source: &Arc<Core>,
    config: Config,
    action: Action,
    choices: &mut Option<Vec<(String, String)>>,
) -> Result<Outcome> {
    let (current, file) = {
        let session = source.session.lock().unwrap_or_else(|p| p.into_inner());
        if matches!(action, Action::New) && session.is_untouched() {
            return Ok(Outcome::Note(
                "already in a fresh session".into(),
                Role::Muted,
            ));
        }
        (session.path.clone(), session.sync_handle()?)
    };
    if current.is_none() && !matches!(action, Action::New) {
        return Ok(Outcome::Note(
            "sessions are disabled (--no-session)".into(),
            Role::Warning,
        ));
    }
    let target = match action {
        Action::New => None,
        Action::Pick(path) => Some(path),
        Action::List | Action::Resume(_) => {
            let mut rows = scan_sessions(&source.paths);
            *choices = Some(
                rows.iter()
                    .map(|item| (item.id.clone(), item.preview.clone()))
                    .collect(),
            );
            let resume = matches!(action, Action::Resume(_));
            if resume {
                rows.retain(|item| current.as_ref() != Some(&item.path));
            }
            if rows.is_empty() {
                return Ok(Outcome::Note(
                    if resume {
                        "no other sessions to resume for this project"
                    } else {
                        "no sessions for this project"
                    }
                    .into(),
                    Role::Muted,
                ));
            }
            match action {
                Action::Resume(s) if !s.is_empty() => {
                    if s == "last" {
                        Some(rows[0].path.clone())
                    } else {
                        match match_session(&rows, &s) {
                            Ok(path) => Some(path),
                            Err(why) => return Ok(Outcome::NoMatch(s, why)),
                        }
                    }
                }
                _ => return Ok(Outcome::Picker(rows)),
            }
        }
    };
    if target.is_some() && target == current {
        return Ok(Outcome::Note("already in this session".into(), Role::Muted));
    }
    if let Some(file) = file {
        file.sync_data().context("cannot flush current session")?;
    }
    let options = RuntimeOptions {
        path_jail: source.path_jail,
        engagement: Some(
            source
                .services
                .security
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .engagement_name
                .clone(),
        ),
        no_session: current.is_none(),
        no_redact: !config.session.redact,
        resume: target.clone(),
        continue_last: false,
        approver: source.approver.clone(),
    };
    // Each distinct target has its own writer lock. Keep the old runtime
    // alive until the candidate is usable, even for ephemeral sessions.
    let runtime = app::create_runtime(config, source.paths.clone(), options).await?;
    let (plan, blocks) = {
        let mut session = runtime.session.lock().unwrap_or_else(|p| p.into_inner());
        session.fsync()?;
        (
            plan_snapshot(&session),
            render::blocks_from_session_after(&session, 0),
        )
    };
    let used = estimate_used(&runtime.core);
    if choices.is_none() && current.is_some() {
        *choices = Some(
            scan_sessions(&source.paths)
                .into_iter()
                .map(|row| (row.id, row.preview))
                .collect(),
        );
    }
    Ok(Outcome::Ready(Box::new(Candidate {
        runtime,
        plan,
        blocks,
        used,
        target,
    })))
}
