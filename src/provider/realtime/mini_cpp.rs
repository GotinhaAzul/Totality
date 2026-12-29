//! OpenBMB C++ worker dialect. This is deliberately not a fallback for an
//! unexpected Python handshake. Source pins and supported scope: docs/omni.md.
use super::{RealtimeConfig, RealtimeError as Error};
use serde_json::{Value, json};
use std::time::Duration;
use url::Url;

const MAX_MODELS_BYTES: usize = 64 * 1024;

pub(super) fn initial_config(cfg: &RealtimeConfig) -> Value {
    let spoken = 24.min(cfg.max_output_tokens / 2);
    let spare = cfg.max_output_tokens - spoken;
    json!({"type":"session.init","payload":{
        "mode":"full_duplex", "fc_duplex":true,
        "input_mode": if cfg.video { "omni" } else { "audio" },
        "use_tts":false, "generate_audio":false,
        "system":{"segments":[{"kind":"text","text":cfg.instructions}],
                  "tools":super::super::tools_payload(&cfg.tools)},
        "max_spoken_tokens":spoken,
        "non_spoken_budget_while_listening":45.min(spare),
        "non_spoken_budget_while_speaking":25.min(spare),
        "decode_mode":"greedy", "decoding_policy":"constrained_decoding"
    }})
}

pub(super) async fn verify_worker(cfg: &RealtimeConfig, mut url: Url) -> Result<(), Error> {
    // Built from the *validated* WS endpoint so proxies, credentials and path
    // prefixes cannot silently point this check at a different deployment.
    let scheme = if url.scheme() == "wss" {
        "https"
    } else {
        "http"
    };
    url.set_scheme(scheme)
        .map_err(|_| Error::Configuration("invalid model discovery scheme"))?;
    url.set_query(None);
    url.path_segments_mut()
        .map_err(|_| Error::Configuration("invalid model discovery path"))?
        .pop()
        .push("models");
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| Error::Transport)?;
    let mut req = http.get(url);
    if let Some(key) = cfg.api_key.as_ref().filter(|k| !k.is_empty()) {
        req = req.bearer_auth(key);
    }
    let mut res = req.send().await.map_err(|e| {
        if e.is_timeout() {
            Error::Timeout
        } else {
            Error::Transport
        }
    })?;
    if res.status() != reqwest::StatusCode::OK {
        return Err(Error::Protocol(
            "C++ worker model discovery failed; no session opened",
        ));
    }
    if res
        .content_length()
        .is_some_and(|n| n > MAX_MODELS_BYTES as u64)
    {
        return Err(Error::Protocol("C++ worker discovery body too large"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|_| Error::Transport)? {
        if chunk.len() > MAX_MODELS_BYTES - body.len() {
            return Err(Error::Protocol("C++ worker discovery body too large"));
        }
        body.extend_from_slice(&chunk);
    }
    let listing: Value = serde_json::from_slice(&body)
        .map_err(|_| Error::Protocol("invalid C++ worker model discovery"))?;
    verify_listing(cfg, &listing)
}

fn verify_listing(cfg: &RealtimeConfig, listing: &Value) -> Result<(), Error> {
    // The pinned worker ignores ?model= and does not echo it. This adapter
    // supports that single-model worker, not arbitrary multi-model gateways.
    let Some([one]) = listing["data"].as_array().map(Vec::as_slice) else {
        return Err(Error::Protocol(
            "MiniCPM C++ requires a single-model worker",
        ));
    };
    let (mode, route) = if cfg.video {
        ("omni", "omni_duplex")
    } else {
        ("audio", "audio_duplex")
    };
    let has = |v: &Value, s: &str| {
        v.as_array()
            .is_some_and(|a| a.iter().any(|x| x.as_str() == Some(s)))
    };
    if listing["object"] != "list"
        || one["object"] != "model"
        || one["id"].as_str() != Some(cfg.model.as_str())
        || !has(&one["capabilities"]["modes"], mode)
        || !has(&one["capabilities"]["request_types"], route)
    {
        return Err(Error::Protocol(
            "MiniCPM C++ worker model alias or input capability mismatch",
        ));
    }
    Ok(())
}

pub(super) fn verify_created(
    cfg: &RealtimeConfig,
    event: &Value,
    init: &Value,
) -> Result<(), Error> {
    let reply = &event["session_config"];
    let policy = &reply["unit_policy"];
    if event["type"] != "session.created"
        || !event["session_id"].as_str().is_some_and(|id| {
            !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
        })
        || event["mode"] != "full_duplex"
        || event["model_family"] != "o5"
        || event["metrics"]["backend"] != "llama.cpp-omni"
        || event
            .get("model")
            .is_some_and(|m| m.as_str() != Some(cfg.model.as_str()))
        || reply
            .get("fc_duplex")
            .is_some_and(|v| v.as_bool() != Some(true))
        || reply["model_family"] != "o5"
        || reply["input_mode"] != init["input_mode"]
        || reply["generate_audio"] != false
        || reply["tts_pad_protocol"] != "revised"
        || reply["max_spoken_tokens"] != init["max_spoken_tokens"]
        || reply["decode_mode"] != init["decode_mode"]
        || reply["decoding_policy"] != init["decoding_policy"]
        || policy["unit_sec"].as_f64() != Some(1.0)
        || policy["non_spoken_budgets_while_listening"]
            != json!([init["non_spoken_budget_while_listening"]])
        || policy["non_spoken_budgets_while_speaking"]
            != json!([init["non_spoken_budget_while_speaking"]])
    {
        return Err(Error::Protocol(
            "server did not confirm MiniCPM C++ O5 FC text-output and budget policy",
        ));
    }
    Ok(())
}
