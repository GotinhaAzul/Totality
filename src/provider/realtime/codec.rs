//! Protocol codec and conversation state. All untrusted wire data is bounded
//! before reaching the harness. In particular, a tool arguments "done" event
//! is not a permission to execute: wait for the completed response/unit.

use std::collections::{HashMap, HashSet, VecDeque};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use super::{
    ClientEvent, RealtimeCapabilities, RealtimeConfig, RealtimeError as Error, RealtimeProtocol,
    ServerEvent, ToolCall, ToolSpec, Usage,
};

const MAX_TEXT: usize = 1024 * 1024;
const MAX_TEXT_DELTA: usize = 64 * 1024;
const MAX_TOOL_ARGS: usize = 128 * 1024;
const MAX_TOOLS: usize = 128;
const MAX_CALLS_PER_TURN: usize = 32;
const MAX_CALLS_PER_SESSION: usize = 4096;
const MAX_ID: usize = 256;
const MAX_PNG: usize = 2 * 1024 * 1024;
const MAX_REFERENCE_WAV: usize = 2 * 1024 * 1024;
const MAX_AUDIO_OUTPUT: usize = 96_000;
const MAX_IN_FLIGHT_UNITS: usize = 2;
const MINI_SAMPLES: usize = 16_000;

fn invalid(msg: &'static str) -> Error {
    Error::Protocol(msg)
}
fn unsupported(msg: &'static str) -> Error {
    Error::Unsupported(msg)
}

pub(super) fn validate_config(cfg: &RealtimeConfig) -> Result<(), Error> {
    if cfg.model.is_empty() || cfg.model.len() > 4096 || cfg.model.chars().any(char::is_control) {
        return Err(Error::Configuration("invalid model identifier"));
    }
    if cfg.instructions.len() > MAX_TEXT
        || cfg.max_output_tokens == 0
        || cfg.max_output_tokens > i32::MAX as u32
        || cfg.tools.len() > MAX_TOOLS
    {
        return Err(Error::Configuration(
            "invalid instruction, budget or tool schema bounds",
        ));
    }
    let mut names = HashSet::new();
    for tool in &cfg.tools {
        if !valid_identifier(&tool.name)
            || !tool.parameters.is_object()
            || !names.insert(&tool.name)
        {
            return Err(Error::Configuration("invalid or duplicate tool schema"));
        }
    }
    if cfg.protocol == RealtimeProtocol::LlamaCpp {
        if cfg.video {
            return Err(unsupported(
                "llama.cpp LFM3 realtime accepts only audio and text; use HTTP for vision",
            ));
        }
        if cfg.reference_audio_wav.is_some() {
            return Err(unsupported(
                "llama.cpp realtime does not accept a reference WAV",
            ));
        }
    } else if cfg.protocol == RealtimeProtocol::MiniCpmCpp {
        // Native C++ uses its deployment-wide voice cache. Never send a
        // client reference waveform; request native TTS only when selected.
        if cfg.reference_audio_wav.is_some() {
            return Err(unsupported(
                "MiniCPM C++ uses the backend voice; reference WAV is not supported",
            ));
        }
        if cfg.max_output_tokens < 2 {
            return Err(Error::Configuration(
                "MiniCPM requires budget for spoken and non-spoken slots",
            ));
        }
    } else if cfg.max_output_tokens < 2 {
        return Err(Error::Configuration(
            "MiniCPM requires budget for spoken and non-spoken slots",
        ));
    } else if cfg.output_audio {
        let wav = cfg
            .reference_audio_wav
            .as_deref()
            .ok_or(Error::Configuration(
                "MiniCPM FC speech requires an explicitly supplied reference WAV",
            ))?;
        if !valid_reference_wav(wav) {
            return Err(Error::Configuration(
                "reference WAV must be bounded 16 kHz mono PCM16",
            ));
        }
    } else if cfg.reference_audio_wav.is_some() {
        return Err(Error::Configuration("reference WAV requires audio output"));
    }
    Ok(())
}

fn valid_identifier(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_ID && !s.chars().any(char::is_control)
}

/// WAV header validation is intentionally strict: no arbitrary codec, no
/// truncated/data-less or oversized RIFF chunk and no implicit re-encoding.
fn valid_reference_wav(bytes: &[u8]) -> bool {
    if bytes.len() < 44
        || bytes.len() > MAX_REFERENCE_WAV
        || &bytes[..4] != b"RIFF"
        || &bytes[8..12] != b"WAVE"
    {
        return false;
    }
    let n = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    if n.checked_add(8) != Some(bytes.len()) {
        return false;
    }
    let mut pos = 12usize;
    let mut fmt = false;
    let mut data = false;
    while pos.checked_add(8).is_some_and(|p| p <= bytes.len()) {
        let chunk = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let Some(end) = (pos + 8).checked_add(len) else {
            return false;
        };
        if end > bytes.len() {
            return false;
        }
        let body = &bytes[pos + 8..end];
        if chunk == b"fmt " {
            if fmt || len < 16 {
                return false;
            }
            fmt = u16::from_le_bytes(body[..2].try_into().unwrap()) == 1
                && u16::from_le_bytes(body[2..4].try_into().unwrap()) == 1
                && u32::from_le_bytes(body[4..8].try_into().unwrap()) == 16_000
                && u32::from_le_bytes(body[8..12].try_into().unwrap()) == 32_000
                && u16::from_le_bytes(body[12..14].try_into().unwrap()) == 2
                && u16::from_le_bytes(body[14..16].try_into().unwrap()) == 16;
            if !fmt {
                return false;
            }
        } else if chunk == b"data" {
            if data || len == 0 || !len.is_multiple_of(2) {
                return false;
            }
            data = true;
        }
        let Some(next) = end.checked_add(len % 2) else {
            return false;
        };
        pos = next;
    }
    pos == bytes.len() && fmt && data
}

fn valid_png(bytes: &[u8]) -> bool {
    if bytes.len() < 33
        || bytes.len() > MAX_PNG
        || &bytes[..8] != b"\x89PNG\r\n\x1a\n"
        || &bytes[8..12] != b"\x00\x00\x00\x0d"
        || &bytes[12..16] != b"IHDR"
    {
        return false;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    (1..=4096).contains(&width) && (1..=4096).contains(&height)
}

fn llama_tools(tools: &[ToolSpec]) -> Value {
    Value::Array(tools.iter().map(|tool| json!({
        "type":"function","name":tool.name,"description":tool.description,"parameters":tool.parameters
    })).collect())
}

pub(super) fn initial_config(cfg: &RealtimeConfig, rate: u32) -> Result<Value, Error> {
    Ok(match cfg.protocol {
        RealtimeProtocol::LlamaCpp => json!({
            "type":"session.update",
            "session":{
                "type":"realtime",
                "instructions":cfg.instructions,
                "tools":llama_tools(&cfg.tools),
                "tool_choice":if cfg.tools.is_empty() { "none" } else { "auto" },
                "max_output_tokens":cfg.max_output_tokens,
                "output_modalities":if cfg.output_audio { json!(["text","audio"]) } else { json!(["text"]) },
                "audio":{"input":{"format":{"type":"audio/pcm","rate":rate},"turn_detection":null}}
            }
        }),
        RealtimeProtocol::MiniCpmCpp => super::mini_cpp::initial_config(cfg),
        RealtimeProtocol::MiniCpm => {
            // These are the official Python protocol's FC system/tools fields;
            // generate_audio=false is a first-class mode, not simulated TTS.
            let mut payload = json!({
                "fc_duplex":true,
                "input_mode":if cfg.video { "omni" } else { "audio" },
                "generate_audio":cfg.output_audio,
                "system":{"segments":[{"kind":"text","text":cfg.instructions}]},
                "tools":super::super::tools_payload(&cfg.tools),
                "max_spoken_tokens":24.min(cfg.max_output_tokens / 2),
                "non_spoken_budget_while_listening":45.min(cfg.max_output_tokens - 24.min(cfg.max_output_tokens / 2)),
                "non_spoken_budget_while_speaking":25.min(cfg.max_output_tokens - 24.min(cfg.max_output_tokens / 2)),
            });
            if let Some(wav) = &cfg.reference_audio_wav {
                payload["tts_prompt_audio"] = json!(STANDARD.encode(wav));
            }
            json!({"type":"session.init","payload":payload})
        }
    })
}

pub(super) fn session_rates(
    event: &Value,
    cfg: &RealtimeConfig,
) -> Result<(u32, Option<u32>), Error> {
    if event.pointer("/session/model").and_then(Value::as_str) != Some(cfg.model.as_str()) {
        return Err(invalid("server reports a different model"));
    }
    let rate = |path: &str| -> Result<u32, Error> {
        let format = event
            .pointer(path)
            .ok_or(invalid("missing negotiated audio format"))?;
        if format.get("type").and_then(Value::as_str) != Some("audio/pcm") {
            return Err(invalid("server did not negotiate PCM16 audio"));
        }
        parse_rate(
            format
                .get("rate")
                .ok_or(invalid("missing negotiated sample rate"))?,
        )
    };
    let input = rate("/session/audio/input/format")?;
    let output = if cfg.output_audio {
        Some(rate("/session/audio/output/format")?)
    } else {
        None
    };
    Ok((input, output))
}

fn parse_rate(value: &Value) -> Result<u32, Error> {
    let rate = value.as_u64().ok_or(invalid("invalid sample rate"))?;
    if !(8_000..=48_000).contains(&rate) {
        return Err(invalid("sample rate outside supported range"));
    }
    Ok(rate as u32)
}

fn string<'a>(value: &'a Value, name: &str, max: usize) -> Result<&'a str, Error> {
    let text = value
        .get(name)
        .and_then(Value::as_str)
        .ok_or(invalid("missing string field"))?;
    if text.len() > max {
        return Err(invalid("string field exceeds bounds"));
    }
    Ok(text)
}

fn id<'a>(v: &'a Value, name: &str) -> Result<&'a str, Error> {
    let s = string(v, name, MAX_ID)?;
    if !valid_identifier(s) {
        return Err(invalid("invalid event identifier"));
    }
    Ok(s)
}

fn audio_bytes(value: &str, bytes_per_sample: usize) -> Result<Vec<u8>, Error> {
    let max = MAX_AUDIO_OUTPUT * bytes_per_sample;
    if value.len() > max.div_ceil(3) * 4 {
        return Err(invalid("audio output exceeds bound"));
    }
    let bytes = STANDARD
        .decode(value)
        .map_err(|_| invalid("invalid base64 audio"))?;
    if bytes.is_empty() || bytes.len() > max || bytes.len() % bytes_per_sample != 0 {
        return Err(invalid("malformed PCM output"));
    }
    Ok(bytes)
}

fn encode_pcm16(pcm: &[i16]) -> String {
    STANDARD.encode(pcm.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<_>>())
}

fn encode_f32(pcm: &[i16]) -> String {
    STANDARD.encode(
        pcm.iter()
            .flat_map(|s| (f32::from(*s) / 32768.0).to_le_bytes())
            .collect::<Vec<_>>(),
    )
}

pub(super) fn remote_error(event: &Value) -> Error {
    // Even an alphanumeric server error code can hide an API key. Only
    // forward known, public protocol codes, never arbitrary remote strings.
    const KNOWN: &[&str] = &[
        "worker_busy",
        "init_timeout",
        "invalid_request",
        "invalid_request_error",
        "input_mode_error",
        "model_error",
        "session_init_timeout",
        "invalid_session_init",
        "server_error",
        "input_audio_buffer_commit_empty",
        "conversation_empty",
        "session_timeout",
        "authentication_error",
        "permission_denied",
        "rate_limit_error",
        "context_length_exceeded",
    ];
    let code = event
        .pointer("/error/code")
        .and_then(Value::as_str)
        .or_else(|| event.pointer("/error/type").and_then(Value::as_str))
        .filter(|code| KNOWN.contains(code))
        .unwrap_or("unknown_error");
    Error::Remote(code.to_string())
}

fn args(value: &Value) -> Result<Value, Error> {
    let parsed: Value = if let Some(s) = value.as_str() {
        if s.len() > MAX_TOOL_ARGS {
            return Err(invalid("tool arguments exceed bound"));
        }
        serde_json::from_str(s).map_err(|_| invalid("invalid complete tool JSON"))?
    } else {
        // MiniCPM explicitly delivers parsed arguments as an object.
        if serde_json::to_vec(value)
            .map_err(|_| invalid("invalid tool JSON"))?
            .len()
            > MAX_TOOL_ARGS
        {
            return Err(invalid("tool arguments exceed bound"));
        }
        value.clone()
    };
    if !parsed.is_object() {
        return Err(invalid("tool arguments must be an object"));
    }
    Ok(parsed)
}

#[derive(Default)]
struct Llama {
    input_open: bool,
    audio_pending: bool,
    audio_samples: usize,
    response_active: bool,
    response_id: Option<String>,
    text_bytes: usize,
    audio_out_samples: usize,
    cancel_requested: bool,
    tool_results: bool,
    tool_choice_none: bool,
    /// Raw streamed arguments are tracked by item id. No dispatch yet.
    drafts: HashMap<String, CallDraft>,
}

struct CallDraft {
    name: String,
    call_id: String,
    arguments: String,
    done: bool,
    item_done_status: Option<String>,
}

#[derive(Default)]
struct Mini {
    // Native C++ Token2Wav may emit PCM after the generating unit commits.
    cpp_audio: Option<CppSpeech>,
    sequence: u64,
    inflight: VecDeque<String>,
    current_unit: Option<u64>,
    next_unit_index: u64,
    output_text_bytes: usize,
    output_samples: usize,
    // FC may carry an unfinished tool across unit boundaries. Track wire
    // bytes, never dispatch a partial span.
    tool_open: HashMap<String, usize>,
    submitted_results: HashSet<String>,
    calls: Vec<ToolCall>,
}

/// The O5 talker can buffer a text slot with *zero* PCM and voice it
/// together with the next slot. Unit indexes still authenticate late packets
/// and bound their sizes; audibility is a property of a spoken utterance.
#[derive(Default)]
struct CppSpeech {
    units: VecDeque<CppAudioUnit>,
    open_phrase: Option<u64>,
    tool_handoff: bool,
}

#[derive(Default)]
struct CppAudioUnit {
    index: u64,
    phrase: Option<u64>,
    samples: usize,
    expects_voice: bool,
    phrase_heard: bool,
    interrupted: bool,
    optional_voice: bool,
}

impl CppAudioUnit {
    fn missing_voice(&self) -> bool {
        self.expects_voice && !self.phrase_heard && !self.interrupted && !self.optional_voice
    }
}

impl CppSpeech {
    fn start(&mut self, index: u64) -> Result<(), Error> {
        // Keep fixed correlation metadata, never an unbounded PCM history.
        if self.units.len() == 48 {
            if self.units.front().is_some_and(CppAudioUnit::missing_voice) {
                return Err(invalid(
                    "native speech produced no audio within the correlation window",
                ));
            }
            self.units.pop_front();
        }
        let phrase = self.open_phrase;
        let phrase_heard = phrase.is_some()
            && self
                .units
                .iter()
                .any(|u| u.phrase == phrase && u.phrase_heard);
        self.units.push_back(CppAudioUnit {
            index,
            phrase,
            phrase_heard,
            ..Default::default()
        });
        Ok(())
    }

    fn text(&mut self, index: u64) -> Result<(), Error> {
        let u = self
            .units
            .back_mut()
            .filter(|u| u.index == index)
            .ok_or(invalid("unknown native speech unit"))?;
        u.phrase = Some(*self.open_phrase.get_or_insert(index));
        u.expects_voice = true;
        u.phrase_heard |= u.samples > 0;
        Ok(())
    }

    /// True means the validated packet may be played. Even suppressed
    /// packets count toward their hard per-unit cap.
    fn audio(&mut self, index: u64, count: usize) -> Result<bool, Error> {
        let u = self
            .units
            .iter_mut()
            .find(|u| u.index == index)
            .ok_or(invalid("unknown or expired native audio unit"))?;
        u.samples = u.samples.saturating_add(count);
        if u.samples > MAX_AUDIO_OUTPUT {
            return Err(invalid("MiniCPM unit audio exceeds total bound"));
        }
        if u.interrupted {
            return Ok(false);
        }
        u.phrase_heard = true;
        if let Some(phrase) = u.phrase {
            for peer in self.units.iter_mut().filter(|p| p.phrase == Some(phrase)) {
                peer.phrase_heard = true;
            }
        }
        Ok(true)
    }

    fn end(&mut self, interrupted: bool) {
        let handoff = std::mem::take(&mut self.tool_handoff);
        if let Some(phrase) = self.open_phrase.take()
            && interrupted
        {
            for unit in self.units.iter_mut().filter(|u| u.phrase == Some(phrase)) {
                if handoff {
                    // A tool handoff can have a listen slot before the
                    // synthesizer returns PCM, or no PCM at all. Keep late
                    // packets eligible without requiring an individual packet.
                    unit.optional_voice = true;
                } else {
                    unit.interrupted = true;
                }
            }
        }
    }
}

enum State {
    Llama(Llama),
    Mini(Mini),
}

pub(super) struct Codec {
    pub(super) capabilities: RealtimeCapabilities,
    max_output_tokens: u32,
    allowed: HashSet<String>,
    dispatched: HashSet<String>,
    awaiting_results: HashSet<String>,
    state: State,
}

impl Codec {
    pub(super) fn new(cfg: &RealtimeConfig) -> Self {
        let mini = cfg.protocol.is_mini_fc();
        Self {
            capabilities: RealtimeCapabilities {
                input_sample_rate: 16_000,
                output_sample_rate: cfg.output_audio.then_some(24_000),
                text_input: !mini,
                video_input: mini && cfg.video,
                full_duplex: mini,
                tools: !cfg.tools.is_empty(),
                cancel_response: !mini,
            },
            max_output_tokens: cfg.max_output_tokens,
            allowed: cfg.tools.iter().map(|tool| tool.name.clone()).collect(),
            dispatched: HashSet::new(),
            awaiting_results: HashSet::new(),
            state: if mini {
                State::Mini(Mini {
                    cpp_audio: (cfg.protocol == RealtimeProtocol::MiniCpmCpp && cfg.output_audio)
                        .then(CppSpeech::default),
                    ..Mini::default()
                })
            } else {
                State::Llama(Llama::default())
            },
        }
    }

    pub(super) fn has_open_fc_tool(&self) -> bool {
        matches!(&self.state, State::Mini(s) if !s.tool_open.is_empty())
    }

    pub(super) fn cpp_audio_draining(&self) -> bool {
        matches!(&self.state, State::Mini(s) if s.cpp_audio.as_ref().is_some_and(|audio|
            audio.units.iter().any(|u| (u.expects_voice || u.samples > 0) && !u.interrupted)))
    }

    pub(super) fn cpp_audio_waiting_for_first_pcm(&self) -> bool {
        matches!(&self.state, State::Mini(s) if s.cpp_audio.as_ref().is_some_and(|audio|
            audio.units.iter().any(CppAudioUnit::missing_voice)))
    }

    pub(super) fn encode(&mut self, event: ClientEvent) -> Result<Option<Value>, Error> {
        if matches!(event, ClientEvent::Close) {
            return Ok(
                matches!(self.state, State::Mini(_)).then(|| json!({"type":"session.close"}))
            );
        }
        if let ClientEvent::ToolResult { call_id, output } = &event
            && (output.len() > MAX_TEXT || !self.awaiting_results.contains(call_id))
        {
            return Err(invalid("tool result is oversized, unknown or already sent"));
        }
        let value = match (&mut self.state, event) {
            (State::Llama(s), ClientEvent::Audio { pcm }) => {
                if s.response_active || s.tool_results || !self.awaiting_results.is_empty() {
                    return Err(invalid(
                        "audio input not allowed during a response or tool continuation",
                    ));
                }
                let rate = self.capabilities.input_sample_rate as usize;
                if pcm.is_empty() || pcm.len() > rate || s.audio_samples + pcm.len() > rate * 120 {
                    return Err(invalid("audio frame or turn exceeds allowed duration"));
                }
                s.audio_samples += pcm.len();
                s.audio_pending = true;
                s.input_open = true;
                json!({"type":"input_audio_buffer.append","audio":encode_pcm16(&pcm)})
            }
            (State::Llama(s), ClientEvent::Text(text)) => {
                if s.response_active
                    || s.tool_results
                    || !self.awaiting_results.is_empty()
                    || text.is_empty()
                    || text.len() > MAX_TEXT
                {
                    return Err(invalid(
                        "text unavailable during response/tool continuation or exceeds input bound",
                    ));
                }
                s.input_open = true;
                json!({"type":"conversation.item.create","item":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}})
            }
            (State::Llama(s), ClientEvent::Commit) => {
                if !s.audio_pending || s.response_active {
                    return Err(invalid("no pending audio buffer to commit"));
                }
                s.audio_pending = false;
                json!({"type":"input_audio_buffer.commit"})
            }
            (State::Llama(s), ClientEvent::Respond) => start_llama_response(
                s,
                self.max_output_tokens,
                None,
                self.awaiting_results.is_empty(),
                &self.allowed,
            )?,
            (
                State::Llama(s),
                ClientEvent::RespondWith {
                    max_output_tokens,
                    tool_choice,
                },
            ) => {
                if max_output_tokens == 0 || max_output_tokens > self.max_output_tokens {
                    return Err(invalid("response exceeds configured token budget"));
                }
                start_llama_response(
                    s,
                    max_output_tokens,
                    tool_choice.as_deref(),
                    self.awaiting_results.is_empty(),
                    &self.allowed,
                )?
            }
            (State::Llama(s), ClientEvent::Cancel) => {
                if !s.response_active {
                    return Err(invalid("no response is active"));
                }
                s.cancel_requested = true;
                json!({"type":"response.cancel"})
            }
            (State::Llama(s), ClientEvent::ToolResult { call_id, output }) => {
                if s.response_active || s.input_open {
                    return Err(invalid(
                        "tool result cannot be interleaved with a llama.cpp turn",
                    ));
                }
                self.awaiting_results.remove(&call_id);
                s.tool_results = true;
                json!({"type":"conversation.item.create","item":{"type":"function_call_output","call_id":call_id,"output":output}})
            }
            (State::Mini(s), ClientEvent::Unit { pcm, image_png }) => {
                if pcm.len() != MINI_SAMPLES || s.inflight.len() >= MAX_IN_FLIGHT_UNITS {
                    return Err(invalid(
                        "MiniCPM input requires one-second PCM or exceeds in-flight limit",
                    ));
                }
                if image_png.is_some() != self.capabilities.video_input {
                    return Err(unsupported(
                        "MiniCPM omni requires one PNG per audio unit; audio mode forbids video",
                    ));
                }
                if image_png.as_ref().is_some_and(|png| !valid_png(png)) {
                    return Err(invalid("invalid or oversized PNG"));
                }
                s.sequence = s
                    .sequence
                    .checked_add(1)
                    .ok_or(invalid("unit sequence exhausted"))?;
                let input_id = format!("input_{:06}", s.sequence);
                // Move encoded media into the JSON tree instead of cloning
                // base64 strings (json! serializes expressions by reference).
                // The full-unit path otherwise copies the entire image twice.
                let mut input = json!({"input_id":input_id,"audio_base64":""});
                input["audio_base64"] = Value::String(encode_f32(&pcm));
                if let Some(png) = image_png {
                    input["video_frames"] = Value::Array(vec![Value::String(STANDARD.encode(png))]);
                }
                s.inflight.push_back(input_id);
                let mut envelope = json!({"type":"input.append","input":null});
                envelope["input"] = input;
                envelope
            }
            (State::Mini(s), ClientEvent::ToolResult { call_id, output }) => {
                self.awaiting_results.remove(&call_id);
                s.submitted_results.insert(call_id.clone());
                json!({"type":"input.tool_result","tool_call_id":call_id,"content":output})
            }
            (State::Mini(_), ClientEvent::Cancel) => {
                return Err(unsupported(
                    "MiniCPM FC has no response.cancel; close the session",
                ));
            }
            (State::Mini(_), _) => {
                return Err(unsupported(
                    "MiniCPM FC requires audio/video units and has no turn commit/response.create",
                ));
            }
            (State::Llama(_), ClientEvent::Unit { .. }) => {
                return Err(unsupported(
                    "llama.cpp LFM3 realtime does not accept video units",
                ));
            }
            (State::Llama(_), ClientEvent::Close) => unreachable!(),
        };
        Ok(Some(value))
    }

    pub(super) fn decode(
        &mut self,
        value: &Value,
        pending: &mut VecDeque<ServerEvent>,
    ) -> Result<(), Error> {
        let event_type = string(value, "type", MAX_ID)?;
        if event_type == "error" {
            return Err(remote_error(value));
        }
        if event_type == "session.closed" {
            pending.push_back(ServerEvent::Closed);
            return Ok(());
        }
        match &mut self.state {
            State::Llama(state) => {
                let calls = decode_llama(
                    state,
                    value,
                    event_type,
                    self.capabilities.output_sample_rate,
                    pending,
                )?;
                if let Some(calls) = calls {
                    self.commit_calls(calls, pending)?;
                    pending.push_back(ServerEvent::ResponseDone { cancelled: false });
                }
            }
            State::Mini(state) => {
                let calls = decode_mini(
                    state,
                    value,
                    event_type,
                    self.capabilities.output_sample_rate,
                    pending,
                )?;
                if let Some(calls) = calls {
                    self.commit_calls(calls, pending)?;
                    pending.push_back(ServerEvent::UnitCommitted);
                }
            }
        }
        Ok(())
    }

    /// Fail atomically rather than emit a partial batch when a provider repeats
    /// an ID or produces unknown/disallowed tool names. The harness must also
    /// validate schemas and approvals.
    fn commit_calls(
        &mut self,
        calls: Vec<ToolCall>,
        pending: &mut VecDeque<ServerEvent>,
    ) -> Result<(), Error> {
        if calls.len() > MAX_CALLS_PER_TURN
            || self.dispatched.len() + calls.len() > MAX_CALLS_PER_SESSION
        {
            return Err(invalid("tool call count limit exceeded"));
        }
        let mut ids = HashSet::new();
        for call in &calls {
            if !self.allowed.contains(&call.name)
                || self.dispatched.contains(&call.id)
                || !ids.insert(&call.id)
            {
                return Err(invalid("duplicate or unadvertised tool call"));
            }
        }
        for call in calls {
            self.dispatched.insert(call.id.clone());
            self.awaiting_results.insert(call.id.clone());
            pending.push_back(ServerEvent::ToolCall(call));
        }
        Ok(())
    }
}

fn start_llama_response(
    s: &mut Llama,
    cap: u32,
    choice: Option<&str>,
    results_done: bool,
    tools: &HashSet<String>,
) -> Result<Value, Error> {
    if s.response_active || !(s.input_open || s.tool_results) || !results_done || s.audio_pending {
        return Err(invalid(
            "response requires a committed turn and all outstanding tool results",
        ));
    }
    let choice = choice.unwrap_or(if tools.is_empty() { "none" } else { "auto" });
    if !matches!(choice, "auto" | "none" | "required") || (choice == "required" && tools.is_empty())
    {
        return Err(unsupported("unsupported tool choice policy"));
    }
    s.response_active = true;
    s.response_id = None;
    s.text_bytes = 0;
    s.audio_out_samples = 0;
    s.cancel_requested = false;
    s.tool_choice_none = choice == "none";
    s.tool_results = false;
    s.input_open = false;
    s.audio_samples = 0;
    s.drafts.clear();
    Ok(json!({"type":"response.create","response":{"max_output_tokens":cap,"tool_choice":choice}}))
}

fn matching_response(s: &Llama, value: &Value) -> Result<(), Error> {
    if !s.response_active || s.response_id.as_deref() != Some(id(value, "response_id")?) {
        return Err(invalid("event does not belong to active response"));
    }
    Ok(())
}

fn decode_llama(
    s: &mut Llama,
    value: &Value,
    event_type: &str,
    output_rate: Option<u32>,
    pending: &mut VecDeque<ServerEvent>,
) -> Result<Option<Vec<ToolCall>>, Error> {
    match event_type {
        "response.created" => {
            if !s.response_active || s.response_id.is_some() {
                return Err(invalid("unsolicited or duplicate response creation"));
            }
            let response = value
                .get("response")
                .ok_or(invalid("missing response object"))?;
            s.response_id = Some(id(response, "id")?.to_string());
        }
        "response.output_text.delta" | "response.output_audio.delta" => {
            matching_response(s, value)?;
            if s.cancel_requested {
                return Ok(None);
            }
            if event_type == "response.output_text.delta" {
                let text = string(value, "delta", MAX_TEXT_DELTA)?;
                s.text_bytes += text.len();
                if s.text_bytes > MAX_TEXT {
                    return Err(invalid("response text exceeds total bound"));
                }
                if !text.is_empty() {
                    pending.push_back(ServerEvent::TextDelta(text.to_string()));
                }
            } else {
                let rate =
                    output_rate.ok_or(invalid("audio emitted without audio output capability"))?;
                let bytes = audio_bytes(string(value, "delta", MAX_AUDIO_OUTPUT * 4)?, 2)?;
                s.audio_out_samples += bytes.len() / 2;
                if s.audio_out_samples > rate as usize * 120 {
                    return Err(invalid("response audio exceeds total bound"));
                }
                let pcm = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(i16::from_le_bytes)
                    .collect();
                pending.push_back(ServerEvent::AudioDelta {
                    pcm,
                    sample_rate: rate,
                });
            }
        }
        "response.output_item.added" => {
            matching_response(s, value)?;
            let item = value.get("item").ok_or(invalid("missing response item"))?;
            if item.get("type").and_then(Value::as_str) == Some("function_call") {
                if s.cancel_requested {
                    return Ok(None);
                }
                let item_id = id(item, "id")?.to_string();
                if s.drafts.len() >= MAX_CALLS_PER_TURN || s.drafts.contains_key(&item_id) {
                    return Err(invalid("too many or duplicate tool call items"));
                }
                let call_id = id(item, "call_id")?.to_string();
                let name = id(item, "name")?.to_string();
                let arguments = string(item, "arguments", MAX_TOOL_ARGS)?.to_string();
                s.drafts.insert(
                    item_id,
                    CallDraft {
                        name,
                        call_id,
                        arguments,
                        done: false,
                        item_done_status: None,
                    },
                );
            }
        }
        "response.function_call_arguments.delta" => {
            matching_response(s, value)?;
            if s.cancel_requested {
                return Ok(None);
            }
            let item = s
                .drafts
                .get_mut(id(value, "item_id")?)
                .ok_or(invalid("tool delta without item"))?;
            let delta = string(value, "delta", MAX_TOOL_ARGS)?;
            if item.done
                || item.call_id != id(value, "call_id")?
                || item.arguments.len() + delta.len() > MAX_TOOL_ARGS
            {
                return Err(invalid("stale, mismatched or oversized tool delta"));
            }
            item.arguments.push_str(delta);
        }
        "response.function_call_arguments.done" => {
            matching_response(s, value)?;
            if s.cancel_requested {
                return Ok(None);
            }
            let item = s
                .drafts
                .get_mut(id(value, "item_id")?)
                .ok_or(invalid("tool done without item"))?;
            if item.done
                || item.call_id != id(value, "call_id")?
                || item.name != id(value, "name")?
                || item.arguments != string(value, "arguments", MAX_TOOL_ARGS)?
            {
                return Err(invalid("duplicate or inconsistent tool arguments done"));
            }
            item.done = true;
            // Do not parse or dispatch yet. The upstream server emits this
            // event for cancelled responses too, possibly with invalid JSON.
        }
        "response.output_item.done" => {
            matching_response(s, value)?;
            if s.cancel_requested {
                return Ok(None);
            }
            let item = value
                .get("item")
                .ok_or(invalid("missing finished output item"))?;
            if item.get("type").and_then(Value::as_str) == Some("function_call") {
                let draft = s
                    .drafts
                    .get_mut(id(item, "id")?)
                    .ok_or(invalid("finished tool item without draft"))?;
                let status = string(item, "status", MAX_ID)?;
                if !draft.done
                    || draft.item_done_status.is_some()
                    || !matches!(status, "completed" | "cancelled")
                    || draft.call_id != id(item, "call_id")?
                    || draft.name != id(item, "name")?
                    || draft.arguments != string(item, "arguments", MAX_TOOL_ARGS)?
                {
                    return Err(invalid(
                        "finished tool item did not match its finalized arguments",
                    ));
                }
                draft.item_done_status = Some(status.to_string());
            }
        }
        "response.done" => {
            let r = value
                .get("response")
                .ok_or(invalid("missing completed response"))?;
            if !s.response_active || s.response_id.as_deref() != Some(id(r, "id")?) {
                return Err(invalid(
                    "response completion does not match active response",
                ));
            }
            let status = string(r, "status", MAX_ID)?;
            s.response_active = false;
            s.response_id = None;
            let cancelled = s.cancel_requested || status == "cancelled";
            s.cancel_requested = false;
            if let Some(n) = r.pointer("/usage/output_tokens").and_then(Value::as_u64) {
                let completion =
                    u32::try_from(n).map_err(|_| invalid("usage exceeds supported range"))?;
                pending.push_back(ServerEvent::Usage(Usage::new(0, completion)));
            }
            if cancelled {
                s.drafts.clear();
                pending.push_back(ServerEvent::ResponseDone { cancelled: true });
                return Ok(None);
            }
            if status != "completed" {
                return Err(invalid(
                    "response failed or incomplete; tool batch discarded",
                ));
            }
            let outputs = r
                .get("output")
                .and_then(Value::as_array)
                .ok_or(invalid("response lacks completed output items"))?;
            let mut calls = Vec::new();
            let mut seen_items = HashSet::new();
            for item in outputs {
                if item.get("type").and_then(Value::as_str) != Some("function_call") {
                    continue;
                }
                let item_id = id(item, "id")?;
                let draft = s
                    .drafts
                    .get(item_id)
                    .ok_or(invalid("unstreamed tool call in response.done"))?;
                if !draft.done
                    || draft
                        .item_done_status
                        .as_deref()
                        .is_some_and(|status| status != "completed")
                    || item.get("status").and_then(Value::as_str) != Some("completed")
                    || draft.call_id != id(item, "call_id")?
                    || draft.name != id(item, "name")?
                    || draft.arguments != string(item, "arguments", MAX_TOOL_ARGS)?
                    || !seen_items.insert(item_id)
                {
                    return Err(invalid("completed response tool call mismatch"));
                }
                calls.push(ToolCall {
                    id: draft.call_id.clone(),
                    name: draft.name.clone(),
                    arguments: args(&item["arguments"])?,
                });
            }
            if calls.len() != s.drafts.len() || (s.tool_choice_none && !calls.is_empty()) {
                return Err(invalid("missing or prohibited completed tool calls"));
            }
            // Preserve the output order from response.done, not HashMap order.
            s.drafts.clear();
            return Ok(Some(calls));
        }
        "conversation.item.input_audio_transcription.completed"
        | "conversation.item.input_audio_transcription.delta" => {
            // llama.cpp emits this only in a separate transcription session,
            // which we never create. Never treat spoofed input as a transcript.
            return Err(invalid(
                "unexpected transcription event in conversation session",
            ));
        }
        // Bookkeeping events cannot initiate tool execution or duplicate text.
        "conversation.item.added"
        | "conversation.item.done"
        | "input_audio_buffer.committed"
        | "input_audio_buffer.cleared"
        | "response.content_part.added"
        | "response.content_part.done"
        | "response.output_text.done"
        | "response.output_audio.done" => {}
        _ => {}
    }
    Ok(None)
}

fn check_mini_unit(s: &Mini, value: &Value) -> Result<(), Error> {
    if s.current_unit.is_none() || value.get("unit_index").and_then(Value::as_u64) != s.current_unit
    {
        return Err(invalid("event does not belong to active MiniCPM unit"));
    }
    Ok(())
}

fn steps_text(value: &Value) -> Result<String, Error> {
    let Some(steps) = value.get("steps") else {
        return Ok(String::new());
    };
    let steps = steps
        .as_array()
        .ok_or(invalid("invalid projected text steps"))?;
    let mut text = String::new();
    for step in steps {
        if step.get("kind").and_then(Value::as_str) == Some("text") {
            let next = string(step, "text", MAX_TEXT)?;
            if text.len() + next.len() > MAX_TEXT_DELTA {
                return Err(invalid("text delta exceeds bound"));
            }
            text.push_str(next);
        }
    }
    Ok(text)
}

fn decode_mini(
    s: &mut Mini,
    v: &Value,
    ty: &str,
    output_rate: Option<u32>,
    pending: &mut VecDeque<ServerEvent>,
) -> Result<Option<Vec<ToolCall>>, Error> {
    match ty {
        "response.unit.started" => {
            if s.current_unit.is_some()
                || v.get("unit_index").and_then(Value::as_u64) != Some(s.next_unit_index)
                || s.inflight.front().map(String::as_str) != Some(id(v, "input_id")?)
            {
                return Err(invalid("unsolicited or mismatched MiniCPM unit start"));
            }
            s.current_unit = Some(s.next_unit_index);
            if let Some(audio) = &mut s.cpp_audio {
                audio.start(s.next_unit_index)?;
            }
            if let Some(events) = v.get("tool_events") {
                let events = events
                    .as_array()
                    .ok_or(invalid("invalid MiniCPM tool result acknowledgments"))?;
                if events.len() > MAX_CALLS_PER_TURN {
                    return Err(invalid("too many MiniCPM tool acknowledgments"));
                }
                for event in events {
                    if event.get("type").and_then(Value::as_str) == Some("tool_result") {
                        let call_id = id(event, "tool_call_id")?;
                        if !s.submitted_results.remove(call_id) {
                            return Err(invalid(
                                "unsolicited or duplicate MiniCPM result acknowledgment",
                            ));
                        }
                        pending.push_back(ServerEvent::ToolResultConsumed {
                            call_id: call_id.to_string(),
                        });
                    }
                }
            }
            s.output_text_bytes = 0;
            s.output_samples = 0;
            s.calls.clear();
        }
        "response.spoken.delta" => {
            let unit = v
                .get("unit_index")
                .and_then(Value::as_u64)
                .ok_or(invalid("missing MiniCPM spoken unit"))?;
            let text = steps_text(v)?;
            let active = s.current_unit == Some(unit);
            let late_audio = s.cpp_audio.is_some()
                && !active
                && text.is_empty()
                && v.get("audio").is_some_and(|a| !a.is_null());
            if !active && !late_audio {
                return Err(invalid("event does not belong to active MiniCPM unit"));
            }
            if active {
                s.output_text_bytes += text.len();
                if s.output_text_bytes > MAX_TEXT {
                    return Err(invalid("MiniCPM unit text exceeds total bound"));
                }
                if !text.is_empty() {
                    if let Some(audio) = &mut s.cpp_audio {
                        audio.text(unit)?;
                    }
                    pending.push_back(ServerEvent::TextDelta(text));
                }
            }
            if let Some(audio) = v.get("audio").filter(|x| !x.is_null()) {
                let rate = parse_rate(
                    v.get("sample_rate")
                        .ok_or(invalid("missing spoken sample rate"))?,
                )?;
                if output_rate != Some(rate) {
                    return Err(invalid("unexpected MiniCPM output sample rate"));
                }
                let bytes = audio_bytes(audio.as_str().ok_or(invalid("invalid spoken audio"))?, 4)?;
                let count = bytes.len() / 4;
                let mut suppressed = false;
                if let Some(audio) = &mut s.cpp_audio {
                    suppressed = !audio.audio(unit, count)?;
                } else {
                    s.output_samples += count;
                    if s.output_samples > MAX_AUDIO_OUTPUT {
                        return Err(invalid("MiniCPM unit audio exceeds total bound"));
                    }
                }
                let mut pcm = Vec::with_capacity(count);
                for &chunk in bytes.as_chunks::<4>().0 {
                    let f = f32::from_le_bytes(chunk);
                    if !f.is_finite() {
                        return Err(invalid("nonfinite MiniCPM audio sample"));
                    }
                    pcm.push((f * 32768.0).round().clamp(-32768.0, 32767.0) as i16);
                }
                if !suppressed {
                    pending.push_back(ServerEvent::AudioDelta {
                        pcm,
                        sample_rate: rate,
                    });
                }
            }
        }
        "response.spoken.end" => {
            check_mini_unit(s, v)?;
            match v.get("reason").and_then(Value::as_str) {
                Some("listen") => {
                    // A listen transition during unfinished speech is a
                    // native interruption. Never play queued old PCM after it.
                    if let Some(audio) = &mut s.cpp_audio {
                        audio.end(true);
                    }
                    pending.push_back(ServerEvent::Listening);
                }
                Some("turn_eos") => {
                    if let Some(audio) = &mut s.cpp_audio {
                        audio.end(false);
                    }
                    pending.push_back(ServerEvent::SpeechEnded);
                }
                _ => {}
            }
        }
        "response.unit.metrics" => {
            // Timing is advisory: the native synthesizer can report an
            // intermediate work packet before its eventual final PCM.
            // It neither substitutes for voice nor invalidates late audio.
            if let Some(audio) = &s.cpp_audio
                && v["schema"] == "o5.unit.metrics.v1"
                && v["status"] == "ok"
                && let Some(index) = v["unit_index"].as_u64()
                && audio.units.iter().any(|u| u.index == index)
            {
                pending.push_back(ServerEvent::AudioUnitDrained);
            }
        }
        "response.think.delta" => {
            check_mini_unit(s, v)?;
            let text = steps_text(v)?;
            s.output_text_bytes += text.len();
            if s.output_text_bytes > MAX_TEXT {
                return Err(invalid("MiniCPM unit text exceeds total bound"));
            }
            if !text.is_empty() {
                pending.push_back(ServerEvent::ReasoningDelta(text));
            }
        }
        "response.tool_call.done" => {
            check_mini_unit(s, v)?;
            if v.get("error").is_some_and(|x| !x.is_null()) {
                return Err(invalid("MiniCPM reports invalid tool call"));
            }
            let call = v.get("call").ok_or(invalid("missing MiniCPM tool call"))?;
            let call_id = id(v, "tool_call_id")?.to_string();
            if s.tool_open.remove(&call_id).is_none() {
                return Err(invalid("MiniCPM tool completion without matching begin"));
            }
            if s.calls.len() >= MAX_CALLS_PER_TURN || s.calls.iter().any(|c| c.id == call_id) {
                return Err(invalid("duplicate or excessive MiniCPM calls in unit"));
            }
            s.calls.push(ToolCall {
                id: call_id,
                name: id(call, "name")?.to_string(),
                arguments: args(
                    call.get("arguments")
                        .ok_or(invalid("missing tool arguments"))?,
                )?,
            });
        }
        "response.unit.committed" => {
            check_mini_unit(s, v)?;
            s.current_unit = None;
            s.next_unit_index = s
                .next_unit_index
                .checked_add(1)
                .ok_or(invalid("unit index exhausted"))?;
            s.inflight.pop_front();
            return Ok(Some(std::mem::take(&mut s.calls)));
        }
        "response.tool_call.begin" => {
            check_mini_unit(s, v)?;
            let call_id = id(v, "tool_call_id")?.to_string();
            if let Some(audio) = &mut s.cpp_audio {
                // Don't close an ongoing utterance: later spoken slots can
                // carry the PCM for these text tokens.
                audio.tool_handoff = audio.open_phrase.is_some();
            }
            if s.tool_open.len() >= MAX_CALLS_PER_TURN || s.tool_open.insert(call_id, 0).is_some() {
                return Err(invalid("duplicate or excessive MiniCPM tool spans"));
            }
        }
        "response.tool_call.delta" => {
            check_mini_unit(s, v)?;
            let count = s
                .tool_open
                .get_mut(id(v, "tool_call_id")?)
                .ok_or(invalid("MiniCPM tool delta without matching begin"))?;
            *count = count.saturating_add(steps_text(v)?.len());
            if *count > MAX_TOOL_ARGS {
                return Err(invalid("MiniCPM tool span exceeds bound"));
            }
        }
        "response.warning" => {
            // The official FC runtime can report an aborted non-spoken span
            // and then still emit unit.committed. Do not release pending calls.
            check_mini_unit(s, v)?;
            return Err(invalid(
                "MiniCPM unit reported a warning; pending calls discarded",
            ));
        }
        "response.think.begin" | "response.think.end" | "response.non_spoken.end" => {
            check_mini_unit(s, v)?
        }
        // Non-FC means the server has downgraded a required capability.
        "response.output.delta" | "response.listen" | "response.done" | "session.created" => {
            return Err(invalid("MiniCPM server downgraded FC mode"));
        }
        _ => {}
    }
    Ok(None)
}
