//! Wire fixtures correspond to the pinned OpenBMB worker and the C++
//! ws_handler::fc_translate_event. Real loopback HTTP and WebSockets; no
//! weights, physical devices or claims about inference quality.
use super::{
    tests::{config, fixture_callback},
    *,
};
use base64::Engine as _;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

fn listing() -> Value {
    json!({"object":"list","data":[{"object":"model","id":"test-model","owned_by":"openbmb",
        "capabilities":{"modes":["audio","omni"],"request_types":["audio_duplex","omni_duplex"]}}]})
}
fn created(mode: &str) -> Value {
    json!({"type":"session.created","session_id":"s","mode":"full_duplex","model_family":"o5",
        "metrics":{"backend":"llama.cpp-omni"},"session_config":{"model_family":"o5","input_mode":mode,
        "generate_audio":false,"decode_mode":"greedy","decoding_policy":"constrained_decoding",
        "tts_pad_protocol":"revised","max_spoken_tokens":24,"unit_policy":{"unit_sec":1.0,
        "non_spoken_budgets_while_listening":[45],"non_spoken_budgets_while_speaking":[25]}}})
}
async fn respond_http(listener: &TcpListener, code: &str, extra: &str, body: &[u8]) {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        assert!(request.len() < 8192);
        request.push(socket.read_u8().await.unwrap());
    }
    let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
    assert!(request.starts_with("get /prefix/v1/models http/1.1\r\n"));
    assert!(!request.contains("?model") && !request.contains("bearer unexpected"));
    assert!(request.contains("authorization: bearer fixture-only\r\n"));
    socket
        .write_all(
            format!(
                "HTTP/1.1 {code}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    socket.write_all(body).await.unwrap();
}
fn worker_cfg(port: std::net::SocketAddr, video: bool) -> RealtimeConfig {
    let mut cfg = config(RealtimeProtocol::MiniCpmCpp);
    cfg.endpoint = format!("http://{port}/prefix/v1");
    cfg.api_key = Some("fixture-only".into());
    cfg.video = video;
    cfg
}
async fn socket(listener: &TcpListener, video: bool) -> WebSocketStream<TcpStream> {
    let (stream, _) = listener.accept().await.unwrap();
    let callback = fixture_callback(|req: &Request, mut res: Response| {
        assert_eq!(req.uri().path(), "/prefix/v1/realtime");
        assert_eq!(
            req.uri().query(),
            Some(if video {
                "model=test-model&mode=omni"
            } else {
                "model=test-model&mode=audio"
            })
        );
        assert_eq!(
            req.headers()[header::SEC_WEBSOCKET_PROTOCOL],
            "map.realtime"
        );
        assert_eq!(req.headers()[header::AUTHORIZATION], "Bearer fixture-only");
        res.headers_mut().insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            header::HeaderValue::from_static("map.realtime"),
        );
        res
    });
    accept_hdr_async(stream, callback).await.unwrap()
}
async fn next(ws: &mut WebSocketStream<TcpStream>) -> Value {
    let m = ws.next().await.unwrap().unwrap().into_text().unwrap();
    serde_json::from_str(&m).unwrap()
}
async fn send(ws: &mut WebSocketStream<TcpStream>, v: Value) {
    ws.send(Message::Text(v.to_string().into())).await.unwrap()
}
fn png() -> Vec<u8> {
    base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jWQAAAABJRU5ErkJggg==").unwrap()
}

#[tokio::test]
async fn mini_cpp_av_worker_round_trip_commits_a_cross_unit_call_then_consumes_its_result() {
    use super::live::{MiniLiveHandle, MiniLiveInput, MiniLiveOutput};
    use tokio::sync::mpsc;
    let run = async {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let cfg = worker_cfg(listener.local_addr().unwrap(), true);
        let peer = tokio::spawn(async move {
            respond_http(
                &listener,
                "200 OK",
                "",
                &serde_json::to_vec(&listing()).unwrap(),
            )
            .await;
            let mut ws = socket(&listener, true).await;
            let init = next(&mut ws).await;
            let p = &init["payload"];
            assert_eq!(init["type"], "session.init");
            assert!(
                p["fc_duplex"] == true && p["mode"] == "full_duplex" && p["input_mode"] == "omni"
            );
            assert!(p["use_tts"] == false && p["generate_audio"] == false);
            assert!(p.get("tts_prompt_audio").is_none() && p.get("tools").is_none());
            assert_eq!(p["system"]["tools"][0]["function"]["name"], "read_file");
            send(&mut ws, created("omni")).await;
            let b64 = base64::engine::general_purpose::STANDARD;
            for i in 0..3 {
                let unit = next(&mut ws).await;
                let media = &unit["input"];
                assert_eq!(unit["type"], "input.append");
                assert_eq!(media["input_id"], format!("input_{:06}", i + 1));
                assert_eq!(
                    b64.decode(media["video_frames"][0].as_str().unwrap())
                        .unwrap(),
                    png()
                );
                let audio = b64.decode(media["audio_base64"].as_str().unwrap()).unwrap();
                assert_eq!(audio.len(), 16_000 * 4);
                let sample = if i == 0 { 0.5_f32 } else { 0.0_f32 };
                assert!(
                    audio
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|&b| b == sample.to_le_bytes())
                );
                let acks = if i == 2 {
                    json!([{"type":"tool_result","tool_call_id":"tc_01"}])
                } else {
                    json!([])
                };
                send(&mut ws,json!({"type":"response.unit.started","input_id":media["input_id"],"unit_index":i,"tool_events":acks,"standalone_events":[]})).await;
                if i == 2 {
                    send(&mut ws,json!({"type":"response.spoken.delta","unit_index":i,"steps":[{"kind":"text","text":"Found."}]})).await;
                }
                send(&mut ws,json!({"type":"response.spoken.end","unit_index":i,"reason": if i<2 {"listen"}else{"turn_eos"}})).await;
                if i == 0 {
                    send(&mut ws,json!({"type":"response.tool_call.begin","unit_index":i,"tool_call_id":"tc_01"})).await;
                    send(&mut ws,json!({"type":"response.tool_call.delta","unit_index":i,"tool_call_id":"tc_01","steps":[{"kind":"text","text":"read_file"}]})).await;
                } else if i == 1 {
                    send(&mut ws,json!({"type":"response.tool_call.done","unit_index":i,"tool_call_id":"tc_01","call":{"name":"read_file","arguments":{"path":"README.md"}}})).await;
                }
                send(&mut ws,json!({"type":"response.non_spoken.end","unit_index":i,"reason": if i==0 {"budget_reached"}else{"eos"}})).await;
                send(&mut ws,json!({"type":"response.unit.committed","unit_index":i,"resume":{"status":"unavailable","reason":"unsupported"}})).await;
                if i == 1 {
                    assert_eq!(
                        next(&mut ws).await,
                        json!({"type":"input.tool_result","tool_call_id":"tc_01","content":"ok"})
                    );
                }
            }
            assert_eq!(next(&mut ws).await, json!({"type":"session.close"}));
        });
        let (input, input_rx) = mpsc::channel(4);
        let (output, mut ui) = mpsc::channel(12);
        let mut actor =
            MiniLiveHandle::start(cfg, input_rx, output, 2, 2, CancellationToken::new())
                .await
                .unwrap();
        assert!(matches!(
            ui.recv().await,
            Some(MiniLiveOutput::ReadyForAudio)
        ));
        input
            .send(MiniLiveInput::Unit {
                pcm: vec![16384; 16_000],
                image_png: Some(png()),
            })
            .await
            .unwrap();
        input.send(MiniLiveInput::CommitFile).await.unwrap();
        let mut calls = 0;
        let mut text = String::new();
        loop {
            match actor.recv().await.unwrap() {
                ServerEvent::ToolCall(call) => {
                    assert_eq!(call.id, "tc_01");
                    assert_eq!(call.arguments, json!({"path":"README.md"}));
                    calls += 1;
                }
                ServerEvent::UnitCommitted => {
                    assert_eq!(calls, 1);
                    actor
                        .tool_result("tc_01".into(), "ok".into())
                        .await
                        .unwrap();
                }
                ServerEvent::TextDelta(t) => text += &t,
                ServerEvent::Closed => break,
                other => panic!("unexpected actor event: {other:?}"),
            }
        }
        assert_eq!(calls, 1);
        assert_eq!(text, "Found.");
        peer.await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(8), run)
        .await
        .unwrap();
}

#[tokio::test]
async fn mini_cpp_refuses_wrong_or_ambiguous_worker_before_websocket() {
    let run = async {
        for i in 0..5 {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let cfg = worker_cfg(listener.local_addr().unwrap(), true);
            let mut list = listing();
            let mut code = "200 OK";
            let mut extra = "";
            match i {
                0 => list["data"][0]["id"] = json!("other-model"),
                1 => {
                    let one = list["data"][0].clone();
                    list["data"].as_array_mut().unwrap().push(one);
                }
                2 => list["data"][0]["capabilities"]["modes"] = json!(["audio"]),
                3 => list["data"][0]["capabilities"]["request_types"] = json!(["audio_duplex"]),
                _ => {
                    code = "302 Found";
                    extra = "Location: /wrong\r\n";
                }
            }
            let peer = tokio::spawn(async move {
                respond_http(&listener, code, extra, &serde_json::to_vec(&list).unwrap()).await;
                assert!(
                    tokio::time::timeout(Duration::from_millis(40), listener.accept())
                        .await
                        .is_err()
                );
            });
            assert!(matches!(
                RealtimeSession::connect(cfg, &CancellationToken::new()).await,
                Err(RealtimeError::Protocol(_))
            ));
            peer.await.unwrap();
        }
    };
    tokio::time::timeout(Duration::from_secs(6), run)
        .await
        .unwrap();
}

#[test]
fn mini_cpp_requires_o5_cpp_identity_input_bounds_and_requested_output() {
    let mut cfg = config(RealtimeProtocol::MiniCpmCpp);
    let init = initial_config(&cfg, 16000).unwrap();
    let good = created("audio");
    assert!(mini_cpp::verify_created(&cfg, &good, &init["payload"]).is_ok());
    for (p, value) in [
        ("/model_family", json!("o45")),
        ("/session_config/model_family", json!("o45")),
        ("/session_id", json!("")),
        ("/metrics/backend", json!("python")),
        ("/session_config/max_spoken_tokens", json!(2048)),
        ("/session_config/input_mode", json!("omni")),
        ("/session_config/generate_audio", json!(true)),
        ("/session_config/decode_mode", json!("sampling")),
        ("/session_config/unit_policy/unit_sec", json!(2.0)),
        (
            "/session_config/unit_policy/non_spoken_budgets_while_listening",
            json!([-1]),
        ),
        (
            "/session_config/unit_policy/non_spoken_budgets_while_speaking",
            json!([25, 500]),
        ),
        ("/session_config/decoding_policy", json!("other")),
        ("/session_config/tts_pad_protocol", json!("legacy")),
        ("/mode", json!("audio")),
    ] {
        let mut bad = good.clone();
        *bad.pointer_mut(p).unwrap() = value;
        assert!(
            mini_cpp::verify_created(&cfg, &bad, &init["payload"]).is_err(),
            "{p}"
        );
    }
    cfg.output_audio = true;
    assert!(validate_config(&cfg).is_ok());
    let init = initial_config(&cfg, 16000).unwrap();
    assert_eq!(init["payload"]["use_tts"], true);
    assert_eq!(init["payload"]["generate_audio"], true);
    assert!(mini_cpp::verify_created(&cfg, &good, &init["payload"]).is_err());
    let mut speech = good;
    speech["session_config"]["generate_audio"] = json!(true);
    assert!(mini_cpp::verify_created(&cfg, &speech, &init["payload"]).is_ok());
    cfg.output_audio = false;
    cfg.reference_audio_wav = Some(vec![1]);
    assert!(validate_config(&cfg).is_err());
}

#[test]
fn mini_cpp_unrequested_or_late_audio_never_reaches_playback() {
    for late in [true, false] {
        let cfg = config(RealtimeProtocol::MiniCpmCpp);
        let mut c = Codec::new(&cfg);
        let mut q = VecDeque::new();
        c.encode(ClientEvent::Unit {
            pcm: vec![0; 16000],
            image_png: None,
        })
        .unwrap();
        c.decode(
            &json!({"type":"response.unit.started","input_id":"input_000001","unit_index":0}),
            &mut q,
        )
        .unwrap();
        if late {
            c.decode(
                &json!({"type":"response.unit.committed","unit_index":0}),
                &mut q,
            )
            .unwrap();
        }
        let v = json!({"type":"response.spoken.delta","sample_rate":24000,"audio":"AAAAAA==","unit_index":0});
        assert!(c.decode(&v, &mut q).is_err());
        assert!(
            !q.iter()
                .any(|v| matches!(v, ServerEvent::AudioDelta { .. }))
        );
    }
}

#[tokio::test]
async fn mini_cpp_and_python_handshakes_are_not_interchangeable() {
    let run = async {
        for cpp in [true, false] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let mut cfg = worker_cfg(listener.local_addr().unwrap(), false);
            if !cpp {
                cfg.protocol = RealtimeProtocol::MiniCpm;
            }
            let peer = tokio::spawn(async move {
                if cpp {
                    respond_http(
                        &listener,
                        "200 OK",
                        "",
                        &serde_json::to_vec(&listing()).unwrap(),
                    )
                    .await;
                }
                let mut ws = socket(&listener, false).await;
                next(&mut ws).await;
                let v = if cpp {
                    json!({"type":"session.created","model":"test-model","mode":"audio","session_config":{"fc_duplex":true,"input_mode":"audio","generate_audio":false}})
                } else {
                    created("audio")
                };
                send(&mut ws, v).await;
                let next = ws.next().await;
                assert!(
                    !matches!(next, Some(Ok(Message::Text(_)))),
                    "media sent after mismatched handshake"
                );
            });
            assert!(matches!(
                RealtimeSession::connect(cfg, &CancellationToken::new()).await,
                Err(RealtimeError::Protocol(_))
            ));
            peer.await.unwrap();
        }
    };
    tokio::time::timeout(Duration::from_secs(5), run)
        .await
        .unwrap();
}

fn gateway_listing(audio_output: bool) -> Value {
    let caps = if audio_output {
        json!([
            "chat",
            "vision",
            "audio_input",
            "audio_output",
            "video",
            "realtime"
        ])
    } else {
        json!(["chat", "vision", "audio_input", "video", "realtime"])
    };
    json!({"object":"list","data":[
        {"object":"model","id":"other-model","owned_by":"localai","capabilities":["chat"]},
        {"object":"model","id":"test-model","owned_by":"localai","capabilities":caps}
    ]})
}

async fn gateway_native_audio_late_drain(with_metrics: bool) {
    use super::live::{MiniLiveHandle, MiniLiveInput, MiniLiveOutput};
    use tokio::sync::mpsc;
    let run = async {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mut cfg = worker_cfg(listener.local_addr().unwrap(), false);
        cfg.output_audio = true;
        let peer = tokio::spawn(async move {
            respond_http(
                &listener,
                "200 OK",
                "",
                &serde_json::to_vec(&gateway_listing(true)).unwrap(),
            )
            .await;
            let (tcp, _) = listener.accept().await.unwrap();
            let callback = fixture_callback(|req: &Request, res: Response| {
                assert_eq!(req.uri().query(), Some("model=test-model&mode=audio"));
                assert!(!req.headers().contains_key(header::SEC_WEBSOCKET_PROTOCOL));
                assert_eq!(req.headers()[header::AUTHORIZATION], "Bearer fixture-only");
                res
            });
            let mut ws = accept_hdr_async(tcp, callback).await.unwrap();
            let init = next(&mut ws).await;

            assert_eq!(init["payload"]["use_tts"], true);
            assert_eq!(init["payload"]["generate_audio"], true);
            assert!(init["payload"].get("tts_prompt_audio").is_none());
            let mut accepted = created("audio");
            accepted["session_config"]["generate_audio"] = json!(true);
            send(&mut ws, accepted).await;
            let unit = next(&mut ws).await;

            let id = unit["input"]["input_id"].clone();
            send(
                &mut ws,
                json!({"type":"response.unit.started","input_id":id,"unit_index":0}),
            )
            .await;
            send(&mut ws, json!({"type":"response.spoken.delta","unit_index":0,"steps":[{"kind":"text","text":"Hello"}]})).await;
            send(
                &mut ws,
                json!({"type":"response.spoken.end","unit_index":0,"reason":"turn_eos"}),
            )
            .await;
            send(
                &mut ws,
                json!({"type":"response.unit.committed","unit_index":0}),
            )
            .await;
            // A premature Close (the former text-only actor behavior) fails.
            assert!(
                tokio::time::timeout(Duration::from_millis(100), ws.next())
                    .await
                    .is_err()
            );
            let audio = base64::engine::general_purpose::STANDARD.encode(0.5f32.to_le_bytes());
            send(&mut ws, json!({"type":"response.spoken.delta","unit_index":0,"sample_rate":24000,"audio":audio})).await;
            if with_metrics {
                send(&mut ws, json!({"type":"response.unit.metrics","schema":"o5.unit.metrics.v1","status":"ok","unit_index":0,"cost_token2wav_ms":7})).await;
            } else {
                assert!(
                    tokio::time::timeout(Duration::from_millis(500), ws.next())
                        .await
                        .is_err(),
                    "closed before bounded quiet tail"
                );
            }
            assert_eq!(next(&mut ws).await, json!({"type":"session.close"}));
        });
        let (input, input_rx) = mpsc::channel(4);
        let (output, mut ui) = mpsc::channel(12);
        let mut actor =
            MiniLiveHandle::start(cfg, input_rx, output, 2, 2, CancellationToken::new())
                .await
                .unwrap();
        assert!(matches!(
            ui.recv().await,
            Some(MiniLiveOutput::ReadyForAudio)
        ));
        input
            .send(MiniLiveInput::Frame(vec![0; 16000]))
            .await
            .unwrap();
        input.send(MiniLiveInput::Commit).await.unwrap();
        let mut heard = false;
        let mut closed = false;
        while !heard || !closed {
            tokio::select! {
                event = actor.recv(), if !closed => {
                    if matches!(event.unwrap(), ServerEvent::Closed) { closed=true; }
                }
                event = ui.recv(), if !heard => {
                    if let Some(MiniLiveOutput::Audio{pcm,sample_rate}) = event {
                        assert_eq!(pcm, vec![16384]); assert_eq!(sample_rate,24000); heard=true;
                    }
                }
            }
        }
        peer.await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(8), run)
        .await
        .unwrap();
}

#[tokio::test]
async fn mini_cpp_gateway_native_audio_arriving_after_unit_commit_drains_before_close() {
    gateway_native_audio_late_drain(true).await;
}
#[tokio::test]
async fn mini_cpp_gateway_missing_best_effort_metrics_still_finishes_after_audio_quiet_tail() {
    gateway_native_audio_late_drain(false).await;
}

#[tokio::test]
async fn mini_cpp_gateway_rejects_missing_audio_output_and_duplicate_alias() {
    for i in 0..2 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mut cfg = worker_cfg(listener.local_addr().unwrap(), false);
        cfg.output_audio = true;
        let mut list = gateway_listing(i == 1);
        if i == 1 {
            let one = list["data"][1].clone();
            list["data"].as_array_mut().unwrap().push(one);
        }
        let peer = tokio::spawn(async move {
            respond_http(&listener, "200 OK", "", &serde_json::to_vec(&list).unwrap()).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(50), listener.accept())
                    .await
                    .is_err()
            );
        });
        assert!(matches!(
            RealtimeSession::connect(cfg, &CancellationToken::new()).await,
            Err(RealtimeError::Protocol(_))
        ));
        peer.await.unwrap();
    }
}

#[test]
fn mini_cpp_speech_rejects_future_unit_late_text_and_invalid_pcm() {
    let mut cfg = config(RealtimeProtocol::MiniCpmCpp);
    cfg.output_audio = true;
    for event in [
        json!({"type":"response.spoken.delta","unit_index":1,"sample_rate":24000,"audio":"AAAAAA=="}),
        json!({"type":"response.spoken.delta","unit_index":0,"steps":[{"kind":"text","text":"stale"}]}),
        json!({"type":"response.spoken.delta","unit_index":0,"sample_rate":24000,"audio":"AACAfw=="}),
        json!({"type":"response.spoken.delta","unit_index":0,"sample_rate":16000,"audio":"AAAAAA=="}),
    ] {
        let mut codec = Codec::new(&cfg);
        let mut q = VecDeque::new();
        codec
            .encode(ClientEvent::Unit {
                pcm: vec![0; 16000],
                image_png: None,
            })
            .unwrap();
        codec
            .decode(
                &json!({"type":"response.unit.started","input_id":"input_000001","unit_index":0}),
                &mut q,
            )
            .unwrap();
        codec
            .decode(
                &json!({"type":"response.unit.committed","unit_index":0}),
                &mut q,
            )
            .unwrap();
        assert!(codec.decode(&event, &mut q).is_err());
        assert!(!q.iter().any(|e| matches!(
            e,
            ServerEvent::AudioDelta { .. } | ServerEvent::TextDelta(_)
        )));
    }
}

#[tokio::test]
async fn mini_cpp_gateway_reports_busy_without_leaking_response_body() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let cfg = worker_cfg(listener.local_addr().unwrap(), false);
    let peer = tokio::spawn(async move {
        respond_http(
            &listener,
            "200 OK",
            "",
            &serde_json::to_vec(&gateway_listing(true)).unwrap(),
        )
        .await;
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut req = Vec::new();
        while !req.ends_with(b"\r\n\r\n") {
            assert!(req.len() < 8192);
            req.push(tcp.read_u8().await.unwrap());
        }
        let body = b"private-body-must-not-be-exposed";
        tcp.write_all(
            format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        tcp.write_all(body).await.unwrap();
    });
    let err = match RealtimeSession::connect(cfg, &CancellationToken::new()).await {
        Ok(_) => panic!("busy server accepted"),
        Err(e) => e,
    };
    assert!(matches!(
        err,
        RealtimeError::HandshakeRejected { status: 429, .. }
    ));
    let msg = err.to_string();
    assert!(msg.contains("session busy"));
    assert!(!msg.contains("private-body"));
    peer.await.unwrap();
}
#[tokio::test]
async fn mini_cpp_explicit_cancel_closes_gateway_session_before_return() {
    use super::live::{MiniLiveHandle, MiniLiveOutput};
    use tokio::sync::mpsc;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let cfg = worker_cfg(listener.local_addr().unwrap(), false);
    let peer = tokio::spawn(async move {
        respond_http(
            &listener,
            "200 OK",
            "",
            &serde_json::to_vec(&listing()).unwrap(),
        )
        .await;
        let mut ws = socket(&listener, false).await;
        next(&mut ws).await;
        send(&mut ws, created("audio")).await;
        let end = next(&mut ws).await;
        assert_eq!(end, json!({"type":"session.close"}));
    });
    let (_input, rx) = mpsc::channel(2);
    let (out, mut ui) = mpsc::channel(2);
    let mut actor = MiniLiveHandle::start(cfg, rx, out, 2, 0, CancellationToken::new())
        .await
        .unwrap();
    assert!(matches!(
        ui.recv().await,
        Some(MiniLiveOutput::ReadyForAudio)
    ));
    actor.close().await;
    tokio::time::timeout(Duration::from_secs(2), peer)
        .await
        .unwrap()
        .unwrap();
}
#[test]
fn mini_cpp_metrics_cannot_substitute_for_missing_speech() {
    let mut cfg = config(RealtimeProtocol::MiniCpmCpp);
    cfg.output_audio = true;
    let mut c = Codec::new(&cfg);
    let mut q = VecDeque::new();
    c.encode(ClientEvent::Unit {
        pcm: vec![0; 16000],
        image_png: None,
    })
    .unwrap();
    for e in [
        json!({"type":"response.unit.started","input_id":"input_000001","unit_index":0}),
        json!({"type":"response.spoken.delta","unit_index":0,"steps":[{"kind":"text","text":"Hello"}]}),
        json!({"type":"response.spoken.end","unit_index":0,"reason":"turn_eos"}),
        json!({"type":"response.unit.committed","unit_index":0}),
        json!({"type":"response.unit.metrics","schema":"o5.unit.metrics.v1","status":"ok","unit_index":0,"cost_token2wav_ms":null}),
    ] {
        c.decode(&e, &mut q).unwrap();
    }
    assert!(c.cpp_audio_waiting_for_first_pcm());
    assert!(c.cpp_audio_draining());
    c.decode(&json!({"type":"response.spoken.delta","unit_index":0,"sample_rate":24000,"audio":"AAAAAA=="}),&mut q).unwrap();
    assert!(!c.cpp_audio_waiting_for_first_pcm());
    assert!(c.cpp_audio_draining());
}

#[tokio::test]
async fn mini_cpp_context_bounded_session_crosses_old_120_second_limit() {
    use super::live::{MiniLiveHandle, MiniLiveInput, MiniLiveOutput};
    use tokio::sync::mpsc;
    let run = async {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let mut cfg = worker_cfg(listener.local_addr().unwrap(), false);
        cfg.output_audio = true;
        let peer = tokio::spawn(async move {
            respond_http(
                &listener,
                "200 OK",
                "",
                &serde_json::to_vec(&listing()).unwrap(),
            )
            .await;
            let mut ws = socket(&listener, false).await;
            next(&mut ws).await;
            let mut accepted = created("audio");
            accepted["session_config"]["generate_audio"] = json!(true);
            send(&mut ws, accepted).await;
            for i in 0..130 {
                let unit = next(&mut ws).await;
                let id = unit["input"]["input_id"].clone();
                send(
                    &mut ws,
                    json!({"type":"response.unit.started","unit_index":i,"input_id":id}),
                )
                .await;
                // Simulate two text+PCM replies and quiet listening units
                // in a single session, without requiring any commit between.
                if i == 0 || i == 120 {
                    send(&mut ws, json!({"type":"response.spoken.delta","unit_index":i,"steps":[{"kind":"text","text":"Hello"}]})).await;
                    send(&mut ws, json!({"type":"response.spoken.delta","unit_index":i,"sample_rate":24000,"audio":"AAAAAA=="})).await;
                    send(
                        &mut ws,
                        json!({"type":"response.spoken.end","unit_index":i,"reason":"turn_eos"}),
                    )
                    .await;
                } else {
                    send(
                        &mut ws,
                        json!({"type":"response.spoken.end","unit_index":i,"reason":"listen"}),
                    )
                    .await;
                }
                send(
                    &mut ws,
                    json!({"type":"response.unit.committed","unit_index":i}),
                )
                .await;
            }
            assert_eq!(next(&mut ws).await, json!({"type":"session.close"}));
        });
        let (tx, rx) = mpsc::channel(8);
        let (out, mut ui) = mpsc::channel(16);
        let mut actor = MiniLiveHandle::start(cfg, rx, out, 130, 5, CancellationToken::new())
            .await
            .unwrap();
        assert!(matches!(
            ui.recv().await,
            Some(MiniLiveOutput::ReadyForAudio)
        ));
        let producer = tokio::spawn(async move {
            for _ in 0..130 {
                tx.send(MiniLiveInput::Unit {
                    pcm: vec![0; 16000],
                    image_png: None,
                })
                .await
                .unwrap();
            }
            tx.send(MiniLiveInput::Commit).await.unwrap();
        });
        let mut captions = 0;
        let mut audio = 0;
        loop {
            tokio::select! {
                e=actor.recv()=> if matches!(e.unwrap(), ServerEvent::Closed) { break; },
                e=ui.recv()=>match e {
                    Some(MiniLiveOutput::LiveCaption(_))=>captions+=1,
                    Some(MiniLiveOutput::Audio{..})=>audio+=1,
                    _=>{}
                }
            }
        }
        while let Ok(e) = ui.try_recv() {
            match e {
                MiniLiveOutput::LiveCaption(_) => captions += 1,
                MiniLiveOutput::Audio { .. } => audio += 1,
                _ => {}
            }
        }
        assert_eq!((captions, audio), (2, 2));
        producer.await.unwrap();
        peer.await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .unwrap();
}

#[tokio::test]
async fn mini_cpp_discovery_recovers_when_local_tunnel_starts_late() {
    let reservation = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = reservation.local_addr().unwrap();
    drop(reservation);
    let cfg = worker_cfg(addr, false);
    let peer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let listener = TcpListener::bind(addr).await.unwrap();
        respond_http(
            &listener,
            "200 OK",
            "",
            &serde_json::to_vec(&listing()).unwrap(),
        )
        .await;
        let mut ws = socket(&listener, false).await;
        assert_eq!(next(&mut ws).await["type"], "session.init");
        send(&mut ws, created("audio")).await;
        assert_eq!(next(&mut ws).await, json!({"type":"session.close"}));
    });
    let mut session = RealtimeSession::connect(cfg, &CancellationToken::new())
        .await
        .unwrap();
    session.send(ClientEvent::Close).await.unwrap();
    peer.await.unwrap();
}

#[tokio::test]
async fn mini_cpp_unreachable_local_discovery_is_not_reported_as_websocket_failure() {
    // Reserve an address without listening: nothing else can claim the
    // ephemeral port during retries and accidentally accept the request.
    let reservation = tokio::net::TcpSocket::new_v4().unwrap();
    reservation.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = reservation.local_addr().unwrap();
    let cfg = worker_cfg(addr, false);
    let start = tokio::time::Instant::now();
    let error = match RealtimeSession::connect(cfg, &CancellationToken::new()).await {
        Ok(_) => panic!("unreachable gateway unexpectedly accepted"),
        Err(e) => e,
    };
    assert!(matches!(error, RealtimeError::DiscoveryFailure(_)));
    assert!(error.to_string().contains("local SSH tunnel"), "{error}");
    assert!(error.to_string().contains("no audio was sent"), "{error}");
    assert!(start.elapsed() >= Duration::from_secs(5));
    assert!(start.elapsed() < Duration::from_secs(16));
}

#[tokio::test]
async fn mini_cpp_stalled_local_discovery_keeps_tunnel_hint_without_opening_websocket() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let cfg = worker_cfg(listener.local_addr().unwrap(), false);
    let cancel = CancellationToken::new();
    let connect = RealtimeSession::connect(cfg, &cancel);
    tokio::pin!(connect);
    // Complete TCP and read the actual model-list request, but never reply
    // to HTTP. Unlike connection refusal this deterministically exercises
    // the timeout path, including on Linux.
    let receive_request = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut header = Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            assert!(header.len() < 8192);
            header.push(stream.read_u8().await.unwrap());
        }
        assert!(header.starts_with(b"GET /prefix/v1/models HTTP/1.1\r\n"));
        stream
    };
    let _stream = tokio::select! {
        stream = receive_request => stream,
        _ = &mut connect => panic!("discovery finished before sending the request"),
    };
    let outcome = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(20), connect) =>
            result.expect("discovery must have a deadline"),
        _ = listener.accept() => panic!("a pending response must not be replayed or upgraded"),
    };
    let Err(RealtimeError::DiscoveryFailure(message)) = outcome else {
        panic!("a stalled discovery must not be reported as a WebSocket failure");
    };
    for phrase in ["timed out", "local SSH tunnel", "no audio was sent"] {
        assert!(message.contains(phrase), "{message}");
    }
}

#[tokio::test]
async fn mini_cpp_audio_can_finish_after_more_than_five_reserved_silence_units() {
    use super::live::{MiniLiveHandle, MiniLiveInput, MiniLiveOutput};
    use tokio::sync::mpsc;
    let run = async {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let cfg = worker_cfg(listener.local_addr().unwrap(), false);
        let peer = tokio::spawn(async move {
            respond_http(
                &listener,
                "200 OK",
                "",
                &serde_json::to_vec(&listing()).unwrap(),
            )
            .await;
            let mut ws = socket(&listener, false).await;
            next(&mut ws).await;
            send(&mut ws, created("audio")).await;
            for i in 0..=7 {
                let input = next(&mut ws).await;
                assert_eq!(input["type"], "input.append");
                let pcm = base64::engine::general_purpose::STANDARD
                    .decode(input["input"]["audio_base64"].as_str().unwrap())
                    .unwrap();
                assert_eq!(pcm.len(), 64000);
                if i > 0 {
                    assert!(pcm.iter().all(|b| *b == 0));
                }
                send(&mut ws, json!({"type":"response.unit.started","unit_index":i,"input_id":input["input"]["input_id"]})).await;
                if i == 7 {
                    send(&mut ws, json!({"type":"response.spoken.delta","unit_index":i,"steps":[{"kind":"text","text":"Finished"}]})).await;
                    send(
                        &mut ws,
                        json!({"type":"response.spoken.end","unit_index":i,"reason":"turn_eos"}),
                    )
                    .await;
                } else {
                    send(
                        &mut ws,
                        json!({"type":"response.spoken.end","unit_index":i,"reason":"slot_end"}),
                    )
                    .await;
                }
                send(
                    &mut ws,
                    json!({"type":"response.unit.committed","unit_index":i}),
                )
                .await;
            }
            assert_eq!(next(&mut ws).await, json!({"type":"session.close"}));
        });
        let (tx, rx) = mpsc::channel(8);
        let (out, mut ui) = mpsc::channel(8);
        let mut actor = MiniLiveHandle::start(cfg, rx, out, 1, 16, CancellationToken::new())
            .await
            .unwrap();
        assert!(matches!(
            ui.recv().await,
            Some(MiniLiveOutput::ReadyForAudio)
        ));
        tx.send(MiniLiveInput::Frame(vec![1; 16000])).await.unwrap();
        tx.send(MiniLiveInput::Commit).await.unwrap();
        let mut got_text = false;
        loop {
            match actor.recv().await.unwrap() {
                ServerEvent::TextDelta(text) => {
                    assert_eq!(text, "Finished");
                    got_text = true;
                }
                ServerEvent::Closed => break,
                _ => {}
            }
        }
        assert!(got_text);
        peer.await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .unwrap();
}

fn speech_codec() -> (Codec, VecDeque<ServerEvent>) {
    let mut cfg = config(RealtimeProtocol::MiniCpmCpp);
    cfg.output_audio = true;
    (Codec::new(&cfg), VecDeque::new())
}

fn native_spoken_slot(
    c: &mut Codec,
    q: &mut VecDeque<ServerEvent>,
    index: u64,
    text: bool,
    end: &str,
) {
    c.encode(ClientEvent::Unit {
        pcm: vec![0; 16000],
        image_png: None,
    })
    .unwrap();
    c.decode(&json!({"type":"response.unit.started","input_id":format!("input_{:06}",index+1),"unit_index":index}),q).unwrap();
    if text {
        c.decode(&json!({"type":"response.spoken.delta","unit_index":index,"steps":[{"kind":"text","text":"fixture"}]}),q).unwrap();
    }
    c.decode(
        &json!({"type":"response.spoken.end","unit_index":index,"reason":end}),
        q,
    )
    .unwrap();
    c.decode(
        &json!({"type":"response.unit.committed","unit_index":index}),
        q,
    )
    .unwrap();
}

fn native_late_pcm(c: &mut Codec, q: &mut VecDeque<ServerEvent>, index: u64) {
    c.decode(&json!({"type":"response.spoken.delta","unit_index":index,"sample_rate":24000,"audio":"AAAAPw=="}),q).unwrap();
}

#[test]
fn native_tts_lookahead_never_aborts_healthy_long_conversation() {
    let (mut c, mut q) = speech_codec();
    native_spoken_slot(&mut c, &mut q, 0, true, "slot_eos");
    c.decode(&json!({"type":"response.unit.metrics","schema":"o5.unit.metrics.v1","status":"ok","unit_index":0,"cost_token2wav_ms":null}),&mut q).unwrap();
    native_spoken_slot(&mut c, &mut q, 1, true, "turn_eos");
    assert!(c.cpp_audio_waiting_for_first_pcm());
    native_late_pcm(&mut c, &mut q, 1);
    assert!(
        !c.cpp_audio_waiting_for_first_pcm(),
        "the next native unit voiced the same utterance"
    );
    for i in 2..81 {
        native_spoken_slot(&mut c, &mut q, i, false, "listen");
    }
    native_spoken_slot(&mut c, &mut q, 81, true, "turn_eos");
    assert!(
        c.cpp_audio_waiting_for_first_pcm(),
        "the old reply must not mask a new silent reply"
    );
}

#[test]
fn native_listen_only_suppresses_unfinished_utterance_not_completed_reply() {
    let (mut c, mut q) = speech_codec();
    native_spoken_slot(&mut c, &mut q, 0, true, "turn_eos");
    native_spoken_slot(&mut c, &mut q, 1, true, "slot_eos");
    native_spoken_slot(&mut c, &mut q, 2, false, "listen");
    q.clear();
    native_late_pcm(&mut c, &mut q, 1);
    assert!(q.is_empty(), "never resume the interrupted answer");
    native_late_pcm(&mut c, &mut q, 0);
    assert!(
        matches!(q.pop_front(), Some(ServerEvent::AudioDelta { .. })),
        "completed earlier phrase still owns its tail"
    );
}

#[test]
fn native_best_effort_timing_is_not_a_playback_barrier() {
    let (mut c, mut q) = speech_codec();
    native_spoken_slot(&mut c, &mut q, 0, true, "turn_eos");
    native_late_pcm(&mut c, &mut q, 0);
    c.decode(&json!({"type":"response.unit.metrics","schema":"o5.unit.metrics.v1","status":"ok","unit_index":0,"cost_token2wav_ms":0.1}),&mut q).unwrap();
    q.clear();
    native_late_pcm(&mut c, &mut q, 0);
    assert!(matches!(
        q.pop_front(),
        Some(ServerEvent::AudioDelta { .. })
    ));
}

#[tokio::test]
async fn native_three_second_voice_tail_reaches_device_as_valid_frames_in_order() {
    use super::live::{MiniLiveHandle, MiniLiveInput, MiniLiveOutput};
    use tokio::sync::mpsc;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut cfg = worker_cfg(listener.local_addr().unwrap(), false);
    cfg.output_audio = true;
    let expected = (0..72_013)
        .map(|i| ((i % 12_000) as i16) - 6000)
        .collect::<Vec<_>>();
    let bytes = expected
        .iter()
        .flat_map(|&s| (f32::from(s) / 32768.0).to_le_bytes())
        .collect::<Vec<_>>();
    let payload = base64::engine::general_purpose::STANDARD.encode(bytes);
    let peer = tokio::spawn(async move {
        respond_http(
            &listener,
            "200 OK",
            "",
            &serde_json::to_vec(&listing()).unwrap(),
        )
        .await;
        let mut ws = socket(&listener, false).await;
        next(&mut ws).await;
        let mut accepted = created("audio");
        accepted["session_config"]["generate_audio"] = json!(true);
        send(&mut ws, accepted).await;
        let unit = next(&mut ws).await;
        send(&mut ws,json!({"type":"response.unit.started","unit_index":0,"input_id":unit["input"]["input_id"]})).await;
        send(&mut ws,json!({"type":"response.spoken.delta","unit_index":0,"steps":[{"kind":"text","text":"original test"}]})).await;
        send(
            &mut ws,
            json!({"type":"response.spoken.end","unit_index":0,"reason":"turn_eos"}),
        )
        .await;
        send(
            &mut ws,
            json!({"type":"response.unit.committed","unit_index":0}),
        )
        .await;
        send(&mut ws,json!({"type":"response.spoken.delta","unit_index":0,"audio":payload,"sample_rate":24000})).await;
        assert_eq!(next(&mut ws).await, json!({"type":"session.close"}));
    });
    let (input, rx) = mpsc::channel(5);
    let (out, mut ui) = mpsc::channel(12);
    let mut actor = MiniLiveHandle::start(cfg, rx, out, 2, 2, CancellationToken::new())
        .await
        .unwrap();
    input
        .send(MiniLiveInput::Frame(vec![0; 16000]))
        .await
        .unwrap();
    input.send(MiniLiveInput::Commit).await.unwrap();
    let mut heard = Vec::new();
    tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(x) = ui.recv().await {
            if let MiniLiveOutput::Audio { pcm, sample_rate } = x {
                assert_eq!(sample_rate, 24000);
                let frame = crate::media::audio::PcmFrame::new(sample_rate, pcm)
                    .expect("the speaker must not mute on a legal packet");
                heard.extend(frame.samples);
                if heard.len() >= expected.len() {
                    break;
                }
            }
        }
        while !matches!(actor.recv().await.unwrap(), ServerEvent::Closed) {}
    })
    .await
    .unwrap();
    assert_eq!(heard, expected);
    peer.await.unwrap();
}

#[test]
fn native_tool_handoff_preserves_delayed_speech_across_listen() {
    let (mut c, mut q) = speech_codec();
    c.encode(ClientEvent::Unit {
        pcm: vec![0; 16000],
        image_png: None,
    })
    .unwrap();
    c.decode(
        &json!({"type":"response.unit.started","input_id":"input_000001","unit_index":0}),
        &mut q,
    )
    .unwrap();
    c.decode(&json!({"type":"response.spoken.delta","unit_index":0,"steps":[{"kind":"text","text":"I'll look."}]}), &mut q).unwrap();
    c.decode(
        &json!({"type":"response.spoken.end","unit_index":0,"reason":"slot_eos"}),
        &mut q,
    )
    .unwrap();
    c.decode(
        &json!({"type":"response.tool_call.begin","unit_index":0,"tool_call_id":"tc_01"}),
        &mut q,
    )
    .unwrap();
    // The span can finish over a subsequent non-spoken slot.
    c.decode(
        &json!({"type":"response.unit.committed","unit_index":0}),
        &mut q,
    )
    .unwrap();
    native_spoken_slot(&mut c, &mut q, 1, false, "listen");
    q.clear();
    native_late_pcm(&mut c, &mut q, 0);
    assert!(matches!(
        q.pop_front(),
        Some(ServerEvent::AudioDelta { .. })
    ));
}

#[test]
fn native_tool_handoff_does_not_split_utterance_before_next_spoken_slot() {
    let (mut c, mut q) = speech_codec();
    c.encode(ClientEvent::Unit {
        pcm: vec![0; 16000],
        image_png: None,
    })
    .unwrap();
    c.decode(
        &json!({"type":"response.unit.started","input_id":"input_000001","unit_index":0}),
        &mut q,
    )
    .unwrap();
    c.decode(&json!({"type":"response.spoken.delta","unit_index":0,"steps":[{"kind":"text","text":"I'll look."}]}), &mut q).unwrap();
    c.decode(
        &json!({"type":"response.spoken.end","unit_index":0,"reason":"slot_eos"}),
        &mut q,
    )
    .unwrap();
    c.decode(
        &json!({"type":"response.tool_call.begin","unit_index":0,"tool_call_id":"tc_01"}),
        &mut q,
    )
    .unwrap();
    c.decode(
        &json!({"type":"response.unit.committed","unit_index":0}),
        &mut q,
    )
    .unwrap();
    native_spoken_slot(&mut c, &mut q, 1, true, "turn_eos");
    native_late_pcm(&mut c, &mut q, 1);
    assert!(!c.cpp_audio_waiting_for_first_pcm());
}
