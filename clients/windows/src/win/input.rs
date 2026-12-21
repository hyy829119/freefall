//! Input. Background mode: window messages posted to the bound target only
//! (the window under the point, or the target's focused window), checked
//! against the target's pid and start time; the pointer never moves.
//! Drive mode: SendInput records tagged with EVENT_TAG in dwExtraInfo,
//! refused while the user holds a modifier (keys the agent holds aside), kept
//! on the target's window in Private mode; what the agent holds is tracked
//! and released (`keys::drive`, `Input::release_all`).

use std::time::{Duration, Instant};

use freefall_client_core::backend::{Input, OpenOutcome};
use freefall_client_core::plan::{Held, PlannedEvent};
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyboardLayout, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS,
    KEYBDINPUT, MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS, MOUSEINPUT, MapVirtualKeyW, SendInput, VIRTUAL_KEY, VkKeyScanExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GUITHREADINFO, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetSystemMetrics, GetWindowThreadProcessId,
    PostMessageW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WindowFromPoint,
};

use super::{monitor, probe};
use crate::background::{self, Msg};
use crate::keys::{self, EXTRA_INFO, Record};
use crate::winlist;

/// Holds what the agent holds down in drive mode, so the modifier guard
/// skips it and `release_all` lets go of it.
#[derive(Default)]
pub struct WinInput {
    held: Held,
    /// The layout the keys in `held` went down with (public #1561).
    held_layout: keys::HeldLayout<HKL>,
}

fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |e| format!("input: {what}: {e}")
}

/// The window is the bound instance's (same pid, same start time).
fn owned_by(h: HWND, target: TargetBinding) -> bool {
    !h.0.is_null() && probe::pid_of(h) == target.pid && probe::start_time(target.pid) == Some(target.start_time)
}

/// The target's control that takes keys: the thread's focus window; when
/// that is null (the app is in the background, so Windows reports no
/// focus), the caret's window, then the thread's active window, then the
/// topmost window. Each candidate must belong to the target.
pub(super) fn focus_window(target: TargetBinding) -> Result<HWND, String> {
    let windows = probe::windows();
    let top = winlist::paint_order(&windows, target)
        .last()
        .map(|(h, _)| probe::hwnd(*h))
        .ok_or("off_target_window")?;
    // A Store app's input thread is its CoreWindow's, not the frame host's.
    let top = probe::hwnd(probe::owner_of(top).1);
    // SAFETY: plain queries on a window of the target.
    unsafe {
        let thread = GetWindowThreadProcessId(top, None);
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let candidates = if GetGUIThreadInfo(thread, &mut gui).is_ok() {
            [gui.hwndFocus, gui.hwndCaret, gui.hwndActive].map(|h| h.0 as isize)
        } else {
            [0; 3]
        };
        let h = probe::hwnd(winlist::first_window(&candidates, top.0 as isize));
        if !owned_by(h, target) {
            return Err("off_target_window".into());
        }
        Ok(h)
    }
}

fn post(h: HWND, msg: u32, wparam: usize, lparam: isize) -> Result<(), String> {
    // SAFETY: PostMessageW copies the values; the window was checked to be the target's.
    unsafe { PostMessageW(Some(h), msg, WPARAM(wparam), LPARAM(lparam)) }.map_err(err("post"))
}

fn background(events: &[PlannedEvent], target: TargetBinding) -> Result<&'static str, String> {
    let msgs = background::messages(events)?;
    let mut focus: Option<HWND> = None;
    for m in msgs {
        match m {
            Msg::Mouse { msg, x, y, wparam } => {
                let screen = POINT {
                    x: x.floor() as i32,
                    y: y.floor() as i32,
                };
                // SAFETY: plain queries; the result is checked before use.
                let h = unsafe { WindowFromPoint(screen) };
                if !owned_by(h, target) {
                    return Err("off_target_window".into());
                }
                let mut client = screen;
                // SAFETY: valid window and out pointer.
                unsafe {
                    let _ = ScreenToClient(h, &mut client);
                }
                post(h, msg, wparam, background::point_lparam(client.x, client.y))?;
            }
            Msg::Wheel { msg, x, y, delta } => {
                let screen = POINT {
                    x: x.floor() as i32,
                    y: y.floor() as i32,
                };
                // SAFETY: as above.
                let h = unsafe { WindowFromPoint(screen) };
                if !owned_by(h, target) {
                    return Err("off_target_window".into());
                }
                post(
                    h,
                    msg,
                    ((delta as u16) as usize) << 16,
                    background::point_lparam(screen.x, screen.y),
                )?;
            }
            Msg::Key { msg, vk } => {
                let h = match focus {
                    Some(h) => h,
                    None => *focus.insert(focus_window(target)?),
                };
                // SAFETY: a pure mapping call.
                let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) };
                let extended = keys::EXTENDED_VKS.contains(&vk);
                post(h, msg, vk as usize, background::key_lparam(msg, scan, extended))?;
            }
            Msg::Char { unit } => {
                let h = match focus {
                    Some(h) => h,
                    None => *focus.insert(focus_window(target)?),
                };
                post(h, background::WM_CHAR, unit as usize, 1)?;
            }
            Msg::Sleep { ms } => std::thread::sleep(Duration::from_millis(ms)),
        }
    }
    Ok("pid-events")
}

fn input(r: &Record) -> Option<INPUT> {
    Some(match *r {
        Record::Mouse { dx, dy, data, flags } => INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as u32,
                    dwFlags: MOUSE_EVENT_FLAGS(flags),
                    time: 0,
                    dwExtraInfo: EXTRA_INFO,
                },
            },
        },
        Record::Key { vk, scan, flags } => INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
                    dwFlags: KEYBD_EVENT_FLAGS(flags),
                    time: 0,
                    dwExtraInfo: EXTRA_INFO,
                },
            },
        },
        Record::Sleep { .. } => return None,
    })
}

/// One SendInput call; returns how many records Windows accepted.
fn send(records: &[Record]) -> usize {
    let inputs: Vec<INPUT> = records.iter().filter_map(input).collect();
    if inputs.is_empty() {
        return records.len();
    }
    // SAFETY: a slice of fully initialized INPUT records.
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) as usize }
}

/// The virtual screen and the foreground thread's keyboard layout.
fn screen_and_layout() -> (keys::VirtualScreen, HKL) {
    // SAFETY: system metrics and the foreground thread's layout are plain reads.
    unsafe {
        let screen = [
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        ];
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        (screen, GetKeyboardLayout(thread))
    }
}

fn layout_fn(layout: HKL) -> impl Fn(char) -> Option<i16> {
    move |c| {
        let mut units = [0u16; 2];
        // SAFETY: VkKeyScanExW is a pure lookup in the layout.
        (c.encode_utf16(&mut units).len() == 1).then(|| unsafe { VkKeyScanExW(units[0], layout) })
    }
}

impl WinInput {
    fn drive(&mut self, events: &[PlannedEvent], target: Option<TargetBinding>) -> Result<&'static str, String> {
        // SAFETY: GetAsyncKeyState only reads key state.
        keys::modifier_guard(
            &|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0,
            &keys::held_vks(&self.held),
        )?;
        if let Some(target) = target {
            // Private mode: the pointer and the keys stay on the bound app,
            // as in background mode. Checked before anything is sent.
            let mut cursor = POINT::default();
            // SAFETY: plain reads; results are checked before use.
            let (cursor, front) = unsafe {
                let _ = GetCursorPos(&mut cursor);
                (cursor, GetForegroundWindow())
            };
            let on_target = |x: f64, y: f64| {
                // SAFETY: a plain query; the window is checked against the target.
                owned_by(
                    unsafe {
                        WindowFromPoint(POINT {
                            x: x.floor() as i32,
                            y: y.floor() as i32,
                        })
                    },
                    target,
                )
            };
            keys::require_on_target(
                events,
                (cursor.x as f64, cursor.y as f64),
                &on_target,
                owned_by(front, target),
            )?;
        }
        let (screen, front_layout) = screen_and_layout();
        let layout = self.held_layout.for_batch(front_layout);
        // Checked again before each typed character after the first (#939
        // review): Esc, a takeover, a held modifier or another window in
        // front stops the line within one pause.
        let user_input = monitor::user_input_count;
        // SAFETY: GetAsyncKeyState only reads key state.
        let modifiers =
            |held: &Held| keys::modifier_guard(&|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0, &keys::held_vks(held));
        // SAFETY: a plain read.
        let front = || unsafe { GetForegroundWindow() }.0 as isize;
        let on_target = |w: isize| target.is_none_or(|t| owned_by(HWND(w as *mut _), t));
        let mut watch = keys::TypingWatch::new(&user_input, &modifiers, &front, &on_target);
        let driven = keys::drive(
            events,
            screen,
            &layout_fn(layout),
            &mut self.held,
            &mut send,
            &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
            &mut |ms, held| {
                std::thread::sleep(Duration::from_millis(ms));
                watch.check(held)
            },
        );
        self.held_layout.after_batch(&self.held, layout);
        driven?;
        Ok("hid-events")
    }
}

impl Input for WinInput {
    fn name(&self) -> &'static str {
        "win32"
    }

    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        match mode {
            Mode::Background => background(events, target.ok_or("no_target_app")?),
            Mode::Drive => self.drive(events, target),
            Mode::DryRun | Mode::Guide => Err("bad_command: nothing is posted in this mode".into()),
        }
    }

    fn held(&self) -> Vec<String> {
        self.held.names()
    }

    fn release_all(&mut self) -> Result<Vec<String>, String> {
        self.release_with(keys::release_records)
    }

    fn let_go(&mut self) -> Result<Vec<String>, String> {
        self.release_with(keys::let_go_records)
    }

    fn open(&mut self, target: &str, mode: Mode, private_target: Option<TargetBinding>) -> Result<OpenOutcome, String> {
        open_target_windows(target, mode, private_target)
    }
}

fn open_target_windows(name: &str, mode: Mode, private_target: Option<TargetBinding>) -> Result<OpenOutcome, String> {
    use std::path::{Path, PathBuf};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SW_SHOWNOACTIVATE, SW_SHOWNORMAL};
    use windows::core::{PCWSTR, w};

    use crate::open_target::{self, OpenTarget};

    if matches!(mode, Mode::DryRun | Mode::Guide) {
        return Err("bad_command: nothing is posted in this mode".into());
    }
    let bring_front = mode == Mode::Drive;
    let show_cmd = if bring_front { SW_SHOWNORMAL } else { SW_SHOWNOACTIVATE };

    let input_at_start = monitor::user_input_count();
    if input_at_start == u64::MAX {
        return Err("interrupted: the input hooks are lost".into());
    }

    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\"));
    let target = open_target::resolve(name, &home, &|p: &Path| p.is_dir())?;

    let to_wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let shell_open = |verb: PCWSTR, file: &str| -> bool {
        let w_file = to_wide(file);
        // SAFETY: `verb` is a static wide string and `w_file` is NUL-terminated for this call.
        let res = unsafe {
            ShellExecuteW(
                None,
                verb,
                PCWSTR(w_file.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                show_cmd,
            )
        };
        res.0 as isize > 32
    };

    match target {
        OpenTarget::Link(url) => {
            if private_target.is_some() {
                return Err("off_target_app".into());
            }
            if !shell_open(w!("open"), &url) {
                return Err(format!("open_failed: could not open link {url}"));
            }
            sleep_interruptible(Duration::from_millis(200), input_at_start, bring_front)?;
            let kind = if url.to_ascii_lowercase().starts_with("mailto:") {
                "draft"
            } else {
                "url"
            };
            Ok(OpenOutcome {
                via: "shell",
                kind: Some(kind),
                opened_app: None,
            })
        }
        OpenTarget::Folder(dir) => {
            if private_target.is_some() {
                return Err("off_target_app".into());
            }
            let s = dir.to_string_lossy();
            if !shell_open(w!("explore"), &s) {
                return Err(format!("open_failed: could not open folder {s}"));
            }
            sleep_interruptible(Duration::from_millis(200), input_at_start, bring_front)?;
            Ok(OpenOutcome {
                via: "shell",
                kind: Some("folder"),
                opened_app: None,
            })
        }
        OpenTarget::App(app) => {
            let start_memo = probe::memo_start_time();
            let pe_cache: std::cell::RefCell<std::collections::HashMap<String, Vec<String>>> =
                std::cell::RefCell::new(std::collections::HashMap::new());
            let pe_names = |path: &str| -> Vec<String> {
                let key = path.to_ascii_lowercase();
                pe_cache
                    .borrow_mut()
                    .entry(key)
                    .or_insert_with(|| read_pe_version_names(path))
                    .clone()
            };
            let finish_existing = |found: winlist::AppWindowMatch| -> Result<OpenOutcome, String> {
                if bring_front {
                    bring_window_to_front(probe::hwnd(found.hwnd), found.iconic);
                    sleep_interruptible(Duration::from_millis(120), input_at_start, true)?;
                }
                Ok(OpenOutcome {
                    via: "shell",
                    kind: Some("app"),
                    opened_app: bring_front.then(|| app_display_name(&found.image_path)).flatten(),
                })
            };

            let raws = probe::raw_windows();

            // Layer 1: Generic browser request ("browser", "default browser", "浏览器")
            // resolves dynamically via Windows UserChoice registry (never in Private mode).
            if private_target.is_none() && open_target::is_generic_browser_request(&app) {
                let default_exe = default_browser_exe();
                let default_str = default_exe.as_ref().map(|p| p.to_string_lossy().into_owned());
                let query = winlist::AppWindowQuery {
                    exe_names: match &default_str {
                        Some(p) => open_target::running_exe_candidates(&app, None, Some(p)),
                        None => vec!["msedge.exe".into()],
                    },
                    install_exe_paths: default_str.iter().cloned().collect(),
                    display_names: Vec::new(),
                    private_target: None,
                };
                if let Some(found) = winlist::find_app_window(&raws, &query, &probe::image_path, &start_memo, &pe_names)
                {
                    return finish_existing(found);
                }
                // SAFETY: read-only foreground query.
                let before_fg = unsafe { GetForegroundWindow() }.0 as isize;
                let launch_target = default_str.as_deref().unwrap_or("msedge.exe");
                if !shell_open(w!("open"), launch_target) {
                    return Err(format!("open_not_found: app {app:?} not found"));
                }
                let matched = wait_for_launched_window(&query, before_fg, bring_front, input_at_start, &pe_names)?;
                return Ok(OpenOutcome {
                    via: "shell",
                    kind: Some("app"),
                    opened_app: bring_front
                        .then(|| matched.as_deref().and_then(app_display_name))
                        .flatten(),
                });
            }

            // Layer 2a: Fast-path running-window match (direct name + built-in Windows aliases)
            // without touching Start Menu, Desktop, Registry, or PE files.
            let fast_query = winlist::AppWindowQuery {
                exe_names: open_target::running_exe_candidates(&app, None, None),
                install_exe_paths: Vec::new(),
                display_names: Vec::new(),
                private_target,
            };
            if let Some(found) =
                winlist::find_app_window(&raws, &fast_query, &probe::image_path, &start_memo, &pe_names)
            {
                return finish_existing(found);
            }

            // Layer 2b + 3: Dynamic local discovery across Start Menu `.lnk`, Desktop `.lnk`,
            // and Registry `App Paths`, followed by 3-tier existing-window matching (resolved
            // exe + Squirrel `--processStart`, install-root launcher match, and PE version info).
            let shortcut = find_shortcut(&app);
            let lnk_info = shortcut.as_ref().and_then(|(_, p)| resolve_shortcut_info(p));
            let expanded_lnk_target = lnk_info
                .as_ref()
                .map(|i| open_target::expand_env_vars(&i.target, &|k| std::env::var(k).ok()));
            let app_paths_exe = if shortcut.is_none() || expanded_lnk_target.is_none() {
                find_app_paths_exe(&app).map(|p| p.to_string_lossy().into_owned())
            } else {
                None
            };
            let mut install_exe_paths = Vec::new();
            if let Some(t) = &expanded_lnk_target {
                install_exe_paths.push(t.clone());
            }
            if let Some(p) = &app_paths_exe {
                install_exe_paths.push(p.clone());
            }
            let mut display_names = vec![app.clone()];
            if let Some((stem, _)) = &shortcut
                && !stem.eq_ignore_ascii_case(&app)
            {
                display_names.push(stem.clone());
            }
            let full_query = winlist::AppWindowQuery {
                exe_names: open_target::running_exe_candidates(&app, lnk_info.as_ref(), app_paths_exe.as_deref()),
                install_exe_paths,
                display_names,
                private_target,
            };
            if let Some(found) =
                winlist::find_app_window(&raws, &full_query, &probe::image_path, &start_memo, &pe_names)
            {
                return finish_existing(found);
            }

            // Capture foreground HWND before launching so Drive mode can detect a new window.
            // SAFETY: read-only foreground query.
            let before_fg = unsafe { GetForegroundWindow() }.0 as isize;
            let mut launched = false;

            // Launch priority: (1) `.lnk` shortcut, (2) Registry `App Paths`, (3) built-in system app.
            if let Some((_, lnk_path)) = &shortcut {
                let s = lnk_path.to_string_lossy();
                if shell_open(w!("open"), &s) {
                    launched = true;
                }
            }
            if !launched
                && let Some(exe) = &app_paths_exe
                && shell_open(w!("open"), exe)
            {
                launched = true;
            }
            if !launched
                && let Some(exe) = open_target::builtin_windows_app(&app)
                && shell_open(w!("open"), exe)
            {
                launched = true;
            }
            if !launched {
                return Err(format!("open_not_found: app {app:?} not found"));
            }

            let matched = wait_for_launched_window(&full_query, before_fg, bring_front, input_at_start, &pe_names)?;
            Ok(OpenOutcome {
                via: "shell",
                kind: Some("app"),
                opened_app: bring_front
                    .then(|| matched.as_deref().and_then(app_display_name))
                    .flatten(),
            })
        }
    }
}

fn app_display_name(image_path: &str) -> Option<String> {
    let file = image_path.rsplit(['\\', '/']).next().unwrap_or(image_path);
    let stem = file
        .strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".EXE"))
        .unwrap_or(file)
        .trim();
    (!stem.is_empty() && stem.len() <= 256 && !stem.chars().any(char::is_control)).then(|| stem.to_string())
}

fn sleep_interruptible(duration: Duration, input_at_start: u64, interrupt_on_input: bool) -> Result<(), String> {
    let deadline = Instant::now() + duration;
    loop {
        let count = monitor::user_input_count();
        if count == u64::MAX {
            return Err("interrupted: the input hooks are lost".into());
        }
        if interrupt_on_input && count != input_at_start {
            return Err("interrupted: user input while opening".into());
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(());
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(25)));
    }
}

fn bring_window_to_front(h: HWND, iconic: bool) {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, GetForegroundWindow, IsHungAppWindow, IsIconic,
        SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
    };

    // SAFETY: Win32 window activation calls on a live HWND from EnumWindows.
    unsafe {
        if iconic || IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        } else {
            let _ = ShowWindow(h, SW_SHOW);
        }
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = BringWindowToTop(h);
        let _ = SetForegroundWindow(h);
        if GetForegroundWindow() == h {
            return;
        }
        // Windows' foreground lock may hold back SetForegroundWindow when our
        // process is not foreground. Briefly attach to a responsive foreground
        // window's input queue (never a hung window), then always detach.
        let fg = GetForegroundWindow();
        if fg.is_invalid() || IsHungAppWindow(fg).as_bool() || IsHungAppWindow(h).as_bool() {
            return;
        }
        let fg_tid = GetWindowThreadProcessId(fg, None);
        let cur_tid = GetCurrentThreadId();
        let attached = fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
        let _ = BringWindowToTop(h);
        let _ = SetForegroundWindow(h);
        if attached {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
    }
}

fn wait_for_launched_window(
    query: &winlist::AppWindowQuery,
    before_fg: isize,
    bring_front: bool,
    input_at_start: u64,
    pe_names: &dyn Fn(&str) -> Vec<String>,
) -> Result<Option<String>, String> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, GetWindowRect, IsIconic, IsWindowVisible, WS_EX_TOOLWINDOW,
    };

    let self_pid = std::process::id();
    let started = Instant::now();
    let deadline = started + Duration::from_millis(2500);
    while Instant::now() < deadline {
        let count = monitor::user_input_count();
        if count == u64::MAX {
            return Err("interrupted: the input hooks are lost".into());
        }
        if bring_front && count != input_at_start {
            return Err("interrupted: user input while opening".into());
        }
        let raws = probe::raw_windows();
        let start_memo = probe::memo_start_time();
        if let Some(found) = winlist::find_app_window(&raws, query, &probe::image_path, &start_memo, pe_names) {
            if bring_front {
                bring_window_to_front(probe::hwnd(found.hwnd), found.iconic);
            }
            sleep_interruptible(Duration::from_millis(180), input_at_start, bring_front)?;
            return Ok(Some(found.image_path));
        }
        // Fallback: if a real-sized non-shell foreground window appears after a
        // brief grace period, finish waiting without leaking its unverified name.
        if bring_front && query.private_target.is_none() && started.elapsed() >= Duration::from_millis(300) {
            // SAFETY: read-only foreground, style, and bounds queries.
            let fg = unsafe { GetForegroundWindow() };
            let fg_raw = fg.0 as isize;
            if fg_raw != 0 && fg_raw != before_fg {
                let (fg_pid, _) = probe::owner_of(fg);
                let mut rect = RECT::default();
                let (ex, vis, iconic, has_rect) = unsafe {
                    (
                        GetWindowLongPtrW(fg, GWL_EXSTYLE) as u32,
                        IsWindowVisible(fg).as_bool(),
                        IsIconic(fg).as_bool(),
                        GetWindowRect(fg, &mut rect).is_ok(),
                    )
                };
                let is_tool = ex & WS_EX_TOOLWINDOW.0 != 0;
                let large_enough = has_rect
                    && rect.right.saturating_sub(rect.left) >= 64
                    && rect.bottom.saturating_sub(rect.top) >= 64;
                if fg_pid != 0
                    && fg_pid != self_pid
                    && vis
                    && !iconic
                    && large_enough
                    && !is_tool
                    && !winlist::is_shell_window(&probe::class_name(fg))
                {
                    sleep_interruptible(Duration::from_millis(180), input_at_start, bring_front)?;
                    return Ok(None);
                }
            }
        }
        sleep_interruptible(Duration::from_millis(50), input_at_start, bring_front)?;
    }
    Ok(None)
}

fn read_pe_version_names(path: &str) -> Vec<String> {
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    crate::open_target::pe_version_names(&mut file)
}

fn read_reg_sz(root: windows::Win32::System::Registry::HKEY, subkey: &str, value_name: Option<&str>) -> Option<String> {
    use windows::Win32::System::Registry::{RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::PCWSTR;

    let w_sub: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let w_val: Option<Vec<u16>> = value_name.map(|v| v.encode_utf16().chain(std::iter::once(0)).collect());
    let val_ptr = w_val.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
    let mut byte_len: u32 = 0;
    // SAFETY: queries required buffer size with null output buffer.
    let err = unsafe {
        RegGetValueW(
            root,
            PCWSTR(w_sub.as_ptr()),
            val_ptr,
            flags,
            None,
            None,
            Some(&mut byte_len),
        )
    };
    if err.is_err() || byte_len == 0 || byte_len > 8192 {
        return None;
    }
    let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
    let mut written = (buf.len() * 2) as u32;
    // SAFETY: `buf` is valid for `written` bytes.
    let err = unsafe {
        RegGetValueW(
            root,
            PCWSTR(w_sub.as_ptr()),
            val_ptr,
            flags,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut written),
        )
    };
    if err.is_err() {
        return None;
    }
    let units = (written as usize / 2).min(buf.len());
    let end = buf[..units].iter().position(|&u| u == 0).unwrap_or(units);
    let s = String::from_utf16_lossy(&buf[..end]).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn default_browser_exe() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    use windows::Win32::System::Registry::{HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

    let env = |k: &str| std::env::var(k).ok();
    let parse_existing = |cmd: &str| -> Option<PathBuf> {
        let exe = crate::open_target::parse_command_exe(cmd, &env)?;
        let p = PathBuf::from(&exe);
        (p.is_absolute() && p.is_file()).then_some(p)
    };

    for scheme in ["https", "http"] {
        let sub = format!(r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\{scheme}\UserChoice");
        if let Some(prog_id) = read_reg_sz(HKEY_CURRENT_USER, &sub, Some("ProgId"))
            && prog_id.len() <= 256
            && !prog_id.contains(['\\', '/', '\0'])
            && !prog_id.contains("..")
            && !prog_id.chars().any(char::is_control)
        {
            let classes_key = format!(r"Software\Classes\{prog_id}\shell\open\command");
            let hkcr_key = format!(r"{prog_id}\shell\open\command");
            for (root, key) in [
                (HKEY_CURRENT_USER, classes_key.as_str()),
                (HKEY_LOCAL_MACHINE, classes_key.as_str()),
                (HKEY_CLASSES_ROOT, hkcr_key.as_str()),
            ] {
                if let Some(cmd) = read_reg_sz(root, key, None)
                    && let Some(exe) = parse_existing(&cmd)
                {
                    return Some(exe);
                }
            }
        }
    }

    for scheme in ["https", "http"] {
        let hkcr_key = format!(r"{scheme}\shell\open\command");
        if let Some(cmd) = read_reg_sz(HKEY_CLASSES_ROOT, &hkcr_key, None)
            && let Some(exe) = parse_existing(&cmd)
        {
            return Some(exe);
        }
    }
    None
}

fn find_app_paths_exe(app: &str) -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

    let needle = app.trim();
    if needle.is_empty()
        || needle.len() > 128
        || needle.contains(['\\', '/', '\0'])
        || needle.contains("..")
        || needle.chars().any(char::is_control)
    {
        return None;
    }
    let env = |k: &str| std::env::var(k).ok();
    let keys: Vec<String> = if needle.to_ascii_lowercase().ends_with(".exe") {
        vec![needle.to_string()]
    } else {
        vec![format!("{needle}.exe"), needle.to_string()]
    };
    for key_name in keys {
        let sub = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{key_name}");
        for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            if let Some(val) = read_reg_sz(root, &sub, None)
                && let Some(exe) = crate::open_target::parse_command_exe(&val, &env)
            {
                let p = PathBuf::from(&exe);
                if p.is_absolute() && p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn resolve_shortcut_info(lnk: &std::path::Path) -> Option<crate::open_target::LnkInfo> {
    // Cap the read at 256 KB; real Windows `.lnk` files are a few KB.
    let meta = std::fs::metadata(lnk).ok()?;
    if meta.len() > 256 * 1024 {
        return None;
    }
    let bytes = std::fs::read(lnk).ok()?;
    crate::open_target::parse_lnk(&bytes)
}

fn collect_lnk_entries(roots: Vec<std::path::PathBuf>, max_depth: usize) -> Vec<(String, std::path::PathBuf)> {
    const MAX_DIRS: usize = 512;
    const MAX_ENTRIES: usize = 4096;

    let mut stack: Vec<(std::path::PathBuf, usize)> = roots.into_iter().rev().map(|r| (r, 0)).collect();
    let mut seen_stems: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut entries: Vec<(String, std::path::PathBuf)> = Vec::new();
    let mut visited_dirs: usize = 0;
    let mut visited_entries: usize = 0;
    while let Some((dir, depth)) = stack.pop() {
        if depth > max_depth || visited_dirs >= MAX_DIRS || visited_entries >= MAX_ENTRIES {
            continue;
        }
        visited_dirs += 1;
        let Ok(read) = std::fs::read_dir(&dir) else { continue };
        for entry in read.flatten() {
            visited_entries += 1;
            if visited_entries > MAX_ENTRIES {
                break;
            }
            let Ok(ft) = entry.file_type() else { continue };
            let path = entry.path();
            if ft.is_dir() && !ft.is_symlink() && depth < max_depth {
                stack.push((path, depth + 1));
            } else if ft.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                let key = stem.trim().to_lowercase();
                if !key.is_empty() && seen_stems.insert(key) {
                    entries.push((stem.to_string(), path));
                }
            }
        }
    }
    entries
}

fn find_shortcut(app: &str) -> Option<(String, std::path::PathBuf)> {
    use std::path::PathBuf;

    // 1. Start Menu Programs (user scope before machine scope).
    let mut start_menu = Vec::new();
    if let Some(ad) = std::env::var_os("APPDATA") {
        start_menu.push(PathBuf::from(ad).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Some(pd) = std::env::var_os("ProgramData") {
        start_menu.push(PathBuf::from(pd).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    let start_entries = collect_lnk_entries(start_menu, 6);
    if let Some(hit) = crate::open_target::pick_shortcut(&start_entries, app) {
        return Some(hit);
    }

    // 2. Desktop top-level shortcuts only (depth 0; never recurse into user folders).
    let mut desktop = Vec::new();
    if let Some(up) = std::env::var_os("USERPROFILE") {
        desktop.push(PathBuf::from(up).join("Desktop"));
    }
    if let Some(pub_dir) = std::env::var_os("PUBLIC") {
        desktop.push(PathBuf::from(pub_dir).join("Desktop"));
    }
    let desktop_entries = collect_lnk_entries(desktop, 0);
    crate::open_target::pick_shortcut(&desktop_entries, app)
}

type Records = fn(&Held, keys::VirtualScreen, &dyn Fn(char) -> Option<i16>) -> Vec<keys::Record>;

impl WinInput {
    fn release_with(&mut self, records_for: Records) -> Result<Vec<String>, String> {
        if self.held.is_empty() {
            return Ok(Vec::new());
        }
        let names = self.held.names();
        let (screen, front_layout) = screen_and_layout();
        let layout = self.held_layout.for_release(front_layout);
        let records = records_for(&self.held, screen, &layout_fn(layout));
        // Forget them either way: retrying a blocked release would only repeat.
        self.held.clear();
        if send(&records) < records.len() {
            return Err(format!("input: Windows blocked releasing {}", names.join(", ")));
        }
        Ok(names)
    }
}
