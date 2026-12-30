//! Native realtime model protocols, independent of the HTTP chat provider.
//!
//! This transport does not execute tools. Only complete, validated calls cross
//! the wire boundary; the harness still owns permissions, sessions and dispatch.
//! No automatic reconnection or replay: a disconnected conversation has lost its
//! server-side state. Callers must deliberately start a new session.
//!
//! Protocol evidence:
//! - llama.cpp b11960, tools/server/server-realtime.cpp (turn-based LFM3).
//! - MiniCPM-o 5.5 minicpmo-utils 2.0.5, minicpmo/serve/{server,runtime,protocol}.py.
//! - OpenBMB/MiniCPM-o-Demo o5.5 WebSocket client (gateway-compatible).
//!
//! "Realtime" describes the transport, not the capabilities of every model.

mod codec;
pub mod live;
mod mini_cpp;

use std::collections::VecDeque;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{
    Message, client::IntoClientRequest, http::header, protocol::WebSocketConfig,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};
use tokio_util::sync::CancellationToken;
use url::Url;

use super::{ToolCall, ToolSpec, Usage};
use codec::{Codec, initial_config, session_rates, validate_config};

const MAX_WIRE_BYTES: usize = 4 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(120);
const SEND_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RealtimeProtocol {
    LlamaCpp,
    MiniCpm,
    MiniCpmCpp,
}

impl RealtimeProtocol {
    fn is_mini_fc(self) -> bool {
        matches!(self, Self::MiniCpm | Self::MiniCpmCpp)
    }
}

/// Kept free of Debug: credentials, reference voice and instructions are sensitive.
pub struct RealtimeConfig {
    pub endpoint: String,
    pub model: String,
    pub api_key: Option<String>,
    pub protocol: RealtimeProtocol,
    pub instructions: String,
    pub tools: Vec<ToolSpec>,
    pub output_audio: bool,
    pub max_output_tokens: u32,
    /// Optional, explicitly supplied 16 kHz mono PCM16 WAV. Required if a
    /// MiniCPM FC session synthesizes speech.
    pub reference_audio_wav: Option<Vec<u8>>,
    /// For MiniCPM FC omni: exactly one PNG and 1s of audio per input unit.
    /// Llama realtime currently rejects video/images, even on vision models.
    pub video: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealtimeCapabilities {
    pub input_sample_rate: u32,
    pub output_sample_rate: Option<u32>,
    pub text_input: bool,
    pub video_input: bool,
    pub full_duplex: bool,
    pub tools: bool,
    pub cancel_response: bool,
}

pub enum ClientEvent {
    /// PCM16 mono at the negotiated sample rate, <= one second per frame.
    Audio {
        pcm: Vec<i16>,
    },
    /// MiniCPM FC unit: exactly one second at 16 kHz and, if enabled, one PNG.
    Unit {
        pcm: Vec<i16>,
        image_png: Option<Vec<u8>>,
    },
    Text(String),
    Commit,
    Respond,
    /// Optional per-response budget (never exceeds the configured hard cap).
    RespondWith {
        max_output_tokens: u32,
        tool_choice: Option<String>,
    },
    Cancel,
    ToolResult {
        call_id: String,
        output: String,
    },
    Close,
}

#[derive(Clone, PartialEq)]
pub enum ServerEvent {
    Ready,
    TextDelta(String),
    AudioDelta {
        pcm: Vec<i16>,
        sample_rate: u32,
    },
    ReasoningDelta(String),
    InputTranscript(String),
    ToolCall(ToolCall),
    /// Only emitted at a real turn end. MiniCPM audio units do not mean this.
    ResponseDone {
        cancelled: bool,
    },
    Usage(Usage),
    Listening,
    /// MiniCPM spoken turn_eos, not a completed session or task.
    SpeechEnded,
    /// Native C++ asynchronous audio timing was received for a tracked unit.
    AudioUnitDrained,
    /// MiniCPM acknowledged consumption of a previously sent tool result.
    ToolResultConsumed {
        call_id: String,
    },
    UnitCommitted,
    Closed,
    Error(String),
}

impl std::fmt::Debug for ServerEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Self::Ready => "Ready",
            Self::TextDelta(_) => "TextDelta",
            Self::AudioDelta { .. } => "AudioDelta",
            Self::ReasoningDelta(_) => "ReasoningDelta",
            Self::InputTranscript(_) => "InputTranscript",
            Self::ToolCall(_) => "ToolCall",
            Self::ResponseDone { .. } => "ResponseDone",
            Self::Usage(_) => "Usage",
            Self::Listening => "Listening",
            Self::SpeechEnded => "SpeechEnded",
            Self::AudioUnitDrained => "AudioUnitDrained",
            Self::ToolResultConsumed { .. } => "ToolResultConsumed",
            Self::UnitCommitted => "UnitCommitted",
            Self::Closed => "Closed",
            Self::Error(_) => "Error",
        };
        f.write_str(kind)
    }
}

// Do not include payloads in error messages or logs (audio, text, API keys).
#[derive(Debug, Clone, thiserror::Error)]
pub enum RealtimeError {
    #[error("invalid realtime configuration: {0}")]
    Configuration(&'static str),
    #[error("realtime capability unavailable: {0}")]
    Unsupported(&'static str),
    #[error("invalid realtime protocol event: {0}")]
    Protocol(&'static str),
    #[error("realtime WebSocket transport failed")]
    Transport,
    #[error("realtime model discovery failed: {0}")]
    DiscoveryFailure(&'static str),
    #[error("realtime connection rejected (HTTP {status}): {help}")]
    HandshakeRejected { status: u16, help: &'static str },
    #[error("realtime socket {0}")]
    LinkFailure(&'static str),
    #[error("realtime operation timed out")]
    Timeout,
    #[error("realtime timeout: {0}")]
    StageTimeout(&'static str),
    #[error("realtime session cancelled")]
    Cancelled,
    #[error("realtime socket closed; server session cannot be resumed")]
    Closed,
    #[error("realtime server rejected the request ({0})")]
    Remote(String),
}

fn socket_error(err: tokio_tungstenite::tungstenite::Error) -> RealtimeError {
    use tokio_tungstenite::tungstenite::Error as WsError;
    match err {
        WsError::Http(response) => {
            let status = response.status().as_u16();
            let help = match status {
                429 => {
                    "model session busy; close the other voice session or wait briefly, then start again"
                }
                409 => {
                    "model session or gateway lease is reserved; finish the existing request first"
                }
                401 | 403 => "authorization rejected; review the realtime endpoint and its key",
                404 => "realtime route not found; verify the gateway endpoint",
                502..=504 => {
                    "gateway cannot reach or start the native model right now; check its status"
                }
                _ => "gateway refused the WebSocket upgrade; check the selected alias and route",
            };
            RealtimeError::HandshakeRejected { status, help }
        }
        WsError::Io(e) => {
            use std::io::ErrorKind;
            RealtimeError::LinkFailure(match e.kind() {
                ErrorKind::ConnectionRefused => {
                    "connection refused; check the local gateway or tunnel"
                }
                ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe => {
                    "connection lost; start another turn (audio will not be replayed)"
                }
                ErrorKind::TimedOut => "connection timed out",
                _ => "network I/O failed",
            })
        }
        WsError::Tls(_) => RealtimeError::LinkFailure("TLS handshake failed"),
        WsError::Protocol(
            tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
        ) => RealtimeError::LinkFailure(
            "connection lost without a close frame; start another turn (audio will not be replayed)",
        ),
        WsError::ConnectionClosed | WsError::AlreadyClosed => RealtimeError::Closed,
        WsError::Protocol(_) => RealtimeError::LinkFailure("WebSocket protocol negotiation failed"),
        _ => RealtimeError::Transport,
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct RealtimeSession {
    socket: Option<Socket>,
    codec: Codec,
    pending: VecDeque<ServerEvent>,
    cancel: CancellationToken,
    closed: bool,
}

impl RealtimeSession {
    /// Configure the socket before sending any user media. Remote plaintext WS
    /// is prohibited, auth is a header (never a query string), TLS is verified.
    pub async fn connect(
        config: RealtimeConfig,
        cancel: &CancellationToken,
    ) -> Result<Self, RealtimeError> {
        validate_config(&config)?;
        let uri = endpoint(&config)?;
        let flat_gateway = if config.protocol == RealtimeProtocol::MiniCpmCpp {
            // The C++ worker does not select a model from the WS query or echo
            // its alias. Refuse ambiguous routes before sending session data.
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(RealtimeError::Cancelled),
                result = mini_cpp::verify_worker(&config, uri.clone()) => result?,
            }
        } else {
            false
        };
        let mut request = uri
            .as_str()
            .into_client_request()
            .map_err(|_| RealtimeError::Configuration("invalid WebSocket handshake URL"))?;
        if let Some(key) = &config.api_key
            && !key.is_empty()
        {
            let mut auth = header::HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| RealtimeError::Configuration("invalid API key header"))?;
            auth.set_sensitive(true);
            request.headers_mut().insert(header::AUTHORIZATION, auth);
        }
        if config.protocol.is_mini_fc() && !flat_gateway {
            request.headers_mut().insert(
                header::SEC_WEBSOCKET_PROTOCOL,
                header::HeaderValue::from_static("map.realtime"),
            );
        }
        let limits = WebSocketConfig::default()
            .max_message_size(Some(MAX_WIRE_BYTES))
            .max_frame_size(Some(MAX_WIRE_BYTES))
            .max_write_buffer_size(MAX_WIRE_BYTES + 256 * 1024);
        let (socket, _handshake) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(RealtimeError::Cancelled),
            result = tokio::time::timeout(CONNECT_TIMEOUT, connect_async_with_config(request, Some(limits), false)) => {
                result.map_err(|_| RealtimeError::Timeout)?.map_err(socket_error)?
            }
        };
        let mut session = Self {
            socket: Some(socket),
            codec: Codec::new(&config),
            pending: VecDeque::new(),
            cancel: cancel.clone(),
            closed: false,
        };
        // llama.cpp first emits session.created; MiniCPM gateway expects init
        // immediately after connect (session.queue_done is advisory).
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(RealtimeError::Cancelled),
            result = tokio::time::timeout(CONNECT_TIMEOUT, session.setup(&config)) => {
                result.map_err(|_| RealtimeError::Timeout)??;
            }
        }
        session.pending.push_back(ServerEvent::Ready);
        Ok(session)
    }

    pub fn capabilities(&self) -> &RealtimeCapabilities {
        &self.codec.capabilities
    }

    async fn setup(&mut self, cfg: &RealtimeConfig) -> Result<(), RealtimeError> {
        match cfg.protocol {
            RealtimeProtocol::LlamaCpp => {
                let created = self.expect("session.created").await?;
                let rates = session_rates(&created, cfg)?;
                self.codec.capabilities.input_sample_rate = rates.0;
                self.codec.capabilities.output_sample_rate = rates.1;
                let requested = initial_config(cfg, rates.0)?;
                self.write_json(&requested).await?;
                let updated = self.expect("session.updated").await?;
                if session_rates(&updated, cfg)? != rates {
                    return Err(RealtimeError::Protocol("audio format changed during setup"));
                }
                // Refuse accidental downgrade or a server ignoring output mode.
                let expected = if cfg.output_audio {
                    serde_json::json!(["text", "audio"])
                } else {
                    serde_json::json!(["text"])
                };
                let modes = updated.pointer("/session/output_modalities").ok_or(
                    RealtimeError::Protocol("session.updated omits output modalities"),
                )?;
                if modes != &expected {
                    return Err(RealtimeError::Protocol(
                        "server did not accept output modalities",
                    ));
                }
                // The llama.cpp session.updated event echoes these fields
                // exactly. Refuse silent changes to instructions, schemas or
                // limits before transmitting any user media.
                for key in ["instructions", "tools", "max_output_tokens"] {
                    if updated.pointer(&format!("/session/{key}"))
                        != requested.pointer(&format!("/session/{key}"))
                    {
                        return Err(RealtimeError::Protocol(
                            "server did not accept requested session settings",
                        ));
                    }
                }
            }
            RealtimeProtocol::MiniCpmCpp => {
                let init = initial_config(cfg, 16_000)?;
                self.write_json(&init).await?;
                let created = self.expect("session.created").await?;
                mini_cpp::verify_created(cfg, &created, &init["payload"])?;
            }
            RealtimeProtocol::MiniCpm => {
                self.write_json(&initial_config(cfg, 16_000)?).await?;
                let created = self.expect("session.created").await?;
                let mode = if cfg.video { "omni" } else { "audio" };
                if created.get("model").and_then(Value::as_str) != Some(cfg.model.as_str())
                    || created.get("mode").and_then(Value::as_str) != Some(mode)
                    || created
                        .pointer("/session_config/fc_duplex")
                        .and_then(Value::as_bool)
                        != Some(true)
                    || created
                        .pointer("/session_config/input_mode")
                        .and_then(Value::as_str)
                        != Some(mode)
                    || created
                        .pointer("/session_config/generate_audio")
                        .and_then(Value::as_bool)
                        != Some(cfg.output_audio)
                {
                    return Err(RealtimeError::Protocol(
                        "server did not accept MiniCPM FC configuration",
                    ));
                }
            }
        }
        Ok(())
    }

    async fn expect(&mut self, event: &'static str) -> Result<Value, RealtimeError> {
        loop {
            let value = self.read_json().await?.ok_or(RealtimeError::Closed)?;
            match value.get("type").and_then(Value::as_str) {
                Some(t) if t == event => return Ok(value),
                Some("session.queue_done" | "session.queued" | "session.queue_update") => {}
                Some("error") => return Err(codec::remote_error(&value)),
                Some("session.closed") => return Err(RealtimeError::Closed),
                _ => return Err(RealtimeError::Protocol("unexpected setup event")),
            }
        }
    }

    pub async fn send(&mut self, event: ClientEvent) -> Result<(), RealtimeError> {
        if self.closed {
            return Err(RealtimeError::Closed);
        }
        let close = matches!(event, ClientEvent::Close);
        if !close && self.cancel.is_cancelled() {
            self.invalidate();
            return Err(RealtimeError::Cancelled);
        }
        // Encoding updates wire state. Any write failure invalidates that
        // state; don't let callers retry possibly delivered frames.
        let encoded = self.codec.encode(event)?;
        if let Some(value) = encoded
            && let Err(err) = self.write_json_inner(&value, !close).await
        {
            self.invalidate();
            return Err(err);
        }
        if close {
            self.closed = true;
            // MiniCPM emits explicit session.closed, but close is best-effort:
            // never keep an audio capture alive waiting indefinitely for it.
            if let Some(mut socket) = self.socket.take() {
                let _ = tokio::time::timeout(SEND_TIMEOUT, socket.close(None)).await;
            }
        }
        Ok(())
    }

    /// Read the next typed event. This future may safely be polled in select!;
    /// a received frame is parsed entirely before yielding. No unbounded queue.
    pub async fn recv(&mut self) -> Result<ServerEvent, RealtimeError> {
        if self.cancel.is_cancelled() {
            self.invalidate();
            return Err(RealtimeError::Cancelled);
        }
        if self.closed {
            self.pending.clear();
            return Err(RealtimeError::Closed);
        }
        loop {
            if let Some(event) = self.pending.pop_front() {
                if matches!(event, ServerEvent::Closed) {
                    self.invalidate();
                }
                return Ok(event);
            }
            let value = match self.read_json().await {
                Ok(Some(value)) => value,
                Ok(None) => {
                    self.invalidate();
                    return Ok(ServerEvent::Closed);
                }
                Err(err) => {
                    self.invalidate();
                    return Err(err);
                }
            };
            if let Err(err) = self.codec.decode(&value, &mut self.pending) {
                self.invalidate();
                return Err(err);
            }
        }
    }

    fn invalidate(&mut self) {
        self.closed = true;
        self.pending.clear();
        self.socket.take();
    }

    async fn write_json(&mut self, value: &Value) -> Result<(), RealtimeError> {
        self.write_json_inner(value, true).await
    }

    async fn write_json_inner(
        &mut self,
        value: &Value,
        observe_cancel: bool,
    ) -> Result<(), RealtimeError> {
        let data = serde_json::to_string(value)
            .map_err(|_| RealtimeError::Protocol("could not encode event"))?;
        if data.len() > MAX_WIRE_BYTES {
            return Err(RealtimeError::Protocol("outgoing frame too large"));
        }
        let socket = self.socket.as_mut().ok_or(RealtimeError::Closed)?;
        let send = tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Text(data.into())));
        tokio::select! {
            biased;
            _ = self.cancel.cancelled(), if observe_cancel => Err(RealtimeError::Cancelled),
            result = send => result.map_err(|_| RealtimeError::Timeout)?.map_err(socket_error),
        }
    }

    async fn read_json(&mut self) -> Result<Option<Value>, RealtimeError> {
        loop {
            let socket = self.socket.as_mut().ok_or(RealtimeError::Closed)?;
            let message = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Err(RealtimeError::Cancelled),
                message = socket.next() => message,
            };
            match message {
                Some(Ok(Message::Text(text))) => {
                    if text.len() > MAX_WIRE_BYTES {
                        return Err(RealtimeError::Protocol("incoming frame too large"));
                    }
                    return serde_json::from_str(&text)
                        .map(Some)
                        .map_err(|_| RealtimeError::Protocol("invalid JSON frame"));
                }
                Some(Ok(Message::Ping(_))) => {
                    // tungstenite automatically queued the matching pong.
                    tokio::select! {
                        biased;
                        _ = self.cancel.cancelled() => return Err(RealtimeError::Cancelled),
                        result = tokio::time::timeout(SEND_TIMEOUT, socket.flush()) => {
                            result.map_err(|_| RealtimeError::Timeout)?.map_err(socket_error)?;
                        }
                    }
                }
                Some(Ok(Message::Pong(_))) => {}
                Some(Ok(Message::Close(_))) | None => return Ok(None),
                Some(Ok(_)) => return Err(RealtimeError::Protocol("binary frame not negotiated")),
                Some(Err(e)) => return Err(socket_error(e)),
            }
        }
    }
}

// An HTTP endpoint pasted from llama-server is accepted. Only a loopback
// address may use plaintext; DNS names/remote addresses require verified WSS.
fn endpoint(config: &RealtimeConfig) -> Result<Url, RealtimeError> {
    let mut url = Url::parse(config.endpoint.trim())
        .map_err(|_| RealtimeError::Configuration("invalid endpoint URL"))?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(RealtimeError::Configuration(
            "endpoint must not contain credentials, query or fragment",
        ));
    }
    let scheme = match url.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        _ => {
            return Err(RealtimeError::Configuration(
                "endpoint must use HTTP(S) or WS(S)",
            ));
        }
    };
    let host = url
        .host()
        .ok_or(RealtimeError::Configuration("endpoint has no host"))?;
    if scheme == "ws" {
        let loopback = match host {
            url::Host::Domain(host) => host.eq_ignore_ascii_case("localhost"),
            url::Host::Ipv4(addr) => addr.is_loopback(),
            url::Host::Ipv6(addr) => addr.is_loopback(),
        };
        if !loopback {
            return Err(RealtimeError::Configuration(
                "non-loopback realtime endpoint requires WSS",
            ));
        }
    }
    url.set_scheme(scheme)
        .map_err(|_| RealtimeError::Configuration("invalid endpoint scheme"))?;
    let path = url.path().trim_end_matches('/').to_string();
    let path = if path.ends_with("/v1/realtime") {
        path
    } else if path.ends_with("/v1") {
        format!("{path}/realtime")
    } else {
        format!("{path}/v1/realtime")
    };
    url.set_path(&path);
    url.query_pairs_mut().append_pair("model", &config.model);
    if config.protocol.is_mini_fc() {
        url.query_pairs_mut()
            .append_pair("mode", if config.video { "omni" } else { "audio" });
    }
    Ok(url)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod mini_cpp_tests;
