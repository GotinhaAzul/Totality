//! The model and tools only supply text. Kinds, IDs, props and actions are
//! built here, never interpreted from assistant Markdown or tool output.
use super::*;
use render::{BlockKind, ToolStatus};
use std::hash::{DefaultHasher, Hash, Hasher};

pub(super) const EDITOR: &str = "editor";
const LIMIT: usize = 16000;

fn plain(s: &str) -> String {
    let s = crate::sanitize::display(s);
    let mut chars = s.chars();
    let mut out: String = chars.by_ref().take(LIMIT).collect();
    if chars.next().is_some() {
        out.push_str("\n… (continued in the classic view)");
    }
    out
}
fn node(id: &str, k: &str, p: Value, c: Vec<Value>) -> Value {
    let mut v = json!({"id":id,"k":k,"p":p});
    if !c.is_empty() {
        v["c"] = json!(c);
    }
    v
}
fn txt(id: &str, s: &str, role: &str, tone: &str) -> Value {
    node(
        id,
        "text",
        json!({"text":plain(s),"role":role,"tone":tone}),
        vec![],
    )
}
fn btn(id: &str, label: &str, act: &str) -> Value {
    node(
        id,
        "button",
        json!({"text":plain(label),"aria":plain(label),"role":"tot.control","actions":{"click":act}}),
        vec![],
    )
}
fn kind<'a>(c: &wire::Caps, want: &'a str, default: &'a str) -> &'a str {
    if c.kinds.contains(want) {
        want
    } else {
        default
    }
}
fn wrap(id: &str, p: Value, children: Vec<Value>) -> Value {
    node(id, "col", p, children)
}
fn finger(value: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}
// All four layers are small, immutable, surface-owned shapes. No image to
// fetch, timer to tick, bitmap to upload or artwork change while typing.
fn mark(c: &wire::Caps) -> Value {
    let role = if c.reduce {
        "tot.orbit-still"
    } else {
        "tot.orbit"
    };
    if !c.features.contains("styles") {
        return txt("orbit", "◒", role, "accent");
    }
    // Empty layout nodes are elided by the native renderer. A text leaf is a
    // paintable, inert primitive; its marker is hidden by the scoped sheet.
    let r = |id: &str| {
        txt(
            &format!("orbit.{id}"),
            "·",
            &format!("tot.orbit-{id}"),
            "neutral",
        )
    };
    wrap(
        "orbit",
        json!({"role":if c.reduce {"tot.orbit-still"}else{"tot.orbit"},"aria":"Solar eclipse"}),
        vec![r("track"), r("axis"), r("sun"), r("moon"), r("stars")],
    )
}
fn welcome(c: &wire::Caps) -> Value {
    let copy = wrap(
        "intro.copy",
        json!({"role":"tot.intro-copy","gap":"none"}),
        vec![
            txt("issue", "LOCAL CODING WORKBENCH", "tot.kicker", "muted"),
            txt("brand", "Totality", "tot.wordmark", "neutral"),
            txt("subtitle", "Code where you work.", "tot.subtitle", "muted"),
        ],
    );
    node(
        "welcome",
        kind(c, "card", "col"),
        json!({"role":"tot.welcome","mark":c.layout_mark(),"chatPart":"welcome","variant":"bare","gap":"none"}),
        vec![node(
            "welcome.brand",
            kind(c, "row", "col"),
            json!({"role":if c.reduce {"tot.hero-still"}else{"tot.hero"},"align":"center","gap":"none"}),
            vec![copy, mark(c)],
        )],
    )
}
fn transcript_head(c: &wire::Caps) -> Value {
    node(
        "transcript.head",
        kind(c, "row", "col"),
        json!({"role":"tot.transcript-head","align":"center","gap":"sm"}),
        vec![
            txt("log.glyph", "◒", "tot.log-mark", "accent"),
            txt("log.name", "Totality", "tot.log-name", "neutral"),
            txt("log.tag", "SESSION LOG", "tot.log-label", "muted"),
        ],
    )
}
fn model_label(s: &str, compact: bool) -> String {
    let limit = if compact { 14 } else { 32 };
    let mut chars = s.chars();
    let mut label: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        label.push('…');
    }
    label
}
fn text_part(id: &str, label: &str, body: &str, part: &str) -> Value {
    wrap(
        id,
        json!({"chatPart":part,"role":match part {"reply"=>"tot.assistant", "prompt"=>"tot.user",_=>"tot.message"}}),
        vec![
            txt(&format!("{id}.by"), label, "tot.eyebrow", "muted"),
            txt(&format!("{id}.body"), body, "tot.body", "neutral"),
        ],
    )
}
fn block(index: usize, b: &BlockKind, c: &wire::Caps, reviewing: Option<&str>) -> Option<Value> {
    let id = format!("msg{index}");
    Some(match b {
        BlockKind::User(s) => text_part(&id, "You", s, "prompt"),
        BlockKind::Assistant { text, .. } if !text.is_empty() => {
            text_part(&id, "Totality", text, "reply")
        }
        BlockKind::Tool {
            name,
            summary,
            status,
            preview,
            call_id,
            ..
        } => {
            // The same live call has an authoritative preview in the review.
            let review_owns_preview =
                reviewing.is_some_and(|id| !id.is_empty() && call_id.as_deref() == Some(id));
            let (state, word) = match status {
                ToolStatus::Running => ("running", "Running"),
                ToolStatus::Ok => ("done", "Finished"),
                ToolStatus::Error => ("error", "Failed"),
            };
            if c.kinds.contains("tool") {
                node(
                    &id,
                    "tool",
                    json!({"role":"tot.tool","name":plain(name),"title":plain(name),"target":plain(summary),"status":state,"collapsible":true,"collapsed":true,"meta":[word]}),
                    (!review_owns_preview && !preview.is_empty())
                        .then(|| txt(&format!("{id}.out"), preview, "tot.output", "muted"))
                        .into_iter()
                        .collect(),
                )
            } else {
                text_part(&id, &format!("{word} · {}", plain(name)), summary, "note")
            }
        }
        BlockKind::Error { code, message } => {
            text_part(&id, &format!("ERROR · {}", plain(code)), message, "notice")
        }
        BlockKind::Note { title, body, .. } => text_part(&id, title, body, "notice"),
        BlockKind::Compaction {
            reason, summary, ..
        } => text_part(&id, reason, summary, "note"),
        BlockKind::TurnSummary {
            tools,
            failed,
            edited,
            ..
        } => txt(
            &id,
            &format!("Turn complete · {tools} tool calls · {edited} edits · {failed} failed"),
            "tot.summary",
            "muted",
        ),
        _ => return None,
    })
}
// Retry is an editable draft, never an automatic repeat of a tool or mutation.
pub(super) fn retry_prompt(app: &App) -> Option<&str> {
    if app.turn.turn_active || !app.input.is_empty() || !simple(app) {
        return None;
    }
    let mut failed = false;
    for item in app.transcript.surface_blocks().into_iter().rev() {
        match &item.kind {
            BlockKind::Error { .. } | BlockKind::Note { is_error: true, .. } => failed = true,
            BlockKind::User(s) => {
                return (failed && !s.trim().is_empty() && !s.trim_start().starts_with('/'))
                    .then_some(s.as_str());
            }
            _ => {}
        }
    }
    None
}
pub(super) fn simple(app: &App) -> bool {
    app.overlay.pending_mode_confirm.is_none()
        && app.overlay.modal.is_none()
        && app.overlay.pending_ask.is_none()
        && app.overlay.hunk_edit.is_none()
        && app.transcript_search.is_none()
        && !app.queue.is_editing()
}
pub(super) fn extended(app: &App) -> bool {
    app.overlay.hunk_edit.is_some()
        || app.transcript_search.is_some()
        || app.queue.is_editing()
        || match app.overlay.modal.as_ref() {
            Some(ModalData::Picker(m)) => !matches!(m.command.as_str(), "model" | "history"),
            Some(ModalData::Sessions(_)) | None => false,
            _ => true,
        }
}
pub(super) fn opt_id(generation: u64, ch: permission::Choice) -> String {
    let tag = match ch {
        permission::Choice::Allow => "once",
        permission::Choice::AllowSession => "session",
        permission::Choice::AllowAlways => "always",
        permission::Choice::Deny => "no",
        permission::Choice::DenyWithNote => "note",
    };
    format!("ask{generation}.{tag}")
}
// The audit note stored by the core remains in the transcript after the
// decision. While its dock review is live, omit just that newest matching
// copy so that the exact same diff is not shown twice.
fn pending_note(app: &App) -> Option<(String, String)> {
    let a = app.overlay.pending_ask.as_ref()?;
    Some((
        format!(
            "{} · {}",
            if a.provenance {
                "untrusted instructions"
            } else {
                "permission"
            },
            a.request.tool
        ),
        permission::ask_text(&a.request, a.provenance),
    ))
}
fn permission(app: &App) -> Option<Value> {
    use permission::Choice;
    let pending = app.overlay.pending_ask.as_ref()?;
    let request = &pending.request;
    let g = app.overlay.ask_generation;
    let body = permission::ask_text(request, pending.provenance);
    let selected = app.ask_selected();
    let mut choices = vec![];
    let mut scope = None;
    for (i, (choice, long)) in app.ask_choices().iter().enumerate() {
        let id = opt_id(g, *choice);
        let label = match choice {
            Choice::Allow => "Allow once",
            Choice::AllowSession => {
                scope = Some(if pending.provenance {
                    "Session scope: only this exact action and arguments.".to_owned()
                } else if let Some(rule) = &request.session_rule {
                    format!("Session scope: {}.", rule.label())
                } else {
                    long.clone()
                });
                "Allow for this session"
            }
            Choice::AllowAlways => "Always allow (save rule)",
            Choice::Deny => "No, deny",
            Choice::DenyWithNote => "Deny with my draft as the reason",
        };
        let mut b = btn(&id, &format!("{}. {label}", i + 1), "answer");
        b["p"]["role"] = json!("tot.choice");
        b["p"]["aria"] = json!(plain(long));
        b["p"]["on"] = json!(selected == i);
        if selected == i {
            b["p"]["mark"] = json!("pick");
        }
        choices.push(b);
    }
    let mut content = vec![
        txt(
            "review.tag",
            if pending.provenance {
                "UNTRUSTED INSTRUCTIONS"
            } else {
                "ACTION REQUEST"
            },
            "tot.eyebrow",
            "warning",
        ),
        txt(
            "review.title",
            if pending.provenance {
                "Review a sensitive action"
            } else {
                "Permission required"
            },
            "tot.review-title",
            "neutral",
        ),
        // Do not elide or mask any part of a gated subject or its preview.
        txt("review.subject", &body, "tot.subject", "neutral"),
    ];
    if let Some(scope) = scope {
        content.push(txt("review.scope", &scope, "tot.scope", "muted"));
    }
    content.push(wrap(
        "answers",
        json!({"role":"tot.choices","gap":"xs","align":"stretch"}),
        choices,
    ));
    content.push(txt(
        "review.keys",
        "↑ ↓ to select · Enter to confirm · Esc to deny",
        "tot.keys",
        "muted",
    ));
    Some(wrap(
        "review",
        json!({"role":"tot.review","chatPart":"notice","gap":"xs"}),
        content,
    ))
}
pub(super) fn oversized_ask(app: &App) -> bool {
    app.overlay.pending_ask.as_ref().is_some_and(|a| {
        permission::ask_text(&a.request, a.provenance)
            .chars()
            .count()
            > LIMIT
            || app
                .ask_choices()
                .iter()
                .any(|(_, label)| label.chars().count() > LIMIT)
    })
}
type PickerRow = (usize, String, String, String);
pub(super) fn picker_rows(app: &App) -> Option<(String, Vec<PickerRow>)> {
    match app.overlay.modal.as_ref()? {
        ModalData::Sessions(view) => Some((
            "Sessions".into(),
            view.items
                .iter()
                .enumerate()
                .map(|(i, it)| {
                    (
                        i,
                        format!("session{}-{:x}", i, finger(&it.id)),
                        it.preview.clone(),
                        it.when.clone(),
                    )
                })
                .collect(),
        )),
        ModalData::Picker(view) => Some((
            view.title.clone(),
            view.filtered()
                .into_iter()
                .enumerate()
                .map(|(i, it)| {
                    (
                        i,
                        format!(
                            "pick{}-{:x}",
                            i,
                            finger((&view.command, &it.label, &it.description))
                        ),
                        it.label.clone(),
                        it.description.clone(),
                    )
                })
                .collect(),
        )),
        _ => None,
    }
}
pub(super) fn picker_index(app: &App) -> usize {
    match &app.overlay.modal {
        Some(ModalData::Sessions(s)) => s.selected,
        Some(ModalData::Picker(p)) => p.selected,
        _ => 0,
    }
}
pub(super) fn document(app: &App, c: &wire::Caps) -> (Vec<Value>, Option<String>) {
    let all = app.transcript.surface_blocks();
    let start = all.len().saturating_sub(160);
    let mut main = vec![];
    if start > 0 {
        main.push(txt(
            "older",
            &format!("{start} earlier entries · Alt+T opens the full classic transcript"),
            "tot.history",
            "muted",
        ));
    }
    let conversational = all.iter().any(|b| {
        matches!(
            &b.kind,
            BlockKind::User(_) | BlockKind::Assistant { .. } | BlockKind::Tool { .. }
        )
    });
    if conversational {
        // A real first transcript item, not a tall spacer or an overlay.
        // Keep its ID stable for the entire session; never re-seat the draft
        // or force scroll-to-start while tokens are streaming.
        main.insert(0, transcript_head(c));
    } else {
        main.insert(0, welcome(c));
    }
    let gate = pending_note(app);
    let hidden = gate.as_ref().and_then(|(t, v)| {
        all.iter().rposition(
            |b| matches!(&b.kind, BlockKind::Note{title,body,..} if title == t && body == v),
        )
    });
    for (i, b) in all.into_iter().enumerate().skip(start) {
        if Some(i) != hidden
            && let Some(v) = block(
                i,
                &b.kind,
                c,
                app.overlay
                    .pending_ask
                    .as_ref()
                    .map(|a| a.request.call_id.as_str()),
            )
        {
            main.push(v)
        }
    }
    let mut dock = vec![];
    if let Some(p) = permission(app) {
        dock.push(p);
    }
    if let Some(mode) = app.overlay.pending_mode_confirm {
        dock.push(wrap(
            "mode-confirm",
            json!({"role":"tot.review"}),
            vec![
                txt(
                    "mode-title",
                    &format!("Confirm permission mode: {}", mode.label()),
                    "tot.review-title",
                    "warning",
                ),
                txt(
                    "mode-warn",
                    if mode.unrestricted() {
                        "No approvals, deny rules or guards."
                    } else {
                        "Every tool call runs without asking."
                    },
                    "tot.subject",
                    "neutral",
                ),
                btn("keep-mode", "Keep current permissions", "cancel-mode"),
                txt(
                    "mode-keys",
                    "Only the y key confirms this change. Any other key cancels.",
                    "tot.keys",
                    "muted",
                ),
            ],
        ))
    }
    if let Some((title, rows)) = picker_rows(app) {
        let current = picker_index(app);
        let start = current.saturating_sub(4);
        let mut children = vec![txt("picker.title", &title, "tot.review-title", "neutral")];
        if let Some(ModalData::Picker(p)) = &app.overlay.modal {
            children.push(txt(
                "picker.filter",
                &format!("Filter: {}", p.filter),
                "tot.keys",
                "muted",
            ));
        }
        if rows.is_empty() {
            children.push(txt(
                "picker.empty",
                "No matches. Edit the filter or go back to chat.",
                "tot.scope",
                "muted",
            ));
        }
        for (i, id, label, note) in rows
            .iter()
            .skip(start)
            .take(if c.cols < 60 { 5 } else { 9 })
        {
            let mut b = btn(id, label, "choose");
            b["p"]["title"] = json!(plain(note));
            b["p"]["on"] = json!(i == &current);
            if i == &current {
                b["p"]["mark"] = json!("pick");
            }
            b["p"]["role"] = json!("tot.choice");
            children.push(b);
        }
        children.push(btn("picker-close", "Back to chat", "close"));
        dock.push(wrap(
            "picker",
            json!({"role":"tot.list","gap":"xs"}),
            children,
        ));
    }
    let idle = simple(app);
    let active = app.turn.turn_active;
    let editable = idle;
    if active {
        let label = if app.turn.cancelling {
            "Stopping…"
        } else if app.overlay.pending_ask.is_some() {
            "Waiting for your decision"
        } else {
            "Working"
        };
        let mut work = vec![];
        if !c.reduce && app.overlay.pending_ask.is_none() && c.kinds.contains("spinner") {
            work.push(node(
                "pulse",
                "spinner",
                json!({"style":"dots","aria":"Working"}),
                vec![],
            ));
        }
        work.push(txt("state", label, "tot.state", "muted"));
        work.push(btn("stop", "Stop turn", "stop"));
        dock.push(node(
            "working",
            kind(c, "row", "col"),
            json!({"chatPart":"working","role":"tot.controls"}),
            work,
        ));
    }
    if app.overlay.pending_mode_confirm.is_none()
        && let Some((s, _, _)) = &app.notice
    {
        dock.push(txt("notice", s, "tot.notice", "muted"));
    } else if !conversational && idle && !app.header.trust {
        // The idle status timer should neither suppress the actual restriction
        // nor move a centered editor while the user starts typing.
        dock.push(txt("notice", UNTRUSTED_NOTICE, "tot.notice", "muted"));
    }
    let mut composer = vec![];
    if editable {
        composer.push(node(EDITOR,"editor",json!({"role":"tot.editor","text":app.input.text(),"cursor":app.input.before_cursor().encode_utf16().count(),"placeholder":if active{"Steer this turn…"}else if conversational{"Continue the conversation…"}else{"Ask about this workspace, or describe a change…"},"aria":"Message Totality","sendable":!active && app.input.is_empty() && app.jobs.switching.is_none() && app.header.logged_in}),vec![]));
        if let Some(co) = app.current_completion() {
            let mut hints = vec![];
            let selected = app
                .input
                .completion_index
                .min(co.candidates.len().saturating_sub(1));
            for (i, o) in co
                .candidates
                .iter()
                .enumerate()
                .skip(selected.saturating_sub(2))
                .take(5)
            {
                hints.push(format!(
                    "{} {}",
                    if selected == i { "›" } else { " " },
                    o.label
                ));
            }
            if !hints.is_empty() {
                composer.push(txt(
                    "completions",
                    &format!("{}\nTab completes · Enter sends", hints.join("    ")),
                    "tot.keys",
                    "muted",
                ));
            }
        }
        let compact = c.compact();
        let label = if app.header.logged_in {
            app.header.model.as_str()
        } else {
            "Choose model"
        };
        let mut model = btn("model", &model_label(label, compact), "models");
        model["p"]["composerPart"] = json!("model");
        model["p"]["role"] = json!("tot.model");
        model["p"]["title"] = json!(plain(&format!("Choose model · {label}")));
        model["p"]["aria"] = json!(plain(&format!("Choose model: {label}")));
        let mut navigation = vec![
            btn("sessions", "Sessions", "sessions"),
            btn("history", "History", "history"),
        ];
        if retry_prompt(app).is_some() {
            navigation.push(btn("retry", "Edit and retry", "retry"));
        }
        // Reserve the action's hitbox even with an empty draft. The first
        // character must not reflow the toolbar under the user's pointer.
        let mut send = btn("submit", if active { "Steer" } else { "Send" }, "submit");
        send["p"]["role"] = json!("tot.submit");
        send["p"]["variant"] = json!("primary");
        send["p"]["disabled"] = json!(app.input.is_empty());
        let mut bar = vec![
            model,
            node(
                "navigation",
                kind(c, "row", "col"),
                json!({"role":"tot.nav"}),
                navigation,
            ),
        ];
        if c.features.contains("styles") {
            bar.push(txt("bar.spring", "·", "tot.spring", "muted"));
        }
        bar.push(send);
        // Host captions are for folded composers; a compact pane gets an
        // explicit second row, never an overflowing or hidden action.
        composer.push(node("bar", kind(c,"row","col"),json!({
            "composerPart":"bar","responsive":false,"role":if compact {"tot.controls-compact"} else {"tot.controls"},
            "hostChips":if compact {vec![]} else {vec!["place"]}
        }),bar));
    }
    let mut dock_root = vec![];
    if !dock.is_empty() {
        dock_root.push(wrap(
            "lane",
            json!({"role":"tot.lane","mark":c.layout_mark(),"gap":"sm"}),
            dock,
        ));
    }
    if !composer.is_empty() {
        dock_root.push(wrap(
            "composer",
            json!({"composerPart":"composer","role":"tot.composer","mark":c.layout_mark(),"folded":false}),
            composer,
        ));
    }
    (
        vec![
            wrap("main", json!({}), main),
            // Keep the native composer a direct child of dock: this is how
            // floating chat layouts attach its keyboard and workspace decorations.
            wrap("dock", json!({}), dock_root),
        ],
        editable.then(|| EDITOR.to_string()),
    )
}
