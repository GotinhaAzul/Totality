//! Explicitly selected local files for native realtime model input.
//!
//! This module performs decoding/validation only. It does not resolve model
//! instructions into paths, obtain media from other sources, or call a model.
//! The harness must check the selected backend's media capabilities and the
//! media endpoint trust policy before transmitting any returned bytes.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use super::audio::{
    CAPTURE_RATE, PcmFrame,
    dsp::{Resampler, quantize},
};
use super::image::{self, Format};

pub const MAX_AUDIO_SECONDS: u32 = 120;
const MAX_WAV_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_PNG_BYTES: usize = 2 * 1024 * 1024;
const MAX_PNG_SIDE: u32 = 4096;
const MAX_VIDEO_BYTES: usize = 128 * 1024 * 1024;
const MAX_DECODED_VIDEO_BYTES: usize = 32 * 1024 * 1024;
const MAX_PROBE_BYTES: usize = 64 * 1024;
const VIDEO_DECODE_TIMEOUT: Duration = Duration::from_secs(90);
/// Permit a small playable-container tail caused by audio codec padding or
/// the final video frame's timebase, not a missing whole second of media.
const AV_TAIL_TOLERANCE_MS: u32 = 250;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileMediaError {
    Io(String),
    Malformed(&'static str),
    Unsupported(&'static str),
    Limit(&'static str),
    Decode(&'static str),
    Cancelled,
    Timeout,
}

impl std::fmt::Display for FileMediaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "media file could not be read: {error}"),
            Self::Malformed(reason) => write!(f, "malformed media file: {reason}"),
            Self::Unsupported(reason) => write!(f, "unsupported media file: {reason}"),
            Self::Limit(reason) => write!(f, "media file exceeds configured limits: {reason}"),
            Self::Decode(reason) => write!(f, "media decoding failed: {reason}"),
            Self::Cancelled => f.write_str("media file decoding cancelled"),
            Self::Timeout => f.write_str("media file decoding timed out"),
        }
    }
}

impl std::error::Error for FileMediaError {}

fn check_seconds(max_seconds: u32) -> Result<(), FileMediaError> {
    if !(1..=MAX_AUDIO_SECONDS).contains(&max_seconds) {
        return Err(FileMediaError::Limit(
            "duration budget must be 1..=120 seconds",
        ));
    }
    Ok(())
}

fn open_regular(path: &Path, max_bytes: usize) -> Result<File, FileMediaError> {
    let map_error = |error: std::io::Error| FileMediaError::Io(error.to_string());
    let meta = std::fs::metadata(path).map_err(map_error)?;
    if !meta.is_file() {
        return Err(FileMediaError::Unsupported("select a regular local file"));
    }
    if meta.len() > max_bytes as u64 {
        return Err(FileMediaError::Limit("file size"));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // A file swapped for a FIFO between metadata/open must not hang the
    // harness. Regular file reads are unaffected by O_NONBLOCK.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(map_error)?;
    let meta = file.metadata().map_err(map_error)?;
    if !meta.is_file() {
        return Err(FileMediaError::Unsupported("select a regular local file"));
    }
    if meta.len() > max_bytes as u64 {
        return Err(FileMediaError::Limit("file size"));
    }
    Ok(file)
}

fn read_regular(path: &Path, max_bytes: usize) -> Result<Vec<u8>, FileMediaError> {
    checked_file_bytes(open_regular(path, max_bytes)?, max_bytes)
}

fn checked_file_bytes(file: File, max_bytes: usize) -> Result<Vec<u8>, FileMediaError> {
    let meta = file
        .metadata()
        .map_err(|error| FileMediaError::Io(error.to_string()))?;
    if !meta.is_file() {
        return Err(FileMediaError::Unsupported("select a regular local file"));
    }
    if meta.len() > max_bytes as u64 {
        return Err(FileMediaError::Limit("file size"));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| FileMediaError::Io(error.to_string()))?;
    if bytes.len() > max_bytes {
        return Err(FileMediaError::Limit("file grew beyond the size limit"));
    }
    Ok(bytes)
}

#[derive(Debug, Clone)]
pub struct WaveAudio {
    /// Native mono PCM16 at 16 kHz, each chunk no longer than one second.
    /// Last chunk is partial where the selected file ends mid-second.
    pub frames: Vec<PcmFrame>,
    pub original_sample_rate: u32,
    pub original_channels: u16,
    pub duration_ms: u64,
}

/// Read a PCM16 little-endian WAV file, downmix and resample to native input
/// PCM. No microphone or separate ASR model is involved. The explicit
/// duration/file-size limits apply before converting or sending audio.
/// Call on a worker thread rather than blocking the UI input loop.
pub fn load_wav_pcm16(path: &Path, max_seconds: u32) -> Result<WaveAudio, FileMediaError> {
    check_seconds(max_seconds)?;
    decode_wav(&read_regular(path, MAX_WAV_BYTES)?, max_seconds)
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn decode_wav(bytes: &[u8], max_seconds: u32) -> Result<WaveAudio, FileMediaError> {
    check_seconds(max_seconds)?;
    if bytes.len() > MAX_WAV_BYTES {
        return Err(FileMediaError::Limit("WAV file size"));
    }
    if bytes.get(..4) != Some(b"RIFF") || bytes.get(8..12) != Some(b"WAVE") {
        return Err(FileMediaError::Unsupported(
            "expected little-endian RIFF/WAVE",
        ));
    }
    let end = read_u32(bytes, 4)
        .and_then(|size| (size as usize).checked_add(8))
        .filter(|end| *end == bytes.len() && *end >= 12)
        .ok_or(FileMediaError::Malformed("inconsistent RIFF length"))?;
    let mut cursor = 12usize;
    let mut fmt = None;
    let mut data = None;
    while cursor < end {
        let header = bytes
            .get(cursor..cursor + 8)
            .ok_or(FileMediaError::Malformed("truncated WAV chunk header"))?;
        let len = read_u32(header, 4).unwrap_or_default() as usize;
        let start = cursor + 8;
        let body_end = start
            .checked_add(len)
            .filter(|end_chunk| *end_chunk <= end)
            .ok_or(FileMediaError::Malformed("truncated WAV chunk"))?;
        let chunk = &bytes[start..body_end];
        match &header[..4] {
            b"fmt " if fmt.is_none() => fmt = Some(chunk),
            b"data" if data.is_none() => data = Some(chunk),
            b"fmt " | b"data" => {
                return Err(FileMediaError::Malformed(
                    "duplicate audio format or data chunk",
                ));
            }
            _ => {}
        }
        // RIFF chunks with odd size are padded before the next chunk.
        cursor = body_end
            .checked_add(len & 1)
            .filter(|next| *next <= end)
            .ok_or(FileMediaError::Malformed("missing RIFF chunk padding"))?;
    }
    let fmt = fmt.ok_or(FileMediaError::Malformed("missing WAV format"))?;
    let data = data.ok_or(FileMediaError::Malformed("missing WAV data"))?;
    if fmt.len() < 16 {
        return Err(FileMediaError::Malformed("short PCM format"));
    }
    if read_u16(fmt, 0) != Some(1) || read_u16(fmt, 14) != Some(16) {
        return Err(FileMediaError::Unsupported(
            "only integer PCM16 WAV is supported",
        ));
    }
    let channels = read_u16(fmt, 2).unwrap_or_default();
    let rate = read_u32(fmt, 4).unwrap_or_default();
    if !(1..=8).contains(&channels) || !(8000..=192_000).contains(&rate) {
        return Err(FileMediaError::Unsupported(
            "WAV channel count or sample rate",
        ));
    }
    let align = channels * 2;
    if read_u16(fmt, 12) != Some(align) || read_u32(fmt, 8) != Some(rate * u32::from(align)) {
        return Err(FileMediaError::Malformed(
            "incorrect PCM block alignment or byte rate",
        ));
    }
    let align = usize::from(align);
    if data.is_empty() || !data.len().is_multiple_of(align) {
        return Err(FileMediaError::Malformed("empty or incomplete PCM samples"));
    }
    let source_frames = data.len() / align;
    if source_frames as u64 > u64::from(rate) * u64::from(max_seconds) {
        return Err(FileMediaError::Limit("WAV duration"));
    }
    let duration_ms = (source_frames as u64 * 1_000).div_ceil(u64::from(rate));
    // The common already-native WAV needs no float intermediate, resampler
    // or second PCM copy. Direct LE conversion preserves every sample.
    if rate == CAPTURE_RATE && channels == 1 {
        return Ok(WaveAudio {
            frames: data
                .chunks(CAPTURE_RATE as usize * 2)
                .map(|bytes| PcmFrame {
                    sample_rate: CAPTURE_RATE,
                    samples: bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .copied()
                        .map(i16::from_le_bytes)
                        .collect(),
                })
                .collect(),
            original_sample_rate: rate,
            original_channels: channels,
            duration_ms,
        });
    }
    let mut resampler = Resampler::new(rate, CAPTURE_RATE)
        .map_err(|_| FileMediaError::Unsupported("WAV sample rate"))?;
    let mut pcm =
        Vec::with_capacity(resampler.output_len(source_frames + usize::from(rate < CAPTURE_RATE)));
    let mut last = 0.0;
    for source in data.chunks_exact(align) {
        let sum: i32 = source
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&word| i32::from(i16::from_le_bytes(word)))
            .sum();
        last = sum as f32 / (f32::from(channels) * 32_768.0);
        resampler.push(last, |value| pcm.push(quantize(value)));
    }
    // File input has an exact end: repeat the last source value for the final
    // interpolation interval. Unlike a live device this does not wait for
    // another chunk or discard the last upsampled period.
    if rate < CAPTURE_RATE {
        resampler.push(last, |value| pcm.push(quantize(value)));
    }
    if pcm.is_empty() || pcm.len() > CAPTURE_RATE as usize * max_seconds as usize {
        return Err(FileMediaError::Malformed("no usable PCM after decoding"));
    }
    Ok(WaveAudio {
        frames: pcm
            .chunks(CAPTURE_RATE as usize)
            .map(|samples| PcmFrame {
                sample_rate: CAPTURE_RATE,
                samples: samples.to_vec(),
            })
            .collect(),
        original_sample_rate: rate,
        original_channels: channels,
        duration_ms,
    })
}

/// Parse one PNG container and return its exact byte boundary. The native
/// video unit accepts PNG only, so a JPEG/WebP is not mislabeled as PNG.
fn png_end(bytes: &[u8]) -> Result<usize, FileMediaError> {
    if bytes.get(..8) != Some(b"\x89PNG\r\n\x1a\n") {
        return Err(FileMediaError::Unsupported("expected PNG image"));
    }
    let mut offset = 8usize;
    let mut first = true;
    let mut seen_data = false;
    while offset < bytes.len() && offset < MAX_PNG_BYTES {
        let header = bytes
            .get(offset..offset + 8)
            .ok_or(FileMediaError::Malformed("truncated PNG chunk header"))?;
        let length = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        let kind = &header[4..8];
        let end = offset
            .checked_add(12)
            .and_then(|start| start.checked_add(length))
            .filter(|end| *end <= bytes.len() && *end <= MAX_PNG_BYTES)
            .ok_or(FileMediaError::Malformed(
                "truncated or oversized PNG chunk",
            ))?;
        if first {
            if kind != b"IHDR" || length != 13 {
                return Err(FileMediaError::Malformed(
                    "PNG must begin with 13-byte IHDR",
                ));
            }
            first = false;
        } else if kind == b"IHDR" {
            return Err(FileMediaError::Malformed("duplicate PNG IHDR"));
        }
        let recorded_crc = u32::from_be_bytes(bytes[end - 4..end].try_into().unwrap());
        if crc32(&bytes[offset + 4..end - 4]) != recorded_crc {
            return Err(FileMediaError::Malformed("PNG chunk CRC mismatch"));
        }
        if kind == b"IDAT" {
            seen_data = true;
        }
        if kind == b"IEND" {
            if length != 0 || !seen_data {
                return Err(FileMediaError::Malformed(
                    "invalid PNG IEND or missing IDAT",
                ));
            }
            return Ok(end);
        }
        offset = end;
    }
    Err(FileMediaError::Malformed("PNG missing end marker"))
}

// PNG's fixed IEEE CRC polynomial, compiled into a 1 KiB table.
// This checks the exact same bytes as the bitwise algorithm and avoids eight
// polynomial steps for every byte of a potentially large uploaded frame.
const fn crc32_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut index = 0;
    while index < 256 {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
}
const CRC32_TABLE: [u32; 256] = crc32_table();

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc = (crc >> 8) ^ CRC32_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize];
    }
    !crc
}

pub(super) fn decode_png(bytes: Vec<u8>) -> Result<Vec<u8>, FileMediaError> {
    if bytes.len() > MAX_PNG_BYTES {
        return Err(FileMediaError::Limit("PNG size"));
    }
    if png_end(&bytes)? != bytes.len() {
        return Err(FileMediaError::Malformed("trailing bytes after PNG IEND"));
    }
    strip_valid_png(&bytes)
}

fn strip_valid_png(bytes: &[u8]) -> Result<Vec<u8>, FileMediaError> {
    let (width, height) = image::dimensions(Format::Png, bytes)
        .map_err(|_| FileMediaError::Malformed("invalid PNG dimensions"))?;
    if !(1..=MAX_PNG_SIDE).contains(&width) || !(1..=MAX_PNG_SIDE).contains(&height) {
        return Err(FileMediaError::Limit("PNG dimensions"));
    }
    // Reuse the harness's existing image metadata policy.
    image::strip_metadata(Format::Png, bytes)
        .map_err(|_| FileMediaError::Malformed("invalid PNG chunks"))
}

/// Read one explicitly selected PNG, validate its container and strip
/// textual/EXIF metadata before it becomes a native image payload.
pub fn load_png(path: &Path) -> Result<Vec<u8>, FileMediaError> {
    decode_png(read_regular(path, MAX_PNG_BYTES)?)
}

/// Exactly one second of audio at 16 kHz and one native PNG sampled from a
/// deliberately selected prerecorded video. The final partial second of audio
/// is zero-padded, as required by the MiniCPM unit protocol. There is no live
/// screen or camera capture here.
#[derive(Clone)]
pub struct VideoUnit {
    pub pcm: Vec<i16>,
    pub image_png: Vec<u8>,
}

impl std::fmt::Debug for VideoUnit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoUnit")
            .field("sample_count", &self.pcm.len())
            .field("png_bytes", &self.image_png.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
enum VideoContainer {
    Mp4,
    Matroska,
}

fn video_container(file: &mut File) -> Result<VideoContainer, FileMediaError> {
    let mut header = [0; 12];
    file.read_exact(&mut header)
        .map_err(|_| FileMediaError::Malformed("short video header"))?;
    if &header[4..8] == b"ftyp" {
        Ok(VideoContainer::Mp4)
    } else if header[..4] == [0x1a, 0x45, 0xdf, 0xa3] {
        Ok(VideoContainer::Matroska)
    } else {
        Err(FileMediaError::Unsupported(
            "video must be MP4/MOV with ftyp or WebM/Matroska",
        ))
    }
}

fn video_command(
    program: &str,
    source: &mut File,
    container: VideoContainer,
) -> Result<Command, FileMediaError> {
    source
        .seek(SeekFrom::Start(0))
        .map_err(|error| FileMediaError::Io(error.to_string()))?;
    let inherited = source
        .try_clone()
        .map_err(|error| FileMediaError::Io(error.to_string()))?;
    let mut command = Command::new(program);
    command.args([
        "-v",
        "error",
        "-max_alloc",
        "67108864",
        "-max_streams",
        "16",
    ]);
    if program == "ffmpeg" {
        command.args([
            "-nostdin",
            "-threads",
            "2",
            "-filter_threads",
            "2",
            "-max_pixels",
            "16777216",
        ]);
    }
    // Pass the already-open, seekable regular-file handle; never pass a URI
    // or path as a demuxer input. The protocol list excludes file/network
    // access by the container, and the demuxer is selected by magic bytes.
    command.args(["-protocol_whitelist", "fd,pipe"]);
    match container {
        VideoContainer::Mp4 => {
            command.args(["-f", "mov", "-enable_drefs", "0", "-use_absolute_path", "0"]);
        }
        VideoContainer::Matroska => {
            command.args(["-f", "matroska"]);
        }
    }
    command
        .args(["-i", "fd:"])
        .stdin(Stdio::from(inherited))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    Ok(command)
}

async fn run_decoder(
    mut command: Command,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, FileMediaError> {
    if cancel.is_cancelled() {
        return Err(FileMediaError::Cancelled);
    }
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            FileMediaError::Unsupported(
                "prerecorded video requires ffmpeg and ffprobe with fd: protocol support on PATH",
            )
        } else {
            FileMediaError::Decode("could not start local media decoder")
        }
    })?;
    let out = child
        .stdout
        .take()
        .ok_or(FileMediaError::Decode("decoder stdout unavailable"))?;
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(FileMediaError::Cancelled),
        result = tokio::time::timeout(VIDEO_DECODE_TIMEOUT, async {
            let mut bytes = Vec::new();
            out.take(max_bytes as u64 + 1).read_to_end(&mut bytes).await
                .map_err(|_| FileMediaError::Decode("decoder output unreadable"))?;
            if bytes.len() > max_bytes {
                return Err(FileMediaError::Limit("decoder output size or duration"));
            }
            if !child.wait().await.map_err(|_| FileMediaError::Decode("decoder wait failed"))?.success() {
                return Err(FileMediaError::Decode("ffmpeg/ffprobe rejected the container or stream; fd: support is required"));
            }
            Ok(bytes)
        }) => result.map_err(|_| FileMediaError::Timeout)?,
    }
    // On cancel, output limit or timeout the Child is dropped, which kills
    // the subprocess; no unchecked media/decoder stderr is logged.
}

/// Decode a deliberately selected prerecorded MP4/WebM (both audio and video
/// streams are required). Uses an optional local FFmpeg executable for media
/// decoding, not for model inference, speech recognition or synthesis.
///
/// Bounds: regular file <=128 MiB, <=configured seconds, 16 streams max,
/// 768x768 sampled PNGs (one per second), <=32 MiB aggregate decoded images,
/// bounded decoder time and cancellation. No shell, network URL, external
/// input references or live device source. No fallback to transcript or fake
/// images. The selected provider must support native video units before the
/// caller invokes this helper or sends its results.
pub async fn load_video_units(
    path: &Path,
    max_seconds: u32,
    cancel: &CancellationToken,
) -> Result<Vec<VideoUnit>, FileMediaError> {
    check_seconds(max_seconds)?;
    if cancel.is_cancelled() {
        return Err(FileMediaError::Cancelled);
    }
    let mut file = open_regular(path, MAX_VIDEO_BYTES)?;
    let container = video_container(&mut file)?;
    let mut probe = video_command("ffprobe", &mut file, container)?;
    probe.args([
        "-show_entries",
        "format=duration,start_time:stream=codec_type,duration,start_time",
        "-of",
        "json",
    ]);
    let metadata = run_decoder(probe, MAX_PROBE_BYTES, cancel).await?;
    let metadata: serde_json::Value = serde_json::from_slice(&metadata)
        .map_err(|_| FileMediaError::Decode("malformed container probe"))?;
    let duration = metadata
        .pointer("/format/duration")
        .and_then(serde_json::Value::as_str)
        .and_then(|duration| duration.parse::<f64>().ok())
        .filter(|duration| duration.is_finite() && *duration > 0.0)
        .ok_or(FileMediaError::Unsupported("video duration is unknown"))?;
    if duration > f64::from(max_seconds) {
        return Err(FileMediaError::Limit("video duration"));
    }
    let streams = metadata
        .get("streams")
        .and_then(serde_json::Value::as_array)
        .ok_or(FileMediaError::Malformed("video has no streams"))?;
    let selected = |kind: &str| {
        streams
            .iter()
            .find(|stream| {
                stream.get("codec_type").and_then(serde_json::Value::as_str) == Some(kind)
            })
            .ok_or(FileMediaError::Unsupported(
                "prerecorded omni input requires an audio and a video stream",
            ))
    };
    let audio_stream = selected("audio")?;
    let video_stream = selected("video")?;
    let finite = |value: Option<&serde_json::Value>| {
        value
            .and_then(serde_json::Value::as_str)
            .and_then(|text| text.parse::<f64>().ok())
            .filter(|number| number.is_finite())
    };
    let start_time = finite(metadata.pointer("/format/start_time")).unwrap_or(0.0);
    let tolerance = f64::from(AV_TAIL_TOLERANCE_MS) / 1_000.0;
    let stream_end = |stream: &serde_json::Value| -> Result<Option<f64>, FileMediaError> {
        let start = finite(stream.get("start_time")).map_or(0.0, |time| time - start_time);
        if start.abs() > tolerance {
            return Err(FileMediaError::Unsupported(
                "audio and video stream start times do not align",
            ));
        }
        let end = finite(stream.get("duration")).map(|length| start + length);
        if end.is_some_and(|end| (duration - end).abs() > tolerance) {
            return Err(FileMediaError::Unsupported(
                "audio and video stream durations do not align",
            ));
        }
        Ok(end)
    };
    stream_end(audio_stream)?;
    let video_end = stream_end(video_stream)?;
    let samples_per_unit = CAPTURE_RATE as usize;
    let expected_samples = (duration * f64::from(CAPTURE_RATE)).round() as usize;
    let expected_units = expected_samples.div_ceil(samples_per_unit);
    let tolerance_samples = (CAPTURE_RATE * AV_TAIL_TOLERANCE_MS / 1_000) as usize;
    if expected_samples == 0 || expected_samples > max_seconds as usize * samples_per_unit {
        return Err(FileMediaError::Limit("decoded video duration"));
    }
    // Probe duration is metadata, not a sufficient safety bound. Decode one
    // extra second at most and reject if the actual output exceeds the cap.
    let decode_seconds = (max_seconds + 1).to_string();
    let max_pcm_bytes = max_seconds as usize * CAPTURE_RATE as usize * 2;
    // PCM from a codec such as AAC may include padding past the last
    // playable timestamp (even an exactly one-second MP4 can decode 16,384
    // samples). Trim to the selected container's verified playable duration.
    let audio_filter =
        format!("aresample=16000:async=1:first_pts=0,atrim=end_sample={expected_samples}");
    let mut audio = video_command("ffmpeg", &mut file, container)?;
    audio.args([
        "-t",
        &decode_seconds,
        "-map",
        "0:a:0",
        "-vn",
        "-sn",
        "-dn",
        "-af",
        &audio_filter,
        "-ar",
        "16000",
        "-ac",
        "1",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
        "pipe:1",
    ]);
    let mut pcm_bytes = run_decoder(audio, max_pcm_bytes, cancel).await?;
    if pcm_bytes.is_empty() || !pcm_bytes.len().is_multiple_of(2) {
        return Err(FileMediaError::Malformed("empty or incomplete video audio"));
    }
    let actual_samples = pcm_bytes.len() / 2;
    if actual_samples > expected_samples || expected_samples - actual_samples > tolerance_samples {
        return Err(FileMediaError::Unsupported(
            "decoded audio does not align with playable video duration",
        ));
    }
    // Small stream timebase tails are the same silence a player presents
    // after the last actual audio sample. Never pad a missing whole second.
    pcm_bytes.resize(expected_samples * 2, 0);
    let mut video = video_command("ffmpeg", &mut file, container)?;
    video.args([
        "-t", &decode_seconds,
        "-map", "0:v:0", "-an", "-sn", "-dn",
        "-vf", "fps=fps=1:start_time=0:round=up:eof_action=pass,scale=w='min(768,iw)':h='min(768,ih)':force_original_aspect_ratio=decrease",
        "-pix_fmt", "rgb24", "-c:v", "png", "-threads", "2",
        "-map_metadata", "-1", "-f", "image2pipe", "pipe:1",
    ]);
    let png_bytes = run_decoder(video, MAX_DECODED_VIDEO_BYTES, cancel).await?;
    let mut images = Vec::new();
    let mut offset = 0;
    while offset < png_bytes.len() {
        if images.len() >= max_seconds as usize {
            return Err(FileMediaError::Limit("video frame count"));
        }
        if cancel.is_cancelled() {
            return Err(FileMediaError::Cancelled);
        }
        let end = offset + png_end(&png_bytes[offset..])?;
        images.push(strip_valid_png(&png_bytes[offset..end])?);
        offset = end;
    }
    // A slightly shorter final video frame (e.g. 1.00s of video and 1.01s
    // of audio) may cross the one-second unit boundary. Hold only the last
    // actual frame for a <=250ms playable tail, and only when the stream's
    // probe confirms it ends near the container duration. This is not an
    // invented image or an unbounded missing-frame fallback.
    let final_fraction = expected_samples % samples_per_unit;
    if images.len() + 1 == expected_units
        && !images.is_empty()
        && final_fraction != 0
        && final_fraction <= tolerance_samples
        && video_end.is_some_and(|end| (duration - end).abs() <= tolerance)
    {
        let last = images
            .last()
            .ok_or(FileMediaError::Malformed("missing last video image"))?;
        if images.iter().map(Vec::len).sum::<usize>() + last.len() > MAX_DECODED_VIDEO_BYTES {
            return Err(FileMediaError::Limit(
                "decoded image hold would exceed aggregate video size",
            ));
        }
        images.push(last.clone());
    }
    if images.is_empty() || images.len() != expected_units {
        return Err(FileMediaError::Unsupported(
            "audio and video stream durations do not align at one-second unit boundaries",
        ));
    }
    let units = images
        .into_iter()
        .zip(pcm_bytes.chunks(samples_per_unit * 2))
        .map(|(image_png, audio)| {
            let mut pcm: Vec<i16> = audio
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(i16::from_le_bytes)
                .collect();
            pcm.resize(samples_per_unit, 0);
            VideoUnit { pcm, image_png }
        })
        .collect();
    if cancel.is_cancelled() {
        return Err(FileMediaError::Cancelled);
    }
    Ok(units)
}

/// Sanitized one-shot attachment. No path, URI or arbitrary input container
/// bytes enter HTTP; metadata and unselected streams do not leave this process.
pub(crate) struct StaticMedia {
    pub(crate) bytes: Vec<u8>,
    pub(crate) video: bool,
    pub(crate) has_audio: bool,
    pub(crate) seconds: usize,
}

pub(crate) async fn load_static_file(
    path: &Path,
    max_seconds: u32,
    cancel: &CancellationToken,
) -> Result<StaticMedia, FileMediaError> {
    check_seconds(max_seconds)?;
    let limit = max_seconds.min(30);
    if cancel.is_cancelled() {
        return Err(FileMediaError::Cancelled);
    }
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "wav" {
        let path = path.to_path_buf();
        let tok = cancel.clone();
        return tokio::task::spawn_blocking(move || {
            if tok.is_cancelled() {
                return Err(FileMediaError::Cancelled);
            }
            let wav = load_wav_pcm16(&path, limit)?;
            let samples = wav.frames.iter().map(|x| x.samples.len()).sum::<usize>();
            let len = (samples * 2) as u32;
            let mut b = Vec::with_capacity(len as usize + 44);
            b.extend_from_slice(b"RIFF");
            b.extend_from_slice(&(len + 36).to_le_bytes());
            b.extend_from_slice(b"WAVEfmt ");
            b.extend_from_slice(&16u32.to_le_bytes());
            b.extend_from_slice(&[1, 0, 1, 0]);
            b.extend_from_slice(&16000u32.to_le_bytes());
            b.extend_from_slice(&32000u32.to_le_bytes());
            b.extend_from_slice(&[2, 0, 16, 0]);
            b.extend_from_slice(b"data");
            b.extend_from_slice(&len.to_le_bytes());
            for frame in wav.frames {
                for sample in frame.samples {
                    b.extend_from_slice(&sample.to_le_bytes());
                }
            }
            if tok.is_cancelled() {
                return Err(FileMediaError::Cancelled);
            }
            Ok(StaticMedia {
                bytes: b,
                video: false,
                has_audio: true,
                seconds: samples.div_ceil(16000),
            })
        })
        .await
        .map_err(|_| FileMediaError::Decode("unavailable audio worker"))?;
    }
    if !matches!(ext.as_str(), "mp4" | "mov" | "mkv" | "webm") {
        return Err(FileMediaError::Unsupported(
            "select a local WAV, MP4/MOV, or WebM/Matroska file",
        ));
    }
    // Same open fd, byte limit and media-only sandbox as the FC decoder.
    let mut file = open_regular(path, MAX_VIDEO_BYTES)?;
    let container = video_container(&mut file)?;
    let mut probe = video_command("ffprobe", &mut file, container)?;
    probe.args([
        "-show_entries",
        "format=duration:stream=codec_type",
        "-of",
        "json",
    ]);
    let meta: serde_json::Value =
        serde_json::from_slice(&run_decoder(probe, MAX_PROBE_BYTES, cancel).await?)
            .map_err(|_| FileMediaError::Decode("invalid static video metadata"))?;
    let secs = meta
        .pointer("/format/duration")
        .and_then(|v| v.as_str())
        .and_then(|t| t.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0 && *v <= f64::from(limit))
        .ok_or(FileMediaError::Limit(
            "static clip duration unknown or exceeds the limit",
        ))?;
    let streams = meta["streams"]
        .as_array()
        .ok_or(FileMediaError::Malformed("missing streams"))?;
    let has_audio = streams.iter().any(|s| s["codec_type"] == "audio");
    if !streams.iter().any(|s| s["codec_type"] == "video") {
        return Err(FileMediaError::Malformed("no video track"));
    }
    let mut cmd = video_command("ffmpeg", &mut file, container)?;
    // Media upload is an explicitly bounded preview, not bit-exact source
    // video: first AV tracks, 2 fps, max 512 px, no subtitles, metadata, or
    // chapters; no external path or command ever enters the encoder.
    cmd.args(["-t",&secs.to_string(),"-map","0:v:0","-map","0:a:0?","-sn","-dn",
        "-map_metadata","-1","-map_metadata:s","-1","-map_chapters","-1","-vf",
        "fps=fps=2:start_time=0:round=up:eof_action=pass,scale=w='min(512,iw)':h='min(512,ih)':force_original_aspect_ratio=decrease:force_divisible_by=2",
        "-threads","2","-c:v","libvpx-vp9","-deadline","realtime","-cpu-used","7",
        "-pix_fmt","yuv420p","-b:v","350k","-c:a","libopus","-ar","16000","-ac","1",
        "-b:a","32k","-f","webm","pipe:1"]);
    let bytes = run_decoder(cmd, 8 * 1024 * 1024, cancel).await?;
    if !bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return Err(FileMediaError::Decode("empty or invalid canonical WebM"));
    }
    // A declared VP9 stream is not proof that the encoder produced even one
    // picture (notably sub-frame previews), or that audio survived. Probe only
    // our bounded, sanitized WebM from memory: no temporary media files.
    verify_preview_packets(&bytes, has_audio, cancel).await?;
    Ok(StaticMedia {
        bytes,
        video: true,
        has_audio,
        seconds: secs.ceil() as usize,
    })
}

async fn verify_preview_packets(
    bytes: &[u8],
    has_audio: bool,
    cancel: &CancellationToken,
) -> Result<(), FileMediaError> {
    use tokio::io::AsyncWriteExt;
    let mut child = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-max_alloc",
            "67108864",
            "-protocol_whitelist",
            "pipe",
            "-f",
            "matroska",
            "-i",
            "pipe:0",
            "-count_packets",
            "-show_entries",
            "stream=codec_type,codec_name,nb_read_packets",
            "-of",
            "json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| FileMediaError::Decode("could not probe canonical WebM"))?;
    let mut input = child
        .stdin
        .take()
        .ok_or(FileMediaError::Decode("missing probe input"))?;
    let output = child
        .stdout
        .take()
        .ok_or(FileMediaError::Decode("missing probe output"))?;
    let run = async {
        let write = async move {
            input.write_all(bytes).await?;
            input.shutdown().await
        };
        let mut result = Vec::new();
        let read = async {
            output
                .take(MAX_PROBE_BYTES as u64 + 1)
                .read_to_end(&mut result)
                .await
        };
        let (_, _, status) = tokio::try_join!(write, read, child.wait())
            .map_err(|_| FileMediaError::Decode("canonical WebM probe failed"))?;
        if !status.success() || result.len() > MAX_PROBE_BYTES {
            return Err(FileMediaError::Decode("invalid canonical WebM"));
        }
        let info: serde_json::Value = serde_json::from_slice(&result)
            .map_err(|_| FileMediaError::Decode("invalid canonical stream probe"))?;
        let streams = info["streams"]
            .as_array()
            .ok_or(FileMediaError::Decode("no canonical WebM streams"))?;
        let positive = |kind: &str, codec: &str| {
            streams.iter().any(|s| {
                s["codec_type"] == kind
                    && s["codec_name"] == codec
                    && s["nb_read_packets"]
                        .as_str()
                        .and_then(|p| p.parse::<usize>().ok())
                        .is_some_and(|n| n > 0)
            })
        };
        if streams.len() != 1 + usize::from(has_audio)
            || !positive("video", "vp9")
            || (has_audio && !positive("audio", "opus"))
        {
            return Err(FileMediaError::Decode(
                "canonical WebM lost actual video or audio packets; nothing was sent",
            ));
        }
        Ok(())
    };
    tokio::select! {biased;
        _=cancel.cancelled()=>Err(FileMediaError::Cancelled),
        result=tokio::time::timeout(Duration::from_secs(10),run)=>result.map_err(|_|FileMediaError::Timeout)?,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(output: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
        output.extend(tag);
        output.extend((data.len() as u32).to_le_bytes());
        output.extend(data);
        if !data.len().is_multiple_of(2) {
            output.push(0);
        }
    }

    fn wav(rate: u32, channels: u16, pcm: &[i16], junk: bool) -> Vec<u8> {
        let align = channels * 2;
        let mut format = Vec::new();
        format.extend(1u16.to_le_bytes());
        format.extend(channels.to_le_bytes());
        format.extend(rate.to_le_bytes());
        format.extend((rate * u32::from(align)).to_le_bytes());
        format.extend(align.to_le_bytes());
        format.extend(16u16.to_le_bytes());
        let mut out = b"RIFF\0\0\0\0WAVE".to_vec();
        chunk(&mut out, b"fmt ", &format);
        if junk {
            chunk(&mut out, b"JUNK", &[1, 2, 3]);
        }
        let data: Vec<_> = pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        chunk(&mut out, b"data", &data);
        let length = (out.len() - 8) as u32;
        out[4..8].copy_from_slice(&length.to_le_bytes());
        out
    }

    fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], bytes: &[u8]) {
        out.extend((bytes.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend(kind);
        out.extend(bytes);
        let checksum = crc32(&out[start..]);
        out.extend(checksum.to_be_bytes());
    }

    // Actual compressed pixel row: filter byte 0 + grayscale value 0.
    fn png_with_metadata() -> Vec<u8> {
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        png_chunk(&mut out, b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 0, 0, 0, 0]);
        png_chunk(&mut out, b"tEXt", b"description\0test-private-metadata");
        png_chunk(&mut out, b"IDAT", &[120, 156, 99, 96, 0, 0, 0, 2, 0, 1]);
        png_chunk(&mut out, b"IEND", &[]);
        out
    }

    #[tokio::test]
    async fn static_file_wav_strips_metadata_and_preserves_native_samples() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("selected.wav");
        let pcm = [123_i16, -456, 32767, -32768];
        std::fs::write(&path, wav(16000, 1, &pcm, true)).unwrap();
        let cancel = CancellationToken::new();
        let normalized = load_static_file(&path, 1, &cancel).await.unwrap();
        assert_eq!(normalized.bytes, wav(16000, 1, &pcm, false));
        assert_eq!(normalized.seconds, 1);
        assert!(normalized.has_audio && !normalized.video);
        cancel.cancel();
        assert!(matches!(
            load_static_file(&path, 1, &cancel).await,
            Err(FileMediaError::Cancelled)
        ));
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg/ffprobe with fd:, libopus and libvpx-vp9; explicit local fixture only"]
    async fn static_file_real_webm_strips_metadata_and_has_bounded_video_and_audio() {
        let dir = tempfile::tempdir().unwrap();
        for seconds in ["0.1", "1"] {
            let path = dir.path().join(format!("selected-{seconds}.mp4"));
            let exit = std::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-nostdin",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=red:s=32x24:r=10",
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=r=16000:cl=mono",
                    "-t",
                    seconds,
                    "-c:v",
                    "mpeg4",
                    "-c:a",
                    "aac",
                    "-threads",
                    "1",
                    "-metadata",
                    "title=USER_MARKER_DO_NOT_SEND",
                ])
                .arg(&path)
                .status()
                .unwrap();
            assert!(exit.success());
            let input = std::fs::read(&path).unwrap();
            let marker = b"USER_MARKER_DO_NOT_SEND";
            assert!(input.windows(marker.len()).any(|b| b == marker));
            let m = load_static_file(&path, 2, &CancellationToken::new())
                .await
                .unwrap();
            assert!(m.video && m.has_audio && m.seconds == 1);
            assert!(m.bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]));
            assert!(!m.bytes.windows(marker.len()).any(|b| b == marker));
            let out = dir.path().join("out.webm");
            std::fs::write(&out, m.bytes).unwrap();
            let output = std::process::Command::new("ffprobe")
                .args([
                    "-v",
                    "error",
                    "-count_packets",
                    "-show_entries",
                    "stream=codec_name,codec_type,nb_read_packets",
                    "-of",
                    "json",
                ])
                .arg(&out)
                .output()
                .unwrap();
            assert!(output.status.success());
            let info: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            let streams = info["streams"].as_array().unwrap();
            assert_eq!(streams.len(), 2);
            assert!(streams.iter().any(|s| s["codec_name"] == "vp9"));
            assert!(streams.iter().any(|s| s["codec_name"] == "opus"));
            assert!(streams.iter().all(|s| {
                s["nb_read_packets"]
                    .as_str()
                    .and_then(|n| n.parse::<usize>().ok())
                    .is_some_and(|n| n > 0)
            }));
        }
    }

    #[test]
    fn wav_real_file_frames_preserve_samples_and_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("speech with spaces.wav");
        let mut samples = vec![1000; 16_000];
        samples.extend([i16::MIN, i16::MAX, 0]);
        std::fs::write(&path, wav(16_000, 1, &samples, true)).unwrap();
        let decoded = load_wav_pcm16(&path, 2).unwrap();
        assert_eq!(decoded.frames.len(), 2);
        assert_eq!(decoded.frames[0].samples, samples[..16000]);
        assert_eq!(decoded.frames[1].samples, samples[16000..]);
        assert_eq!(decoded.duration_ms, 1001);
    }

    #[test]
    fn wav_downmix_and_fractional_resampling() {
        let stereo = [20_000, -10_000].repeat(44_100);
        let decoded = decode_wav(&wav(44_100, 2, &stereo, false), 1).unwrap();
        assert_eq!(decoded.original_channels, 2);
        assert_eq!(decoded.original_sample_rate, 44_100);
        assert_eq!(decoded.frames[0].samples.len(), 16_000);
        assert!(
            decoded.frames[0]
                .samples
                .iter()
                .all(|&sample| sample == 5000)
        );
        let decoded = decode_wav(&wav(8_000, 1, &vec![-1000; 8_000], false), 1).unwrap();
        assert_eq!(decoded.frames[0].samples, vec![-1000; 16_000]);
    }

    #[test]
    fn wav_invalid_fields_length_duration_and_file_type_are_rejected() {
        assert!(decode_wav(b"not wav", 1).is_err());
        assert!(decode_wav(&wav(16_000, 1, &vec![1; 16001], false), 1).is_err());
        let mut bytes = wav(16_000, 1, &[1, 2, 3], false);
        bytes[34] = 32; // bits per sample
        assert!(decode_wav(&bytes, 1).is_err());
        let mut bytes = wav(16_000, 1, &[1, 2, 3], false);
        bytes.pop();
        assert!(decode_wav(&bytes, 1).is_err());
        let dir = tempfile::tempdir().unwrap();
        assert!(load_wav_pcm16(dir.path(), 1).is_err());
        assert!(load_wav_pcm16(dir.path(), 0).is_err());
    }

    #[tokio::test]
    async fn unsupported_media_and_precancel_fail_before_decoder_launch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not-video.mp4");
        std::fs::write(&path, b"not an MP4 or Matroska file").unwrap();
        let cancel = CancellationToken::new();
        assert!(matches!(
            load_video_units(&path, 1, &cancel).await,
            Err(FileMediaError::Unsupported(_))
        ));
        assert!(matches!(
            load_video_units(&path, 0, &cancel).await,
            Err(FileMediaError::Limit(_))
        ));
        cancel.cancel();
        assert!(matches!(
            load_video_units(&path, 1, &cancel).await,
            Err(FileMediaError::Cancelled)
        ));

        // A sparse oversized file must be refused before reading/allocating its body.
        let oversized = dir.path().join("oversized.wav");
        std::fs::File::create(&oversized)
            .unwrap()
            .set_len(MAX_WAV_BYTES as u64 + 1)
            .unwrap();
        assert!(matches!(
            load_wav_pcm16(&oversized, 1),
            Err(FileMediaError::Limit(_))
        ));
    }

    #[tokio::test]
    #[ignore = "requires local FFmpeg/ffprobe with fd: protocol, synthetic container fixture only"]
    async fn prerecorded_video_decodes_real_av_streams_into_native_units() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        // Actual encoder/decoder fixtures, not model or audio quality benchmarks.
        // AAC padding at exactly 2s must not create a bogus third unit.
        // 2.01s has an audio tail just beyond the final actual video frame.
        for (seconds, expected) in [("2.0", 2), ("2.01", 3), ("2.3", 3)] {
            let path = dir.path().join(format!("real-container-{seconds}.mp4"));
            let status = std::process::Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-nostdin",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=red:s=32x24:r=10",
                    "-f",
                    "lavfi",
                    "-i",
                    "anullsrc=r=16000:cl=mono",
                    "-t",
                    seconds,
                    "-c:v",
                    "mpeg4",
                    "-c:a",
                    "aac",
                    "-threads",
                    "1",
                ])
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success());
            let units = load_video_units(&path, expected as u32, &cancel)
                .await
                .unwrap();
            assert_eq!(units.len(), expected);
            for unit in units {
                assert_eq!(unit.pcm.len(), CAPTURE_RATE as usize);
                assert_eq!(
                    unit.pcm
                        .iter()
                        .map(|sample| sample.unsigned_abs())
                        .max()
                        .unwrap(),
                    0
                );
                assert_eq!(
                    image::dimensions(Format::Png, &unit.image_png).unwrap(),
                    (32, 24)
                );
            }
            assert!(
                load_video_units(&path, expected as u32 - 1, &cancel)
                    .await
                    .is_err()
            );
        }
        cancel.cancel();
        assert!(matches!(
            load_video_units(&dir.path().join("real-container-2.3.mp4"), 3, &cancel).await,
            Err(FileMediaError::Cancelled)
        ));
    }

    #[test]
    fn png_crc_matches_standard_vector() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn png_real_file_is_checked_and_metadata_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("screenshot.png");
        let original = png_with_metadata();
        std::fs::write(&path, &original).unwrap();
        let png = load_png(&path).unwrap();
        assert!(
            !png.windows(21)
                .any(|window| window == b"test-private-metadata")
        );
        assert!(png.len() < original.len());
        assert_eq!(png_end(&png).unwrap(), png.len());
        let mut corrupt = original.clone();
        corrupt[16] ^= 1;
        assert!(decode_png(corrupt).is_err());
        let mut trailing = original;
        trailing.extend(b"secret trailer");
        assert!(decode_png(trailing).is_err());
    }
}
