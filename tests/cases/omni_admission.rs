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
