# Native conversation media

Totality's realtime view sends model-native media, not text produced by an
external transcription or speech service. The selected realtime transport must
support the requested modality. A model having a vision encoder does not mean
that its realtime endpoint accepts image/video events.

## Build and devices

The microphone and local speaker are optional CPAL device support:

```sh
cargo build --release --features omni-audio
```

On Linux, install your distribution's ALSA development headers and
`pkg-config` before building this feature (for example,
`libasound2-dev pkg-config` on Debian/Ubuntu). The native CPAL backends for
macOS and Windows are CoreAudio and WASAPI. OS microphone permissions may
still be required. Native macOS builds embed the microphone usage description;
hardened Developer ID builds sign with the audio-input entitlement only.
Neither replaces macOS consent or starts a device. A default text-only build has no CPAL device dependency.
File-based input can still be sent to a compatible realtime endpoint in a
text-only build. With native audio enabled, MiniCPM C++ can use the backend
voice, or set `[omni] output_audio = false` for text only. A per-request
reference WAV is not supported for C++.

The TUI uses the system's default microphone and speaker unless exact names
are set in global `[omni] input_device` and `output_device`. The native
device layer can enumerate names and rejects missing or ambiguous explicit
names; it never silently falls back to another device. In `/settings omni`, the input and output rows open device pickers with Auto
(the OS default) and real, uniquely named devices. If native audio is not
compiled in or a device is unavailable, the popup says so. Device choice
does not start capture or playback.

- Enter `/talk` to switch to the compact conversation view. This does not
  activate the microphone.
- Press **Enter** on an empty prompt and choose **Start microphone**.
  Choose **Finish recording** to stop and commit. An incompatible/unreachable backend is rejected before
  microphone opening. Media is not recorded into the session log.
- **Esc** cancels active audio/model work; **Return to chat** returns to the chat view.
  Unsent local capture is discarded. Already transmitted native audio cannot
  be recalled; closing the socket stops further processing, not server-side
  rollback. Turn-based LFM does not request a reply before commit, while an FC
  session may already have committed a unit or an approved tool call. Speaker
  output already submitted to the OS or device cannot be recalled; the software
  queue is discarded immediately on interruption. A headset is recommended for simultaneous capture/playback:
  acoustic echo cancellation is not implemented.
- The visualizer is a live, fixed-width signal driven by current measured PCM
  levels, not scrolling audio history or a decorative model animation. It is
  blue for microphone input and orange for model playback. If no device is
  available, the UI reports the failure and does not pretend to record or speak.

Device input is downmixed/resampled to mono signed PCM16, 16 kHz, in 20 ms
chunks. The microphone queue holds at most 400 ms of unconsumed samples;
overrun stops it and fails the turn rather than silently losing speech.
Playback uses the negotiated model rate and converts to the actual default
output configuration. Its software queue is bounded to two seconds at the
device rate, with backpressure to the TUI/model stream. Rate conversion uses a
streaming rational clock, a weighted box filter for downsampling, and linear
interpolation for upsampling; it is intended for speech, not studio music.

## Live vision

Choose **Vision** or `/talk vision` with MiniCPM FC. Check the recipient,
choose the entire display or camera and press **Enter** to share with
your microphone. Opening the picker leaves both devices closed. Confirm only
after the highlighted choice and destination are visible; changing a choice
requires its new frame (and the native host's acknowledgement). Press
**Esc** to go back. Clear any sensitive windows or notifications first.
The server may retain everything it receives. Screen input gives the
model visual context only. Tool permissions still apply independently.

Use an `omni-audio` build with a trusted FFmpeg on PATH. Linux uses a
local X11 display (`x11grab`) or `/dev/video0` (`v4l2`). Native Wayland
capture is unsupported, including XWayland in a Wayland session; no desktop
capture is attempted there. The source menu reports the restriction.
Windows uses `gdigrab` for the entire desktop.
macOS requests `Capture screen 0` via AVFoundation and may require Screen
Recording access. There is no automatic fallback to another source.

After backend preflight, FFmpeg must deliver a valid frame within ten
seconds before microphone startup. The client samples at four frames per
second, keeps the newest validated PNG (up to 768 pixels per side), and
pairs one frame with each second of 16 kHz speech. Images stay in memory.
A stalled or invalid stream fails the turn instead of continuing audio alone.

**Finish recording** ends capture and submits the final audio with silence padding.
At the MiniCPM time or context limit the same stop happens automatically.
The last submitted frame may repeat for up to five silent AV units to finish
speech or consume tool results. **Esc** cancels the turn without requesting
that final processing. Returning to chat during capture cancels it too.
Previously transmitted media and approved tool effects cannot be recalled.

## Selected local media

File input is explicit. There is no model-initiated path selection, automatic
attachment or automatic switch from a file to a live device.

| Command | Requirements |
| --- | --- |
| `/talk audio "/path/spoken question.wav"` | Realtime endpoint accepting native audio; little-endian integer PCM16 RIFF/WAVE, 1–8 channels, 8–192 kHz, at most 64 MiB and the configured duration. Downmixed/resampled to 16 kHz mono when required. |
| `/talk video "/path/clip.mp4"` | MiniCPM FC-compatible omni endpoint, local FFmpeg and FFprobe with seekable `fd:` protocol support; MP4/MOV with an `ftyp` box or WebM/Matroska, both audio and video streams. |
| Ordinary chat's `@image` | Existing native image attachment support and vision-capable chat endpoint. |
| Live camera or shared screen | **Vision** opens the MiniCPM FC source picker. See Live vision above. |

The prerecorded video decoder opens the chosen regular local file once, passes
its inherited seekable file descriptor to FFmpeg/FFprobe (not a URL or shell
command), selects the container demuxer by magic bytes, disables MOV external
data references, and whitelists only the descriptor and pipe protocols. It
requires a known duration, applies the configured duration limit (1–120
seconds), caps input at 128 MiB and aggregate decoded PNG data at 32 MiB, and
enforces a decoder timeout/cancellation. Images are sampled at one frame per
second, scaled down to at most 768×768, verified as PNG containers (including
chunk CRCs), and stripped of textual/EXIF metadata. Audio is decoded as 16 kHz
mono PCM16. The decoder rejects empty, incompatible, truncated or materially mismatched
audio/video streams and never substitutes a transcript. It trims codec padding
to the probed playable duration (for example, AAC samples beyond the end of
an exactly one-second clip). A verified final stream timebase difference of
at most 250 ms can hold the last actual video frame or pad silence in the
audio tail, just as playback presents that clip; it cannot conceal missing
seconds of footage. The last partial second of audio is zero-padded to the
protocol unit length. The caller must pass the actual provider capability/context gates before
any unit is sent.

A prerecorded AV file can explicitly signal its EOF: the MiniCPM transport
may hold the last actual frame and send bounded silence units to finish its
response/tool results, subject to the context/drain budget. This is the
upstream prerecorded-file pattern, not additional live footage. The model
cannot continue receiving live screen data after the file ends.

Llama.cpp realtime is currently a turn-based audio/text transport; it rejects
video. MiniCPM FC can take synchronous one-second native audio/video units and
interleave output/tool events. Separate ordinary text/vision chat remains
available. A failed realtime setup does not silently substitute an ASR, TTS
provider, or the ordinary chat endpoint.

## Validation scope and performance

The Linux device implementation was compiled with Rust 1.88, CPAL 0.16 and
ALSA 1.2.14. An explicitly configured ALSA null device exercised device
enumeration, unavailable-device rejection, callback playback/drain, and
fail-closed capture overrun. This is a *virtual device*, not a physical
microphone/speaker or acoustic latency measurement. Actual platform hardware,
audio permissions, model inference quality, and true real-time performance on
a given system need independent local qualification. Windows/macOS device
operation is not established by the Linux test.

The media module tests include PCM validation, exact sample conversion and
chunk/tail preservation, clock continuity, queue bounds, cancellation before
opening devices, malformed-file rejection and PNG integrity/metadata checks.
The optional real FFmpeg integration test can be invoked explicitly:

```sh
cargo test --lib prerecorded_video_decodes_real_av_streams_into_native_units -- --ignored
```

It decodes actual tiny 2.0-, 2.01- and 2.3-second MP4s with both streams into
two, three and three native audio/PNG units, respectively (including exact
duration codec padding and fractional video timebase tails), and checks
over-duration and cancellation rejection. It is a
decoder fixture, not evidence of model understanding or physical capture.

Isolated release CPU hot-loop checks (not end-to-end latency/model inference):

| Optimization | Fixture | Before | After |
| --- | --- | ---: | ---: |
| Table-driven PNG CRC | 1,152,697-byte generated PNG; all 284 stored chunk CRCs match | 11.566 ms | 3.227 ms |
| Equal-rate PCM queue append | 24,000 PCM samples, bit-identical software queue | 161.49 µs | 1.96 µs |
| Native-rate mono WAV conversion | 480,003 samples, bit-identical frames and tail | 3.630 ms | 0.552 ms |

Medians over 31, 501, and 101 iterations respectively; excludes device I/O and
file I/O. These are narrowly scoped conversion/validation savings, not a
claim that a 35B omni model can respond in real time on every device.
