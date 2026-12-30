# Totality in Tern

Launch `tot` in a direct Tern pane on Linux or macOS. The same Totality session gets a native transcript and composer rather than a terminal-sized grid. The terminal owns text metrics, scrolling, focus, and its light/dark appearance; the Rust app owns all state and permissions. No plugin, account, or separate agent server is required.

| Flow | In the native view |
|---|---|
| Start | Sköll and Hati close in on the eclipse in ASCII, over the workspace name and a few starter prompts. A starter only fills an empty draft; nothing is sent until you press Enter. Click the model to change it, or use `/model`. |
| Compose | Type or paste, edit by keyboard or native selection, and press Enter to submit. `/` and `@` open a list that floats over the composer without moving it: click a row, or use the arrows and Tab. During a turn, Enter steers and Alt+J queues a follow-up. The bar shows the permission mode (click it to change it) and an ASCII meter of the context window; hover the meter for token counts. |
| Observe | Prompts and replies are Tern chat messages; replies are Markdown drawn by Tern (code, lists, tables, diagrams). A turn names its speaker once. Each tool call is a native step card with its verb, target, live timer and streamed output; edits show a diff stat and a diff. Tern folds a run of steps under one **Worked** line. Over the composer, the working row names what the harness is doing right now (the command it runs, the file it writes, or the model's phase), with the turn's time and **Stop**. |
| Review an action | The dock asks about the action (**Run this command?**, **Make this edit?**) in a card with the exact subject and preview once (a diff preview in Tern's diff view), and the answers as a native list. The highlighted row, marked with the Enter keycap, is exactly what Enter takes; arrows move it, a click answers that row, and Esc denies, and each other row shows its Alt shortcut. Without an explicit selection the default denies (or declines with your draft as the reason when that option is available). A session grant displays its actual scope, which is the exact action and arguments for an untrusted-instruction gate but may be a project directory or command prefix for an ordinary request. A new request invalidates old buttons. The answered question stays in the transcript as one line that opens to the exact text. No answer is acted on before its frame is acknowledged. |
| Conversation | Enter `/talk` to open the native conversation panel without replacing the session, agent, or draft. The blue microphone and orange speaker meters show only current PCM-derived energy and frequency bands in a stationary pixel grid with horizontal and vertical expansion, not a scrolling waveform; zero/silence and text-only replies have no fabricated motion. The panel shows the live media destination, current device state, recent captions, tool receipts and the plan. Open **Omni setup** or **Alt+S** to choose the backend explicitly, and use `/settings omni` for endpoint and audio settings. **Alt+V** chooses a live source for MiniCPM FC. **Alt+B** mutes the reply and **Alt+G** sends an idle draft via ordinary chat. The voice controls are **Alt+M** or the explicitly shown mic button; **Alt+C**, **Chat**, or `/chat` returns to the transcript. Opening the panel alone never turns on the microphone. |
| Return to a session | **Sessions** opens the real session picker. **History** recalls a prompt as an editable draft without sending it. |
| Reach advanced controls | Press **Alt+T** to switch this live session to the classic UI. Complex panels such as diffs, the tree, decisions, and transcript search make this handoff automatically; permissions, callbacks, and drafts stay attached to the same app. |

## Detection and privacy

`TOTALITY_UI=classic tot` never probes. In a direct Tern pane, Totality verifies TSP v1, required elements and the dock feature before it opens anything. To request the same probe when an SSH hop drops the terminal brand, use `TOTALITY_UI=tern tot`. A DA1 response alone, timeout or unsupported host keeps the classic UI. Windows, tmux, screen and zellij use the classic UI; print/JSON/ACP are unchanged.

The conversation panel uses the same native media controller and policy as the classic UI. Tool permission and mode confirmations reveal the full native review rather than a summary, and show a persistent **MIC ON** warning if capture continues. A microphone button is valid only for the currently rendered, acknowledged control, not a previous start/send/cancel action. Resize, model switches and overlays revoke stale controls. When reporting enhanced keyboard events, held/repeated Alt+M is not treated as a new press; ordinary legacy terminal input keeps the existing debounce. A genuine lost or revoked Tern surface stops live microphone capture and playback before falling back to chat. Explicit Alt+T and legacy panels that require Classic preserve the session and authorized turn (including already submitted media) and still present any exact approval detail. Native media remains opt-in: the configured endpoint/model must support the declared protocol, and local or remote inference servers may retain received media independently of Totality's session storage. See [native omni configuration](omni.md).

The view is built from Tern's own kinds (`message`, `md`, `tool`, `list`, `suggestions`, `shimmer`, `elapsed`), so the user's chat style, theme, type and work folding apply as they do to Tern's native agents. Each has a plain fallback for a host that does not list it. Model Markdown is inert: images and media tags render as text, and shell fences offer no Run button. The welcome, transcript and composer share one reading width. The editor already has focus in the first frame, and the Send hitbox is reserved even when the draft is empty. The composer measures its own width with a container query, so a narrow pane or split moves navigation to a second line with 44 px targets at any display scale. The first prompt replaces the welcome; long replies follow the host's own scrolling rules.

[See the native interface: welcome, commands, review, live work, finished turn and narrow pane](visual-evidence/tern-native-gui.png).

Totality's own voice in the view is plain ASCII: the art (`src/ui/tui/tern/art`), the moon crossing the sun beside live work, the context meter, and the `[ok]`, `[!]`, `[x]` and `[i]` tags that name a notice without relying on color. Everything else is Tern's.

Motion is short: one 360 ms arrival on launch, 140 ms for a decision card or a notice, and a press that answers in 90 ms before the program has heard of it. The only repeating motion is the ASCII transit in the working row; it stops while a decision waits. Tern clocks the transit, the timers and the shimmer, so none of them costs a redraw. Totality turns all of its motion off when Tern reports reduced motion. If your Tern build does not relay the system setting, `TOTALITY_REDUCED_MOTION=1 tot` forces both off. Simple hosts without styling still get a text mark and an editable composer; the classic TUI is unchanged.

Input wakes the view at once instead of on a timer. A frame rebuilds only the blocks whose content changed, and typing rebuilds none; streamed Markdown goes out as the new suffix alone, and a running timer is never sent twice. Frames are diffed and respect the host's frame credits and APC size. The native view displays the newest 160 blocks and up to 16,000 characters per text field; full scrollback remains in the classic view. An unusually long permission preview hands off before it can be approved. Native clipboard pastes remain data, and protocol-level send never answers a permission prompt or runs a slash command. No remote frames, web views, telemetry or special content supplied by a model are loaded.

## Reproduce

```sh
cargo build --locked
python3 tests/manual/tern_pty.py target/debug/tot
cargo test --locked --lib ui::tui::tern
```

The PTY harness speaks the documented [Tern Surface Protocol](https://docs.stencil.so/tern/protocol/), hosts a scripted OpenAI-compatible model on loopback, and runs in a temporary home/workspace. It checks real file-write refusal/approval, stale and unacknowledged answers, scope labels, motion changes, native history, same-session handoff with a preserved draft, DA1 and missing-capability fallback, opt-out, and terminal restoration. It is not a screenshot or substitute for checking the real Tern host.

For native photography use `python3 tests/manual/tern_pty.py --serve`, then pass the printed endpoint and `--model local-fixture` to the test copy of `tot`. Set a temporary `HOME`, `TOT_CONFIG_DIR`, and `TOT_DATA_DIR`; an explicit `[[permissions.rules]]` entry with `tool="write"` and `action="ask"` guarantees the sample request is presented for review. Do not run it in a real repository.

Implementation reference: the [official SDK](https://github.com/stencil-hq/tern-sdk). Its Rust 0.2.0 publication needs standard-library APIs newer than Totality’s supported Rust, so this frontend implements the subset it uses without adding a protocol dependency.

### Photographs and measurements

Both scripts use the loopback fixture and a temporary home. The first drives the
real binary inside its own headless `tern serve`, apart from any running Tern,
and saves the welcome, completion, permissions, review, working, finished and
history screens in light, dark and narrow panes. The second reports
key-to-frame latency, the bytes and frames of a streamed reply, the frames sent
while a tool runs, and idle CPU.

```sh
python3 tests/manual/tern_shots.py target/debug/tot --out /tmp/shots
python3 tests/manual/tern_perf.py target/release/tot
```

### Native layout regression

With the native welcome visible in a **dedicated** Tern window opened with
`--control <test-window-socket>`, check its actual layout at each viewport:

```sh
python3 tests/manual/tern_layout.py --control "$TEST_TERN_SOCKET" --size 1200x800
# Resize this test window to 420x820, then:
python3 tests/manual/tern_layout.py --control "$TEST_TERN_SOCKET" --size 420x820
```

Repeat in the light and dark appearances, and in a narrow split inside a wide
window (the neighboring pane can be a shell). Density follows the current
pane’s columns and cell width, not the size of the window. This read-only check uses Tern's
own rendered rectangles. It checks the common welcome/draft width, hitbox
height and collisions, not personal taste or time to first paint. For a live
visual review, type before the intro finishes, switch to a narrow pane with
a draft, send a prompt, and exercise both outcomes of a harmless mock-tool
approval with the loopback fixture. A reduced-motion run must be usable on its
first frame without the launch arrival.
