//! Native talk uses the same harness and durable tool ledger as ordinary chat.
//! These tests use only a loopback fixture and temporary, non-sensitive data.
use super::*;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::time::Duration;
use tokio::{net::TcpListener, sync::Notify, time::timeout};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
        http::header,
    },
};
use totality::agent::omni::{OmniAudioInput, OmniInput, spawn_omni_turn};
use totality::config::OmniProtocol;

#[tokio::test]
async fn unbound_realtime_key_blocks_entrypoint_before_connect_or_record() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = base_config();
    cfg.omni.protocol = OmniProtocol::LlamaCpp;
    cfg.omni.api_key = "fixture-only".into();
    cfg.omni.output_audio = false;
    let h = harness_config(dir.path(), vec![], cfg);
    let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (media, _rx) = tokio::sync::mpsc::channel(1);
    let result = spawn_omni_turn(
        h.core,
        OmniInput::Text("hello".into()),
        events,
        media,
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(result.status, TurnStatus::Blocked);
    let (_, error) = result.error.unwrap();
    assert!(error.contains("explicit global omni.endpoint"), "{error}");
    assert!(!error.contains("fixture-only"));
    assert!(matches!(rx.try_recv(), Ok(AgentEvent::Error { .. })));
    assert!(
        !h.session
            .lock()
            .unwrap()
            .branch_entries()
            .iter()
            .any(|e| matches!(e.kind, EntryKind::User(_)))
    );
    assert!(h.provider.requests.lock().unwrap().is_empty());
}

struct PendingDecision(Arc<Notify>);
#[async_trait]
impl Asker for PendingDecision {
    async fn ask(&self, _: AskRequest) -> AskAnswer {
        self.0.notify_one();
        // An unanswered human dialog must end with its native turn.
        std::future::pending().await
    }
}

#[tokio::test]
async fn native_session_ending_while_human_decides_closes_prompt_and_records_no_effect() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = base_config();
    cfg.omni.endpoint = format!("http://{}", listener.local_addr().unwrap());
    cfg.omni.protocol = OmniProtocol::MiniCpm;
    cfg.omni.output_audio = false;
    cfg.profiles.get_mut("test").unwrap().tools = vec!["write".into()];
    cfg.permissions.rules = vec![rule(
        "wait-for-user",
        Some("write"),
        None,
        totality::policy::RuleAction::Ask,
    )];
    let h = harness_in_mode(dir.path(), vec![], cfg, vec![], PermissionMode::Ask);
    let asked = Arc::new(Notify::new());
    h.core
        .permissions
        .set_asker(Arc::new(PendingDecision(asked.clone())));
    let endpoint = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = accept_hdr_async(
            tcp,
            crate::realtime_callback::fixture_callback(|_: &Request, mut response: Response| {
                response.headers_mut().insert(
                    header::SEC_WEBSOCKET_PROTOCOL,
                    "map.realtime".parse().unwrap(),
                );
                response
            }),
        )
        .await
        .unwrap();
        let init: Value =
            serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(init["type"], "session.init");
        let model = "test-model";
        let ready = json!({"type":"session.created","model":model,"mode":"audio","session_config":{"fc_duplex":true,"input_mode":"audio","generate_audio":false}});
        ws.send(Message::Text(ready.to_string().into()))
            .await
            .unwrap();
        let sample: Value =
            serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(sample["type"], "input.append");
        for event in [
            json!({"type":"response.unit.started","unit_index":0,"input_id":sample["input"]["input_id"]}),
            json!({"type":"response.spoken.end","unit_index":0,"reason":"listen"}),
            json!({"type":"response.tool_call.begin","unit_index":0,"tool_call_id":"pending-fixture"}),
            json!({"type":"response.tool_call.done","unit_index":0,"tool_call_id":"pending-fixture","call":{"name":"write","arguments":{"path":"probe.txt","content":"temporary fixture"}}}),
            json!({"type":"response.non_spoken.end","unit_index":0,"reason":"eos"}),
            json!({"type":"response.unit.committed","unit_index":0}),
        ] {
            ws.send(Message::Text(event.to_string().into()))
                .await
                .unwrap();
        }
        asked.notified().await; // No answer was given; the user is still deciding.
        ws.close(None).await.unwrap();
    });
    let (audio, input) = tokio::sync::mpsc::channel(4);
    audio
        .send(OmniAudioInput::Frame(vec![0; 16_000]))
        .await
        .unwrap();
    let (events, _events) = tokio::sync::mpsc::unbounded_channel();
    let (media, _media) = tokio::sync::mpsc::channel(8);
    let task = spawn_omni_turn(
        h.core,
        OmniInput::Audio(input),
        events,
        media,
        CancellationToken::new(),
    );
    let outcome = timeout(Duration::from_secs(10), task)
        .await
        .expect("stale decision after peer shut down")
        .unwrap();
    timeout(Duration::from_secs(2), endpoint)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.error.unwrap().0, "omni_disconnected");
    assert!(!dir.path().join("probe.txt").exists());
    let session = h.session.lock().unwrap();
    let entries = session.branch_entries();
    let calls: Vec<_> = entries
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::Assistant(a) => a.tool_calls.as_ref(),
            _ => None,
        })
        .flatten()
        .collect();
    let receipts: Vec<_> = entries
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::ToolResult(r) => Some(r),
            _ => None,
        })
        .collect();
    assert_eq!((calls.len(), receipts.len()), (1, 1));
    assert!(receipts[0].is_error);
    assert_eq!(calls[0].id, receipts[0].call_id);
    assert!(
        !entries
            .iter()
            .any(|e| matches!(&e.kind,EntryKind::Custom(c) if c.kind=="tool-dispatch"))
    );
    assert!(
        h.provider.requests.lock().unwrap().is_empty(),
        "ordinary provider must not receive the talk transcript"
    );
}

const BUDGET_PRIVATE_FIXTURE: &str = "native-only synthetic budget fixture";

/// Open the actual llama.cpp realtime text route and capture its first input.
async fn native_text_wire(
    listener: &TcpListener,
) -> (
    tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    Value,
) {
    let (tcp, _) = listener.accept().await.unwrap();
    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
    let created = json!({"type":"session.created","session":{"model":"test-model",
        "audio":{"input":{"format":{"type":"audio/pcm","rate":16000}}}}});
    ws.send(Message::Text(created.to_string().into()))
        .await
        .unwrap();
    let update: Value =
        serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(update["type"], "session.update");
    let mut session = update["session"].clone();
    session["model"] = json!("test-model");
    ws.send(Message::Text(
        json!({"type":"session.updated","session":session})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let input: Value =
        serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(input["type"], "conversation.item.create");
    let create: Value =
        serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(create["type"], "response.create");
    (ws, input)
}

/// A real llama.cpp-dialect connection returns a batch larger than the
/// remaining tool allowance; neither proposed write may execute.
async fn budget_wire(listener: &TcpListener) {
    let (mut ws, input) = native_text_wire(listener).await;
    assert!(input.to_string().contains(BUDGET_PRIVATE_FIXTURE));
    write_calls(&mut ws, 2, "blocked").await;
    expect_native_release(&mut ws).await;
}

async fn write_calls(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    count: usize,
    prefix: &str,
) {
    let mut events = vec![json!({"type":"response.created","response":{"id":"budget-response"}})];
    let mut completed = Vec::new();
    for index in 0..count {
        let item_id = format!("item-{index}");
        let call_id = format!("call-{index}");
        let args =
            json!({"path":format!("{prefix}-{index}.txt"),"content":"temporary write fixture"})
                .to_string();
        let mut item = json!({"type":"function_call","id":item_id,"call_id":call_id,
            "name":"write","arguments":args,"status":"in_progress"});
        events.push(json!({"type":"response.output_item.added","response_id":"budget-response","item":item}));
        events.push(
            json!({"type":"response.function_call_arguments.done","response_id":"budget-response",
            "item_id":item_id,"call_id":call_id,"name":"write","arguments":args}),
        );
        item["status"] = json!("completed");
        events.push(
            json!({"type":"response.output_item.done","response_id":"budget-response","item":item}),
        );
        completed.push(item);
    }
    events.push(json!({"type":"response.done","response":{"id":"budget-response","status":"completed","output":completed}}));
    for event in events {
        ws.send(Message::Text(event.to_string().into()))
            .await
            .unwrap();
    }
}

async fn expect_native_release(ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>) {
    // The native connection must close instead of sending another request.
    use tokio_tungstenite::tungstenite::{Error, error::ProtocolError};
    let closed = timeout(Duration::from_secs(5), ws.next()).await.unwrap();
    assert!(
        matches!(
            closed,
            None | Some(Ok(Message::Close(_)))
                | Some(Err(Error::ConnectionClosed
                    | Error::Protocol(ProtocolError::ResetWithoutClosingHandshake)))
        ) || matches!(&closed, Some(Err(Error::Io(error))) if matches!(
            error.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted |
                std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe)),
        "native socket did not close: {closed:?}"
    );
}

async fn native_tool_budget_summary(same_endpoint: bool) {
    use axum::{Router, routing::post};
    use totality::provider::OpenAiCompatProvider;

    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let native_address = listener.local_addr().unwrap();
    let chat_listener = if same_endpoint {
        None
    } else {
        Some(TcpListener::bind(("127.0.0.1", 0)).await.unwrap())
    };
    let chat_address = chat_listener
        .as_ref()
        .map_or(native_address, |socket| socket.local_addr().unwrap());
    let chat_requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let requests = chat_requests.clone();
    let chat = Router::new().route("/v1/chat/completions", post(move |axum::Json(body): axum::Json<Value>| {
        let requests = requests.clone();
        async move {
            requests.lock().unwrap().push(body);
            ([("content-type", "text/event-stream")], concat!(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"budget summary fixture\"}}]}\n\n",
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"))
        }
    }));
    // In the same-endpoint control the server's model slot only becomes
    // available for ordinary HTTP after the native socket has closed.
    let (closed, socket_released) = tokio::sync::oneshot::channel();
    let (native_task, http_task) = if let Some(chat_listener) = chat_listener {
        let native = tokio::spawn(async move {
            budget_wire(&listener).await;
            closed.send(()).unwrap();
        });
        let http = tokio::spawn(async move {
            axum::serve(chat_listener, chat).await.unwrap();
        });
        (native, Some(http))
    } else {
        let native = tokio::spawn(async move {
            budget_wire(&listener).await;
            closed.send(()).unwrap();
            axum::serve(listener, chat).await.unwrap();
        });
        (native, None)
    };
    let mut cfg = base_config();
    cfg.model.endpoint = format!("http://{chat_address}");
    cfg.omni.endpoint = format!("http://{native_address}");
    cfg.omni.protocol = OmniProtocol::LlamaCpp;
    cfg.omni.output_audio = false;
    cfg.profiles.get_mut("test").unwrap().tools = vec!["write".into()];
    cfg.budgets.max_tool_calls = 1;
    let provider = Arc::new(OpenAiCompatProvider::new(&cfg.model, "test-model").unwrap());
    let (core, session) = build_core(dir.path(), cfg, vec![], provider);
    let mut core = Arc::try_unwrap(core).unwrap_or_else(|_| panic!("sole owner"));
    core.window.window_source = totality::agent::WindowSource::Configured;
    // Test-only: spend the first checkpoint pivot *before* opening the native
    // connection. RunLimits::from clamps this value to >=1 in production.
    // This isolates the terminal tool-budget branch without injecting a typed
    // pivot message between native tool results (unsupported by this wire).
    core.limits.max_model_calls = 0;
    let (events, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let (media, _media_rx) = tokio::sync::mpsc::channel(8);
    let outcome = timeout(
        Duration::from_secs(10),
        spawn_omni_turn(
            Arc::new(core),
            OmniInput::Text(BUDGET_PRIVATE_FIXTURE.into()),
            events,
            media,
            CancellationToken::new(),
        ),
    )
    .await
    .expect("terminal native turn did not settle")
    .unwrap();
    timeout(Duration::from_secs(2), socket_released)
        .await
        .unwrap()
        .unwrap();
    native_task.abort();
    if let Some(http) = http_task {
        http.abort();
    }
    assert_eq!(outcome.status, TurnStatus::Budget, "{:?}", outcome.error);
    assert!(!dir.path().join("blocked-0.txt").exists());
    assert!(!dir.path().join("blocked-1.txt").exists());
    assert_eq!(tool_results(&session).len(), 2);
    assert!(
        tool_results(&session)
            .iter()
            .all(|result| result.contains("did not run"))
    );
    assert!(
        session.lock().unwrap().branch_entries().iter().any(
            |entry| matches!(&entry.kind, EntryKind::Error(data) if data.code == "budget_tools")
        )
    );
    let mut no_summary_notice = false;
    while let Ok(event) = events_rx.try_recv() {
        no_summary_notice |= matches!(event, AgentEvent::Notice(message) if message.contains("different endpoint from chat"));
    }
    let requests = chat_requests.lock().unwrap();
    if same_endpoint {
        assert_eq!(
            requests.len(),
            1,
            "same-endpoint final summary must remain available"
        );
        assert!(requests[0].to_string().contains(BUDGET_PRIVATE_FIXTURE));
        assert!(
            requests[0]
                .to_string()
                .contains("the tool-call checkpoint found no progress")
        );
        assert_eq!(last_assistant(&session), "budget summary fixture");
        assert!(!no_summary_notice);
    } else {
        assert!(
            requests.is_empty(),
            "separate chat endpoint received a native conversation summary request"
        );
        assert!(!session.lock().unwrap().branch_entries().iter().any(|entry|
            matches!(&entry.kind, EntryKind::User(user) if user.content.contains("the harness ended this turn"))));
        assert!(
            no_summary_notice,
            "suppression of the summary must be visible"
        );
    }
}

#[tokio::test]
async fn tool_budget_does_not_send_native_transcript_to_separate_chat_endpoint() {
    native_tool_budget_summary(false).await;
}

#[tokio::test]
async fn tool_budget_keeps_final_summary_for_same_chat_endpoint() {
    native_tool_budget_summary(true).await;
}

#[tokio::test]
async fn native_text_never_attaches_named_or_at_mentioned_files() {
    const PROMPT: &str = "What is notes.txt and @explicit.txt?";
    const NAMED: &str = "fixture content visible only in named file";
    const EXPLICIT: &str = "fixture content visible only in explicit file";
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.txt"), NAMED).unwrap();
    std::fs::write(dir.path().join("explicit.txt"), EXPLICIT).unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = base_config();
    assert!(cfg.prompt.attach_named_files);
    cfg.omni.endpoint = format!("http://{}", listener.local_addr().unwrap());
    cfg.omni.protocol = OmniProtocol::LlamaCpp;
    cfg.omni.output_audio = false;
    let h = harness_config(dir.path(), vec![], cfg);
    let endpoint = tokio::spawn(async move {
        let (mut ws, input) = native_text_wire(&listener).await;
        for event in [
            json!({"type":"response.created","response":{"id":"fixture-response"}}),
            json!({"type":"response.output_text.delta","response_id":"fixture-response","delta":"text reply"}),
            json!({"type":"response.done","response":{"id":"fixture-response","status":"completed","output":[]}}),
        ] {
            ws.send(Message::Text(event.to_string().into()))
                .await
                .unwrap();
        }
        input["item"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    });
    let (events, _events_rx) = tokio::sync::mpsc::unbounded_channel();
    let (media, _media_rx) = tokio::sync::mpsc::channel(4);
    let outcome = timeout(
        Duration::from_secs(10),
        spawn_omni_turn(
            h.core.clone(),
            OmniInput::Text(PROMPT.into()),
            events,
            media,
            CancellationToken::new(),
        ),
    )
    .await
    .expect("native text turn")
    .unwrap();
    let input = timeout(Duration::from_secs(2), endpoint)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, TurnStatus::Done, "{:?}", outcome.error);
    assert!(
        input.contains(PROMPT),
        "the filenames must remain as typed text"
    );
    assert!(
        !input.contains(NAMED) && !input.contains(EXPLICIT),
        "the native endpoint received file data beyond the typed text"
    );
    {
        let session = h.session.lock().unwrap();
        let entries = session.branch_entries();
        assert!(
            entries
                .iter()
                .any(|e| matches!(&e.kind, EntryKind::User(user)
            if user.content == PROMPT && user.attachments.is_empty()))
        );
        assert!(!serde_json::to_string(&entries).unwrap().contains(NAMED));
        assert!(!serde_json::to_string(&entries).unwrap().contains(EXPLICIT));
    }
    {
        let reads = h.core.services.reads.lock().unwrap();
        for file in ["notes.txt", "explicit.txt"] {
            assert!(
                reads
                    .coverage(&h.core.tool_context().resolve(file).unwrap())
                    .is_none()
            );
        }
    }
    assert!(h.provider.requests.lock().unwrap().is_empty());
    // Ordinary chat still supports both explicit and implicit attachments.
    let ordinary = harness(dir.path(), vec![text_script("chat reply")], &[]);
    let (outcome, _) = run(&ordinary, PROMPT).await;
    assert_eq!(outcome.status, TurnStatus::Done);
    let requests = ordinary.provider.requests.lock().unwrap();
    let wire = format!("{:?}", requests[0].messages);
    assert!(wire.contains(NAMED) && wire.contains(EXPLICIT));
    assert!(ordinary.session.lock().unwrap().branch_entries().iter().any(|e|
        matches!(&e.kind, EntryKind::User(user) if user.content == PROMPT && user.attachments.len() == 2)));
}

#[tokio::test]
async fn native_steering_keeps_filenames_literal_without_implicit_reads() {
    const PROMPT: &str = "What is notes.txt and @explicit.txt?";
    const NAMED: &str = "fixture content visible only in named file";
    const EXPLICIT: &str = "fixture content visible only in explicit file";
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.txt"), NAMED).unwrap();
    std::fs::write(dir.path().join("explicit.txt"), EXPLICIT).unwrap();

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = base_config();
    cfg.omni.endpoint = format!("http://{}", listener.local_addr().unwrap());
    cfg.omni.protocol = OmniProtocol::LlamaCpp;
    cfg.omni.output_audio = false;
    cfg.profiles.get_mut("test").unwrap().tools = vec!["write".into()];
    let h = harness_config(dir.path(), vec![], cfg);
    h.core.steer(PROMPT.into());
    let endpoint = tokio::spawn(async move {
        let (mut ws, input) = native_text_wire(&listener).await;
        assert!(!input.to_string().contains(PROMPT));
        write_calls(&mut ws, 1, "steer-trigger").await;
        // Llama realtime cannot interleave typed steering with tool receipts;
        // keep its existing rejection, not a silently rerouted chat request.
        expect_native_release(&mut ws).await;
    });
    let (events, _events_rx) = tokio::sync::mpsc::unbounded_channel();
    let (media, _media_rx) = tokio::sync::mpsc::channel(4);
    let outcome = timeout(
        Duration::from_secs(10),
        spawn_omni_turn(
            h.core.clone(),
            OmniInput::Text("Write the trigger file".into()),
            events,
            media,
            CancellationToken::new(),
        ),
    )
    .await
    .expect("native steer turn")
    .unwrap();
    timeout(Duration::from_secs(2), endpoint)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, TurnStatus::Error);
    assert!(
        outcome
            .error
            .unwrap()
            .1
            .contains("cannot interleave a new user message with tool results")
    );
    assert!(dir.path().join("steer-trigger-0.txt").is_file());
    assert_eq!(tool_results(&h.session).len(), 1);
    {
        let reads = h.core.services.reads.lock().unwrap();
        for file in ["notes.txt", "explicit.txt"] {
            assert!(
                reads
                    .coverage(&h.core.tool_context().resolve(file).unwrap())
                    .is_none(),
                "native steering implicitly read {file}"
            );
        }
    }
    {
        let session = h.session.lock().unwrap();
        let entries = session.branch_entries();
        assert!(
            entries
                .iter()
                .any(|e| matches!(&e.kind, EntryKind::User(user)
            if user.content == PROMPT && user.attachments.is_empty()))
        );
        let ledger = serde_json::to_string(&entries).unwrap();
        assert!(!ledger.contains(NAMED) && !ledger.contains(EXPLICIT));
    }
    assert!(h.core.queued_steering().is_empty());
    assert!(h.provider.requests.lock().unwrap().is_empty());

    // The same queued correction in ordinary chat still attaches both files,
    // and the second model request sees them after its tool receipt.
    let ordinary = harness(
        dir.path(),
        vec![
            call_script(
                "ordinary-call",
                "write",
                json!({"path":"chat-trigger.txt","content":"ordinary fixture"}),
            ),
            text_script("chat reply"),
        ],
        &["write"],
    );
    ordinary.core.steer(PROMPT.into());
    let (outcome, _) = run(&ordinary, "Write the trigger file").await;
    assert_eq!(outcome.status, TurnStatus::Done);
    let requests = ordinary.provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let wire = format!("{:?}", requests[1].messages);
    assert!(wire.contains(NAMED) && wire.contains(EXPLICIT));
    assert!(
        ordinary
            .session
            .lock()
            .unwrap()
            .branch_entries()
            .iter()
            .any(|e| matches!(&e.kind, EntryKind::User(user)
            if user.content == PROMPT && user.attachments.len() == 2))
    );
    let reads = ordinary.core.services.reads.lock().unwrap();
    for file in ["notes.txt", "explicit.txt"] {
        assert!(
            reads
                .coverage(&ordinary.core.tool_context().resolve(file).unwrap())
                .is_some()
        );
    }
}

#[tokio::test]
async fn static_inspection_pivots_with_ordered_receipts_and_no_media_reupload() {
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("selected.wav");
    // A canonical, short PCM16 WAV fixture: no inference or device is needed.
    let len = 640u32;
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36 + len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&[1, 0, 1, 0]);
    wav.extend_from_slice(&16_000u32.to_le_bytes());
    wav.extend_from_slice(&32_000u32.to_le_bytes());
    wav.extend_from_slice(&[2, 0, 16, 0]);
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&len.to_le_bytes());
    wav.resize(44 + len as usize, 0);
    std::fs::write(&path, &wav).unwrap();

    let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let app = Router::new()
        .route("/props", get(|| async { Json(json!({"model_alias":"test-model","modalities":{"audio":true}})) }))
        .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"test-model"}]})) }))
        .route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                let mut seen = seen.lock().unwrap();
                seen.push(body);
                if seen.len() == 1 {
                    let calls = (0..2).map(|index| json!({"type":"function","id":format!("native-{index}"),
                        "function":{"name":"write","arguments":json!({"path":format!("skipped-{index}.txt"),"content":"must not run"}).to_string()}})).collect::<Vec<_>>();
                    Json(json!({"model":"test-model","choices":[{"index":0,"message":{"role":"assistant",
                        "content":null,"tool_calls":calls},"finish_reason":"tool_calls"}]}))
                } else {
                    Json(json!({"model":"test-model","choices":[{"index":0,"message":{"role":"assistant",
                        "content":"new approach after skipped tools"},"finish_reason":"stop"}]}))
                }
            }
        }));
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = base_config();
    cfg.omni.endpoint = format!("http://{}", listener.local_addr().unwrap());
    cfg.omni.protocol = OmniProtocol::LlamaCpp;
    cfg.omni.output_audio = false;
    cfg.profiles.get_mut("test").unwrap().tools = vec!["write".into()];
    cfg.budgets.max_tool_calls = 1;
    let h = harness_config(dir.path(), vec![], cfg);
    let endpoint = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let (events, _events_rx) = tokio::sync::mpsc::unbounded_channel();
    let (media, _media_rx) = tokio::sync::mpsc::channel(4);
    let outcome = timeout(
        Duration::from_secs(10),
        spawn_omni_turn(
            h.core,
            OmniInput::InspectFile {
                path,
                question: "Inspect the selected sample".into(),
            },
            events,
            media,
            CancellationToken::new(),
        ),
    )
    .await
    .expect("static inspection turn did not settle")
    .unwrap();
    endpoint.abort();
    let requests = requests.lock().unwrap();
    assert_eq!(
        outcome.status,
        TurnStatus::Done,
        "POST count={}, outcome={:?}",
        requests.len(),
        outcome.error
    );
    assert_eq!(requests.len(), 2);
    let media_parts: Vec<_> = requests[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|part| part["type"] == "input_audio")
        .collect();
    assert_eq!(media_parts.len(), 1);
    let encoded = media_parts[0]["input_audio"]["data"]
        .as_str()
        .unwrap()
        .strip_prefix("data:audio/wav;base64,")
        .unwrap();
    assert_eq!(STANDARD.decode(encoded).unwrap(), wav);

    let second = &requests[1];
    assert!(!second.to_string().contains("base64,") && !second.to_string().contains("input_audio"));
    let messages = second["messages"].as_array().unwrap();
    let calls = messages
        .iter()
        .find_map(|message| message["tool_calls"].as_array())
        .unwrap();
    let receipts: Vec<_> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(receipts.len(), 2);
    for (index, (call, receipt)) in calls.iter().zip(&receipts).enumerate() {
        let id = format!("native-{index}");
        assert_eq!(call["id"], id);
        assert_eq!(receipt["tool_call_id"], id);
        assert!(receipt["content"].as_str().unwrap().contains("did not run"));
    }
    assert_eq!(messages.last().unwrap()["role"], "user");
    assert!(
        messages.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("switch to a different method")
    );
    assert!(
        !dir.path().join("skipped-0.txt").exists() && !dir.path().join("skipped-1.txt").exists()
    );
    assert_eq!(tool_results(&h.session).len(), 2);
    assert_eq!(
        last_assistant(&h.session),
        "new approach after skipped tools"
    );
    assert!(
        h.provider.requests.lock().unwrap().is_empty(),
        "no implicit chat transport"
    );
}
