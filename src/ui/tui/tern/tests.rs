use super::*;
use crate::policy::{AskAnswer, AskRequest};
fn pending(
    subject: &str,
    provenance: bool,
) -> (
    permission::PendingAsk,
    tokio::sync::oneshot::Receiver<AskAnswer>,
) {
    let (reply, rx) = tokio::sync::oneshot::channel();
    (
        permission::PendingAsk {
            provenance,
            reply,
            request: AskRequest {
                tool: "write".into(),
                subject: subject.into(),
                preview: Some("plain preview".into()),
                rule: None,
                key: subject.into(),
                call_id: subject.into(),
                suggestion: None,
                session_rule: None,
            },
        },
        rx,
    )
}
/// A frame built from nothing, as one tree per region.
fn document(app: &App, c: &wire::Caps) -> (Vec<Value>, Option<String>) {
    let doc = view::document(app, c, &mut view::Cache::default());
    let main: Vec<&Value> = doc.main.iter().map(|v| &**v).collect();
    let regions = vec![
        json!({"id":"main","k":"col","c":main}),
        json!({"id":"dock","k":"col","c":doc.dock}),
        json!({"id":"layer","k":"col","c":doc.layer}),
    ];
    (regions, doc.focus)
}
fn caps() -> wire::Caps {
    wire::Caps {
        kinds: [
            "text", "button", "col", "editor", "row", "card", "spinner", "tool",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        features: ["dock"].into_iter().map(str::to_owned).collect(),
        cols: 80,
        cell_width: 8.0,
        credits: 2,
        limit: 65536,
        reduce: false,
        revision: 0,
    }
}
#[tokio::test]
async fn editor_contact_matches_the_route_without_stealing_drafts_or_review_focus() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    let mut c = caps();
    c.reduce = true;
    for (draft, active, button, hint) in [
        ("Map this", false, "Send", "Enter sends to model"),
        ("/model", false, "Open", "Enter opens model list"),
        ("/settings", false, "Open", "Enter opens settings"),
        ("/model local", false, "Submit", "Enter submits command"),
        (
            "One more detail",
            true,
            "Queue",
            "Enter queues for next step",
        ),
    ] {
        app.turn.turn_active = active;
        app.input.set_text(draft);
        let (doc, _) = document(&app, &c);
        assert_eq!(find(&doc, "submit").unwrap()["p"]["text"], button);
        assert_eq!(find(&doc, "submit").unwrap()["p"]["disabled"], false);
        assert!(
            find(&doc, "contact").unwrap()["p"]["text"]
                .as_str()
                .unwrap()
                .contains(hint)
        );
        assert_eq!(find(&doc, "editor").unwrap()["p"]["text"], draft);
    }
    app.input.set_text("  ");
    let (doc, _) = document(&app, &c);
    assert_eq!(find(&doc, "submit").unwrap()["p"]["text"], "Draft");
    assert_eq!(find(&doc, "submit").unwrap()["p"]["disabled"], true);
    app.input.set_text("One more detail");
    app.turn.omni_turn = true;
    let (doc, _) = document(&app, &c);
    assert_eq!(find(&doc, "submit").unwrap()["p"]["disabled"], true);
    app.input.set_text("/help");
    let (doc, _) = document(&app, &c);
    assert_eq!(find(&doc, "submit").unwrap()["p"]["disabled"], false);
    app.turn.omni_turn = false;
    app.turn.turn_active = false;
    let (ask, rx) = pending("note.txt", false);
    app.show_permission_request(ask);
    let (doc, _) = document(&app, &c);
    assert!(find(&doc, "contact").is_none() && find(&doc, "submit").is_none());
    app.handle_key(press(KeyCode::Esc)).await;
    assert!(matches!(rx.await.unwrap(), AskAnswer::Deny));
    assert_eq!(app.input.text(), "/help");
}

#[tokio::test]
async fn open_prediction_matches_actual_click_without_selecting_a_model() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    let original = app.header.model.clone();
    let click = json!({"sf":wire::SF,"ev":"action","id":"submit","act":"submit"});
    for cmd in ["/model", "/settings"] {
        app.input.set_text(cmd);
        let (doc, _) = document(&app, &caps());
        assert_eq!(find(&doc, "submit").unwrap()["p"]["text"], "Open");
        host(&mut app, &click, None).await;
        if cmd == "/model" {
            assert!(
                matches!(app.overlay.modal.as_ref(),Some(ModalData::Picker(v)) if v.command=="model")
            );
        } else {
            assert!(matches!(
                app.overlay.modal.as_ref(),
                Some(ModalData::Settings(_))
            ));
        }
        assert!(!app.turn.turn_active);
        assert_eq!(app.header.model, original);
        app.handle_key(press(KeyCode::Esc)).await;
        assert!(app.overlay.modal.is_none());
    }
}

#[test]
fn fragmented_apc_and_clipboard_are_not_keys_and_pastes_are_not_events() {
    let apc = b"\x1b_tsp;e;{\"sf\":\"totality\",\"ev\":\"action\",\"id\":\"button\"}\x1b\\";
    let bytes = [
        b"\x1b]52;c;SGk=\x07".as_slice(),
        apc,
        b"\x1b[200~",
        apc,
        b"\r\x1b[201~",
        b"\x1b[?62;c",
        b"a",
        b"\x1b[97;1:3u",
    ]
    .concat();
    for chunk in 1..=bytes.len() {
        let mut d = input::Decoder::default();
        for part in bytes.chunks(chunk) {
            d.feed(part).unwrap()
        }
        assert!(matches!(d.ready.pop_front(),Some(Input::Host(e)) if e["id"]=="button"));
        assert!(matches!(
            d.ready.pop_front(),
            Some(Input::Key(Event::Paste(_)))
        ));
        assert!(matches!(d.ready.pop_front(), Some(Input::Da1)));
        assert!(
            matches!(d.ready.pop_front(),Some(Input::Key(Event::Key(k))) if k.code==KeyCode::Char('a'))
        );
        assert!(d.ready.is_empty());
    }
}
#[test]
fn native_utf16_edits_validate_length_boundaries_and_new_caret() {
    let mut i = InputState::new();
    i.set_text("a😀b\nxy");
    let e = |from, to, len, cursor, text| json!({"from":from,"to":to,"len":len,"cursor":cursor,"text":text});
    assert!(!edit(&mut i, &e(2, 3, 7, 1, "z")));
    assert!(!edit(&mut i, &e(1, 3, 6, 1, "z")));
    assert!(!edit(&mut i, &e(1, 3, 7, 99, "z")));
    assert!(edit(&mut i, &e(1, 3, 7, 2, "Z")));
    assert_eq!(i.text(), "aZb\nxy");
    assert_eq!(i.before_cursor(), "aZ");
    assert!(edit(&mut i, &e(2, 4, 6, 2, "")));
    assert_eq!(i.text(), "aZxy");
}
#[test]
fn native_edits_outside_collapsed_pastes_keep_the_full_payload() {
    let mut input = InputState::new();
    input.insert_text("😀 ");
    let body = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine";
    let chip = input.insert_paste(body).unwrap();
    input.insert_text(" tail");
    let length = input.text().encode_utf16().count();
    let replace = |from, to, text: &str, cursor| json!({"from":from,"to":to,"len":length,"cursor":cursor,"text":text});
    assert!(edit(
        &mut input,
        &replace(length - 4, length, "done", length)
    ));
    assert_eq!(input.text(), format!("😀 {chip} done"));
    assert_eq!(input.expanded_text(), format!("😀 {body} done"));
    // Replacements crossing the marker or insertions inside it must not
    // corrupt the expanded data. The emoji occupies two UTF-16 units.
    assert!(!edit(&mut input, &replace(2, 5, "", 2)));
    assert!(!edit(&mut input, &replace(4, 4, "x", 5)));
    assert!(!edit(&mut input, &replace(3, 3 + chip.len(), "", 3)));
    assert_eq!(input.expanded_text(), format!("😀 {body} done"));
    assert!(edit(&mut input, &replace(3, 3, "!", 4)));
    assert_eq!(input.expanded_text(), format!("😀 !{body} done"));
}

#[tokio::test]
async fn native_idle_ticks_ignore_unprepared_cell_layout_but_expire_notices() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.tick_timers(false);
    app.notice = None;
    app.transcript.mark_dirty();
    let _ = document(&app, &caps());
    assert!(app.transcript.is_dirty()); // The future classic handoff still needs this.
    for _ in 0..3 {
        assert!(
            !app.tick_timers(false),
            "an unchanged native document should stay idle"
        );
    }
    app.notice = Some((
        "test".into(),
        Role::Muted,
        Instant::now() - Duration::from_secs(9),
    ));
    assert!(app.tick_timers(false));
    assert!(app.notice.is_none());
}

#[test]
fn handoff_preserves_keyboard_order_but_drops_host_events_and_guarded_typeahead() {
    for guarded in [false, true] {
        let mut handoff = Handoff {
            started: Instant::now(),
            decoder: input::Decoder::default(),
            guarded,
        };
        handoff
            .decoder
            .feed(b"\x07a\x1b_tsp;e;{\"ev\":\"action\"}\x1b\\\x1b[200~b\x1b[201~")
            .unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        assert!(!handoff.forward(&tx).unwrap());
        if !guarded {
            assert!(matches!(rx.try_recv().unwrap(), Event::Key(k) if ctrl_char(&k, 'g')));
            assert!(
                matches!(rx.try_recv().unwrap(), Event::Key(k) if k.code == KeyCode::Char('a'))
            );
            assert!(matches!(rx.try_recv().unwrap(), Event::Paste(s) if s == "b"));
        }
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn handoff_keeps_timely_fragments_and_discards_expired_payload_without_replay() {
    let mut d = input::Decoder::default();
    let started = Instant::now();
    d.feed(&[0xc3]).unwrap();
    d.expire_handoff_fragment(started, started + Duration::from_millis(5));
    assert!(d.has_partial());
    d.feed(&[0xa9]).unwrap();
    assert!(
        matches!(d.ready.pop_front(), Some(Input::Key(Event::Key(k))) if k.code == KeyCode::Char('é'))
    );

    for fragment in [
        b"\x1b[200~unfinished".as_slice(),
        b"\x1b_tsp;e;{\"unfinished\"",
    ] {
        let mut d = input::Decoder::default();
        d.feed(b"a").unwrap();
        d.feed(fragment).unwrap();
        let now = Instant::now();
        d.expire_handoff_fragment(now, now + Duration::from_millis(250));
        assert!(!d.has_partial());
        d.feed(b"z").unwrap();
        for expected in ['a', 'z'] {
            assert!(
                matches!(d.ready.pop_front(), Some(Input::Key(Event::Key(k))) if k.code == KeyCode::Char(expected))
            );
        }
        assert!(d.ready.is_empty());

        d.feed(fragment).unwrap();
        let now = Instant::now();
        d.expire_handoff_fragment(now - Duration::from_secs(2), now);
        assert!(
            !d.has_partial(),
            "fresh bytes cannot extend the absolute deadline"
        );
        assert!(d.ready.is_empty());
    }
}

#[tokio::test]
async fn stale_permission_click_or_send_cannot_answer_a_new_request() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.input.set_text("my draft");
    let (a, rx) = pending("one.txt", true);
    app.show_permission_request(a);
    let first = app.overlay.ask_generation;
    let (b, mut second) = pending("two.txt", true);
    app.show_permission_request(b);
    let current = app.overlay.ask_generation;
    assert!(matches!(rx.await.unwrap(), AskAnswer::Deny));
    let click = |id: String| json!({"sf":wire::SF,"id":id,"ev":"action","act":"answer"});
    let pick = |g| view::opt_id(g, permission::Choice::AllowSession);
    host(&mut app, &click(pick(first)), Some(current)).await;
    host(&mut app, &click(pick(current)), Some(first)).await;
    host(
        &mut app,
        &json!({"sf":wire::SF,"ev":"send","id":"editor","text":"/permissions yolo"}),
        Some(current),
    )
    .await;
    host(
        &mut app,
        &json!({"sf":"other","id":pick(current),"ev":"action","act":"answer"}),
        Some(current),
    )
    .await;
    assert!(second.try_recv().is_err());
    assert_eq!(app.input.text(), "my draft");
    let (doc, focus) = document(&app, &caps());
    assert!(focus.is_none());
    let doc = serde_json::to_string(&doc).unwrap();
    assert!(doc.contains("two.txt"));
    assert!(doc.contains("Allow this exact action for this session"));
    host(&mut app, &click(pick(current)), Some(current)).await;
    assert!(matches!(second.await.unwrap(), AskAnswer::AllowSession));
    assert!(app.overlay.pending_ask.is_none());
    let (plain, mut rx) = pending("three.txt", false);
    app.show_permission_request(plain);
    let gen_id = app.overlay.ask_generation;
    host(&mut app, &click(pick(gen_id)), Some(gen_id)).await;
    assert!(rx.try_recv().is_err());
    app.handle_key(press(KeyCode::Esc)).await;
    assert!(matches!(rx.await.unwrap(), AskAnswer::Deny));
}
#[tokio::test]
async fn tern_projects_an_edited_draft_while_the_session_writer_is_held() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    let (release, writer) = super::super::tests::held_writer(&app);
    app.tick_timers(false);
    app.handle_key(press(KeyCode::Char('z'))).await;
    let (doc, focus) = document(&app, &caps());
    assert_eq!(focus.as_deref(), Some("editor"));
    assert!(serde_json::to_string(&doc).unwrap().contains("z"));
    assert_eq!(app.input.text(), "z");
    release.send(()).expect("Tern blocked on the writer");
    writer.join().unwrap();
}

#[tokio::test]
async fn surface_uses_real_state_and_never_treats_output_as_markup() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.transcript.clear_view();
    let c = caps();
    let (doc, f) = document(&app, &c);
    assert_eq!(f.as_deref(), Some("editor"));
    let s = serde_json::to_string(&doc).unwrap();
    assert!(s.contains("tot.wordmark"));
    // Composer metadata lets Tern generate its own accessible workspace chip.
    assert!(!s.contains("tot.workspace"));
    app.transcript.set_session(vec![
        render::Block::user("hello"),
        render::Block::assistant("literal <img src=x> and \x1b]52;c;x\x07ok", None),
    ]);
    let (doc, _) = document(&app, &c);
    let s = serde_json::to_string(&doc).unwrap();
    assert!(!s.contains("tot.wordmark"));
    assert!(s.contains("&lt;") || s.contains("literal <img src=x>"));
    assert!(!s.contains("52;c;"));
    assert!(s.contains("\"chatPart\":\"reply\""));
}

#[tokio::test]
async fn retry_recovers_failed_prompt_without_sending_or_replacing_draft() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.transcript.set_session(vec![
        render::Block::user("Summarize the fixture"),
        render::Block::error("offline", "Model unavailable"),
    ]);
    let e = json!({"sf":wire::SF,"ev":"action","id":"retry","act":"retry"});
    assert_eq!(view::retry_prompt(&app), Some("Summarize the fixture"));
    host(&mut app, &e, None).await;
    assert_eq!(app.input.text(), "Summarize the fixture");
    assert!(!app.turn.turn_active);
    app.input.set_text("my draft");
    host(&mut app, &e, None).await;
    assert_eq!(app.input.text(), "my draft");
}

fn find<'a>(tree: &'a [Value], id: &str) -> Option<&'a Value> {
    for node in tree {
        if node["id"] == id {
            return Some(node);
        }
        if let Some(child) = node["c"].as_array().and_then(|kids| find(kids, id)) {
            return Some(child);
        }
    }
    None
}

#[tokio::test]
async fn provenance_with_a_preexisting_draft_never_defaults_to_allow() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.input.set_text("keep this unfinished question");
    let (a, rx) = pending("draft.md", true);
    app.show_permission_request(a);
    let (doc, _) = document(&app, &caps());
    let no = view::opt_id(app.overlay.ask_generation, permission::Choice::Deny);
    assert_eq!(find(&doc, &no).unwrap()["p"]["mark"], "pick");
    app.handle_key(press(KeyCode::Enter)).await;
    assert!(matches!(rx.await.unwrap(), AskAnswer::Deny));
    assert_eq!(app.input.text(), "keep this unfinished question");
}

#[tokio::test]
async fn review_shows_one_diff_a_precise_scope_and_restores_the_audit_note() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    let (mut a, _rx) = pending("file.md", false);
    a.request.session_rule = Some(crate::policy::SessionRule::Edits { dir: String::new() });
    app.transcript.set_session(vec![render::Block::tool(
        Some(a.request.call_id.clone()),
        "write",
        "file.md",
        render::ToolStatus::Running,
        None,
        "plain preview",
        None,
    )]);
    app.show_permission_request(a);
    let (doc, _) = document(&app, &caps());
    let selected = view::opt_id(app.overlay.ask_generation, permission::Choice::Deny);
    assert_eq!(find(&doc, &selected).unwrap()["p"]["mark"], "pick");
    assert!(
        find(&doc, "review.scope").unwrap()["p"]["text"]
            .as_str()
            .unwrap()
            .contains("file changes in this project")
    );
    assert_eq!(
        serde_json::to_string(&doc)
            .unwrap()
            .matches("plain preview")
            .count(),
        1
    );
    app.handle_key(press(KeyCode::Esc)).await;
    let (doc, _) = document(&app, &caps());
    assert!(find(&doc, "review").is_none());
    assert!(
        serde_json::to_string(&doc)
            .unwrap()
            .contains("permission · write")
    );
}

#[tokio::test]
async fn presentation_is_responsive_without_animation_when_motion_is_reduced() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.transcript.clear_view();
    let mut c = caps();
    let (wide, _) = document(&app, &c);
    assert_eq!(find(&wide, "welcome").unwrap()["k"], "card");
    assert_eq!(find(&wide, "orbit").unwrap()["p"]["role"], "tot.orbit");
    let dock = find(&wide, "dock").unwrap();
    assert!(
        dock["c"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["id"] == "composer")
    );
    c.update(&json!({"ev":"resize", "cols":38}));
    c.update(&json!({"ev":"motion", "reduce":true}));
    let (narrow, focus) = document(&app, &c);
    assert_eq!(focus.as_deref(), Some("editor"));
    assert_eq!(
        find(&narrow, "orbit").unwrap()["p"]["role"],
        "tot.orbit-still"
    );
    assert_eq!(c.cols, 38);
    c.update(&json!({"ev":"resize","cols":66,"cell":{"w":8.0}}));
    assert!(c.compact()); // narrow physical split, even in a wide window
    c.update(&json!({"ev":"resize","cols":66,"cell":{"w":11.0}}));
    assert!(!c.compact());
    app.turn.turn_active = true;
    let (active, _) = document(&app, &c);
    assert!(find(&active, "stop").is_some());
    assert!(find(&active, "pulse").is_none());
}

#[tokio::test]
async fn native_mode_dialog_can_cancel_but_not_trigger_escalation() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.run_command("/permissions skip-ask").await;
    host(
        &mut app,
        &json!({"sf":wire::SF,"ev":"action","act":"confirm","id":"keep-mode"}),
        None,
    )
    .await;
    assert!(app.overlay.pending_mode_confirm.is_some());
    host(
        &mut app,
        &json!({"sf":wire::SF,"ev":"action","act":"cancel-mode","id":"keep-mode"}),
        None,
    )
    .await;
    assert!(app.overlay.pending_mode_confirm.is_none());
    assert_eq!(
        app.core().unwrap().permissions.mode(),
        crate::policy::PermissionMode::Ask
    );
}

#[tokio::test]
async fn the_scope_of_a_session_grant_must_fit_before_approval_is_offered() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    let (mut a, _rx) = pending("file.md", false);
    a.request.session_rule = Some(crate::policy::SessionRule::Edits {
        dir: "a".repeat(16001),
    });
    app.show_permission_request(a);
    assert!(view::oversized_ask(&app));
}

#[tokio::test]
async fn launch_stays_mounted_while_typing_and_across_a_resize() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.transcript.clear_view();
    let mut c = caps();
    c.features.insert("styles".into());
    let (wide, _) = document(&app, &c);
    assert!(find(&wide, "orbit.sun").is_some());
    assert_eq!(find(&wide, "submit").unwrap()["p"]["disabled"], true);
    app.input.set_text("look around");
    let (draft, focus) = document(&app, &c);
    assert_eq!(find(&draft, "welcome"), find(&wide, "welcome"));
    assert_eq!(find(&draft, "submit").unwrap()["p"]["disabled"], false);
    assert_eq!(focus.as_deref(), Some("editor"));
    c.update(&json!({"ev":"resize","cols":38}));
    c.update(&json!({"ev":"motion","reduce":true}));
    let (compact, focus) = document(&app, &c);
    assert_eq!(find(&compact, "bar").unwrap()["p"]["hostChips"], json!([]));
    assert_eq!(find(&compact, "navigation"), find(&wide, "navigation"));
    assert_eq!(
        find(&compact, "welcome.brand").unwrap()["p"]["role"],
        "tot.hero-still"
    );
    assert_eq!(
        find(&compact, "editor").unwrap()["p"]["text"],
        "look around"
    );
    assert_eq!(focus.as_deref(), Some("editor"));
    app.transcript.set_session(vec![
        render::Block::user("a"),
        render::Block::assistant("b", None),
    ]);
    let (log, _) = document(&app, &c);
    let main = find(&log, "main").unwrap();
    assert_eq!(main["c"][0]["p"]["chatPart"], "prompt");
    assert_eq!(main["c"][1]["p"]["chatPart"], "reply");
    assert!(find(&log, "welcome").is_none());
}

fn rich() -> wire::Caps {
    let mut c = caps();
    for k in [
        "message",
        "md",
        "avatar",
        "section",
        "list",
        "item",
        "suggestions",
        "shimmer",
        "elapsed",
        "icon",
        "diff",
        "code",
        "rule",
    ] {
        c.kinds.insert(k.into());
    }
    c.features.insert("styles".into());
    c
}

#[tokio::test]
async fn host_kinds_draw_markdown_inertly_and_fall_back_to_text() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.transcript.set_session(vec![
        render::Block::user("hi"),
        render::Block::assistant("**bold** ![x](https://e.test/a.png) <img src=y>", None),
    ]);
    let (doc, _) = document(&app, &rich());
    let reply = find(&doc, "msg1").unwrap();
    assert_eq!(reply["k"], "message");
    assert_eq!(find(&doc, "msg0").unwrap()["p"]["side"], "end");
    let body = find(&doc, "msg1.body").unwrap();
    assert_eq!(body["k"], "md");
    assert_eq!(body["p"]["run"], false);
    let text = body["p"]["text"].as_str().unwrap();
    assert!(text.contains("**bold**"));
    assert!(text.contains("\\![x]") && text.contains("&lt;img"));
    // A host without the chat kinds still gets every word as plain text.
    let (plain, _) = document(&app, &caps());
    assert_eq!(find(&plain, "msg1").unwrap()["k"], "col");
}

#[tokio::test]
async fn starters_fill_an_empty_draft_but_never_send_or_replace() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.transcript.clear_view();
    let (doc, _) = document(&app, &rich());
    assert_eq!(find(&doc, view::STARTERS).unwrap()["k"], "suggestions");
    let pick = json!({"sf":wire::SF,"ev":"activate","id":view::STARTERS,"item":"bug"});
    host(&mut app, &pick, None).await;
    assert_eq!(app.input.text(), "Find a bug and propose a fix");
    assert!(!app.turn.turn_active);
    app.input.set_text("mine");
    host(&mut app, &pick, None).await;
    assert_eq!(app.input.text(), "mine");
}

#[tokio::test]
async fn the_working_row_names_the_running_call_and_its_selected_answer_is_enter() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.turn.turn_active = true;
    app.turn.turn_started = Some(Instant::now());
    app.turn.running_tools.push(super::super::RunningTool {
        call_id: "c1".into(),
        name: "bash".into(),
        summary: "cargo test".into(),
        started: Instant::now(),
    });
    let c = rich();
    let (doc, _) = document(&app, &c);
    assert_eq!(find(&doc, "state").unwrap()["p"]["text"], "Run cargo test");
    assert_eq!(find(&doc, "state").unwrap()["k"], "shimmer");
    assert_eq!(find(&doc, "mini").unwrap()["p"]["role"], "tot.mini");
    assert_eq!(find(&doc, "work.time").unwrap()["k"], "elapsed");
    // A decision stills the motion and uses the native list, whose highlighted
    // row is the fail-closed default that Enter takes.
    let (a, _rx) = pending("file.md", false);
    app.show_permission_request(a);
    let (doc, _) = document(&app, &c);
    assert_eq!(find(&doc, "mini").unwrap()["p"]["role"], "tot.mini-still");
    let no = view::opt_id(app.overlay.ask_generation, permission::Choice::Deny);
    assert_eq!(find(&doc, "answers").unwrap()["p"]["selected"], no);
    assert_eq!(find(&doc, &no).unwrap()["p"]["hint"], json!(["enter"]));
    assert_eq!(find(&doc, &no).unwrap()["p"]["actions"]["click"], "answer");
}
#[tokio::test]
async fn the_close_button_closes_a_filtered_picker() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.run_command("/permissions").await;
    app.handle_key(press(KeyCode::Char('d'))).await;
    assert!(matches!(&app.overlay.modal, Some(ModalData::Picker(view)) if view.filter == "d"));
    host(
        &mut app,
        &json!({"sf":wire::SF,"ev":"action","act":"close","id":"picker-close"}),
        None,
    )
    .await;
    assert!(app.overlay.modal.is_none());
}

#[tokio::test]
async fn typing_reuses_every_transcript_node_and_a_new_block_builds_only_itself() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    let mut session: Vec<_> = (0..40)
        .flat_map(|n| {
            [
                render::Block::user(format!("question {n}")),
                render::Block::assistant(format!("answer {n}"), None),
            ]
        })
        .collect();
    app.transcript.set_session(session.clone());
    let (c, mut cache) = (rich(), view::Cache::default());
    let first = view::document(&app, &c, &mut cache);
    app.input.set_text("draft");
    let typed = view::document(&app, &c, &mut cache);
    let shared = |a: &view::Doc, b: &view::Doc| {
        a.main
            .iter()
            .zip(&b.main)
            .filter(|(a, b)| Arc::ptr_eq(a, b))
            .count()
    };
    assert_eq!(shared(&first, &typed), 80);
    session.push(render::Block::user("one more"));
    app.transcript.set_session(session);
    let next = view::document(&app, &c, &mut cache);
    assert_eq!((next.main.len(), shared(&typed, &next)), (81, 80));
    // A host that changed (kinds, width, motion) gets nothing from the cache.
    let mut c = c;
    c.update(&json!({"ev":"motion","reduce":true}));
    let still = view::document(&app, &c, &mut cache);
    assert_eq!(shared(&next, &still), 0);
}

#[tokio::test]
async fn one_turn_names_its_speaker_once_and_only_answers_offer_actions() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    let tool = || {
        render::Block::tool(
            Some("c".into()),
            "read",
            "a.rs",
            render::ToolStatus::Ok,
            Some(3),
            "",
            None,
        )
    };
    app.transcript.set_session(vec![
        render::Block::user("go"),
        render::Block::assistant("looking", None),
        tool(),
        render::Block::assistant("done", None),
        render::Block::user("again"),
        render::Block::assistant("sure", None),
    ]);
    let (doc, _) = document(&app, &rich());
    let prop = |id: &str, name: &str| find(&doc, id).unwrap()["p"][name].clone();
    assert_eq!(prop("msg1", "continued"), Value::Null);
    assert_eq!(prop("msg1", "actions"), Value::Null);
    assert_eq!(prop("msg3", "continued"), true);
    assert_eq!(prop("msg3", "actions"), json!([{"act":"copy"}]));
    assert_eq!(prop("msg5", "continued"), Value::Null);
}

#[tokio::test]
async fn completions_float_and_a_click_takes_the_named_row_or_nothing() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    let mut c = rich();
    c.kinds.insert("overlay".into());
    app.input.set_text("/mod");
    let doc = view::document(&app, &c, &mut view::Cache::default());
    let row = find(&doc.layer, "completions").unwrap()["c"][0]["id"].clone();
    assert!(find(&doc.dock, "completions").is_none());
    let click = |id: &Value| json!({"sf":wire::SF,"ev":"action","act":"complete","id":id});
    host(&mut app, &click(&json!("candbeef")), None).await;
    assert_eq!(app.input.text(), "/mod");
    host(&mut app, &click(&row), None).await;
    assert_eq!(app.input.text().trim_end(), "/model");
    assert!(!app.turn.turn_active && app.overlay.modal.is_none());
    // The same click after the draft moved on completes nothing.
    app.input.set_text("plain words");
    host(&mut app, &click(&row), None).await;
    assert_eq!(app.input.text(), "plain words");
}

#[tokio::test]
async fn replacing_a_transcript_does_not_reuse_another_sessions_blocks() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    let (c, mut cache) = (rich(), view::Cache::default());
    app.transcript = Transcript::new(false);
    app.transcript
        .set_session(vec![render::Block::user("old private session")]);
    let first = view::document(&app, &c, &mut cache);
    assert!(
        first
            .main
            .iter()
            .any(|n| n.to_string().contains("old private session"))
    );
    app.transcript = Transcript::new(false);
    app.transcript
        .set_session(vec![render::Block::user("new session")]);
    let next = view::document(&app, &c, &mut cache);
    assert!(
        next.main
            .iter()
            .any(|n| n.to_string().contains("new session"))
    );
    assert!(
        !next
            .main
            .iter()
            .any(|n| n.to_string().contains("old private session"))
    );
}

#[tokio::test]
async fn completions_keep_plain_fallback_when_host_has_only_some_overlay_kinds() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    let mut c = caps();
    c.kinds.insert("overlay".into());
    app.input.set_text("/mod");
    let doc = view::document(&app, &c, &mut view::Cache::default());
    assert!(doc.layer.is_empty());
    assert!(
        find(&doc.dock, "completions").is_some(),
        "a partial-capability host still needs completion hints"
    );
}

#[tokio::test]
async fn talk_is_native_and_returns_to_same_transcript_draft_and_session() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.transcript.set_session(vec![
        render::Block::user("Original prompt"),
        render::Block::assistant("Original reply", None),
    ]);
    app.input.set_text("keep 🐾");
    app.command_talk();
    assert!(!view::extended(&app));
    assert!(!app.talk_media.active());
    assert!(!app.turn.turn_active);

    let mut c = rich();
    let (wide, focus) = document(&app, &c);
    assert_eq!(find(&wide, "talk-body").unwrap()["k"], "row");
    assert_eq!(
        find(&wide, "talk-meter-idle").unwrap()["p"]["text"],
        "No active audio"
    );
    assert!(find(&wide, "msg0").is_none());
    assert_eq!(
        find(&wide, "talk-caption-user.text").unwrap()["p"]["text"],
        "Original prompt"
    );
    assert_eq!(
        find(&wide, "talk-caption-model.text").unwrap()["p"]["text"],
        "Original reply"
    );
    assert_eq!(focus.as_deref(), Some(view::EDITOR));

    app.talk.live_delta("Live caption");
    app.talk.tool_start("id", "write", "example.txt");
    app.plan = vec![("Check file".into(), PlanStatus::InProgress)];
    c.update(&json!({"ev":"resize","cols":38}));
    c.update(&json!({"ev":"motion","reduce":true}));
    c.kinds.remove("row");
    c.features.remove("styles");
    app.theme.no_color = true;
    let (small, _) = document(&app, &c);
    assert_eq!(find(&small, "talk-body").unwrap()["k"], "col");
    // No PCM is playing. The compact UI intentionally projects one neutral
    // rail, even on a small host with no styles. A second empty meter would
    // contradict the one-visualizer contract and shift the caption/draft.
    assert!(find(&small, "talk-meter-model").is_none());
    let meter = find(&small, "talk-meter-user").expect("one idle meter");
    assert_eq!(meter["p"]["mark"], "mono");
    assert_eq!(meter["p"]["aria"], "Audio level 0%");
    let rows = meter["c"].as_array().expect("fixed pixel grid");
    assert_eq!(rows.len(), 7);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row["p"]["mark"], "mono");
        let pixels = row["p"]["text"].as_str().expect("grid row");
        assert_eq!(pixels.chars().count(), 21);
        assert!(
            pixels
                .chars()
                .all(|pixel| pixel == if i == 3 { '▪' } else { '⠀' })
        );
        assert!(
            row["p"]["spans"]
                .as_array()
                .unwrap()
                .iter()
                .all(|span| span["s"] != "strong")
        );
    }
    assert_eq!(
        find(&small, "talk-caption-model.label").unwrap()["p"]["text"],
        "Live"
    );
    assert!(
        find(&small, "talk-receipt-0").unwrap()["p"]["text"]
            .as_str()
            .unwrap()
            .contains("Running")
    );
    assert!(find(&small, "talk-plan-0").is_some());
    assert_eq!(find(&small, view::EDITOR).unwrap()["p"]["text"], "keep 🐾");

    // Explicit return does not make another provider call or clear the draft.
    host(
        &mut app,
        &json!({"sf":"totality","ev":"action","id":"talk-chat","act":"talk-chat"}),
        None,
    )
    .await;
    let (chat, _) = document(&app, &c);
    assert!(!app.talk.enabled && !view::extended(&app));
    assert!(find(&chat, "msg0").is_some());
    assert!(find(&chat, "talk").is_none());
    assert_eq!(app.input.text(), "keep 🐾");
}

#[tokio::test]
async fn talk_approval_projects_the_full_native_review_and_restores_compact_view() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.command_talk();
    app.talk.tool_start("tool-id", "write", "summary only");
    let (ask, answer) = pending("exact-file-name.txt", false);
    app.show_permission_request(ask);
    assert!(app.talk.enabled);
    assert!(!view::extended(&app));
    let c = rich();
    let (review, focus) = document(&app, &c);
    assert!(find(&review, "talk").is_none());
    assert!(find(&review, "review").is_some());
    assert!(
        find(&review, "review")
            .unwrap()
            .to_string()
            .contains("plain preview")
    );
    assert!(focus.is_none());
    let generation = app.overlay.ask_generation;
    let choice = view::opt_id(generation, permission::Choice::Deny);
    host(
        &mut app,
        &json!({"sf":"totality","ev":"action","id":choice,"act":"answer"}),
        Some(generation),
    )
    .await;
    assert!(matches!(answer.await.unwrap(), AskAnswer::Deny));
    assert!(app.talk.enabled);
    let (restored, _) = document(&app, &c);
    assert!(find(&restored, "talk").is_some());
    assert!(find(&restored, "review").is_none());
}

#[test]
fn enhanced_keyboard_repeats_are_not_fresh_microphone_presses() {
    // A held Alt+M may repeat after the debounce window. The common talk
    // handler can reject it only if the native decoder retains its kind.
    let mut decoder = input::Decoder::default();
    decoder
        .feed(b"\x1b[109;3:1u\x1b[109;3:2u\x1b[109;3:3u")
        .unwrap();
    for kind in [KeyEventKind::Press, KeyEventKind::Repeat] {
        assert!(
            matches!(decoder.ready.pop_front(), Some(Input::Key(Event::Key(k))) if alt_char(&k,'m') && k.kind == kind)
        );
    }
    assert!(decoder.ready.is_empty());
    // Plain ANSI and enhanced hosts that do not report event type still
    // use the legacy Press representation; ordinary repeated text is kept.
    decoder
        .feed(b"\x1bm\x1b[109;3ua\x1b[97;1:2u\x1b[97;1:3u")
        .unwrap();
    for _ in 0..2 {
        assert!(
            matches!(decoder.ready.pop_front(), Some(Input::Key(Event::Key(k))) if alt_char(&k,'m') && k.kind == KeyEventKind::Press)
        );
    }
    for kind in [KeyEventKind::Press, KeyEventKind::Repeat] {
        assert!(
            matches!(decoder.ready.pop_front(), Some(Input::Key(Event::Key(k))) if k.code == KeyCode::Char('a') && k.kind == kind)
        );
    }
    assert!(decoder.ready.is_empty());
}

#[tokio::test]
async fn lost_native_surface_returns_to_chat_and_preserves_draft() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.command_talk();
    app.input.set_text("keep my unsent draft");
    stop_talk_for_surface_loss(&mut app);
    assert!(!app.talk.enabled && !app.talk_media.active());
    assert_eq!(app.input.text(), "keep my unsent draft");
    assert!(app.notice.as_ref().is_some_and(
        |(text, role, _)| text.contains("surface unavailable") && *role == Role::Warning
    ));
}

#[test]
fn guarded_native_handoff_preserves_cancellation_but_never_approval() {
    let mut handoff = Handoff {
        started: Instant::now(),
        decoder: input::Decoder::default(),
        guarded: true,
    };
    // A queued approval key, a native action, and a paste are not replayed.
    // Ctrl+C and Esc are safe cancellations, even when no review was shown.
    handoff.decoder.feed(b"y\x1b[109;3u\x03\x1b[27u").unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    assert!(!handoff.forward(&tx).unwrap());
    assert!(matches!(rx.try_recv().unwrap(), Event::Key(k) if ctrl_char(&k, 'c')));
    assert!(matches!(rx.try_recv().unwrap(), Event::Key(k) if k.code == KeyCode::Esc));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn omni_setup_native_action_uses_same_picker_and_returns_to_conversation() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.command_talk();
    app.input.set_text("retained draft");
    let caps = rich();
    let (before, _) = document(&app, &caps);
    assert!(find(&before, "talk-welcome").is_some());
    assert!(find(&before, "talk-harness").is_none());
    assert!(find(&before, "talk-vision").is_some());
    assert!(find(&before, "talk-voice-setup").is_some());
    let button = find(&before, "talk-setup").expect("setup action before configuration");
    assert_eq!(button["p"]["actions"]["click"], "talk-setup");
    host(
        &mut app,
        &json!({"ev":"action","sf":"totality","id":"talk-setup","act":"talk-setup"}),
        None,
    )
    .await;
    assert!(
        !view::extended(&app),
        "native picker, not permanent Classic handoff"
    );
    let (opened, focus) = document(&app, &caps);
    assert!(
        find(&opened, "talk").is_some(),
        "retain conversation behind setup"
    );
    assert!(find(&opened, "picker.rows").is_some());
    assert!(find(&opened, view::EDITOR).is_none());
    assert!(focus.is_none());
    assert!(app.talk_setup_background() && !app.talk_compact());
    assert_eq!(find(&opened, "talk-mic").unwrap()["k"], "text");
    assert!(
        find(&opened, "picker.setup-context").unwrap()["p"]["text"]
            .as_str()
            .unwrap()
            .contains("/settings omni")
    );
    host(
        &mut app,
        &json!({"ev":"action","sf":"totality","id":"picker-close","act":"close"}),
        None,
    )
    .await;
    assert!(app.talk.enabled && app.overlay.modal.is_none());
    assert_eq!(app.input.text(), "retained draft");
    assert_eq!(
        app.config.omni.protocol,
        crate::config::OmniProtocol::Disabled
    );
    host(
        &mut app,
        &json!({"ev":"action","sf":"totality","id":"talk-setup","act":"talk-setup"}),
        None,
    )
    .await;
    let (_, rows) = view::picker_rows(&app).unwrap();
    let id = &rows
        .iter()
        .find(|(_, _, label, _)| label == "llama_cpp")
        .unwrap()
        .1;
    host(
        &mut app,
        &json!({"ev":"action","sf":"totality","id":id,"act":"choose"}),
        None,
    )
    .await;
    assert_eq!(
        app.config.omni.protocol,
        crate::config::OmniProtocol::LlamaCpp
    );
    assert!(app.talk.enabled && app.overlay.modal.is_none());
    assert_eq!(app.input.text(), "retained draft");
    assert!(!app.turn.turn_active && !app.talk_media.active());
    let (after, _) = document(&app, &caps);
    assert!(
        find(&after, "talk-title").unwrap()["p"]["text"]
            .as_str()
            .unwrap()
            .contains("llama.cpp")
    );
}

#[tokio::test]
async fn settings_native_popup_preserves_draft_masks_secret_and_rejects_stale_click() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    let caps = rich();
    app.input.set_text("draft stays here");
    host(
        &mut app,
        &json!({"ev":"action","sf":"totality","id":"settings-open","act":"settings-open"}),
        None,
    )
    .await;
    assert!(!view::extended(&app));
    let (tree, focus) = document(&app, &caps);
    assert!(find(&tree, "settings").is_some() && find(&tree, view::EDITOR).is_none());
    assert!(focus.is_none());
    app.overlay.modal = None;
    app.run_command("/settings omni.api_key").await;
    let marker = "fixture-secret-not-on-wire";
    app.handle_paste(marker);
    let (tree, _) = document(&app, &caps);
    assert!(!serde_json::to_string(&tree).unwrap().contains(marker));
    let save_id = find_button(&tree, "Save value · Enter");
    host(
        &mut app,
        &json!({"ev":"action","sf":"totality","id":save_id,"act":"settings-action"}),
        None,
    )
    .await;
    // Endpoint is not explicitly set, so the failure stays in the editor.
    let (tree, _) = document(&app, &caps);
    assert!(find(&tree, "settings.notice").is_some());
    assert!(app.config.omni.api_key.is_empty());
    app.handle_key(press(KeyCode::Esc)).await;
    app.overlay.modal = None;
    app.run_command("/settings session.dir").await;
    app.handle_paste("new path");
    host(
        &mut app,
        &json!({"ev":"action","sf":"totality","id":save_id,"act":"settings-action"}),
        None,
    )
    .await;
    assert!(
        !app.config
            .session
            .dir
            .to_string_lossy()
            .contains("new path")
    );
    let (tree, _) = document(&app, &caps);
    let save_id = find_button(&tree, "Save value · Enter");
    host(
        &mut app,
        &json!({"ev":"action","sf":"totality","id":save_id,"act":"settings-action"}),
        None,
    )
    .await;
    assert!(
        app.config
            .session
            .dir
            .to_string_lossy()
            .contains("new path")
    );
    assert_eq!(app.input.text(), "draft stays here");
    assert!(matches!(&app.overlay.modal, Some(ModalData::Settings(v)) if v.panel.is_none()));
}

#[tokio::test]
async fn settings_unchanged_auto_click_survives_device_discovery() {
    use crate::media::audio::{AudioDevice, DeviceDirection};
    let (_dir, mut app) = super::super::tests::test_app().await;
    let caps = rich();
    // Join a pending scan without touching hardware; supply its fixture
    // enumeration result after the first acknowledged popup.
    app.overlay.settings_device_scan = Some(DeviceDirection::Input);
    app.run_command("/settings omni.input_device").await;
    let (before, _) = document(&app, &caps);
    let id = find_button(&before, "Auto · system default · in use");
    assert!(!id.is_empty());
    app.repaint = false;
    app.finish_settings_devices(
        DeviceDirection::Input,
        Ok(crate::media::audio_devices::DeviceScan {
            devices: vec![AudioDevice {
                name: "fixture-device".into(),
                is_default: true,
            }],
            diagnostics: false,
        }),
    );
    assert!(
        app.repaint,
        "Classic must repaint after backend diagnostics"
    );
    let (after, _) = document(&app, &caps);
    assert_eq!(find_button(&after, "Auto · system default · in use"), id);
    host(
        &mut app,
        &json!({"ev":"action","sf":"totality","id":id,"act":"settings-action"}),
        None,
    )
    .await;
    assert!(matches!(&app.overlay.modal, Some(ModalData::Settings(view)) if view.panel.is_none()));
    assert!(app.config.omni.input_device.is_empty());
    assert!(!app.talk_media.active());
}

fn find_button(tree: &[Value], label: &str) -> String {
    for node in tree {
        if node["k"] == "button" && node["p"]["text"] == label {
            return node["id"].as_str().unwrap().to_owned();
        }
        if let Some(kids) = node["c"].as_array() {
            let found = find_button(kids, label);
            if !found.is_empty() {
                return found;
            }
        }
    }
    String::new()
}

#[tokio::test]
async fn vision_click_only_selects_and_repeat_never_opens_devices() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.run_command("/talk setup mini_cpm").await;
    app.input.set_text("draft");
    let (doc, _) = document(&app, &rich());
    assert!(find(&doc, "talk-vision").is_some());
    host(
        &mut app,
        &json!({"ev":"action","sf":"totality","id":"talk-vision","act":"talk-vision"}),
        None,
    )
    .await;
    let (_, rows) = view::picker_rows(&app).unwrap();
    let (i, id, ..) = rows.last().unwrap();
    let click = json!({"ev":"action","sf":"totality","id":id,"act":"choose"});
    let before = view::picker_index(&app);
    host(&mut app, &click, None).await;
    assert_eq!(view::picker_index(&app), before, "pre-ACK click");
    app.handle_key(press(KeyCode::Enter)).await;
    assert!(app.guarded_talk_picker().is_some());
    assert!(!app.turn.turn_active && !app.talk_media.active());
    // The native event loop marks this epoch visible only after wire ACK.
    app.guarded_talk_picker()
        .unwrap()
        .mark_consent_visible(true);
    host(&mut app, &click, None).await;
    assert_eq!(view::picker_index(&app), *i);
    if *i != before {
        assert!(!app.guarded_talk_picker().unwrap().consent_visible());
    }
    app.handle_event(Event::Resize(80, 24)).await;
    app.guarded_talk_picker()
        .unwrap()
        .mark_consent_visible(true);
    let (_, resized) = view::picker_rows(&app).unwrap();
    assert_ne!(&resized.last().unwrap().1, id);
    host(&mut app, &click, None).await;
    app.handle_key(press(KeyCode::Esc)).await;
    app.command_vision();
    let (_, reopened) = view::picker_rows(&app).unwrap();
    assert_ne!(&reopened.last().unwrap().1, id);
    app.guarded_talk_picker()
        .unwrap()
        .mark_consent_visible(true);
    host(&mut app, &click, None).await;
    assert_eq!(view::picker_index(&app), 0, "stale prior opening click");
    let mut repeat = press(KeyCode::Enter);
    repeat.kind = crossterm::event::KeyEventKind::Repeat;
    app.handle_key(repeat).await;
    assert!(app.talk_setup_background());
    assert!(!app.turn.turn_active && !app.talk_media.active());
    app.handle_key(press(KeyCode::Esc)).await;
    assert_eq!(app.input.text(), "draft");
}

#[tokio::test]
async fn conversation_actions_open_from_toolbar_without_consuming_draft() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.command_talk();
    app.input.set_text("draft");
    let (before, _) = document(&app, &rich());
    assert!(find(&before, "talk-actions").is_some());
    host(
        &mut app,
        &json!({"sf":"totality","ev":"action","id":"talk-actions","act":"talk-actions"}),
        None,
    )
    .await;
    assert!(!view::extended(&app));
    assert!(app.talk_setup_background());
    let (open, _) = document(&app, &rich());
    assert!(find(&open, "picker.rows").is_some());
    assert!(find(&open, view::EDITOR).is_none());
    app.handle_key(press(KeyCode::Esc)).await;
    assert_eq!(app.input.text(), "draft");
    assert!(!app.turn.turn_active && !app.talk_media.active());
    app.handle_key(press(KeyCode::Enter)).await;
    assert!(app.turn.turn_active && !app.turn.omni_turn && app.talk.enabled);
    app.cancel_turn();
}

#[cfg(feature = "omni-audio")]
#[tokio::test]
async fn native_voice_caption_preference_changes_only_projection() {
    let (_dir, mut app) = super::super::tests::test_app().await;
    app.transcript.set_session(vec![
        render::Block::user(crate::agent::omni::VOICE_INPUT_LABEL),
        render::Block::assistant("Voice fixture retained", None),
    ]);
    app.command_talk();
    app.talk.tool_start("tc-fixture", "read", "fixture.txt");
    let c = rich();
    let (hidden, _) = document(&app, &c);
    assert!(find(&hidden, "talk-caption-model").is_none());
    assert!(find(&hidden, "talk-receipt-0").is_some());
    assert_eq!(app.talk.caption().1, "Voice fixture retained");
    app.command_settings("ui.voice_captions true").await;
    let (shown, _) = document(&app, &c);
    assert_eq!(
        find(&shown, "talk-caption-model.text").unwrap()["p"]["text"],
        "Voice fixture retained"
    );
    app.apply_talk_action(crate::ui::widgets::TalkAction::HideCaptions);
    let (hidden_again, _) = document(&app, &c);
    assert!(find(&hidden_again, "talk-caption-model").is_none());
    assert!(find(&hidden_again, "talk-receipt-0").is_some());
    app.leave_talk();
    let (chat, _) = document(&app, &c);
    assert!(
        chat.iter()
            .any(|n| n.to_string().contains("Voice fixture retained"))
    );
}
