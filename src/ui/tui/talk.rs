//! Native realtime turn controller for the conversation view. The core owns
//! model protocol, session and authorization; this frontend owns device
//! consent, bounded queues, playback, and the same App/turn lifecycle.

use super::*;
use crate::agent::omni::{OmniAudioInput, OmniInput, OmniOutput, availability, spawn_omni_turn};
use crate::media::audio::{AUDIO_FEATURE_ENABLED, AudioError, Capture, PcmFrame, Playback};
use crate::media::live_vision::{Source, Stream};
use crate::media::realtime_files::{load_video_units, load_wav_pcm16};
use crate::ui::widgets::TalkAction;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SetupIntent {
    Settings,
    Voice,
    Vision,
}

const INPUT_CAPACITY: usize = 32;
// Bounded local jitter reserve for MiniCPM's one-second PCM units. The
// ninth retained item closes the microphone and drains rather than aborting.
// AV images are expensive; don't spool them beyond the existing wire inbox.
const AUDIO_JITTER_UNITS: usize = 8;
const OUTPUT_CAPACITY: usize = 16;
const MAX_CAPTURE_PER_POLL: usize = 12;
const MAX_BUFFER_SECONDS: usize = 4;
pub(super) const MEDIA_POLL: Duration = Duration::from_millis(20);

#[derive(Default)]
struct AvBuffer {
    pcm: Vec<i16>,
    batch_audio: bool,
    frozen: Option<Vec<u8>>,
}

impl AvBuffer {
    fn push(
        &mut self,
        samples: Vec<i16>,
        stream: Option<&Stream>,
    ) -> Result<Option<OmniAudioInput>, String> {
        if !self.batch_audio && stream.is_none() && self.frozen.is_none() {
            return Ok(Some(OmniAudioInput::Frame(samples)));
        }
        self.pcm.extend(samples);
        if self.pcm.len() < 16_000 {
            return Ok(None);
        }
        let image_png = match stream {
            Some(s) => Some(s.snapshot()?),
            None => self.frozen.clone(),
        };
        let pcm = self.pcm.drain(..16_000).collect();
        Ok(Some(OmniAudioInput::Unit { pcm, image_png }))
    }
}

pub(super) struct PreparedFile {
    frames: Vec<OmniAudioInput>,
    display_name: String,
    video: bool,
}

fn selected_file_path(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let raw = raw.trim();
    let raw = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(raw);
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return dirs::home_dir().map(|home| home.join(rest));
    }
    let path = PathBuf::from(raw);
    Some(if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    })
}

// Result channels are already scoped to this App. A generation makes a late
// device-open completion inert after a cancellation, model change or exit.
#[derive(Default)]
pub(super) struct TalkMedia {
    source: Option<Source>,
    vision: Option<Stream>,
    av: AvBuffer,
    limit: Option<u32>,
    samples: usize,
    capture: Option<Capture>,
    input: Option<mpsc::Sender<OmniAudioInput>>,
    pub(super) output: Option<mpsc::Receiver<OmniOutput>>,
    capture_backlog: VecDeque<OmniAudioInput>,
    draining_pressure: bool,
    mic_generation: u64,
    mic_hotkey_at: Option<Instant>,
    recording_started: Option<Instant>,
    mic_connecting: bool,
    mic_opening: bool,
    mic_finishing: bool,
    file_loading: bool,
    file_cancel: Option<tokio_util::sync::CancellationToken>,
    file_waiting: Option<PreparedFile>,
    file_sending: bool,
    playback: Option<Playback>,
    playback_generation: u64,
    playback_cancel: Option<tokio_util::sync::CancellationToken>,
    playback_opening: Option<u32>,
    pending: VecDeque<PcmFrame>,
    pending_samples: usize,
    playback_muted: bool,
    playback_active: bool,
    playback_speaking: bool,
    output_open: bool,
    error: Option<String>,
    capture_failed: bool,
}

impl TalkMedia {
    pub(super) fn vision_label(&self) -> Option<&'static str> {
        self.source.filter(|_| self.recording()).map(Source::label)
    }
    fn stop_input(&mut self) {
        self.source = None;
        self.vision = None;
        self.av = AvBuffer::default();
        self.limit = None;
        self.samples = 0;
        self.mic_generation = self.mic_generation.wrapping_add(1);
        self.recording_started = None;
        self.mic_connecting = false;
        self.mic_opening = false;
        self.mic_finishing = false;
        self.file_loading = false;
        if let Some(cancel) = self.file_cancel.take() {
            cancel.cancel();
        }
        self.file_waiting = None;
        self.file_sending = false;
        self.capture.take();
        self.input = None;
        self.capture_backlog.clear();
        self.draining_pressure = false;
    }

    fn mute_output(&mut self) {
        self.playback_generation = self.playback_generation.wrapping_add(1);
        if let Some(cancel) = self.playback_cancel.take() {
            cancel.cancel();
        }
        self.playback_opening = None;
        self.playback.take();
        self.pending.clear();
        self.pending_samples = 0;
        self.playback_muted = true;
        self.playback_active = false;
        self.playback_speaking = false;
    }

    fn reset_output(&mut self) {
        self.mute_output();
        self.output.take();
        self.output_open = false;
        self.playback_muted = false;
    }

    fn reset(&mut self) {
        self.stop_input();
        self.reset_output();
        self.error = None;
        self.capture_failed = false;
    }

    pub(super) fn capture_failure_notice(&self) -> Option<&str> {
        self.error.as_deref().filter(|_| self.capture_failed)
    }

    pub(super) fn recording(&self) -> bool {
        self.capture.is_some()
    }

    pub(super) fn is_output_open(&self) -> bool {
        self.output_open
    }

    /// Backpressure through the bounded core output channel, not a silent
    /// dropout. Allow up to two seconds pending; the next bounded packet can
    /// fill the remaining two seconds of the hard cap.
    pub(super) fn can_read_output(&self) -> bool {
        if self.playback_muted {
            return true;
        }
        let rate = self
            .pending
            .front()
            .map(|frame| frame.sample_rate)
            .or(self.playback_opening)
            .unwrap_or(24_000);
        self.pending_samples < rate as usize * (MAX_BUFFER_SECONDS / 2) && self.pending.len() < 64
    }

    pub(super) fn needs_poll(&self) -> bool {
        self.capture.is_some() || self.playback.is_some()
    }

    /// A backend may finish before its last PCM frame has been played.
    pub(super) fn busy_for_switch(&self) -> bool {
        self.active() || self.is_output_open()
    }

    pub(super) fn active(&self) -> bool {
        self.capture.is_some()
            || self.mic_connecting
            || self.mic_opening
            || self.mic_finishing
            || self.file_loading
            || self.file_waiting.is_some()
            || self.file_sending
            || self.playback.is_some()
            || self.playback_opening.is_some()
    }
}

impl App {
    pub(super) fn talk_compact(&self) -> bool {
        self.talk.enabled
            && self.overlay.pending_ask.is_none()
            && self.overlay.hunk_edit.is_none()
            && self.overlay.pending_mode_confirm.is_none()
            && self.overlay.modal.is_none()
    }

    /// Keep the conversation visible behind local controls, including during
    /// playback. The underlying controls stay inert. Mic tickets and hotkeys
    /// still require talk_compact() and the normal modal/permission gates.
    pub(super) fn talk_setup_background(&self) -> bool {
        self.talk.enabled
            && self.overlay.pending_ask.is_none()
            && self.overlay.pending_mode_confirm.is_none()
            && self.overlay.hunk_edit.is_none()
            && self.transcript_search.is_none()
            && !self.queue.is_editing()
            && matches!(&self.overlay.modal, Some(ModalData::Picker(p)) if p.command=="talk-actions" || (!self.turn.turn_active && !self.talk_media.active() && matches!(p.command.as_str(),"talk-setup"|"talk-vision")))
    }

    pub(super) fn command_talk(&mut self) {
        if self.talk.enabled {
            self.leave_talk();
        } else {
            self.cancel_transcript_search();
            if !self.turn.omni_turn {
                self.talk.restore_from(self.transcript.talk_blocks());
            }
            self.talk.enabled = true;
            if let Some(origin) = self
                .core()
                .and_then(|core| crate::agent::omni::remote_recipient(core))
            {
                self.set_notice(
                    format!("mic off · selected media goes to {origin} and may be retained there"),
                    Role::Warning,
                );
            } else {
                self.notice = None;
            }
        }
        self.repaint = true;
    }

    /// A quick, local protocol selector. Its opening is not a model switch,
    /// a permission grant or a media action. All other settings remain in
    /// the existing registry (including explicit remote endpoint consent).
    pub(super) fn talk_setup_available(&self) -> bool {
        self.core().is_some()
            && !self.turn.turn_active
            && self.jobs.switching.is_none()
            && !self.talk_media.active()
            && self.overlay.pending_ask.is_none()
            && self.overlay.pending_mode_confirm.is_none()
            && self.overlay.hunk_edit.is_none()
            && self.overlay.modal.is_none()
    }

    fn omni_disabled(&self) -> bool {
        matches!(
            self.config.omni.protocol,
            crate::config::OmniProtocol::Disabled
        )
    }

    pub(super) fn command_talk_setup(&mut self) {
        self.open_omni_setup(SetupIntent::Settings);
    }

    fn open_omni_setup(&mut self, intent: SetupIntent) {
        if !self.talk_setup_available() {
            self.set_notice(
                "Finish or cancel the current work before Omni setup.",
                Role::Warning,
            );
            return;
        }
        if !self.talk.enabled {
            self.command_talk();
        }
        let Some(core) = self.core() else {
            return;
        };
        let endpoint = crate::agent::omni::effective_endpoint(core);
        // Never echo embedded credentials or arbitrary input from an invalid
        // endpoint. An origin is enough to identify the receiving server;
        // endpoint paths are configured separately in the settings registry.
        let destination = url::Url::parse(endpoint)
            .ok()
            .filter(|url| {
                matches!(url.scheme(), "http" | "https" | "ws" | "wss")
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
            .map_or_else(
                || "invalid endpoint".into(),
                |url| url.origin().ascii_serialization(),
            );
        let inherited = core.config.omni.endpoint.trim().is_empty();
        let purpose = match intent {
            SetupIntent::Settings => "Omni setup",
            SetupIntent::Voice => "Set up voice",
            SetupIntent::Vision => "Set up vision",
        };
        let title = format!("{purpose} · {destination}");
        let setting = crate::settings::find("omni.protocol").expect("Omni protocol setting");
        let current = crate::settings::display(
            setting,
            crate::settings::current(&self.config, setting).as_ref(),
        );
        let items = [
            ("disabled", "Off · no native media"),
            ("llama_cpp", "llama.cpp realtime (e.g. LFM Omni) · audio/text · turn-based"),
            ("mini_cpm", "MiniCPM Python FC · audio/video · speech needs a reference WAV"),
            ("mini_cpm_cpp", "MiniCPM C++ FC · audio/video in, native speech out · backend voice; no reference WAV"),
        ]
        .into_iter()
        .filter(|(choice,_)| match intent {
            SetupIntent::Settings => true,
            SetupIntent::Vision => matches!(*choice, "mini_cpm" | "mini_cpm_cpp"),
            SetupIntent::Voice => *choice != "disabled",
        })
        .map(|(choice, description)| PickItem::run("talk setup", choice, description))
        .collect();
        let subtitle = format!(
            "{} · /settings omni for endpoint, audio and TLS",
            if inherited {
                "uses model endpoint"
            } else {
                "dedicated Omni endpoint"
            }
        );
        let subtitle = if intent == SetupIntent::Settings {
            subtitle
        } else {
            "Enter saves the server type · devices stay off · Esc skip".into()
        };
        self.open_picker(
            PickerModal::new("talk-setup", title, items, current)
                .with_subtitle(subtitle)
                .with_keys("Esc cancel · Enter save · /settings omni"),
            "no Omni protocols",
        );
        self.repaint = true;
    }

    /// Explicit selection, using the same validation and persistence as
    /// /settings. Do not change the selected destination, speech reference,
    /// output mode, permissions or microphone state as a side effect.
    pub(super) async fn command_talk_protocol(&mut self, protocol: &str) {
        if !self.talk_setup_available() {
            self.set_notice(
                "Finish or cancel the current work before Omni setup.",
                Role::Warning,
            );
            return;
        }
        let setting = crate::settings::find("omni.protocol").expect("Omni protocol setting");
        if !crate::settings::choices(setting, &self.config)
            .iter()
            .any(|choice| choice == protocol)
        {
            self.set_notice("Choose a backend with /talk setup.", Role::Warning);
            return;
        }
        if !self.talk.enabled {
            self.command_talk();
        }
        self.settings_set(setting, protocol).await;
        // Show what the new configuration actually permits, not a claim
        // that the selected model or server supports native media.
        self.repaint = true;
    }

    fn media_start_notice(&mut self, origin: Option<String>, status: &str) {
        if let Some(origin) = origin {
            // Leading position keeps the actual destination visible even in
            // narrow layouts. This is disclosure, not a second approval.
            self.set_notice(
                format!("To {origin} · {status} · server may retain media"),
                Role::Warning,
            );
        } else {
            self.set_notice(status, Role::Muted);
        }
    }

    pub(super) fn command_talk_media(&mut self, args: &str) {
        let Some((mode, path)) = args.split_once(char::is_whitespace) else {
            self.set_notice(
                "usage: /talk audio <wav> · /talk video <file> · /talk inspect <file> -- <question>",
                Role::Warning,
            );
            return;
        };
        if !matches!(mode, "audio" | "video" | "inspect") {
            self.set_notice(
                "usage: /talk audio <wav> · /talk video <file> · /talk inspect <file> -- <question>",
                Role::Warning,
            );
            return;
        }
        if self.turn.turn_active || self.jobs.switching.is_some() || self.talk_media.file_loading {
            self.set_notice(
                "finish or cancel the current turn/file first",
                Role::Warning,
            );
            return;
        }
        let Some(core) = self.core() else {
            return;
        };
        if let Err(error) = availability(core) {
            self.set_notice(error, Role::Warning);
            return;
        }
        if !core.logged_in() {
            self.set_notice("no model selected; open /login setup", Role::Warning);
            return;
        }
        if core
            .config
            .hooks
            .hooks_for(crate::config::HookEvent::UserPrompt)
            .next()
            .is_some()
        {
            self.set_notice(
                "media input cannot be inspected by configured user_prompt hooks; use text",
                Role::Warning,
            );
            return;
        }
        if mode == "inspect" {
            if core.config.omni.protocol != crate::config::OmniProtocol::LlamaCpp {
                self.set_notice(
                    "static file inspection requires the llama_cpp provider",
                    Role::Warning,
                );
                return;
            }
            let (raw, question) = path.split_once(" -- ").unwrap_or((
                path,
                "Describe the selected media accurately and concisely.",
            ));
            if raw.contains("://") || question.trim().is_empty() || question.len() > 8192 {
                self.set_notice(
                    "select one local WAV/MP4/WebM and a short question",
                    Role::Warning,
                );
                return;
            }
            let Some(path) = selected_file_path(raw, &self.cwd_path()) else {
                self.set_notice("invalid local file", Role::Warning);
                return;
            };
            let recipient = crate::agent::omni::remote_recipient(core);
            self.talk.restore_from(self.transcript.talk_blocks());
            self.talk.enabled = true;
            self.repaint = true;
            if let Some(origin) = recipient {
                self.set_notice(
                    format!(
                        "preparing one file for {origin}; this server may retain it · Esc cancel"
                    ),
                    Role::Warning,
                );
            }
            self.start_omni_turn(
                OmniInput::InspectFile {
                    path,
                    question: question.to_owned(),
                },
                format!("[File inspection] {question}"),
            );
            return;
        }
        let video = mode == "video";
        if video && !core.config.omni.protocol.is_mini_fc() {
            self.set_notice(
                "selected video needs the MiniCPM FC realtime provider; use @image in chat for text/vision",
                Role::Warning,
            );
            return;
        }
        let recipient = crate::agent::omni::remote_recipient(core);
        let max_seconds = core.config.omni.max_audio_seconds;
        let Some(path) = selected_file_path(path, &self.cwd_path()) else {
            self.set_notice("invalid local media path", Role::Warning);
            return;
        };
        self.talk.restore_from(self.transcript.talk_blocks());
        self.talk.enabled = true;
        self.repaint = true;
        self.talk_media.reset();
        self.talk_media.file_loading = true;
        let generation = self.talk_media.mic_generation;
        let bg = self.jobs.bg_tx.clone();
        let cancel = tokio_util::sync::CancellationToken::new();
        self.talk_media.file_cancel = Some(cancel.clone());
        self.media_start_notice(
            recipient,
            "loading selected media file · microphone off · Esc cancel",
        );
        tokio::spawn(async move {
            let display_name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let result = if video {
                load_video_units(&path, max_seconds, &cancel)
                    .await
                    .map(|units| PreparedFile {
                        frames: units
                            .into_iter()
                            .map(|unit| OmniAudioInput::Unit {
                                pcm: unit.pcm,
                                image_png: Some(unit.image_png),
                            })
                            .collect(),
                        display_name,
                        video,
                    })
                    .map_err(|err| format!("video file: {err}"))
            } else {
                tokio::task::spawn_blocking(move || {
                    if cancel.is_cancelled() {
                        return Err("media file preparation cancelled".into());
                    }
                    let audio = load_wav_pcm16(&path, max_seconds)
                        .map_err(|err| format!("audio file: {err}"))?;
                    if cancel.is_cancelled() {
                        return Err("media file preparation cancelled".into());
                    }
                    Ok(PreparedFile {
                        frames: audio
                            .frames
                            .into_iter()
                            .map(|frame| OmniAudioInput::Frame(frame.samples))
                            .collect(),
                        display_name,
                        video,
                    })
                })
                .await
                .map_err(|err| format!("media file worker: {err}"))
                .and_then(|result| result)
            };
            let _ = bg.send(BgEvent::OmniFileLoaded { generation, result });
        });
    }

    pub(super) fn talk_file_loaded(
        &mut self,
        generation: u64,
        result: Result<PreparedFile, String>,
    ) {
        if generation != self.talk_media.mic_generation
            || !self.talk_media.file_loading
            || !self.talk.enabled
            || self.turn.turn_active
            || self.jobs.switching.is_some()
        {
            return;
        }
        self.talk_media.file_loading = false;
        self.talk_media.file_cancel.take();
        match result {
            Ok(prepared) => {
                let (tx, rx) = mpsc::channel(INPUT_CAPACITY);
                let kind = if prepared.video { "video" } else { "audio" };
                let name = format!(
                    "Selected {kind} file: {}",
                    clip_end(&prepared.display_name, 120)
                );
                let input = if prepared.video {
                    OmniInput::Video {
                        input: rx,
                        units: prepared.frames.len(),
                    }
                } else {
                    let samples = prepared
                        .frames
                        .iter()
                        .map(|frame| match frame {
                            OmniAudioInput::Frame(pcm) => pcm.len(),
                            _ => 0,
                        })
                        .sum();
                    OmniInput::AudioFile { input: rx, samples }
                };
                if self.start_omni_turn(input, name) {
                    self.talk_media.input = Some(tx);
                    self.talk_media.file_waiting = Some(prepared);
                }
            }
            Err(error) => self.talk_error(error),
        }
    }

    fn ready_for_file(&mut self, prepared: PreparedFile) {
        let Some(tx) = self.talk_media.input.take() else {
            self.fail_capture("media input closed before file transfer".into());
            return;
        };
        self.talk_media.file_sending = true;
        let generation = self.talk_media.mic_generation;
        let bg = self.jobs.bg_tx.clone();
        let cancel = self.turn.turn_cancel.clone();
        let max_seconds = self.core().map_or(120, |c| c.config.omni.max_audio_seconds);
        tokio::spawn(async move {
            let result = tokio::select! {
                _ = cancel.cancelled() => Err("media file transfer cancelled".into()),
                sent = tokio::time::timeout(Duration::from_secs(u64::from(max_seconds) + 20), async move {
                    for frame in prepared.frames {
                        tx.send(frame).await.map_err(|_| "media input closed during file transfer".to_string())?;
                    }
                    tx.send(if prepared.video { OmniAudioInput::CommitFile } else { OmniAudioInput::Commit })
                        .await.map_err(|_| "media input closed before commit".to_string())
                }) => sent.unwrap_or_else(|_| Err("media transfer stalled".into())),
            };
            let _ = bg.send(BgEvent::OmniCommitSent { generation, result });
        });
    }

    pub(super) fn leave_talk(&mut self) {
        self.talk.invalidate_buttons();
        if self.guarded_talk_picker().is_some() {
            self.overlay.modal = None;
        }
        if !self.talk.enabled {
            return;
        }
        // Leaving the view cannot keep recording. Only a finish gesture
        // commits a push-to-talk recording; don't send an unfinished voice
        // request just because the user wanted to look at the transcript.
        if self.talk_media.capture.is_some()
            || self.talk_media.mic_connecting
            || self.talk_media.mic_opening
        {
            self.cancel_turn();
            self.set_notice("voice recording stopped; turn cancelled", Role::Warning);
        } else if self.talk_media.file_loading {
            self.talk_media.stop_input();
            self.set_notice("selected media preparation cancelled", Role::Muted);
        } else if !self.talk_media.mic_finishing
            && !self.talk_media.file_sending
            && self.talk_media.file_waiting.is_none()
        {
            self.talk_media.stop_input();
        }
        // An already started selected-file turn is an explicit send. It can
        // keep connecting/sending in the ordinary chat view without starting
        // a microphone or speaker there.
        self.talk_media.mute_output();
        self.talk.enabled = false;
        self.repaint = true;
    }

    pub(super) fn text_via_chat(&self) -> bool {
        self.omni_disabled() || self.config.omni.protocol.is_mini_fc()
    }

    pub(super) fn guarded_talk_picker(&self) -> Option<&PickerModal> {
        match &self.overlay.modal {
            Some(ModalData::Picker(view)) if view.consent_epoch().is_some() => Some(view),
            _ => None,
        }
    }

    /// Classic's previous successfully painted consent, if any. A timer
    /// repaint of that exact decision is not a new authorization surface.
    pub(super) fn visible_talk_picker_epoch(&self) -> Option<u64> {
        self.guarded_talk_picker()
            .filter(|view| view.consent_visible())
            .and_then(PickerModal::consent_epoch)
    }

    pub(super) fn reject_unseen_talk_picker_typeahead(&self, visible_before: Option<u64>) {
        if let Some(view) = self.guarded_talk_picker()
            && view.consent_epoch() != visible_before
        {
            // A key queued during the FIRST paint of this decision was not
            // necessarily entered with the selection visible. Require a
            // later, clean paint. Do not revoke an identical decision already
            // shown before a routine timer redraw. The renderer still denies
            // clipped/hidden choices, and selection/resize get their own epoch.
            view.mark_consent_visible(false);
        }
    }

    pub(super) fn revoke_talk_picker(&mut self) {
        if let Some(ModalData::Picker(view)) = &mut self.overlay.modal {
            view.revoke_consent();
        }
    }

    pub(super) fn close_talk_actions(&mut self) {
        if matches!(&self.overlay.modal,Some(ModalData::Picker(p)) if p.command=="talk-actions") {
            self.overlay.modal = None;
        }
    }

    pub(super) fn open_talk_actions(&mut self) {
        use TalkAction::*;
        let mut items = Vec::new();
        let mut add = |action, label: &str, description: &str| {
            items.push(PickItem {
                label: label.into(),
                description: description.into(),
                action: PickAction::Talk(action),
            })
        };
        let origin = |endpoint: &str| {
            url::Url::parse(endpoint)
                .map(|u| u.origin().ascii_serialization())
                .unwrap_or_else(|_| "unconfigured destination".into())
        };
        let chat_origin = self.core().map_or_else(
            || "unconfigured destination".into(),
            |core| origin(core.model.provider.endpoint()),
        );
        let media_origin = self.core().map_or_else(
            || "unconfigured destination".into(),
            |core| origin(crate::agent::omni::effective_endpoint(core)),
        );
        let media = &self.talk_media;
        if media.recording() {
            add(
                Finish,
                "End live input",
                if media.vision.is_some() {
                    "Stop sharing and freeze the last frame"
                } else {
                    "Send the final audio"
                },
            );
        }
        if !media.playback_muted
            && (media.playback.is_some()
                || media.playback_opening.is_some()
                || (media.output_open && self.config.omni.output_audio))
        {
            add(Mute, "Mute reply", "Keep captions and tools running");
        }
        if self.talk.is_voice_input() || (!self.omni_disabled() && self.config.omni.output_audio) {
            if self.config.ui.voice_captions {
                add(
                    HideCaptions,
                    "Hide speech captions",
                    "Keep voice, tools and chat history",
                );
            } else {
                add(
                    ShowCaptions,
                    "Show speech captions",
                    "Keep voice and tools; display model words",
                );
            }
        }
        if self.talk_setup_available() {
            if !self.input.is_empty() && !self.input.text().trim_start().starts_with('/') {
                add(Send, "Send via chat", &format!("Text to {chat_origin}"));
            }
            if self.omni_disabled() {
                add(
                    Voice,
                    "Set up voice",
                    "Choose your server · microphone stays off",
                );
            } else if AUDIO_FEATURE_ENABLED {
                add(
                    Voice,
                    "Start microphone",
                    &format!("Microphone to {media_origin}"),
                );
            }
            add(
                Vision,
                "Vision",
                "Choose a source to share with the microphone",
            );
            add(Settings, "Omni settings", "Change the realtime protocol");
        }
        if self.turn.turn_active || media.active() {
            add(
                Stop,
                "Cancel turn",
                "Stop capture, playback and current work",
            );
        }
        add(
            Chat,
            "Return to chat",
            if media.recording() || media.mic_opening || media.mic_connecting {
                "Cancels live capture and the turn"
            } else {
                "Show the full transcript"
            },
        );
        let subtitle = self
            .core()
            .and_then(|c| crate::agent::omni::remote_recipient(c))
            .map_or_else(
                || "Choose an action · Esc back".to_owned(),
                |origin| format!("Live media to {origin} · server may retain it"),
            );
        self.open_picker(
            PickerModal::new("talk-actions", "Conversation", items, "")
                .with_subtitle(subtitle)
                .with_keys("↑↓ choose · Enter confirm · Esc back"),
            "No actions",
        );
    }

    pub(super) fn apply_talk_action(&mut self, action: TalkAction) {
        use TalkAction::*;
        if !self.talk_compact() {
            return;
        }
        // Never interpret an expired Finish as Start, or the reverse.
        match action {
            SetupVoice if !self.omni_disabled() && !AUDIO_FEATURE_ENABLED => self.set_notice(
                "Microphone unavailable · build with --features omni-audio",
                Role::Warning,
            ),
            SetupVoice => self.open_omni_setup(SetupIntent::Voice),
            Voice if self.talk_setup_available() => self.toggle_microphone(),
            Finish if self.talk_media.recording() => self.commit_capture(),
            Mute => self.silence_reply(),
            ShowCaptions | HideCaptions => {
                let show = action == ShowCaptions;
                match self.persist_ui_setting("voice_captions", toml::Value::Boolean(show)) {
                    Ok(_) => {
                        self.config.ui.voice_captions = show;
                        self.repaint = true;
                        self.set_notice(
                            if show {
                                "Speech captions on"
                            } else {
                                "Speech captions off"
                            },
                            Role::Muted,
                        );
                    }
                    Err(error) => self.set_notice(
                        format!("Captions unchanged; not saved: {error}"),
                        Role::Warning,
                    ),
                }
            }
            Stop if self.turn.turn_active => self.cancel_turn(),
            Stop if self.talk_media.active() => self.cancel_talk_media(),
            Send => self.send_chat_draft(),
            Vision => self.command_vision(),
            Settings => self.command_talk_setup(),
            Chat => self.leave_talk(),
            _ => self.set_notice("Conversation changed · reopen actions", Role::Muted),
        }
    }

    pub(super) fn talk_hotkey(&mut self, key: &KeyEvent) -> bool {
        if !self.talk.enabled {
            return false;
        }
        if key.modifiers.is_empty()
            && ((key.code == KeyCode::Enter && self.input.is_empty())
                || (key.code == KeyCode::Tab && self.current_completion().is_none()))
        {
            if key.kind == KeyEventKind::Press {
                self.open_talk_actions();
            }
            return true;
        }
        if alt_char(key, 'c') {
            self.leave_talk();
            return true;
        }
        if alt_char(key, 's') {
            if key.kind == KeyEventKind::Press {
                self.command_talk_setup();
            }
            return true;
        }
        if alt_char(key, 'm') {
            // A held key can emit repeats; never alternate mic on/off from
            // autorepeat (including a terminal that supports key release).
            if key.kind == KeyEventKind::Press {
                let now = Instant::now();
                let fresh = self
                    .talk_media
                    .mic_hotkey_at
                    .is_none_or(|last| now.duration_since(last) >= Duration::from_millis(300));
                self.talk_media.mic_hotkey_at = Some(now);
                if fresh {
                    self.toggle_microphone();
                }
            }
            return true;
        }
        if alt_char(key, 'v') {
            if key.kind == KeyEventKind::Press {
                self.command_vision();
            }
            return true;
        }
        if alt_char(key, 'b') {
            if key.kind == KeyEventKind::Press {
                self.silence_reply();
            }
            return true;
        }
        if alt_char(key, 'g') {
            if key.kind == KeyEventKind::Press {
                self.send_chat_draft();
            }
            return true;
        }
        if key.code == KeyCode::Esc
            && !self.turn.turn_active
            && (self.talk_media.active() || self.talk_media.output_open)
        {
            self.cancel_talk_media();
            return true;
        }
        // Search/details need an actual transcript, not invisible key actions.
        if alt_char(key, '/') {
            self.leave_talk();
            return false;
        }
        false
    }

    pub(super) fn silence_reply(&mut self) {
        if self.talk_media.output_open
            || self.talk_media.playback.is_some()
            || self.talk_media.playback_opening.is_some()
        {
            self.talk_media.mute_output();
            self.talk.speaker.clear();
            self.set_notice(
                "Speaker muted for this turn · captions and tools continue",
                Role::Muted,
            );
        } else {
            self.set_notice("No realtime reply to mute", Role::Muted);
        }
    }

    fn send_chat_draft(&mut self) {
        if self.turn.turn_active
            || self.jobs.switching.is_some()
            || self.talk_media.active()
            || self.core().is_none_or(|c| !c.logged_in())
        {
            self.set_notice(
                "Chat unavailable · finish current work and check login · draft kept",
                Role::Warning,
            );
        } else if self.input.has_broken_paste()
            || self.input.expanded_text().trim_start().starts_with('/')
        {
            self.set_notice("Use Enter for commands or to repair a paste", Role::Warning);
        } else if let Some(text) = self.input.submit(true) {
            self.start_text_turn(text);
        } else {
            self.set_notice("Type a draft first · Enter sends to chat", Role::Muted);
        }
    }

    pub(super) fn command_vision(&mut self) {
        if !self.talk_setup_available() {
            self.set_notice("Finish current work before sharing", Role::Warning);
            return;
        }
        if !self.talk.enabled {
            self.command_talk();
        }
        let Some(core) = self.core() else { return };
        if !core.config.omni.protocol.is_mini_fc() {
            self.open_omni_setup(SetupIntent::Vision);
            return;
        }
        let origin = url::Url::parse(crate::agent::omni::effective_endpoint(core))
            .map(|u| u.origin().ascii_serialization())
            .unwrap_or_default();
        let items = [Source::Screen, Source::Camera]
            .into_iter()
            .filter(|source| *source == Source::Screen || cfg!(target_os = "linux"))
            .map(|source| PickItem {
                label: source.label().into(),
                description: source
                    .availability()
                    .err()
                    .unwrap_or_else(|| "With microphone".into()),
                action: PickAction::Share(source),
            })
            .collect();
        self.open_picker(
            PickerModal::new(
                "talk-vision",
                format!("Share with {origin} + microphone"),
                items,
                String::new(),
            )
            .with_subtitle("Server may retain media · Finish freezes the last frame")
            .with_keys("Enter share + mic · Esc cancel"),
            "No vision sources",
        );
    }

    pub(super) fn start_vision(&mut self, source: Source) {
        if !self.talk_setup_available()
            || !self.talk.enabled
            || !self.config.omni.protocol.is_mini_fc()
        {
            self.set_notice("Open /talk vision with idle MiniCPM FC", Role::Warning);
            return;
        }
        if let Err(error) = source.command() {
            self.set_notice(error, Role::Warning);
            return;
        }
        self.start_microphone(Some(source));
    }

    fn toggle_microphone(&mut self) {
        if self.talk_media.mic_connecting || self.talk_media.mic_opening {
            self.cancel_turn();
            self.set_notice("mic start cancelled", Role::Muted);
            return;
        }
        if self.talk_media.capture.is_some() {
            self.commit_capture();
            return;
        }
        if self.omni_disabled() && self.talk_setup_available() {
            self.open_omni_setup(SetupIntent::Voice);
            return;
        }
        self.start_microphone(None);
    }

    fn start_microphone(&mut self, source: Option<Source>) {
        if self.talk_media.mic_finishing || self.talk_media.file_loading {
            self.set_notice(
                "media preparation or commit is still in progress",
                Role::Muted,
            );
            return;
        }
        if self.turn.turn_active || self.jobs.switching.is_some() {
            self.set_notice(
                "finish or interrupt the current turn before recording",
                Role::Warning,
            );
            return;
        }
        let Some(core) = self.core() else {
            return;
        };
        if let Err(error) = availability(core) {
            self.set_notice(error, Role::Warning);
            return;
        }
        if !core.logged_in() {
            self.set_notice("no model selected; open /login setup", Role::Warning);
            return;
        }
        if core
            .config
            .hooks
            .hooks_for(crate::config::HookEvent::UserPrompt)
            .next()
            .is_some()
        {
            self.set_notice(
                "voice input cannot be inspected by configured user_prompt hooks; use text",
                Role::Warning,
            );
            return;
        }
        if !AUDIO_FEATURE_ENABLED {
            self.set_notice(
                "microphone unavailable: build with --features omni-audio",
                Role::Warning,
            );
            return;
        }
        let recipient = crate::agent::omni::remote_recipient(core);
        let mini_fc = core.config.omni.protocol.is_mini_fc();
        // Prepare the authenticated native stream and context first. The
        // microphone remains physically closed until ReadyForAudio, so setup
        // latency cannot overrun a small capture/transport buffer.
        self.talk_media.reset();
        self.talk_media.av.batch_audio = mini_fc;
        let (tx, rx) = mpsc::channel(if source.is_some() {
            2
        } else if mini_fc {
            8
        } else {
            INPUT_CAPACITY
        });
        let (input, label) = if let Some(source) = source {
            (
                OmniInput::LiveVision(rx),
                format!("[Live {} + microphone]", source.label()),
            )
        } else {
            (
                OmniInput::Audio(rx),
                crate::agent::omni::VOICE_INPUT_LABEL.into(),
            )
        };
        if self.start_omni_turn(input, label) {
            self.talk_media.source = source;
            self.talk_media.mic_connecting = true;
            self.talk_media.input = Some(tx);
            self.media_start_notice(recipient, "connecting · microphone still off · Esc cancel");
        }
    }

    fn ready_for_audio(&mut self) {
        if self.turn.omni_turn
            && self.turn.turn_active
            && !self.turn.cancelling
            && let Some(prepared) = self.talk_media.file_waiting.take()
        {
            self.ready_for_file(prepared);
            return;
        }
        if !self.talk_media.mic_connecting
            || !self.talk.enabled
            || !self.turn.omni_turn
            || !self.turn.turn_active
            || self.turn.cancelling
            || self.talk_media.input.is_none()
        {
            return;
        }
        self.talk_media.mic_connecting = false;
        self.talk_media.mic_opening = true;
        if let Some(source) = self.talk_media.source {
            let generation = self.talk_media.mic_generation;
            let bg = self.jobs.bg_tx.clone();
            let cancel = self.turn.turn_cancel.clone();
            tokio::spawn(async move {
                let result = match source.command() {
                    Ok(cmd) => Stream::open(cmd, cancel).await,
                    Err(e) => Err(e),
                };
                let _ = bg.send(BgEvent::OmniVisionOpened { generation, result });
            });
        } else {
            self.open_microphone();
        }
    }

    pub(super) fn vision_opened(&mut self, generation: u64, result: Result<Stream, String>) {
        if generation != self.talk_media.mic_generation
            || !self.talk_media.mic_opening
            || self.turn.cancelling
            || !self.talk.enabled
        {
            return;
        }
        match result {
            Ok(stream) => {
                self.talk_media.vision = Some(stream);
                self.open_microphone();
            }
            Err(e) => self.fail_capture(e),
        }
    }
    fn open_microphone(&mut self) {
        let generation = self.talk_media.mic_generation;
        let bg = self.jobs.bg_tx.clone();
        let cancel = self.turn.turn_cancel.clone();
        let device = self
            .core()
            .map(|core| core.config.omni.input_device.clone())
            .filter(|name| !name.is_empty());
        tokio::spawn(async move {
            let result = match crate::media::audio_devices::check_selected(
                crate::media::audio::DeviceDirection::Input,
                device.as_deref(),
                &cancel,
            )
            .await
            {
                Ok(()) => tokio::task::spawn_blocking(move || {
                    Capture::start_cancellable(device.as_deref(), cancel)
                })
                .await
                .map_err(|err| format!("audio device worker: {err}"))
                .and_then(|result| result.map_err(|err| err.to_string())),
                Err(error) => Err(error),
            };
            let _ = bg.send(BgEvent::OmniCaptureOpened { generation, result });
        });
    }

    pub(super) fn capture_opened(&mut self, generation: u64, result: Result<Capture, String>) {
        // Backend stream startup can still print host diagnostics (including
        // a device unplugged after preflight). Repaint the Classic terminal
        // even when this completion belongs to a cancelled generation.
        self.repaint = true;
        if generation != self.talk_media.mic_generation
            || !self.talk_media.mic_opening
            || !self.talk.enabled
            || !self.turn.turn_active
            || !self.turn.omni_turn
            || self.turn.cancelling
            || self.talk_media.input.is_none()
        {
            // Dropping the late result closes a device that the user no longer
            // wants. Never attach it to a different model/session's turn.
            if generation == self.talk_media.mic_generation {
                self.talk_media.stop_input();
            }
            return;
        }
        self.talk_media.mic_opening = false;
        match result {
            Ok(capture) => {
                self.talk_media.capture = Some(capture);
                self.talk_media.recording_started = Some(Instant::now());
                self.set_notice(
                    if self.talk_media.vision.is_some() {
                        "Sharing + mic LIVE · Alt+M end · Tab actions"
                    } else {
                        "microphone LIVE · Alt+M end · Tab actions"
                    },
                    Role::Success,
                );
            }
            Err(error) => self.fail_capture(format!("microphone: {error}")),
        }
    }

    pub(super) fn start_talk_text(&mut self, text: String) -> bool {
        if !self.talk.enabled {
            return false;
        }
        if self.talk_media.file_loading {
            self.input.set_text(&text);
            self.set_notice(
                "selected media is loading; draft kept · Esc cancels loading",
                Role::Muted,
            );
            return true;
        }
        // Choose the text destination before any network attempt. A failed
        // realtime request must never be retried through ordinary chat.
        if self.text_via_chat() {
            return false;
        }
        if !crate::agent::mentions::parse(&text).is_empty() {
            self.input.set_text(&text);
            self.set_notice(
                "Realtime cannot send attachments · Tab → Send via chat",
                Role::Warning,
            );
            return true;
        }
        self.talk_media.stop_input();
        if !self.start_omni_turn(OmniInput::Text(text.clone()), text.clone()) {
            // Keep the unsent prompt and do not silently send it through the
            // regular text provider if realtime authentication/capability fails.
            self.input.set_text(&text);
        }
        true
    }

    fn start_omni_turn(&mut self, input: OmniInput, display_text: String) -> bool {
        if self.turn.turn_active || self.jobs.switching.is_some() {
            self.set_notice("a turn is already running", Role::Warning);
            return false;
        }
        let Some(core) = self.core().cloned() else {
            return false;
        };
        if let Err(error) = availability(&core) {
            self.set_notice(error, Role::Warning);
            return false;
        }
        if !core.logged_in() {
            self.set_notice("no model selected; open /login setup", Role::Warning);
            return false;
        }
        self.talk_media.reset_output();
        self.talk_media.error = None;
        self.talk_media.capture_failed = false;
        let voice = matches!(
            &input,
            OmniInput::Audio(_)
                | OmniInput::AudioFile { .. }
                | OmniInput::LiveVision(_)
                | OmniInput::Video { .. }
        );
        self.begin_ui_turn(&display_text);
        self.talk.set_voice_input(voice);
        self.turn.omni_turn = true;
        let (tx, rx) = mpsc::unbounded_channel();
        self.reviewer.attach(&tx);
        let (output_tx, output_rx) = mpsc::channel(OUTPUT_CAPACITY);
        self.talk_media.output_open = true;
        self.talk_media.output = Some(output_rx);
        self.turn.agent_rx = Some(rx);
        let token = core.cancel.child_token();
        self.turn.turn_cancel = token.clone();
        self.turn.agent_task = Some(spawn_omni_turn(core, input, tx, output_tx, token));
        true
    }

    fn talk_error(&mut self, error: String) {
        // Keep a bounded persistent message in the compact UI; the ordinary
        // notice still surfaces it in chat and existing diagnostics.
        let error = clip_end(&error, 300);
        self.talk_media.error = Some(error.clone());
        self.set_notice(error, Role::Error);
    }

    fn fail_capture(&mut self, error: String) {
        self.fail_capture_with_reason("media_input", error);
    }

    fn fail_capture_with_reason(&mut self, reason: &'static str, error: String) {
        self.talk_media.capture_failed = true;
        // Structured diagnostics contain no paths, audio, device names, or transcript.
        if let Some(core) = self.core()
            && let Ok(mut session) = core.session.lock()
            && let Err(err) = session.append(crate::session::EntryKind::Custom(
                crate::session::CustomData::new("omni-capture-fault").with("reason", reason),
            ))
        {
            tracing::warn!(%err, "could not persist input fault");
        }
        // Sending an incomplete or overrun recording would misrepresent the
        // user's speech. Cancel the whole unsent/incomplete turn explicitly.
        self.talk_media.stop_input();
        self.talk_error(error);
        self.cancel_turn();
    }

    fn flush_capture_backlog(&mut self) -> bool {
        let mut advanced = false;
        while let Some(item) = self.talk_media.capture_backlog.pop_front() {
            let Some(tx) = self.talk_media.input.as_ref() else {
                self.talk_media.stop_input();
                return true;
            };
            match tx.try_send(item) {
                Ok(()) => advanced = true,
                Err(mpsc::error::TrySendError::Full(item)) => {
                    self.talk_media.capture_backlog.push_front(item);
                    break;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.talk_media.stop_input();
                    return true;
                }
            }
        }
        advanced
    }

    fn queue_slow_capture(&mut self, item: OmniAudioInput) -> bool {
        let reserve = if matches!(
            &item,
            OmniAudioInput::Unit {
                image_png: None,
                ..
            }
        ) {
            AUDIO_JITTER_UNITS
        } else {
            0
        };
        self.talk_media.capture_backlog.push_back(item);
        if self.talk_media.capture_backlog.len() > reserve {
            // Stop the producer, not the conversation. Preserve the item that
            // hit the high-water mark, device tail, tool results and playback.
            self.talk_media.draining_pressure = true;
            self.commit_capture();
            self.set_notice(
                "Microphone off · backend is catching up · finishing captured speech",
                Role::Warning,
            );
            return false;
        }
        true
    }

    fn offer_capture_input(&mut self, item: OmniAudioInput) -> bool {
        if !self.talk_media.capture_backlog.is_empty() {
            return self.queue_slow_capture(item);
        }
        match self.talk_media.input.as_ref().map(|tx| tx.try_send(item)) {
            Some(Ok(())) => true,
            Some(Err(mpsc::error::TrySendError::Full(item))) if self.talk_media.av.batch_audio => {
                self.queue_slow_capture(item)
            }
            Some(Err(mpsc::error::TrySendError::Full(_))) => {
                self.fail_capture_with_reason(
                    "backend_backpressure",
                    "Media input buffer full · backend cannot keep up; conversation stopped".into(),
                );
                false
            }
            // The backend owns the terminal outcome once it drops its inbox.
            // Stop the producer without masking that outcome as a user cancel.
            Some(Err(mpsc::error::TrySendError::Closed(_))) | None => {
                self.talk_media.stop_input();
                false
            }
        }
    }

    fn pump_capture(&mut self, max: usize) -> bool {
        let mut changed = self.flush_capture_backlog();
        for _ in 0..max {
            let Some(capture) = self.talk_media.capture.as_mut() else {
                break;
            };
            let frame = match capture.try_recv() {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(error) => {
                    let reason = if matches!(error, AudioError::CaptureOverflow) {
                        "capture_overrun"
                    } else {
                        "capture_device"
                    };
                    self.fail_capture_with_reason(reason, format!("microphone: {error}"));
                    return true;
                }
            };
            if frame.sample_rate != 16_000 {
                self.fail_capture("microphone did not deliver 16 kHz PCM".into());
                return true;
            }
            let level = frame.level();
            changed |= self.talk.mic.observe_level(level);
            let media = &mut self.talk_media;
            let bound = media.limit.map_or(usize::MAX, |n| n as usize * 16_000);
            let mut samples = frame.samples;
            samples.truncate(bound.saturating_sub(media.samples));
            let previous_samples = media.samples;
            media.samples += samples.len();
            let near = media.limit.is_some()
                && previous_samples < bound.saturating_sub(5 * 16_000)
                && media.samples >= bound.saturating_sub(5 * 16_000);
            match media.av.push(samples, media.vision.as_ref()) {
                Ok(Some(item)) => {
                    if !self.offer_capture_input(item) {
                        return true;
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    self.fail_capture(e);
                    return true;
                }
            }
            if near {
                self.set_notice(
                    "Approaching the live context/time budget · finish your thought",
                    Role::Warning,
                );
            }
            if self.talk_media.samples == bound && self.talk_media.limit.is_some() {
                self.commit_capture();
                self.set_notice(
                    "Live input reached its configured/context budget · finishing",
                    Role::Warning,
                );
                return true;
            }
        }
        changed
    }

    /// Stop the producer before draining its final callback samples. Device
    /// shutdown can block briefly, so the result returns through BgEvent.
    fn commit_capture(&mut self) {
        let Some(capture) = self.talk_media.capture.take() else {
            return;
        };
        if let Some(stream) = self.talk_media.vision.take() {
            match stream.snapshot() {
                Ok(png) => self.talk_media.av.frozen = Some(png),
                Err(e) => {
                    self.fail_capture(e);
                    return;
                }
            }
        }
        self.close_talk_actions();
        self.talk_media.mic_finishing = true;
        let generation = self.talk_media.mic_generation;
        let bg = self.jobs.bg_tx.clone();
        tokio::spawn(async move {
            let result = tokio::task::spawn_blocking(move || capture.finish())
                .await
                .map_err(|err| format!("audio device worker: {err}"))
                .and_then(|result| result.map_err(|err| err.to_string()));
            let _ = bg.send(BgEvent::OmniCaptureFinished { generation, result });
        });
    }

    pub(super) fn capture_finished(
        &mut self,
        generation: u64,
        result: Result<Vec<PcmFrame>, String>,
    ) {
        if generation != self.talk_media.mic_generation || !self.talk_media.mic_finishing {
            return;
        }
        let frames = match result {
            Ok(frames) => frames,
            Err(error) => {
                self.fail_capture(format!("microphone: {error}"));
                return;
            }
        };
        let Some(tx) = self.talk_media.input.take() else {
            self.fail_capture("audio input closed before commit".into());
            return;
        };
        for frame in &frames {
            if frame.sample_rate != 16_000 {
                self.fail_capture("microphone final frame format mismatch".into());
                return;
            }
        }
        let cancel = self.turn.turn_cancel.clone();
        let bg = self.jobs.bg_tx.clone();
        let backlog = std::mem::take(&mut self.talk_media.capture_backlog);
        let slow = self.talk_media.av.batch_audio;
        let deadline = if slow { 90 } else { 5 };
        let mut av = std::mem::take(&mut self.talk_media.av);
        let mut remaining = self.talk_media.limit.map_or(usize::MAX, |n| {
            (n as usize * 16_000).saturating_sub(self.talk_media.samples)
        });
        tokio::spawn(async move {
            let result = tokio::select! {
                _ = cancel.cancelled() => Err("voice commit cancelled".into()),
                finish = tokio::time::timeout(Duration::from_secs(deadline), async move {
                    for item in backlog {
                        tx.send(item).await.map_err(|_| "audio input closed while draining queued speech".to_string())?;
                    }
                    for mut frame in frames {
                        if remaining==0 {break;}
                        frame.samples.truncate(remaining);
                        remaining-=frame.samples.len();
                        if let Some(item)=av.push(frame.samples,None)? {
                            tx.send(item).await.map_err(|_| "audio input closed before commit".to_string())?;
                        }
                    }
                    let commit=if let Some(image)=av.frozen{
                        if !av.pcm.is_empty(){
                            av.pcm.resize(16_000,0);
                            tx.send(OmniAudioInput::Unit{pcm:av.pcm,image_png:Some(image)}).await.map_err(|_|"Vision input closed".to_string())?;
                        }
                        OmniAudioInput::CommitFrozen
                    }else{
                        if !av.pcm.is_empty() {
                            tx.send(OmniAudioInput::Frame(av.pcm)).await.map_err(|_|"Audio input closed".to_string())?;
                        }
                        OmniAudioInput::Commit
                    };
                    tx.send(commit).await.map_err(|_| "audio input closed before commit".to_string())
                }) => finish.unwrap_or_else(|_| Err("audio commit stalled".into())),
            };
            let _ = bg.send(BgEvent::OmniCommitSent { generation, result });
        });
    }

    pub(super) fn capture_committed(&mut self, generation: u64, result: Result<(), String>) {
        if generation != self.talk_media.mic_generation
            || !(self.talk_media.mic_finishing || self.talk_media.file_sending)
        {
            return;
        }
        self.talk_media.mic_finishing = false;
        self.talk_media.source = None;
        let file = std::mem::take(&mut self.talk_media.file_sending);
        match result {
            Ok(()) => self.set_notice(
                if file {
                    "selected media file sent"
                } else {
                    "microphone off · voice input sent"
                },
                Role::Muted,
            ),
            Err(error) => self.fail_capture(error),
        }
    }

    fn enqueue_audio(&mut self, frame: PcmFrame) {
        if !self.talk.enabled || self.talk_media.playback_muted || !AUDIO_FEATURE_ENABLED {
            return;
        }
        let rate = frame.sample_rate;
        let invalid = frame.validate().is_err()
            || self
                .talk_media
                .pending_samples
                .saturating_add(frame.samples.len())
                > (rate as usize).saturating_mul(MAX_BUFFER_SECONDS)
            || self.talk_media.playback_opening.is_some_and(|r| r != rate)
            || self
                .talk_media
                .playback
                .as_ref()
                .is_some_and(|p| p.sample_rate() != rate)
            || self.talk_media.pending.len() >= 128;
        if invalid {
            self.talk_media.mute_output();
            self.talk_error("speaker buffer or format error; text reply continues".into());
            return;
        }
        self.talk_media.pending_samples += frame.samples.len();
        // Split large, valid server packets into ~100 ms chunks so one
        // callback-sized enqueue can always fit once the queue has space.
        // The resampler maintains its phase over these exact PCM boundaries.
        frame.into_playback_chunks(|chunk| self.talk_media.pending.push_back(chunk));
        if self.talk_media.playback.is_some() {
            self.pump_playback();
        } else if self.talk_media.playback_opening.is_none() {
            self.talk_media.playback_opening = Some(rate);
            let generation = self.talk_media.playback_generation;
            let bg = self.jobs.bg_tx.clone();
            let cancel = self.turn.turn_cancel.child_token();
            self.talk_media.playback_cancel = Some(cancel.clone());
            let device = self
                .core()
                .map(|core| core.config.omni.output_device.clone())
                .filter(|name| !name.is_empty());
            tokio::spawn(async move {
                let result = match crate::media::audio_devices::check_selected(
                    crate::media::audio::DeviceDirection::Output,
                    device.as_deref(),
                    &cancel,
                )
                .await
                {
                    Ok(()) => tokio::task::spawn_blocking(move || {
                        Playback::start_cancellable(device.as_deref(), rate, cancel)
                    })
                    .await
                    .map_err(|err| format!("audio device worker: {err}"))
                    .and_then(|result| result.map_err(|err| err.to_string())),
                    Err(error) => Err(error),
                };
                let _ = bg.send(BgEvent::OmniPlaybackOpened { generation, result });
            });
        }
    }

    /// Device software queues intentionally hold only a tiny audio window.
    /// Preserve overflow in the bounded frontend backlog and retry when the
    /// actual callback drains it; never treat normal fast synthesis as error.
    fn pump_playback(&mut self) -> bool {
        let mut changed = false;
        for _ in 0..8 {
            let Some(frame) = self.talk_media.pending.front() else {
                break;
            };
            let Some(playback) = self.talk_media.playback.as_mut() else {
                break;
            };
            match playback.can_enqueue(frame) {
                Ok(true) => {}
                Ok(false) | Err(AudioError::BufferFull) => break,
                Err(error) => {
                    self.talk_media.mute_output();
                    self.talk_error(format!("speaker: {error}; text reply continues"));
                    return true;
                }
            }
            match playback.enqueue(frame.clone()) {
                Ok(()) => {
                    self.talk_media.pending_samples -= frame.samples.len();
                    self.talk_media.pending.pop_front();
                    changed = true;
                }
                Err(AudioError::BufferFull) => break,
                Err(error) => {
                    self.talk_media.mute_output();
                    self.talk_error(format!("speaker: {error}; text reply continues"));
                    return true;
                }
            }
        }
        changed
    }

    pub(super) fn playback_opened(&mut self, generation: u64, result: Result<Playback, String>) {
        self.repaint = true;
        if generation != self.talk_media.playback_generation
            || self.talk_media.playback_muted
            || !self.talk.enabled
            || self.talk_media.playback_opening.is_none()
        {
            return;
        }
        self.talk_media.playback_opening = None;
        match result {
            Ok(playback) => {
                self.talk_media.playback = Some(playback);
                self.pump_playback();
            }
            Err(error) => {
                self.talk_media.mute_output();
                self.talk_error(format!("speaker: {error}; text reply continues"));
            }
        }
    }

    pub(super) fn handle_omni_output(&mut self, event: Option<OmniOutput>) {
        match event {
            Some(OmniOutput::CaptureLimit(limit)) => self.talk_media.limit = Some(limit),
            Some(OmniOutput::ReadyForAudio) => self.ready_for_audio(),
            Some(OmniOutput::Audio { pcm, sample_rate }) => {
                if self
                    .core()
                    .is_none_or(|core| !core.config.omni.output_audio)
                {
                    return;
                }
                if self.talk.enabled && !AUDIO_FEATURE_ENABLED && !self.talk_media.playback_muted {
                    self.talk_media.playback_muted = true;
                    self.talk_error(
                        "audio output unavailable: build with --features omni-audio; text reply continues".into(),
                    );
                }
                self.enqueue_audio(PcmFrame {
                    sample_rate,
                    samples: pcm,
                });
            }
            Some(OmniOutput::LiveCaption(text)) => {
                self.talk.live_delta(&text);
            }
            Some(OmniOutput::InputTranscript(text)) => {
                // Only the actual backend transcript becomes a caption. The
                // canonical session is still managed by the core.
                self.talk.user_caption(&text);
            }
            None => self.talk_media.output_open = false,
        }
    }

    pub(super) fn poll_talk_media(&mut self) -> bool {
        let mut changed = self.pump_capture(MAX_CAPTURE_PER_POLL);
        changed |= if self.talk_media.capture.is_some() {
            self.talk.mic.expire()
        } else {
            self.talk.mic.clear()
        };
        changed |= self.pump_playback();
        if self.talk_media.playback.is_none() {
            changed |= self.talk.speaker.clear();
        }
        if let Some(playback) = self.talk_media.playback.as_mut() {
            if let Err(error) = playback.check() {
                self.talk_media.mute_output();
                self.talk_error(format!("speaker: {error}; text reply continues"));
                return true;
            }
            let idle = playback.is_idle();
            let was_active = self.talk_media.playback_active;
            self.talk_media.playback_active = !idle;
            let level = playback.level();
            let was_speaking = self.talk_media.playback_speaking;
            self.talk_media.playback_speaking = !idle && level.peak > 0.0001;
            changed |= was_speaking != self.talk_media.playback_speaking;
            changed |= if idle {
                self.talk.speaker.clear()
            } else {
                self.talk.speaker.observe_level(level)
            };
            if idle && self.talk_media.pending.is_empty() && !self.talk_media.output_open {
                // Release hardware after the buffered final audio callback.
                self.talk_media.playback.take();
                changed = true;
            }
            changed |= was_active != self.talk_media.playback_active;
        }
        changed
    }

    pub(super) fn cancel_talk_media(&mut self) {
        self.close_talk_actions();
        self.talk.mic.clear();
        self.talk.speaker.clear();
        self.talk_media.stop_input();
        self.talk_media.mute_output();
    }

    pub(super) fn finish_talk_media(&mut self, completed: bool) {
        self.close_talk_actions();
        self.talk.mic.clear();
        if !completed {
            self.talk.speaker.clear();
        }
        self.talk_media.stop_input();
        if !completed {
            self.talk_media.mute_output();
        }
    }

    pub(super) fn reset_talk_media(&mut self) {
        self.talk.mic.clear();
        self.talk.speaker.clear();
        self.talk_media.reset();
    }

    pub(super) fn talk_input_hint(&self) -> &'static str {
        if self.talk_media.file_loading {
            "Loading media · Esc cancel"
        } else if self.text_via_chat() {
            "Write a message…"
        } else {
            "Write a realtime message…"
        }
    }

    pub(super) fn talk_presentation<'a>(
        &'a self,
        plan: &'a [(String, PlanStatus)],
        attention: Option<&'a str>,
        protocol: Result<&'static str, &'a str>,
        destination: Option<&'a str>,
    ) -> crate::ui::talk::Presentation<'a> {
        let mic_on = self.talk_media.capture.is_some();
        let (state, state_role) =
            if self.talk_media.source.is_some() && self.talk_media.mic_finishing {
                ("Sharing stopped · finishing input", Role::Muted)
            } else if let Some(source) = self
                .talk_media
                .source
                .filter(|_| !self.talk_media.mic_connecting)
            {
                let label = match (source, mic_on, self.talk_media.vision.is_some()) {
                    (Source::Screen, true, _) => "Screen + mic LIVE",
                    (Source::Camera, true, _) => "Camera + mic LIVE",
                    (Source::Screen, false, true) => "Screen ON · opening mic",
                    (Source::Camera, false, true) => "Camera ON · opening mic",
                    (Source::Screen, false, false) => "Opening screen · mic off",
                    (Source::Camera, false, false) => "Opening camera · mic off",
                };
                (label, Role::Warning)
            } else if self.talk_media.draining_pressure && self.turn.turn_active {
                ("Mic off · finishing captured speech", Role::Warning)
            } else if mic_on && !self.talk_media.capture_backlog.is_empty() {
                ("Mic live · buffering for backend", Role::Warning)
            } else if mic_on && self.talk_media.playback_speaking {
                ("Listening + speaking", Role::Success)
            } else if mic_on {
                (
                    if self.turn.running_tools.is_empty() {
                        "Listening · mic live"
                    } else {
                        "Listening · tools running"
                    },
                    Role::Success,
                )
            } else if self.talk_media.playback_speaking {
                ("Speaking · audio output", Role::Sun)
            } else if self.talk_media.playback_active {
                ("Playing audio", Role::Sun)
            } else if self.turn.cancelling {
                ("Interrupting", Role::Warning)
            } else if self.talk_media.file_loading {
                ("Loading selected media file · microphone off", Role::Muted)
            } else if self.talk_media.file_waiting.is_some() {
                ("Connecting for selected file · microphone off", Role::Muted)
            } else if self.talk_media.file_sending {
                ("Sending selected media · microphone off", Role::Muted)
            } else if self.talk_media.mic_finishing {
                ("Finishing voice input", Role::Muted)
            } else if self.talk_media.mic_connecting {
                ("Connecting · microphone off", Role::Muted)
            } else if self.talk_media.mic_opening {
                ("Opening microphone", Role::Muted)
            } else if self.turn.turn_active && !self.turn.running_tools.is_empty() {
                ("Working · tools", Role::Moon)
            } else if self.turn.turn_active {
                match self.turn.stream_phase {
                    StreamPhase::Thinking => ("Thinking", Role::Reasoning),
                    StreamPhase::Writing => ("Writing · text", Role::Assistant),
                    _ => ("Waiting for response", Role::Muted),
                }
            } else if self.omni_disabled() {
                ("Text chat · microphone off", Role::Muted)
            } else if protocol.is_err() {
                ("Setup required · microphone off", Role::Warning)
            } else {
                ("Ready · microphone off", Role::Muted)
            };
        let animating = self.turn.turn_active
            || self.talk_media.mic_connecting
            || self.talk_media.mic_opening
            || self.talk_media.mic_finishing
            || self.talk_media.file_loading
            || self.talk_media.file_waiting.is_some()
            || self.talk_media.file_sending
            || self.talk_media.playback_opening.is_some();
        let streaming = self.turn.turn_active
            && (self.talk.caption().0 == "Live"
                || matches!(self.turn.stream_phase, StreamPhase::Writing));
        let context_only = self.core().is_some_and(|core| {
            core.config.omni.protocol.is_mini_fc() && !core.config.omni.limit_live_duration
        });
        let max_audio_seconds = if context_only {
            0
        } else {
            self.talk_media.limit.unwrap_or_else(|| {
                self.core()
                    .map_or(0, |core| core.config.omni.max_audio_seconds)
            })
        };
        let recording_elapsed = if mic_on {
            self.talk_media.recording_started.map(|s| s.elapsed())
        } else {
            None
        };
        let turn_elapsed = if self.turn.turn_active {
            self.turn.turn_started.map(|s| s.elapsed())
        } else {
            None
        };
        crate::ui::talk::Presentation {
            view: &self.talk,
            voice_captions: self.config.ui.voice_captions,
            plan,
            state,
            state_role,
            protocol: if self.omni_disabled() {
                Some("Text chat")
            } else {
                protocol.as_ref().ok().copied()
            },
            destination,
            unavailable: if self.omni_disabled() {
                None
            } else {
                protocol.as_ref().err().copied()
            },
            setup_needed: self.omni_disabled(),
            mic_available: AUDIO_FEATURE_ENABLED
                && !self.turn.turn_active
                && self.jobs.switching.is_none()
                && !self.talk_media.file_loading
                && protocol.is_ok()
                && self.core().is_some_and(|core| {
                    core.logged_in()
                        && core
                            .config
                            .hooks
                            .hooks_for(crate::config::HookEvent::UserPrompt)
                            .next()
                            .is_none()
                }),
            mic_opening: self.talk_media.mic_connecting || self.talk_media.mic_opening,
            mic_on,
            speaker_muted: self.talk_media.playback_muted
                && self.turn.omni_turn
                && !self.turn.cancelling,
            speaker_available: AUDIO_FEATURE_ENABLED
                && self
                    .core()
                    .is_some_and(|core| core.config.omni.output_audio),
            speaker_on: self.talk_media.playback.is_some(),
            playback_buffering: self.talk_media.playback_opening.is_some(),
            playback_active: self.talk_media.playback_active,
            attention,
            active_tools: self.turn.running_tools.len(),
            audio_error: self.talk_media.error.as_deref(),
            spinner: SPINNER[self.spinner % SPINNER.len()],
            animating,
            streaming,
            recording_elapsed,
            max_audio_seconds,
            turn_elapsed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn live_fc_batches_microphone_frames_and_preserves_final_partial() {
        let (_dir, mut app) = super::super::tests::test_app().await;
        let (tx, mut rx) = mpsc::channel(8);
        let media = &mut app.talk_media;
        media.av.batch_audio = true;
        for _ in 0..49 {
            assert!(media.av.push(vec![1; 320], None).unwrap().is_none());
        }
        let Some(OmniAudioInput::Unit { pcm, image_png }) =
            media.av.push(vec![2; 320], None).unwrap()
        else {
            panic!()
        };
        assert_eq!(pcm.len(), 16_000);
        assert_eq!(pcm[15_679], 1);
        assert_eq!(pcm[15_680], 2);
        assert!(image_png.is_none());
        assert!(media.av.push(vec![3; 320], None).unwrap().is_none());
        media.input = Some(tx);
        media.mic_finishing = true;
        let generation = media.mic_generation;
        app.capture_finished(generation, Ok(vec![]));
        let Some(OmniAudioInput::Frame(pcm)) = rx.recv().await else {
            panic!()
        };
        assert_eq!(pcm, vec![3; 320]);
        assert!(matches!(rx.recv().await, Some(OmniAudioInput::Commit)));
    }

    #[tokio::test]
    async fn project_switch_preserves_media_even_after_turn_and_from_picker() {
        let (_dir, mut app) = super::super::tests::test_app().await;
        app.run_command("/workflow").await;
        assert!(matches!(app.overlay.modal, Some(ModalData::Picker(_))));
        let core = app.core().unwrap().clone();
        app.talk.enabled = true;
        // Realtime output can still drain after the turn flag is cleared.
        app.talk_media.output_open = true;
        assert!(!app.turn.turn_active);
        app.handle_modal_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await;
        assert!(app.jobs.switching.is_none() && app.talk.enabled && app.talk_media.output_open);
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|(s, ..)| s.contains("Finish current work"))
        );
        app.run_command("/trust confirm").await;
        assert!(app.jobs.switching.is_none() && app.talk.enabled && app.talk_media.output_open);
        app.talk_media.output_open = false;
        app.talk_media.mic_opening = true;
        app.run_command("/workflow coding").await;
        assert!(app.jobs.switching.is_none() && app.talk.enabled && app.talk_media.mic_opening);
        assert!(!app.header.trust && !app.options.trust && !app.config.trust);
        assert!(Arc::ptr_eq(&core, app.core().unwrap()));
    }

    #[tokio::test]
    async fn command_switches_preserve_draining_audio_and_the_submitted_draft() {
        let (_dir, mut app) = super::super::tests::test_app().await;
        let core = app.core().unwrap().clone();
        let mode = core.permissions.mode();
        app.talk.enabled = true;
        app.talk_media.output_open = true;
        app.talk_media.pending.push_back(PcmFrame {
            sample_rate: 24000,
            samples: vec![1, 2, 3],
        });
        for cmd in [
            "/new",
            "/resume other",
            "/sessions",
            "/commit confirm",
            "/pr confirm",
            "/plan approve",
            "/permissions accept-edits",
            "/login http://127.0.0.1:9",
            "/settings omni.output_audio false",
            "/workflow coding",
            "/trust confirm",
        ] {
            app.input.set_text(cmd);
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                .await;
            assert_eq!(app.input.text(), cmd, "draft after Enter for {cmd}");
            // Picker and direct dispatch cannot rely on the composer guard alone.
            app.run_command(cmd).await;
            assert!(app.talk.enabled && !app.talk_media.playback_muted, "{cmd}");
            assert_eq!(app.talk_media.pending.len(), 1, "{cmd}");
            assert!(app.jobs.switching.is_none(), "{cmd}");
            assert!(Arc::ptr_eq(&core, app.core().unwrap()), "{cmd}");
            assert_eq!(core.permissions.mode(), mode);
        }
    }

    #[tokio::test]
    async fn final_capture_crosses_unit_boundary_and_freezes_without_reopening() {
        let (_dir, mut app) = super::super::tests::test_app().await;
        let (tx, mut rx) = mpsc::channel(3);
        let media = &mut app.talk_media;
        media.input = Some(tx);
        media.mic_finishing = true;
        media.av.frozen = Some(vec![42]);
        media.av.pcm = vec![1; 15_900];
        let generation = media.mic_generation;
        app.capture_finished(
            generation,
            Ok(vec![PcmFrame {
                sample_rate: 16_000,
                samples: vec![2; 320],
            }]),
        );
        let Some(OmniAudioInput::Unit { pcm, image_png }) = rx.recv().await else {
            panic!()
        };
        assert_eq!(image_png, Some(vec![42]));
        assert_eq!(pcm.len(), 16_000);
        assert_eq!(&pcm[15_899..15_901], &[1, 2]);
        let Some(OmniAudioInput::Unit { pcm, image_png }) = rx.recv().await else {
            panic!()
        };
        assert_eq!(image_png, Some(vec![42]));
        assert_eq!(&pcm[..220], &[2; 220]);
        assert!(pcm[220..].iter().all(|&s| s == 0));
        assert!(matches!(
            rx.recv().await,
            Some(OmniAudioInput::CommitFrozen)
        ));
    }

    #[tokio::test]
    async fn mute_drops_pending_audio_and_preserves_captions() {
        let (_dir, mut app) = super::super::tests::test_app().await;
        app.command_talk();
        app.begin_ui_turn("voice");
        app.turn.omni_turn = true;
        app.talk_media.output_open = true;
        app.talk_media.pending.push_back(PcmFrame {
            sample_rate: 24000,
            samples: vec![1; 100],
        });
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT))
            .await;
        assert!(app.talk_media.playback_muted && app.talk_media.pending.is_empty());
        app.handle_omni_output(Some(OmniOutput::LiveCaption("still here".into())));
        assert_eq!(app.talk.caption().1, "still here");
        assert!(!app.turn.cancelling);
    }

    #[test]
    fn explicitly_selected_paths_preserve_spaces_without_a_shell() {
        let cwd = Path::new("work");
        for raw in ["a b.wav", r#""a b.wav""#, "'a b.wav'"] {
            assert_eq!(selected_file_path(raw, cwd), Some(cwd.join("a b.wav")));
        }
        assert_eq!(selected_file_path("   ", cwd), None);
        assert_eq!(selected_file_path("bad\0path", cwd), None);
        assert_eq!(
            selected_file_path("a; b.wav", cwd),
            Some(cwd.join("a; b.wav"))
        );
    }

    #[test]
    fn frontend_output_queue_backpressure_is_bounded_and_mute_drains() {
        let mut state = TalkMedia::default();
        state.pending.push_back(PcmFrame {
            sample_rate: 24_000,
            samples: vec![0; 1],
        });
        state.pending_samples = 48_000;
        assert!(!state.can_read_output());
        state.pending_samples = 47_999;
        assert!(state.can_read_output());
        state.pending_samples = 48_000;
        state.mute_output();
        assert!(state.can_read_output());
        assert!(state.pending.is_empty());
        assert_eq!(state.pending_samples, 0);
    }
    #[tokio::test]
    async fn capture_failure_notice_is_not_overwritten_as_user_cancellation() {
        let (_dir, mut app) = super::super::tests::test_app().await;
        app.command_talk();
        app.begin_ui_turn("voice");
        app.turn.omni_turn = true;
        app.fail_capture("microphone: input buffer exhausted".into());
        app.finish_turn(Some(TurnOutcome::ok(TurnStatus::Cancelled)));
        assert_eq!(
            app.notice.as_ref().unwrap().0,
            "microphone: input buffer exhausted"
        );
        assert_eq!(app.notice.as_ref().unwrap().1, Role::Error);
    }

    #[tokio::test]
    async fn backend_terminal_outcome_is_not_replaced_by_capture_cancel() {
        let (_dir, mut app) = super::super::tests::test_app().await;
        app.command_talk();
        app.begin_ui_turn("voice");
        app.turn.omni_turn = true;
        let (tx, rx) = mpsc::channel(1);
        app.talk_media.input = Some(tx);
        drop(rx);
        assert!(!app.offer_capture_input(OmniAudioInput::Frame(vec![1])));
        assert!(!app.turn.turn_cancel.is_cancelled() && !app.talk_media.playback_muted);
        assert!(app.talk_media.capture_failure_notice().is_none());
        assert!(app.talk_media.input.is_none());
    }

    #[tokio::test]
    async fn backlog_error_is_specific_but_explicit_cancel_remains_a_cancel() {
        let (_dir, mut app) = super::super::tests::test_app().await;
        app.command_talk();
        app.begin_ui_turn("voice");
        app.turn.omni_turn = true;
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send(OmniAudioInput::Frame(vec![1])).unwrap();
        app.talk_media.input = Some(tx);
        assert!(!app.offer_capture_input(OmniAudioInput::Frame(vec![1])));
        assert!(app.turn.turn_cancel.is_cancelled());
        app.finish_turn(Some(TurnOutcome::ok(TurnStatus::Cancelled)));
        assert!(app.notice.as_ref().unwrap().0.contains("buffer full"));
        app.reset_talk_media();
        app.begin_ui_turn("voice");
        app.turn.omni_turn = true;
        app.cancel_turn();
        app.finish_turn(Some(TurnOutcome::ok(TurnStatus::Cancelled)));
        assert_eq!(app.notice.as_ref().unwrap().0, "turn cancelled");
    }
}
