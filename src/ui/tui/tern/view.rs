//! The model and tools only supply text. Kinds, IDs, props and actions are
//! built here, never interpreted from assistant Markdown or tool output.
//!
//! The view speaks Tern's own vocabulary (`message`, `md`, `tool`, `list`,
//! `suggestions`, `shimmer`), so the host draws Totality the way it draws
//! its native agents: its chat styles, work folding, Markdown, diffs and
//! themes apply unchanged. Every rich kind has a plain fallback for a host
//! that does not list it in `hello`.
use super::*;
use render::{BlockKind, ToolStatus};
use std::hash::{DefaultHasher, Hash, Hasher};

pub(super) const EDITOR: &str = "editor";
pub(super) const STARTERS: &str = "starters";
const LIMIT: usize = 16000;

/// Prompts the welcome offers. A click fills an empty composer; it never sends.
pub(super) const STARTER_PROMPTS: [(&str, &str); 4] = [
    ("map", "Explain how this project is organized"),
    ("bug", "Find a bug and propose a fix"),
    ("tests", "Write tests for the code I'm changing"),
    ("review", "Review my uncommitted changes"),
];

fn plain(s: &str) -> String {
    let s = crate::sanitize::display(s);
    let mut chars = s.chars();
    let mut out: String = chars.by_ref().take(LIMIT).collect();
    if chars.next().is_some() {
        out.push_str("\n… (continued in the classic view)");
    }
    out
}
/// Markdown from a model or a paste, made inert for the host's renderer:
/// images and media tags would be fetched by the host, so outside code they
/// read as literal text. Links stay links (a click is the user's own act).
fn inert_markdown(s: &str) -> String {
    const TAGS: [&str; 7] = [
        "img", "picture", "source", "video", "audio", "iframe", "svg",
    ];
    let s = plain(s);
    let mut out = String::with_capacity(s.len() + 16);
    let mut fence: Option<(char, usize)> = None;
    for line in s.split_inclusive('\n') {
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        let marker = trimmed.chars().next().filter(|c| *c == '`' || *c == '~');
        let run = marker.map_or(0, |m| trimmed.chars().take_while(|c| *c == m).count());
        if indent < 4 && run >= 3 {
            match fence {
                None => fence = marker.map(|m| (m, run)),
                Some((m, n)) if Some(m) == marker && run >= n => fence = None,
                _ => {}
            }
            out.push_str(line);
            continue;
        }
        if fence.is_some() {
            out.push_str(line);
            continue;
        }
        let mut rest = line;
        while let Some(ch) = rest.chars().next() {
            if ch == '`' {
                if let Some(end) = code_span_len(rest) {
                    out.push_str(&rest[..end]);
                    rest = &rest[end..];
                    continue;
                }
            } else if ch == '!' && rest[1..].starts_with('[') {
                // Escape an image marker only when the preceding backslash
                // run is even; adding one to an already escaped `\![` would
                // pair the backslashes and turn the image back on.
                let escapes = out
                    .as_bytes()
                    .iter()
                    .rev()
                    .take_while(|byte| **byte == b'\\')
                    .count();
                if escapes % 2 == 0 {
                    out.push('\\');
                }
            } else if ch == '<' {
                let after = rest[1..].trim_start_matches('/');
                if TAGS.iter().any(|t| {
                    after.len() >= t.len()
                        && after.is_char_boundary(t.len())
                        && after[..t.len()].eq_ignore_ascii_case(t)
                }) {
                    out.push_str("&lt;");
                    rest = &rest[1..];
                    continue;
                }
            }
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

/// Byte length of a complete inline code span at the start of `rest`, or
/// `None` when the backtick run has no matching closing run. An unmatched
/// backtick is literal text and must not turn the rest of the line into code.
fn code_span_len(rest: &str) -> Option<usize> {
    let ticks = rest.bytes().take_while(|byte| *byte == b'`').count();
    if ticks == 0 {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut index = ticks;
    while index < bytes.len() {
        if bytes[index] == b'`' {
            let start = index;
            while index < bytes.len() && bytes[index] == b'`' {
                index += 1;
            }
            if index - start == ticks {
                return Some(index);
            }
        } else {
            index += rest[index..].chars().next().map_or(1, char::len_utf8);
        }
    }
    None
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
fn spans(id: &str, role: &str, parts: &[(&str, &str)]) -> Value {
    let list: Vec<Value> = parts
        .iter()
        .map(|(t, s)| json!({"t":plain(t),"s":s}))
        .collect();
    let aria: String = parts.iter().map(|(t, _)| *t).collect();
    node(
        id,
        "text",
        json!({"spans":list,"text":plain(&aria),"role":role}),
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
fn has(c: &wire::Caps, k: &str) -> bool {
    c.kinds.contains(k)
}
fn kind<'a>(c: &wire::Caps, want: &'a str, default: &'a str) -> &'a str {
    if has(c, want) { want } else { default }
}
fn wrap(id: &str, p: Value, children: Vec<Value>) -> Value {
    node(id, "col", p, children)
}
fn finger(value: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    value.hash(&mut h);
    h.finish()
}
/// Markdown when the host draws it, else the same words as plain text.
fn prose(id: &str, s: &str, c: &wire::Caps, stream: bool) -> Value {
    if has(c, "md") {
        let mut p = json!({"text":inert_markdown(s),"role":"tot.body","run":false});
        if stream {
            p["stream"] = json!(true);
        }
        node(id, "md", p, vec![])
    } else {
        txt(id, s, "tot.body", "neutral")
    }
}

// The eclipse: small, immutable, surface-owned shapes. No image to fetch,
// timer to tick, bitmap to upload or artwork change while typing.
fn mark(c: &wire::Caps) -> Value {
    let role = if c.reduce {
        "tot.orbit-still"
    } else {
        "tot.orbit"
    };
    if !c.features.contains("styles") {
        return txt("orbit", "◐", role, "accent");
    }
    // Empty layout nodes are elided by the native renderer. A text leaf is a
    // paintable, inert primitive; its glyph is hidden by the scoped sheet.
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
        json!({"role":role,"aria":"Solar eclipse"}),
        vec![r("halo"), r("sun"), r("moon"), r("stars")],
    )
}
fn welcome(app: &App, c: &wire::Caps) -> Value {
    let place = std::path::Path::new(&app.header.cwd)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut meta = vec![("Local coding workbench", "muted")];
    if !place.is_empty() {
        meta.push(("  ·  ", "dim"));
        meta.push((place.as_str(), "muted mono"));
    }
    let copy = wrap(
        "intro.copy",
        json!({"role":"tot.intro-copy","gap":"none","align":"center"}),
        vec![
            txt("brand", "Totality", "tot.wordmark", "neutral"),
            spans("subtitle", "tot.subtitle", &meta),
        ],
    );
    let mut children = vec![wrap(
        "welcome.brand",
        json!({"role":if c.reduce {"tot.hero-still"} else {"tot.hero"},"align":"center","gap":"md"}),
        vec![mark(c), copy],
    )];
    if has(c, "suggestions") && app.header.logged_in {
        let items: Vec<Value> = STARTER_PROMPTS
            .iter()
            .map(|(id, text)| json!({"id":id,"text":text}))
            .collect();
        children.push(node(
            STARTERS,
            "suggestions",
            json!({"variant":"chips","items":items,"role":"tot.starters"}),
            vec![],
        ));
    }
    node(
        "welcome",
        kind(c, "card", "col"),
        json!({"role":"tot.welcome","mark":c.layout_mark(),"chatPart":"welcome","variant":"bare","gap":"lg"}),
        children,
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
fn compact_count(n: u32) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..1_000_000 => format!("{:.1}k", f64::from(n) / 1000.0).replace(".0k", "k"),
        _ => format!("{:.1}M", f64::from(n) / 1_000_000.0).replace(".0M", "M"),
    }
}
/// A plain fallback: an eyebrow over the body.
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
fn user_message(id: &str, s: &str, c: &wire::Caps) -> Value {
    if !has(c, "message") {
        return text_part(id, "You", s, "prompt");
    }
    node(
        id,
        "message",
        json!({"side":"end","variant":"auto","chatPart":"prompt","role":"tot.user","key":id}),
        vec![prose(&format!("{id}.body"), s, c, false)],
    )
}
fn assistant_message(
    id: &str,
    text: &str,
    reasoning: Option<&str>,
    c: &wire::Caps,
    live: bool,
) -> Value {
    if !has(c, "message") {
        return text_part(id, "Totality", text, "reply");
    }
    let mut body = vec![];
    if has(c, "avatar") {
        body.push(node(
            &format!("{id}.av"),
            "avatar",
            json!({"text":"Totality","icon":"moon","variant":"square","size":"sm","seed":"totality"}),
            vec![],
        ));
    }
    if let Some(r) = reasoning.filter(|r| !r.trim().is_empty())
        && has(c, "section")
    {
        let mut p = json!({"chatPart":"thought","role":"tot.thought"});
        if live && text.is_empty() {
            p["live"] = json!(true);
        }
        body.push(node(
            &format!("{id}.thought"),
            "section",
            p,
            vec![prose(&format!("{id}.why"), r, c, live && text.is_empty())],
        ));
    }
    if !text.is_empty() {
        body.push(prose(&format!("{id}.body"), text, c, live));
    }
    let mut p = json!({"side":"start","variant":"auto","author":"Totality","chatPart":"reply","role":"tot.assistant","key":id});
    if has(c, "avatar") {
        p["avatar"] = json!(format!("{id}.av"));
    }
    if !live && !text.is_empty() {
        p["actions"] = json!([{"act":"copy"}]);
    }
    node(id, "message", p, body)
}
/// Tern's icon, verb and target style for one of Totality's tools.
fn tool_face(name: &str) -> (&str, String, &'static str) {
    let (icon, verb, target) = match name {
        "bash" | "bg" => ("bash", "Run", "command"),
        "read" => ("read", "Read", "path"),
        "edit" | "patch" | "hunk" => ("edit", "Edit", "path"),
        "write" => ("write", "Write", "path"),
        "grep" => ("grep", "Search", "pattern"),
        "glob" => ("glob", "Find", "pattern"),
        "fetch" => ("fetch", "Fetch", "text"),
        "todo" => ("todo", "Plan", "text"),
        "lsp" | "symbol" => ("lsp", "Inspect", "text"),
        "thread" => ("task", "Delegate", "text"),
        "repo_map" => ("ls", "Map", "text"),
        "git" | "pr" => ("bash", "Git", "text"),
        "test" | "verify" => ("bash", "Verify", "text"),
        other => (other, "", "text"),
    };
    let verb = if verb.is_empty() {
        let mut v = name.replace('_', " ");
        if let Some(first) = v.get(..1) {
            let up = first.to_uppercase();
            v.replace_range(..1, &up);
        }
        v
    } else {
        verb.to_owned()
    };
    (icon, verb, target)
}
fn diff_stat(preview: &str) -> Option<String> {
    let (mut add, mut del) = (0, 0);
    for line in preview.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            add += 1
        } else if line.starts_with('-') {
            del += 1
        }
    }
    (add + del > 0).then(|| format!("+{add} −{del}"))
}
/// Tool output, drawn by the host as a diff or terminal output.
fn output(id: &str, preview: &str, c: &wire::Caps) -> Value {
    if render::looks_like_diff(preview) && has(c, "diff") {
        node(
            id,
            "diff",
            json!({"text":plain(preview),"role":"tot.output"}),
            vec![],
        )
    } else if has(c, "code") {
        node(
            id,
            "code",
            json!({"text":plain(preview),"lang":"text","role":"tot.output"}),
            vec![],
        )
    } else {
        txt(id, preview, "tot.output", "muted")
    }
}
#[allow(clippy::too_many_arguments)]
fn tool_card(
    id: &str,
    name: &str,
    summary: &str,
    status: ToolStatus,
    took: Option<u64>,
    age: Option<u64>,
    preview: &str,
    show_preview: bool,
    c: &wire::Caps,
) -> Value {
    let (icon, verb, target) = tool_face(name);
    let state = match status {
        ToolStatus::Running => "running",
        ToolStatus::Ok => "done",
        ToolStatus::Error => "error",
    };
    let diff = render::looks_like_diff(preview);
    let mut p = json!({
        "role":"tot.tool","name":icon,"title":plain(&verb),"target":plain(summary),
        "targetKind":target,"status":state,
        "collapsible":true,"key":id,
    });
    if let Some(ms) = took {
        p["took"] = json!(ms);
    }
    // Tern clocks the timer itself from this age; no per-second redraws.
    if status == ToolStatus::Running
        && let Some(ms) = age
    {
        p["age"] = json!(ms);
    }
    if matches!(name, "edit" | "write" | "patch" | "hunk")
        && diff
        && let Some(stat) = diff_stat(preview)
    {
        p["meta"] = json!([stat]);
    }
    let quiet = matches!(name, "read" | "recall" | "skill" | "todo" | "repo_map");
    match status {
        ToolStatus::Running => {
            p["collapsed"] = json!(false);
            p["preview"] = json!({"tail":8});
        }
        ToolStatus::Error => p["collapsed"] = json!(false),
        ToolStatus::Ok if quiet => p["collapsed"] = json!(true),
        ToolStatus::Ok => {
            p["collapsed"] = json!(true);
            p["preview"] = if diff {
                json!({"lines":14})
            } else {
                json!({"tail":4})
            };
        }
    }
    let body = (show_preview && !preview.is_empty())
        .then(|| output(&format!("{id}.out"), preview, c))
        .into_iter()
        .collect();
    node(id, "tool", p, body)
}
fn notice_card(id: &str, head: &str, body: &str, tone: &str, icon: &str, c: &wire::Caps) -> Value {
    if !has(c, "card") {
        return text_part(id, head, body, "notice");
    }
    let mut kids = vec![];
    if !body.trim().is_empty() {
        kids.push(output(&format!("{id}.body"), body, c));
    }
    node(
        id,
        "card",
        json!({"head":plain(head),"icon":icon,"tone":tone,"chatPart":"notice","role":"tot.notice-card",
            "collapsible":!kids.is_empty(),"collapsed":false,"preview":{"lines":8},"key":id}),
        kids,
    )
}
#[derive(Clone, Copy)]
struct Context<'a> {
    reviewing: Option<&'a str>,
    live: bool,
    reasoning: bool,
    running: &'a [RunningTool],
}
fn block(index: usize, b: &BlockKind, c: &wire::Caps, cx: &Context) -> Option<Value> {
    let Context {
        reviewing,
        live,
        reasoning,
        running,
    } = *cx;
    let id = format!("msg{index}");
    Some(match b {
        BlockKind::User(s) => user_message(&id, s, c),
        BlockKind::Assistant { text, reasoning: r }
            if !text.is_empty()
                || (reasoning && r.as_deref().is_some_and(|r| !r.trim().is_empty())) =>
        {
            assistant_message(&id, text, r.as_deref().filter(|_| reasoning), c, live)
        }
        BlockKind::Tool {
            name,
            summary,
            status,
            preview,
            call_id,
            duration_ms,
            ..
        } => {
            // The same live call has an authoritative preview in the review.
            let review_owns_preview =
                reviewing.is_some_and(|id| !id.is_empty() && call_id.as_deref() == Some(id));
            if has(c, "tool") {
                let age = running
                    .iter()
                    .find(|r| call_id.as_deref() == Some(r.call_id.as_str()))
                    .map(|r| r.started.elapsed().as_millis() as u64);
                tool_card(
                    &id,
                    name,
                    summary,
                    *status,
                    *duration_ms,
                    age,
                    preview,
                    !review_owns_preview,
                    c,
                )
            } else {
                let word = match status {
                    ToolStatus::Running => "Running",
                    ToolStatus::Ok => "Finished",
                    ToolStatus::Error => "Failed",
                };
                text_part(&id, &format!("{word} · {}", plain(name)), summary, "note")
            }
        }
        BlockKind::Error { code, message } => {
            notice_card(&id, &format!("Error · {code}"), message, "error", "warn", c)
        }
        BlockKind::Note {
            title,
            body,
            is_error,
        } => notice_card(
            &id,
            title,
            body,
            if *is_error { "error" } else { "info" },
            if *is_error { "warn" } else { "info" },
            c,
        ),
        BlockKind::Compaction {
            reason, summary, ..
        } => {
            if has(c, "card") {
                node(
                    &id,
                    "card",
                    json!({"head":plain(&format!("Context compacted · {reason}")),"icon":"history",
                        "chatPart":"note","role":"tot.compaction","collapsible":true,"collapsed":true,"key":id}),
                    vec![prose(&format!("{id}.body"), summary, c, false)],
                )
            } else {
                text_part(&id, reason, summary, "note")
            }
        }
        BlockKind::TurnSummary {
            seconds,
            tools,
            failed,
            edited,
        } => {
            let mut words = vec![];
            if let Some(s) = seconds {
                words.push(if *s >= 60 {
                    format!("Done in {}m {}s", s / 60, s % 60)
                } else {
                    format!("Done in {s}s")
                });
            } else {
                words.push("Done".into());
            }
            let n = |k: usize, one: &str, many: &str| {
                format!("{k} {}", if k == 1 { one } else { many })
            };
            if *tools > 0 {
                words.push(n(*tools, "tool call", "tool calls"));
            }
            if *edited > 0 {
                words.push(n(*edited, "file edited", "files edited"));
            }
            if *failed > 0 {
                words.push(n(*failed, "failure", "failures"));
            }
            let label = words.join(" · ");
            if has(c, "rule") {
                node(
                    &id,
                    "rule",
                    json!({"label":[{"t":plain(&label),"s":"muted"}],"icon":if *failed > 0 {"warn"} else {"check"},
                        "tone":if *failed > 0 {"warning"} else {"success"},"role":"tot.summary","chatPart":"note"}),
                    vec![],
                )
            } else {
                txt(&id, &label, "tot.summary", "muted")
            }
        }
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
/// The open decision: what would run, in full, and the answers as a native
/// listbox whose highlighted row is exactly what Enter takes. Clicking a row
/// answers it; nothing preselects an approval.
fn permission(app: &App, c: &wire::Caps) -> Option<Value> {
    use permission::Choice;
    let pending = app.overlay.pending_ask.as_ref()?;
    let request = &pending.request;
    let g = app.overlay.ask_generation;
    let body = permission::ask_text(request, pending.provenance);
    let selected = app.ask_selected();
    let native = has(c, "list") && has(c, "item");
    let mut choices = vec![];
    let mut scope = None;
    let mut selected_id = None;
    for (i, (choice, long)) in app.ask_choices().iter().enumerate() {
        let id = opt_id(g, *choice);
        let (label, icon, tone) = match choice {
            Choice::Allow => ("Allow once", "check", "success"),
            Choice::AllowSession => {
                scope = Some(if pending.provenance {
                    "Session scope: only this exact action and arguments.".to_owned()
                } else if let Some(rule) = &request.session_rule {
                    format!("Session scope: {}.", rule.label())
                } else {
                    long.clone()
                });
                ("Allow for this session", "clock", "success")
            }
            Choice::AllowAlways => ("Always allow (save rule)", "pin", "success"),
            Choice::Deny => ("Deny", "x", "error"),
            Choice::DenyWithNote => ("Deny, sending my draft as the reason", "message", "error"),
        };
        if selected == i {
            selected_id = Some(id.clone());
        }
        if native {
            let mut p = json!({"label":plain(label),"icon":icon,"tone":tone,
                "role":"tot.choice","aria":plain(long),"actions":{"click":"answer"}});
            if !matches!(long.as_str(), "Yes" | "No" | "Yes, just this once") {
                p["detail"] = json!(plain(long));
            }
            if selected == i {
                p["hint"] = json!(["enter"]);
                p["mark"] = json!("pick");
            }
            choices.push(node(&id, "item", p, vec![]));
        } else {
            let mut b = btn(&id, &format!("{}. {label}", i + 1), "answer");
            b["p"]["role"] = json!("tot.choice");
            b["p"]["aria"] = json!(plain(long));
            b["p"]["on"] = json!(selected == i);
            if selected == i {
                b["p"]["mark"] = json!("pick");
            }
            choices.push(b);
        }
    }
    let (head, icon) = if pending.provenance {
        ("Untrusted instructions want to act", "shield-alert")
    } else {
        ("Permission required", "shield")
    };
    let mut content = vec![];
    if !has(c, "card") {
        content.push(txt("review.title", head, "tot.review-title", "neutral"));
    }
    // Do not elide or mask any part of a gated subject or its preview. A
    // diff preview is drawn by the host's diff view; the words stay exact.
    let split = request
        .preview
        .as_deref()
        .filter(|p| !pending.provenance && render::looks_like_diff(p) && has(c, "diff"))
        .and_then(|p| {
            let at = body.find(&format!("\n\n{p}"))?;
            Some((&body[..at], p, &body[at + 2 + p.len()..]))
        });
    match split {
        Some((head_text, preview, tail)) => {
            content.push(txt("review.subject", head_text, "tot.subject", "neutral"));
            content.push(output("review.preview", preview, c));
            if !tail.trim().is_empty() {
                content.push(txt("review.note", tail.trim(), "tot.scope", "muted"));
            }
        }
        None => content.push(txt("review.subject", &body, "tot.subject", "neutral")),
    }
    if let Some(scope) = scope {
        content.push(txt("review.scope", &scope, "tot.scope", "muted"));
    }
    let answers = if native {
        let mut p = json!({"role":"tot.choices","aria":"Answer"});
        if let Some(sel) = &selected_id {
            p["selected"] = json!(sel);
        }
        node("answers", "list", p, choices)
    } else {
        wrap(
            "answers",
            json!({"role":"tot.choices","gap":"xs","align":"stretch"}),
            choices,
        )
    };
    content.push(answers);
    content.push(spans(
        "review.keys",
        "tot.keys",
        &[
            ("↑ ↓", "key"),
            (" choose  ", "muted"),
            ("enter", "key"),
            (" confirm  ", "muted"),
            ("esc", "key"),
            (" deny", "muted"),
        ],
    ));
    Some(if has(c, "card") {
        node(
            "review",
            "card",
            json!({"head":head,"icon":icon,"meta":plain(&request.tool),"tone":"warning",
                "role":"tot.review","chatPart":"notice"}),
            content,
        )
    } else {
        wrap(
            "review",
            json!({"role":"tot.review","chatPart":"notice","gap":"xs"}),
            content,
        )
    })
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
fn picker(app: &App, c: &wire::Caps) -> Option<Value> {
    let (title, rows) = picker_rows(app)?;
    let empty = match &app.overlay.modal {
        Some(ModalData::Picker(p)) if p.command == "model" && p.items.is_empty() => {
            "Loading models…"
        }
        _ => "No matches. Edit the filter or go back to chat.",
    };
    let current = picker_index(app);
    let start = current.saturating_sub(4);
    let filter = match &app.overlay.modal {
        Some(ModalData::Picker(p)) => Some(p.filter.clone()),
        _ => None,
    };
    let native = has(c, "list") && has(c, "item") && has(c, "card");
    let mut items = vec![];
    for (i, id, label, note) in rows
        .iter()
        .skip(start)
        .take(if c.cols < 60 { 5 } else { 9 })
    {
        if native {
            let mut p = json!({"label":plain(label),"detail":plain(note),"role":"tot.choice","actions":{"click":"choose"}});
            if i == &current {
                p["hint"] = json!(["enter"]);
                p["mark"] = json!("pick");
            }
            items.push(node(id, "item", p, vec![]));
        } else {
            let mut b = btn(id, label, "choose");
            b["p"]["title"] = json!(plain(note));
            b["p"]["on"] = json!(i == &current);
            if i == &current {
                b["p"]["mark"] = json!("pick");
            }
            b["p"]["role"] = json!("tot.choice");
            items.push(b);
        }
    }
    let selected = rows
        .iter()
        .find(|(i, ..)| *i == current)
        .map(|(_, id, ..)| id.clone());
    if !native {
        let mut children = vec![txt("picker.title", &title, "tot.review-title", "neutral")];
        if let Some(f) = &filter {
            children.push(txt(
                "picker.filter",
                &format!("Filter: {f}"),
                "tot.keys",
                "muted",
            ));
        }
        if rows.is_empty() {
            children.push(txt("picker.empty", empty, "tot.scope", "muted"));
        }
        children.extend(items);
        children.push(btn("picker-close", "Back to chat", "close"));
        return Some(wrap(
            "picker",
            json!({"role":"tot.list","gap":"xs"}),
            children,
        ));
    }
    let mut list = json!({"role":"tot.choices","empty":empty});
    if let Some(f) = filter.as_ref().filter(|f| !f.is_empty()) {
        list["filter"] = json!(plain(f));
    }
    if let Some(s) = selected {
        list["selected"] = json!(s);
    }
    let mut close = btn("picker-close", "Back to chat", "close");
    close["p"]["variant"] = json!("quiet");
    close["p"]["size"] = json!("sm");
    close["p"]["keys"] = json!(["esc"]);
    let mut kids = vec![close, node("picker.rows", "list", list, items)];
    kids.push(spans(
        "picker.keys",
        "tot.keys",
        &[
            ("type", "key"),
            (" to filter  ", "muted"),
            ("↑ ↓", "key"),
            (" move  ", "muted"),
            ("enter", "key"),
            (" open", "muted"),
        ],
    ));
    let meta = match &filter {
        Some(f) if !f.is_empty() => format!("filter “{f}”"),
        _ => format!("{} items", rows.len()),
    };
    Some(node(
        "picker",
        "card",
        json!({"head":plain(&title),"icon":if title == "Sessions" {"history"} else {"list"},
            "meta":plain(&meta),"end":"picker-close","role":"tot.list"}),
        kids,
    ))
}
/// What the harness is doing at this moment, in words: the call it runs,
/// else the model's phase. Never the model's own text.
fn activity(app: &App) -> (String, &'static str) {
    if app.turn.cancelling {
        return ("Stopping…".into(), "stop");
    }
    if app.overlay.pending_ask.is_some() {
        return ("Waiting for your decision".into(), "shield");
    }
    if let Some(t) = app.turn.running_tools.last() {
        let (_, verb, _) = tool_face(&t.name);
        let mut line = format!("{verb} {}", crate::text::one_line(&t.summary, 96));
        let more = app.turn.running_tools.len() - 1;
        if more > 0 {
            line.push_str(&format!("  +{more} more"));
        }
        let icon = match t.name.as_str() {
            "bash" | "bg" | "git" | "test" | "verify" => "terminal",
            "read" => "doc",
            "edit" | "patch" | "write" | "hunk" => "pen",
            "grep" | "glob" => "search",
            "fetch" => "globe",
            _ => "wrench",
        };
        return (line, icon);
    }
    match app.turn.stream_phase {
        StreamPhase::Thinking => ("Thinking".into(), "brain"),
        StreamPhase::Writing => ("Writing the reply".into(), "pen"),
        StreamPhase::Waiting => ("Waiting for the model".into(), "clock"),
    }
}
/// The live row over the composer: a small eclipse in transit, the current
/// step (shimmering), how long the turn has run, and Stop.
fn working(app: &App, c: &wire::Caps) -> Value {
    let (label, icon) = activity(app);
    let calm = c.reduce || app.overlay.pending_ask.is_some() || app.turn.cancelling;
    let mut work = vec![];
    if c.features.contains("styles") {
        let r = |id: &str| {
            txt(
                &format!("mini.{id}"),
                "·",
                &format!("tot.mini-{id}"),
                "neutral",
            )
        };
        work.push(wrap(
            "mini",
            json!({"role":if calm {"tot.mini-still"} else {"tot.mini"},"aria":"Totality is working"}),
            vec![r("sun"), r("moon")],
        ));
    } else if !calm && has(c, "spinner") {
        work.push(node(
            "pulse",
            "spinner",
            json!({"style":"dots","aria":"Working"}),
            vec![],
        ));
    }
    if has(c, "icon") {
        work.push(node(
            "work.icon",
            "icon",
            json!({"name":icon,"role":"tot.work-icon","tone":"muted"}),
            vec![],
        ));
    }
    if !calm && has(c, "shimmer") {
        work.push(node(
            "state",
            "shimmer",
            json!({"text":plain(&label),"role":"tot.state"}),
            vec![],
        ));
    } else {
        work.push(txt("state", &label, "tot.state", "muted"));
    }
    if has(c, "row") {
        work.push(txt("work.spring", "·", "tot.spring", "muted"));
    }
    if has(c, "elapsed")
        && let Some(t) = app.turn.turn_started
    {
        work.push(node(
            "work.time",
            "elapsed",
            json!({"age":t.elapsed().as_millis() as u64,"role":"tot.elapsed"}),
            vec![],
        ));
    }
    let mut stop = btn("stop", "Stop", "stop");
    stop["p"]["variant"] = json!("quiet");
    stop["p"]["icon"] = json!("stop");
    stop["p"]["size"] = json!("sm");
    stop["p"]["keys"] = json!(["esc"]);
    stop["p"]["aria"] = json!("Stop turn");
    work.push(stop);
    node(
        "working",
        kind(c, "row", "col"),
        json!({"chatPart":"working","role":"tot.working","align":"center","gap":"sm"}),
        work,
    )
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
    if !conversational {
        main.insert(0, welcome(app, c));
    }
    let gate = pending_note(app);
    let hidden = gate.as_ref().and_then(|(t, v)| {
        all.iter().rposition(
            |b| matches!(&b.kind, BlockKind::Note{title,body,..} if title == t && body == v),
        )
    });
    let last = all.len().saturating_sub(1);
    let reasoning = app.transcript.shows_reasoning();
    for (i, b) in all.into_iter().enumerate().skip(start) {
        let live = app.turn.turn_active && i == last;
        if Some(i) != hidden
            && let Some(v) = block(
                i,
                &b.kind,
                c,
                &Context {
                    reviewing: app
                        .overlay
                        .pending_ask
                        .as_ref()
                        .map(|a| a.request.call_id.as_str()),
                    live,
                    reasoning,
                    running: &app.turn.running_tools,
                },
            )
        {
            main.push(v)
        }
    }
    let mut dock = vec![];
    if let Some(p) = permission(app, c) {
        dock.push(p);
    }
    if let Some(mode) = app.overlay.pending_mode_confirm {
        let warn = if mode.unrestricted() {
            "No approvals, deny rules or guards."
        } else {
            "Every tool call runs without asking."
        };
        let mut keep = btn("keep-mode", "Keep current permissions", "cancel-mode");
        keep["p"]["keys"] = json!(["esc"]);
        let kids = vec![
            txt("mode-warn", warn, "tot.subject", "neutral"),
            keep,
            spans(
                "mode-keys",
                "tot.keys",
                &[
                    ("y", "key"),
                    (" confirms this change. Any other key cancels.", "muted"),
                ],
            ),
        ];
        dock.push(if has(c, "card") {
            node(
                "mode-confirm",
                "card",
                json!({"head":plain(&format!("Switch to {}?", mode.label())),"icon":"shield-alert",
                    "tone":"warning","role":"tot.review"}),
                kids,
            )
        } else {
            let mut kids = kids;
            kids.insert(
                0,
                txt(
                    "mode-title",
                    &format!("Confirm permission mode: {}", mode.label()),
                    "tot.review-title",
                    "warning",
                ),
            );
            wrap("mode-confirm", json!({"role":"tot.review"}), kids)
        });
    }
    if let Some(p) = picker(app, c) {
        dock.push(p);
    }
    let idle = simple(app);
    let active = app.turn.turn_active;
    let editable = idle;
    if active {
        dock.push(working(app, c));
    }
    if app.overlay.pending_mode_confirm.is_none()
        && let Some((s, _, _)) = &app.notice
    {
        dock.push(match s.strip_prefix("untrusted: ") {
            Some(rest) => spans(
                "notice",
                "tot.notice",
                &[("Untrusted workspace  ", "warning strong"), (rest, "muted")],
            ),
            None => spans("notice", "tot.notice", &[(s.as_str(), "muted")]),
        });
    } else if !conversational && idle && !app.header.trust {
        // The idle status timer should neither suppress the actual restriction
        // nor move a centered editor while the user starts typing.
        dock.push(spans(
            "notice",
            "tot.notice",
            &[
                ("Untrusted workspace  ", "warning strong"),
                (
                    UNTRUSTED_NOTICE
                        .strip_prefix("untrusted: ")
                        .unwrap_or(UNTRUSTED_NOTICE),
                    "muted",
                ),
            ],
        ));
    }
    let mut composer = vec![];
    if editable {
        composer.push(node(EDITOR,"editor",json!({"role":"tot.editor","text":app.input.text(),"cursor":app.input.before_cursor().encode_utf16().count(),"placeholder":if active{"Steer this turn…"}else if conversational{"Continue the conversation…"}else{"Ask about this workspace, or describe a change…"},"aria":"Message Totality","markdown":true,"sendable":!active && app.input.is_empty() && app.jobs.switching.is_none() && app.header.logged_in}),vec![]));
        if let Some(co) = app.current_completion() {
            let selected = app
                .input
                .completion_index
                .min(co.candidates.len().saturating_sub(1));
            let window: Vec<_> = co
                .candidates
                .iter()
                .enumerate()
                .skip(selected.saturating_sub(2))
                .take(5)
                .collect();
            if !window.is_empty() {
                let mut parts: Vec<(String, &str)> = vec![];
                for (i, o) in window {
                    parts.push((
                        format!(" {} ", o.label),
                        if selected == i {
                            "mark strong"
                        } else {
                            "muted"
                        },
                    ));
                    parts.push(("  ".into(), ""));
                }
                parts.push(("tab".into(), "key"));
                parts.push((" completes".into(), "muted"));
                let parts: Vec<(&str, &str)> =
                    parts.iter().map(|(t, s)| (t.as_str(), *s)).collect();
                composer.push(spans("completions", "tot.keys", &parts));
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
        model["p"]["variant"] = json!("quiet");
        model["p"]["icon"] = json!("sparkle");
        model["p"]["title"] = json!(plain(&format!("Choose model · {label}")));
        model["p"]["aria"] = json!(plain(&format!("Choose model: {label}")));
        let nav = |id: &str, label: &str, act: &str, icon: &str| {
            let mut b = btn(id, label, act);
            b["p"]["variant"] = json!("quiet");
            b["p"]["icon"] = json!(icon);
            b["p"]["title"] = json!(label);
            b
        };
        let mut navigation = vec![
            nav("sessions", "Sessions", "sessions", "history"),
            nav("history", "History", "history", "prompt"),
        ];
        if retry_prompt(app).is_some() {
            navigation.push(nav("retry", "Edit and retry", "retry", "redo"));
        }
        // Reserve the action's hitbox even with an empty draft. The first
        // character must not reflow the toolbar under the user's pointer.
        let mut send = btn("submit", if active { "Steer" } else { "Send" }, "submit");
        send["p"]["role"] = json!("tot.submit");
        send["p"]["variant"] = json!("primary");
        send["p"]["icon"] = json!("send");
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
        if app.header.window > 0 && app.header.used > 0 {
            let pct = (f64::from(app.header.used) / f64::from(app.header.window) * 100.0).round();
            let tone = if pct >= 90.0 {
                "error"
            } else if pct >= 75.0 {
                "warning"
            } else {
                "muted"
            };
            let mut usage = spans(
                "usage",
                "tot.usage",
                &[
                    (&compact_count(app.header.used), &format!("mono {tone}")),
                    (
                        &format!(" / {}", compact_count(app.header.window)),
                        "dim mono",
                    ),
                ],
            );
            usage["p"]["composerPart"] = json!("usage");
            usage["p"]["title"] = json!(format!("Context window {pct}% used"));
            bar.push(usage);
        }
        bar.push(send);
        // Host captions are for folded composers; a compact pane gets an
        // explicit second row, never an overflowing or hidden action.
        composer.push(node("bar", kind(c,"row","col"),json!({
            "composerPart":"bar","responsive":false,"role":if compact {"tot.controls-compact"} else {"tot.controls"},
            "hostChips":if compact {vec![]} else {vec!["place","git"]}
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

#[cfg(test)]
mod inert_tests {
    use super::inert_markdown;

    #[test]
    fn images_and_media_tags_are_literal_outside_code_only() {
        let s = inert_markdown(
            "see ![x](http://e/a.png) <IMG src=y> </video>\n`![k](z)`\n```\n<img src=q>\n```\n",
        );
        assert!(s.contains("\\![x](http://e/a.png)"));
        assert!(s.contains("&lt;IMG src=y>"));
        assert!(s.contains("&lt;/video>"));
        assert!(s.contains("`![k](z)`"));
        assert!(s.contains("\n<img src=q>\n"));
    }

    #[test]
    fn an_unmatched_backtick_does_not_disable_escaping() {
        let s = inert_markdown("`oops ![x](https://example.org/image.png)");
        assert!(s.contains(r"\![x](https://example.org/image.png)"), "{s}");
    }

    #[test]
    fn escaped_images_keep_odd_backslash_parity() {
        let s =
            inert_markdown(r"\![x](https://example.org/a.png) \\![y](https://example.org/b.png)");
        assert!(s.contains(r"\![x](https://example.org/a.png)"), "{s}");
        assert!(s.contains(r"\\\![y](https://example.org/b.png)"), "{s}");
    }
}
