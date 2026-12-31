//! Interactive TUI event loop, slash commands, and terminal lifecycle.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate, EnterAlternateScreen,
    LeaveAlternateScreen, SetTitle, disable_raw_mode, enable_raw_mode,
};
use ratatui::layout::Rect;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

use crate::agent::{AgentEvent, AgentState, Core, TurnOutcome, TurnStatus};
use crate::app::{self, Runtime, RuntimeOptions};
use crate::config::Config;
use crate::context;
use crate::git::{self, GitStatus};
use crate::provider::{OpenAiCompatProvider, probe};
use crate::session::{CompactionData, EntryKind, UserData};
use crate::skills::SkillIndex;
use crate::tools::hunk::HunkReviewer as _;
use crate::tools::todo::{PlanStatus, plan_snapshot};
use crate::ui::UiOptions;
use crate::ui::complete::{self, Completion, SlashCommand};
use crate::ui::input::InputState;
use crate::ui::render::{self, ActivityData, Transcript};
use crate::ui::theme::{Role, Theme};
use crate::ui::tree::TreeView;
use crate::ui::widgets::{
    FooterData, HeaderData, HunkReviewModal, InitReview, ModalData, PickAction, PickItem,
    PickerModal, SessionItem, SessionsModal, ToolItem, ToolsModal, clip_end,
};
use crate::workflows::{self, WorkflowSpec};

/// Slash commands with one-line descriptions for the completion popup.
mod attention;
mod clipboard;
mod commands;
mod confirmed_git;
mod decisions;
mod git_commands;
mod keys;
mod permission;
mod project_switch;
use project_switch::{PreparedProject, ProjectChange};
mod provider_setup;
mod queue;
mod review;
mod sessions;
mod settings;
mod support;
mod talk;
mod terminal;
#[cfg(unix)]
mod tern;
#[cfg(test)]
mod tests;
mod transcript_search;

use support::*;
use terminal::*;

/// Refresh after completed turns and calls which may write. Static
/// read-only classification is conservative for argument-dependent tools.
fn git_event(event: &AgentEvent, app: &App) -> bool {
    match event {
        AgentEvent::TurnDone(_) => true,
        AgentEvent::ToolFinished { name, .. } => app
            .core()
            .and_then(|core| core.surface.tools.iter().find(|tool| tool.name() == name))
            .is_none_or(|tool| !tool.read_only()),
        _ => false,
    }
}

/// Every slash command: its `/help` summary and usage, and the completion list.
/// Dispatch lives in `commands.rs`; `runs_during_turn` says what may run mid-turn.
pub const COMMANDS: &[SlashCommand] = &[
    SlashCommand::new("help", "list commands and key bindings", "/help [command]"),
    SlashCommand::new("quit", "exit Totality", ""),
    SlashCommand::new(
        "talk",
        "conversation view, Omni setup, or send selected media file",
        "/talk [setup | vision | audio <path-to-wav> | video <path-to-video> | inspect <path> -- <question>]",
    ),
    SlashCommand::new("chat", "return to the regular transcript view", ""),
    SlashCommand::new(
        "model",
        "pick a model from the endpoint or gateway",
        "/model [name] [model-profile]   (no name: pick from a list)",
    ),
    SlashCommand::new(
        "login",
        "configure the endpoint, model, and API key",
        "/login setup | /login [endpoint] [model] [api-key|-]   (no arguments: show status)",
    ),
    SlashCommand::new(
        "profile",
        "pick the tool profile",
        "/profile [name]   (no name: pick from a list)",
    ),
    SlashCommand::new(
        "theme",
        "pick a theme (live preview) or save it",
        "/theme [name|save]   (no name: pick with live preview)",
    ),
    SlashCommand::new(
        "settings",
        "see and change every setting, and where config lives",
        "/settings [provider | omni | where | <key> [value|-]]   (no argument: pick; - restores the default)",
    ),
    SlashCommand::new(
        "tree",
        "browse the session tree and jump to any step",
        "/tree   (Enter go here · r rewind files too · R force · [ ] messages · . current)",
    ),
    SlashCommand::new(
        "bonk",
        "record what the agent did wrong; distill complaints into enforced rules",
        "/bonk <complaint> | list | all | rules | distill | apply | discard   (<complaint>: record it with the last calls as evidence; distill: fresh-context model drafts rules; apply: write them)",
    ),
    SlashCommand::new(
        "rewind",
        "pick a message to rewind files and the conversation to",
        "/rewind [turns] [force]   (no argument: pick the message to go back before)",
    ),
    SlashCommand::new("fork", "checkout the latest assistant step", ""),
    SlashCommand::new(
        "init",
        "draft AGENTS.md and verify steps for this workspace, then review",
        "",
    ),
    SlashCommand::new("new", "start a fresh session", ""),
    SlashCommand::new(
        "resume",
        "resume a previous session",
        "/resume [id|last]   (no id: pick from a list)",
    ),
    SlashCommand::new("sessions", "list and switch sessions", ""),
    SlashCommand::new("compact", "append a deterministic compaction", ""),
    SlashCommand::new(
        "commit",
        "review, edit, or approve the staged commit",
        "/commit [confirm|cancel|edit <message>]   (no argument: show or draft)",
    ),
    SlashCommand::new(
        "pr",
        "review or approve a pending pull request action",
        "/pr [confirm|cancel]   (no argument: show the pending action)",
    ),
    SlashCommand::new(
        "plan",
        "plan mode: investigate and propose, change nothing",
        "/plan [approve|exit]   (no argument: enter plan mode, or show the plan)",
    ),
    SlashCommand::new(
        "permissions",
        "choose what runs without asking",
        "/permissions [normal|accept-edits|deny-all|skip-ask|yolo|why|rules|forget <n|all>]   (no argument: pick; why: what decided the last calls; rules: saved rules and session patterns; forget: drop a session pattern)",
    ),
    SlashCommand::new("tools", "show the active tools", ""),
    SlashCommand::new("mcp", "show MCP server status", ""),
    SlashCommand::new(
        "skill",
        "pick a skill and append its instructions",
        "/skill [name]   (no name: pick from a list)",
    ),
    SlashCommand::new(
        "workflow",
        "pick a workflow to start on a new branch",
        "/workflow [name]   (no name: pick from a list)",
    ),
    SlashCommand::new(
        "sec",
        "engagement summary, scope, or report",
        "/sec [summary|report|scope add|remove <target>|scope clear]   (no argument: pick)",
    ),
    SlashCommand::new("trust", "show the trust state", "/trust [confirm]"),
    SlashCommand::new(
        "verify",
        "show the verify steps, or accept the detected ones",
        "/verify [accept]   (accept: save the detected steps for this project)",
    ),
    SlashCommand::new("export", "write the branch as Markdown", "/export [path]"),
    SlashCommand::new("clear", "clear the transcript view", ""),
    SlashCommand::new(
        "copy",
        "copy the last answer (or `code`: its last code block) to the clipboard",
        "/copy [code]   (OSC 52; under tmux, set-clipboard must be on)",
    ),
    SlashCommand::new(
        "scrollback",
        "write the transcript to the terminal's own scrollback",
        "",
    ),
    SlashCommand::new("debug", "toggle the debug panel", ""),
];

/// Whether a slash command line may run while a turn is in flight. These
/// read state or update session rules. `/trust confirm` waits for the turn.
pub(crate) fn runs_during_turn(line: &str) -> bool {
    let body = line.trim().trim_start_matches('/');
    let (name, rest) = match body.find(char::is_whitespace) {
        Some(position) => (&body[..position], body[position..].trim()),
        None => (body, ""),
    };
    match complete::canonical_command(name) {
        "help" | "quit" | "debug" | "copy" | "chat" => true,
        "talk" => rest.is_empty(),
        // Recording a complaint only appends to a log; the turn keeps going.
        "bonk" => !matches!(rest, "distill" | "apply"),
        "permissions" => matches!(rest, "why" | "rules") || rest.starts_with("forget"),
        "trust" => rest != "confirm",
        _ => false,
    }
}

fn command_needs_quiet_media(line: &str) -> bool {
    let body = line.trim().trim_start_matches('/');
    let (name, rest) = body.split_once(char::is_whitespace).unwrap_or((body, ""));
    let rest = rest.trim();
    match complete::canonical_command(name) {
        "new" | "sessions" | "resume" | "workflow" => true,
        "trust" | "commit" | "pr" => rest == "confirm",
        "login" => !rest.is_empty() && rest != "setup",
        "profile" | "model" => !rest.is_empty(),
        "settings" => rest.split_whitespace().nth(1).is_some(),
        "plan" => matches!(rest, "" | "approve" | "exit"),
        "permissions" => crate::policy::PermissionMode::parse(rest).is_some(),
        _ => false,
    }
}

fn command_waits_for_switch(line: &str) -> bool {
    // A candidate uses the current config/session leaf. Allow only commands
    // with no state-changing effects to pass a pending switch.
    let body = line.trim_start().trim_start_matches('/');
    let (name, rest) = body.split_once(char::is_whitespace).unwrap_or((body, ""));
    match complete::canonical_command(name) {
        "help" | "copy" | "quit" | "debug" => false,
        "permissions" if matches!(rest.trim(), "why" | "rules") => false,
        _ => true,
    }
}

/// Key bindings, shown by `/help` after the generated command list.
const HELP_KEYS: &str = "\
A command that chooses from a list opens a picker when run without an
argument: type to filter, arrows to move, Enter to pick.

Keys: Enter send · Shift+Enter / Ctrl+J newline · Esc interrupt or dismiss
Tab complete commands, arguments, and paths · Shift+Tab previous choice
@path in a prompt attaches that file for the model · a large paste shows as
[Pasted text #1 +N lines] and is sent in full; Alt+E expands it for editing
Ctrl+T show thinking · Ctrl+O expand tool output · Alt+/ search transcript · Alt+P toggle the plan
/talk conversation view · /talk audio|video <path> sends a selected media file
In /talk, type and press Enter to send. Enter on an empty prompt or Tab opens actions.
Choose voice, vision, mute, chat or settings. Esc dismisses the menu or stops work.
Optional shortcuts: Alt+M mic · Alt+V vision · Alt+B mute · Alt+C chat · Alt+G send via chat · Alt+S setup
Up/Down walk prompt history · Ctrl+R search it · Ctrl+G edit in $EDITOR
Ctrl+U clear to line start · Ctrl+W/Ctrl+K kill word/to end · Ctrl+_ or Ctrl+Z undo · Alt+Z redo
Ctrl+L redraw the screen (if it ever looks garbled)
Scroll: mouse wheel · PgUp/PgDn half page · Shift+Up/Down one line
Home/End top and bottom (prompt empty) · Ctrl+Home/End anytime
Ctrl+C cancel a turn, clear the prompt, or (twice on an empty prompt) quit
Hold Shift while dragging to select text ([ui] mouse = false disables
mouse capture), /copy copies the last answer, and /scrollback writes the
transcript to the terminal's own scrollback.";

/// The command named `name`, if any.
fn find_command(name: &str) -> Option<&'static SlashCommand> {
    COMMANDS.iter().find(|command| command.name == name)
}

/// `/help` with no topic: every command, wrapped, then the key bindings.
fn help_text() -> String {
    let mut text = String::from("Commands (/help <command> shows its usage):\n");
    let mut line = String::new();
    for command in COMMANDS {
        if !line.is_empty() && line.len() + command.name.len() + 2 > 78 {
            text.push_str(&line);
            text.push('\n');
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push('/');
        line.push_str(command.name);
    }
    text.push_str(&line);
    text.push_str("\n\n");
    text.push_str(HELP_KEYS);
    text
}

/// Shortest gap between two frames while output streams (~60 fps). Input
/// events draw immediately.
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// Results of work the TUI runs off the event loop so it never freezes.
enum BgEvent {
    Provider(provider_setup::ProviderEvent),
    /// A `/v1/models` listing for `endpoint`.
    Models {
        endpoint: String,
        scan: u64,
        result: std::result::Result<Vec<String>, String>,
    },
    /// Enumerated audio names; no stream is opened.
    SettingsDevices {
        direction: crate::media::audio::DeviceDirection,
        result: std::result::Result<crate::media::audio_devices::DeviceScan, String>,
    },
    ConfirmedGit(confirmed_git::Completion),
    /// A project file index built off the event loop.
    Files {
        root: PathBuf,
        /// Identifies the newest scan; late older scans are dropped.
        scan: u64,
        files: Vec<String>,
    },
    /// A core rebuilt for a model or profile switch.
    Rebuilt {
        switch: Switch,
        result: std::result::Result<app::PreparedRebuild, String>,
    },
    /// Both explicit-login probes finished; no session or disk changes yet.
    LoginPrepared {
        generation: u64,
        result: std::result::Result<Box<commands::PreparedLogin>, String>,
    },
    Session(sessions::Completion),
    ProjectPrepared {
        switch: Switch,
        result: std::result::Result<Box<PreparedProject>, String>,
    },
    /// A running turn asks the user to approve one call.
    Permission(permission::PendingAsk),
    /// An `/init` draft finished.
    Init(crate::init::Proposal),
    /// A `/bonk distill` draft finished.
    BonkDistill(std::result::Result<crate::bonk::distill::Proposal, String>),
    OmniFileLoaded {
        generation: u64,
        result: std::result::Result<talk::PreparedFile, String>,
    },
    OmniVisionOpened {
        generation: u64,
        result: std::result::Result<crate::media::live_vision::Stream, String>,
    },
    OmniCaptureOpened {
        generation: u64,
        result: std::result::Result<crate::media::audio::Capture, String>,
    },
    OmniCaptureFinished {
        generation: u64,
        result: std::result::Result<Vec<crate::media::audio::PcmFrame>, String>,
    },
    OmniCommitSent {
        generation: u64,
        result: std::result::Result<(), String>,
    },
    OmniPlaybackOpened {
        generation: u64,
        result: std::result::Result<crate::media::audio::Playback, String>,
    },
}

/// A config switch running in the background.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Switch {
    Model(String),
    Profile(String),
    Credential(&'static str, u64),
    Setting(&'static str, u64),
    Login(u64),
    Permission(ModeChange),
    Git(&'static str),
    Session(sessions::Action),
    Project(ProjectChange, u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ModeChange {
    mode: crate::policy::PermissionMode,
    plan: Option<&'static str>,
    // None: session only. Some(true): remove persisted key (restore default).
    // Some(false): save the explicit mode selected in Settings.
    persist: Option<bool>,
}

impl Switch {
    fn label(&self) -> String {
        match self {
            Switch::Git(action) => format!("Running /{action} confirmation…"),
            Switch::Model(name) => format!("Switching to {name}…"),
            Switch::Profile(name) => format!("Loading profile {name}…"),
            Switch::Credential(key, _) | Switch::Setting(key, _) => {
                format!("Checking {key} · not saved yet…")
            }
            Switch::Login(_) => "Checking provider · not saved yet…".into(),
            Switch::Session(action) => action.label().into(),
            Switch::Project(ProjectChange::Workflow(name), _) => {
                format!("Preparing workflow {name}…")
            }
            Switch::Project(ProjectChange::Trust, _) => "Loading trusted project…".into(),
            Switch::Permission(change) => format!("Preparing {} mode…", change.mode.label()),
        }
    }
}

/// How soon a second Ctrl+C on an empty prompt must follow the first to quit.
const QUIT_CONFIRM_WINDOW: Duration = Duration::from_millis(1500);

/// Lines per mouse-wheel notch.
const WHEEL_LINES: usize = 3;

/// The moon crossing the sun and back.
const SPINNER: &[&str] = &["○", "◔", "◑", "◕", "●", "◕", "◑", "◔"];

/// What the model stream is producing right now, for the activity line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamPhase {
    Waiting,
    Thinking,
    Writing,
}

struct RunningTool {
    call_id: String,
    name: String,
    summary: String,
    started: Instant,
}

/// A hunk opened in the prompt editor with `e`; the review modal is parked
/// here until Enter saves the edited hunk or Esc restores it unchanged.
struct HunkEdit {
    modal: HunkReviewModal,
    hunk: usize,
}

const LOGIN_HINT: &str = "\
Connect a model to start a turn.
Open /login setup, or Settings → Model → Connect a provider.
Set the server URL, enter any API key in the masked field, then test and choose a model.
Nothing switches until you confirm.";

pub async fn run(runtime: Runtime, options: UiOptions) -> Result<()> {
    let mut app = App::new(runtime, options)?;
    #[cfg(unix)]
    let (session, early_keys) = tern::connect()?;
    #[cfg(unix)]
    let mut native_handoff = None;
    #[cfg(not(unix))]
    let early_keys: Vec<Event> = Vec::new();
    #[cfg(unix)]
    if let Some(session) = session {
        match tern::run(&mut app, session).await {
            Ok(tern::Exit::Classic(input)) => native_handoff = Some(input),
            result => {
                app.shutdown().await;
                result?;
                if let Some(message) = app.fatal.take() {
                    bail!(message);
                }
                if let Some(summary) = app.exit_summary() {
                    println!("{summary}");
                }
                return Ok(());
            }
        }
    }
    let _guard = TerminalGuard::enter(app.config.ui.mouse)?;
    let backend = CrosstermBackend::new(BufWriter::with_capacity(OUTPUT_BUFFER, std::io::stdout()));
    let mut terminal = Terminal::new(backend).context("cannot initialize the terminal")?;
    // Clear directly: `Terminal::clear` queries the cursor position, and a
    // terminal that never answers (some SSH and mobile clients, piped PTYs)
    // stalls startup for two seconds. A failed clear must not abort.
    let _ = execute!(std::io::stdout(), Clear(ClearType::All));

    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<Event>();
    for event in early_keys {
        let _ = event_tx.send(event);
    }
    std::thread::spawn(move || {
        loop {
            if INPUT_PAUSED.load(Ordering::SeqCst) {
                INPUT_STOPPED.store(true, Ordering::SeqCst);
                std::thread::sleep(INPUT_POLL);
                continue;
            }
            INPUT_STOPPED.store(false, Ordering::SeqCst);
            // Finish any input already consumed by the Tern decoder before
            // letting crossterm take ownership of the same byte stream.
            #[cfg(unix)]
            if let Some(input) = native_handoff.as_mut() {
                match input.forward(&event_tx) {
                    Ok(true) => continue,
                    Ok(false) => native_handoff = None,
                    Err(_) => break,
                }
            }
            match event::poll(INPUT_POLL) {
                Ok(true) => match event::read() {
                    Ok(ev) => {
                        if event_tx.send(ev).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });

    let (git_tx, mut git_rx) = mpsc::unbounded_channel::<GitStatus>();
    let git_cwd = app.cwd_path();
    let git_refresh = Arc::new(tokio::sync::Notify::new());
    tokio::spawn(git::watch(git_cwd, git_tx, git_refresh.clone()));

    let mut bg_rx = app
        .jobs
        .bg_rx
        .take()
        .context("background channel already taken")?;

    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut media_ticker = tokio::time::interval(talk::MEDIA_POLL);
    media_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut signals = crate::platform::signal::Signals::new();

    // Frames are drawn on demand: immediately after input, at most every
    // FRAME_INTERVAL while output streams, and not at all while idle.
    let mut needs_draw = true;
    let mut urgent = true;
    let mut last_draw = Instant::now();
    while !app.quit {
        if needs_draw && (urgent || last_draw.elapsed() >= FRAME_INTERVAL) {
            let visible_picker_before = app.visible_talk_picker_epoch();
            app.draw(&mut terminal)?;
            if !event_rx.is_empty() {
                app.reject_unseen_talk_picker_typeahead(visible_picker_before);
            }
            last_draw = Instant::now();
            needs_draw = false;
            urgent = false;
        }
        let frame_due =
            needs_draw.then(|| tokio::time::Instant::from_std(last_draw + FRAME_INTERVAL));

        let mut agent_rx = app.turn.agent_rx.take();
        let mut omni_rx = app.talk_media.output.take();
        tokio::select! {
            // Keys first: typing must never wait behind a burst of tokens.
            biased;
            maybe = event_rx.recv() => {
                match maybe {
                    Some(ev) => {
                        app.handle_event(ev).await;
                        // Apply everything already queued (a paste, key
                        // repeat) before drawing once.
                        while !app.quit
                            && let Ok(ev) = event_rx.try_recv()
                        {
                            app.handle_event(ev).await;
                        }
                    }
                    None => app.quit = true,
                }
                needs_draw = true;
                urgent = true;
            }
            _ = media_ticker.tick(), if app.talk_media.needs_poll() => {
                if app.poll_talk_media() {
                    needs_draw = true;
                }
            }
            maybe = async {
                match &mut omni_rx {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            }, if app.talk_media.can_read_output() => {
                let closed = maybe.is_none();
                app.handle_omni_output(maybe);
                if closed {
                    omni_rx = None;
                }
                needs_draw = true;
            }
            maybe = async {
                match &mut agent_rx {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending::<Option<AgentEvent>>().await,
                }
            } => {
                let mut refresh_git = maybe.as_ref().is_none_or(|event| git_event(event, &app));
                match maybe {
                    Some(event) => app.handle_agent_event(event),
                    None => app.finish_turn(None),
                }
                // Coalesce the deltas that arrived meanwhile into one frame.
                let mut drained = 0;
                while app.turn.turn_active && drained < 4096 {
                    let Some(rx) = agent_rx.as_mut() else { break };
                    match rx.try_recv() {
                        Ok(event) => {
                            refresh_git |= git_event(&event, &app);
                            app.handle_agent_event(event);
                        }
                        Err(_) => break,
                    }
                    drained += 1;
                }
                if !app.turn.turn_active {
                    agent_rx = None;
                }
                if refresh_git {
                    git_refresh.notify_one();
                }
                needs_draw = true;
            }
            Some(event) = bg_rx.recv() => {
                app.handle_bg(event).await;
                needs_draw = true;
                urgent = true;
            }
            _ = ticker.tick() => {
                // The classic approval row is static. Real model/media/input
                // events, expiring notices and telemetry still request frames.
                let pause_spinner = app.overlay.pending_ask.is_some() && !app.debug;
                if app.tick_timers(pause_spinner) || (!app.talk_compact() && app.transcript.is_dirty()) {
                    needs_draw = true;
                }
            }
            _ = async {
                match frame_due {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            } => {}
            // A closed channel disables the branch instead of spinning.
            Some(status) = git_rx.recv() => {
                if app.apply_git(status) {
                    needs_draw = true;
                }
            }
            _ = signals.recv() => {
                app.quit = true;
            }
        }

        if app.turn.agent_rx.is_none() {
            app.turn.agent_rx = agent_rx;
        }
        if app.talk_media.output.is_none() && app.talk_media.is_output_open() {
            app.talk_media.output = omni_rx;
        }
    }

    app.shutdown().await;
    let fatal = app.fatal.take();
    let summary = app.exit_summary();
    drop(_guard);
    restore_terminal();
    // The alternate screen leaves nothing behind; say how to come back.
    if let Some(summary) = summary {
        println!("{summary}");
    }
    if let Some(message) = fatal {
        bail!(message);
    }
    Ok(())
}

/// The running agent turn: its channel, task, cancellation, and live status.
struct TurnState {
    /// The running turn reports here; the event loop takes the receiver.
    agent_rx: Option<UnboundedReceiver<AgentEvent>>,
    agent_task: Option<JoinHandle<TurnOutcome>>,
    turn_cancel: tokio_util::sync::CancellationToken,
    turn_active: bool,
    /// The active turn uses a realtime protocol, not the text steering queue.
    omni_turn: bool,
    turn_state: Option<AgentState>,
    cancelling: bool,
    turn_started: Option<Instant>,
    stream_phase: StreamPhase,
    running_tools: Vec<RunningTool>,
    /// A turn finished since the last prompt was sent.
    turn_done: bool,
    floor_seq: u64,
}

/// Token, usage, and context-window meters for the header and activity line.
struct Telemetry {
    token_events: VecDeque<(Instant, u64)>,
    tok_s: f32,
    /// The last model call's usage, with server and harness timings.
    last_usage: Option<crate::provider::Usage>,
    used_tokens: u32,
    completion_tokens: u32,
    window: u32,
}

type CachedCompletion = (String, bool, Option<Arc<Completion>>);

/// Slash-command and `@`-file completion state, and the newest file scan.
struct CompletionState {
    /// What slash-command arguments can complete to.
    completion_sources: complete::Sources,
    /// The last completion, keyed by the text before the cursor and whether
    /// the popup was opened, so frames do not recompute (or re-list
    /// directories) while nothing changed.
    completion_cache: RefCell<Option<CachedCompletion>>,
    /// The prompt text whose live `@` popup Esc dismissed.
    completion_dismissed: RefCell<Option<String>>,
    /// The newest project file scan, so stale scans do not overwrite it.
    files_scan: u64,
    /// A login supersedes even a pending scan of the same URL with an old key.
    models_scan: u64,
    models_pending: bool,
}

/// Background work in flight: its channel, switches, and cancellable drafts.
struct Jobs {
    /// Background work reports here; the event loop takes the receiver.
    bg_tx: UnboundedSender<BgEvent>,
    bg_rx: Option<UnboundedReceiver<BgEvent>>,
    /// A configuration switch in flight.
    switching: Option<Switch>,
    /// Stop preparing an unpublished runtime when the user quits.
    session_task: Option<tokio_util::sync::CancellationToken>,
    /// Credential destination and exact field pending an off-thread rebuild.
    credential_edit: Option<settings::PendingCredential>,
    setting_edit: Option<settings::PendingSetting>,
    /// Latest cancellable connection or scalar-setting preparation.
    config_edit_task: Option<tokio::task::AbortHandle>,
    config_edit_generation: u64,
    confirmed_git: Option<confirmed_git::Job>,
    project_generation: u64,
    workflow_retry: Option<project_switch::WorkflowRetry>,
    /// One cancellable device-capability child, reaped before process exit.
    settings_device_job: Option<(tokio_util::sync::CancellationToken, JoinHandle<()>)>,
    /// An `/init` draft in flight; Esc cancels it.
    init_job: Option<tokio_util::sync::CancellationToken>,
    /// A `/bonk distill` draft in flight; Esc cancels it.
    bonk_job: Option<tokio_util::sync::CancellationToken>,
    /// The last distill proposal, waiting for `/bonk apply`.
    bonk_proposal: Option<crate::bonk::distill::Proposal>,
}

/// Modal screens, the question a turn waits on, and where a picker returns.
struct Overlay {
    modal: Option<ModalData>,
    /// A permission question from the running turn, waiting for an answer.
    pending_ask: Option<permission::PendingAsk>,
    /// Never reuse a pointer target across consecutive permission questions.
    ask_generation: u64,
    /// Selection and timing for the open question.
    ask_ui: permission::AskUi,
    /// A level waiting for the one-key confirmation (`skip-ask`, `yolo`).
    pending_mode_confirm: Option<crate::policy::PermissionMode>,
    /// Hunk review: the hunk currently open in the prompt editor.
    hunk_edit: Option<HunkEdit>,
    /// The theme to restore when a `/theme` picker previewing others is
    /// dismissed.
    theme_before_preview: Option<String>,
    /// A `/settings` picker ran the next command, so a change returns to it.
    settings_generation: u64,
    settings_device_scan: Option<crate::media::audio::DeviceDirection>,
}

struct App {
    runtime: Option<Runtime>,
    options: UiOptions,
    config: Config,
    theme: Theme,
    /// True when `--profile` or `TOT_PROFILE` chose the startup profile; that
    /// override keeps winning this run even after `/profile` saves a default.
    profile_override: bool,
    no_color: bool,
    header: HeaderData,
    transcript: Transcript,
    talk: crate::ui::talk::TalkView,
    talk_media: talk::TalkMedia,
    transcript_search: Option<transcript_search::Search>,
    input: InputState,
    queue: queue::QueueState,
    turn: TurnState,
    telemetry: Telemetry,
    completion: CompletionState,
    jobs: Jobs,
    overlay: Overlay,
    quit: bool,
    fatal: Option<String>,
    notice: Option<(String, Role, Instant)>,
    /// How many session warnings the transcript already shows.
    warnings_seen: usize,
    debug: bool,
    spinner: usize,
    last_width: usize,
    /// The agent's `todo` plan on the active branch.
    plan: Vec<(String, PlanStatus)>,
    show_plan: bool,
    /// Hunk review: the frontend seam the agent loop calls before a reviewed
    /// batch writes.
    reviewer: Arc<review::TuiReviewer>,
    /// Clear the screen and repaint every cell on the next frame.
    repaint: bool,
    /// The attention the bell last rang for.
    attention_rung: Option<String>,
    /// The terminal title last written, so it is only sent on change.
    title: String,
    /// When Ctrl+C on an empty prompt asked for a second press to quit.
    quit_armed: Option<Instant>,
    /// The last frame as drawn, for tests that check the screen.
    #[cfg(test)]
    last_frame: Option<ratatui::buffer::Buffer>,
}

const UNTRUSTED_NOTICE: &str =
    "untrusted: project config, skills, workflows, and tools are off · restart with --trust";

impl App {
    fn new(runtime: Runtime, options: UiOptions) -> Result<Self> {
        let config = runtime.core.config.clone();
        let reviewer = Arc::new(review::TuiReviewer::default());
        runtime.core.set_reviewer(reviewer.clone());
        let paths = runtime.core.paths.clone();
        let theme = Theme::load(
            &config.ui.theme,
            &paths.themes_dir(),
            config.ui.color_mode,
            options.no_color,
        );
        let session_id = match runtime.session.lock() {
            Ok(session) => session.id.clone(),
            Err(poison) => poison.into_inner().id.clone(),
        };
        let warnings = match runtime.session.lock() {
            Ok(session) => session.warnings.clone(),
            Err(poison) => poison.into_inner().warnings.clone(),
        };
        let warnings_seen = warnings.len();
        let used = estimate_used(&runtime.core);
        let window = runtime.core.effective_window().0;
        let trust = config.trust || options.trust;
        let header = HeaderData {
            cwd: crate::platform::fs::display_path(&paths.cwd)
                .display()
                .to_string(),
            git: GitStatus::none(),
            profile: config.profile_name().to_string(),
            model: runtime.core.model.provider.model().to_string(),
            tool_mode: runtime.core.tool_mode_label().unwrap_or_default(),
            logged_in: runtime.core.logged_in(),
            used,
            window,
            completion: 0,
            reasoning: 0,
            tok_s: 0.0,
            cache: None,
            session: short_session_id(&session_id),
            trust,
            window_guess: !runtime.core.effective_window().1.is_reliable(),
        };
        let (bg_tx, bg_rx) = mpsc::unbounded_channel();
        let profile_override = !config.profile_name.trim().is_empty();
        let mut app = App {
            runtime: Some(runtime),
            options,
            config,
            theme,
            profile_override,
            no_color: false,
            header,
            transcript: Transcript::new(false),
            talk: crate::ui::talk::TalkView::default(),
            talk_media: talk::TalkMedia::default(),
            transcript_search: None,
            input: InputState::new(),
            queue: queue::QueueState::default(),
            turn: TurnState {
                agent_rx: None,
                agent_task: None,
                turn_cancel: tokio_util::sync::CancellationToken::new(),
                turn_active: false,
                omni_turn: false,
                turn_state: None,
                cancelling: false,
                turn_started: None,
                stream_phase: StreamPhase::Waiting,
                running_tools: Vec::new(),
                turn_done: false,
                floor_seq: 0,
            },
            telemetry: Telemetry {
                token_events: VecDeque::new(),
                tok_s: 0.0,
                last_usage: None,
                used_tokens: used,
                completion_tokens: 0,
                window,
            },
            completion: CompletionState {
                completion_sources: complete::Sources::default(),
                completion_cache: RefCell::new(None),
                completion_dismissed: RefCell::new(None),
                files_scan: 0,
                models_scan: 0,
                models_pending: false,
            },
            jobs: Jobs {
                bg_tx,
                bg_rx: Some(bg_rx),
                switching: None,
                session_task: None,
                credential_edit: None,
                setting_edit: None,
                config_edit_task: None,
                config_edit_generation: 0,
                confirmed_git: None,
                project_generation: 0,
                workflow_retry: None,
                settings_device_job: None,
                init_job: None,
                bonk_job: None,
                bonk_proposal: None,
            },
            overlay: Overlay {
                modal: None,
                pending_ask: None,
                ask_generation: 0,
                ask_ui: permission::AskUi::default(),
                pending_mode_confirm: None,
                hunk_edit: None,
                theme_before_preview: None,
                settings_generation: 0,
                settings_device_scan: None,
            },
            quit: false,
            fatal: None,
            notice: None,
            warnings_seen,
            debug: false,
            spinner: 0,
            last_width: 0,
            plan: Vec::new(),
            show_plan: true,
            reviewer,
            repaint: false,
            attention_rung: None,
            title: String::new(),
            quit_armed: None,
            #[cfg(test)]
            last_frame: None,
        };
        app.install_asker();
        app.no_color = app.options.no_color;
        app.transcript = Transcript::new(app.config.ui.show_reasoning);
        app.refresh_session_blocks();
        app.refresh_completion_sources(true, true);
        app.warm_models();
        app.spawn_files_refresh();
        app.attach_prompt_history();
        for warning in warnings {
            app.transcript.push_note("session warning", warning, false);
        }
        if !app.header.trust {
            app.set_notice(UNTRUSTED_NOTICE, Role::Warning);
        }
        if !app.header.logged_in {
            app.transcript.push_note("login", LOGIN_HINT, false);
            app.set_notice("no model selected; open /login setup", Role::Warning);
        }
        Ok(app)
    }

    fn core(&self) -> Option<&Arc<Core>> {
        self.runtime.as_ref().map(|runtime| &runtime.core)
    }

    /// Persist Up-arrow history per project, next to its sessions. Skipped
    /// with `--no-session`, which promises not to write session data.
    fn attach_prompt_history(&mut self) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let sessions_enabled = match runtime.session.lock() {
            Ok(session) => session.path.is_some(),
            Err(poison) => poison.into_inner().path.is_some(),
        };
        if sessions_enabled {
            let path = runtime
                .core
                .paths
                .project_sessions_dir()
                .join("prompt_history.jsonl");
            self.input.attach_history_file(path);
        }
    }

    /// Re-read what slash-command arguments complete to. Session previews
    /// read every session file, so they refresh only when asked.
    fn refresh_completion_sources(&mut self, sessions: bool, startup: bool) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let paths = runtime.core.paths.clone();
        let trust = self.config.trust || self.options.trust;
        let sources = &mut self.completion.completion_sources;
        sources.cwd = paths.cwd.clone();
        sources.home = dirs::home_dir();
        sources.themes = available_theme_names(&paths);
        sources.profiles = self
            .config
            .profiles
            .iter()
            .map(|(name, data)| (name.clone(), data.description.clone().unwrap_or_default()))
            .collect();
        sources.skills = if startup {
            indexed_skill_choices(&runtime.startup_skills)
        } else {
            skill_choices(&paths, trust, &runtime.core.surface.tools)
        };
        sources.workflows = available_workflows(&paths, trust)
            .into_iter()
            .map(|name| {
                let description = workflow_description(&name);
                (name, description)
            })
            .collect();
        sources.endpoint = runtime.core.config.model.endpoint.clone();
        if sessions {
            sources.sessions = scan_sessions(&paths)
                .into_iter()
                .map(|item| (item.id, item.preview))
                .collect();
        }
        self.completion.completion_cache.replace(None);
    }

    /// Index the project's files off the event loop for live `@` mentions.
    /// Called at startup and after a turn, when tools may have written files.
    fn spawn_files_refresh(&mut self) {
        let Some(root) = self.core().map(|core| core.paths.cwd.clone()) else {
            return;
        };
        self.completion.files_scan += 1;
        let scan = self.completion.files_scan;
        let tx = self.jobs.bg_tx.clone();
        tokio::spawn(async move {
            let walk_root = root.clone();
            let files = tokio::task::spawn_blocking(move || complete::index_files(&walk_root))
                .await
                .unwrap_or_default();
            let _ = tx.send(BgEvent::Files { root, scan, files });
        });
    }

    /// Both frontends use the listing from runtime setup when available.
    fn warm_models(&mut self) {
        if let Some(models) = self.runtime.as_mut().and_then(|r| r.startup_models.take()) {
            self.install_models(models);
        } else {
            // A fresh runtime supersedes both the previous listing and any
            // pending scan, even when the endpoint URL did not change.
            self.install_models(Vec::new());
            self.spawn_models_refresh();
        }
    }

    fn install_models(&mut self, models: Vec<String>) {
        self.completion.models_pending = false;
        self.completion.completion_sources.models = models;
        self.completion.completion_cache.replace(None);
    }

    /// The picker can join a startup scan or a refresh from a dismissed picker.
    fn spawn_models_refresh(&mut self) {
        if self.completion.models_pending {
            return;
        }
        let Some(core) = self.core() else {
            return;
        };
        let config = core.config.model.clone();
        self.completion.models_scan += 1;
        let scan = self.completion.models_scan;
        self.completion.models_pending = true;
        let tx = self.jobs.bg_tx.clone();
        tokio::spawn(async move {
            let result = probe_endpoint_models(&config)
                .await
                .map_err(|error| error.to_string());
            let _ = tx.send(BgEvent::Models {
                endpoint: config.endpoint,
                scan,
                result,
            });
        });
    }

    async fn handle_bg(&mut self, event: BgEvent) {
        match event {
            BgEvent::ConfirmedGit(event) => self.finish_confirmed_git(event),
            BgEvent::Provider(event) => self.provider_event(event),
            BgEvent::Session(done) => self.finish_session_job(done),
            BgEvent::Files { root, scan, files } => {
                let current = self.core().map(|core| core.paths.cwd.clone());
                if scan != self.completion.files_scan || current.as_deref() != Some(root.as_path())
                {
                    return;
                }
                self.completion.completion_sources.files = Arc::new(files);
                self.completion.completion_cache.replace(None);
            }
            BgEvent::Models {
                endpoint,
                scan,
                result,
            } => {
                if !self.completion.models_pending || scan != self.completion.models_scan {
                    return;
                }
                self.completion.models_pending = false;
                if self
                    .core()
                    .is_none_or(|core| core.config.model.endpoint != endpoint)
                {
                    return;
                }
                self.finish_settings_models(&result);
                self.finish_models_refresh(result);
            }
            BgEvent::SettingsDevices { direction, result } => {
                self.finish_settings_devices(direction, result)
            }
            BgEvent::Permission(pending) => {
                self.close_queue_for_turn_control();
                self.show_permission_request(pending);
            }
            BgEvent::Init(proposal) => self.show_init_proposal(proposal),
            BgEvent::BonkDistill(result) => self.show_bonk_proposal(result),
            BgEvent::OmniFileLoaded { generation, result } => {
                self.talk_file_loaded(generation, result);
            }
            BgEvent::OmniVisionOpened { generation, result } => {
                self.vision_opened(generation, result)
            }
            BgEvent::OmniCaptureOpened { generation, result } => {
                self.capture_opened(generation, result);
            }
            BgEvent::OmniCaptureFinished { generation, result } => {
                self.capture_finished(generation, result);
            }
            BgEvent::OmniCommitSent { generation, result } => {
                self.capture_committed(generation, result);
            }
            BgEvent::OmniPlaybackOpened { generation, result } => {
                self.playback_opened(generation, result);
            }
            BgEvent::LoginPrepared { generation, result } => {
                if self.jobs.switching != Some(Switch::Login(generation)) {
                    return;
                }
                self.jobs.switching = None;
                self.jobs.config_edit_task = None;
                self.finish_explicit_login(result);
            }
            BgEvent::ProjectPrepared { switch, result } => {
                self.finish_project_switch(switch, result);
            }
            BgEvent::Rebuilt { switch, result } => {
                if let Switch::Credential(key, _) = &switch {
                    if self.jobs.switching.as_ref() != Some(&switch) {
                        return;
                    }
                    self.jobs.switching = None;
                    self.jobs.config_edit_task = None;
                    if let Some(edit) = self.jobs.credential_edit.take() {
                        self.finish_credential_edit(key, edit, result);
                    }
                    return;
                }
                if self.jobs.switching.as_ref() != Some(&switch) {
                    return;
                }
                self.jobs.switching = None;
                if let Switch::Setting(key, _) = switch {
                    self.jobs.config_edit_task = None;
                    if let Some(edit) = self.jobs.setting_edit.take() {
                        self.finish_setting_edit(key, edit, result);
                    }
                    return;
                }
                if let Switch::Permission(change) = switch {
                    self.finish_permission_switch(change, result);
                    return;
                }
                let result = result.and_then(|prepared| {
                    let current = self
                        .core()
                        .ok_or_else(|| "no running configuration".to_string())?;
                    let skills = matches!(&switch, Switch::Model(_))
                        .then(|| indexed_skill_choices(prepared.skills()));
                    prepared
                        .commit(current)
                        .map(|core| (core, skills))
                        .map_err(|error| format!("{error:#}"))
                });
                let (core, skills) = match result {
                    Ok(result) => result,
                    Err(error) => {
                        let what = match &switch {
                            Switch::Model(_) => "model change",
                            Switch::Profile(_) => "profile change",
                            Switch::Credential(..)
                            | Switch::Setting(..)
                            | Switch::Login(..)
                            | Switch::Permission(..)
                            | Switch::Git(..)
                            | Switch::Session(_)
                            | Switch::Project(..) => {
                                unreachable!("handled above")
                            }
                        };
                        self.set_notice(format!("{what} failed: {error}"), Role::Error);
                        self.finish_settings_switch();
                        return;
                    }
                };
                self.apply_core(core);
                if let Some(skills) = skills {
                    // The model's actual tool surface and prompt already
                    // used this index. Reuse it, rather than re-reading
                    // every skill on the UI thread before showing success.
                    // A model switch does not change other completion
                    // sources such as themes, workflows or session paths.
                    self.completion.completion_sources.skills = skills;
                    self.completion.completion_sources.endpoint =
                        self.config.model.endpoint.clone();
                    self.completion.completion_cache.replace(None);
                } else {
                    self.refresh_completion_sources(false, false);
                }
                match switch {
                    Switch::Model(name) => {
                        let window = self
                            .core()
                            .map(|core| {
                                format!(
                                    " · context {} ({})",
                                    crate::ui::widgets::format_tokens(core.effective_window().0),
                                    core.effective_window().1.label()
                                )
                            })
                            .unwrap_or_default();
                        self.set_notice(format!("model: {name}{window}"), Role::Success);
                    }
                    Switch::Credential(..)
                    | Switch::Setting(..)
                    | Switch::Login(..)
                    | Switch::Permission(..)
                    | Switch::Git(..)
                    | Switch::Session(_)
                    | Switch::Project(..) => {
                        unreachable!("handled above")
                    }
                    Switch::Profile(name) => match self.persist_default_profile(&name) {
                        Ok(_) => {
                            self.config.default_profile = name.clone();
                            let notice = self.profile_saved_notice(&name);
                            self.set_notice(notice, Role::Success);
                        }
                        Err(error) => self.set_notice(
                            format!("profile: {name}; not saved: {error}"),
                            Role::Warning,
                        ),
                    },
                }
                self.finish_settings_switch();
            }
        }
    }

    /// Rebuild the core for `config` in the background so the TUI keeps
    /// drawing and taking keys while the server loads a model or probes.
    fn spawn_rebuild(&mut self, switch: Switch, config: Config) {
        let Some(old) = self.core().cloned() else {
            return;
        };
        let tx = self.jobs.bg_tx.clone();
        self.set_notice(switch.label(), Role::Muted);
        self.jobs.switching = Some(switch.clone());
        let cancellable = matches!(&switch, Switch::Credential(..) | Switch::Setting(..));
        let task = tokio::spawn(async move {
            let prepared = match &switch {
                Switch::Permission(change) => {
                    app::prepare_permission_rebuild(&old, config, change.mode).await
                }
                _ => app::prepare_rebuild(&old, config).await,
            };
            let result = prepared.map_err(|error| {
                if matches!(&switch, Switch::Credential(..)) {
                    "Could not prepare the connection. Nothing was saved or applied.".into()
                } else {
                    format!("{error:#}")
                }
            });
            let _ = tx.send(BgEvent::Rebuilt { switch, result });
        });
        if cancellable {
            self.jobs.config_edit_task = Some(task.abort_handle());
        }
    }

    /// Wait for background switches to land (tests drive the app without
    /// the event loop).
    #[cfg(test)]
    async fn settle(&mut self) {
        while self.jobs.switching.is_some() {
            let Some(rx) = self.jobs.bg_rx.as_mut() else {
                break;
            };
            let Some(event) = rx.recv().await else {
                break;
            };
            self.handle_bg(event).await;
        }
    }

    /// The completion for the prompt as it stands, or `None` when there is
    /// nothing useful to show.
    fn current_completion(&self) -> Option<Arc<Completion>> {
        let before = self.input.before_cursor();
        if self.completion.completion_dismissed.borrow().as_deref() == Some(before.as_str()) {
            return None;
        }
        let popup = self.input.popup_open();
        if let Some((text, open, cached)) = self.completion.completion_cache.borrow().as_ref()
            && *text == before
            && *open == popup
        {
            return cached.clone();
        }
        let completion = complete::complete(
            &before,
            COMMANDS,
            &self.completion.completion_sources,
            popup,
        )
        .filter(|completion| !completion.is_settled())
        .map(Arc::new);
        self.completion
            .completion_cache
            .replace(Some((before, popup, completion.clone())));
        completion
    }

    /// Esc hides the live `@` popup until the prompt text changes.
    fn dismiss_completion(&mut self) {
        self.completion
            .completion_dismissed
            .replace(Some(self.input.before_cursor()));
        self.input.reset_completion();
    }

    fn accept_candidate(&mut self, completion: &Completion, index: usize) {
        let Some(candidate) = completion.candidates.get(index) else {
            return;
        };
        let command = candidate.value.trim_start_matches('/');
        let insertion = completion.insertion(candidate, complete::takes_args(command));
        self.input
            .replace_before_cursor(completion.start, &insertion);
    }

    /// Tab: complete the token at the cursor. A unique match is accepted; an
    /// ambiguous one first extends to the shared prefix, then opens (or, if
    /// already showing, accepts from) the popup.
    fn tab_complete(&mut self) -> bool {
        let visible = self.current_completion().is_some();
        if !self.input.popup_open() {
            self.input.open_popup();
        }
        let Some(completion) = self.current_completion() else {
            // `/help` + Tab: a settled command that takes arguments gets its
            // separating space.
            let before = self.input.before_cursor();
            if let Some(settled) =
                complete::complete(&before, COMMANDS, &self.completion.completion_sources, true)
                && settled.is_settled()
            {
                self.accept_candidate(&settled, 0);
                return true;
            }
            self.input.reset_completion();
            return false;
        };
        if completion.candidates.len() == 1 {
            self.accept_candidate(&completion, 0);
            return true;
        }
        if !self.input.completion_selected
            && let Some(prefix) = completion.common_extension()
        {
            self.input.replace_before_cursor(completion.start, &prefix);
            self.input.open_popup();
            return true;
        }
        if visible {
            let index = self
                .input
                .completion_index
                .min(completion.candidates.len() - 1);
            self.accept_candidate(&completion, index);
        }
        true
    }

    fn cwd_path(&self) -> PathBuf {
        self.core()
            .map(|core| core.paths.cwd.clone())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn set_notice(&mut self, text: impl Into<String>, role: Role) {
        self.notice = Some((text.into(), role, Instant::now()));
    }

    /// Surface session warnings appended after launch (for example, a failed
    /// background `model.start_command`).
    fn sync_session_warnings(&mut self) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let warnings = match runtime.session.try_lock() {
            Ok(session) => session.warnings.clone(),
            Err(std::sync::TryLockError::WouldBlock) => return, // retry on the next tick
            Err(std::sync::TryLockError::Poisoned(poison)) => poison.into_inner().warnings.clone(),
        };
        if warnings.len() <= self.warnings_seen {
            return;
        }
        for warning in &warnings[self.warnings_seen..] {
            self.transcript
                .push_note("session warning", warning.clone(), false);
            // The note is on screen at the bottom; repeat it only when the
            // reader is scrolled away and would miss it.
            if !self.transcript.follow {
                self.set_notice("new session warning · End to see it", Role::Warning);
            }
        }
        self.warnings_seen = warnings.len();
    }

    fn refresh_session_blocks(&mut self) {
        if let Some(runtime) = &self.runtime {
            let mut session = runtime.session.lock().unwrap_or_else(|e| e.into_inner());
            let _ = session.fsync();
        }
        self.refresh_synced_session_blocks();
    }

    /// The caller that just synchronized a receipt does not sync it twice.
    fn refresh_synced_session_blocks(&mut self) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let blocks = {
            let session = match runtime.session.lock() {
                Ok(session) => session,
                Err(poison) => poison.into_inner(),
            };
            self.plan = plan_snapshot(&session);
            render::blocks_from_session_after(&session, self.turn.floor_seq)
        };
        if self.talk.enabled {
            self.talk.restore(&blocks);
        }
        self.transcript.set_session(blocks);
        self.telemetry.used_tokens = estimate_used(&runtime.core);
        self.header.used = self.telemetry.used_tokens;
        self.header.window = self.telemetry.window;
        self.header.completion = self.telemetry.completion_tokens;
        self.sync_banner();
    }

    /// Refresh the welcome card and the context-window confidence marker.
    fn sync_banner(&mut self) {
        let Some(runtime) = &self.runtime else {
            return;
        };
        let core = &runtime.core;
        let (window_size, source) = core.effective_window();
        self.header.window_guess = !source.is_reliable();
        // The status line already names the model, context, and directory;
        // the card adds only what needs attention.
        let mut rows = Vec::new();
        if !core.logged_in() {
            rows.push((
                "login".to_string(),
                "not logged in · /login setup".to_string(),
                true,
            ));
        }
        if !source.is_reliable() {
            rows.push((
                "context".to_string(),
                format!(
                    "{} context is a guess · {}",
                    crate::ui::widgets::format_tokens(window_size),
                    source.label()
                ),
                true,
            ));
        }
        if core.config.verify.steps.is_empty() {
            rows.push((
                "verify".to_string(),
                "verify not configured · /verify to set it up".to_string(),
                false,
            ));
        }
        self.transcript.set_banner(Some(render::Block {
            kind: render::BlockKind::Banner {
                title: format!("Totality {}", env!("CARGO_PKG_VERSION")),
                rows,
                hint: "/help for commands".into(),
            },
            ts: None,
        }));
    }

    fn update_from_core(&mut self, used_tokens: u32) {
        if self.guarded_talk_picker().is_some() {
            self.overlay.modal = None;
        }
        let Some(runtime) = &self.runtime else {
            return;
        };
        let config = runtime.core.config.clone();
        self.config = config;
        self.header.model = runtime.core.model.provider.model().to_string();
        self.header.logged_in = runtime.core.logged_in();
        self.header.profile = self.config.profile_name().to_string();
        self.header.tool_mode = runtime.core.tool_mode_label().unwrap_or_default();
        self.header.trust = self.config.trust || self.options.trust;
        self.telemetry.window = runtime.core.effective_window().0;
        self.header.window = self.telemetry.window;
        self.header.cwd = crate::platform::fs::display_path(&runtime.core.paths.cwd)
            .display()
            .to_string();
        if let Ok(session) = runtime.session.lock() {
            self.header.session = short_session_id(&session.id);
        }
        self.telemetry.used_tokens = used_tokens;
        self.header.used = self.telemetry.used_tokens;
        self.sync_banner();
        self.install_asker();
    }

    /// Returns whether the header changed (the watcher reports every few
    /// seconds whether or not anything moved).
    fn apply_git(&mut self, status: GitStatus) -> bool {
        if self.header.git == status {
            return false;
        }
        self.header.git = status;
        true
    }

    fn draw<B>(&mut self, terminal: &mut Terminal<B>) -> Result<()>
    where
        B: ratatui::backend::Backend + std::io::Write,
        B::Error: Send + Sync + 'static,
    {
        // Terminals that support synchronized output (DEC 2026) show the
        // whole frame at once instead of painting it as bytes arrive; others
        // ignore the markers. The opening marker is flushed right away so
        // nothing stays buffered if rendering panics (the restore path ends
        // the update before leaving the alternate screen).
        let _ = execute!(terminal.backend_mut(), BeginSynchronizedUpdate);
        let drawn = self.draw_frame(terminal);
        let _ = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
        let title = self.window_title();
        if title != self.title {
            let _ = execute!(terminal.backend_mut(), SetTitle(&title));
            self.title = title;
        }
        // Ring once when something new starts waiting on the user, so a
        // question is noticed from another window or tab.
        let waiting = self.attention().map(|attention| attention.key());
        if waiting != self.attention_rung {
            if waiting.is_some() && self.config.ui.bell {
                let _ = terminal.backend_mut().write_all(b"\x07");
                let _ = std::io::Write::flush(terminal.backend_mut());
            }
            self.attention_rung = waiting;
        }
        drawn
    }

    /// The terminal title: the state at a glance from another tab or a
    /// multiplexer's window list.
    fn window_title(&self) -> String {
        let place = std::path::Path::new(&self.header.cwd)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("totality");
        let attention = self.attention();
        let state = if attention.is_some() {
            "? "
        } else if self.turn.turn_active {
            "◐ "
        } else if self.turn.turn_done {
            "✓ "
        } else {
            ""
        };
        let suffix = attention
            .map(|attention| format!(" · needs you: {}", attention.what.to_lowercase()))
            .unwrap_or_default();
        format!("{state}{place} · totality{suffix}")
    }

    fn composer_contact(&self) -> render::ComposerContact {
        let raw = render::ComposerContact::classify(
            self.input.textarea.lines(),
            self.turn.turn_active,
            self.turn.omni_turn,
            self.jobs.switching.is_some(),
            self.header.logged_in,
            self.input.completion_selected,
        );
        if raw == render::ComposerContact::Command
            && (self.turn.turn_active
                || self.jobs.switching.is_some()
                || self.talk_media.busy_for_switch())
            && let Some(held) = self.held_command(self.enter_completion().as_ref())
        {
            return held;
        }
        if self.input.conceals_command() {
            return render::ComposerContact::RevealCommand;
        }
        raw
    }

    fn draw_frame<B>(&mut self, terminal: &mut Terminal<B>) -> Result<()>
    where
        B: ratatui::backend::Backend,
        B::Error: Send + Sync + 'static,
    {
        // Pick up a size change now, so the layout below matches the frame.
        terminal
            .autoresize()
            .context("cannot read the terminal size")?;
        let size = terminal.get_frame().area();
        if std::mem::take(&mut self.repaint) {
            // Forget what ratatui believes is on screen and clear it, so the
            // next frame rewrites every cell. Recovers from anything that
            // drew behind our back. (`Terminal::clear` would query the
            // cursor position, which stalls on terminals that never answer.)
            terminal
                .resize(Rect::new(0, 0, size.width, size.height))
                .context("cannot repaint the terminal")?;
        }
        self.last_width = size.width as usize;
        let debug_lines = if self.debug {
            self.debug_lines()
        } else {
            Vec::new()
        };
        let activity = self.activity();
        let plan = self.visible_plan();
        // Approval requests contain exact commands, diffs and provenance
        // evidence in the standard transcript. Temporarily show that full
        // context (not a compact tool summary) while retaining the talk-mode
        // state, device lifecycle and same session.
        let talk_view = self.talk_compact() || self.talk_setup_background();
        let protocol = talk_view.then(|| {
            self.core()
                .ok_or_else(|| "no model selected".to_string())
                .and_then(|core| crate::agent::omni::availability(core))
        });
        let talk_hint = self.talk_input_hint();
        let busy = self.turn.turn_active;
        let blocked = self.attention().is_some_and(|attention| attention.blocking);
        self.input
            .set_placeholder(if self.overlay.hunk_edit.is_some() {
                "editing hunk · Enter saves · Esc cancels"
            } else if self.overlay.pending_ask.is_some() {
                "↑↓ Enter answer · or type a message to deny and tell the model"
            } else if blocked {
                "keys answer the question above · the agent waits for you"
            } else if self.queue.is_editing() {
                "editing queue · Enter saves · Esc cancels"
            } else if busy && self.turn.omni_turn {
                "Draft kept · Tab actions · Esc stop"
            } else if busy {
                "steer this turn · Alt+J: next turn · Alt+Q: queue"
            } else if talk_view {
                talk_hint
            } else if self.jobs.switching.is_some() {
                "type ahead · send again when ready"
            } else {
                "ask anything · / for commands"
            });
        let text_width = size.width.saturating_sub(render::PROMPT_WIDTH + 1) as usize;
        // Do not let hidden search controls compete with a permission or modal.
        if self.overlay.pending_ask.is_some()
            || self.overlay.pending_mode_confirm.is_some()
            || self.overlay.modal.is_some()
            || self.overlay.hunk_edit.is_some()
        {
            self.cancel_transcript_search();
        }
        let mut footer = self.footer();
        if self.transcript_search.is_some() {
            footer.notice = Some(String::new());
        }
        let permission_choices = self.permission_choices();
        let rects = render::split_with(
            Rect::new(0, 0, size.width, size.height),
            render::LayoutSpec {
                input_lines: self.input.visual_rows(text_width),
                debug_lines: debug_lines.len(),
                activity: activity.is_some(),
                plan_rows: if talk_view {
                    0
                } else {
                    render::plan_rows(&plan)
                },
                permission_rows: permission_choices.len(),
                footer: !footer.is_empty(),
            },
        );
        if !talk_view {
            self.transcript
                .set_viewport(rects.transcript.height as usize);
            let show_reasoning = self.config.ui.show_reasoning;
            let transcript_changed =
                self.transcript.is_dirty() || self.last_width != self.transcript.width();
            self.transcript
                .prepare(self.last_width, &self.theme, show_reasoning);
            self.refresh_transcript_search(transcript_changed);
        }
        if let Some(search) = &self.transcript_search {
            footer.notice = Some(search.footer());
            footer.notice_role = Role::Accent;
            footer.hints.clear();
            footer.status.clear();
        }
        self.input.apply_theme(&self.theme);
        self.input
            .fit_viewport(text_width as u16, rects.input.height.saturating_sub(2));

        let completion = if self.transcript_search.is_none() {
            self.current_completion()
        } else {
            None
        };
        let completion_title = completion
            .as_ref()
            .map(|completion| completion.kind.title())
            .unwrap_or("");
        let completions: Vec<(String, String)> = completion
            .map(|completion| {
                completion
                    .candidates
                    .iter()
                    .map(|candidate| (candidate.label.clone(), candidate.description.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let completion_index = self
            .input
            .completion_index
            .min(completions.len().saturating_sub(1));
        let header = self.header.clone();
        if let Some(view) = self.guarded_talk_picker() {
            view.mark_consent_visible(false);
        }
        let modal = self.overlay.modal.as_ref();
        let transcript = &self.transcript;
        let input = &self.input.textarea;
        let attention = if talk_view { self.attention() } else { None };
        let destination = if talk_view {
            self.core().and_then(|core| {
                let endpoint =
                    url::Url::parse(crate::agent::omni::effective_endpoint(core)).ok()?;
                let local = match endpoint.host()? {
                    url::Host::Ipv4(ip) => ip.is_loopback(),
                    url::Host::Ipv6(ip) => ip.is_loopback(),
                    url::Host::Domain(host) => host.eq_ignore_ascii_case("localhost"),
                };
                (!local).then(|| endpoint.origin().ascii_serialization())
            })
        } else {
            None
        };
        let talk_presentation = protocol.as_ref().map(|protocol| {
            self.talk_presentation(
                &plan,
                attention.as_ref().map(|attention| attention.what.as_str()),
                protocol.as_ref().map(|name| *name).map_err(String::as_str),
                destination.as_deref(),
            )
        });

        let _completed = terminal
            .draw(|frame| {
                let scene = render::Scene {
                    header: header.clone(),
                    transcript,
                    transcript_match: self
                        .transcript_search
                        .as_ref()
                        .and_then(transcript_search::Search::row),
                    transcript_query: self
                        .transcript_search
                        .as_ref()
                        .map(|search| search.query.to_lowercase())
                        .unwrap_or_default(),
                    input,
                    debug_lines: debug_lines.clone(),
                    footer: footer.clone(),
                    completions: completions.clone(),
                    completion_index,
                    completion_title,
                    permission_choices: &permission_choices,
                    modal,
                    activity: activity.clone(),
                    plan: if talk_view { Vec::new() } else { plan.clone() },
                    busy,
                };
                let fragments = self
                    .transcript_search
                    .as_ref()
                    .map_or(&[][..], |search| search.fragments());
                render::draw_with_fragments(
                    frame,
                    &scene,
                    &self.theme,
                    fragments,
                    talk_presentation.as_ref(),
                    (!talk_view
                        && !blocked
                        && self.overlay.modal.is_none()
                        && self.overlay.pending_ask.is_none()
                        && self.overlay.hunk_edit.is_none()
                        && self.overlay.pending_mode_confirm.is_none()
                        && self.transcript_search.is_none()
                        && !self.queue.is_editing())
                    .then(|| self.composer_contact()),
                );
                if let Some(search) = &self.transcript_search
                    && rects.footer.height > 0
                    && rects.footer.width > 0
                {
                    frame.set_cursor_position((
                        rects.footer.x + search.cursor_x().min(rects.footer.width - 1),
                        rects.footer.y,
                    ));
                }
            })
            .context("cannot draw the TUI")?;
        if !self.talk_compact() || !completions.is_empty() || self.queue.is_editing() {
            self.talk.invalidate_buttons();
        }
        #[cfg(test)]
        {
            self.last_frame = Some(_completed.buffer.clone());
        }
        Ok(())
    }

    fn footer(&self) -> FooterData {
        // Something waiting on the user takes the whole footer: the keys that
        // answer it on the left, a badge that cannot be missed on the right.
        if let Some(attention) = self.attention() {
            return FooterData {
                hints: attention.keys,
                hints_role: Role::Warning,
                status: if let Some(source) = self.talk_media.vision_label() {
                    format!(" {source} + MIC ON · Ctrl+C cancel ")
                } else {
                    match (attention.blocking, self.talk_media.recording()) {
                        (true, true) => " WAITING FOR YOU · MIC ON ".into(),
                        (true, false) => " WAITING FOR YOU ".into(),
                        (false, true) => " ACTION NEEDED · MIC ON ".into(),
                        (false, false) => " ACTION NEEDED ".into(),
                    }
                },
                status_role: Role::Warning,
                status_badge: true,
                notice: None,
                notice_role: Role::Warning,
            };
        }
        // Otherwise the footer speaks only when something is off the default:
        // a notice or a permission mode. Key help lives in /help, progress
        // in the activity line, and scrolling in the transcript's badge.
        let (status, status_role) = self
            .permission_status()
            .unwrap_or((String::new(), Role::Muted));
        let (notice, notice_role) = match &self.notice {
            Some((text, role, _)) => (Some(text.clone()), *role),
            None => (None, Role::Warning),
        };
        FooterData {
            hints: if self.queue.is_editing() {
                "Enter save · Esc cancel edit".into()
            } else if self.turn.omni_turn {
                "Esc stop · Tab actions".into()
            } else if self.turn.turn_active && !self.talk.enabled {
                // The contact line owns Enter. A slash command cannot be a
                // queued follow-up, so do not advertise Alt+J while editing it.
                let slash = self
                    .input
                    .textarea
                    .lines()
                    .iter()
                    .map(|s| s.trim_start())
                    .find(|s| !s.is_empty())
                    .is_some_and(|s| s.starts_with('/'));
                if slash || self.input.conceals_command() {
                    "Alt+Q view queue".into()
                } else {
                    "Alt+J queue next turn · Alt+Q view queue".into()
                }
            } else if self.turn.turn_active {
                "Enter steer · Alt+J next turn · Alt+Q queue".into()
            } else if self.talk.enabled {
                if self.text_via_chat() {
                    "Enter → chat · Tab actions".into()
                } else {
                    "Enter → realtime · Tab actions".into()
                }
            } else {
                String::new()
            },
            hints_role: Role::Muted,
            status,
            status_role,
            status_badge: false,
            notice,
            notice_role,
        }
    }

    /// The live status line: what the agent is doing right now.
    fn activity(&self) -> Option<ActivityData> {
        // Waiting on the user outranks everything the agent is doing: the
        // spinner stops, so it never looks like work is still happening.
        if let Some(attention) = self.attention() {
            return Some(ActivityData {
                spinner: if attention.blocking { "▶" } else { "●" },
                label: format!("Needs you: {}", attention.what),
                detail: attention.subject,
                meta: attention.keys,
                role: Role::Warning,
                attention: true,
            });
        }
        let spinner = SPINNER[self.spinner % SPINNER.len()];
        if !self.turn.turn_active {
            return self.jobs.switching.as_ref().map(|switch| ActivityData {
                spinner,
                label: switch.label(),
                detail: String::new(),
                meta: "the prompt stays editable".into(),
                role: Role::Accent,
                attention: false,
            });
        }
        let elapsed = self
            .turn
            .turn_started
            .map(|at| at.elapsed().as_secs())
            .unwrap_or(0);
        let mut meta = vec![render::elapsed_label(elapsed)];
        if self.telemetry.completion_tokens > 0 {
            meta.push(format!(
                "↓ {} tokens",
                crate::ui::widgets::format_tokens(self.telemetry.completion_tokens)
            ));
        }
        if self.turn.cancelling {
            meta.push("ctrl+c to force quit".into());
            return Some(ActivityData {
                spinner,
                label: "Interrupting…".into(),
                detail: String::new(),
                meta: meta.join(" · "),
                role: Role::Warning,
                attention: false,
            });
        }
        meta.push("esc to interrupt".into());
        let (label, detail) = match (self.turn.turn_state, self.turn.running_tools.as_slice()) {
            (_, [tool]) => (
                format!("Running {}", tool.name),
                format!(
                    "· {} ({})",
                    tool.summary,
                    render::elapsed_label(tool.started.elapsed().as_secs())
                ),
            ),
            (_, [_, ..]) => (
                format!("Running {} tools", self.turn.running_tools.len()),
                format!(
                    "· {}",
                    self.turn
                        .running_tools
                        .iter()
                        .map(|tool| tool.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ),
            (Some(AgentState::StreamModel), []) => match self.turn.stream_phase {
                StreamPhase::Waiting => ("Waiting for the model…".into(), String::new()),
                StreamPhase::Thinking => ("Thinking…".into(), String::new()),
                StreamPhase::Writing => ("Writing…".into(), String::new()),
            },
            (Some(AgentState::Compact), []) => ("Compacting context…".into(), String::new()),
            (Some(AgentState::ToolBatch), []) => ("Running tools…".into(), String::new()),
            (Some(AgentState::PostTool), []) => ("Reading tool results…".into(), String::new()),
            (Some(AgentState::SettleGates), []) => ("Verifying…".into(), String::new()),
            _ => ("Preparing context…".into(), String::new()),
        };
        // The model's phases glow like the sun; the harness's like the moon.
        let role = if self.turn.running_tools.is_empty()
            && self.turn.turn_state == Some(AgentState::StreamModel)
        {
            Role::Sun
        } else {
            Role::Moon
        };
        Some(ActivityData {
            spinner,
            label,
            detail,
            meta: meta.join(" · "),
            role,
            attention: false,
        })
    }

    /// The plan shows while there is open work, or during a turn.
    fn visible_plan(&self) -> Vec<(String, PlanStatus)> {
        let open = self
            .plan
            .iter()
            .any(|(_, status)| *status != PlanStatus::Completed);
        if self.show_plan && (open || self.turn.turn_active) {
            self.plan.clone()
        } else {
            Vec::new()
        }
    }

    fn refresh_plan(&mut self) {
        if let Some(runtime) = &self.runtime {
            let session = match runtime.session.lock() {
                Ok(session) => session,
                Err(poison) => poison.into_inner(),
            };
            self.plan = plan_snapshot(&session);
        }
    }

    fn debug_lines(&self) -> Vec<String> {
        let Some(runtime) = &self.runtime else {
            return Vec::new();
        };
        let (session_path, session_id) = match runtime.session.try_lock() {
            Ok(session) => (
                session
                    .path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| "(ephemeral)".into()),
                session.id.clone(),
            ),
            Err(std::sync::TryLockError::WouldBlock) => {
                ("busy".into(), self.header.session.clone())
            }
            Err(std::sync::TryLockError::Poisoned(poison)) => {
                let session = poison.into_inner();
                (
                    session
                        .path
                        .as_ref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "(ephemeral)".into()),
                    session.id.clone(),
                )
            }
        };
        vec![
            format!(
                "debug · turn={} state={} spinner={}",
                if self.turn.turn_active {
                    "active"
                } else {
                    "idle"
                },
                state_label(self.turn.turn_state),
                self.spinner,
            ),
            format!(
                "tokens {}/{} · {:.2} chars/token · completion {}",
                self.telemetry.used_tokens,
                self.telemetry.window,
                runtime.core.model.budget.chars_per_token,
                self.telemetry.completion_tokens,
            ),
            format!(
                "last call · {}",
                self.telemetry
                    .last_usage
                    .as_ref()
                    .map(|usage| usage.perf_line())
                    .filter(|line| !line.is_empty())
                    .unwrap_or_else(|| "no timings yet".into()),
            ),
            format!(
                "provider {} · model {} · window {} ({})",
                self.config.model.endpoint,
                runtime.core.model.provider.model(),
                runtime.core.effective_window().0,
                runtime.core.effective_window().1.label(),
            ),
            format!(
                "profile {} · trust {} · theme {}",
                self.config.profile_name(),
                self.header.trust,
                self.theme.name,
            ),
            format!("session {session_id} · {session_path}"),
            format!(
                "git {} · tools {}",
                self.header.git.label(),
                runtime.core.surface.tools.len(),
            ),
        ]
    }

    /// Advance timers. Returns whether anything visible changed, so an idle
    /// TUI does not redraw ten times a second.
    fn tick_timers(&mut self, pause_spinner: bool) -> bool {
        let animating = !pause_spinner && (self.turn.turn_active || self.jobs.switching.is_some());
        if animating {
            self.spinner = (self.spinner + 1) % SPINNER.len();
        }
        let warnings = self.warnings_seen;
        self.sync_session_warnings();
        let mut changed = animating || warnings != self.warnings_seen;
        if let Some((_, _, at)) = &self.notice
            && at.elapsed() > Duration::from_secs(8)
        {
            self.notice = None;
            changed = true;
        }
        // The quit hint must not outlive the window it describes.
        if let Some(at) = self.quit_armed
            && at.elapsed() > QUIT_CONFIRM_WINDOW
        {
            self.quit_armed = None;
            if self
                .notice
                .as_ref()
                .is_some_and(|(text, ..)| text == "press Ctrl+C again to exit")
            {
                self.notice = None;
                changed = true;
            }
        }
        let before = (self.telemetry.tok_s, self.header.completion);
        let now = Instant::now();
        while let Some((at, _)) = self.telemetry.token_events.front() {
            if now.duration_since(*at) > Duration::from_secs(3) {
                self.telemetry.token_events.pop_front();
            } else {
                break;
            }
        }
        let total: u64 = self
            .telemetry
            .token_events
            .iter()
            .map(|(_, tokens)| *tokens)
            .sum();
        // Live estimate while tokens flow; afterwards the last measured rate
        // instead of decaying to zero.
        self.telemetry.tok_s = if total > 0 {
            total as f32 / 3.0
        } else {
            self.telemetry
                .last_usage
                .as_ref()
                .and_then(|usage| usage.tokens_per_sec)
                .unwrap_or(0.0)
        };
        self.header.tok_s = self.telemetry.tok_s;
        self.header.completion = self.telemetry.completion_tokens;
        // Cell-layout dirtiness belongs to the classic renderer; the native
        // document does not prepare cells and must not spin waiting for it.
        changed || before != (self.telemetry.tok_s, self.header.completion)
    }

    fn record_tokens(&mut self, tokens: u64) {
        self.telemetry
            .token_events
            .push_back((Instant::now(), tokens));
    }

    fn start_turn(&mut self, text: String) {
        self.start_turn_on(text, true);
    }

    /// A prompt queued by an ordinary chat turn belongs to that provider.
    /// A view switch must never silently send it to a separately configured
    /// realtime endpoint, particularly a remote media endpoint.
    fn start_text_turn(&mut self, text: String) {
        self.start_turn_on(text, false);
    }

    fn start_turn_on(&mut self, text: String, use_talk_view: bool) {
        if self.turn.turn_active {
            self.set_notice(
                "a turn is running; press Esc to cancel first",
                Role::Warning,
            );
            return;
        }
        if text.trim().is_empty() {
            return;
        }
        if let Some(switch) = &self.jobs.switching {
            let label = switch.label();
            self.set_notice(
                format!("{label} send again when it finishes"),
                Role::Warning,
            );
            return;
        }
        let Some(runtime) = &self.runtime else {
            return;
        };
        if !runtime.core.logged_in() {
            self.transcript.push_note("login", LOGIN_HINT, false);
            self.set_notice("no model selected; open /login setup", Role::Warning);
            return;
        }
        let core = runtime.core.clone();
        if use_talk_view && self.start_talk_text(text.clone()) {
            return;
        }
        self.reset_talk_media();
        self.begin_ui_turn(&text);
        let (tx, rx) = mpsc::unbounded_channel();
        self.reviewer.attach(&tx);
        self.turn.agent_rx = Some(rx);
        let token = core.cancel.child_token();
        self.turn.turn_cancel = token.clone();
        self.turn.agent_task = Some(crate::agent::spawn_turn(core, text, tx, token));
    }

    fn begin_ui_turn(&mut self, text: &str) {
        self.transcript.begin_turn(text);
        if self.talk.enabled {
            self.talk.begin(text);
        }
        self.turn.turn_active = true;
        self.turn.omni_turn = false;
        self.turn.turn_done = false;
        self.turn.cancelling = false;
        self.turn.turn_state = Some(AgentState::AssembleContext);
        self.turn.turn_started = Some(Instant::now());
        self.turn.stream_phase = StreamPhase::Waiting;
        self.turn.running_tools.clear();
        self.telemetry.completion_tokens = 0;
        self.header.reasoning = 0;
        self.telemetry.tok_s = 0.0;
        self.telemetry.token_events.clear();
        self.notice = None;
    }

    fn cancel_turn(&mut self) {
        if !self.turn.turn_active {
            return;
        }
        self.turn.cancelling = true;
        // Signal the callback/starting device token before waiting for local
        // stream cleanup; no new audio may be captured while devices close.
        self.turn.turn_cancel.cancel();
        self.cancel_talk_media();
    }

    fn finish_turn(&mut self, outcome: Option<TurnOutcome>) {
        let successful = !self.turn.cancelling
            && outcome.as_ref().is_some_and(|outcome| {
                outcome.status == TurnStatus::Done && outcome.error.is_none()
            });
        self.finish_talk_media(successful);
        let was_omni = std::mem::take(&mut self.turn.omni_turn);
        self.close_queue_for_turn_control();
        // An unanswered question dies with its turn.
        if let Some(pending) = self.overlay.pending_ask.take() {
            let _ = pending.reply.send(crate::policy::AskAnswer::Deny);
        }
        self.turn.turn_active = false;
        self.turn.turn_done = true;
        // A queued Done may predate the cancel key we just handled. The
        // completed work stays completed, but never dispatch a queued turn.
        let was_cancelling = std::mem::take(&mut self.turn.cancelling);
        self.turn.turn_state = None;
        self.turn.turn_started = None;
        self.turn.running_tools.clear();
        self.reviewer.detach();
        self.overlay.hunk_edit = None;
        self.turn.agent_rx = None;
        self.turn.agent_task = None;
        self.transcript.finish_turn();
        // Messages queued after the last step: a finished turn sends them as
        // the next prompt; a cancelled or failed one puts them back in the
        // prompt so nothing typed is lost.
        let leftover = self
            .core()
            .map(|core| core.take_steering())
            .unwrap_or_default();
        self.transcript.set_queued(&[], &[]);
        // Also syncs the session file.
        self.refresh_session_blocks();
        // Tools may have created or removed files; refresh `@` suggestions.
        self.spawn_files_refresh();
        let finished_cleanly = outcome
            .as_ref()
            .is_some_and(|outcome| outcome.status == TurnStatus::Done && outcome.error.is_none());
        match outcome {
            Some(outcome) => {
                // An exact error (for example `budget_static`) is the notice;
                // the generic status text below must not replace it.
                let has_error = outcome.error.is_some();
                if let Some((code, message)) = outcome.error {
                    let detail = format!("{code}: {message}");
                    // A recoverable guard already emitted an Error event.
                    if self
                        .notice
                        .as_ref()
                        .is_none_or(|(text, _, _)| text != &detail)
                    {
                        self.transcript.push_note("error", detail.clone(), true);
                    }
                    self.set_notice(detail, Role::Error);
                }
                match outcome.status {
                    TurnStatus::Done => {}
                    TurnStatus::Cancelled => {
                        if was_omni
                            && let Some(fault) =
                                self.talk_media.capture_failure_notice().map(str::to_owned)
                        {
                            self.set_notice(fault, Role::Error);
                        } else if !has_error {
                            self.set_notice("turn cancelled", Role::Warning);
                        }
                    }
                    TurnStatus::Budget if has_error => {}
                    TurnStatus::Budget => {
                        self.set_notice(
                            "turn stopped: checkpoint reached with no progress",
                            Role::Warning,
                        );
                    }
                    TurnStatus::Stalled => {
                        self.set_notice("turn stopped: stalled", Role::Warning);
                    }
                    TurnStatus::ContextTruncated => {
                        self.set_notice(
                            "turn stopped: the prompt was truncated; /compact or /new",
                            Role::Error,
                        );
                    }
                    TurnStatus::Blocked if has_error => {}
                    TurnStatus::Blocked => {
                        self.set_notice("turn blocked by a guard", Role::Error);
                    }
                    TurnStatus::Error => {
                        if self.notice.is_none() {
                            self.set_notice("turn failed", Role::Error);
                        }
                    }
                }
            }
            None => {
                self.transcript
                    .push_note("error", "agent task ended unexpectedly", true);
                self.set_notice("agent task ended unexpectedly", Role::Error);
            }
        }
        self.finish_queue(leftover, finished_cleanly && !was_cancelling && !was_omni);
    }

    fn handle_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::TurnStarted {
                model,
                profile,
                tool_mode,
            } => {
                self.header.logged_in = !model.trim().is_empty();
                self.header.model = model;
                self.header.profile = profile;
                self.header.tool_mode = tool_mode;
                self.turn.turn_state = Some(AgentState::AssembleContext);
            }
            AgentEvent::State(state) => {
                if state == AgentState::StreamModel && self.turn.turn_state != Some(state) {
                    self.turn.stream_phase = StreamPhase::Waiting;
                }
                self.turn.turn_state = Some(state);
            }
            AgentEvent::Discard { chars } => {
                self.transcript.discard_text(chars);
                if self.talk.enabled || self.turn.omni_turn {
                    self.talk.discard_text(chars);
                }
            }
            AgentEvent::ToolProgress { call_id, tail } => {
                self.transcript.tool_progress(&call_id, &tail);
            }
            AgentEvent::Steered(text) => {
                self.transcript.steered(&text);
                self.sync_queue();
            }
            AgentEvent::TextDelta(text) => {
                let tokens = (text.chars().count() as u64).div_ceil(4).max(1);
                self.record_tokens(tokens);
                self.telemetry.completion_tokens = self
                    .telemetry
                    .completion_tokens
                    .saturating_add(tokens as u32);
                self.turn.stream_phase = StreamPhase::Writing;
                self.transcript.text_delta(&text);
                if self.talk.enabled || self.turn.omni_turn {
                    self.talk.text_delta(&text);
                }
            }
            AgentEvent::ReasoningDelta(text) => {
                let tokens = (text.chars().count() as u64).div_ceil(4).max(1);
                self.record_tokens(tokens);
                if self.turn.stream_phase == StreamPhase::Waiting {
                    self.turn.stream_phase = StreamPhase::Thinking;
                }
                self.transcript.reasoning_delta(&text);
            }
            AgentEvent::ToolStarted {
                call_id,
                name,
                summary,
            } => {
                self.turn.turn_state = Some(AgentState::ToolBatch);
                self.transcript.tool_started(&call_id, &name, &summary);
                if self.talk.enabled || self.turn.omni_turn {
                    self.talk.tool_start(&call_id, &name, &summary);
                }
                self.turn.running_tools.push(RunningTool {
                    call_id,
                    name,
                    summary,
                    started: Instant::now(),
                });
            }
            AgentEvent::ToolFinished {
                call_id,
                name,
                is_error,
                duration_ms,
                preview,
                artifact,
            } => {
                if self.talk.enabled || self.turn.omni_turn {
                    self.talk.tool_finish(&call_id, &name, is_error);
                }
                self.transcript.tool_finished(
                    &call_id,
                    &name,
                    is_error,
                    duration_ms,
                    &preview,
                    artifact,
                );
                self.turn
                    .running_tools
                    .retain(|tool| tool.call_id != call_id);
                if name == "todo" {
                    self.refresh_plan();
                }
            }
            AgentEvent::Usage(usage) => {
                if usage.prompt_tokens > 0 {
                    self.telemetry.used_tokens = usage.prompt_tokens;
                    self.header.used = usage.prompt_tokens;
                    self.header.cache = usage
                        .cached_tokens
                        .map(|cached| (cached.min(usage.prompt_tokens), usage.prompt_tokens));
                }
                self.telemetry.completion_tokens = usage.completion_tokens;
                self.header.completion = usage.completion_tokens;
                self.header.reasoning = usage.reasoning_tokens.unwrap_or(0);
                self.telemetry.last_usage = Some(usage);
            }
            AgentEvent::Context { used, window } => {
                self.telemetry.used_tokens = used;
                self.telemetry.window = window;
                self.header.used = used;
                self.header.window = window;
            }
            AgentEvent::WindowDetected { window, source } => {
                self.telemetry.window = window;
                self.header.window = window;
                self.header.window_guess = false;
                self.sync_banner();
                self.set_notice(
                    format!(
                        "context window: {} ({source})",
                        crate::ui::widgets::format_tokens(window)
                    ),
                    Role::Success,
                );
            }
            AgentEvent::Compacted {
                summary,
                tokens_before,
            } => {
                let preview = clip_end(
                    &summary.split_whitespace().collect::<Vec<_>>().join(" "),
                    160,
                );
                self.transcript.turn_note_recorded(
                    "compacted",
                    &format!("{tokens_before} tokens before · {preview}"),
                    false,
                );
            }
            AgentEvent::Notice(message) => {
                self.transcript.turn_note("notice", &message, false);
                self.set_notice(message, Role::Muted);
            }
            AgentEvent::RecordedNotice(message) => {
                self.transcript
                    .turn_note_recorded("notice", &message, false);
                self.set_notice(message, Role::Muted);
            }
            AgentEvent::HunkReview { id, hunks } => {
                self.close_queue_for_turn_control();
                self.overlay.hunk_edit = None;
                self.overlay.modal = Some(ModalData::HunkReview(HunkReviewModal::new(id, hunks)));
                self.set_notice(
                    "review the proposed hunks · a accept · r reject · e edit · Enter apply",
                    Role::Accent,
                );
            }
            AgentEvent::Provenance {
                origin,
                warning,
                approval_required,
                ..
            } => {
                if let Some(warning) = warning {
                    self.transcript.turn_note("provenance", &warning, true);
                    self.set_notice(
                        if approval_required {
                            format!("{origin}: injection warning; sensitive actions will ask before running")
                        } else {
                            format!("{origin}: injection warning")
                        },
                        Role::Warning,
                    );
                }
            }
            AgentEvent::Guard { code, message } => {
                self.transcript.turn_note(&code, &message, true);
            }
            AgentEvent::Error {
                code,
                message,
                recoverable,
            } => {
                self.transcript.turn_error(&code, &message);
                self.set_notice(
                    format!(
                        "{code}: {message}{}",
                        if recoverable { "" } else { " (fatal)" }
                    ),
                    Role::Error,
                );
            }
            AgentEvent::TurnDone(outcome) => {
                self.finish_turn(Some(outcome));
            }
        }
    }

    async fn shutdown(&mut self) {
        if let Some(cancel) = self.jobs.session_task.take() {
            cancel.cancel();
        }
        if let Some((cancel, mut job)) = self.jobs.settings_device_job.take() {
            cancel.cancel();
            if tokio::time::timeout(Duration::from_secs(2), &mut job)
                .await
                .is_err()
            {
                job.abort();
                let _ = job.await;
            }
        }
        self.reset_talk_media();
        if self.turn.turn_active {
            self.turn.turn_cancel.cancel();
            if let Some(core) = self.core() {
                core.cancel.cancel();
            }
            if let Some(mut handle) = self.turn.agent_task.take()
                && tokio::time::timeout(Duration::from_secs(2), &mut handle)
                    .await
                    .is_err()
            {
                handle.abort();
            }
        }
        if let Some(runtime) = &self.runtime {
            let bg = runtime.core.services.bg.clone();
            let mut registry = {
                let mut guard = match bg.lock() {
                    Ok(registry) => registry,
                    Err(poison) => poison.into_inner(),
                };
                std::mem::take(&mut *guard)
            };
            let exits = registry.shutdown().await;
            // Record how each job ended, so a resumed session does not show
            // a job this shutdown stopped as unknown.
            if !exits.is_empty()
                && let Ok(mut session) = runtime.session.lock()
            {
                for exit in exits {
                    let mut payload = exit.as_object().cloned().unwrap_or_default();
                    payload.remove("kind");
                    let _ = session.append(crate::session::EntryKind::Custom(
                        crate::session::CustomData {
                            kind: crate::tools::bg::EXIT_ENTRY.into(),
                            payload,
                        },
                    ));
                }
            }
        }
        if let Some(runtime) = &self.runtime
            && let Ok(mut session) = runtime.session.lock()
        {
            let _ = session.fsync();
        }
    }
}
