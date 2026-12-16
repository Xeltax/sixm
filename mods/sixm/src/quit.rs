//! `quit` in the F9 console: closes the game as its window's own cross does.
//! The goodbye to the server is said on that way out (`ending`), so nothing
//! is to be done for it here.

/// Asks the game's windows to close. The game goes a moment later.
#[cfg(windows)]
pub(crate) fn quit() -> Result<String, String> {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GW_OWNER, GetWindow, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE,
    };
    unsafe extern "system" fn each(window: HWND, asked: LPARAM) -> i32 {
        let mut process = 0;
        // SAFETY: the window is the one the system names, and `asked` the
        // counter below, alive for the whole call.
        unsafe {
            GetWindowThreadProcessId(window, &mut process);
            let ours = process == std::process::id() && IsWindowVisible(window) != 0 && GetWindow(window, GW_OWNER).is_null();
            if ours && PostMessageW(window, WM_CLOSE, 0, 0) != 0 {
                *(asked as *mut u32) += 1;
            }
        }
        1
    }
    let mut asked = 0u32;
    // SAFETY: `each` only runs during this call.
    unsafe { EnumWindows(Some(each), &raw mut asked as LPARAM) };
    if asked == 0 { Err("the game's window wasn't found: close it yourself".into()) } else { Ok("closing the game".into()) }
}

#[cfg(not(windows))]
pub(crate) fn quit() -> Result<String, String> {
    Err("only in the game".into())
}
