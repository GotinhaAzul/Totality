use super::*;
use ratatui::backend::TestBackend;
use ratatui_textarea::TextArea;

/// Keep a disposable writer held until a frame has been drawn. The timeout
/// only unwinds a regression instead of leaving the test runner deadlocked.
pub(super) fn held_writer(app: &App) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let session = app.core().unwrap().session.clone();
    let (release, wait) = std::sync::mpsc::channel();
    let (ready, held) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        let _guard = session.lock().unwrap();
        ready.send(()).unwrap();
        let _ = wait.recv_timeout(Duration::from_secs(5));
    });
    held.recv().unwrap();
    (release, writer)
}

#[tokio::test]
async fn classic_repaints_and_edits_while_the_session_writer_is_held() {
    let (_dir, mut app) = test_app().await;
    app.debug = true;
    let (release, writer) = held_writer(&app);
    app.tick_timers(false);
    app.handle_key(key(KeyCode::Char('z'))).await;
    let mut screen = EmulatedScreen::new(100, 32);
    screen.frame(&mut app, "busy session");
    assert_eq!(app.input.text(), "z");
    release.send(()).expect("Classic blocked on the writer");
    writer.join().unwrap();
}

#[tokio::test]
async fn disconnected_enter_keeps_a_multiline_draft_out_of_the_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::builtin();
    config.model.endpoint = model_endpoint(&[]).await;
    config.model.model = String::new();
    let runtime = runtime_no_session(config, project_paths(dir.path())).await;
    let mut app = App::new(runtime, ui_options()).unwrap();
    assert!(!app.header.logged_in);
    let before = app.transcript.talk_blocks().count();
    let draft = "Trace this shutdown\nwithout changing files";
    app.input.set_text(draft);
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.input.text(), draft);
    assert_eq!(app.transcript.talk_blocks().count(), before);
    assert!(
        app.notice
            .as_ref()
            .is_some_and(|(s, _, _)| s.contains("draft kept"))
    );
}

#[tokio::test]
async fn classic_contact_changes_with_real_keys_and_leaves_history_unobstructed() {
    let (_dir, mut app) = test_app().await;
    let mut screen = EmulatedScreen::new(84, 16);
    screen.frame(&mut app, "welcome");
    assert!(screen.parser.screen().contents().contains("(o) MESSAGE"));
    app.handle_key(key(KeyCode::Char('/'))).await;
    screen.frame(&mut app, "slash");
    assert!(screen.parser.screen().contents().contains("(/) COMMAND"));
    app.input.set_text("preserve this draft");
    let body = (0..45)
        .map(|i| format!("History row {i:02}    keep the entire row"))
        .collect::<Vec<_>>()
        .join("\n");
    app.transcript.set_session(vec![render::Block::user(&body)]);
    screen.frame(&mut app, "long conversation");
    app.transcript.scroll_home();
    screen.frame(&mut app, "read history");
    let pictured = screen.parser.screen().contents();
    let rows = pictured.lines().collect::<Vec<_>>();
    let rail = rows
        .iter()
        .position(|s| s.contains("Ctrl+End"))
        .expect("draft-aware return shortcut");
    assert!(
        rail > 0 && rows[rail - 1].contains("keep the entire row"),
        "{pictured}"
    );
    assert!(!rows[rail - 1].contains("below"));
    screen.resize(36, 12);
    screen.frame(&mut app, "narrow");
    assert!(screen.parser.screen().contents().contains("Ctrl+End"));
    app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL))
        .await;
    screen.frame(&mut app, "follow");
    assert!(app.transcript.follow);
    assert_eq!(app.input.text(), "preserve this draft");
}

#[tokio::test]
async fn contact_for_a_blocked_slash_preserves_the_exact_draft_even_with_completion() {
    let (_dir, mut app) = test_app().await;
    let old = app.header.model.clone();
    app.turn.turn_active = true;
    for draft in ["/model", "/sett", "/setti\nngs"] {
        app.input.set_text(draft);
        assert_eq!(app.composer_contact(), render::ComposerContact::BlockedTurn);
        app.handle_key(key(KeyCode::Enter)).await;
        assert_eq!(app.input.text(), draft);
        assert!(app.overlay.modal.is_none());
    }
    app.input.set_text("/hel");
    assert_eq!(app.composer_contact(), render::ComposerContact::Command);
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(
        app.input.is_empty(),
        "completed /help is allowed during a turn"
    );
    app.turn.turn_active = false;
    app.jobs.switching = Some(Switch::Model("pending".into()));
    app.input.set_text("/model");
    assert_eq!(
        app.composer_contact(),
        render::ComposerContact::BlockedSwitch
    );
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.overlay.modal.is_none());
    assert_eq!(app.input.text(), "/model");
    assert_eq!(app.header.model, old);
}

#[tokio::test]
async fn folded_slash_is_revealed_before_any_action_but_regular_prose_keeps_its_route() {
    let (_dir, mut app) = test_app().await;
    let command = format!("/model{}", " ".repeat(1050));
    app.input.insert_paste(&command).expect("collapsed fixture");
    assert_eq!(
        app.composer_contact(),
        render::ComposerContact::RevealCommand
    );
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.overlay.modal.is_none());
    assert!(!app.turn.turn_active);
    assert_eq!(app.input.text(), command);
    assert_eq!(app.composer_contact(), render::ComposerContact::OpenModels);
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(matches!(app.overlay.modal, Some(ModalData::Picker(_))));
    app.handle_key(key(KeyCode::Esc)).await;
    app.turn.turn_active = true;
    app.input.set_text("/help ");
    let many_lines = "fixture\n".repeat(12);
    app.input.insert_paste(&many_lines).expect("folded args");
    let count = app.input.history().len();
    assert_eq!(
        app.composer_contact(),
        render::ComposerContact::RevealCommand
    );
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.input.history().len(), count);
    assert!(!app.input.has_collapsed_paste());
    assert_eq!(app.composer_contact(), render::ComposerContact::BlockedTurn);
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.input.history().len(), count);
    app.input.set_text("/model ");
    app.input.insert_paste(&many_lines).expect("folded args");
    let untouched = app.input.text();
    assert_eq!(app.composer_contact(), render::ComposerContact::BlockedTurn);
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.input.text(), untouched);
    app.turn.turn_active = false;
    app.input.set_text("Describe this text: ");
    app.input.insert_paste(&command).expect("collapsed fixture");
    assert_eq!(app.composer_contact(), render::ComposerContact::Message);
}

#[tokio::test]
async fn preview_reuses_the_large_completion_list_while_typing_during_a_turn() {
    let (_dir, mut app) = test_app().await;
    app.completion.completion_sources.models =
        (0..1024).map(|n| format!("fixture-{n:04}")).collect();
    app.input.set_text("/model fixture-");
    app.turn.turn_active = true;
    let initial = app.current_completion().unwrap();
    assert!(initial.candidates.len() >= 8);
    assert_eq!(app.composer_contact(), render::ComposerContact::BlockedTurn);
    assert!(
        Arc::ptr_eq(&initial, &app.current_completion().unwrap()),
        "projection and key hints should share rather than reclone candidates"
    );
    app.input.set_text("  ");
    assert_eq!(app.composer_contact(), render::ComposerContact::Blank);
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.input.text(), "  ");
    assert!(
        app.notice
            .as_ref()
            .is_some_and(|(s, _, _)| s.contains("nothing submitted"))
    );
}

#[test]
fn bundled_workflows_are_discoverable() {
    let dir = tempfile::tempdir().unwrap();
    let mut paths = crate::paths::Paths::discover(dir.path()).unwrap();
    paths.config_dir = dir.path().join("config");
    let names = available_workflows(&paths, false);
    for expected in crate::workflows::names() {
        assert!(
            names.iter().any(|name| name == expected),
            "missing {expected}: {names:?}"
        );
    }
}

fn header(model: &str, session: &str) -> HeaderData {
    HeaderData {
        cwd: "/tmp/project".into(),
        git: GitStatus::none(),
        profile: "full".into(),
        model: model.into(),
        tool_mode: String::new(),
        logged_in: true,
        used: 12400,
        window: 64000,
        completion: 0,
        reasoning: 0,
        tok_s: 24.0,
        cache: Some((940, 1000)),
        session: session.into(),
        trust: true,
        window_guess: false,
    }
}

fn draw_scene(width: u16, height: u16, header: HeaderData, theme: Theme) -> Terminal<TestBackend> {
    let mut transcript = Transcript::new(false);
    transcript.set_viewport(height as usize);
    transcript.prepare(width as usize, &theme, false);
    let input = TextArea::new(vec![String::new()]);
    let footer = FooterData {
        hints: "Enter send".into(),
        ..FooterData::default()
    };
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| {
            let scene = render::Scene::bare(header.clone(), &transcript, &input, footer.clone());
            render::draw(frame, &scene, &theme);
        })
        .unwrap();
    terminal
}

fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
    crate::ui::buffer_text(terminal)
}

/// The session the running app holds.
fn session_of(app: &App) -> std::sync::MutexGuard<'_, crate::session::Session> {
    app.runtime.as_ref().unwrap().session.lock().unwrap()
}

/// Paths for a throwaway project with a `work` directory.
fn project_paths(dir: &std::path::Path) -> crate::paths::Paths {
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    crate::paths::Paths {
        config_dir: dir.join("config"),
        data_dir: dir.join("data"),
        cwd,
        project_id: "test".into(),
        sessions_dir_override: None,
        home_dir: None,
    }
}

/// A runtime for `config` that keeps its session in memory only.
async fn runtime_no_session(config: Config, paths: crate::paths::Paths) -> app::Runtime {
    app::create_runtime(
        config,
        paths,
        RuntimeOptions {
            no_session: true,
            ..RuntimeOptions::default()
        },
    )
    .await
    .unwrap()
}

fn ui_options() -> UiOptions {
    UiOptions {
        no_color: true,
        trust: false,
        skills: SkillIndex::bundled(),
    }
}

#[test]
fn header_at_120_contains_cwd_model_and_context() {
    let terminal = draw_scene(
        120,
        40,
        header("qwen3.5-35b-a3b", "abcdef12"),
        Theme::bundled("default"),
    );
    let text = buffer_text(&terminal);
    assert!(text.contains("/tmp/project"), "cwd missing:\n{text}");
    assert!(text.contains("qwen3.5-35b-a3b"), "model missing:\n{text}");
    assert!(text.contains("12.4k/64k"), "context missing:\n{text}");
    assert!(text.contains("tok/s"));
    assert!(
        text.contains("cache 94%"),
        "cache hit percentage missing:\n{text}"
    );
    assert!(
        !text.contains("940/1000"),
        "raw cache counts are gone:\n{text}"
    );
    assert!(
        !text.contains("abcdef12"),
        "session id is not chrome:\n{text}"
    );
    assert!(
        !text.contains("no git"),
        "a missing repo goes unsaid:\n{text}"
    );
}

#[test]
fn narrow_header_drops_throughput_session_and_profile_but_keeps_required() {
    let terminal = draw_scene(
        60,
        20,
        header("qwen3.5-35b-a3b", "abcdef123456"),
        Theme::bundled("default"),
    );
    let text = buffer_text(&terminal);
    assert!(text.contains("/tmp/project"), "cwd missing:\n{text}");
    assert!(text.contains("qwen3.5-35b-a3b"), "model missing:\n{text}");
    assert!(text.contains("12.4k/64k"), "context missing:\n{text}");
    assert!(
        !text.contains("tok/s"),
        "throughput should be dropped:\n{text}"
    );
    assert!(
        !text.contains("abcdef123456"),
        "session id should be dropped:\n{text}"
    );
    assert!(!text.contains("full"), "profile should be dropped:\n{text}");
}

#[test]
fn theme_switch_changes_header_cell_style() {
    let before = draw_scene(
        120,
        20,
        header("model", "session"),
        Theme::bundled("default"),
    );
    let after = draw_scene(120, 20, header("model", "session"), Theme::bundled("light"));
    // The info bar is the second-to-last row; column 1 starts the cwd.
    let before_cell = before.backend().buffer().cell((1, 18)).unwrap();
    let after_cell = after.backend().buffer().cell((1, 18)).unwrap();
    assert_eq!(before_cell.symbol(), "/");
    assert_eq!(after_cell.symbol(), "/");
    assert_ne!(
        before_cell.style().fg,
        after_cell.style().fg,
        "theme switch should recolor the header"
    );
}

#[test]
fn header_shows_not_logged_in_without_a_model() {
    let mut header = header("", "session");
    header.logged_in = false;
    let terminal = draw_scene(120, 20, header, Theme::bundled("default"));
    let text = buffer_text(&terminal);
    assert!(text.contains("not logged in"), "header:\n{text}");
}

async fn model_list(
    axum::extract::State(models): axum::extract::State<Arc<Vec<String>>>,
) -> axum::response::Response {
    let data: Vec<serde_json::Value> = models
        .iter()
        .map(|id| serde_json::json!({"id": id, "object": "model"}))
        .collect();
    let body = serde_json::json!({"object": "list", "data": data}).to_string();
    axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(body))
        .unwrap()
}

async fn model_endpoint(models: &[&str]) -> String {
    let state: Arc<Vec<String>> = Arc::new(models.iter().map(|m| m.to_string()).collect());
    let app = axum::Router::new()
        .route("/v1/models", axum::routing::get(model_list))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{address}")
}

/// A `/v1/models` endpoint whose entries advertise `max_model_len`, like vLLM.
async fn sized_model_endpoint(models: &[(&str, u64)]) -> String {
    let data: Vec<serde_json::Value> = models
        .iter()
        .map(|(id, ctx)| serde_json::json!({"id": id, "object": "model", "max_model_len": ctx}))
        .collect();
    let body = Arc::new(serde_json::json!({"object": "list", "data": data}).to_string());
    let app = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(move || {
            let body = body.clone();
            async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    body.as_ref().clone(),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{address}")
}

#[tokio::test]
async fn switching_models_reprobes_the_context_window() {
    let dir = tempfile::tempdir().unwrap();
    let paths = project_paths(dir.path());
    let base = sized_model_endpoint(&[("small", 8192), ("big", 131072)]).await;
    let mut config = Config::builtin();
    config.model.endpoint = base;
    config.model.model = "small".into();
    let runtime = runtime_no_session(config, paths).await;
    let mut app = App::new(runtime, ui_options()).unwrap();
    assert_eq!(app.header.window, 8192);
    // The session header records all four context values.
    let header = app
        .core()
        .unwrap()
        .session
        .lock()
        .unwrap()
        .header()
        .cloned()
        .expect("session header");
    let context = header.context.expect("context recorded");
    assert_eq!(context.allocated, Some(8192));
    assert_eq!(context.effective, 8192);
    // The probe result is not written back as if the user configured it.
    assert_eq!(app.config.model.context_window, None);

    app.switch_model("big").await;
    // The rebuild runs in the background; the TUI stays live meanwhile.
    assert!(app.jobs.switching.is_some());
    assert!(app.activity().is_some_and(|a| a.label.contains("big")));
    app.settle().await;
    assert!(app.jobs.switching.is_none());
    assert_eq!(app.header.model, "big");
    assert_eq!(app.header.window, 131072);
    assert_eq!(app.core().unwrap().model.budget.context_window, 131072);

    // An explicit value is clamped to what the server allocated.
    let mut pinned = app.config.clone();
    pinned.model.context_window = Some(20_000);
    pinned.model.model = "small".into();
    app.rebuild_core_with(pinned).await.unwrap();
    assert_eq!(app.header.window, 8192);
    assert_eq!(app.core().unwrap().model.budget.context_window, 8192);
}

#[tokio::test]
async fn rejected_profile_keeps_session_and_running_core_unchanged() {
    let (_dir, mut app) = test_app().await;
    let old = app.core().unwrap().clone();
    let (len, warnings) = {
        let session = session_of(&app);
        (session.tree.len(), session.warnings.clone())
    };
    let mut candidate = app.config.clone();
    let mut profile = candidate.profile().clone();
    profile.tools = vec!["nonexistent-test-tool".into()];
    candidate.profiles.insert("broken".into(), profile);
    candidate.profile_name = "broken".into();
    candidate.mcp.insert(
        "candidate-only".into(),
        crate::config::McpServerConfig {
            enabled: false,
            ..Default::default()
        },
    );
    candidate.permissions.rules = serde_json::from_value(serde_json::json!([
        {"tool": "read", "action": "deny"}
    ]))
    .unwrap();
    app.spawn_rebuild(Switch::Profile("broken".into()), candidate);
    app.settle().await;

    assert!(Arc::ptr_eq(app.core().unwrap(), &old));
    assert_eq!(app.header.profile, old.config.profile_name());
    assert!(old.mcp.status().is_empty());
    let session = session_of(&app);
    assert_eq!(session.tree.len(), len, "failed rebuild recorded a switch");
    assert_eq!(session.warnings, warnings);
}

#[tokio::test]
async fn prepared_switch_is_recorded_only_when_installed() {
    let (_dir, mut app) = test_app().await;
    let old = app.core().unwrap().clone();
    let mut candidate = app.config.clone();
    candidate.permissions.rules = serde_json::from_value(serde_json::json!([
        {"tool": "read", "action": "deny"}
    ]))
    .unwrap();
    let permissions_before = session_of(&app).customs_on_path("permissions").len();
    let prepared = app::prepare_rebuild(&old, candidate).await.unwrap();
    assert!(Arc::ptr_eq(app.core().unwrap(), &old));
    assert_eq!(
        session_of(&app).customs_on_path("permissions").len(),
        permissions_before
    );

    app.jobs.switching = Some(Switch::Model("m".into()));
    app.handle_bg(BgEvent::Rebuilt {
        switch: Switch::Model("m".into()),
        result: Ok(prepared),
    })
    .await;
    let installed = app.core().unwrap();
    assert!(!Arc::ptr_eq(installed, &old));
    assert_ne!(
        installed.permissions.policy().hash(),
        old.permissions.policy().hash()
    );
    let session = session_of(&app);
    let changes = session.customs_on_path("permissions");
    assert_eq!(changes.len(), permissions_before + 1);
    let crate::session::EntryKind::Custom(change) = &changes.last().unwrap().kind else {
        panic!("expected a permissions fact");
    };
    assert_eq!(
        change.payload["rules_hash"],
        installed.permissions.policy().hash()
    );
}

#[tokio::test]
async fn changing_engine_on_same_endpoint_does_not_reuse_old_engine() {
    let (_dir, mut app) = test_app().await;
    assert_eq!(
        app.core().unwrap().model.engine,
        crate::provider::Engine::Generic
    );
    let mut candidate = app.config.clone();
    candidate.model.engine = "vllm".into();
    app.rebuild_core_with(candidate).await.unwrap();
    assert_eq!(
        app.core().unwrap().model.engine,
        crate::provider::Engine::Vllm
    );
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

impl App {
    /// The transcript as plain text, laid out at 100 columns.
    fn transcript_text(&mut self) -> String {
        self.transcript.prepare(100, &self.theme, false);
        crate::ui::lines_text(self.transcript.lines())
    }
}

/// Pretend the open question has been on screen long enough for a bare
/// `y`/`n` to answer it.

#[test]
fn picker_filters_ranks_and_clamps_selection() {
    let models: Vec<String> = vec![
        "openai/gpt-x".into(),
        "anthropic/claude".into(),
        "local/qwen3".into(),
    ];
    let mut view = PickerModal::new("model", "Models", model_items(&models), "local/qwen3")
        .with_subtitle("http://gw");
    assert_eq!(view.selected_label().as_deref(), Some("local/qwen3"));
    view.push_filter('A');
    view.push_filter('n');
    let labels: Vec<&str> = view.filtered().iter().map(|i| i.label.as_str()).collect();
    assert_eq!(labels, vec!["anthropic/claude"]);
    view.move_by(5);
    assert_eq!(
        view.selected_item().map(|item| item.action.clone()),
        Some(PickAction::Run("/model anthropic/claude".into()))
    );
    view.push_filter('z');
    assert!(view.selected_item().is_none());
    view.pop_filter();
    view.pop_filter();
    view.pop_filter();
    assert_eq!(view.filtered().len(), 3);

    // Label prefixes rank above substrings and description matches.
    let mut view = PickerModal::new(
        "x",
        "X",
        vec![
            PickItem::run("x", "dark-blue", ""),
            PickItem::run("x", "plain", "a dark look"),
            PickItem::run("x", "darker", ""),
        ],
        "",
    );
    view.push_filter('d');
    view.push_filter('a');
    view.push_filter('r');
    let labels: Vec<&str> = view.filtered().iter().map(|i| i.label.as_str()).collect();
    assert_eq!(labels, vec!["dark-blue", "darker", "plain"]);

    // A refresh keeps the highlighted row.
    view.move_by(1);
    view.replace_items(vec![
        PickItem::run("x", "darker", ""),
        PickItem::run("x", "dark-blue", ""),
    ]);
    assert_eq!(view.selected_label().as_deref(), Some("darker"));
}

#[test]
fn match_session_by_prefix_suffix_and_ambiguity() {
    let item = |id: &str| SessionItem {
        id: id.into(),
        preview: String::new(),
        when: String::new(),
        path: PathBuf::from(format!("{id}.jsonl")),
    };
    let items = vec![item("20261108-aaaa1111"), item("20261107-bbbb2222")];
    assert_eq!(
        match_session(&items, "aaaa1111").unwrap(),
        PathBuf::from("20261108-aaaa1111.jsonl")
    );
    assert_eq!(
        match_session(&items, "20261107").unwrap(),
        PathBuf::from("20261107-bbbb2222.jsonl")
    );
    assert!(
        match_session(&items, "2026")
            .unwrap_err()
            .contains("matches 2 sessions")
    );
    assert!(match_session(&items, "zzz").is_err());
}

#[tokio::test]
async fn enter_submits_the_selected_permission_argument() {
    let (_dir, mut app) = test_app().await;
    let down = key(KeyCode::Down);
    let enter = key(KeyCode::Enter);
    for accept_with_tab in [false, true] {
        app.input.set_text("/permission ");
        for _ in 0..3 {
            app.handle_key(down).await;
        }
        if accept_with_tab {
            app.handle_key(key(KeyCode::Tab)).await;
            assert_eq!(app.input.text(), "/permission skip-ask ");
        }
        app.handle_key(enter).await;
        assert!(app.input.is_empty());
        assert!(app.overlay.modal.is_none(), "do not open the mode picker");
        assert_eq!(
            app.overlay.pending_mode_confirm,
            Some(crate::policy::PermissionMode::SkipAsk)
        );
        assert_eq!(
            app.core().unwrap().permissions.mode(),
            crate::policy::PermissionMode::Ask,
            "submitting the command must not bypass mode confirmation"
        );
        app.handle_key(key(KeyCode::Esc)).await;
    }

    app.input.set_text("/permissions ");
    app.handle_key(enter).await;
    assert!(matches!(app.overlay.modal, Some(ModalData::Picker(_))));
}

#[tokio::test]
async fn tab_completes_commands_arguments_and_paths() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(cwd.join("src/ui")).unwrap();
    std::fs::write(cwd.join("src/ui/input.rs"), "").unwrap();
    std::fs::write(cwd.join("src/main.rs"), "").unwrap();
    let paths = crate::paths::Paths {
        config_dir: dir.path().join("config"),
        data_dir: dir.path().join("data"),
        cwd: cwd.clone(),
        project_id: "test".into(),
        sessions_dir_override: None,
        home_dir: None,
    };
    let base = model_endpoint(&["m"]).await;
    let mut config = Config::builtin();
    config.model.endpoint = base;
    config.model.model = "m".into();
    let runtime = app::create_runtime(config, paths.clone(), RuntimeOptions::default())
        .await
        .unwrap();
    let options = ui_options;
    let mut app = App::new(runtime, options()).unwrap();
    app.completion.completion_sources.files = Arc::new(complete::index_files(&cwd));
    let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
    let back_tab = KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT);

    // A unique command completes with a separating space.
    app.input.set_text("/them");
    app.handle_key(tab).await;
    assert_eq!(app.input.text(), "/theme ");

    // Arguments complete from the theme list.
    app.input.set_text("/theme gru");
    app.handle_key(tab).await;
    assert_eq!(app.input.text(), "/theme gruvbox-dark ");
    // No match inside a command: Tab inserts nothing.
    app.input.set_text("/theme zzz");
    app.handle_key(tab).await;
    assert_eq!(app.input.text(), "/theme zzz");

    // Ambiguous commands: Shift+Tab moves the selection back, Tab accepts.
    app.input.set_text("/tr");
    app.handle_key(back_tab).await;
    app.handle_key(tab).await;
    assert_eq!(app.input.text(), "/trust ");

    // Enter on a partial argument runs the highlighted completion.
    app.input.set_text("/theme high");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await;
    assert_eq!(app.theme.name, "high-contrast");

    // Paths: the first Tab extends to the shared prefix, the popup lists
    // the rest, and a unique file is accepted. Mentions are live from the
    // cached index, so the popup is already there while typing.
    app.input.set_text("explain @sr");
    let live = app.current_completion().expect("live mention popup");
    assert_eq!(live.kind, complete::Kind::Path);
    assert!(live.candidates.iter().any(|item| item.value == "src/"));
    app.handle_key(tab).await;
    assert_eq!(app.input.text(), "explain @src/");
    let completion = app.current_completion().expect("path popup");
    assert!(
        completion
            .candidates
            .iter()
            .any(|item| item.value == "src/ui/")
    );
    app.input.set_text("explain @src/main");
    app.handle_key(tab).await;
    assert_eq!(app.input.text(), "explain @src/main.rs ");

    // A trailing space ends the mention, and Esc dismisses the live popup
    // without clearing the prompt.
    app.input.set_text("explain @src/");
    assert!(app.current_completion().is_some());
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await;
    assert!(app.current_completion().is_none());
    assert_eq!(app.input.text(), "explain @src/");
    app.input.set_text("explain @src/ ");
    assert!(app.current_completion().is_none());

    // Plain prose: Tab falls through to the textarea.
    app.input.set_text("hello");
    app.handle_key(tab).await;
    assert!(app.input.text().starts_with("hello"));

    // Prompt history survives a restart for the same project.
    app.input.set_text("remember me");
    app.input.submit(true).unwrap();
    drop(app);
    let runtime = app::create_runtime(
        {
            let mut config = Config::builtin();
            config.model.endpoint = model_endpoint(&["m"]).await;
            config.model.model = "m".into();
            config
        },
        paths,
        RuntimeOptions::default(),
    )
    .await
    .unwrap();
    let mut app = App::new(runtime, options()).unwrap();
    assert!(app.input.history_prev());
    assert_eq!(app.input.text(), "remember me");
}

pub(super) async fn test_app() -> (tempfile::TempDir, App) {
    let dir = tempfile::tempdir().unwrap();
    let paths = project_paths(dir.path());
    let mut config = Config::builtin();
    config.model.endpoint = model_endpoint(&["m"]).await;
    config.model.model = "m".into();
    let runtime = runtime_no_session(config, paths).await;
    let app = App::new(runtime, ui_options()).unwrap();
    (dir, app)
}

/// A terminal emulator fed exactly the bytes the TUI writes, compared
/// with the frame ratatui believes it drew. Any disagreement is a stale
/// or misplaced character on a real screen.
struct EmulatedScreen {
    terminal: Terminal<SizedBackend>,
    output: SharedOutput,
    parser: vt100::Parser,
}

/// The real crossterm backend writing into `SharedOutput`, with a size
/// set by the test instead of read from a tty. Querying the cursor fails
/// the test: real terminals may never answer, so the TUI must not ask.
struct SizedBackend {
    inner: CrosstermBackend<SharedOutput>,
    size: ratatui::layout::Size,
}

impl std::io::Write for SizedBackend {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        std::io::Write::write(&mut self.inner, bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        std::io::Write::flush(&mut self.inner)
    }
}

impl ratatui::backend::Backend for SizedBackend {
    type Error = std::io::Error;
    fn draw<'a, I>(&mut self, content: I) -> std::io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
    {
        self.inner.draw(content)
    }
    fn hide_cursor(&mut self) -> std::io::Result<()> {
        self.inner.hide_cursor()
    }
    fn show_cursor(&mut self) -> std::io::Result<()> {
        self.inner.show_cursor()
    }
    fn get_cursor_position(&mut self) -> std::io::Result<ratatui::layout::Position> {
        panic!("the TUI queried the cursor position; a silent terminal would stall here")
    }
    fn set_cursor_position<P: Into<ratatui::layout::Position>>(
        &mut self,
        position: P,
    ) -> std::io::Result<()> {
        self.inner.set_cursor_position(position)
    }
    fn clear(&mut self) -> std::io::Result<()> {
        self.inner.clear()
    }
    fn clear_region(&mut self, clear_type: ratatui::backend::ClearType) -> std::io::Result<()> {
        self.inner.clear_region(clear_type)
    }
    fn size(&self) -> std::io::Result<ratatui::layout::Size> {
        Ok(self.size)
    }
    fn window_size(&mut self) -> std::io::Result<ratatui::backend::WindowSize> {
        Ok(ratatui::backend::WindowSize {
            columns_rows: self.size,
            pixels: ratatui::layout::Size::default(),
        })
    }
    fn flush(&mut self) -> std::io::Result<()> {
        ratatui::backend::Backend::flush(&mut self.inner)
    }
}

/// Bytes written to the "terminal", readable by the test.
#[derive(Clone, Default)]
struct SharedOutput(std::rc::Rc<RefCell<Vec<u8>>>);

impl std::io::Write for SharedOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl EmulatedScreen {
    fn new(width: u16, height: u16) -> Self {
        let output = SharedOutput::default();
        let terminal = Terminal::new(SizedBackend {
            inner: CrosstermBackend::new(output.clone()),
            size: ratatui::layout::Size::new(width, height),
        })
        .unwrap();
        let parser = vt100::Parser::new(
            std::num::NonZeroU16::new(height).unwrap(),
            std::num::NonZeroU16::new(width).unwrap(),
            0,
        );
        EmulatedScreen {
            terminal,
            output,
            parser,
        }
    }

    /// The window changes size; the TUI notices on its next frame.
    fn resize(&mut self, width: u16, height: u16) {
        self.terminal.backend_mut().size = ratatui::layout::Size::new(width, height);
        self.parser.screen_mut().set_size(
            std::num::NonZeroU16::new(height).unwrap(),
            std::num::NonZeroU16::new(width).unwrap(),
        );
    }

    /// Draw one frame and check the emulated screen against it.
    fn frame(&mut self, app: &mut App, step: &str) {
        if let Err(error) = app.draw(&mut self.terminal) {
            panic!("{step}: draw failed: {error:#}");
        }
        let bytes = std::mem::take(&mut *self.output.0.borrow_mut());
        self.parser.process(&bytes);
        let frame = app.last_frame.as_ref().expect("a drawn frame");
        let area = frame.area;
        for y in 0..area.height {
            let mut expected = String::new();
            let mut emulated = String::new();
            let mut skip = 0;
            for x in 0..area.width {
                let cell = &frame[(x, y)];
                let symbol = cell.symbol();
                // Everything painted must be free of text the terminal
                // could measure differently.
                assert!(
                    !crate::sanitize::needs_cleaning(symbol),
                    "{step}: unsafe text {symbol:?} painted at ({x}, {y})"
                );
                if skip > 0 {
                    skip -= 1;
                } else {
                    expected.push_str(symbol);
                    skip = unicode_width::UnicodeWidthStr::width(symbol).saturating_sub(1);
                }
                let cell = self.parser.screen().cell(y, x).expect("cell");
                if !cell.is_wide_continuation() {
                    let contents = cell.contents();
                    emulated.push_str(if contents.is_empty() { " " } else { contents });
                }
            }
            assert_eq!(
                emulated.trim_end(),
                expected.trim_end(),
                "{step}: row {y} differs from what ratatui drew"
            );
        }
    }
}

/// Text models and tools really produce, chosen to break width
/// assumptions: escapes, tabs, carriage returns, emoji sequences, CJK,
/// combining marks, bidi controls, and Markdown that reflows.
const HOSTILE: &[&str] = &[
    "plain words and more words ",
    "\u{26a0}\u{fe0f} warning ",
    "\u{1f468}\u{200d}\u{1f4bb} dev ",
    "\u{1f44d}\u{1f3fd} ",
    "\u{1f1e7}\u{1f1f7} flag ",
    "\t tabbed\t",
    "\u{1b}[1;31mred\u{1b}[0m ",
    "\u{1b}]8;;https://example.com\u{7}link\u{1b}]8;;\u{7} ",
    "progress 10%\rprogress 90%",
    "日本語のテキスト ",
    "e\u{301}cole ",
    "\u{200b}zero\u{feff}width ",
    "\u{202e}reversed\u{202c} ",
    "\n",
    "\n\n",
    "\n\n## Heading ✅\n\n",
    "\n\n```rust\nfn main() {\n\tlet x = \"日本\";\n}\n```\n\n",
    "\n- item one\n- item two\n",
    "\n| a | b |\n|---|---|\n| 日本 | \u{26a0}\u{fe0f} |\n",
    "averyveryveryveryveryveryveryveryveryveryveryveryveryveryveryverylongword ",
    "\r\n",
];

#[tokio::test]
async fn screen_never_drifts_from_what_ratatui_drew() {
    let (_dir, mut app) = test_app().await;
    let mut screen = EmulatedScreen::new(72, 24);
    screen.frame(&mut app, "first frame");
    // A tiny deterministic generator: reproducible without a dependency.
    let mut seed: u64 = 0x5eed_1234_abcd_0001;
    let mut next = move |bound: usize| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((seed >> 33) as usize) % bound
    };
    app.transcript
        .begin_turn("check the hostile text \u{26a0}\u{fe0f}\t\u{1b}[1mnow\u{1b}[0m");
    let mut tools = 0;
    for step in 0..600 {
        let piece = HOSTILE[next(HOSTILE.len())];
        let label = format!("step {step} after {piece:?}");
        match next(20) {
            0 => {
                tools += 1;
                let id = format!("t{tools}");
                app.transcript.tool_started(&id, "bash", piece);
                screen.frame(&mut app, &label);
                let preview: String = (0..4).map(|_| HOSTILE[next(HOSTILE.len())]).collect();
                app.transcript
                    .tool_finished(&id, "bash", next(2) == 0, 1200, &preview, None);
            }
            1 => app.set_notice(piece, Role::Warning),
            2 => app.handle_event(Event::Paste(piece.to_string())).await,
            3 => {
                app.handle_event(Event::Key(KeyEvent::new(
                    KeyCode::Char('l'),
                    KeyModifiers::CONTROL,
                )))
                .await
            }
            4 => {
                let (width, height) = [(72, 24), (40, 12), (100, 30), (61, 17)][next(4)];
                screen.resize(width, height);
                app.handle_event(Event::Resize(width, height)).await;
            }
            5 => app.transcript.scroll_up(1 + next(10)),
            6 => app.transcript.scroll_down(1 + next(10)),
            7 if next(4) == 0 => {
                app.transcript.finish_turn();
                app.transcript.begin_turn(piece);
            }
            _ => app.transcript.text_delta(piece),
        }
        screen.frame(&mut app, &label);
    }
}

#[tokio::test]
async fn hunk_review_modal_accepts_rejects_edits_and_submits() {
    use crate::tools::hunk::{HunkChoice, HunkDecision, HunkView};

    fn hunk(file: &str, line: usize) -> HunkView {
        HunkView {
            file: file.into(),
            start_line: line,
            end_line: line,
            added: 1,
            removed: 1,
            rationale: format!("change line {line}"),
            text: format!("new {line}\n"),
        }
    }

    let (_dir, mut app) = test_app().await;
    app.handle_agent_event(AgentEvent::HunkReview {
        id: 9,
        hunks: vec![hunk("a.rs", 1), hunk("b.rs", 2)],
    });
    assert!(matches!(&app.overlay.modal, Some(ModalData::HunkReview(_))));

    // Reject the first hunk, then edit the second.
    app.handle_modal_key(key(KeyCode::Char('r'))).await;
    app.handle_modal_key(key(KeyCode::Down)).await;
    app.handle_modal_key(key(KeyCode::Char('e'))).await;
    assert!(app.overlay.hunk_edit.is_some(), "e opens the prompt editor");
    assert_eq!(app.input.text(), "new 2\n");
    app.input.set_text("edited\n");
    app.handle_key(key(KeyCode::Enter)).await;
    match &app.overlay.modal {
        Some(ModalData::HunkReview(view)) => {
            assert_eq!(view.choices[0], HunkChoice::Reject);
            assert_eq!(view.choices[1], HunkChoice::Edit("edited\n".into()));
        }
        other => panic!("expected the review modal, got {other:?}"),
    }

    app.handle_modal_key(key(KeyCode::Enter)).await;
    assert!(app.overlay.modal.is_none());
    let decision = app.reviewer.submitted().expect("a submitted decision");
    assert_eq!(decision.choices[0], HunkChoice::Reject);
    assert_eq!(decision.choices[1], HunkChoice::Edit("edited\n".into()));

    // Esc is reject-all: nothing lands and the model is told.
    app.handle_agent_event(AgentEvent::HunkReview {
        id: 10,
        hunks: vec![hunk("a.rs", 1), hunk("b.rs", 2)],
    });
    app.handle_modal_key(key(KeyCode::Esc)).await;
    assert!(app.overlay.modal.is_none());
    let decision = app.reviewer.submitted().expect("a submitted decision");
    assert_eq!(decision, HunkDecision::reject_all(2));
}

#[tokio::test]
async fn rewind_restores_files_moves_the_leaf_and_keeps_the_old_branch() {
    let (_dir, mut app) = test_app().await;
    let cwd = app.cwd_path();
    let session = app.runtime.as_ref().unwrap().session.clone();
    std::fs::write(cwd.join("a.txt"), "changed\n").unwrap();
    let (old_leaf, first_turn, first_user) = {
        let mut session = session.lock().unwrap();
        let first = session
            .append(EntryKind::User(UserData {
                attachments: Vec::new(),
                content: "first turn".into(),
            }))
            .unwrap();
        let assistant = session
            .append(EntryKind::Assistant(crate::session::AssistantData {
                content: Some("ok".into()),
                ..Default::default()
            }))
            .unwrap();
        let snapshot = session.artifacts.write("original\n").unwrap();
        let hash = crate::tools::undo::content_hash(b"changed\n");
        let leaf = session
            .append(EntryKind::Custom(
                crate::session::CustomData::new("fs-change")
                    .with("path", "a.txt")
                    .with("snapshot", snapshot.id)
                    .with("after_sha256", hash),
            ))
            .unwrap();
        (leaf.id, assistant.id, first.id)
    };
    assert_eq!(
        session_of(&app).active_leaf_id().as_deref(),
        Some(old_leaf.as_str())
    );

    app.command_rewind("1");

    assert_eq!(
        std::fs::read_to_string(cwd.join("a.txt")).unwrap(),
        "original\n"
    );
    let session = session.lock().unwrap();
    assert!(
        session.latest_custom_on_path("rewind").is_some(),
        "the rewind marker is on the new branch"
    );
    let ids: Vec<String> = session
        .context_path()
        .iter()
        .map(|entry| entry.id.clone())
        .collect();
    assert!(
        !ids.contains(&old_leaf),
        "the abandoned turn is out of context: {ids:?}"
    );
    assert!(session.tree.get(&first_turn).is_some());
    assert!(session.tree.get(&first_user).is_some());
    let rows = crate::ui::tree::TreeView::new(&session).rows;
    assert!(
        rows.iter().any(|row| row.preview == "first turn"),
        "{rows:?}"
    );
}

#[tokio::test]
async fn list_commands_open_pickers_and_pick_without_typing() {
    let (_dir, mut app) = test_app().await;
    let enter = key(KeyCode::Enter);

    // /theme previews as the highlight moves; Esc restores.
    let original = app.theme.name.clone();
    app.input.set_text("/theme");
    app.handle_key(enter).await;
    assert!(matches!(&app.overlay.modal, Some(ModalData::Picker(v)) if v.command == "theme"));
    app.handle_modal_key(key(KeyCode::Down)).await;
    assert_ne!(app.theme.name, original, "moving previews the theme");
    app.handle_modal_key(key(KeyCode::Esc)).await;
    assert!(app.overlay.modal.is_none());
    assert_eq!(app.theme.name, original, "Esc restores the theme");

    // Filtering and Enter applies the pick.
    app.command_theme("");
    for ch in "gruvbox-d".chars() {
        app.handle_modal_key(key(KeyCode::Char(ch))).await;
    }
    app.handle_modal_key(enter).await;
    assert!(app.overlay.modal.is_none());
    assert_eq!(app.theme.name, "gruvbox-dark");

    // /profile lists profiles with the current one preselected.
    app.command_profile("").await;
    match &app.overlay.modal {
        Some(ModalData::Picker(view)) => {
            assert!(view.items.len() > 1);
            assert_eq!(
                view.selected_label().as_deref(),
                Some(app.config.profile_name())
            );
            let labels: Vec<&str> = view.items.iter().map(|item| item.label.as_str()).collect();
            for name in ["strict", "shell"] {
                assert!(
                    labels.contains(&name),
                    "the weak-model profile {name} must be pickable: {labels:?}"
                );
            }
        }
        _ => panic!("expected the profile picker"),
    }
    app.overlay.modal = None;

    // /sec: summary runs directly; scope add fills the prompt.
    app.command_sec("");
    for ch in "scope add".chars() {
        app.handle_modal_key(key(KeyCode::Char(ch))).await;
    }
    app.handle_modal_key(enter).await;
    assert!(app.overlay.modal.is_none());
    assert_eq!(app.input.text(), "/sec scope add ");
    app.input.set_text("");

    // /skill lists the skills the profile's packs advertise.
    let mut full = app.config.clone();
    full.profile_name = "full".into();
    app.rebuild_core_with(full).await.unwrap();
    app.command_skill("");
    match &app.overlay.modal {
        Some(ModalData::Picker(view)) => {
            assert!(!view.items.is_empty());
            assert!(view.items.iter().all(|item| item.action
                == PickAction::Run(format!("/skill {}", item.label))
                && !item.description.is_empty()));
        }
        _ => panic!("expected the skill picker"),
    }
    app.overlay.modal = None;

    // /help <command> explains one command.
    app.command_help("theme");
    app.transcript.prepare(120, &app.theme, false);
    let notes = format!("{:?}", app.transcript.lines());
    assert!(notes.contains("live preview"), "{notes}");

    // Esc abandons a half-typed command.
    app.input.set_text("/the");
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.input.is_empty());

    // Idle ticks do not ask for frames; a running switch animates.
    app.notice = None;
    app.transcript.prepare(80, &app.theme, false);
    assert!(!app.tick_timers(false));
}

#[tokio::test]
async fn new_and_resume_switch_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let paths = project_paths(dir.path());
    let base = model_endpoint(&["m"]).await;
    let mut config = Config::builtin();
    config.model.endpoint = base;
    config.model.model = "m".into();
    let runtime = app::create_runtime(config, paths, RuntimeOptions::default())
        .await
        .unwrap();
    let mut app = App::new(runtime, ui_options()).unwrap();
    let session_path = |app: &App| session_of(app).path.clone().unwrap();
    let first = session_path(&app);

    // /new on an untouched session does not litter another file, whatever
    // startup recorded about the server and the run.
    for kind in ["tool-probe", "context-window", "sandbox"] {
        session_of(&app)
            .append(EntryKind::Custom(crate::session::CustomData::new(kind)))
            .unwrap();
    }
    session_of(&app)
        .append(EntryKind::Custom(
            crate::session::CustomData::new("permission-mode")
                .with("mode", "yolo")
                .with("source", "--yolo"),
        ))
        .unwrap();
    app.run_command("/new").await;
    app.settle().await;
    assert_eq!(session_path(&app), first);

    // State the user set up counts as use even before the first message,
    // including a permission mode changed with /permissions or /plan.
    session_of(&app)
        .append(EntryKind::Custom(
            crate::session::CustomData::new("permission-mode")
                .with("mode", "yolo")
                .with("source", "/permissions"),
        ))
        .unwrap();
    assert!(!session_of(&app).is_untouched());

    session_of(&app)
        .append(EntryKind::User(UserData {
            attachments: Vec::new(),
            content: "first session message".into(),
        }))
        .unwrap();
    app.run_command("/new").await;
    app.settle().await;
    let second = session_path(&app);
    assert_ne!(second, first);

    // /resume lists only the other sessions; /resume last reopens the first.
    app.run_command("/resume").await;
    app.settle().await;
    match &app.overlay.modal {
        Some(ModalData::Sessions(view)) => {
            assert_eq!(view.items.len(), 1);
            assert_eq!(view.items[0].path, first);
            assert_eq!(view.items[0].preview, "first session message");
        }
        _ => panic!("expected the sessions picker"),
    }
    app.overlay.modal = None;
    app.run_command("/resume last").await;
    app.settle().await;
    assert_eq!(session_path(&app), first);
}

#[tokio::test]
async fn cold_model_picker_filters_while_joining_the_startup_probe() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::builtin();
    config.model.endpoint = model_endpoint(&["alpha", "beta"]).await;
    config.model.model = "beta".into();
    let mut runtime = runtime_no_session(config, project_paths(dir.path())).await;
    runtime.startup_models = None;
    let mut app = App::new(runtime, ui_options()).unwrap();
    let startup = app.completion.models_scan;
    app.command_model("").await;
    assert!(matches!(&app.overlay.modal, Some(ModalData::Picker(p)) if p.items.is_empty()));
    app.handle_modal_key(key(KeyCode::Char('l'))).await;
    assert_eq!(app.completion.models_scan, startup);
    while app.completion.models_pending {
        let event = app.jobs.bg_rx.as_mut().unwrap().recv().await.unwrap();
        app.handle_bg(event).await;
    }
    let Some(ModalData::Picker(p)) = &app.overlay.modal else {
        panic!("expected model choices");
    };
    assert_eq!(p.filter, "l");
    assert_eq!(p.selected_label().as_deref(), Some("alpha"));
}

#[tokio::test]
async fn model_picker_and_selection_acknowledge_before_rediscovering_skills() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::builtin();
    config.model.endpoint = model_endpoint(&["alpha", "beta"]).await;
    config.model.model = "alpha".into();
    config.model.api_key = "fixture-model-key".into();
    let runtime = runtime_no_session(config, project_paths(dir.path())).await;
    let mut app = App::new(runtime, ui_options()).unwrap();
    app.install_models(vec!["alpha".into(), "beta".into()]);
    let paths = app.core().unwrap().paths.clone();
    let session = app.core().unwrap().session.clone();
    let endpoint = app.config.model.endpoint.clone();
    let saved = std::fs::read(paths.config_file()).ok();
    std::fs::create_dir_all(paths.skills_dir()).unwrap();
    std::fs::write(
        paths.skills_dir().join("model-switch-fixture.md"),
        "---\nname: model-switch-fixture\ndescription: added after startup\n---\nBody\n",
    )
    .unwrap();
    let has_skill = |app: &App| {
        app.completion
            .completion_sources
            .skills
            .iter()
            .any(|(name, _)| name == "model-switch-fixture")
    };
    assert!(!has_skill(&app));

    app.input.set_text("/model");
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(matches!(&app.overlay.modal, Some(ModalData::Picker(_))));
    assert!(
        !has_skill(&app),
        "opening the model picker rediscovered unrelated skills"
    );
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.overlay.modal.is_none() && app.jobs.switching.is_none());
    assert_eq!(app.header.model, "alpha");

    app.input.set_text("/model");
    app.handle_key(key(KeyCode::Enter)).await;
    for ch in "beta".chars() {
        app.handle_key(key(KeyCode::Char(ch))).await;
    }
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.overlay.modal.is_none());
    assert!(app.jobs.switching.is_some());
    assert!(app.activity().is_some_and(|a| a.label.contains("beta")));
    assert_eq!(
        app.header.model, "alpha",
        "candidate may not be advertised before commit"
    );
    assert!(
        !has_skill(&app),
        "selection ran a synchronous duplicate discovery"
    );
    // The existing switch gate still rejects a competing selection until
    // this accepted candidate settles; it never sends the draft early.
    app.run_command("/model alpha").await;
    assert!(matches!(&app.jobs.switching, Some(Switch::Model(name)) if name == "beta"));
    assert_eq!(app.header.model, "alpha");
    app.input.set_text("pending draft");
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(!app.turn.turn_active);
    assert_eq!(app.input.text(), "pending draft");

    app.settle().await;
    assert_eq!(app.header.model, "beta");
    assert!(
        has_skill(&app),
        "completed switch must install candidate's skill completions"
    );
    assert!(Arc::ptr_eq(&app.core().unwrap().session, &session));
    assert_eq!(app.config.model.endpoint, endpoint);
    assert_eq!(app.config.model.api_key, "fixture-model-key");
    assert_eq!(std::fs::read(paths.config_file()).ok(), saved);
    assert_eq!(app.input.text(), "pending draft");

    // A candidate prepared for this session can't install after its durable
    // active path moved. It leaves the model, completions and draft intact.
    let current = app.core().unwrap().clone();
    let mut stale_config = app.config.clone();
    stale_config.model.model = "alpha".into();
    let stale = app::prepare_rebuild(&current, stale_config).await.unwrap();
    session
        .lock()
        .unwrap()
        .append(EntryKind::User(UserData {
            content: "session changed during preparation".into(),
            attachments: Vec::new(),
        }))
        .unwrap();
    app.handle_bg(BgEvent::Rebuilt {
        switch: Switch::Model("alpha".into()),
        result: Ok(stale),
    })
    .await;
    assert!(Arc::ptr_eq(app.core().unwrap(), &current));
    assert_eq!(app.header.model, "beta");
    assert!(has_skill(&app));
    assert_eq!(app.input.text(), "pending draft");
    assert_eq!(std::fs::read(paths.config_file()).ok(), saved);
}

#[tokio::test]
async fn model_commit_uses_the_prepared_prompt_skill_snapshot_not_a_second_scan() {
    let (_dir, mut app) = test_app().await;
    let old = app.core().unwrap().clone();
    let skills = old.paths.skills_dir();
    std::fs::create_dir_all(&skills).unwrap();
    let path = skills.join("candidate-snapshot.md");
    std::fs::write(
        &path,
        "---\nname: candidate-snapshot\ndescription: Model-visible snapshot\n---\nBody\n",
    )
    .unwrap();
    let prepared = app::prepare_rebuild(&old, app.config.clone())
        .await
        .unwrap();
    assert!(prepared.skills().get("candidate-snapshot").is_some());
    // A disk edit after prepare may not make the completion disagree with
    // the already prepared prompt; the next explicit refresh can see it.
    std::fs::write(
        &path,
        "---\nname: later-disk-edit\ndescription: Changed after prepare\n---\nBody\n",
    )
    .unwrap();
    app.jobs.switching = Some(Switch::Model("m".into()));
    app.handle_bg(BgEvent::Rebuilt {
        switch: Switch::Model("m".into()),
        result: Ok(prepared),
    })
    .await;
    assert!(
        app.core()
            .unwrap()
            .system_prompt
            .contains("candidate-snapshot")
    );
    let choices = &app.completion.completion_sources.skills;
    assert!(choices.iter().any(|(name, _)| name == "candidate-snapshot"));
    assert!(
        !choices.iter().any(|(name, _)| name == "later-disk-edit"),
        "commit redundantly rediscovered skills instead of using the candidate's index"
    );
    // Other commands still refresh completions when appropriate.
    app.run_command("/theme light").await;
    assert!(
        app.completion
            .completion_sources
            .skills
            .iter()
            .any(|(name, _)| name == "later-disk-edit")
    );
}

#[tokio::test]
async fn fresh_runtime_supersedes_pending_model_scan_without_startup_listing() {
    let (_dir, mut app) = test_app().await;
    app.install_models(vec!["old-model".into()]);
    app.spawn_models_refresh();
    let old_scan = app.completion.models_scan;
    // A replacement runtime can lack a listing (e.g. a transient startup
    // failure). Its background scan must not join the previous runtime's.
    app.runtime.as_mut().unwrap().startup_models = None;
    app.warm_models();
    assert!(app.completion.models_pending);
    assert_ne!(app.completion.models_scan, old_scan);
    assert!(app.completion.completion_sources.models.is_empty());
    app.handle_bg(BgEvent::Models {
        endpoint: app.config.model.endpoint.clone(),
        scan: old_scan,
        result: Ok(vec!["stale-model".into()]),
    })
    .await;
    assert!(app.completion.models_pending);
    assert!(app.completion.completion_sources.models.is_empty());
}

#[tokio::test]
async fn cold_model_picker_reports_failures_only_while_open() {
    let (_dir, mut app) = test_app().await;
    app.install_models(Vec::new());
    for (dismiss, result, message) in [
        (true, Err("dismissed probe".to_string()), "dismissed probe"),
        (false, Ok(Vec::new()), "the endpoint reports none"),
        (
            false,
            Err("offline".to_string()),
            "cannot list models: offline",
        ),
    ] {
        app.command_model("").await;
        if dismiss {
            app.handle_modal_key(key(KeyCode::Esc)).await;
        }
        app.handle_bg(BgEvent::Models {
            endpoint: app.config.model.endpoint.clone(),
            scan: app.completion.models_scan,
            result,
        })
        .await;
        assert!(app.overlay.modal.is_none());
        assert_eq!(app.transcript_text().contains(message), !dismiss);
    }
}

#[tokio::test]
async fn bare_login_enter_keeps_completion_sources_and_mutating_command_refreshes_them() {
    let (_dir, mut app) = test_app().await;
    let paths = app.core().unwrap().paths.clone();
    let before = std::fs::read(paths.config_file()).ok();
    std::fs::create_dir_all(paths.skills_dir()).unwrap();
    std::fs::write(
        paths.skills_dir().join("login-refresh-fixture.md"),
        "---\nname: login-refresh-fixture\ndescription: added after startup\n---\nBody\n",
    )
    .unwrap();
    assert!(
        !app.completion
            .completion_sources
            .skills
            .iter()
            .any(|(name, _)| name == "login-refresh-fixture")
    );

    // Submit exactly as the shared Classic/Tern keyboard handler does.
    app.input.set_text("/approve");
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(
        app.notice
            .as_ref()
            .unwrap()
            .0
            .contains("unknown command /approve")
    );
    assert!(
        !app.completion
            .completion_sources
            .skills
            .iter()
            .any(|(name, _)| name == "login-refresh-fixture")
    );

    app.input.set_text("/login");
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.transcript_text().contains("status: logged in"));
    assert!(app.input.is_empty());
    assert!(app.jobs.switching.is_none());
    assert_eq!(std::fs::read(paths.config_file()).ok(), before);
    assert!(
        !app.completion
            .completion_sources
            .skills
            .iter()
            .any(|(name, _)| name == "login-refresh-fixture"),
        "read-only login unexpectedly rediscovered filesystem completions"
    );

    app.handle_key(key(KeyCode::Char('x'))).await;
    assert_eq!(app.input.text(), "x");
    app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .await;
    assert!(app.input.is_empty() && !app.quit);
    app.input.set_text("/theme light");
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.theme.name, "light");
    assert!(
        app.completion
            .completion_sources
            .skills
            .iter()
            .any(|(name, _)| name == "login-refresh-fixture"),
        "mutating command did not refresh the newly available skill"
    );
}

async fn held_settings_endpoint() -> (
    String,
    Arc<std::sync::atomic::AtomicBool>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let hold = Arc::new(AtomicBool::new(false));
    let release = Arc::new(tokio::sync::Notify::new());
    let requested = Arc::new(tokio::sync::Notify::new());
    let observed = requested.clone();
    let lock = hold.clone();
    let wake = release.clone();
    let router = axum::Router::new().fallback(move || {
        let lock = lock.clone();
        let wake = wake.clone();
        let observed = observed.clone();
        async move {
            if lock.load(Ordering::SeqCst) {
                observed.notify_one();
                wake.notified().await;
            }
            axum::Json(
                serde_json::json!({"object":"list", "data":[{"id":"m","max_model_len":32768}]}),
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (endpoint, hold, release, requested)
}

#[tokio::test]
async fn explicit_login_key_does_not_wait_for_held_provider() {
    use std::sync::atomic::Ordering;
    let (_dir, mut app) = test_app().await;
    let (endpoint, hold, release, requested) = held_settings_endpoint().await;
    let old = app.core().unwrap().clone();
    hold.store(true, Ordering::SeqCst);
    app.input
        .set_text(&format!("/login {endpoint} m fixture-login-secret"));
    tokio::time::timeout(
        Duration::from_millis(300),
        app.handle_key(key(KeyCode::Enter)),
    )
    .await
    .expect("login key processing awaited the held provider");
    assert!(app.jobs.switching.is_some());
    tokio::time::timeout(Duration::from_secs(2), requested.notified())
        .await
        .unwrap();
    assert!(Arc::ptr_eq(app.core().unwrap(), &old));
    assert!(!Config::file_sets_key(
        &old.paths.config_file(),
        "model.endpoint"
    ));
    app.input.set_text("unsent draft");
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.input.text(), "unsent draft");
    hold.store(false, Ordering::SeqCst);
    release.notify_waiters();
    tokio::time::timeout(Duration::from_secs(5), app.settle())
        .await
        .unwrap();
    assert_eq!(app.config.model.endpoint, endpoint);
    assert_eq!(app.config.model.api_key, "fixture-login-secret");
    assert_eq!(app.input.text(), "unsent draft");
    assert!(!app.transcript_text().contains("fixture-login-secret"));
    assert!(!format!("{:?}", app.input.history()).contains("fixture-login-secret"));
}

#[tokio::test]
async fn scalar_rebuild_key_does_not_wait_for_held_provider() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, hold, release, requested) = held_settings_endpoint().await;
    let mut config = Config::builtin();
    config.model.endpoint = endpoint;
    config.model.model = "m".into();
    let runtime = runtime_no_session(config, project_paths(dir.path())).await;
    let mut app = App::new(runtime, ui_options()).unwrap();
    let old = app.core().unwrap().clone();
    hold.store(true, Ordering::SeqCst);
    app.input.set_text("/settings budgets.idle_budget 13");
    tokio::time::timeout(
        Duration::from_millis(300),
        app.handle_key(key(KeyCode::Enter)),
    )
    .await
    .expect("setting key processing awaited the held provider");
    assert!(app.jobs.switching.is_some());
    tokio::time::timeout(Duration::from_secs(2), requested.notified())
        .await
        .unwrap();
    assert!(Arc::ptr_eq(app.core().unwrap(), &old));
    assert!(!Config::file_sets_key(
        &old.paths.config_file(),
        "budgets.idle_budget"
    ));
    app.input.set_text("unsent draft");
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.input.text(), "unsent draft");
    hold.store(false, Ordering::SeqCst);
    release.notify_waiters();
    tokio::time::timeout(Duration::from_secs(5), app.settle())
        .await
        .unwrap();
    assert_eq!(app.config.budgets.idle_budget, 13);
    assert_eq!(app.core().unwrap().config.budgets.idle_budget, 13);
    assert!(Config::file_sets_key(
        &old.paths.config_file(),
        "budgets.idle_budget"
    ));
    assert_eq!(app.input.text(), "unsent draft");
}

#[tokio::test]
async fn explicit_login_rejects_changed_saved_binding_during_probe() {
    use std::sync::atomic::Ordering;
    let (_dir, mut app) = test_app().await;
    let old = app.core().unwrap().clone();
    let path = old.paths.config_file();
    let (endpoint, hold, release, requested) = held_settings_endpoint().await;
    Config::save_key(
        &path,
        "model.endpoint",
        Some(old.config.model.endpoint.clone().into()),
        false,
    )
    .unwrap();
    Config::save_key(
        &path,
        "model.api_key",
        Some("old-fixture".to_owned().into()),
        true,
    )
    .unwrap();
    hold.store(true, Ordering::SeqCst);
    app.run_command(&format!("/login {endpoint} m new-fixture"))
        .await;
    tokio::time::timeout(Duration::from_secs(2), requested.notified())
        .await
        .unwrap();
    Config::save_key(
        &path,
        "model.api_key",
        Some("other-instance-key".to_owned().into()),
        true,
    )
    .unwrap();
    let edited = std::fs::read(&path).unwrap();
    hold.store(false, Ordering::SeqCst);
    release.notify_waiters();
    app.settle().await;
    assert!(Arc::ptr_eq(app.core().unwrap(), &old));
    assert_eq!(std::fs::read(&path).unwrap(), edited);
    let log = app.transcript_text();
    assert!(log.contains("Credential destination changed"), "{log}");
    assert!(!log.contains("new-fixture") && !log.contains("other-instance-key"));
}

#[tokio::test]
async fn explicit_login_save_failure_keeps_original_connection_and_cancel_invalidates_result() {
    use std::sync::atomic::Ordering;
    let (_dir, mut app) = test_app().await;
    let old = app.core().unwrap().clone();
    let path = old.paths.config_file();
    Config::save_key(&path, "ui.bell", Some(false.into()), false).unwrap();
    let before = std::fs::read(&path).unwrap();
    let (endpoint, hold, release, requested) = held_settings_endpoint().await;
    hold.store(true, Ordering::SeqCst);
    app.run_command(&format!("/login {endpoint} m fixture-key"))
        .await;
    tokio::time::timeout(Duration::from_secs(2), requested.notified())
        .await
        .unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.with_file_name("config.toml.edit.lock"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&lock).unwrap();
    hold.store(false, Ordering::SeqCst);
    release.notify_waiters();
    app.settle().await;
    assert!(Arc::ptr_eq(app.core().unwrap(), &old));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(app.transcript_text().contains("not applied, not saved"));
    fs2::FileExt::unlock(&lock).unwrap();

    hold.store(true, Ordering::SeqCst);
    app.run_command(&format!("/login {endpoint} m fixture-key"))
        .await;
    tokio::time::timeout(Duration::from_secs(2), requested.notified())
        .await
        .unwrap();
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.jobs.switching.is_none());
    hold.store(false, Ordering::SeqCst);
    release.notify_waiters();
    // The next valid setting change must not see the cancelled login land.
    app.run_command("/settings budgets.idle_budget 14").await;
    app.settle().await;
    assert_eq!(app.config.model.endpoint, old.config.model.endpoint);
    assert!(app.config.model.api_key.is_empty());
    assert_eq!(app.config.budgets.idle_budget, 14);
    assert!(!Config::file_sets_key(&path, "model.api_key"));
}

#[tokio::test]
async fn ordinary_setting_save_failure_reports_session_only_and_keeps_disk() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, hold, release, requested) = held_settings_endpoint().await;
    let mut config = Config::builtin();
    config.model.endpoint = endpoint;
    config.model.model = "m".into();
    let runtime = runtime_no_session(config, project_paths(dir.path())).await;
    let mut app = App::new(runtime, ui_options()).unwrap();
    let path = app.core().unwrap().paths.config_file();
    Config::save_key(&path, "budgets.idle_budget", Some(8.into()), false).unwrap();
    let before = std::fs::read(&path).unwrap();
    hold.store(true, Ordering::SeqCst);
    app.run_command("/settings budgets.idle_budget 13").await;
    tokio::time::timeout(Duration::from_secs(2), requested.notified())
        .await
        .unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.with_file_name("config.toml.edit.lock"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&lock).unwrap();
    hold.store(false, Ordering::SeqCst);
    release.notify_waiters();
    app.settle().await;
    assert_eq!(app.config.budgets.idle_budget, 13);
    assert_eq!(app.core().unwrap().config.budgets.idle_budget, 13);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(
        app.notice
            .as_ref()
            .unwrap()
            .0
            .contains("for this session; not saved")
    );
    fs2::FileExt::unlock(&lock).unwrap();
    app.run_command("/settings budgets.idle_budget 14").await;
    app.settle().await;
    assert_eq!(app.config.budgets.idle_budget, 14);
    let saved: toml::Value = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(saved["budgets"]["idle_budget"].as_integer(), Some(14));
}

#[tokio::test]
async fn explicit_login_rejects_server_reflected_key_as_model_id() {
    let (_dir, mut app) = test_app().await;
    let old = app.core().unwrap().clone();
    let endpoint = model_endpoint(&["fixture-reflected-key"]).await;
    app.run_command(&format!("/login {endpoint} m fixture-reflected-key"))
        .await;
    app.settle().await;
    assert!(Arc::ptr_eq(app.core().unwrap(), &old));
    assert!(!app.transcript_text().contains("fixture-reflected-key"));
    assert!(
        !app.notice
            .as_ref()
            .unwrap()
            .0
            .contains("fixture-reflected-key")
    );
    assert!(!Config::file_sets_key(
        &old.paths.config_file(),
        "model.api_key"
    ));
}

#[tokio::test]
async fn same_endpoint_login_supersedes_old_model_probe() {
    let (_dir, mut app) = test_app().await;
    let endpoint = app.config.model.endpoint.clone();
    app.spawn_models_refresh();
    let old_scan = app.completion.models_scan;
    app.command_login(&format!("{endpoint} m replacement-key"))
        .await;
    app.settle().await;
    assert_eq!(app.config.model.api_key, "replacement-key");
    app.command_model("").await;
    app.handle_bg(BgEvent::Models {
        endpoint,
        scan: old_scan,
        result: Ok(vec!["private-old-model".into()]),
    })
    .await;
    let Some(ModalData::Picker(p)) = &app.overlay.modal else {
        panic!("expected model choices");
    };
    assert_eq!(p.selected_label().as_deref(), Some("m"));
    assert!(app.completion.models_pending);
}

#[tokio::test]
async fn failed_login_keeps_startup_model_choices() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::builtin();
    config.model.endpoint = model_endpoint(&["alpha"]).await;
    config.model.model = "alpha".into();
    let mut runtime = runtime_no_session(config, project_paths(dir.path())).await;
    runtime.startup_models = Some(vec!["alpha".into()]);
    let mut app = App::new(runtime, ui_options()).unwrap();
    assert!(!app.completion.models_pending);
    let candidate = model_endpoint(&["beta"]).await;
    app.command_login(&format!("{candidate} missing")).await;
    app.settle().await;
    app.command_model("").await;
    let Some(ModalData::Picker(p)) = &app.overlay.modal else {
        panic!("expected cached model choices");
    };
    assert_eq!(p.selected_label().as_deref(), Some("alpha"));
}

#[tokio::test]
async fn login_configures_a_model_and_model_command_lists_choices() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config").join("config.toml");
    let paths = project_paths(dir.path());

    // Reserve a port and close it so the initial endpoint is unreachable.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let down = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);

    let mut config = Config::builtin();
    config.model.endpoint = down;
    config.model.model.clear();
    let runtime = runtime_no_session(config, paths).await;
    let mut app = App::new(runtime, ui_options()).unwrap();
    assert!(!app.header.logged_in);

    app.start_turn("hello".into());
    assert!(!app.turn.turn_active, "turns must be blocked before login");

    // /login validates the endpoint, selects the named model, and saves.
    let base = model_endpoint(&["alpha", "beta"]).await;
    app.command_login(&format!("{base} beta")).await;
    app.settle().await;
    assert!(app.header.logged_in);
    assert_eq!(app.header.model, "beta");
    assert_eq!(app.config.model.endpoint, base);

    // /model with no argument opens a picker over the endpoint's models,
    // with the current model preselected.
    app.command_model("").await;
    match &app.overlay.modal {
        Some(ModalData::Picker(view)) => {
            let labels: Vec<&str> = view.items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(labels, vec!["alpha", "beta"]);
            assert_eq!(view.selected_label().as_deref(), Some("beta"));
        }
        _ => panic!("expected the models picker"),
    }
    // Typing filters; Enter switches the session's model.
    for ch in "alp".chars() {
        app.handle_modal_key(key(KeyCode::Char(ch))).await;
    }
    app.handle_modal_key(key(KeyCode::Enter)).await;
    assert!(app.overlay.modal.is_none());
    app.settle().await;
    assert_eq!(app.header.model, "alpha");
    // The picker switch lasts for the session; the saved config keeps beta.
    let saved = std::fs::read_to_string(&config_path).unwrap();
    assert!(saved.contains("beta"), "config:\n{saved}");

    // `/model <name> <preset>` pins a sampler profile for the session.
    app.command_model("beta qwen-coding").await;
    app.settle().await;
    assert_eq!(app.header.model, "beta");
    assert_eq!(
        app.core().expect("core").model.model_profile.min_p,
        Some(0.0),
        "qwen-coding is applied to the switched session"
    );
    assert_eq!(
        app.config.model_profile_override.as_deref(),
        Some("qwen-coding")
    );

    // A login without a model auto-selects the endpoint's only model and
    // replaces the previous endpoint's selection.
    let single = model_endpoint(&["only-model"]).await;
    app.command_login(&single).await;
    app.settle().await;
    assert_eq!(app.header.model, "only-model");
    let saved = std::fs::read_to_string(&config_path).unwrap();
    let parsed: toml::Value = toml::from_str(&saved).unwrap();
    assert_eq!(parsed["model"]["endpoint"].as_str(), Some(single.as_str()));
    assert_eq!(parsed["model"]["model"].as_str(), Some("only-model"));
}

fn tool_names(app: &App) -> Vec<&'static str> {
    app.core()
        .unwrap()
        .surface
        .tools
        .iter()
        .map(|tool| tool.name())
        .collect()
}

#[tokio::test]
async fn plan_switch_keys_do_not_wait_for_held_provider() {
    use crate::policy::PermissionMode;
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let hold = Arc::new(AtomicBool::new(false));
    let release = Arc::new(tokio::sync::Notify::new());
    let lock = hold.clone();
    let wake = release.clone();
    let router = axum::Router::new().fallback(move || {
        let lock = lock.clone();
        let wake = wake.clone();
        async move {
            if lock.load(Ordering::SeqCst) {
                wake.notified().await;
            }
            axum::Json(
                serde_json::json!({"object":"list", "data":[{"id":"m","max_model_len":32768}]}),
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut config = Config::builtin();
    config.model.endpoint = endpoint;
    config.model.model = "m".into();
    let runtime = runtime_no_session(config, project_paths(dir.path())).await;
    let mut app = App::new(runtime, ui_options()).unwrap();

    for (command, old, new) in [
        ("/plan", PermissionMode::Ask, PermissionMode::Plan),
        ("/plan approve", PermissionMode::Plan, PermissionMode::Ask),
        ("/plan", PermissionMode::Ask, PermissionMode::Plan),
        (
            "/permissions deny-all",
            PermissionMode::Plan,
            PermissionMode::DenyAll,
        ),
    ] {
        hold.store(true, Ordering::SeqCst);
        app.input.set_text(command);
        tokio::time::timeout(
            Duration::from_millis(300),
            app.handle_key(key(KeyCode::Enter)),
        )
        .await
        .expect("key processing awaited the held provider");
        assert_eq!(app.core().unwrap().permissions.mode(), old);
        assert!(app.jobs.switching.is_some());
        assert!(!app.open_decision().await);
        // Even a stale direct y-confirm cannot change permissions during
        // preparation, and a native talk setup cannot open a device.
        app.overlay.pending_mode_confirm = Some(PermissionMode::Yolo);
        app.handle_key(key(KeyCode::Char('y'))).await;
        assert_eq!(app.core().unwrap().permissions.mode(), old);
        assert!(!app.talk_setup_available());
        app.command_talk_setup();
        assert!(app.overlay.modal.is_none());
        app.run_command("/talk").await;
        assert!(!app.talk.enabled);
        assert_eq!(
            tool_names(&app).contains(&"write"),
            old != PermissionMode::Plan
        );
        app.input.set_text("draft stays in prompt");
        app.handle_key(key(KeyCode::Enter)).await;
        assert_eq!(app.input.text(), "draft stays in prompt");
        assert!(!app.turn.turn_active);
        app.input.set_text("");
        hold.store(false, Ordering::SeqCst);
        release.notify_waiters();
        tokio::time::timeout(Duration::from_secs(5), app.settle())
            .await
            .unwrap();
        assert_eq!(app.core().unwrap().permissions.mode(), new);
        assert_eq!(
            tool_names(&app).contains(&"write"),
            new != PermissionMode::Plan
        );
    }
}

#[tokio::test]
async fn project_switch_status_rejection_and_errors_never_grant_trust() {
    let (_dir, mut app) = test_app().await;
    let current = app.core().unwrap().clone();
    let project = current.paths.project_dir();
    let workflows = project.join("workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    std::fs::write(
        workflows.join("mine.toml"),
        "name = 'mine'\nprompt = 'play.md'\n",
    )
    .unwrap();
    std::fs::write(workflows.join("play.md"), "project-only marker").unwrap();
    std::fs::write(project.join("config.toml"), "[").unwrap();
    let mode = current.permissions.mode();
    let leaf = session_of(&app).active_leaf_id();
    for command in ["/trust", "/trust maybe", "/workflow mine", "/trust confirm"] {
        app.run_command(command).await;
        if matches!(command, "/trust" | "/trust maybe") {
            assert!(app.jobs.switching.is_none());
        }
        app.settle().await;
        assert!(Arc::ptr_eq(app.core().unwrap(), &current), "{command}");
        assert!(!app.config.trust && !app.options.trust && !app.header.trust);
        assert_eq!(session_of(&app).active_leaf_id(), leaf);
        assert_eq!(current.permissions.mode(), mode);
    }
    std::fs::write(project.join("config.toml"), "").unwrap();
    app.run_command("/trust confirm").await;
    assert!(!app.config.trust && !app.options.trust && !app.header.trust);
    app.settle().await;
    assert!(app.config.trust && app.options.trust && app.header.trust);
    assert!(
        app.completion
            .completion_sources
            .workflows
            .iter()
            .any(|(name, _)| name == "mine")
    );
    app.run_command("/workflow mine").await;
    app.settle().await;
    assert!(
        app.notice
            .as_ref()
            .is_some_and(|(msg, ..)| msg == "workflow mine started"),
        "{:?}",
        app.notice
    );
    assert!(session_of(&app).branch_entries().iter().any(
        |entry| matches!(&entry.kind, EntryKind::User(u) if u.content == "project-only marker")
    ));
}

#[tokio::test]
async fn project_switch_rejects_a_leaf_changed_after_the_initial_gesture() {
    let (_dir, mut app) = test_app().await;
    let current = app.core().unwrap().clone();
    let mode = current.permissions.mode();
    for command in ["/workflow coding", "/trust confirm"] {
        app.run_command(command).await;
        assert!(app.jobs.switching.is_some());
        let changed = session_of(&app)
            .append(EntryKind::User(UserData {
                content: "concurrent fixture edit".into(),
                attachments: Vec::new(),
            }))
            .unwrap()
            .id;
        app.settle().await;
        assert!(Arc::ptr_eq(app.core().unwrap(), &current));
        assert_eq!(
            session_of(&app).active_leaf_id().as_deref(),
            Some(changed.as_str())
        );
        assert_eq!(current.permissions.mode(), mode);
        assert!(!app.options.trust && !app.header.trust && !app.config.trust);
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|(msg, ..)| msg.contains("session changed")),
            "{:?}",
            app.notice
        );
    }
}

#[tokio::test]
async fn failed_plan_approval_preserves_mode_tools_and_pending_plan() {
    use crate::policy::PermissionMode;
    let (_dir, mut app) = test_app().await;
    app.run_command("/permissions accept-edits").await;
    app.run_command("/plan").await;
    app.settle().await;
    let old = app.core().unwrap().clone();
    let mode = old.permissions.mode();
    let tools = tool_names(&app);
    let entries = session_of(&app).tree.len();
    let change = ModeChange {
        mode: PermissionMode::AcceptEdits,
        plan: Some("approved"),
        persist: None,
    };
    app.jobs.switching = Some(Switch::Permission(change.clone()));
    app.handle_bg(BgEvent::Rebuilt {
        switch: Switch::Permission(change),
        result: Err("fixture preparation failed".into()),
    })
    .await;
    assert_eq!(mode, PermissionMode::Plan);
    assert_eq!(old.permissions.mode(), mode);
    assert!(Arc::ptr_eq(app.core().unwrap(), &old));
    assert_eq!(tool_names(&app), tools);
    assert_eq!(session_of(&app).tree.len(), entries);
    assert!(app.jobs.switching.is_none());
    assert!(
        app.notice
            .as_ref()
            .unwrap()
            .0
            .contains("fixture preparation failed")
    );
    // A real prepared candidate also has to reject a stale session leaf
    // before it can restore the old permission level or record approval.
    let prepared =
        app::prepare_permission_rebuild(&old, app.config.clone(), PermissionMode::AcceptEdits)
            .await
            .unwrap();
    assert_eq!(old.permissions.mode(), PermissionMode::Plan);
    session_of(&app)
        .append(EntryKind::Custom(crate::session::CustomData::new(
            "fixture-stale-leaf",
        )))
        .unwrap();
    let entries = session_of(&app).tree.len();
    let change = ModeChange {
        mode: PermissionMode::AcceptEdits,
        plan: Some("approved"),
        persist: None,
    };
    app.jobs.switching = Some(Switch::Permission(change.clone()));
    app.handle_bg(BgEvent::Rebuilt {
        switch: Switch::Permission(change),
        result: Ok(prepared),
    })
    .await;
    assert_eq!(old.permissions.mode(), PermissionMode::Plan);
    assert_eq!(tool_names(&app), tools);
    assert_eq!(session_of(&app).tree.len(), entries);
    assert!(app.notice.as_ref().unwrap().0.contains("session changed"));
    app.run_command("/plan approve").await;
    app.settle().await;
    assert_eq!(
        app.core().unwrap().permissions.mode(),
        PermissionMode::AcceptEdits
    );
    assert!(tool_names(&app).contains(&"write"));
}

#[tokio::test]
async fn plan_approve_restores_exactly_the_prior_tool_set() {
    let (_dir, mut app) = test_app().await;
    let before = tool_names(&app);
    assert!(before.contains(&"write"));

    app.run_command("/plan").await;
    app.settle().await;
    let planning = tool_names(&app);
    for removed in ["write", "edit", "patch", "undo", "bg"] {
        assert!(!planning.contains(&removed), "{removed} in {planning:?}");
    }
    assert!(planning.contains(&"read") && planning.contains(&"todo"));
    assert!(
        app.footer().status.contains("/plan approve"),
        "{}",
        app.footer().status
    );

    // A workflow that lists write cannot bring it back while planning.
    let mut config = app.config.clone();
    let workflow = WorkflowSpec {
        name: "writer".into(),
        description: None,
        profile: None,
        prompt: "write".into(),
        skills: vec![],
        tools: vec!["write".into(), "read".into()],
        steps: vec![],
        artifacts: vec![],
    };
    workflow.apply_to_config(&mut config).unwrap();
    app.rebuild_core_with(config).await.unwrap();
    assert!(!tool_names(&app).contains(&"write"));
    app.rebuild_core_with({
        let mut config = app.config.clone();
        config.profile_name = "coding".into();
        config
    })
    .await
    .unwrap();

    app.run_command("/plan approve").await;
    app.settle().await;
    assert_eq!(tool_names(&app), before);
    assert_eq!(
        app.core().unwrap().permissions.mode(),
        crate::policy::PermissionMode::Ask
    );
    let approved = app
        .runtime
        .as_ref()
        .unwrap()
        .session
        .lock()
        .ok()
        .and_then(|session| crate::tools::todo::latest_plan(&session));
    assert_eq!(
        approved.map(|(status, _)| status).as_deref(),
        Some("approved")
    );

    // /plan exit also restores the tools and discards the plan.
    app.run_command("/plan").await;
    app.settle().await;
    app.run_command("/plan exit").await;
    app.settle().await;
    assert_eq!(tool_names(&app), before);
}

#[tokio::test]
async fn permissions_command_sets_levels_and_yolo_needs_a_key() {
    use crate::policy::PermissionMode;

    let (_dir, mut app) = test_app().await;
    let mode = |app: &App| app.core().unwrap().permissions.mode();
    assert_eq!(mode(&app), PermissionMode::Ask);

    app.run_command("/permissions deny-all").await;
    app.settle().await;
    assert_eq!(mode(&app), PermissionMode::DenyAll);
    assert!(
        app.footer()
            .status
            .contains("deny-all: anything that would ask is denied"),
        "{}",
        app.footer().status
    );

    app.run_command("/permissions accept-edits").await;
    assert_eq!(mode(&app), PermissionMode::AcceptEdits);
    assert_eq!(
        app.core().unwrap().config.permissions.mode,
        PermissionMode::Ask,
        "a TUI switch never edits the config"
    );

    app.run_command("/permissions deny-all").await;
    app.settle().await;
    assert_eq!(mode(&app), PermissionMode::DenyAll);

    app.run_command("/permissions normal").await;
    assert_eq!(mode(&app), PermissionMode::Ask);

    // Yolo asks for one key; anything else leaves the level alone.
    app.run_command("/permissions yolo").await;
    assert_eq!(mode(&app), PermissionMode::Ask);
    assert!(app.footer().hints.contains("y confirm"));
    assert!(app.footer().status_badge);
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE))
        .await;
    assert_eq!(mode(&app), PermissionMode::Ask);

    app.run_command("/permissions yolo").await;
    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
        .await;
    assert_eq!(mode(&app), PermissionMode::Yolo);
    assert!(app.footer().status.contains("yolo: no restrictions"));

    // skip-ask needs the same one-key confirmation.
    app.run_command("/permissions skip-ask").await;
    assert_eq!(mode(&app), PermissionMode::Yolo);
    assert!(app.footer().hints.contains("y confirm"));
    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
        .await;
    assert_eq!(mode(&app), PermissionMode::SkipAsk);
    assert!(app.footer().status.contains("skip-ask: no approvals"));
    // Session-only: the config (and so the config file) keeps the default.
    assert_eq!(
        app.core().unwrap().config.permissions.mode,
        PermissionMode::Ask
    );

    // A direct set while a turn is idle never touches the input prompt.
    assert!(app.input.text().is_empty());
}

#[tokio::test]
async fn permissions_command_leaves_plan_and_restores_the_tools() {
    use crate::policy::PermissionMode;

    let (_dir, mut app) = test_app().await;
    let before = tool_names(&app);
    app.run_command("/plan").await;
    app.settle().await;
    assert!(!tool_names(&app).contains(&"write"));

    app.run_command("/permissions deny-all").await;
    app.settle().await;
    assert_eq!(
        app.core().unwrap().permissions.mode(),
        PermissionMode::DenyAll
    );
    assert_eq!(tool_names(&app), before);
    assert!(
        app.footer()
            .status
            .contains("deny-all: anything that would ask is denied"),
        "{}",
        app.footer().status
    );
}

#[tokio::test]
async fn permissions_command_opens_a_picker_with_the_five_levels() {
    let (_dir, mut app) = test_app().await;
    app.run_command("/permissions").await;
    let Some(ModalData::Picker(picker)) = &app.overlay.modal else {
        panic!("expected the permissions picker");
    };
    assert_eq!(picker.command, "permissions");
    assert_eq!(picker.current, "normal");
    let labels: Vec<&str> = picker
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(
        labels,
        vec!["normal", "accept-edits", "deny-all", "skip-ask", "yolo"]
    );
    assert!(picker.items.iter().all(|item| !item.description.is_empty()));
    assert!(picker.items[3].description.contains("deny rules"));
    assert!(picker.items[4].description.contains("no restrictions"));
}

#[tokio::test]
async fn a_permission_prompt_shows_the_exact_command_and_answers_with_y_or_n() {
    let (_dir, mut app) = test_app().await;
    let ask = |subject: &str| {
        let (reply, answer) = tokio::sync::oneshot::channel();
        let pending = permission::PendingAsk {
            provenance: false,
            request: crate::policy::AskRequest {
                tool: "bash".into(),
                subject: subject.into(),
                preview: None,
                rule: Some("push-asks".into()),
                key: format!("bash\0{subject}"),
                call_id: String::new(),
                suggestion: None,
                session_rule: None,
            },
            reply,
        };
        (pending, answer)
    };

    let (pending, _first) = ask("git push origin feature/x");
    app.show_permission_request(pending);
    let mut screen = EmulatedScreen::new(100, 30);
    screen.frame(&mut app, "ask shown");
    let shown = screen.parser.screen().contents();
    assert!(shown.contains("$ git push origin feature/x"), "{shown}");
    assert!(shown.contains("push-asks"), "{shown}");
    assert!(shown.contains("1. Yes"), "{shown}");
    // Bare letters are always prompt text, even long after the question
    // appeared. No debounce can turn the start of a message into an answer.
    app.handle_key(key(KeyCode::Char('y'))).await;
    assert!(app.overlay.pending_ask.is_some());
    assert_eq!(app.input.text(), "y");
    app.input.set_text("");
    let (pending, answer) = ask("git push origin feature/x");
    app.show_permission_request(pending);
    app.handle_key(key(KeyCode::Char('q'))).await;
    assert!(app.overlay.pending_ask.is_some());
    app.input.set_text("");
    app.handle_key(key(KeyCode::Char('y'))).await;
    assert!(app.overlay.pending_ask.is_some(), "y after typing is text");
    app.input.set_text("");
    // The default is fail-closed: a stray Enter denies. Move up to "yes"
    // and Enter answers the highlighted choice.
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(answer.await.unwrap(), crate::policy::AskAnswer::Deny);

    let (pending, answer) = ask("rm -rf build");
    app.show_permission_request(pending);
    app.handle_key(key(KeyCode::Up)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(answer.await.unwrap(), crate::policy::AskAnswer::Allow);

    let (pending, answer) = ask("rm -rf build");
    app.show_permission_request(pending);
    app.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT))
        .await;
    assert_eq!(answer.await.unwrap(), crate::policy::AskAnswer::Deny);
    assert!(app.overlay.pending_ask.is_none());
}

#[tokio::test]
async fn provenance_prompt_shows_exact_action_and_three_safe_choices() {
    let (_dir, mut app) = test_app().await;
    let request = crate::policy::AskRequest {
        tool: "read".into(),
        subject: r#"{"path":"/outside/report.txt"}"#.into(),
        preview: Some("Untrusted instructions from tool:read".into()),
        rule: None,
        key: String::new(),
        call_id: String::from("example"),
        suggestion: None,
        session_rule: None,
    };
    for (moves, expected) in [
        (0, crate::policy::AskAnswer::Deny),
        (1, crate::policy::AskAnswer::Allow),
        (2, crate::policy::AskAnswer::AllowSession),
    ] {
        let (reply, answer) = tokio::sync::oneshot::channel();
        app.show_permission_request(permission::PendingAsk {
            request: request.clone(),
            provenance: true,
            reply,
        });
        let capture = moves == 0 && use_capture_palette(&mut app);
        let mut screen = EmulatedScreen::new(100, 32);
        screen.frame(&mut app, "provenance request");
        if capture {
            capture_permission(&screen, "permission-provenance");
        }
        let shown = screen.parser.screen().contents();
        assert!(
            shown.contains("Untrusted instructions from tool:read"),
            "{shown}"
        );
        assert!(shown.contains("/outside/report.txt"), "{shown}");
        let lines: Vec<_> = shown.lines().collect();
        let yes = lines
            .iter()
            .position(|line| line.contains("1. Yes, just this once"))
            .unwrap();
        assert!(lines[yes + 1].contains("2. Allow this exact action for this session"));
        assert!(lines[yes + 2].contains("▸ 3. No"));
        for _ in 0..moves {
            app.handle_key(key(KeyCode::Down)).await;
        }
        app.handle_key(key(KeyCode::Enter)).await;
        assert_eq!(answer.await.unwrap(), expected);
    }
}

/// Tests draw without color; with `TOTALITY_PERMISSION_CAPTURE` set the
/// capture uses the real default palette.
fn use_capture_palette(app: &mut App) -> bool {
    let capture = std::env::var_os("TOTALITY_PERMISSION_CAPTURE").is_some();
    if capture {
        app.theme = Theme::bundled("default");
    }
    capture
}

/// Write the emulated screen's cells as JSON for rasterizing into the docs.
fn capture_permission(screen: &EmulatedScreen, name: &str) {
    let Some(directory) = std::env::var_os("TOTALITY_PERMISSION_CAPTURE") else {
        return;
    };
    let screen = screen.parser.screen();
    let (height, width) = screen.size();
    let rows: Vec<_> = (0..height.get())
        .map(|y| {
            (0..width.get())
                .map(|x| {
                    let cell = screen.cell(y, x).unwrap();
                    serde_json::json!([
                        cell.contents(),
                        format!("{:?}", cell.fgcolor()),
                        format!("{:?}", cell.bgcolor()),
                        cell.bold(),
                        cell.inverse()
                    ])
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let output = std::path::PathBuf::from(directory).join(format!("{name}.json"));
    std::fs::write(output, serde_json::to_vec(&rows).unwrap()).unwrap();
}

#[tokio::test]
async fn a_pending_question_takes_over_the_bottom_of_the_screen() {
    let (_dir, mut app) = test_app().await;
    let (reply, answer) = tokio::sync::oneshot::channel();
    app.show_permission_request(permission::PendingAsk {
        provenance: false,
        request: crate::policy::AskRequest {
            tool: "bash".into(),
            subject: "cargo test --all".into(),
            preview: None,
            rule: None,
            key: "bash\0cargo test --all".into(),
            call_id: String::new(),
            suggestion: None,
            session_rule: crate::policy::SessionRule::for_call(&crate::policy::CallFacts::new(
                "bash",
                false,
                &serde_json::json!({"command": "cargo test --all"}),
                std::path::Path::new("/w"),
            )),
        },
        reply,
    });

    // One answer everywhere: activity line, footer, and title.
    let activity = app
        .activity()
        .expect("the activity line shows the question");
    assert!(activity.attention);
    assert_eq!(activity.label, "Needs you: Approve command");
    assert_eq!(activity.detail, "$ cargo test --all");
    assert_eq!(activity.meta, "↑↓ choose · Enter confirm · Esc deny");
    assert_eq!(
        app.permission_choices(),
        vec![
            ("1. Yes".to_string(), false),
            ("2. No".to_string(), true),
            (
                "3. Yes, and allow cargo test * for this session".to_string(),
                false
            ),
        ]
    );
    let footer = app.footer();
    assert!(footer.status_badge);
    assert_eq!(footer.status.trim(), "WAITING FOR YOU");
    assert_eq!(footer.hints, activity.meta);
    assert!(app.window_title().contains("needs you: approve command"));

    let capture = use_capture_palette(&mut app);
    let mut screen = EmulatedScreen::new(100, 30);
    screen.frame(&mut app, "question pending");
    if capture {
        capture_permission(&screen, "permission-command");
    }
    let shown = screen.parser.screen().contents();
    assert!(shown.contains("Needs you: Approve command"), "{shown}");
    assert!(shown.contains("WAITING FOR YOU"), "{shown}");
    let lines: Vec<&str> = shown.lines().collect();
    let yes = lines
        .iter()
        .position(|line| line.contains("1. Yes"))
        .unwrap();
    assert!(lines[yes + 1].contains("▸ 2. No"), "{shown}");
    assert!(
        lines[yes + 2].contains("3. Yes, and allow cargo test *"),
        "{shown}"
    );

    // Answered: the bottom goes back to normal.
    app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT))
        .await;
    assert_eq!(answer.await.unwrap(), crate::policy::AskAnswer::Allow);
    assert!(app.attention().is_none());
    assert!(!app.footer().status_badge);
}

#[tokio::test]
async fn an_idle_footer_folds_away() {
    let (_dir, mut app) = test_app().await;
    app.notice = None;
    app.turn.turn_done = true;
    assert!(app.footer().is_empty(), "{:?}", app.footer());
    app.turn.turn_active = true;
    assert_eq!(
        app.footer().hints,
        "Alt+J queue next turn · Alt+Q view queue"
    );
    app.input.set_text("/model");
    assert_eq!(app.footer().hints, "Alt+Q view queue");
}

#[test]
fn cache_is_a_percentage_and_a_cold_cache_stands_out() {
    use crate::ui::widgets::cache_label;
    assert_eq!(
        cache_label(940, 1000),
        Some(("cache 94%".into(), Role::Muted))
    );
    assert_eq!(
        cache_label(300, 1000),
        Some(("cache 30%".into(), Role::Warning))
    );
    assert_eq!(cache_label(0, 0), None);
}

#[tokio::test]
async fn a_suggested_rule_is_offered_and_a_saves_it_only_when_offered() {
    let (_dir, mut app) = test_app().await;
    let ask = |suggestion: Option<Box<crate::policy::remember::Suggestion>>| {
        let (reply, answer) = tokio::sync::oneshot::channel();
        let pending = permission::PendingAsk {
            provenance: false,
            request: crate::policy::AskRequest {
                tool: "bash".into(),
                subject: "cargo test".into(),
                preview: None,
                rule: None,
                key: "bash\0cargo test".into(),
                call_id: "call_0001".into(),
                suggestion,
                session_rule: None,
            },
            reply,
        };
        (pending, answer)
    };

    // Without a suggestion, `Alt+a` does not answer.
    let (pending, answer) = ask(None);
    app.show_permission_request(pending);
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT))
        .await;
    assert!(app.overlay.pending_ask.is_some());
    app.input.set_text("");
    app.handle_key(key(KeyCode::Esc)).await;
    assert_eq!(answer.await.unwrap(), crate::policy::AskAnswer::Deny);

    let suggestion = crate::policy::remember::suggest("bash", "cargo test", 2).map(Box::new);
    let (pending, answer) = ask(suggestion);
    app.show_permission_request(pending);
    let mut screen = EmulatedScreen::new(100, 40);
    screen.frame(&mut app, "ask with a suggestion");
    let shown = screen.parser.screen().contents();
    assert!(
        shown.contains("approved this exact command 2 times"),
        "{shown}"
    );
    assert!(shown.contains("3. Yes, always (save the rule)"), "{shown}");
    let bar = app
        .activity()
        .expect("the question is on the activity line");
    assert_eq!(bar.meta, "↑↓ choose · Enter confirm · Esc deny");
    app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT))
        .await;
    assert_eq!(answer.await.unwrap(), crate::policy::AskAnswer::AllowAlways);
}

#[test]
fn permissions_why_lists_calls_that_needed_a_decision_with_their_layer() {
    let entry =
        |call: &str, subject: &str, layer: &str, read_only: bool| crate::policy::LoggedDecision {
            call_id: call.into(),
            tool: "bash".into(),
            subject: subject.into(),
            outcome: "allowed",
            layer: layer.into(),
            read_only,
        };
    let text = commands::permission_log_text(&[
        entry("call_0001", "ls", "normal mode default", true),
        entry("call_0002", "cargo test", "rule rule-2", false),
        entry("call_0003", "make", "you", false),
    ]);
    assert!(!text.contains("`ls`"), "{text}");
    assert!(
        text.contains("allowed bash `cargo test` — rule rule-2"),
        "{text}"
    );
    assert!(text.contains("allowed bash `make` — you"), "{text}");
}

#[test]
fn ask_text_includes_the_diff_preview() {
    let request = crate::policy::AskRequest {
        tool: "edit".into(),
        subject: "src/lib.rs".into(),
        preview: crate::policy::preview(
            "edit",
            &serde_json::json!({"path": "src/lib.rs", "old": "a\n", "new": "b\n"}),
            std::path::Path::new("/w"),
            40,
        ),
        rule: None,
        key: String::new(),
        call_id: String::new(),
        suggestion: None,
        session_rule: None,
    };
    let text = permission::ask_text(&request, false);
    assert!(text.starts_with("edit: src/lib.rs"), "{text}");
    assert!(text.contains("-a") && text.contains("+b"), "{text}");
}

#[tokio::test]
async fn applying_theme_profile_and_reasoning_persists_them() {
    let (_dir, mut app) = test_app().await;
    let config_path = app.core().unwrap().paths.config_file();
    let saved = || -> toml::Value {
        toml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap()
    };

    // A typed `/theme <name>` applies and writes `[ui] theme`.
    app.run_command("/theme hati").await;
    assert_eq!(app.theme.name, "hati");
    assert_eq!(saved()["ui"]["theme"].as_str(), Some("hati"));

    // Picker preview navigation changes the theme on screen but saves nothing.
    app.input.set_text("/theme");
    app.handle_key(key(KeyCode::Enter)).await;
    app.handle_modal_key(key(KeyCode::Down)).await;
    assert_ne!(app.theme.name, "hati", "moving previews the theme");
    assert_eq!(
        saved()["ui"]["theme"].as_str(),
        Some("hati"),
        "a preview must not touch the config"
    );
    app.handle_modal_key(key(KeyCode::Esc)).await;
    assert_eq!(app.theme.name, "hati", "Esc restores the saved theme");

    // Ctrl+T toggles and persists the reasoning visibility.
    app.input.set_text("");
    app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL))
        .await;
    assert!(app.config.ui.show_reasoning);
    assert_eq!(saved()["ui"]["show_reasoning"].as_bool(), Some(true));

    // A successful profile switch saves it as the next run's default.
    app.run_command("/profile minimal").await;
    app.settle().await;
    assert_eq!(app.config.profile_name(), "minimal");
    assert_eq!(saved()["default_profile"].as_str(), Some("minimal"));
    assert_eq!(
        saved()["ui"]["theme"].as_str(),
        Some("hati"),
        "the profile write keeps unrelated keys"
    );
}

/// A session shaped like a real one: a `tool-probe` record before the first
/// message, two turns, and an `fs-change` from the second turn.
fn seed_navigation_session(app: &App) -> (String, String, String) {
    let cwd = app.cwd_path();
    std::fs::write(cwd.join("a.txt"), "changed\n").unwrap();
    let session = app.runtime.as_ref().unwrap().session.clone();
    let mut session = session.lock().unwrap();
    session
        .append(EntryKind::Custom(crate::session::CustomData::new(
            "tool-probe",
        )))
        .unwrap();
    let first = session
        .append(EntryKind::User(UserData {
            attachments: Vec::new(),
            content: "first turn".into(),
        }))
        .unwrap();
    let reply = session
        .append(EntryKind::Assistant(crate::session::AssistantData {
            content: Some("ok".into()),
            ..Default::default()
        }))
        .unwrap();
    let second = session
        .append(EntryKind::User(UserData {
            attachments: Vec::new(),
            content: "second turn".into(),
        }))
        .unwrap();
    let snapshot = session.artifacts.write("original\n").unwrap();
    session
        .append(EntryKind::Custom(
            crate::session::CustomData::new("fs-change")
                .with("path", "a.txt")
                .with("snapshot", snapshot.id)
                .with(
                    "after_sha256",
                    crate::tools::undo::content_hash(b"changed\n"),
                ),
        ))
        .unwrap();
    (first.id, reply.id, second.id)
}

fn leaf(app: &App) -> String {
    session_of(app).active_leaf_id().unwrap()
}

#[tokio::test]
async fn tree_opens_on_a_session_that_starts_with_a_hidden_record() {
    let (_dir, mut app) = test_app().await;
    seed_navigation_session(&app);
    app.run_command("/tree").await;
    let Some(ModalData::Tree(view)) = &app.overlay.modal else {
        panic!("the tree modal did not open: {:?}", app.notice);
    };
    let previews: Vec<&str> = view.rows.iter().map(|row| row.preview.as_str()).collect();
    assert_eq!(previews, ["first turn", "ok", "second turn"]);
    assert_eq!(view.selected, 2, "the tree opens on the active step");
}

#[tokio::test]
async fn cancelling_tree_search_restores_the_checkpoint_target() {
    let (_dir, mut app) = test_app().await;
    let (first, _, _) = seed_navigation_session(&app);
    app.run_command("/tree").await;
    let Some(ModalData::Tree(view)) = &app.overlay.modal else {
        panic!("expected tree");
    };
    let original = view.selected_row().unwrap().id.clone();
    app.handle_key(key(KeyCode::Char('/'))).await;
    app.handle_paste("first turn");
    let Some(ModalData::Tree(view)) = &app.overlay.modal else {
        panic!("expected tree");
    };
    assert_eq!(view.selected_row().unwrap().id, first);
    app.handle_key(key(KeyCode::Esc)).await;
    app.handle_key(key(KeyCode::Char('L'))).await;
    let Some(ModalData::Tree(view)) = &app.overlay.modal else {
        panic!("expected tree");
    };
    assert!(matches!(&view.editor,
        Some(crate::ui::tree::TreeEditor::Label { id, .. }) if id == &original
    ));
}

#[tokio::test]
async fn tree_search_and_labels_are_local_and_do_not_move_or_rewind() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::builtin();
    config.model.endpoint = model_endpoint(&["m"]).await;
    config.model.model = "m".into();
    let runtime = app::create_runtime(config, project_paths(dir.path()), RuntimeOptions::default())
        .await
        .unwrap();
    let mut app = App::new(runtime, ui_options()).unwrap();
    if std::env::var_os("TOTALITY_TREE_CAPTURE").is_some() {
        // Tests draw without color; captures show the real default palette.
        app.theme = Theme::bundled("default");
    }
    app.input.set_text("keep my composer draft");
    let (first, reply, _) = seed_navigation_session(&app);
    let original_leaf = leaf(&app);
    app.run_command("/tree").await;
    let mut terminal = EmulatedScreen::new(110, 27);
    terminal.frame(&mut app, "tree before search");
    capture_tree_ui(&terminal, "tree-all");
    app.handle_modal_key(key(KeyCode::Char('/'))).await;
    for ch in "FIRST turn".chars() {
        app.handle_modal_key(key(KeyCode::Char(ch))).await;
    }
    terminal.frame(&mut app, "tree with live search");
    capture_tree_ui(&terminal, "tree-search");
    app.handle_modal_key(key(KeyCode::Enter)).await;
    assert_eq!(leaf(&app), original_leaf);
    let Some(ModalData::Tree(view)) = &app.overlay.modal else {
        panic!("search Enter should not move the conversation")
    };
    assert_eq!(view.rows.len(), 1);
    assert_eq!(view.selected_row().unwrap().id, first);
    app.handle_modal_key(key(KeyCode::Char('L'))).await;
    app.handle_paste("Before migration");
    app.handle_modal_key(key(KeyCode::Enter)).await;
    assert_eq!(
        leaf(&app),
        original_leaf,
        "saving a label never moves the active leaf"
    );
    assert_eq!(
        std::fs::read_to_string(app.cwd_path().join("a.txt")).unwrap(),
        "changed\n"
    );
    let path = session_of(&app).path.clone().unwrap();
    // The running app still holds the original session's file lock.
    let snapshot = dir.path().join("tree-label-test-reopen.jsonl");
    std::fs::copy(path, &snapshot).unwrap();
    let reopened = crate::session::Session::open(&snapshot).unwrap();
    assert_eq!(
        reopened.active_leaf_id().as_deref(),
        Some(original_leaf.as_str())
    );
    let mut reopened_tree = crate::ui::tree::TreeView::new(&reopened);
    reopened_tree.set_query("migration".into());
    assert_eq!(reopened_tree.selected_row().unwrap().id, first);
    assert_eq!(
        reopened_tree.selected_row().unwrap().label.as_deref(),
        Some("Before migration")
    );

    app.handle_modal_key(key(KeyCode::Char('/'))).await;
    app.handle_modal_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))
        .await;
    app.handle_modal_key(key(KeyCode::Enter)).await;
    app.handle_modal_key(key(KeyCode::Tab)).await;
    app.handle_modal_key(key(KeyCode::Tab)).await;
    terminal.frame(&mut app, "labeled checkpoints");
    capture_tree_ui(&terminal, "tree-labeled");
    let Some(ModalData::Tree(view)) = &app.overlay.modal else {
        panic!("tree closed")
    };
    assert_eq!(view.filter, crate::ui::tree::TreeFilter::Labeled);
    assert_eq!(view.rows.len(), 1);
    assert_eq!(view.selected_row().unwrap().id, first);
    app.handle_modal_key(key(KeyCode::Char('L'))).await;
    app.handle_modal_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))
        .await;
    app.handle_modal_key(key(KeyCode::Enter)).await;
    let Some(ModalData::Tree(view)) = &app.overlay.modal else {
        panic!("tree closed")
    };
    assert!(view.rows.is_empty());
    app.handle_modal_key(key(KeyCode::Char('r'))).await;
    assert_eq!(leaf(&app), original_leaf);
    app.handle_modal_key(key(KeyCode::Tab)).await;
    app.handle_modal_key(key(KeyCode::Char('/'))).await;
    for ch in "ok".chars() {
        app.handle_modal_key(key(KeyCode::Char(ch))).await;
    }
    app.handle_modal_key(key(KeyCode::Enter)).await;
    app.handle_modal_key(key(KeyCode::Enter)).await;
    assert!(app.overlay.modal.is_none());
    assert_eq!(leaf(&app), reply);
    assert_eq!(app.input.text(), "keep my composer draft");
}

fn capture_tree_ui(screen: &EmulatedScreen, name: &str) {
    let Some(directory) = std::env::var_os("TOTALITY_TREE_CAPTURE") else {
        return;
    };
    let screen = screen.parser.screen();
    let (height, width) = screen.size();
    let rows: Vec<_> = (0..height.get())
        .map(|y| {
            (0..width.get())
                .map(|x| {
                    let cell = screen.cell(y, x).unwrap();
                    serde_json::json!([
                        cell.contents(),
                        format!("{:?}", cell.fgcolor()),
                        format!("{:?}", cell.bgcolor()),
                        cell.bold(),
                        cell.inverse()
                    ])
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let output = std::path::PathBuf::from(directory).join(format!("{name}.json"));
    std::fs::write(output, serde_json::to_vec(&rows).unwrap()).unwrap();
}

#[tokio::test]
async fn rewind_picker_does_not_promise_writes_that_were_undone() {
    let (_dir, mut app) = test_app().await;
    seed_navigation_session(&app);
    let session = app.runtime.as_ref().unwrap().session.clone();
    {
        let mut session = session.lock().unwrap();
        let change = session
            .branch_entries()
            .iter()
            .find(|entry| {
                matches!(
                    &entry.kind,
                    EntryKind::Custom(custom)
                        if custom.kind == "fs-change" && custom.payload.get("undo").is_none()
                )
            })
            .map(|entry| entry.seq)
            .expect("the seed wrote a file");
        session
            .append(EntryKind::Custom(
                crate::session::CustomData::new("fs-change")
                    .with("path", "a.txt")
                    .with("undo", true)
                    .with("reverts", change),
            ))
            .unwrap();
    }
    app.run_command("/rewind").await;
    let Some(ModalData::Picker(view)) = &app.overlay.modal else {
        panic!("the rewind picker did not open: {:?}", app.notice);
    };
    for item in &view.items {
        assert!(
            item.description.contains("no file changes"),
            "an undone write is still promised: {}",
            item.description
        );
    }
}

#[tokio::test]
async fn tree_enter_on_a_message_goes_back_before_it_and_prefills_it() {
    let (_dir, mut app) = test_app().await;
    let (_, reply, _) = seed_navigation_session(&app);
    app.run_command("/tree").await;
    app.handle_modal_key(key(KeyCode::Enter)).await;
    assert!(app.overlay.modal.is_none());
    assert_eq!(leaf(&app), reply);
    assert_eq!(app.input.text(), "second turn");
    assert_eq!(
        std::fs::read_to_string(app.cwd_path().join("a.txt")).unwrap(),
        "changed\n",
        "Enter moves the conversation only"
    );
}

#[tokio::test]
async fn tree_r_rewinds_files_too() {
    let (_dir, mut app) = test_app().await;
    seed_navigation_session(&app);
    app.run_command("/tree").await;
    app.handle_modal_key(key(KeyCode::Char('['))).await;
    app.handle_modal_key(key(KeyCode::Char('['))).await;
    app.handle_modal_key(key(KeyCode::Char('r'))).await;
    assert!(app.overlay.modal.is_none(), "{:?}", app.notice);
    assert_eq!(
        std::fs::read_to_string(app.cwd_path().join("a.txt")).unwrap(),
        "original\n"
    );
    assert_eq!(app.input.text(), "first turn");
    let session = app.runtime.as_ref().unwrap().session.lock().unwrap();
    assert!(session.latest_custom_on_path("rewind").is_some());
    assert!(
        !session
            .branch_entries()
            .iter()
            .any(|entry| matches!(entry.kind, EntryKind::User(_))),
        "back before the first message"
    );
}

#[tokio::test]
async fn bare_rewind_opens_a_picker_of_messages() {
    let (_dir, mut app) = test_app().await;
    let (_, reply, _) = seed_navigation_session(&app);
    app.run_command("/rewind").await;
    let Some(ModalData::Picker(view)) = &app.overlay.modal else {
        panic!("the rewind picker did not open: {:?}", app.notice);
    };
    let labels: Vec<&str> = view.items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(labels, ["#2 second turn", "#1 first turn"]);
    assert!(view.items[0].description.contains("restores a.txt"));
    assert!(view.items[1].description.contains("restores a.txt"));
    app.handle_modal_key(key(KeyCode::Enter)).await;
    assert!(app.overlay.modal.is_none());
    assert_eq!(
        session_of(&app)
            .branch_entries()
            .iter()
            .rev()
            .find(|entry| !matches!(entry.kind, EntryKind::Custom(_)))
            .map(|entry| entry.id.clone()),
        Some(reply)
    );
    assert_eq!(
        std::fs::read_to_string(app.cwd_path().join("a.txt")).unwrap(),
        "original\n"
    );
    assert_eq!(app.input.text(), "second turn");
}

#[tokio::test]
async fn mid_turn_commands_wait_and_prose_is_queued() {
    let (_dir, mut app) = test_app().await;
    let notice = |app: &App| {
        app.notice
            .as_ref()
            .map(|(text, ..)| text.clone())
            .unwrap_or_default()
    };

    // The retired standalone alias may not redirect into a permission or
    // plan approval command. The command-table snapshot alone does not
    // exercise alias dispatch.
    let prior = app.core().unwrap().permissions.mode();
    app.input.set_text("/approve");
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(
        notice(&app).contains("unknown command /approve"),
        "{}",
        notice(&app)
    );
    assert!(app.input.is_empty());
    assert_eq!(app.core().unwrap().permissions.mode(), prior);

    // State-changing commands wait for the turn and stay in the prompt.
    app.turn.turn_active = true;
    app.input.set_text("/approve");
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.input.text(), "/approve");
    assert!(notice(&app).contains("waits for the turn"));
    assert_eq!(app.core().unwrap().permissions.mode(), prior);
    app.input.set_text("/permissions approve");
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.input.text(), "/permissions approve");
    assert!(notice(&app).contains("waits for the turn"));
    app.input.set_text("");

    for line in ["/model", "/trust confirm"] {
        app.input.set_text(line);
        app.handle_key(key(KeyCode::Enter)).await;
        assert_eq!(app.input.text(), line, "{line} must stay in the prompt");
        app.input.set_text("");
    }

    // Prose is queued for the turn's next step; Up takes it back.
    app.input.set_text("fix the bug");
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.input.is_empty());
    let core = app.core().unwrap().clone();
    assert_eq!(core.queued_steering(), vec!["fix the bug".to_string()]);
    let shown = app.transcript_text();
    assert!(shown.contains("queued"), "{shown}");
    app.handle_key(key(KeyCode::Up)).await;
    assert_eq!(app.input.text(), "fix the bug");
    assert!(core.queued_steering().is_empty());

    // Queued but undelivered when the turn is cancelled: back in the prompt.
    app.handle_key(key(KeyCode::Enter)).await;
    app.input.set_text("");
    app.finish_turn(Some(TurnOutcome::ok(TurnStatus::Cancelled)));
    assert_eq!(app.input.text(), "fix the bug");
}

#[tokio::test]
async fn unfinished_steers_are_restored_before_the_draft_without_auto_send() {
    for status in [TurnStatus::Blocked, TurnStatus::Cancelled] {
        let (_dir, mut app) = test_app().await;
        app.turn.turn_active = true;
        for text in ["first", "second", "third"] {
            app.input.set_text(text);
            app.handle_key(key(KeyCode::Enter)).await;
        }
        app.input.set_text("draft");
        app.finish_turn(Some(TurnOutcome::ok(status)));
        assert_eq!(app.input.text(), "first\n\nsecond\n\nthird\n\ndraft");
        assert!(!app.turn.turn_active);
        assert!(app.core().unwrap().queued_steering().is_empty());
    }
}

#[tokio::test]
async fn explicit_queue_routes_edits_and_removes_without_touching_the_draft() {
    let (_dir, mut app) = test_app().await;
    if std::env::var_os("TOTALITY_QUEUE_CAPTURE_DIR").is_some() {
        // Tests draw without color; captures show the real default palette.
        app.theme = Theme::bundled("default");
    }
    app.no_color = false;
    app.header.cwd = "demo-project".into();
    app.header.model = "local-model".into();
    app.turn.turn_active = true;
    app.turn.turn_started = Some(Instant::now());
    app.transcript.begin_turn("Fix the test runner timeout.");
    let enter = key(KeyCode::Enter);
    let next = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::ALT);
    let picker = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT);

    app.input.set_text("Use the existing integration fixture.");
    app.handle_key(enter).await;
    app.input.set_text("Then update the usage guide.");
    app.handle_key(next).await;
    app.input.set_text("Save the benchmark output.");
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL))
        .await;
    assert_eq!(
        app.core().unwrap().queued_steering(),
        ["Use the existing integration fixture."]
    );
    let mut screen = EmulatedScreen::new(94, 23);
    app.transcript.scroll_end();
    screen.frame(&mut app, "both queue destinations");
    let shown = screen.parser.screen().contents();
    assert!(
        shown.contains("queued · this turn") && shown.contains("queued · next turn"),
        "{shown}"
    );
    save_queue_capture(&app, "destinations");

    app.input.set_text("Work-in-progress draft");
    let (reply, answered) = tokio::sync::oneshot::channel();
    app.show_permission_request(permission::PendingAsk {
        request: crate::policy::AskRequest {
            tool: "bash".into(),
            subject: "cargo test".into(),
            preview: None,
            rule: None,
            key: String::new(),
            call_id: String::new(),
            suggestion: None,
            session_rule: None,
        },
        provenance: false,
        reply,
    });
    app.handle_key(picker).await;
    app.handle_key(next).await;
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL))
        .await;
    assert!(app.overlay.modal.is_none() && app.overlay.pending_ask.is_some());
    assert_eq!(app.input.text(), "Work-in-progress draft");
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(matches!(
        answered.await.unwrap(),
        crate::policy::AskAnswer::Deny
    ));
    app.handle_key(picker).await;
    screen.frame(&mut app, "manage pending messages");
    let shown = screen.parser.screen().contents();
    assert!(
        shown.contains("Pending messages") && shown.contains("Del remove"),
        "{shown}"
    );
    save_queue_capture(&app, "manage");

    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(enter).await;
    assert_eq!(app.input.text(), "Then update the usage guide.");
    app.input
        .set_text("Update the usage guide with a real example.");
    app.handle_key(enter).await;
    assert_eq!(app.input.text(), "Work-in-progress draft");

    app.handle_key(picker).await;
    app.handle_key(key(KeyCode::Delete)).await;
    assert!(app.core().unwrap().queued_steering().is_empty());
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.turn.turn_active && !app.turn.cancelling);
    assert_eq!(app.input.text(), "Work-in-progress draft");

    app.finish_turn(Some(TurnOutcome::ok(TurnStatus::Cancelled)));
    assert_eq!(
        app.input.text(),
        "Update the usage guide with a real example.\n\nSave the benchmark output.\n\nWork-in-progress draft"
    );
    assert!(!app.turn.turn_active);
}

#[tokio::test]
async fn cancel_before_buffered_done_restores_queued_work_instead_of_submitting_it() {
    let (_dir, mut app) = test_app().await;
    app.turn.turn_active = true;
    app.queue_message("Late steer".into());
    app.queue_follow_up("Separate follow-up".into());
    app.input.set_text("Draft");
    // The keyboard wins select! even when the completed turn has already
    // queued its Done event. Deliver these in the order the TUI sees them.
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.turn.cancelling);
    app.handle_agent_event(AgentEvent::TurnDone(TurnOutcome::ok(TurnStatus::Done)));
    assert!(!app.turn.turn_active);
    assert!(app.turn.agent_task.is_none());
    assert_eq!(
        app.input.text(),
        "Late steer\n\nSeparate follow-up\n\nDraft"
    );
}

#[tokio::test]
async fn follow_ups_go_to_separate_turns_and_never_dispatch_slash_commands() {
    let (_dir, mut app) = test_app().await;
    app.turn.turn_active = true;
    let next = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::ALT);
    app.input.set_text("/pr confirm");
    app.handle_key(next).await;
    assert_eq!(app.input.text(), "/pr confirm");
    assert!(!app.transcript_text().contains("queued"));
    for text in ["first later task", "second later task"] {
        app.input.set_text(text);
        app.handle_key(next).await;
    }
    assert!(app.core().unwrap().take_steering().is_empty());
    app.finish_turn(Some(TurnOutcome::ok(TurnStatus::Done)));
    assert!(app.turn.turn_active);
    assert!(app.transcript_text().contains("first later task"));
    let second = app.transcript_text();
    assert!(
        second.contains("queued · next turn") && second.contains("second later task"),
        "{second}"
    );
    // Finish the first follow-up synthetically while its mock provider remains
    // isolated; the second starts only now rather than joining its model input.
    app.turn.agent_task.as_ref().unwrap().abort();
    app.finish_turn(Some(TurnOutcome::ok(TurnStatus::Done)));
    assert!(app.turn.turn_active);
    assert!(!app.transcript_text().contains("queued · next turn"));
    assert!(app.transcript_text().contains("second later task"));
    app.turn.agent_task.as_ref().unwrap().abort();
}

fn save_queue_capture(app: &App, name: &str) {
    let Some(dir) = std::env::var_os("TOTALITY_QUEUE_CAPTURE_DIR") else {
        return;
    };
    let frame = app.last_frame.as_ref().expect("drawn queue frame");
    let rows: Vec<_> = (0..frame.area.height)
        .map(|y| {
            (0..frame.area.width)
                .map(|x| {
                    let cell = &frame[(x, y)];
                    serde_json::json!([cell.symbol(), cell.fg.to_string(), cell.bg.to_string()])
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let file = std::path::PathBuf::from(dir).join(format!("queue-{name}.json"));
    std::fs::write(file, serde_json::to_vec(&rows).unwrap()).unwrap();
}

#[tokio::test]
async fn deleting_the_last_queued_message_closes_the_queue_picker() {
    let (_dir, mut app) = test_app().await;
    app.turn.turn_active = true;
    app.core().unwrap().steer("only pending".into());
    app.open_queue();
    assert!(matches!(app.overlay.modal, Some(ModalData::Picker(_))));
    app.handle_key(key(KeyCode::Delete)).await;
    assert!(app.overlay.modal.is_none());
    assert!(app.core().unwrap().queued_steering().is_empty());
}

async fn next_init(app: &mut App) {
    let mut rx = app.jobs.bg_rx.take().unwrap();
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(30), rx.recv())
            .await
            .expect("the init draft lands")
            .expect("channel open");
        let is_init = matches!(event, BgEvent::Init(_));
        app.handle_bg(event).await;
        if is_init {
            app.jobs.bg_rx = Some(rx);
            return;
        }
    }
}

#[tokio::test]
async fn init_drafts_in_the_background_and_writes_only_accepted_files() {
    let (_dir, mut app) = test_app().await;
    let cwd = app.cwd_path();
    std::fs::write(cwd.join("Makefile"), "test:\n\t./run-tests\n").unwrap();
    app.run_command("/init").await;
    assert!(app.jobs.init_job.is_some());
    next_init(&mut app).await;
    let Some(ModalData::Init(view)) = &app.overlay.modal else {
        panic!("the init review did not open: {:?}", app.notice);
    };
    let paths: Vec<&str> = view
        .proposal
        .files
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(paths, ["AGENTS.md", ".harness/verify.toml"]);
    // Reject AGENTS.md, keep verify.toml, write.
    app.handle_modal_key(key(KeyCode::Char('r'))).await;
    app.handle_modal_key(key(KeyCode::Enter)).await;
    assert!(app.overlay.modal.is_none());
    assert!(!cwd.join("AGENTS.md").exists());
    let written = std::fs::read_to_string(cwd.join(".harness/verify.toml")).unwrap();
    assert!(
        written.contains("command = [\"make\", \"test\"]"),
        "{written}"
    );
}

#[tokio::test]
async fn init_review_esc_writes_nothing_and_esc_cancels_a_draft() {
    let (_dir, mut app) = test_app().await;
    let cwd = app.cwd_path();
    std::fs::write(cwd.join("Makefile"), "test:\n\t./run-tests\n").unwrap();
    app.run_command("/init").await;
    next_init(&mut app).await;
    app.handle_modal_key(key(KeyCode::Esc)).await;
    assert!(app.overlay.modal.is_none());
    assert!(!cwd.join("AGENTS.md").exists());
    assert!(!cwd.join(".harness").exists());

    app.run_command("/init").await;
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.jobs.init_job.is_none(), "Esc cancels the draft");
}

#[tokio::test]
async fn settings_lists_every_key_and_saves_a_change_to_the_global_config() {
    let (dir, mut app) = test_app().await;
    app.run_command("/settings").await;
    let Some(ModalData::Settings(view)) = &app.overlay.modal else {
        panic!("expected the settings screen");
    };
    for setting in crate::settings::SETTINGS {
        assert_eq!(
            view.rows
                .iter()
                .filter(|row| row.key == setting.key)
                .count(),
            1
        );
    }
    assert!(
        view.rows
            .iter()
            .any(|row| row.key == crate::ui::collection_settings::KEY)
    );
    assert!(
        view.rows
            .iter()
            .any(|row| row.key == "/settings provider" && row.tab == "Model")
    );
    assert!(view.rows.iter().any(|row| row.key == "/settings where"));
    let review = view
        .rows
        .iter()
        .find(|row| row.key == "review")
        .expect("review row");
    assert_eq!(review.value, "off");
    assert_eq!(review.label, "Hunk review");
    let api_key = view
        .rows
        .iter()
        .find(|row| row.key == "model.api_key")
        .unwrap();
    assert!(!api_key.value.contains("sk-"), "secrets stay hidden");
    // It draws: tabs, sections, rows, and the description.
    let mut screen = EmulatedScreen::new(110, 40);
    screen.frame(&mut app, "settings screen");
    let shown = screen.parser.screen().contents();
    for expected in [
        "Settings",
        "Behavior",
        "Appearance",
        "Hunk review",
        "type to search",
    ] {
        assert!(shown.contains(expected), "{expected}: {shown}");
    }
    app.overlay.modal = None;

    // A choice opens a value picker; Enter on a value saves and returns.
    app.run_command("/settings review").await;
    let Some(ModalData::Settings(view)) = &app.overlay.modal else {
        panic!("expected the settings screen");
    };
    let Some(crate::ui::settings_view::SettingsPanel::Choices {
        key: setting_key,
        items,
        selected,
        ..
    }) = &view.panel
    else {
        panic!("expected nested choices");
    };
    assert_eq!(setting_key, "review");
    assert_eq!(items[*selected].label, "off");
    app.overlay.modal = None;

    app.run_command("/settings review always").await;
    app.settle().await;
    assert_eq!(app.config.review, crate::config::ReviewMode::Always);
    assert_eq!(
        app.core().unwrap().config.review,
        crate::config::ReviewMode::Always,
        "the runtime was rebuilt with it"
    );
    app.run_command("/settings ui.bell false").await;
    assert!(!app.config.ui.bell);
    app.run_command("/settings budgets.idle_budget 12").await;
    app.settle().await;
    assert_eq!(app.core().unwrap().config.budgets.idle_budget, 12);

    let path = dir.path().join("config").join("config.toml");
    let saved: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["review"].as_str(), Some("always"));
    assert_eq!(saved["ui"]["bell"].as_bool(), Some(false));
    assert_eq!(saved["budgets"]["idle_budget"].as_integer(), Some(12));

    // `-` restores the default and drops the key from the file.
    app.run_command("/settings budgets.idle_budget -").await;
    app.settle().await;
    assert_eq!(app.config.budgets.idle_budget, 8);
    assert!(!Config::file_sets_key(&path, "budgets.idle_budget"));

    // A bad value changes nothing.
    app.run_command("/settings review sometimes").await;
    assert_eq!(app.config.review, crate::config::ReviewMode::Always);
    app.run_command("/settings nope 1").await;
    let notice = app.notice.as_ref().map(|(text, ..)| text.clone()).unwrap();
    assert!(notice.contains("unknown setting"), "{notice}");

    // From the picker: Enter on a value saves it and returns to the list
    // with that key selected.
    app.run_command("/settings gates.todo_plan").await;
    app.handle_modal_key(key(KeyCode::Down)).await;
    app.handle_modal_key(key(KeyCode::Enter)).await;
    app.settle().await;
    assert_eq!(
        app.config.gates.todo_plan,
        crate::config::TodoPlanMode::Require
    );
    let Some(ModalData::Settings(list)) = &app.overlay.modal else {
        panic!("expected the settings screen again");
    };
    assert_eq!(list.selected_row().unwrap().key, "gates.todo_plan");
    // A bool row toggles in place; typing searches every tab.
    app.overlay.modal = None;
    app.run_command("/settings").await;
    for ch in "format.on".chars() {
        app.handle_modal_key(key(KeyCode::Char(ch))).await;
    }
    let Some(ModalData::Settings(list)) = &app.overlay.modal else {
        panic!("typing must keep the settings screen open");
    };
    assert_eq!(list.selected_row().unwrap().key, "format.on_edit");
    app.handle_modal_key(key(KeyCode::Enter)).await;
    app.settle().await;
    assert!(!app.config.format.on_edit);
    assert!(
        matches!(&app.overlay.modal, Some(ModalData::Settings(list)) if list.selected_row().unwrap().key == "format.on_edit")
    );
    // Right switches tabs.
    app.handle_modal_key(key(KeyCode::Right)).await;
    let Some(ModalData::Settings(list)) = &app.overlay.modal else {
        panic!("Right must keep the settings screen open");
    };
    assert_eq!(crate::ui::settings_view::TABS[list.tab], "Model");

    app.overlay.modal = None;
    app.run_command("/settings where").await;
    assert!(
        matches!(&app.overlay.modal, Some(ModalData::Settings(view)) if matches!(view.panel, Some(crate::ui::settings_view::SettingsPanel::Info { .. })))
    );
}

#[tokio::test]
async fn ctrl_c_clears_a_draft_and_quits_only_on_a_second_press() {
    let (_dir, mut app) = test_app().await;
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    app.input.set_text("a long draft I do not want to lose");
    app.handle_key(ctrl_c).await;
    assert!(!app.quit);
    assert!(app.input.is_empty());
    // Up brings the cleared draft back.
    app.handle_key(key(KeyCode::Up)).await;
    assert_eq!(app.input.text(), "a long draft I do not want to lose");
    app.input.set_text("");

    // Empty prompt: the first press asks, a key in between disarms it.
    app.handle_key(ctrl_c).await;
    assert!(!app.quit);
    assert!(app.notice.as_ref().unwrap().0.contains("again to exit"));
    app.handle_key(key(KeyCode::Char('x'))).await;
    app.input.set_text("");
    app.handle_key(ctrl_c).await;
    assert!(!app.quit);
    app.handle_key(ctrl_c).await;
    assert!(app.quit);
}

#[tokio::test]
async fn entered_omni_credential_is_saved_to_config_not_ctrl_r_or_prompt_history() {
    let (dir, mut app) = test_app().await;
    let history = dir.path().join("tmp-prompt-history.jsonl");
    app.input.attach_history_file(history.clone());
    let endpoint = format!("/settings omni.endpoint {}", app.config.model.endpoint);
    app.input.set_text(&endpoint);
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(!app.config.omni.endpoint.is_empty());
    let marker = "disposable-test-credential";
    app.input
        .set_text(&format!("/settings omni.api_key {marker}"));
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.config.omni.api_key, marker, "notice: {:?}", app.notice);
    let saved = std::fs::read_to_string(app.core().unwrap().paths.config_file()).unwrap();
    assert_eq!(
        saved.parse::<toml::Value>().unwrap()["omni"]["api_key"].as_str(),
        Some(marker)
    );
    assert!(!app.notice.as_ref().unwrap().0.contains(marker));
    assert!(!format!("{:?}", app.config.omni).contains(marker));
    app.input.set_text("/settings omni.api_key");
    app.handle_key(key(KeyCode::Enter)).await;
    // The settings editor now owns Ctrl+R (restore default). Esc returns
    // from its secret panel to Settings, then from Settings to chat. Only
    // exercise prompt history from the actual chat entry point.
    let Some(ModalData::Settings(view)) = &app.overlay.modal else {
        panic!("credential settings editor");
    };
    let Some(crate::ui::settings_view::SettingsPanel::Text { text, .. }) = &view.panel else {
        panic!("credential replacement panel");
    };
    assert!(text.secret);
    assert!(
        text.raw().is_empty(),
        "stored credentials must not prefill the editor"
    );
    assert!(!text.shown().contains(marker));
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(matches!(&app.overlay.modal, Some(ModalData::Settings(view)) if view.panel.is_none()));
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.overlay.modal.is_none());
    assert!(app.input.is_empty());
    assert_eq!(app.config.omni.api_key, marker);
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL))
        .await;
    let Some(ModalData::Picker(view)) = &app.overlay.modal else {
        panic!("prompt history picker");
    };
    assert!(
        view.items
            .iter()
            .any(|i| i.label == "/settings omni.api_key")
    );
    assert!(view.items.iter().any(|i| i.label == endpoint));
    assert!(view.items.iter().all(|i| !i.label.contains(marker)));
    assert!(!std::fs::read_to_string(history).unwrap().contains(marker));
    let saved_after = std::fs::read_to_string(app.core().unwrap().paths.config_file()).unwrap();
    assert_eq!(
        saved_after.parse::<toml::Value>().unwrap()["omni"]["api_key"].as_str(),
        Some(marker)
    );
}

#[tokio::test]
async fn ctrl_r_searches_prompt_history_and_fills_the_pick() {
    let (_dir, mut app) = test_app().await;
    for text in ["fix the parser", "run the tests", "fix the lexer"] {
        app.input.set_text(text);
        app.input.submit(true).unwrap();
    }
    app.input.set_text("half-typed");
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL))
        .await;
    let Some(ModalData::Picker(view)) = &app.overlay.modal else {
        panic!("history picker");
    };
    assert_eq!(view.items[0].label, "fix the lexer", "newest first");
    for ch in "parser".chars() {
        app.handle_key(key(KeyCode::Char(ch))).await;
    }
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.overlay.modal.is_none());
    assert_eq!(app.input.text(), "fix the parser");
    // The draft it replaced is still in history.
    assert!(app.input.history().iter().any(|text| text == "half-typed"));
}

#[cfg(unix)]
#[test]
fn the_external_editor_round_trips_the_draft() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("ed.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '%s edited\\n' \"$(cat \"$1\")\" > \"$1\"\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let edited = edit_in_editor(&script.display().to_string(), "draft").unwrap();
    assert_eq!(edited, "draft edited");
    assert!(edit_in_editor("false", "draft").is_err());
}

#[tokio::test]
async fn up_walks_back_through_every_prompt() {
    let (_dir, mut app) = test_app().await;
    for text in ["first", "second", "third"] {
        app.input.set_text(text);
        app.input.submit(true).unwrap();
    }
    for expected in ["third", "second", "first"] {
        app.handle_key(key(KeyCode::Up)).await;
        assert_eq!(app.input.text(), expected);
    }
    app.handle_key(key(KeyCode::Down)).await;
    assert_eq!(app.input.text(), "second");
}

#[tokio::test]
async fn typing_during_a_question_drafts_and_can_deny_with_that_message() {
    let (_dir, mut app) = test_app().await;
    let (reply, answer) = tokio::sync::oneshot::channel();
    let request = crate::policy::AskRequest {
        tool: "bash".into(),
        subject: "touch new.txt".into(),
        preview: None,
        rule: None,
        key: "bash\0touch new.txt".into(),
        call_id: String::new(),
        suggestion: None,
        session_rule: None,
    };
    app.show_permission_request(permission::PendingAsk {
        request,
        provenance: false,
        reply,
    });
    // Move the selection first, then type: the draft takes Enter back to
    // "no + send message" instead of silently allowing the highlighted item.
    app.handle_key(key(KeyCode::Down)).await;
    // Ordinary prose full of y and n lands in the prompt.
    for ch in "why not use the existing file".chars() {
        app.handle_key(key(KeyCode::Char(ch))).await;
    }
    assert!(app.overlay.pending_ask.is_some());
    assert_eq!(app.input.text(), "why not use the existing file");
    // With a draft, Enter's default is "no, and send my message".
    assert_eq!(
        app.permission_choices().last(),
        Some(&("3. No, and send my message as the reason".to_string(), true))
    );
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(
        answer.await.unwrap(),
        crate::policy::AskAnswer::DenyWithNote("why not use the existing file".into())
    );
    assert!(app.input.is_empty());
}

#[tokio::test]
async fn arrows_pick_the_session_pattern_and_later_matching_calls_skip_the_question() {
    let (_dir, mut app) = test_app().await;
    let facts = |command: &str| {
        crate::policy::CallFacts::new(
            "bash",
            false,
            &serde_json::json!({ "command": command }),
            std::path::Path::new("/w"),
        )
    };
    let (reply, answer) = tokio::sync::oneshot::channel();
    let request = crate::policy::AskRequest {
        tool: "bash".into(),
        subject: "cargo test -p a".into(),
        preview: None,
        rule: None,
        key: "bash\0cargo test -p a".into(),
        call_id: String::new(),
        suggestion: None,
        session_rule: crate::policy::SessionRule::for_call(&facts("cargo test -p a")),
    };
    app.show_permission_request(permission::PendingAsk {
        request,
        provenance: false,
        reply,
    });
    // The default is the fail-closed "no" (choice 2); Down reaches the session pattern.
    app.handle_key(key(KeyCode::Down)).await;
    assert!(app.permission_choices()[2].1);
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(
        answer.await.unwrap(),
        crate::policy::AskAnswer::AllowSession
    );

    // The agent side applies it (as `authorize::confirm` does).
    let permissions = &app.core().unwrap().permissions;
    permissions.allow_for_session(
        crate::policy::SessionRule::for_call(&facts("cargo test -p a")).unwrap(),
    );
    let (decision, layer) = permissions.decide_explained(&facts("cargo test -p b"));
    assert_eq!(decision, crate::policy::Decision::Allow);
    assert_eq!(layer, "session rule cargo test *");
    assert!(matches!(
        permissions.decide(&facts("cargo build")),
        crate::policy::Decision::Ask(_)
    ));

    app.run_command("/permissions rules").await;
    let shown = app.transcript_text();
    assert!(shown.contains("1. cargo test *"), "{shown}");
    app.run_command("/permissions forget 1").await;
    assert!(app.core().unwrap().permissions.session_rules().is_empty());
}

/// Freezes the slash-command contract: every command's summary, `/help`
/// usage, and which lines may run while a turn is in flight.
/// Regenerate after an intended change: `UPDATE_SNAPSHOTS=1 cargo test --lib slash_command_table`.
#[test]
fn slash_command_table_is_frozen() {
    let mut out = String::new();
    for command in COMMANDS {
        let (name, summary, usage) = (command.name, command.summary, command.usage());
        out.push_str(&format!(
            "/{name}\n  summary: {summary}\n  usage: {usage}\n"
        ));
    }
    out.push_str("\nruns during a turn:\n");
    let mut lines: Vec<String> = COMMANDS
        .iter()
        .map(|command| format!("/{}", command.name))
        .collect();
    lines.extend(
        [
            "/bonk distill",
            "/bonk apply",
            "/bonk the agent lied",
            "/permissions approve",
            "/permissions why",
            "/permissions rules",
            "/permissions forget 2",
            "/permissions yolo",
            "/trust confirm",
            "/trust",
            "/copy code",
            "/model x",
            "/talk audio selected.wav",
            "/talk video selected.mp4",
        ]
        .map(String::from),
    );
    for line in lines {
        out.push_str(&format!("  {line}: {}\n", runs_during_turn(&line)));
    }
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/slash_commands.txt");
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&path, &out).unwrap();
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap(), out);
}

#[test]
fn help_lists_every_command_once() {
    let help = help_text();
    let listed: Vec<&str> = help
        .lines()
        .skip(1)
        .take_while(|line| line.starts_with('/'))
        .flat_map(str::split_whitespace)
        .collect();
    let names: Vec<String> = COMMANDS.iter().map(|c| format!("/{}", c.name)).collect();
    assert_eq!(listed, names, "{help}");
}

#[tokio::test]
async fn a_permission_interrupting_transcript_search_keeps_the_full_request_visible() {
    let (_dir, mut app) = test_app().await;
    app.transcript.set_session(
        (0..45)
            .map(|i| render::Block::assistant(format!("history fixture {i}"), None))
            .collect(),
    );
    let mut screen = EmulatedScreen::new(90, 23);
    screen.frame(&mut app, "long transcript");
    app.transcript.scroll_home();
    app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::ALT))
        .await;
    app.handle_paste("history");
    screen.frame(&mut app, "search away from tail");
    assert!(!app.transcript.follow);
    let (reply, mut answer) = tokio::sync::oneshot::channel();
    app.show_permission_request(permission::PendingAsk {
        provenance: false,
        request: crate::policy::AskRequest {
            tool: "write".into(),
            subject: "fixture.txt".into(),
            preview: Some("+preview-must-stay-visible".into()),
            rule: None,
            key: String::new(),
            call_id: "example".into(),
            suggestion: None,
            session_rule: None,
        },
        reply,
    });
    screen.frame(&mut app, "permission interrupts search");
    let actual = screen.parser.screen().contents();
    assert!(app.transcript_search.is_none());
    assert!(actual.contains("+preview-must-stay-visible"), "{actual}");
    assert!(actual.contains("▸ 2. No"), "{actual}");
    assert!(matches!(
        answer.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn a_folded_match_survives_expansion_across_a_terminal_wrap() {
    let (_dir, mut app) = test_app().await;
    let preview = format!("{}VALIDARfim", "x".repeat(55));
    let mut screen = EmulatedScreen::new(60, 22);
    app.transcript.set_session(vec![render::Block::tool(
        Some("probe-search".into()),
        "read",
        "fixture.txt",
        render::ToolStatus::Ok,
        None,
        preview,
        None,
    )]);
    screen.frame(&mut app, "folded short terminal");
    app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::ALT))
        .await;
    app.handle_paste("VALIDAR");
    screen.frame(&mut app, "folded match");
    assert!(screen.parser.screen().contents().contains("1/1 · folded"));
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL))
        .await;
    screen.frame(&mut app, "match crosses a terminal wrap");
    let actual = screen.parser.screen().contents();
    assert!(actual.contains("[1/1]"), "{actual}");
    assert_eq!(
        app.transcript_search.as_ref().unwrap().fragments(),
        ["v", "alidar"]
    );
}

/// A fixture rendered once per keypress, through the actual crossterm backend.
#[tokio::test]
async fn transcript_search_keeps_drafts_and_expands_only_the_selected_tool() {
    use crate::ui::render::{Block, ToolStatus};
    let (_dir, mut app) = test_app().await;
    if std::env::var_os("TOTALITY_TRANSCRIPT_CAPTURE").is_some() {
        // Tests draw without color; captures show the real default palette.
        app.theme = Theme::bundled("default");
    }
    let mut blocks = vec![Block::user("Run the build and report the failure.")];
    blocks.extend((1..=14).map(|n| Block::assistant(format!("Build phase {n}"), None)));
    blocks.push(Block::tool(Some("call_0001".into()), "bash", "cargo test --workspace",
        ToolStatus::Error, Some(645),
        "Compiling totality\nrunning 147 tests\nchecking integration fixtures\nresolving dependency graph\nreading diagnostic context\nprinting compiler span\nerror[E0308]: expected u32, found String\ncomplete compiler trace",
        None));
    blocks.push(Block::tool(Some("call_0002".into()), "bash", "cargo test --doc",
        ToolStatus::Ok, Some(222),
        "test doctest_01 ... ok\ntest doctest_02 ... ok\ntest doctest_03 ... ok\nunrelated folded tail",
        None));
    blocks.extend((15..=30).map(|n| Block::assistant(format!("Build recap item {n}"), None)));
    app.transcript.set_session(blocks);
    let draft = "After that, summarize what changed.";
    app.input.set_text(draft);
    let enter = key(KeyCode::Enter);
    let find = KeyEvent::new(KeyCode::Char('/'), KeyModifiers::ALT);
    let prev = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
    let confirm = KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL);
    let expand = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
    let mut screen = EmulatedScreen::new(112, 23);
    screen.frame(&mut app, "before opening search");
    app.transcript.scroll_up(4);
    screen.frame(&mut app, "before search at a non-tail scroll");
    let origin = app.transcript.scroll;
    let initial = screen.parser.screen().contents();
    assert!(!app.transcript.follow);
    app.handle_key(find).await;
    for ch in "cargo test".chars() {
        app.handle_key(key(KeyCode::Char(ch))).await;
    }
    screen.frame(&mut app, "find command from a working draft");
    let first = app
        .transcript_search
        .as_ref()
        .and_then(transcript_search::Search::row)
        .unwrap();
    assert!(screen.parser.screen().contents().contains("[1/2]"));
    capture_terminal_cells(&screen, "find-command");
    app.handle_key(expand).await;
    screen.frame(&mut app, "expand the command whose heading matched");
    assert!(
        app.transcript
            .lines()
            .iter()
            .flat_map(|line| line.spans.iter())
            .any(|span| span.content.contains("expected u32, found String"))
    );

    app.handle_key(enter).await;
    screen.frame(&mut app, "next occurrence");
    let second = app
        .transcript_search
        .as_ref()
        .and_then(transcript_search::Search::row)
        .unwrap();
    assert!(second > first);
    app.handle_key(prev).await;
    screen.frame(&mut app, "previous occurrence");
    assert_eq!(
        app.transcript_search
            .as_ref()
            .and_then(transcript_search::Search::row),
        Some(first)
    );
    app.handle_key(key(KeyCode::Esc)).await;
    screen.frame(&mut app, "Esc restores original snapshot");
    assert_eq!(app.transcript.scroll, origin);
    assert!(!app.transcript.follow);
    assert_eq!(app.input.text(), draft);
    // A real terminal may retain styled blank cells outside the text. The
    // visible transcript and its viewport must still be the same.
    assert_eq!(
        screen
            .parser
            .screen()
            .contents()
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>(),
        initial.lines().map(str::trim_end).collect::<Vec<_>>()
    );

    app.handle_key(find).await;
    app.handle_event(Event::Paste("ERROR[E0308]".into())).await;
    screen.frame(&mut app, "error inside a folded tool matches the heading");
    let contents = screen.parser.screen().contents();
    assert!(contents.contains("[1/1 · folded]"), "{contents}");
    assert!(!contents.contains("expected u32"));
    capture_terminal_cells(&screen, "folded-match");
    app.handle_key(expand).await;
    screen.frame(&mut app, "expand only the matched tool");
    let contents = screen.parser.screen().contents();
    assert!(
        contents.contains("expected u32, found String"),
        "{contents}"
    );
    assert!(
        !app.transcript
            .lines()
            .iter()
            .flat_map(|line| line.spans.iter())
            .any(|span| span.content.contains("unrelated folded tail"))
    );
    capture_terminal_cells(&screen, "expanded-match");
    let target = app.transcript.scroll;
    app.handle_key(confirm).await;
    screen.frame(&mut app, "confirm retains the found viewport");
    assert!(app.transcript_search.is_none());
    assert_eq!(app.transcript.scroll, target);
    assert_eq!(app.input.text(), draft);
    // An immediate confirmation after a pasted query is still an input
    // batch, not necessarily two painted frames.
    app.handle_key(find).await;
    app.handle_event(Event::Paste("Build phase 1".into())).await;
    app.handle_key(key(KeyCode::Tab)).await;
    assert!(app.transcript_search.is_none());
    assert_eq!(app.input.text(), draft);
    assert_ne!(app.transcript.scroll, target);
    assert!(
        screen
            .parser
            .screen()
            .contents()
            .contains("expected u32, found String")
    );
}

fn capture_terminal_cells(screen: &EmulatedScreen, name: &str) {
    let Some(dir) = std::env::var_os("TOTALITY_TRANSCRIPT_CAPTURE") else {
        return;
    };
    let screen = screen.parser.screen();
    let (rows, columns) = screen.size();
    fn color(color: vt100::Color) -> serde_json::Value {
        match color {
            vt100::Color::Default => serde_json::Value::Null,
            vt100::Color::Idx(i) => serde_json::json!(i),
            vt100::Color::Rgb(r, g, b) => serde_json::json!([r, g, b]),
        }
    }
    let cells: Vec<_> = (0..rows.get())
        .map(|row| {
            (0..columns.get())
                .map(|column| {
                    let cell = screen.cell(row, column).unwrap();
                    serde_json::json!([
                        cell.contents(),
                        color(cell.fgcolor()),
                        color(cell.bgcolor()),
                        cell.bold(),
                        cell.inverse()
                    ])
                })
                .collect::<Vec<_>>()
        })
        .collect();
    std::fs::write(
        std::path::Path::new(&dir).join(format!("{name}.json")),
        serde_json::to_vec(&cells).unwrap(),
    )
    .unwrap();
}

fn decision_key() -> KeyEvent {
    KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT)
}

fn capture_decision(app: &mut App, name: &str) -> String {
    if std::env::var_os("TOT_DECISION_CAPTURE_DIR").is_some() {
        // Tests draw without color; captures show the real default palette.
        app.theme = Theme::bundled("default");
    }
    let mut screen = EmulatedScreen::new(104, 32);
    screen.frame(app, name);
    let rendered = screen.parser.screen();
    if let Some(dir) = std::env::var_os("TOT_DECISION_CAPTURE_DIR") {
        let mut rows = Vec::new();
        for row in 0..32 {
            let mut cells = Vec::new();
            for col in 0..104 {
                let cell = rendered.cell(row, col).unwrap();
                cells.push(serde_json::json!([
                    cell.contents(),
                    format!("{:?}", cell.fgcolor()),
                    format!("{:?}", cell.bgcolor()),
                    cell.bold(),
                    cell.inverse()
                ]));
            }
            rows.push(cells);
        }
        let file = std::path::PathBuf::from(dir).join(format!("{name}.json"));
        std::fs::write(file, serde_json::to_vec(&rows).unwrap()).unwrap();
    }
    rendered.contents()
}

#[tokio::test]
async fn contextual_plan_decision_shows_steps_and_keeps_draft() {
    let (_dir, mut app) = test_app().await;
    app.run_command("/plan").await;
    app.settle().await;
    app.core()
        .unwrap()
        .session
        .lock()
        .unwrap()
        .append(EntryKind::Custom(
            crate::session::CustomData::new("todo-state").with(
                "tasks",
                serde_json::json!([
                    "Find why a second save creates a duplicate.",
                    "Adjust the write path and add a regression test.",
                    "Run the project checks and review the diff."
                ]),
            ),
        ))
        .unwrap();
    app.refresh_plan();
    app.input.set_text("Follow-up draft I have not sent");
    let dock = capture_decision(&mut app, "01-plan-dock");
    assert!(dock.contains("Alt+D review decision"), "{dock}");

    app.handle_key(decision_key()).await;
    let panel = capture_decision(&mut app, "02-plan-review");
    assert!(panel.contains("second save creates a duplicate"), "{panel}");
    assert!(panel.contains("1. Keep reviewing"), "{panel}");
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(
        app.core().unwrap().permissions.mode(),
        crate::policy::PermissionMode::Plan
    );
    assert_eq!(app.input.text(), "Follow-up draft I have not sent");

    app.handle_key(decision_key()).await;
    capture_decision(&mut app, "02-plan-review");
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    app.settle().await;
    assert_eq!(
        app.core().unwrap().permissions.mode(),
        crate::policy::PermissionMode::Ask
    );
    assert!(
        !app.turn.turn_active,
        "approve restores tools; it does not send a turn"
    );
    assert_eq!(app.input.text(), "Follow-up draft I have not sent");
}

fn seed_decision_repo(app: &App) -> std::path::PathBuf {
    let cwd = app.cwd_path();
    crate::tools::git::init_repo(&cwd);
    assert!(crate::tools::git::git(&cwd, &["config", "core.hooksPath", ".git/no-hooks"]).ok);
    assert!(crate::tools::git::git(&cwd, &["commit", "--allow-empty", "-qm", "Initial"]).ok);
    std::fs::write(cwd.join("src-note.txt"), "Persist one entry per save.\n").unwrap();
    assert!(crate::tools::git::git(&cwd, &["add", "src-note.txt"]).ok);
    cwd
}

async fn complete_confirmed_git(app: &mut App) {
    tokio::time::timeout(Duration::from_secs(15), async {
        assert!(
            app.jobs.confirmed_git.is_some(),
            "an explicit confirmation was dispatched"
        );
        while app.jobs.confirmed_git.is_some() {
            let event = app.jobs.bg_rx.as_mut().unwrap().recv().await.unwrap();
            app.handle_bg(event).await;
        }
    })
    .await
    .expect("confirmed Git worker returned to the UI");
}

#[tokio::test]
async fn contextual_commit_decision_edits_then_rechecks_the_index() {
    if !crate::platform::testkit::git_available() {
        return;
    }
    let (_dir, mut app) = test_app().await;
    let cwd = seed_decision_repo(&app);
    let before = crate::tools::git::head(&cwd);
    app.run_command("/commit edit Fix duplicate saves").await;
    app.input.set_text("This chat draft stays here");
    app.handle_key(decision_key()).await;
    let shot = capture_decision(&mut app, "03-commit-review");
    assert!(
        shot.contains("Local branch: main") && shot.contains("src-note.txt"),
        "{shot}"
    );
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    let edit = capture_decision(&mut app, "04-commit-editor");
    assert!(edit.contains("Fix duplicate saves"), "{edit}");
    app.handle_event(Event::Paste(" safely".into())).await;
    app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL))
        .await;
    assert!(app.overlay.modal.is_none());
    assert_eq!(app.input.text(), "This chat draft stays here");
    assert_eq!(
        crate::tools::git::head(&cwd),
        before,
        "saving the message does not commit"
    );

    app.handle_key(decision_key()).await;
    let mut narrow = EmulatedScreen::new(32, 9);
    narrow.frame(&mut app, "too small");
    assert!(
        narrow
            .parser
            .screen()
            .contents()
            .contains("Resize to review")
    );
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(
        app.overlay.modal.is_some(),
        "invisible decision cannot be selected"
    );
    let edited = capture_decision(&mut app, "05-commit-edited");
    assert!(edited.contains("safely"));
    std::fs::write(cwd.join("src-note.txt"), "Staged content changed.\n").unwrap();
    assert!(crate::tools::git::git(&cwd, &["add", "src-note.txt"]).ok);
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    complete_confirmed_git(&mut app).await;
    assert_eq!(crate::tools::git::head(&cwd), before);
    assert!(app.transcript_text().contains("staged changes differ"));

    // A new message must not silently replace the stale snapshot.
    app.run_command("/commit edit Silently rebind the index")
        .await;
    let open = crate::tools::git::pending(&session_of(&app), "commit").unwrap();
    assert_ne!(open.get("message").unwrap(), "Silently rebind the index");
    app.run_command("/commit cancel").await;
    app.run_command("/commit edit Fix duplicate saves").await;
    app.handle_key(decision_key()).await;
    capture_decision(&mut app, "03-commit-review");
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    complete_confirmed_git(&mut app).await;
    assert_ne!(
        crate::tools::git::head(&cwd),
        before,
        "explicit choice commits the unchanged index"
    );
    assert_eq!(app.input.text(), "This chat draft stays here");
}

#[tokio::test]
async fn commit_decision_stays_bound_to_its_branch_even_when_heads_match() {
    if !crate::platform::testkit::git_available() {
        return;
    }
    let (_dir, mut app) = test_app().await;
    let cwd = seed_decision_repo(&app);
    let before = crate::tools::git::head(&cwd);
    app.run_command("/commit edit Keep changes on main").await;
    assert!(crate::tools::git::git(&cwd, &["checkout", "-b", "other"]).ok);
    assert_eq!(crate::tools::git::head(&cwd), before);
    // Opening after the switch must not relabel the old preview as "other".
    app.handle_key(decision_key()).await;
    let mut screen = EmulatedScreen::new(104, 32);
    screen.frame(&mut app, "recorded commit branch");
    assert!(
        screen
            .parser
            .screen()
            .contents()
            .contains("Local branch: main")
    );
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    complete_confirmed_git(&mut app).await;
    assert_eq!(crate::tools::git::head(&cwd), before);
    assert!(app.transcript_text().contains("branch differs"));
    assert!(crate::tools::git::git(&cwd, &["checkout", "--detach", "HEAD"]).ok);
    app.run_command("/commit confirm").await;
    complete_confirmed_git(&mut app).await;
    assert_eq!(crate::tools::git::head(&cwd), before);
    assert!(crate::tools::git::git(&cwd, &["checkout", "main"]).ok);
    app.run_command("/commit confirm").await;
    complete_confirmed_git(&mut app).await;
    assert_ne!(crate::tools::git::head(&cwd), before);
}

#[tokio::test]
async fn reopened_commit_decision_never_substitutes_the_live_index_for_its_stat() {
    if !crate::platform::testkit::git_available() {
        return;
    }
    let (_dir, mut app) = test_app().await;
    let cwd = seed_decision_repo(&app);
    app.run_command("/commit edit Keep the reviewed file").await;
    let original = crate::tools::git::pending(&session_of(&app), "commit").unwrap();
    assert!(crate::tools::git::git(&cwd, &["mv", "src-note.txt", "another-file.txt"]).ok);
    assert!(crate::tools::git::git(&cwd, &["checkout", "-b", "other"]).ok);

    app.handle_key(decision_key()).await;
    let mut screen = EmulatedScreen::new(104, 32);
    screen.frame(&mut app, "reopened frozen preview");
    let shown = screen.parser.screen().contents();
    assert!(
        shown.contains("Local branch: main") && shown.contains("src-note.txt"),
        "{shown}"
    );
    assert!(!shown.contains("another-file.txt"), "{shown}");
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    screen.frame(&mut app, "message editor for old preview");
    app.handle_event(Event::Paste(" revised".into())).await;
    app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL))
        .await;
    assert_eq!(
        crate::tools::git::pending(&session_of(&app), "commit").unwrap(),
        original
    );
    assert!(app.transcript_text().contains("branch differs"));

    // Returning to the old branch alone is insufficient. Ctrl+S/commit must
    // still reject an index that no longer matches what the screen showed.
    assert!(crate::tools::git::git(&cwd, &["checkout", "main"]).ok);
    app.run_command("/commit edit Different file").await;
    assert_eq!(
        crate::tools::git::pending(&session_of(&app), "commit").unwrap(),
        original
    );
    assert!(app.transcript_text().contains("staged changes differ"));
    // Legacy records must neither borrow the current stat nor allow mutation.
    let mut legacy = original.clone();
    legacy.remove("staged_stat");
    session_of(&app)
        .append(EntryKind::Custom(crate::session::CustomData {
            kind: crate::tools::git::PENDING_KIND.into(),
            payload: legacy.clone(),
        }))
        .unwrap();
    let before = crate::tools::git::head(&cwd);
    app.run_command("/commit confirm").await;
    complete_confirmed_git(&mut app).await;
    app.run_command("/commit edit Borrow current files").await;
    assert_eq!(crate::tools::git::head(&cwd), before);
    assert_eq!(
        crate::tools::git::pending(&session_of(&app), "commit").unwrap(),
        legacy
    );
    let text = crate::tools::git::pending_commit_preview(&legacy);
    assert!(text.contains("snapshot not recorded") && !text.contains("another-file.txt"));
}

#[tokio::test]
async fn short_decision_paging_reaches_every_preview_row_in_both_directions() {
    use crate::ui::decision::{DecisionModal, PendingDecision};
    let (_dir, mut app) = test_app().await;
    let rows: Vec<_> = (1..=18).map(|i| format!("staged-item-{i:02}")).collect();
    let view = DecisionModal::new(PendingDecision::Commit(Default::default()), rows.join("\n"));
    app.overlay.modal = Some(ModalData::Decision(Box::new(view)));
    let mut screen = EmulatedScreen::new(80, 16); // one visible preview row
    screen.frame(&mut app, "first row");
    assert!(screen.parser.screen().contents().contains(&rows[0]));
    for (keycode, expected) in [
        (KeyCode::PageDown, rows[1..].iter().collect::<Vec<_>>()),
        (
            KeyCode::PageUp,
            rows[..rows.len() - 1].iter().rev().collect(),
        ),
    ] {
        for row in expected {
            app.handle_key(key(keycode)).await;
            screen.frame(&mut app, "scroll by the visible height");
            assert!(
                screen.parser.screen().contents().contains(row.as_str()),
                "{row}"
            );
        }
    }
}

#[tokio::test]
async fn contextual_pr_decisions_render_destination_and_cancel_without_dispatch() {
    let (_dir, mut app) = test_app().await;
    let action = crate::tools::pr::ACTION;
    for (name, payload, expected) in [
        (
            "06-pr-review",
            serde_json::json!({
                "action": action, "op": "draft", "title": "Fix duplicate saves",
                "branch": "fix/duplicate-saves", "base": "main", "remote": "origin",
                "head": "fixture-never-push", "body": "Only one entry should survive a retry."
            }),
            "fix/duplicate-saves -> main (push to origin)",
        ),
        (
            "07-comment-review",
            serde_json::json!({
                "action": action, "op": "comment", "number": "42", "body": "The regression test passes.",
                "url": "https://github.com/exact-upstream/totality/pull/42"
            }),
            "https://github.com/exact-upstream/totality/pull/42",
        ),
    ] {
        app.core()
            .unwrap()
            .session
            .lock()
            .unwrap()
            .append(EntryKind::Custom(crate::session::CustomData {
                kind: crate::tools::git::PENDING_KIND.into(),
                payload: payload.as_object().unwrap().clone(),
            }))
            .unwrap();
        app.handle_key(decision_key()).await;
        let shot = capture_decision(&mut app, name);
        assert!(shot.contains(expected), "{shot}");
        app.handle_key(key(KeyCode::Esc)).await;
        assert!(
            crate::tools::git::pending(&app.core().unwrap().session.lock().unwrap(), action)
                .is_some()
        );
        app.handle_key(decision_key()).await;
        capture_decision(&mut app, name);
        app.handle_key(key(KeyCode::Down)).await;
        app.handle_key(key(KeyCode::Down)).await;
        app.handle_key(key(KeyCode::Enter)).await;
        assert!(
            crate::tools::git::pending(&app.core().unwrap().session.lock().unwrap(), action)
                .is_none()
        );
    }
}

#[tokio::test]
async fn contextual_decision_refuses_replaced_pending_action() {
    let (_dir, mut app) = test_app().await;
    let append = |app: &App, body: &str| {
        app.core()
            .unwrap()
            .session
            .lock()
            .unwrap()
            .append(EntryKind::Custom(
                crate::session::CustomData::new(crate::tools::git::PENDING_KIND)
                    .with("action", crate::tools::pr::ACTION)
                    .with("op", "comment")
                    .with("number", "42")
                    .with("body", body),
            ))
            .unwrap();
    };
    append(&app, "Original comment.");
    app.handle_key(decision_key()).await;
    capture_decision(&mut app, "08-stale-review");
    app.handle_key(key(KeyCode::Down)).await;
    append(&app, "Replacement comment.");
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.overlay.modal.is_none());
    assert!(app.notice.as_ref().unwrap().0.contains("decision changed"));
    assert_eq!(
        crate::tools::git::pending(
            &app.core().unwrap().session.lock().unwrap(),
            crate::tools::pr::ACTION
        )
        .unwrap()
        .get("body")
        .unwrap(),
        "Replacement comment."
    );
}

#[tokio::test]
async fn a_turn_whose_task_dies_closes_its_channel() {
    let (_dir, mut app) = test_app().await;
    app.turn.turn_active = true;
    app.input.set_text("later task");
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::ALT))
        .await;
    app.finish_turn(Some(TurnOutcome::ok(TurnStatus::Done)));
    assert!(app.turn.turn_active, "the queued prompt started a turn");
    let mut events = app.turn.agent_rx.take().unwrap();
    let task = app.turn.agent_task.take().unwrap();
    task.abort();
    let _ = task.await;
    // The event loop ends the turn when the channel closes; the reviewer
    // must not be what keeps it open.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while events.recv().await.is_some() {}
    })
    .await
    .expect("the channel closes");
}

#[tokio::test]
async fn only_a_plain_y_confirms_a_mode_that_stops_asking() {
    use crate::policy::PermissionMode;
    let (_dir, mut app) = test_app().await;
    for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
        app.overlay.pending_mode_confirm = Some(PermissionMode::Yolo);
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), modifiers))
            .await;
        assert_eq!(app.overlay.pending_mode_confirm, None);
        assert_eq!(app.core().unwrap().permissions.mode(), PermissionMode::Ask);
    }
    app.overlay.pending_mode_confirm = Some(PermissionMode::Yolo);
    app.handle_key(key(KeyCode::Char('y'))).await;
    assert_eq!(app.core().unwrap().permissions.mode(), PermissionMode::Yolo);
}

#[tokio::test]
async fn the_permission_setting_switches_plan_mode_now() {
    use crate::policy::PermissionMode;
    let (_dir, mut app) = test_app().await;
    app.run_command("/settings permissions.mode plan").await;
    app.settle().await;
    assert_eq!(app.core().unwrap().permissions.mode(), PermissionMode::Plan);
    assert_eq!(app.config.permissions.mode, PermissionMode::Plan);
    let writes = |app: &App| {
        let core = app.core().unwrap();
        core.surface.tools.iter().any(|tool| tool.name() == "write")
    };
    assert!(!writes(&app), "plan mode hides the writing tools");
    app.run_command("/settings permissions.mode normal").await;
    app.settle().await;
    assert_eq!(app.core().unwrap().permissions.mode(), PermissionMode::Ask);
    assert!(writes(&app));
}

#[tokio::test]
async fn permission_setting_failed_save_reports_session_only_and_keeps_disk() {
    use crate::policy::PermissionMode;
    let (_dir, mut app) = test_app().await;
    let path = app.core().unwrap().paths.config_file();
    Config::save_key(
        &path,
        "permissions.mode",
        Some("normal".to_owned().into()),
        false,
    )
    .unwrap();
    let before = std::fs::read(&path).unwrap();
    app.run_command("/settings permissions.mode plan").await;
    assert!(app.jobs.switching.is_some());
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.with_file_name("config.toml.edit.lock"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&lock).unwrap();
    app.settle().await;
    assert_eq!(app.core().unwrap().permissions.mode(), PermissionMode::Plan);
    assert_eq!(app.config.permissions.mode, PermissionMode::Plan);
    assert!(!tool_names(&app).contains(&"write"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let (notice, role, _) = app.notice.as_ref().unwrap();
    assert!(notice.contains("for this session; not saved"), "{notice}");
    assert_eq!(*role, Role::Warning);
    fs2::FileExt::unlock(&lock).unwrap();
    app.run_command("/settings permissions.mode accept-edits")
        .await;
    app.settle().await;
    assert_eq!(
        app.core().unwrap().permissions.mode(),
        PermissionMode::AcceptEdits
    );
    assert!(tool_names(&app).contains(&"write"));
    let saved: toml::Value = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(saved["permissions"]["mode"].as_str(), Some("accept-edits"));
}

#[tokio::test]
async fn a_dash_restores_settings_that_have_their_own_command() {
    let (_dir, mut app) = test_app().await;
    let default = Config::builtin();
    app.run_command("/settings ui.theme light").await;
    assert_eq!(app.theme.name, "light");
    app.run_command("/settings ui.theme -").await;
    assert_eq!(app.config.ui.theme, default.ui.theme);
    assert_ne!(app.theme.name, "light");
    app.run_command("/settings default_profile strict").await;
    app.settle().await;
    assert_eq!(app.config.profile_name(), "strict");
    app.run_command("/settings default_profile -").await;
    app.settle().await;
    assert_eq!(app.config.profile_name(), default.profile_name());
    // The running model stays until the next launch; the saved choice goes.
    let file = app.core().unwrap().paths.config_file();
    let value = Some(toml::Value::String("pinned".into()));
    Config::save_key(&file, "model.model", value, false).unwrap();
    app.run_command("/settings model.model -").await;
    app.settle().await;
    assert!(!std::fs::read_to_string(&file).unwrap().contains("pinned"));
    assert_eq!(app.config.model.model, "m");
}

#[tokio::test]
async fn talk_mode_is_the_same_session_and_never_opens_a_microphone_on_entry() {
    let (_dir, mut app) = test_app().await;
    let session_id = session_of(&app).id.clone();
    let entries = session_of(&app).tree.len();
    app.input.set_text("/talk");
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.talk.enabled);
    assert!(!app.talk_media.active());
    assert!(!app.turn.turn_active);

    assert!(app.overlay.modal.is_none());
    let mut screen = EmulatedScreen::new(110, 30);
    screen.frame(&mut app, "talk opened");
    let shown = screen.parser.screen().contents();
    assert!(shown.contains("CONVERSATION"), "{shown}");
    assert!(shown.contains("How can I help?"), "{shown}");
    assert!(shown.contains("Share vision"), "{shown}");
    screen.resize(50, 22);
    app.handle_event(Event::Resize(50, 22)).await;
    screen.frame(&mut app, "talk narrow");

    // Inspect narrow rendering above; expand so the full guarded action
    // and its consent copy can be displayed before exercising the menu.
    screen.resize(110, 30);
    app.handle_event(Event::Resize(110, 30)).await;
    screen.frame(&mut app, "talk wide again");
    // No chord is needed to discover voice, skip setup and return to chat.
    app.handle_key(key(KeyCode::Enter)).await;
    screen.frame(&mut app, "visible voice action");
    let Some(ModalData::Picker(p)) = &app.overlay.modal else {
        panic!("actions")
    };
    assert_eq!(p.selected_label().as_deref(), Some("Set up voice"));
    assert!(p.consent_visible());
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(!app.talk_media.active());
    assert!(app.talk_setup_background());
    app.handle_key(key(KeyCode::Esc)).await;
    app.input.set_text("Keep this draft 🐾");
    app.handle_key(key(KeyCode::Tab)).await;
    app.handle_key(key(KeyCode::End)).await;
    screen.frame(&mut app, "visible return-to-chat action");
    let Some(ModalData::Picker(p)) = &app.overlay.modal else {
        panic!("actions")
    };
    assert_eq!(p.selected_label().as_deref(), Some("Return to chat"));
    assert!(p.consent_visible());
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(!app.turn.turn_active);
    assert!(!app.talk.enabled);
    assert_eq!(app.input.text(), "Keep this draft 🐾");
    assert_eq!(session_of(&app).id, session_id);
    assert_eq!(session_of(&app).tree.len(), entries);
    screen.frame(&mut app, "back to chat, same session");
    assert!(!screen.parser.screen().contents().contains("HARNESS"));
}

#[tokio::test]
async fn omni_settings_update_only_transport_and_keep_shared_core_state() {
    let (_dir, mut app) = test_app().await;
    // Force the immutable snapshot path by retaining a reference to the
    // original core, as a background holder may do. No real device is open.
    let old = app.core().unwrap().clone();
    let old_omni = toml::Value::try_from(&old.config.omni).unwrap();
    let session_id = session_of(&app).id.clone();
    let entries = session_of(&app).tree.len();
    let old_mode = old.permissions.mode();
    old.window.window_notice_sent.call_once(|| {});
    old.window
        .server_window
        .store(12345, std::sync::atomic::Ordering::Relaxed);
    let original_prompt = old.system_prompt.clone();
    let original_specs = old.surface.tool_specs_json.clone();
    let original_skills = app.completion.completion_sources.skills.clone();
    // UI-only working state is not overwritten by an Omni-only update.
    app.config.ui.bell = !old.config.ui.bell;
    let ui_bell = app.config.ui.bell;
    let fields = [
        ("omni.protocol", "llama_cpp"),
        ("omni.endpoint", "https://voice.example.invalid/v1"),
        ("omni.api_key", "private-fixture-key"),
        ("omni.reference_audio", "fixture.wav"),
        ("omni.input_device", "Fixture microphone"),
        ("omni.output_device", "Fixture speaker"),
        ("omni.output_audio", "false"),
        ("omni.response_language", "pt-BR"),
        ("omni.remote_endpoint", "https://voice.example.invalid/v1"),
        ("omni.allow_remote", "true"),
        ("omni.limit_live_duration", "true"),
        ("omni.max_audio_seconds", "41"),
    ];
    for (key, value) in fields {
        let setting = crate::settings::find(key).unwrap();
        assert_eq!(setting.apply, crate::settings::Apply::Omni);
        let expected = crate::settings::parse(setting, value, &app.config).unwrap();
        app.run_command(&format!("/settings {key} {value}")).await;
        assert_eq!(
            crate::settings::current(&app.config, setting),
            expected,
            "{key} did not apply; notice: {:?}",
            app.notice
        );
        assert!(
            Config::file_sets_key(&old.paths.config_file(), key),
            "{key} did not persist; notice: {:?}",
            app.notice
        );
        let current = app.core().unwrap();
        assert_eq!(
            toml::Value::try_from(&current.config.omni).unwrap(),
            toml::Value::try_from(&app.config.omni).unwrap()
        );
        assert!(Arc::ptr_eq(&current.model.provider, &old.model.provider));
        assert!(Arc::ptr_eq(&current.session, &old.session));
        assert!(Arc::ptr_eq(&current.permissions, &old.permissions));
        assert!(Arc::ptr_eq(&current.mcp, &old.mcp));
        assert!(Arc::ptr_eq(&current.provenance, &old.provenance));
        assert!(Arc::ptr_eq(&current.artifacts, &old.artifacts));
        assert!(Arc::ptr_eq(
            &current.window.window_cache,
            &old.window.window_cache
        ));
        assert!(Arc::ptr_eq(
            &current.window.usage_check,
            &old.window.usage_check
        ));
        assert!(Arc::ptr_eq(
            &current.window.server_window,
            &old.window.server_window
        ));
        assert!(Arc::ptr_eq(&current.gate_errors, &old.gate_errors));
        assert!(Arc::ptr_eq(&current.steering, &old.steering));
        assert!(current.window.window_notice_sent.is_completed());
        assert_eq!(current.permissions.mode(), old_mode);
        assert_eq!(current.system_prompt, original_prompt);
        assert_eq!(current.surface.tool_specs_json, original_specs);
        assert_eq!(app.config.ui.bell, ui_bell);
        assert_eq!(app.completion.completion_sources.skills, original_skills);
        assert_eq!(session_of(&app).id, session_id);
        assert_eq!(session_of(&app).tree.len(), entries);
        assert!(!app.turn.turn_active && !app.talk_media.active());
    }
    assert_eq!(toml::Value::try_from(&old.config.omni).unwrap(), old_omni);
    let file = app.core().unwrap().paths.config_file();
    let saved: toml::Value = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(
        saved["omni"],
        toml::Value::try_from(&app.config.omni).unwrap()
    );
    assert!(crate::agent::omni::availability(app.core().unwrap()).is_ok());
    // Existing key binding forbids sending that key to an altered endpoint.
    let before = std::fs::read(&file).unwrap();
    app.run_command("/settings omni.endpoint https://other.example.invalid/v1")
        .await;
    assert_eq!(std::fs::read(&file).unwrap(), before);
    assert_eq!(app.config.omni.endpoint, "https://voice.example.invalid/v1");
    // Do not accept Omni edits while an ordinary asynchronous switch is pending.
    app.jobs.switching = Some(Switch::Model("another".into()));
    app.run_command("/settings omni.protocol disabled").await;
    assert_eq!(std::fs::read(&file).unwrap(), before);
    assert_eq!(
        app.config.omni.protocol,
        crate::config::OmniProtocol::LlamaCpp
    );
}

#[tokio::test]
async fn omni_setup_typed_command_does_not_refresh_filesystem_completions() {
    let (_dir, mut app) = test_app().await;
    let paths = app.core().unwrap().paths.clone();
    let before = std::fs::read(paths.config_file()).ok();
    let original = app.completion.completion_sources.skills.clone();
    std::fs::create_dir_all(paths.skills_dir()).unwrap();
    std::fs::write(
        paths.skills_dir().join("omni-setup-refresh-fixture.md"),
        "---\nname: omni-setup-refresh-fixture\ndescription: added after startup\n---\nBody\n",
    )
    .unwrap();
    app.input.set_text("/talk setup");
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.talk_setup_background());
    assert_eq!(app.completion.completion_sources.skills, original);
    assert_eq!(std::fs::read(paths.config_file()).ok(), before);
    assert!(!app.turn.turn_active && !app.talk_media.active());
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.talk.enabled && app.overlay.modal.is_none());
    // Saving the protocol uses the normal validated settings path, but the
    // common slash-command footer still must not do another discovery scan.
    app.run_command("/talk setup llama_cpp").await;
    assert_eq!(
        app.config.omni.protocol,
        crate::config::OmniProtocol::LlamaCpp
    );
    assert_eq!(app.completion.completion_sources.skills, original);
    assert!(!app.turn.turn_active && !app.talk_media.active());
}

#[tokio::test]
async fn omni_setup_explicit_choice_cancel_keeps_draft_session_and_other_settings() {
    let (_dir, mut app) = test_app().await;
    let file = app.core().unwrap().paths.config_file();
    let before = std::fs::read(&file).ok();
    let prior = toml::Value::try_from(&app.config.omni).unwrap();
    let session = session_of(&app).id.clone();
    let entries = session_of(&app).tree.len();
    let draft = "Preserve 🐾 this draft";
    app.input.set_text(draft);
    app.command_talk();
    let setup = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT);
    app.handle_key(setup).await;
    let Some(ModalData::Picker(p)) = &app.overlay.modal else {
        panic!("Omni setup picker");
    };
    assert_eq!(p.command, "talk-setup");
    assert!(p.title.contains("127.0.0.1"));
    assert!(p.subtitle.contains("/settings omni"));
    assert_eq!(p.selected_label().as_deref(), Some("disabled"));
    let mut screen = EmulatedScreen::new(110, 32);
    screen.frame(&mut app, "Omni setup focused");
    let shown = screen.parser.screen().contents();
    assert!(shown.contains("Omni setup"), "{shown}");
    assert!(shown.contains("CONVERSATION"), "{shown}");
    assert!(shown.contains("llama_cpp"), "{shown}");
    assert!(app.talk_setup_background());
    assert!(!app.talk_compact(), "setup stays noninteractive");
    app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT))
        .await;
    assert!(!app.talk_media.active());
    app.handle_key(key(KeyCode::Esc)).await;
    assert_eq!(std::fs::read(&file).ok(), before);
    assert_eq!(app.input.text(), draft);
    assert!(app.talk.enabled && app.overlay.modal.is_none());

    app.handle_key(setup).await;
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(
        app.core().unwrap().config.omni.protocol,
        crate::config::OmniProtocol::LlamaCpp
    );
    let persisted: toml::Value = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(persisted["omni"]["protocol"].as_str(), Some("llama_cpp"));
    let mut expected = prior;
    expected["protocol"] = toml::Value::String("llama_cpp".into());
    assert_eq!(toml::Value::try_from(&app.config.omni).unwrap(), expected);
    assert_eq!(app.input.text(), draft);
    assert!(app.talk.enabled && app.overlay.modal.is_none());
    assert!(!app.turn.turn_active && !app.talk_media.active());
    assert_eq!(session_of(&app).id, session);
    assert_eq!(session_of(&app).tree.len(), entries);

    app.run_command("/talk setup disabled").await;
    assert_eq!(
        app.config.omni.protocol,
        crate::config::OmniProtocol::Disabled
    );
    app.run_command("/settings omni").await;
    let Some(ModalData::Settings(view)) = &app.overlay.modal else {
        panic!("Omni settings");
    };
    assert_eq!(view.selected_row().unwrap().key, "omni.protocol");
    assert_eq!(
        view.rows
            .iter()
            .filter(|row| row.key.starts_with("omni."))
            .count(),
        12
    );
    assert_eq!(app.input.text(), draft);
}

#[tokio::test]
async fn omni_setup_does_not_disclose_or_authorize_an_invalid_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::builtin();
    config.model.endpoint = model_endpoint(&["m"]).await;
    config.model.model = "m".into();
    config.omni.endpoint =
        "https://user:secret-fixture@remote.example.invalid/path?q=secret".into();
    config.omni.allow_remote = false;
    let runtime = runtime_no_session(config, project_paths(dir.path())).await;
    let mut app = App::new(runtime, ui_options()).unwrap();
    app.run_command("/talk setup").await;
    let Some(ModalData::Picker(p)) = &app.overlay.modal else {
        panic!("Omni setup");
    };
    assert!(p.title.contains("invalid endpoint"));
    assert!(!p.title.contains("secret"));
    app.handle_key(key(KeyCode::Down)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(!app.config.omni.allow_remote);
    assert!(app.config.omni.remote_endpoint.is_empty());
    assert!(crate::agent::omni::availability(app.core().unwrap()).is_err());
    assert!(!app.turn.turn_active && !app.talk_media.active());
    app.begin_ui_turn("fixture turn");
    app.command_talk_setup();
    assert!(app.overlay.modal.is_none());
    assert!(app.turn.turn_active);
}

#[tokio::test]
async fn direct_talk_file_names_approved_remote_before_decoding_without_connecting() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::builtin();
    config.model.endpoint = model_endpoint(&["m"]).await; // ordinary HTTP stays on the loopback stub
    config.model.model = "m".into();
    config.omni.protocol = crate::config::OmniProtocol::MiniCpm;
    config.omni.output_audio = false;
    config.omni.allow_remote = true;
    config.omni.endpoint = "https://voice.example.invalid/service".into();
    config.omni.remote_endpoint = config.omni.endpoint.clone();
    let runtime = runtime_no_session(config, project_paths(dir.path())).await;
    let mut app = App::new(runtime, ui_options()).unwrap();
    for mode in ["audio", "video"] {
        app.run_command(&format!("/talk {mode} missing-local-fixture"))
            .await;
        let (notice, role, _) = app.notice.as_ref().expect("pre-decode notice");
        assert_eq!(*role, Role::Warning);
        assert!(notice.starts_with("To https://voice.example.invalid"));
        assert!(notice.contains("may retain media"));
        assert!(!app.turn.turn_active);
        app.run_command("/chat").await;
    }
}

#[tokio::test]
async fn talk_prompt_advertises_only_this_backends_inputs() {
    for (protocol, expected) in [
        (crate::config::OmniProtocol::Disabled, "Write a message"),
        (
            crate::config::OmniProtocol::LlamaCpp,
            "Write a realtime message",
        ),
        (crate::config::OmniProtocol::MiniCpm, "Write a message"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::builtin();
        config.model.endpoint = model_endpoint(&["m"]).await;
        config.model.model = "m".into();
        config.omni.protocol = protocol;
        config.omni.output_audio = false;
        let runtime = runtime_no_session(config, project_paths(dir.path())).await;
        let mut app = App::new(runtime, ui_options()).unwrap();
        app.command_talk();
        let mut screen = EmulatedScreen::new(54, 12);
        screen.frame(&mut app, "portable talk input");
        let shown = screen.parser.screen().contents();
        assert!(shown.contains(expected), "{shown}");
        if protocol == crate::config::OmniProtocol::Disabled {
            assert!(shown.contains("Text chat"), "{shown}");
        }
        if !crate::media::audio::AUDIO_FEATURE_ENABLED {
            assert!(!shown.contains("Start microphone"), "{shown}");
        }
        assert!(!app.turn.turn_active && !app.talk_media.active());
    }
}

#[tokio::test]
async fn talk_mode_keeps_permission_modal_and_disallows_uncommitted_steering() {
    let (_dir, mut app) = test_app().await;
    app.command_talk();
    app.begin_ui_turn("Voice input");
    app.turn.omni_turn = true;
    app.handle_agent_event(AgentEvent::ToolStarted {
        call_id: "tool-1".into(),
        name: "bash".into(),
        summary: "cargo test".into(),
    });
    app.input.set_text("Next instruction");
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.input.text(), "Next instruction");
    assert!(app.core().unwrap().queued_steering().is_empty());
    app.input.set_text("");
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.talk_setup_background());

    let (reply, answer) = tokio::sync::oneshot::channel();
    app.show_permission_request(permission::PendingAsk {
        request: crate::policy::AskRequest {
            tool: "bash".into(),
            subject: "cargo test".into(),
            preview: Some("full-preview-not-a-compact-tool-summary".into()),
            rule: None,
            key: String::new(),
            call_id: "tool-1".into(),
            suggestion: None,
            session_rule: None,
        },
        provenance: false,
        reply,
    });
    let mut screen = EmulatedScreen::new(95, 25);
    screen.frame(&mut app, "talk permission visible");
    let shown = screen.parser.screen().contents();
    assert!(shown.contains("cargo test"), "{shown}");
    assert!(
        shown.contains("full-preview-not-a-compact-tool-summary"),
        "{shown}"
    );
    assert!(shown.contains("1. Yes"), "{shown}");
    assert!(shown.contains("WAITING FOR YOU"), "{shown}");
    screen.resize(54, 12);
    app.handle_event(Event::Resize(54, 12)).await;
    screen.frame(&mut app, "narrow talk permission target and keys");
    let narrow = screen.parser.screen().contents();
    assert!(narrow.contains("cargo test"), "{narrow}");
    assert!(narrow.contains("Esc deny"), "{narrow}");
    app.tick_timers(true);
    assert!(!app.tick_timers(true), "static gate should not repaint");
    let spinner = app.spinner;
    app.notice = Some((
        "expired".into(),
        Role::Muted,
        Instant::now() - Duration::from_secs(9),
    ));
    assert!(app.tick_timers(true), "notices must still expire");
    assert_eq!(spinner, app.spinner);
    screen.resize(95, 25);
    app.handle_event(Event::Resize(95, 25)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(answer.await.unwrap(), crate::policy::AskAnswer::Deny);
    assert!(app.talk.enabled);
    screen.frame(&mut app, "talk view returns after approval");
    assert!(screen.parser.screen().contents().contains("HARNESS"));
    // A user can leave the view during an in-flight turn without replacing
    // its session/task. Cancellation still routes through ordinary controls.
    app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT))
        .await;
    assert!(!app.talk.enabled);
    assert!(app.turn.turn_active);
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.turn.turn_cancel.is_cancelled());
}

/// A paired rendering benchmark for the hidden-transcript optimization.
/// Uses real project documentation as deltas; the baseline performs the
/// redundant Markdown/cell preparation that chat normally requires before
/// painting exactly the same compact talk panel.
#[tokio::test]
#[ignore = "manual paired TUI performance measurement"]
async fn profile_talk_hidden_transcript_cost() {
    let (_dir, mut app) = test_app().await;
    app.command_talk();
    let markdown: Vec<String> = include_str!("../../../ARCHITECTURE.md")
        .lines()
        .take(180)
        .map(|line| format!("{line}\n"))
        .collect();
    assert!(markdown.len() >= 100);
    let mut baseline = Vec::new();
    let mut optimized = Vec::new();
    let mut canonical_frame = None;

    // Alternate order, reuse the exact runtime and viewport, and compare
    // resulting cells. Only the preparation step changes.
    for pair in 0..3 {
        for hidden_prepare in if pair % 2 == 0 {
            [true, false]
        } else {
            [false, true]
        } {
            app.transcript.set_session(Vec::new());
            app.begin_ui_turn("Read the project architecture");
            app.turn.turn_started = None; // fixed elapsed display
            let mut terminal = Terminal::new(TestBackend::new(104, 32)).unwrap();
            let mut samples = Vec::with_capacity(markdown.len());
            for delta in &markdown {
                app.handle_agent_event(AgentEvent::TextDelta(delta.clone()));
                let start = Instant::now();
                if hidden_prepare {
                    app.transcript.set_viewport(24);
                    app.transcript.prepare(104, &app.theme, false);
                }
                app.draw_frame(&mut terminal).unwrap();
                samples.push(start.elapsed().as_nanos());
            }
            let frame = crate::ui::buffer_text(&terminal);
            if let Some(expected) = &canonical_frame {
                assert_eq!(
                    &frame, expected,
                    "optimization must not change any painted cell"
                );
            } else {
                canonical_frame = Some(frame);
            }
            if hidden_prepare {
                baseline.extend(samples);
            } else {
                optimized.extend(samples);
            }
        }
    }
    baseline.sort_unstable();
    optimized.sort_unstable();
    let percentile = |samples: &[u128], p: usize| samples[(samples.len() - 1) * p / 100];
    println!(
        "talk paired paint samples={} each: baseline p50={}us p95={}us; optimized p50={}us p95={}us; exact final frame",
        baseline.len(),
        percentile(&baseline, 50) / 1_000,
        percentile(&baseline, 95) / 1_000,
        percentile(&optimized, 50) / 1_000,
        percentile(&optimized, 95) / 1_000,
    );
}

#[tokio::test]
async fn normal_queued_followup_keeps_its_text_provider_after_talk_view_switch() {
    let (_dir, mut app) = test_app().await;
    // This is the ordinary text provider. A separately selected Omni endpoint
    // would route data elsewhere if an automatic queue dispatch consulted
    // the newly opened talk view.
    let original_provider = app.core().unwrap().model.provider.clone();
    app.begin_ui_turn("normal text turn");
    app.queue_follow_up("existing text followup".into());
    app.command_talk();
    assert!(app.talk.enabled);
    app.finish_turn(Some(TurnOutcome {
        status: TurnStatus::Done,
        error: None,
        verification: Default::default(),
        gate_errors: Default::default(),
    }));
    assert!(
        app.turn.turn_active,
        "queued text followup must start even when omni is disabled"
    );
    assert!(
        !app.turn.omni_turn,
        "must not switch the queued prompt to realtime"
    );
    assert!(Arc::ptr_eq(
        &app.core().unwrap().model.provider,
        &original_provider
    ));
    app.cancel_turn();
    app.shutdown().await;
}

#[tokio::test]
async fn unexpected_native_leftover_is_restored_without_a_text_provider_send() {
    let (_dir, mut app) = test_app().await;
    app.command_talk();
    app.begin_ui_turn("native turn");
    app.turn.omni_turn = true;
    app.core().unwrap().steer("unsent instruction".into());
    app.finish_turn(Some(TurnOutcome {
        status: TurnStatus::Done,
        error: None,
        verification: Default::default(),
        gate_errors: Default::default(),
    }));
    assert!(!app.turn.turn_active);
    assert_eq!(app.input.text(), "unsent instruction");
    assert!(app.talk.enabled);
}

#[tokio::test]
async fn settings_text_edits_stay_inside_and_do_not_leak_to_draft_or_history() {
    use crate::ui::settings_view::SettingsPanel;
    let (dir, mut app) = test_app().await;
    let history = app.input.history().to_vec();
    app.input.set_text("existing draft");
    app.run_command("/settings session.dir").await;
    app.handle_modal_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))
        .await;
    app.handle_paste("my actual directory with spaces");
    assert_eq!(app.input.text(), "existing draft");
    app.handle_modal_key(key(KeyCode::Enter)).await;
    let Some(ModalData::Settings(view)) = &app.overlay.modal else {
        panic!("returned to chat");
    };
    assert!(view.panel.is_none());
    assert_eq!(view.selected_row().unwrap().key, "session.dir");
    assert!(view.notice.as_ref().unwrap().0.contains("saved"));
    let path = dir.path().join("config/config.toml");
    let persisted: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        persisted["session"]["dir"].as_str(),
        Some("my actual directory with spaces")
    );
    app.overlay.modal = None;
    app.run_command("/settings budgets.idle_budget").await;
    let before = std::fs::read(&path).unwrap();
    app.handle_modal_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))
        .await;
    app.handle_paste("not-a-number");
    app.handle_modal_key(key(KeyCode::Enter)).await;
    let Some(ModalData::Settings(view)) = &app.overlay.modal else {
        panic!("validation left settings");
    };
    assert!(matches!(view.panel, Some(SettingsPanel::Text { .. })));
    assert_eq!(view.notice.as_ref().unwrap().1, Role::Error);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    app.handle_modal_key(key(KeyCode::Esc)).await;
    assert!(matches!(&app.overlay.modal, Some(ModalData::Settings(v)) if v.panel.is_none()));
    app.handle_modal_key(key(KeyCode::Esc)).await;
    assert!(app.overlay.modal.is_none());
    assert_eq!(app.input.text(), "existing draft");
    assert_eq!(app.input.history(), history);
}

#[tokio::test]
async fn settings_secret_replacement_is_masked_and_requires_explicit_clear() {
    use crate::ui::settings_view::SettingsPanel;
    let (dir, mut app) = test_app().await;
    let endpoint = app.config.model.endpoint.clone();
    app.run_command(&format!("/settings omni.endpoint {endpoint}"))
        .await;
    app.run_command("/settings omni.api_key initial-key").await;
    let path = dir.path().join("config/config.toml");
    let before = std::fs::read(&path).unwrap();
    app.input.set_text("chat draft");
    app.run_command("/settings omni.api_key").await;
    app.handle_modal_key(key(KeyCode::Enter)).await;
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let marker = "secret-replacement-fixture-792";
    app.handle_paste(marker);
    let Some(ModalData::Settings(view)) = &app.overlay.modal else {
        panic!("missing secret editor");
    };
    let Some(SettingsPanel::Text { text, .. }) = &view.panel else {
        panic!("missing text editor");
    };
    assert!(!text.shown().contains(marker));
    assert!(!format!("{view:?}").contains(marker));
    let mut screen = EmulatedScreen::new(110, 30);
    screen.frame(&mut app, "masked credentials");
    assert!(!screen.parser.screen().contents().contains(marker));
    app.handle_modal_key(key(KeyCode::Enter)).await;
    assert!(matches!(&app.overlay.modal, Some(ModalData::Settings(v)) if v.panel.is_none()));
    assert_eq!(app.config.omni.api_key, marker);
    assert_eq!(app.input.text(), "chat draft");
    assert!(!app.input.history().iter().any(|line| line.contains(marker)));
    let persisted = std::fs::read_to_string(&path).unwrap();
    assert!(persisted.contains(marker));
    app.overlay.modal = None;
    app.run_command("/settings omni.api_key").await;
    app.handle_modal_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL))
        .await;
    assert!(app.config.omni.api_key.is_empty());
    assert!(!Config::file_sets_key(&path, "omni.api_key"));
}

#[tokio::test]
async fn settings_mouse_selects_exact_visible_row_and_escape_keeps_screen() {
    use crate::ui::settings_view::{SettingsClick, SettingsPanel};
    let (_dir, mut app) = test_app().await;
    app.run_command("/settings").await;
    for ch in "omni.output_device".chars() {
        app.handle_key(key(KeyCode::Char(ch))).await;
    }
    let mut screen = EmulatedScreen::new(110, 30);
    screen.frame(&mut app, "filtered device row");
    let Some(ModalData::Settings(view)) = &app.overlay.modal else {
        panic!("settings");
    };
    let (rect, _) = view
        .hitboxes
        .borrow()
        .iter()
        .find(|(_, click)| *click == SettingsClick::Row("omni.output_device".into()))
        .unwrap()
        .clone();
    let mouse = MouseEvent {
        kind: MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
        column: rect.x,
        row: rect.y,
        modifiers: KeyModifiers::NONE,
    };
    app.handle_event(Event::Mouse(mouse)).await;
    let Some(ModalData::Settings(view)) = &app.overlay.modal else {
        panic!("settings");
    };
    assert!(
        matches!(&view.panel, Some(SettingsPanel::Choices { key, items, .. }) if key == "omni.output_device" && items[0].label.starts_with("Auto"))
    );
    assert!(!app.talk_media.active());
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(matches!(&app.overlay.modal, Some(ModalData::Settings(v)) if v.panel.is_none()));
}

#[tokio::test]
async fn vision_picker_is_local_cancelable_and_preserves_draft() {
    let (_dir, mut app) = test_app().await;
    app.command_talk();
    let vision = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT);
    app.handle_key(vision).await;
    let Some(ModalData::Picker(p)) = &app.overlay.modal else {
        panic!("vision setup")
    };
    assert_eq!(
        p.items.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(),
        ["mini_cpm", "mini_cpm_cpp"]
    );
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(!app.talk_media.active() && !app.turn.turn_active);
    assert!(app.overlay.modal.is_none());
    app.input.set_text("draft");
    let mut screen = EmulatedScreen::new(106, 30);
    let mut timings = vec![];
    for _ in 0..30 {
        let start = Instant::now();
        app.handle_key(vision).await;
        screen.frame(&mut app, "vision picker");
        timings.push(start.elapsed().as_micros());
        assert!(screen.parser.screen().contents().contains("Share with"));
        assert!(app.talk_setup_background());
        assert!(!app.turn.turn_active && !app.talk_media.active());
        app.handle_key(key(KeyCode::Esc)).await;
        assert!(app.overlay.modal.is_none());
        assert_eq!(app.input.text(), "draft");
        screen.frame(&mut app, "back");
    }
    timings.sort();
    eprintln!("vision key to emulated screen us {timings:?}");
    app.run_command("/talk vision").await;
    assert!(app.talk_setup_background());
    app.handle_key(key(KeyCode::Esc)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.talk.enabled && app.turn.turn_active && !app.turn.omni_turn);
    app.cancel_turn();
}

#[tokio::test]
async fn mute_preserves_active_turn_and_chat_send_waits_for_idle() {
    let (_dir, mut app) = test_app().await;
    app.command_talk();
    app.begin_ui_turn("voice");
    app.turn.omni_turn = true;
    app.input.set_text("follow up");
    for action in ['b', 'g'] {
        app.handle_key(KeyEvent::new(KeyCode::Char(action), KeyModifiers::ALT))
            .await;
        assert!(app.turn.turn_active && !app.turn.cancelling && app.turn.omni_turn);
        assert_eq!(app.input.text(), "follow up");
    }
}

#[tokio::test]
async fn conversation_buttons_follow_the_visible_frame_and_keep_devices_closed() {
    use crossterm::event::MouseButton::Left;
    let (_dir, mut app) = test_app().await;
    app.header.cwd = "~/Projects/Totality".into();
    app.header.model = "MiniCPM-o 5.5".into();
    app.header.session = "demo".into();
    app.theme = Theme::bundled("default");
    app.command_talk();
    let mut screen = EmulatedScreen::new(100, 27);
    screen.frame(&mut app, "welcome");
    capture_terminal_cells(&screen, "conversation");
    let locate = |s: &EmulatedScreen, text: &str| {
        let contents = s.parser.screen().contents();
        contents
            .lines()
            .enumerate()
            .find_map(|(row, line)| {
                line.find(text).map(|pos| {
                    (
                        unicode_width::UnicodeWidthStr::width(&line[..pos]) as u16,
                        row as u16,
                    )
                })
            })
            .unwrap_or_else(|| panic!("{text} missing: {contents}"))
    };
    let mouse = |(column, row), kind| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let voice = locate(&screen, "Set up voice");
    let vision = locate(&screen, "Share vision");
    app.handle_mouse(mouse(voice, MouseEventKind::Down(Left)))
        .await;
    app.handle_mouse(mouse(vision, MouseEventKind::Up(Left)))
        .await;
    assert!(app.overlay.modal.is_none());
    app.handle_mouse(mouse(vision, MouseEventKind::Down(Left)))
        .await;
    app.handle_mouse(mouse(vision, MouseEventKind::Up(Left)))
        .await;
    let Some(ModalData::Picker(p)) = &app.overlay.modal else {
        panic!("vision setup")
    };
    assert!(p.title.contains("Set up vision"));
    assert!(!app.talk_media.active() && !app.turn.turn_active);
    app.handle_key(key(KeyCode::Esc)).await;
    screen.frame(&mut app, "back");
    app.handle_mouse(mouse(voice, MouseEventKind::Down(Left)))
        .await;
    app.handle_event(Event::Resize(48, 19)).await;
    app.handle_mouse(mouse(voice, MouseEventKind::Up(Left)))
        .await;
    assert!(app.overlay.modal.is_none());
    screen.resize(48, 19);
    screen.frame(&mut app, "narrow");
    let voice = locate(&screen, "Set up voice");
    app.handle_mouse(mouse(voice, MouseEventKind::Down(Left)))
        .await;
    app.handle_mouse(mouse(voice, MouseEventKind::Up(Left)))
        .await;
    let Some(ModalData::Picker(p)) = &app.overlay.modal else {
        panic!("voice setup")
    };
    assert!(p.title.contains("Set up voice"));
    assert!(!app.talk_media.active() && !app.turn.turn_active);
    app.handle_key(key(KeyCode::Esc)).await;
    screen.resize(100, 27);
    app.handle_event(Event::Resize(100, 27)).await;
    app.run_command("/talk setup mini_cpm").await;
    app.notice = None;
    app.command_vision();
    screen.frame(&mut app, "source picker");
    capture_terminal_cells(&screen, "conversation-vision");
    assert!(!app.talk_media.active() && !app.turn.turn_active);
}

#[tokio::test]
async fn talk_picker_requires_a_fresh_classic_frame_for_each_choice() {
    let (_dir, mut app) = test_app().await;
    app.command_talk();
    app.input.set_text("pending draft");
    app.open_talk_actions();
    let current = app.guarded_talk_picker().unwrap().consent_epoch();
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.guarded_talk_picker().unwrap().consent_epoch(), current);
    assert!(!app.turn.turn_active && !app.talk_media.active());
    assert_eq!(app.input.text(), "pending draft");

    let mut screen = EmulatedScreen::new(100, 27);
    screen.frame(&mut app, "shown action");
    assert!(app.guarded_talk_picker().unwrap().consent_visible());
    app.handle_event(Event::Resize(22, 8)).await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.guarded_talk_picker().is_some());
    assert!(!app.turn.turn_active);
    screen.resize(22, 8);
    screen.frame(&mut app, "unreadable recipient");
    assert!(!app.guarded_talk_picker().unwrap().consent_visible());
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.guarded_talk_picker().is_some());

    screen.resize(100, 27);
    app.handle_event(Event::Resize(100, 27)).await;
    screen.frame(&mut app, "wide action");
    let before = app.guarded_talk_picker().unwrap().consent_epoch();
    app.handle_key(key(KeyCode::Down)).await;
    assert_ne!(app.guarded_talk_picker().unwrap().consent_epoch(), before);
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(!app.turn.turn_active);
    assert!(app.guarded_talk_picker().is_some());
    app.handle_key(key(KeyCode::Up)).await;
    screen.frame(&mut app, "send action explicitly visible");
    let mut repeat = key(KeyCode::Enter);
    repeat.kind = KeyEventKind::Repeat;
    app.handle_key(repeat).await;
    assert!(!app.turn.turn_active);
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.turn.turn_active && !app.turn.omni_turn);
    assert!(app.overlay.modal.is_none());
    app.cancel_turn();
    app.shutdown().await;
}

#[tokio::test]
async fn classic_consent_repaint_keeps_only_a_previously_visible_epoch() {
    let (_dir, mut app) = test_app().await;
    app.command_talk();
    app.input.set_text("confirmed draft");
    app.open_talk_actions();
    let mut screen = EmulatedScreen::new(100, 27);

    // Deterministically model an Enter enqueued during the first paint.
    let before = app.visible_talk_picker_epoch();
    assert_eq!(before, None);
    screen.frame(&mut app, "first consent paint");
    assert!(app.visible_talk_picker_epoch().is_some());
    app.reject_unseen_talk_picker_typeahead(before);
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.guarded_talk_picker().is_some());
    assert!(!app.turn.turn_active);

    // A clean frame earns consent. Another redraw of the SAME decision
    // must not discard a fresh Enter arriving while that redraw occurs.
    screen.frame(&mut app, "clean consent paint");
    let before = app.visible_talk_picker_epoch();
    assert!(before.is_some());
    screen.frame(&mut app, "identical timer repaint");
    app.reject_unseen_talk_picker_typeahead(before);
    assert_eq!(app.visible_talk_picker_epoch(), before);

    // A different choice is a new epoch even after a prior decision was
    // visible. Typeahead must not borrow that previous authorization.
    app.handle_key(key(KeyCode::Down)).await;
    assert_eq!(app.visible_talk_picker_epoch(), None);
    screen.frame(&mut app, "new choice paint");
    app.reject_unseen_talk_picker_typeahead(before);
    assert_eq!(app.visible_talk_picker_epoch(), None);
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.guarded_talk_picker().is_some());
    assert!(!app.turn.turn_active);

    app.handle_key(key(KeyCode::Up)).await;
    screen.frame(&mut app, "send explicitly highlighted");
    let before = app.visible_talk_picker_epoch();
    assert!(before.is_some());
    screen.frame(&mut app, "same send still visible");
    app.reject_unseen_talk_picker_typeahead(before);
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(app.turn.turn_active && !app.turn.omni_turn);
    assert!(app.overlay.modal.is_none());
    app.cancel_turn();
    app.shutdown().await;
}

#[tokio::test]
async fn vision_picker_rejects_typeahead_and_allows_cancel_before_paint() {
    let (_dir, mut app) = test_app().await;
    app.run_command("/talk setup mini_cpm").await;
    app.input.set_text("retained before vision");
    // No confirmed action, no device or backend can start, with or without
    // native audio compiled. The test never confirms a vision source.
    app.command_vision();
    let epoch = app.guarded_talk_picker().unwrap().consent_epoch();
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.guarded_talk_picker().unwrap().consent_epoch(), epoch);
    assert!(!app.turn.turn_active && !app.talk_media.active());
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.overlay.modal.is_none());
    assert_eq!(app.input.text(), "retained before vision");
    app.command_vision();
    assert_ne!(app.guarded_talk_picker().unwrap().consent_epoch(), epoch);
    app.handle_key(key(KeyCode::Esc)).await;
}

#[cfg(feature = "omni-audio")]
#[tokio::test]
async fn voice_captions_default_hidden_then_saved_and_chat_retains_words() {
    let (_dir, mut app) = test_app().await;
    assert!(!app.config.ui.voice_captions);
    app.transcript.set_session(vec![
        render::Block::user(crate::agent::omni::VOICE_INPUT_LABEL),
        render::Block::assistant("Full voice fixture", None),
    ]);
    app.command_talk();
    assert!(app.talk.is_voice_input());
    // No native audio device is opened. The model's caption is retained.
    assert_eq!(app.talk.caption().1, "Full voice fixture");
    let mut screen = EmulatedScreen::new(110, 34);
    screen.frame(&mut app, "voice default hidden");
    assert!(
        !screen
            .parser
            .screen()
            .contents()
            .contains("Full voice fixture")
    );
    app.apply_talk_action(crate::ui::widgets::TalkAction::ShowCaptions);
    assert!(app.config.ui.voice_captions);
    let path = app.core().unwrap().paths.config_file();
    let saved: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["ui"]["voice_captions"].as_bool(), Some(true));
    screen.frame(&mut app, "voice captions on");
    assert!(
        screen
            .parser
            .screen()
            .contents()
            .contains("Full voice fixture")
    );
    app.command_settings("ui.voice_captions false").await;
    assert!(!app.config.ui.voice_captions);
    screen.frame(&mut app, "voice captions hidden again");
    assert!(
        !screen
            .parser
            .screen()
            .contents()
            .contains("Full voice fixture")
    );
    app.leave_talk();
    screen.frame(&mut app, "canonical chat history");
    assert!(
        screen
            .parser
            .screen()
            .contents()
            .contains("Full voice fixture")
    );
    app.transcript.set_session(vec![
        render::Block::user("A typed prompt"),
        render::Block::assistant("Typed response fixture", None),
    ]);
    app.command_talk();
    screen.frame(&mut app, "typed conversation always visible");
    assert!(
        screen
            .parser
            .screen()
            .contents()
            .contains("Typed response fixture")
    );
}

#[tokio::test]
async fn session_switch_failure_keeps_previous_writer_history_and_unsent_draft() {
    let dir = tempfile::tempdir().unwrap();
    let paths = project_paths(dir.path());
    let mut config = Config::builtin();
    config.model.endpoint = model_endpoint(&["m"]).await;
    config.model.model = "m".into();
    let runtime = app::create_runtime(config, paths.clone(), RuntimeOptions::default())
        .await
        .unwrap();
    let mut app = App::new(runtime, ui_options()).unwrap();
    let live = app.core().unwrap().clone();
    let original = session_of(&app).path.clone().unwrap();
    session_of(&app)
        .append(EntryKind::User(UserData {
            content: "synthetic original history".into(),
            attachments: Vec::new(),
        }))
        .unwrap();
    app.refresh_session_blocks();
    let before = std::fs::read(&original).unwrap();
    let invalid = paths.session_file("malformed");
    std::fs::write(&invalid, b"invalid UTF-8: \xff\n").unwrap();
    app.input.set_text("unsent draft\nkept verbatim");
    app.start_session_job(sessions::Action::Pick(invalid.clone()));
    assert!(Arc::ptr_eq(app.core().unwrap(), &live));
    app.settle().await;
    assert!(Arc::ptr_eq(app.core().unwrap(), &live));
    assert_eq!(session_of(&app).path.as_ref(), Some(&original));
    assert_eq!(std::fs::read(&original).unwrap(), before);
    assert_eq!(std::fs::read(&invalid).unwrap(), b"invalid UTF-8: \xff\n");
    assert_eq!(app.input.text(), "unsent draft\nkept verbatim");
    assert!(
        app.notice
            .as_ref()
            .unwrap()
            .0
            .contains("current session kept")
    );
    assert!(!app.quit && app.fatal.is_none());
    assert!(crate::session::SessionStore::open(&original).is_err());

    // Selecting the already active row must not try to take its lock again.
    app.start_session_job(sessions::Action::Pick(original.clone()));
    app.settle().await;
    assert!(Arc::ptr_eq(app.core().unwrap(), &live));
    assert_eq!(app.notice.as_ref().unwrap().0, "already in this session");
    assert_eq!(std::fs::read(&original).unwrap(), before);
}
