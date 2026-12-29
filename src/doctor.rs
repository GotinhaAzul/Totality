//! `tot doctor`: a stable capability manifest for the configured engine.
//!
//! The manifest is assembled from metadata endpoints only. It never sends a
//! chat completion and never loads a model. Unknown engines fall back to
//! conservative `generic` defaults and list the probes that failed.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::provider::probe::{self, LlamaProps, OllamaModel, ToolProbe, WindowTruth};
use crate::provider::{EndpointUrls, Engine, Provider, SamplerSettings, endpoint_urls};

/// Timeout for one metadata probe. Long enough for a local engine to answer,
/// short enough that an unknown endpoint does not stall `tot doctor`.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// OS, shell, and sandbox facts reported alongside the engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformStatus {
    pub os: String,
    pub arch: String,
    /// Resolved `bash` and its first `--version` line, or why it is missing.
    pub shell: String,
    /// `bubblewrap`/`landlock` selection notes, `appcontainer`, or `off`.
    pub sandbox: String,
}

impl Default for PlatformStatus {
    fn default() -> Self {
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            shell: "unknown".into(),
            sandbox: "unknown".into(),
        }
    }
}

impl PlatformStatus {
    pub fn current() -> Self {
        let shell = match crate::platform::shell::bash() {
            Ok(path) => {
                let version = std::process::Command::new(path)
                    .arg("--version")
                    .stdin(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .output()
                    .ok()
                    .filter(|output| output.status.success())
                    .map(|output| {
                        String::from_utf8_lossy(&output.stdout)
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .trim()
                            .to_string()
                    })
                    .filter(|version| !version.is_empty());
                match version {
                    Some(version) => format!("{} ({version})", path.display()),
                    None => path.display().to_string(),
                }
            }
            Err(error) => error,
        };
        let sandbox = {
            #[cfg(target_os = "linux")]
            {
                "bubblewrap, else landlock".to_string()
            }
            #[cfg(target_os = "windows")]
            {
                "unavailable in this build; --sandbox fails closed".to_string()
            }
            #[cfg(all(not(target_os = "linux"), not(target_os = "windows")))]
            {
                "unavailable on this host; --no-sandbox required".to_string()
            }
        };
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            shell,
            sandbox,
        }
    }
}

/// What the configured engine can do, as reported by its own metadata.
///
/// The JSON shape is stable: fields are always present; unknown optional
/// capabilities are `null`, never omitted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorManifest {
    /// `llama.cpp`, `ollama`, `vllm`, `sglang`, `lmstudio`, `koboldcpp`,
    /// `tabbyapi`, or `generic`.
    pub engine: String,
    pub build: Option<String>,
    pub model: String,
    /// OS, shell, and sandbox backend this binary resolves at runtime.
    #[serde(default)]
    pub platform: PlatformStatus,
    /// Compile-time microphone/speaker support; no device was opened.
    #[serde(default)]
    pub native_audio: bool,
    /// Explicitly configured protocol, not a claim that a live server
    /// negotiated it. Doctor never opens a microphone or a WS session.
    #[serde(default)]
    pub realtime_protocol: Option<String>,
    pub context: WindowTruth,
    /// `native`, `repair`, `none`, or `unknown`.
    pub tool_dialect: String,
    pub tool_parser: Option<String>,
    /// Last forced-tool conformance probe for this model/build. `null` when
    /// the TUI/headless runtime has not run one or `tot doctor` has no cached
    /// result. `tot doctor` itself never sends a chat completion.
    #[serde(default)]
    pub tool_probe: Option<ToolProbe>,
    /// The tool surface a session would start with and why: `pinned`
    /// (`--profile`, `TOT_PROFILE`, `default_profile`, a model profile),
    /// `default`, or `tool probe <outcome>` when the probe evidence chose it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    pub reasoning_field: Option<String>,
    /// `json_schema`, `grammar`, `none`, or `unknown`.
    pub structured_output: String,
    pub cache_mode: Option<String>,
    pub slots: Option<u32>,
    pub tokenizer_route: Option<String>,
    pub embeddings: bool,
    pub rerank: bool,
    /// Metadata probes that answered.
    pub probes_ok: Vec<String>,
    /// Metadata probes that failed or did not identify an engine.
    pub probes_failed: Vec<String>,
    pub warnings: Vec<String>,
    pub fixes: Vec<String>,
    /// The last time the runtime found this endpoint's `usage.prompt_tokens`
    /// wrong (against `/tokenize`, or implausibly small). `tot doctor` sends
    /// no chat completion, so it reports what a session observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_report: Option<String>,
    /// The active profile's `tools` array size in both forms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_schemas: Option<SchemaSizes>,
    /// Whether verify steps are configured for this project, and what the
    /// manifests suggest when they are not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<VerifyStatus>,
    /// The output reservation this model runs with, and why. A thinking model
    /// gets `min(window / 4, 32768)` instead of the 4096 default.
    pub output_tokens: Option<u32>,
    pub output_source: Option<String>,
    /// The policy state of the `git` action `rewrite_history` under the
    /// configured mode and rules: `allowed`, `ask …`, `deny …`, or
    /// `unavailable …` when the profile has no `git` tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_rewrite: Option<String>,
}

/// How the permission policy treats `git` action `rewrite_history`, for
/// `tot doctor`. `has_git` is whether the active profile carries the tool.
pub fn history_rewrite_state(
    permissions: &crate::policy::PermissionsConfig,
    cwd: &Path,
    has_git: bool,
) -> String {
    use crate::policy::{CallFacts, Decision, Policy};
    if !has_git {
        return "unavailable (the active profile has no git tool; bash refuses history rewrites)"
            .into();
    }
    let policy = match Policy::compile(&permissions.rules) {
        Ok(policy) => policy,
        Err(error) => return format!("unknown ({error})"),
    };
    let args = serde_json::json!({"action": "rewrite_history", "paths": ["<path>"]});
    let facts = CallFacts::new("git", false, &args, cwd);
    match policy.decide_explained(permissions.mode, &facts) {
        (Decision::Allow, layer) => format!("allowed ({layer})"),
        (Decision::Ask(_), layer) => format!(
            "ask ({layer}): the TUI prompts; tot serve and other runs that cannot ask deny it unless an allow rule, --skip-ask, or --yolo applies"
        ),
        (Decision::Deny { .. }, layer) => format!("deny ({layer})"),
    }
}

/// Verify configuration as `tot doctor` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyStatus {
    pub configured: usize,
    /// The detected steps are in use for this session (not saved).
    #[serde(default)]
    pub in_use: bool,
    /// Detected candidate steps as `name: command`, when none are configured.
    pub detected: Vec<String>,
    /// Configured steps naming a target or script that no longer exists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale: Vec<String>,
}

/// Serialized tool-schema sizes for `tot doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaSizes {
    pub full_chars: usize,
    pub short_chars: usize,
    /// `full`, `short`, or `auto`.
    pub setting: String,
}

impl DoctorManifest {
    /// Fingerprint the engine and describe its capabilities.
    ///
    /// Probes are tried in this documented order and stop at the first match:
    /// llama.cpp `/props`, Ollama `/api/show`, vLLM `/v1/models` with
    /// `max_model_len` plus `/health`, SGLang `/server_info`, LM Studio
    /// `/api/v1/models`, KoboldCpp `/api/extra/version`, TabbyAPI `/v1/model`,
    /// then `generic`. `/tokenize` is probed last to record whether exact
    /// token counts are available.
    pub async fn probe(provider: &dyn Provider, configured_window: u32) -> Self {
        probe::metadata_cycle(Self::probe_inner(provider, configured_window)).await
    }

    async fn probe_inner(provider: &dyn Provider, configured_window: u32) -> Self {
        let model = provider.model().trim().to_string();
        let urls = endpoint_urls(provider.endpoint());
        let mut detection = Detection::default();
        detect_engine(provider, &model, &urls, &mut detection).await;
        fill_engine_fields(&mut detection, &model);
        let ((), context) = tokio::join!(
            probe_tokenizer(provider, &mut detection),
            probe::probe_context_truth(provider),
        );
        let context = context.unwrap_or_default();
        let (warnings, fixes) = collect_notices(&detection, configured_window, &context);
        let structured_output = Engine::parse(&detection.engine)
            .unwrap_or(Engine::Generic)
            .structured_output()
            .label()
            .to_string();

        Self {
            engine: detection.engine,
            build: detection.build,
            model,
            platform: PlatformStatus::current(),
            native_audio: crate::media::audio::AUDIO_FEATURE_ENABLED,
            realtime_protocol: None,
            context,
            tool_dialect: detection.tool_dialect,
            tool_parser: detection.tool_parser,
            tool_probe: None,
            surface: None,
            reasoning_field: None,
            structured_output,
            cache_mode: detection.cache_mode,
            slots: detection.slots,
            tokenizer_route: detection.tokenizer_route,
            embeddings: detection.embeddings,
            rerank: detection.rerank,
            probes_ok: detection.probes_ok,
            probes_failed: detection.probes_failed,
            warnings,
            fixes,
            usage_report: None,
            tool_schemas: None,
            verify: None,
            output_tokens: None,
            output_source: None,
            history_rewrite: None,
        }
    }
    /// Attach a usage-report mismatch a session recorded for this endpoint.
    pub fn note_usage_mismatch(&mut self, message: String) {
        self.warnings.push(format!("usage report: {message}"));
        self.usage_report = Some(message);
    }

    /// Warn when the active model profile asks for a sampler the engine does
    /// not accept. The harness omits the field; the warning names the exact
    /// field and the action.
    pub fn warn_unsupported_samplers(
        &mut self,
        profile_name: &str,
        engine: Engine,
        settings: &SamplerSettings,
    ) {
        for warning in settings.warnings(engine) {
            self.warnings
                .push(format!("model profile {profile_name:?}: {warning}"));
        }
    }

    /// Stable pretty JSON for `tot doctor --json`.
    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".into())
    }

    /// Human-readable form for `tot doctor`.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("engine: {}\n", self.engine));
        if let Some(build) = &self.build {
            out.push_str(&format!("build: {build}\n"));
        }
        let model = if self.model.is_empty() {
            "(none)"
        } else {
            self.model.as_str()
        };
        out.push_str(&format!("model: {model}\n"));
        out.push_str(&format!(
            "platform: {} {} · shell: {} · sandbox: {}\n",
            self.platform.os, self.platform.arch, self.platform.shell, self.platform.sandbox
        ));
        out.push_str(&format!(
            "native audio: {} (devices not opened)\n",
            if self.native_audio {
                "compiled"
            } else {
                "not compiled; enable omni-audio feature"
            }
        ));
        if let Some(protocol) = &self.realtime_protocol {
            out.push_str(&format!(
                "realtime: {protocol} (configured; not negotiated)\n"
            ));
        }
        out.push_str(&format!(
            "context: trained {} · allocated {} · per slot {} · effective {}\n",
            number(self.context.trained),
            number(self.context.allocated),
            number(self.context.per_slot),
            number(Some(self.context.effective)),
        ));
        if let Some(source) = &self.context.trained_source {
            out.push_str(&format!("  trained from: {source}\n"));
        }
        if let Some(source) = &self.context.allocated_source {
            out.push_str(&format!("  allocated from: {source}\n"));
        }
        if let Some(source) = &self.context.per_slot_source {
            out.push_str(&format!("  per slot from: {source}\n"));
        }
        if let Some(tokens) = self.output_tokens {
            out.push_str(&format!(
                "output: {tokens} tokens ({})\n",
                self.output_source.as_deref().unwrap_or("configured")
            ));
        }
        out.push_str(&format!("tools: {}", self.tool_dialect));
        if let Some(parser) = &self.tool_parser {
            out.push_str(&format!(" (parser: {parser})"));
        }
        out.push('\n');
        if let Some(verify) = &self.verify {
            if verify.configured > 0 {
                out.push_str(&format!(
                    "verify: {} step(s) configured\n",
                    verify.configured
                ));
            } else if verify.detected.is_empty() {
                out.push_str("verify: not configured (nothing detected)\n");
            } else if verify.in_use {
                out.push_str(&format!(
                    "verify: using detected {} (save with `tot verify accept`)\n",
                    verify.detected.join(", ")
                ));
            } else {
                out.push_str(&format!(
                    "verify: not configured; detected {} (save with `tot verify accept`)\n",
                    verify.detected.join(", ")
                ));
            }
            for stale in &verify.stale {
                out.push_str(&format!(
                    "  stale: {stale}; run /init or `tot init` to propose an update\n"
                ));
            }
        }
        if let Some(sizes) = &self.tool_schemas {
            out.push_str(&format!(
                "tool schemas: {} · full {} chars · short {} chars\n",
                sizes.setting, sizes.full_chars, sizes.short_chars
            ));
        }
        if let Some(state) = &self.history_rewrite {
            out.push_str(&format!("git rewrite_history: {state}\n"));
        }
        match &self.tool_probe {
            Some(probe) => out.push_str(&format!(
                "tool probe: {} · mode {} · model {} · checked {}\n",
                probe.outcome.code(),
                probe.mode,
                probe.model,
                probe.checked
            )),
            None => out.push_str("tool probe: not run (no cached conformance result)\n"),
        }
        if let Some(surface) = &self.surface {
            out.push_str(&format!("surface: {surface}\n"));
        }
        out.push_str(&format!(
            "reasoning field: {}\n",
            self.reasoning_field.as_deref().unwrap_or("unknown")
        ));
        out.push_str(&format!("structured output: {}\n", self.structured_output));
        out.push_str(&format!(
            "cache: {}\n",
            self.cache_mode.as_deref().unwrap_or("unknown")
        ));
        out.push_str(&format!("slots: {}\n", number(self.slots)));
        out.push_str(&format!(
            "tokenizer: {}\n",
            self.tokenizer_route
                .as_deref()
                .unwrap_or("unknown (estimated)")
        ));
        out.push_str(&format!("embeddings: {}\n", yes_no(self.embeddings)));
        out.push_str(&format!("rerank: {}\n", yes_no(self.rerank)));
        out.push_str(&format!("probes ok: {}\n", join_or_none(&self.probes_ok)));
        out.push_str(&format!(
            "probes failed: {}\n",
            join_or_none(&self.probes_failed)
        ));
        if self.warnings.is_empty() {
            out.push_str("warnings: none\n");
        } else {
            out.push_str("warnings:\n");
            for warning in &self.warnings {
                out.push_str(&format!("  - {warning}\n"));
            }
        }
        if self.fixes.is_empty() {
            out.push_str("fixes: none\n");
        } else {
            out.push_str("fixes:\n");
            for fix in &self.fixes {
                out.push_str(&format!("  - {fix}\n"));
            }
        }
        out
    }
}

/// Metadata accumulated while identifying the configured engine.
struct Detection {
    engine: String,
    detected: bool,
    props: Option<LlamaProps>,
    ollama: Option<OllamaModel>,
    engine_json: Option<serde_json::Value>,
    build: Option<String>,
    slots: Option<u32>,
    tool_dialect: String,
    tool_parser: Option<String>,
    cache_mode: Option<String>,
    tokenizer_route: Option<String>,
    embeddings: bool,
    rerank: bool,
    probes_ok: Vec<String>,
    probes_failed: Vec<String>,
}

impl Default for Detection {
    fn default() -> Self {
        Self {
            engine: "generic".into(),
            detected: false,
            props: None,
            ollama: None,
            engine_json: None,
            build: None,
            slots: None,
            tool_dialect: "unknown".into(),
            tool_parser: None,
            cache_mode: None,
            tokenizer_route: None,
            embeddings: false,
            rerank: false,
            probes_ok: Vec::new(),
            probes_failed: Vec::new(),
        }
    }
}

impl Detection {
    /// Record that `probe` answered and named `engine`.
    fn found(&mut self, probe: &str, engine: &str) {
        self.probes_ok.push(probe.into());
        self.engine = engine.into();
        self.detected = true;
    }

    fn failed(&mut self, probe: &str) {
        self.probes_failed.push(probe.into());
    }
}

/// Try the metadata endpoints in the documented order, stopping at the first
/// one that identifies the engine.
async fn detect_engine(
    provider: &dyn Provider,
    model: &str,
    urls: &EndpointUrls,
    detection: &mut Detection,
) {
    // 1. llama.cpp answers `/props` with its loaded model and slots.
    probe_llama(provider, detection).await;
    // 2. Ollama's `/api/show` is the only metadata endpoint it always has.
    if !detection.detected {
        probe_ollama(provider, model, detection).await;
    }
    // 3. vLLM: `max_model_len` in the selected model entry, plus `/health`.
    if !detection.detected {
        probe_vllm(provider, model, urls, detection).await;
    }
    // 4. SGLang's `/server_info`.
    if !detection.detected {
        probe_sglang(provider, urls, detection).await;
    }
    // 5. LM Studio's REST model list separates loaded and maximum windows.
    if !detection.detected {
        probe_lmstudio(provider, model, urls, detection).await;
    }
    // 6. KoboldCpp's version endpoint names the engine.
    if !detection.detected {
        probe_koboldcpp(provider, urls, detection).await;
    }
    // 7. TabbyAPI's `/v1/model` carries its parameters.
    if !detection.detected {
        probe_tabbyapi(provider, urls, detection).await;
    }
    // 8. MLX-LM only identifies itself through the models it serves.
    if !detection.detected {
        probe_mlx(provider, urls, detection).await;
    }
}

async fn probe_llama(provider: &dyn Provider, detection: &mut Detection) {
    match probe::llama_props(provider).await {
        Ok(value) => {
            detection.props = Some(value);
            detection.found("llama.cpp /props", "llama.cpp");
        }
        Err(_) => detection.failed("llama.cpp /props"),
    }
}

async fn probe_ollama(provider: &dyn Provider, model: &str, detection: &mut Detection) {
    match probe::ollama_show(provider, model).await {
        Ok(value) => {
            detection.ollama = Some(value);
            detection.found("ollama /api/show", "ollama");
        }
        Err(_) => detection.failed("ollama /api/show"),
    }
}

async fn probe_vllm(
    provider: &dyn Provider,
    model: &str,
    urls: &EndpointUrls,
    detection: &mut Detection,
) {
    let Ok(value) =
        probe::get_json_with_timeout(provider, &format!("{}/models", urls.api), PROBE_TIMEOUT)
            .await
    else {
        detection.failed("vllm /v1/models max_model_len");
        return;
    };
    let has_max_len = selected_entry(&value, model)
        .is_some_and(|entry| positive(&entry["max_model_len"]).is_some());
    if !has_max_len {
        detection.failed("vllm /v1/models max_model_len");
        return;
    }
    if probe::get_ok_with_timeout(provider, &format!("{}/health", urls.root), PROBE_TIMEOUT).await {
        detection
            .probes_ok
            .push("vllm /v1/models max_model_len".into());
        detection.probes_ok.push("vllm /health".into());
        detection.engine = "vllm".into();
        detection.detected = true;
        detection.engine_json = Some(value);
    } else {
        detection.failed("vllm /health");
    }
}

async fn probe_sglang(provider: &dyn Provider, urls: &EndpointUrls, detection: &mut Detection) {
    match probe::get_json_with_timeout(
        provider,
        &format!("{}/server_info", urls.root),
        PROBE_TIMEOUT,
    )
    .await
    {
        Ok(value)
            if value.get("max_context_length").is_some()
                || value.get("context_length").is_some()
                || value.get("version").is_some() =>
        {
            detection.found("sglang /server_info", "sglang");
            detection.engine_json = Some(value);
        }
        _ => detection.failed("sglang /server_info"),
    }
}

async fn probe_lmstudio(
    provider: &dyn Provider,
    model: &str,
    urls: &EndpointUrls,
    detection: &mut Detection,
) {
    match probe::get_json_with_timeout(
        provider,
        &format!("{}/api/v1/models", urls.root),
        PROBE_TIMEOUT,
    )
    .await
    {
        Ok(value) if lmstudio_signature(&value, model) => {
            detection.found("lmstudio /api/v1/models", "lmstudio");
            detection.engine_json = Some(value);
        }
        _ => detection.failed("lmstudio /api/v1/models"),
    }
}

async fn probe_koboldcpp(provider: &dyn Provider, urls: &EndpointUrls, detection: &mut Detection) {
    match probe::get_json_with_timeout(
        provider,
        &format!("{}/api/extra/version", urls.root),
        PROBE_TIMEOUT,
    )
    .await
    {
        Ok(value)
            if value["result"]
                .as_str()
                .is_some_and(|result| result.to_ascii_lowercase().contains("kobold")) =>
        {
            detection.found("koboldcpp /api/extra/version", "koboldcpp");
            detection.engine_json = Some(value);
        }
        _ => detection.failed("koboldcpp /api/extra/version"),
    }
}

async fn probe_tabbyapi(provider: &dyn Provider, urls: &EndpointUrls, detection: &mut Detection) {
    match probe::get_json_with_timeout(provider, &format!("{}/model", urls.api), PROBE_TIMEOUT)
        .await
    {
        Ok(value) if value["parameters"].is_object() => {
            detection.found("tabbyapi /v1/model", "tabbyapi");
            detection.engine_json = Some(value);
        }
        _ => detection.failed("tabbyapi /v1/model"),
    }
}

async fn probe_mlx(provider: &dyn Provider, urls: &EndpointUrls, detection: &mut Detection) {
    match probe::get_json_with_timeout(provider, &format!("{}/models", urls.api), PROBE_TIMEOUT)
        .await
    {
        Ok(value) if crate::provider::engine::entries_name_mlx(Some(&value)) => {
            detection.found("mlx /v1/models", "mlx");
            detection.engine_json = Some(value);
        }
        _ => detection.failed("mlx /v1/models"),
    }
}

/// Fill engine-specific fields from what the engine actually reported.
fn fill_engine_fields(detection: &mut Detection, model: &str) {
    match detection.engine.as_str() {
        "llama.cpp" => {
            if let Some(props) = &detection.props {
                detection.build = props.build_info.clone();
                detection.slots = props.slots;
                if props
                    .chat_template
                    .as_deref()
                    .is_some_and(probe::template_supports_tools)
                {
                    detection.tool_dialect = "native".into();
                }
            }
        }
        "ollama" => {
            if let Some(info) = &detection.ollama {
                if info
                    .capabilities
                    .iter()
                    .any(|capability| capability == "tools")
                {
                    detection.tool_dialect = "native".into();
                } else if !info.capabilities.is_empty() {
                    detection.tool_dialect = "none".into();
                }
            }
        }
        "sglang" => {
            if let Some(value) = &detection.engine_json {
                detection.build = value["version"].as_str().map(str::to_string);
                detection.embeddings = value["is_embedding"].as_bool().unwrap_or(false);
                detection.rerank = value["model_type"]
                    .as_str()
                    .is_some_and(|kind| kind.to_ascii_lowercase().contains("rerank"))
                    || value["is_generation"].as_bool() == Some(false);
            }
        }
        "lmstudio" => {
            if let Some(entry) = detection
                .engine_json
                .as_ref()
                .and_then(|value| selected_entry(value, model))
            {
                detection.embeddings = entry["type"]
                    .as_str()
                    .is_some_and(|kind| kind.to_ascii_lowercase().contains("embed"));
            }
        }
        "koboldcpp" => {
            if let Some(value) = &detection.engine_json {
                detection.build = value["version"].as_str().map(str::to_string);
                detection.cache_mode = value["cache_mode"].as_str().map(str::to_string);
            }
        }
        "tabbyapi" => {
            if let Some(value) = &detection.engine_json {
                detection.cache_mode = value["parameters"]["cache_mode"]
                    .as_str()
                    .map(str::to_string);
                detection.tool_parser = value["parameters"]["tool_format"]
                    .as_str()
                    .map(str::to_string);
            }
        }
        _ => {}
    }
    if detection.tool_parser.is_none()
        && let Some(value) = &detection.engine_json
    {
        detection.tool_parser = value["tool_call_parser"]
            .as_str()
            .or_else(|| value["parameters"]["tool_call_parser"].as_str())
            .map(str::to_string);
    }
}

/// Metadata only: `/tokenize` proves exact token counts without generating
/// anything.
async fn probe_tokenizer(provider: &dyn Provider, detection: &mut Detection) {
    if probe::token_count(provider, "hello").await.is_some() {
        detection.probes_ok.push("POST /tokenize".into());
        detection.tokenizer_route = Some("/tokenize".to_string());
    } else {
        detection.probes_failed.push("POST /tokenize".into());
    }
}

/// Context warnings, engine fix-up commands, and the conservative fallbacks
/// for an unrecognized engine or unconfirmed tool calling.
fn collect_notices(
    detection: &Detection,
    configured_window: u32,
    context: &WindowTruth,
) -> (Vec<String>, Vec<String>) {
    let (mut warnings, mut fixes) = context_notices(&detection.engine, configured_window, context);
    fixes.extend(engine_fixes(
        &detection.engine,
        suggested_window(configured_window, context),
    ));
    if detection.tool_dialect == "unknown" {
        warnings.push(
            "tool-calling support could not be confirmed from server metadata; see fixes for the engine's native tool flag"
                .into(),
        );
    }
    if !detection.detected {
        warnings.push(
            "engine not recognized: only the OpenAI-compatible API is assumed and capability fields are conservative"
                .into(),
        );
    }
    (warnings, fixes)
}

/// Context warnings and the clamp fix for a configured window. Pure so the
/// wording and the named flag are testable without a server.
fn context_notices(
    engine: &str,
    configured_window: u32,
    context: &WindowTruth,
) -> (Vec<String>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut fixes = Vec::new();
    if context.effective == 0 {
        if configured_window > 0 {
            warnings.push(format!(
                "the server did not report a context window; the harness will use the configured {configured_window} and may be clamped"
            ));
        } else {
            warnings.push(
                "the server did not report a context window; set [model] context_window or a model profile"
                    .into(),
            );
        }
    } else if configured_window > 0 && configured_window != context.effective {
        if configured_window > context.effective {
            warnings.push(format!(
                "configured context_window {configured_window} exceeds the server's effective window {}; prompts will be clamped to the server limit",
                context.effective
            ));
            fixes.push(clamp_fix(engine, configured_window));
        } else {
            warnings.push(format!(
                "configured context_window {configured_window} is smaller than the server's effective window {}; the harness will under-use the server",
                context.effective
            ));
            fixes.push(format!(
                "raise the configured context_window to {} (the server has it allocated)",
                context.effective
            ));
        }
    }
    if context.allocated_source.as_deref() == Some("ollama default") {
        warnings.push(
            "Ollama is serving its default 4096-token context; long prompts are truncated from the front"
                .into(),
        );
    }
    (warnings, fixes)
}

/// The window to name in engine fix-up commands: what the profile asks for,
/// never smaller than what the server already has.
fn suggested_window(configured_window: u32, context: &WindowTruth) -> u32 {
    let suggested = if context.allocated_source.as_deref() == Some("ollama default") {
        configured_window.max(32_768)
    } else {
        configured_window.max(context.effective)
    };
    if suggested == 0 { 32_768 } else { suggested }
}

/// The exact server flag that raises the limit, for the mismatch fix line.
fn clamp_fix(engine: &str, configured_window: u32) -> String {
    match engine {
        "llama.cpp" => format!(
            "llama.cpp --ctx-size {configured_window} (or raise the profile's context_window to the server limit)"
        ),
        "ollama" => format!("OLLAMA_CONTEXT_LENGTH={configured_window} ollama serve"),
        "vllm" => format!("vllm --max-model-len {configured_window}"),
        "sglang" => format!("sglang --context-length {configured_window}"),
        "lmstudio" => {
            format!("LM Studio: set the loaded model's Context Length to {configured_window}")
        }
        "koboldcpp" => format!("koboldcpp --contextsize {configured_window}"),
        "tabbyapi" => format!("tabbyapi max_seq_len: {configured_window} in config.yml"),
        _ => format!("raise the server context limit to {configured_window} tokens"),
    }
}

/// Engine-specific commands worth printing even without a mismatch.
fn engine_fixes(engine: &str, window: u32) -> Vec<String> {
    match engine {
        "llama.cpp" => vec![format!(
            "llama.cpp: llama-server -m <model> --jinja --ctx-size {window} --port 8080"
        )],
        "ollama" => vec![
            format!("ollama: OLLAMA_CONTEXT_LENGTH={window} ollama serve"),
            format!("ollama: or add `PARAMETER num_ctx {window}` to a Modelfile"),
        ],
        "vllm" => vec![format!(
            "vllm: vllm serve <model> --max-model-len {window} --enable-auto-tool-choice --tool-call-parser <name>"
        )],
        "sglang" => vec![format!(
            "sglang: python -m sglang.launch_server --context-length {window} --tool-call-parser <name>"
        )],
        "lmstudio" => vec![format!(
            "lmstudio: set the loaded model's Context Length to {window} in the server UI"
        )],
        "koboldcpp" => vec![format!("koboldcpp: --contextsize {window}")],
        "tabbyapi" => vec![format!(
            "tabbyapi: set `max_seq_len: {window}` in config.yml"
        )],
        _ => vec![format!(
            "generic: raise the server's context limit to {window} tokens"
        )],
    }
}

fn selected_entry<'a>(value: &'a serde_json::Value, model: &str) -> Option<&'a serde_json::Value> {
    let items = model_entries(value);
    items
        .iter()
        .find(|item| item["id"].as_str() == Some(model))
        .or_else(|| items.first())
}

fn model_entries(value: &serde_json::Value) -> &[serde_json::Value] {
    value["data"]
        .as_array()
        .or_else(|| value["models"].as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn lmstudio_signature(value: &serde_json::Value, model: &str) -> bool {
    selected_entry(value, model).is_some_and(|entry| {
        positive(&entry["loaded_context_length"]).is_some()
            || positive(&entry["max_context_length"]).is_some()
    })
}

fn positive(value: &serde_json::Value) -> Option<u32> {
    value
        .as_u64()
        .filter(|n| *n > 0)
        .map(|n| n.min(u32::MAX as u64) as u32)
}

fn number(value: Option<u32>) -> String {
    match value {
        Some(value) if value > 0 => value.to_string(),
        _ => "unknown".into(),
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn join_or_none(values: &[String]) -> String {
    if values.is_empty() {
        "(none)".into()
    } else {
        values.join(", ")
    }
}

/// File the runtime writes when an endpoint's usage report proves wrong.
pub const USAGE_MISMATCH_CACHE: &str = "usage-mismatch-cache.json";

/// Record that the endpoint at `key` reported unreliable prompt tokens.
pub fn store_usage_mismatch(
    path: &std::path::Path,
    key: &str,
    message: &str,
) -> std::io::Result<()> {
    let mut cache: std::collections::BTreeMap<String, String> = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    cache.insert(key.to_string(), message.to_string());
    crate::json_store::write_json(path, &cache)
}

/// The recorded mismatch for `key`, if any.
pub fn load_usage_mismatch(path: &std::path::Path, key: &str) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let cache: std::collections::BTreeMap<String, String> = serde_json::from_slice(&bytes).ok()?;
    cache.get(key).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio_util::sync::CancellationToken;

    use crate::provider::{ChatRequest, StreamItem};

    fn sample_context() -> WindowTruth {
        WindowTruth {
            trained: Some(131_072),
            allocated: Some(8192),
            per_slot: Some(4096),
            effective: 4096,
            trained_source: Some("/v1/models meta.n_ctx_train".into()),
            allocated_source: Some("llama.cpp /props n_ctx × slots".into()),
            per_slot_source: Some("llama.cpp /props n_ctx (per slot)".into()),
        }
    }

    fn sample_manifest() -> DoctorManifest {
        DoctorManifest {
            engine: "llama.cpp".into(),
            build: Some("b6040".into()),
            model: "qwen3".into(),
            platform: PlatformStatus::current(),
            native_audio: false,
            realtime_protocol: None,
            context: sample_context(),
            tool_dialect: "native".into(),
            tool_parser: None,
            tool_probe: None,
            surface: None,
            reasoning_field: None,
            structured_output: "unknown".into(),
            cache_mode: None,
            slots: Some(2),
            tokenizer_route: Some("/tokenize".into()),
            embeddings: false,
            rerank: false,
            probes_ok: vec!["llama.cpp /props".into(), "POST /tokenize".into()],
            probes_failed: vec![],
            warnings: vec![],
            fixes: vec![
                "llama.cpp: llama-server -m <model> --jinja --ctx-size 65536 --port 8080".into(),
            ],
            usage_report: None,
            tool_schemas: None,
            verify: None,
            output_tokens: None,
            output_source: None,
            history_rewrite: None,
        }
    }

    #[test]
    fn a_recorded_usage_mismatch_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(USAGE_MISMATCH_CACHE);
        assert!(load_usage_mismatch(&path, "key").is_none());
        store_usage_mismatch(&path, "key", "reported 10, tokenizer counts 6000").unwrap();
        let message = load_usage_mismatch(&path, "key").expect("stored");
        assert!(load_usage_mismatch(&path, "other").is_none());
        let mut manifest = sample_manifest();
        manifest.note_usage_mismatch(message);
        assert!(
            manifest
                .to_text()
                .contains("usage report: reported 10, tokenizer counts 6000"),
            "{}",
            manifest.to_text()
        );
        assert!(manifest.to_json_pretty().contains("\"usage_report\""));
        manifest.verify = Some(VerifyStatus {
            configured: 0,
            in_use: false,
            detected: vec!["check: cargo check --all-targets".into()],
            stale: Vec::new(),
        });
        assert!(
            manifest
                .to_text()
                .contains("verify: not configured; detected check: cargo check --all-targets")
        );
        manifest.tool_schemas = Some(SchemaSizes {
            full_chars: 13_040,
            short_chars: 7_643,
            setting: "auto".into(),
        });
        assert!(
            manifest
                .to_text()
                .contains("tool schemas: auto · full 13040 chars · short 7643 chars")
        );
    }

    #[test]
    fn text_manifest_prints_the_effective_output_cap() {
        let mut manifest = sample_manifest();
        manifest.output_tokens = Some(32_768);
        manifest.output_source = Some("raised for a thinking model".into());
        let text = manifest.to_text();
        assert!(
            text.contains("output: 32768 tokens (raised for a thinking model)"),
            "{text}"
        );
        assert_eq!(text.matches("output: 32768").count(), 1, "{text}");
    }

    #[test]
    fn text_manifest_surfaces_the_tool_probe() {
        let mut manifest = sample_manifest();
        assert!(manifest.to_text().contains("tool probe: not run"));
        manifest.tool_probe = Some(ToolProbe {
            outcome: probe::ToolProbeOutcome::ProseFallback,
            model: "qwen3".into(),
            build: Some("b6040".into()),
            mode: "repair".into(),
            message: "the model answered in prose".into(),
            checked: "2026-01-01T00:00:00Z".into(),
        });
        let text = manifest.to_text();
        assert!(
            text.contains("tool probe: prose_fallback · mode repair"),
            "{text}"
        );
    }

    #[test]
    fn json_manifest_has_every_documented_field() {
        let value: serde_json::Value =
            serde_json::from_str(&sample_manifest().to_json_pretty()).unwrap();
        for key in [
            "engine",
            "build",
            "model",
            "context",
            "tool_dialect",
            "tool_parser",
            "tool_probe",
            "reasoning_field",
            "structured_output",
            "output_tokens",
            "output_source",
            "cache_mode",
            "slots",
            "tokenizer_route",
            "embeddings",
            "rerank",
            "probes_ok",
            "probes_failed",
            "warnings",
            "fixes",
        ] {
            assert!(value.get(key).is_some(), "missing {key}");
        }
        assert_eq!(value["context"]["trained"], 131_072);
        assert_eq!(value["context"]["effective"], 4096);
        assert_eq!(
            value["context"]["per_slot_source"],
            "llama.cpp /props n_ctx (per slot)"
        );
        assert_eq!(value["tool_dialect"], "native");
    }

    #[test]
    fn text_manifest_warns_about_samplers_the_engine_rejects() {
        use crate::config::{ModelConfig, ModelProfile};

        let mut manifest = sample_manifest();
        manifest.engine = "ollama".into();
        let profile = ModelProfile {
            min_p: Some(0.05),
            repeat_penalty: Some(1.05),
            dry_multiplier: Some(0.8),
            ..ModelProfile::default()
        };
        let settings = SamplerSettings::resolve(&ModelConfig::default(), &profile);
        manifest.warn_unsupported_samplers("qwen-coding", Engine::Ollama, &settings);
        let text = manifest.to_text();
        assert!(text.contains("model profile \"qwen-coding\""), "{text}");
        assert!(text.contains("min_p"), "{text}");
        assert!(text.contains("dry_multiplier"), "{text}");
        assert!(
            !manifest
                .warnings
                .iter()
                .any(|warning| warning.contains("sets repeat_penalty"))
        );
    }

    #[test]
    fn text_manifest_shows_the_effective_window_and_fixes() {
        let text = sample_manifest().to_text();
        assert!(text.contains("engine: llama.cpp"));
        assert!(text.contains("effective 4096"));
        assert!(text.contains("per slot from: llama.cpp /props n_ctx (per slot)"));
        assert!(text.contains("fixes:"));
        assert!(text.contains("--jinja --ctx-size 65536"));
    }

    #[test]
    fn mismatch_warns_about_clamping_and_names_the_flag() {
        let (warnings, fixes) = context_notices("llama.cpp", 65_536, &sample_context());
        assert!(warnings.iter().any(|warning| warning.contains("clamped")));
        assert!(fixes.iter().any(|fix| fix.contains("--ctx-size 65536")));

        let (warnings, fixes) = context_notices("ollama", 32_768, &sample_context());
        assert!(warnings.iter().any(|warning| warning.contains("clamped")));
        assert!(
            fixes
                .iter()
                .any(|fix| fix.contains("OLLAMA_CONTEXT_LENGTH=32768"))
        );
    }

    #[test]
    fn matching_window_does_not_warn() {
        let (warnings, fixes) = context_notices("llama.cpp", 4096, &sample_context());
        assert!(warnings.is_empty());
        assert!(fixes.is_empty());
    }

    #[test]
    fn ollama_default_is_called_out() {
        let context = WindowTruth {
            trained: Some(131_072),
            allocated: Some(4096),
            per_slot: None,
            effective: 4096,
            trained_source: Some("ollama /api/show model_info".into()),
            allocated_source: Some("ollama default".into()),
            per_slot_source: None,
        };
        let (warnings, _) = context_notices("ollama", 32_768, &context);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("default 4096"))
        );
        assert_eq!(suggested_window(0, &context), 32_768);
    }

    struct NoProbe;

    #[async_trait]
    impl Provider for NoProbe {
        async fn chat_stream(
            &self,
            _req: ChatRequest,
            _tx: UnboundedSender<StreamItem>,
            _cancel: CancellationToken,
        ) {
        }

        fn endpoint(&self) -> &str {
            "http://127.0.0.1:9"
        }

        fn model(&self) -> &str {
            "test-model"
        }
    }

    #[tokio::test]
    async fn unknown_engine_falls_back_to_generic_with_failed_probes() {
        let manifest = DoctorManifest::probe(&NoProbe, 8192).await;
        assert_eq!(manifest.engine, "generic");
        assert_eq!(manifest.context.effective, 0);
        assert!(
            manifest
                .probes_failed
                .iter()
                .any(|probe| probe == "llama.cpp /props")
        );
        assert!(
            manifest
                .probes_failed
                .iter()
                .any(|probe| probe == "tabbyapi /v1/model")
        );
        assert!(
            manifest
                .warnings
                .iter()
                .any(|warning| warning.contains("engine not recognized"))
        );
        assert!(
            manifest
                .warnings
                .iter()
                .any(|warning| warning.contains("configured 8192"))
        );
    }

    #[tokio::test]
    async fn metadata_is_reused_only_during_one_doctor_cycle() {
        use axum::{extract::State, response::IntoResponse};
        use std::sync::{Arc, Mutex};

        let counts = Arc::new(Mutex::new(std::collections::BTreeMap::new()));
        let app = axum::Router::new()
            .fallback(
                |State(counts): State<Arc<Mutex<std::collections::BTreeMap<String, usize>>>>,
                 method: axum::http::Method,
                 uri: axum::http::Uri| async move {
                    let mut counts = counts.lock().unwrap();
                    *counts
                        .entry(format!("{} {}", method, uri.path()))
                        .or_default() += 1;
                    if uri.path() == "/v1/models" {
                        axum::Json(serde_json::json!({"data": [{"id": "fixture"}]})).into_response()
                    } else {
                        axum::http::StatusCode::NOT_FOUND.into_response()
                    }
                },
            )
            .with_state(counts.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let config = crate::config::ModelConfig {
            endpoint: format!("http://{address}"),
            ..Default::default()
        };
        let provider = crate::provider::OpenAiCompatProvider::new(&config, "fixture").unwrap();
        for cycle in 1..=2 {
            let manifest = DoctorManifest::probe(&provider, 8192).await;
            assert_eq!(manifest.engine, "generic");
            let counts = counts.lock().unwrap();
            for endpoint in [
                "GET /v1/models",
                "GET /props",
                "POST /api/show",
                "GET /server_info",
            ] {
                assert_eq!(counts.get(endpoint), Some(&cycle), "{counts:?}");
            }
        }
    }

    #[tokio::test]
    async fn mlx_manifest_reports_no_grammar_backend() {
        use axum::routing::get;

        let app = axum::Router::new().route(
            "/v1/models",
            get(|| async {
                axum::Json(serde_json::json!({
                    "object": "list",
                    "data": [{
                        "id": "mlx-community/Qwen3-8B-4bit",
                        "object": "model",
                        "owned_by": "mlx"
                    }]
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let config = crate::config::ModelConfig {
            endpoint: format!("http://{address}"),
            ..Default::default()
        };
        let provider =
            crate::provider::OpenAiCompatProvider::new(&config, "mlx-community/Qwen3-8B-4bit")
                .unwrap();
        let manifest = DoctorManifest::probe(&provider, 8192).await;
        assert_eq!(manifest.engine, "mlx");
        assert_eq!(manifest.structured_output, "none");
    }

    #[tokio::test]
    async fn ollama_manifest_reports_capabilities_and_mismatch() {
        use axum::routing::{get, post};

        let app = axum::Router::new()
            .route(
                "/api/show",
                post(|| async {
                    axum::Json(serde_json::json!({
                        "parameters": "num_ctx 8192",
                        "model_info": {"qwen3.context_length": 131072},
                        "capabilities": ["completion", "tools"],
                        "details": {"family": "qwen3"}
                    }))
                }),
            )
            .route(
                "/api/ps",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "models": [{"name": "qwen3", "context_length": 8192}]
                    }))
                }),
            )
            .route(
                "/v1/models",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "object": "list",
                        "data": [{"id": "qwen3", "object": "model", "owned_by": "ollama"}]
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let config = crate::config::ModelConfig {
            endpoint: format!("http://{address}"),
            ..Default::default()
        };
        let provider = crate::provider::OpenAiCompatProvider::new(&config, "qwen3").unwrap();
        let manifest = DoctorManifest::probe(&provider, 32_768).await;

        assert_eq!(manifest.engine, "ollama");
        assert_eq!(manifest.tool_dialect, "native");
        assert_eq!(manifest.structured_output, "json_schema");
        assert_eq!(manifest.context.trained, Some(131_072));
        assert_eq!(manifest.context.allocated, Some(8192));
        assert_eq!(manifest.context.effective, 8192);
        assert!(
            manifest
                .probes_ok
                .iter()
                .any(|probe| probe == "ollama /api/show")
        );
        assert!(
            manifest
                .warnings
                .iter()
                .any(|warning| warning.contains("clamped"))
        );
        assert!(
            manifest
                .fixes
                .iter()
                .any(|fix| fix.contains("OLLAMA_CONTEXT_LENGTH=32768"))
        );
    }
}
