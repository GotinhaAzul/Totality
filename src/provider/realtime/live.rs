//! MiniCPM FC live-session actor. The model receives native one-second audio
//! units while ordinary harness tool batches run in another task. No automatic
//! tool execution, transcribing, speech synthesis or screen capture here.
//!
//! Explicit commit stops reading microphone input. The final partial audio-only
//! unit is zero-padded to the server's required size. Up to sixteen additional audio-only (five AV)
//! silence units let the model consume tool results and end its speech; video
//! sessions cannot drain without real images unless an explicit frozen frame or prerecorded
//! CommitFile authorizes holding the last actual frame (the upstream file
//! evaluation protocol does this). Never invent a new/live image or a
//! response.done event.

use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    ClientEvent, RealtimeConfig, RealtimeError as Error, RealtimeSession, ServerEvent, ToolCall,
};

const SAMPLES: usize = 16_000;
const CAPTURE_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_DRAIN_UNITS: usize = 16;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(180);
const CPP_AUDIO_QUIET: Duration = Duration::from_secs(3);
const CPP_AUDIO_MAX_DRAIN: Duration = Duration::from_secs(12);
const OUTPUT_TIMEOUT: Duration = Duration::from_secs(5);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const CHANNEL_BOUND: usize = 64;
const BACKLOG_BOUND: usize = 64;
const MAX_TEXT_BACKLOG: usize = 1024 * 1024;
const MAX_PENDING_CALLS: usize = 64;

pub enum MiniLiveInput {
    Frame(Vec<i16>),
    Unit {
        pcm: Vec<i16>,
        image_png: Option<Vec<u8>>,
    },
    Commit,
    /// Explicit prerecorded AV file EOF: permit a held last real frame during
    /// the bounded, silent drain. Never use for a live camera/screen.
    CommitFile,
    /// User stopped live AV and explicitly freezes the last frame for drain.
    CommitFrozen,
}

pub enum MiniLiveOutput {
    CaptureLimit(u32),
    ReadyForAudio,
    Audio { pcm: Vec<i16>, sample_rate: u32 },
    InputTranscript(String),
    LiveCaption(String),
}

struct ToolResult {
    call_id: String,
    output: String,
    reply: oneshot::Sender<Result<(), Error>>,
}

/// Channel boundary between a duplex model conversation and the ordinary
/// harness. Only committed tool batches are emitted to the consumer, not
/// empty mic units. UI media is delivered separately and continues during
/// tool execution. Dropping the handle aborts (never resumes) the session.
pub struct MiniLiveHandle {
    cancel: CancellationToken,
    // A terminal FC failure revokes outstanding admission requests but must
    // not cancel an unrelated HTTP turn or an already dispatched tool.
    admission: CancellationToken,
    commands: mpsc::Sender<ToolResult>,
    events: mpsc::Receiver<ServerEvent>,
    terminal: watch::Receiver<Option<Result<(), Error>>>,
    task: Option<JoinHandle<()>>,
}

impl MiniLiveHandle {
    pub async fn start(
        config: RealtimeConfig,
        input: mpsc::Receiver<MiniLiveInput>,
        output: mpsc::Sender<MiniLiveOutput>,
        max_audio_seconds: u32,
        max_drain_units: usize,
        cancel: CancellationToken,
    ) -> Result<Self, Error> {
        if !config.protocol.is_mini_fc()
            || max_audio_seconds == 0
            || (max_audio_seconds as usize).checked_mul(SAMPLES).is_none()
            || max_drain_units > MAX_DRAIN_UNITS
        {
            return Err(Error::Configuration(
                "invalid MiniCPM live mode or capture duration",
            ));
        }
        let cancel = cancel.child_token();
        let session = RealtimeSession::connect(config, &cancel).await?;
        if !session.capabilities().full_duplex
            || session.capabilities().input_sample_rate != SAMPLES as u32
        {
            return Err(Error::Unsupported(
                "backend does not advertise 16 kHz FC duplex",
            ));
        }
        let (cmd_tx, cmd_rx) = mpsc::channel(CHANNEL_BOUND);
        let (event_tx, event_rx) = mpsc::channel(CHANNEL_BOUND);
        let (term_tx, term_rx) = watch::channel(None);
        let admission = cancel.child_token();
        let failed_admission = admission.clone().drop_guard();
        let actor_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            let mut actor = Actor::new(
                session,
                input,
                output,
                cmd_rx,
                event_tx,
                (max_audio_seconds, max_drain_units),
                actor_cancel,
            );
            let result = actor.run().await;
            let failed = result.is_err();
            // Revoke queued tool admission before waiting for the wire close.
            if failed {
                drop(failed_admission);
            } else {
                let _ = failed_admission.disarm();
            }
            term_tx.send_replace(Some(result));
            if failed {
                let _ = tokio::time::timeout(
                    Duration::from_millis(250),
                    actor.session.send(ClientEvent::Close),
                )
                .await;
            }
        });
        Ok(Self {
            cancel,
            admission,
            commands: cmd_tx,
            events: event_rx,
            terminal: term_rx,
            task: Some(task),
        })
    }

    pub(crate) fn admission_token(&self) -> CancellationToken {
        self.admission.clone()
    }

    /// Check that no terminal protocol error or cancellation occurred while
    /// the harness evaluated a completed batch. Never releases a call itself.
    pub fn ensure_healthy(&self) -> Result<(), Error> {
        match self.terminal.borrow().as_ref() {
            Some(Err(error)) => return Err(error.clone()),
            None if self.task.as_ref().is_some_and(JoinHandle::is_finished) => {
                return Err(Error::Closed);
            }
            _ => {}
        }
        if self.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        Ok(())
    }

    pub async fn recv(&mut self) -> Result<ServerEvent, Error> {
        loop {
            self.ensure_healthy()?;
            let terminal_open = self.terminal.has_changed().is_ok();
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return Err(Error::Cancelled),
                changed = self.terminal.changed(), if terminal_open => {
                    if changed.is_ok() { continue; }
                }
                event = self.events.recv() => {
                    self.ensure_healthy()?;
                    return event.ok_or(Error::Closed);
                }
            }
        }
    }

    /// Wait until a specific result has been written to the WebSocket. This
    /// is not acknowledgment of model consumption (which arrives as a real
    /// ToolResultConsumed event on a subsequent unit). Never retry writes.
    pub async fn tool_result(&self, call_id: String, output: String) -> Result<(), Error> {
        self.ensure_healthy()?;
        let (reply, received) = oneshot::channel();
        let result = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Err(Error::Cancelled),
            result = tokio::time::timeout(COMMAND_TIMEOUT, async {
                self.commands.send(ToolResult{call_id,output,reply}).await.map_err(|_| Error::Closed)?;
                received.await.map_err(|_| Error::Closed)?
            }) => result,
        };
        match result {
            Ok(result) => result,
            Err(_) => {
                // A timed-out delivery may have reached the remote model.
                // Never retry; abort the live session instead.
                self.cancel();
                Err(Error::Timeout)
            }
        }
    }

    /// Abort promptly without waiting for the remote engine or its queue.
    pub fn cancel(&self) {
        self.cancel.cancel();
        if let Some(task) = &self.task {
            task.abort();
        }
    }

    pub async fn close(&mut self) {
        // Give the native relay a brief application-close window to release
        // its single-model lease. Never block on a stuck server.
        self.cancel.cancel();
        if let Some(mut task) = self.task.take()
            && tokio::time::timeout(Duration::from_millis(500), &mut task)
                .await
                .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }
}

impl Drop for MiniLiveHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct Unit {
    pcm: Vec<i16>,
    image_png: Option<Vec<u8>>,
}

struct Actor {
    session: RealtimeSession,
    input: mpsc::Receiver<MiniLiveInput>,
    output: mpsc::Sender<MiniLiveOutput>,
    commands: mpsc::Receiver<ToolResult>,
    events: mpsc::Sender<ServerEvent>,
    backlog: VecDeque<ServerEvent>,
    cancel: CancellationToken,
    video: bool,
    max_samples: usize,
    captured: usize,
    playback_samples: usize,
    partial: Vec<i16>,
    ready_unit: Option<Unit>,
    inflight: bool,
    committed: bool,
    deadline: Option<Instant>,
    capture_deadline: Instant,
    capture_idle_deadline: Instant,
    drain_units: usize,
    max_drain_units: usize,
    hold_last_frame: bool,
    last_real_image: Option<Vec<u8>>,
    natural_end: bool,
    speech_drain_deadline: Option<Instant>,
    last_audio: Option<Instant>,
    // A ToolCall becomes visible to the harness only with its UnitCommitted.
    unit_calls: Vec<ToolCall>,
    pending_calls: HashSet<String>,
    awaiting_consumption: HashSet<String>,
}

impl Actor {
    fn new(
        session: RealtimeSession,
        input: mpsc::Receiver<MiniLiveInput>,
        output: mpsc::Sender<MiniLiveOutput>,
        commands: mpsc::Receiver<ToolResult>,
        events: mpsc::Sender<ServerEvent>,
        limits: (u32, usize),
        cancel: CancellationToken,
    ) -> Self {
        let (max_seconds, max_drain_units) = limits;
        let video = session.capabilities().video_input;
        Self {
            session,
            input,
            output,
            commands,
            events,
            cancel,
            video,
            backlog: VecDeque::new(),
            max_samples: max_seconds as usize * SAMPLES,
            captured: 0,
            playback_samples: 0,
            partial: Vec::with_capacity(SAMPLES),
            ready_unit: None,
            inflight: false,
            committed: false,
            deadline: None,
            // The producer owns the sample/context limit. Slow but advancing
            // inference must not expire at the old capture-length + 30s.
            capture_deadline: Instant::now() + Duration::from_secs(u64::from(max_seconds) * 4 + 60),
            capture_idle_deadline: Instant::now() + CAPTURE_IDLE_TIMEOUT,
            drain_units: 0,
            max_drain_units,
            hold_last_frame: false,
            last_real_image: None,
            natural_end: false,
            speech_drain_deadline: None,
            last_audio: None,
            unit_calls: Vec::new(),
            pending_calls: HashSet::new(),
            awaiting_consumption: HashSet::new(),
        }
    }

    async fn run(&mut self) -> Result<(), Error> {
        self.ui(MiniLiveOutput::ReadyForAudio).await?;
        loop {
            self.flush_backlog()?;
            if !self.inflight {
                if let Some(unit) = self.ready_unit.take() {
                    self.send_unit(unit, true).await?;
                } else if self.committed {
                    if !self.partial.is_empty() {
                        if self.video {
                            return Err(Error::Unsupported(
                                "AV capture requires complete real units",
                            ));
                        }
                        self.partial.resize(SAMPLES, 0);
                        let pcm = std::mem::take(&mut self.partial);
                        self.send_unit(
                            Unit {
                                pcm,
                                image_png: None,
                            },
                            true,
                        )
                        .await?;
                    } else if self.pending_calls.is_empty() {
                        if self.natural_end
                            && self.awaiting_consumption.is_empty()
                            && !self.session.codec.has_open_fc_tool()
                        {
                            // A listening spoken slot may precede an unfinished
                            // tool span. Continue a bounded drain until the FC
                            // server completes it, or report exhaustion.
                            // Natural FC speech boundary + no outstanding
                            // tool results. Never equate a unit with this.
                            if self.session.codec.cpp_audio_draining() {
                                // Native C++ TTS may outlive unit.committed. Wait
                                // for correlated PCM and timing without replaying
                                // microphone samples or fabricating video frames.
                                let hard_deadline = *self
                                    .speech_drain_deadline
                                    .get_or_insert_with(|| Instant::now() + CPP_AUDIO_MAX_DRAIN);
                                let start = hard_deadline - CPP_AUDIO_MAX_DRAIN;
                                // Timing messages are best-effort and may never
                                // arrive. Once PCM arrived for every spoken utterance,
                                // allow a bounded quiet tail before closing.
                                if !self.session.codec.cpp_audio_waiting_for_first_pcm()
                                    && Instant::now()
                                        >= self.last_audio.map_or(start, |t| t.max(start))
                                            + CPP_AUDIO_QUIET
                                {
                                    self.finish().await?;
                                    return Ok(());
                                }
                            } else {
                                self.finish().await?;
                                return Ok(());
                            }
                        } else {
                            if self.video && !self.hold_last_frame {
                                return Err(Error::Unsupported(
                                    "live AV session needs a real frame to finish pending speech/tool results",
                                ));
                            }
                            if self.drain_units >= self.max_drain_units {
                                return Err(Error::StageTimeout(
                                    "MiniCPM did not finish pending speech/tool results within the reserved silence units; start another conversation",
                                ));
                            }
                            self.drain_units += 1;
                            let image_png = if self.video {
                                Some(self.last_real_image.clone().ok_or(Error::Protocol(
                                    "no real frame for prerecorded drain",
                                ))?)
                            } else {
                                None
                            };
                            self.send_unit(
                                Unit {
                                    pcm: vec![0; SAMPLES],
                                    image_png,
                                },
                                false,
                            )
                            .await?;
                        }
                    }
                    // Otherwise wait for the harness to return its current
                    // tool results; don't keep paying for empty audio units.
                }
            }
            enum Next {
                Input(Option<MiniLiveInput>),
                Command(Option<ToolResult>),
                Wire(Result<ServerEvent, Error>),
                Flush,
                Cancel,
                Deadline,
                CaptureDeadline,
                CaptureIdle,
                AudioQuiet,
            }
            let deadline = self
                .deadline
                .unwrap_or_else(|| Instant::now() + DRAIN_TIMEOUT);
            let deadline = self
                .speech_drain_deadline
                .map_or(deadline, |d| d.min(deadline));
            let audio_quiet = self
                .speech_drain_deadline
                .filter(|_| !self.session.codec.cpp_audio_waiting_for_first_pcm())
                .map(|hard| {
                    let start = hard - CPP_AUDIO_MAX_DRAIN;
                    self.last_audio.map_or(start, |t| t.max(start)) + CPP_AUDIO_QUIET
                });
            let next = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => Next::Cancel,
                _ = tokio::time::sleep_until(deadline), if self.committed => Next::Deadline,
                _ = tokio::time::sleep_until(self.capture_deadline), if !self.committed => Next::CaptureDeadline,
                _ = tokio::time::sleep_until(self.capture_idle_deadline), if !self.committed => Next::CaptureIdle,
                _ = tokio::time::sleep_until(audio_quiet.unwrap_or(deadline)), if audio_quiet.is_some() => Next::AudioQuiet,
                command = self.commands.recv() => Next::Command(command),
                wire = self.session.recv() => Next::Wire(wire),
                permit = self.events.reserve(), if !self.backlog.is_empty() => {
                    permit.map_err(|_| Error::Closed)?.send(self.backlog.pop_front().expect("nonempty backlog"));
                    Next::Flush
                }
                item = self.input.recv(), if !self.committed && self.ready_unit.is_none() => Next::Input(item),
            };
            match next {
                Next::Cancel => return Err(Error::Cancelled),
                Next::CaptureDeadline => {
                    return Err(Error::StageTimeout(
                        "MiniCPM capture could not drain the context-bounded input",
                    ));
                }
                Next::CaptureIdle => {
                    return Err(Error::StageTimeout(
                        "MiniCPM did not commit an audio unit within 60 seconds",
                    ));
                }
                Next::Deadline => {
                    return Err(Error::StageTimeout(
                        if self.speech_drain_deadline.is_some() {
                            "MiniCPM native speech did not deliver all pending audio in time"
                        } else {
                            "MiniCPM did not finish pending speech or tool results"
                        },
                    ));
                }
                Next::Flush | Next::AudioQuiet => {}
                Next::Input(None) | Next::Command(None) => return Err(Error::Closed),
                Next::Input(Some(item)) => self.on_input(item)?,
                Next::Command(Some(command)) => self.on_command(command).await?,
                Next::Wire(event) => self.on_wire(event?).await?,
            }
        }
    }

    fn on_input(&mut self, input: MiniLiveInput) -> Result<(), Error> {
        match input {
            item @ (MiniLiveInput::Commit
            | MiniLiveInput::CommitFile
            | MiniLiveInput::CommitFrozen) => {
                if !matches!(item, MiniLiveInput::Commit) {
                    if !self.video {
                        return Err(Error::Unsupported("holding a frame requires AV units"));
                    }
                    self.hold_last_frame = true;
                }
                if self.captured == 0 {
                    return Err(Error::Protocol(
                        "cannot commit an empty MiniCPM conversation",
                    ));
                }
                self.committed = true;
                self.deadline = Some(Instant::now() + DRAIN_TIMEOUT);
            }
            MiniLiveInput::Frame(pcm) => {
                if self.video {
                    return Err(Error::Unsupported(
                        "MiniCPM AV requires one real PNG per unit",
                    ));
                }
                if pcm.is_empty() || pcm.len() > SAMPLES {
                    return Err(Error::Protocol("invalid microphone frame"));
                }
                self.capture_bound(pcm.len())?;
                let take = (SAMPLES - self.partial.len()).min(pcm.len());
                self.partial.extend_from_slice(&pcm[..take]);
                if self.partial.len() == SAMPLES {
                    self.ready_unit = Some(Unit {
                        pcm: std::mem::take(&mut self.partial),
                        image_png: None,
                    });
                    self.partial.extend_from_slice(&pcm[take..]);
                }
            }
            MiniLiveInput::Unit { pcm, image_png } => {
                if !self.partial.is_empty()
                    || pcm.len() != SAMPLES
                    || image_png.is_some() != self.video
                {
                    return Err(Error::Protocol("invalid/mixed MiniCPM AV unit"));
                }
                self.capture_bound(pcm.len())?;
                self.ready_unit = Some(Unit { pcm, image_png });
            }
        }
        Ok(())
    }

    fn capture_bound(&mut self, len: usize) -> Result<(), Error> {
        self.captured = self.captured.saturating_add(len);
        if self.captured > self.max_samples {
            return Err(Error::Protocol("MiniCPM capture-duration bound exceeded"));
        }
        Ok(())
    }

    async fn send_unit(&mut self, unit: Unit, real: bool) -> Result<(), Error> {
        if real && self.video {
            self.last_real_image = unit.image_png.clone();
        }
        self.session
            .send(ClientEvent::Unit {
                pcm: unit.pcm,
                image_png: unit.image_png,
            })
            .await?;
        self.inflight = true;
        self.natural_end = false;
        self.speech_drain_deadline = None;
        Ok(())
    }

    async fn on_command(&mut self, command: ToolResult) -> Result<(), Error> {
        let ToolResult {
            call_id,
            output,
            reply,
        } = command;
        if !self.pending_calls.contains(&call_id) {
            let error = Error::Protocol("unknown or duplicate live tool result");
            let _ = reply.send(Err(error.clone()));
            return Err(error);
        }
        let result = self
            .session
            .send(ClientEvent::ToolResult {
                call_id: call_id.clone(),
                output,
            })
            .await;
        if result.is_ok() {
            self.pending_calls.remove(&call_id);
            self.awaiting_consumption.insert(call_id);
        }
        let _ = reply.send(result.clone());
        result
    }

    async fn on_wire(&mut self, event: ServerEvent) -> Result<(), Error> {
        match event {
            ServerEvent::Ready | ServerEvent::AudioUnitDrained => {}
            ServerEvent::AudioDelta { pcm, sample_rate } => {
                self.last_audio = Some(Instant::now());
                self.playback_samples = self.playback_samples.saturating_add(pcm.len());
                // Native units are individually PCM bounded by the codec;
                // scale the cumulative bound to the actual session budget.
                let max_output = (self.max_samples / SAMPLES + self.max_drain_units)
                    .saturating_mul(4)
                    .saturating_mul(sample_rate as usize);
                if self.playback_samples > max_output {
                    return Err(Error::Protocol(
                        "MiniCPM audio-output duration bound exceeded",
                    ));
                }
                // The wire permits four seconds at 24 kHz; the device API
                // deliberately accepts at most two. Split before the bounded
                // UI channel (not after its validation or backlog check).
                let cap = sample_rate as usize;
                if pcm.len() <= cap {
                    self.ui(MiniLiveOutput::Audio { pcm, sample_rate }).await?;
                } else {
                    for chunk in pcm.chunks(cap) {
                        self.ui(MiniLiveOutput::Audio {
                            pcm: chunk.to_vec(),
                            sample_rate,
                        })
                        .await?;
                    }
                }
            }
            ServerEvent::TextDelta(text) => {
                self.ui(MiniLiveOutput::LiveCaption(text.clone())).await?;
                self.queue(ServerEvent::TextDelta(text))?;
            }
            ServerEvent::InputTranscript(text) => {
                self.ui(MiniLiveOutput::InputTranscript(text.clone()))
                    .await?;
                self.queue(ServerEvent::InputTranscript(text))?;
            }
            ServerEvent::ReasoningDelta(text) => self.queue(ServerEvent::ReasoningDelta(text))?,
            ServerEvent::Listening => {
                self.natural_end = true;
            }
            ServerEvent::SpeechEnded => {
                self.natural_end = true;
            }
            ServerEvent::ToolResultConsumed { call_id } => {
                if !self.awaiting_consumption.remove(&call_id) {
                    return Err(Error::Protocol(
                        "unexpected live tool result acknowledgment",
                    ));
                }
            }
            ServerEvent::ToolCall(call) => {
                if self.unit_calls.len()
                    + self.pending_calls.len()
                    + self.awaiting_consumption.len()
                    >= MAX_PENDING_CALLS
                {
                    return Err(Error::Protocol("live tool-call backlog exhausted"));
                }
                self.unit_calls.push(call);
            }
            ServerEvent::UnitCommitted => {
                if !self.inflight {
                    return Err(Error::Protocol("live unit committed without pending input"));
                }
                self.inflight = false;
                self.capture_idle_deadline = Instant::now() + CAPTURE_IDLE_TIMEOUT;
                if !self.unit_calls.is_empty() {
                    for call in std::mem::take(&mut self.unit_calls) {
                        if !self.pending_calls.insert(call.id.clone()) {
                            return Err(Error::Protocol("duplicate committed live tool call"));
                        }
                        self.queue(ServerEvent::ToolCall(call))?;
                    }
                    self.queue(ServerEvent::UnitCommitted)?;
                }
            }
            // There is no response.done in the upstream FC unit protocol.
            ServerEvent::ResponseDone { .. } => {
                return Err(Error::Protocol(
                    "unexpected half-duplex completion in MiniCPM FC",
                ));
            }
            ServerEvent::Closed => return Err(Error::Closed),
            ServerEvent::Error(_) => {
                return Err(Error::Protocol("MiniCPM reported a live session error"));
            }
            ServerEvent::Usage(usage) => self.queue(ServerEvent::Usage(usage))?,
        }
        Ok(())
    }

    async fn ui(&self, event: MiniLiveOutput) -> Result<(), Error> {
        tokio::select! {
            biased;
            _=self.cancel.cancelled()=>Err(Error::Cancelled),
            result=tokio::time::timeout(OUTPUT_TIMEOUT,self.output.send(event))=>{
                result.map_err(|_| Error::Timeout)?.map_err(|_| Error::Closed)
            }
        }
    }

    fn queue(&mut self, event: ServerEvent) -> Result<(), Error> {
        // Adjacent text segments coalesce if the consumer is executing a
        // tool, preserving order while preventing one queue slot per token.
        if let Some(last) = self.backlog.back_mut() {
            let merge = match (last, &event) {
                (ServerEvent::TextDelta(a), ServerEvent::TextDelta(b))
                | (ServerEvent::ReasoningDelta(a), ServerEvent::ReasoningDelta(b)) => {
                    if a.len() + b.len() > MAX_TEXT_BACKLOG {
                        return Err(Error::Protocol("live text backlog exhausted"));
                    }
                    a.push_str(b);
                    true
                }
                _ => false,
            };
            if merge {
                return Ok(());
            }
        }
        if self.backlog.len() >= BACKLOG_BOUND {
            return Err(Error::Protocol(
                "live harness backlog exhausted; session stopped",
            ));
        }
        self.backlog.push_back(event);
        Ok(())
    }

    fn flush_backlog(&mut self) -> Result<(), Error> {
        while let Some(event) = self.backlog.pop_front() {
            match self.events.try_send(event) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(event)) => {
                    self.backlog.push_front(event);
                    break;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return Err(Error::Closed),
            }
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<(), Error> {
        // Explicit application-level close, but a dead server cannot delay
        // UI teardown indefinitely. The actor drops the socket on return.
        match tokio::time::timeout(
            Duration::from_secs(2),
            self.session.send(ClientEvent::Close),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(Error::Timeout),
        }
        self.queue(ServerEvent::Closed)?;
        while let Some(event) = self.backlog.pop_front() {
            tokio::select! {
                biased;
                _=self.cancel.cancelled()=>return Err(Error::Cancelled),
                result=tokio::time::timeout(OUTPUT_TIMEOUT,self.events.send(event))=>{
                    result.map_err(|_| Error::Timeout)?.map_err(|_| Error::Closed)?;
                }
            }
        }
        Ok(())
    }
}
