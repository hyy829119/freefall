//! Small safe wrappers over repeated Win32 GUI API calls so window and
//! feature modules stay readable and keep `unsafe` blocks concentrated in one
//! audited boundary.

use std::ffi::c_void;
use std::sync::atomic::{Ordering, compiler_fence};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    CreateSolidBrush, DeleteObject, HBRUSH, HDC, HGDIOBJ, InvalidateRect, SetBkColor, SetTextColor, UpdateWindow,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, SetFocus, UnregisterHotKey};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, DestroyWindow, GWL_EXSTYLE, GetClientRect, GetCursorPos, GetForegroundWindow, GetWindowLongPtrW,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, HICON, IsWindowVisible, KillTimer, LoadCursorW, PostMessageW,
    PostQuitMessage, SW_HIDE, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SetCursor, SetForegroundWindow, SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW,
    SetWindowPos, SetWindowTextW, ShowWindow, WINDOW_DISPLAY_AFFINITY, WS_EX_TRANSPARENT,
};
use windows::core::{PCWSTR, w};

use super::render::wide;

/// Maximum UTF-16 code units read from a single GUI edit control by [`window_text`].
const MAX_WINDOW_TEXT_UTF16: usize = 16_384;

/// Post a parameterless message to a window identified by its raw `HWND` value
/// (used by background worker threads to wake the UI message loop).
pub(crate) fn post_raw(raw_hwnd: isize, msg: u32) {
    // Guard against NULL: `PostMessageW(None, ...)` posts to the calling thread's
    // own queue instead of targeting a window.
    if raw_hwnd == 0 {
        return;
    }
    // SAFETY: `PostMessageW` validates the handle and fails harmlessly if closed.
    unsafe {
        let _ = PostMessageW(Some(HWND(raw_hwnd as *mut c_void)), msg, WPARAM(0), LPARAM(0));
    }
}

/// Post a parameterless message to an owned window handle.
pub(crate) fn post_msg(hwnd: HWND, msg: u32) {
    // SAFETY: `PostMessageW` copies values and handles stale HWNDs safely.
    unsafe {
        let _ = PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0));
    }
}

pub(crate) fn is_visible(hwnd: HWND) -> bool {
    // SAFETY: read-only visibility query on a window handle.
    unsafe { IsWindowVisible(hwnd).as_bool() }
}

pub(crate) fn hide_window(hwnd: HWND) {
    // SAFETY: hides an owned window without altering external state.
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

pub(crate) fn show_normal(hwnd: HWND) {
    // SAFETY: displays an owned window normally.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
    }
}

pub(crate) fn show_no_activate(hwnd: HWND) {
    // SAFETY: displays an owned overlay window without stealing keyboard focus.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
}

pub(crate) fn set_foreground(hwnd: HWND) {
    // SAFETY: brings an owned window forward; fails harmlessly if disallowed.
    unsafe {
        let _ = SetForegroundWindow(hwnd);
    }
}

pub(crate) fn foreground_window() -> HWND {
    // SAFETY: read-only query of the current foreground window.
    unsafe { GetForegroundWindow() }
}

pub(crate) fn set_focus(hwnd: HWND) {
    // SAFETY: moves keyboard focus to an owned control/window.
    unsafe {
        let _ = SetFocus(Some(hwnd));
    }
}

pub(crate) fn destroy_window(hwnd: HWND) {
    // SAFETY: destroys an owned window handle.
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

pub(crate) fn invalidate(hwnd: HWND, erase: bool) {
    // SAFETY: marks the client area of an owned window dirty for repaint.
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, erase);
    }
}

pub(crate) fn update_window(hwnd: HWND) {
    // SAFETY: triggers synchronous WM_PAINT on an owned window if dirty.
    unsafe {
        let _ = UpdateWindow(hwnd);
    }
}

pub(crate) fn cursor_pos() -> POINT {
    let mut pt = POINT::default();
    // SAFETY: valid out pointer for a read-only pointer-position query.
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    pt
}

pub(crate) fn key_down(vk: i32) -> bool {
    // SAFETY: read-only virtual-key state query.
    unsafe { GetAsyncKeyState(vk) < 0 }
}

pub(crate) fn set_cursor_id(id: PCWSTR) {
    // SAFETY: loads a standard system cursor resource and assigns it to the cursor.
    unsafe {
        if let Ok(c) = LoadCursorW(None, id) {
            SetCursor(Some(c));
        }
    }
}

pub(crate) fn window_rect(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    // SAFETY: valid out pointer for a read-only window bounds query.
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
    }
    r
}

pub(crate) fn client_rect(hwnd: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    // SAFETY: valid out pointer for a read-only client-area query.
    unsafe { GetClientRect(hwnd, &mut r).ok()? };
    Some(r)
}

pub(crate) fn window_text_len(hwnd: HWND) -> i32 {
    // SAFETY: read-only length query on an owned control handle.
    unsafe { GetWindowTextLengthW(hwnd) }
}

pub(crate) fn window_text(hwnd: HWND) -> String {
    let len = (window_text_len(hwnd).max(0) as usize).min(MAX_WINDOW_TEXT_UTF16);
    let mut buf = vec![0u16; len + 1];
    // SAFETY: `buf` has space for `len + 1` UTF-16 units including NUL.
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
    let out = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
    // Scrub the temporary UTF-16 buffer before dropping so API keys typed into
    // Settings/Onboarding edit controls never linger in freed heap memory.
    // SAFETY: valid mutable slice of initialized `u16` values.
    unsafe {
        for slot in &mut buf {
            std::ptr::write_volatile(slot, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
    out
}

pub(crate) fn set_window_text(hwnd: HWND, text: &str) {
    if text.is_empty() {
        // SAFETY: constant NUL-terminated empty UTF-16 string.
        unsafe {
            let _ = SetWindowTextW(hwnd, w!(""));
        }
    } else {
        let w = wide(text);
        // SAFETY: `w` is NUL-terminated UTF-16 alive for the duration of the call.
        unsafe {
            let _ = SetWindowTextW(hwnd, PCWSTR(w.as_ptr()));
        }
    }
}

pub(crate) fn set_timer(hwnd: HWND, id: usize, ms: u32) {
    // SAFETY: updates or creates a UI timer on an owned window.
    unsafe {
        let _ = SetTimer(Some(hwnd), id, ms, None);
    }
}

pub(crate) fn kill_timer(hwnd: HWND, id: usize) {
    // SAFETY: stops a UI timer on an owned window.
    unsafe {
        let _ = KillTimer(Some(hwnd), id);
    }
}

pub(crate) fn post_quit(code: i32) {
    // SAFETY: posts WM_QUIT to the current thread's message queue.
    unsafe { PostQuitMessage(code) };
}

pub(crate) fn set_display_affinity(hwnd: HWND, affinity: WINDOW_DISPLAY_AFFINITY) {
    // SAFETY: configures screen-capture exclusion on an owned window.
    unsafe {
        let _ = SetWindowDisplayAffinity(hwnd, affinity);
    }
}

pub(crate) fn set_click_through(hwnd: HWND, click_through: bool) {
    // SAFETY: toggles WS_EX_TRANSPARENT on an owned layered window.
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let bit = WS_EX_TRANSPARENT.0 as isize;
        let next = if click_through { ex | bit } else { ex & !bit };
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
    }
}

pub(crate) fn set_dwm_dark_mode(hwnd: HWND, dark: bool) {
    let val: i32 = dark as i32;
    // SAFETY: 4-byte BOOL attribute for an owned window's title bar / frame.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &val as *const i32 as *const c_void,
            size_of::<i32>() as u32,
        );
    }
}

pub(crate) fn set_dwm_round_corners(hwnd: HWND) {
    let pref = DWMWCP_ROUND;
    // SAFETY: 4-byte DWM corner preference for an owned window.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &pref as *const _ as *const c_void,
            size_of_val(&pref) as u32,
        );
    }
}

pub(crate) fn set_dwm_chrome_colors(hwnd: HWND, border: u32, caption: Option<u32>, text: Option<u32>) {
    // SAFETY: 4-byte COLORREF attributes for an owned window's DWM chrome.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &border as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        );
        if let Some(c) = caption {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_COLOR,
                &c as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            );
        }
        if let Some(t) = text {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TEXT_COLOR,
                &t as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            );
        }
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

pub(crate) fn create_solid_brush(colorref: u32) -> HBRUSH {
    // SAFETY: creates a GDI brush owned by the caller (freed with `delete_gdi_object`).
    unsafe { CreateSolidBrush(COLORREF(colorref)) }
}

pub(crate) fn delete_gdi_object(obj: HGDIOBJ) {
    // SAFETY: frees an owned GDI object that is no longer selected into any DC.
    unsafe {
        let _ = DeleteObject(obj);
    }
}

pub(crate) fn destroy_icon(icon: HICON) {
    // SAFETY: destroys an owned icon handle.
    unsafe {
        let _ = DestroyIcon(icon);
    }
}

pub(crate) fn set_dc_colors(hdc: HDC, fg: u32, bg: u32) {
    // SAFETY: sets text and background colors on a valid paint/control DC.
    unsafe {
        SetTextColor(hdc, COLORREF(fg));
        SetBkColor(hdc, COLORREF(bg));
    }
}

pub(crate) fn unregister_hotkey(hwnd: HWND, id: i32) {
    // SAFETY: unregisters a hotkey previously registered for our owned window.
    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), id);
    }
}

/// Overwrite a secret `String`'s UTF-8 buffer with zeroes using volatile writes
/// before clearing it so the optimizer cannot elide the wipe.
pub(crate) fn zero_string(s: &mut String) {
    // SAFETY: zero bytes are valid UTF-8 and we immediately `clear()` the string.
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
    s.clear();
}
