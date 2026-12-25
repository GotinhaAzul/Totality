//! OpenAI-compatible streaming client.

use std::borrow::Cow;
use std::time::Duration;
use tokio::time::Instant;

use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::config::ModelConfig;

use super::sse::{SseFrame, SseParser};
use super::types::{
    ChatMessage, ChatRequest, ErrorClass, ProviderError, StreamEvent, StreamItem, Usage,
};
use super::{EndpointUrls, Engine, Provider, endpoint_urls, probe};

#[derive(Debug, Clone)]
struct Timeouts {
    total: Duration,
    first_token: Duration,
    cold_start: Duration,
    idle: Duration,
}

pub struct OpenAiCompatProvider {
    client: reqwest::Client,
    base_url: String,
    urls: EndpointUrls,
    api_key: String,
    model: String,
    wire_prefix: Option<std::sync::Mutex<WirePrefix>>,
    timeouts: Timeouts,
    /// Last measured microseconds per uncached prompt token; no prompt data is retained.
    prefill_us: std::sync::atomic::AtomicU64,
}

impl OpenAiCompatProvider {
    pub fn new(config: &ModelConfig, model: impl Into<String>) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout())
            .build()?;
        Ok(Self {
            client,
            base_url: config.endpoint.trim().trim_end_matches('/').to_string(),
            urls: endpoint_urls(&config.endpoint),
            api_key: config.api_key.clone(),
            model: model.into(),
            wire_prefix: (crate::paths::env_var("TRACE_PROMPT_PREFIX").as_deref() == Ok("1"))
                .then(Default::default),
            prefill_us: std::sync::atomic::AtomicU64::new(0),
            timeouts: Timeouts {
                total: config.total_timeout(),
                first_token: config.first_token_timeout(),
                cold_start: Duration::from_secs(config.cold_start_timeout_secs.max(1)),
                idle: config.stream_idle_timeout(),
            },
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn url(&self) -> String {
        format!("{}/chat/completions", self.urls.api)
    }

    fn scrub(&self, message: impl Into<String>) -> String {
        super::redact(message.into(), &[&self.api_key])
    }

    /// /props is passive even in sleep mode. /tokenize waits until llama.cpp
    /// has reloaded the model, but does not run a completion or spend tokens.
    pub(crate) async fn wake_sleeping_model(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Option<Duration>, ProviderError> {
        if self.model.is_empty() {
            return Ok(None);
        }
        let cancelled = || ProviderError::new(ErrorClass::Cancelled, "generation cancelled");
        let mut props =
            reqwest::Url::parse(&format!("{}/props", self.urls.root)).map_err(|err| {
                ProviderError::new(ErrorClass::Connection, self.scrub(err.to_string()))
            })?;
        props.query_pairs_mut().append_pair("model", &self.model);
        let props = tokio::select! {
            _ = cancel.cancelled() => return Err(cancelled()),
            result = probe::get_json_with_timeout(self, props.as_str(), Duration::from_secs(1)) => result,
        };
        if props.ok().and_then(|value| value["is_sleeping"].as_bool()) != Some(true) {
            return Ok(None);
        }
        let start = Instant::now();
        tracing::debug!("waking sleeping llama.cpp model");
        let mut wake = self
            .client
            .post(format!("{}/tokenize", self.urls.root))
            .json(&json!({"content": "", "add_special": false, "model": &self.model}))
            .timeout(self.timeouts.cold_start);
        if !self.api_key.is_empty() {
            wake = wake.bearer_auth(&self.api_key);
        }
        // Require a successful tokenizer response, not just an HTTP 200 from
        // a proxy. No chat request is sent until the wake has completed.
        #[derive(Deserialize)]
        struct WakeResponse {
            #[serde(rename = "tokens")]
            _tokens: Vec<u32>,
        }
        let result = tokio::select! {
            _ = cancel.cancelled() => return Err(cancelled()),
            result = async { wake.send().await?.error_for_status()?.json::<WakeResponse>().await } => result,
        };
        if let Err(error) = result {
            let message = if error.is_timeout() {
                format!(
                    "llama.cpp did not wake within {} s; raise model.cold_start_timeout_secs or check the server log.",
                    self.timeouts.cold_start.as_secs()
                )
            } else {
                self.scrub(format!("could not wake sleeping llama.cpp model: {error}"))
            };
            let mut error = ProviderError::new(ErrorClass::Connection, message);
            error.no_retry = true;
            return Err(error);
        }
        let elapsed = start.elapsed();
        tracing::debug!(seconds = elapsed.as_secs_f32(), "llama.cpp model woke");
        Ok(Some(elapsed))
    }

    fn observe_prefill(&self, usage: &Usage) {
        let uncached = usage
            .prompt_tokens
            .saturating_sub(usage.cached_tokens.unwrap_or(0));
        if uncached >= 32
            && let Some(ms) = usage.prompt_ms.filter(|ms| *ms > 0)
        {
            self.prefill_us.store(
                (u64::from(ms) * 1000 / u64::from(uncached)).max(1),
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    fn first_token_budget(&self, estimated_cold_tokens: u64) -> Duration {
        let micros = self.prefill_us.load(std::sync::atomic::Ordering::Relaxed);
        // A previous cache hit is no promise about this request. Assume a
        // cold prompt, with a 25% timing cushion; never exceed total timeout.
        let predicted = Duration::from_micros(
            estimated_cold_tokens
                .saturating_mul(micros)
                .saturating_mul(5)
                / 4,
        );
        self.timeouts
            .first_token
            .max(predicted)
            .min(self.timeouts.total)
    }

    fn first_token_error(&self, tokens: u64, timeout: Duration) -> ProviderError {
        let mut err = ProviderError::new(
            ErrorClass::Connection,
            format!(
                "no first token within {} s; the model may still be loading. Check the endpoint or raise model.first_token_timeout_secs.",
                timeout.as_secs()
            ),
        );
        err.no_retry = tokens >= 4096 || timeout >= self.timeouts.total;
        err
    }
    async fn run_attempt(
        &self,
        req: &ChatRequest,
        tx: &UnboundedSender<StreamItem>,
        cancel: &CancellationToken,
        include_usage: bool,
        yielded: &mut bool,
    ) -> Attempt {
        let body = match build_body(req, include_usage) {
            Ok(body) => body,
            Err(err) => return Attempt::Failed(err),
        };
        if let Some(previous) = &self.wire_prefix {
            let next = WirePrefix::capture(&body);
            if let Ok(mut previous) = previous.lock() {
                let change = previous.compare(&next);
                tracing::debug!(
                    target: "totality::provider::wire_prefix",
                    common_messages = change.common_messages,
                    previous_messages = previous.messages.len(),
                    current_messages = next.messages.len(),
                    tools_changed = change.tools_changed,
                    had_previous = previous.observed,
                    "wire prompt prefix comparison"
                );
                *previous = next;
            }
        }
        log_request_body(&body, &self.api_key);
        let mut request = self.client.post(self.url()).json(&body);
        if !self.api_key.is_empty() {
            request = request.bearer_auth(&self.api_key);
        }
        let estimated_cold_tokens = (req
            .messages
            .iter()
            .map(ChatMessage::char_len)
            .sum::<usize>()
            + super::tools_json(&req.tools).len())
        .div_ceil(3) as u64;
        let first_budget = self.first_token_budget(estimated_cold_tokens);
        let start = Instant::now();
        let total_deadline = start + self.timeouts.total;
        let first_deadline = next_idle(start, first_budget, total_deadline);
        let sent = tokio::select! {
            _ = cancel.cancelled() => return Attempt::Failed(ProviderError::new(ErrorClass::Cancelled, "generation cancelled")),
            result = tokio::time::timeout_at(first_deadline, request.send()) => result,
        };
        let response = match sent {
            Err(_) => {
                return Attempt::Failed(
                    self.first_token_error(estimated_cold_tokens, first_budget),
                );
            }
            Ok(result) => result,
        };
        let response = match response {
            Ok(response) => response,
            Err(err) => {
                let msg = if err.is_connect() {
                    format!(
                        "cannot reach {}: {err}. Start the inference server or set TOT_ENDPOINT.",
                        self.base_url
                    )
                } else if err.is_timeout() {
                    format!(
                        "request to {} timed out ({err}). The server may be loading the model; retry or raise model.request_timeout_secs.",
                        self.base_url
                    )
                } else {
                    format!("request to {} failed: {err}", self.base_url)
                };
                return Attempt::Failed(ProviderError::new(
                    ErrorClass::Connection,
                    self.scrub(msg),
                ));
            }
        };

        let status = response.status();
        if !status.is_success() {
            let code = status.as_u16();
            let retry_after = retry_after(response.headers());
            let text = response.text().await.unwrap_or_default();
            let text = truncate_body(&text);
            if code == 400 && mentions_stream_options(&text) {
                return Attempt::RetryWithoutUsage;
            }
            if let Some(err) = classify_http(code, &text, &self.model) {
                let mut err = ProviderError::with_status(err.class, code, self.scrub(err.message));
                err.retry_after = retry_after;
                return Attempt::Failed(err);
            }
            return Attempt::Failed(ProviderError::with_status(
                ErrorClass::BadRequest,
                code,
                self.scrub(format!("endpoint rejected the request ({code}): {text}")),
            ));
        }

        // Some servers and gateways ignore `stream: true` and answer with one
        // completion body. Normalize it into the same events a stream yields,
        // so both shapes reach one accumulator.
        if is_json_response(response.headers()) {
            let text = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = tx.send(Err(ProviderError::new(
                        ErrorClass::Cancelled,
                        "generation cancelled",
                    )));
                    return Attempt::Finished;
                }
                // A JSON gateway has already returned headers but does not
                // emit token frames: its whole answer has the total deadline.
                result = tokio::time::timeout_at(total_deadline, response.text()) => result,
            };
            return match text {
                Ok(Ok(text)) => match self.handle_full_body(&text, req, tx, yielded) {
                    Ok(()) => Attempt::Finished,
                    Err(err) => Attempt::Failed(err),
                },
                Ok(Err(err)) => Attempt::Failed(ProviderError::new(
                    ErrorClass::Connection,
                    self.scrub(format!(
                        "reading the response failed: {err}. Retry; if it persists check the engine."
                    )),
                )),
                Err(_) => {
                    let mut err = ProviderError::new(ErrorClass::Connection, format!(
                        "request exceeded {} s while receiving a non-streaming completion; check the endpoint or raise model.request_timeout_secs.", self.timeouts.total.as_secs()));
                    err.no_retry = true;
                    Attempt::Failed(err)
                }
            };
        }

        let mut parser = SseParser::new();
        let mut tool_index = ToolCallIndexer::default();
        let mut stream = response.bytes_stream();
        let mut idle_until = first_deadline;
        let mut saw_finish_reason = false;

        loop {
            let chunk = tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = tx.send(Err(ProviderError::new(
                        ErrorClass::Cancelled,
                        "generation cancelled",
                    )));
                    return Attempt::Finished;
                }
                result = tokio::time::timeout_at(idle_until, stream.next()) => {
                    match result {
                        Err(_) if idle_until >= total_deadline => {
                            let mut err = ProviderError::new(
                                ErrorClass::Connection,
                                format!(
                                    "request exceeded {} s; raise model.request_timeout_secs or reduce context.",
                                    self.timeouts.total.as_secs()
                                ),
                            );
                            // Another full-length attempt would only repeat it.
                            err.no_retry = true;
                            return Attempt::Failed(err);
                        }
                        Err(_) if !*yielded => return Attempt::Failed(self.first_token_error(estimated_cold_tokens, first_budget)),
                        Err(_) => {
                            return Attempt::Failed(ProviderError::new(
                                ErrorClass::Connection,
                                format!(
                                    "stream idle for {} s; the server stopped responding. Retry or check the engine log.",
                                    self.timeouts.idle.as_secs()
                                ),
                            ));
                        }
                        Ok(None) => break,
                        Ok(Some(Err(err))) => {
                            return Attempt::Failed(ProviderError::new(
                                ErrorClass::Connection,
                                self.scrub(format!("stream error: {err}. Retry; if it persists check the engine.")),
                            ));
                        }
                        Ok(Some(Ok(bytes))) => bytes,
                    }
                }
            };

            let frames = parser.push(&chunk);
            for frame in frames {
                match frame {
                    SseFrame::Done => return Attempt::Finished,
                    SseFrame::Data(data) => {
                        match self.handle_data(&data, req, tx, yielded, &mut tool_index) {
                            Ok(finished) => saw_finish_reason |= finished,
                            Err(error) => return Attempt::Failed(error),
                        }
                    }
                }
            }
            if *yielded {
                idle_until = next_idle(Instant::now(), self.timeouts.idle, total_deadline);
            }
        }

        for frame in parser.finish() {
            match frame {
                SseFrame::Done => return Attempt::Finished,
                SseFrame::Data(data) => {
                    match self.handle_data(&data, req, tx, yielded, &mut tool_index) {
                        Ok(finished) => saw_finish_reason |= finished,
                        Err(error) => return Attempt::Failed(error),
                    }
                }
            }
        }
        if saw_finish_reason {
            Attempt::Finished
        } else {
            Attempt::Failed(ProviderError::new(
                ErrorClass::Connection,
                "stream closed before a completion marker ([DONE] or finish_reason); the reply was incomplete",
            ))
        }
    }

    fn handle_data(
        &self,
        data: &str,
        req: &ChatRequest,
        tx: &UnboundedSender<StreamItem>,
        yielded: &mut bool,
        tool_index: &mut ToolCallIndexer,
    ) -> Result<bool, ProviderError> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let chunk: Chunk = serde_json::from_str(trimmed).map_err(|err| {
            ProviderError::new(
                ErrorClass::Parse,
                format!(
                    "could not parse stream chunk ({err}); provider is not speaking OpenAI SSE. Body: {}",
                    truncate_body(trimmed)
                ),
            )
        })?;

        if let Some(err) = chunk.error {
            return Err(self.api_error(err));
        }

        let truncated = chunk.truncated;
        let context_shift = chunk.context_shift;
        if let Some(usage) = usage_from(chunk.usage, chunk.timings, truncated, context_shift) {
            self.observe_prefill(&usage);
            let _ = tx.send(Ok(StreamEvent::Usage(usage)));
        }

        let mut finished = false;
        for choice in chunk.choices {
            let delta = choice.delta;
            if let Some(reasoning) = reasoning_text(&delta, req.reasoning_field.as_deref())
                && !reasoning.is_empty()
            {
                *yielded = true;
                let _ = tx.send(Ok(StreamEvent::ReasoningDelta(reasoning)));
            }
            if let Some(content) = delta.content
                && !content.is_empty()
            {
                *yielded = true;
                let _ = tx.send(Ok(StreamEvent::Delta(content)));
            }
            for call in delta.tool_calls.unwrap_or_default() {
                let index = tool_index.assign(&call);
                let (name, arguments) = match call.function {
                    Some(function) => (function.name, function.arguments.map(arguments_text)),
                    None => (None, None),
                };
                if call.id.is_some() || name.is_some() || arguments.is_some() {
                    *yielded = true;
                    let _ = tx.send(Ok(StreamEvent::ToolCallDelta {
                        index,
                        id: call.id,
                        name,
                        arguments,
                    }));
                }
            }
            if let Some(reason) = choice.finish_reason {
                finished = true;
                let _ = tx.send(Ok(StreamEvent::Finish(reason)));
            }
        }
        Ok(finished)
    }

    fn api_error(&self, err: ApiError) -> ProviderError {
        let message = err.into_message();
        let class = if is_context_error(&message) {
            ErrorClass::ContextTooSmall
        } else {
            ErrorClass::BadRequest
        };
        ProviderError::new(class, self.scrub(message))
    }

    /// A non-streamed completion body, emitted as the events a stream of the
    /// same completion would produce: reasoning, content, one whole delta per
    /// tool call, finish reason, then usage.
    fn handle_full_body(
        &self,
        text: &str,
        req: &ChatRequest,
        tx: &UnboundedSender<StreamItem>,
        yielded: &mut bool,
    ) -> Result<(), ProviderError> {
        let body: FullResponse = serde_json::from_str(text.trim()).map_err(|err| {
            ProviderError::new(
                ErrorClass::Parse,
                format!(
                    "could not parse the completion body ({err}); provider is not speaking the OpenAI chat API. Body: {}",
                    truncate_body(text)
                ),
            )
        })?;
        if let Some(err) = body.error {
            return Err(self.api_error(err));
        }
        if body.choices.is_empty() {
            return Err(ProviderError::new(
                ErrorClass::Parse,
                format!(
                    "the completion body has no choices; provider is not speaking the OpenAI chat API. Body: {}",
                    truncate_body(text)
                ),
            ));
        }
        for choice in body.choices {
            let message = choice.message;
            if let Some(reasoning) = reasoning_text(&message, req.reasoning_field.as_deref())
                && !reasoning.is_empty()
            {
                *yielded = true;
                let _ = tx.send(Ok(StreamEvent::ReasoningDelta(reasoning)));
            }
            if let Some(content) = message.content
                && !content.is_empty()
            {
                *yielded = true;
                let _ = tx.send(Ok(StreamEvent::Delta(content)));
            }
            for (index, call) in message
                .tool_calls
                .unwrap_or_default()
                .into_iter()
                .enumerate()
            {
                let Some(function) = call.function else {
                    continue;
                };
                *yielded = true;
                let _ = tx.send(Ok(StreamEvent::ToolCallDelta {
                    index: call.index.unwrap_or(index),
                    id: call.id,
                    name: function.name,
                    arguments: function.arguments.map(arguments_text),
                }));
            }
            if let Some(reason) = choice.finish_reason {
                let _ = tx.send(Ok(StreamEvent::Finish(reason)));
            }
        }
        if let Some(usage) =
            usage_from(body.usage, body.timings, body.truncated, body.context_shift)
        {
            self.observe_prefill(&usage);
            let _ = tx.send(Ok(StreamEvent::Usage(usage)));
        }
        Ok(())
    }
}

fn is_json_response(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("application/json"))
}

/// Tool-call arguments as text. The OpenAI shape is a JSON string; some
/// gateways (and Ollama's native format) send the object itself.
fn arguments_text(arguments: Value) -> String {
    match arguments {
        Value::String(text) => text,
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

enum Attempt {
    Finished,
    RetryWithoutUsage,
    Failed(ProviderError),
}

#[async_trait::async_trait]
impl Provider for OpenAiCompatProvider {
    async fn chat_stream(
        &self,
        req: ChatRequest,
        tx: UnboundedSender<StreamItem>,
        cancel: CancellationToken,
    ) {
        if req.engine == Engine::LlamaCpp
            && let Err(error) = self.wake_sleeping_model(&cancel).await
        {
            let _ = tx.send(Err(error));
            return;
        }
        let mut include_usage = req.include_usage;
        let mut connection_retries = 0;
        let mut yielded = false;
        loop {
            let outcome = self
                .run_attempt(&req, &tx, &cancel, include_usage, &mut yielded)
                .await;
            match outcome {
                Attempt::Finished => return,
                Attempt::RetryWithoutUsage => {
                    if include_usage {
                        include_usage = false;
                        continue;
                    }
                    let _ = tx.send(Err(ProviderError::new(
                        ErrorClass::BadRequest,
                        self.scrub(
                            "endpoint rejects stream_options; the harness retried without it and the error persisted.",
                        ),
                    )));
                    return;
                }
                Attempt::Failed(mut err) => {
                    if err.class == ErrorClass::Connection
                        && !err.no_retry
                        && !yielded
                        && connection_retries == 0
                    {
                        connection_retries += 1;
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    err.message = self.scrub(err.message);
                    let _ = tx.send(Err(err));
                    return;
                }
            }
        }
    }

    fn endpoint(&self) -> &str {
        &self.base_url
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn client(&self) -> Option<&reqwest::Client> {
        Some(&self.client)
    }

    fn api_key(&self) -> &str {
        &self.api_key
    }
}

fn next_idle(now: Instant, idle: Duration, total_deadline: Instant) -> Instant {
    (now + idle).min(total_deadline)
}

fn truncate_body(body: &str) -> String {
    let max = 2000;
    if body.len() <= max {
        return body.to_string();
    }
    let mut end = max;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &body[..end])
}

fn mentions_stream_options(body: &str) -> bool {
    body.to_ascii_lowercase().contains("stream_options")
}

fn is_context_error(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    (message.contains("context") || message.contains("token"))
        && (message.contains("too long")
            || message.contains("too large")
            || message.contains("exceed")
            || message.contains("length")
            || message.contains("limit"))
}

/// `Retry-After` in seconds. The HTTP-date form is not used by inference
/// servers and is ignored.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

fn classify_http(code: u16, body: &str, model: &str) -> Option<ProviderError> {
    let body_lower = body.to_ascii_lowercase();
    let message = match code {
        401 | 403 => format!(
            "endpoint rejected credentials ({code}). Set model.api_key or TOT_API_KEY, or run the server without auth."
        ),
        404 => format!(
            "endpoint has no model {model:?} (404): {body}. List models with GET /v1/models or set --model."
        ),
        400 | 422 if is_context_error(body) => format!(
            "request exceeds the model context window (400). Raise the engine context (llama.cpp --ctx-size / n_ctx), set [model] context_window, or compact with /compact. Server said: {body}"
        ),
        400 | 422 if body_lower.contains("tool") => format!(
            "endpoint rejected the tool definitions ({code}): {body}. Enable tool calling: llama.cpp needs --jinja; vLLM needs --enable-auto-tool-choice plus a tool-call parser; Ollama needs a recent version and a tool-capable model."
        ),
        408 | 504 => format!("endpoint timed out ({code}): {body}"),
        429 => format!("endpoint is rate limited ({code}): {body}"),
        500..=599 => format!("endpoint error ({code}): {body}"),
        _ => format!("endpoint rejected the request ({code}): {body}"),
    };
    let class = match code {
        401 | 403 => ErrorClass::Auth,
        404 => ErrorClass::ModelNotFound,
        400 | 422 if is_context_error(body) => ErrorClass::ContextTooSmall,
        400 | 422 => ErrorClass::BadRequest,
        408 | 504 => ErrorClass::Connection,
        429 => ErrorClass::RateLimited,
        500..=599 => ErrorClass::Server,
        _ => ErrorClass::BadRequest,
    };
    Some(ProviderError::new(class, message))
}

/// Fold every system message (base prompt, compaction summaries, state block)
/// into one leading system turn, preserving the relative order of their
/// content. Several chat templates (Gemma, Mistral, and others llama.cpp
/// renders with `--jinja`) reject a system message after a non-system turn or
/// demand strictly alternating roles; one combined system turn is accepted by
/// all of them and keeps the same prefix for KV-cache reuse.
fn merge_leading_system(messages: &[ChatMessage]) -> Cow<'_, [ChatMessage]> {
    let system_count = messages
        .iter()
        .filter(|message| matches!(message, ChatMessage::System { .. }))
        .count();
    if system_count == 0 {
        return Cow::Borrowed(messages);
    }
    if system_count == 1 && matches!(messages.first(), Some(ChatMessage::System { .. })) {
        return Cow::Borrowed(messages);
    }
    let combined = messages
        .iter()
        .filter_map(|message| match message {
            ChatMessage::System { content } => Some(content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut merged = Vec::with_capacity(messages.len() - system_count + 1);
    merged.push(ChatMessage::System { content: combined });
    merged.extend(
        messages
            .iter()
            .filter(|message| !matches!(message, ChatMessage::System { .. }))
            .cloned(),
    );
    Cow::Owned(merged)
}

/// Diagnostic only: compare the JSON actually sent after provider normalization.
/// The provider's internal chat template and cache decisions are not observable.
#[derive(Default)]
struct WirePrefix {
    observed: bool,
    messages: Vec<[u8; 32]>,
    tools: [u8; 32],
}

struct PrefixChange {
    common_messages: usize,
    tools_changed: bool,
}

impl WirePrefix {
    fn capture(body: &Value) -> Self {
        fn digest(value: &Value) -> [u8; 32] {
            struct Sink(Sha256);
            impl std::io::Write for Sink {
                fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                    self.0.update(bytes);
                    Ok(bytes.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let mut sink = Sink(Sha256::new());
            // A JSON Value can always be written to this infallible sink.
            serde_json::to_writer(&mut sink, value).expect("hash JSON value");
            sink.0.finalize().into()
        }
        Self {
            observed: true,
            messages: body["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .map(digest)
                .collect(),
            tools: digest(&body["tools"]),
        }
    }

    fn compare(&self, next: &Self) -> PrefixChange {
        PrefixChange {
            common_messages: self
                .messages
                .iter()
                .zip(&next.messages)
                .take_while(|(a, b)| a == b)
                .count(),
            tools_changed: self.observed && self.tools != next.tools,
        }
    }
}

/// Record the exact body sent at `--debug`, with every occurrence of the
/// configured bearer token redacted. The API key travels in a header, not the
/// body, but a custom endpoint can echo it back into `extra_body`, so scrub it
/// anyway.
fn log_request_body(body: &Value, api_key: &str) {
    // Field expressions are evaluated only when the tracing callsite is enabled.
    tracing::debug!(
        target: "totality::provider::request",
        body = %logged_request_body(body, api_key),
        "chat request body"
    );
}

/// The exact body as `--debug` records it. `redact` keeps a bearer token that
/// a custom endpoint echoed into `extra_body` out of the log.
fn logged_request_body(body: &Value, api_key: &str) -> String {
    let raw = serde_json::to_string(body).unwrap_or_default();
    super::redact(raw, &[api_key])
}

/// How the session's internal call ids are written for the active model.
///
/// The session stores harness-owned ids (`call_0001`, ...), plus whatever
/// older sessions recorded. Most templates accept any string, but Mistral's
/// tokenizer (`mistral_common`, used by vLLM and Mistral-format templates)
/// rejects any `tool_call_id` that is not exactly nine ASCII alphanumerics.
/// The mapping is deterministic and injective per session, so a call and its
/// result always carry the same wire id and the prompt prefix stays stable
/// for the server's KV cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireIds {
    AsIs,
    Mistral,
}

impl WireIds {
    fn for_model(model: &str) -> Self {
        let model = model.to_ascii_lowercase();
        const MISTRAL: [&str; 7] = [
            "mistral",
            "mixtral",
            "devstral",
            "magistral",
            "codestral",
            "ministral",
            "pixtral",
        ];
        if MISTRAL.iter().any(|family| model.contains(family)) {
            WireIds::Mistral
        } else {
            WireIds::AsIs
        }
    }

    fn render(self, id: &str) -> String {
        match self {
            WireIds::AsIs => id.to_string(),
            WireIds::Mistral => mistral_call_id(id),
        }
    }
}

/// Nine alphanumerics. Internal ids keep their order as zero-padded digits
/// (`call_0007` → `000000007`), so engines that sort tool messages by id
/// still see call order. Any other id (an engine id an older session stored)
/// is hashed behind a leading letter, which cannot collide with the digit
/// form.
fn mistral_call_id(id: &str) -> String {
    if let Some(digits) = id.strip_prefix("call_")
        && digits.len() >= 4
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(number) = digits.parse::<u64>()
        && number < 1_000_000_000
    {
        return format!("{number:09}");
    }
    if id.len() == 9
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
        && !id.bytes().all(|byte| byte.is_ascii_digit())
    {
        return id.to_string();
    }
    // FNV-1a: stable across builds, unlike the std hasher.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = String::with_capacity(9);
    out.push('z');
    for _ in 0..8 {
        out.push(ALPHABET[(hash % 36) as usize] as char);
        hash /= 36;
    }
    out
}

fn build_body(req: &ChatRequest, include_usage: bool) -> Result<Value, ProviderError> {
    let wire_ids = WireIds::for_model(&req.model);
    let normalized = merge_leading_system(&req.messages);
    debug_assert!(
        normalized
            .iter()
            .skip(1)
            .all(|message| !matches!(message, ChatMessage::System { .. })),
        "system messages must lead the message list; strict chat templates reject trailing system turns"
    );
    let messages: Vec<Value> = normalized
        .iter()
        .map(|message| match message {
            ChatMessage::System { content } => json!({"role":"system","content":content}),
            ChatMessage::User { content, images } if images.is_empty() => {
                json!({"role":"user","content":content})
            }
            ChatMessage::User { content, images } => {
                let mut parts = vec![json!({"type": "text", "text": content})];
                parts.extend(images.iter().map(|image| {
                    json!({"type": "image_url", "image_url": {"url": image.data_url()}})
                }));
                json!({"role":"user","content":parts})
            }
            ChatMessage::Assistant {
                content,
                reasoning,
                tool_calls,
            } => {
                let mut object = serde_json::Map::new();
                object.insert("role".into(), json!("assistant"));
                match content {
                    Some(content) => {
                        object.insert("content".into(), json!(content));
                    }
                    None => {
                        object.insert("content".into(), Value::Null);
                    }
                }
                if let Some(reasoning) = reasoning {
                    let field = req.reasoning_field.as_deref().filter(|field| !field.is_empty() && !matches!(*field, "role" | "content" | "tool_calls" | "name" | "function_call")).unwrap_or("reasoning_content");
                    object.insert(field.into(), json!(reasoning));
                }
                if !tool_calls.is_empty() {
                    let calls: Vec<Value> = tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": wire_ids.render(&call.id),
                                "type": "function",
                                "function": {
                                    "name": call.name,
                                    "arguments": serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".into()),
                                }
                            })
                        })
                        .collect();
                    object.insert("tool_calls".into(), Value::Array(calls));
                }
                Value::Object(object)
            }
            ChatMessage::Tool { call_id, content } => {
                json!({"role":"tool","tool_call_id":wire_ids.render(call_id),"content":content})
            }
        })
        .collect();

    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "stream": true,
        "max_tokens": req.max_tokens,
    });
    for (key, value) in req.samplers.body_fields(req.engine) {
        body[key] = value;
    }
    if !req.tools.is_empty() {
        body["tools"] = super::tools_payload(&req.tools);
        body["tool_choice"] = json!(req.tool_choice.as_deref().unwrap_or("auto"));
        if let Some(parallel) = req.parallel_tool_calls {
            body["parallel_tool_calls"] = json!(parallel);
        }
    }
    if let Some(schema) = &req.response_schema {
        if let Some(refusal) =
            super::structured::tools_conflict(req.engine, schema, !req.tools.is_empty())
        {
            return Err(ProviderError::new(ErrorClass::BadRequest, refusal));
        }
        schema.apply(&mut body, req.engine);
    }
    if !req.stop.is_empty() {
        body["stop"] = json!(req.stop);
    }
    if include_usage {
        body["stream_options"] = json!({"include_usage": true});
    }
    if let Some(extra) = &req.extra_body
        && let Some(object) = extra.as_object()
    {
        for (key, value) in object {
            body[key] = value.clone();
        }
    }
    Ok(body)
}

#[derive(Debug, Deserialize)]
struct Chunk {
    #[serde(default)]
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<WireUsage>,
    /// llama.cpp's per-request timings, sent on the final chunk.
    #[serde(default)]
    timings: Option<Timings>,
    /// llama.cpp native route reports whether the prompt was cut.
    #[serde(default)]
    truncated: Option<bool>,
    /// KoboldCpp / context-shift engines report discarded context here.
    #[serde(default)]
    context_shift: Option<u32>,
    #[serde(default)]
    error: Option<ApiError>,
}

#[derive(Debug, Default, Deserialize)]
struct WireUsage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: u32,
    #[serde(default)]
    total_tokens: u32,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionTokensDetails>,
}

#[derive(Debug, Default, Deserialize)]
struct CompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
struct Timings {
    #[serde(default)]
    cache_n: Option<u32>,
    #[serde(default)]
    prompt_ms: Option<f64>,
    #[serde(default)]
    predicted_per_second: Option<f64>,
    /// Number of context-shift events, when the engine reports one.
    #[serde(default)]
    n_shift: Option<u32>,
}

/// Normalize the usage and timing shapes engines send into one `Usage`.
fn usage_from(
    usage: Option<WireUsage>,
    timings: Option<Timings>,
    truncated: Option<bool>,
    context_shift: Option<u32>,
) -> Option<Usage> {
    if usage.is_none() && timings.is_none() && truncated.is_none() && context_shift.is_none() {
        return None;
    }
    let wire = usage.unwrap_or_default();
    let timings = timings.unwrap_or_default();
    Some(Usage {
        prompt_tokens: wire.prompt_tokens,
        completion_tokens: wire.completion_tokens,
        total_tokens: wire.total_tokens,
        cached_tokens: wire
            .prompt_tokens_details
            .and_then(|details| details.cached_tokens)
            .or(timings.cache_n),
        prompt_ms: timings
            .prompt_ms
            .filter(|ms| ms.is_finite() && *ms >= 0.0)
            .map(|ms| ms.round() as u32),
        first_token_ms: None,
        tokens_per_sec: timings
            .predicted_per_second
            .filter(|rate| rate.is_finite() && *rate > 0.0)
            .map(|rate| rate as f32),
        truncated,
        context_shift: context_shift.or(timings.n_shift),
        reasoning_tokens: wire
            .completion_tokens_details
            .and_then(|details| details.reasoning_tokens)
            .filter(|tokens| *tokens > 0),
    })
}

#[derive(Debug, Deserialize)]
struct Choice {
    #[serde(default)]
    delta: Delta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Delta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    /// Ollama's OpenAI-compatible endpoint and some proxies name it `thinking`.
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Debug, Deserialize)]
struct ToolCallDelta {
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<FunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct FunctionDelta {
    #[serde(default)]
    name: Option<String>,
    /// A string on the OpenAI wire, an object from some gateways.
    #[serde(default)]
    arguments: Option<Value>,
}

/// A non-streamed chat completion (`stream: false`, or a server that ignores
/// `stream: true`). Usage and timing fields match the streamed chunk.
#[derive(Debug, Deserialize)]
struct FullResponse {
    #[serde(default)]
    choices: Vec<FullChoice>,
    #[serde(default)]
    usage: Option<WireUsage>,
    #[serde(default)]
    timings: Option<Timings>,
    #[serde(default)]
    truncated: Option<bool>,
    #[serde(default)]
    context_shift: Option<u32>,
    #[serde(default)]
    error: Option<ApiError>,
}

#[derive(Debug, Deserialize)]
struct FullChoice {
    #[serde(default)]
    message: Delta,
    #[serde(default)]
    finish_reason: Option<String>,
}

/// Stateful assignment of stream-local tool-call indices.
///
/// OpenAI-compatible engines disagree about `index`: SGLang and vLLM send it,
/// Ollama's compatibility route and some gateways omit it entirely. A missing
/// index used to fall back to the position inside the current chunk, so two
/// calls arriving in separate chunks both became index 0 and were merged into
/// one call with a spliced name and arguments. Keep the open call instead and
/// only reuse it for argument-only fragments; a new id or a new name opens a
/// new internal index.
#[derive(Debug, Default)]
struct ToolCallIndexer {
    next: usize,
    open: Option<OpenToolCall>,
    explicit: std::collections::HashMap<usize, OpenToolCall>,
    used: std::collections::HashSet<usize>,
}

#[derive(Debug, Clone, Default)]
struct OpenToolCall {
    index: usize,
    id: Option<String>,
    name: Option<String>,
}

impl ToolCallIndexer {
    fn assign(&mut self, call: &ToolCallDelta) -> usize {
        let id = call
            .id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let name = call
            .function
            .as_ref()
            .and_then(|function| function.name.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty());
        match call.index {
            Some(index) => self.assign_explicit(index, id, name),
            None => self.assign_implicit(id, name),
        }
    }

    /// An engine-supplied index is authoritative unless a *different*
    /// non-empty id appears on it: some engines reuse one index for several
    /// calls, and merging those would pair a result with the wrong call.
    fn assign_explicit(
        &mut self,
        engine_index: usize,
        id: Option<&str>,
        name: Option<&str>,
    ) -> usize {
        if let Some(existing) = self.explicit.get(&engine_index) {
            let id_conflict = matches!(
                (existing.id.as_deref(), id),
                (Some(existing), Some(incoming)) if existing != incoming
            );
            // Some engines reuse both one id and one index. A different
            // function name is a different call; merging would splice the
            // names and arguments together.
            let name_conflict = matches!(
                (existing.name.as_deref(), name),
                (Some(existing), Some(incoming)) if existing != incoming
            );
            if !id_conflict && !name_conflict {
                let index = existing.index;
                if let Some(entry) = self.explicit.get_mut(&engine_index) {
                    if entry.id.is_none() {
                        entry.id = id.map(str::to_string);
                    }
                    if entry.name.is_none() {
                        entry.name = name.map(str::to_string);
                    }
                    self.open = Some(entry.clone());
                }
                return index;
            }
        }
        let index = if self.used.contains(&engine_index) {
            self.allocate_index()
        } else {
            self.used.insert(engine_index);
            self.next = self.next.max(engine_index + 1);
            engine_index
        };
        self.explicit.insert(
            engine_index,
            OpenToolCall {
                index,
                id: id.map(str::to_string),
                name: name.map(str::to_string),
            },
        );
        self.open = self.explicit.get(&engine_index).cloned();
        index
    }

    fn assign_implicit(&mut self, id: Option<&str>, name: Option<&str>) -> usize {
        let reuse = match &self.open {
            None => false,
            Some(open) => match (id, name) {
                (Some(id), Some(name)) => {
                    open.id.as_deref() == Some(id)
                        && (open.name.as_deref().is_none_or(str::is_empty)
                            || open.name.as_deref() == Some(name))
                }
                (Some(id), None) => open.id.as_deref() == Some(id),
                // A name opens a new call, except for the common split where
                // an id-bearing chunk arrived before its function name.
                (None, Some(_)) => {
                    open.id.is_some() && open.name.as_deref().is_none_or(str::is_empty)
                }
                // Arguments-only fragments continue the open call.
                (None, None) => true,
            },
        };
        if reuse {
            let index = self.open.as_ref().expect("open call").index;
            if let Some(open) = self.open.as_mut() {
                if open.id.is_none() {
                    open.id = id.map(str::to_string);
                }
                if open.name.is_none() {
                    open.name = name.map(str::to_string);
                }
            }
            return index;
        }
        let index = self.allocate_index();
        self.open = Some(OpenToolCall {
            index,
            id: id.map(str::to_string),
            name: name.map(str::to_string),
        });
        index
    }

    fn allocate_index(&mut self) -> usize {
        while self.used.contains(&self.next) {
            self.next += 1;
        }
        let index = self.next;
        self.used.insert(index);
        self.next = index + 1;
        index
    }
}

/// An in-stream error. Engines send either `{"error":{"message":"..."}}` or
/// `{"error":"..."}`; both must abort the turn with the server's message
/// instead of becoming an empty answer.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ApiError {
    Object {
        #[serde(default)]
        message: Option<String>,
        #[serde(default)]
        r#type: Option<String>,
        #[serde(default)]
        code: Option<Value>,
    },
    Text(String),
}

impl ApiError {
    fn into_message(self) -> String {
        match self {
            ApiError::Text(message) => message,
            ApiError::Object {
                message,
                r#type,
                code,
            } => message
                .or_else(|| {
                    code.as_ref().and_then(|code| match code {
                        Value::String(text) => Some(text.clone()),
                        Value::Number(number) => Some(number.to_string()),
                        _ => None,
                    })
                })
                .or(r#type)
                .unwrap_or_else(|| "provider error".into()),
        }
    }
}

/// Reasoning text from whichever field the engine used. Order: the
/// configured `reasoning_field`, then `reasoning_content`, `reasoning`, and
/// `thinking` (see [`crate::config::REASONING_FIELDS`]).
fn reasoning_text(delta: &Delta, configured: Option<&str>) -> Option<String> {
    let field = |name: &str| match name {
        "reasoning_content" => delta.reasoning_content.as_ref(),
        "reasoning" => delta.reasoning.as_ref(),
        "thinking" => delta.thinking.as_ref(),
        _ => None,
    };
    configured
        .into_iter()
        .chain(crate::config::REASONING_FIELDS.iter().copied())
        .find_map(|name| field(name).filter(|value| !value.is_empty()))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelConfig;

    fn provider() -> OpenAiCompatProvider {
        OpenAiCompatProvider::new(&ModelConfig::default(), "test-model").unwrap()
    }

    fn usage_of(chunk: &str) -> Option<Usage> {
        let chunk: Chunk = serde_json::from_str(chunk).unwrap();
        usage_from(
            chunk.usage,
            chunk.timings,
            chunk.truncated,
            chunk.context_shift,
        )
    }

    /// A request with the sampler and engine defaults most body tests share.
    fn request(messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            model: "m".into(),
            messages,
            tools: vec![],
            tool_choice: None,
            parallel_tool_calls: None,
            samplers: crate::provider::SamplerSettings {
                temperature: Some(0.2),
                top_p: Some(0.95),
                ..Default::default()
            },
            engine: crate::provider::Engine::Generic,
            response_schema: None,
            max_tokens: 128,
            stop: vec![],
            extra_body: None,
            include_usage: false,
            reasoning_field: None,
        }
    }

    #[test]
    fn already_normalized_requests_borrow_their_messages() {
        let messages = [
            ChatMessage::System {
                content: "rules".into(),
            },
            ChatMessage::user("question"),
        ];
        for input in [&messages[..], &messages[1..], &messages[..0]] {
            let Cow::Borrowed(output) = merge_leading_system(input) else {
                panic!("normalizing this request must not clone its messages");
            };
            assert!(std::ptr::eq(output, input));
        }
    }

    #[test]
    fn engine_truncation_signals_reach_usage() {
        let usage = usage_of(
            r#"{"choices":[],"truncated":true,"usage":{"prompt_tokens":2048,"completion_tokens":1,"total_tokens":2049}}"#,
        )
        .unwrap();
        assert_eq!(usage.truncated, Some(true));
        let usage = usage_of(
            r#"{"choices":[],"timings":{"n_shift":3},"usage":{"prompt_tokens":2048,"completion_tokens":1,"total_tokens":2049}}"#,
        )
        .unwrap();
        assert_eq!(usage.context_shift, Some(3));
        let usage = usage_of(
            r#"{"choices":[],"context_shift":2,"usage":{"prompt_tokens":10,"completion_tokens":1,"total_tokens":11}}"#,
        )
        .unwrap();
        assert_eq!(usage.context_shift, Some(2));
    }

    #[test]
    fn cache_and_speed_are_read_from_both_engine_shapes() {
        // OpenAI-standard details (vLLM, newer llama.cpp).
        let usage = usage_of(
            r#"{"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":50,"total_tokens":1050,"prompt_tokens_details":{"cached_tokens":900}}}"#,
        )
        .unwrap();
        assert_eq!(usage.cached_tokens, Some(900));
        assert_eq!(usage.cache_percent(), Some(90));
        assert_eq!(usage.reasoning_tokens, None);
        let usage = usage_of(
            r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":50,"total_tokens":60,"completion_tokens_details":{"reasoning_tokens":42}}}"#,
        )
        .unwrap();
        assert_eq!(usage.reasoning_tokens, Some(42));
        // llama.cpp timings, possibly on a chunk without usage.
        let usage = usage_of(
            r#"{"choices":[],"timings":{"cache_n":236,"prompt_n":12,"prompt_ms":30.9,"predicted_n":35,"predicted_ms":661.0,"predicted_per_second":52.94}}"#,
        )
        .unwrap();
        assert_eq!(usage.prompt_tokens, 0);
        assert_eq!(usage.cached_tokens, Some(236));
        assert_eq!(usage.prompt_ms, Some(31));
        assert!((usage.tokens_per_sec.unwrap() - 52.94).abs() < 0.01);
        // Plain chunks carry nothing.
        assert!(usage_of(r#"{"choices":[]}"#).is_none());
    }

    #[test]
    fn leading_system_messages_are_merged_once() {
        let system = |text: &str| ChatMessage::System {
            content: text.into(),
        };
        let messages = vec![
            system("base"),
            system("summary"),
            ChatMessage::User {
                content: "hi".into(),
                images: Vec::new(),
            },
            system("state"),
        ];
        let merged = merge_leading_system(&messages);
        assert_eq!(merged.len(), 2);
        assert!(
            matches!(&merged[0], ChatMessage::System { content } if content == "base\n\nsummary\n\nstate")
        );
        assert!(matches!(&merged[1], ChatMessage::User { content, .. } if content == "hi"));
        // A system message that follows a non-system one is moved to the front.
        let merged = merge_leading_system(&messages[2..]);
        assert_eq!(merged.len(), 2);
        assert!(matches!(&merged[0], ChatMessage::System { content } if content == "state"));
        assert!(matches!(&merged[1], ChatMessage::User { content, .. } if content == "hi"));
    }

    #[test]
    fn images_are_sent_as_data_url_parts() {
        let image = crate::provider::ImageData {
            mime: "image/png".into(),
            width: 1,
            height: 1,
            data: std::sync::Arc::new(b"foo".to_vec()),
            label: "a.png".into(),
        };
        let mut req = request(vec![ChatMessage::User {
            content: "look".into(),
            images: vec![image],
        }]);
        req.max_tokens = 16;
        let body = build_body(&req, false).unwrap();
        let content = &body["messages"][0]["content"];
        assert_eq!(content[0], json!({"type": "text", "text": "look"}));
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,Zm9v");
    }

    #[test]
    fn body_has_no_system_message_after_the_first() {
        let req = request(vec![
            ChatMessage::User {
                content: "hi".into(),
                images: Vec::new(),
            },
            ChatMessage::System {
                content: "summary".into(),
            },
            ChatMessage::Assistant {
                reasoning: None,
                content: Some("ok".into()),
                tool_calls: vec![],
            },
            ChatMessage::System {
                content: "state".into(),
            },
        ]);
        let body = build_body(&req, false).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "summary\n\nstate");
        assert!(
            messages[1..]
                .iter()
                .all(|message| message["role"] != "system")
        );
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[2]["role"], "assistant");
    }

    #[test]
    fn body_serializes_tool_calls_and_stream_options() {
        let mut req = request(vec![
            ChatMessage::System {
                content: "sys".into(),
            },
            ChatMessage::Assistant {
                reasoning: None,
                content: None,
                tool_calls: vec![super::super::types::ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({"path":"a.rs"}),
                }],
            },
            ChatMessage::Tool {
                call_id: "call_1".into(),
                content: "ok".into(),
            },
        ]);
        req.stop = vec!["<|im_end|>".into()];
        req.include_usage = true;
        let body = build_body(&req, true).unwrap();
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert_eq!(body["stop"][0], "<|im_end|>");
        assert_eq!(
            body["messages"][1]["tool_calls"][0]["function"]["name"],
            "read"
        );
        assert_eq!(
            body["messages"][1]["tool_calls"][0]["function"]["arguments"],
            "{\"path\":\"a.rs\"}"
        );
    }

    #[test]
    fn sampler_profile_is_lowered_to_the_engine_wire_names() {
        let mut req = request(vec![ChatMessage::user("hi")]);
        req.samplers.min_p = Some(0.05);
        req.samplers.repeat_penalty = Some(1.05);
        req.samplers.dry_multiplier = Some(0.8);
        req.engine = crate::provider::Engine::LlamaCpp;
        req.max_tokens = 16;
        let body = build_body(&req, false).unwrap();
        assert_eq!(body["temperature"], json!(0.2));
        assert_eq!(body["min_p"], json!(0.05));
        assert_eq!(body["repeat_penalty"], json!(1.05));
        assert_eq!(body["dry_multiplier"], json!(0.8));

        // vLLM renames the repeat penalty and does not accept DRY.
        req.engine = crate::provider::Engine::Vllm;
        let body = build_body(&req, false).unwrap();
        assert_eq!(body["repetition_penalty"], json!(1.05));
        assert!(body.get("repeat_penalty").is_none());
        assert!(body.get("dry_multiplier").is_none());

        // An engine without min_p never receives the key.
        req.engine = crate::provider::Engine::Ollama;
        let body = build_body(&req, false).unwrap();
        assert!(body.get("min_p").is_none());
    }

    #[test]
    fn extra_body_wins_over_a_sampler_field() {
        let mut req = request(vec![ChatMessage::user("hi")]);
        req.samplers.top_p = None;
        req.max_tokens = 16;
        req.extra_body = Some(json!({"temperature": 0.9}));
        let body = build_body(&req, false).unwrap();
        assert_eq!(body["temperature"], json!(0.9));
    }

    #[test]
    fn wire_prefix_distinguishes_append_rewrite_and_schema_change() {
        let first = json!({
            "messages": [{"role":"system","content":"fixed"},{"role":"user","content":"first"}],
            "tools": [{"name":"read"}]
        });
        let prefix = WirePrefix::capture(&first);
        let mut next = first.clone();
        next["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"assistant","content":"done"}));
        let append = prefix.compare(&WirePrefix::capture(&next));
        assert_eq!(append.common_messages, 2);
        assert!(!append.tools_changed);
        next["messages"][1]["content"] = json!("rewritten");
        next["tools"][0]["name"] = json!("grep");
        let changed = prefix.compare(&WirePrefix::capture(&next));
        assert_eq!(changed.common_messages, 1);
        assert!(changed.tools_changed);
    }

    #[test]
    fn debug_request_body_never_contains_the_api_key() {
        let body = json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "extra_body": {"token": "sk-secret"}
        });
        let logged = logged_request_body(&body, "sk-secret");
        assert!(!logged.contains("sk-secret"), "{logged}");
        assert!(logged.contains("[redacted]"));
        assert!(logged.contains("\"model\":\"m\""));
    }

    #[test]
    fn mistral_models_get_nine_character_call_ids() {
        assert_eq!(WireIds::for_model("Devstral-Small-2507"), WireIds::Mistral);
        assert_eq!(WireIds::for_model("qwen3-coder"), WireIds::AsIs);
        assert_eq!(mistral_call_id("call_0007"), "000000007");
        assert_eq!(mistral_call_id("call_12345"), "000012345");
        assert_eq!(mistral_call_id("aB3dE6gH9"), "aB3dE6gH9");
        for legacy in ["call_1", "chatcmpl-tool-abc", "", "000000007"] {
            let wire = mistral_call_id(legacy);
            assert_eq!(wire.len(), 9, "{legacy:?} -> {wire}");
            assert!(wire.bytes().all(|b| b.is_ascii_alphanumeric()), "{wire}");
            assert!(wire.starts_with('z'), "{wire}");
            assert_eq!(wire, mistral_call_id(legacy), "deterministic");
        }
        assert_ne!(mistral_call_id("call_1"), mistral_call_id("call_2"));
        // Order is kept for engines that sort tool messages by id.
        assert!(mistral_call_id("call_0009") < mistral_call_id("call_0010"));
    }

    #[test]
    fn http_errors_are_prescriptive() {
        let err = classify_http(400, "the prompt is too long for context", "m").unwrap();
        assert_eq!(err.class, ErrorClass::ContextTooSmall);
        assert!(err.message.contains("Raise the engine context"));
        let err = classify_http(401, "unauthorized", "m").unwrap();
        assert_eq!(err.class, ErrorClass::Auth);
        let err = classify_http(400, "tools are not supported without --jinja", "m").unwrap();
        assert!(err.message.contains("--jinja"));
    }

    #[test]
    fn reasoning_field_is_respected() {
        let delta = Delta {
            reasoning_content: Some("a".into()),
            reasoning: Some("b".into()),
            ..Delta::default()
        };
        assert_eq!(
            reasoning_text(&delta, Some("reasoning")).as_deref(),
            Some("b")
        );
        assert_eq!(
            reasoning_text(&delta, Some("reasoning_content")).as_deref(),
            Some("a")
        );
        assert_eq!(reasoning_text(&delta, None).as_deref(), Some("a"));
        let thinking = Delta {
            thinking: Some("t".into()),
            ..Delta::default()
        };
        assert_eq!(reasoning_text(&thinking, None).as_deref(), Some("t"));
        assert_eq!(
            reasoning_text(&thinking, Some("reasoning")).as_deref(),
            Some("t"),
            "a configured field that is absent falls back to the others"
        );
        let both = Delta {
            reasoning: Some("r".into()),
            thinking: Some("t".into()),
            ..Delta::default()
        };
        assert_eq!(
            reasoning_text(&both, Some("thinking")).as_deref(),
            Some("t")
        );
        assert_eq!(reasoning_text(&both, None).as_deref(), Some("r"));
    }

    #[test]
    fn stream_options_detection() {
        assert!(mentions_stream_options("unknown field stream_options"));
        assert!(!mentions_stream_options("bad temperature"));
    }

    #[test]
    fn provider_url_is_built_once() {
        let p = provider();
        assert_eq!(p.url(), "http://127.0.0.1:8080/v1/chat/completions");
    }

    #[test]
    fn endpoint_with_v1_suffix_is_not_doubled() {
        let config = ModelConfig {
            endpoint: "http://model-host:8088/v1/".into(),
            ..ModelConfig::default()
        };
        let p = OpenAiCompatProvider::new(&config, "qwen3-coder").unwrap();
        assert_eq!(p.url(), "http://model-host:8088/v1/chat/completions");
        assert_eq!(p.base_url(), "http://model-host:8088/v1");
    }

    #[test]
    fn a_body_without_choices_is_an_error_not_an_empty_answer() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut yielded = false;
        let error = provider()
            .handle_full_body("{}", &request(vec![]), &tx, &mut yielded)
            .unwrap_err();
        assert_eq!(error.class, ErrorClass::Parse);
        provider()
            .handle_full_body(
                r#"{"choices":[{"message":{"content":"ok"}}]}"#,
                &request(vec![]),
                &tx,
                &mut yielded,
            )
            .unwrap();
    }
}
