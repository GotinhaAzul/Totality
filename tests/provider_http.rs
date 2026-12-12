//! Integration tests for the OpenAI-compatible provider against a scripted SSE
//! server. No real model or network.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::State as AxumState;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use bytes::Bytes;
use futures_util::stream;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use totality::config::ModelConfig;
use totality::provider::{
    ChatMessage, ChatRequest, Completion, ErrorClass, OpenAiCompatProvider, StreamEvent, ToolCall,
    Usage, collect_stream, fold_stream,
};

#[derive(Clone)]
struct Script {
    status: u16,
    body: String,
    chunked: bool,
}

#[derive(Clone, Default)]
struct FakeState {
    requests: Arc<Mutex<Vec<serde_json::Value>>>,
    /// The exact bytes of every request, for prefix comparisons.
    bodies: Arc<Mutex<Vec<String>>>,
    script: Arc<Mutex<VecDeque<Script>>>,
}

async fn chat(AxumState(state): AxumState<FakeState>, body: String) -> Response {
    let value: serde_json::Value = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
    state.bodies.lock().unwrap().push(body);
    state.requests.lock().unwrap().push(value);
    let script = state.script.lock().unwrap().pop_front();
    let Some(script) = script else {
        return Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("no script left"))
            .unwrap();
    };
    let mut builder = Response::builder().status(script.status);
    // A body that is one JSON object is a non-streamed completion.
    let content_type = if script.body.trim_start().starts_with('{') {
        "application/json"
    } else {
        "text/event-stream"
    };
    builder = builder.header(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if script.chunked {
        let bytes = script.body.into_bytes();
        let chunks: Vec<Result<Bytes, Infallible>> = bytes
            .chunks(7)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        builder
            .body(Body::from_stream(stream::iter(chunks)))
            .unwrap()
    } else {
        builder.body(Body::from(script.body)).unwrap()
    }
}

async fn models() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )
        .body(Body::from(
            r#"{"object":"list","data":[{"id":"test-model","object":"model"}]}"#,
        ))
        .unwrap()
}

async fn spawn() -> (String, FakeState) {
    let state = FakeState::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/models", axum::routing::get(models))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{address}"), state)
}

fn provider(base: &str) -> OpenAiCompatProvider {
    let config = ModelConfig {
        endpoint: base.to_string(),
        ..ModelConfig::default()
    };
    OpenAiCompatProvider::new(&config, "test-model").unwrap()
}

fn request() -> ChatRequest {
    ChatRequest {
        model: "test-model".into(),
        messages: vec![ChatMessage::User {
            content: "hi".into(),
            images: Vec::new(),
        }],
        tools: vec![totality::provider::ToolSpec {
            name: "read".into(),
            description: "read a file".into(),
            parameters: serde_json::json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        }],
        tool_choice: Some("auto".into()),
        parallel_tool_calls: None,
        samplers: totality::provider::SamplerSettings {
            temperature: Some(0.2),
            top_p: Some(0.95),
            ..Default::default()
        },
        engine: totality::provider::Engine::Generic,
        response_schema: None,
        max_tokens: 128,
        stop: vec![],
        extra_body: None,
        include_usage: true,
        reasoning_field: None,
    }
}

const SSE_OK: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"pa\"}}]}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"th\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
    "data: [DONE]\n\n",
);

#[tokio::test]
async fn streams_text_reasoning_tool_calls_and_usage() {
    let (base, state) = spawn().await;
    state.script.lock().unwrap().push_back(Script {
        status: 200,
        body: SSE_OK.into(),
        chunked: true,
    });
    let events = collect_stream(&provider(&base), request(), CancellationToken::new()).await;
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut arguments = String::new();
    let mut usage = None;
    let mut finish = None;
    for event in events {
        match event.expect("stream item") {
            StreamEvent::Delta(delta) => text.push_str(&delta),
            StreamEvent::ReasoningDelta(delta) => reasoning.push_str(&delta),
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments: fragment,
            } => {
                assert_eq!(index, 0);
                assert!(id.is_none() || id.as_deref() == Some("call_1"));
                assert!(name.is_none() || name.as_deref() == Some("read"));
                if let Some(fragment) = fragment {
                    arguments.push_str(&fragment);
                }
            }
            StreamEvent::Usage(value) => usage = Some(value),
            StreamEvent::Finish(reason) => finish = Some(reason),
        }
    }
    assert_eq!(text, "Hello");
    assert_eq!(reasoning, "think");
    assert_eq!(arguments, "{\"path\":\"a.rs\"}");
    assert_eq!(usage.unwrap().total_tokens, 15);
    assert_eq!(finish.as_deref(), Some("tool_calls"));

    let requests = state.requests.lock().unwrap();
    let sent = &requests[0];
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["stream_options"]["include_usage"], true);
    assert_eq!(sent["tools"][0]["function"]["name"], "read");
    assert_eq!(sent["messages"][0]["role"], "user");
}

fn tool_deltas(
    events: Vec<Result<StreamEvent, totality::provider::ProviderError>>,
) -> Vec<(usize, Option<String>, Option<String>, String)> {
    events
        .into_iter()
        .filter_map(|event| match event.expect("stream item") {
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments,
            } => Some((index, id, name, arguments.unwrap_or_default())),
            _ => None,
        })
        .collect()
}

fn request_with(system: &str, user: &str) -> ChatRequest {
    let mut request = request();
    request.messages = vec![
        ChatMessage::System {
            content: system.into(),
        },
        ChatMessage::User {
            content: user.into(),
            images: Vec::new(),
        },
    ];
    request
}

/// Two consecutive requests must agree byte-for-byte on everything before the
/// conversation: the model fields, the leading system message, and the tool
/// schemas. This is the prefix a local engine can keep in its KV cache.
#[tokio::test]
async fn consecutive_requests_share_the_prefix_up_to_the_conversation() {
    let (base, state) = spawn().await;
    for _ in 0..2 {
        state.script.lock().unwrap().push_back(Script {
            status: 200,
            body: "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n"
                .into(),
            chunked: false,
        });
    }
    let provider = provider(&base);
    let prompt = "# Stable system prompt\n\n## Operating rules\n\n- Inspect before acting.";
    for user in ["first question", "second question"] {
        let events = collect_stream(
            &provider,
            request_with(prompt, user),
            CancellationToken::new(),
        )
        .await;
        assert!(
            events.iter().all(Result::is_ok),
            "stream failed: {events:?}"
        );
    }

    let bodies = state.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    let first = bodies[0].as_bytes();
    let second = bodies[1].as_bytes();
    let common = first
        .iter()
        .zip(second)
        .take_while(|(left, right)| left == right)
        .count();

    let system = serde_json::to_string(&serde_json::json!({"role": "system", "content": prompt}))
        .expect("system message json");
    let system_end = first
        .windows(system.len())
        .position(|window| window == system.as_bytes())
        .expect("the system message is on the wire")
        + system.len();
    assert!(
        common >= system_end,
        "the requests diverged at {common}, inside the system prefix ending at {system_end}"
    );
    assert!(first[common..].starts_with(b"first question"));
    assert!(second[common..].starts_with(b"second question"));

    let first_body: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let second_body: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
    assert_eq!(
        first_body["tools"], second_body["tools"],
        "tool order and schema bytes must not drift between requests"
    );
    assert_eq!(first_body["tools"][0]["function"]["name"], "read");
}

async fn tool_stream(body: &str) -> Vec<(usize, Option<String>, Option<String>, String)> {
    let (base, state) = spawn().await;
    state.script.lock().unwrap().push_back(Script {
        status: 200,
        body: body.into(),
        chunked: true,
    });
    let events = collect_stream(&provider(&base), request(), CancellationToken::new()).await;
    tool_deltas(events)
}

#[tokio::test]
async fn indexless_calls_in_separate_chunks_stay_separate() {
    let calls = tool_stream(concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_a\",\"function\":{\"name\":\"read\",\"arguments\":\"{}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_b\",\"function\":{\"name\":\"write\",\"arguments\":\"{}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    ))
    .await;
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0].0, 0);
    assert_eq!(calls[1].0, 1);
    assert_eq!(calls[0].2.as_deref(), Some("read"));
    assert_eq!(calls[1].2.as_deref(), Some("write"));
}

#[tokio::test]
async fn indexless_id_name_chunk_then_arguments_stay_one_call() {
    let calls = tool_stream(concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_a\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"pa\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"th\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    ))
    .await;
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls.iter().all(|call| call.0 == 0));
    assert_eq!(calls[0].2.as_deref(), Some("read"));
    let args: String = calls.iter().map(|call| call.3.as_str()).collect();
    assert_eq!(args, "{\"path\":\"a.rs\"}");
}

#[tokio::test]
async fn indexless_different_ids_open_new_calls() {
    let calls = tool_stream(concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_a\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_b\",\"function\":{\"name\":\"write\",\"arguments\":\"{\\\"path\\\":\\\"b.rs\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    ))
    .await;
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_ne!(calls[0].0, calls[1].0);
    assert_eq!(calls[0].1.as_deref(), Some("call_a"));
    assert_eq!(calls[1].1.as_deref(), Some("call_b"));
}

#[tokio::test]
async fn a_duplicate_engine_id_with_a_new_name_does_not_merge_calls() {
    let calls = tool_stream(concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_1\",\"function\":{\"name\":\"write\",\"arguments\":\"{\\\"path\\\":\\\"b.rs\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    ))
    .await;
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_ne!(calls[0].0, calls[1].0);
    assert_eq!(calls[0].2.as_deref(), Some("read"));
    assert_eq!(calls[1].2.as_deref(), Some("write"));
}

#[tokio::test]
async fn an_explicit_duplicate_engine_id_with_a_new_name_opens_a_new_call() {
    let calls = tool_stream(concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"write\",\"arguments\":\"{\\\"path\\\":\\\"b.rs\\\"}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    ))
    .await;
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_ne!(calls[0].0, calls[1].0);
    assert_eq!(calls[0].2.as_deref(), Some("read"));
    assert_eq!(calls[1].2.as_deref(), Some("write"));
}

#[tokio::test]
async fn a_call_split_across_many_chunks_reassembles() {
    let arguments = r#"{"path":"a.rs","content":"fn main() { println!(\"hi\"); }\n"}"#;
    let mut body = String::new();
    for (position, piece) in arguments
        .as_bytes()
        .chunks(arguments.len().div_ceil(20))
        .enumerate()
    {
        let chunk = if position == 0 {
            serde_json::json!({
                "choices": [{"delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "function": {"name": "write", "arguments": String::from_utf8_lossy(piece)}
                }]}}]
            })
        } else {
            serde_json::json!({
                "choices": [{"delta": {"tool_calls": [{
                    "index": 0,
                    "function": {"arguments": String::from_utf8_lossy(piece)}
                }]}}]
            })
        };
        body.push_str("data: ");
        body.push_str(&chunk.to_string());
        body.push_str("\n\n");
    }
    body.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n");
    body.push_str("data: [DONE]\n\n");
    let calls = tool_stream(&body).await;
    assert!(calls.iter().all(|call| call.0 == 0), "{calls:?}");
    let reassembled: String = calls.iter().map(|call| call.3.as_str()).collect();
    assert_eq!(reassembled, arguments);
    assert_eq!(
        calls.iter().filter(|call| call.2.is_some()).count(),
        1,
        "the function name must arrive once"
    );
}

#[tokio::test]
async fn clean_sse_eof_without_a_completion_marker_is_a_connection_error() {
    let (base, state) = spawn().await;
    state.script.lock().unwrap().push_back(Script {
        status: 200,
        body: "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n".into(),
        chunked: true,
    });
    let events = collect_stream(&provider(&base), request(), CancellationToken::new()).await;
    assert!(matches!(&events[0], Ok(StreamEvent::Delta(text)) if text == "partial"));
    let error = events.last().unwrap().as_ref().unwrap_err();
    assert_eq!(error.class, ErrorClass::Connection);
    assert!(error.message.contains("incomplete"), "{error:?}");
    assert_eq!(state.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn finish_reason_without_done_accepts_usage_at_clean_eof() {
    let (base, state) = spawn().await;
    state.script.lock().unwrap().push_back(Script {
        status: 200,
        body: concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}",
        ).into(),
        chunked: true,
    });
    let events = collect_stream(&provider(&base), request(), CancellationToken::new()).await;
    assert!(events.iter().all(Result::is_ok), "{events:?}");
    assert!(
        matches!(events.last().unwrap(), Ok(StreamEvent::Usage(usage)) if usage.completion_tokens == 2)
    );
}

#[tokio::test]
async fn in_stream_error_aborts_with_the_server_message() {
    let (base, state) = spawn().await;
    state.script.lock().unwrap().push_back(Script {
        status: 200,
        body: concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"par\"}}]}\n\n",
            "data: {\"error\":{\"message\":\"CUDA out of memory\",\"type\":\"server_error\"}}\n\n",
            "data: [DONE]\n\n",
        )
        .into(),
        chunked: true,
    });
    let events = collect_stream(&provider(&base), request(), CancellationToken::new()).await;
    let error = events
        .into_iter()
        .find_map(|event| event.err())
        .expect("stream error");
    assert_eq!(error.class, ErrorClass::BadRequest);
    assert_eq!(error.message, "CUDA out of memory");
}

#[tokio::test]
async fn retries_without_stream_options_when_rejected() {
    let (base, state) = spawn().await;
    {
        let mut script = state.script.lock().unwrap();
        script.push_back(Script {
            status: 400,
            body: "{\"error\":\"unknown field stream_options\"}".into(),
            chunked: false,
        });
        script.push_back(Script {
            status: 200,
            body: "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n"
                .into(),
            chunked: false,
        });
    }
    let events = collect_stream(&provider(&base), request(), CancellationToken::new()).await;
    let text: String = events
        .into_iter()
        .filter_map(|event| match event.unwrap() {
            StreamEvent::Delta(delta) => Some(delta),
            _ => None,
        })
        .collect();
    assert_eq!(text, "ok");
    let requests = state.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].get("stream_options").is_none());
}

#[tokio::test]
async fn tool_rejection_names_engine_flags() {
    let (base, state) = spawn().await;
    state.script.lock().unwrap().push_back(Script {
        status: 400,
        body: "tools are not supported; start the server with --jinja".into(),
        chunked: false,
    });
    let events = collect_stream(&provider(&base), request(), CancellationToken::new()).await;
    let error = events
        .into_iter()
        .find_map(|event| event.err())
        .expect("an error");
    assert_eq!(error.class, ErrorClass::BadRequest);
    assert!(error.message.contains("--jinja"), "{}", error.message);
}

#[tokio::test]
async fn malformed_sse_is_a_parse_error() {
    let (base, state) = spawn().await;
    state.script.lock().unwrap().push_back(Script {
        status: 200,
        body: "data: this is not json\n\ndata: [DONE]\n\n".into(),
        chunked: true,
    });
    let events = collect_stream(&provider(&base), request(), CancellationToken::new()).await;
    let error = events
        .into_iter()
        .find_map(|event| event.err())
        .expect("an error");
    assert_eq!(error.class, ErrorClass::Parse);
}

#[tokio::test]
async fn sampler_fields_are_lowered_per_engine_and_unsupported_ones_are_omitted() {
    use totality::provider::{Engine, SamplerField, SamplerSettings};

    async fn sent_body(engine: Engine) -> serde_json::Value {
        let (base, state) = spawn().await;
        state.script.lock().unwrap().push_back(Script {
            status: 200,
            body: SSE_OK.into(),
            chunked: false,
        });
        let mut req = request();
        req.engine = engine;
        req.samplers = SamplerSettings {
            temperature: Some(0.2),
            top_p: Some(0.95),
            min_p: Some(0.05),
            repeat_penalty: Some(1.05),
            dry_multiplier: Some(0.8),
            xtc_probability: Some(0.0),
            seed: Some(7),
            ..Default::default()
        };
        let events = collect_stream(&provider(&base), req, CancellationToken::new()).await;
        assert!(
            events.iter().all(|event| event.is_ok()),
            "stream should finish"
        );
        let requests = state.requests.lock().unwrap();
        requests[0].clone()
    }

    // llama.cpp accepts min_p and spells the penalty repeat_penalty.
    let llama = sent_body(Engine::LlamaCpp).await;
    assert_eq!(llama["min_p"], 0.05);
    assert_eq!(llama["repeat_penalty"], 1.05);
    assert_eq!(llama["dry_multiplier"], 0.8);
    assert!(llama.get("repetition_penalty").is_none());

    // vLLM accepts min_p and spells the penalty repetition_penalty; DRY and
    // XTC are llama.cpp-only and must not be sent.
    let vllm = sent_body(Engine::Vllm).await;
    assert_eq!(vllm["min_p"], 0.05);
    assert_eq!(vllm["repetition_penalty"], 1.05);
    assert!(vllm.get("dry_multiplier").is_none());
    assert!(vllm.get("xtc_probability").is_none());

    // Ollama's OpenAI-compatible API does not take min_p: the body omits it.
    let ollama = sent_body(Engine::Ollama).await;
    assert!(ollama.get("min_p").is_none());
    assert_eq!(ollama["repeat_penalty"], 1.05);
    let settings = SamplerSettings {
        min_p: Some(0.05),
        ..Default::default()
    };
    assert_eq!(
        settings.unsupported(Engine::Ollama),
        vec![SamplerField::MinP]
    );
    assert!(settings.warnings(Engine::Ollama)[0].contains("min_p"));
}

#[tokio::test]
async fn tool_conformance_probe_classifies_every_outcome_against_fixture_servers() {
    use axum::routing::get;
    use totality::provider::probe::{
        ToolProbeOutcome, probe_tool_conformance, tool_probe_metadata,
    };

    async fn probe_fixture(
        props: Option<&'static str>,
        status: u16,
        body: &'static str,
    ) -> (totality::provider::probe::ToolProbe, serde_json::Value) {
        let state = FakeState::default();
        let chat_state = state.clone();
        let mut app = Router::new().route(
            "/v1/chat/completions",
            post(move |request_body: String| {
                let state = chat_state.clone();
                async move {
                    let value: serde_json::Value =
                        serde_json::from_str(&request_body).unwrap_or(serde_json::Value::Null);
                    state.requests.lock().unwrap().push(value);
                    Response::builder()
                        .status(StatusCode::from_u16(status).unwrap())
                        .header(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        )
                        .body(Body::from(body))
                        .unwrap()
                }
            }),
        );
        if let Some(props) = props {
            app = app.route(
                "/props",
                get(move || async move { axum::Json(serde_json::json!({"chat_template": props})) }),
            );
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base = format!("http://{address}");
        let provider = provider(&base);
        let metadata = tool_probe_metadata(&provider).await;
        let probe = probe_tool_conformance(&provider, &metadata)
            .await
            .expect("probe result");
        let request = state
            .requests
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("probe request recorded");
        (probe, request)
    }

    let native_body = r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"probe_echo","arguments":"{\"value\":\"ok\"}"}}]}}]}"#;
    let prose_body =
        r#"{"choices":[{"message":{"role":"assistant","content":"I would call probe_echo."}}]}"#;
    let empty_body =
        r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[]}}]}"#;

    let (native, request) = probe_fixture(Some("tool-aware template"), 200, native_body).await;
    assert_eq!(native.outcome, ToolProbeOutcome::NativeOk);
    assert!(native.native());
    assert_eq!(native.mode, "native");
    assert_eq!(request["tool_choice"]["function"]["name"], "probe_echo");
    assert_eq!(
        request["tools"][0]["function"]["parameters"]["required"],
        serde_json::json!(["value"])
    );
    assert_eq!(request["stream"], false);

    let (prose, _) = probe_fixture(Some("tool-aware template"), 200, prose_body).await;
    assert_eq!(prose.outcome, ToolProbeOutcome::ProseFallback);
    assert_eq!(prose.mode, "repair");
    assert!(prose.warning().is_some());

    let (dropped, _) = probe_fixture(Some("plain chat template"), 200, prose_body).await;
    assert_eq!(dropped.outcome, ToolProbeOutcome::ToolsDropped);
    assert_eq!(dropped.mode, "repair");

    let (empty, _) = probe_fixture(Some("tool-aware template"), 200, empty_body).await;
    assert_eq!(empty.outcome, ToolProbeOutcome::EmptyCall);
    assert_eq!(empty.mode, "repair");

    let (rejected, _) = probe_fixture(None, 400, r#"{"error":"tools not supported"}"#).await;
    assert_eq!(rejected.outcome, ToolProbeOutcome::Rejected400);
    assert!(rejected.message.contains("--enable-auto-tool-choice"));
    assert!(rejected.message.contains("--tool-call-parser"));
}

#[tokio::test]
async fn structured_schema_uses_each_engine_dialect_and_never_sends_strict_with_tools() {
    use totality::provider::StructuredMode;
    use totality::provider::structured::plan;

    let schema = serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["answer"],
        "properties": {"answer": {"type": "string"}}
    });

    async fn chat_body(
        engine: totality::provider::Engine,
        schema: &serde_json::Value,
    ) -> serde_json::Value {
        let (base, state) = spawn().await;
        state.script.lock().unwrap().push_back(Script {
            status: 200,
            body: "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n"
                .into(),
            chunked: false,
        });
        let mut req = request();
        req.tools.clear();
        req.tool_choice = None;
        req.engine = engine;
        req.response_schema = Some(plan(engine, "reply", schema).expect("plan"));
        let events = collect_stream(&provider(&base), req, CancellationToken::new()).await;
        assert!(events.iter().all(|event| event.is_ok()));
        state.requests.lock().unwrap()[0].clone()
    }

    // llama.cpp gets the GBNF grammar.
    let llama = chat_body(totality::provider::Engine::LlamaCpp, &schema).await;
    let grammar = llama["grammar"].as_str().expect("grammar");
    assert!(grammar.contains("root ::="), "{grammar}");
    assert!(grammar.contains("\"answer\""), "{grammar}");

    // vLLM gets structured_outputs, not response_format.
    let vllm = chat_body(totality::provider::Engine::Vllm, &schema).await;
    assert_eq!(vllm["structured_outputs"]["json"]["type"], "object");
    assert!(vllm.get("response_format").is_none());

    // SGLang gets its response_format dialect.
    let sglang = chat_body(totality::provider::Engine::Sglang, &schema).await;
    assert_eq!(sglang["response_format"]["type"], "json_schema");
    assert_eq!(
        sglang["response_format"]["json_schema"]["schema"]["type"],
        "object"
    );

    // MLX has no grammar backend: the request carries no strict field and the
    // plan is a visible repair fallback.
    let mlx = chat_body(totality::provider::Engine::Mlx, &schema).await;
    assert!(mlx.get("grammar").is_none());
    assert!(mlx.get("response_format").is_none());
    assert!(mlx.get("structured_outputs").is_none());
    let mlx_plan = plan(totality::provider::Engine::Mlx, "reply", &schema).unwrap();
    assert_eq!(mlx_plan.mode, StructuredMode::Repair);
    assert!(mlx_plan.notice().unwrap().contains("repair"));

    // A strict schema plus tools on llama.cpp is refused before the request.
    let mut req = request();
    req.engine = totality::provider::Engine::LlamaCpp;
    req.response_schema =
        Some(plan(totality::provider::Engine::LlamaCpp, "reply", &schema).unwrap());
    let events = collect_stream(
        &provider("http://127.0.0.1:9"),
        req,
        CancellationToken::new(),
    )
    .await;
    let error = events
        .into_iter()
        .find_map(|event| event.err())
        .expect("refusal");
    assert_eq!(error.class, ErrorClass::BadRequest);
    assert!(error.message.contains("cannot combine tools[]"), "{error}");
    assert!(error.message.contains("llama.cpp"), "{error}");

    // The same combination is allowed on vLLM.
    let mut req = request();
    req.engine = totality::provider::Engine::Vllm;
    req.response_schema = Some(plan(totality::provider::Engine::Vllm, "reply", &schema).unwrap());
    let (base, state) = spawn().await;
    state.script.lock().unwrap().push_back(Script {
        status: 200,
        body: "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n".into(),
        chunked: false,
    });
    let events = collect_stream(&provider(&base), req, CancellationToken::new()).await;
    assert!(events.iter().all(|event| event.is_ok()));
    let sent = state.requests.lock().unwrap()[0].clone();
    assert_eq!(sent["structured_outputs"]["json"]["type"], "object");
    assert_eq!(sent["tools"][0]["function"]["name"], "read");
}

#[tokio::test]
async fn koboldcpp_grammar_endpoint_supplies_the_request_grammar() {
    use totality::provider::structured::{kobold_grammar, plan};

    let state = FakeState::default();
    let chat_state = state.clone();
    let app = Router::new()
        .route(
            "/api/extra/json_to_grammar",
            post(|| async {
                axum::Json(serde_json::json!({
                    "grammar": "root ::= \"from-kobold\""
                }))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move |body: String| {
                let state = chat_state.clone();
                async move {
                    let value: serde_json::Value =
                        serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                    state.requests.lock().unwrap().push(value);
                    Body::from(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
                    )
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let schema = serde_json::json!({"type": "object"});
    let grammar = kobold_grammar(&provider(&base), &schema)
        .await
        .expect("converted grammar");
    assert_eq!(grammar, "root ::= \"from-kobold\"");
    let mut structured =
        plan(totality::provider::Engine::KoboldCpp, "reply", &schema).expect("plan");
    structured.grammar = Some(grammar);

    let mut req = request();
    req.tools.clear();
    req.tool_choice = None;
    req.engine = totality::provider::Engine::KoboldCpp;
    req.response_schema = Some(structured);
    let events = collect_stream(&provider(&base), req, CancellationToken::new()).await;
    assert!(events.iter().all(|event| event.is_ok()));
    let sent = state.requests.lock().unwrap()[0].clone();
    assert_eq!(sent["grammar"], "root ::= \"from-kobold\"");
}

#[tokio::test]
async fn auth_failure_is_prescriptive() {
    let (base, state) = spawn().await;
    state.script.lock().unwrap().push_back(Script {
        status: 401,
        body: "unauthorized".into(),
        chunked: false,
    });
    let events = collect_stream(&provider(&base), request(), CancellationToken::new()).await;
    let error = events
        .into_iter()
        .find_map(|event| event.err())
        .expect("an error");
    assert_eq!(error.class, ErrorClass::Auth);
    assert!(error.message.contains("TOT_API_KEY"));
}

#[tokio::test]
async fn models_probe_lists_ids() {
    let (base, _state) = spawn().await;
    let models = totality::provider::probe::list_models(&provider(&base))
        .await
        .unwrap();
    assert_eq!(models, ["test-model"]);
}

async fn slow_chat() -> Response {
    let frames = stream::unfold(0u32, |step| async move {
        if step >= 8 {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let frame = if step == 7 {
            "data: [DONE]\n\n"
        } else {
            "data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n"
        };
        Some((
            Ok::<Bytes, Infallible>(Bytes::from_static(frame.as_bytes())),
            step + 1,
        ))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        )
        .body(Body::from_stream(frames))
        .unwrap()
}

#[tokio::test]
async fn cancellation_mid_stream_returns_cancelled() {
    let app = Router::new().route("/v1/chat/completions", post(slow_chat));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        cancel_task.cancel();
    });
    let events = collect_stream(&provider(&base), request(), cancel).await;
    let error = events
        .into_iter()
        .find_map(|event| event.err())
        .expect("cancellation should surface as an error");
    assert_eq!(error.class, ErrorClass::Cancelled);
}

#[tokio::test]
async fn a_thinking_only_chunk_becomes_reasoning() {
    let (base, state) = spawn().await;
    state.script.lock().unwrap().push_back(Script {
        status: 200,
        body: concat!(
            "data: {\"choices\":[{\"delta\":{\"thinking\":\"ponder\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        )
        .into(),
        chunked: false,
    });
    let events = collect_stream(&provider(&base), request(), CancellationToken::new()).await;
    let reasoning: Vec<String> = events
        .into_iter()
        .filter_map(|event| match event.expect("stream item") {
            StreamEvent::ReasoningDelta(text) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning, vec!["ponder".to_string()]);
}

// ---------------------------------------------------------------------------
// Engine fixtures. One logical completion (reasoning, text, two tool calls,
// usage) rendered the way each engine streams it. Every fixture must fold into
// the same normalized `Completion`, and so must the non-streamed body.
// ---------------------------------------------------------------------------

const READ_ARGS: &str = r#"{"path":"src/main.rs"}"#;
const WRITE_ARGS: &str =
    r#"{"path":"notes.md","content":"line one\nline \"two\" with unicode: café ✓\n"}"#;

fn sse(chunks: &[serde_json::Value]) -> String {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str("data: ");
        body.push_str(&chunk.to_string());
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    body
}

/// Split `text` into `parts` pieces on char boundaries.
fn pieces(text: &str, parts: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    assert!(chars.len() >= parts);
    (0..parts)
        .map(|part| {
            let start = part * chars.len() / parts;
            let end = (part + 1) * chars.len() / parts;
            chars[start..end].iter().collect()
        })
        .collect()
}

fn usage_json(completion: u32) -> serde_json::Value {
    json!({"prompt_tokens": 120, "completion_tokens": completion, "total_tokens": 120 + completion})
}

fn delta(delta: serde_json::Value) -> serde_json::Value {
    json!({"choices": [{"index": 0, "delta": delta}]})
}

fn finish(reason: &str) -> serde_json::Value {
    json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]})
}

/// SGLang / llama.cpp style: explicit indices, id and name on the first
/// fragment, arguments in 20 pieces each.
fn fragmented_fixture(id_prefix: &str, repeat_usage: bool) -> String {
    let mut chunks = vec![
        delta(json!({"role": "assistant", "reasoning_content": "pl"})),
        delta(json!({"reasoning_content": "an"})),
    ];
    for piece in pieces("Reading both.", 5) {
        chunks.push(delta(json!({ "content": piece })));
    }
    for (index, (name, args)) in [("read", READ_ARGS), ("write", WRITE_ARGS)]
        .into_iter()
        .enumerate()
    {
        for (position, piece) in pieces(args, 20).into_iter().enumerate() {
            let call = if position == 0 {
                json!({"index": index, "id": format!("{id_prefix}{index}"), "type": "function",
                       "function": {"name": name, "arguments": piece}})
            } else {
                json!({"index": index, "function": {"arguments": piece}})
            };
            chunks.push(delta(json!({ "tool_calls": [call] })));
        }
    }
    chunks.push(finish("tool_calls"));
    if repeat_usage {
        // llama.cpp-style: a cumulative usage report on many chunks.
        let count = chunks.len() as u32;
        for (position, chunk) in chunks.iter_mut().enumerate() {
            let so_far = (40 * (position as u32 + 1)) / count;
            chunk["usage"] = usage_json(so_far.max(1));
        }
    } else {
        chunks.push(json!({"choices": [], "usage": usage_json(40)}));
    }
    sse(&chunks)
}

/// vLLM style: each call arrives whole once its region parses.
fn whole_call_fixture() -> String {
    sse(&[
        delta(json!({"role": "assistant", "reasoning_content": "plan"})),
        delta(json!({"content": "Reading both."})),
        delta(
            json!({"tool_calls": [{"index": 0, "id": "chatcmpl-tool-9f1e", "type": "function",
            "function": {"name": "read", "arguments": READ_ARGS}}]}),
        ),
        delta(
            json!({"tool_calls": [{"index": 1, "id": "chatcmpl-tool-77ab", "type": "function",
            "function": {"name": "write", "arguments": WRITE_ARGS}}]}),
        ),
        finish("tool_calls"),
        json!({"choices": [], "usage": usage_json(40)}),
    ])
}

/// Ollama compatibility route: no ids, no indices, reasoning in `reasoning`,
/// thinking, content and calls gathered across chunks.
fn ollama_fixture() -> String {
    sse(&[
        delta(json!({"role": "assistant", "reasoning": "pl"})),
        delta(json!({"reasoning": "an"})),
        delta(json!({"content": "Reading "})),
        delta(json!({"content": "both."})),
        delta(json!({"tool_calls": [{"function": {"name": "read", "arguments": READ_ARGS}}]})),
        delta(json!({"tool_calls": [{"function": {"name": "write", "arguments": WRITE_ARGS}}]})),
        finish("tool_calls"),
        json!({"choices": [], "usage": usage_json(40)}),
    ])
}

/// The same completion as one non-streamed body (`stream` ignored).
fn non_streamed_fixture() -> String {
    json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "reasoning_content": "plan",
                "content": "Reading both.",
                "tool_calls": [
                    {"id": "call_x", "type": "function", "function": {"name": "read", "arguments": READ_ARGS}},
                    {"id": "call_y", "type": "function", "function": {"name": "write", "arguments": WRITE_ARGS}}
                ]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": usage_json(40)
    })
    .to_string()
}

async fn fold(body: &str, chunked: bool) -> Result<Completion, totality::provider::ProviderError> {
    let (base, state) = spawn().await;
    state.script.lock().unwrap().push_back(Script {
        status: 200,
        body: body.into(),
        chunked,
    });
    let events = collect_stream(&provider(&base), request(), CancellationToken::new()).await;
    fold_stream(events)
}

/// Engine ids are per-engine noise; the ledger replaces them.
fn without_engine_ids(mut completion: Completion) -> Completion {
    for call in &mut completion.calls {
        call.engine_id = None;
    }
    completion
}

#[tokio::test]
async fn every_engine_fixture_folds_into_the_same_completion() {
    let expected = Completion {
        content: "Reading both.".into(),
        reasoning: "plan".into(),
        calls: vec![
            totality::provider::AssembledCall {
                engine_id: None,
                name: "read".into(),
                arguments: READ_ARGS.into(),
            },
            totality::provider::AssembledCall {
                engine_id: None,
                name: "write".into(),
                arguments: WRITE_ARGS.into(),
            },
        ],
        usage: Some(Usage::new(120, 40)),
        finish: Some("tool_calls".into()),
    };
    let fixtures = [
        ("sglang", fragmented_fixture("call_", false)),
        ("llama.cpp", fragmented_fixture("", true)),
        ("vllm", whole_call_fixture()),
        ("ollama", ollama_fixture()),
    ];
    for (engine, body) in &fixtures {
        // Byte-chunked transport on top of the engine's own fragmentation.
        for chunked in [false, true] {
            let completion = fold(body, chunked)
                .await
                .unwrap_or_else(|err| panic!("{engine}: {err}"));
            assert_eq!(
                without_engine_ids(completion),
                expected,
                "{engine} chunked={chunked}"
            );
        }
    }
    let full = fold(&non_streamed_fixture(), false)
        .await
        .expect("non-streamed");
    assert_eq!(full.calls[0].engine_id.as_deref(), Some("call_x"));
    assert_eq!(without_engine_ids(full), expected, "non-streamed body");
}

#[tokio::test]
async fn fragmented_fixtures_split_each_call_into_twenty_chunks() {
    let body = fragmented_fixture("call_", false);
    let (base, state) = spawn().await;
    state.script.lock().unwrap().push_back(Script {
        status: 200,
        body,
        chunked: true,
    });
    let events = collect_stream(&provider(&base), request(), CancellationToken::new()).await;
    let calls = tool_deltas(events);
    assert_eq!(calls.iter().filter(|call| call.0 == 0).count(), 20);
    assert_eq!(calls.iter().filter(|call| call.0 == 1).count(), 20);
}

#[tokio::test]
async fn repeated_usage_reports_fold_into_one() {
    let (base, state) = spawn().await;
    state.script.lock().unwrap().push_back(Script {
        status: 200,
        body: fragmented_fixture("", true),
        chunked: false,
    });
    let events = collect_stream(&provider(&base), request(), CancellationToken::new()).await;
    let reports = events
        .iter()
        .filter(|event| matches!(event, Ok(StreamEvent::Usage(_))))
        .count();
    assert!(reports > 1, "the fixture repeats usage");
    let completion = fold_stream(events).unwrap();
    assert_eq!(completion.usage, Some(Usage::new(120, 40)));
}

#[tokio::test]
async fn a_call_cut_by_the_output_limit_is_truncated_on_every_shape() {
    let cut = &WRITE_ARGS[..WRITE_ARGS.len() / 2];
    let streamed = sse(&[
        delta(
            json!({"tool_calls": [{"index": 0, "id": "c0", "function": {"name": "write", "arguments": cut}}]}),
        ),
        finish("length"),
    ]);
    let full = json!({"choices": [{"message": {"role": "assistant", "tool_calls": [
        {"id": "c0", "type": "function", "function": {"name": "write", "arguments": cut}}
    ]}, "finish_reason": "length"}]})
    .to_string();
    for body in [streamed, full] {
        let err = fold(&body, true).await.expect_err("truncated");
        assert_eq!(err.class, ErrorClass::ToolCallTruncated);
        assert_eq!(err.class.code(), "tool_call_truncated");
    }
}

#[tokio::test]
async fn an_error_object_after_tool_fragments_aborts_the_completion() {
    let body = sse(&[
        delta(
            json!({"tool_calls": [{"index": 0, "id": "c0", "function": {"name": "read", "arguments": "{\"pa"}}]}),
        ),
        json!({"error": "model crashed while generating"}),
    ]);
    let err = fold(&body, true).await.expect_err("in-stream error");
    assert_eq!(err.message, "model crashed while generating");
    let full = json!({"error": {"message": "out of memory", "type": "server_error"}}).to_string();
    let err = fold(&full, false).await.expect_err("error body");
    assert_eq!(err.message, "out of memory");
}

#[tokio::test]
async fn object_arguments_from_a_gateway_are_accepted() {
    let body = sse(&[
        delta(
            json!({"tool_calls": [{"function": {"name": "read", "arguments": {"path": "src/main.rs"}}}]}),
        ),
        finish("tool_calls"),
    ]);
    let completion = fold(&body, false).await.unwrap();
    assert_eq!(completion.calls[0].arguments, READ_ARGS);
}

#[tokio::test]
async fn mistral_models_receive_nine_character_call_ids() {
    let (base, state) = spawn().await;
    state.script.lock().unwrap().push_back(Script {
        status: 200,
        body: SSE_OK.into(),
        chunked: false,
    });
    let config = ModelConfig {
        endpoint: base.clone(),
        ..ModelConfig::default()
    };
    let provider = OpenAiCompatProvider::new(&config, "mistral-small-3.2").unwrap();
    let mut req = request();
    req.model = "mistral-small-3.2".into();
    req.messages.push(ChatMessage::Assistant {
        reasoning: Some("inspect the file".into()),
        content: None,
        tool_calls: vec![ToolCall {
            id: "call_0001".into(),
            name: "read".into(),
            arguments: serde_json::from_str(r#"{"path":"a.rs","end":20,"start":1}"#).unwrap(),
        }],
    });
    req.messages.push(ChatMessage::Tool {
        call_id: "call_0001".into(),
        content: "ok".into(),
    });
    req.reasoning_field = Some("reasoning".into());
    collect_stream(&provider, req, CancellationToken::new()).await;
    let sent = state.requests.lock().unwrap()[0].clone();
    assert_eq!(sent["messages"][1]["reasoning"], "inspect the file");
    assert!(sent["messages"][1].get("reasoning_content").is_none());
    assert_eq!(sent["messages"][1]["tool_calls"][0]["id"], "000000001");
    assert_eq!(
        sent["messages"][1]["tool_calls"][0]["function"]["arguments"],
        r#"{"path":"a.rs","end":20,"start":1}"#
    );
    assert_eq!(sent["messages"][2]["tool_call_id"], "000000001");
}

#[tokio::test]
async fn slow_prefill_learns_from_usage_and_large_unchanged_timeouts_are_not_retryable() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    async fn slow_or_train(
        AxumState(posts): AxumState<Arc<AtomicUsize>>,
        body: String,
    ) -> Response {
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        if value["messages"][0]["content"].as_str().unwrap_or("").len() > 12000 {
            posts.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
        }
        Response::builder().header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from(concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":1},\"timings\":{\"prompt_ms\":1000}}\n\n",
                "data: [DONE]\n\n"
            ))).unwrap()
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap();
    let posts = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/v1/chat/completions", post(slow_or_train))
        .with_state(posts.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let p = OpenAiCompatProvider::new(
        &ModelConfig {
            endpoint: format!("http://{host}/v1"),
            first_token_timeout_secs: 1,
            request_timeout_secs: 5,
            ..Default::default()
        },
        "test",
    )
    .unwrap();
    let mut large = request();
    large.messages = vec![ChatMessage::user("a ".repeat(7000))];
    let first = collect_stream(&p, large.clone(), CancellationToken::new()).await;
    assert!(first.iter().any(|e| matches!(e, Err(error) if !error.is_transient() && error.message.contains("first token"))), "{first:?}");
    assert_eq!(
        posts.load(Ordering::SeqCst),
        1,
        "a timed-out large prompt must not be resent"
    );
    let training = collect_stream(&p, request(), CancellationToken::new()).await;
    assert!(
        training
            .iter()
            .any(|e| matches!(e, Ok(StreamEvent::Usage(u)) if u.prompt_ms == Some(1000))),
        "{training:?}"
    );
    let retry = collect_stream(&p, large, CancellationToken::new()).await;
    assert!(
        retry
            .iter()
            .any(|e| matches!(e, Ok(StreamEvent::Delta(t)) if t == "ok")),
        "{retry:?}"
    );
}

#[tokio::test]
async fn buffered_json_can_finish_after_the_streaming_first_token_deadline() {
    async fn completion() -> Response {
        let data = stream::once(async {
            tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
            Ok::<_, Infallible>(Bytes::from_static(br#"{"choices":[{"message":{"role":"assistant","content":"buffered ok"},"finish_reason":"stop"}]}"#))
        });
        Response::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from_stream(data))
            .unwrap()
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap();
    let app = Router::new().route("/v1/chat/completions", post(completion));
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let p = OpenAiCompatProvider::new(
        &ModelConfig {
            endpoint: format!("http://{host}/v1"),
            first_token_timeout_secs: 1,
            request_timeout_secs: 5,
            ..Default::default()
        },
        "test",
    )
    .unwrap();
    let events = collect_stream(&p, request(), CancellationToken::new()).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e,Ok(StreamEvent::Delta(t)) if t=="buffered ok")),
        "{events:?}"
    );
}
