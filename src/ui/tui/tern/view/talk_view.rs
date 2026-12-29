//! Native conversation projection onto TSP, not a second media or agent path.
use super::*;
use crate::ui::talk::{Presentation, meter_parts};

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
            MicAction::Record => ("Mic off · Alt+M record", false),
            MicAction::Commit => ("Mic ON · Alt+M send", true),
            MicAction::Cancel => ("Mic opening · Alt+M cancel", false),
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

/// A centered level, never a rolling trace or motion inferred from activity.
/// Stable node ids and quantization to visible cells keep repeated equal
/// levels out of the wire diff.
fn meter(id: &str, role: &str, label: &str, level: f32, width: usize, no_color: bool) -> Value {
    let (left, filled, right) = meter_parts(level, width);
    let left = "─".repeat(left);
    let center = "━".repeat(filled);
    let right = "─".repeat(right);
    let percentage = format!(" · {:3}%", (level.clamp(0.0, 1.0) * 100.0).round() as u32);
    let mut value = spans(
        id,
        role,
        &[
            (&left, "dim"),
            (&center, "strong"),
            (&right, "dim"),
            (&percentage, "muted"),
        ],
    );
    value["p"]["mark"] = json!(if no_color { "mono" } else { "color" });
    value["p"]["aria"] = json!(format!(
        "{label} level {}%",
        (level.clamp(0.0, 1.0) * 100.0).round() as u32
    ));
    value
}

fn caption(id: &str, label: &str, text: &str) -> Value {
    // Text only: no Markdown, executable snippets or remote images in the
    // conversation projection. Long captions are already bounded by TalkView.
    let label_id = format!("{id}.label");
    let body_id = format!("{id}.text");
    wrap(
        id,
        json!({"role":"tot.talk-caption","gap":"xs"}),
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
    let (privacy, tone) = if let Some(origin) = p.destination {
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
    // On a narrow/minimal host, allow a small centered bar without creating
    // horizontal scrolling. On a wide host the harness gets its own column.
    let width = (if wide {
        usize::from(caps.cols) * 2 / 3
    } else {
        usize::from(caps.cols)
    })
    .saturating_sub(12)
    .clamp(6, 32);
    let mut mic_level = 0.0;
    let mut model_level = 0.0;
    for (user, level) in p.meter_lanes() {
        if user {
            mic_level = level;
        } else {
            model_level = level;
        }
    }
    let speaker = if p.playback_active {
        "Speaker playing"
    } else if p.playback_buffering {
        "Speaker starting"
    } else if !p.speaker_available || p.protocol.is_none() {
        "Speaker unavailable/off"
    } else if p.speaker_on {
        "Speaker ready"
    } else {
        "Speaker idle"
    };
    let mut voice = vec![
        txt("talk-destination", &privacy, "tot.talk-destination", tone),
        txt("talk-state", p.state, "tot.talk-state", state_tone),
        node(
            "talk-controls",
            kind(caps, "row", "col"),
            json!({"role":"tot.talk-controls","gap":"sm"}),
            vec![
                mic.node(),
                txt("talk-speaker", speaker, "tot.talk-speaker", "muted"),
            ],
        ),
        txt(
            "talk-meter-user-label",
            "You · microphone",
            "tot.talk-label",
            "muted",
        ),
        meter(
            "talk-meter-user",
            "tot.talk-meter-user",
            "Microphone",
            mic_level,
            width,
            app.theme.no_color,
        ),
        txt(
            "talk-meter-model-label",
            "Model · speaker",
            "tot.talk-label",
            "muted",
        ),
        meter(
            "talk-meter-model",
            "tot.talk-meter-model",
            "Speaker",
            model_level,
            width,
            app.theme.no_color,
        ),
    ];
    if mic_level <= 0.0 && model_level <= 0.0 {
        voice.push(txt(
            "talk-meter-idle",
            p.meter_idle_text(),
            "tot.talk-label",
            "muted",
        ));
    }
    if let Some(error) = p.audio_error.or(p.unavailable) {
        voice.push(txt("talk-error", error, "tot.talk-error", "warning"));
    }
    if !p.view.user_text().is_empty() {
        voice.push(caption("talk-caption-user", "You", p.view.user_text()));
    }
    let (caption_label, response) = p.view.caption();
    if !response.is_empty() {
        voice.push(caption("talk-caption-model", caption_label, response));
    }
    voice.push(txt(
        "talk-keys",
        "Alt+C chat · Esc stop · live screen unavailable",
        "tot.talk-label",
        "muted",
    ));
    let mut rows = Vec::new();
    for (i, (name, detail, status)) in p.view.recent_tools().enumerate() {
        let (mark, tone) = match status {
            ToolStatus::Running => ("Running", "muted"),
            ToolStatus::Ok => ("Done", "success"),
            ToolStatus::Error => ("Error", "error"),
        };
        rows.push(txt(
            &format!("talk-receipt-{i}"),
            &format!("{mark} · {name} {detail}"),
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
    let mut plans: Vec<Value> = p
        .plan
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
        })
        .collect();
    if p.plan.len() > 12 {
        plans.push(txt(
            "talk-plan-more",
            &format!("+{} steps · Alt+C for details", p.plan.len() - 12),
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
                vec![
                    wrap(
                        "talk-conversation",
                        json!({"role":"tot.talk-conversation","gap":"sm"}),
                        voice,
                    ),
                    wrap(
                        "talk-harness",
                        json!({"role":"tot.talk-harness","gap":"sm"}),
                        harness,
                    ),
                ],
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
    fn meter_styles_address_only_the_semantic_filled_span() {
        let css = include_str!("../theme.css");
        for role in ["tot.talk-meter-user", "tot.talk-meter-model"] {
            assert!(css.contains(&format!(
                "[data-role=\"{role}\"][data-mark=\"color\"] > .sf-t-strong"
            )));
            assert!(!css.contains(&format!("[data-role=\"{role}\"][data-mark=\"color\"] {{")));
        }
        assert!(!css.contains("[data-mark=\"color\"] > :nth-child"));
    }

    #[test]
    fn meter_is_centered_bounded_and_contains_no_history() {
        for width in [6, 15, 32] {
            for level in [0.0, 0.1, 0.6, 1.0] {
                let m = meter(
                    "bar",
                    "tot.talk-meter-user",
                    "Microphone",
                    level,
                    width,
                    false,
                );
                let parts = m["p"]["spans"].as_array().unwrap();
                let counts: Vec<_> = parts[..3]
                    .iter()
                    .map(|p| p["t"].as_str().unwrap().chars().count())
                    .collect();
                assert_eq!(counts.iter().sum::<usize>(), width);
                assert!(counts[0].abs_diff(counts[2]) <= 1);
                assert_eq!(counts[1] == 0, level == 0.0);
                if level == 1.0 {
                    assert_eq!(counts[1], width);
                }
                assert_eq!(m["p"]["role"], "tot.talk-meter-user");
            }
        }
    }
}
