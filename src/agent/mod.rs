//! Agent loop: context assembly, model streaming, tool batch execution, gates.

pub mod agents_md;
pub(crate) mod authorize;
pub(crate) mod calls;
pub(crate) mod gates;
pub(crate) mod limits;
pub(crate) mod mentions;
pub mod omni;
pub(crate) mod output;
pub mod prompt;
pub(crate) mod repair;
pub(crate) mod run;
pub(crate) mod suggest;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc::UnboundedSender, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::{Config, ModelProfile};
use crate::context::budget::TokenBudget;
use crate::context::compact::FindingSummary;
use crate::paths::Paths;
use crate::provider::{Provider, ToolSpec, Usage};
use crate::tools::{SessionHandle, Tool, ToolContext, ToolRegistry};

pub use gates::{
    GateTools, SettleDecision, SettleKind, TurnFacts, VerificationStatus, analyze_turn, settle,
};
pub use limits::{RunLimits, RunProgress, StopReason};
pub use run::{TurnOutcome, TurnStatus, run_turn};

/// The selected tools and their cached serialized specs.
#[derive(Clone)]
pub struct ToolSurface {
    pub registry: ToolRegistry,
    pub tools: Vec<Arc<dyn Tool>>,
    pub tool_specs: Vec<ToolSpec>,
    /// Serialized `tools` array, computed once: char/token accounting and the
    /// exact `/tokenize` check reuse it without re-serializing schemas.
    pub tool_specs_json: String,
    /// Fixed token cost of `tool_specs` (exact when `/tokenize` answered).
    pub tool_specs_cost: crate::context::ToolSpecCost,
}

/// The context window in force and what the server reported about it.
pub struct ContextWindow {
    /// Prompt limit observed from a server that silently truncates (0 when
    /// none was seen). Shared across turns; reset when the core is rebuilt.
    pub server_window: Arc<std::sync::atomic::AtomicU32>,
    /// Whether this endpoint's usage reports can be trusted; see
    /// [`run::UsageCheck`].
    pub usage_check: Arc<std::sync::Mutex<run::UsageCheck>>,
    /// Where `budget.context_window` came from.
    pub window_source: WindowSource,
    /// Trained, allocated, per-slot, and effective context values with their
    /// sources, when the endpoint reported them.
    pub window_truth: Option<crate::provider::probe::WindowTruth>,
    /// Warning about the window to show once before the first turn.
    pub window_notice: Option<String>,
    /// Ensures `window_notice` is sent only once per core.
    pub window_notice_sent: std::sync::Once,
    /// Window learned from the server during this core's turns (0 = none),
    /// overriding a guessed `budget.context_window`.
    pub detected_window: Arc<std::sync::atomic::AtomicU32>,
    /// Windows learned per `endpoint|model`, shared across core rebuilds so
    /// switching models back and forth keeps what was detected.
    pub window_cache: Arc<Mutex<std::collections::HashMap<String, u32>>>,
}

/// The model selected for this core and the state that shapes its requests.
#[derive(Clone)]
pub struct Model {
    pub provider: Arc<dyn Provider>,
    pub model_profile: ModelProfile,
    /// Engine fingerprint used for sampler and structured-output wire names.
    pub engine: crate::provider::Engine,
    /// Optional response schema, lowered for `engine` and used to validate the
    /// final answer. `None` when the user did not request structured output.
    pub structured: Option<crate::provider::StructuredRequest>,
    /// Last forced-tool conformance result for this model/build. `None` when
    /// the probe could not run (server down or a deferred start).
    pub tool_probe: Option<crate::provider::probe::ToolProbe>,
    /// Whether the engine answered `/tokenize`, so the rendered prompt can be
    /// measured exactly before sending.
    pub tokenize: bool,
    pub budget: TokenBudget,
    /// Static prompt cost measured at build time: system prompt, tool
    /// schemas, and repository brief. Checked before every turn.
    pub static_prompt: crate::context::StaticPrompt,
}

/// Everything a turn needs. Built between turns so `/model`, `/profile`, and
/// theme changes take effect without restarting the process.
pub struct Core {
    pub config: Config,
    pub paths: Paths,
    pub surface: ToolSurface,
    pub session: SessionHandle,
    pub artifacts: Arc<crate::session::ArtifactStore>,
    /// The handles tool calls share: reads, background jobs, security
    /// findings, the OS sandbox, and vision settings.
    pub services: crate::tools::Services,
    /// Instruction-provenance warnings waiting for approval. Shared across
    /// core rebuilds so `/model` does not clear a gate.
    pub provenance: Arc<Mutex<crate::provenance::ProvenanceState>>,
    pub model: Model,
    pub limits: RunLimits,
    pub system_prompt: String,
    /// Repository brief included in `system_prompt`, kept separately so the
    /// static prompt can be re-measured after tokenizer calibration.
    pub repo_brief: String,
    pub cancel: CancellationToken,
    pub tool_timeout: Duration,
    pub path_jail: bool,
    pub window: ContextWindow,
    /// Endpoint bring-up (`model.start_command`) still running in the
    /// background. Turns wait for it so the first request does not race the
    /// server. `None` when nothing was started or it finished before launch.
    pub startup: Option<StartupGate>,
    /// MCP server connections, shared across core rebuilds.
    pub mcp: Arc<crate::mcp::McpManager>,
    /// Optional frontend approval gate for tool calls (ACP). It runs after
    /// the harness gates and can only deny.
    pub approver: Option<Arc<dyn crate::tools::ToolApprover>>,
    /// Frontend hunk reviewer for file mutations. `None` means no interactive
    /// surface (headless, ACP): review auto-accepts, which matches the
    /// pre-review behavior. The TUI installs itself after the core is built.
    pub reviewer: std::sync::RwLock<Option<Arc<dyn crate::tools::hunk::HunkReviewer>>>,
    /// Permission mode, rules, and session approvals, shared across core
    /// rebuilds. Consulted before every dispatch (see [`authorize`]).
    pub permissions: Arc<crate::policy::Permissions>,
    /// Harness gate errors in the current turn, by code (`TODO_PLAN`,
    /// `NO_VERIFY`, `READ_FIRST`, `gate_block`). Reported in the `--json`
    /// `done` event so harness overhead can be measured.
    pub gate_errors: Arc<Mutex<std::collections::BTreeMap<String, u32>>>,
    /// Messages the user sent while a turn runs. The loop delivers them as
    /// user messages after the current tool batch, before the next model
    /// request; a frontend may take back ones not yet delivered.
    pub steering: Arc<Mutex<std::collections::VecDeque<String>>>,
}

/// One-time endpoint bring-up that outlives the launch path. The TUI opens
/// immediately; a turn waits for the gate instead of failing against a server
/// that is still starting.
#[derive(Clone)]
pub struct StartupGate {
    state: watch::Receiver<Option<Result<(), String>>>,
}

impl StartupGate {
    /// Create the gate and the handle its background task finishes with.
    pub fn channel() -> (StartupHandle, Self) {
        let (state, watch) = watch::channel(None);
        (StartupHandle { state }, Self { state: watch })
    }

    /// Whether the background task has not reported yet.
    pub fn pending(&self) -> bool {
        self.state.borrow().is_none()
    }

    /// Wait for the background task. `None` means `cancel` fired first. A
    /// dropped task (panic or shutdown) counts as finished.
    pub async fn ready(&self, cancel: &CancellationToken) -> Option<Result<(), String>> {
        let mut state = self.state.clone();
        let waited = async {
            loop {
                if let Some(result) = state.borrow().clone() {
                    return result;
                }
                if state.changed().await.is_err() {
                    return Ok(());
                }
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => None,
            result = waited => Some(result),
        }
    }
}

/// Sends the outcome of the background bring-up exactly once.
pub struct StartupHandle {
    state: watch::Sender<Option<Result<(), String>>>,
}

impl StartupHandle {
    pub fn finish(self, result: Result<(), String>) {
        let _ = self.state.send(Some(result));
    }
}

/// Origin of the context window, shown in the UI so a fallback guess is never
/// mistaken for a measured value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowSource {
    /// `context_window` in the config or the active model profile.
    Configured,
    /// Detected from the endpoint for the selected model.
    Probed(crate::provider::probe::WindowProbe),
    /// Nothing configured or detected: `DEFAULT_CONTEXT_WINDOW`.
    Default,
}

impl WindowSource {
    pub fn label(self) -> &'static str {
        match self {
            WindowSource::Configured => "configured",
            WindowSource::Probed(probe) => probe.label(),
            WindowSource::Default => "default (not detected)",
        }
    }

    /// False when the value is a guess (default or a trained maximum).
    pub fn is_reliable(self) -> bool {
        !matches!(
            self,
            WindowSource::Default
                | WindowSource::Probed(crate::provider::probe::WindowProbe::OllamaTrained)
        )
    }
}

impl ContextWindow {
    /// The window in force and where it came from, including a window
    /// detected from the server after this core was built. `configured` is
    /// `budget.context_window`.
    pub fn effective(&self, configured: u32) -> (u32, WindowSource) {
        let detected = self
            .detected_window
            .load(std::sync::atomic::Ordering::Relaxed);
        if detected > 0 {
            (
                detected,
                WindowSource::Probed(crate::provider::probe::WindowProbe::Served),
            )
        } else {
            (configured, self.window_source)
        }
    }

    /// Key for [`ContextWindow::window_cache`].
    pub fn window_key(endpoint: &str, model: &str) -> String {
        format!(
            "{}|{}",
            crate::provider::endpoint_urls(endpoint).api,
            model.trim()
        )
    }

    /// Record a window learned from the server under `key`.
    pub fn remember(&self, window: u32, key: String) {
        self.detected_window
            .store(window, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut cache) = self.window_cache.lock() {
            cache.insert(key, window);
        }
    }
}

impl Core {
    /// A new immutable native-transport configuration snapshot, for use
    /// between turns when some background holder still owns the old core.
    /// Changing Omni options does not change ordinary prompts, tools, model,
    /// MCP or server metadata. Retain their exact state and all shared
    /// session/authorization handles instead of constructing a new provider.
    pub(crate) fn with_omni_config(&self, omni: crate::config::OmniConfig) -> Self {
        let mut config = self.config.clone();
        config.omni = omni;
        // No turn may be active when changing Omni settings. Preserve even
        // the already-emitted one-shot context notice in this idle snapshot.
        let window_notice_sent = std::sync::Once::new();
        if self.window.window_notice_sent.is_completed() {
            window_notice_sent.call_once(|| {});
        }
        Self {
            config,
            paths: self.paths.clone(),
            surface: self.surface.clone(),
            session: self.session.clone(),
            artifacts: self.artifacts.clone(),
            services: self.services.clone(),
            provenance: self.provenance.clone(),
            model: self.model.clone(),
            limits: self.limits.clone(),
            system_prompt: self.system_prompt.clone(),
            repo_brief: self.repo_brief.clone(),
            cancel: self.cancel.clone(),
            tool_timeout: self.tool_timeout,
            path_jail: self.path_jail,
            window: ContextWindow {
                server_window: self.window.server_window.clone(),
                usage_check: self.window.usage_check.clone(),
                window_source: self.window.window_source,
                window_truth: self.window.window_truth.clone(),
                window_notice: self.window.window_notice.clone(),
                window_notice_sent,
                detected_window: self.window.detected_window.clone(),
                window_cache: self.window.window_cache.clone(),
            },
            startup: self.startup.clone(),
            mcp: self.mcp.clone(),
            approver: self.approver.clone(),
            reviewer: std::sync::RwLock::new(self.reviewer()),
            permissions: self.permissions.clone(),
            gate_errors: self.gate_errors.clone(),
            steering: self.steering.clone(),
        }
    }

    /// Queue a message for the running turn (see [`Core::steering`]).
    pub fn steer(&self, text: String) {
        if let Ok(mut queue) = self.steering.lock() {
            queue.push_back(text);
        }
    }

    /// Take every queued message, oldest first.
    pub fn take_steering(&self) -> Vec<String> {
        self.steering
            .lock()
            .map(|mut queue| queue.drain(..).collect())
            .unwrap_or_default()
    }

    /// Messages queued and not yet delivered, oldest first.
    pub fn queued_steering(&self) -> Vec<String> {
        self.steering
            .lock()
            .map(|queue| queue.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Take back the newest undelivered message, for editing.
    pub fn unqueue_last(&self) -> Option<String> {
        self.steering.lock().ok()?.pop_back()
    }

    /// A model is selected. The harness can start without one; `/login` sets it.
    pub fn logged_in(&self) -> bool {
        !self.model.provider.model().trim().is_empty()
    }

    /// Effective tool mode for the header: the conformance probe wins over
    /// the configured profile; `auto` without a probe is not advertised.
    pub fn tool_mode_label(&self) -> Option<String> {
        if let Some(probe) = &self.model.tool_probe {
            return Some(format!("tools:{}", probe.mode));
        }
        match self.model.model_profile.tool_mode {
            crate::config::ToolMode::Native => Some("tools:native".into()),
            crate::config::ToolMode::Repair => Some("tools:repair".into()),
            crate::config::ToolMode::Auto => None,
        }
    }

    /// The window in force and where it came from, including a window
    /// detected from the server after this core was built.
    pub fn effective_window(&self) -> (u32, WindowSource) {
        self.window.effective(self.model.budget.context_window)
    }

    /// Record a window learned from the server for the current model.
    pub fn remember_window(&self, window: u32) {
        self.window.remember(
            window,
            ContextWindow::window_key(&self.config.model.endpoint, self.model.provider.model()),
        );
    }

    pub fn tool_context(&self) -> ToolContext {
        self.tool_context_with(self.cancel.clone())
    }

    /// The installed hunk reviewer, if this frontend has one.
    pub fn reviewer(&self) -> Option<Arc<dyn crate::tools::hunk::HunkReviewer>> {
        self.reviewer
            .read()
            .ok()
            .and_then(|guard| guard.as_ref().cloned())
    }

    /// Install the frontend hunk reviewer. Called by the TUI after building
    /// the runtime; the headless paths leave it unset.
    pub fn set_reviewer(&self, reviewer: Arc<dyn crate::tools::hunk::HunkReviewer>) {
        if let Ok(mut guard) = self.reviewer.write() {
            *guard = Some(reviewer);
        }
    }

    /// Tool context bound to a specific turn's cancellation token. Each turn
    /// gets a child of `Core::cancel`, so cancelling one turn does not poison
    /// later turns.
    pub fn tool_context_with(&self, cancel: CancellationToken) -> ToolContext {
        ToolContext {
            cwd: self.paths.cwd.clone(),
            path_jail: self.path_jail,
            paths: self.paths.clone(),
            session: self.session.clone(),
            artifacts: self.artifacts.clone(),
            cancel,
            caps: crate::context::ResultCaps::for_usable_prompt(self.model.budget.usable_prompt())
                .with_overrides(
                    self.config.budgets.result_cap_chars,
                    self.config.budgets.batch_cap_chars,
                ),
            packs: crate::tools::active_packs(&self.surface.tools),
            services: self.services.clone(),
            policy: crate::tools::ToolPolicy {
                trust: self.config.trust,
                review_paths: None,
                verify: self.config.verify.clone(),
                edit_mode: self.model.model_profile.edit_mode,
                format_on_edit: self.config.format.on_edit,
                unrestricted: self.permissions.mode().unrestricted(),
            },
        }
    }

    pub fn findings_summary(&self) -> Option<FindingSummary> {
        let security = self.services.security.lock().ok()?;
        let engagement = security.engagement.as_ref()?;
        let (open, high, other) = engagement.counts();
        Some(FindingSummary { open, high, other })
    }
}

/// UI-facing events for one turn.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    TurnStarted {
        model: String,
        profile: String,
        /// Effective tool mode (`native`/`repair`), when known.
        tool_mode: String,
    },
    State(AgentState),
    TextDelta(String),
    ReasoningDelta(String),
    ToolStarted {
        call_id: String,
        name: String,
        summary: String,
    },
    ToolFinished {
        call_id: String,
        name: String,
        is_error: bool,
        duration_ms: u64,
        preview: String,
        artifact: Option<String>,
    },
    Usage(Usage),
    Context {
        used: u32,
        window: u32,
    },
    /// The real context window was learned from the server mid-session.
    WindowDetected {
        window: u32,
        source: String,
    },
    Compacted {
        summary: String,
        tokens_before: u64,
    },
    /// The provenance tag of a tool result, and any injection warning it
    /// raised. Emitted for every executed tool so `--json` shows the source.
    Provenance {
        call_id: String,
        origin: String,
        warning: Option<String>,
        approval_required: bool,
    },
    Notice(String),
    /// A notice that is also appended to the session as a harness message
    /// (a guard nudge). The wire event is still a plain `notice`; the TUI
    /// uses the distinction only to anchor later notes correctly.
    RecordedNotice(String),
    /// The last lines a running tool printed (UI only; the model gets the
    /// final result).
    ToolProgress {
        call_id: String,
        tail: String,
    },
    /// A message the user queued mid-turn was delivered to the model.
    Steered(String),
    /// The model call failed after streaming part of a reply and is being
    /// sent again: the last `chars` characters of streamed text were
    /// discarded and will not be part of the answer.
    Discard {
        chars: usize,
    },
    /// A reviewed batch is waiting for the frontend's hunk decisions. The
    /// answer goes back through `HunkReviewer::submit`/`cancel` with `id`.
    HunkReview {
        id: u64,
        hunks: Vec<crate::tools::hunk::HunkView>,
    },
    Guard {
        code: String,
        message: String,
    },
    Error {
        code: String,
        message: String,
        recoverable: bool,
    },
    TurnDone(TurnOutcome),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    AssembleContext,
    Compact,
    StreamModel,
    ToolBatch,
    PostTool,
    SettleGates,
    Done,
    Cancelled,
    Error,
}

/// Spawn a turn as a background task. The UI owns session and config mutation;
/// the task only appends session entries.
pub fn spawn_turn(
    core: Arc<Core>,
    user_text: String,
    events: UnboundedSender<AgentEvent>,
    cancel: CancellationToken,
) -> JoinHandle<TurnOutcome> {
    tokio::spawn(async move { run::run_turn(core, user_text, events, cancel).await })
}
