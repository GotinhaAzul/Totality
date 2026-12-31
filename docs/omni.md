# Native omni conversations

Totality's omni conversation view is another view of the same harness, not a
second agent. `/talk` opens a compact live audio meter, captions and work panel;
`/chat` returns to the normal transcript. Neither command opens a microphone
or changes the active tool permissions. The normal HTTP/SSE chat provider
continues to work for text and native image input.

## First conversation

Open `/talk` in a fresh session. Type a message or select **Set up voice**
or **Share vision**. When your microphone is available, **Start microphone**
replaces setup. During capture, **Finish recording** submits the last audio.
**End turn** cancels current work. **Mute reply** silences local playback.

![Classic conversation with voice setup, screen sharing and chat controls](assets/conversation.png)

In Classic, click a button with mouse capture enabled, or press **Enter**
on the empty prompt to choose an action. In Tern, use the buttons or
**Actions**. Check the destination and press **Enter** on a source before
sharing. Selection alone keeps the devices closed.

![Choosing the entire X11 display or camera with a microphone](assets/conversation-vision.png)

These captures use the Classic terminal emulator and a local test server.
The model label and project path are sample data. The controls adapt to
the terminal size, build features and active provider.

## Conversation routing

```mermaid
flowchart TD
    UI["/talk · shared draft and session"] -->|Chat text| Chat["Ordinary chat · text and attachments"]
    UI -->|Start microphone| Check["Realtime backend and permission checks"]
    UI -->|Vision| Picker["Source and destination · devices closed"]
    Picker -->|Enter| Check
    Check -->|Voice only| Mic["Open microphone"]
    Check -->|MiniCPM vision| Frame["Wait for first validated PNG"]
    Frame --> Mic
    Mic -->|PCM or PCM + image| Actor["Realtime session"]
    Actor -->|Captions and audio| UI
    Actor -->|Committed tool calls| Tools["Harness and approvals"]
    Tools -->|Results| Actor
    Chat --> ChatTools["Harness and approvals · ordinary chat"]
    ChatTools --> Chat
```

**Mute reply** clears the local speaker queue while the
realtime session and its tools keep running. **Esc** requests cancellation
of the turn. A permission prompt owns its usual keys while visible.
Use **Ctrl+C** to cancel the whole turn during review.

## Choose a supported backend

Backend capabilities, not a model's name or marketing, determine the mode.
Choose **Omni settings** from the conversation actions or run `/talk setup`.
The picker shows the
receiving server and the supported backend choices. Use `/settings omni`
to open the full Realtime / Omni section (Model tab), including separate
endpoint, output audio, reference WAV, devices and exact remote TLS approval.
These controls apply to the current session and save the global settings. The
default protocol is off; opening setup or selecting a protocol never starts
capture or grants remote media access. The configuration examples below show
the corresponding persisted settings.

| Backend | Native text / audio | Native media input | Interaction | Tools |
| --- | --- | --- | --- | --- |
| llama.cpp `/v1/realtime` (e.g. LFM3-Omni-2B, b11960 or later) | yes | microphone, WAV | turn-based, stop capture to commit | completed function calls, normal harness gates |
| MiniCPM-o 5.5 FC `/v1/realtime` (minicpmo-utils Python FC dialect) | native speech and captions; typed FC prompts not supported | microphone, WAV, live vision + mic, prerecorded video/audio | full-duplex one-second units | commit-checked calls; microphone/response processing continues while a tool runs |
| OpenBMB C++ single-model worker (llama.cpp-omni GGUF FC dialect) | native text or speech output; backend voice, no per-request reference WAV | microphone, WAV, live vision + mic, prerecorded video/audio | full-duplex input, one-second units | commit-checked calls; results acknowledged on a later unit |
| llama.cpp HTTP `/talk inspect` | text output, function calls; not a realtime session | one explicitly selected audio/video file after alias + input capability checks | one bounded upload, completed JSON response | normal tool/receipt gates; later requests contain only text and tool history |
| Ordinary compatible HTTP chat provider | text | images where capability/projection is supported | turn-based | unchanged |

The LFM3 realtime route does **not** currently accept images or video. Use
ordinary chat for supported image input, or the explicit **static native HTTP**
command below for one file. The WebSocket is never used for LFM3 video. The MiniCPM video command uses a
selected prerecorded local file, not a live screen or camera. Choose **Vision** for [live vision](omni-media.md#live-vision).

Model quality, supported media, speech latency and throughput depend on the
backend build, weights, quantization and hardware. Verify the actual
negotiated route; `tot doctor` reports build support and configuration, not
that the remote model has been qualified.

### LFM3 Omni

Start a compatible llama.cpp server as documented by the model publisher,
for example (choose your own quant and context size):

```sh
llama serve -hf LiquidAI/LFM3-Omni-2B-GGUF:Q4_K_M --reasoning off --temp 0 --port 8080
```

Then select that model in Totality normally and set in the global config:

```toml
[omni]
protocol = "llama_cpp"
output_audio = true
max_audio_seconds = 30
```

With `output_audio = false`, native audio input/file processing still works
and requests a text response instead of speech.

### MiniCPM-o 5.5 FC

Start a compatible *omni* gateway implementing the minicpmo-utils Python FC
WebSocket dialect. The ordinary llama.cpp text/vision port is not an omni FC
server. **The llama.cpp-omni GGUF worker uses a separate, explicit dialect**
(see below). The strict transport refuses unexpected session fields instead of
assuming FC was enabled. Protocol tests use deterministic real WebSocket
fixtures, not a claim that MiniCPM inference ran on target hardware.

Follow the backend's model and projector/TTS setup, then select your model name
in Totality. If the realtime gateway is on a different port, explicitly set its
endpoint:

```toml
[omni]
protocol = "mini_cpm"
endpoint = "http://127.0.0.1:8066"
output_audio = true
reference_audio = "/path/to/your/approved-reference.wav"
max_audio_seconds = 60
```

The reference is an explicitly supplied PCM WAV, normalized locally to
16 kHz mono; it is not automatically taken from your microphone. The
reference is required for FC speech output by this protocol. For a
text-only output stream use `output_audio = false` and omit it.
Relative reference paths resolve under the global config directory.

For the [OpenBMB C++ single-model worker](https://github.com/OpenBMB/MiniCPM-o-Demo/blob/d793664583d5d84aa72bc9d38a6a27bf8a0e81c3/cpp/worker.py) serving the [pinned GGUF backend](https://github.com/tc-mb/llama.cpp-omni/blob/38cdc55231f6d6e124b9527f9c2c57213ee819c1/tools/server/ws_handler.cpp),
point Totality at the **worker port**, not its private /backend socket:

```toml
[omni]
protocol = "mini_cpm_cpp"
endpoint = "http://127.0.0.1:22465"
output_audio = true
response_language = "en" # auto follows user; native voice best supported in English/Chinese
limit_live_duration = false # no user timer; still bounded by available model context
```

Choose the worker's exact `--model-id` (for text-only, set
`output_audio = false`). A per-request reference WAV is not supported.
Before sending any instructions or media the client verifies the single
alias and advertised input mode on the same worker's `/v1/models`; it
then requires the C++ O5 full-duplex handshake and matching output and
per-unit token policies. The alias is operator-configured, not a checksum
of loaded weights.

The LocalAI-style model-routing gateway is also supported when
`/v1/models` advertises exactly one entry for the selected alias with flat
`localai` capability metadata, including `realtime`, `audio_input`, and
`audio_output` if speech is enabled (`video` + `vision` for AV). Use its
base URL, not the private native socket. The adapter sends the existing
model-query route without a WebSocket subprotocol and verifies the O5
handshake. For a remote machine use an explicitly approved WSS endpoint or
a private SSH loopback port forward; plaintext remote WS remains refused.

Native C++ TTS uses the deployment-wide backend voice, not a local reference.
A response-language instruction does not guarantee that the native speech model
supports that language. OpenBMB documents English/Chinese voice support;
other languages may produce mismatched captions and speech.
Start the microphone once for FC and keep conversing; Alt+M ends live input.
Speech captions are hidden by default in Conversation when native audio output
is available. Use the Conversation actions (Tab) to show or hide speech
captions, or set the persistent UI preference:

```toml
[ui]
voice_captions = true
```

Typed replies and the normal chat transcript remain visible regardless of this
setting. Captions stay available as a fallback when speech output is muted,
unavailable or reports an audio error. Tools and faults remain visible.

Set limit_live_duration = true to enable max_audio_seconds for live FC.
File media and turn-based protocols retain their configured finite bound.
Asynchronous PCM is correlated and bounded by the originating unit even
after commit. Native TTS can combine several text units into one later audio
packet. The client tracks audible utterances, not one required packet per
text unit. After commit it allows a three-second quiet tail; timing metrics are
advisory and never discard a later packet. A fully unvoiced, uninterrupted
utterance still times out instead of silently claiming speech completed. A
native tool handoff may generate text in one slot and PCM in a later slot;
the client preserves the utterance across tool calls, with bounded quiet-tail
drain for optional late audio. Audio-only completion reserves up to sixteen
silence units within the context budget; AV remains bounded to five.

Short backend stalls use a bounded FIFO jitter reserve. If sustained pressure
fills the reserve, the client stops the microphone and drains captured input,
tool results, and pending voice instead of aborting playback. The Conversation
view reports buffering/finishing. Live AV does not accumulate unbounded frames.
No microphone is reopened automatically; start a new conversation explicitly
after a safe stop. A genuine device overrun, stalled backend, or explicit Esc
still stops appropriately with a visible diagnostic.
A temporarily unreachable loopback gateway can retry the read-only model-list
request before opening a session. No media, tool result, WebSocket handshake
or session is automatically replayed, downgraded or resumed. Protocol loopback
tests do not qualify model quality,
physical audio or performance on a real GPU.

MiniCPM's FC interface receives one-second audio units; live or prerecorded AV
adds one real PNG frame per unit. Existing Totality chat history stays in
the durable session, but a new FC connection has a fresh model conversation
context. Previous messages and tool results are **not** elevated to system
instructions. State the current task aloud. The LFM3 path can restore prior
text records as labeled user-level history, not the original audio bytes.
Neither backend silently retransmits failed or interrupted media. MiniCPM FC
cannot inject a typed continuation: if a harness correction or settlement
reminder needs text, the native turn stops with its local receipts and checks
intact. Continue explicitly in a new turn (or in ordinary chat); media is not
reopened or replayed.

## Controls and media files

- `/talk`: enter the conversation view, without opening devices.
- **Enter** sends typed text. The destination is ordinary chat with MiniCPM
  FC or realtime disabled, and realtime with llama.cpp. A failed request
  never switches providers. During live input your draft stays in the editor.
- **Enter** on an empty prompt opens conversation actions. **Tab** works
  with a draft when no completion is pending. Choose with the arrows, press
  **Enter** to confirm or **Esc** to leave. Tern also has an **Actions** button.
- **Set up voice** and **Vision** offer compatible protocols when needed.
  Saving only changes the protocol. Select **Start microphone** or choose a
  [vision source](omni-media.md#live-vision) to begin capture.
- **Finish recording** submits the last audio. **Mute reply** silences
  playback while captions, recording and tools continue. **Return to chat**
  shows the transcript. Leaving during live capture cancels that turn.
- The optional shortcuts remain available. **Alt+S** opens settings,
  **Alt+M** controls the mic, **Alt+V** opens vision, **Alt+B** mutes,
  **Alt+G** sends via ordinary chat and **Alt+C** returns to the transcript.
- `Esc` / the existing turn-cancel shortcut: interrupt the turn; no new call
  from a cancelled/incomplete response is dispatched. Native playback is
  stopped; already-authorized effects retain their ordinary receipts.
- `/talk inspect "path to clip.mp4" -- What happens in this clip?`: send a
  single sanitized file to your selected llama.cpp HTTP endpoint for a text
  response (optional question, `--` surrounded by spaces). Not live capture.
  A WAV is normalized to 16 kHz mono PCM; a video is sampled to a preview
  (first video and optional first audio track, 2 fps, at most 512px, WebM VP9
  + Opus). No subtitles, extra tracks, source filenames or user metadata are
  sent. Clips must fit both the configured duration/context and a hard 30s
  limit. Preview encoding requires local FFmpeg/ffprobe with fd:, libvpx-vp9
  and libopus; video inference also needs video decoding on the model server.
  No URLs, external describer, automatic retry/replay or secondary media
  attachments from the question. The upload is never repeated for tool
  continuations. The server may retain it. Totality accepts a completed text
  or function-call response, not speech output, from this transport.
  The `/props?model=<alias>` reply must identify the exact selected alias
  and advertise each input modality, and `/v1/models` must list that exact
  ID. Unknown or ambiguous metadata refuses the upload. The static routes
  are specified by [llama.cpp's media parser](https://github.com/ggml-org/llama.cpp/blob/333ab2e26dcde7a169f85dade54aa1de3845265d/tools/server/server-common.cpp#L1484-L1515).
- `/talk audio <path>`: explicitly select and send a validated local WAV.
- `/talk video <path>`: explicitly select a local video with an audio track
  for a compatible MiniCPM FC route. Decoding is bounded and does not fetch
  network streams.
- `/chat`: return to the ordinary transcript; moving views does not create a
  new harness session or convert pending ordinary prompts to another backend.
  Leaving active microphone capture cancels it rather than automatically
  submitting a recorded request. Already transmitted media cannot be recalled.

The side panel shows actual tool work and errors. Permission prompts, hunk
review and other modal confirmations are still required. Expand the ordinary
transcript to see the complete recorded tool results. No action is approved
just because it was invoked by voice.

The transcript records modality metadata, ordinary output text and durable
tool-call receipts. Totality does not archive raw microphone/selected media in its session. **The
model server may write temporary media or retain files according to its own
settings**, even on localhost. The pinned C++ worker writes temporary input
files; do not assume server-side deletion. If the
backend supplies a genuine input transcript, it is labeled external
metadata, not treated as authorization. A backend that omits transcripts
will not get an invented one; earlier spoken input cannot be reconstructed
perfectly after a connection ends.

See [media setup and file constraints](omni-media.md).

## Install and permissions

Native microphone/speaker support is built with `--features omni-audio`.
Portable Linux MUSL builds still support ordinary chat and compatible
realtime text/file inputs without device audio.

For the 0.8 native-audio release build path, Linux x86_64 uses an opt-in GNU
binary (glibc and ALSA runtime required), while macOS and Windows use native
audio builds. Download/read the normal installer, then on Linux x86_64:

```sh
TOT_INSTALL_OMNI=1 sh install.sh
tot doctor
```

The installer never invokes sudo or installs OS libraries. On Omarchy/Arch,
`alsa-lib` provides the ALSA runtime; other Linux distributions use their
equivalent packages. A source build needs ALSA development headers on Linux.
`tot doctor` displays whether native device audio was compiled; this check
does not start a recording or open devices.

For source developers:

```sh
cargo build --locked --features omni-audio
```

Use OS audio permissions and choose an exact CPAL device name in the global
settings if the defaults are wrong. Unsupported/missing devices are reported
and do not silently switch to another. Live vision requires FFmpeg and explicit source selection.

## Privacy and boundaries

- Realtime is opt-in. Project config, even a trusted project, cannot enable
  capture or grant permission to send it remotely.
- Loopback is the default allowed destination. Remote capture requires TLS,
  `allow_remote = true`, and an exact globally approved
  `remote_endpoint`. A separate gateway must use its own API key; the
  ordinary model's key is not copied to a different endpoint. Set a specific
  global `omni.endpoint` before setting `omni.api_key`. Clear the realtime
  key before changing its endpoint in settings. An unbound key blocks a
  realtime connection rather than following a CLI, project or model switch.
  Credential-setting commands are not saved to prompt history or Ctrl+R, but
  your terminal can display a value as you type it. If you entered a key in an
  older build, review your local prompt history before sharing it and rotate the
  key if it was exposed. Filtering recall does not erase older files or backups.
- When the realtime endpoint differs from the ordinary chat endpoint,
  automatic model summaries, findings-note requests and transcript
  tokenization are not sent to chat. Local receipts and compaction still work.
  Returning to chat and submitting a new prompt deliberately reuses the
  ordinary session history on that provider.
- Voice/video input is blocked when a configured `user_prompt` text hook
  cannot inspect it; use typed chat instead. All ordinary tool and lifecycle
  gates still run.
- The maximum media duration is bounded independently of the text budget; a
  prerecorded file that cannot fit the conservative context estimate is
  rejected before transfer. FC audio can drain a bounded number of silence
  units after explicit stop; selected live or prerecorded AV may hold its last real
  frame during this drain, never fabricate a new picture. If settlement or
  acknowledgments cannot complete, the turn reports the precise failure.
- Existing work or permissions are never broadened by a new transport.
  Native tool IDs are mapped to the ordinary session's durable IDs. A
  disconnected or cancelled response is not replayed; pending results are
  recorded or rejected instead of dispatched again.

A live session is a capability of the running server; physical devices,
speech quality, and real-time performance must be qualified on the target
machine separately from deterministic protocol tests.
