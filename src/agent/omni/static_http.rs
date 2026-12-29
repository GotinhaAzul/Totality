//! Explicit static-file native HTTP turns. No automatic retries, redirects,
//! raw logs, model discovery guesses, media history or auxiliary describer.
use super::*;
use crate::media::realtime_files::{StaticMedia, load_static_file};
use crate::provider::{Engine, Usage, endpoint_urls};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Client, RequestBuilder, StatusCode};
use std::collections::{HashMap, HashSet};

const MAX_META: usize = 512 * 1024;
const MAX_REPLY: usize = 2 * 1024 * 1024;
const MAX_TEXT_REQUEST: usize = 2 * 1024 * 1024;

struct StaticEndpoint {
    client: Client,
    urls: crate::provider::EndpointUrls,
}
impl StaticEndpoint {
    fn new(endpoint: &str, timeout: Duration) -> Result<Self, ProviderError> {
        let url =
            url::Url::parse(endpoint).map_err(|_| failure("Invalid static media endpoint."))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path().trim_end_matches('/').ends_with("/realtime")
        {
            return Err(failure(
                "Static media needs a validated HTTP(S) API base, not a WebSocket or URL with credentials.",
            ));
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(10))
            .timeout(timeout.clamp(Duration::from_secs(1), Duration::from_secs(240)))
            .build()
            .map_err(|_| failure("Static media HTTP initialization failed."))?;
        Ok(Self {
            client,
            urls: endpoint_urls(endpoint),
        })
    }
    async fn complete(
        &self,
        body: Value,
        req: &ChatRequest,
        seen: &HashSet<String>,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<CheckedReply, ProviderError> {
        let post = self
            .client
            .post(format!("{}/chat/completions", self.urls.api))
            .json(&body);
        drop(body);
        let reply = bounded_json(post, key, MAX_REPLY, cancel).await?;
        checked_reply(&reply, req, seen)
    }
    async fn verify(
        &self,
        model: &str,
        media: &StaticMedia,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<(), ProviderError> {
        let props = self
            .client
            .get(format!("{}/props", self.urls.root))
            .query(&[("model", model)]);
        let list = self.client.get(format!("{}/models", self.urls.api));
        let (props, listing) = tokio::try_join!(
            bounded_json(
                props.timeout(Duration::from_secs(10)),
                key,
                MAX_META,
                cancel
            ),
            bounded_json(list.timeout(Duration::from_secs(10)), key, MAX_META, cancel)
        )?;
        let exact = listing["data"]
            .as_array()
            .is_some_and(|a| a.iter().filter(|m| m["id"].as_str() == Some(model)).count() == 1);
        if model.is_empty()
            || !exact
            || props["model_alias"].as_str() != Some(model)
            || (media.video
                && props.pointer("/modalities/video").and_then(Value::as_bool) != Some(true))
            || (media.has_audio
                && props.pointer("/modalities/audio").and_then(Value::as_bool) != Some(true))
        {
            return Err(failure(
                "No file was sent: the selected llama.cpp alias must confirm every input modality via /props and /v1/models.",
            ));
        }
        Ok(())
    }
}

async fn bounded_json(
    req: RequestBuilder,
    key: &str,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<Value, ProviderError> {
    let req = if key.is_empty() {
        req
    } else {
        req.bearer_auth(key)
    };
    tokio::select! {
        biased;
        _=cancel.cancelled()=>Err(cancelled()),
        result=async {
            let mut res=req.send().await.map_err(|_|failure("Static media HTTP request failed; not retried."))?;
            if res.status()!=StatusCode::OK {
                // Errors can echo the request. Never show or log the body.
                return Err(failure(format!("Static media request returned HTTP {}; not retried.",res.status().as_u16())));
            }
            if res.content_length().is_some_and(|n|n>limit as u64) {return Err(failure("Static media response exceeds limit."));}
            let mut bytes=Vec::new();
            while let Some(chunk)=res.chunk().await.map_err(|_|failure("Static media HTTP response interrupted; not retried."))? {
                if chunk.len()>limit-bytes.len(){return Err(failure("Static media response exceeds limit."));}
                bytes.extend_from_slice(&chunk);
            }
            serde_json::from_slice(&bytes).map_err(|_|failure("Invalid static media JSON response; not retried."))
        }=>result
    }
}

fn request_body(
    req: &ChatRequest,
    selected: Option<(StaticMedia, &str)>,
    window: u32,
) -> Result<Value, ProviderError> {
    // In particular don't let extra_body replace messages/tools, add an
    // outbound URL, select another model, or enable an external service.
    if req
        .extra_body
        .as_ref()
        .is_some_and(|v| !v.is_null() && !v.as_object().is_some_and(|m| m.is_empty()))
        || req
            .messages
            .iter()
            .any(|m| matches!(m,ChatMessage::User{images,..} if !images.is_empty()))
    {
        return Err(failure(
            "Static inspection excludes extra request fields and previous image attachments. No file was sent.",
        ));
    }
    let mut body = crate::provider::openai::build_body(req, false)?;
    body["stream"] = json!(false);
    // Native HTTP text result. This route does not synthesize speech.
    body["modalities"] = json!(["text"]);
    let text_len = serde_json::to_vec(&body)
        .map_err(|_| failure("Cannot serialize static request."))?
        .len();
    let cost = selected.as_ref().map_or(0, |(m, _)| {
        m.seconds.saturating_mul(if m.video { 4096 } else { 256 })
    });
    if text_len > MAX_TEXT_REQUEST
        || text_len
            .div_ceil(2)
            .saturating_add(cost)
            .saturating_add(req.max_tokens as usize)
            > window as usize
    {
        return Err(failure(
            "Static file/history exceeds this context budget; shorten the clip or compact chat. No file was sent.",
        ));
    }
    if let Some((m, anchor)) = selected {
        let messages = body["messages"]
            .as_array_mut()
            .ok_or_else(|| failure("Missing static request messages."))?;
        let last = messages
            .last_mut()
            .ok_or_else(|| failure("Missing static user request."))?;
        let Some(s) = last["content"].as_str().filter(|_| last["role"] == "user") else {
            return Err(failure("Missing selected static user input."));
        };
        // Runtime budget/reminder blocks may be appended to the user turn;
        // match a complete selected prompt rather than any substring.
        let selected = s == anchor
            || s.starts_with(&format!("{anchor}\n"))
            || s.ends_with(&format!("\n{anchor}"))
            || s.contains(&format!("\n{anchor}\n"));
        if !selected {
            return Err(failure(
                "File selection no longer matches the current user request.",
            ));
        }
        let text = s.to_owned();
        let (ty, mime) = if m.video {
            ("input_video", "video/webm")
        } else {
            ("input_audio", "audio/wav")
        };
        let mut url = String::with_capacity(32 + m.bytes.len().div_ceil(3) * 4);
        url.push_str("data:");
        url.push_str(mime);
        url.push_str(";base64,");
        STANDARD.encode_string(&m.bytes, &mut url);
        let mut part = json!({"type":ty});
        part[ty] = json!({"data":""});
        part[ty]["data"] = Value::String(url);
        last["content"] = Value::Array(vec![json!({"type":"text","text":text}), part]);
    }
    Ok(body)
}

/// Common HTTP serialization may normalize IDs. Restore only verified
/// durable→wire bindings for this turn on *both* sides of the tool exchange.
fn restore_static_receipts(
    body: &mut Value,
    req: &ChatRequest,
    bindings: &HashMap<String, String>,
) -> Result<(), ProviderError> {
    if bindings.is_empty() {
        return Ok(());
    }
    let Some(messages) = body["messages"].as_array_mut() else {
        return Err(failure("Invalid static continuation."));
    };
    let mut source = req
        .messages
        .iter()
        .filter(|m| !matches!(m, ChatMessage::System { .. }));
    let mut emitted = HashSet::new();
    for wire in messages.iter_mut().filter(|m| m["role"] != "system") {
        let original = source
            .next()
            .ok_or_else(|| failure("Static HTTP history shape changed."))?;
        if wire["role"] != original.role() {
            return Err(failure("Static HTTP history roles changed."));
        }
        match original {
            ChatMessage::Assistant { tool_calls, .. } if !tool_calls.is_empty() => {
                let entries = wire["tool_calls"]
                    .as_array_mut()
                    .filter(|a| a.len() == tool_calls.len())
                    .ok_or_else(|| failure("Static HTTP call list changed."))?;
                for (entry, call) in entries.iter_mut().zip(tool_calls) {
                    if let Some(native) = bindings.get(&call.id) {
                        entry["id"] = json!(native);
                    }
                    let id = entry["id"]
                        .as_str()
                        .ok_or_else(|| failure("Missing static continuation ID."))?;
                    if !emitted.insert(id.to_owned()) {
                        return Err(failure(
                            "Ambiguous static tool-call ID in history; no receipt sent.",
                        ));
                    }
                }
            }
            ChatMessage::Tool { call_id, .. } => {
                if let Some(native) = bindings.get(call_id) {
                    wire["tool_call_id"] = json!(native);
                }
            }
            _ => {}
        }
    }
    if source.next().is_some() {
        return Err(failure("Static HTTP history shape changed."));
    }
    Ok(())
}

struct CheckedReply {
    text: String,
    calls: Vec<ToolCall>,
    usage: Option<Usage>,
}
fn checked_reply(
    v: &Value,
    req: &ChatRequest,
    seen: &HashSet<String>,
) -> Result<CheckedReply, ProviderError> {
    let Some([choice]) = v["choices"].as_array().map(Vec::as_slice) else {
        return Err(failure(
            "Static endpoint must return exactly one completed reply.",
        ));
    };
    if v.get("error").is_some_and(|v| !v.is_null())
        || v["model"].as_str() != Some(req.model.as_str())
        || choice["message"]["role"] != "assistant"
        || v["truncated"] == true
        || v["context_shift"].as_u64().is_some_and(|n| n > 0)
        || v["context_shift"] == true
    {
        return Err(failure(
            "Static endpoint reported a different model, invalid message, or truncated context.",
        ));
    }
    let msg = &choice["message"];
    let text = match &msg["content"] {
        Value::String(s) if s.len() <= MAX_RESPONSE_TEXT_BYTES => s.clone(),
        Value::Null => String::new(),
        _ => return Err(failure("Invalid static text response.")),
    };
    let wire = match msg.get("tool_calls") {
        None | Some(Value::Null) => &[][..],
        Some(Value::Array(a)) if a.len() <= 32 => a.as_slice(),
        _ => return Err(failure("Invalid static tool batch.")),
    };
    let stop = choice["finish_reason"].as_str();
    if (wire.is_empty()
        && (stop != Some("stop")
            || text.trim().is_empty()
            || req.tool_choice.as_deref() == Some("required")))
        || (!wire.is_empty()
            && (stop != Some("tool_calls")
                || req.tool_choice.as_deref() == Some("none")
                || req.parallel_tool_calls == Some(false) && wire.len() > 1))
        || seen.len() + wire.len() > 4096
        || msg.get("audio").is_some_and(|a| !a.is_null())
    {
        return Err(failure(
            "Static reply was incomplete or contradicted its requested modality/tool policy; nothing was dispatched.",
        ));
    }
    let mut ids = HashSet::new();
    let mut calls = Vec::new();
    for item in wire {
        let id = item["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control))
            .ok_or_else(|| failure("Invalid static tool ID."))?;
        let name = item["function"]["name"]
            .as_str()
            .ok_or_else(|| failure("Missing static tool name."))?;
        if item["type"] != "function"
            || !ids.insert(id)
            || seen.contains(id)
            || !req.tools.iter().any(|s| s.name == name)
            || req
                .tool_choice
                .as_deref()
                .is_some_and(|s| s != "required" && s != "auto" && s != name)
        {
            return Err(failure(
                "Static tool name/ID does not match the advertised surface.",
            ));
        }
        let raw = item["function"]["arguments"]
            .as_str()
            .filter(|s| s.len() <= 128 * 1024)
            .ok_or_else(|| failure("Invalid static tool arguments."))?;
        let arguments = serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| failure("Static tool arguments must be a complete JSON object."))?;
        calls.push(ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        });
    }
    let usage = v
        .get("usage")
        .filter(|u| u.is_object())
        .map(|u| serde_json::from_value(u.clone()))
        .transpose()
        .map_err(|_| failure("Invalid static usage."))?;
    Ok(CheckedReply { text, calls, usage })
}

impl OmniTurnProvider {
    pub(super) async fn chat_static_file(
        &self,
        mut req: ChatRequest,
        tx: &mpsc::UnboundedSender<StreamItem>,
        cancel: &CancellationToken,
        state: &mut DriverState,
    ) -> Result<(), ProviderError> {
        if state.closed || cancel.is_cancelled() {
            return Err(cancelled());
        }
        if self.protocol != OmniProtocol::LlamaCpp
            || self.model != req.model
            || req.model.is_empty()
        {
            return Err(failure("Static media endpoint/model changed; no replay."));
        }
        let http = StaticEndpoint::new(&self.endpoint, self.idle_timeout)?;
        let mut anchor = String::new();
        let selected = if let Some(input) = state.initial.take() {
            let OmniInput::InspectFile { path, question } = input else {
                return Err(failure("Missing explicit static file selection."));
            };
            anchor = format!("[Selected local media; not retained in this session]\n{question}");
            let media = load_static_file(&path, self.capture_seconds, cancel)
                .await
                .map_err(|e| failure(format!("Static file preparation: {e}")))?;
            http.verify(&req.model, &media, &self.api_key, cancel)
                .await?;
            Some(media)
        } else {
            // The stateless follow-up uses the normal serialized tool transcript
            // but does not re-open the file or retain any media to resend.
            let pending = state
                .pending
                .take()
                .ok_or_else(|| failure("Static file request cannot be retried."))?;
            validate_static_continuation(&req.messages, &pending)?;
            None
        };
        req.engine = Engine::LlamaCpp;
        let mut body = request_body(
            &req,
            selected.map(|m| (m, anchor.as_str())),
            self.context_window,
        )?;
        restore_static_receipts(&mut body, &req, &state.static_receipts)?;
        let checked = http
            .complete(body, &req, &state.static_call_ids, &self.api_key, cancel)
            .await?;
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        if let Some(usage) = checked.usage {
            emit(tx, StreamEvent::Usage(usage))?;
        }
        if !checked.text.is_empty() {
            emit(tx, StreamEvent::Delta(checked.text))?;
        }
        for (i, c) in checked.calls.iter().enumerate() {
            state.static_call_ids.insert(c.id.clone());
            emit(
                tx,
                StreamEvent::ToolCallDelta {
                    index: i,
                    id: Some(c.id.clone()),
                    name: Some(c.name.clone()),
                    arguments: Some(c.arguments.to_string()),
                },
            )?;
        }
        emit(
            tx,
            StreamEvent::Finish(
                if checked.calls.is_empty() {
                    "stop"
                } else {
                    "tool_calls"
                }
                .into(),
            ),
        )?;
        state.pending = Some(PendingReply {
            calls: checked.calls,
            assistant: None,
        });
        Ok(())
    }
}

#[cfg(test)]
#[path = "static_http_tests.rs"]
mod tests;
