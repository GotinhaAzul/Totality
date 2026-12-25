//! Shutdown signals for the TUI and `tot serve`.
//!
//! Unix listens for SIGINT and SIGTERM. Windows delivers console control
//! events: Ctrl+C, Ctrl+Break, and console close. Ctrl+C in raw mode arrives
//! as a key event instead (crossterm handles cancel/quit); these streams cover
//! the non-TUI paths and a console close.

/// Configured shutdown listeners. Construction is cheap; `recv` waits for the
/// first event and returns.
pub struct Signals {
    #[cfg(unix)]
    interrupt: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    terminate: Option<tokio::signal::unix::Signal>,
    #[cfg(windows)]
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
    #[cfg(windows)]
    ctrl_break: Option<tokio::signal::windows::CtrlBreak>,
    #[cfg(windows)]
    ctrl_close: Option<tokio::signal::windows::CtrlClose>,
}

impl Default for Signals {
    fn default() -> Self {
        Self::new()
    }
}

impl Signals {
    pub fn new() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Self {
                interrupt: signal(SignalKind::interrupt()).ok(),
                terminate: signal(SignalKind::terminate()).ok(),
            }
        }
        #[cfg(windows)]
        {
            Self {
                ctrl_c: tokio::signal::windows::ctrl_c().ok(),
                ctrl_break: tokio::signal::windows::ctrl_break().ok(),
                ctrl_close: tokio::signal::windows::ctrl_close().ok(),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            Self {}
        }
    }

    /// Wait for one shutdown event.
    pub async fn recv(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = async {
                    match self.interrupt.as_mut() {
                        Some(signal) => { signal.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = async {
                    match self.terminate.as_mut() {
                        Some(signal) => { signal.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
        }
        #[cfg(windows)]
        {
            tokio::select! {
                _ = async {
                    match self.ctrl_c.as_mut() {
                        Some(signal) => { signal.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = async {
                    match self.ctrl_break.as_mut() {
                        Some(signal) => { signal.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
                _ = async {
                    match self.ctrl_close.as_mut() {
                        Some(signal) => { signal.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            std::future::pending::<()>().await
        }
    }
}

/// Ignore Ctrl+C while an external editor owns the console.
#[cfg(unix)]
pub fn ignore_interrupt() -> Option<nix::sys::signal::SigAction> {
    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
    let action = SigAction::new(SigHandler::SigIgn, SaFlags::empty(), SigSet::empty());
    // SAFETY: sigaction only stores the action; the mask and flags are valid.
    unsafe { sigaction(Signal::SIGINT, &action).ok() }
}

#[cfg(unix)]
pub fn restore_interrupt(previous: &nix::sys::signal::SigAction) {
    use nix::sys::signal::{Signal, sigaction};
    // SAFETY: `previous` came from sigaction on this process.
    unsafe {
        let _ = sigaction(Signal::SIGINT, previous);
    }
}

/// The one handler both functions below name: Windows removes a handler by
/// its address, so registering and removing must use the same function.
#[cfg(windows)]
unsafe extern "system" fn swallow_ctrl_c(ctrl_type: u32) -> i32 {
    const CTRL_C_EVENT: u32 = 0;
    i32::from(ctrl_type == CTRL_C_EVENT)
}

/// Windows console control handler that swallows Ctrl+C. The editor child
/// inherits the console and handles its own Ctrl+C; the parent ignores it
/// while the editor runs.
#[cfg(windows)]
pub fn ignore_interrupt() -> Option<()> {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    let ok = unsafe { SetConsoleCtrlHandler(Some(swallow_ctrl_c), 1) };
    (ok != 0).then_some(())
}

#[cfg(windows)]
pub fn restore_interrupt(_previous: &()) {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe {
        SetConsoleCtrlHandler(Some(swallow_ctrl_c), 0);
    }
}

#[cfg(not(any(unix, windows)))]
pub fn ignore_interrupt() -> Option<()> {
    None
}

#[cfg(not(any(unix, windows)))]
pub fn restore_interrupt(_previous: &()) {}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ctrl_c_is_registered_during_construction() {
        let signals = Signals::new();
        assert!(
            signals.ctrl_c.is_some(),
            "Ctrl+C listener was not registered"
        );
    }
}
