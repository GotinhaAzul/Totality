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
        "use_tts":cfg.output_audio, "generate_audio":cfg.output_audio,
        "system":{"segments":[{"kind":"text","text":cfg.instructions}],
                  "tools":super::super::tools_payload(&cfg.tools)},
        "max_spoken_tokens":spoken,
        "non_spoken_budget_while_listening":45.min(spare),
        "non_spoken_budget_while_speaking":25.min(spare),
        "decode_mode":"greedy", "decoding_policy":"constrained_decoding"
    }})
}

pub(super) async fn verify_worker(cfg: &RealtimeConfig, mut url: Url) -> Result<bool, Error> {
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
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        None => false,
    };
    // A loopback connection refusal may surface as an OS connect timeout or
    // exhaust the overall retry deadline (notably on Windows). Keep the
    // discovery-stage diagnostic actionable in all three cases.
    let timeout_message = if loopback {
        "gateway model-list request timed out; check the gateway or local SSH tunnel (no audio was sent)"
    } else {
        "gateway model-list request timed out; no audio was sent"
    };
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .connect_timeout(Duration::from_secs(3))
        .build()
        .map_err(|_| Error::DiscoveryFailure("could not initialize the HTTP client"))?;
    // A local supervised tunnel can be briefly unavailable while reconnecting.
    // Retry only an idempotent model-list GET before the session/media exists;
    // never retry a WebSocket send, handshake rejection, remote endpoint or
    // partial response. Bound the whole discovery stage to 15 seconds.
    let mut res = tokio::time::timeout(Duration::from_secs(15), async {
        let mut retries = 0;
        loop {
            let mut req = http.get(url.clone());
            if let Some(key) = cfg.api_key.as_ref().filter(|k| !k.is_empty()) {
                req = req.bearer_auth(key);
            }
            match req.send().await {
                Ok(response) => return Ok(response),
                Err(e) if loopback && e.is_connect() && retries < 5 => {
                    retries += 1;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(e) if e.is_timeout() => return Err(Error::DiscoveryFailure(timeout_message)),
                Err(e) if e.is_connect() => return Err(Error::DiscoveryFailure(
                    "cannot reach the gateway; check its network connection or local SSH tunnel (no audio was sent)"
                )),
                Err(_) => return Err(Error::DiscoveryFailure(
                    "gateway model-list request failed; no audio was sent"
                )),
            }
        }
    }).await.map_err(|_| Error::DiscoveryFailure(timeout_message))??;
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
    while let Some(chunk) = res.chunk().await.map_err(|_| {
        Error::DiscoveryFailure("model-list response interrupted; no audio was sent")
    })? {
        if chunk.len() > MAX_MODELS_BYTES - body.len() {
            return Err(Error::Protocol("C++ worker discovery body too large"));
        }
        body.extend_from_slice(&chunk);
    }
    let listing: Value = serde_json::from_slice(&body)
        .map_err(|_| Error::Protocol("invalid C++ worker model discovery"))?;
    verify_listing(cfg, &listing)
}

// Return true only for the LocalAI-style flat catalog whose /v1/realtime
// selects the exact alias in its model query and relays native /backend JSON.
// Dedicated OpenBMB workers retain their original single-model contract.
fn verify_listing(cfg: &RealtimeConfig, listing: &Value) -> Result<bool, Error> {
    let Some(models) = listing["data"].as_array() else {
        return Err(Error::Protocol("invalid MiniCPM C++ model catalog"));
    };
    if listing["object"] != "list" {
        return Err(Error::Protocol("invalid MiniCPM C++ model catalog"));
    }
    let mut matching = models
        .iter()
        .filter(|m| m["id"].as_str() == Some(cfg.model.as_str()));
    let Some(one) = matching.next() else {
        return Err(Error::Protocol("MiniCPM C++ alias not found"));
    };
    if matching.next().is_some() || one["object"] != "model" {
        return Err(Error::Protocol("ambiguous MiniCPM C++ model alias"));
    }
    let has = |v: &Value, s: &str| {
        v.as_array()
            .is_some_and(|a| a.iter().any(|x| x.as_str() == Some(s)))
    };
    let caps = &one["capabilities"];
    if one["owned_by"] == "localai"
        && caps.is_array()
        && has(caps, "realtime")
        && has(caps, "audio_input")
        && (!cfg.video || (has(caps, "vision") && has(caps, "video")))
        && (!cfg.output_audio || has(caps, "audio_output"))
    {
        return Ok(true);
    }
    let (mode, route) = if cfg.video {
        ("omni", "omni_duplex")
    } else {
        ("audio", "audio_duplex")
    };
    if models.len() == 1 && has(&caps["modes"], mode) && has(&caps["request_types"], route) {
        return Ok(false);
    }
    Err(Error::Protocol(
        "MiniCPM C++ worker model alias or input/output capability mismatch",
    ))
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
        || reply["generate_audio"] != cfg.output_audio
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
            "server did not confirm MiniCPM C++ O5 FC output and budget policy",
        ));
    }
    Ok(())
}
