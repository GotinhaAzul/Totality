//! Native Tern view onto the exact App the cell UI drives. No second agent,
//! policy, history database, or wire-to-command dispatcher.
use super::*;
use input::Input;
use serde_json::{Value, json};
mod ascii;
mod input;
#[cfg(test)]
mod tests;
mod view;
mod wire;

pub(super) use wire::connect;
pub(super) enum Exit {
    Done,
    Classic(Handoff),
}

/// Tern and crossterm share stdin. Transfer decoded user events in order;
/// TSP actions, acknowledgements and replies belong to the closing surface.
pub(super) struct Handoff {
    started: Instant,
    decoder: input::Decoder,
    guarded: bool,
}

impl Handoff {
    fn new(app: &App, wire: &mut wire::Wire) -> Self {
        Self {
            started: Instant::now(),
            decoder: std::mem::take(&mut wire.parser),
            guarded: app.overlay.pending_ask.is_some()
                || app.overlay.pending_mode_confirm.is_some()
                || app.guarded_talk_picker().is_some(),
        }
    }

    /// Return true while an incomplete paste, UTF-8 character or escape
    /// sequence still belongs to the old decoder. Poll briefly so external
    /// editors can still suspend the classic input thread.
    pub(super) fn forward(&mut self, tx: &UnboundedSender<Event>) -> Result<bool> {
        for input in self.decoder.ready.drain(..) {
            // Never replay typeahead into a decision the classic UI has not
            // shown yet. The user can answer after the handoff.
            if let Input::Key(event) = input
                && (!self.guarded
                    || matches!(&event, Event::Key(key)
                        if key.code == KeyCode::Esc || ctrl_char(key, 'c')))
            {
                // Escape/interrupt cannot grant a guarded action, so even a
                // decoder handoff must honor those buffered cancellation keys.
                tx.send(event)?;
            }
        }
        if self.decoder.has_partial() {
            wire::read(&mut self.decoder, 10)?;
            // Drain a ready continuation first. If the old host abandoned a
            // packet, don't keep sole ownership of stdin waiting for it.
            self.decoder
                .expire_handoff_fragment(self.started, Instant::now());
            return Ok(true);
        }
        Ok(false)
    }
}

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}
fn utf16_byte(s: &str, offset: usize) -> Option<usize> {
    let mut at = 0;
    for (i, ch) in s.char_indices() {
        if at == offset {
            return Some(i);
        }
        at += ch.len_utf16();
        if at > offset {
            return None;
        }
    }
    (at == offset).then_some(s.len())
}
fn point(s: &str, at: usize) -> Option<ratatui_textarea::CursorMove> {
    let before = s.get(..at)?;
    let row = before.matches('\n').count().try_into().ok()?;
    let col = before
        .rsplit('\n')
        .next()?
        .chars()
        .count()
        .try_into()
        .ok()?;
    Some(ratatui_textarea::CursorMove::Jump(row, col))
}
fn edit(input: &mut InputState, e: &Value) -> bool {
    let extract = |s: &str| e[s].as_u64().and_then(|n| usize::try_from(n).ok());
    let Some((from, to, len, cursor, raw)) = extract("from")
        .zip(extract("to"))
        .zip(extract("len"))
        .zip(extract("cursor"))
        .zip(e["text"].as_str())
        .map(|((((a, b), c), d), f)| (a, b, c, d, f))
    else {
        return false;
    };
    let old = input.text();
    if old.encode_utf16().count() != len || from > to {
        return false;
    }
    let Some((a, b)) = utf16_byte(&old, from).zip(utf16_byte(&old, to)) else {
        return false;
    };
    // Reject rather than adjusting an endpoint against control-stripped text.
    let repl = crate::sanitize::paste(raw);
    if repl.as_ref() != raw {
        return false;
    }
    let mut next = old.clone();
    next.replace_range(a..b, raw);
    let Some(cpos) = utf16_byte(&next, cursor).and_then(|p| point(&next, p)) else {
        return false;
    };
    if next != old {
        if input.overlaps_paste_marker(&old, a, b) {
            return false;
        }
        let Some((left, right)) = point(&old, a).zip(point(&old, b)) else {
            return false;
        };
        // The host range is authoritative, not a preexisting keyboard selection.
        input.textarea.cancel_selection();
        input.textarea.move_cursor(left);
        if a != b {
            input.textarea.start_selection();
            input.textarea.move_cursor(right);
        }
        if !raw.is_empty() {
            input.textarea.insert_str(raw);
        } else if a != b {
            input.textarea.delete_char();
        }
        input.textarea.cancel_selection();
        input.reset_completion();
    }
    input.textarea.move_cursor(cpos);
    true
}
async fn host(app: &mut App, e: &Value, shown: Option<u64>) {
    if e["sf"] != wire::SF {
        return;
    }
    let Some(id) = e["id"].as_str() else { return };
    let act = e["act"].as_str().unwrap_or("");
    if e["ev"] == "action" && id == "stop" && act == "stop" && app.turn.turn_active {
        app.cancel_turn();
        return;
    }
    if let Some(req) = &app.overlay.pending_ask {
        if req.reply.is_closed() || shown != Some(app.overlay.ask_generation) {
            return;
        }
        if e["ev"] == "action"
            && act == "answer"
            && let Some((choice, _)) = app
                .ask_choices()
                .into_iter()
                .find(|(c, _)| view::opt_id(app.overlay.ask_generation, *c) == id)
        {
            app.answer_choice(choice);
        }
        return;
    }
    if app.overlay.pending_mode_confirm.is_some() {
        // Turning a guard off still needs the existing, explicit keyboard confirmation.
        if e["ev"] == "action" && id == "keep-mode" && act == "cancel-mode" {
            app.handle_mode_confirm(&press(KeyCode::Esc)).await;
        }
        return;
    }
    if app.overlay.modal.is_some() {
        if e["ev"] != "action" {
            return;
        }
        if matches!(&app.overlay.modal, Some(ModalData::Settings(_))) {
            if act == "settings-action" {
                // Both compact and wide documents derive IDs from the exact row.
                if let Some(click) =
                    view::settings_action(app, id, 9).or_else(|| view::settings_action(app, id, 5))
                {
                    app.handle_settings_click(click).await;
                }
            }
            return;
        }
        if let Some(ModalData::Provider(v)) = &app.overlay.modal {
            use crate::ui::provider_setup::Action;
            let action = match act {
                "provider-back" if id == format!("provider.back.{}", v.generation) => {
                    Some(Action::Back)
                }
                "provider-accept"
                    if v.editing() && id == format!("provider.accept.{}", v.generation) =>
                {
                    Some(Action::Accept)
                }
                "provider-select" => id
                    .strip_prefix(&format!("provider.{}.", v.generation))
                    .and_then(|n| n.parse().ok())
                    .filter(|i| v.visible(9).contains(i))
                    .map(Action::Row),
                _ => None,
            };
            if let Some(action) = action {
                app.provider_action(action);
            }
            return;
        }
        if id == "picker-close" && act == "close" {
            // Esc clears a filter before it closes; the button always closes.
            if let Some(ModalData::Picker(view)) = &mut app.overlay.modal {
                view.filter.clear();
            }
            app.handle_key(press(KeyCode::Esc)).await;
            return;
        }
        if act == "choose"
            && let Some((_, rows)) = view::picker_rows(app)
            && let Some((i, ..)) = rows.iter().find(|(_, key, _, _)| key == id)
        {
            match &mut app.overlay.modal {
                Some(ModalData::Sessions(v)) => v.selected = *i,
                // A queued host click must never acquire a camera, desktop or mic.
                // Only a separate Enter confirms the highlighted vision source.
                Some(ModalData::Picker(v))
                    if matches!(v.command.as_str(), "talk-vision" | "talk-actions") =>
                {
                    if v.consent_visible() && v.selected != *i {
                        v.selected = *i;
                        v.revoke_consent();
                        app.repaint = true;
                    }
                    return;
                }
                Some(ModalData::Picker(v)) => v.selected = *i,
                _ => return,
            }
            app.handle_key(press(KeyCode::Enter)).await;
        }
        return;
    }
    if !view::simple(app) {
        return;
    }
    match (e["ev"].as_str(), id, act) {
        // A starter fills an empty draft; it never sends or replaces typing.
        (Some("activate"), view::STARTERS, _) if app.input.is_empty() => {
            if let Some((_, text)) = view::STARTER_PROMPTS
                .iter()
                .find(|(key, _)| e["item"].as_str() == Some(key))
            {
                app.input.set_text(text);
            }
        }
        (Some("edit"), view::EDITOR, _) => {
            edit(&mut app.input, e);
        }
        (Some("undo"), view::EDITOR, _) => {
            app.input.undo();
        }
        (Some("send"), view::EDITOR, _)
            if !app.turn.turn_active
                && app.jobs.switching.is_none()
                && app.header.logged_in
                && app.input.is_empty() =>
        {
            if let Some(text) = e["text"].as_str()
                && !text.trim().is_empty()
                && text.len() <= 1024 * 1024
            {
                let s = crate::sanitize::paste(text);
                app.input.set_text(&s);
                // Programmatic send is not an approval/command shortcut.
                if !s.trim_start().starts_with('/') {
                    app.handle_key(press(KeyCode::Enter)).await;
                }
            }
        }
        (Some("action"), "submit", "submit") if !app.input.is_empty() => {
            app.handle_key(press(KeyCode::Enter)).await
        }
        (Some("action"), "talk-actions", "talk-actions") if app.talk_compact() => {
            app.open_talk_actions()
        }
        (Some("action"), "talk-voice-setup", "talk-voice-setup")
            if app.talk_compact() && app.talk_setup_available() =>
        {
            app.apply_talk_action(crate::ui::widgets::TalkAction::SetupVoice)
        }
        (Some("action"), "talk-chat", "talk-chat") if app.talk.enabled => {
            app.leave_talk();
        }
        (Some("action"), "talk-vision", "talk-vision")
            if app.talk_compact() && app.talk_setup_available() =>
        {
            app.command_vision()
        }
        (Some("action"), "talk-mute", "talk-mute") if app.talk_compact() => app.silence_reply(),
        (Some("action"), "talk-setup", "talk-setup")
            if app.talk_compact() && app.talk_setup_available() =>
        {
            app.command_talk_setup();
        }
        (Some("action"), "settings-open", "settings-open") => app.run_command("/settings").await,
        (Some("action"), "model", "models") => app.run_command("/model").await,
        (Some("action"), "sessions", "sessions") => app.run_command("/sessions").await,
        (Some("action"), "history", "history") => app.open_history_search(),
        (Some("action"), "mode", "permissions") => app.run_command("/permissions").await,
        // The row names its candidate, so a click on a list that has moved on
        // completes nothing instead of whatever took its place.
        (Some("action"), row, "complete") => {
            if let Some(completion) = app.current_completion()
                && let Some(index) = completion
                    .candidates
                    .iter()
                    .position(|c| view::candidate_id(c) == row)
            {
                app.accept_candidate(&completion, index);
            }
        }
        (Some("action"), "retry", "retry") => {
            if let Some(prompt) = view::retry_prompt(app).map(str::to_owned) {
                app.input.set_text(&prompt);
            }
        }
        _ => {}
    }
}
/// An explicit Alt+T handoff may preserve the current media turn. A failed or
/// revoked host surface is not that gesture; stop live capture/playback before
/// restoring chat. An already submitted file retains its explicit send.
fn stop_talk_for_surface_loss(app: &mut App) {
    if app.talk.enabled {
        app.leave_talk();
        app.set_notice(
            "Tern surface unavailable · back to chat · microphone off",
            Role::Warning,
        );
    }
}

pub(super) async fn run(app: &mut App, mut wire: wire::Wire) -> Result<Exit> {
    let mut bg = app
        .jobs
        .bg_rx
        .take()
        .context("Tern background channel already in use")?;
    let mut watch = wire::Watch::new()?;
    let mut cache = view::Cache::default();
    // Only for what no new byte announces: a lone Esc, or a full batch.
    let mut input_tick = tokio::time::interval(Duration::from_millis(16));
    input_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut clock = tokio::time::interval(Duration::from_millis(100));
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Keep native media moving even while a permission modal temporarily
    // projects the full transcript, or the host is withholding frame credit.
    let mut media_ticker = tokio::time::interval(talk::MEDIA_POLL);
    media_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut signals = crate::platform::signal::Signals::new();
    let mut dirty = true;
    let mut shown = None;
    let mut mode_shown = None;
    let mut picker_shown = None;
    loop {
        if app.quit {
            break;
        }
        let extended = view::extended(app);
        let oversized = view::oversized_ask(app);
        let valid = wire.caps.valid();
        if !valid {
            stop_talk_for_surface_loss(app);
        } else if (extended || oversized) && app.talk.enabled {
            let reason = if oversized {
                "Full approval preview requires Classic"
            } else {
                "This panel requires Classic"
            };
            let notice = if app.talk_media.recording() {
                format!("{reason} · MIC ON · Ctrl+C cancels the turn")
            } else {
                format!("{reason} · conversation and draft retained")
            };
            app.set_notice(notice, Role::Warning);
        }
        if extended || oversized || !valid {
            app.revoke_talk_picker();
            app.jobs.bg_rx = Some(bg);
            return Ok(Exit::Classic(Handoff::new(app, &mut wire)));
        }
        cache.refresh_mic(app);
        if dirty && wire.available() {
            wire.render(view::document(app, &wire.caps, &mut cache))?;
            cache.mark_mic_rendered(wire.sequence());
            let next = app
                .overlay
                .pending_ask
                .as_ref()
                .map(|_| app.overlay.ask_generation);
            if shown.map(|(g, _)| g) != next {
                shown = next.map(|g| (g, wire.sequence()));
            }
            let pending_mode = app.overlay.pending_mode_confirm;
            if mode_shown.map(|(mode, _)| mode) != pending_mode {
                mode_shown = pending_mode.map(|mode| (mode, wire.sequence()));
            }
            let picker_epoch = app
                .guarded_talk_picker()
                .and_then(PickerModal::consent_epoch);
            if picker_shown.map(|(epoch, _)| epoch) != picker_epoch {
                picker_shown = picker_epoch.map(|epoch| (epoch, wire.sequence()));
            }
            dirty = false;
        }
        let mut rx = app.turn.agent_rx.take();
        let mut omni_rx = app.talk_media.output.take();
        let mut classic = false;
        let pending = wire.parser.has_partial() || !wire.parser.ready.is_empty();
        tokio::select! {
            woken=async{tokio::select!{
                _=watch.ready()=>true,
                _=input_tick.tick(),if pending=>false,
            }}=>{
                let read=wire.poll();
                if woken{watch.resume()}
                read?;
                for _ in 0..64{let Some(input)=wire.parser.ready.pop_front() else{break};
                    // A decision is interactive only after the host has displayed it.
                    let visible = shown.filter(|(_, frame)| wire.visible(*frame)).map(|(g, _)| g);
                    if let Some(view) = app.guarded_talk_picker() {
                        view.mark_consent_visible(picker_shown.is_some_and(|(epoch, frame)|
                            view.consent_epoch() == Some(epoch) && wire.visible(frame)));
                    }
                    match input{
                        Input::Host(e) if e["ev"]=="ack"=>wire.acknowledge(&e),
                        // A cosmetic parse warning is not an invalid document. A host
                        // still renders the semantic controls without the dropped rule.
                        Input::Host(e) if e["ev"]=="error" && e["sf"]==wire::SF && e["sheet"]=="totality" && e["op"].is_null() => {
                            tracing::debug!("Tern skipped an unsupported Totality style declaration");
                        }
                        Input::Host(e) if e["ev"]=="error" && (e["sf"]==wire::SF || e["sf"].is_null())=>{
                            stop_talk_for_surface_loss(app);
                            classic=true;break
                        },
                        Input::Host(e) if matches!(e["ev"].as_str(),Some("theme"|"resize"|"features"|"motion"))=>{
                            wire.caps.update(&e);
                            // A pre-resize hit target cannot initiate or commit
                            // microphone capture from a now-stale frame.
                            if matches!(e["ev"].as_str(), Some("resize" | "features")) {
                                cache.revoke_mic();
                                app.revoke_talk_picker();
                            }
                            if !wire.caps.valid() {
                                stop_talk_for_surface_loss(app);
                                classic=true;break
                            }
                            dirty=true
                        },
                        Input::Host(e) if e["act"] == "talk-mic" => {
                            cache.refresh_mic(app);
                            if cache.take_mic_click(&e, |frame| wire.visible(frame)) {
                                // The same explicit gesture and gates as the
                                // keyboard; never dispatch directly to a device.
                                app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::ALT)).await;
                            }
                            dirty=true;
                        }
                        Input::Host(e)=>{host(app,&e,visible).await;dirty=true;}
                        Input::Key(Event::Key(k)) if alt_char(&k,'t')=>{
                            app.revoke_talk_picker();
                            classic=true;break
                        }
                        Input::Key(Event::Key(k)) if ctrl_char(&k,'g') && view::simple(app)=>{
                            // The editor must open after the classic terminal guard
                            // and input reader exist, before any following typeahead.
                            wire.parser.ready.push_front(Input::Key(Event::Key(k)));
                            classic=true;break
                        }
                        Input::Key(e)=>{
                            if app.overlay.pending_ask.is_some() && visible != Some(app.overlay.ask_generation)
                                && !matches!(&e, Event::Key(k) if k.code == KeyCode::Esc || ctrl_char(k,'c')) {continue}
                            // A buffered y (including one following a picker click)
                            // cannot confirm a guard removal before its warning is visible.
                            if let Some(mode) = app.overlay.pending_mode_confirm
                                && !mode_shown.is_some_and(|(m, frame)| m == mode && wire.visible(frame))
                                && matches!(&e, Event::Key(k) if matches!(k.code, KeyCode::Char('y' | 'Y'))) {continue}
                            app.handle_event(e).await;dirty=true;
                        }
                        _=>{}
                    }
                    // A reopened warning for the same mode must earn its own ack.
                    if mode_shown.is_some_and(|(mode,_)| Some(mode) != app.overlay.pending_mode_confirm) {
                        mode_shown = None;
                    }
                    // Invalidate the acknowledged button even if a batch of
                    // typeahead opens and closes an overlay before next paint.
                    cache.refresh_mic(app);
                    if app.quit || view::extended(app){break}
                }
            }
            _ = media_ticker.tick(), if app.talk_media.needs_poll() => {
                if app.poll_talk_media() { dirty = true; }
            }
            maybe = async {
                match &mut omni_rx {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            }, if app.talk_media.can_read_output() => {
                let closed = maybe.is_none();
                app.handle_omni_output(maybe);
                if closed { omni_rx = None; }
                dirty = true;
            }
            ev=async{if let Some(r)=&mut rx{r.recv().await}else{std::future::pending().await}}=>{
                match ev{Some(e)=>app.handle_agent_event(e),None=>app.finish_turn(None)}
                for _ in 0..1024{if !app.turn.turn_active{break}let Some(r)=rx.as_mut() else{break};let Ok(e)=r.try_recv() else{break};app.handle_agent_event(e);}
                if !app.turn.turn_active{rx=None}dirty=true;
            }
            Some(e)=bg.recv()=>{app.handle_bg(e).await;dirty=true;}
            _=clock.tick()=>{if app.tick_timers(false){dirty=true;}}
            _=signals.recv()=>app.quit=true
        }
        if app.turn.agent_rx.is_none() {
            app.turn.agent_rx = rx
        }
        // A cancel, session switch or replacement turn may have invalidated
        // the taken receiver. Never resurrect it over a live replacement.
        if app.talk_media.output.is_none() && app.talk_media.is_output_open() {
            app.talk_media.output = omni_rx;
        }
        if classic {
            app.jobs.bg_rx = Some(bg);
            return Ok(Exit::Classic(Handoff::new(app, &mut wire)));
        }
    }
    Ok(Exit::Done)
}
