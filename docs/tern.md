# Totality in Tern

Launch `tot` in a direct Tern pane on Linux or macOS. The same Totality session gets a native transcript and composer rather than a terminal-sized grid. The terminal owns text metrics, scrolling, focus, and its light/dark appearance; the Rust app owns all state and permissions. No plugin, account, or separate agent server is required.

| Flow | In the native view |
|---|---|
| Start | The eclipse and composer share an uncluttered start screen. Tern shows its workspace chip once; the model button reflects the running session. Click **model** to change it, or use `/model`. |
| Compose | Type or paste, edit by keyboard or native selection, use Tab completion, and press Enter to submit. During a turn, Enter steers and Alt+J queues a follow-up. |
| Observe | User prompts, live responses, tool state and sanitized previews reflect the same turn as in the classic UI. Stop interrupts the turn. |
| Review an action | The dock shows the exact subject and preview once, with vertically stacked answers. Arrows move the highlighted row; Enter takes it and Esc denies. Without an explicit selection the default denies (or declines with your draft as the reason when that option is available). A session grant displays its actual scope, which is the exact action and arguments for an untrusted-instruction gate but may be a project directory or command prefix for an ordinary request. A new request invalidates old buttons. No answer is acted on before its frame is acknowledged. |
| Return to a session | **Sessions** opens the real session picker. **History** recalls a prompt as an editable draft without sending it. |
| Reach advanced controls | Press **Alt+T** to switch this live session to the classic UI. Complex panels such as diffs, the tree, decisions, and transcript search make this handoff automatically; permissions, callbacks, and drafts stay attached to the same app. |

## Detection and privacy

`TOTALITY_UI=classic tot` never probes. In a direct Tern pane, Totality verifies TSP v1, required elements and the dock feature before it opens anything. To request the same probe when an SSH hop drops the terminal brand, use `TOTALITY_UI=tern tot`. A DA1 response alone, timeout or unsupported host keeps the classic UI. Windows, tmux, screen and zellij use the classic UI; print/JSON/ACP are unchanged.

The welcome and editor share one reading width. A short, one-shot eclipse crossing introduces the workspace; the editor already has focus in the first frame. The Send hitbox is reserved even when the draft is empty. In a narrow pane the navigation moves to a second line, all actions remain reachable, and the model button keeps its full name in the tooltip and accessible label. The first prompt replaces the launch card with a compact **Session log** heading. Long replies continue to follow the host’s own scrolling rules; nothing forces the scroll position per token.

[See the before/after welcome and narrow layout on the native host](visual-evidence/tern-eclipse-welcome.png).

The working indicator is clocked by Tern, not by redraws from the model. Totality disables its entry motion and spinner when Tern reports reduced motion. If your Tern build does not relay the system setting, `TOTALITY_REDUCED_MOTION=1 tot` forces both off. Simple hosts without styling still get a text mark and an editable composer; the classic TUI is unchanged.

Frames are diffed and respect the host's frame credits and APC size. The native view displays the newest 160 blocks and up to 16,000 characters per text field; full scrollback remains in the classic view. An unusually long permission preview hands off before it can be approved. Native clipboard pastes remain data, and protocol-level send never answers a permission prompt or runs a slash command. No remote frames, web views, telemetry or special content supplied by a model are loaded.

## Reproduce

```sh
cargo build --locked
python3 tests/manual/tern_pty.py target/debug/tot
cargo test --locked --lib ui::tui::tern
```

The PTY harness speaks the documented [Tern Surface Protocol](https://docs.stencil.so/tern/protocol/), hosts a scripted OpenAI-compatible model on loopback, and runs in a temporary home/workspace. It checks real file-write refusal/approval, stale and unacknowledged answers, scope labels, motion changes, native history, same-session handoff with a preserved draft, DA1 and missing-capability fallback, opt-out, and terminal restoration. It is not a screenshot or substitute for checking the real Tern host.

For native photography use `python3 tests/manual/tern_pty.py --serve`, then pass the printed endpoint and `--model local-fixture` to the test copy of `tot`. Set a temporary `HOME`, `TOT_CONFIG_DIR`, and `TOT_DATA_DIR`; an explicit `[[permissions.rules]]` entry with `tool="write"` and `action="ask"` guarantees the sample request is presented for review. Do not run it in a real repository.

Implementation reference: the [official SDK](https://github.com/stencil-hq/tern-sdk). Its Rust 0.2.0 publication needs standard-library APIs newer than Totality’s supported Rust, so this frontend implements the subset it uses without adding a protocol dependency.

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
first frame without the eclipse crossing.
