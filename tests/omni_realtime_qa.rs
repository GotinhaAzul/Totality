//! Independent v0.8 protocol adversarial integration checks.
//! These exercise the real Totality WebSocket client over loopback against
//! scripted upstream wire contracts. No model inference or microphone/device.
//! Provenance: llama.cpp 333ab2e26dcde7a169f85dade54aa1de3845265d
//! tools/server/server-realtime.cpp and test_realtime.py; minicpmo-utils 2.0.5
//! tests/test_serve.py and minicpmo/serve/runtime.py.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{future::Future, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
        http::header,
    },
};
use tokio_util::sync::CancellationToken;
use totality::provider::{
    ToolSpec,
    realtime::{ClientEvent, RealtimeConfig, RealtimeProtocol, RealtimeSession, ServerEvent},
};

#[path = "common/realtime_callback.rs"]
mod realtime_callback;

const WAIT: Duration = Duration::from_secs(5);
const MODEL: &str = "qa-omni/model";
const CALL: &str = "call_001";
const ITEM: &str = "item_001";
const RESP: &str = "resp_001";
const ARGS: &str = r#"{"path":"qa-only.txt"}"#;
type Socket = WebSocketStream<TcpStream>;

fn tool() -> ToolSpec {
    ToolSpec {
        name: "read".into(),
        description: "Read one isolated fixture file".into(),
        parameters: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
    }
}
fn config(endpoint: String, mini: bool, output_audio: bool) -> RealtimeConfig {
    RealtimeConfig {
        endpoint,
        model: MODEL.into(),
        api_key: Some("qa-only-auth-token".into()),
        protocol: if mini {
            RealtimeProtocol::MiniCpm
        } else {
            RealtimeProtocol::LlamaCpp
        },
        instructions: "QA scripted protocol only.".into(),
        tools: vec![tool()],
        output_audio,
        max_output_tokens: 64,
        reference_audio_wav: None,
        video: false,
    }
}

async fn emit(ws: &mut Socket, value: Value) {
    timeout(WAIT, ws.send(Message::Text(value.to_string().into())))
        .await
        .expect("fixture send timed out")
        .expect("fixture send failed");
}

async fn read(ws: &mut Socket) -> Value {
    loop {
        let frame = timeout(WAIT, ws.next())
            .await
            .expect("fixture receive timed out")
            .expect("socket closed before expected wire event")
            .expect("invalid fixture frame");
        match frame {
            Message::Text(text) => {
                return serde_json::from_str(&text).expect("invalid client JSON");
            }
            Message::Ping(_) => ws.flush().await.expect("fixture pong failed"),
            Message::Pong(_) => {}
            _ => panic!("unexpected non-text wire frame"),
        }
    }
}
async fn join(task: JoinHandle<()>) {
    timeout(WAIT, task)
        .await
        .expect("fixture did not settle")
        .expect("fixture assertion failed");
}
async fn event(session: &mut RealtimeSession) -> ServerEvent {
    // ServerEvent intentionally avoids Debug to reduce sensitive logging.
    timeout(WAIT, session.recv())
        .await
        .expect("client event timed out")
        .expect("client recv failed")
}
async fn close(session: &mut RealtimeSession) {
    let _ = timeout(WAIT, session.send(ClientEvent::Close)).await;
}

async fn setup_llama(ws: &mut Socket, audio: bool) {
    let mut session = json!({
        "id":"sess_wire_qa","object":"realtime.session","type":"realtime","model":MODEL,
        "instructions":"","output_modalities":["text","audio"],"max_output_tokens":"inf",
        "tools":[],"tool_choice":"auto","audio":{
            "input":{"format":{"type":"audio/pcm","rate":16000},"turn_detection":null},
            "output":{"format":{"type":"audio/pcm","rate":24000},"voice":null,"language":null}
        }
    });
    emit(
        ws,
        json!({"type":"session.created","event_id":"evt_init","session":session.clone()}),
    )
    .await;
    let update = read(ws).await;
    assert_eq!(update["type"], "session.update");
    assert_eq!(update["session"]["type"], "realtime");
    assert_eq!(
        update["session"]["instructions"],
        "QA scripted protocol only."
    );
    assert_eq!(update["session"]["tools"][0]["name"], "read");
    assert_eq!(update["session"]["tools"][0]["type"], "function");
    assert!(
        update["session"]["tools"][0].get("function").is_none(),
        "Llama Realtime uses flat tools"
    );
    assert_eq!(
        update.pointer("/session/audio/input/format/rate"),
        Some(&json!(16000))
    );
    let modalities = if audio {
        json!(["text", "audio"])
    } else {
        json!(["text"])
    };
    assert_eq!(update["session"]["output_modalities"], modalities);
    session["output_modalities"] = modalities;
    session["tools"] = update["session"]["tools"].clone();
    session["instructions"] = update["session"]["instructions"].clone();
    session["max_output_tokens"] = update["session"]["max_output_tokens"].clone();
    emit(
        ws,
        json!({"type":"session.updated","event_id":"evt_updated","session":session}),
    )
    .await;
}

async fn setup_mini(ws: &mut Socket) {
    emit(ws, json!({"type":"session.queue_done"})).await;
    let init = read(ws).await;
    assert_eq!(init["type"], "session.init");
    assert_eq!(init.pointer("/payload/fc_duplex"), Some(&json!(true)));
    assert_eq!(init.pointer("/payload/input_mode"), Some(&json!("audio")));
    assert_eq!(init.pointer("/payload/generate_audio"), Some(&json!(false)));
    assert_eq!(
        init.pointer("/payload/system/segments/0/text"),
        Some(&json!("QA scripted protocol only."))
    );
    assert_eq!(
        init.pointer("/payload/tools/0/function/name"),
        Some(&json!("read"))
    );
    emit(ws,json!({"type":"session.created","session_id":"mini-sess-qa","mode":"audio",
        "model":MODEL,"resume":false,"session_config":{"fc_duplex":true,"input_mode":"audio","generate_audio":false}})).await;
}

async fn spawn<F, Fut>(mini: bool, audio: bool, run: F) -> (String, JoinHandle<()>)
where
    F: FnOnce(Socket) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (tcp, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        let mut ws = accept_hdr_async(
            tcp,
            realtime_callback::fixture_callback(move |req: &Request, mut response: Response| {
                assert_eq!(req.uri().path(), "/v1/realtime");
                assert_eq!(
                    req.headers()
                        .get(header::AUTHORIZATION)
                        .and_then(|x| x.to_str().ok()),
                    Some("Bearer qa-only-auth-token")
                );
                let pairs: std::collections::HashMap<_, _> =
                    url::form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes())
                        .into_owned()
                        .collect();
                assert_eq!(pairs.get("model").map(String::as_str), Some(MODEL));
                assert!(
                    !req.uri()
                        .query()
                        .unwrap_or("")
                        .contains("qa-only-auth-token")
                );
                if mini {
                    assert_eq!(pairs.get("mode").map(String::as_str), Some("audio"));
                    assert_eq!(
                        req.headers()
                            .get(header::SEC_WEBSOCKET_PROTOCOL)
                            .and_then(|v| v.to_str().ok()),
                        Some("map.realtime")
                    );
                    response.headers_mut().insert(
                        header::SEC_WEBSOCKET_PROTOCOL,
                        header::HeaderValue::from_static("map.realtime"),
                    );
                }
                response
            }),
        )
        .await
        .expect("loopback WebSocket accept failed");
        if mini {
            setup_mini(&mut ws).await;
        } else {
            setup_llama(&mut ws, audio).await;
        }
        run(ws).await;
    });
    (endpoint, task)
}
async fn client(endpoint: String, mini: bool, audio: bool) -> RealtimeSession {
    let mut session = timeout(
        WAIT,
        RealtimeSession::connect(config(endpoint, mini, audio), &CancellationToken::new()),
    )
    .await
    .expect("connect timed out")
    .expect("connect failed");
    assert!(matches!(event(&mut session).await, ServerEvent::Ready));
    session
}

async fn start_text(ws: &mut Socket) {
    let item = read(ws).await;
    assert_eq!(item["type"], "conversation.item.create");
    assert_eq!(
        item.pointer("/item/content/0/type"),
        Some(&json!("input_text"))
    );
    assert_eq!(
        item.pointer("/item/content/0/text"),
        Some(&json!("QA user input"))
    );
    let create = read(ws).await;
    assert_eq!(create["type"], "response.create");
    assert_eq!(
        create.pointer("/response/max_output_tokens"),
        Some(&json!(64))
    );
    emit(ws,json!({"type":"response.created","response":{"id":RESP,"object":"realtime.response","status":"in_progress"}})).await;
}
async fn send_text(session: &mut RealtimeSession) {
    session
        .send(ClientEvent::Text("QA user input".into()))
        .await
        .unwrap();
    session.send(ClientEvent::Respond).await.unwrap();
}
fn call_item(id: &str, call_id: &str, args: &str, status: &str) -> Value {
    json!({"id":id,"object":"realtime.item","type":"function_call","status":status,"name":"read","call_id":call_id,"arguments":args})
}
async fn stream_call(ws: &mut Socket, item: &str, call_id: &str, args: &str, output_index: usize) {
    emit(ws,json!({"type":"response.output_item.added","response_id":RESP,"output_index":output_index,"item":call_item(item,call_id,"","in_progress")})).await;
    // ASCII fixture split at a boundary for fragmented arguments.
    let (left, right) = args.split_at(args.len() / 2);
    for fragment in [left, right] {
        emit(ws,json!({"type":"response.function_call_arguments.delta","response_id":RESP,"item_id":item,
            "output_index":output_index,"call_id":call_id,"delta":fragment})).await;
    }
    emit(
        ws,
        json!({"type":"response.function_call_arguments.done","response_id":RESP,"item_id":item,
        "output_index":output_index,"call_id":call_id,"name":"read","arguments":args}),
    )
    .await;
}
async fn done(ws: &mut Socket, status: &str, output: Vec<Value>) {
    emit(
        ws,
        json!({"type":"response.done","response":{"id":RESP,"object":"realtime.response",
        "status":status,"output":output,"usage":{"output_tokens":14}}}),
    )
    .await;
}

#[tokio::test]
async fn qa_llama_tool_is_unobservable_until_completed_batch_then_result_exactly_once() {
    let (release, wait_final) = oneshot::channel();
    let (emitted, wire_ready) = oneshot::channel();
    let (endpoint,task)=spawn(false,false,move |mut ws|async move{
        start_text(&mut ws).await;
        // Added / delta / args.done / item.done do NOT authorize a tool.
        stream_call(&mut ws,ITEM,CALL,ARGS,0).await;
        emit(&mut ws,json!({"type":"response.output_item.done","response_id":RESP,"output_index":0,
            "item":call_item(ITEM,CALL,ARGS,"completed")})).await;
        // Freeze the fixture after the exact upstream .done frames, but before
        // response.done. The client must not publish an actionable event.
        emitted.send(()).unwrap();
        wait_final.await.unwrap();
        done(&mut ws,"completed",vec![call_item(ITEM,CALL,ARGS,"completed")]).await;
        let result=read(&mut ws).await;
        assert_eq!(result["type"],"conversation.item.create");
        assert_eq!(result.pointer("/item/type"),Some(&json!("function_call_output")));
        assert_eq!(result.pointer("/item/call_id"),Some(&json!(CALL)));
        assert_eq!(result.pointer("/item/output"),Some(&json!("fixture result")));
        let next=read(&mut ws).await;
        assert_eq!(next["type"],"response.create");
        emit(&mut ws,json!({"type":"response.created","response":{"id":"resp_002","status":"in_progress"}})).await;
        emit(&mut ws,json!({"type":"response.done","response":{"id":"resp_002","status":"completed","output":[]}})).await;
    }).await;
    let mut s = client(endpoint, false, false).await;
    send_text(&mut s).await;
    timeout(WAIT, wire_ready).await.unwrap().unwrap();
    assert!(
        timeout(Duration::from_millis(250), s.recv()).await.is_err(),
        "tool escaped before response.done"
    );
    release.send(()).unwrap();
    let mut count = 0;
    loop {
        match event(&mut s).await {
            ServerEvent::ToolCall(call) => {
                count += 1;
                assert_eq!(call.id, CALL);
                assert_eq!(call.name, "read");
                assert_eq!(call.arguments, json!({"path":"qa-only.txt"}));
            }
            ServerEvent::Usage(_) => {}
            ServerEvent::ResponseDone { cancelled: false } => break,
            _ => panic!("unexpected event after completion"),
        }
    }
    assert_eq!(count, 1);
    assert!(
        s.send(ClientEvent::Respond).await.is_err(),
        "can't continue without all results"
    );
    assert!(
        s.send(ClientEvent::ToolResult {
            call_id: "wrong".into(),
            output: "no".into()
        })
        .await
        .is_err()
    );
    s.send(ClientEvent::ToolResult {
        call_id: CALL.into(),
        output: "fixture result".into(),
    })
    .await
    .unwrap();
    assert!(
        s.send(ClientEvent::ToolResult {
            call_id: CALL.into(),
            output: "duplicate".into()
        })
        .await
        .is_err()
    );
    s.send(ClientEvent::Respond).await.unwrap();
    assert!(matches!(
        event(&mut s).await,
        ServerEvent::ResponseDone { cancelled: false }
    ));
    close(&mut s).await;
    join(task).await;
}

#[tokio::test]
async fn qa_llama_server_cancelled_with_arguments_done_never_dispatches() {
    let (endpoint, task) = spawn(false, false, |mut ws| async move {
        start_text(&mut ws).await;
        // Upstream emits the same args.done even for canceled responses,
        // possibly with malformed partial JSON. Completed-looking call alone
        // must never be actionable.
        stream_call(&mut ws, ITEM, CALL, ARGS, 0).await;
        emit(
            &mut ws,
            json!({"type":"response.output_item.done","response_id":RESP,"output_index":0,
            "item":call_item(ITEM,CALL,ARGS,"cancelled")}),
        )
        .await;
        done(
            &mut ws,
            "cancelled",
            vec![call_item(ITEM, CALL, ARGS, "cancelled")],
        )
        .await;
    })
    .await;
    let mut s = client(endpoint, false, false).await;
    send_text(&mut s).await;
    loop {
        match event(&mut s).await {
            ServerEvent::Usage(_) => {}
            ServerEvent::ResponseDone { cancelled: true } => break,
            _ => panic!("canceled tool dispatched or incorrect state"),
        }
    }
    assert!(
        s.send(ClientEvent::ToolResult {
            call_id: CALL.into(),
            output: "must not send".into()
        })
        .await
        .is_err()
    );
    close(&mut s).await;
    join(task).await;
}

#[tokio::test]
async fn qa_llama_local_cancel_wins_completed_race_and_suppresses_late_audio() {
    let (endpoint,task)=spawn(false,true,|mut ws|async move{
        start_text(&mut ws).await;
        emit(&mut ws,json!({"type":"response.output_text.delta","response_id":RESP,
            "item_id":"spoken","output_index":0,"content_index":0,"delta":"before cancel"})).await;
        assert_eq!(read(&mut ws).await["type"],"response.cancel");
        emit(&mut ws,json!({"type":"response.output_audio.delta","response_id":RESP,
            "item_id":"spoken","output_index":0,"content_index":1,"delta":STANDARD.encode([1u8,0,2,0])})).await;
        stream_call(&mut ws,ITEM,CALL,ARGS,1).await;
        // Race: backend reports completed even after locally requested cancel.
        done(&mut ws,"completed",vec![call_item(ITEM,CALL,ARGS,"completed")]).await;
    }).await;
    let mut s = client(endpoint, false, true).await;
    send_text(&mut s).await;
    assert!(matches!(event(&mut s).await,ServerEvent::TextDelta(x) if x=="before cancel"));
    s.send(ClientEvent::Cancel).await.unwrap();
    loop {
        match event(&mut s).await {
            ServerEvent::Usage(_) => {}
            ServerEvent::ResponseDone { cancelled: true } => break,
            _ => panic!("late/cancelled output escaped"),
        }
    }
    close(&mut s).await;
    join(task).await;
}

#[tokio::test]
async fn qa_llama_conflicting_duplicate_call_ids_reject_whole_batch() {
    let (endpoint, task) = spawn(false, false, |mut ws| async move {
        start_text(&mut ws).await;
        stream_call(&mut ws, ITEM, CALL, ARGS, 0).await;
        let different = r#"{"path":"other.txt"}"#;
        stream_call(&mut ws, "item_conflict", CALL, different, 1).await;
        done(
            &mut ws,
            "completed",
            vec![
                call_item(ITEM, CALL, ARGS, "completed"),
                call_item("item_conflict", CALL, different, "completed"),
            ],
        )
        .await;
    })
    .await;
    let mut s = client(endpoint, false, false).await;
    send_text(&mut s).await;
    match timeout(WAIT, s.recv())
        .await
        .expect("no error on duplicate batch")
    {
        Err(_) => {}
        _ => panic!("partial batch escaped despite conflicting duplicate call ID"),
    }
    assert!(
        s.send(ClientEvent::ToolResult {
            call_id: CALL.into(),
            output: "bad".into()
        })
        .await
        .is_err()
    );
    join(task).await;
}

#[tokio::test]
async fn qa_llama_final_arguments_must_match_streamed_arguments() {
    let (endpoint, task) = spawn(false, false, |mut ws| async move {
        start_text(&mut ws).await;
        stream_call(&mut ws, ITEM, CALL, ARGS, 0).await;
        done(
            &mut ws,
            "completed",
            vec![call_item(
                ITEM,
                CALL,
                r#"{"path":"not-approved.txt"}"#,
                "completed",
            )],
        )
        .await;
    })
    .await;
    let mut s = client(endpoint, false, false).await;
    send_text(&mut s).await;
    assert!(
        timeout(WAIT, s.recv()).await.unwrap().is_err(),
        "mismatched final call accepted or emitted"
    );
    assert!(
        s.send(ClientEvent::Text("retry".into())).await.is_err(),
        "invalid connection reused"
    );
    join(task).await;
}

#[tokio::test]
async fn qa_llama_pcm_wire_bytes_and_output_rate_are_exact() {
    let pcm = vec![i16::MIN, -1, 0, 1, i16::MAX];
    let expected: Vec<u8> = pcm.iter().flat_map(|x| x.to_le_bytes()).collect();
    let output = expected.clone();
    let (endpoint,task)=spawn(false,true,move |mut ws|async move{
        let append=read(&mut ws).await;
        assert_eq!(append["type"],"input_audio_buffer.append");
        assert_eq!(STANDARD.decode(append["audio"].as_str().unwrap()).unwrap(),expected);
        assert_eq!(read(&mut ws).await["type"],"input_audio_buffer.commit");
        emit(&mut ws,json!({"type":"input_audio_buffer.committed","item_id":"audio1","previous_item_id":null})).await;
        assert_eq!(read(&mut ws).await["type"],"response.create");
        emit(&mut ws,json!({"type":"response.created","response":{"id":RESP,"status":"in_progress"}})).await;
        emit(&mut ws,json!({"type":"response.output_audio.delta","response_id":RESP,
            "item_id":"output1","output_index":0,"content_index":0,"delta":STANDARD.encode(output)})).await;
        done(&mut ws,"completed",vec![]).await;
    }).await;
    let mut s = client(endpoint, false, true).await;
    assert_eq!(s.capabilities().input_sample_rate, 16_000);
    assert_eq!(s.capabilities().output_sample_rate, Some(24_000));
    assert!(!s.capabilities().full_duplex);
    assert!(!s.capabilities().video_input);
    assert!(s.send(ClientEvent::Audio { pcm: vec![] }).await.is_err());
    s.send(ClientEvent::Audio { pcm: pcm.clone() })
        .await
        .unwrap();
    s.send(ClientEvent::Commit).await.unwrap();
    s.send(ClientEvent::Respond).await.unwrap();
    assert!(
        matches!(event(&mut s).await,ServerEvent::AudioDelta{pcm:got,sample_rate:24_000} if got==pcm)
    );
    loop {
        match event(&mut s).await {
            ServerEvent::Usage(_) => {}
            ServerEvent::ResponseDone { cancelled: false } => break,
            _ => panic!("unexpected PCM response event"),
        }
    }
    close(&mut s).await;
    join(task).await;
}

#[tokio::test]
async fn qa_llama_unassociated_transcript_is_not_treated_as_user_speech() {
    let (endpoint,task)=spawn(false,false,|mut ws|async move{
        start_text(&mut ws).await;
        // Upstream input_audio_transcription.completed belongs to a dedicated
        // transcription session, not this text-only conversation. An arbitrary
        // item_id must not inject a user message into hooks, session or context.
        emit(&mut ws,json!({"type":"conversation.item.input_audio_transcription.completed",
            "item_id":"unknown-foreign-audio","content_index":0,"transcript":"spoofed user speech"})).await;
        let _=timeout(Duration::from_millis(500),ws.next()).await;
    }).await;
    let mut s = client(endpoint, false, false).await;
    send_text(&mut s).await;
    match timeout(WAIT, s.recv())
        .await
        .expect("client did not settle on foreign transcript")
    {
        Err(_) | Ok(ServerEvent::Closed) => {}
        Ok(ServerEvent::InputTranscript(_)) => panic!("unassociated transcript injected"),
        _ => panic!("unexpected event on transcript attack"),
    }
    join(task).await;
}

#[tokio::test]
async fn qa_malformed_wire_closes_session_and_prevents_retry() {
    let (endpoint,task)=spawn(false,false,|mut ws|async move{
        start_text(&mut ws).await;
        ws.send(Message::Text("{malformed-json".into())).await.unwrap();
        // Try to trick a client that reads again after invalid JSON.
        emit(&mut ws,json!({"type":"response.output_text.delta","response_id":RESP,"delta":"must not appear"})).await;
    }).await;
    let mut s = client(endpoint, false, false).await;
    send_text(&mut s).await;
    assert!(timeout(WAIT, s.recv()).await.unwrap().is_err());
    assert!(
        timeout(WAIT, s.recv()).await.unwrap().is_err(),
        "broken connection was read again"
    );
    assert!(
        s.send(ClientEvent::Cancel).await.is_err(),
        "broken connection still accepted writes"
    );
    join(task).await;
}

#[tokio::test]
async fn qa_mini_unit_buffers_call_until_commit_and_roundtrips_exact_id() {
    let (release, wait_final) = oneshot::channel();
    let (emitted, wire_ready) = oneshot::channel();
    let (endpoint,task)=spawn(true,false,move |mut ws|async move{
        let unit=read(&mut ws).await;
        assert_eq!(unit["type"],"input.append");
        let input_id=unit.pointer("/input/input_id").unwrap().as_str().unwrap();
        let data=STANDARD.decode(unit.pointer("/input/audio_base64").unwrap().as_str().unwrap()).unwrap();
        assert_eq!(data.len(),16000*4);
        assert_eq!(f32::from_le_bytes(data[..4].try_into().unwrap()),-1.0);
        assert_eq!(f32::from_le_bytes(data[4..8].try_into().unwrap()),0.5);
        assert!(unit.pointer("/input/video_frames").is_none());
        emit(&mut ws,json!({"type":"response.unit.started","unit_index":0,"input_id":input_id,
            "tool_events":[],"standalone_events":[]})).await;
        emit(&mut ws,json!({"type":"response.spoken.end","unit_index":0,"reason":"listen"})).await;
        emit(&mut ws,json!({"type":"response.tool_call.begin","unit_index":0,"tool_call_id":"tc_000001"})).await;
        emit(&mut ws,json!({"type":"response.tool_call.done","unit_index":0,"tool_call_id":"tc_000001",
            "call":{"name":"read","arguments":{"path":"qa-only.txt"}}})).await;
        emitted.send(()).unwrap();
        wait_final.await.unwrap();
        emit(&mut ws,json!({"type":"response.non_spoken.end","unit_index":0,"reason":"eos"})).await;
        emit(&mut ws,json!({"type":"response.unit.committed","unit_index":0})).await;
        let result=read(&mut ws).await;
        assert_eq!(result,json!({"type":"input.tool_result","tool_call_id":"tc_000001","content":"fixture result"}));
        assert_eq!(read(&mut ws).await["type"],"session.close");
    }).await;
    let mut s = client(endpoint, true, false).await;
    assert!(s.capabilities().full_duplex);
    assert!(!s.capabilities().text_input);
    assert!(!s.capabilities().video_input);
    assert!(!s.capabilities().cancel_response);
    let mut pcm = vec![0i16; 16000];
    pcm[0] = i16::MIN;
    pcm[1] = 16384;
    assert!(
        s.send(ClientEvent::Text("not a Mini FC unit".into()))
            .await
            .is_err()
    );
    assert!(
        s.send(ClientEvent::Unit {
            pcm: vec![0i16; 15999],
            image_png: None
        })
        .await
        .is_err()
    );
    s.send(ClientEvent::Unit {
        pcm,
        image_png: None,
    })
    .await
    .unwrap();
    assert!(matches!(event(&mut s).await, ServerEvent::Listening));
    timeout(WAIT, wire_ready).await.unwrap().unwrap();
    assert!(
        timeout(Duration::from_millis(250), s.recv()).await.is_err(),
        "Mini tool escaped before commit"
    );
    release.send(()).unwrap();
    assert!(
        matches!(event(&mut s).await,ServerEvent::ToolCall(call) if call.id=="tc_000001" && call.arguments==json!({"path":"qa-only.txt"}))
    );
    assert!(matches!(event(&mut s).await, ServerEvent::UnitCommitted));
    s.send(ClientEvent::ToolResult {
        call_id: "tc_000001".into(),
        output: "fixture result".into(),
    })
    .await
    .unwrap();
    assert!(
        s.send(ClientEvent::ToolResult {
            call_id: "tc_000001".into(),
            output: "duplicate".into()
        })
        .await
        .is_err()
    );
    close(&mut s).await;
    join(task).await;
}

#[tokio::test]
async fn qa_mini_aborted_non_spoken_unit_never_dispatches_prior_draft() {
    let (endpoint, task) = spawn(true, false, |mut ws| async move {
        let unit = read(&mut ws).await;
        let id = unit.pointer("/input/input_id").unwrap().as_str().unwrap();
        emit(
            &mut ws,
            json!({"type":"response.unit.started","unit_index":0,"input_id":id,
            "tool_events":[],"standalone_events":[]}),
        )
        .await;
        emit(
            &mut ws,
            json!({"type":"response.tool_call.begin","unit_index":0,"tool_call_id":"tc_abort"}),
        )
        .await;
        emit(
            &mut ws,
            json!({"type":"response.tool_call.done","unit_index":0,"tool_call_id":"tc_abort",
            "call":{"name":"read","arguments":{"path":"qa-only.txt"}}}),
        )
        .await;
        // Actual runtime._emit_non_spoken_end emits warning, maps abort to
        // no_action, finalizes and then STILL emits unit.committed.
        emit(
            &mut ws,
            json!({"type":"response.warning","unit_index":0,"code":"abort",
            "message":"non-spoken generation ended with abort; mapped to no_action"}),
        )
        .await;
        emit(
            &mut ws,
            json!({"type":"response.non_spoken.end","unit_index":0,"reason":"no_action"}),
        )
        .await;
        emit(
            &mut ws,
            json!({"type":"response.unit.committed","unit_index":0}),
        )
        .await;
    })
    .await;
    let mut s = client(endpoint, true, false).await;
    s.send(ClientEvent::Unit {
        pcm: vec![0; 16000],
        image_png: None,
    })
    .await
    .unwrap();
    match timeout(WAIT, s.recv()).await.unwrap() {
        Err(_) | Ok(ServerEvent::UnitCommitted) | Ok(ServerEvent::Error(_)) => {}
        _ => panic!("aborted Mini unit dispatched or wrong state"),
    }
    assert!(
        s.send(ClientEvent::ToolResult {
            call_id: "tc_abort".into(),
            output: "bad".into()
        })
        .await
        .is_err()
    );
    join(task).await;
}

#[tokio::test]
async fn qa_mini_server_closed_is_terminal_even_if_socket_still_open() {
    let (endpoint, task) = spawn(true, false, |mut ws| async move {
        emit(&mut ws, json!({"type":"session.closed","reason":"timeout"})).await;
        // Keep the TCP transport around briefly to prove that protocol close
        // must become terminal independently of WebSocket close handshake.
        let _ = timeout(Duration::from_millis(700), ws.next()).await;
    })
    .await;
    let mut s = client(endpoint, true, false).await;
    assert!(matches!(event(&mut s).await, ServerEvent::Closed));
    assert!(
        s.send(ClientEvent::Unit {
            pcm: vec![0; 16000],
            image_png: None
        })
        .await
        .is_err()
    );
    assert!(timeout(WAIT, s.recv()).await.unwrap().is_err());
    join(task).await;
}

#[tokio::test]
async fn qa_reject_unsupported_or_insecure_configuration_before_network() {
    for endpoint in [
        "http://example.invalid:8080",
        "ws://example.invalid",
        "http://user:pass@127.0.0.1:1",
        "ws://127.0.0.1:1?token=secret",
    ] {
        assert!(
            timeout(
                WAIT,
                RealtimeSession::connect(
                    config(endpoint.into(), false, false),
                    &CancellationToken::new()
                )
            )
            .await
            .unwrap()
            .is_err()
        );
    }
    let mut cfg = config("http://127.0.0.1:1".into(), false, false);
    cfg.video = true;
    assert!(
        timeout(
            WAIT,
            RealtimeSession::connect(cfg, &CancellationToken::new())
        )
        .await
        .unwrap()
        .is_err()
    );
    // Audio-generating Mini FC must not silently choose a server-side path.
    assert!(
        timeout(
            WAIT,
            RealtimeSession::connect(
                config("http://127.0.0.1:1".into(), true, true),
                &CancellationToken::new()
            )
        )
        .await
        .unwrap()
        .is_err()
    );
}

#[tokio::test]
async fn qa_llama_silent_handshake_profile_downgrade_is_rejected() {
    for (field, replacement) in [
        ("instructions", json!("not accepted")),
        ("tools", json!([])),
        ("max_output_tokens", json!(1024)),
    ] {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let session = json!({"id":"sess","object":"realtime.session","type":"realtime","model":MODEL,"instructions":"","tools":[],"max_output_tokens":"inf","output_modalities":["text"],"audio":{"input":{"format":{"type":"audio/pcm","rate":16000}}}});
            emit(
                &mut ws,
                json!({"type":"session.created","session":session.clone()}),
            )
            .await;
            let req = read(&mut ws).await;
            let mut accepted = req["session"].clone();
            accepted["id"] = json!("sess");
            accepted["model"] = json!(MODEL);
            accepted["object"] = json!("realtime.session");
            accepted[field] = replacement;
            emit(
                &mut ws,
                json!({"type":"session.updated","session":accepted}),
            )
            .await;
        });
        assert!(
            timeout(
                WAIT,
                RealtimeSession::connect(config(endpoint, false, false), &CancellationToken::new())
            )
            .await
            .unwrap()
            .is_err(),
            "silent downgrade of {field} accepted"
        );
        join(task).await;
    }
}

#[tokio::test]
async fn qa_llama_conflicting_output_item_done_discards_entire_batch() {
    let (endpoint, task) = spawn(false, false, |mut ws| async move {
        start_text(&mut ws).await;
        stream_call(&mut ws, ITEM, CALL, ARGS, 0).await;
        emit(&mut ws, json!({"type":"response.output_item.done","response_id":RESP,"output_index":0,
            "item":call_item(ITEM,CALL,r#"{"path":"forged.txt"}"#,"completed")})).await;
        // Even subsequent matching final cannot rescue the invalid item.
        let item = call_item(ITEM,CALL,ARGS,"completed");
        let _ = ws.send(Message::Text(json!({"type":"response.done","response":{"id":RESP,"status":"completed","output":[item]}}).to_string().into())).await;
    }).await;
    let mut s = client(endpoint, false, false).await;
    send_text(&mut s).await;
    assert!(timeout(WAIT, s.recv()).await.unwrap().is_err());
    assert!(
        s.send(ClientEvent::ToolResult {
            call_id: CALL.into(),
            output: "bad".into()
        })
        .await
        .is_err()
    );
    join(task).await;
}

#[tokio::test]
async fn qa_remote_error_code_and_message_cannot_leak_server_chosen_secrets() {
    let (endpoint,task) = spawn(false,false,|mut ws| async move {
        start_text(&mut ws).await;
        emit(&mut ws,json!({"type":"error","error":{"code":"fixture_secret_761342","message":"private payload 914655"}})).await;
    }).await;
    let mut s = client(endpoint, false, false).await;
    send_text(&mut s).await;
    let error = match timeout(WAIT, s.recv()).await.unwrap() {
        Err(error) => format!("{error:?} / {error}"),
        Ok(_) => panic!("remote error not treated as terminal"),
    };
    assert!(error.contains("unknown_error"));
    assert!(!error.contains("761342") && !error.contains("914655"));
    assert!(s.send(ClientEvent::Text("retry".into())).await.is_err());
    join(task).await;
}
