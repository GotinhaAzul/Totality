# Totality v0.8.5 — review walkthrough

This candidate consolidates #317, #318, #319, #320 and #321 into one reviewable change. It is not a published release. The objective is a coherent, predictable harness: configuration stays inside Totality, interaction is responsive, and native conversation and vision are explicitly controlled.

## 1. A single place to configure Totality

Alt+S opens the settings panel in both frontends. Scalar settings are editable in place; changing local Omni settings no longer rebuilds the provider or waits for discovery. Audio input/output default to the operating system selection (Auto); selecting a field offers a bounded device discovery picker. No capture or playback is started merely to open the picker.

![Classic settings panel](assets/v0.8.5/settings.png)

![Audio device selection](assets/v0.8.5/devices.png)

Structured global settings have dedicated forms and review: profiles, model profiles, MCP, hooks, permission rules, and verify steps. Changes are reviewed before saving; effects that require reload are identified. Browsing does not execute hooks or launch MCP. Transport and other restricted MCP fields or external sources are not represented as unrestricted CRUD.

![Native Tern collection review](assets/v0.8.5/collections-review.png)

## 2. Provider onboarding without leaving the harness

Settings → Model → Connect a provider (or `/login setup`) opens a guided flow. Credentials stay masked, discovery runs outside the UI event loop, and servers without model listing can use a manual model ID. Testing does not activate the provider; an explicit review and save is required. Endpoint changes do not silently forward credentials pinned to another origin. A stale wizard or competing writer cannot overwrite newer settings.

```mermaid
flowchart TD
 A["Settings or /login setup"] --> B["Endpoint and masked credentials"]
 B --> C["Test connection in background"]
 C --> D{"Models listed?"}
 D -->|Yes| E["Choose model"]
 D -->|No| F["Enter model ID"]
 E --> G["Review destination and changes"]
 F --> G
 G -->|Back or Esc| B
 G -->|Connect and Save| H["Check origin + current stored revision"]
 H -->|Conflict| I["Reject safely; refresh"]
 H -->|Valid| J["Atomic save; apply runtime"]
```

![Tern provider review](assets/v0.8.5/provider-review.png)

## 3. Native conversation, audio and live vision

The conversation interface combines regular chat, audio and live vision while retaining activity visibility. Microphone and output controls are independent; conversation routing uses the selected protocol, with explicit error handling rather than an invisible fallback. This includes the live-vision/chat work from #321.

Before a frame is sent, the interface shows the selected capture source, destination, microphone selection and retention notice. Both frontends must actually render the current selection before confirmation. Narrow layouts cannot accept hidden consent. Changing a pending selection invalidates the previous confirmation. Capture begins only following approval and readiness; cancelling reaps the capture process. Unsupported screen capture (including Wayland/XWayland in this implementation) is reported explicitly.

```mermaid
flowchart TD
 A["Conversation / choose vision"] --> B["Source + reviewed backend + mic + retention"]
 B --> C{"Current consent visible?"}
 C -->|No| D["Wait for rendered UI or widen"]
 D --> B
 C -->|Yes; explicit confirm| E["Validate backend and selected device"]
 E -->|Unavailable| F["Inline error; preserve draft"]
 E -->|Ready| G["Start capture; validate first frame"]
 G --> H["Audio/frames to reviewed destination"]
 H --> I["Chat, captions, activity and independent mute"]
 G -->|Cancel| J["Stop and reap child"]
 H -->|Cancel| J
```

![Native Tern live-vision consent](assets/v0.8.5/vision-consent.png)

![Classic prevents hidden consent at narrow width](assets/v0.8.5/vision-narrow.png)

## 4. Vibe: predictable interaction, not decoration

The contact line shows what Enter will do before it's pressed (open, review, send, enqueue, or retain draft), instead of overloading a generic “Send/Steer” label. During active work an unavailable command remains a draft rather than falsely presenting a steering action. The welcome identity recedes when chat starts. The viewport retains its scroll anchor and draft; history controls no longer cover content in the tested narrow layout.

**Native Tern: previous v0.8.1 vs RC2.** A held command no longer falsely promises Steer.

| Before | After |
| --- | --- |
| ![Previous misleading Steer action](assets/v0.8.5/tern-before.png) | ![RC2 command waits and Draft disabled](assets/v0.8.5/tern-after.png) |

**Classic: same transcript, same scroll position and 32×15 terminal.** The last line was covered; it is now intact.

| Before | After |
| --- | --- |
| ![Previous clipped transcript line](assets/v0.8.5/vibe-before.png) | ![RC2 preserved transcript line](assets/v0.8.5/vibe-after.png) |

```mermaid
flowchart LR
 A["User action"] --> B["Immediate contact-line / state feedback"]
 B --> C{"Allowed now?"}
 C -->|Yes| D["Local action or asynchronous request"]
 C -->|Needs consent| E["Review before effect"]
 C -->|Busy| F["Retain draft; show why"]
 D --> G["Result in original context"]
 E --> G
```

The 150 ms interaction budget is a design target, not a universal SLA. UI latency is affected by host load, rendering and I/O. Local interaction is decoupled from held provider requests; the measured tests do not establish every operation is faster than the baseline.

## 5. Evidence and boundaries

The *RC2* capture and Linux validation source tree is `4b3e1d0050b326e303e55f6892456db3268f71e1` (local source revision `4fc947e0d28c6fc9f3637bcab2e8a36533cc845c`); the native binary SHA-256 is `5a1eb1d7ba130e61cfd71e340abfff1e76d26124126870227c000b2c0d32525f`. Later code cleanup and CI results are reported separately in the PR; screenshots are not represented as later builds. Classic images are rasterized actual PTY output; native Tern images are actual renderer captures. All test endpoints and credentials shown are fixtures.

| Exact RC2 local validation | Result |
| --- | --- |
| Native library | 1,492 passed, 3 ignored; 2 environmental failures (bubblewrap cannot create NETLINK_ROUTE socket in this cloud) |
| Entrypoint integrations | 25/25 passed |
| Terminal oracle | 5/5 passed |
| Provider guided flows | 6/6 passed |
| Credential origin, concurrent writes and cancellation | 16/16 passed |
| Structured settings | 2/2 passed |
| Live vision consent / failure paths | 2/2 passed |
| Live vision shutdown and process cleanup | 2/2 passed |
| Valid named virtual microphone + real lavfi PNG, loopback FC | 2/2 passed |
| Vibe smoke and visual comparison | Passed in Classic and native Tern |

The positive vision test sent real nonzero virtual PCM and validated PNG frames to a local scripted backend; it did not run a real MiniCPM or LFM model. The tests do not qualify physical microphones, cameras, all ALSA hotplug paths or platform-specific drivers. Unrelated ALSA aliases may still emit runtime diagnostics on some valid-device/hotplug paths. Linux cloud tests do not substitute for Windows/macOS CI or hardware qualification. No personal computer was modified. Platform CI and the final code review remain separate gates.

## Review checklist

- [ ] Open Settings, select Auto or a specific device, and navigate without returning to chat.
- [ ] Set up a provider; inspect the destination, credentials and cancellation behavior.
- [ ] Review a structured settings edit before saving.
- [ ] Inspect conversation/vision consent and narrow-window behavior.
- [ ] Verify the new contact line and scroll behavior in both frontends.
- [ ] Review final exact-head CI and limitations before authorizing merge/release.

## Final integration follow-up

Source tree `b3914083be11ac901ca869a5b0cbb1fc4e922400` added mechanical strict MSRV lint cleanup after RC2. Rust 1.88 Clippy all-targets passed for both portable and native Omni on that tree. CI then exposed two stale/unsafe timing assumptions in the fixtures and one real Classic consent interaction defect:

- Tern's unconfigured conversation now has a new presentation. The held-backend test verifies the actual welcome, disabled live-media route and setup controls, still checking persistence, no ordinary provider request and next-key behavior. 4/4 native + 4/4 portable, exact Rust wrapper passed.
- An identical Classic repaint was incorrectly revoking a consent choice that had already been visibly rendered, so legitimate Enter was occasionally ignored. The fix preserves only the same previously visible generation; new, hidden or changed choices still require a fresh visible confirmation. The independent reviewer verified no weakening of consent, stale selection, resize, typeahead or Tern ACK. Controlled RED→GREEN reproduced identical repaint and exactly one connection after confirmation, with zero media before readiness. Three complete Classic/Tern pairs using the same pinned CI dependencies passed (6/6).
- The macOS PTY fallback test timed out after Ctrl+D without draining the output. The fixture now waits for a complete Classic frame, sends one quit key and drains while keeping the same 8-second watchdog, exact exit and terminal restoration checks. Actual 256 KiB PTY calibration reproduces the deadlock in the old fixture; 7/7 oracle controls and 6/6 wire tests in both native and portable passed. The macOS-specific root cause remains a hypothesis until CI reruns.

Final production tree `ef0cacd3ecadfa41c9b24eaf27db5d5da19cf420`; native executable SHA-256 `f706fcc852c40618c868eee567b236de9c0e2421ca2fd9ec37327895461434ba`. Full native library **1,493 passed, 3 ignored, 2 unchanged environmental bubblewrap failures**; strict native library Clippy passed. The definitive source tree `aba4578c9c8375372c3871db6445c09b14b94679` differs from the tested RC5 production tree solely in the two Python test-driver files. Platform CI rerun remains a review gate. Images are clearly from RC2, not the current binary; the RC4 audio picker was also recaptured and bit-identical. No physical devices or actual model inference were tested.
