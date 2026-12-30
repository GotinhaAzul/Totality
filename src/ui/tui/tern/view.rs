//! The model and tools only supply text. Kinds, IDs, props and actions are
//! built here, never interpreted from assistant Markdown or tool output.
//!
//! The view speaks Tern's own vocabulary (`message`, `md`, `tool`, `list`,
//! `suggestions`, `shimmer`), so the host draws Totality the way it draws
//! its native agents: its chat styles, work folding, Markdown, diffs and
//! themes apply unchanged. Every rich kind has a plain fallback for a host
//! that does not list it in `hello`. Totality's own voice is ASCII: the art,
//! the transit beside live work, the context meter and the status tags.
use super::*;
use render::{BlockKind, ToolStatus};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

mod talk_view;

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

/// The chase, in ASCII: three inert text leaves the sheet lays side by side.
/// Nothing to fetch, no timer to tick, and no change while typing.
fn mark(c: &wire::Caps) -> Value {
    let role = if c.reduce {
        "tot.orbit-still"
    } else {
        "tot.orbit"
    };
    if !c.features.contains("styles") {
        return txt("orbit", ascii::TOTAL, role, "accent");
    }
    let art = |id: &str, art: &str| {
        txt(
            &format!("orbit.{id}"),
            art,
            &format!("tot.art-{id}"),
            "neutral",
        )
    };
    wrap(
        "orbit",
        json!({"role":role,"aria":"Two wolves closing in on a solar eclipse"}),
        vec![
            art("skoll", ascii::SKOLL),
            art("sun", ascii::ECLIPSE),
            art("hati", ascii::HATI),
        ],
    )
}
fn welcome(app: &App, c: &wire::Caps) -> Value {
    let place = std::path::Path::new(&app.header.cwd)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut meta = vec![("Local-first coding agent", "muted")];
    if !place.is_empty() {
        meta.push(("  in  ", "dim"));
        meta.push((place.as_str(), "strong"));
    }
    let copy = wrap(
        "intro.copy",
        json!({"role":"tot.intro-copy","gap":"none","align":"center"}),
        vec![
            txt("brand", "TOTALITY", "tot.wordmark", "neutral"),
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
            .map(|(id, text)| json!({"id":id,"text":text,"keys":[]}))
            .collect();
        children.push(node(
            STARTERS,
            "suggestions",
            json!({"variant":"rows","items":items,"role":"tot.starters"}),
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
    continued: bool,
    interim: bool,
) -> Value {
    if !has(c, "message") {
        return text_part(id, "Totality", text, "reply");
    }
    let mut body = vec![];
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
    // One turn is one voice: only its first reply carries the name.
    if continued {
        p["continued"] = json!(true);
    }
    // The action row takes space even while hidden, so a remark between two
    // steps goes without one.
    if !live && !interim && !text.is_empty() {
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
    let mut p = json!({"head":plain(head),"icon":icon,"tone":tone,"chatPart":"notice","role":"tot.notice-card",
        "collapsible":!kids.is_empty(),"collapsed":false,"preview":{"lines":8},"key":id});
    // An answered question repeats the call above it: keep the record, one
    // line tall, with the exact words a click away.
    if head.starts_with("permission · ") || head.starts_with("untrusted instructions · ") {
        p["icon"] = json!("shield");
        p["tone"] = json!("muted");
        p["collapsed"] = json!(true);
        p["preview"] = Value::Null;
    }
    node(id, "card", p, kids)
}
#[derive(Clone, Copy)]
struct Context<'a> {
    reviewing: Option<&'a str>,
    live: bool,
    reasoning: bool,
    /// This turn already spoke, so its next reply needs no name.
    continued: bool,
    /// A tool call follows: this reply is a remark on the way, not an answer.
    interim: bool,
    running: &'a [RunningTool],
}
fn block(index: usize, b: &BlockKind, c: &wire::Caps, cx: &Context) -> Option<Value> {
    let Context {
        reviewing,
        live,
        reasoning,
        continued,
        interim,
        running,
    } = *cx;
    let id = format!("msg{index}");
    Some(match b {
        BlockKind::User(s) => user_message(&id, s, c),
        BlockKind::Assistant { text, reasoning: r }
            if !text.is_empty()
                || (reasoning && r.as_deref().is_some_and(|r| !r.trim().is_empty())) =>
        {
            assistant_message(
                &id,
                text,
                r.as_deref().filter(|_| reasoning),
                c,
                live,
                continued,
                interim,
            )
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
                    json!({"label":[
                            {"t":if *failed > 0 {"[!] "} else {"[ok] "},"s":if *failed > 0 {"warning"} else {"success"}},
                            {"t":plain(&label),"s":"muted"}],
                        "role":"tot.summary","chatPart":"note"}),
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
    failed_turn_prompt(app.transcript.surface_blocks().into_iter())
}
fn failed_turn_prompt<'a>(
    blocks: impl DoubleEndedIterator<Item = &'a render::Block>,
) -> Option<&'a str> {
    let mut failed = false;
    for item in blocks.rev() {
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
            Some(ModalData::Picker(m)) => !matches!(
                m.command.as_str(),
                "model"
                    | "history"
                    | "permissions"
                    | "profile"
                    | "skill"
                    | "talk-setup"
                    | "talk-vision"
                    | "talk-actions"
            ),
            Some(ModalData::Sessions(_) | ModalData::Settings(_) | ModalData::Provider(_))
            | None => false,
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
        let key = match choice {
            Choice::Allow => "y",
            Choice::AllowSession => "s",
            Choice::AllowAlways => "a",
            Choice::Deny => "n",
            Choice::DenyWithNote => "",
        };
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
            if selected == i {
                p["hint"] = json!(["enter"]);
                p["mark"] = json!("pick");
            } else if !key.is_empty() {
                p["hint"] = json!(["alt", key]);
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
        let head = match request.tool.as_str() {
            "bash" | "bg" => "Run this command?",
            "edit" | "patch" | "hunk" => "Make this edit?",
            "write" => "Write this file?",
            "fetch" => "Fetch this address?",
            _ => "Allow this action?",
        };
        (head, "shield")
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
                            view.consent_epoch().map_or_else(
                                || finger((&view.command, &it.label, &it.description)),
                                |epoch| finger((&view.command, epoch, &it.label, &it.description)),
                            )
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
    let active = match &app.overlay.modal {
        Some(ModalData::Picker(p)) => p.current.as_str(),
        _ => "",
    };
    let setup_context = match &app.overlay.modal {
        Some(ModalData::Picker(p))
            if matches!(
                p.command.as_str(),
                "talk-setup" | "talk-vision" | "talk-actions"
            ) =>
        {
            Some(if p.consent_epoch().is_some() {
                p.selected_item().map_or_else(
                    || p.subtitle.clone(),
                    |item| {
                        if p.command == "talk-vision" {
                            format!(
                                "{} · {} · {} · {}",
                                p.title, item.label, item.description, p.subtitle
                            )
                        } else {
                            format!("{} · {} · {}", item.label, item.description, p.subtitle)
                        }
                    },
                )
            } else {
                p.subtitle.clone()
            })
        }
        _ => None,
    };
    let close_label = if setup_context.is_some() {
        "Back to conversation"
    } else {
        "Back to chat"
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
            if !active.is_empty() && label == active {
                p["value"] = json!([{"t":"in use","s":"success"}]);
            }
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
        if let Some(context) = setup_context.as_deref() {
            children.push(txt("picker.setup-context", context, "tot.scope", "muted"));
        }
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
        children.push(btn("picker-close", close_label, "close"));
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
    let mut close = btn("picker-close", close_label, "close");
    close["p"]["variant"] = json!("quiet");
    close["p"]["size"] = json!("sm");
    close["p"]["keys"] = json!(["esc"]);
    let mut kids = vec![close];
    if let Some(context) = setup_context.as_deref() {
        kids.push(txt("picker.setup-context", context, "tot.scope", "muted"));
    }
    kids.push(node("picker.rows", "list", list, items));
    kids.push(spans(
        "picker.keys",
        "tot.keys",
        &[
            ("type", "key"),
            (" to filter  ", "muted"),
            ("↑ ↓", "key"),
            (" move  ", "muted"),
            ("enter", "key"),
            (
                match &app.overlay.modal {
                    Some(ModalData::Picker(p)) if p.command == "talk-vision" => {
                        " share with microphone"
                    }
                    Some(ModalData::Picker(p)) if p.command == "talk-actions" => {
                        " confirm selected action"
                    }
                    Some(ModalData::Picker(p)) if p.command == "talk-setup" => " save protocol",
                    _ => " open",
                },
                "muted",
            ),
        ],
    ));
    let meta = match &filter {
        Some(f) if !f.is_empty() => format!("filter “{f}”"),
        _ if rows.len() == 1 => "1 item".into(),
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
fn activity(app: &App) -> String {
    if app.turn.cancelling {
        return "Stopping…".into();
    }
    if app.overlay.pending_ask.is_some() {
        return "Waiting for your answer".into();
    }
    if let Some(t) = app.turn.running_tools.last() {
        let (_, verb, _) = tool_face(&t.name);
        let mut line = format!("{verb} {}", crate::text::one_line(&t.summary, 96));
        let more = app.turn.running_tools.len() - 1;
        if more > 0 {
            line.push_str(&format!("  +{more} more"));
        }
        return line;
    }
    match app.turn.stream_phase {
        StreamPhase::Thinking => "Thinking",
        StreamPhase::Writing => "Writing the reply",
        StreamPhase::Waiting => "Waiting for the model",
    }
    .into()
}
/// The live row over the composer: the moon crossing the sun in ASCII, the
/// current step, how long the turn has run, and Stop.
fn working(app: &App, c: &wire::Caps) -> Value {
    let label = activity(app);
    let calm = c.reduce || app.overlay.pending_ask.is_some() || app.turn.cancelling;
    let moving = !calm && c.features.contains("styles");
    let mut work = vec![wrap(
        "mini",
        json!({"role":if moving {"tot.mini"} else {"tot.mini-still"},"aria":"Totality is working"}),
        vec![txt(
            "mini.sky",
            if moving { ascii::TRANSIT } else { ascii::TOTAL },
            "tot.mini-sky",
            "neutral",
        )],
    )];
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
    let mut stop = btn(
        "stop",
        if app.talk.enabled { "End turn" } else { "Stop" },
        "stop",
    );
    stop["p"]["variant"] = json!("quiet");
    stop["p"]["size"] = json!("sm");
    // While a question is open Esc answers it instead.
    if app.overlay.pending_ask.is_none() {
        stop["p"]["keys"] = json!(["esc"]);
    }
    stop["p"]["aria"] = json!("Stop turn");
    work.push(stop);
    node(
        "working",
        kind(c, "row", "col"),
        json!({"chatPart":"working","role":"tot.working","align":"center","gap":"sm"}),
        work,
    )
}
/// A one-line notice led by an ASCII tag, so its kind reads without color.
fn notice(text: &str, role: Role) -> Value {
    let (tag, tone) = match role {
        Role::Success => ("[ok] ", "success"),
        Role::Warning => ("[!] ", "warning"),
        Role::Error => ("[x] ", "error"),
        _ => ("[i] ", "muted"),
    };
    match text.strip_prefix("untrusted: ") {
        Some(rest) => spans(
            "notice",
            "tot.notice",
            &[
                ("[!] ", "warning"),
                ("Untrusted workspace  ", "warning strong"),
                (rest, "muted"),
            ],
        ),
        // A message that brings its own tag keeps it.
        None if text.starts_with('[') => spans("notice", "tot.notice", &[(text, "muted")]),
        None => spans("notice", "tot.notice", &[(tag, tone), (text, "muted")]),
    }
}
/// The completion row's id carries the candidate's value: a click on a list
/// that changed under the pointer then names nothing.
pub(super) fn candidate_id(candidate: &crate::ui::complete::Candidate) -> String {
    format!("cand{:x}", finger(&candidate.value))
}
/// Rows of completions around the highlighted one.
const COMPLETIONS: usize = 8;
fn floating_completions(c: &wire::Caps) -> bool {
    has(c, "overlay") && has(c, "list") && has(c, "item")
}
/// Completions float over the composer, so opening them moves nothing. Every
/// row takes a click; Tab, the arrows and Enter work as in the classic view.
fn completions(app: &App, c: &wire::Caps) -> Option<Value> {
    let co = app.current_completion().filter(|_| simple(app))?;
    let selected = app
        .input
        .completion_index
        .min(co.candidates.len().checked_sub(1)?);
    if !floating_completions(c) {
        return None;
    }
    let start = selected
        .saturating_sub(COMPLETIONS / 2)
        .min(co.candidates.len().saturating_sub(COMPLETIONS));
    let rows = co
        .candidates
        .iter()
        .enumerate()
        .skip(start)
        .take(COMPLETIONS)
        .map(|(i, o)| {
            let mut p = json!({"label":plain(&o.label),"detail":plain(&o.description),
                "role":"tot.choice","actions":{"click":"complete"}});
            if i == selected {
                p["hint"] = json!(["tab"]);
                p["mark"] = json!("pick");
            }
            node(&candidate_id(o), "item", p, vec![])
        })
        .collect();
    let list = node(
        "completions",
        "list",
        json!({"role":"tot.choices","aria":"Completions","filter":plain(&co.token),
            "selected":candidate_id(&co.candidates[selected])}),
        rows,
    );
    Some(node(
        "complete",
        "overlay",
        json!({"anchor":{"node":"composer","side":"above"},"size":"md","role":"tot.complete","aria":"Completions"}),
        vec![list],
    ))
}
fn mode_chip(mode: crate::policy::PermissionMode) -> Value {
    use crate::policy::PermissionMode as Mode;
    let label = match mode {
        Mode::Ask => "Asks first",
        Mode::AcceptEdits => "Accepts edits",
        Mode::Plan => "Plan only",
        Mode::DenyAll => "Denies all",
        Mode::SkipAsk => "Skips asking",
        Mode::Yolo => "Unrestricted",
    };
    let mut b = btn("mode", label, "permissions");
    b["p"]["variant"] = json!("quiet");
    b["p"]["icon"] = json!("shield");
    b["p"]["title"] = json!(format!("Permissions: {}. Click to change", mode.label()));
    b["p"]["aria"] = json!(format!("Permissions: {}", mode.label()));
    if matches!(mode, Mode::SkipAsk | Mode::Yolo) {
        b["p"]["role"] = json!("tot.control-hot");
    }
    b
}
/// One frame's content. `main` holds shared nodes: a block that did not change
/// is the very node the wire last sent.
#[derive(Default)]
pub(super) struct Doc {
    pub main: Vec<Arc<Value>>,
    pub dock: Vec<Value>,
    pub layer: Vec<Value>,
    pub focus: Option<String>,
}
/// Transcript nodes from the previous frame. Typing reuses the whole list;
/// a streaming reply rebuilds the blocks whose content changed, usually one.
#[derive(Default)]
pub(super) struct Cache {
    stamp: Option<u64>,
    main: Vec<Arc<Value>>,
    conversational: bool,
    retry_available: bool,
    blocks: HashMap<usize, (u64, Arc<Value>)>,
    mic: talk_view::MicControl,
    mic_core: Option<usize>,
}
impl Cache {
    pub(super) fn refresh_mic(&mut self, app: &App) {
        // A core is rebuilt for model/recipient changes. Even if the ready
        // state is identical afterwards, a grant displayed for the previous
        // core cannot authorize this one's capture.
        let core = app.core().map(|core| Arc::as_ptr(core) as usize);
        if self.mic_core != core {
            self.revoke_mic();
            self.mic_core = core;
        }
        self.mic.refresh(talk_view::mic_action(app));
    }

    pub(super) fn revoke_mic(&mut self) {
        self.mic.refresh(None);
    }

    pub(super) fn mark_mic_rendered(&mut self, frame: u64) {
        self.mic.rendered(frame);
    }

    pub(super) fn take_mic_click(&mut self, event: &Value, visible: impl Fn(u64) -> bool) -> bool {
        self.mic.consume(event, visible)
    }
}
fn transcript(app: &App, c: &wire::Caps, cache: &mut Cache) -> (Vec<Arc<Value>>, bool) {
    let reasoning = app.transcript.shows_reasoning();
    let reviewing = app
        .overlay
        .pending_ask
        .as_ref()
        .map(|a| a.request.call_id.as_str());
    let running = &app.turn.running_tools;
    let stamp = finger((
        app.transcript.revision(),
        c.revision,
        app.turn.turn_active,
        reasoning,
        (reviewing, app.overlay.ask_generation),
        running.iter().map(|r| &r.call_id).collect::<Vec<_>>(),
        (&app.header.cwd, app.header.logged_in),
    ));
    if cache.stamp == Some(stamp) {
        return (cache.main.clone(), cache.conversational);
    }
    let all = app.transcript.surface_blocks();
    let conversational = all.iter().any(|b| {
        matches!(
            &b.kind,
            BlockKind::User(_) | BlockKind::Assistant { .. } | BlockKind::Tool { .. }
        )
    });
    let start = all.len().saturating_sub(160);
    let mut main = vec![];
    if !conversational {
        main.push(Arc::new(welcome(app, c)));
    }
    if start > 0 {
        main.push(Arc::new(txt(
            "older",
            &format!("{start} earlier entries · Alt+T opens the full classic transcript"),
            "tot.history",
            "muted",
        )));
    }
    let gate = pending_note(app);
    let hidden = gate.as_ref().and_then(|(t, v)| {
        all.iter().rposition(
            |b| matches!(&b.kind, BlockKind::Note{title,body,..} if title == t && body == v),
        )
    });
    let last = all.len().saturating_sub(1);
    let mut blocks = HashMap::with_capacity(all.len() - start);
    let mut continued = false;
    for (i, b) in all.iter().enumerate().skip(start) {
        if Some(i) == hidden {
            continue;
        }
        let cx = Context {
            reviewing,
            live: app.turn.turn_active && i == last,
            reasoning,
            continued,
            interim: matches!(
                all.get(i + 1).map(|b| &b.kind),
                Some(BlockKind::Tool { .. })
            ),
            running,
        };
        let call = match &b.kind {
            BlockKind::Tool { call_id, .. } => call_id.as_deref(),
            _ => None,
        };
        let key = finger((
            &b.kind,
            c.revision,
            (cx.live, reasoning, continued, cx.interim),
            call.is_some() && call == reviewing,
            running.iter().any(|r| call == Some(r.call_id.as_str())),
        ));
        let built = match cache.blocks.remove(&i) {
            Some((old, node)) if old == key => Some(node),
            _ => block(i, &b.kind, c, &cx).map(Arc::new),
        };
        match &b.kind {
            BlockKind::User(_) => continued = false,
            BlockKind::Assistant { .. } if built.is_some() => continued = true,
            _ => {}
        }
        if let Some(node) = built {
            main.push(node.clone());
            blocks.insert(i, (key, node));
        }
    }
    cache.stamp = Some(stamp);
    cache.main = main.clone();
    cache.conversational = conversational;
    // Only a visibility hint. A click must still check the current app state.
    cache.retry_available =
        !app.turn.turn_active && failed_turn_prompt(all.iter().copied()).is_some();
    cache.blocks = blocks;
    (main, conversational)
}
use crate::ui::settings_view::{SettingsClick, SettingsModal, SettingsPanel, TABS};

/// The click target names the exact screen and data, never an index alone.
/// Stale events from a previous list, popup, or filter cannot apply a
/// different setting. The same keyboard state machine handles both UIs.
fn settings_actions(
    view: &SettingsModal,
    rows: usize,
) -> Vec<(String, SettingsClick, String, bool)> {
    let make = |tag: &str, label: String, click: SettingsClick, active| {
        let id = format!(
            "setting-{:x}",
            finger((
                view.generation,
                view.panel.as_ref().and_then(SettingsPanel::key),
                tag,
                &label
            ))
        );
        (id, click, label, active)
    };
    let mut actions = Vec::new();
    match &view.panel {
        None => {
            for (i, tab) in TABS.iter().enumerate() {
                actions.push(make(
                    "tab",
                    (*tab).into(),
                    SettingsClick::Tab(i),
                    i == view.tab && view.filter.is_empty(),
                ));
            }
            let visible = view.visible();
            for (i, row) in visible
                .iter()
                .enumerate()
                .skip(view.selected.saturating_sub(rows / 2))
                .take(rows)
            {
                let label = format!(
                    "{} · {}{}",
                    row.label,
                    row.value,
                    if row.notes.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", row.notes.join(", "))
                    }
                );
                actions.push(make(
                    &row.key,
                    label,
                    SettingsClick::Row(row.key.clone()),
                    i == view.selected,
                ));
            }
        }
        Some(panel @ SettingsPanel::Choices { selected, .. }) => {
            for (i, choice) in panel
                .filtered_choices()
                .iter()
                .enumerate()
                .skip(selected.saturating_sub(rows / 2))
                .take(rows)
            {
                if choice.raw.is_some() || choice.edit {
                    let label = if choice.detail.is_empty() {
                        choice.label.clone()
                    } else {
                        format!("{} · {}", choice.label, choice.detail)
                    };
                    actions.push(make(
                        &format!("choice-{i}-{:x}", finger((&choice.raw, choice.edit))),
                        label,
                        SettingsClick::Choice(i),
                        i == *selected,
                    ));
                }
            }
        }
        Some(SettingsPanel::Text { .. }) => {
            actions.push(make(
                "save",
                if view.collection.is_some() {
                    "Set draft · Enter"
                } else {
                    "Save value · Enter"
                }
                .into(),
                SettingsClick::Save,
                false,
            ));
            actions.push(make(
                "reset",
                if view.collection.is_some() {
                    "Clear override · Ctrl+R"
                } else {
                    "Restore default · Ctrl+R"
                }
                .into(),
                SettingsClick::Reset,
                false,
            ));
        }
        Some(SettingsPanel::Info { .. }) => {}
    }
    actions.push(make(
        "back",
        if view.collection.is_some() {
            "Back · Esc".into()
        } else if view.panel.is_some() {
            "Back to Settings".into()
        } else {
            "Close Settings".into()
        },
        SettingsClick::Back,
        false,
    ));
    actions
}

pub(super) fn settings_action(app: &App, id: &str, rows: usize) -> Option<SettingsClick> {
    let Some(ModalData::Settings(view)) = &app.overlay.modal else {
        return None;
    };
    settings_actions(view, rows)
        .into_iter()
        .find(|(key, ..)| key == id)
        .map(|(_, click, ..)| click)
}

fn settings_panel(view: &SettingsModal, c: &wire::Caps) -> Value {
    let rows = if c.cols < 60 { 5 } else { 9 };
    let heading = view
        .panel
        .as_ref()
        .and_then(SettingsPanel::key)
        .map_or_else(|| "Settings".into(), |key| format!("Settings · {key}"));
    let mut children = vec![txt(
        "settings.title",
        &heading,
        "tot.review-title",
        "neutral",
    )];
    match &view.panel {
        None => {
            let tab = TABS.get(view.tab).copied().unwrap_or("");
            let context = if view.filter.is_empty() {
                format!("{tab} · type to search every setting")
            } else {
                format!("Filter: {}", view.filter)
            };
            children.push(txt("settings.filter", &context, "tot.scope", "muted"));
            if let Some(row) = view.selected_row() {
                children.push(txt(
                    "settings.about",
                    &format!("{} · {}", row.key, row.about),
                    "tot.scope",
                    "neutral",
                ));
            } else {
                children.push(txt(
                    "settings.empty",
                    "No matching settings",
                    "tot.scope",
                    "muted",
                ));
            }
        }
        Some(
            panel @ SettingsPanel::Choices {
                detail,
                filter,
                selected,
                ..
            },
        ) => {
            if view.collection.is_some() {
                // Read-only preview lines are text, not action buttons.
                for (i, c) in panel
                    .filtered_choices()
                    .iter()
                    .enumerate()
                    .skip(selected.saturating_sub(rows / 2))
                    .take(rows)
                {
                    if c.raw.is_none() && !c.edit {
                        children.push(txt(
                            &format!("settings.review.{i}"),
                            &c.label,
                            "tot.scope",
                            "neutral",
                        ));
                    }
                }
            }
            children.push(txt("settings.detail", detail, "tot.scope", "neutral"));
            children.push(txt(
                "settings.filter",
                &format!("Filter: {filter}"),
                "tot.keys",
                "muted",
            ));
        }
        Some(SettingsPanel::Text { text, .. }) => {
            children.push(txt(
                "settings.value",
                &view.shown_text(text),
                "tot.settings-value",
                "neutral",
            ));
            children.push(txt(
                "settings.edit-hint",
                view.collection.as_ref().and_then(|c|c.text_hint()).unwrap_or("Type or paste · Ctrl+U clear · Shift+Enter newline · Enter save · Ctrl+R reset"),
                "tot.keys",
                "muted",
            ));
        }
        Some(SettingsPanel::Info { text, scroll }) => {
            let body = text
                .lines()
                .skip(*scroll)
                .take(rows)
                .collect::<Vec<_>>()
                .join("\n");
            children.push(txt("settings.files", &body, "tot.scope", "neutral"));
        }
    }
    let mut tabs = Vec::new();
    let mut buttons = Vec::new();
    let mut close = None;
    for (id, click, label, active) in settings_actions(view, rows) {
        let mut button = btn(&id, &label, "settings-action");
        button["p"]["role"] = json!("tot.settings-choice");
        if active {
            button["p"]["on"] = json!(true);
            button["p"]["mark"] = json!("pick");
        }
        match click {
            SettingsClick::Tab(_) => tabs.push(button),
            SettingsClick::Back => {
                close = Some(button);
            }
            _ => buttons.push(button),
        }
    }
    if !tabs.is_empty() {
        children.push(node(
            "settings.tabs",
            kind(c, "row", "col"),
            json!({"role":"tot.nav","responsive":true}),
            tabs,
        ));
    }
    children.extend(buttons);
    if let Some((message, role)) = &view.notice {
        children.push(txt(
            "settings.notice",
            message,
            "tot.scope",
            match role {
                Role::Error => "error",
                Role::Warning => "warning",
                Role::Success => "success",
                _ => "muted",
            },
        ));
    }
    if let Some(back) = close {
        children.push(back);
    }
    children.push(txt(
        "settings.keys",
        if view.collection.is_some() {
            if matches!(view.panel, Some(SettingsPanel::Text { .. })) {
                "Enter set draft · Esc cancel field"
            } else {
                "↑↓ move · Enter select · type to filter · Esc back"
            }
        } else {
            "↑↓ move · Enter change · Esc back · ←/→ tabs · Tab next section"
        },
        "tot.keys",
        "muted",
    ));
    wrap(
        "settings",
        json!({"role":"tot.settings","gap":"xs"}),
        children,
    )
}

fn provider_panel(v: &crate::ui::provider_setup::ProviderSetup, c: &wire::Caps) -> Value {
    let mut rows = vec![
        txt("provider.title", "Provider setup", "tot.title", "accent"),
        txt("provider.summary", &v.summary(), "tot.body", ""),
    ];
    if v.editing() {
        rows.push(txt("provider.field", &v.entry(), "tot.value", "accent"));
    }
    for i in v.visible(if c.compact() { 5 } else { 9 }) {
        let mut row = btn(
            &v.id(i),
            &format!("{}{}", if i == v.selected { "› " } else { "" }, v.row(i)),
            "provider-select",
        );
        if i == v.selected {
            row["p"]["variant"] = json!("selected");
        }
        rows.push(row);
    }
    if !v.note.is_empty() {
        rows.push(txt(
            "provider.note",
            &v.note,
            "tot.status",
            if v.saved { "success" } else { "warning" },
        ));
    }
    if v.editing() {
        rows.push(btn(
            &format!("provider.accept.{}", v.generation),
            "Accept",
            "provider-accept",
        ));
    }
    rows.push(btn(
        &format!("provider.back.{}", v.generation),
        "Back",
        "provider-back",
    ));
    rows.push(txt("provider.keys", v.keys(), "tot.hint", "muted"));
    wrap("provider.setup", json!({"role":"tot.settings"}), rows)
}

pub(super) fn document(app: &App, c: &wire::Caps, cache: &mut Cache) -> Doc {
    cache.refresh_mic(app);
    // For a pending approval or mode confirmation, restore the ordinary
    // transcript and its exact review card on the same native surface.
    let in_talk = (app.talk_compact() && simple(app)) || app.talk_setup_background();
    let settings_open = matches!(
        &app.overlay.modal,
        Some(ModalData::Settings(_) | ModalData::Provider(_))
    );
    let (main, conversational) = if let Some(ModalData::Settings(view)) = &app.overlay.modal {
        (vec![Arc::new(settings_panel(view, c))], true)
    } else if let Some(ModalData::Provider(v)) = &app.overlay.modal {
        (vec![Arc::new(provider_panel(v, c))], true)
    } else if in_talk {
        (
            vec![Arc::new(talk_view::document(app, c, &cache.mic))],
            true,
        )
    } else {
        transcript(app, c, cache)
    };
    let mut dock = vec![];
    // A duplex backend may request a tool while recording. The normal full
    // review replaces the compact panel, not the actual device indicator.
    // Match Classic's persistent MIC ON badge and keep the exact destination.
    if !in_talk && app.talk_media.recording() {
        let destination = app
            .core()
            .and_then(|core| crate::agent::omni::remote_recipient(core));
        let warning = if let Some(origin) = destination {
            format!("MIC ON · audio to {origin} (server may retain it) · Ctrl+C cancels the turn")
        } else {
            "MIC ON · local audio input · Ctrl+C cancels the turn".to_owned()
        };
        let warning = if let Some(source) = app.talk_media.vision_label() {
            format!("Sharing {source} · {warning}")
        } else {
            warning
        };
        dock.push(txt(
            "talk-review-mic",
            &warning,
            "tot.talk-destination",
            "warning",
        ));
    }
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
    if !settings_open
        && app.overlay.pending_mode_confirm.is_none()
        && let Some((s, role, _)) = &app.notice
    {
        dock.push(notice(s, *role));
    } else if !conversational && idle && !app.header.trust {
        // The idle status timer should neither suppress the actual restriction
        // nor move a centered editor while the user starts typing.
        dock.push(notice(UNTRUSTED_NOTICE, Role::Warning));
    }
    let mut composer = vec![];
    if editable {
        let placeholder = if active && app.turn.omni_turn {
            "Realtime active · draft kept until ready"
        } else if active {
            "Steer this turn…"
        } else if in_talk {
            app.talk_input_hint()
        } else if conversational {
            "Reply, or type / for commands"
        } else {
            "Describe a change, or type / for commands"
        };
        let contact = (!in_talk).then(|| app.composer_contact());
        if let Some(cue) = contact {
            let mut line = spans(
                "contact",
                cue.surface_role(),
                &[
                    (cue.mark(), "mark strong"),
                    ("  ", ""),
                    (cue.label(), "strong"),
                    ("  ·  ", "muted"),
                    (cue.hint(c.compact()), "muted"),
                ],
            );
            line["p"]["aria"] = json!(format!("{}: {}", cue.label(), cue.hint(false)));
            composer.push(line);
        }
        composer.push(node(EDITOR,"editor",json!({"role":"tot.editor","text":app.input.text(),"cursor":app.input.before_cursor().encode_utf16().count(),"placeholder":placeholder,"aria":"Message Totality","markdown":true,"sendable":!active && app.input.is_empty() && app.jobs.switching.is_none() && app.header.logged_in}),vec![]));
        if !floating_completions(c)
            && let Some(co) = app.current_completion()
        {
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
        let mut navigation: Vec<Value> = app
            .core()
            .map(|core| mode_chip(core.permissions.mode()))
            .into_iter()
            .collect();
        if in_talk {
            // A compact conversation keeps the draft and permissions;
            // model/session/history changes remain available from chat.
            navigation.push(nav("talk-actions", "Actions", "talk-actions", "menu"));
            navigation.push(nav("talk-chat", "Chat", "talk-chat", "prompt"));
        } else {
            navigation.extend([
                nav("sessions", "Sessions", "sessions", "history"),
                nav("history", "History", "history", "prompt"),
                nav("settings-open", "Settings", "settings-open", "settings"),
            ]);
        }
        let retry = if in_talk {
            retry_prompt(app).is_some()
        } else {
            !active && app.input.is_empty() && cache.retry_available
        };
        if retry {
            navigation.push(nav("retry", "Edit and retry", "retry", "redo"));
        }
        // Reserve the action's hitbox even with an empty draft. The first
        // character must not reflow the toolbar under the user's pointer.
        let mut send = btn(
            "submit",
            if let Some(cue) = contact {
                cue.button()
            } else if active && app.turn.omni_turn {
                "Draft"
            } else if active {
                "Steer"
            } else if in_talk && app.text_via_chat() {
                "Send via chat"
            } else if in_talk {
                "Send realtime"
            } else {
                "Send"
            },
            "submit",
        );
        send["p"]["role"] = json!("tot.submit");
        send["p"]["variant"] = json!("primary");
        send["p"]["icon"] = json!("send");
        send["p"]["disabled"] = json!(
            app.input.is_empty() || contact.map_or(active && app.turn.omni_turn, |cue| cue.held())
        );
        if let Some(cue) = contact {
            send["p"]["aria"] = json!(format!("{}: {}", cue.label(), cue.hint(false)));
        }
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
            let (on, off) = ascii::meter(pct);
            let mut usage = spans(
                "usage",
                "tot.usage",
                &[
                    ("[", "dim"),
                    (&on, tone),
                    (&off, "dim"),
                    ("] ", "dim"),
                    (&format!("{pct}%"), tone),
                ],
            );
            usage["p"]["aria"] = json!(format!("Context window {pct}% used"));
            usage["p"]["composerPart"] = json!("usage");
            usage["p"]["title"] = json!(format!(
                "Context: {} of {} tokens",
                compact_count(app.header.used),
                compact_count(app.header.window)
            ));
            bar.push(usage);
        }
        bar.push(send);
        // Host captions are for folded composers; a compact pane gets an
        // explicit second row, never an overflowing or hidden action.
        composer.push(node("bar", kind(c,"row","col"),json!({
            "composerPart":"bar","responsive":false,"role":if compact {"tot.controls-compact"} else {"tot.controls"},
            "hostChips":if compact {vec![]} else {vec!["git"]}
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
    Doc {
        main,
        // Keep the native composer a direct child of dock: this is how
        // floating chat layouts attach its keyboard and workspace decorations.
        dock: dock_root,
        layer: completions(app, c).into_iter().collect(),
        focus: editable.then(|| EDITOR.to_string()),
    }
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
