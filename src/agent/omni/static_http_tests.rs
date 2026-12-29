//! Deterministic HTTP fixture of llama.cpp's public API; no inference claims.
use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn req() -> ChatRequest {
    ChatRequest {
        model: "model-fixture".into(),
        messages: vec![ChatMessage::user("selected-anchor")],
        tools: vec![crate::provider::ToolSpec {
            name: "read".into(),
            description: "fixture".into(),
            parameters: json!({"type":"object"}),
        }],
        tool_choice: None,
        parallel_tool_calls: None,
        samplers: Default::default(),
        engine: Engine::LlamaCpp,
        response_schema: None,
        max_tokens: 128,
        stop: vec![],
        extra_body: None,
        include_usage: false,
        reasoning_field: None,
    }
}
fn file(video: bool) -> StaticMedia {
    StaticMedia {
        bytes: vec![0xde, 0xad, 0xbe, 0xef],
        video,
        seconds: 1,
        has_audio: true,
    }
}
fn fixture(wire: Value, finish: &str) -> Value {
    json!({"model":"model-fixture","choices":[{"index":0,"message":{"role":"assistant","content":"ok","tool_calls":wire},"finish_reason":finish}],"usage":{"prompt_tokens":7,"completion_tokens":1,"total_tokens":8}})
}
async fn read_http(listener: &TcpListener) -> (String, Option<Value>, TcpStream) {
    let (mut s, _) = listener.accept().await.unwrap();
    let mut h = Vec::new();
    while !h.ends_with(b"\r\n\r\n") {
        assert!(h.len() < 8192);
        h.push(s.read_u8().await.unwrap());
    }
    let hdr = String::from_utf8(h).unwrap().to_ascii_lowercase();
    assert!(hdr.contains("authorization: bearer fixture-only"));
    let len = hdr
        .lines()
        .find_map(|l| l.strip_prefix("content-length: "))
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(0);
    assert!(len < 32768);
    let mut b = vec![0; len];
    s.read_exact(&mut b).await.unwrap();
    let v = if len == 0 {
        None
    } else {
        Some(serde_json::from_slice(&b).unwrap())
    };
    (hdr.lines().next().unwrap().to_owned(), v, s)
}
async fn reply(mut s: TcpStream, v: &Value) {
    let b = v.to_string();
    s.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            b.len(),
            b
        )
        .as_bytes(),
    )
    .await
    .unwrap();
}
async fn metadata(listener: &TcpListener, modality_ok: bool) {
    let mut props = false;
    let mut models = false;
    for _ in 0..2 {
        let (route, b, s) = read_http(listener).await;
        assert!(b.is_none());
        if route == "get /prefix/props?model=model-fixture http/1.1" {
            assert!(!props);
            props = true;
            reply(s,&json!({"model_alias":"model-fixture","modalities":{"vision":true,"audio":true,"video":modality_ok}})).await;
        } else {
            assert_eq!(route, "get /prefix/v1/models http/1.1");
            assert!(!models);
            models = true;
            reply(
                s,
                &json!({"object":"list","data":[{"object":"model","id":"model-fixture"}]}),
            )
            .await;
        }
    }
    assert!(props && models);
}

#[tokio::test]
async fn static_http_one_native_upload_then_text_only_tool_receipt() {
    let run = async {
        let l = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let ep = StaticEndpoint::new(
            &format!("http://{}/prefix/v1", l.local_addr().unwrap()),
            Duration::from_secs(3),
        )
        .unwrap();
        let peer = tokio::spawn(async move {
            metadata(&l, true).await;
            let (route, b, s) = read_http(&l).await;
            assert_eq!(route, "post /prefix/v1/chat/completions http/1.1");
            let b = b.unwrap();
            let content = &b["messages"][0]["content"];
            assert_eq!(content[0]["text"], "selected-anchor");
            assert_eq!(
                content[1],
                json!({"type":"input_video","input_video":{"data":"data:video/webm;base64,3q2+7w=="}})
            );
            assert_eq!(b["tools"][0]["function"]["name"], "read");
            assert_eq!(b["model"], "model-fixture");
            assert_eq!(b["stream"], false);
            reply(s,&fixture(json!([{"type":"function","id":"native-1","function":{"name":"read","arguments":"{\"path\":\"README\"}"}}]),"tool_calls")).await;
            let (route, b, s) = read_http(&l).await;
            assert_eq!(route, "post /prefix/v1/chat/completions http/1.1");
            let b = b.unwrap();
            assert!(!b.to_string().contains("base64") && !b.to_string().contains("input_video"));
            let messages = b["messages"].as_array().unwrap();
            assert_eq!(messages.last().unwrap()["role"], "tool");
            assert_eq!(messages.last().unwrap()["tool_call_id"], "native-1");
            assert_eq!(
                messages[messages.len() - 2]["tool_calls"][0]["id"],
                "native-1"
            );
            reply(s, &fixture(Value::Null, "stop")).await;
        });
        let mut r = req();
        let source = file(true);
        let cancel = CancellationToken::new();
        ep.verify(&r.model, &source, "fixture-only", &cancel)
            .await
            .unwrap();
        let body = request_body(&r, Some((source, "selected-anchor")), 32768).unwrap();
        let checked = ep
            .complete(body, &r, &HashSet::new(), "fixture-only", &cancel)
            .await
            .unwrap();
        assert_eq!(checked.calls.len(), 1);
        assert_eq!(checked.calls[0].arguments, json!({"path":"README"}));
        let mut durable = checked.calls;
        durable[0].id = "ledger-9".into();
        r.messages.push(ChatMessage::Assistant {
            content: Some(checked.text),
            reasoning: None,
            tool_calls: durable,
        });
        r.messages.push(ChatMessage::Tool {
            call_id: "ledger-9".into(),
            content: "ok".into(),
        });
        let mut followup = request_body(&r, None, 32768).unwrap();
        restore_static_receipts(
            &mut followup,
            &r,
            &HashMap::from([("ledger-9".into(), "native-1".into())]),
        )
        .unwrap();
        let answer = ep
            .complete(
                followup,
                &r,
                &HashSet::from(["native-1".into()]),
                "fixture-only",
                &cancel,
            )
            .await
            .unwrap();
        assert!(answer.calls.is_empty());
        assert_eq!(answer.usage.unwrap().total_tokens, 8);
        peer.await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(6), run)
        .await
        .unwrap();
}

#[tokio::test]
async fn static_http_vision_does_not_imply_video_and_cancel_sends_nothing() {
    let l = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let ep = StaticEndpoint::new(
        &format!("http://{}/prefix/v1", l.local_addr().unwrap()),
        Duration::from_secs(2),
    )
    .unwrap();
    let peer = tokio::spawn(async move {
        metadata(&l, false).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(80), l.accept())
                .await
                .is_err(),
            "unexpected media post or retry"
        );
    });
    let cancel = CancellationToken::new();
    assert!(
        ep.verify("model-fixture", &file(true), "fixture-only", &cancel)
            .await
            .is_err()
    );
    cancel.cancel();
    assert!(
        ep.verify("model-fixture", &file(false), "fixture-only", &cancel)
            .await
            .is_err()
    );
    peer.await.unwrap();
}
#[test]
fn static_body_rejects_rebinding_model_content_old_images_and_large_context() {
    let mut r = req();
    assert!(request_body(&r, Some((file(false), "different anchor")), 32768).is_err());
    assert!(request_body(&r, Some((file(true), "selected-anchor")), 500).is_err());
    r.extra_body = Some(json!({"messages":[],"model":"other"}));
    assert!(request_body(&r, None, 32768).is_err());
    r.extra_body = None;
    let body = request_body(&r, Some((file(false), "selected-anchor")), 32768).unwrap();
    assert_eq!(
        body["messages"][0]["content"][1]["input_audio"]["data"],
        "data:audio/wav;base64,3q2+7w=="
    );
    if let ChatMessage::User { images, .. } = &mut r.messages[0] {
        images.push(crate::provider::ImageData {
            mime: "image/png".into(),
            width: 1,
            height: 1,
            data: Arc::new(vec![1]),
            label: "hidden".into(),
        });
    }
    assert!(request_body(&r, None, 32768).is_err());
}
#[test]
fn static_reply_rejects_partial_duplicate_foreign_or_unrequested_calls() {
    let mut r = req();
    let call = json!({"type":"function","id":"c","function":{"name":"read","arguments":"{}"}});
    let err = |v: &Value, r: &ChatRequest| assert!(checked_reply(v, r, &HashSet::new()).is_err());
    let good = fixture(json!([call.clone()]), "tool_calls");
    err(&fixture(json!([call.clone()]), "length"), &r);
    err(&fixture(json!([call.clone(), call]), "tool_calls"), &r);
    let mut v = good.clone();
    v["model"] = json!("other");
    err(&v, &r);
    let mut v = good.clone();
    v["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] = json!("{");
    err(&v, &r);
    let mut v = good.clone();
    v["truncated"] = json!(true);
    err(&v, &r);
    let mut v = good.clone();
    v["choices"][0]["message"]["audio"] = json!({"data":"unused"});
    err(&v, &r);
    assert!(checked_reply(&good, &r, &HashSet::from(["c".into()])).is_err());
    r.tool_choice = Some("none".into());
    err(&good, &r);
}
