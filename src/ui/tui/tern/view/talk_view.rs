//! Native conversation projection onto TSP, not a second media or agent path.
use super::*;
use crate::ui::talk::{
    MeterShape, MeterSnapshot, Presentation, format_recording_timer, format_tool_ms, meter_width,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MicAction {
    Record,
    Commit,
    Cancel,
}

fn protocol(app: &App) -> Result<&'static str, String> {
    app.core()
        .ok_or_else(|| "No model selected".to_owned())
        .and_then(|core| crate::agent::omni::availability(core))
}

fn action(p: &Presentation<'_>) -> Option<MicAction> {
    if p.mic_on {
        Some(MicAction::Commit)
    } else if p.mic_opening {
        Some(MicAction::Cancel)
    } else if p.mic_available {
        Some(MicAction::Record)
    } else {
        None
    }
}

pub(super) fn mic_action(app: &App) -> Option<MicAction> {
    if !app.talk_compact() || !simple(app) {
        return None;
    }
    let protocol = protocol(app);
    action(&app.talk_presentation(
        &[],
        None,
        protocol.as_ref().copied().map_err(String::as_str),
        None,
    ))
}

/// The host button is an explicit capture/send/cancel gesture, never an
/// unversioned toggle. An old frame cannot open a new recording, and a rapid
/// repeated activation cannot accidentally commit the recording it just opened.
#[derive(Default)]
pub(super) struct MicControl {
    serial: u64,
    ticket: Option<(MicAction, String, Option<u64>)>,
}

impl MicControl {
    pub(super) fn refresh(&mut self, current: Option<MicAction>) {
        if self.ticket.as_ref().map(|(action, ..)| *action) == current {
            return;
        }
        self.ticket = current.map(|action| {
            self.serial += 1;
            (action, format!("talk-mic-{}", self.serial), None)
        });
    }

    pub(super) fn rendered(&mut self, frame: u64) {
        if let Some((_, _, shown)) = &mut self.ticket {
            shown.get_or_insert(frame);
        }
    }

    pub(super) fn consume(&mut self, event: &Value, visible: impl Fn(u64) -> bool) -> bool {
        if event["sf"] != wire::SF || event["ev"] != "action" || event["act"] != "talk-mic" {
            return false;
        }
        let granted = self.ticket.as_ref().is_some_and(|(_, id, shown)| {
            event["id"].as_str() == Some(id.as_str()) && shown.is_some_and(visible)
        });
        if granted {
            self.ticket = None;
        }
        granted
    }

    fn node(&self) -> Value {
        let Some((action, id, _)) = &self.ticket else {
            return txt("talk-mic", "Mic unavailable", "tot.talk-mic", "muted");
        };
        let (label, hot) = match action {
            MicAction::Record => ("Start microphone", false),
            MicAction::Commit => ("Mic ON · Finish recording", true),
            MicAction::Cancel => ("Opening mic · Cancel", false),
        };
        let mut control = btn(id, label, "talk-mic");
        control["p"]["role"] = json!(if hot {
            "tot.control-hot"
        } else {
            "tot.control"
        });
        // Recording must be initiated through the one-shot click or the
        // existing explicit hotkey. A host key binding is not another source.
        wrap("talk-mic", json!({"role":"tot.talk-mic"}), vec![control])
    }
}

/// One fixed set of columns, centered on a neutral rail. Real 4-band PCM
/// energy and peak transients shape the *horizontal* active footprint and
/// its vertical radii. Columns stay fixed and symmetric; silence is neutral.
/// Compact style runs preserve all blank slots even in hosts that omit empty
/// text spans.
fn meter_snapshot(
    id: &str,
    role: &str,
    label: &str,
    snapshot: MeterSnapshot,
    width: usize,
    no_color: bool,
) -> Value {
    const RADIUS: usize = 3;
    const PIXEL: char = '▪';
    const BLANK: char = '⠀'; // U+2800, a fixed-width blank that is not whitespace.
    let level = if snapshot.level.is_finite() {
        snapshot.level.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let clean = if level <= 0.0 {
        MeterSnapshot::default()
    } else {
        MeterSnapshot { level, ..snapshot }
    };
    let mark = if no_color { "mono" } else { "color" };
    let row_role = format!("{role}-row");
    let shape = MeterShape::new(clean, width);
    let radii: Vec<_> = (0..width)
        .map(|column| (shape.active(column), shape.radius(column, RADIUS)))
        .collect();
    let rows = (0..=RADIUS * 2)
        .map(|row| {
            let distance = row.abs_diff(RADIUS);
            let mut runs: Vec<(String, &str)> = Vec::new();
            for &(active, radius) in &radii {
                let (pixel, style) = if active && distance <= radius {
                    (PIXEL, "strong")
                } else if distance == 0 {
                    (PIXEL, "dim")
                } else {
                    (BLANK, "dim")
                };
                if let Some((text, previous)) = runs.last_mut()
                    && *previous == style
                {
                    text.push(pixel);
                } else {
                    runs.push((pixel.to_string(), style));
                }
            }
            let parts: Vec<_> = runs
                .iter()
                .map(|(text, style)| (text.as_str(), *style))
                .collect();
            let mut value = spans(&format!("{id}.row{row}"), &row_role, &parts);
            value["p"]["mark"] = json!(mark);
            value
        })
        .collect();
    wrap(
        id,
        json!({
            "role":role,
            "mark":mark,
            "aria":format!("{label} level {}%", (level*100.0).round() as u32),
        }),
        rows,
    )
}

#[cfg(test)]
fn meter(id: &str, role: &str, label: &str, level: f32, width: usize, no_color: bool) -> Value {
    meter_snapshot(
        id,
        role,
        label,
        MeterSnapshot::from_level(level),
        width,
        no_color,
    )
}

/// One level display follows the currently speaking source. Both are
/// displayed only if both real PCM levels are positive in this frame.
/// A silent open device keeps one neutral rail, never a second empty grid.
fn meter_nodes_snapshots(
    mic: MeterSnapshot,
    speaker: MeterSnapshot,
    mic_on: bool,
    playing: bool,
    width: usize,
    no_color: bool,
) -> Vec<Value> {
    let (show_mic, show_speaker) = if mic.level > 0.0 || speaker.level > 0.0 {
        (mic.level > 0.0, speaker.level > 0.0)
    } else {
        (mic_on || !playing, !mic_on && playing)
    };
    let mut nodes = Vec::with_capacity(4);
    if show_mic {
        let label = if mic_on || mic.level > 0.0 {
            "You · microphone"
        } else {
            "Audio level"
        };
        nodes.push(txt(
            "talk-meter-user-label",
            label,
            "tot.talk-label",
            "muted",
        ));
        nodes.push(meter_snapshot(
            "talk-meter-user",
            "tot.talk-meter-user",
            if mic_on || mic.level > 0.0 {
                "Microphone"
            } else {
                "Audio"
            },
            mic,
            width,
            no_color,
        ));
    }
    if show_speaker {
        nodes.push(txt(
            "talk-meter-model-label",
            "Model · speaker",
            "tot.talk-label",
            "muted",
        ));
        nodes.push(meter_snapshot(
            "talk-meter-model",
            "tot.talk-meter-model",
            "Speaker",
            speaker,
            width,
            no_color,
        ));
    }
    nodes
}

#[cfg(test)]
fn meter_nodes(
    mic: f32,
    speaker: f32,
    mic_on: bool,
    playing: bool,
    width: usize,
    no_color: bool,
) -> Vec<Value> {
    meter_nodes_snapshots(
        MeterSnapshot::from_level(mic),
        MeterSnapshot::from_level(speaker),
        mic_on,
        playing,
        width,
        no_color,
    )
}

fn caption(id: &str, label: &str, text: &str, source: &str) -> Value {
    // Text only: no Markdown, executable snippets or remote images in the
    // conversation projection. Long captions are already bounded by TalkView.
    let label_id = format!("{id}.label");
    let body_id = format!("{id}.text");
    wrap(
        id,
        json!({"role":"tot.talk-caption","mark":source,"gap":"xs"}),
        vec![
            txt(&label_id, label, "tot.talk-label", "muted"),
            txt(&body_id, text, "tot.talk-caption-text", "neutral"),
        ],
    )
}

pub(super) fn document(app: &App, caps: &wire::Caps, mic: &MicControl) -> Value {
    let plan = app.visible_plan();
    let attention = app.attention();
    let protocol = protocol(app);
    let destination = app
        .core()
        .and_then(|core| crate::agent::omni::remote_recipient(core));
    let p = app.talk_presentation(
        &plan,
        attention.as_ref().map(|a| a.what.as_str()),
        protocol.as_ref().copied().map_err(String::as_str),
        destination.as_deref(),
    );
    let wide = caps.cols >= 76 && !caps.compact() && has(caps, "row");
    let state_tone = match p.state_role {
        Role::Success => "success",
        Role::Warning => "warning",
        Role::Error => "error",
        _ => "muted",
    };
    let (privacy, tone) = if matches!(
        app.config.omni.protocol,
        crate::config::OmniProtocol::Disabled
    ) {
        (
            "Messages go to ordinary chat · live media off".to_owned(),
            "muted",
        )
    } else if let Some(origin) = p.destination {
        (
            format!("Live media endpoint: {origin} · server may retain media"),
            "warning",
        )
    } else if p.protocol.is_some() {
        (
            "Live media endpoint: local server · may retain media".to_owned(),
            "muted",
        )
    } else {
        (
            "Native media unavailable · microphone off".to_owned(),
            "muted",
        )
    };
    // Resize chooses a fixed odd number of columns for each viewport, not
    // for each level. On a narrow host keep enough padding for the meter.
    let available = (if wide {
        usize::from(caps.cols) * 2 / 3
    } else {
        usize::from(caps.cols)
    })
    .saturating_sub(16);
    let width = meter_width(available);
    let mut mic_snapshot = MeterSnapshot::default();
    let mut model_snapshot = MeterSnapshot::default();
    for (user, snapshot) in p.meter_lanes() {
        if user {
            mic_snapshot = snapshot;
        } else {
            model_snapshot = snapshot;
        }
    }
    let speaker = if p.playback_active {
        "Speaker playing"
    } else if p.playback_buffering {
        "Speaker starting"
    } else if p.speaker_muted {
        "Speaker muted"
    } else if !p.speaker_available || p.protocol.is_none() {
        "Speaker unavailable/off"
    } else if p.speaker_on {
        "Speaker ready"
    } else {
        "Speaker idle"
    };
    let state_text = if let Some(elapsed) = p.recording_elapsed {
        format!(
            "{} · {}",
            p.state,
            format_recording_timer(elapsed, p.max_audio_seconds)
        )
    } else if let Some(elapsed) = p.turn_elapsed
        && elapsed >= std::time::Duration::from_millis(200)
    {
        format!("{} · {:.1}s", p.state, elapsed.as_secs_f64())
    } else {
        p.state.to_owned()
    };
    let welcome = p.welcome();
    let mut voice = Vec::new();
    if welcome {
        voice.push(txt(
            "talk-welcome",
            "How can I help?",
            "tot.talk-title",
            "neutral",
        ));
        voice.push(txt(
            "talk-guide",
            "Type a message, speak or share what you see.",
            "tot.talk-label",
            "muted",
        ));
    }
    voice.push(txt(
        "talk-destination",
        &privacy,
        "tot.talk-destination",
        tone,
    ));
    if !welcome || !p.setup_needed {
        voice.push(txt("talk-state", &state_text, "tot.talk-state", state_tone));
    }
    let mut controls = Vec::new();
    if app.talk_setup_available() && !p.mic_available {
        controls.push(btn("talk-voice-setup", "Set up voice", "talk-voice-setup"));
    } else if p.mic_on && !app.talk_compact() {
        controls.push(txt("talk-mic", "Mic ON", "tot.talk-mic", "warning"));
    } else {
        controls.push(mic.node());
    }
    if app.talk_setup_available() {
        controls.push(btn("talk-vision", "Share vision", "talk-vision"));
        let mut setup = btn("talk-setup", "Omni settings", "talk-setup");
        setup["p"]["role"] = json!("tot.control");
        controls.push(setup);
    }
    if p.playback_active || p.playback_buffering {
        controls.push(btn("talk-mute", "Mute reply", "talk-mute"));
    }
    voice.push(node(
        "talk-controls",
        kind(caps, "row", "col"),
        json!({"role":"tot.talk-controls","gap":"sm"}),
        controls,
    ));
    if !welcome {
        voice.push(txt("talk-speaker", speaker, "tot.talk-speaker", "muted"));
        let mut stage = meter_nodes_snapshots(
            mic_snapshot,
            model_snapshot,
            p.mic_on,
            p.playback_active,
            width,
            app.theme.no_color,
        );
        if mic_snapshot.level <= 0.0 && model_snapshot.level <= 0.0 {
            stage.push(txt(
                "talk-meter-idle",
                p.meter_idle_text(),
                "tot.talk-label",
                "muted",
            ));
        }
        voice.push(wrap(
            "talk-stage",
            json!({"role":"tot.talk-stage","gap":"xs"}),
            stage,
        ));
    }
    if let Some(error) = p.audio_error.or(p.unavailable) {
        voice.push(txt("talk-error", error, "tot.talk-error", "warning"));
    }
    if !p.view.user_text().is_empty() {
        voice.push(caption(
            "talk-caption-user",
            "You",
            p.view.user_text(),
            "user",
        ));
    }
    let (caption_label, response) = p.visible_caption();
    if !response.is_empty() {
        voice.push(caption(
            "talk-caption-model",
            caption_label,
            response,
            "model",
        ));
    }
    voice.push(txt(
        "talk-keys",
        if welcome {
            "Enter on an empty prompt for actions"
        } else {
            "Tab actions · Esc stops active work"
        },
        "tot.talk-label",
        "muted",
    ));
    let mut rows = Vec::new();
    for (i, (name, detail, status, timing_ms)) in p.view.recent_tools().enumerate() {
        let (mark, tone) = match status {
            ToolStatus::Running => ("Running", "muted"),
            ToolStatus::Ok => ("Done", "success"),
            ToolStatus::Error => ("Error", "error"),
        };
        let suffix = timing_ms
            .map(|ms| format!(" · {}", format_tool_ms(ms)))
            .unwrap_or_default();
        rows.push(txt(
            &format!("talk-receipt-{i}"),
            &format!("{mark} · {name} {detail}{suffix}"),
            "tot.talk-receipt",
            tone,
        ));
    }
    if rows.is_empty() {
        rows.push(txt(
            "talk-no-tools",
            "No tool activity",
            "tot.talk-label",
            "muted",
        ));
    }
    let mut plans = Vec::new();
    if !p.plan.is_empty() {
        let done = p
            .plan
            .iter()
            .filter(|(_, status)| *status == PlanStatus::Completed)
            .count();
        plans.push(txt(
            "talk-plan-header",
            &format!("Plan · {done}/{}", p.plan.len()),
            "tot.talk-label",
            "muted",
        ));
    }
    plans.extend(
        p.plan
            .iter()
            .take(12)
            .enumerate()
            .map(|(i, (title, status))| {
                let (mark, tone) = match status {
                    PlanStatus::Pending => ("○", "muted"),
                    PlanStatus::InProgress => ("▸", "neutral"),
                    PlanStatus::Completed => ("✓", "success"),
                };
                txt(
                    &format!("talk-plan-{i}"),
                    &format!("{mark} {title}"),
                    "tot.talk-plan-item",
                    tone,
                )
            }),
    );
    if p.plan.len() > 12 {
        plans.push(txt(
            "talk-plan-more",
            &format!("+{} steps · Chat for details", p.plan.len() - 12),
            "tot.talk-label",
            "muted",
        ));
    }
    let mut harness = vec![txt(
        "talk-harness-title",
        &if p.active_tools == 0 {
            "Harness".into()
        } else {
            format!("Harness · {} active", p.active_tools)
        },
        "tot.talk-title",
        "neutral",
    )];
    if let Some(attention) = p.attention {
        harness.push(txt(
            "talk-attention",
            attention,
            "tot.talk-attention",
            "warning",
        ));
    }
    harness.extend([
        wrap(
            "talk-receipts",
            json!({"role":"tot.talk-receipts","gap":"xs"}),
            rows,
        ),
        wrap(
            "talk-plan",
            json!({"role":"tot.talk-plan","gap":"xs"}),
            plans,
        ),
    ]);
    wrap(
        "talk",
        json!({"role":"tot.talk","mark":caps.layout_mark(),"gap":"sm"}),
        vec![
            txt(
                "talk-title",
                &format!("Conversation · {}", p.protocol.unwrap_or("not configured")),
                "tot.talk-title",
                "neutral",
            ),
            node(
                "talk-body",
                if wide { "row" } else { "col" },
                json!({"role":"tot.talk-body","gap":"md","responsive":false}),
                {
                    let mut panels = vec![wrap(
                        "talk-conversation",
                        json!({"role":"tot.talk-conversation","gap":"sm"}),
                        voice,
                    )];
                    if !welcome {
                        panels.push(wrap(
                            "talk-harness",
                            json!({"role":"tot.talk-harness","gap":"sm"}),
                            harness,
                        ));
                    }
                    panels
                },
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mic_click_is_one_shot_and_requires_ack_of_the_current_generation() {
        let mut control = MicControl::default();
        control.refresh(Some(MicAction::Record));
        let click = |id| json!({"ev":"action","sf":"totality","act":"talk-mic","id":id});
        assert!(!control.consume(&click("talk-mic-1"), |_| true));
        control.rendered(5);
        assert!(!control.consume(&click("talk-mic-1"), |frame| frame < 5));
        assert!(control.consume(&click("talk-mic-1"), |frame| frame == 5));
        assert!(!control.consume(&click("talk-mic-1"), |_| true));
        control.refresh(Some(MicAction::Commit));
        control.rendered(6);
        assert!(!control.consume(&click("talk-mic-1"), |_| true));
        // A modal invalidates the lease; returning to the same action does
        // not reauthorize the old native control.
        control.refresh(None);
        control.refresh(Some(MicAction::Commit));
        control.rendered(7);
        assert!(!control.consume(&click("talk-mic-2"), |_| true));
        assert!(control.consume(&click("talk-mic-3"), |frame| frame == 7));
    }

    #[test]
    fn one_meter_follows_the_speaking_source_except_actual_duplex() {
        // Use the same measured PCM-to-level path as the two device lanes.
        use crate::media::audio::AudioLevel;
        use crate::ui::talk::LiveMeter;
        let mut input = LiveMeter::default();
        input.observe(AudioLevel::from_pcm(&[8_192; 320]).rms);
        let mut output = LiveMeter::default();
        output.observe(AudioLevel::from_pcm(&[4_096; 480]).rms);
        let microphone = input.level();
        let playback = output.level();
        for (mic, speaker, mic_on, playing, expected) in [
            (0.0, 0.0, false, false, vec!["talk-meter-user"]),
            (0.0, 0.0, true, true, vec!["talk-meter-user"]),
            (0.0, 0.0, false, true, vec!["talk-meter-model"]),
            (microphone, 0.0, true, true, vec!["talk-meter-user"]),
            (0.0, playback, true, true, vec!["talk-meter-model"]),
            (
                microphone,
                playback,
                true,
                true,
                vec!["talk-meter-user", "talk-meter-model"],
            ),
        ] {
            let nodes = meter_nodes(mic, speaker, mic_on, playing, 21, false);
            let grids: Vec<_> = nodes.iter().filter(|node| node["k"] == "col").collect();
            assert_eq!(
                grids
                    .iter()
                    .map(|node| node["id"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                expected
            );
            assert_eq!(nodes.len(), expected.len() * 2);
            for grid in grids {
                let has_energy = if grid["id"] == "talk-meter-user" {
                    mic > 0.0
                } else {
                    speaker > 0.0
                };
                let rows = grid["c"].as_array().unwrap();
                assert_eq!(rows.len(), 7);
                let center = rows[3]["p"]["spans"].as_array().unwrap();
                assert_eq!(center.iter().any(|span| span["s"] == "strong"), has_energy);
                if !has_energy {
                    assert!(center.iter().all(|span| span["s"] == "dim"));
                }
                assert_eq!(rows[3]["p"]["text"], "▪".repeat(21));
            }
        }
    }

    #[test]
    fn meter_styles_address_only_the_semantic_filled_span() {
        let css = include_str!("../theme.css");
        for role in ["tot.talk-meter-user", "tot.talk-meter-model"] {
            assert!(css.contains(&format!(
                "[data-role=\"{role}-row\"][data-mark=\"color\"] > .sf-t-strong"
            )));
            for node_role in [role.to_owned(), format!("{role}-row")] {
                assert!(!css.contains(&format!(
                    "[data-role=\"{node_role}\"][data-mark=\"color\"] {{"
                )));
            }
        }
        assert!(!css.contains("[data-mark=\"color\"] > :nth-child"));
    }

    fn meter_pixels(m: &Value, width: usize) -> Vec<Vec<(char, bool)>> {
        let rows = m["c"].as_array().unwrap();
        assert_eq!(rows.len(), 7);
        rows.iter()
            .enumerate()
            .map(|(i, row)| {
                assert_eq!(row["id"], format!("bar.row{i}"));
                assert_eq!(row["k"], "text");
                assert_eq!(row["p"]["role"], "tot.talk-meter-user-row");
                let pixels: Vec<_> = row["p"]["spans"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|p| {
                        let strong = p["s"] == "strong";
                        p["t"].as_str().unwrap().chars().map(move |ch| (ch, strong))
                    })
                    .collect();
                assert_eq!(pixels.len(), width);
                assert_eq!(row["p"]["text"].as_str().unwrap().chars().count(), width);
                pixels
            })
            .collect()
    }

    #[test]
    fn meter_grows_vertically_on_fixed_symmetric_columns_and_clears_on_silence() {
        for available in [7, 15, 32, 80] {
            let width = meter_width(available);
            assert!(
                width <= available && width <= crate::ui::talk::METER_MAX_WIDTH && width & 1 == 1
            );
            let mut previous = 0;
            let mut previous_width = 0;
            for level in [0.0, 0.1, 0.3, 0.6, 1.0] {
                let m = meter(
                    "bar",
                    "tot.talk-meter-user",
                    "Microphone",
                    level,
                    width,
                    false,
                );
                assert_eq!(m["k"], "col");
                assert_eq!(m["p"]["role"], "tot.talk-meter-user");
                assert_eq!(m["p"]["mark"], "color");
                let rows = meter_pixels(&m, width);
                let active = rows.iter().flatten().filter(|(_, strong)| *strong).count();
                assert!(active >= previous);
                previous = active;
                let active_width = rows[3].iter().filter(|(_, strong)| *strong).count();
                assert!(active_width >= previous_width);
                previous_width = active_width;
                if width >= 21 && level == 0.3 {
                    assert!(active_width < width);
                }
                if width >= 21 && level == 1.0 {
                    assert!(active_width > width / 2);
                }
                for (y, row) in rows.iter().enumerate() {
                    for (x, cell) in row.iter().enumerate() {
                        assert_eq!(*cell, row[width - 1 - x], "horizontal symmetry");
                        assert_eq!(*cell, rows[6 - y][x], "vertical symmetry");
                        if level == 0.0 {
                            assert_eq!(*cell, (if y == 3 { '▪' } else { '⠀' }, false));
                        }
                        if y == 3 {
                            assert_eq!(cell.0, '▪', "fixed rail across all levels");
                            let shape = MeterShape::new(MeterSnapshot::from_level(level), width);
                            assert_eq!(cell.1, shape.active(x), "only current footprint colored");
                        }
                    }
                }
                if level == 1.0 {
                    assert!(rows[0][width / 2].1 && rows[6][width / 2].1);
                } else if level == 0.0 {
                    assert_eq!(active, 0);
                }
            }
            // A new silent frame has no memory of the preceding full peak,
            // including invalid/non-finite PCM levels.
            let silent = meter("bar", "tot.talk-meter-user", "Microphone", 0.0, width, true);
            let invalid = meter(
                "bar",
                "tot.talk-meter-user",
                "Microphone",
                f32::NAN,
                width,
                true,
            );
            assert_eq!(silent, invalid);
            assert_eq!(silent["p"]["mark"], "mono");
            assert_eq!(silent["p"]["aria"], "Microphone level 0%");
            assert!(
                silent["c"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|row| row["p"]["mark"] == "mono")
            );
            assert_eq!(
                meter_pixels(&silent, width),
                meter_pixels(
                    &meter(
                        "bar",
                        "tot.talk-meter-user",
                        "Microphone",
                        0.0,
                        width,
                        false
                    ),
                    width
                )
            );
        }
    }
}
