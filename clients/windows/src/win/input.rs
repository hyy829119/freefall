//! Input. Background mode: window messages posted to the bound target only
//! (the window under the point, or the target's focused window), checked
//! against the target's pid and start time; the pointer never moves.
//! Drive mode: SendInput records tagged with EVENT_TAG in dwExtraInfo,
//! refused while the user holds a modifier (keys the agent holds aside), kept
//! on the target's window in Private mode; what the agent holds is tracked
//! and released (`keys::drive`, `Input::release_all`).

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Input, OpenOutcome, TypedCheck};
use freefall_client_core::offthread::INTERRUPTED;
use freefall_client_core::plan::{Held, PlannedEvent};
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::{Mode, Point};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, VARIANT_TRUE, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement, IUIAutomationTextPattern,
    IUIAutomationValuePattern, TreeScope_Subtree, UIA_IsPasswordPropertyId, UIA_TextPatternId, UIA_ValuePatternId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyboardLayout, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, IsWindowEnabled,
    KEYBD_EVENT_FLAGS, KEYBDINPUT, MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS, MOUSEINPUT, MapVirtualKeyW, SendInput,
    VIRTUAL_KEY, VkKeyScanExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CWP_SKIPDISABLED, CWP_SKIPINVISIBLE, CWP_SKIPTRANSPARENT, ChildWindowFromPointEx, EnumChildWindows, GA_PARENT,
    GUITHREADINFO, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsChild, IsHungAppWindow, IsWindow,
    IsWindowVisible, PostMessageW, RealGetWindowClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_NULL, WS_EX_LAYERED, WS_EX_TRANSPARENT,
    WindowFromPoint,
};
use windows::core::{BOOL, Interface};

use super::{monitor, probe};
use crate::background::{self, Msg};
use crate::keys::{self, EXTRA_INFO, Record};
use crate::layout::{self, FrameLayouts};
use crate::winlist;

/// Live Drive-mode motion, file-search & interruption controls shared with the GUI.
#[derive(Clone)]
pub struct DriveControls {
    pub smooth_pointer: Arc<AtomicBool>,
    pub cursor_speed_bits: Arc<AtomicU64>,
    pub file_search: Arc<AtomicU8>,
    pub interrupt_on_input: bool,
    pub stop: Option<Arc<AtomicBool>>,
}

impl Default for DriveControls {
    fn default() -> Self {
        Self {
            smooth_pointer: Arc::new(AtomicBool::new(true)),
            cursor_speed_bits: Arc::new(AtomicU64::new(1.0f64.to_bits())),
            file_search: Arc::new(AtomicU8::new(0)),
            interrupt_on_input: true,
            stop: None,
        }
    }
}

/// Holds what the agent holds down in drive mode, so the modifier guard
/// skips it and `release_all` lets go of it.
#[derive(Default)]
pub struct WinInput {
    held: Held,
    /// The keyboard layout the keys still held went down with. They go up
    /// with it too: by then another window, with another layout, may be in
    /// front, where a punctuation key maps to another key or to none.
    held_layout: Option<HKL>,
    /// Lazily created for typing readback and fail-closed password checks (#939, #1072, #1155).
    uia: Option<IUIAutomation>,
    /// Last background click/double-click target window (public #1155).
    last_clicked: Option<(TargetBinding, isize)>,
    /// Read-back verdict of the last background typed line (`Input::take_typed_check`, public #3454).
    typed_check: Option<TypedCheck>,
    /// Full-screen Drive: window/control layouts when mapped frames went out (`#2741`).
    frame_layouts: FrameLayouts,
    /// Live smooth-glide and interruption settings for Drive mode.
    controls: DriveControls,
}

impl WinInput {
    pub fn with_controls(controls: DriveControls) -> Self {
        Self {
            controls,
            ..Self::default()
        }
    }
}

const MAX_ANCESTOR_DEPTH: usize = 40;
/// Bounded COM timeout for UIA readback and password checks so a wedged window
/// fails closed promptly instead of stalling for Windows' 20 s default.
const READBACK_UIA_TIMEOUT_MS: u32 = 2_000;

#[derive(Clone, Copy)]
enum TextSource {
    TextPattern,
    ValuePattern,
}

struct Readback {
    element: IUIAutomationElement,
    source: TextSource,
    before: keys::FieldSnapshot,
}

/// True when `el` or any same-process ancestor is a password field, or when
/// that cannot be determined (fail-closed: secrets are never read).
fn is_password_or_under(uia: &IUIAutomation, el: &IUIAutomationElement, pid: u32) -> bool {
    // SAFETY: read-only UIA queries on a live element from this thread's client.
    unsafe {
        if el.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true) {
            return true;
        }
        let Ok(walker) = uia.RawViewWalker() else {
            return true;
        };
        let mut cur = el.clone();
        for _ in 0..MAX_ANCESTOR_DEPTH {
            let Ok(parent) = walker.GetParentElement(&cur) else {
                return false;
            };
            let Ok(parent_pid) = parent.CurrentProcessId() else {
                return true;
            };
            if parent_pid as u32 != pid {
                return false;
            }
            if parent.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true) {
                return true;
            }
            cur = parent;
        }
        true // deeper than MAX_ANCESTOR_DEPTH: fail closed
    }
}

fn read_text_pattern(tp: &IUIAutomationTextPattern) -> Option<(String, Option<String>)> {
    let cap = (keys::MAX_READBACK_CHARS + 1) as i32;
    // SAFETY: read-only UIA TextPattern queries on a verified non-password element.
    unsafe {
        let doc = tp.DocumentRange().ok()?.GetText(cap).ok()?.to_string();
        if doc.chars().count() > keys::MAX_READBACK_CHARS {
            return None;
        }
        let selection = match tp.GetSelection() {
            Ok(arr) if arr.Length().ok() == Some(1) => {
                let sel = arr.GetElement(0).ok()?.GetText(cap).ok()?.to_string();
                if sel.chars().count() > keys::MAX_READBACK_CHARS {
                    return None;
                }
                Some(sel)
            }
            _ => None,
        };
        Some((doc, selection))
    }
}

fn read_value_pattern(el: &IUIAutomationElement) -> Option<String> {
    // SAFETY: read-only UIA ValuePattern query on a verified non-password element.
    unsafe {
        let vp = el
            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .ok()?;
        let val = vp.CurrentValue().ok()?.to_string();
        (val.chars().count() <= keys::MAX_READBACK_CHARS).then_some(val)
    }
}

/// Total wall-clock cap for Drive readback polling so slow COM replies cannot
/// stack multiple 500 ms timeouts across polling iterations.
const READBACK_WALL_CAP_MS: u64 = keys::READBACK_WAIT_MS + 500;

/// True when the foreground window (or a Store app's hosted CoreWindow) is
/// already reported as not responding by Windows, so readback skips COM.
fn foreground_is_hung() -> bool {
    // SAFETY: plain non-blocking Win32 window queries.
    unsafe {
        let front = GetForegroundWindow();
        if front.0.is_null() {
            return false;
        }
        if IsHungAppWindow(front).as_bool() {
            return true;
        }
        let (_, owner_hwnd) = probe::owner_of(front);
        owner_hwnd != front.0 as isize && IsHungAppWindow(probe::hwnd(owner_hwnd)).as_bool()
    }
}

impl Readback {
    fn read_after(&self, uia: &IUIAutomation, target: Option<TargetBinding>) -> Option<String> {
        if foreground_is_hung() {
            return None;
        }
        // SAFETY: read-only UIA queries on the previously verified element.
        unsafe {
            let focused = uia.GetFocusedElement().ok()?;
            if !uia.CompareElements(&self.element, &focused).ok()?.as_bool() {
                return None;
            }
            let pid = self.element.CurrentProcessId().ok()? as u32;
            if let Some(t) = target
                && (pid != t.pid || probe::start_time(pid) != Some(t.start_time))
            {
                return None;
            }
            if is_password_or_under(uia, &self.element, pid) {
                return None;
            }
        }
        match self.source {
            TextSource::TextPattern => {
                // SAFETY: read-only pattern query on the previously verified element.
                let tp = unsafe {
                    self.element
                        .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                }
                .ok()?;
                read_text_pattern(&tp).map(|(text, _)| text)
            }
            TextSource::ValuePattern => read_value_pattern(&self.element),
        }
    }
}

/// The class a window was made from: `Edit` for a WinForms
/// (`WindowsForms10.EDIT...`) or VCL (`TEdit`) edit, whose own class is not.
fn real_class_name(h: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: valid out buffer; stale handles return 0.
    let n = unsafe { RealGetWindowClassW(h, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

/// An `Edit` or `RichEdit*` control by its own class or the one it was made
/// from, so its `ES_*` style bits mean what they say.
fn is_text_control(h: HWND) -> bool {
    winlist::is_text_control_class(&probe::class_name(h)) || winlist::is_text_control_class(&real_class_name(h))
}

fn edit_style(h: HWND) -> u32 {
    // SAFETY: plain style query; stale handles return 0.
    unsafe { GetWindowLongPtrW(h, GWL_STYLE) as u32 }
}

/// `ES_PASSWORD` on an edit of any class (`Edit`, WinForms, VCL, RichEdit).
fn is_password_style(h: HWND) -> bool {
    is_text_control(h) && (edit_style(h) & winlist::ES_PASSWORD) != 0
}

/// Whether UI Automation reports a password field at `h` or anywhere inside
/// it, for every class. Fails closed: true when UIA is missing or the answer
/// cannot be read (public #1155 review).
fn uia_holds_password(uia: Option<&IUIAutomation>, h: HWND) -> bool {
    let Some(uia) = uia else {
        return true;
    };
    let truth = VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                Anonymous: VARIANT_0_0_0 { boolVal: VARIANT_TRUE },
                ..Default::default()
            }),
        },
    };
    // SAFETY: read-only UIA queries on a window of the target; a VT_BOOL
    // VARIANT owns nothing, so it needs no clear.
    unsafe {
        let Ok(el) = uia.ElementFromHandle(h) else {
            return true;
        };
        if el.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true) {
            return true;
        }
        let Ok(cond) = uia.CreatePropertyCondition(UIA_IsPasswordPropertyId, &truth) else {
            return true;
        };
        match el.FindFirst(TreeScope_Subtree, &cond) {
            Ok(_) => true,
            // No match is an error with a null result in windows-rs.
            Err(e) => e.code().is_err(),
        }
    }
}

/// Password, or possibly password, by style or by UI Automation.
fn may_be_password(uia: Option<&IUIAutomation>, h: HWND) -> bool {
    is_password_style(h) || uia_holds_password(uia, h)
}

/// UIA readback for background typing (`win::ax::type_into` #1668 and raw
/// background `type` #1155 / #3454). Unlike Drive's `Readback`, the target
/// control does not need foreground focus.
pub(super) struct BackgroundReadback {
    hwnd: HWND,
    element: IUIAutomationElement,
    control_type: i32,
    source: TextSource,
    before: background::FieldSnapshot,
}

impl BackgroundReadback {
    fn begin_with_reason(
        uia: &IUIAutomation,
        h: HWND,
        target: TargetBinding,
    ) -> Result<BackgroundReadback, &'static str> {
        use background::unverified::{OTHER_PROCESS, READ_FAILED};
        if is_password_style(h) {
            return Err(background::PASSWORD);
        }
        // SAFETY: read-only UIA queries; password fields and other processes are refused.
        let el = unsafe { uia.ElementFromHandle(h) }.map_err(|_| READ_FAILED)?;
        let pid = unsafe { el.CurrentProcessId() }.map_err(|_| READ_FAILED)? as u32;
        if pid != target.pid || probe::start_time(pid) != Some(target.start_time) {
            return Err(OTHER_PROCESS);
        }
        let control_type = unsafe { el.CurrentControlType() }.map_err(|_| READ_FAILED)?.0;
        if let Some(why) = background::readback_refusal(control_type, is_password_or_under(uia, &el, pid)) {
            return Err(why);
        }
        if let Ok(tp) = unsafe { el.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) } {
            let (text, selection) = read_text_pattern(&tp).ok_or(READ_FAILED)?;
            return Ok(BackgroundReadback {
                hwnd: h,
                element: el,
                control_type,
                source: TextSource::TextPattern,
                before: background::FieldSnapshot { text, selection },
            });
        }
        let text = read_value_pattern(&el).ok_or(READ_FAILED)?;
        Ok(BackgroundReadback {
            hwnd: h,
            element: el,
            control_type,
            source: TextSource::ValuePattern,
            before: background::FieldSnapshot { text, selection: None },
        })
    }

    /// The text of `h` before typing, or `None` when it must not or cannot be
    /// read (a password field or one under it, another process, no text).
    pub(super) fn begin(uia: &IUIAutomation, h: HWND, target: TargetBinding) -> Option<BackgroundReadback> {
        Self::begin_with_reason(uia, h, target).ok()
    }

    /// The caret was just put after the text, with nothing selected: an
    /// unchanged field is then a drop even when it already held the typed text.
    pub(super) fn at_end(mut self) -> BackgroundReadback {
        self.before.selection = Some(String::new());
        self
    }

    fn read_snapshot(&self, uia: &IUIAutomation, target: TargetBinding) -> Option<background::FieldSnapshot> {
        // SAFETY: non-blocking validity/ownership/privacy checks before UIA COM calls.
        unsafe {
            if !IsWindow(Some(self.hwnd)).as_bool()
                || IsHungAppWindow(self.hwnd).as_bool()
                || !owned_by(self.hwnd, target, &probe::start_time)
                || is_password_style(self.hwnd)
            {
                return None;
            }
            let pid = self.element.CurrentProcessId().ok()? as u32;
            if pid != target.pid || probe::start_time(pid) != Some(target.start_time) {
                return None;
            }
            if is_password_or_under(uia, &self.element, pid) {
                return None;
            }
        }
        match self.source {
            TextSource::TextPattern => {
                // SAFETY: read-only pattern query on the previously verified element.
                let tp = unsafe {
                    self.element
                        .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                }
                .ok()?;
                read_text_pattern(&tp).map(|(text, selection)| background::FieldSnapshot { text, selection })
            }
            TextSource::ValuePattern => {
                read_value_pattern(&self.element).map(|text| background::FieldSnapshot { text, selection: None })
            }
        }
    }

    fn read_after(&self, uia: &IUIAutomation, target: TargetBinding) -> Option<String> {
        self.read_snapshot(uia, target).map(|s| s.text)
    }

    fn thread_answers(&self) -> bool {
        let mut out = 0usize;
        // SAFETY: WM_NULL with zero params only checks message-loop responsiveness.
        unsafe {
            SendMessageTimeoutW(
                self.hwnd,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                background::SETTLE_TIMEOUT_MS,
                Some(&mut out),
            )
        }
        .0 != 0
    }

    /// `background::verify_typed` on this control for `win::ax::type_into` (#1668).
    pub(super) fn verify(&self, uia: &IUIAutomation, target: TargetBinding, expected: &str) -> Result<(), String> {
        self.verify_checked(uia, target, expected).map(|_| ())
    }

    fn verify_checked(&self, uia: &IUIAutomation, target: TargetBinding, expected: &str) -> Result<TypedCheck, String> {
        background::verify_typed(
            &self.before,
            expected,
            &mut || self.read_after(uia, target),
            &mut || self.thread_answers(),
            &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
        )
    }
}

fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |e| format!("input: {what}: {e}")
}

/// The window is the bound instance's (same pid, same start time). The
/// caller supplies a per-command start-time memo so repeated checks against
/// points of the same command do not open the process handle every time.
type StartTimeSource<'a> = &'a dyn Fn(u32) -> Option<u64>;

/// The window is the bound instance's (same pid, same start time).
/// Resolves Store app frames (`ApplicationFrameWindow` and their frame-host
/// children) through `probe::window_owner_pid` so Private mode recognizes a
/// foreground or clicked Store app without matching other Store apps (#413).
fn owned_by(h: HWND, target: TargetBinding, start_time: StartTimeSource<'_>) -> bool {
    !h.0.is_null() && probe::window_owner_pid(h) == target.pid && start_time(target.pid) == Some(target.start_time)
}

/// Top-level window ownership, including Store/UWP frames (`ApplicationFrameHost`).
fn top_owned_by(h: HWND, target: TargetBinding, start_time: StartTimeSource<'_>) -> bool {
    if h.0.is_null() {
        return false;
    }
    let (pid, _) = probe::owner_of(h);
    pid == target.pid && start_time(pid) == Some(target.start_time)
}

/// The bound instance owns the foreground window (Store-app-aware).
fn in_front(target: TargetBinding, start_time: StartTimeSource<'_>) -> bool {
    // SAFETY: GetForegroundWindow takes no arguments; the result is checked.
    top_owned_by(unsafe { GetForegroundWindow() }, target, start_time)
}

unsafe extern "system" fn collect_child(h: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is &mut Vec<HWND> passed by child_windows below.
    let out = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    out.push(h);
    BOOL(1)
}

/// Non-blocking desktop snapshot for full-screen Drive click verification
/// (`layout::FrameLayouts`, public #2741). Reads only EnumWindows,
/// EnumChildWindows, IsWindowVisible, GetAncestor, GetWindowRect, and styles;
/// never sends a message to any window thread and makes no UIA calls.
fn layout_now() -> layout::Layout {
    let mut tops = Vec::new();
    let mut children = Vec::new();
    for raw in probe::raw_windows().into_iter().filter(|w| w.on_screen()) {
        let h = probe::hwnd(raw.hwnd);
        // SAFETY: plain style query; stale handles yield 0.
        let ex = unsafe { GetWindowLongPtrW(h, GWL_EXSTYLE) } as u32;
        let click_through = ex & WS_EX_LAYERED.0 != 0 && ex & WS_EX_TRANSPARENT.0 != 0;
        tops.push(layout::Win {
            hwnd: raw.hwnd,
            parent: 0,
            pid: raw.pid,
            rect: raw.bounds,
            click_through,
        });
        if click_through || children.len() > layout::MAX_CHILDREN {
            continue;
        }
        let mut hwnds: Vec<HWND> = Vec::new();
        // SAFETY: callback pushes into `hwnds`, which outlives the call.
        let _ = unsafe {
            EnumChildWindows(
                Some(h),
                Some(collect_child),
                LPARAM(&mut hwnds as *mut Vec<HWND> as isize),
            )
        };
        for c in hwnds {
            // SAFETY: read-only queries; stale handles are skipped cleanly.
            let (visible, parent, rect) = unsafe {
                let mut r = RECT::default();
                let rect = GetWindowRect(c, &mut r)
                    .is_ok()
                    .then_some([r.left, r.top, r.right, r.bottom]);
                (IsWindowVisible(c).as_bool(), GetAncestor(c, GA_PARENT), rect)
            };
            if let (true, Some(rect)) = (visible, rect) {
                children.push(layout::Win {
                    hwnd: c.0 as isize,
                    parent: parent.0 as isize,
                    pid: probe::pid_of(c),
                    rect,
                    click_through: false,
                });
            }
        }
    }
    layout::Layout::new(tops, children)
}

/// The target's child windows for the key target. The password state is read
/// (fail closed) for every window the chooser can pick or that sits in the
/// clicked one; any other is marked as one, so it is never picked.
fn child_windows(
    uia: Option<&IUIAutomation>,
    top: HWND,
    target: TargetBinding,
    clicked: Option<isize>,
    start_time: StartTimeSource<'_>,
) -> Vec<winlist::ChildWindow> {
    let mut hwnds: Vec<HWND> = Vec::new();
    // SAFETY: callback pushes into hwnds which outlives the call.
    let _ = unsafe {
        EnumChildWindows(
            Some(top),
            Some(collect_child),
            LPARAM(&mut hwnds as *mut Vec<HWND> as isize),
        )
    };
    let clicked_hwnd = clicked.map(probe::hwnd);
    hwnds
        .into_iter()
        .filter(|&c| owned_by(c, target, start_time))
        .map(|c| {
            let text_control = is_text_control(c);
            let style = edit_style(c);
            // SAFETY: plain read-only queries on an owned child window.
            let (visible, enabled, rect, under_clicked) = unsafe {
                let mut r = RECT::default();
                let has_rect = GetWindowRect(c, &mut r).is_ok();
                let under = clicked_hwnd.is_some_and(|ch| ch == c || IsChild(ch, c).as_bool());
                (
                    IsWindowVisible(c).as_bool(),
                    IsWindowEnabled(c).as_bool(),
                    if has_rect { r } else { RECT::default() },
                    under,
                )
            };
            let password = if text_control || under_clicked {
                (text_control && (style & winlist::ES_PASSWORD) != 0) || uia_holds_password(uia, c)
            } else {
                true
            };
            winlist::ChildWindow {
                hwnd: c.0 as isize,
                text_control,
                visible,
                enabled,
                has_area: rect.right > rect.left && rect.bottom > rect.top,
                password,
                read_only: text_control && (style & winlist::ES_READONLY) != 0,
                under_clicked,
            }
        })
        .collect()
}

/// Target window for background keys/chars: thread focus or caret first (each
/// must be the target's; focus, caret or active in another process refuses the
/// line), then the last clicked text control, then a unique visible writable
/// text child (`RichEditD2DPT`, `Edit`), then the active/top fallback. Any
/// window picked beyond focus and caret is re-checked for password state right
/// before use (fail closed, public #1155).
fn key_target(
    uia: Option<&IUIAutomation>,
    target: TargetBinding,
    last_clicked: Option<(TargetBinding, isize)>,
    start_time: StartTimeSource<'_>,
) -> Result<winlist::KeyTarget, String> {
    let windows = probe::windows();
    // File Explorer: its folder window, not the taskbar on top (public #3285).
    let top = winlist::shared_windows(winlist::paint_order(&windows, target), |hwnd| {
        probe::class_name(probe::hwnd(hwnd))
    })
    .last()
    .map(|(h, _)| probe::hwnd(*h))
    .ok_or("off_target_window")?;
    // A Store app's input thread is its CoreWindow's, not the frame host's.
    let top = probe::hwnd(probe::owner_of(top).1);
    // SAFETY: plain queries on a window of the target.
    unsafe {
        let thread_id = GetWindowThreadProcessId(top, None);
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let thread = if GetGUIThreadInfo(thread_id, &mut gui).is_ok() {
            let tag = |h: HWND| (h.0 as isize, !h.0.is_null() && owned_by(h, target, start_time));
            winlist::ThreadFocus {
                focus: tag(gui.hwndFocus),
                caret: tag(gui.hwndCaret),
                active: tag(gui.hwndActive),
            }
        } else {
            winlist::ThreadFocus::default()
        };
        let last_click = match last_clicked.filter(|(b, _)| *b == target) {
            None => winlist::LastClick::None,
            Some((_, raw)) => {
                let h = probe::hwnd(raw);
                if IsWindow(Some(h)).as_bool()
                    && owned_by(h, target, start_time)
                    && (h == top || IsChild(top, h).as_bool())
                {
                    winlist::LastClick::Window(raw)
                } else {
                    winlist::LastClick::Lost
                }
            }
        };
        let clicked = match last_click {
            winlist::LastClick::Window(h) => Some(h),
            _ => None,
        };
        // A hung app answers no UIA call: its password state is unknown.
        let uia = if IsHungAppWindow(top).as_bool() { None } else { uia };
        let children = if thread.focus.0 == 0 && thread.caret.0 == 0 {
            child_windows(uia, top, target, clicked, start_time)
        } else {
            Vec::new()
        };
        let chosen = winlist::background_key_target(thread, last_click, &children, top.0 as isize)?;
        let h = probe::hwnd(chosen.hwnd());
        if !owned_by(h, target, start_time) {
            return Err("off_target_window".into());
        }
        // Read once more right before use: the field may have changed since
        // the list was read.
        if matches!(
            chosen,
            winlist::KeyTarget::ClickedText(_) | winlist::KeyTarget::UniqueText(_) | winlist::KeyTarget::Clicked(_)
        ) && may_be_password(uia, h)
        {
            return Err(winlist::MAY_BE_PASSWORD.into());
        }
        Ok(chosen)
    }
}

/// The target's deepest visible, enabled control at global point `(x, y)`,
/// ignoring any other app's window covering it (#795).
fn target_window_at(
    target: TargetBinding,
    x: f64,
    y: f64,
    start_time: StartTimeSource<'_>,
) -> Result<(HWND, POINT), String> {
    let windows = probe::windows();
    let top = winlist::window_at(&windows, target, x, y).ok_or("off_target_window")?;
    // A Store app's controls live under its CoreWindow, not the frame host.
    let (pid, root) = probe::owner_of(probe::hwnd(top));
    if pid != target.pid {
        return Err("off_target_window".into());
    }
    let mut h = probe::hwnd(root);
    if !owned_by(h, target, start_time) {
        return Err("off_target_window".into());
    }
    let screen = POINT {
        x: x.floor() as i32,
        y: y.floor() as i32,
    };
    let flags = CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT;
    for _ in 0..32 {
        let mut client = screen;
        // SAFETY: plain coordinate transform and child hit-test on a window owned by target.
        let child = unsafe {
            if !ScreenToClient(h, &mut client).as_bool() {
                break;
            }
            ChildWindowFromPointEx(h, client, flags)
        };
        if child.0.is_null() || child == h {
            break;
        }
        if !owned_by(child, target, start_time) {
            return Err("off_target_window".into());
        }
        h = child;
    }
    Ok((h, screen))
}

fn post(h: HWND, msg: u32, wparam: usize, lparam: isize) -> Result<(), String> {
    // SAFETY: PostMessageW copies the values; the window was checked to be the target's.
    unsafe { PostMessageW(Some(h), msg, WPARAM(wparam), LPARAM(lparam)) }.map_err(err("post"))
}

fn client_is_elevated() -> Option<bool> {
    static ELEVATED: OnceLock<Option<bool>> = OnceLock::new();
    *ELEVATED.get_or_init(|| probe::elevated(std::process::id()))
}

fn elevated_pid_name(pid: u32) -> Option<String> {
    if pid == 0 || pid == std::process::id() {
        return None;
    }
    if probe::elevated(pid) != Some(true) {
        return None;
    }
    let name = probe::image_path(pid)
        .and_then(|p| {
            std::path::Path::new(&p)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "an administrator window".into());
    Some(name)
}

fn elevated_owner_name(hwnd: HWND) -> Option<String> {
    if hwnd.0.is_null() {
        return None;
    }
    let pid = probe::window_owner_pid(hwnd);
    let pid = if pid != 0 { pid } else { probe::pid_of(hwnd) };
    elevated_pid_name(pid)
}

impl WinInput {
    fn resolve_key_hwnd(
        uia: Option<&IUIAutomation>,
        focus: &mut Option<HWND>,
        target: TargetBinding,
        last_clicked: Option<(TargetBinding, isize)>,
        reject_ambiguous: bool,
        start_time: StartTimeSource<'_>,
    ) -> Result<HWND, String> {
        if let Some(h) = *focus {
            return Ok(h);
        }
        let chosen = key_target(uia, target, last_clicked, start_time)?;
        if reject_ambiguous && matches!(chosen, winlist::KeyTarget::AmbiguousText(_)) {
            return Err("type_not_delivered: target window has multiple text fields; click one first".into());
        }
        Ok(*focus.insert(probe::hwnd(chosen.hwnd())))
    }

    /// The posted line `text` did not reach `rb`'s control, a document of a
    /// target behind another window (`background::replace_sel_fallback`): write
    /// it to that same control with a non-activating `EM_REPLACESEL` message
    /// (public #3454). Password, ownership, and read-only states are re-checked
    /// fail-closed right before the write; `Ok(None)` means no write started
    /// and the posted line's `NOT_DELIVERED` stands.
    fn write_replace_sel(
        uia: &IUIAutomation,
        rb: &BackgroundReadback,
        text: &str,
        target: TargetBinding,
    ) -> Result<Option<TypedCheck>, String> {
        let h = rb.hwnd;
        // SAFETY: read-only Win32/UIA checks run before one EM_REPLACESEL
        // message to the verified non-password text control of the bound
        // target; `wide` outlives `SendMessageTimeoutW`.
        unsafe {
            // A hung app answers no UIA call: its password state is unknown.
            if !IsWindow(Some(h)).as_bool() || !IsWindowEnabled(h).as_bool() || IsHungAppWindow(h).as_bool() {
                return Ok(None);
            }
            let el = &rb.element;
            let pid = el.CurrentProcessId().ok().map(|p| p as u32);
            let same_instance = owned_by(h, target, &probe::start_time)
                && pid == Some(target.pid)
                && probe::start_time(target.pid) == Some(target.start_time);
            let password = is_password_style(h)
                || uia_holds_password(Some(uia), h)
                || pid.is_none_or(|p| is_password_or_under(uia, el, p));
            let control_type = el.CurrentControlType().map(|c| c.0).unwrap_or(0);
            let text_control = is_text_control(h);
            // EM_REPLACESEL can bypass ES_READONLY on RichEdit controls, so
            // check both the Win32 style bit and UIA ValuePattern.IsReadOnly
            // (failing closed whenever read-only cannot be read).
            let uia_read_only = el
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .and_then(|p| p.CurrentIsReadOnly())
                .map(|b| b.as_bool())
                .unwrap_or(true);
            let read_only = (edit_style(h) & winlist::ES_READONLY) != 0 || uia_read_only;
            let field = background::ReplaceSelField {
                control_type,
                text_control,
                password,
                read_only,
                same_instance,
            };
            if background::replace_sel_refusal(&field).is_some() {
                return Ok(None);
            }
            let Some(wide) = background::replace_sel_utf16(text) else {
                return Ok(None);
            };
            let Some(before) = rb.read_snapshot(uia, target) else {
                return Ok(None);
            };
            let mut result = 0usize;
            let sent = SendMessageTimeoutW(
                h,
                background::EM_REPLACESEL,
                WPARAM(1),
                LPARAM(wide.as_ptr() as isize),
                SMTO_ABORTIFHUNG,
                background::SETTLE_TIMEOUT_MS,
                Some(&mut result),
            );
            if sent.0 == 0 {
                return Err("type_not_delivered: could not write the target control; \
                     look at a new screenshot before typing it again"
                    .to_string());
            }
            let observed = rb.read_after(uia, target);
            background::replace_sel_check(&before, text, observed.as_deref()).map(Some)
        }
    }

    fn background(&mut self, events: &[PlannedEvent], target: TargetBinding) -> Result<&'static str, String> {
        if client_is_elevated() != Some(true)
            && let Some(app) = elevated_pid_name(target.pid)
        {
            return Err(format!(
                "uipi: {app} runs as administrator and blocks input from standard Freefall; \
                 act on it yourself or restart Freefall as administrator"
            ));
        }
        let msgs = background::messages(events)?;
        let expected = background::readback_target(events);
        let has_unicode = background::has_unicode_text(events);
        // Only a click or double line names the window keys go to next, as
        // the core's `clicked` (a drag, hold or scroll leaves it).
        let click_batch = background::is_click_batch(events);
        let takes_keys = msgs.iter().any(|m| matches!(m, Msg::Key { .. } | Msg::Char { .. }));
        let uia = if takes_keys { self.uia().cloned() } else { None };
        let uia = uia.as_ref();
        // Remembered only between pauses: after a sleep the target may have
        // exited and its pid been reused, so its start time is read again.
        let mut start_time = probe::memo_start_time();
        let mut focus: Option<HWND> = None;
        let mut readback: Option<BackgroundReadback> = None;
        // Set once the whole click has posted: a refused button-up leaves the
        // core's `clicked` where it was, so the key target stays too.
        let mut clicked_now: Option<isize> = None;

        // A line whose read-back cannot start is unverified (public #3454),
        // except on a password field, which is never read.
        let mut typed_check = None;
        if has_unicode && expected.is_some() {
            let h = Self::resolve_key_hwnd(uia, &mut focus, target, self.last_clicked, true, &start_time)?;
            match uia {
                Some(u) => match BackgroundReadback::begin_with_reason(u, h, target) {
                    Ok(rb) => readback = Some(rb),
                    Err(why) => typed_check = background::check_without_readback(why),
                },
                None => {
                    if !is_password_style(h) {
                        typed_check = background::check_without_readback(background::unverified::NO_UIA);
                    }
                }
            }
        }

        for m in msgs {
            match m {
                Msg::Mouse { msg, x, y, wparam } => {
                    let (h, screen) = target_window_at(target, x, y, &start_time)?;
                    if matches!(
                        msg,
                        background::WM_LBUTTONDOWN | background::WM_RBUTTONDOWN | background::WM_MBUTTONDOWN
                    ) {
                        if click_batch {
                            clicked_now = Some(h.0 as isize);
                        }
                        focus = None;
                    }
                    let mut client = screen;
                    // SAFETY: valid window and out pointer.
                    unsafe {
                        let _ = ScreenToClient(h, &mut client);
                    }
                    post(h, msg, wparam, background::point_lparam(client.x, client.y))?;
                }
                Msg::Wheel { msg, x, y, delta } => {
                    let (h, screen) = target_window_at(target, x, y, &start_time)?;
                    post(
                        h,
                        msg,
                        ((delta as u16) as usize) << 16,
                        background::point_lparam(screen.x, screen.y),
                    )?;
                }
                Msg::Key { msg, vk } => {
                    let h =
                        Self::resolve_key_hwnd(uia, &mut focus, target, self.last_clicked, has_unicode, &start_time)?;
                    // SAFETY: a pure mapping call.
                    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) };
                    let extended = keys::EXTENDED_VKS.contains(&vk);
                    post(h, msg, vk as usize, background::key_lparam(msg, scan, extended))?;
                }
                Msg::Char { unit } => {
                    let h = Self::resolve_key_hwnd(uia, &mut focus, target, self.last_clicked, true, &start_time)?;
                    post(h, background::WM_CHAR, unit as usize, 1)?;
                }
                Msg::Sleep { ms } => {
                    std::thread::sleep(Duration::from_millis(ms));
                    start_time = probe::memo_start_time();
                }
            }
        }

        if let Some(h) = clicked_now {
            self.last_clicked = Some((target, h));
        }
        if let (Some(expected), Some(rb), Some(u)) = (expected.as_deref(), readback, uia) {
            let posted = rb.verify_checked(u, target, expected);
            typed_check = Some(match posted {
                // Nothing arrived at a document behind another window: write
                // to that same control with EM_REPLACESEL instead (public #3454).
                Err(e)
                    if e == background::NOT_DELIVERED
                        && background::replace_sel_fallback(in_front(target, &start_time), rb.control_type) =>
                {
                    match Self::write_replace_sel(u, &rb, expected, target)? {
                        Some(check) => check,
                        None => return Err(e),
                    }
                }
                posted => posted?,
            });
        }
        self.typed_check = typed_check;
        Ok("pid-events")
    }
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
    // SAFETY: system metrics and the foreground window handle are plain reads.
    let (screen, front) = unsafe {
        (
            [
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            ],
            GetForegroundWindow(),
        )
    };
    // A Store app's input thread is its CoreWindow's, not the frame host's (#413).
    let input_win = if front.0.is_null() {
        front
    } else {
        probe::hwnd(probe::owner_of(front).1)
    };
    // SAFETY: querying the thread and keyboard layout of a window handle is a plain read.
    let layout = unsafe { GetKeyboardLayout(GetWindowThreadProcessId(input_win, None)) };
    (screen, layout)
}

fn layout_fn(layout: HKL) -> impl Fn(char) -> Option<i16> {
    move |c| {
        let mut units = [0u16; 2];
        // SAFETY: VkKeyScanExW is a pure lookup in the layout.
        (c.encode_utf16(&mut units).len() == 1).then(|| unsafe { VkKeyScanExW(units[0], layout) })
    }
}

impl WinInput {
    fn uia(&mut self) -> Option<&IUIAutomation> {
        if self.uia.is_none() {
            // SAFETY: COM (MTA) is initialized by win::init; failure only skips readback.
            // Prefer CUIAutomation8 / IUIAutomation2 so transaction and connection
            // timeouts stay bounded instead of blocking 20 s on a hung window.
            self.uia = unsafe {
                CoCreateInstance::<_, IUIAutomation2>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                    .ok()
                    .and_then(|uia2| {
                        let _ = uia2.SetTransactionTimeout(READBACK_UIA_TIMEOUT_MS);
                        let _ = uia2.SetConnectionTimeout(READBACK_UIA_TIMEOUT_MS);
                        uia2.cast::<IUIAutomation>().ok()
                    })
                    .or_else(|| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok())
            };
        }
        self.uia.as_ref()
    }

    fn begin_readback(&mut self, target: Option<TargetBinding>) -> Option<Readback> {
        if foreground_is_hung() {
            return None;
        }
        let uia = self.uia()?;
        // SAFETY: read-only UIA queries; password fields and other processes
        // in Private mode are refused before reading any value.
        let el = unsafe { uia.GetFocusedElement() }.ok()?;
        let pid = unsafe { el.CurrentProcessId() }.ok()? as u32;
        if let Some(t) = target
            && (pid != t.pid || probe::start_time(pid) != Some(t.start_time))
        {
            return None;
        }
        let control_type = unsafe { el.CurrentControlType() }.ok()?.0;
        if !keys::reads_back_control(control_type) || is_password_or_under(uia, &el, pid) {
            return None;
        }
        // Prefer TextPattern when supported (Notepad, RichEdit, XAML, browsers):
        // if it fails or exceeds the cap, skip rather than falling back to a
        // potentially truncated ValuePattern.
        if let Ok(tp) = unsafe { el.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) } {
            let (text, selection) = read_text_pattern(&tp)?;
            return Some(Readback {
                element: el,
                source: TextSource::TextPattern,
                before: keys::FieldSnapshot { text, selection },
            });
        }
        let text = read_value_pattern(&el)?;
        Some(Readback {
            element: el,
            source: TextSource::ValuePattern,
            before: keys::FieldSnapshot { text, selection: None },
        })
    }

    fn drive(&mut self, events: &[PlannedEvent], target: Option<TargetBinding>) -> Result<&'static str, String> {
        // SAFETY: GetAsyncKeyState only reads key state.
        keys::modifier_guard(
            &|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0,
            &keys::held_vks(&self.held),
        )?;
        let mut cursor_pos = POINT::default();
        // SAFETY: plain cursor position query.
        let cursor_start =
            unsafe { GetCursorPos(&mut cursor_pos).is_ok() }.then_some((cursor_pos.x as f64, cursor_pos.y as f64));
        if let Some(target) = target {
            // Private mode: the pointer and the keys stay on the bound app,
            // as in background mode. Checked before anything is sent, so
            // one start-time read per pid serves every point.
            let start_time = probe::memo_start_time();
            // SAFETY: plain read; result is checked before use.
            let front = unsafe { GetForegroundWindow() };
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
                    &start_time,
                )
            };
            keys::require_on_target(
                events,
                (cursor_pos.x as f64, cursor_pos.y as f64),
                &on_target,
                top_owned_by(front, target, &start_time),
            )?;
        }
        keys::require_not_elevated(
            events,
            (cursor_pos.x as f64, cursor_pos.y as f64),
            client_is_elevated(),
            &|x, y| {
                // SAFETY: plain read-only window hit-test at global physical coordinates.
                elevated_owner_name(unsafe {
                    WindowFromPoint(POINT {
                        x: x.floor() as i32,
                        y: y.floor() as i32,
                    })
                })
            },
            &|| {
                // SAFETY: plain read-only foreground window handle lookup.
                elevated_owner_name(unsafe { GetForegroundWindow() })
            },
        )?;
        let expected = keys::readback_target(events, &self.held);
        let readback = expected.as_deref().and_then(|_| self.begin_readback(target));
        let (screen, front_layout) = screen_and_layout();
        let layout = self.held_layout.unwrap_or(front_layout);
        // Checked again before each typed character after the first (#939
        // review) and between smooth-glide steps: Esc twice, Stop, and (when
        // enabled) user input stop immediately.
        let interrupt_on_input = self.controls.interrupt_on_input;
        let stop_flag = self.controls.stop.clone();
        let user_input = || {
            if interrupt_on_input {
                monitor::user_input_count()
            } else {
                monitor::signals().0
            }
        };
        let input_at_start = user_input();
        let (stops_at_start, takeovers_at_start) = monitor::signals();
        let raw_input_at_start = monitor::user_input_count();
        // SAFETY: GetAsyncKeyState only reads key state.
        let modifiers =
            |held: &Held| keys::modifier_guard(&|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0, &keys::held_vks(held));
        // SAFETY: a plain read.
        let front = || unsafe { GetForegroundWindow() }.0 as isize;
        // Never remembered: this runs between typed characters, and the
        // target may exit and its pid be reused partway through a line.
        let on_target = |w: isize| target.is_none_or(|t| owned_by(HWND(w as *mut _), t, &probe::start_time));
        let mut watch = keys::TypingWatch::new(&user_input, &modifiers, &front, &on_target);
        let glide = keys::GlideConfig {
            enabled: self.controls.smooth_pointer.load(Ordering::Relaxed),
            speed_factor: f64::from_bits(self.controls.cursor_speed_bits.load(Ordering::Relaxed)),
        };
        let allow_point = |x: f64, y: f64| -> bool {
            let Some(t) = target else {
                return true;
            };
            // SAFETY: plain query; Private mode only glides through pixels owned by target.
            owned_by(
                unsafe {
                    WindowFromPoint(POINT {
                        x: x.floor() as i32,
                        y: y.floor() as i32,
                    })
                },
                t,
                &probe::start_time,
            )
        };
        let driven = keys::drive_with_glide(
            events,
            screen,
            &layout_fn(layout),
            &mut self.held,
            cursor_start,
            glide,
            &allow_point,
            &mut send,
            &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
            &mut |ms, held| {
                std::thread::sleep(Duration::from_millis(ms));
                if stop_flag.as_ref().is_some_and(|s| s.load(Ordering::SeqCst)) {
                    return Err(INTERRUPTED.into());
                }
                watch.check(held)
            },
            &mut |ms, _held| {
                std::thread::sleep(Duration::from_millis(ms));
                if stop_flag.as_ref().is_some_and(|s| s.load(Ordering::SeqCst)) {
                    return Err(INTERRUPTED.into());
                }
                let (stops, takeovers) = monitor::signals();
                if stops == u64::MAX || stops != stops_at_start {
                    return Err(INTERRUPTED.into());
                }
                if interrupt_on_input
                    && (takeovers != takeovers_at_start || monitor::user_input_count() != raw_input_at_start)
                {
                    return Err(INTERRUPTED.into());
                }
                Ok(())
            },
        );
        self.held_layout = (!self.held.is_empty()).then_some(layout);
        driven?;
        // Verify that the typed text actually landed in the focused field when
        // UI Automation can read it (#939 / #1072).
        if let (Some(expected), Some(rb), Some(uia)) = (expected.as_deref(), readback, self.uia.as_ref()) {
            let deadline = Instant::now() + Duration::from_millis(READBACK_WALL_CAP_MS);
            keys::verify_typed(
                &rb.before,
                expected,
                &mut || {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    let count = user_input();
                    if count == u64::MAX || count != input_at_start {
                        return None;
                    }
                    rb.read_after(uia, target)
                },
                &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
            )?;
        }
        Ok("hid-events")
    }
}

impl Input for WinInput {
    fn name(&self) -> &'static str {
        "win32"
    }

    fn take_typed_check(&mut self) -> Option<TypedCheck> {
        self.typed_check.take()
    }

    fn pointer(&self) -> Option<Point> {
        let mut p = POINT::default();
        // SAFETY: a valid out pointer. Per-monitor DPI aware: physical pixels.
        unsafe { GetCursorPos(&mut p) }.ok()?;
        Some(Point {
            x: p.x as f64,
            y: p.y as f64,
        })
    }

    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        self.typed_check = None;
        match mode {
            Mode::Background => self.background(events, target.ok_or("no_target_app")?),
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

    fn frame_sent(&mut self, seq: u32, oldest_kept: u32) {
        self.frame_layouts.sent(seq, oldest_kept, layout_now());
    }

    fn check_frame(&mut self, seq: u32, events: &[PlannedEvent]) -> Result<(), String> {
        let dragging = self.held.names().iter().any(|n| n.starts_with("mouse_"));
        self.frame_layouts.check(seq, events, dragging, layout_now)
    }

    fn open(&mut self, target: &str, mode: Mode, private_target: Option<TargetBinding>) -> Result<OpenOutcome, String> {
        let search_engine =
            crate::ui::store::FileSearchEngine::from_u8(self.controls.file_search.load(Ordering::Relaxed));
        open_target_windows(
            target,
            mode,
            private_target,
            search_engine,
            self.controls.stop.as_deref(),
            self.controls.interrupt_on_input,
        )
    }

    fn copy_png(&mut self, png_b64: &str) -> Result<&'static str, String> {
        let bytes = decode_base64(png_b64).ok_or("bad_command: invalid base64 png")?;
        copy_png_to_clipboard(&bytes)?;
        Ok("noop")
    }
}

struct OpenAbort<'a> {
    stop: Option<&'a AtomicBool>,
    stops_at_start: u64,
    input_at_start: u64,
    interrupt_on_input: bool,
}

impl OpenAbort<'_> {
    fn check(&self) -> Result<(), String> {
        if self.stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err(INTERRUPTED.into());
        }
        let (stops, _) = monitor::signals();
        if stops == u64::MAX || stops != self.stops_at_start {
            return Err(INTERRUPTED.into());
        }
        let count = monitor::user_input_count();
        if count == u64::MAX {
            return Err(INTERRUPTED.into());
        }
        if self.interrupt_on_input && count != self.input_at_start {
            return Err(INTERRUPTED.into());
        }
        Ok(())
    }
}

fn open_target_windows(
    name: &str,
    mode: Mode,
    private_target: Option<TargetBinding>,
    search_engine: crate::ui::store::FileSearchEngine,
    stop: Option<&AtomicBool>,
    interrupt_on_input: bool,
) -> Result<OpenOutcome, String> {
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

    let (stops_at_start, _) = monitor::signals();
    let abort = OpenAbort {
        stop,
        stops_at_start,
        input_at_start: monitor::user_input_count(),
        interrupt_on_input: bring_front && interrupt_on_input,
    };
    abort.check()?;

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
            sleep_interruptible(Duration::from_millis(200), &abort)?;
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
            sleep_interruptible(Duration::from_millis(200), &abort)?;
            Ok(OpenOutcome {
                via: "shell",
                kind: Some("folder"),
                opened_app: None,
            })
        }
        OpenTarget::SystemUri(uri) => {
            if private_target.is_some() {
                return Err("off_target_app".into());
            }
            if !shell_open(w!("open"), &uri) {
                return Err(format!("open_failed: could not open system settings {uri}"));
            }
            sleep_interruptible(Duration::from_millis(200), &abort)?;
            Ok(OpenOutcome {
                via: "shell",
                kind: Some("app"),
                opened_app: None,
            })
        }
        OpenTarget::FileSearch(query) => {
            if private_target.is_some() {
                return Err("off_target_app".into());
            }
            use crate::ui::store::FileSearchEngine;
            let try_everything = matches!(search_engine, FileSearchEngine::Auto | FileSearchEngine::Everything);
            if try_everything
                && let Some(exe) = find_everything_exe()
                && std::process::Command::new(&exe).args(["-s", &query]).spawn().is_ok()
            {
                sleep_interruptible(Duration::from_millis(200), &abort)?;
                return Ok(OpenOutcome {
                    via: "shell",
                    kind: Some("folder"),
                    opened_app: Some("Everything".into()),
                });
            }
            if search_engine == FileSearchEngine::BuiltIn {
                let roots = [home.join("Desktop"), home.join("Documents"), home.join("Downloads")];
                let matches = open_target::builtin_file_search(&query, &roots, 4, 2500, 10);
                if let Some(first) = matches.first() {
                    let explorer = std::env::var_os("SystemRoot")
                        .map(std::path::PathBuf::from)
                        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
                        .join("explorer.exe");
                    let target = first.to_string_lossy();
                    if std::process::Command::new(&explorer)
                        .args(["/select,", target.as_ref()])
                        .spawn()
                        .is_ok()
                    {
                        sleep_interruptible(Duration::from_millis(200), &abort)?;
                        return Ok(OpenOutcome {
                            via: "shell",
                            kind: Some("folder"),
                            opened_app: Some("explorer".into()),
                        });
                    }
                }
            }
            let uri = open_target::explorer_search_uri(&query, Some(&home));
            if !shell_open(w!("open"), &uri) {
                return Err(format!("open_failed: could not search files for {query:?}"));
            }
            sleep_interruptible(Duration::from_millis(200), &abort)?;
            Ok(OpenOutcome {
                via: "shell",
                kind: Some("folder"),
                opened_app: Some("explorer".into()),
            })
        }
        OpenTarget::App(raw_app) => {
            // Apply optional user aliases (`%APPDATA%\Freefall\app_aliases.json`) outside Private mode.
            let app = if private_target.is_none() {
                load_user_app_aliases()
                    .and_then(|aliases| open_target::resolve_app_alias(&raw_app, &aliases))
                    .unwrap_or(raw_app)
            } else {
                raw_app
            };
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
                    sleep_interruptible(Duration::from_millis(120), &abort)?;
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
                let matched = wait_for_launched_window(&query, before_fg, bring_front, &abort, &pe_names)?;
                return Ok(OpenOutcome {
                    via: "shell",
                    kind: Some("app"),
                    opened_app: bring_front
                        .then(|| matched.as_deref().and_then(app_display_name))
                        .flatten(),
                });
            }

            let query_names = open_target::discovery_queries(&app, private_target.is_none());

            // Layer 2a: Fast-path running-window match (direct name + cross-lingual/system aliases)
            // without touching Start Menu, Desktop, Registry, or PE files.
            let fast_query = winlist::AppWindowQuery {
                exe_names: open_target::running_exe_candidates_for_queries(&query_names, None, None),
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
            let shortcut = find_shortcut_any(&query_names);
            let lnk_info = shortcut.as_ref().and_then(|(_, p)| resolve_shortcut_info(p));
            let expanded_lnk_target = lnk_info
                .as_ref()
                .map(|i| open_target::expand_env_vars(&i.target, &|k| std::env::var(k).ok()));
            let app_paths_exe = if shortcut.is_none() || expanded_lnk_target.is_none() {
                query_names
                    .iter()
                    .find_map(|q| find_app_paths_exe(q))
                    .map(|p| p.to_string_lossy().into_owned())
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
            let mut display_names = query_names.clone();
            if let Some((stem, _)) = &shortcut
                && !display_names.iter().any(|existing| existing.eq_ignore_ascii_case(stem))
            {
                display_names.push(stem.clone());
            }
            let full_query = winlist::AppWindowQuery {
                exe_names: open_target::running_exe_candidates_for_queries(
                    &query_names,
                    lnk_info.as_ref(),
                    app_paths_exe.as_deref(),
                ),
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
            if !launched {
                let fallback_exe = app_paths_exe.clone().or_else(|| {
                    query_names
                        .iter()
                        .find_map(|q| find_app_paths_exe(q))
                        .map(|p| p.to_string_lossy().into_owned())
                });
                if let Some(exe) = fallback_exe
                    && shell_open(w!("open"), &exe)
                {
                    launched = true;
                }
            }
            if !launched
                && let Some(exe) = query_names.iter().find_map(|q| open_target::builtin_windows_app(q))
                && shell_open(w!("open"), exe)
            {
                launched = true;
            }
            if !launched {
                return Err(format!("open_not_found: app {app:?} not found"));
            }

            let matched = wait_for_launched_window(&full_query, before_fg, bring_front, &abort, &pe_names)?;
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

fn sleep_interruptible(duration: Duration, abort: &OpenAbort<'_>) -> Result<(), String> {
    let deadline = Instant::now() + duration;
    loop {
        abort.check()?;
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
    abort: &OpenAbort<'_>,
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
        abort.check()?;
        let raws = probe::raw_windows();
        let start_memo = probe::memo_start_time();
        if let Some(found) = winlist::find_app_window(&raws, query, &probe::image_path, &start_memo, pe_names) {
            if bring_front {
                bring_window_to_front(probe::hwnd(found.hwnd), found.iconic);
            }
            sleep_interruptible(Duration::from_millis(180), abort)?;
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
                    sleep_interruptible(Duration::from_millis(180), abort)?;
                    return Ok(None);
                }
            }
        }
        sleep_interruptible(Duration::from_millis(50), abort)?;
    }
    Ok(None)
}

fn read_pe_version_names(path: &str) -> Vec<String> {
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    crate::open_target::pe_version_names(&mut file)
}

fn find_everything_exe() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    if let Some(p) = find_app_paths_exe("Everything.exe") {
        return Some(p);
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    for env_key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(base) = std::env::var_os(env_key).map(PathBuf::from) {
            candidates.push(base.join("Everything").join("Everything.exe"));
            candidates.push(base.join("Everything 1.5a").join("Everything64.exe"));
            candidates.push(base.join("Everything 1.5a").join("Everything.exe"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn load_user_app_aliases() -> Option<Vec<(String, String)>> {
    let path = std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)?
        .join("Freefall")
        .join("app_aliases.json");
    let meta = std::fs::metadata(&path).ok()?;
    if meta.len() > 64 * 1024 {
        return None;
    }
    let raw = std::fs::read_to_string(&path).ok()?;
    let parsed = crate::open_target::parse_app_aliases_json(&raw);
    (!parsed.is_empty()).then_some(parsed)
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

fn find_shortcut_any(queries: &[String]) -> Option<(String, std::path::PathBuf)> {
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
    if let Some(hit) = crate::open_target::pick_shortcut_any(&start_entries, queries) {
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
    crate::open_target::pick_shortcut_any(&desktop_entries, queries)
}

type Records = fn(&Held, keys::VirtualScreen, &dyn Fn(char) -> Option<i16>) -> Vec<keys::Record>;

impl WinInput {
    fn release_with(&mut self, records_for: Records) -> Result<Vec<String>, String> {
        if self.held.is_empty() {
            return Ok(Vec::new());
        }
        let names = self.held.names();
        let (screen, front_layout) = screen_and_layout();
        let layout = self.held_layout.take().unwrap_or(front_layout);
        let records = records_for(&self.held, screen, &layout_fn(layout));
        // Forget them either way: retrying a blocked release would only repeat.
        self.held.clear();
        if send(&records) < records.len() {
            return Err(format!("input: Windows blocked releasing {}", names.join(", ")));
        }
        Ok(names)
    }
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() || clean.len() % 4 != 0 {
        return None;
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    let mut pad_seen = false;
    for chunk in clean.chunks_exact(4) {
        if pad_seen {
            return None;
        }
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] == b'=' {
            if chunk[3] != b'=' {
                return None;
            }
            pad_seen = true;
        } else {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] == b'=' {
                pad_seen = true;
            } else {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Some(out)
}

fn copy_png_to_clipboard(png: &[u8]) -> Result<(), String> {
    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::Graphics::Gdi::{BI_RGB, BITMAPINFOHEADER};
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICImagingFactory, WICDecodeMetadataCacheOnLoad,
    };
    use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, STREAM_SEEK_SET};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    use windows::Win32::System::Ole::CF_DIB;
    use windows::core::w;

    let alloc_copy = |bytes: &[u8]| -> Option<HANDLE> {
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len()).ok()?;
            let ptr = GlobalLock(h);
            if ptr.is_null() {
                let _ = GlobalFree(Some(h));
                return None;
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
            let _ = GlobalUnlock(h);
            Some(HANDLE(h.0))
        }
    };

    // Optionally decode PNG -> bottom-up 32bpp CF_DIB via WIC for universal paste compatibility.
    let dib_bytes: Option<Vec<u8>> = (|| unsafe {
        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let stream = CreateStreamOnHGlobal(windows::Win32::Foundation::HGLOBAL::default(), true).ok()?;
        let mut written = 0u32;
        stream
            .Write(png.as_ptr().cast(), png.len() as u32, Some(&mut written))
            .ok()
            .ok()?;
        stream.Seek(0, STREAM_SEEK_SET, None).ok()?;
        let decoder = factory
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad)
            .ok()?;
        let frame = decoder.GetFrame(0).ok()?;
        let conv = factory.CreateFormatConverter().ok()?;
        conv.Initialize(
            &frame,
            &GUID_WICPixelFormat32bppBGRA,
            windows::Win32::Graphics::Imaging::WICBitmapDitherTypeNone,
            None,
            0.0,
            windows::Win32::Graphics::Imaging::WICBitmapPaletteTypeCustom,
        )
        .ok()?;
        let mut w_px = 0u32;
        let mut h_px = 0u32;
        conv.GetSize(&mut w_px, &mut h_px).ok()?;
        if w_px == 0 || h_px == 0 || (w_px as u64).saturating_mul(h_px as u64) > 16_000_000 {
            return None;
        }
        let stride = w_px.checked_mul(4)?;
        let row_len = stride as usize;
        let total = row_len.checked_mul(h_px as usize)?;
        let mut top_down = vec![0u8; total];
        conv.CopyPixels(std::ptr::null(), stride, &mut top_down).ok()?;
        // Standard Windows CF_DIB is bottom-up (positive biHeight) for maximum paste compatibility.
        let mut pixels = vec![0u8; total];
        for y in 0..(h_px as usize) {
            let src_y = (h_px as usize) - 1 - y;
            pixels[y * row_len..(y + 1) * row_len].copy_from_slice(&top_down[src_y * row_len..(src_y + 1) * row_len]);
        }
        let hdr = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w_px as i32,
            biHeight: h_px as i32,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: pixels.len() as u32,
            ..Default::default()
        };
        let mut out = Vec::with_capacity(size_of::<BITMAPINFOHEADER>() + pixels.len());
        let hdr_bytes = std::slice::from_raw_parts(
            &hdr as *const BITMAPINFOHEADER as *const u8,
            size_of::<BITMAPINFOHEADER>(),
        );
        out.extend_from_slice(hdr_bytes);
        out.extend_from_slice(&pixels);
        Some(out)
    })();

    // SAFETY: Win32 clipboard sequence; retry briefly if another app holds the clipboard.
    unsafe {
        let mut opened = false;
        let mut last_err = String::new();
        for _ in 0..5 {
            match OpenClipboard(None) {
                Ok(()) => {
                    opened = true;
                    break;
                }
                Err(e) => {
                    last_err = format!("clipboard: {e}");
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
        }
        if !opened {
            return Err(last_err);
        }
        let _ = EmptyClipboard();
        let mut wrote = false;
        let png_fmt = RegisterClipboardFormatW(w!("PNG"));
        if png_fmt != 0
            && let Some(h) = alloc_copy(png)
        {
            if SetClipboardData(png_fmt, Some(h)).is_ok() {
                wrote = true;
            } else {
                let _ = GlobalFree(Some(windows::Win32::Foundation::HGLOBAL(h.0)));
            }
        }
        if let Some(dib) = dib_bytes
            && let Some(h) = alloc_copy(&dib)
        {
            if SetClipboardData(CF_DIB.0 as u32, Some(h)).is_ok() {
                wrote = true;
            } else {
                let _ = GlobalFree(Some(windows::Win32::Foundation::HGLOBAL(h.0)));
            }
        }
        let _ = CloseClipboard();
        if !wrote {
            return Err("clipboard: could not write image".into());
        }
    }
    Ok(())
}
