//! Console setup and clipboard support.
//!
//! Windows Terminal and conhost need explicit UTF-8 code pages and virtual
//! terminal processing before crossterm can draw. Unix terminals are already
//! UTF-8 and require no setup. `/copy` writes OSC 52, which conhost ignores;
//! on Windows the Win32 clipboard is tried first.

/// Prepare the console once, before the TUI or any output.
pub fn init() {
    #[cfg(windows)]
    {
        win::init();
    }
}

/// Put `text` on the system clipboard. Returns false when the platform has no
/// direct clipboard (Unix, where OSC 52 is the transport) or the call failed.
pub fn set_clipboard(text: &str) -> bool {
    #[cfg(windows)]
    {
        return win::set_clipboard(text);
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        false
    }
}

#[cfg(windows)]
mod win {
    use std::ptr;

    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE,
        SetConsoleCP, SetConsoleMode, SetConsoleOutputCP,
    };
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
    };

    const CP_UTF8: u32 = 65001;
    const CF_UNICODETEXT: u32 = 13;

    pub(super) fn init() {
        unsafe {
            SetConsoleOutputCP(CP_UTF8);
            SetConsoleCP(CP_UTF8);

            let handle = GetStdHandle(STD_OUTPUT_HANDLE);
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                return;
            }
            let mut mode = 0u32;
            if GetConsoleMode(handle, &mut mode) != 0 {
                let _ = SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
        }
    }

    pub(super) fn set_clipboard(text: &str) -> bool {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = wide.len() * std::mem::size_of::<u16>();
        unsafe {
            if OpenClipboard(ptr::null_mut()) == 0 {
                return false;
            }
            let result = (|| {
                if EmptyClipboard() == 0 {
                    return false;
                }
                let memory = GlobalAlloc(GMEM_MOVEABLE, bytes);
                if memory.is_null() {
                    return false;
                }
                let target = GlobalLock(memory);
                if target.is_null() {
                    return false;
                }
                ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), target.cast::<u8>(), bytes);
                let _ = GlobalUnlock(memory);
                if SetClipboardData(CF_UNICODETEXT, memory).is_null() {
                    return false;
                }
                // The clipboard owns `memory` now; do not free it.
                true
            })();
            CloseClipboard();
            result
        }
    }
}
