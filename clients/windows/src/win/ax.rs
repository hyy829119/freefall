//! UI Automation on the bound target only: ElementFromHandleBuildCache on each
//! of the target's top-level windows with one cache request (control view,
//! subtree), then `uia::to_ax`. Field values are read afterwards for plain
//! text fields only; a password field, and anything under one, is never read.
//!
//! A Store app is read from its CoreWindow (winlist::owner), never from the
//! frame host that draws every Store app.
//!
//! Acting never touches the pointer: InvokePattern, TogglePattern,
//! SelectionItemPattern, ExpandCollapsePattern, ValuePattern.SetValue and
//! SetFocus on the element the session picked from the table, and as the last
//! press choice LegacyIAccessible DoDefaultAction (classic Win32 controls with
//! none of those patterns). One action is chosen in `uia::plan_act`; never a
//! password field.

use std::time::{Duration, Instant};

use freefall_client_core::backend::{Accessibility, AxAction, Focus};
use freefall_client_core::offthread::{LIMIT, NOT_ANSWERING, Permit};
use freefall_client_core::privacy::{AxNode, TargetBinding};
use freefall_client_core::protocol::AxElement;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VariantClear};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationCacheRequest, IUIAutomationCondition,
    IUIAutomationElement, IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationLegacyIAccessiblePattern, IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern,
    IUIAutomationTreeWalker, IUIAutomationValuePattern, TreeScope, TreeScope_Children, TreeScope_Descendants,
    TreeScope_Element, TreeScope_Subtree, UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId,
    UIA_ControlTypePropertyId, UIA_DataGridControlTypeId, UIA_E_TIMEOUT, UIA_ExpandCollapsePatternId,
    UIA_HelpTextPropertyId, UIA_InvokePatternId, UIA_IsDialogPropertyId, UIA_IsEnabledPropertyId,
    UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId, UIA_IsTextPatternAvailablePropertyId,
    UIA_LegacyIAccessiblePatternId, UIA_ListControlTypeId, UIA_NamePropertyId, UIA_NativeWindowHandlePropertyId,
    UIA_PROPERTY_ID, UIA_ProcessIdPropertyId, UIA_SelectionItemPatternId, UIA_TableControlTypeId, UIA_TogglePatternId,
    UIA_TreeControlTypeId, UIA_ValuePatternId, UIA_WindowIsModalPropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GW_OWNER, GetForegroundWindow, GetWindow, GetWindowRect, IsHungAppWindow, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
    WM_GETTEXTLENGTH,
};
use windows::core::{BSTR, Interface};

use super::input::BackgroundReadback;
use super::probe;
use crate::background::{self, Msg};
use crate::uia::{self, FocusNode, Patterns, UiaAct, UiaElement, property};
use crate::winlist;

// The pure module's ids are the SDK's: checked when this compiles for Windows.
const _: () = {
    assert!(UIA_BoundingRectanglePropertyId.0 == property::BOUNDING_RECTANGLE);
    assert!(UIA_ProcessIdPropertyId.0 == property::PROCESS_ID);
    assert!(UIA_ControlTypePropertyId.0 == property::CONTROL_TYPE);
    assert!(UIA_NamePropertyId.0 == property::NAME);
    assert!(UIA_IsEnabledPropertyId.0 == property::IS_ENABLED);
    assert!(UIA_AutomationIdPropertyId.0 == property::AUTOMATION_ID);
    assert!(UIA_HelpTextPropertyId.0 == property::HELP_TEXT);
    assert!(UIA_IsPasswordPropertyId.0 == property::IS_PASSWORD);
    assert!(UIA_NativeWindowHandlePropertyId.0 == property::NATIVE_WINDOW_HANDLE);
    assert!(UIA_IsOffscreenPropertyId.0 == property::IS_OFFSCREEN);
    assert!(UIA_WindowIsModalPropertyId.0 == property::WINDOW_IS_MODAL);
    assert!(UIA_IsDialogPropertyId.0 == property::IS_DIALOG);
    assert!(UIA_IsTextPatternAvailablePropertyId.0 == uia::IS_TEXT_PATTERN_AVAILABLE);
    assert!(UIA_ListControlTypeId.0 == uia::control::LIST);
    assert!(UIA_TreeControlTypeId.0 == uia::control::TREE);
    assert!(UIA_DataGridControlTypeId.0 == uia::control::DATA_GRID);
    assert!(UIA_TableControlTypeId.0 == uia::control::TABLE);
};

/// Bounds of one bounded control-view walk (#1845): cap on-screen siblings per
/// container and total wall-clock time so huge DOMs/lists never stall a read
/// before limits run, while scrolled-down Win32 lists (#1591) still skip
/// off-screen rows on the provider side and reach visible rows at the bottom.
const MAX_VISIBLE_SIBLINGS: usize = 60;
const READ_BUDGET: Duration = Duration::from_millis(1200);

fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |e| format!("uia: {what}: {e}")
}

/// ES_MULTILINE: a classic Win32 edit that takes several lines.
const ES_MULTILINE: i32 = 0x0004;

/// Does the classic Win32 edit `hwnd` have ES_MULTILINE?
fn native_multiline(hwnd: isize) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GWL_STYLE, GetWindowLongW};
    // SAFETY: a plain style read; 0 for a window that is gone.
    hwnd != 0 && unsafe { GetWindowLongW(probe::hwnd(hwnd), GWL_STYLE) } & ES_MULTILINE != 0
}

/// A cached element of the target, walked one level at a time (`TreeScope_Element | TreeScope_Children`,
/// #1845) with off-screen pruning (`uia::read_subtree`, #1591), duplicate top-level root deduplication
/// (`all_roots`, #1451), and cooperative cancellation (`Permit`, #1782).
struct CachedElement<'a> {
    el: IUIAutomationElement,
    children_cached: bool,
    cache: &'a IUIAutomationCacheRequest,
    elem_cache: &'a IUIAutomationCacheRequest,
    on_screen_control_cond: &'a IUIAutomationCondition,
    permit: &'a Permit,
    deadline: Instant,
    current_root: isize,
    all_roots: &'a [isize],
}

impl<'a> uia::Cached for CachedElement<'a> {
    fn is_offscreen(&self) -> Option<bool> {
        // SAFETY: a cached read on an element from this thread's UIA client.
        unsafe { self.el.CachedIsOffscreen() }.ok().map(|b| b.as_bool())
    }

    fn is_password(&self) -> bool {
        // SAFETY: as above.
        unsafe { self.el.CachedIsPassword() }
            .map(|b| b.as_bool())
            .unwrap_or(true) // unknown: treat as secret
    }

    fn rect(&self) -> [i64; 4] {
        // SAFETY: as above.
        let r = unsafe { self.el.CachedBoundingRectangle() }.unwrap_or_default();
        [
            r.left as i64,
            r.top as i64,
            (r.right - r.left) as i64,
            (r.bottom - r.top) as i64,
        ]
    }

    fn children(&self) -> impl Iterator<Item = Self> {
        let mut out = Vec::new();
        if Instant::now() >= self.deadline || self.permit.wanted().is_err() {
            return out.into_iter();
        }
        // SAFETY: cached reads on an element from this thread's UIA client.
        let control_type = unsafe { self.el.CachedControlType() }.map(|c| c.0).unwrap_or(0);
        // Do not spend a COM round-trip expanding off-screen leaf controls
        // (such as thousands of scrolled-out Win32 ListBox rows in #1591);
        // off-screen containers (panes/groups/documents) still expand so
        // pinned visible controls inside them remain reachable.
        if !self.children_cached
            && self.is_offscreen() == Some(true)
            && matches!(
                control_type,
                uia::control::LIST_ITEM
                    | uia::control::TEXT
                    | uia::control::IMAGE
                    | uia::control::CHECK_BOX
                    | uia::control::RADIO_BUTTON
            )
        {
            return out.into_iter();
        }
        let list = if self.children_cached {
            // SAFETY: reads the element's cached direct children in memory.
            unsafe { self.el.GetCachedChildren() }.ok()
        } else if uia::is_scroll_item_container(control_type) {
            // For large scrollable containers (ListBox, ListView, TreeView, DataGrid),
            // let UIA filter out `IsOffscreen == true` direct children on the provider
            // side so thousands of scrolled-out rows are never marshaled across COM
            // (#1591, #1845). Fall back to `BuildUpdatedCache` if the provider returns
            // zero matching children (e.g. an exotic provider that flags visible rows
            // as offscreen while still giving them on-screen bounding rects).
            // SAFETY: element, condition, and cache belong to this thread's UIA client.
            let filtered = unsafe {
                self.el
                    .FindAllBuildCache(TreeScope_Children, self.on_screen_control_cond, self.elem_cache)
            }
            .ok()
            .filter(|found| unsafe { found.Length() }.unwrap_or(0) > 0);
            if filtered.is_some() {
                filtered
            } else {
                // SAFETY: element and cache belong to this thread's UIA client.
                unsafe { self.el.BuildUpdatedCache(self.cache) }
                    .ok()
                    .and_then(|parent| unsafe { parent.GetCachedChildren() }.ok())
            }
        } else {
            // One-level cache update (`TreeScope_Element | TreeScope_Children`):
            // never pulls an unbounded subtree before limits run (#1845).
            // SAFETY: element and cache belong to this thread's UIA client.
            unsafe { self.el.BuildUpdatedCache(self.cache) }
                .ok()
                .and_then(|parent| unsafe { parent.GetCachedChildren() }.ok())
        };
        let Some(list) = list else {
            return out.into_iter();
        };
        // SAFETY: reads the already-fetched in-memory element array. Never abort
        // mid-scan on `self.deadline` once COM has already returned `list` (further
        // descendant COM round-trips are still bounded at the top of `children()`).
        let n = unsafe { list.Length() }.unwrap_or(0);
        let mut visible_seen = 0usize;
        for i in 0..n {
            if self.permit.wanted().is_err() {
                break;
            }
            let Ok(child) = (unsafe { list.GetElement(i) }) else {
                continue;
            };
            let native_hwnd = unsafe { child.CachedNativeWindowHandle() }
                .map(|h| h.0 as isize)
                .unwrap_or(0);
            if uia::is_duplicate_root(native_hwnd, self.current_root, self.all_roots) {
                continue;
            }
            let offscreen = unsafe { child.CachedIsOffscreen() }.ok().map(|b| b.as_bool());
            if offscreen != Some(true) {
                visible_seen += 1;
                if visible_seen > MAX_VISIBLE_SIBLINGS {
                    break;
                }
            }
            out.push(CachedElement {
                el: child,
                children_cached: false,
                cache: self.cache,
                elem_cache: self.elem_cache,
                on_screen_control_cond: self.on_screen_control_cond,
                permit: self.permit,
                deadline: self.deadline,
                current_root: self.current_root,
                all_roots: self.all_roots,
            });
        }
        out.into_iter()
    }
}

pub struct WinAx {
    /// Background mode (#747): focus-stealing UIA actions are refused.
    background: bool,
    permit: Permit,
    uia: IUIAutomation,
    walker: IUIAutomationTreeWalker,
    cache: IUIAutomationCacheRequest,
    elem_cache: IUIAutomationCacheRequest,
    on_screen_control_cond: IUIAutomationCondition,
    secure_cache: IUIAutomationCacheRequest,
    secure_cond: IUIAutomationCondition,
    /// Live elements of the last read, indexed by `UiaElement::handle`.
    store: Vec<IUIAutomationElement>,
    last: Vec<UiaElement>,
    /// DPI of the window being read (for `uia::looks_multiline`).
    dpi: u32,
    /// Last successful password-field scan: when, of which root handles, their rects.
    secure_scan: Option<(Instant, Vec<isize>, Vec<[f64; 4]>)>,
}

impl WinAx {
    pub fn new(background: bool, permit: Permit) -> Result<WinAx, String> {
        // SAFETY: COM is initialized (MTA) by win::init.
        unsafe {
            let uia2: IUIAutomation2 =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).map_err(err("CUIAutomation8"))?;
            // Bound UIA RPCs to the off-thread limit instead of Windows' 20 s
            // default so a wedged target releases this worker promptly (#1782).
            uia2.SetTransactionTimeout(LIMIT.as_millis() as u32)
                .map_err(err("time limit"))?;
            let _ = uia2.SetConnectionTimeout(LIMIT.as_millis() as u32);
            // UIA normally focuses the element before actions such as SetValue and Invoke.
            // Opt out in Background mode so pattern actions do not steal foreground focus (#2584).
            if background {
                uia2.SetAutoSetFocus(false).map_err(err("disable UIA auto-focus"))?;
                if uia2.AutoSetFocus().map_err(err("read UIA auto-focus"))?.as_bool() {
                    return Err("uia: automatic focus is still enabled in background mode".into());
                }
            }
            let uia: IUIAutomation = uia2.cast().map_err(err("IUIAutomation"))?;
            let walker = uia.ControlViewWalker().map_err(err("control view walker"))?;
            let control_view = uia.ControlViewCondition().map_err(err("control view"))?;
            let cache = uia.CreateCacheRequest().map_err(err("cache request"))?;
            let elem_cache = uia.CreateCacheRequest().map_err(err("element cache request"))?;
            for id in property::CACHED {
                cache.AddProperty(UIA_PROPERTY_ID(id)).map_err(err("cache property"))?;
                elem_cache
                    .AddProperty(UIA_PROPERTY_ID(id))
                    .map_err(err("element cache property"))?;
            }
            // Cache one level at a time (element + direct children, filtered by
            // control view) so huge subtrees never stall inside TreeScope_Subtree
            // before node, sibling, time, or user-cancel limits run (#1845).
            cache
                .SetTreeScope(TreeScope(TreeScope_Element.0 | TreeScope_Children.0))
                .map_err(err("tree scope"))?;
            cache.SetTreeFilter(&control_view).map_err(err("tree filter"))?;
            elem_cache
                .SetTreeScope(TreeScope_Element)
                .map_err(err("element tree scope"))?;
            elem_cache
                .SetTreeFilter(&control_view)
                .map_err(err("element tree filter"))?;
            let is_offscreen = uia
                .CreatePropertyCondition(UIA_IsOffscreenPropertyId, &VARIANT::from(true))
                .map_err(err("offscreen condition"))?;
            let not_offscreen = uia
                .CreateNotCondition(&is_offscreen)
                .map_err(err("not-offscreen condition"))?;
            let on_screen_control_cond = uia
                .CreateAndCondition(&control_view, &not_offscreen)
                .map_err(err("on-screen control condition"))?;
            let secure_cache = uia.CreateCacheRequest().map_err(err("secure cache request"))?;
            secure_cache
                .AddProperty(UIA_BoundingRectanglePropertyId)
                .map_err(err("secure cache property"))?;
            let is_password = uia
                .CreatePropertyCondition(UIA_IsPasswordPropertyId, &VARIANT::from(true))
                .map_err(err("password condition"))?;
            let on_screen = uia
                .CreatePropertyCondition(UIA_IsOffscreenPropertyId, &VARIANT::from(false))
                .map_err(err("on-screen condition"))?;
            let secure_cond = uia
                .CreateAndCondition(&is_password, &on_screen)
                .map_err(err("secure condition"))?;
            Ok(WinAx {
                background,
                permit,
                uia,
                walker,
                cache,
                elem_cache,
                on_screen_control_cond,
                secure_cache,
                secure_cond,
                store: Vec::new(),
                last: Vec::new(),
                dpi: 96,
                secure_scan: None,
            })
        }
    }

    /// One cached element to the pure struct; its value read only when allowed.
    fn read(&mut self, cached: &CachedElement<'_>, under_password: bool) -> UiaElement {
        let (is_password, rect) = (uia::Cached::is_password(cached), uia::Cached::rect(cached));
        let e = &cached.el;
        // SAFETY: cached reads on an element from this thread's UIA client.
        unsafe {
            let native_hwnd = e.CachedNativeWindowHandle().map(|h| h.0 as isize).unwrap_or(0);
            let control_type = e.CachedControlType().map(|c| c.0).unwrap_or(0); // unknown: "group", never listed as a control
            let multiline = control_type == uia::control::EDIT
                && uia::looks_multiline(native_multiline(native_hwnd), rect[3], self.dpi);
            // WindowPattern.IsModal: a window that is not modal, or anything
            // that is not a window, reads false (the property's default).
            let is_modal = control_type == uia::control::WINDOW
                && e.GetCachedPropertyValue(UIA_WindowIsModalPropertyId)
                    .is_ok_and(|mut v| {
                        let inner = &v.Anonymous.Anonymous;
                        let modal = inner.vt == VT_BOOL && inner.Anonymous.boolVal.0 != 0;
                        let _ = VariantClear(&mut v);
                        modal
                    });
            let mut out = UiaElement {
                handle: self.store.len(),
                control_type,
                name: e.CachedName().map(|s| s.to_string()).unwrap_or_default(),
                automation_id: e.CachedAutomationId().map(|s| s.to_string()).unwrap_or_default(),
                help_text: e.CachedHelpText().map(|s| s.to_string()).unwrap_or_default(),
                is_enabled: e.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(false),
                is_password,
                multiline,
                is_modal,
                process_id: e.CachedProcessId().unwrap_or(0) as u32,
                // Screen rect for now; mapped to frame pixels by `tree`.
                rect,
                ..Default::default()
            };
            self.store.push(e.clone());
            if uia::reads_value(control_type, is_password, under_password)
                && let Ok(p) = e.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                && let Ok(v) = p.CurrentValue()
            {
                out.value = Some(uia::clip_value(&v.to_string()));
            }
            out
        }
    }

    fn patterns(e: &IUIAutomationElement) -> Patterns {
        // SAFETY: pattern queries on a live element; failures mean "not supported".
        unsafe {
            Patterns {
                invoke: e
                    .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    .is_ok(),
                toggle: e
                    .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                    .is_ok(),
                selection_item: e
                    .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
                    .is_ok(),
                expand_collapse: e
                    .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
                    .is_ok(),
                value: e
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .is_ok(),
                default_action: e
                    .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
                    .and_then(|p| p.CurrentDefaultAction())
                    .is_ok_and(|a| !a.is_empty()),
            }
        }
    }
}

fn map_rects(e: &mut UiaElement, region: [f64; 4], frame: [u32; 2]) {
    let r = e.rect;
    e.rect = uia::frame_rect([r[0] as f64, r[1] as f64, r[2] as f64, r[3] as f64], region, frame);
    for c in &mut e.children {
        map_rects(c, region, frame);
    }
}

impl Accessibility for WinAx {
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        self.store.clear();
        self.last.clear();
        if probe::start_time(target.pid) != Some(target.start_time) {
            return Err("uia: the target app exited".into());
        }
        // Only the target's own top-level windows: no other process is read.
        // File Explorer's desktop and taskbars are left out (winlist::ax_windows).
        let windows = probe::windows();
        let classes: Vec<(isize, String)> = winlist::paint_order(&windows, target)
            .into_iter()
            .rev()
            .map(|(hwnd, _)| (hwnd, probe::class_name(probe::hwnd(hwnd))))
            .collect();
        let classes: Vec<(isize, &str)> = classes.iter().map(|(h, c)| (*h, c.as_str())).collect();
        let mut opened: Vec<(isize, isize, IUIAutomationElement)> = Vec::new();
        let deadline = Instant::now() + READ_BUDGET;
        for hwnd in winlist::ax_windows(&classes) {
            self.permit.wanted()?;
            if Instant::now() >= deadline {
                break;
            }
            // A Store app is read from its CoreWindow: the frame around it
            // belongs to the frame host, and to_ax drops other processes' nodes.
            let (pid, root) = probe::owner_of(probe::hwnd(hwnd));
            if pid != target.pid {
                continue; // changed owner between the list and the read
            }
            // Windows already calls it "not responding": do not wait for it (#1782).
            // SAFETY: a plain query on a window handle.
            if unsafe { IsHungAppWindow(probe::hwnd(root)) }.as_bool() {
                return Err(NOT_ANSWERING.into());
            }
            // SAFETY: a window of the target, checked just above.
            let el = match unsafe { self.uia.ElementFromHandleBuildCache(probe::hwnd(root), &self.cache) } {
                Ok(r) => r,
                Err(e) if e.code().0 as u32 == UIA_E_TIMEOUT => return Err(NOT_ANSWERING.into()),
                Err(_) => continue, // closed between the list and the read
            };
            opened.push((hwnd, root, el));
        }
        let mut all_roots: Vec<isize> = Vec::with_capacity(opened.len() * 2);
        for &(hwnd, root, _) in &opened {
            all_roots.push(root);
            if hwnd != root {
                all_roots.push(hwnd);
            }
        }
        let mut budget = uia::Budget::default();
        for (hwnd, root, el) in opened {
            self.permit.wanted()?;
            if self.store.len() >= uia::MAX_NODES || Instant::now() >= deadline {
                break;
            }
            // SAFETY: a plain DPI read of a live window (0 if it is gone).
            self.dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(probe::hwnd(hwnd)) };
            let cache = self.cache.clone();
            let elem_cache = self.elem_cache.clone();
            let on_screen_control_cond = self.on_screen_control_cond.clone();
            let permit = self.permit.clone();
            let root_el = CachedElement {
                el,
                children_cached: true,
                cache: &cache,
                elem_cache: &elem_cache,
                on_screen_control_cond: &on_screen_control_cond,
                permit: &permit,
                deadline,
                current_root: root,
                all_roots: &all_roots,
            };
            let mut read = |e: &CachedElement<'_>, under_password| self.read(e, under_password);
            let Some(mut e) = uia::read_subtree(&root_el, false, 0, None, &mut budget, &mut read) else {
                continue;
            };
            self.permit.wanted()?;
            // For uia::layer: a popup menu is a top-level window of its own,
            // and a dialog of another window has that window as its owner.
            e.top_level = true;
            // SAFETY: a window handle of the target; GetWindow only reads it.
            e.owned = unsafe { GetWindow(probe::hwnd(hwnd), GW_OWNER) }.is_ok_and(|o| !o.is_invalid());
            map_rects(&mut e, region, frame);
            self.last.push(e);
        }
        let start = probe::memo_start_time();
        Ok(self.last.iter().map(|e| uia::to_ax(e, &start)).collect())
    }

    fn secure_fields(&mut self, target: Option<TargetBinding>) -> Result<Vec<[f64; 4]>, String> {
        self.secure(target)
    }

    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String> {
        self.permit.wanted()?;
        let start = probe::memo_start_time();
        let found = uia::locate(&self.last, element, &start, target)
            .ok_or("stale_target")?
            .clone();
        let live = self.store.get(found.handle).ok_or("stale_target")?.clone();
        // Live fail-closed check before reading any value or invoking a pattern:
        // the target may have exited, recycled its HWND, or toggled password mode
        // since the cached table was built.
        if probe::start_time(target.pid) != Some(target.start_time) {
            return Err("stale_target".into());
        }
        // SAFETY: live read of process id and IsPassword only (never a value).
        let (live_pid, live_is_password) = unsafe {
            (
                live.CurrentProcessId().ok().map(|p| p as u32),
                live.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true),
            )
        };
        if live_pid != Some(target.pid) {
            return Err("stale_target".into());
        }
        let mut e = found;
        e.is_password |= live_is_password;
        e.patterns = Self::patterns(&live);
        // The current text, to append to (never read for a password field:
        // plan_act refuses those before anything is read or written).
        let current = if matches!(action, AxAction::Insert(_)) && !e.is_password {
            // SAFETY: ValuePattern on a live, non-password element of the target.
            unsafe {
                let p = live
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .ok();
                if let Some(p) = &p
                    && p.CurrentIsReadOnly().map(|b| b.as_bool()).unwrap_or(true)
                {
                    return Err("bad_command: the field is read-only".into());
                }
                p.and_then(|p| p.CurrentValue().ok()).map(|v| v.to_string())
            }
        } else {
            None
        };
        let act = uia::plan_act(&e, action, current.as_deref(), self.background)?;
        // The user may have stopped while the reads above waited for the app (#1782).
        self.permit.take()?;
        // Background: text for a classic edit control goes to the control's
        // own window as messages, which leave the foreground alone; SetValue
        // would bring the app to the front (#747, #1668).
        if self.background
            && let (UiaAct::SetValue(_), AxAction::Insert(text)) = (&act, action)
            && let Some(h) = edit_window(&live, target)
        {
            type_into(&self.uia, h, target, text)?;
            return Ok("ax-insert");
        }
        // SAFETY: pattern calls on a live element of the bound target.
        unsafe {
            match &act {
                UiaAct::Invoke => live
                    .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    .and_then(|p| p.Invoke()),
                UiaAct::Toggle => live
                    .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                    .and_then(|p| p.Toggle()),
                UiaAct::Select => live
                    .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
                    .and_then(|p| p.Select()),
                UiaAct::Expand => live
                    .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
                    .and_then(|p| p.Expand()),
                UiaAct::DefaultAction => live
                    .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(UIA_LegacyIAccessiblePatternId)
                    .and_then(|p| p.DoDefaultAction()),
                UiaAct::Focus => live.SetFocus(),
                UiaAct::SetValue(v) => live
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .and_then(|p| p.SetValue(&BSTR::from(v.as_str()))),
            }
        }
        .map_err(err("act"))?;
        Ok(act.via())
    }

    fn focus(&mut self, target: TargetBinding) -> Option<Focus> {
        self.permit.wanted().ok()?;
        if probe::start_time(target.pid) != Some(target.start_time) {
            return None;
        }
        // SAFETY: live reads on elements from this thread's UIA client. Only
        // elements of the target's process are read: the walk up stops at the
        // first element of another process (the desktop, a Store app's frame).
        unsafe {
            let own = |e: &IUIAutomationElement| e.CurrentProcessId().is_ok_and(|p| p as u32 == target.pid);
            let flag = |e: &IUIAutomationElement, id: i32| {
                e.GetCurrentPropertyValue(UIA_PROPERTY_ID(id))
                    .ok()
                    .and_then(|v| bool::try_from(&v).ok())
                    .unwrap_or(false)
            };
            let node = |e: &IUIAutomationElement| FocusNode {
                control_type: e.CurrentControlType().map(|c| c.0).unwrap_or(0),
                name: e.CurrentName().map(|s| s.to_string()).unwrap_or_default(),
                help_text: e.CurrentHelpText().map(|s| s.to_string()).unwrap_or_default(),
                class_name: e.CurrentClassName().map(|s| s.to_string()).unwrap_or_default(),
                is_password: e.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true), // unknown: treat as secret
                is_dialog: flag(e, property::IS_DIALOG),
                has_text_pattern: flag(e, uia::IS_TEXT_PATTERN_AVAILABLE),
            };
            let focused = self.uia.GetFocusedElement().ok()?;
            if !own(&focused) {
                return None;
            }
            let mut above: Vec<IUIAutomationElement> = Vec::new();
            let mut parent = self.walker.GetParentElement(&focused).ok();
            while let Some(p) = parent {
                self.permit.wanted().ok()?;
                if above.len() >= uia::FOCUS_DEPTH || !own(&p) {
                    break;
                }
                parent = self.walker.GetParentElement(&p).ok();
                above.push(p);
            }
            let nodes: Vec<FocusNode> = above.iter().map(node).collect();
            // The text in the dialog around it: its text elements, a bounded
            // read, never a password field's.
            let mut texts = Vec::new();
            if let Some(i) = uia::dialog_around(&nodes)
                && let Ok(is_text) = self
                    .uia
                    .CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(uia::control::TEXT))
                && let Ok(found) = above[i].FindAll(TreeScope_Descendants, &is_text)
            {
                for k in 0..found.Length().unwrap_or(0).min(uia::DIALOG_NODES as i32) {
                    self.permit.wanted().ok()?;
                    if let Ok(t) = found.GetElement(k)
                        && own(&t)
                        && !t.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true)
                        && let Ok(name) = t.CurrentName()
                    {
                        texts.push(name.to_string());
                    }
                }
            }
            Some(uia::focus_report(&node(&focused), &nodes, &texts))
        }
    }
}

fn rect_to_array(r: RECT) -> [f64; 4] {
    [
        r.left as f64,
        r.top as f64,
        (r.right - r.left) as f64,
        (r.bottom - r.top) as f64,
    ]
}

fn screen_rect(e: &IUIAutomationElement) -> Option<[f64; 4]> {
    // SAFETY: live read of an element's bounds only (never a value).
    unsafe { e.CurrentBoundingRectangle() }.ok().map(rect_to_array)
}

/// The element's own window, when it is a classic edit control of the target.
fn edit_window(e: &IUIAutomationElement, target: TargetBinding) -> Option<HWND> {
    // SAFETY: a property read on a live element; 0 means no window of its own.
    let h = unsafe { e.CurrentNativeWindowHandle() }.ok()?;
    (!h.0.is_null() && probe::pid_of(h) == target.pid && winlist::is_text_control_class(&probe::class_name(h)))
        .then_some(h)
}

/// One message, sent and waited for (so the text is in before the next
/// command runs), with a bound in case the app hangs.
fn send(h: HWND, msg: u32, wparam: usize, lparam: isize) -> Result<usize, String> {
    let mut out = 0usize;
    // SAFETY: plain values to a window of the target, checked by the caller;
    // no pointers are passed.
    let r = unsafe {
        SendMessageTimeoutW(
            h,
            msg,
            WPARAM(wparam),
            LPARAM(lparam),
            SMTO_ABORTIFHUNG,
            2000,
            Some(&mut out),
        )
    };
    if r.0 == 0 {
        return Err("uia: the text field did not answer".into());
    }
    Ok(out)
}

/// Appends `text`, as SetValue would: caret to the end, then the messages of
/// `background::sent_text`. The field is read back once the first plain
/// characters are in (`BackgroundReadback`), and a field that did not change
/// fails with `type_not_delivered` before the rest is sent.
fn type_into(uia: &IUIAutomation, h: HWND, target: TargetBinding, text: &str) -> Result<(), String> {
    const EM_SETSEL: u32 = 0x00B1;
    let send_text = |text: &str| -> Result<(), String> {
        for m in background::sent_text(text) {
            match m {
                Msg::Char { unit } => send(h, background::WM_CHAR, unit as usize, 1)?,
                Msg::Key { msg, vk } => send(h, msg, vk as usize, background::key_lparam(msg, 0, false))?,
                _ => return Err("bad_command: element text has no such key".into()),
            };
        }
        Ok(())
    };
    let end = send(h, WM_GETTEXTLENGTH, 0, 0)?;
    send(h, EM_SETSEL, end, end as isize)?;
    let Some((checked, rest)) = background::split_for_readback(text) else {
        return send_text(text);
    };
    let before = BackgroundReadback::begin(uia, h, target).map(BackgroundReadback::at_end);
    send_text(checked)?;
    if let Some(before) = before {
        before.verify(uia, target, checked)?;
    }
    send_text(rest)
}

impl WinAx {
    /// On-screen password field bounds under one root window handle in a single
    /// cached UIA round-trip. Any UIA error returns `Err(())` so the caller can
    /// fail closed for that window.
    fn read_window_secure(&self, root: isize) -> Result<Vec<[f64; 4]>, ()> {
        if self.permit.wanted().is_err() {
            return Err(());
        }
        // SAFETY: IsHungAppWindow reads window responsiveness without messaging the target.
        if unsafe { IsHungAppWindow(probe::hwnd(root)) }.as_bool() {
            return Err(());
        }
        // SAFETY: UIA queries on this thread's client; only IsPassword,
        // IsOffscreen, and BoundingRectangle are read.
        unsafe {
            let element = self.uia.ElementFromHandle(probe::hwnd(root)).map_err(|_| ())?;
            let found = element
                .FindAllBuildCache(TreeScope_Subtree, &self.secure_cond, &self.secure_cache)
                .map_err(|_| ())?;
            let n = found.Length().map_err(|_| ())?.max(0) as usize;
            let mut out = Vec::with_capacity(n.min(uia::SECURE_SCAN_LIMIT));
            for i in 0..n {
                if self.permit.wanted().is_err() {
                    return Err(());
                }
                if out.len() >= uia::SECURE_SCAN_LIMIT {
                    break;
                }
                let r = found
                    .GetElement(i as i32)
                    .and_then(|e| e.CachedBoundingRectangle())
                    .map(rect_to_array)
                    .map_err(|_| ())?;
                if uia::maskable(r) {
                    out.push(r);
                }
            }
            Ok(out)
        }
    }

    /// Password fields under `targets` (`(root_hwnd, fallback_window_rect)`):
    /// bounds only, at most `SECURE_SCAN_LIMIT`, reused for `SECURE_SCAN_TTL_MS`
    /// when every window scanned cleanly. An unreadable or timed-out window
    /// blacks out its whole rect for this frame and skips caching.
    fn scan_secure(&mut self, targets: Vec<(isize, Option<[f64; 4]>)>) -> Result<Vec<[f64; 4]>, String> {
        self.permit.wanted()?;
        let roots: Vec<isize> = targets.iter().map(|(root, _)| *root).collect();
        if let Some((at, of, rects)) = &self.secure_scan
            && *of == roots
            && at.elapsed() < Duration::from_millis(uia::SECURE_SCAN_TTL_MS)
        {
            return Ok(rects.clone());
        }
        let mut scans = Vec::with_capacity(targets.len());
        for (root, window_rect) in targets {
            self.permit.wanted()?;
            let fields = self.read_window_secure(root);
            // If the user cancelled mid-scan, propagate interruption instead of
            // blacking out remaining windows or polluting the cache.
            self.permit.wanted()?;
            scans.push(uia::WindowSecureScan { window_rect, fields });
        }
        let (rects, cacheable) = uia::collect_secure_rects(&scans);
        self.secure_scan = cacheable.then(|| (Instant::now(), roots, rects.clone()));
        Ok(rects)
    }

    /// See `Accessibility::secure_fields`.
    fn secure(&mut self, target: Option<TargetBinding>) -> Result<Vec<[f64; 4]>, String> {
        self.permit.wanted()?;
        // The focused element, whatever process it is in: fails closed.
        // SAFETY: live reads of IsPassword and the bounds, never a value.
        let focused = unsafe { self.uia.GetFocusedElement() }.ok().map(|e| uia::FocusedRead {
            is_password: unsafe { e.CurrentIsPassword() }.ok().map(|b| b.as_bool()),
            rect: screen_rect(&e),
        });
        let mut rects: Vec<[f64; 4]> = uia::focused_secure(focused.as_ref())?.into_iter().collect();
        // Other password fields: of the target's windows in Private mode, or
        // of the window in front on the full screen (resolving Store apps to
        // their CoreWindow in both modes).
        let targets: Vec<(isize, Option<[f64; 4]>)> = match target {
            Some(t) => winlist::paint_order(&probe::windows(), t)
                .into_iter()
                .filter_map(|(hwnd, rect)| {
                    let (pid, root) = probe::owner_of(probe::hwnd(hwnd));
                    (pid == t.pid && probe::start_time(pid) == Some(t.start_time)).then_some((root, Some(rect)))
                })
                .collect(),
            None => {
                // SAFETY: plain window queries; null handle means no window in front.
                let front = unsafe { GetForegroundWindow() };
                if front.0.is_null() {
                    Vec::new()
                } else {
                    let (_, root) = probe::owner_of(front);
                    let mut r = RECT::default();
                    let window_rect = unsafe { GetWindowRect(front, &mut r) }.ok().map(|()| rect_to_array(r));
                    vec![(root, window_rect)]
                }
            }
        };
        rects.extend(self.scan_secure(targets)?);
        Ok(rects)
    }
}

#[cfg(test)]
mod tests {
    use super::WinAx;
    use freefall_client_core::offthread::Permit;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::UI::Accessibility::IUIAutomation2;
    use windows::core::Interface;

    #[test]
    fn background_disables_automatic_focus_before_pattern_actions() {
        // SAFETY: initialize COM on this test thread and release the client before teardown.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            let ax = WinAx::new(true, Permit::default()).unwrap();
            let client = ax.uia.cast::<IUIAutomation2>().unwrap();
            assert!(!client.AutoSetFocus().unwrap().as_bool());
            drop(client);
            drop(ax);
            CoUninitialize();
        }
    }
}
