use super::*;
use serde_json::json;
use tokio_tungstenite::tungstenite::handshake::server::{
    Callback, ErrorResponse, Request, Response,
};

/// Loopback fixtures inspect the request and return headers, not rejection
/// responses. Keep their closures infallible; tungstenite's Callback trait
/// fixes the large ErrorResponse type at this one adapter boundary.
pub(super) struct FixtureCallback<F>(F);

pub(super) fn fixture_callback<F>(callback: F) -> FixtureCallback<F>
where
    F: FnOnce(&Request, Response) -> Response,
{
    FixtureCallback(callback)
}

impl<F> Callback for FixtureCallback<F>
where
    F: FnOnce(&Request, Response) -> Response,
{
    #[allow(
        clippy::result_large_err,
        reason = "tungstenite Callback mandates ErrorResponse; this fixture adapter returns Ok only"
    )]
    fn on_request(self, request: &Request, response: Response) -> Result<Response, ErrorResponse> {
        Ok((self.0)(request, response))
    }
}

pub(super) fn config(protocol: RealtimeProtocol) -> RealtimeConfig {
    RealtimeConfig {
        endpoint: "http://127.0.0.1:8080/v1".into(),
        model: "test-model".into(),
        api_key: None,
        protocol,
        instructions: "You are an assistant.".into(),
        tools: vec![ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: json!({"type":"object"}),
        }],
        output_audio: protocol == RealtimeProtocol::LlamaCpp,
        max_output_tokens: 512,
        reference_audio_wav: None,
        video: false,
    }
}

#[test]
fn endpoint_restricts_plaintext_and_credentials() {
    let mut cfg = config(RealtimeProtocol::LlamaCpp);
    assert_eq!(
        endpoint(&cfg).unwrap().as_str(),
        "ws://127.0.0.1:8080/v1/realtime?model=test-model"
    );
    cfg.endpoint = "https://example.org/prefix/v1/".into();
    assert_eq!(
        endpoint(&cfg).unwrap().as_str(),
        "wss://example.org/prefix/v1/realtime?model=test-model"
    );
    cfg.endpoint = "ws://192.168.1.2:8080".into();
    assert!(endpoint(&cfg).is_err());
    cfg.endpoint = "wss://user:secret@example.org/v1/realtime".into();
    assert!(endpoint(&cfg).is_err());
    cfg.endpoint = "ws://localhost:8080/v1/realtime?api_key=secret".into();
    assert!(endpoint(&cfg).is_err());
}

#[test]
fn setup_uses_real_responses_tools_and_native_audio() {
    let cfg = config(RealtimeProtocol::LlamaCpp);
    let event = initial_config(&cfg, 16000).unwrap();
    assert_eq!(event["session"]["tools"][0]["name"], "read_file");
    assert!(event["session"]["tools"][0].get("function").is_none());
    assert_eq!(
        event["session"]["audio"]["input"]["format"],
        json!({"type":"audio/pcm","rate":16000})
    );
    assert_eq!(
        event["session"]["output_modalities"],
        json!(["text", "audio"])
    );
    let created = json!({"type":"session.created","session":{"model":"test-model","audio":{
        "input":{"format":{"type":"audio/pcm","rate":16000}},
        "output":{"format":{"type":"audio/pcm","rate":24000}}
    }}});
    assert_eq!(session_rates(&created, &cfg).unwrap(), (16000, Some(24000)));
    let mut wrong = created.clone();
    wrong["session"]["model"] = json!("other-model");
    assert!(session_rates(&wrong, &cfg).is_err());
}

fn start(c: &mut Codec) {
    c.encode(ClientEvent::Text("read it".into())).unwrap();
    c.encode(ClientEvent::Respond).unwrap();
    c.decode(
        &json!({"type":"response.created","response":{"id":"response_1"}}),
        &mut VecDeque::new(),
    )
    .unwrap();
}

fn add_call(c: &mut Codec, events: &mut VecDeque<ServerEvent>) {
    for event in [
        json!({"type":"response.output_item.added","response_id":"response_1","item":{"id":"item_1","type":"function_call","call_id":"call_1","name":"read_file","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","response_id":"response_1","item_id":"item_1","call_id":"call_1","delta":"{\"path\":"}),
        json!({"type":"response.function_call_arguments.delta","response_id":"response_1","item_id":"item_1","call_id":"call_1","delta":"\"README.md\"}"}),
        json!({"type":"response.function_call_arguments.done","response_id":"response_1","item_id":"item_1","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"README.md\"}"}),
    ] {
        c.decode(&event, events).unwrap();
    }
    assert!(events.is_empty());
}

fn completion(status: &str) -> Value {
    json!({"type":"response.done","response":{"id":"response_1","status":status,"usage":{"output_tokens":12},"output":[
        {"type":"function_call","id":"item_1","call_id":"call_1","name":"read_file","status":status,"arguments":"{\"path\":\"README.md\"}"}
    ]}})
}

#[test]
fn completed_calls_release_once_and_results_are_correlated() {
    let mut c = Codec::new(&config(RealtimeProtocol::LlamaCpp));
    start(&mut c);
    let mut events = VecDeque::new();
    add_call(&mut c, &mut events);
    c.decode(&completion("completed"), &mut events).unwrap();
    assert!(matches!(
        events.pop_front(),
        Some(ServerEvent::Usage(Usage {
            completion_tokens: 12,
            ..
        }))
    ));
    assert!(
        matches!(events.pop_front(),Some(ServerEvent::ToolCall(ToolCall{id,name,arguments})) if id=="call_1" && name=="read_file" && arguments==json!({"path":"README.md"}))
    );
    assert!(matches!(
        events.pop_front(),
        Some(ServerEvent::ResponseDone { cancelled: false })
    ));
    assert!(c.encode(ClientEvent::Respond).is_err());
    let result = c
        .encode(ClientEvent::ToolResult {
            call_id: "call_1".into(),
            output: "content".into(),
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        result,
        json!({"type":"conversation.item.create","item":{"type":"function_call_output","call_id":"call_1","output":"content"}})
    );
    assert!(
        c.encode(ClientEvent::ToolResult {
            call_id: "call_1".into(),
            output: "duplicate".into()
        })
        .is_err()
    );
    assert!(c.encode(ClientEvent::Respond).is_ok());
}

#[test]
fn cancelled_response_does_not_emit_calls_even_if_completed_races() {
    for status in ["cancelled", "completed"] {
        let mut c = Codec::new(&config(RealtimeProtocol::LlamaCpp));
        start(&mut c);
        let mut events = VecDeque::new();
        add_call(&mut c, &mut events);
        c.encode(ClientEvent::Cancel).unwrap();
        c.decode(&completion(status), &mut events).unwrap();
        assert!(
            events
                .iter()
                .all(|e| !matches!(e, ServerEvent::ToolCall(_)))
        );
        assert!(matches!(
            events.back(),
            Some(ServerEvent::ResponseDone { cancelled: true })
        ));
    }
}

#[test]
fn mismatched_final_arguments_fail_closed() {
    let mut c = Codec::new(&config(RealtimeProtocol::LlamaCpp));
    start(&mut c);
    let mut events = VecDeque::new();
    add_call(&mut c, &mut events);
    let mut wrong = completion("completed");
    wrong["response"]["output"][0]["arguments"] = json!("{\"path\":\"wrong\"}");
    assert!(c.decode(&wrong, &mut events).is_err());
    assert!(
        events
            .iter()
            .all(|e| !matches!(e, ServerEvent::ToolCall(_)))
    );
}

#[test]
fn llama_pcm_interleave_and_commit_are_explicit() {
    let mut c = Codec::new(&config(RealtimeProtocol::LlamaCpp));
    let input = c
        .encode(ClientEvent::Audio {
            pcm: vec![i16::MIN, 0, i16::MAX],
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        input,
        json!({"type":"input_audio_buffer.append","audio":"AIAAAP9/"})
    );
    assert!(c.encode(ClientEvent::Respond).is_err());
    c.encode(ClientEvent::Commit).unwrap();
    c.encode(ClientEvent::RespondWith {
        max_output_tokens: 32,
        tool_choice: None,
    })
    .unwrap();
    let mut events = VecDeque::new();
    c.decode(
        &json!({"type":"response.created","response":{"id":"resp"}}),
        &mut events,
    )
    .unwrap();
    c.decode(
        &json!({"type":"response.output_audio.delta","response_id":"resp","delta":"AIAAAP9/"}),
        &mut events,
    )
    .unwrap();
    assert!(
        matches!(events.pop_front(),Some(ServerEvent::AudioDelta{pcm,sample_rate:24000}) if pcm==[-32768,0,32767])
    );
    assert!(c.encode(ClientEvent::Audio { pcm: vec![1] }).is_err());
}

#[test]
fn minicpm_protocol_uses_one_second_float32_units_and_committed_calls() {
    let mut cfg = config(RealtimeProtocol::MiniCpm);
    cfg.output_audio = false;
    let init = initial_config(&cfg, 16000).unwrap();
    assert_eq!(init["payload"]["fc_duplex"], true);
    assert_eq!(init["payload"]["tools"][0]["function"]["name"], "read_file");
    let mut c = Codec::new(&cfg);
    assert!(
        c.encode(ClientEvent::Unit {
            pcm: vec![0; 15999],
            image_png: None
        })
        .is_err()
    );
    assert!(c.encode(ClientEvent::Text("unsupported".into())).is_err());
    assert!(c.encode(ClientEvent::Cancel).is_err());
    let unit = c
        .encode(ClientEvent::Unit {
            pcm: vec![0; 16000],
            image_png: None,
        })
        .unwrap()
        .unwrap();
    assert_eq!(unit["input"]["input_id"], "input_000001");
    assert_eq!(unit["input"]["audio_base64"].as_str().unwrap().len(), 85336);
    let mut events = VecDeque::new();
    for event in [
        json!({"type":"response.unit.started","unit_index":0,"input_id":"input_000001"}),
        json!({"type":"response.tool_call.begin","unit_index":0,"tool_call_id":"tc_000001"}),
        json!({"type":"response.tool_call.done","unit_index":0,"tool_call_id":"tc_000001","call":{"name":"read_file","arguments":{"path":"README.md"}}}),
    ] {
        c.decode(&event, &mut events).unwrap();
    }
    assert!(events.is_empty());
    c.decode(
        &json!({"type":"response.unit.committed","unit_index":0}),
        &mut events,
    )
    .unwrap();
    assert!(matches!(events.pop_front(), Some(ServerEvent::ToolCall(_))));
    assert!(matches!(
        events.pop_front(),
        Some(ServerEvent::UnitCommitted)
    ));
    let result = c
        .encode(ClientEvent::ToolResult {
            call_id: "tc_000001".into(),
            output: "file content".into(),
        })
        .unwrap()
        .unwrap();
    assert_eq!(
        result,
        json!({"type":"input.tool_result","tool_call_id":"tc_000001","content":"file content"})
    );
}

#[tokio::test]
async fn mini_actor_keeps_receiving_media_while_harness_waits_for_tool() {
    use super::live::{MiniLiveHandle, MiniLiveInput, MiniLiveOutput};
    use base64::Engine;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_tungstenite::accept_hdr_async;

    async fn send(ws: &mut WebSocketStream<TcpStream>, value: Value) {
        ws.send(Message::Text(value.to_string().into()))
            .await
            .unwrap();
    }
    async fn next(ws: &mut WebSocketStream<TcpStream>) -> Value {
        match ws.next().await.unwrap().unwrap() {
            Message::Text(text) => serde_json::from_str(&text).unwrap(),
            _ => panic!("expected protocol JSON"),
        }
    }
    fn wav() -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&38_u32.to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16_u32.to_le_bytes());
        b.extend_from_slice(&1_u16.to_le_bytes());
        b.extend_from_slice(&1_u16.to_le_bytes());
        b.extend_from_slice(&16_000_u32.to_le_bytes());
        b.extend_from_slice(&32_000_u32.to_le_bytes());
        b.extend_from_slice(&2_u16.to_le_bytes());
        b.extend_from_slice(&16_u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&2_u32.to_le_bytes());
        b.extend_from_slice(&0_i16.to_le_bytes());
        b
    }

    tokio::time::timeout(Duration::from_secs(15),async {
        let listener=TcpListener::bind(("127.0.0.1",0)).await.unwrap();
        let endpoint=listener.local_addr().unwrap();
        let (media_seen, media_confirmed)=tokio::sync::oneshot::channel();
        let peer=tokio::spawn(async move {
            let (socket,_)=listener.accept().await.unwrap();
            let mut ws=accept_hdr_async(socket,fixture_callback(|req:&Request,mut res:Response| {
                assert_eq!(req.uri().path(),"/v1/realtime");
                assert_eq!(req.uri().query(),Some("model=test-model&mode=audio"));
                assert_eq!(req.headers()[header::SEC_WEBSOCKET_PROTOCOL],"map.realtime");
                res.headers_mut().insert(header::SEC_WEBSOCKET_PROTOCOL,header::HeaderValue::from_static("map.realtime"));
                res
            })).await.unwrap();
            let init=next(&mut ws).await;
            assert_eq!(init["type"],"session.init");
            assert_eq!(init["payload"]["fc_duplex"],true);
            assert!(init["payload"]["tts_prompt_audio"].is_string());
            send(&mut ws,json!({"type":"session.created","session_id":"s","mode":"audio","model":"test-model","session_config":{"fc_duplex":true,"input_mode":"audio","generate_audio":true}})).await;

            let first=next(&mut ws).await;
            assert_eq!(first["type"],"input.append");
            let id=first["input"]["input_id"].clone();
            send(&mut ws,json!({"type":"response.unit.started","unit_index":0,"input_id":id,"tool_events":[]})).await;
            send(&mut ws,json!({"type":"response.spoken.delta","unit_index":0,"steps":[{"kind":"text","text":"checking"}]})).await;
            send(&mut ws,json!({"type":"response.spoken.end","unit_index":0,"reason":"slot_end"})).await;
            send(&mut ws,json!({"type":"response.tool_call.begin","unit_index":0,"tool_call_id":"tc_000001"})).await;
            send(&mut ws,json!({"type":"response.tool_call.done","unit_index":0,"tool_call_id":"tc_000001","call":{"name":"read_file","arguments":{"path":"README.md"}}})).await;
            send(&mut ws,json!({"type":"response.unit.committed","unit_index":0})).await;

            // The harness has not returned its tool result. A second native
            // audio unit must still arrive and produce real-time media.
            let second=next(&mut ws).await;
            assert_eq!(second["type"],"input.append");
            assert_eq!(second["input"]["input_id"],"input_000002");
            let id=second["input"]["input_id"].clone();
            send(&mut ws,json!({"type":"response.unit.started","unit_index":1,"input_id":id,"tool_events":[]})).await;
            let audio=base64::engine::general_purpose::STANDARD.encode(0.25_f32.to_le_bytes());
            send(&mut ws,json!({"type":"response.spoken.delta","unit_index":1,"steps":[{"kind":"text","text":"still listening"}],"sample_rate":24000,"audio":audio})).await;
            send(&mut ws,json!({"type":"response.spoken.end","unit_index":1,"reason":"listen"})).await;
            send(&mut ws,json!({"type":"response.unit.committed","unit_index":1})).await;
            media_seen.send(()).unwrap();
            let result=next(&mut ws).await;
            assert_eq!(result,json!({"type":"input.tool_result","tool_call_id":"tc_000001","content":"found"}));
            let drain=next(&mut ws).await;
            assert_eq!(drain["type"],"input.append");
            let silence=base64::engine::general_purpose::STANDARD.decode(drain["input"]["audio_base64"].as_str().unwrap()).unwrap();
            assert_eq!(silence.len(),16000*4);
            assert!(silence.iter().all(|x|*x==0));
            send(&mut ws,json!({"type":"response.unit.started","unit_index":2,"input_id":drain["input"]["input_id"],"tool_events":[{"type":"tool_result","tool_call_id":"tc_000001"}]})).await;
            send(&mut ws,json!({"type":"response.spoken.delta","unit_index":2,"steps":[{"kind":"text","text":"finished"}]})).await;
            send(&mut ws,json!({"type":"response.spoken.end","unit_index":2,"reason":"turn_eos"})).await;
            send(&mut ws,json!({"type":"response.unit.committed","unit_index":2})).await;
            assert_eq!(next(&mut ws).await,json!({"type":"session.close"}));
        });

        let mut cfg=config(RealtimeProtocol::MiniCpm);
        cfg.endpoint=format!("ws://{endpoint}");
        cfg.output_audio=true;
        cfg.reference_audio_wav=Some(wav());
        let (input,rx)=mpsc::channel(4);
        let (output,mut media)=mpsc::channel(16);
        let cancel=CancellationToken::new();
        let mut actor=MiniLiveHandle::start(cfg,rx,output,10,5,cancel).await.unwrap();
        assert!(matches!(media.recv().await,Some(MiniLiveOutput::ReadyForAudio)));
        input.send(MiniLiveInput::Frame(vec![1;16_000])).await.unwrap();
        let mut committed_tool=false;
        while !committed_tool {
            match actor.recv().await.unwrap() {
                ServerEvent::ToolCall(call)=>assert_eq!(call.id,"tc_000001"),
                ServerEvent::UnitCommitted=>committed_tool=true,
                ServerEvent::TextDelta(_)=>{}
                event=>panic!("unexpected event {event:?}"),
            }
        }
        // Simulated slow harness work: deliberately don't send any result or
        // poll the harness event receiver until native media arrives.
        input.send(MiniLiveInput::Frame(vec![2;16_000])).await.unwrap();
        media_confirmed.await.unwrap();
        let mut heard=false;
        while !heard {
            if let Some(MiniLiveOutput::Audio{pcm,sample_rate})=media.recv().await {
                assert_eq!(pcm,[8192]);
                assert_eq!(sample_rate,24000);
                heard=true;
            }
        }
        actor.tool_result("tc_000001".into(),"found".into()).await.unwrap();
        input.send(MiniLiveInput::Commit).await.unwrap();
        loop {
            match actor.recv().await.unwrap() {
                ServerEvent::Closed=>break,
                ServerEvent::TextDelta(_)=>{}
                event=>panic!("unexpected event {event:?}"),
            }
        }
        peer.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn mini_video_drain_holds_only_explicitly_authorized_real_frame() {
    use super::live::{MiniLiveHandle, MiniLiveInput, MiniLiveOutput};
    use base64::Engine;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_tungstenite::accept_hdr_async;
    let png=base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScLbtAAAAABJRU5ErkJggg==").unwrap();

    for commit in [
        MiniLiveInput::Commit,
        MiniLiveInput::CommitFile,
        MiniLiveInput::CommitFrozen,
    ] {
        let authorized = !matches!(commit, MiniLiveInput::Commit);
        let png = png.clone();
        tokio::time::timeout(Duration::from_secs(10),async move {
            let listener=TcpListener::bind(("127.0.0.1",0)).await.unwrap();
            let endpoint=listener.local_addr().unwrap();
            let expected_png=base64::engine::general_purpose::STANDARD.encode(&png);
            let peer=tokio::spawn(async move {
                let (socket,_)=listener.accept().await.unwrap();
                let mut ws=accept_hdr_async(socket,fixture_callback(|_:&Request,mut res:Response| {
                    res.headers_mut().insert(header::SEC_WEBSOCKET_PROTOCOL,header::HeaderValue::from_static("map.realtime"));res
                })).await.unwrap();
                let _init=ws.next().await.unwrap().unwrap();
                let session=json!({"type":"session.created","session_id":"s","mode":"omni","model":"test-model","session_config":{"fc_duplex":true,"input_mode":"omni","generate_audio":false}});
                ws.send(Message::Text(session.to_string().into())).await.unwrap();
                let first=match ws.next().await.unwrap().unwrap(){Message::Text(s)=>serde_json::from_str::<Value>(&s).unwrap(),_=>panic!("expected unit")};
                assert_eq!(first["input"]["video_frames"][0],expected_png);
                for event in [
                    json!({"type":"response.unit.started","unit_index":0,"input_id":first["input"]["input_id"],"tool_events":[]}),
                    json!({"type":"response.spoken.end","unit_index":0,"reason":"slot_end"}),
                    json!({"type":"response.unit.committed","unit_index":0}),
                ]{ws.send(Message::Text(event.to_string().into())).await.unwrap();}
                if !authorized {
                    // A generic AV commit without speech end must not replay
                    // the image (socket dropped, no synthetic next frame).
                    let close=match ws.next().await.unwrap().unwrap(){Message::Text(s)=>serde_json::from_str::<Value>(&s).unwrap(),_=>panic!("expected close without replay")};
                    assert_eq!(close,json!({"type":"session.close"}));
                    return;
                }
                let next=match ws.next().await.unwrap().unwrap(){Message::Text(s)=>serde_json::from_str::<Value>(&s).unwrap(),_=>panic!("expected permitted drain")};
                assert_eq!(next["input"]["video_frames"][0],expected_png);
                let bytes=base64::engine::general_purpose::STANDARD.decode(next["input"]["audio_base64"].as_str().unwrap()).unwrap();
                assert_eq!(bytes.len(),64000);assert!(bytes.iter().all(|x|*x==0));
                for event in [
                    json!({"type":"response.unit.started","unit_index":1,"input_id":next["input"]["input_id"],"tool_events":[]}),
                    json!({"type":"response.spoken.end","unit_index":1,"reason":"turn_eos"}),
                    json!({"type":"response.unit.committed","unit_index":1}),
                ]{ws.send(Message::Text(event.to_string().into())).await.unwrap();}
                let close=match ws.next().await.unwrap().unwrap(){Message::Text(s)=>serde_json::from_str::<Value>(&s).unwrap(),_=>panic!("expected close")};
                assert_eq!(close,json!({"type":"session.close"}));
            });
            let mut cfg=config(RealtimeProtocol::MiniCpm);cfg.video=true;cfg.endpoint=format!("ws://{endpoint}");
            let (tx,rx)=mpsc::channel(2);let (out,mut media)=mpsc::channel(2);
            let mut actor=MiniLiveHandle::start(cfg,rx,out,2,1,CancellationToken::new()).await.unwrap();
            assert!(matches!(media.recv().await,Some(MiniLiveOutput::ReadyForAudio)));
            tx.send(MiniLiveInput::Unit{pcm:vec![7;16_000],image_png:Some(png)}).await.unwrap();
            tx.send(commit).await.unwrap();
            if authorized {assert!(matches!(actor.recv().await,Ok(ServerEvent::Closed)));}
            else {assert!(matches!(actor.recv().await,Err(RealtimeError::Unsupported(_))));}
            peer.await.unwrap();
        }).await.unwrap();
    }
}
