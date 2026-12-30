//! Explicit, opt-in local audio I/O for the conversation interface.
//!
//! The wire representation is mono signed PCM16. The device backend is
//! optional: ordinary text builds do not need ALSA, CoreAudio or WASAPI.
//! There is no external speech recognizer, synthesizer, file or network I/O.
//! The caller chooses when to open a stream and must handle flow-control
//! errors; neither microphone input nor speaker output is opened here by
//! enumerating devices or constructing a PCM frame.

/// Whether this binary includes native device I/O. Not a device probe.
pub const AUDIO_FEATURE_ENABLED: bool = cfg!(feature = "omni-audio");

pub const CAPTURE_RATE: u32 = 16_000;
pub const CAPTURE_FRAME_MS: u32 = 20;
pub const CAPTURE_FRAME_SAMPLES: usize = (CAPTURE_RATE * CAPTURE_FRAME_MS / 1_000) as usize;
/// Limit a single decoded event to two seconds of audio at its declared rate.
pub const MAX_FRAME_SECONDS: usize = 2;
const MIN_RATE: u32 = 8_000;
const MAX_RATE: u32 = 192_000;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AudioLevel {
    pub rms: f32,
    pub peak: f32,
    /// Real-time 4-band spectral RMS (low, low-mid, high-mid, high) derived
    /// directly from the same PCM samples via a zero-allocation 1-pole bank.
    pub bands: [f32; 4],
}

impl AudioLevel {
    pub fn from_pcm(samples: &[i16]) -> Self {
        let mut meter = Meter::default();
        for &sample in samples {
            meter.push(sample);
        }
        meter.level()
    }
}

#[derive(Default)]
struct Meter {
    squares: f64,
    peak: u32,
    count: usize,
    lp1: f64,
    lp2: f64,
    lp3: f64,
    band_squares: [f64; 4],
}

impl Meter {
    fn push(&mut self, sample: i16) {
        let magnitude = i32::from(sample).unsigned_abs();
        self.peak = self.peak.max(magnitude);
        let normalized = f64::from(sample) / 32_768.0;
        self.squares += normalized * normalized;
        self.lp1 += 0.08 * (normalized - self.lp1);
        self.lp2 += 0.24 * (normalized - self.lp2);
        self.lp3 += 0.52 * (normalized - self.lp3);
        let bands = [
            self.lp1,
            self.lp2 - self.lp1,
            self.lp3 - self.lp2,
            normalized - self.lp3,
        ];
        for (acc, value) in self.band_squares.iter_mut().zip(bands) {
            *acc += value * value;
        }
        self.count += 1;
    }

    fn level(&self) -> AudioLevel {
        if self.count == 0 {
            return AudioLevel::default();
        }
        let inv = 1.0 / self.count as f64;
        let bands = self
            .band_squares
            .map(|sq| (sq * inv).sqrt().clamp(0.0, 1.0) as f32);
        AudioLevel {
            rms: (self.squares * inv).sqrt() as f32,
            peak: self.peak as f32 / 32_768.0,
            bands,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct PcmFrame {
    pub sample_rate: u32,
    pub samples: Vec<i16>,
}

impl std::fmt::Debug for PcmFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PcmFrame")
            .field("sample_rate", &self.sample_rate)
            .field("sample_count", &self.samples.len())
            .finish_non_exhaustive()
    }
}

fn check_rate(sample_rate: u32) -> Result<(), AudioError> {
    if !(MIN_RATE..=MAX_RATE).contains(&sample_rate) {
        return Err(AudioError::InvalidPcm("unsupported sample rate"));
    }
    Ok(())
}

impl PcmFrame {
    /// For an already validated frame, preserve the owned allocation when
    /// it fits in one playback chunk. Large packets keep exact boundaries.
    pub(crate) fn into_playback_chunks(self, mut push: impl FnMut(Self)) {
        let chunk_len = (self.sample_rate as usize / 10).max(1);
        if self.samples.len() <= chunk_len {
            push(self);
        } else {
            for samples in self.samples.chunks(chunk_len) {
                push(Self {
                    sample_rate: self.sample_rate,
                    samples: samples.to_vec(),
                });
            }
        }
    }

    pub fn new(sample_rate: u32, samples: Vec<i16>) -> Result<Self, AudioError> {
        let frame = Self {
            sample_rate,
            samples,
        };
        frame.validate()?;
        Ok(frame)
    }

    pub fn validate(&self) -> Result<(), AudioError> {
        check_rate(self.sample_rate)?;
        if self.samples.is_empty()
            || self.samples.len() > self.sample_rate as usize * MAX_FRAME_SECONDS
        {
            return Err(AudioError::InvalidPcm("empty or oversized audio frame"));
        }
        Ok(())
    }

    /// Validate lengths before allocating or decoding.
    pub fn from_le_bytes(sample_rate: u32, bytes: &[u8]) -> Result<Self, AudioError> {
        check_rate(sample_rate)?;
        if bytes.is_empty()
            || !bytes.len().is_multiple_of(2)
            || bytes.len() > sample_rate as usize * MAX_FRAME_SECONDS * 2
        {
            return Err(AudioError::InvalidPcm(
                "empty, odd-length or oversized PCM16 frame",
            ));
        }
        Self::new(
            sample_rate,
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(i16::from_le_bytes)
                .collect(),
        )
    }

    pub fn to_le_bytes(&self) -> Result<Vec<u8>, AudioError> {
        self.validate()?;
        Ok(self
            .samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect())
    }

    pub fn level(&self) -> AudioLevel {
        AudioLevel::from_pcm(&self.samples)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceDirection {
    Input,
    Output,
}

impl std::fmt::Display for DeviceDirection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Input => "input",
            Self::Output => "output",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioDevice {
    /// Exact display name; duplicate names are rejected when explicitly selected.
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioError {
    FeatureDisabled,
    DeviceUnavailable(DeviceDirection),
    DeviceNotFound(DeviceDirection, String),
    AmbiguousDevice(DeviceDirection, String),
    Device(String),
    InvalidPcm(&'static str),
    RateMismatch { expected: u32, actual: u32 },
    CaptureOverflow,
    BufferFull,
    Stopped,
    StartupTimeout,
    ShutdownTimeout,
}

impl std::fmt::Display for AudioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FeatureDisabled => {
                f.write_str("native audio is not compiled in; build with --features omni-audio")
            }
            Self::DeviceUnavailable(direction) => write!(
                f,
                "no default audio {direction} device; select an available device"
            ),
            Self::DeviceNotFound(direction, name) => {
                write!(f, "audio {direction} device {name:?} not found")
            }
            Self::AmbiguousDevice(direction, name) => write!(
                f,
                "audio {direction} device name {name:?} is ambiguous; select the default or rename it"
            ),
            Self::Device(error) => write!(f, "audio device error: {error}"),
            Self::InvalidPcm(reason) => write!(f, "invalid PCM16 audio: {reason}"),
            Self::RateMismatch { expected, actual } => write!(
                f,
                "audio sample rate mismatch: expected {expected} Hz, got {actual} Hz"
            ),
            Self::CaptureOverflow => {
                f.write_str("microphone input consumer fell behind; recording has stopped")
            }
            Self::BufferFull => f.write_str(
                "speaker audio queue is full; retry when space is available or interrupt playback",
            ),
            Self::Stopped => f.write_str("audio stream is stopped"),
            Self::StartupTimeout => f.write_str("timed out opening audio device"),
            Self::ShutdownTimeout => {
                f.write_str("audio device did not acknowledge closure in time")
            }
        }
    }
}

impl std::error::Error for AudioError {}

pub(crate) mod dsp {
    #[cfg(any(feature = "omni-audio", test))]
    use super::CAPTURE_FRAME_SAMPLES;
    use super::{AudioError, check_rate};
    #[cfg(any(feature = "omni-audio", test))]
    use std::collections::VecDeque;

    /// A streaming, rational-clock speech resampler. Rate conversion never
    /// resets at a device callback boundary; downsampling uses a weighted box
    /// filter rather than dropping samples, upsampling interpolates linearly.
    /// This is not a high-order music resampler. At most one initial source
    /// sample of latency is needed for interpolation.
    #[derive(Clone)]
    pub(crate) struct Resampler {
        input_rate: u32,
        output_rate: u32,
        phase: u32,
        accumulated: f64,
        previous: Option<f32>,
    }

    impl Resampler {
        pub(crate) fn new(input_rate: u32, output_rate: u32) -> Result<Self, AudioError> {
            check_rate(input_rate)?;
            check_rate(output_rate)?;
            Ok(Self {
                input_rate,
                output_rate,
                phase: 0,
                accumulated: 0.0,
                previous: None,
            })
        }

        #[cfg(feature = "omni-audio")]
        pub(super) fn is_passthrough(&self) -> bool {
            self.input_rate == self.output_rate
        }

        /// Exact number of destination samples for the next source frame,
        /// including the current fractional clock and interpolation history.
        pub(crate) fn output_len(&self, input_len: usize) -> usize {
            let input_len = input_len as u64;
            let input_rate = u64::from(self.input_rate);
            let output_rate = u64::from(self.output_rate);
            let phase = u64::from(self.phase);
            if self.input_rate == self.output_rate {
                input_len as usize
            } else if self.input_rate > self.output_rate {
                ((phase + input_len * output_rate) / input_rate) as usize
            } else {
                let intervals = input_len.saturating_sub(u64::from(self.previous.is_none()));
                (intervals * output_rate)
                    .saturating_sub(phase)
                    .div_ceil(input_rate) as usize
            }
        }

        #[cfg(any(feature = "omni-audio", test))]
        pub(super) fn reset(&mut self) {
            self.phase = 0;
            self.accumulated = 0.0;
            self.previous = None;
        }

        pub(crate) fn push(&mut self, sample: f32, mut emit: impl FnMut(f32)) {
            let sample = if sample.is_finite() {
                sample.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            if self.input_rate == self.output_rate {
                emit(sample);
            } else if self.input_rate > self.output_rate {
                // Integrate each sample over its duration in integer ticks;
                // divide by the destination period to form the box-filtered
                // sample. No floating-point time accumulation / clock drift.
                let mut ticks = self.output_rate;
                while ticks != 0 {
                    let step = ticks.min(self.input_rate - self.phase);
                    self.accumulated += f64::from(sample) * f64::from(step);
                    self.phase += step;
                    ticks -= step;
                    if self.phase == self.input_rate {
                        emit((self.accumulated / f64::from(self.input_rate)) as f32);
                        self.phase = 0;
                        self.accumulated = 0.0;
                    }
                }
            } else if let Some(previous) = self.previous.replace(sample) {
                // Interpolate each output timestamp in this interval between
                // the two neighbouring source samples.
                while self.phase < self.output_rate {
                    let mix = self.phase as f32 / self.output_rate as f32;
                    emit(previous + (sample - previous) * mix);
                    self.phase += self.input_rate;
                }
                self.phase -= self.output_rate;
            }
        }
    }

    pub(crate) fn quantize(sample: f32) -> i16 {
        (sample.clamp(-1.0, 1.0) * 32_768.0).round() as i16
    }

    #[cfg(any(feature = "omni-audio", test))]
    pub(super) struct CaptureFramer {
        frame: [i16; CAPTURE_FRAME_SAMPLES],
        filled: usize,
    }

    #[cfg(any(feature = "omni-audio", test))]
    impl Default for CaptureFramer {
        fn default() -> Self {
            Self {
                frame: [0; CAPTURE_FRAME_SAMPLES],
                filled: 0,
            }
        }
    }

    #[cfg(any(feature = "omni-audio", test))]
    impl CaptureFramer {
        pub(super) fn take_partial(&mut self) -> Vec<i16> {
            let tail = self.frame[..self.filled].to_vec();
            self.filled = 0;
            tail
        }

        pub(super) fn push(&mut self, sample: f32) -> Option<[i16; CAPTURE_FRAME_SAMPLES]> {
            self.frame[self.filled] = quantize(sample);
            self.filled += 1;
            if self.filled == CAPTURE_FRAME_SAMPLES {
                self.filled = 0;
                Some(self.frame)
            } else {
                None
            }
        }
    }

    /// Fixed-size queue measured in sample frames, not in variable-size
    /// network packets. An oversized enqueue fails atomically.
    #[cfg(any(feature = "omni-audio", test))]
    pub(super) struct PlaybackQueue {
        samples: VecDeque<i16>,
        capacity: usize,
    }

    #[cfg(any(feature = "omni-audio", test))]
    impl PlaybackQueue {
        pub(super) fn new(capacity: usize) -> Self {
            Self {
                samples: VecDeque::with_capacity(capacity),
                capacity,
            }
        }

        pub(super) fn can_append(&self, count: usize) -> bool {
            count <= self.capacity - self.samples.len()
        }

        pub(super) fn append(&mut self, samples: &[i16]) -> Result<(), AudioError> {
            if !self.can_append(samples.len()) {
                return Err(AudioError::BufferFull);
            }
            self.samples.extend(samples);
            Ok(())
        }

        pub(super) fn pop(&mut self) -> Option<i16> {
            self.samples.pop_front()
        }

        pub(super) fn clear(&mut self) {
            self.samples.clear();
        }

        pub(super) fn len(&self) -> usize {
            self.samples.len()
        }
    }
}

#[cfg(feature = "omni-audio")]
#[path = "audio_native.rs"]
mod backend;

#[cfg(not(feature = "omni-audio"))]
mod backend {
    use super::*;
    use tokio_util::sync::CancellationToken;

    pub fn list_devices(_: DeviceDirection) -> Result<Vec<AudioDevice>, AudioError> {
        Err(AudioError::FeatureDisabled)
    }

    /// Stub type for a text-only build. Construction always fails explicitly.
    pub struct Capture {
        _private: (),
    }

    impl Capture {
        pub fn start(_: Option<&str>) -> Result<Self, AudioError> {
            Err(AudioError::FeatureDisabled)
        }
        pub fn start_cancellable(
            _: Option<&str>,
            _: CancellationToken,
        ) -> Result<Self, AudioError> {
            Err(AudioError::FeatureDisabled)
        }
        pub fn try_recv(&mut self) -> Result<Option<PcmFrame>, AudioError> {
            Err(AudioError::FeatureDisabled)
        }
        pub fn finish(self) -> Result<Vec<PcmFrame>, AudioError> {
            Err(AudioError::FeatureDisabled)
        }
        pub fn stop(self) {}
    }

    pub struct Playback {
        _private: (),
    }

    impl Playback {
        pub fn start(_: Option<&str>, _: u32) -> Result<Self, AudioError> {
            Err(AudioError::FeatureDisabled)
        }
        pub fn start_cancellable(
            _: Option<&str>,
            _: u32,
            _: CancellationToken,
        ) -> Result<Self, AudioError> {
            Err(AudioError::FeatureDisabled)
        }
        pub fn enqueue(&mut self, _: PcmFrame) -> Result<(), AudioError> {
            Err(AudioError::FeatureDisabled)
        }
        pub fn can_enqueue(&self, _: &PcmFrame) -> Result<bool, AudioError> {
            Err(AudioError::FeatureDisabled)
        }
        pub fn sample_rate(&self) -> u32 {
            // A text-only build cannot instantiate this private-field type.
            0
        }
        pub fn check(&mut self) -> Result<(), AudioError> {
            Err(AudioError::FeatureDisabled)
        }
        pub fn clear(&mut self) {}
        pub fn level(&self) -> AudioLevel {
            AudioLevel::default()
        }
        pub fn queued_samples(&self) -> usize {
            0
        }
        pub fn is_idle(&self) -> bool {
            true
        }
        pub fn stop(self) {}
    }
}

pub use backend::{Capture, Playback, list_devices};

#[cfg(test)]
mod tests {
    use super::{dsp::*, *};

    #[test]
    fn playback_chunks_reuse_small_packets_and_preserve_large_packets() {
        for n in [1_usize, 480, 2400, 2401, 9601] {
            let samples: Vec<_> = (0..n).map(|i| (i as i16).wrapping_mul(13)).collect();
            let frame = PcmFrame::new(24_000, samples.clone()).unwrap();
            let original_buffer = frame.samples.as_ptr();
            let mut out = Vec::new();
            frame.into_playback_chunks(|chunk| out.push(chunk));
            assert_eq!(out.len(), n.div_ceil(2400));
            assert!(
                out.iter()
                    .all(|c| c.sample_rate == 24_000 && c.samples.len() <= 2400)
            );
            assert!(out.iter().flat_map(|c| c.samples.iter()).eq(&samples));
            if n <= 2400 {
                assert_eq!(out[0].samples.as_ptr(), original_buffer);
            }
        }
    }

    #[test]
    fn pcm_le_round_trip_and_limits() {
        let frame = PcmFrame::new(16_000, vec![i16::MIN, -1, 0, 1, i16::MAX]).unwrap();
        let bytes = frame.to_le_bytes().unwrap();
        assert_eq!(bytes, [0, 128, 255, 255, 0, 0, 1, 0, 255, 127]);
        assert_eq!(PcmFrame::from_le_bytes(16_000, &bytes).unwrap(), frame);
        assert!(PcmFrame::from_le_bytes(16_000, &[1]).is_err());
        assert!(PcmFrame::from_le_bytes(16_000, &[]).is_err());
        assert!(PcmFrame::from_le_bytes(u32::MAX, &[0, 0]).is_err());
        assert!(PcmFrame::from_le_bytes(16_000, &vec![0; 64_002]).is_err());
        assert!(
            PcmFrame {
                sample_rate: 0,
                samples: vec![0]
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn meters_are_real_normalized_pcm() {
        assert_eq!(AudioLevel::from_pcm(&[]), AudioLevel::default());
        assert_eq!(AudioLevel::from_pcm(&[0; 8]), AudioLevel::default());
        let meter = AudioLevel::from_pcm(&[i16::MIN, 0]);
        assert_eq!(meter.peak, 1.0);
        assert!((meter.rms - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
    }

    #[test]
    fn capture_frames_are_fixed_20ms_and_clip() {
        let mut framer = CaptureFramer::default();
        for _ in 0..CAPTURE_FRAME_SAMPLES - 1 {
            assert!(framer.push(0.5).is_none());
        }
        let frame = framer.push(-1.0).unwrap();
        assert!(frame[..frame.len() - 1].iter().all(|&v| v == 16_384));
        assert_eq!(frame[frame.len() - 1], i16::MIN);
        assert!(framer.push(0.0).is_none());
        assert!(framer.push(-0.25).is_none());
        assert_eq!(framer.take_partial(), [0, -8192]);
        assert!(framer.take_partial().is_empty());
    }

    #[test]
    fn resampler_downsamples_box_and_preserves_fractional_clock() {
        let mut resampler = Resampler::new(48_000, 16_000).unwrap();
        let mut output = Vec::new();
        for sample in [1.0, -1.0, 0.0, 0.5, 0.5, 0.5] {
            resampler.push(sample, |v| output.push(v));
        }
        assert_eq!(output, [0.0, 0.5]);

        let mut resampler = Resampler::new(44_100, 16_000).unwrap();
        let mut output = Vec::new();
        // Irregular callback boundaries do not reset the sample clock.
        for size in [17, 8_000, 21, 36_062] {
            for _ in 0..size {
                resampler.push(0.5, |v| output.push(v));
            }
        }
        assert_eq!(output.len(), 16_000);
        assert!(output.iter().all(|&v| v == 0.5));
    }

    #[test]
    fn resampler_upsamples_continuously_and_reset_drops_previous_sample() {
        let mut resampler = Resampler::new(24_000, 48_000).unwrap();
        let mut output = Vec::new();
        for sample in [0.0, 1.0, 0.0] {
            resampler.push(sample, |v| output.push(v));
        }
        assert_eq!(output, [0.0, 0.5, 1.0, 0.5]);
        output.clear();
        resampler.reset();
        resampler.push(-1.0, |v| output.push(v));
        resampler.push(-1.0, |v| output.push(v));
        assert_eq!(output, [-1.0, -1.0]);
    }

    #[test]
    fn resampler_prediction_matches_actual_output_at_every_boundary() {
        for (input, output) in [
            (16_000, 16_000),
            (44_100, 16_000),
            (16_000, 44_100),
            (24_000, 192_000),
            (192_000, 8_000),
        ] {
            let mut resampler = Resampler::new(input, output).unwrap();
            for count in [0, 1, 2, 17, 320, 1_101, 1, 0, 309] {
                let predicted = resampler.output_len(count);
                let mut observed = 0;
                for _ in 0..count {
                    resampler.push(0.25, |_| observed += 1);
                }
                assert_eq!(predicted, observed, "{input} -> {output}, frame={count}");
            }
        }
    }

    #[test]
    fn resampler_sanitizes_nonfinite_and_saturates_pcm() {
        let mut resampler = Resampler::new(16_000, 16_000).unwrap();
        let mut output = Vec::new();
        for sample in [f32::NAN, f32::INFINITY, 2.0, -2.0] {
            resampler.push(sample, |v| output.push(quantize(v)));
        }
        assert_eq!(output, [0, 0, i16::MAX, i16::MIN]);
    }

    #[test]
    fn playback_queue_backpressure_is_atomic_and_clear_discards_tail() {
        let mut queue = PlaybackQueue::new(4);
        queue.append(&[1, 2, 3]).unwrap();
        assert!(queue.can_append(1));
        assert!(!queue.can_append(2));
        assert_eq!(queue.append(&[4, 5]), Err(AudioError::BufferFull));
        assert_eq!(queue.len(), 3);
        assert_eq!(queue.pop(), Some(1));
        queue.append(&[4, 5]).unwrap();
        assert_eq!(queue.pop(), Some(2));
        queue.clear();
        assert_eq!(queue.len(), 0);
        assert_eq!(queue.pop(), None);
        queue.append(&[6]).unwrap();
        assert_eq!(queue.pop(), Some(6));
    }

    #[cfg(not(feature = "omni-audio"))]
    #[test]
    fn text_only_build_reports_no_audio_instead_of_faking_capture() {
        assert!(matches!(
            Capture::start(None),
            Err(AudioError::FeatureDisabled)
        ));
        assert!(matches!(
            Playback::start(None, 24_000),
            Err(AudioError::FeatureDisabled)
        ));
        assert_eq!(
            list_devices(DeviceDirection::Input),
            Err(AudioError::FeatureDisabled)
        );
    }

    #[test]
    fn handles_can_be_owned_by_async_session_tasks() {
        fn require_send<T: Send>() {}
        require_send::<Capture>();
        require_send::<Playback>();
    }

    #[test]
    fn meter_extracts_distinct_four_band_spectral_energy_and_zero_on_silence() {
        let mut silence = Meter::default();
        for _ in 0..320 {
            silence.push(0);
        }
        assert_eq!(silence.level(), AudioLevel::default());

        let mut low = Meter::default();
        for i in 0..320 {
            let phase = (i as f32) * std::f32::consts::TAU * 200.0 / 16_000.0;
            low.push((phase.sin() * 24_000.0) as i16);
        }
        let low_level = low.level();
        assert!(low_level.rms > 0.3);
        assert!(
            low_level.bands[0] > low_level.bands[3] * 2.0,
            "low tone should concentrate energy in bass band: {:?}",
            low_level.bands
        );

        let mut high = Meter::default();
        for i in 0..320 {
            let sign = if i % 2 == 0 { 24_000 } else { -24_000 };
            high.push(sign);
        }
        let high_level = high.level();
        assert!(high_level.rms > 0.5);
        assert!(
            high_level.bands[3] > high_level.bands[0] * 4.0,
            "high tone should concentrate energy in treble band: {:?}",
            high_level.bands
        );
    }
}
