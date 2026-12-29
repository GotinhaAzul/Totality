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
fn mini_cpp_requires_o5_cpp_identity_input_bounds_and_text_output() {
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
    assert!(validate_config(&cfg).is_err());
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
