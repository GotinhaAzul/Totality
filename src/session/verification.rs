//! Read-only interpretation of verification facts recorded in JSONL.
//! Decisions about what counts as sufficient proof remain with consumers.

use super::{EntryKind, Session};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CheckOutcome {
    Passed,
    Failed,
    Unreadable,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum VerificationEvent<'a> {
    WorkspaceChange(Option<&'a str>),
    ChecksChanged,
    ProjectCheck(CheckOutcome),
}

impl<'a> VerificationEvent<'a> {
    pub(crate) fn from_entry(kind: &'a EntryKind) -> Option<Self> {
        let EntryKind::Custom(custom) = kind else {
            return None;
        };
        match custom.kind.as_str() {
            "fs-change" => Some(Self::WorkspaceChange(
                custom.payload.get("path").and_then(|value| value.as_str()),
            )),
            "verify-stale" => Some(Self::ChecksChanged),
            "verify-result" if Session::counts_as_project_verify(&custom.payload) => {
                Some(Self::ProjectCheck(
                    match custom
                        .payload
                        .get("passed")
                        .and_then(|value| value.as_bool())
                    {
                        Some(true) => CheckOutcome::Passed,
                        Some(false) => CheckOutcome::Failed,
                        None => CheckOutcome::Unreadable,
                    },
                ))
            }
            _ => None,
        }
    }

    /// A result usable on its own. A change or unreadable result cannot
    /// satisfy the current step's explicit proof requirement.
    pub(crate) fn outcome(self) -> Option<CheckOutcome> {
        match self {
            Self::ProjectCheck(outcome @ (CheckOutcome::Passed | CheckOutcome::Failed)) => {
                Some(outcome)
            }
            _ => None,
        }
    }
}

/// Shared branch projection. The last report can still be useful to explain
/// stale or failed proof even when no workflow condition can rely on it.
#[derive(Default)]
pub(crate) struct VerificationEvidence {
    latest_report: Option<CheckOutcome>,
    current_readable: Option<CheckOutcome>,
    checks_changed: bool,
}

impl VerificationEvidence {
    pub(crate) fn observe(&mut self, event: VerificationEvent<'_>) {
        match event {
            VerificationEvent::ProjectCheck(report) => {
                self.latest_report = Some(report);
                self.checks_changed = false;
                // Preserve the aggregate workflow condition's treatment of
                // legacy/incomplete records. Step proof uses outcome() instead.
                if let Some(outcome) = event.outcome() {
                    self.current_readable = Some(outcome);
                }
            }
            VerificationEvent::WorkspaceChange(_) => self.current_readable = None,
            VerificationEvent::ChecksChanged => {
                self.current_readable = None;
                self.checks_changed = true;
            }
        }
    }

    pub(crate) fn latest_report(&self) -> Option<CheckOutcome> {
        self.latest_report
    }

    pub(crate) fn current_readable(&self) -> Option<CheckOutcome> {
        self.current_readable
    }

    pub(crate) fn checks_changed(&self) -> bool {
        self.checks_changed
    }
}
