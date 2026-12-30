//! CPAL device boundary. Device handles live on dedicated threads: a TUI or
//! async request task may move Capture/Playback between workers without
//! requiring a native stream to implement Send.

use super::dsp::{CaptureFramer, PlaybackQueue, Resampler, quantize};
use super::*;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const START_TIMEOUT: Duration = Duration::from_secs(3);
const STOP_WAIT: Duration = Duration::from_millis(250);
const CHECK_INTERVAL: Duration = Duration::from_millis(20);
/// Up to 400 ms of unconsumed microphone audio; overrun fails closed.
// Allow two seconds of 20-ms frames (64 kB of PCM at 16 kHz mono).
// CPAL may legally deliver a whole period late or in a burst. This bounded
// queue absorbs short scheduling stalls without discarding speech.
const CAPTURE_QUEUE_FRAMES: usize = 100;
/// Bound total software playback delay, independent of incoming packet sizes.
const PLAYBACK_SECONDS: usize = 2;
const MAX_CHANNELS: u16 = 32;

fn device_error(error: impl std::fmt::Display) -> AudioError {
    AudioError::Device(error.to_string())
}

fn default_device(host: &cpal::Host, direction: DeviceDirection) -> Option<cpal::Device> {
    match direction {
        DeviceDirection::Input => host.default_input_device(),
        DeviceDirection::Output => host.default_output_device(),
    }
}

fn devices(host: &cpal::Host, direction: DeviceDirection) -> Result<Vec<cpal::Device>, AudioError> {
    Ok(match direction {
        DeviceDirection::Input => host.input_devices().map_err(device_error)?.collect(),
        DeviceDirection::Output => host.output_devices().map_err(device_error)?.collect(),
    })
}

/// Enumerate device names only. This never builds or starts a stream.
pub fn list_devices(direction: DeviceDirection) -> Result<Vec<AudioDevice>, AudioError> {
    let host = cpal::default_host();
    let default_name = default_device(&host, direction).and_then(|device| device.name().ok());
    let named: Vec<_> = devices(&host, direction)?
        .into_iter()
        .filter_map(|device| device.name().ok())
        .collect();
    let default_unique = default_name
        .as_ref()
        .is_some_and(|name| named.iter().filter(|candidate| *candidate == name).count() == 1);
    Ok(named
        .into_iter()
        .map(|name| AudioDevice {
            is_default: default_unique && default_name.as_ref() == Some(&name),
            name,
        })
        .collect())
}

fn select_device(
    direction: DeviceDirection,
    name: Option<&str>,
) -> Result<cpal::Device, AudioError> {
    let host = cpal::default_host();
    let Some(name) = name else {
        return default_device(&host, direction).ok_or(AudioError::DeviceUnavailable(direction));
    };
    let mut matched = devices(&host, direction)?
        .into_iter()
        .filter(|device| device.name().is_ok_and(|candidate| candidate == name));
    let device = matched
        .next()
        .ok_or_else(|| AudioError::DeviceNotFound(direction, name.into()))?;
    if matched.next().is_some() {
        return Err(AudioError::AmbiguousDevice(direction, name.into()));
    }
    Ok(device)
}

fn check_config(config: &cpal::StreamConfig) -> Result<(), AudioError> {
    check_rate(config.sample_rate.0)?;
    if config.channels == 0 || config.channels > MAX_CHANNELS {
        return Err(AudioError::Device("unsupported channel count".into()));
    }
    Ok(())
}

struct StreamLifetime {
    stopped: AtomicBool,
    cancel: CancellationToken,
}

impl StreamLifetime {
    fn new(cancel: CancellationToken) -> Self {
        Self {
            stopped: AtomicBool::new(false),
            cancel,
        }
    }

    fn is_stopped(&self) -> bool {
        if self.stop_requested() || self.cancel.is_cancelled() {
            self.stop();
            true
        } else {
            false
        }
    }

    // CancellationToken::is_cancelled() takes an internal mutex; use it at
    // callback boundaries, not once per PCM sample. The owner thread polls
    // it and publishes the atomic flag, and the consumer checks the actual
    // token before delivering any captured frame.
    fn stop_requested(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn check(&self) -> Result<(), AudioError> {
        if self.is_stopped() {
            Err(AudioError::Stopped)
        } else {
            Ok(())
        }
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
    }
}

struct AudioThread {
    stopped: Arc<StreamLifetime>,
    wake: mpsc::Sender<()>,
    done: mpsc::Receiver<()>,
    join: Option<thread::JoinHandle<()>>,
}

impl AudioThread {
    fn shutdown(&mut self) -> Result<(), AudioError> {
        if self.join.is_none() {
            return Ok(());
        }
        // The callbacks check this before accepting/outputting any PCM. Even
        // if an OS audio API hangs while releasing a stream, no additional
        // microphone chunks may be forwarded after this handle is dropped.
        self.stopped.stop();
        let _ = self.wake.send(());
        let done = self.done.recv_timeout(STOP_WAIT);
        // A platform API may be stuck in open/close. Detach the thread rather
        // than block the UI, but report the timeout on a committing stop.
        if let Some(join) = self.join.take()
            && !matches!(done, Err(mpsc::RecvTimeoutError::Timeout))
        {
            join.join().map_err(|_| AudioError::Stopped)?;
            return Ok(());
        }
        Err(AudioError::ShutdownTimeout)
    }
}

impl Drop for AudioThread {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn launch<T, F>(
    name: &str,
    cancel: CancellationToken,
    setup: F,
) -> Result<(AudioThread, T), AudioError>
where
    T: Send + 'static,
    F: FnOnce(Arc<StreamLifetime>) -> Result<(cpal::Stream, T), AudioError> + Send + 'static,
{
    let stopped = Arc::new(StreamLifetime::new(cancel));
    stopped.check()?;
    let thread_stop = stopped.clone();
    let (wake_tx, wake_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let join = thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            match setup(thread_stop.clone()) {
                Ok((stream, state)) if !thread_stop.is_stopped() => {
                    match stream.play() {
                        Ok(()) => {
                            if ready_tx.send(Ok(state)).is_ok() {
                                // Also observe capture backpressure/device
                                // faults signalled by a callback.
                                while !thread_stop.is_stopped() {
                                    if wake_rx.recv_timeout(CHECK_INTERVAL)
                                        != Err(mpsc::RecvTimeoutError::Timeout)
                                    {
                                        break;
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            let _ = ready_tx.send(Err(device_error(error)));
                        }
                    }
                    thread_stop.stop();
                    drop(stream);
                }
                Ok(_) => {
                    let _ = ready_tx.send(Err(AudioError::Stopped));
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                }
            }
            thread_stop.stop();
            let _ = done_tx.send(());
        })
        .map_err(device_error)?;
    let worker = AudioThread {
        stopped,
        wake: wake_tx,
        done: done_rx,
        join: Some(join),
    };
    // An OS permission dialog or stalled audio server must not indefinitely
    // block the UI. Dropping the worker signals the eventual setup to abort;
    // the thread checks the flag before starting, and the callbacks check it
    // again before consuming/producing PCM.
    let started = Instant::now();
    loop {
        if worker.stopped.cancel.is_cancelled() {
            return Err(AudioError::Stopped);
        }
        let remaining = START_TIMEOUT.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(AudioError::StartupTimeout);
        }
        match ready_rx.recv_timeout(remaining.min(CHECK_INTERVAL)) {
            Ok(result) => {
                let state = result?;
                // A backend fault can stop its callback just after play();
                // the typed state owns the detailed fault. Only user
                // cancellation takes precedence over returning that state.
                if worker.stopped.cancel.is_cancelled() {
                    return Err(AudioError::Stopped);
                }
                return Ok((worker, state));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(AudioError::Stopped),
        }
    }
}

#[derive(Default)]
struct Fault {
    overflow: AtomicBool,
    device: Mutex<Option<String>>,
}

impl Fault {
    fn record(&self, error: cpal::StreamError, stopped: &StreamLifetime) {
        let mut fault = self
            .device
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if fault.is_none() {
            *fault = Some(error.to_string());
        }
        stopped.stop();
    }

    fn check_failure(&self) -> Result<(), AudioError> {
        if self.overflow.load(Ordering::Acquire) {
            return Err(AudioError::CaptureOverflow);
        }
        if let Some(message) = self
            .device
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            return Err(AudioError::Device(message.clone()));
        }
        Ok(())
    }

    fn check(&self, stopped: &StreamLifetime) -> Result<(), AudioError> {
        self.check_failure()?;
        if stopped.is_stopped() {
            return Err(AudioError::Stopped);
        }
        Ok(())
    }
}

struct CaptureState {
    receiver: mpsc::Receiver<[i16; CAPTURE_FRAME_SAMPLES]>,
    fault: Arc<Fault>,
    framer: Arc<Mutex<CaptureFramer>>,
}

/// An explicitly started microphone. Drop or stop releases it; no data is
/// written to disk or sent to a provider by this type.
pub struct Capture {
    worker: AudioThread,
    state: CaptureState,
}

impl Capture {
    pub fn start(device: Option<&str>) -> Result<Self, AudioError> {
        Self::start_cancellable(device, CancellationToken::new())
    }

    pub fn start_cancellable(
        device: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<Self, AudioError> {
        let device = device.map(str::to_owned);
        let (worker, state) = launch("totality-microphone", cancel, move |stopped| {
            stopped.check()?;
            let device = select_device(DeviceDirection::Input, device.as_deref())?;
            stopped.check()?;
            let supported = device.default_input_config().map_err(device_error)?;
            let config = supported.config();
            check_config(&config)?;
            stopped.check()?;
            let (sender, receiver) = mpsc::sync_channel(CAPTURE_QUEUE_FRAMES);
            let fault = Arc::new(Fault::default());
            let framer = Arc::new(Mutex::new(CaptureFramer::default()));
            let stream = match supported.sample_format() {
                SampleFormat::I8 => input::<i8>(
                    &device,
                    &config,
                    sender,
                    stopped,
                    fault.clone(),
                    framer.clone(),
                ),
                SampleFormat::I16 => input::<i16>(
                    &device,
                    &config,
                    sender,
                    stopped,
                    fault.clone(),
                    framer.clone(),
                ),
                SampleFormat::I24 => input::<cpal::I24>(
                    &device,
                    &config,
                    sender,
                    stopped,
                    fault.clone(),
                    framer.clone(),
                ),
                SampleFormat::I32 => input::<i32>(
                    &device,
                    &config,
                    sender,
                    stopped,
                    fault.clone(),
                    framer.clone(),
                ),
                SampleFormat::I64 => input::<i64>(
                    &device,
                    &config,
                    sender,
                    stopped,
                    fault.clone(),
                    framer.clone(),
                ),
                SampleFormat::U8 => input::<u8>(
                    &device,
                    &config,
                    sender,
                    stopped,
                    fault.clone(),
                    framer.clone(),
                ),
                SampleFormat::U16 => input::<u16>(
                    &device,
                    &config,
                    sender,
                    stopped,
                    fault.clone(),
                    framer.clone(),
                ),
                SampleFormat::U32 => input::<u32>(
                    &device,
                    &config,
                    sender,
                    stopped,
                    fault.clone(),
                    framer.clone(),
                ),
                SampleFormat::U64 => input::<u64>(
                    &device,
                    &config,
                    sender,
                    stopped,
                    fault.clone(),
                    framer.clone(),
                ),
                SampleFormat::F32 => input::<f32>(
                    &device,
                    &config,
                    sender,
                    stopped,
                    fault.clone(),
                    framer.clone(),
                ),
                SampleFormat::F64 => input::<f64>(
                    &device,
                    &config,
                    sender,
                    stopped,
                    fault.clone(),
                    framer.clone(),
                ),
                format => Err(AudioError::Device(format!(
                    "unsupported input sample format {format:?}"
                ))),
            }?;
            Ok((
                stream,
                CaptureState {
                    receiver,
                    fault,
                    framer,
                },
            ))
        })?;
        state.fault.check(&worker.stopped)?;
        Ok(Self { worker, state })
    }

    /// Nonblocking receive. Overrun is a hard error rather than silently
    /// dropping speech or feeding stale audio into the model.
    pub fn try_recv(&mut self) -> Result<Option<PcmFrame>, AudioError> {
        self.state.fault.check(&self.worker.stopped)?;
        match self.state.receiver.try_recv() {
            Ok(samples) => {
                self.state.fault.check(&self.worker.stopped)?;
                Ok(Some(PcmFrame {
                    sample_rate: CAPTURE_RATE,
                    samples: samples.to_vec(),
                }))
            }
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(AudioError::Stopped),
        }
    }

    /// Stop microphone capture and obtain the unconsumed full frames plus the
    /// trailing partial frame. The callback is stopped before draining, so a
    /// normal push-to-talk commit cannot race one final callback.
    pub fn finish(mut self) -> Result<Vec<PcmFrame>, AudioError> {
        if self.worker.stopped.cancel.is_cancelled() {
            return Err(AudioError::Stopped);
        }
        self.worker.shutdown()?;
        self.state.fault.check_failure()?;
        if self.worker.stopped.cancel.is_cancelled() {
            return Err(AudioError::Stopped);
        }
        let mut frames: Vec<_> = self
            .state
            .receiver
            .try_iter()
            .map(|samples| PcmFrame {
                sample_rate: CAPTURE_RATE,
                samples: samples.to_vec(),
            })
            .collect();
        let tail = self
            .state
            .framer
            .lock()
            .map_err(device_error)?
            .take_partial();
        if !tail.is_empty() {
            frames.push(PcmFrame {
                sample_rate: CAPTURE_RATE,
                samples: tail,
            });
        }
        if self.worker.stopped.cancel.is_cancelled() {
            return Err(AudioError::Stopped);
        }
        Ok(frames)
    }

    /// Discard unconsumed capture without committing it to a model.
    pub fn stop(self) {
        drop(self);
    }
}

fn input<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    sender: mpsc::SyncSender<[i16; CAPTURE_FRAME_SAMPLES]>,
    stopped: Arc<StreamLifetime>,
    fault: Arc<Fault>,
    framer: Arc<Mutex<CaptureFramer>>,
) -> Result<cpal::Stream, AudioError>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let mut resampler = Resampler::new(config.sample_rate.0, CAPTURE_RATE)?;
    let channels = usize::from(config.channels);
    let error_stop = stopped.clone();
    let error_fault = fault.clone();
    device
        .build_input_stream(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                if stopped.is_stopped() {
                    return;
                }
                // Only the callback accesses the framer while active. Finish
                // joins before collecting the partial frame.
                let Ok(mut framer) = framer.try_lock() else {
                    fault.overflow.store(true, Ordering::Release);
                    stopped.stop();
                    return;
                };
                for frame in data.chunks_exact(channels) {
                    if stopped.stop_requested() {
                        break;
                    }
                    let sum: f32 = frame
                        .iter()
                        .map(|&value| {
                            let value = f32::from_sample(value);
                            if value.is_finite() {
                                value.clamp(-1.0, 1.0)
                            } else {
                                0.0
                            }
                        })
                        .sum();
                    resampler.push(sum / channels as f32, |value| {
                        if stopped.stop_requested() {
                            return;
                        }
                        if let Some(chunk) = framer.push(value) {
                            if stopped.is_stopped() {
                                return;
                            }
                            match sender.try_send(chunk) {
                                Ok(()) => {}
                                Err(mpsc::TrySendError::Full(_)) => {
                                    fault.overflow.store(true, Ordering::Release);
                                    stopped.stop();
                                }
                                Err(mpsc::TrySendError::Disconnected(_)) => {
                                    stopped.stop();
                                }
                            }
                        }
                    });
                }
            },
            move |error| error_fault.record(error, &error_stop),
            None,
        )
        .map_err(device_error)
}

struct OutputMeter {
    clock: Instant,
    level: AtomicU64,
    bands: AtomicU32,
    updated_ms: AtomicU64,
    /// Monotonic estimated playback end for the last submitted real ring
    /// buffer contents. This is not a guarantee from the hardware.
    until_ms: AtomicU64,
}

impl Default for OutputMeter {
    fn default() -> Self {
        Self {
            clock: Instant::now(),
            level: AtomicU64::new(0),
            bands: AtomicU32::new(0),
            updated_ms: AtomicU64::new(0),
            until_ms: AtomicU64::new(0),
        }
    }
}

impl OutputMeter {
    fn now_ms(&self) -> u64 {
        self.clock.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    fn update(&self, level: AudioLevel) {
        self.level.store(
            u64::from(level.rms.to_bits()) | (u64::from(level.peak.to_bits()) << 32),
            Ordering::Release,
        );
        let pack = |v: f32| -> u32 {
            let clamped = if v.is_finite() {
                v.clamp(0.0, 1.0)
            } else {
                0.0
            };
            u32::from((clamped * 255.0).round() as u8)
        };
        let packed = pack(level.bands[0])
            | (pack(level.bands[1]) << 8)
            | (pack(level.bands[2]) << 16)
            | (pack(level.bands[3]) << 24);
        self.bands.store(packed, Ordering::Release);
        self.updated_ms.store(self.now_ms(), Ordering::Release);
    }

    fn level(&self) -> AudioLevel {
        if self
            .now_ms()
            .saturating_sub(self.updated_ms.load(Ordering::Acquire))
            > 250
        {
            return AudioLevel::default();
        }
        let bits = self.level.load(Ordering::Acquire);
        let packed = self.bands.load(Ordering::Acquire);
        let unpack = |shift: u32| ((packed >> shift) & 0xff) as f32 / 255.0;
        AudioLevel {
            rms: f32::from_bits(bits as u32),
            peak: f32::from_bits((bits >> 32) as u32),
            bands: [unpack(0), unpack(8), unpack(16), unpack(24)],
        }
    }

    fn record_submitted(&self, duration: Duration) {
        let millis = duration.as_millis().min(u128::from(u64::MAX)) as u64;
        self.until_ms
            .fetch_max(self.now_ms().saturating_add(millis), Ordering::Release);
    }

    fn idle(&self) -> bool {
        self.now_ms() >= self.until_ms.load(Ordering::Acquire)
    }
}

struct PlaybackState {
    queue: Arc<Mutex<PlaybackQueue>>,
    meter: Arc<OutputMeter>,
    fault: Arc<Fault>,
    resampler: Resampler,
}

/// An explicitly opened speaker. The transport supplies decoded model PCM;
/// generation and speech synthesis are not part of this device boundary.
pub struct Playback {
    worker: AudioThread,
    state: PlaybackState,
    sample_rate: u32,
}

impl Playback {
    pub fn start(device: Option<&str>, sample_rate: u32) -> Result<Self, AudioError> {
        Self::start_cancellable(device, sample_rate, CancellationToken::new())
    }

    pub fn start_cancellable(
        device: Option<&str>,
        sample_rate: u32,
        cancel: CancellationToken,
    ) -> Result<Self, AudioError> {
        check_rate(sample_rate)?;
        let device = device.map(str::to_owned);
        let (worker, state) = launch("totality-speaker", cancel, move |stopped| {
            stopped.check()?;
            let device = select_device(DeviceDirection::Output, device.as_deref())?;
            stopped.check()?;
            let supported = device.default_output_config().map_err(device_error)?;
            let config = supported.config();
            check_config(&config)?;
            stopped.check()?;
            let device_rate = config.sample_rate.0;
            let queue = Arc::new(Mutex::new(PlaybackQueue::new(
                device_rate as usize * PLAYBACK_SECONDS,
            )));
            let meter = Arc::new(OutputMeter::default());
            let fault = Arc::new(Fault::default());
            let state = PlaybackState {
                queue,
                meter,
                fault,
                resampler: Resampler::new(sample_rate, device_rate)?,
            };
            let stream = match supported.sample_format() {
                SampleFormat::I8 => output::<i8>(&device, &config, stopped, &state),
                SampleFormat::I16 => output::<i16>(&device, &config, stopped, &state),
                SampleFormat::I24 => output::<cpal::I24>(&device, &config, stopped, &state),
                SampleFormat::I32 => output::<i32>(&device, &config, stopped, &state),
                SampleFormat::I64 => output::<i64>(&device, &config, stopped, &state),
                SampleFormat::U8 => output::<u8>(&device, &config, stopped, &state),
                SampleFormat::U16 => output::<u16>(&device, &config, stopped, &state),
                SampleFormat::U32 => output::<u32>(&device, &config, stopped, &state),
                SampleFormat::U64 => output::<u64>(&device, &config, stopped, &state),
                SampleFormat::F32 => output::<f32>(&device, &config, stopped, &state),
                SampleFormat::F64 => output::<f64>(&device, &config, stopped, &state),
                format => Err(AudioError::Device(format!(
                    "unsupported output sample format {format:?}"
                ))),
            }?;
            Ok((stream, state))
        })?;
        state.fault.check(&worker.stopped)?;
        Ok(Self {
            worker,
            state,
            sample_rate,
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Check for a device failure reported asynchronously by the backend.
    pub fn check(&mut self) -> Result<(), AudioError> {
        self.state.fault.check(&self.worker.stopped)
    }

    /// Check space before expensive frame conversion. The device only removes
    /// samples from this ring; no second producer shares the Playback handle.
    pub fn can_enqueue(&self, frame: &PcmFrame) -> Result<bool, AudioError> {
        self.state.fault.check(&self.worker.stopped)?;
        frame.validate()?;
        if frame.sample_rate != self.sample_rate {
            return Err(AudioError::RateMismatch {
                expected: self.sample_rate,
                actual: frame.sample_rate,
            });
        }
        let count = self.state.resampler.output_len(frame.samples.len());
        let queue = self.state.queue.lock().map_err(device_error)?;
        Ok(queue.can_append(count))
    }

    /// Queue without waiting for the speaker to consume a sample. No network
    /// frame can bypass the finite queue. Conversion occurs outside the
    /// in-memory queue lock; the device callback uses a nonblocking try_lock.
    /// If full, neither the ring nor the resampler clock advances.
    pub fn enqueue(&mut self, frame: PcmFrame) -> Result<(), AudioError> {
        if !self.can_enqueue(&frame)? {
            return Err(AudioError::BufferFull);
        }
        if self.state.resampler.is_passthrough() {
            // Preserve exact PCM and avoid an allocation/float conversion
            // when the model output already matches the selected device rate.
            self.check()?;
            return self
                .state
                .queue
                .lock()
                .map_err(device_error)?
                .append(&frame.samples);
        }
        let mut next = self.state.resampler.clone();
        let predicted = next.output_len(frame.samples.len());
        let mut converted = Vec::with_capacity(predicted);
        for sample in frame.samples {
            next.push(f32::from(sample) / 32_768.0, |value| {
                converted.push(quantize(value))
            });
        }
        self.check()?;
        let mut queue = self.state.queue.lock().map_err(device_error)?;
        queue.append(&converted)?;
        self.state.resampler = next;
        Ok(())
    }

    /// Flush any not-yet-submitted PCM and discard interpolation history.
    /// Samples already given to the OS/audio device cannot be recalled.
    pub fn clear(&mut self) {
        self.state
            .queue
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.state.resampler.reset();
        self.state.meter.update(AudioLevel::default());
    }

    pub fn level(&self) -> AudioLevel {
        if self.worker.stopped.is_stopped() {
            return AudioLevel::default();
        }
        self.state.meter.level()
    }

    /// Samples in the software queue at the selected hardware rate (not the
    /// model output rate). Excludes data already submitted to the device.
    pub fn queued_samples(&self) -> usize {
        self.state
            .queue
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }

    /// Best-effort drain status: the software queue is empty and the latest
    /// provider-reported playback timestamp plus written duration has elapsed.
    pub fn is_idle(&self) -> bool {
        // The callback holds the same lock until it publishes the new
        // playback deadline. Never observe empty before that publication.
        let queue = self
            .state
            .queue
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        queue.len() == 0 && self.state.meter.idle()
    }

    /// Drop queued data and release the stream. Use is_idle() before stopping
    /// for normal completion; interruption should stop immediately.
    pub fn stop(self) {
        drop(self);
    }
}

fn output<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    stopped: Arc<StreamLifetime>,
    state: &PlaybackState,
) -> Result<cpal::Stream, AudioError>
where
    T: SizedSample + FromSample<i16>,
{
    let queue = state.queue.clone();
    let meter = state.meter.clone();
    let fault = state.fault.clone();
    let error_stop = stopped.clone();
    let channels = usize::from(config.channels);
    let rate = config.sample_rate.0;
    device
        .build_output_stream(
            config,
            move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
                // Write every sample even on a stop or lock contention. Never
                // leave old data in a device buffer and never block its thread.
                if stopped.is_stopped() {
                    data.fill(T::EQUILIBRIUM);
                    meter.update(AudioLevel::default());
                    return;
                }
                let Ok(mut queue) = queue.try_lock() else {
                    data.fill(T::EQUILIBRIUM);
                    meter.update(AudioLevel::default());
                    return;
                };
                let mut stats = Meter::default();
                let mut real_frames = 0;
                for frame in data.chunks_mut(channels) {
                    let sample = if stopped.stop_requested() {
                        0
                    } else if let Some(sample) = queue.pop() {
                        real_frames += 1;
                        sample
                    } else {
                        0
                    };
                    stats.push(sample);
                    frame.fill(T::from_sample(sample));
                }
                // If an interrupt arrived while this buffer was being
                // filled, submit only silence, not its partly-written PCM.
                if stopped.is_stopped() {
                    data.fill(T::EQUILIBRIUM);
                    meter.update(AudioLevel::default());
                    return;
                }
                meter.update(stats.level());
                if real_frames > 0 {
                    let timestamp = info.timestamp();
                    let delay = timestamp
                        .playback
                        .duration_since(&timestamp.callback)
                        .unwrap_or_default()
                        .min(Duration::from_secs(5));
                    let period = Duration::from_secs_f64(real_frames as f64 / f64::from(rate));
                    // Round up milliseconds and add one small scheduling margin.
                    meter.record_submitted(delay + period + Duration::from_millis(20));
                }
            },
            move |error| fault.record(error, &error_stop),
            None,
        )
        .map_err(device_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_cancelled_stream_fails_before_opening_any_device() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(matches!(
            Capture::start_cancellable(None, cancel.clone()),
            Err(AudioError::Stopped)
        ));
        assert!(matches!(
            Playback::start_cancellable(None, 24_000, cancel),
            Err(AudioError::Stopped)
        ));
    }
}
