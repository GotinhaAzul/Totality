//! Operating-system behavior behind one interface.
//!
//! Linux and macOS keep their existing Unix implementation. Windows uses the
//! same contracts implemented with Win32 APIs, so the tools, session store,
//! sandbox, and TUI do not grow their own `cfg(windows)` branches.
//!
//! The one deliberate escape hatch is [`SHELL_REQUIRED`]: the shell-backed
//! tools keep POSIX `bash` semantics on Windows and need Git for Windows (or
//! MSYS2). Without it they fail with this code instead of silently changing
//! what a command means.

pub mod console;
pub(crate) mod fs;
pub(crate) mod process;
pub mod program;
pub(crate) mod shell;
pub(crate) mod signal;
// Exposed to integration tests as well as unit tests; it contains no
// production code paths.
pub mod testkit;

/// Error code returned when a tool needs a POSIX shell and none is installed.
pub const SHELL_REQUIRED: &str = "SHELL_REQUIRED";
