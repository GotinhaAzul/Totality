//! Build the runtime core: resolve the model, open or create a session, load
//! external tools, and compute the active tool list and system prompt.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use tokio_util::sync::CancellationToken;

use crate::agent::agents_md::AgentsMd;
use crate::agent::{ContextWindow, Core, Model, RunLimits, ToolSurface, WindowSource, prompt};
use crate::config::{Config, ModelProfile};
use crate::context::{OutputReservation, StaticPrompt, TokenBudget, ToolSpecCost};
use crate::external;
use crate::media::VisionSettings;
use crate::paths::Paths;
use crate::policy::{Permissions, Policy};
use crate::provider::{Engine, OpenAiCompatProvider, Provider, StructuredRequest, ToolSpec, probe};
use crate::security::SecurityState;
use crate::session::{
    APP_VERSION, CustomData, EntryKind, Session, SessionContextWindow, SessionData,
    SessionPermissions,
};
use crate::skills::SkillIndex;
use crate::tools::{BgRegistry, ReadTracker, SessionHandle, SessionHandle as Handle, ToolRegistry};

#[derive(Clone, Default)]
pub struct RuntimeOptions {
    pub path_jail: bool,
    pub engagement: Option<String>,
    pub no_session: bool,
    /// Disable secret redaction for this session. Recorded in the header.
    pub no_redact: bool,
    pub resume: Option<PathBuf>,
    pub continue_last: bool,
    /// Frontend approval gate for tool calls; `None` for the CLI and TUI.
    pub approver: Option<Arc<dyn crate::tools::ToolApprover>>,
}

impl std::fmt::Debug for RuntimeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeOptions")
            .field("path_jail", &self.path_jail)
            .field("engagement", &self.engagement)
            .field("no_session", &self.no_session)
            .field("no_redact", &self.no_redact)
            .field("resume", &self.resume)
            .field("continue_last", &self.continue_last)
            .field("approver", &self.approver.is_some())
            .finish()
    }
}

pub struct Runtime {
    pub core: Arc<Core>,
    pub session: SessionHandle,
    /// Skills advertised when this runtime's startup prompt was assembled.
    pub startup_skills: SkillIndex,
    /// Successful discovery for the current endpoint, if still valid.
    pub startup_models: Option<Vec<String>>,
}

const START_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const START_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const START_RETRY_INTERVAL: Duration = Duration::from_millis(250);

/// Explicit wire format used when the conformance probe did not find native
/// tool calls. `recover_output` already recognizes `<tool_call>` blocks.
const REPAIR_PROTOCOL: &str = "\n\n## Tool calls\n\
This server does not return structured tool calls. When you need a tool, write exactly one call as:\n\
<tool_call>{\"name\":\"tool_name\",\"arguments\":{...}}</tool_call>\n\
Use a bare block, not a fenced code block. Give the final answer in prose when no tool is needed.";

/// Append the text-call instructions only when the probe found that native
/// calls do not work. A configured `tool_mode = repair` still sends `tools[]`
/// when the probe returned `native_ok`; telling that model the server is
/// text-only would push it off the path the probe just verified. When the
/// probe also made the request drop `tools[]` (`rejected_400`), include the
/// argument reference the request can no longer carry.
fn repair_protocol(
    probe: Option<&probe::ToolProbe>,
    tools: &[Arc<dyn crate::tools::Tool>],
    tools_sent: bool,
) -> Option<String> {
    if tools.is_empty() {
        return None;
    }
    let probe = probe?;
    if probe.native() {
        return None;
    }
    let mut text = REPAIR_PROTOCOL.to_string();
    if !tools_sent {
        text.push_str(&prompt::tool_argument_reference(tools));
    }
    Some(text)
}

/// Run the configured startup command once when the endpoint is unreachable,
/// then wait for it to come up. Empty `model.start_command` disables this.
async fn ensure_endpoint(
    provider: &OpenAiCompatProvider,
    config: &crate::config::ModelConfig,
) -> Result<()> {
    let command = config.start_command.trim();
    if command.is_empty() {
        return Ok(());
    }
    if probe::list_models_with_timeout(provider, START_PROBE_TIMEOUT)
        .await
        .is_ok()
    {
        return Ok(());
    }
    tracing::info!(command = %command, "model endpoint is down; running model.start_command");
    let mut process = crate::platform::shell::command().map_err(anyhow::Error::msg)?;
    process
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(START_COMMAND_TIMEOUT, process.output())
        .await
        .with_context(|| {
            format!(
                "model.start_command timed out after {}s",
                START_COMMAND_TIMEOUT.as_secs()
            )
        })?
        .context("cannot run model.start_command")?;
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        // A failed command did not start the endpoint; waiting out the retry
        // window only delays the diagnostic by another 30 seconds.
        tracing::warn!(
            status = %output.status,
            stderr = %stderr,
            "model.start_command exited non-zero"
        );
        if stderr.is_empty() {
            bail!("model.start_command failed ({})", output.status);
        }
        bail!("model.start_command failed ({}): {stderr}", output.status);
    }
    let deadline = tokio::time::Instant::now() + START_COMMAND_TIMEOUT;
    loop {
        if probe::list_models_with_timeout(provider, START_PROBE_TIMEOUT)
            .await
            .is_ok()
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            if stderr.is_empty() {
                bail!(
                    "model.start_command did not bring {} up within {}s",
                    config.endpoint,
                    START_COMMAND_TIMEOUT.as_secs()
                );
            }
            bail!(
                "model.start_command did not bring {} up within {}s: {stderr}",
                config.endpoint,
                START_COMMAND_TIMEOUT.as_secs()
            );
        }
        tokio::time::sleep(START_RETRY_INTERVAL).await;
    }
}

/// Resolve the model, endpoint bring-up, and startup warnings. With a model
/// and a start command, bring-up is deferred so the TUI opens at once; the
/// first turn waits for the gate.
async fn resolve_startup_model(config: &mut Config) -> Result<(String, bool, Vec<String>)> {
    if let Ok(endpoint) = crate::paths::env_var("ENDPOINT")
        && !endpoint.trim().is_empty()
    {
        config.model.endpoint = endpoint;
    }
    let mut model = config.model.model.trim().to_string();
    let start_command = config.model.start_command.trim();
    // With a model already selected, endpoint bring-up runs in the background
    // so the TUI opens at once; the first turn waits for the gate. With no
    // model it still runs first: auto-selection needs a reachable endpoint.
    let deferred_start = !model.is_empty() && !start_command.is_empty();
    let mut warnings = Vec::new();
    if model.is_empty() {
        let probe_provider = OpenAiCompatProvider::new(&config.model, model.clone())?;
        if let Err(error) = ensure_endpoint(&probe_provider, &config.model).await {
            tracing::warn!(%error, "model endpoint is not available");
            warnings.push(format!("model endpoint is not available: {error}"));
        }
        // The TUI must open without a model so the user can configure one
        // with the guided /login setup. Auto-select only when the endpoint names one model;
        // every other outcome becomes a warning.
        let api = crate::provider::endpoint_urls(&config.model.endpoint).api;
        let probed =
            tokio::time::timeout(Duration::from_secs(3), probe::list_models(&probe_provider)).await;
        match probed {
                Ok(Ok(models)) => match models.len() {
                    0 => warnings.push(format!(
                        "not logged in: {api}/models reports no models; load a model or open /login setup to connect another provider"
                    )),
                    1 => model = models[0].clone(),
                    _ => warnings.push(format!(
                        "not logged in: {api}/models exposes {} models; open /login setup to choose one",
                        models.len()
                    )),
                },
                Ok(Err(error)) => warnings.push(format!(
                    "not logged in: no model is set and {api}/models failed: {error}. Start the inference server or open /login setup to connect another provider"
                )),
                Err(_) => warnings.push(format!(
                    "not logged in: no model is set and {api}/models did not answer within 3s. Start the inference server or open /login setup to connect another provider"
                )),
            }
    }
    Ok((model, deferred_start, warnings))
}

struct SessionSetup<'a> {
    paths: &'a Paths,
    options: &'a RuntimeOptions,
    config: &'a Config,
    model: &'a str,
    redact: bool,
    window_truth: Option<&'a probe::WindowTruth>,
    output: OutputReservation,
    permissions: &'a Permissions,
    session_permissions: &'a SessionPermissions,
    startup_warnings: Vec<String>,
    window_notice: Option<String>,
}

/// A warning when a resumed session's recorded cwd cannot mean anything on
/// this platform, so the user knows relative file paths will resolve from the
/// current directory instead.
fn foreign_cwd_warning(header_cwd: &str, current_cwd: &std::path::Path) -> Option<String> {
    if !crate::paths::foreign_absolute(header_cwd) {
        return None;
    }
    Some(format!(
        "resumed session was recorded in {header_cwd}, an absolute path from another platform; this run resolves relative paths from {} and a rewind may not find the files it recorded",
        current_cwd.display()
    ))
}

/// Open the resume target or a new session, record this run's permissions,
/// redaction mode, sandbox, and window facts, and return the shared sandbox.
fn prepare_session(
    setup: SessionSetup<'_>,
) -> Result<(Session, Option<Arc<crate::sandbox::Sandbox>>)> {
    if !setup.options.no_session {
        setup.paths.ensure_dirs()?;
    }
    let session_path = if let Some(path) = &setup.options.resume {
        Some(path.clone())
    } else if setup.options.continue_last {
        Session::latest_path(setup.paths)?
    } else {
        None
    };
    let mut session = match session_path {
        Some(path) => {
            let mut session = Session::open_with(&path, Some(setup.redact))
                .with_context(|| format!("cannot resume {}", path.display()))?;
            if let Some(header) = session.header().cloned() {
                if header.endpoint != setup.config.model.endpoint {
                    let warning = format!(
                        "resumed session used endpoint {}; now using {}",
                        header.endpoint, setup.config.model.endpoint
                    );
                    tracing::warn!("{warning}");
                    session.warnings.push(warning);
                }
                if header.model != setup.model {
                    let warning = format!(
                        "resumed session used model {}; now using {}",
                        header.model, setup.model
                    );
                    tracing::warn!("{warning}");
                    session.warnings.push(warning);
                }
                if let Some(warning) = foreign_cwd_warning(&header.cwd, &setup.paths.cwd) {
                    tracing::warn!("{warning}");
                    session.warnings.push(warning);
                }
            }
            session
        }
        None => Session::create(
            setup.paths,
            SessionData {
                cwd: crate::platform::fs::display_path(&setup.paths.cwd)
                    .display()
                    .to_string(),
                endpoint: setup.config.model.endpoint.clone(),
                model: setup.model.to_string(),
                profile: setup.config.profile_name().to_string(),
                app: APP_VERSION.to_string(),
                redact: setup.redact,
                context: session_context(setup.window_truth, setup.output),
                permissions: Some(setup.session_permissions.clone()),
            },
            setup.options.no_session,
        )?,
    };
    // A resumed session keeps its original header; record the policy this
    // run uses when it differs.
    if session
        .header()
        .and_then(|header| header.permissions.as_ref())
        != Some(setup.session_permissions)
        && let Err(error) = session.append(EntryKind::Custom(
            CustomData::new("permissions")
                .with("mode", setup.session_permissions.mode.as_str())
                .with("rules_hash", setup.session_permissions.rules_hash.as_str())
                .with("rules", setup.session_permissions.rules),
        ))
    {
        tracing::warn!(%error, "cannot record the permission mode in the session");
    }
    let mode = setup.permissions.mode();
    if mode.explicit_only() {
        // Config files cannot select these; only the explicit flag reaches here.
        let label = mode.label();
        if let Err(error) = session.append(EntryKind::Custom(
            CustomData::new("permission-mode")
                .with("mode", label)
                .with("source", format!("--{label}")),
        )) {
            tracing::warn!(%error, "cannot record --{label} in the session");
        }
        session.warnings.push(if mode.unrestricted() {
            "--yolo: no restrictions; every tool call runs without asking, and deny rules, the provenance approval, and the destructive git guard are off".into()
        } else {
            "--skip-ask: every tool call runs without asking; deny rules, the provenance approval, and the destructive git guard still apply".into()
        });
    }
    session.warnings.extend(setup.startup_warnings);
    let recorded_redact = session.header().map(|header| header.redact).unwrap_or(true);
    if recorded_redact != setup.redact {
        if let Err(error) = session.append(EntryKind::Custom(
            CustomData::new("redaction").with("enabled", setup.redact),
        )) {
            tracing::warn!(%error, "cannot record the redaction mode in the session");
        }
        if setup.redact {
            session
                .warnings
                .push("secret redaction was re-enabled for this resumed no-redact session".into());
        } else {
            session.warnings.push(
                "secret redaction is disabled for this session by --no-redact; secrets may be written to disk"
                    .into(),
            );
        }
    }
    if let Some(notice) = setup.window_notice {
        session.warnings.push(notice);
    }
    // Build the OS sandbox before any turn. A requested sandbox that cannot
    // start is a hard error; it never silently falls back to unsandboxed
    // execution. `--no-sandbox` is the explicit escape hatch.
    let sandbox = if setup.config.sandbox == crate::config::SandboxMode::Off {
        None
    } else {
        let sandbox = crate::sandbox::Sandbox::new(setup.config.sandbox, setup.paths.cwd.clone())
            .map_err(anyhow::Error::msg)?;
        Some(Arc::new(sandbox))
    };
    if setup.config.sandbox_explicit {
        let backend = sandbox
            .as_ref()
            .map(|sandbox| sandbox.label())
            .unwrap_or("off");
        if let Err(error) = session.append(EntryKind::Custom(
            CustomData::new("sandbox")
                .with("mode", setup.config.sandbox.label())
                .with("backend", backend),
        )) {
            tracing::warn!(%error, "cannot record the sandbox mode in the session");
        }
        if setup.config.sandbox == crate::config::SandboxMode::Off {
            session.warnings.push(
                "sandbox disabled explicitly with --no-sandbox; bash can read ~/.ssh, write anywhere, and use the network"
                    .into(),
            );
        }
    }
    if let Some(context) = session_context(setup.window_truth, setup.output) {
        let payload = serde_json::to_value(&context)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        if let Err(error) = session.append(EntryKind::Custom(CustomData {
            kind: "context-window".into(),
            payload,
        })) {
            tracing::warn!(%error, "cannot record the context window in the session");
        }
    }
    Ok((session, sandbox))
}

/// A runtime with its config resolved, endpoint reachable, and session open.
struct FreshRuntime {
    config: Config,
    paths: Paths,
    options: RuntimeOptions,
    model: String,
    provider: Arc<dyn Provider>,
    profile: ModelProfile,
    resolved: ResolvedWindow,
    output: OutputReservation,
    window_cache: Arc<Mutex<std::collections::HashMap<String, u32>>>,
    security: Arc<Mutex<SecurityState>>,
    permissions: Arc<Permissions>,
    sandbox: Option<Arc<crate::sandbox::Sandbox>>,
    session: Session,
    deferred_start: bool,
    registry: ToolRegistry,
    mcp: Arc<crate::mcp::McpManager>,
}

/// Resolve the config and endpoint, open the session, and prepare its header.
async fn open_fresh_runtime(
    mut config: Config,
    paths: Paths,
    options: RuntimeOptions,
) -> Result<FreshRuntime> {
    if options.no_session && (options.resume.is_some() || options.continue_last) {
        bail!("--no-session cannot be combined with --continue or --resume");
    }
    let (model, deferred_start, mut startup_warnings) = resolve_startup_model(&mut config).await?;
    config.model.model = model.clone();
    let probe_provider = OpenAiCompatProvider::new(&config.model, model.clone())?;

    // Startup tool and tokenizer probes can also wake llama.cpp. Give a
    // sleeping model its own budget before either probe can time out.
    if !deferred_start
        && Engine::parse(&config.model.engine).is_none_or(|engine| engine == Engine::LlamaCpp)
        && let Some(elapsed) = probe_provider
            .wake_sleeping_model(&tokio_util::sync::CancellationToken::new())
            .await?
    {
        probe::invalidate_metadata();
        startup_warnings.push(format!(
            "llama.cpp model woke in {:.1}s",
            elapsed.as_secs_f32()
        ));
    }

    let (_, profile) = config.model_profile();
    if let Some(warning) = profile.reasoning_field_warning() {
        tracing::warn!("{warning}");
        startup_warnings.push(warning);
    }
    let window_cache: Arc<Mutex<std::collections::HashMap<String, u32>>> = Default::default();
    let resolved = resolve_window_truth(&config, &probe_provider, &window_cache).await;
    let output = output_reservation_for(&config, &profile, resolved.window);
    let provider: Arc<dyn Provider> = Arc::new(probe_provider);
    warn_if_remote(&config.model.endpoint);

    let redact = !options.no_redact;
    let security = Arc::new(Mutex::new(SecurityState::load_with_redact(
        &paths,
        options.engagement.clone(),
        redact,
    )?));
    let permissions = Arc::new(Permissions::new(
        compile_policy(&config)?,
        config.permissions.mode,
    ));
    let session_permissions = session_permissions_of(&permissions);
    let window_notice = window_notice(resolved.truth.as_ref(), resolved.configured);
    let (session, sandbox) = prepare_session(SessionSetup {
        paths: &paths,
        options: &options,
        config: &config,
        model: &model,
        redact,
        window_truth: resolved.truth.as_ref(),
        output,
        permissions: &permissions,
        session_permissions: &session_permissions,
        startup_warnings,
        window_notice,
    })?;
    Ok(FreshRuntime {
        registry: build_registry(&config),
        mcp: Arc::new(crate::mcp::McpManager::new()),
        config,
        paths,
        options,
        model,
        provider,
        profile,
        resolved,
        output,
        window_cache,
        security,
        permissions,
        sandbox,
        session,
        deferred_start,
    })
}

/// The tool surface and prompt resolved from the endpoint.
struct FreshSurface {
    tools: Vec<Arc<dyn crate::tools::Tool>>,
    tool_specs: Vec<ToolSpec>,
    engine: Engine,
    structured: Option<StructuredRequest>,
    planned: PlannedPrompt,
}

/// Probe the tool surface, select tools, resolve the engine, and plan the
/// prompt for a runtime that is already open.
async fn build_fresh_surface(
    fresh: &mut FreshRuntime,
) -> Result<(FreshSurface, Option<probe::ToolProbe>)> {
    // With a background `model.start_command`, the server may not be up yet;
    // probing would stall the TUI for the request timeout. The probe runs on
    // the next rebuild (model switch/profile reload) instead. It runs before
    // tool selection, so its evidence can choose the surface.
    let tool_probe = if fresh.deferred_start {
        None
    } else {
        resolve_tool_probe(
            fresh.provider.as_ref(),
            &fresh.paths,
            &mut fresh.profile,
            &mut Vec::new(),
        )
        .await
    };
    if let Some(probe) = &tool_probe
        && let Some(line) = derive_surface(&mut fresh.config, probe)
    {
        fresh.profile = fresh.config.model_profile().1;
        record_profile_change(&fresh.config, line, probe, &mut fresh.session);
    }
    let (selection, engine) = tokio::join!(
        select_tools(&fresh.registry, &fresh.config, &fresh.paths, &fresh.mcp),
        async {
            if fresh.model.is_empty() && fresh.config.model.response_schema.trim().is_empty() {
                Engine::parse(&fresh.config.model.engine).unwrap_or(Engine::Generic)
            } else {
                Engine::resolve(fresh.provider.as_ref(), &fresh.config.model.engine).await
            }
        }
    );
    let (tools, mcp_warnings) = selection?;
    let tools = fresh.permissions.filter_tools(tools, &fresh.registry);
    fresh.session.warnings.extend(mcp_warnings);
    let mut tool_specs = ToolRegistry::specs_with(&tools, fresh.profile.short_tool_schemas());
    if let Some(probe) = &tool_probe {
        apply_tool_probe(probe, &mut fresh.profile, &mut tool_specs);
        record_tool_probe(&mut fresh.session, probe);
    }
    fresh
        .session
        .warnings
        .extend(sampler_warnings(&fresh.config, &fresh.profile, engine));
    let structured = resolve_structured(
        &fresh.config,
        &fresh.paths,
        fresh.provider.as_ref(),
        engine,
        !tool_specs.is_empty(),
        &mut fresh.session.warnings,
    )
    .await?;
    let RepoBriefPlan {
        text: repo_brief,
        pending_entry,
    } = session_repo_brief(&fresh.session, &fresh.registry, &fresh.paths.cwd);
    let planned = plan_prompt(PromptPlanning {
        config: &fresh.config,
        paths: &fresh.paths,
        provider: fresh.provider.as_ref(),
        tools: &tools,
        mcp: &fresh.mcp,
        tool_specs: &mut tool_specs,
        profile: &fresh.profile,
        tool_probe: tool_probe.as_ref(),
        structured: structured.as_ref(),
        context_window: fresh.resolved.window,
        output: fresh.output,
        previous: None,
        reuse_measurements: false,
        repo_brief,
    })
    .await;
    record_repo_brief(&mut fresh.session, pending_entry);
    Ok((
        FreshSurface {
            tools,
            tool_specs,
            engine,
            structured,
            planned,
        },
        tool_probe,
    ))
}

/// Record the remaining warnings and assemble the runtime core.
async fn assemble_fresh_runtime(
    fresh: FreshRuntime,
    surface: FreshSurface,
    tool_probe: Option<probe::ToolProbe>,
) -> Result<Runtime> {
    let FreshRuntime {
        config,
        paths,
        options,
        model,
        provider,
        profile,
        resolved,
        output: _,
        window_cache,
        security,
        permissions,
        sandbox,
        mut session,
        deferred_start,
        registry,
        mcp,
    } = fresh;
    let FreshSurface {
        tools,
        tool_specs,
        engine,
        structured,
        planned,
    } = surface;
    for warning in &planned.agents.warnings {
        if !session.warnings.contains(warning) {
            session.warnings.push(warning.clone());
        }
    }
    warn_static_prompt(&mut session, &planned.static_prompt, &planned.budget);
    let limits = RunLimits::from(&config.budgets);
    for warning in &session.warnings {
        tracing::warn!("{warning}");
    }
    let artifacts = session.artifacts.clone();
    let reads = Arc::new(Mutex::new(ReadTracker::default()));
    let bg = Arc::new(Mutex::new(BgRegistry::new()));
    let provenance = Arc::new(Mutex::new(crate::provenance::ProvenanceState::restore(
        &session,
    )));
    let session_handle: Handle = Arc::new(Mutex::new(session));
    // The gateway may be down. Start it in the background so the TUI does not
    // wait for the command and its retry window; turns wait on the gate.
    let startup = if deferred_start {
        let provider = OpenAiCompatProvider::new(&config.model, model.clone())?;
        let model_config = config.model.clone();
        let session = session_handle.clone();
        let (handle, gate) = crate::agent::StartupGate::channel();
        tokio::spawn(async move {
            let result = ensure_endpoint(&provider, &model_config)
                .await
                .map_err(|error| format!("{error:#}"));
            match &result {
                Ok(()) => tracing::info!("model endpoint is ready"),
                Err(error) => {
                    tracing::warn!(%error, "model endpoint is not available");
                    if let Ok(mut session) = session.lock() {
                        session
                            .warnings
                            .push(format!("model endpoint is not available: {error}"));
                        let _ = session.fsync();
                    }
                }
            }
            handle.finish(result);
        });
        Some(gate)
    } else {
        None
    };
    // With a deferred bring-up the server may not be up yet; only an explicit
    // profile setting counts then.
    let detected = if profile.vision.is_none() && !deferred_start && !model.is_empty() {
        probe::detect_vision(provider.as_ref()).await
    } else {
        None
    };
    let vision = Arc::new(VisionSettings::resolve(&config, profile.vision, detected));
    let window_notice = window_notice(resolved.truth.as_ref(), resolved.configured);
    let services = crate::tools::Services {
        lsp: registry.lsp(),
        bg,
        sandbox,
        vision,
        reads,
        security,
    };
    let core = Core {
        config,
        paths,
        surface: ToolSurface {
            registry,
            tools,
            tool_specs,
            tool_specs_json: planned.tool_specs_json,
            tool_specs_cost: planned.tool_specs_cost,
        },
        session: session_handle.clone(),
        artifacts,
        services,
        provenance,
        model: Model {
            provider,
            model_profile: profile,
            engine,
            structured,
            tool_probe,
            tokenize: planned.tokenize,
            budget: planned.budget,
            static_prompt: planned.static_prompt,
        },
        limits,
        system_prompt: planned.system_prompt,
        repo_brief: planned.repo_brief,
        cancel: CancellationToken::new(),
        tool_timeout: Duration::from_secs(660),
        path_jail: options.path_jail,
        window: ContextWindow {
            server_window: Default::default(),
            usage_check: Default::default(),
            window_source: resolved.source,
            window_truth: resolved.truth,
            window_notice,
            window_notice_sent: std::sync::Once::new(),
            detected_window: Default::default(),
            window_cache,
        },
        startup,
        mcp,
        approver: options.approver.clone(),
        reviewer: Default::default(),
        permissions,
        gate_errors: Default::default(),
        steering: Default::default(),
    };

    Ok(Runtime {
        startup_models: if deferred_start {
            None
        } else {
            probe::cached_models(core.model.provider.as_ref())
        },
        core: Arc::new(core),
        session: session_handle,
        startup_skills: planned.skills,
    })
}

/// Probe the tool surface, select tools, build the prompt, and assemble the
/// runtime core.
async fn finish_fresh_runtime(mut fresh: FreshRuntime) -> Result<Runtime> {
    let (surface, tool_probe) = build_fresh_surface(&mut fresh).await?;
    assemble_fresh_runtime(fresh, surface, tool_probe).await
}

/// Resolve the model, open the session, and assemble the core.
pub async fn create_runtime(
    config: Config,
    paths: Paths,
    options: RuntimeOptions,
) -> Result<Runtime> {
    probe::metadata_cycle(async {
        finish_fresh_runtime(open_fresh_runtime(config, paths, options).await?).await
    })
    .await
}

/// Built-in tools with the configured git, fetch, and LSP gates.
fn build_registry(config: &Config) -> ToolRegistry {
    let mut registry = ToolRegistry::builtin();
    registry.lsp().set_gate(config.lsp.gate);
    registry.configure_git(&config.git);
    registry.configure_fetch(&config.fetch);
    registry
}

fn compile_policy(config: &Config) -> Result<Policy> {
    Policy::compile(&config.permissions.rules).map_err(anyhow::Error::msg)
}

fn session_permissions_of(permissions: &Permissions) -> SessionPermissions {
    SessionPermissions {
        mode: permissions.mode().label().to_string(),
        rules_hash: permissions.policy().hash().to_string(),
        rules: permissions.policy().len(),
    }
}

/// Output tokens reserved from the thinking policy.
fn output_reservation_for(
    config: &Config,
    profile: &ModelProfile,
    context_window: u32,
) -> OutputReservation {
    let thinking =
        profile.thinking == crate::config::ThinkingPolicy::On || profile.reasoning_field.is_some();
    crate::context::output_reservation(context_window, config.model.max_output_tokens, thinking)
}

/// Record a tool surface derived from the conformance probe.
fn record_profile_change(
    config: &Config,
    line: String,
    probe: &probe::ToolProbe,
    session: &mut Session,
) {
    session.warnings.push(line);
    if let Err(error) = session.append(EntryKind::Custom(
        CustomData::new("profile-change")
            .with("profile", config.profile_name())
            .with("source", "tool-probe")
            .with("evidence", probe.outcome.code()),
    )) {
        tracing::warn!(%error, "cannot record the derived surface in the session");
    }
}

/// Record the conformance result and its warning on the session.
fn record_tool_probe(session: &mut Session, probe: &probe::ToolProbe) {
    if let Some(warning) = probe.warning() {
        session.warnings.push(warning.clone());
    }
    let payload = serde_json::json!({
        "outcome": probe.outcome.code(),
        "mode": probe.mode,
        "model": probe.model,
        "build": probe.build,
        "message": probe.message,
        "checked": probe.checked,
    });
    if let Some(object) = payload.as_object() {
        let mut data = CustomData::new("tool-probe");
        for (key, value) in object {
            data.payload.insert(key.clone(), value.clone());
        }
        if let Err(error) = session.append(EntryKind::Custom(data)) {
            tracing::warn!(%error, "cannot record the tool probe in the session");
        }
    }
}

/// Sampler fields the engine rejects, logged as they are produced.
fn sampler_warnings(config: &Config, profile: &ModelProfile, engine: Engine) -> Vec<String> {
    let warnings =
        crate::provider::SamplerSettings::resolve(&config.model, profile).warnings(engine);
    for warning in &warnings {
        tracing::warn!("{warning}");
    }
    warnings
}

struct PlannedPrompt {
    skills: SkillIndex,
    system_prompt: String,
    repo_brief: String,
    budget: TokenBudget,
    tokenize: bool,
    agents: AgentsMd,
    tool_specs_json: String,
    tool_specs_cost: ToolSpecCost,
    static_prompt: StaticPrompt,
}

struct PromptPlanning<'a> {
    config: &'a Config,
    paths: &'a Paths,
    provider: &'a dyn Provider,
    tools: &'a [Arc<dyn crate::tools::Tool>],
    mcp: &'a crate::mcp::McpManager,
    tool_specs: &'a mut Vec<ToolSpec>,
    profile: &'a ModelProfile,
    tool_probe: Option<&'a probe::ToolProbe>,
    structured: Option<&'a StructuredRequest>,
    context_window: u32,
    output: OutputReservation,
    /// Only supplied for the same model, endpoint, credentials and engine.
    previous: Option<&'a Core>,
    /// False when a fresh forced tool probe may have woken or switched the backend.
    reuse_measurements: bool,
    repo_brief: String,
}

/// Build the prompt, calibrate the budget, choose the schema shape, and
/// measure the request's fixed costs. The caller records the returned
/// warnings and schema choice in its own order.
async fn plan_prompt(plan: PromptPlanning<'_>) -> PlannedPrompt {
    let tool_specs = plan.tool_specs;
    let skills = SkillIndex::load(plan.paths, plan.config.trust)
        .advertised_for(&crate::tools::active_packs(plan.tools));
    let repo_brief = plan.repo_brief;
    let agents = AgentsMd::load(&plan.paths.cwd, plan.config.prompt.agents_md);
    let mut system_prompt = prompt::build_system_prompt_with_agents(
        plan.config,
        plan.paths,
        &skills,
        plan.tools,
        Some(repo_brief.as_str()),
        &agents,
        &plan.mcp.instructions_for(plan.tools),
    );
    if let Some(text) = repair_protocol(plan.tool_probe, plan.tools, !tool_specs.is_empty()) {
        system_prompt.push_str(&text);
    }
    if let Some(text) = structured_protocol(plan.structured) {
        system_prompt.push_str(&text);
    }
    let mut budget = TokenBudget::new(plan.context_window, plan.output.tokens);
    if let Some(old) = plan.previous {
        budget.chars_per_token = old.model.budget.chars_per_token;
    }
    let calibrated = plan
        .previous
        .filter(|old| plan.reuse_measurements && old.model.tokenize);
    let tokenize = if plan.provider.model().is_empty() {
        false
    } else if calibrated.is_some_and(|old| old.system_prompt == system_prompt) {
        true
    } else {
        let sampled = tokio::time::timeout(
            Duration::from_secs(2),
            probe::token_count(plan.provider, &system_prompt),
        )
        .await
        .ok()
        .flatten();
        if let Some(tokens) = sampled
            && tokens > 0
        {
            budget.calibrate(
                system_prompt.chars().count(),
                tokens.min(u32::MAX as usize) as u32,
            );
        }
        sampled.is_some_and(|tokens| tokens > 0)
    };
    if plan.profile.tool_schemas() == crate::config::ToolSchemas::Auto
        && let Some(choice) =
            crate::tools::choose_schemas(plan.tools, tool_specs, &system_prompt, &budget)
    {
        tracing::info!("{}", choice.line());
    }
    let tool_specs_json = if tool_specs.is_empty() {
        String::new()
    } else {
        crate::provider::tools_json(tool_specs)
    };
    let mut tool_specs_cost = ToolSpecCost::from_json(&tool_specs_json, &budget);
    if tokenize && !tool_specs_json.is_empty() {
        // A successful system-prompt sample does not prove the separate
        // schema request succeeded. An estimate must be retried; an exact
        // count equal to the estimate is harmlessly remeasured too.
        tool_specs_cost = if let Some(old) = calibrated.filter(|old| {
            old.surface.tool_specs_json == tool_specs_json
                && old.surface.tool_specs_cost != tool_specs_cost
        }) {
            old.surface.tool_specs_cost
        } else {
            measure_tool_specs(plan.provider, &tool_specs_json, tool_specs_cost).await
        };
    }
    let static_prompt = measure_static_prompt(
        &budget,
        &system_prompt,
        tool_specs_cost,
        Some(repo_brief.as_str()),
    );
    PlannedPrompt {
        skills,
        system_prompt,
        repo_brief,
        budget,
        tokenize,
        agents,
        tool_specs_json,
        tool_specs_cost,
        static_prompt,
    }
}

/// Repository map entry kind recorded when the map is first used in a session.
const REPO_MAP_ENTRY: &str = "repo-map";

// A rebuild must not change the live session while the candidate is being
// prepared. Carry a prospective record alongside the exact text, and write
// it only when the prepared core is accepted.
struct RepoBriefPlan {
    text: String,
    pending_entry: Option<CustomData>,
}

/// The repository brief for this session. A map recorded earlier on the branch
/// for the same working directory is reused verbatim, even after files change:
/// the map is already frozen for the life of a process, and a resume must send
/// the system prompt bytes the engine has cached. A session with no recorded
/// map, a different working directory, or a compaction since the recording gets
/// a fresh map and records it. When the persisted copy no longer matches its
/// hash (secret redaction changed it), the fresh map is used instead of the
/// altered text, so the request never switches to a redacted placeholder.
fn session_repo_brief(session: &Session, registry: &ToolRegistry, cwd: &Path) -> RepoBriefPlan {
    if session.path.is_none() {
        return RepoBriefPlan {
            text: registry
                .repo()
                .brief(cwd, crate::tools::repo_map::BRIEF_BUDGET),
            pending_entry: None,
        };
    }
    let cwd_text = crate::platform::fs::display_path(cwd).display().to_string();
    let recorded = session
        .latest_custom_on_path(REPO_MAP_ENTRY)
        .and_then(|entry| match &entry.kind {
            EntryKind::Custom(data) => {
                let stored_cwd = data.payload.get("cwd")?.as_str()?;
                let hash = data.payload.get("hash")?.as_str()?;
                let text = data.payload.get("text")?.as_str()?;
                (stored_cwd == cwd_text).then(|| (text.to_string(), hash.to_string()))
            }
            _ => None,
        })
        // The conversation is rebuilt after a compaction, so the first resume
        // after one refreshes the map while the invalidated prefix is short.
        .filter(|_| {
            let Some(map) = session.latest_custom_on_path(REPO_MAP_ENTRY) else {
                return false;
            };
            !session
                .branch_entries()
                .iter()
                .any(|entry| matches!(&entry.kind, EntryKind::Compaction(_)) && entry.seq > map.seq)
        });
    if let Some((text, hash)) = recorded {
        if brief_hash(&text) == hash {
            return RepoBriefPlan {
                text,
                pending_entry: None,
            };
        }
        let fresh = registry
            .repo()
            .brief(cwd, crate::tools::repo_map::BRIEF_BUDGET);
        if brief_hash(&fresh) == hash {
            return RepoBriefPlan {
                text: fresh,
                pending_entry: None,
            };
        }
        return fresh_repo_brief(&cwd_text, fresh);
    }
    let fresh = registry
        .repo()
        .brief(cwd, crate::tools::repo_map::BRIEF_BUDGET);
    fresh_repo_brief(&cwd_text, fresh)
}

fn fresh_repo_brief(cwd: &str, text: String) -> RepoBriefPlan {
    let entry = CustomData::new(REPO_MAP_ENTRY)
        .with("cwd", cwd)
        .with("hash", brief_hash(&text))
        .with("text", text.as_str());
    RepoBriefPlan {
        text,
        pending_entry: Some(entry),
    }
}

fn brief_hash(text: &str) -> String {
    crate::security::evidence::sha256_hex(text.as_bytes())
}

fn record_repo_brief(session: &mut Session, pending_entry: Option<CustomData>) {
    if let Some(entry) = pending_entry
        && let Err(error) = session.append(EntryKind::Custom(entry))
    {
        tracing::warn!(%error, "cannot record the repository map in the session");
    }
}

/// Warn when the static prompt will not fit, or will use most of the window.
fn warn_static_prompt(session: &mut Session, static_prompt: &StaticPrompt, budget: &TokenBudget) {
    if static_prompt.total > budget.usable_prompt() {
        session.warnings.push(format!(
            "static prompt is {} tokens but only {} fit the {} token window; turns will be refused until the profile or context is reduced",
            static_prompt.total,
            budget.usable_prompt(),
            budget.context_window
        ));
    } else if u64::from(static_prompt.total) * 2 > u64::from(budget.usable_prompt()) {
        session.warnings.push(format!(
            "static prompt uses {:.0}% of the usable prompt ({} of {} tokens)",
            static_prompt.percent_of(budget.usable_prompt()),
            static_prompt.total,
            budget.usable_prompt()
        ));
    }
}

/// Built-in packs, explicit profile tools, external tools, and MCP tools for
/// the active profile. MCP problems are returned as warnings; only an unknown
/// tool or server name in the profile is an error.
pub async fn select_tools(
    registry: &ToolRegistry,
    config: &Config,
    paths: &Paths,
    mcp: &crate::mcp::McpManager,
) -> Result<(Vec<Arc<dyn crate::tools::Tool>>, Vec<String>)> {
    let mut pool = external::load_tools(paths, config.trust).unwrap_or_else(|err| {
        tracing::warn!(%err, "external tools were not loaded");
        Vec::new()
    });
    let mut reserved = registry.names();
    reserved.extend(pool.iter().map(|tool| tool.name()));
    let resolution = mcp.resolve(config, &paths.cwd, &reserved).await;
    let mut warnings = resolution.warnings.clone();
    pool.extend(resolution.all().cloned());

    // `mcp:<server>` entries and tools of servers that failed to start are
    // handled here; everything else goes through the normal selection.
    let mut profile = config.profile().clone();
    let mut server_refs = Vec::new();
    profile.tools.retain(|entry| {
        if let Some(server) = entry.strip_prefix("mcp:") {
            server_refs.push(server.to_string());
            return false;
        }
        let from_mcp = config
            .mcp
            .keys()
            .any(|server| entry.starts_with(&format!("{server}{}", crate::mcp::SEPARATOR)));
        if from_mcp && !pool.iter().any(|tool| tool.name() == entry) {
            warnings.push(format!(
                "profile tool `{entry}` is not available: its MCP server did not provide it"
            ));
            return false;
        }
        true
    });
    let mut tools = registry
        .select_for(&profile, config.model_profile().1.edit_mode, &pool)
        .map_err(anyhow::Error::msg)?;
    let mut push = |tool: &Arc<dyn crate::tools::Tool>| {
        if !tools.iter().any(|t| t.name() == tool.name()) {
            tools.push(tool.clone());
        }
    };
    for server in server_refs {
        match resolution.by_server.get(&server) {
            Some(server_tools) => server_tools.iter().for_each(&mut push),
            None if config.mcp.contains_key(&server) => {
                // Disabled or failed; `resolve` already warned about failures.
                if config.mcp.get(&server).is_some_and(|s| !s.enabled) {
                    warnings.push(format!(
                        "profile names `mcp:{server}`, but [mcp.{server}] has enabled = false"
                    ));
                }
            }
            None => {
                let known: Vec<&str> = config.mcp.keys().map(String::as_str).collect();
                anyhow::bail!(
                    "profile names unknown MCP server `{server}`; configured servers: {}",
                    if known.is_empty() {
                        "none (add an [mcp.<name>] table)".to_string()
                    } else {
                        known.join(", ")
                    }
                );
            }
        }
    }
    resolution.auto.iter().for_each(&mut push);
    Ok((tools, warnings))
}

/// Reuse the running permission state unless the rule set changed.
fn rebuild_permissions(old: &Core, policy: Policy) -> Arc<Permissions> {
    if policy.hash() == old.permissions.policy().hash() {
        old.permissions.clone()
    } else {
        Arc::new(old.permissions.with_policy(policy))
    }
}

/// The tool surface and prompt a rebuild produces from the new config.
struct RebuiltSurface {
    tool_probe: Option<probe::ToolProbe>,
    tools: Vec<Arc<dyn crate::tools::Tool>>,
    tool_specs: Vec<ToolSpec>,
    engine: Engine,
    structured: Option<StructuredRequest>,
    planned: PlannedPrompt,
    model_profile: ModelProfile,
    sampler_warnings: Vec<String>,
    structured_warnings: Vec<String>,
    mcp_warnings: Vec<String>,
    mcp: Arc<crate::mcp::McpManager>,
    derived_notice: Option<String>,
    repo_map_entry: Option<CustomData>,
    repo_map_leaf: Option<String>,
}

/// Probe the new target, choose the surface and tools, and plan the prompt.
/// Keep all session-facing changes off the live session until commit.
struct RebuildModel {
    same_target: bool,
    compatible_backend: bool,
    context_window: u32,
}

async fn rebuild_surface(
    old: &Core,
    config: &mut Config,
    provider: &dyn Provider,
    registry: &ToolRegistry,
    permission_mode: crate::policy::PermissionMode,
    target: RebuildModel,
) -> Result<RebuiltSurface> {
    let RebuildModel {
        same_target,
        compatible_backend,
        context_window,
    } = target;
    // Same target: keep the conformance result unless it never ran. A model
    // switch probes again so the mode tracks the newly loaded server.
    let tool_probe = if same_target && old.model.tool_probe.is_some() {
        old.model.tool_probe.clone()
    } else {
        let mut scratch = config.model_profile().1;
        resolve_tool_probe_with_cache(
            provider,
            &old.paths,
            &mut scratch,
            &mut Vec::new(),
            compatible_backend,
        )
        .await
    };
    // A new server is probed again; a profile the user picked since is theirs.
    if !same_target || config.profile_name != DERIVED_PROFILE {
        undo_derived_surface(config);
    }
    // A surface derived from the old server's probe is derived again, but only
    // a changed target is worth a fresh notice on the session.
    let derived_notice = tool_probe
        .as_ref()
        .and_then(|probe| derive_surface(config, probe))
        .filter(|_| !same_target);
    let (selection, engine) = tokio::join!(
        async {
            let mcp = Arc::new(old.mcp.for_rebuild(config).await);
            let selection = select_tools(registry, config, &old.paths, &mcp).await?;
            Ok::<_, anyhow::Error>((mcp, selection))
        },
        async {
            if same_target {
                old.model.engine
            } else {
                Engine::resolve(provider, &config.model.engine).await
            }
        }
    );
    let (mcp, (tools, mcp_warnings)) = selection?;
    // Plan mode filters every rebuild, so a workflow or profile switch cannot
    // bring a mutating tool back while it is active.
    let tools = Permissions::filter_tools_for_mode(permission_mode, tools, registry);
    let (_, mut model_profile) = config.model_profile();
    let output = output_reservation_for(config, &model_profile, context_window);
    let mut tool_specs = ToolRegistry::specs_with(&tools, model_profile.short_tool_schemas());
    if let Some(probe) = &tool_probe {
        apply_tool_probe(probe, &mut model_profile, &mut tool_specs);
    }
    let sampler_warnings = if same_target {
        Vec::new()
    } else {
        sampler_warnings(config, &model_profile, engine)
    };
    let mut structured_warnings = Vec::new();
    let structured = resolve_structured(
        config,
        &old.paths,
        provider,
        engine,
        !tool_specs.is_empty(),
        &mut structured_warnings,
    )
    .await?;
    let (
        RepoBriefPlan {
            text: repo_brief,
            pending_entry: repo_map_entry,
        },
        repo_map_leaf,
    ) = {
        let session = old
            .session
            .lock()
            .map_err(|_| anyhow::anyhow!("cannot lock session to read the repository map"))?;
        (
            session_repo_brief(&session, registry, &old.paths.cwd),
            session.tree.active_leaf_id(),
        )
    };
    let planned = plan_prompt(PromptPlanning {
        config,
        paths: &old.paths,
        provider,
        tools: &tools,
        mcp: &mcp,
        tool_specs: &mut tool_specs,
        profile: &model_profile,
        tool_probe: tool_probe.as_ref(),
        structured: structured.as_ref(),
        context_window,
        output,
        previous: same_target.then_some(old),
        reuse_measurements: same_target
            && (old.model.tool_probe.is_some()
                || crate::paths::env_os("SKIP_TOOL_PROBE").is_some()),
        repo_brief,
    })
    .await;
    Ok(RebuiltSurface {
        tool_probe,
        tools,
        tool_specs,
        engine,
        structured,
        planned,
        model_profile,
        sampler_warnings,
        structured_warnings,
        mcp_warnings,
        mcp,
        derived_notice,
        repo_map_entry,
        repo_map_leaf,
    })
}

/// Candidate and its session facts. A discarded rebuild leaves the previous
/// session, permission rules, model cache and MCP status untouched.
pub(crate) struct PreparedRebuild {
    previous: Arc<Core>,
    core: Arc<Core>,
    /// The already discovered/filtered index used to build this prompt.
    skills: SkillIndex,
    permissions_changed: bool,
    previous_mode: crate::policy::PermissionMode,
    derived_notice: Option<String>,
    agent_warnings: Vec<String>,
    warnings: Vec<String>,
    repo_map_entry: Option<CustomData>,
    repo_map_leaf: Option<String>,
}

impl PreparedRebuild {
    pub(crate) fn skills(&self) -> &SkillIndex {
        &self.skills
    }

    /// Accept the candidate immediately before installation, with no await
    /// between recording its effects and installing it.
    pub(crate) fn commit(self, current: &Arc<Core>) -> Result<Arc<Core>> {
        self.commit_inner(current, || Ok(()))
    }

    /// An explicitly persisted credential transition must pass its short
    /// compare-and-save transaction after session identity validation, but
    /// before mutating session receipts or installing the prepared core.
    pub(crate) fn commit_with(
        self,
        current: &Arc<Core>,
        save: impl FnOnce() -> Result<()>,
    ) -> Result<Arc<Core>> {
        // A credential-only edit must not have the fallible policy receipt
        // append after the disk transaction. If the policy changed during
        // preparation, refuse before touching either owner, not "saved" but
        // with an uninstalled core.
        if self.permissions_changed {
            bail!(
                "Permission policy changed while preparing the credential edit; reopen the connection and retry."
            );
        }
        self.commit_inner(current, save)
    }

    fn commit_inner(
        self,
        current: &Arc<Core>,
        save: impl FnOnce() -> Result<()>,
    ) -> Result<Arc<Core>> {
        if !Arc::ptr_eq(current, &self.previous) || current.permissions.mode() != self.previous_mode
        {
            bail!("the running configuration changed while preparing this switch; try again");
        }
        {
            let mut session = current
                .session
                .lock()
                .map_err(|_| anyhow::anyhow!("cannot lock session to commit the configuration"))?;
            if session.tree.active_leaf_id() != self.repo_map_leaf {
                bail!("the session changed while preparing this switch; try again");
            }
            save()?;
            if self.permissions_changed {
                let permissions = &self.core.permissions;
                session.append(EntryKind::Custom(
                    CustomData::new("permissions")
                        .with("mode", permissions.mode().label())
                        .with("rules_hash", permissions.policy().hash())
                        .with("rules", permissions.policy().len()),
                ))?;
            }
            if let (Some(line), Some(probe)) = (self.derived_notice, &self.core.model.tool_probe) {
                record_profile_change(&self.core.config, line, probe, &mut session);
            }
            for warning in self.agent_warnings {
                if !session.warnings.contains(&warning) {
                    session.warnings.push(warning);
                }
            }
            session.warnings.extend(self.warnings);
            record_repo_brief(&mut session, self.repo_map_entry);
        }
        Ok(self.core)
    }
}

/// Rebuild the core between turns, reusing the open session and run state.
pub async fn rebuild_core(old: &Arc<Core>, config: Config) -> Result<Arc<Core>> {
    prepare_rebuild(old, config).await?.commit(old)
}

/// Prepare a model or profile switch without modifying running session state.
pub(crate) async fn prepare_rebuild(old: &Arc<Core>, config: Config) -> Result<PreparedRebuild> {
    probe::metadata_cycle(prepare_rebuild_inner(old, config, None)).await
}

/// Stage tools for a different mode without changing the active permissions.
/// The caller must install the new mode together with the candidate core.
pub(crate) async fn prepare_permission_rebuild(
    old: &Arc<Core>,
    config: Config,
    mode: crate::policy::PermissionMode,
) -> Result<PreparedRebuild> {
    probe::metadata_cycle(prepare_rebuild_inner(old, config, Some(mode))).await
}

async fn prepare_rebuild_inner(
    old: &Arc<Core>,
    mut config: Config,
    mode: Option<crate::policy::PermissionMode>,
) -> Result<PreparedRebuild> {
    let previous_mode = old.permissions.mode();
    let model = if config.model.model.trim().is_empty() {
        old.model.provider.model().to_string()
    } else {
        config.model.model.trim().to_string()
    };
    config.model.model = model.clone();
    let provider: Arc<dyn Provider> = Arc::new(OpenAiCompatProvider::new(&config.model, model)?);
    // Two accounts or engine pins can point at the same model name and URL
    // but still resolve to different capabilities behind a gateway.
    let compatible_backend = old.config.model.api_key == config.model.api_key
        && Engine::parse(&old.config.model.engine) == Engine::parse(&config.model.engine);
    let same_target = compatible_backend
        && old.model.provider.model() == provider.model()
        && old.model.provider.endpoint() == provider.endpoint();
    let remembered_windows = if compatible_backend {
        old.window
            .window_cache
            .lock()
            .ok()
            .map(|cache| cache.clone())
            .unwrap_or_default()
    } else {
        Default::default()
    };
    let window_cache = Arc::new(Mutex::new(remembered_windows));
    let resolved = resolve_window_truth(&config, provider.as_ref(), &window_cache).await;
    let (server_window, detected_window) = if same_target {
        (
            old.window.server_window.clone(),
            old.window.detected_window.clone(),
        )
    } else {
        Default::default()
    };
    let registry = build_registry(&config);
    let permissions = rebuild_permissions(old, compile_policy(&config)?);
    let permissions_changed = !Arc::ptr_eq(&permissions, &old.permissions);
    let RebuiltSurface {
        tool_probe,
        tools,
        tool_specs,
        engine,
        structured,
        planned,
        model_profile,
        sampler_warnings,
        structured_warnings,
        mcp_warnings,
        mcp,
        derived_notice,
        repo_map_entry,
        repo_map_leaf,
    } = rebuild_surface(
        old,
        &mut config,
        provider.as_ref(),
        &registry,
        mode.unwrap_or_else(|| permissions.mode()),
        RebuildModel {
            same_target,
            compatible_backend,
            context_window: resolved.window,
        },
    )
    .await?;
    let limits = RunLimits::from(&config.budgets);
    let detected = if model_profile.vision.is_some() {
        None
    } else if same_target {
        Some(old.services.vision.native)
    } else {
        probe::detect_vision(provider.as_ref()).await
    };
    let vision = Arc::new(VisionSettings::resolve(
        &config,
        model_profile.vision,
        detected,
    ));
    let window_notice = window_notice(resolved.truth.as_ref(), resolved.configured);
    let services = crate::tools::Services {
        lsp: registry.lsp(),
        vision,
        ..old.services.clone()
    };
    let core = Arc::new(Core {
        config,
        paths: old.paths.clone(),
        surface: ToolSurface {
            registry,
            tools,
            tool_specs,
            tool_specs_json: planned.tool_specs_json,
            tool_specs_cost: planned.tool_specs_cost,
        },
        session: old.session.clone(),
        artifacts: old.artifacts.clone(),
        services,
        provenance: old.provenance.clone(),
        model: Model {
            provider,
            model_profile,
            engine,
            structured,
            tool_probe,
            tokenize: planned.tokenize,
            budget: planned.budget,
            static_prompt: planned.static_prompt,
        },
        limits,
        system_prompt: planned.system_prompt,
        repo_brief: planned.repo_brief,
        cancel: old.cancel.clone(),
        tool_timeout: old.tool_timeout,
        path_jail: old.path_jail,
        window: ContextWindow {
            server_window,
            usage_check: Default::default(),
            window_source: resolved.source,
            window_truth: resolved.truth,
            window_notice,
            window_notice_sent: std::sync::Once::new(),
            detected_window,
            window_cache,
        },
        mcp,
        approver: old.approver.clone(),
        reviewer: std::sync::RwLock::new(old.reviewer()),
        permissions,
        gate_errors: Default::default(),
        steering: Default::default(),
        // Endpoint bring-up is not retried on `/model` or `/login`; only a
        // still-running bring-up for the same target carries over.
        startup: if same_target {
            old.startup.clone()
        } else {
            None
        },
    });
    Ok(PreparedRebuild {
        previous: old.clone(),
        core,
        skills: planned.skills,
        permissions_changed,
        previous_mode,
        derived_notice,
        agent_warnings: planned.agents.warnings,
        repo_map_entry,
        repo_map_leaf,
        warnings: mcp_warnings
            .into_iter()
            .chain(sampler_warnings)
            .chain(structured_warnings)
            .collect(),
    })
}

/// Warning to show once before the first turn: a clamped profile or an
/// Ollama server still at its small default context.
pub(crate) fn window_notice(
    truth: Option<&probe::WindowTruth>,
    configured: Option<u32>,
) -> Option<String> {
    let truth = truth.filter(|truth| truth.is_known())?;
    if let Some(configured) = configured
        && configured > truth.effective
    {
        let limit = if truth.trained == Some(truth.effective) {
            "the model's trained context limit"
        } else if truth.per_slot == Some(truth.effective) {
            "the server's context per slot"
        } else {
            "the server's allocated context"
        };
        return Some(format!(
            "the model profile asks for {configured} tokens, but {limit} is {}; the window is clamped to {}. {}",
            truth.effective,
            truth.effective,
            context_fix(truth, configured),
        ));
    }
    if truth.allocated_source.as_deref() == Some("ollama default")
        && truth.trained != Some(truth.effective)
    {
        return Some(format!(
            "Ollama is running at its default context of {} tokens. {}",
            truth.effective,
            context_fix(truth, 32768),
        ));
    }
    None
}

/// Session-header form of a probed window. Absent when nothing was known, so
/// a guessed default is never recorded as measured.
fn session_context(
    truth: Option<&probe::WindowTruth>,
    output: crate::context::OutputReservation,
) -> Option<SessionContextWindow> {
    let truth = truth.filter(|truth| truth.is_known());
    // The output reservation is recorded even when the window was not probed:
    // it is chosen from the configured window and matters to a later reader.
    if truth.is_none() && output.source == "configured" {
        return None;
    }
    let sources = truth.map(|truth| truth.source_map()).unwrap_or_default();
    Some(SessionContextWindow {
        trained: truth.and_then(|truth| truth.trained),
        allocated: truth.and_then(|truth| truth.allocated),
        per_slot: truth.and_then(|truth| truth.per_slot),
        effective: truth.map_or(0, |truth| truth.effective),
        sources: (!sources.is_empty()).then_some(sources),
        output: Some(output.tokens),
        output_source: Some(output.source.to_string()),
    })
}

/// Exact tool-schema tokens when the engine answers `/tokenize`, otherwise the
/// fixed JSON-density estimate. Called once when the core is built (and once
/// after a deferred startup learns the tokenizer).
pub(crate) async fn measure_tool_specs(
    provider: &dyn Provider,
    tool_specs_json: &str,
    estimated: ToolSpecCost,
) -> ToolSpecCost {
    if tool_specs_json.is_empty() {
        return estimated;
    }
    let measured = tokio::time::timeout(
        Duration::from_secs(2),
        probe::token_count(provider, tool_specs_json),
    )
    .await
    .ok()
    .flatten()
    // A token count above the byte count is impossible for a real tokenizer;
    // treat it as a broken probe instead of inflating the budget.
    .filter(|tokens| *tokens > 0 && *tokens <= tool_specs_json.len())
    .map(|tokens| tokens.min(u32::MAX as usize) as u32);
    measured.map_or(estimated, |tokens| estimated.with_tokens(tokens))
}

/// Static prompt cost at build time. The repository brief is part of the
/// system prompt, so it is measured once and subtracted from the system
/// total; the message can then name the three contributors separately. The
/// tools term is the fixed cost computed from the request's serialized array.
pub(crate) fn measure_static_prompt(
    budget: &TokenBudget,
    system_prompt: &str,
    tools: ToolSpecCost,
    repo_brief: Option<&str>,
) -> StaticPrompt {
    let repo = repo_brief
        .map(|brief| budget.estimate_text(brief))
        .unwrap_or(0);
    let system = budget.estimate_text(system_prompt).saturating_sub(repo);
    StaticPrompt::new(system, tools.tokens, repo)
}

struct ResolvedWindow {
    configured: Option<u32>,
    truth: Option<probe::WindowTruth>,
    window: u32,
    source: WindowSource,
}

/// Resolve the context window from all three advertised values. The effective
/// value is `min(trained, allocated, per_slot)`; a configured value is clamped
/// to it rather than sent unchecked. A probe failure keeps the configured
/// value, then a cached value, then the default.
async fn resolve_window_truth(
    config: &Config,
    provider: &dyn Provider,
    cache: &Mutex<std::collections::HashMap<String, u32>>,
) -> ResolvedWindow {
    let (_, profile) = config.model_profile();
    let configured = profile.context_window.or(config.model.context_window);
    let fallback = || ResolvedWindow {
        configured,
        truth: None,
        window: configured.unwrap_or_else(|| config.context_window()),
        source: if configured.is_some() {
            WindowSource::Configured
        } else {
            WindowSource::Default
        },
    };
    if provider.model().trim().is_empty() {
        return fallback();
    }
    let key = ContextWindow::window_key(&config.model.endpoint, provider.model());
    let mut truth =
        tokio::time::timeout(Duration::from_secs(3), probe::probe_context_truth(provider))
            .await
            .ok()
            .flatten();
    let mut remembered = false;
    if truth.as_ref().is_none_or(|truth| !truth.is_known())
        && let Some(window) = cache.lock().ok().and_then(|cache| cache.get(&key).copied())
    {
        truth = Some(probe::WindowTruth::resolve(None, Some(window), None));
        remembered = true;
    }
    let probed = truth
        .as_ref()
        .map(|truth| truth.effective)
        .filter(|window| *window > 0);
    if let Some(window) = probed
        && let Ok(mut cache) = cache.lock()
    {
        cache.insert(key, window);
    }
    let window = match (configured, probed) {
        (Some(configured), Some(probed)) => configured.min(probed),
        (Some(configured), None) => configured,
        (None, Some(probed)) => probed,
        (None, None) => config.context_window(),
    };
    let source = if remembered {
        WindowSource::Probed(probe::WindowProbe::Remembered)
    } else if let Some(truth) = &truth
        && truth.is_known()
    {
        // A trained maximum alone is not what the server allocated.
        if truth.allocated.is_some() || truth.per_slot.is_some() {
            WindowSource::Probed(probe::WindowProbe::Served)
        } else {
            WindowSource::Probed(probe::WindowProbe::OllamaTrained)
        }
    } else if configured.is_some() {
        WindowSource::Configured
    } else {
        WindowSource::Default
    };
    ResolvedWindow {
        configured,
        truth,
        window,
        source,
    }
}

/// Suggest an allocation change only when allocation, rather than the
/// model's trained maximum, is what prevents the requested window.
fn context_fix(truth: &probe::WindowTruth, requested: u32) -> String {
    if truth.trained == Some(truth.effective) {
        return format!(
            "Use a profile at or below {} tokens, or choose a model trained for a larger context.",
            truth.effective,
        );
    }
    let target = truth
        .trained
        .map_or(requested, |trained| requested.min(trained));
    let source = truth.allocated_source.as_deref().unwrap_or("");
    let advice = if source.contains("ollama") {
        format!(
            "Set OLLAMA_CONTEXT_LENGTH={target} (or add PARAMETER num_ctx {target} to the Modelfile), then restart Ollama."
        )
    } else if source.contains("llama")
        || truth
            .per_slot_source
            .as_deref()
            .is_some_and(|source| source.contains("llama"))
    {
        if let Some(slot) = truth
            .per_slot
            .filter(|&slot| slot > 0 && slot == truth.effective)
        {
            let slots = truth
                .allocated
                .filter(|&total| total >= slot && total % slot == 0)
                .map(|total| total / slot);
            match slots
                .filter(|&slots| slots > 1)
                .and_then(|slots| target.checked_mul(slots))
            {
                Some(total) => format!(
                    "For {target} tokens per slot, restart llama.cpp with --ctx-size {total} (or -c {total}), or reduce --parallel to use fewer slots."
                ),
                None if slots == Some(1) => {
                    format!("Restart llama.cpp with --ctx-size {target} (or -c {target}).")
                }
                None => format!(
                    "Allocate at least {target} tokens per slot in llama.cpp, or reduce --parallel to use fewer slots."
                ),
            }
        } else {
            format!("Restart llama.cpp with --ctx-size {target} (or -c {target}).")
        }
    } else if source.contains("vllm") {
        format!("Restart vLLM with --max-model-len {target}.")
    } else {
        format!(
            "Raise the server's context to {target} tokens, or lower the profile context window."
        )
    };
    if target < requested {
        format!(
            "{advice} Reaching {requested} tokens requires a model trained for a larger context."
        )
    } else {
        advice
    }
}

/// Run the forced-tool conformance probe once per model/build and apply its
/// result to the effective profile. A cached `native_ok` for the same model
/// and build skips the request; everything else is re-probed because a server
/// restart often changes the tool configuration.
async fn resolve_tool_probe(
    provider: &dyn Provider,
    paths: &Paths,
    profile: &mut crate::config::ModelProfile,
    tool_specs: &mut Vec<crate::provider::ToolSpec>,
) -> Option<probe::ToolProbe> {
    resolve_tool_probe_with_cache(provider, paths, profile, tool_specs, true).await
}

async fn resolve_tool_probe_with_cache(
    provider: &dyn Provider,
    paths: &Paths,
    profile: &mut crate::config::ModelProfile,
    tool_specs: &mut Vec<crate::provider::ToolSpec>,
    use_cache: bool,
) -> Option<probe::ToolProbe> {
    if crate::paths::env_os("SKIP_TOOL_PROBE").is_some() {
        return None;
    }
    if provider.model().trim().is_empty() {
        return None;
    }
    let metadata = probe::tool_probe_metadata(provider).await;
    let key = probe::tool_probe_key(provider, metadata.build.as_deref());
    let cache_path = paths.data_dir.join("tool-probe-cache.json");
    if use_cache
        && let Some(cached) = probe::load_tool_probe(&cache_path, &key)
        && cached.native()
        && cached.model == provider.model()
        && cached.build.as_deref() == metadata.build.as_deref()
    {
        apply_tool_probe(&cached, profile, tool_specs);
        return Some(cached);
    }
    let probed = tokio::time::timeout(
        Duration::from_secs(20),
        probe::probe_tool_conformance(provider, &metadata),
    )
    .await;
    // The forced call may have loaded a model behind a gateway; don't reuse
    // stale pre-call metadata or its exhausted time budget.
    probe::invalidate_metadata();
    match probed {
        Ok(Ok(result)) => {
            if use_cache && let Err(error) = probe::store_tool_probe(&cache_path, &key, &result) {
                tracing::warn!(%error, "cannot write the tool probe cache");
            }
            apply_tool_probe(&result, profile, tool_specs);
            Some(result)
        }
        Ok(Err(error)) => {
            tracing::debug!(%error, "tool-call conformance probe did not run");
            None
        }
        Err(_) => {
            tracing::warn!("tool-call conformance probe timed out; assuming configured tool mode");
            None
        }
    }
}

/// Built-in tool surface the probe selects for a weak tool caller.
const DERIVED_PROFILE: &str = "strict";
/// The synthetic model profile that carries the derived strict behavior on
/// top of the model's own sampler profile.
const DERIVED_MODEL_PROFILE: &str = "probe-strict";

/// Choose the tool surface from the conformance probe when nothing is pinned
/// (#144). A server that rejects tool definitions or answers a forced call
/// with an empty one gets the `strict` surface: six flat tools, one call per
/// message, short schemas, no parallel calls, and the repair protocol. A
/// server that drops tools or answers in prose gets the six tools and the
/// repair protocol, keeping its own call shape. `native_ok` changes nothing.
///
/// A `--profile`, `TOT_PROFILE`, `default_profile`, `--model-profile`, or a
/// user model profile that matches the model is a pin and always wins. The
/// model's sampler profile (a user profile or a built-in preset) is kept:
/// the derived profile copies it and adds only the strict fields. Returns
/// the notice to show, or `None` when nothing changed.
/// Whether the user chose the tool surface: a profile (`--profile`,
/// `TOT_PROFILE`, `default_profile`), a model profile (`--model-profile`,
/// `TOT_MODEL_PROFILE`), or a model profile of theirs whose `match` covers the
/// model. Built-in sampler presets are not a choice of surface.
pub(crate) fn surface_pinned(config: &Config) -> bool {
    let (resolved, _) = config.model_profile();
    let user_model_profile =
        resolved != "default" && !Config::SAMPLER_PRESETS.contains(&resolved.as_str());
    !config.profile_name.is_empty()
        || !config.default_profile.is_empty()
        || config.model_profile_override.is_some()
        || user_model_profile
}

pub(crate) fn derive_surface(config: &mut Config, probe: &probe::ToolProbe) -> Option<String> {
    use probe::ToolProbeOutcome as Outcome;
    if probe.native() || config.derived_surface.is_some() {
        return None;
    }
    if surface_pinned(config) || !config.profiles.contains_key(DERIVED_PROFILE) {
        return None;
    }
    let mut derived = config.model_profile().1;
    derived.tool_mode = crate::config::ToolMode::Repair;
    derived.short_tool_schemas = Some(crate::config::ToolSchemas::Short);
    derived.parallel_tool_calls = Some(false);
    if matches!(probe.outcome, Outcome::Rejected400 | Outcome::EmptyCall) {
        derived.one_call = true;
    }
    config
        .model_profiles
        .insert(DERIVED_MODEL_PROFILE.into(), derived);
    config.profile_name = DERIVED_PROFILE.into();
    config.model_profile_override = Some(DERIVED_MODEL_PROFILE.into());
    config.derived_surface = Some(probe.outcome.code().to_string());
    Some(format!(
        "tool probe: {} — using the `{DERIVED_PROFILE}` surface (read, grep, glob, edit, bash, todo; short schemas{}). Pass --profile to choose another.",
        probe.outcome.code(),
        if matches!(probe.outcome, Outcome::Rejected400 | Outcome::EmptyCall) {
            "; one call per message"
        } else {
            ""
        }
    ))
}

/// Forget a surface derived from an earlier server's probe, unless the user
/// has since picked a profile of their own.
fn undo_derived_surface(config: &mut Config) {
    if config.derived_surface.take().is_none() {
        return;
    }
    if config.profile_name == DERIVED_PROFILE {
        config.profile_name.clear();
    }
    // The synthetic model profile goes with it, so a profile the user picked
    // gets its own model profile back.
    if config.model_profile_override.as_deref() == Some(DERIVED_MODEL_PROFILE) {
        config.model_profile_override = None;
    }
    config.model_profiles.remove(DERIVED_MODEL_PROFILE);
}

/// A non-native probe result switches the effective mode to the text/JSON
/// repair protocol. A server that rejects tool definitions also stops
/// receiving them, so the next request is not rejected the same way.
fn apply_tool_probe(
    probe: &probe::ToolProbe,
    profile: &mut crate::config::ModelProfile,
    tool_specs: &mut Vec<crate::provider::ToolSpec>,
) {
    if probe.native() {
        return;
    }
    profile.tool_mode = crate::config::ToolMode::Repair;
    if probe.outcome == probe::ToolProbeOutcome::Rejected400 {
        tool_specs.clear();
    }
}

/// Load, validate, and lower `[model] response_schema` for this engine.
/// An unsupported keyword is a hard error naming the keyword; a missing
/// grammar backend is a visible fallback to the repair loop.
async fn resolve_structured(
    config: &Config,
    paths: &Paths,
    provider: &dyn Provider,
    engine: crate::provider::Engine,
    tools_present: bool,
    warnings: &mut Vec<String>,
) -> anyhow::Result<Option<crate::provider::StructuredRequest>> {
    let configured = config.model.response_schema.trim();
    if configured.is_empty() {
        return Ok(None);
    }
    let path = [
        paths.cwd.join(configured),
        paths.config_dir.join(configured),
        PathBuf::from(configured),
    ]
    .into_iter()
    .find(|path| path.is_file())
    .ok_or_else(|| {
        anyhow::anyhow!(
            "response schema {configured:?} does not exist; put it next to the project or pass an absolute --json-schema path"
        )
    })?;
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read response schema {}", path.display()))?;
    let schema: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("response schema {} is not JSON", path.display()))?;
    let name = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("response")
        .to_string();
    let mut request = crate::provider::structured::plan(engine, &name, &schema)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    if let Some(refusal) =
        crate::provider::structured::tools_conflict(engine, &request, tools_present)
    {
        bail!("{refusal}");
    }
    if request.mode == crate::provider::StructuredMode::KoboldGrammar {
        match crate::provider::structured::kobold_grammar(provider, &request.schema).await {
            Ok(grammar) => request.grammar = Some(grammar),
            Err(error) => {
                let warning = format!(
                    "koboldcpp json_to_grammar failed ({error}); using the locally lowered GBNF instead"
                );
                tracing::warn!("{warning}");
                warnings.push(warning);
            }
        }
    } else if let Some(notice) = request.notice() {
        tracing::warn!("{notice}");
        warnings.push(notice);
    }
    Ok(Some(request))
}

/// Tell the model the exact shape and that prose is not accepted. The
/// grammar constrains tokens but never reaches the prompt on llama.cpp, so
/// the schema is repeated as data.
fn structured_protocol(request: Option<&crate::provider::StructuredRequest>) -> Option<String> {
    let request = request?;
    Some(format!(
        "\n\n## Structured output\nReturn exactly one JSON document, with no prose and no Markdown fence. It must validate against this JSON Schema:\n{}\n",
        serde_json::to_string_pretty(&request.schema).unwrap_or_default()
    ))
}

/// Whether an endpoint URL points at this machine.
fn is_local_endpoint(endpoint: &str) -> bool {
    let authority = endpoint
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(endpoint)
        .split('/')
        .next()
        .unwrap_or("");
    // A bracketed IPv6 host has colons of its own before the port.
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(rest),
        None => authority.split(':').next().unwrap_or(authority),
    };
    matches!(host, "localhost" | "::1" | "0.0.0.0") || host.starts_with("127.")
}

fn warn_if_remote(endpoint: &str) {
    if !is_local_endpoint(endpoint) {
        tracing::warn!(%endpoint, "non-local inference endpoint configured");
        eprintln!(
            "warning: inference endpoint {endpoint} is not local; prompts and tool output leave this machine"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A LocalAI-style gateway: `/v1/models` without context sizes, no
    /// `/props`, and llama.cpp `/slots` for whichever backend is loaded.
    async fn gateway(n_ctx: u64) -> String {
        use axum::routing::{get, post};
        let models = || async {
            axum::Json(serde_json::json!({"object": "list", "data": [
                {"id": "qwen3-coder", "object": "model", "owned_by": "localai"},
                {"id": "gemma", "object": "model", "owned_by": "localai"},
            ]}))
        };
        let slots =
            move || async move { axum::Json(serde_json::json!([{"id": 0, "n_ctx": n_ctx}])) };
        let chat = || async {
            let body = concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            (
                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                body,
            )
        };
        let app = axum::Router::new()
            .route("/v1/models", get(models))
            .route("/slots", get(slots))
            .route("/v1/chat/completions", post(chat));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn gateway_window_is_detected_after_the_first_reply_and_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let paths = Paths {
            config_dir: dir.path().join("config"),
            data_dir: dir.path().join("data"),
            cwd,
            project_id: "test".into(),
            sessions_dir_override: None,
            home_dir: None,
        };
        let mut config = Config::builtin();
        config.model.endpoint = gateway(65_536).await;
        config.model.model = "gemma".into();
        let runtime = create_runtime(
            config,
            paths,
            RuntimeOptions {
                no_session: true,
                ..RuntimeOptions::default()
            },
        )
        .await
        .unwrap();

        // Several models behind the gateway: /slots is ambiguous at startup.
        let core = runtime.core.clone();
        assert_eq!(core.window.window_source, WindowSource::Default);
        assert!(!core.effective_window().1.is_reliable());

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let outcome = crate::agent::spawn_turn(
            core.clone(),
            "hi".into(),
            tx,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        let mut detected = None;
        while let Ok(event) = rx.try_recv() {
            if let crate::agent::AgentEvent::WindowDetected { window, .. } = event {
                detected = Some(window);
            }
        }
        assert_eq!(detected, Some(65_536));
        let (window, source) = core.effective_window();
        assert_eq!(window, 65_536);
        assert!(source.is_reliable());

        // Switching away and back reuses the detected window.
        let mut other = core.config.clone();
        other.model.model = "qwen3-coder".into();
        let spark = rebuild_core(&core, other).await.unwrap();
        assert_eq!(
            spark.effective_window().0,
            crate::config::DEFAULT_CONTEXT_WINDOW
        );
        let mut back = spark.config.clone();
        back.model.model = "gemma".into();
        let gemma = rebuild_core(&spark, back).await.unwrap();
        assert_eq!(gemma.effective_window().0, 65_536);
        assert_eq!(
            gemma.window.window_source,
            WindowSource::Probed(probe::WindowProbe::Remembered)
        );
    }

    #[tokio::test]
    async fn rejected_tool_probe_switches_to_repair_and_is_recorded() {
        use axum::http::StatusCode;
        use axum::routing::post;
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    "tools are not supported; enable the tool parser",
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let mut config = Config::builtin();
        config.model.endpoint = format!("http://{address}");
        config.model.model = "qwen3-coder".into();
        config.model.context_window = Some(8192);
        let runtime = create_runtime(
            config,
            paths,
            RuntimeOptions {
                no_session: true,
                ..RuntimeOptions::default()
            },
        )
        .await
        .unwrap();
        let probe = runtime.core.model.tool_probe.as_ref().expect("probe ran");
        assert_eq!(
            probe.outcome,
            probe::ToolProbeOutcome::Rejected400,
            "{:?}",
            probe.outcome
        );
        assert_eq!(
            runtime.core.model.model_profile.tool_mode,
            crate::config::ToolMode::Repair
        );
        assert!(
            runtime.core.surface.tool_specs.is_empty(),
            "a 400 must stop sending tool definitions"
        );
        let names: Vec<&str> = runtime
            .core
            .surface
            .tools
            .iter()
            .map(|tool| tool.name())
            .collect();
        assert_eq!(
            names,
            vec!["read", "grep", "glob", "edit", "bash", "todo"],
            "nothing pinned: the probe evidence selects the strict surface"
        );
        assert!(runtime.core.model.model_profile.one_call);
        assert!(
            runtime
                .core
                .system_prompt
                .contains("<tool_call>{\"name\":\"tool_name\""),
            "the repair protocol must name the wire format"
        );
        let session = runtime.session.lock().unwrap();
        let recorded = session
            .latest_custom_on_path("tool-probe")
            .expect("tool probe is in the session header");
        match &recorded.kind {
            EntryKind::Custom(custom) => {
                assert_eq!(custom.payload["outcome"], "rejected_400");
                assert_eq!(custom.payload["mode"], "repair");
            }
            _ => panic!("wrong entry type"),
        }
        assert!(
            session
                .warnings
                .iter()
                .any(|warning| warning.contains("tool-call probe")),
            "missing warning: {:?}",
            session.warnings
        );
    }

    fn probe_with(outcome: probe::ToolProbeOutcome) -> probe::ToolProbe {
        probe::ToolProbe {
            outcome,
            model: "m".into(),
            build: None,
            mode: if outcome.is_native() {
                "native"
            } else {
                "repair"
            }
            .into(),
            message: String::new(),
            checked: String::new(),
        }
    }

    #[test]
    fn clamp_notice_names_the_actual_context_bottleneck() {
        let mut truth = probe::WindowTruth::resolve(Some(8192), Some(16384), None);
        truth.allocated_source = Some("llama.cpp /props n_ctx".into());
        let text = window_notice(Some(&truth), Some(32768)).unwrap();
        assert!(text.contains("trained context limit is 8192"), "{text}");
        assert!(!text.contains("--ctx-size"), "{text}");

        let mut truth = probe::WindowTruth::resolve(Some(8192), Some(8192), Some(4096));
        truth.allocated_source = Some("llama.cpp /slots n_ctx × slots".into());
        truth.per_slot_source = Some("llama.cpp /slots n_ctx".into());
        let text = window_notice(Some(&truth), Some(32768)).unwrap();
        assert!(text.contains("context per slot is 4096"), "{text}");
        assert!(text.contains("--ctx-size 16384"), "{text}");
        assert!(
            text.contains("requires a model trained for a larger context"),
            "{text}"
        );
    }

    #[test]
    fn the_probe_derives_the_strict_surface_only_when_nothing_is_pinned() {
        use probe::ToolProbeOutcome as Outcome;
        let mut config = Config::builtin();
        config.model.model = "qwen3-coder".into();
        assert!(derive_surface(&mut config, &probe_with(Outcome::NativeOk)).is_none());
        assert!(config.profile_name.is_empty(), "native_ok changes nothing");

        let line = derive_surface(&mut config, &probe_with(Outcome::Rejected400)).unwrap();
        assert!(
            line.contains("rejected_400") && line.contains("--profile"),
            "{line}"
        );
        assert_eq!(config.profile_name(), "strict");
        let (name, profile) = config.model_profile();
        assert_eq!(name, DERIVED_MODEL_PROFILE);
        assert!(profile.one_call);
        assert_eq!(profile.parallel_tool_calls, Some(false));
        assert_eq!(
            profile.temperature,
            Some(0.7),
            "the qwen sampler preset is kept"
        );
        assert!(
            derive_surface(&mut config, &probe_with(Outcome::EmptyCall)).is_none(),
            "decided once"
        );
        undo_derived_surface(&mut config);
        assert_eq!(config.profile_name(), "coding");
        assert!(config.model_profile_override.is_none());
        assert!(!config.model_profiles.contains_key(DERIVED_MODEL_PROFILE));

        // Dropped tools or prose: the narrow surface without one_call.
        derive_surface(&mut config, &probe_with(Outcome::ToolsDropped)).unwrap();
        assert!(!config.model_profile().1.one_call);
        undo_derived_surface(&mut config);

        // Every pin wins.
        for pin in 0..4 {
            let mut pinned = Config::builtin();
            pinned.model.model = "qwen3-coder".into();
            match pin {
                0 => pinned.profile_name = "coding".into(),
                1 => pinned.default_profile = "full".into(),
                2 => pinned.model_profile_override = Some("default".into()),
                _ => {
                    pinned.model_profiles.insert(
                        "mine".into(),
                        crate::config::ModelProfile {
                            match_: vec!["qwen3".into()],
                            ..Default::default()
                        },
                    );
                }
            }
            assert!(
                derive_surface(&mut pinned, &probe_with(Outcome::Rejected400)).is_none(),
                "pin {pin}"
            );
        }
    }

    #[tokio::test]
    async fn native_tool_probe_is_skipped_on_the_next_start_for_the_same_model() {
        use axum::routing::post;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": null,
                                "tool_calls": [{
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": "probe_echo",
                                        "arguments": "{\"value\":\"ok\"}"
                                    }
                                }]
                            }
                        }]
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let endpoint = format!("http://{address}");
        let config = crate::config::ModelConfig {
            endpoint,
            ..Default::default()
        };
        let provider = OpenAiCompatProvider::new(&config, "qwen3-coder").unwrap();
        let mut profile = crate::config::ModelProfile::default();
        let mut specs = vec![crate::provider::ToolSpec {
            name: "read".into(),
            description: "read".into(),
            parameters: serde_json::json!({"type":"object"}),
        }];
        let first = resolve_tool_probe(&provider, &paths, &mut profile, &mut specs)
            .await
            .expect("first probe");
        assert!(first.native());
        let second = resolve_tool_probe(&provider, &paths, &mut profile, &mut specs)
            .await
            .expect("cached probe");
        assert!(second.native());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "a known-good probe must not run again for the same model/build"
        );
    }

    #[tokio::test]
    async fn starts_without_a_model_when_the_endpoint_is_down() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);

        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("work");
        std::fs::create_dir_all(cwd.join("src")).unwrap();
        std::fs::write(cwd.join("src/main.rs"), "fn main() {}\n").unwrap();
        let paths = Paths {
            config_dir: dir.path().join("config"),
            data_dir: dir.path().join("data"),
            cwd,
            project_id: "test".into(),
            sessions_dir_override: None,
            home_dir: None,
        };
        let mut config = Config::builtin();
        config.model.endpoint = endpoint;
        config.model.model.clear();

        let runtime = create_runtime(
            config,
            paths,
            RuntimeOptions {
                no_session: true,
                ..RuntimeOptions::default()
            },
        )
        .await
        .expect("the TUI must open without a reachable model");

        assert!(!runtime.core.logged_in());
        assert!(
            runtime.core.system_prompt.contains("## Repository map"),
            "prompt lacks repository map"
        );
        assert!(
            runtime.core.system_prompt.contains("src/main.rs"),
            "prompt lacks the source file"
        );
        assert!(
            runtime.core.system_prompt.contains("fn main"),
            "prompt lacks the symbol"
        );
        let session = runtime.session.lock().unwrap();
        assert!(
            session
                .warnings
                .iter()
                .any(|warning| warning.contains("not logged in")),
            "missing login warning: {:?}",
            session.warnings
        );
    }

    fn unreachable_endpoint() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        endpoint
    }

    fn offline_config(endpoint: &str) -> Config {
        let mut config = Config::builtin();
        config.model.endpoint = endpoint.to_string();
        config.model.model = "qwen3-coder".into();
        config.model.context_window = Some(32_768);
        config
    }

    async fn open_offline(
        paths: Paths,
        config: Config,
        resume: Option<PathBuf>,
        no_redact: bool,
    ) -> Runtime {
        create_runtime(
            config,
            paths,
            RuntimeOptions {
                resume,
                no_redact,
                ..RuntimeOptions::default()
            },
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn resume_and_rebuild_keep_the_recorded_repository_map_after_edits() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        std::fs::create_dir_all(paths.cwd.join("src")).unwrap();
        std::fs::write(
            paths.cwd.join("src/main.rs"),
            "fn alpha() {}\nfn beta() {}\n",
        )
        .unwrap();
        let config = offline_config(&unreachable_endpoint());
        let runtime = open_offline(paths.clone(), config.clone(), None, false).await;
        let before = runtime.core.system_prompt.clone();
        assert!(before.contains("fn alpha (line 1)"), "{before}");
        assert!(before.contains("fn beta (line 2)"), "{before}");
        let path = runtime.session.lock().unwrap().path.clone().unwrap();
        {
            let session = runtime.session.lock().unwrap();
            assert!(session.is_untouched(), "the map is a startup entry");
            let entry = session
                .latest_custom_on_path("repo-map")
                .expect("the map is recorded on first use");
            let EntryKind::Custom(data) = &entry.kind else {
                panic!("wrong entry type");
            };
            assert_eq!(data.payload["cwd"], paths.cwd.display().to_string());
            assert!(data.payload["hash"].as_str().is_some());
            assert!(data.payload["text"].as_str().is_some());
        }
        drop(runtime);

        // Inserting lines moves beta down and adds gamma: a fresh map would
        // rewrite the system message the engine cached the conversation behind.
        std::fs::write(
            paths.cwd.join("src/main.rs"),
            "// header one\n// header two\n// header three\nfn alpha() {}\nfn beta() {}\nfn gamma() {}\n",
        )
        .unwrap();
        let resumed = open_offline(paths.clone(), config, Some(path), false).await;
        assert_eq!(resumed.core.system_prompt, before);
        assert!(resumed.core.repo_brief.contains("fn beta (line 2)"));
        assert!(
            resumed
                .core
                .surface
                .registry
                .repo()
                .brief(&paths.cwd, crate::tools::repo_map::BRIEF_BUDGET)
                .contains("fn beta (line 5)"),
            "the live repository tool must still see current files"
        );

        // A core rebuild inside the same session (profile/model switch) also
        // keeps the map bytes while the repo keeps changing.
        std::fs::write(paths.cwd.join("src/main.rs"), "fn gamma() {}\n").unwrap();
        let config = resumed.core.config.clone();
        let rebuilt = rebuild_core(&resumed.core, config).await.unwrap();
        assert_eq!(rebuilt.system_prompt, before);
    }

    #[tokio::test]
    async fn a_redacted_repository_map_resumes_with_the_original_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        std::fs::create_dir_all(paths.cwd.join("src")).unwrap();
        std::fs::write(
            paths.cwd.join("src/AKIAIOSFODNN7EXAMPLE.rs"),
            "fn secret_holder() {}\n",
        )
        .unwrap();
        let config = offline_config(&unreachable_endpoint());
        let runtime = open_offline(paths.clone(), config.clone(), None, false).await;
        let before = runtime.core.system_prompt.clone();
        assert!(before.contains("AKIAIOSFODNN7EXAMPLE"), "{before}");
        let path = runtime.session.lock().unwrap().path.clone().unwrap();
        drop(runtime);

        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(
            saved.contains("[REDACTED:aws:"),
            "the session copy must be redacted on disk: {saved}"
        );
        assert!(!saved.contains("AKIAIOSFODNN7EXAMPLE"), "{saved}");

        // The stored text no longer hashes to the recorded value, so it must
        // not be sent back as a placeholder; recomputing recovers the bytes.
        let resumed = open_offline(paths.clone(), config, Some(path), false).await;
        assert_eq!(resumed.core.system_prompt, before);
        assert!(resumed.core.system_prompt.contains("AKIAIOSFODNN7EXAMPLE"));
    }

    #[tokio::test]
    async fn deleted_or_renamed_files_keep_the_recorded_repository_map() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        std::fs::create_dir_all(paths.cwd.join("src")).unwrap();
        std::fs::write(paths.cwd.join("src/old.rs"), "fn old_name() {}\n").unwrap();
        let config = offline_config(&unreachable_endpoint());
        let runtime = open_offline(paths.clone(), config.clone(), None, false).await;
        let before = runtime.core.system_prompt.clone();
        assert!(before.contains("src/old.rs"));
        let path = runtime.session.lock().unwrap().path.clone().unwrap();
        drop(runtime);

        std::fs::remove_file(paths.cwd.join("src/old.rs")).unwrap();
        std::fs::write(paths.cwd.join("src/new.rs"), "fn new_name() {}\n").unwrap();
        let resumed = open_offline(paths.clone(), config, Some(path), false).await;
        assert_eq!(resumed.core.system_prompt, before);
        assert!(resumed.core.system_prompt.contains("src/old.rs"));
        assert!(!resumed.core.system_prompt.contains("src/new.rs"));
    }

    #[tokio::test]
    async fn an_old_session_without_a_map_records_one_and_then_reuses_it() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        std::fs::create_dir_all(paths.cwd.join("src")).unwrap();
        std::fs::write(paths.cwd.join("src/main.rs"), "fn alpha() {}\n").unwrap();
        let config = offline_config(&unreachable_endpoint());
        let runtime = open_offline(paths.clone(), config.clone(), None, false).await;
        let path = runtime.session.lock().unwrap().path.clone().unwrap();
        drop(runtime);

        let saved = std::fs::read_to_string(&path).unwrap();
        let old: String = saved
            .lines()
            .filter(|line| {
                serde_json::from_str::<serde_json::Value>(line)
                    .ok()
                    .and_then(|entry| entry["data"]["kind"].as_str().map(str::to_string))
                    .as_deref()
                    != Some("repo-map")
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&path, old).unwrap();
        std::fs::write(paths.cwd.join("src/main.rs"), "fn beta() {}\n").unwrap();

        let first = open_offline(paths.clone(), config.clone(), Some(path.clone()), false).await;
        let first_prompt = first.core.system_prompt.clone();
        assert!(first_prompt.contains("fn beta (line 1)"), "{first_prompt}");
        assert!(
            first
                .session
                .lock()
                .unwrap()
                .latest_custom_on_path("repo-map")
                .is_some()
        );
        drop(first);

        std::fs::write(paths.cwd.join("src/main.rs"), "fn gamma() {}\n").unwrap();
        let second = open_offline(paths.clone(), config, Some(path), false).await;
        assert_eq!(second.core.system_prompt, first_prompt);
    }

    #[tokio::test]
    async fn a_truncated_final_map_entry_resumes_with_a_fresh_map() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        std::fs::create_dir_all(paths.cwd.join("src")).unwrap();
        std::fs::write(paths.cwd.join("src/main.rs"), "fn alpha() {}\n").unwrap();
        let config = offline_config(&unreachable_endpoint());
        let runtime = open_offline(paths.clone(), config.clone(), None, false).await;
        let path = runtime.session.lock().unwrap().path.clone().unwrap();
        drop(runtime);

        let saved = std::fs::read_to_string(&path).unwrap();
        let (body, last) = saved
            .trim_end_matches('\n')
            .rsplit_once('\n')
            .expect("the saved session contains startup entries and a map");
        assert!(last.contains("repo-map"), "last line: {last}");
        let half: String = last.chars().take(last.chars().count() / 2).collect();
        let truncated = format!("{body}\n{half}\n");
        std::fs::write(&path, truncated).unwrap();
        std::fs::write(paths.cwd.join("src/main.rs"), "fn beta() {}\n").unwrap();

        let resumed = open_offline(paths.clone(), config.clone(), Some(path.clone()), false).await;
        let prompt = resumed.core.system_prompt.clone();
        assert!(prompt.contains("fn beta (line 1)"), "{prompt}");
        assert!(
            resumed
                .session
                .lock()
                .unwrap()
                .latest_custom_on_path("repo-map")
                .is_some()
        );
        drop(resumed);

        // Once recorded again, the next resume keeps those bytes.
        std::fs::write(paths.cwd.join("src/main.rs"), "fn gamma() {}\n").unwrap();
        let again = open_offline(paths, config, Some(path), false).await;
        assert_eq!(again.core.system_prompt, prompt);
    }

    #[tokio::test]
    async fn the_first_resume_after_compaction_refreshes_the_map() {
        use crate::session::{CompactionData, Session};
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        std::fs::create_dir_all(paths.cwd.join("src")).unwrap();
        std::fs::write(paths.cwd.join("src/main.rs"), "fn alpha() {}\n").unwrap();
        let config = offline_config(&unreachable_endpoint());
        let runtime = open_offline(paths.clone(), config.clone(), None, false).await;
        let before = runtime.core.system_prompt.clone();
        let path = runtime.session.lock().unwrap().path.clone().unwrap();
        drop(runtime);

        {
            let mut session = Session::open_with(&path, Some(false)).unwrap();
            session
                .append(EntryKind::Compaction(CompactionData {
                    summary: "[totality] deterministic compaction\n\nsummary".into(),
                    tokens_before: 9000,
                    reason: "auto".into(),
                    thread_id: None,
                    keep_from: None,
                    sources: Vec::new(),
                    note: None,
                }))
                .unwrap();
        }
        std::fs::write(paths.cwd.join("src/main.rs"), "fn beta() {}\n").unwrap();
        let first = open_offline(paths.clone(), config.clone(), Some(path.clone()), false).await;
        let first_prompt = first.core.system_prompt.clone();
        assert_ne!(first_prompt, before);
        assert!(first_prompt.contains("fn beta (line 1)"), "{first_prompt}");
        drop(first);

        std::fs::write(paths.cwd.join("src/main.rs"), "fn gamma() {}\n").unwrap();
        let second = open_offline(paths, config, Some(path), false).await;
        assert_eq!(second.core.system_prompt, first_prompt);
    }

    #[tokio::test]
    async fn repository_map_rebuild_is_recorded_only_when_committed() {
        use crate::session::CompactionData;
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let source = paths.cwd.join("src/main.rs");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, "fn alpha() {}\n").unwrap();
        let config = offline_config(&unreachable_endpoint());
        let runtime = open_offline(paths.clone(), config.clone(), None, false).await;
        let old = runtime.core.clone();
        let path = runtime.session.lock().unwrap().path.clone().unwrap();

        {
            let mut session = runtime.session.lock().unwrap();
            session
                .append(EntryKind::Compaction(CompactionData {
                    summary: "[totality] deterministic compaction\n\nsummary".into(),
                    tokens_before: 9000,
                    reason: "auto".into(),
                    thread_id: None,
                    keep_from: None,
                    sources: Vec::new(),
                    note: None,
                }))
                .unwrap();
        }

        let saved = std::fs::read(&path).unwrap();
        let count = || {
            runtime
                .session
                .lock()
                .unwrap()
                .customs_on_path(REPO_MAP_ENTRY)
                .len()
        };
        assert_eq!(count(), 1);

        // Cancelling/dropping the prepared switch may not persist the
        // prospective map, even when compaction requires a refresh.
        std::fs::write(&source, "fn beta() {}\n").unwrap();
        let cancelled = prepare_rebuild(&old, config.clone()).await.unwrap();
        assert!(cancelled.core.repo_brief.contains("fn beta (line 1)"));
        assert_eq!(count(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        drop(cancelled);

        // A failed disk CAS records no candidate map, and an unrelated
        // policy transition is refused before invoking the credential save.
        let rejected_save = prepare_rebuild(&old, config.clone()).await.unwrap();
        assert!(
            rejected_save
                .commit_with(&old, || bail!("fixture stale binding"))
                .is_err()
        );
        assert_eq!(count(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        let mut other_policy = config.clone();
        other_policy
            .permissions
            .rules
            .push(crate::policy::RuleConfig {
                id: Some("fixture-policy-change".into()),
                tool: Some("write".into()),
                path: None,
                command: None,
                network: None,
                action: crate::policy::RuleAction::Deny,
            });
        let rejected_policy = prepare_rebuild(&old, other_policy).await.unwrap();
        assert!(rejected_policy.permissions_changed);
        let called = std::cell::Cell::new(false);
        assert!(
            rejected_policy
                .commit_with(&old, || {
                    called.set(true);
                    Ok(())
                })
                .is_err()
        );
        assert!(!called.get());
        assert_eq!(count(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), saved);

        // A stale candidate is rejected by the commit guard, also without
        // recording the map. An invalidated plan must not alter disk or memory.
        std::fs::write(&source, "fn gamma() {}\n").unwrap();
        let rejected = prepare_rebuild(&old, config.clone()).await.unwrap();
        let prior_mode = old.permissions.mode();
        let different_mode = if prior_mode == crate::policy::PermissionMode::Plan {
            crate::policy::PermissionMode::Ask
        } else {
            crate::policy::PermissionMode::Plan
        };
        old.permissions.set_mode(different_mode);
        assert!(rejected.commit(&old).is_err());
        old.permissions.set_mode(prior_mode);
        assert_eq!(count(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), saved);

        // A session change also makes the pending map stale.
        let stale = prepare_rebuild(&old, config.clone()).await.unwrap();
        runtime
            .session
            .lock()
            .unwrap()
            .append(EntryKind::User(crate::session::UserData {
                content: "new turn on the active branch".into(),
                attachments: Vec::new(),
            }))
            .unwrap();
        let saved = std::fs::read(&path).unwrap();
        assert!(stale.commit(&old).is_err());
        assert_eq!(count(), 1);
        assert_eq!(std::fs::read(&path).unwrap(), saved);

        // Only the accepted switch records its exact brief, which is then
        // frozen on disk and reused by a subsequent resume.
        std::fs::write(&source, "fn accepted() {}\n").unwrap();
        let accepted = prepare_rebuild(&old, config.clone()).await.unwrap();
        assert!(accepted.core.repo_brief.contains("fn accepted (line 1)"));
        assert_eq!(count(), 1);
        let installed = accepted.commit(&old).unwrap();
        assert_eq!(count(), 2);
        let frozen = installed.repo_brief.clone();
        assert_ne!(old.repo_brief, frozen);
        drop(installed);
        drop(old);
        drop(runtime);

        std::fs::write(&source, "fn later() {}\n").unwrap();
        let resumed = open_offline(paths, config, Some(path), false).await;
        assert_eq!(resumed.core.repo_brief, frozen);
    }

    #[tokio::test]
    async fn a_different_cwd_gets_a_fresh_map_and_no_session_records_none() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        std::fs::create_dir_all(paths.cwd.join("src")).unwrap();
        std::fs::write(paths.cwd.join("src/one.rs"), "fn one() {}\n").unwrap();
        let config = offline_config(&unreachable_endpoint());
        let runtime = open_offline(paths.clone(), config.clone(), None, false).await;
        let path = runtime.session.lock().unwrap().path.clone().unwrap();
        drop(runtime);

        let mut other = paths.clone();
        other.cwd = dir.path().join("other");
        std::fs::create_dir_all(other.cwd.join("src")).unwrap();
        std::fs::write(other.cwd.join("src/two.rs"), "fn two() {}\n").unwrap();
        let resumed = open_offline(other, config.clone(), Some(path), false).await;
        assert!(resumed.core.system_prompt.contains("src/two.rs"));
        assert!(!resumed.core.system_prompt.contains("src/one.rs"));

        let ephemeral = create_runtime(
            config,
            paths,
            RuntimeOptions {
                no_session: true,
                ..RuntimeOptions::default()
            },
        )
        .await
        .unwrap();
        let session = ephemeral.session.lock().unwrap();
        assert!(session.path.is_none());
        assert!(session.latest_custom_on_path("repo-map").is_none());
        assert!(ephemeral.core.system_prompt.contains("src/one.rs"));
    }

    #[tokio::test]
    async fn explicit_no_sandbox_is_recorded_in_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let mut config = Config::builtin();
        config.model.endpoint = unreachable_endpoint();
        config.model.model = "qwen3-coder".into();
        config.model.context_window = Some(8192);
        config.sandbox = crate::config::SandboxMode::Off;
        config.sandbox_explicit = true;

        let runtime = create_runtime(config, paths, RuntimeOptions::default())
            .await
            .unwrap();
        let session = runtime.session.lock().unwrap();
        let entry = session
            .latest_custom_on_path("sandbox")
            .expect("sandbox mode is recorded");
        match &entry.kind {
            EntryKind::Custom(custom) => {
                assert_eq!(custom.payload["mode"], "off");
                assert_eq!(custom.payload["backend"], "off");
            }
            _ => panic!("wrong entry type"),
        }
        assert!(
            session
                .warnings
                .iter()
                .any(|warning| warning.contains("--no-sandbox")),
            "missing warning: {:?}",
            session.warnings
        );
    }

    #[tokio::test]
    async fn failed_start_command_is_reported_without_the_retry_window() {
        if !crate::platform::testkit::bash_available() {
            eprintln!("SKIP: model.start_command runs through bash");
            return;
        }
        let mut config = Config::builtin();
        config.model.endpoint = unreachable_endpoint();
        config.model.model = "qwen3-coder".into();
        config.model.start_command = "exit 7".into();
        let provider =
            OpenAiCompatProvider::new(&config.model, config.model.model.clone()).unwrap();

        let started = std::time::Instant::now();
        let error = ensure_endpoint(&provider, &config.model)
            .await
            .expect_err("a failed command must not wait for the endpoint");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "waited out the retry window: {error:#}"
        );
        assert!(
            format!("{error:#}").contains("model.start_command failed"),
            "{error:#}"
        );
    }

    fn test_paths(dir: &std::path::Path) -> Paths {
        let cwd = dir.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        Paths {
            config_dir: dir.join("config"),
            data_dir: dir.join("data"),
            cwd,
            project_id: "test".into(),
            sessions_dir_override: None,
            home_dir: None,
        }
    }

    #[tokio::test]
    async fn same_target_rebuild_retries_an_unmeasured_tool_schema_cost() {
        use axum::{
            Json,
            http::StatusCode,
            response::IntoResponse,
            routing::{get, post},
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let app = axum::Router::new()
            .route(
                "/v1/models",
                get(|| async {
                    Json(serde_json::json!({"data":[{"id":"m","max_model_len":32768}]}))
                }),
            )
            .route(
                "/v1/chat/completions",
                post(|| async {
                    Json(serde_json::json!({"choices":[{"message":{"tool_calls":[{"function":{"name":"probe_echo","arguments":"{\"value\":\"ok\"}"}}]}}]}))
                }),
            )
            .route(
                "/tokenize",
                post(move |Json(body): Json<serde_json::Value>| async move {
                    let text = body["content"].as_str().unwrap_or_default();
                    if text.starts_with('[') {
                        if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        return Json(serde_json::json!({"count": 7})).into_response();
                    }
                    Json(serde_json::json!({"count": (text.len()/4).max(1)})).into_response()
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = Config::builtin();
        config.model.endpoint = format!("http://{}", listener.local_addr().unwrap());
        config.model.model = "m".into();
        config.model.engine = "generic".into();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let core = create_runtime(
            config,
            test_paths(dir.path()),
            RuntimeOptions {
                no_session: true,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .core;
        assert!(core.model.tokenize);
        assert!(!core.surface.tool_specs_json.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_ne!(core.surface.tool_specs_cost.tokens, 7);
        let rebuilt = rebuild_core(&core, core.config.clone()).await.unwrap();
        assert_eq!(
            core.surface.tool_specs_json,
            rebuilt.surface.tool_specs_json
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "failed measurement must not be cached as exact"
        );
        assert_eq!(rebuilt.surface.tool_specs_cost.tokens, 7);
        let rebuilt_again = rebuild_core(&rebuilt, rebuilt.config.clone())
            .await
            .unwrap();
        assert_eq!(rebuilt_again.surface.tool_specs_cost.tokens, 7);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "unchanged measured schema should be reused"
        );
    }

    #[tokio::test]
    async fn unselected_gateway_only_lists_models_and_seeds_the_picker() {
        use axum::response::IntoResponse;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| async move {
            seen.lock().unwrap().push(uri.path().to_owned());
            if uri.path() == "/v1/models" {
                axum::Json(serde_json::json!({"data":[{"id":"one"},{"id":"two"}]})).into_response()
            } else {
                axum::http::StatusCode::NOT_FOUND.into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = Config::builtin();
        config.model.endpoint = format!("http://{}", listener.local_addr().unwrap());
        config.model.model.clear();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let runtime = create_runtime(
            config,
            test_paths(dir.path()),
            RuntimeOptions {
                no_session: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(!runtime.core.logged_in());
        assert_eq!(runtime.startup_models.unwrap(), ["one", "two"]);
        assert_eq!(*requests.lock().unwrap(), ["/v1/models"]);
    }

    #[tokio::test]
    async fn deferred_start_does_not_seed_models_from_before_the_gate() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::builtin();
        config.model.endpoint = gateway(8192).await;
        config.model.model = "gemma".into();
        config.model.start_command = "exit 7".into();
        let runtime = create_runtime(
            config,
            test_paths(dir.path()),
            RuntimeOptions {
                no_session: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(runtime.core.startup.is_some());
        assert!(
            runtime.startup_models.is_none(),
            "listing predates the startup gate"
        );
    }

    #[tokio::test]
    async fn start_command_does_not_hold_the_runtime_open() {
        if !crate::platform::testkit::bash_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let mut config = Config::builtin();
        config.model.endpoint = unreachable_endpoint();
        config.model.model = "qwen3-coder".into();
        config.model.start_command = "sleep 30".into();
        config.model.context_window = Some(131_072);

        let started = std::time::Instant::now();
        let runtime = create_runtime(
            config,
            paths,
            RuntimeOptions {
                no_session: true,
                ..RuntimeOptions::default()
            },
        )
        .await
        .unwrap();
        // Runtime setup can make unrelated local probes before opening the
        // startup gate. Allow those to time out on slower runners, but not
        // the 30-second startup command to finish.
        assert!(
            started.elapsed() < START_COMMAND_TIMEOUT / 2,
            "create_runtime waited for model.start_command"
        );
        let gate = runtime
            .core
            .startup
            .as_ref()
            .expect("start_command should be backgrounded");
        assert!(
            gate.pending(),
            "start_command finished before the runtime was returned"
        );
    }

    #[tokio::test]
    async fn background_start_failure_becomes_a_session_warning() {
        if !crate::platform::testkit::bash_available() {
            eprintln!("SKIP: model.start_command runs through bash");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let mut config = Config::builtin();
        config.model.endpoint = unreachable_endpoint();
        config.model.model = "qwen3-coder".into();
        config.model.start_command = "exit 7".into();
        config.model.context_window = Some(131_072);

        let runtime = create_runtime(
            config,
            paths,
            RuntimeOptions {
                no_session: true,
                ..RuntimeOptions::default()
            },
        )
        .await
        .unwrap();
        let gate = runtime.core.startup.as_ref().unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            gate.ready(&CancellationToken::new()),
        )
        .await
        .expect("bring-up did not finish")
        .expect("bring-up was cancelled");
        assert!(result.is_err());
        let session = runtime.session.lock().unwrap();
        assert!(
            session
                .warnings
                .iter()
                .any(|warning| warning.contains("model.start_command failed")),
            "missing warning: {:?}",
            session.warnings
        );
    }

    #[tokio::test]
    async fn startup_gate_releases_waiters_on_result_and_cancel() {
        let (handle, gate) = crate::agent::StartupGate::channel();
        assert!(gate.pending());
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(gate.ready(&cancelled).await.is_none());

        handle.finish(Err("endpoint down".into()));
        assert!(!gate.pending());
        assert_eq!(
            gate.ready(&CancellationToken::new()).await,
            Some(Err("endpoint down".to_string()))
        );
    }

    fn tool_probe(outcome: probe::ToolProbeOutcome, mode: &str) -> probe::ToolProbe {
        probe::ToolProbe {
            outcome,
            model: "qwen3-coder".into(),
            build: None,
            mode: mode.into(),
            message: outcome.code().into(),
            checked: "2026-11-11T00:00:00Z".into(),
        }
    }

    #[tokio::test]
    async fn unsupported_schema_keyword_is_refused_and_mlx_falls_back_to_repair() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(dir.path());
        let schema_path = paths.cwd.join("reply.json");
        std::fs::write(
            &schema_path,
            r#"{"oneOf":[{"type":"object"},{"type":"string"}]}"#,
        )
        .unwrap();
        let mut config = Config::builtin();
        config.model.response_schema = schema_path.display().to_string();
        let provider = OpenAiCompatProvider::new(&config.model, "qwen3-coder").unwrap();
        let error = resolve_structured(
            &config,
            &paths,
            &provider,
            crate::provider::Engine::Vllm,
            false,
            &mut Vec::new(),
        )
        .await
        .expect_err("oneOf must be rejected");
        assert!(error.to_string().contains("oneOf"), "{error}");

        std::fs::write(
            &schema_path,
            r#"{"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"]}"#,
        )
        .unwrap();
        let mut warnings = Vec::new();
        let structured = resolve_structured(
            &config,
            &paths,
            &provider,
            crate::provider::Engine::Mlx,
            false,
            &mut warnings,
        )
        .await
        .expect("mlx fallback")
        .expect("schema");
        assert_eq!(structured.mode, crate::provider::StructuredMode::Repair);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("no grammar backend")),
            "{warnings:?}"
        );
    }

    #[test]
    fn native_probe_does_not_advertise_text_calls() {
        let config = Config::builtin();
        let registry = ToolRegistry::builtin();
        let tools = registry.select(config.profile(), &[]).unwrap();
        let native = tool_probe(probe::ToolProbeOutcome::NativeOk, "native");
        assert!(
            repair_protocol(Some(&native), &tools, true).is_none(),
            "a native probe must not push the model to text calls"
        );
        assert!(
            repair_protocol(None, &tools, true).is_none(),
            "without probe evidence the protocol would claim native calls fail"
        );
    }

    #[test]
    fn rejected_probe_adds_argument_guidance_when_schemas_are_dropped() {
        let config = Config::builtin();
        let registry = ToolRegistry::builtin();
        let tools = registry.select(config.profile(), &[]).unwrap();
        let rejected = tool_probe(probe::ToolProbeOutcome::Rejected400, "repair");

        let text = repair_protocol(Some(&rejected), &tools, false).unwrap();
        assert!(text.contains("does not return structured tool calls"));
        assert!(text.contains("## Tool arguments"));
        assert!(text.contains("`read`"));
        assert!(
            text.contains("\"required\":[\"path\"]"),
            "read's required keys must survive when tools[] is not sent"
        );

        let with_schemas = repair_protocol(Some(&rejected), &tools, true).unwrap();
        assert!(
            !with_schemas.contains("## Tool arguments"),
            "the request already carries the schemas; do not repeat them"
        );
    }

    #[test]
    fn a_resumed_session_with_a_foreign_cwd_is_reported() {
        let foreign = if cfg!(windows) {
            "/home/me/repo"
        } else {
            r"C:\Users\me\repo"
        };
        let local = if cfg!(windows) { r"C:\work" } else { "/work" };
        let warning = foreign_cwd_warning(foreign, std::path::Path::new(local))
            .expect("a foreign cwd needs a warning");
        assert!(warning.contains(foreign), "{warning}");
        assert!(warning.contains(local), "{warning}");
        assert!(foreign_cwd_warning(local, std::path::Path::new(local)).is_none());
        assert!(foreign_cwd_warning("", std::path::Path::new(local)).is_none());
    }

    #[test]
    fn loopback_endpoints_are_local_in_every_spelling() {
        for local in [
            "http://localhost:8080/v1",
            "http://127.0.0.1:11434",
            "http://127.1.2.3",
            "http://[::1]:8080/v1",
            "http://[::1]",
        ] {
            assert!(is_local_endpoint(local), "{local}");
        }
        for remote in ["https://api.example.com/v1", "http://[2001:db8::1]:8080"] {
            assert!(!is_local_endpoint(remote), "{remote}");
        }
    }
}
