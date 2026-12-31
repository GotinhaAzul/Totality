//! The welcome eclipse, reduced to three cells at the boundary of the draft.
//! Its label describes the *input's route*, never the progress of the model.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ComposerContact {
    Message,
    Command,
    OpenModels,
    OpenSettings,
    Steering,
    BlockedTurn,
    BlockedSwitch,
    BlockedMedia,
    RevealCommand,
    Blank,
    Switching,
    Realtime,
    NoModel,
}

impl ComposerContact {
    /// Match submit_prompt's whitespace/slash rule without joining the draft.
    /// Only promise a specific intermediate screen for an unambiguous command.
    pub(crate) fn classify(
        lines: &[String],
        active: bool,
        realtime: bool,
        switching: bool,
        logged_in: bool,
        selected: bool,
    ) -> Self {
        let first = lines.iter().map(|s| s.trim_start()).find(|s| !s.is_empty());
        if first.is_some_and(|s| s.starts_with('/')) {
            if !active
                && !selected
                && let [line] = lines
            {
                match line.trim() {
                    "/model" if !switching => return Self::OpenModels,
                    "/settings" => return Self::OpenSettings,
                    _ => {}
                }
            }
            Self::Command
        } else if realtime {
            Self::Realtime
        } else if switching {
            Self::Switching
        } else if !logged_in {
            Self::NoModel
        } else if first.is_none() && lines.iter().any(|line| !line.is_empty()) {
            Self::Blank
        } else if active {
            Self::Steering
        } else {
            Self::Message
        }
    }
    pub(crate) fn mark(self) -> &'static str {
        match self {
            Self::Message => "(o)",
            Self::Command | Self::OpenModels | Self::OpenSettings | Self::RevealCommand => "(/)",
            Self::Steering => "(+)",
            _ => "(-)",
        }
    }
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Message => "MESSAGE",
            Self::Command | Self::OpenModels | Self::OpenSettings => "COMMAND",
            Self::Steering => "THIS TURN",
            Self::BlockedTurn | Self::BlockedSwitch | Self::BlockedMedia => "COMMAND",
            Self::RevealCommand => "REVIEW",
            Self::NoModel => "NO MODEL",
            Self::Blank | Self::Switching | Self::Realtime => "DRAFT",
        }
    }
    pub(crate) fn hint(self, compact: bool) -> &'static str {
        let (full, short) = match self {
            Self::Message => ("Enter sends to model", "Enter sends"),
            Self::Blank => ("Type a message to send", "Add text"),
            Self::Command => ("Enter submits command", "Enter submits"),
            Self::OpenModels => ("Enter opens model list", "Open model list"),
            Self::OpenSettings => ("Enter opens settings", "Open settings"),
            Self::Steering => ("Enter queues for next step", "Enter queues"),
            Self::BlockedTurn => (
                "Command waits for the turn · press Enter afterwards",
                "Turn active",
            ),
            Self::RevealCommand => (
                "Enter reveals pasted command · no action yet",
                "Enter reveals paste",
            ),
            Self::BlockedMedia => ("Finish audio first · command stays here", "Audio active"),
            Self::BlockedSwitch => ("Switch in progress · command stays here", "Switching"),
            Self::Switching => ("Change pending · draft stays here", "Switching"),
            Self::Realtime => ("Realtime active · draft stays here", "Realtime active"),
            Self::NoModel => ("Use /login for connection details", "/login"),
        };
        if compact { short } else { full }
    }
    fn tone(self) -> Role {
        match self {
            Self::Steering => Role::Sun,
            Self::Blank
            | Self::Switching
            | Self::Realtime
            | Self::NoModel
            | Self::BlockedTurn
            | Self::BlockedSwitch
            | Self::BlockedMedia => Role::Warning,
            _ => Role::Moon,
        }
    }
    #[cfg(unix)]
    pub(crate) fn surface_role(self) -> &'static str {
        match self.tone() {
            Role::Sun => "tot.contact-steer",
            Role::Warning => "tot.contact-held",
            _ => "tot.contact",
        }
    }
    #[cfg(unix)]
    pub(crate) fn button(self) -> &'static str {
        match self {
            Self::Message => "Send",
            Self::Command => "Submit",
            Self::OpenModels | Self::OpenSettings => "Open",
            Self::Steering => "Queue",
            Self::RevealCommand => "Review",
            Self::Blank
            | Self::Switching
            | Self::Realtime
            | Self::NoModel
            | Self::BlockedTurn
            | Self::BlockedSwitch
            | Self::BlockedMedia => "Draft",
        }
    }
    #[cfg(unix)]
    pub(crate) fn held(self) -> bool {
        matches!(
            self,
            Self::Blank
                | Self::Switching
                | Self::Realtime
                | Self::NoModel
                | Self::BlockedTurn
                | Self::BlockedSwitch
                | Self::BlockedMedia
        )
    }
}

/// History takes precedence on narrow panes. Neither cue covers transcript text.
pub(super) fn rail(
    contact: Option<ComposerContact>,
    history: Option<(usize, bool)>,
    has_draft: bool,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let mut spans = Vec::new();
    let mut used = 0;
    let right = history.and_then(|(below, new)| {
        let key = if has_draft { "Ctrl+End" } else { "End" };
        let flag = if new { "new · " } else { "" };
        let short = if new { "new " } else { "" };
        [
            format!(" ↓ {flag}{below} below · {key} "),
            format!(" ↓ {short}{below} {key} "),
            format!(" ↓ {key} "),
            " ↓ ".into(),
        ]
        .into_iter()
        .find(|s| s.width() <= width)
    });
    let left = width - right.as_deref().map_or(0, UnicodeWidthStr::width);
    if let Some(c) = contact {
        let w = 3 + c.mark().width() + c.label().width();
        if w <= left {
            spans.push(Span::styled(
                format!(" {} ", c.mark()),
                theme.bold(c.tone()),
            ));
            spans.push(Span::styled(
                format!("{} ", c.label()),
                theme.bold(Role::Fg),
            ));
            used = w;
            if let Some(hint) = [c.hint(false), c.hint(true)]
                .into_iter()
                .find(|h| used + 3 + h.width() <= left)
            {
                used += 3 + hint.width();
                spans.push(Span::styled(format!("· {hint} "), theme.style(Role::Muted)));
            }
        }
    }
    spans.push(Span::styled(
        "─".repeat(left - used),
        theme.style(Role::Border),
    ));
    if let Some(s) = right {
        spans.push(Span::styled(
            s,
            theme.bold(if history.is_some_and(|(_, new)| new) {
                Role::Warning
            } else {
                Role::Accent
            }),
        ));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn leading_slash_and_highlighted_completions_never_promise_a_message_or_the_wrong_screen() {
        use ComposerContact::*;
        for active in [true, false] {
            for switching in [true, false] {
                for logged in [true, false] {
                    assert_eq!(
                        ComposerContact::classify(
                            &[" ".into(), " /model".into()],
                            active,
                            active,
                            switching,
                            logged,
                            false
                        ),
                        Command
                    );
                }
            }
        }
        let model = ["/model".into()];
        assert_eq!(
            ComposerContact::classify(&model, false, false, false, true, false),
            OpenModels
        );
        assert_eq!(
            ComposerContact::classify(&model, false, false, false, true, true),
            Command
        );
        assert_eq!(
            ComposerContact::classify(&model, true, false, false, true, false),
            Command
        );
        assert_eq!(
            ComposerContact::classify(&model, false, false, true, true, false),
            Command
        );
        let prose = ["question".into(), "/help".into()];
        assert_eq!(
            ComposerContact::classify(&prose, true, true, true, true, false),
            Realtime
        );
        assert_eq!(
            ComposerContact::classify(&prose, true, false, true, true, false),
            Switching
        );
        assert_eq!(
            ComposerContact::classify(&prose, false, false, false, false, false),
            NoModel
        );
        assert_eq!(
            ComposerContact::classify(&prose, true, false, false, true, false),
            Steering
        );
        assert_eq!(
            ComposerContact::classify(&prose, false, false, false, true, false),
            Message
        );
    }
    #[test]
    fn history_fits_all_widths_and_names_the_key_that_preserves_a_draft() {
        let theme = Theme::bundled("default");
        assert!(
            rail(Some(ComposerContact::Steering), None, true, 32, &theme)
                .to_string()
                .contains("Enter queues")
        );
        for w in 0..=180 {
            for draft in [false, true] {
                let line = rail(
                    Some(ComposerContact::Message),
                    Some((127, true)),
                    draft,
                    w,
                    &theme,
                );
                assert_eq!(line.width(), w);
                let s = line.to_string();
                if w >= 25 {
                    assert!(s.contains("127") && s.contains("new"));
                    assert_eq!(s.contains("Ctrl+End"), draft);
                }
            }
        }
    }
}
