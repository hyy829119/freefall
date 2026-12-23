//! Process identity (OpenProcess plus GetProcessTimes) and the top-level
//! window list (EnumWindows, visible, not cloaked). The decisions are in
//! [`crate::winlist`]; this only reads the raw values.

use std::ffi::c_void;

use freefall_client_core::privacy::{ProcessProbe, TargetBinding, WindowInfo};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM, RECT, WAIT_TIMEOUT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GA_ROOT, GWL_EXSTYLE, GetAncestor, GetClassNameW, GetParent,
    GetWindowDisplayAffinity, GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};
use windows::core::{BOOL, PWSTR};

use crate::winlist::{self, ChildWindow, RawWindow};

struct Process(HANDLE);

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: the handle came from OpenProcess and is closed once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn open(pid: u32) -> Option<Process> {
    if pid == 0 {
        return None;
    }
    // SAFETY: query access plus SYNCHRONIZE (to tell a live process from an
    // exited one); the handle is owned by Process.
    unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, pid) }
        .ok()
        .map(Process)
}

/// Open a process with `PROCESS_QUERY_LIMITED_INFORMATION` only (no
/// `PROCESS_SYNCHRONIZE`), which succeeds across elevation boundaries so a
/// standard-user (`asInvoker`) Freefall can still identify elevated password
/// managers (`CredentialUIBroker.exe`, elevated KeePass/1Password) and read
/// process image paths.
fn open_query_only(pid: u32) -> Option<Process> {
    if pid == 0 {
        return None;
    }
    // SAFETY: read-only limited query access; the handle is owned by Process.
    unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
        .ok()
        .map(Process)
}

/// The creation time of a running process (FILETIME ticks), None when the
/// pid is gone, has exited, or cannot be opened.
pub fn start_time(pid: u32) -> Option<u64> {
    let p = open(pid)?;
    // A process object outlives its process while anyone holds a handle.
    // Signalled means exited. (GetProcessTimes' exit time is undefined while
    // the process runs, so it cannot answer this.)
    // SAFETY: a zero timeout wait on a handle we own.
    if unsafe { WaitForSingleObject(p.0, 0) } != WAIT_TIMEOUT {
        return None;
    }
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: four valid out pointers for the duration of the call.
    unsafe { GetProcessTimes(p.0, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
    let t = winlist::filetime(created.dwLowDateTime, created.dwHighDateTime);
    (t != 0).then_some(t)
}

/// [`start_time`] remembered per pid for one read (a tree has thousands of
/// nodes from a handful of processes).
pub fn memo_start_time() -> impl Fn(u32) -> Option<u64> {
    winlist::memo_by_pid(start_time)
}

/// Full image path of a process (for `--private NAME` and password-manager masking).
pub fn image_path(pid: u32) -> Option<String> {
    let p = open_query_only(pid)?;
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: buf holds len u16s; len is updated to the written length.
    unsafe { QueryFullProcessImageNameW(p.0, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }.ok()?;
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

/// Whether a process runs elevated (as administrator); None when its token
/// cannot be read. Windows keeps a non-elevated process from reading an
/// elevated app's UI Automation tree or sending it input (#893).
pub fn elevated(pid: u32) -> Option<bool> {
    let p = open_query_only(pid)?;
    let mut token = HANDLE::default();
    // SAFETY: a process handle we own; the token handle is closed below.
    unsafe { OpenProcessToken(p.0, TOKEN_QUERY, &mut token) }.ok()?;
    let token = Process(token);
    let mut e = TOKEN_ELEVATION::default();
    let mut len = 0u32;
    // SAFETY: a TOKEN_ELEVATION-sized out buffer for TokenElevation.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some(&mut e as *mut TOKEN_ELEVATION as *mut c_void),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    }
    .ok()?;
    Some(e.TokenIsElevated != 0)
}

pub fn hwnd(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

pub fn pid_of(h: HWND) -> u32 {
    let mut pid = 0u32;
    // SAFETY: valid out pointer; an invalid hwnd yields pid 0.
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

unsafe extern "system" fn collect(h: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is the &mut Vec<HWND> passed to EnumWindows or
    // EnumChildWindows below, alive for the call.
    let out = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    out.push(h);
    BOOL(1)
}

/// Every top-level window, topmost first.
pub fn raw_windows() -> Vec<RawWindow> {
    let mut hwnds: Vec<HWND> = Vec::new();
    // SAFETY: the callback only pushes into `hwnds`, which outlives the call.
    if unsafe { EnumWindows(Some(collect), LPARAM(&mut hwnds as *mut Vec<HWND> as isize)) }.is_err() {
        return Vec::new();
    }
    hwnds.into_iter().map(raw_window).collect()
}

pub fn class_name(h: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: buf is a valid out buffer; a stale handle yields 0 characters.
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// A Store app frame's child windows as (class, pid, hwnd); empty for any
/// other window (only the frame is ever re-attributed, see winlist::owner).
fn hosted(h: HWND, class: &str) -> Vec<(String, u32, isize)> {
    if class != winlist::FRAME_HOST_CLASS {
        return Vec::new();
    }
    let mut children: Vec<HWND> = Vec::new();
    // SAFETY: the callback only pushes into `children`, which outlives the call.
    let _ = unsafe { EnumChildWindows(Some(h), Some(collect), LPARAM(&mut children as *mut Vec<HWND> as isize)) };
    children
        .into_iter()
        .map(|c| (class_name(c), pid_of(c), c.0 as isize))
        .collect()
}

/// A window's child windows as pure [`ChildWindow`] records (for background
/// typing target resolution, #1966).
pub fn child_windows(h: HWND) -> Vec<ChildWindow> {
    let mut children: Vec<HWND> = Vec::new();
    // SAFETY: the callback only pushes into `children`, which outlives the call.
    let _ = unsafe { EnumChildWindows(Some(h), Some(collect), LPARAM(&mut children as *mut Vec<HWND> as isize)) };
    children
        .into_iter()
        .map(|c| {
            let mut r = RECT::default();
            // SAFETY: read-only queries on a child HWND; stale handles fail harmlessly.
            let (parent, visible, enabled) = unsafe {
                let _ = GetWindowRect(c, &mut r);
                (
                    GetParent(c).map(|p| p.0 as isize).unwrap_or(0),
                    IsWindowVisible(c).as_bool(),
                    IsWindowEnabled(c).as_bool(),
                )
            };
            let w = i64::from(r.right.saturating_sub(r.left).max(0));
            let h_px = i64::from(r.bottom.saturating_sub(r.top).max(0));
            ChildWindow {
                hwnd: c.0 as isize,
                parent,
                pid: pid_of(c),
                class: class_name(c),
                visible,
                enabled,
                area: w.saturating_mul(h_px),
            }
        })
        .collect()
}

fn raw_owner_window(h: HWND, pid: u32) -> RawWindow {
    let class = class_name(h);
    RawWindow {
        hwnd: h.0 as isize,
        pid,
        hosted: hosted(h, &class),
        frame_host: frame_host(pid, &class),
        class,
        ..Default::default()
    }
}

/// The app process a top-level window belongs to, and the window UI
/// Automation starts from (a Store app's CoreWindow, else the window).
pub fn owner_of(h: HWND) -> (u32, isize) {
    winlist::owner(&raw_owner_window(h, pid_of(h)))
}

/// The owning app process of any window (top-level or child): resolves a
/// Store app's `ApplicationFrameWindow` and its frame-host children to the
/// hosted `CoreWindow`'s process; any other window keeps its own pid (#413).
pub fn window_owner_pid(h: HWND) -> u32 {
    if h.0.is_null() {
        return 0;
    }
    let pid = pid_of(h);
    if pid == 0 {
        return 0;
    }
    // SAFETY: plain read on a window handle; returns null if stale or desktop.
    let root = unsafe { GetAncestor(h, GA_ROOT) };
    let root = if root.0.is_null() { h } else { root };
    let root_pid = if root == h { pid } else { pid_of(root) };
    if root_pid != pid {
        return pid;
    }
    winlist::window_owner_pid(pid, &raw_owner_window(root, root_pid))
}

/// The window's process is ApplicationFrameHost.exe; only asked for windows
/// of the Store frame class (an image path read per frame, not per window).
fn frame_host(pid: u32, class: &str) -> bool {
    class == winlist::FRAME_HOST_CLASS && image_path(pid).is_some_and(|p| winlist::is_frame_host_image(&p))
}

fn raw_window(h: HWND) -> RawWindow {
    // SAFETY: read-only queries on a window handle; a stale handle fails harmlessly.
    unsafe {
        let visible = IsWindowVisible(h).as_bool();
        let class = class_name(h);
        let pid = pid_of(h);
        if !visible {
            return RawWindow {
                hwnd: h.0 as isize,
                pid,
                class,
                visible: false,
                ..Default::default()
            };
        }
        let mut cloaked = 0u32;
        let cloaked =
            DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4).is_ok() && cloaked != 0;
        let mut r = RECT::default();
        if DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        )
        .is_err()
        {
            let _ = GetWindowRect(h, &mut r);
        }
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        RawWindow {
            hwnd: h.0 as isize,
            pid,
            hosted: hosted(h, &class),
            frame_host: frame_host(pid, &class),
            class,
            visible,
            cloaked,
            iconic: IsIconic(h).as_bool(),
            tool: ex & WS_EX_TOOLWINDOW.0 != 0 && ex & WS_EX_APPWINDOW.0 == 0,
            bounds: [r.left, r.top, r.right, r.bottom],
            see_through: ex & (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) != 0,
            excluded_from_capture: {
                let mut affinity = 0u32;
                // Unreadable affinity counts as excluded: never assume it hides a vault.
                GetWindowDisplayAffinity(h, &mut affinity).is_err() || affinity != 0
            },
        }
    }
}

fn window_text(h: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: fills local UTF-16 buffer; returns character count without NUL.
    let n = unsafe { GetWindowTextW(h, &mut buf) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..(n as usize).min(buf.len())])
}

/// Visible top-level windows with their app instance, topmost first.
pub fn windows() -> Vec<(isize, WindowInfo)> {
    // One read: remember each pid's start time instead of opening the same
    // process again for every window it owns.
    let start_times = memo_start_time();
    winlist::window_infos(&raw_windows(), &start_times)
}

/// Exposed screen rectangles (`[x, y, w, h]`) of on-screen password manager
/// windows to black out before encoding captured full-screen frames.
pub fn password_manager_windows() -> Vec<[f64; 4]> {
    let cache = std::cell::RefCell::new(std::collections::HashMap::<u32, Option<String>>::new());
    let exe = |pid: u32| cache.borrow_mut().entry(pid).or_insert_with(|| image_path(pid)).clone();
    let title = |raw_hwnd: isize| window_text(hwnd(raw_hwnd));
    winlist::password_manager_rects(&raw_windows(), &exe, &title)
}

/// Password manager screen rectangles for Private mode (direct per-window
/// capture of `target_pid`).
pub fn password_manager_windows_for_pid(target_pid: u32) -> Vec<[f64; 4]> {
    let cache = std::cell::RefCell::new(std::collections::HashMap::<u32, Option<String>>::new());
    let exe = |pid: u32| cache.borrow_mut().entry(pid).or_insert_with(|| image_path(pid)).clone();
    let title = |raw_hwnd: isize| window_text(hwnd(raw_hwnd));
    winlist::password_manager_rects_for_pid(&raw_windows(), target_pid, &exe, &title)
}

/// The real process probe for the frame guard.
pub struct WinProbe;

impl ProcessProbe for WinProbe {
    fn start_time(&self, pid: u32) -> Option<u64> {
        start_time(pid)
    }
    /// The app of the foreground window (a Store app, not its frame host).
    fn frontmost(&self) -> Option<TargetBinding> {
        // SAFETY: no preconditions; a null handle when no window is in front.
        let h = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
        if h.is_invalid() {
            return None;
        }
        let (pid, _) = owner_of(h);
        start_time(pid).map(|start_time| TargetBinding { pid, start_time })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_live_process_has_a_stable_start_time_and_an_exited_one_has_none() {
        let me = std::process::id();
        let t = start_time(me).expect("own start time");
        assert_eq!(start_time(me), Some(t), "the same instance answers the same time");
        assert!(image_path(me).unwrap().to_ascii_lowercase().ends_with(".exe"));
        assert!(elevated(me).is_some(), "a process can read its own token");

        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        // `child` still holds its handle, so the pid cannot be reused yet:
        // the exited process must answer None anyway. (From public #75.)
        assert_eq!(start_time(pid), None);
        assert_eq!(start_time(0), None);
    }

    #[test]
    fn an_ordinary_window_is_its_own_owner() {
        assert_eq!(window_owner_pid(hwnd(0)), 0);
        for w in raw_windows()
            .into_iter()
            .filter(|w| w.class != winlist::FRAME_HOST_CLASS)
            .take(20)
        {
            assert_eq!(owner_of(hwnd(w.hwnd)), (w.pid, w.hwnd));
            assert_eq!(window_owner_pid(hwnd(w.hwnd)), w.pid);
        }
    }
}
