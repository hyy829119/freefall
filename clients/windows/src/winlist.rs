//! Top-level windows and process identity, pure: the real backend reads the
//! raw values with EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
//! IsIconic, DwmGetWindowAttribute (DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS),
//! GetClassNameW, EnumChildWindows (Store app frames only) and the process
//! image path, and hands them here. Process identity is pid plus creation
//! time (GetProcessTimes); a process counts as alive only while a zero-timeout
//! wait on its handle times out (win/probe.rs), never from its exit time.

use std::cell::RefCell;
use std::collections::HashMap;

use freefall_client_core::privacy::{TargetBinding, WindowInfo};

/// Remember `lookup(pid)` for one read, so a list of windows from a handful
/// of processes probes each process once.
pub fn memo_by_pid<T: Copy>(lookup: impl Fn(u32) -> T) -> impl Fn(u32) -> T {
    let seen = RefCell::new(HashMap::new());
    move |pid| *seen.borrow_mut().entry(pid).or_insert_with(|| lookup(pid))
}

/// Private mode keeps the display ids announced at startup. A new monitor
/// cannot take over an old id, even if Windows puts it in the same slot.
/// Full screen follows the current primary monitor (index zero) (#1289).
pub fn display_id(private_handles: Option<&[isize]>, index: usize, handle: isize) -> Option<u32> {
    let index = match private_handles {
        Some(initial) => initial.iter().position(|&h| h == handle)?,
        None => index,
    };
    Some(index as u32 + 1)
}

/// Which monitor streams a re-enumerated layout invalidates (#748), pure:
/// a stream (keyed by -(display index + 1)) survives only when its monitor
/// still exists at the same index with the same handle and rect. Handles
/// and rects arrive as plain values so this runs on any OS; the Windows
/// backend maps its HMONITOR/RECT pairs in and drops the returned keys.
pub fn stale_monitor_keys(old: &[(isize, [i32; 4])], new: &[(isize, [i32; 4])]) -> Vec<isize> {
    let mut stale = Vec::new();
    for (i, (handle, rect)) in old.iter().enumerate() {
        let survives = new.get(i).is_some_and(|(h, r)| h == handle && r == rect);
        if !survives {
            stale.push(-((i as isize) + 1));
        }
    }
    stale
}

/// A FILETIME (100 ns ticks since 1601) as one number: the process creation
/// time that pins a pid to one process instance.
pub fn filetime(low: u32, high: u32) -> u64 {
    ((high as u64) << 32) | low as u64
}

/// One top-level window as EnumWindows reports it, in z-order (topmost first).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawWindow {
    /// HWND as an integer, so this stays OS-neutral.
    pub hwnd: isize,
    pub pid: u32,
    pub visible: bool,
    /// DWMWA_CLOAKED: on another virtual desktop, or a suspended UWP frame.
    pub cloaked: bool,
    pub iconic: bool,
    /// WS_EX_TOOLWINDOW without WS_EX_APPWINDOW (tooltips, floating palettes
    /// still count: they are the app's pixels; only invisible ones are dropped).
    pub tool: bool,
    /// DWMWA_EXTENDED_FRAME_BOUNDS: `[left, top, right, bottom]` in physical
    /// pixels, without the invisible resize borders.
    pub bounds: [i32; 4],
    /// GetClassNameW.
    pub class: String,
    /// A Store app frame's child windows as (class, pid, hwnd); empty otherwise.
    pub hosted: Vec<(String, u32, isize)>,
    /// The window's own process image is ApplicationFrameHost.exe (read only
    /// for windows of FRAME_HOST_CLASS).
    pub frame_host: bool,
    /// WS_EX_LAYERED or WS_EX_TRANSPARENT: may be see-through, so it never
    /// counts as covering a password manager window behind it.
    pub see_through: bool,
    /// GetWindowDisplayAffinity is not WDA_NONE (or unreadable): excluded from
    /// screen capture, so whatever is behind it remains visible in frames.
    pub excluded_from_capture: bool,
}

/// The frame every Store (UWP) app is drawn in. It belongs to
/// ApplicationFrameHost.exe, which all Store apps share.
pub const FRAME_HOST_CLASS: &str = "ApplicationFrameWindow";
/// The Store app's own window inside that frame, owned by the app's process.
pub const CORE_WINDOW_CLASS: &str = "Windows.UI.Core.CoreWindow";
/// The process that draws every Store app frame.
pub const FRAME_HOST_IMAGE: &str = "ApplicationFrameHost.exe";

/// Top-level windows of the Windows shell that explorer.exe owns besides its
/// folder windows: the desktop (Progman, WorkerW), the taskbars, and the
/// desktop window's own class.
pub const SHELL_CLASSES: [&str; 5] = [
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "#32769",
];

/// The window class is one of the shell's desktop or taskbar windows.
pub fn is_shell_window(class: &str) -> bool {
    SHELL_CLASSES.contains(&class)
}

/// Window classes of a File Explorer folder window.
pub const FOLDER_CLASSES: [&str; 2] = ["CabinetWClass", "ExploreWClass"];

/// Win32 edit-control style flags checked so background typing never targets
/// a password field or read-only display box.
pub const ES_PASSWORD: u32 = 0x0020;
pub const ES_READONLY: u32 = 0x0800;

/// True for classic Win32 `Edit` and `RichEdit*` controls (including Windows 11
/// Notepad's `RichEditD2DPT`).
pub fn is_text_control_class(class: &str) -> bool {
    let lower = class.to_ascii_lowercase();
    lower == "edit" || lower.starts_with("richedit")
}

/// The windows UI Automation reads for a target, from its windows as
/// (hwnd, class) in the order given. File Explorer owns the desktop and the
/// taskbars too; reading those returns the desktop icons instead of the open
/// folder, so while the target has a folder window the shell's windows (and
/// any window whose class could not be read) are left out. Without a folder
/// window nothing changes, for File Explorer and every other app.
pub fn ax_windows(windows: &[(isize, &str)]) -> Vec<isize> {
    let folder = windows.iter().any(|(_, class)| FOLDER_CLASSES.contains(class));
    windows
        .iter()
        .filter(|(_, class)| !folder || !(class.is_empty() || is_shell_window(class)))
        .map(|(h, _)| *h)
        .collect()
}

/// Filter `paint_order` with [`ax_windows`] so Private File Explorer prefers
/// its folder window over desktop/taskbar shell windows (public #3285).
pub fn shared_windows(order: Vec<(isize, [f64; 4])>, class: impl Fn(isize) -> String) -> Vec<(isize, [f64; 4])> {
    let classes: Vec<(isize, String)> = order.iter().map(|(h, _)| (*h, class(*h))).collect();
    let named: Vec<(isize, &str)> = classes.iter().map(|(h, c)| (*h, c.as_str())).collect();
    let keep = ax_windows(&named);
    order.into_iter().filter(|(h, _)| keep.contains(h)).collect()
}

/// The image path names the Store frame host (any folder, any case).
pub fn is_frame_host_image(image_path: &str) -> bool {
    image_path
        .rsplit(['\\', '/'])
        .next()
        .is_some_and(|f| f.eq_ignore_ascii_case(FRAME_HOST_IMAGE))
}

/// The app process a top-level window belongs to, and the window UI
/// Automation starts from. A Store app frame is attributed to the app's own
/// process through its CoreWindow child, so binding Calculator never binds
/// the frame host that draws every Store app. Only a window whose class is
/// the frame's *and* whose process is ApplicationFrameHost.exe is
/// re-attributed: any other program can register that class name. A frame
/// without that child (the app is suspended) stays with the frame host and
/// never matches a Store app target. (From public #75 by Kaviraj19.)
pub fn owner(w: &RawWindow) -> (u32, isize) {
    if w.class == FRAME_HOST_CLASS && w.frame_host {
        // During a transition, picking the first CoreWindow can bind a different
        // app as the enumeration order changes. Wait for one unambiguous owner (#1905).
        let mut candidates = w
            .hosted
            .iter()
            .filter(|(class, pid, _)| class == CORE_WINDOW_CLASS && *pid != w.pid);
        if let (Some((_, pid, hwnd)), None) = (candidates.next(), candidates.next())
            && *pid != 0
            && *hwnd != 0
        {
            return (*pid, *hwnd);
        }
    }
    (w.pid, w.hwnd)
}

/// The owning app process of a window (top-level or child) whose own process
/// is `pid` and whose top-level ancestor is `root`. A Store app's
/// `ApplicationFrameWindow` and its frame-host children (such as
/// `ApplicationFrameTitleBarWindow`) share `root.pid`
/// (`ApplicationFrameHost.exe`) and are attributed to the hosted
/// `CoreWindow`'s process through [`owner`]. Any other window (including a
/// child from another process) keeps its own `pid` (#413).
pub fn window_owner_pid(pid: u32, root: &RawWindow) -> u32 {
    if pid == root.pid { owner(root).0 } else { pid }
}

impl RawWindow {
    pub fn on_screen(&self) -> bool {
        self.visible
            && !self.cloaked
            && !self.iconic
            && self.bounds[2] > self.bounds[0]
            && self.bounds[3] > self.bounds[1]
    }
    pub fn rect(&self) -> [f64; 4] {
        let [l, t, r, b] = self.bounds;
        [l as f64, t as f64, (r - l) as f64, (b - t) as f64]
    }
}

/// Visible windows (not cloaked, not minimized) with their owning app
/// instance; windows whose process start time cannot be read are left out
/// (they can never match a binding), and so are the shell's surfaces
/// ([`SHELL_CLASSES`]) (#891). Order kept: topmost first.
pub fn window_infos(raws: &[RawWindow], start_time: &dyn Fn(u32) -> Option<u64>) -> Vec<(isize, WindowInfo)> {
    raws.iter()
        .filter(|w| w.visible && !is_shell_window(&w.class))
        .filter_map(|w| {
            let (pid, _) = owner(w);
            let start_time = start_time(pid)?;
            Some((
                w.hwnd,
                WindowInfo {
                    owner: TargetBinding { pid, start_time },
                    rect: w.rect(),
                    on_screen: w.on_screen(),
                },
            ))
        })
        .collect()
}

/// Known desktop password manager executable stems (lowercase, without `.exe`).
const PASSWORD_MANAGER_STEMS: &[&str] = &[
    "1password",
    "1password7",
    "1password8",
    "1password-gui",
    "1password-browser-support",
    "bitwarden",
    "keepass",
    "keepassxc",
    "keepassx",
    "dashlane",
    "lastpass",
    "proton pass",
    "protonpass",
    "enpass",
    "nordpass",
    "roboform",
    "passeditor",
    "keeper",
    "keeperpasswordmanager",
    "yubioath-desktop",
    "yubico authenticator",
    "authy desktop",
    "ente_auth",
    "credwiz",
    "credentialuibroker",
];

/// Host executables that can host Windows's built-in Credential Manager window.
const CREDENTIAL_MANAGER_HOSTS: &[&str] = &["explorer", "control", "rundll32", "mmc"];

/// Upper bound on split strips per password manager window; exceeding it falls
/// back to the bounding box of remaining strips (fail-closed, bounded memory).
const MAX_EXPOSED_PIECES: usize = 64;

fn image_stem(image_path: &str) -> String {
    let base = image_path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(image_path)
        .trim()
        .to_ascii_lowercase();
    base.strip_suffix(".exe").unwrap_or(&base).to_string()
}

/// Whether `image_path` is a Windows host process whose window title must be
/// inspected to distinguish Credential Manager from ordinary windows.
pub fn is_credential_manager_host(image_path: &str) -> bool {
    let stem = image_stem(image_path);
    !stem.is_empty() && CREDENTIAL_MANAGER_HOSTS.contains(&stem.as_str())
}

/// Whether a top-level window belongs to a desktop password manager or the
/// Windows Credential Manager (matched by executable image name so browser tabs
/// mentioning a password manager are never false-positively blacked out).
pub fn is_password_manager(image_path: &str, title: &str) -> bool {
    let stem = image_stem(image_path);
    if stem.is_empty() {
        return false;
    }
    if PASSWORD_MANAGER_STEMS.contains(&stem.as_str()) {
        return true;
    }
    if CREDENTIAL_MANAGER_HOSTS.contains(&stem.as_str()) {
        let low = title.trim().to_ascii_lowercase();
        if low.contains("credential manager") || title.contains("凭据管理器") || title.contains("憑據管理員")
        {
            return true;
        }
    }
    false
}

fn bounding_box(rects: &[[f64; 4]]) -> [f64; 4] {
    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    for r in rects {
        x0 = x0.min(r[0]);
        y0 = y0.min(r[1]);
        x1 = x1.max(r[0] + r[2]);
        y1 = y1.max(r[1] + r[3]);
    }
    [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
}

/// Subtract an opaque occluding rectangle `cover` (`[x, y, w, h]`) from `base`,
/// returning 0..=4 non-empty exposed strips of `base`.
fn subtract_rect(base: [f64; 4], cover: [f64; 4]) -> Vec<[f64; 4]> {
    let (bx0, by0, bx1, by1) = (base[0], base[1], base[0] + base[2], base[1] + base[3]);
    let (cx0, cy0, cx1, cy1) = (cover[0], cover[1], cover[0] + cover[2], cover[1] + cover[3]);
    let ix0 = bx0.max(cx0);
    let iy0 = by0.max(cy0);
    let ix1 = bx1.min(cx1);
    let iy1 = by1.min(cy1);
    if ix1 <= ix0 || iy1 <= iy0 {
        return vec![base];
    }
    let mut out = Vec::with_capacity(4);
    // Top strip
    if iy0 > by0 {
        out.push([bx0, by0, bx1 - bx0, iy0 - by0]);
    }
    // Bottom strip
    if by1 > iy1 {
        out.push([bx0, iy1, bx1 - bx0, by1 - iy1]);
    }
    // Left strip between iy0..iy1
    if ix0 > bx0 {
        out.push([bx0, iy0, ix0 - bx0, iy1 - iy0]);
    }
    // Right strip between iy0..iy1
    if bx1 > ix1 {
        out.push([ix1, iy0, bx1 - ix1, iy1 - iy0]);
    }
    out
}

/// Exposed screen rectangles (`[x, y, w, h]`) of on-screen password manager
/// windows, subtracting opaque captured windows in front of them (topmost-first
/// z-order). See-through (`WS_EX_LAYERED` / `WS_EX_TRANSPARENT`) and
/// capture-excluded (`WDA_EXCLUDEFROMCAPTURE`) windows never count as covering a vault.
pub fn password_manager_rects(
    raws: &[RawWindow],
    exe: &dyn Fn(u32) -> Option<String>,
    title: &dyn Fn(isize) -> String,
) -> Vec<[f64; 4]> {
    let mut occluders: Vec<[f64; 4]> = Vec::new();
    let mut masked: Vec<[f64; 4]> = Vec::new();
    for w in raws {
        if !w.on_screen() {
            continue;
        }
        let (pid, _) = owner(w);
        let img = exe(pid).unwrap_or_default();
        let rect = w.rect();
        // Only query the window title (`GetWindowTextW`) for non-shell Credential
        // Manager hosts; dedicated password managers match by executable alone.
        let win_title = if !is_shell_window(&w.class) && is_credential_manager_host(&img) {
            title(w.hwnd)
        } else {
            String::new()
        };
        if is_password_manager(&img, &win_title) {
            let mut exposed = vec![rect];
            for occ in &occluders {
                let mut next = Vec::with_capacity(exposed.len());
                for piece in exposed {
                    next.extend(subtract_rect(piece, *occ));
                }
                if next.len() > MAX_EXPOSED_PIECES {
                    // Fail closed to the bounding box of remaining exposed areas
                    // rather than risking exponential fragmentation.
                    exposed = vec![bounding_box(&next)];
                    break;
                }
                exposed = next;
                if exposed.is_empty() {
                    break;
                }
            }
            masked.extend(exposed);
        }
        if !w.see_through && !w.excluded_from_capture {
            occluders.push(rect);
        }
    }
    masked
}

/// Password manager screen rectangles for Private mode (direct per-window
/// capture of `target_pid`): unrelated vaults floating over another bound app
/// never appear in `target_pid`'s capture and must not punch holes in it, while
/// if `target_pid` itself owns a vault or Credential Manager window, its full
/// rect is masked regardless of occluders in front of it.
pub fn password_manager_rects_for_pid(
    raws: &[RawWindow],
    target_pid: u32,
    exe: &dyn Fn(u32) -> Option<String>,
    title: &dyn Fn(isize) -> String,
) -> Vec<[f64; 4]> {
    let mut masked = Vec::new();
    for w in raws {
        if !w.on_screen() {
            continue;
        }
        let (pid, _) = owner(w);
        if pid != target_pid {
            continue;
        }
        let img = exe(pid).unwrap_or_default();
        let win_title = if !is_shell_window(&w.class) && is_credential_manager_host(&img) {
            title(w.hwnd)
        } else {
            String::new()
        };
        if is_password_manager(&img, &win_title) {
            masked.push(w.rect());
        }
    }
    masked
}

/// The target's windows to capture in Private mode, bottom first (paint
/// order), so where two of its windows overlap the upper one wins.
pub fn paint_order(windows: &[(isize, WindowInfo)], binding: TargetBinding) -> Vec<(isize, [f64; 4])> {
    windows
        .iter()
        .rev()
        .filter(|(_, w)| w.owner == binding && w.on_screen)
        .map(|(h, w)| (*h, w.rect))
        .collect()
}

/// The target's topmost on-screen window containing `(x, y)` (global
/// physical pixels), ignoring other apps' windows in front of it.
/// Background mouse and wheel messages go to this window even when another
/// app covers it (#795).
pub fn window_at(windows: &[(isize, WindowInfo)], binding: TargetBinding, x: f64, y: f64) -> Option<isize> {
    windows
        .iter()
        .find(|(_, w)| {
            w.owner == binding
                && w.on_screen
                && x >= w.rect[0]
                && x < w.rect[0] + w.rect[2]
                && y >= w.rect[1]
                && y < w.rect[1] + w.rect[3]
        })
        .map(|(h, _)| *h)
}

/// The first non-null window of `candidates` (focus, caret, active), else
/// `fallback` (the target's topmost window). Background keys go there.
pub fn first_window(candidates: &[isize], fallback: isize) -> isize {
    candidates.iter().copied().find(|h| *h != 0).unwrap_or(fallback)
}

/// Minimum width and height (physical pixels) for a visible window to be
/// treated as a primary app window over tiny Chromium/Electron helper surfaces.
const MIN_MAIN_WINDOW_PX: i32 = 64;

/// Strictly local criteria for matching an already-running window during
/// `open "<app>"` (never sent to the brain).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppWindowQuery {
    /// Executable file names (with or without `.exe`) matched via [`exe_matches`].
    pub exe_names: Vec<String>,
    /// Full executable paths (from `.lnk` target, Registry `App Paths`, or
    /// default browser) matched via [`crate::open_target::same_install_root`]
    /// to catch launcher stubs such as `WPS Office\ksolaunch.exe -> ...\wps.exe`.
    pub install_exe_paths: Vec<String>,
    /// Display names matched locally against running executables' PE
    /// `VS_VERSION_INFO` (`ProductName` / `FileDescription`) when direct exe
    /// and install-root matching find nothing.
    pub display_names: Vec<String>,
    /// Optional Private-mode binding: when set, only windows owned by this
    /// bound process instance may match.
    pub private_target: Option<TargetBinding>,
}

/// An existing window matched by [`find_app_window`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppWindowMatch {
    pub hwnd: isize,
    pub iconic: bool,
    pub image_path: String,
}

/// Find the topmost existing window of an app matching `query` (for
/// `open "<app>"`), including minimized (`iconic`) windows so an already
/// running browser or app is reused instead of spawning a duplicate instance.
///
/// Matches in three strict priority tiers (preferring a normal-sized visible
/// window >= 64x64 px over a minimized window within each tier):
/// 1. Direct executable match (`query.exe_names`).
/// 2. Same app install-root / launcher-stub match (`query.install_exe_paths`).
/// 3. Local PE `VS_VERSION_INFO` display-name match (`query.display_names`,
///    read lazily and memoized per executable path only when tiers 1–2 miss).
///
/// Tiny non-iconic helper surfaces (< 64x64 px, such as Edge Startup Boost or
/// Chromium/Electron 1x1 background windows), tool windows, cloaked windows,
/// shell windows, and non-folder `explorer.exe` windows are ignored.
pub fn find_app_window(
    raws: &[RawWindow],
    query: &AppWindowQuery,
    image: &dyn Fn(u32) -> Option<String>,
    start_time: &dyn Fn(u32) -> Option<u64>,
    pe_names: &dyn Fn(&str) -> Vec<String>,
) -> Option<AppWindowMatch> {
    if query.exe_names.is_empty() && query.install_exe_paths.is_empty() && query.display_names.is_empty() {
        return None;
    }

    let mut images: std::collections::HashMap<u32, Option<String>> = std::collections::HashMap::new();
    let mut eligible: Vec<(isize, bool, String)> = Vec::new();
    for w in raws {
        if w.hwnd == 0 || !w.visible || w.cloaked || w.tool || is_shell_window(&w.class) {
            continue;
        }
        let width = w.bounds[2].saturating_sub(w.bounds[0]);
        let height = w.bounds[3].saturating_sub(w.bounds[1]);
        if !w.iconic && (width < MIN_MAIN_WINDOW_PX || height < MIN_MAIN_WINDOW_PX) {
            continue;
        }
        let (pid, _) = owner(w);
        if pid == 0 {
            continue;
        }
        if let Some(bound) = query.private_target
            && (pid != bound.pid || start_time(pid) != Some(bound.start_time))
        {
            continue;
        }
        let path = images.entry(pid).or_insert_with(|| image(pid));
        let Some(img) = path.as_deref() else {
            continue;
        };
        // Explorer owns auxiliary hidden/shell windows; only match real folder windows.
        if exe_matches(img, "explorer.exe") && !FOLDER_CLASSES.contains(&w.class.as_str()) {
            continue;
        }
        eligible.push((w.hwnd, w.iconic, img.to_string()));
    }

    let pick = |pred: &mut dyn FnMut(&str) -> bool| -> Option<AppWindowMatch> {
        let mut minimized: Option<AppWindowMatch> = None;
        for (hwnd, iconic, img) in &eligible {
            if !pred(img) {
                continue;
            }
            let m = AppWindowMatch {
                hwnd: *hwnd,
                iconic: *iconic,
                image_path: img.clone(),
            };
            if !*iconic {
                return Some(m);
            }
            minimized.get_or_insert(m);
        }
        minimized
    };

    // Tier 1: direct executable name match.
    if !query.exe_names.is_empty()
        && let Some(m) = pick(&mut |img| query.exe_names.iter().any(|c| exe_matches(img, c)))
    {
        return Some(m);
    }

    // Tier 2: same app install-root / launcher-stub match.
    if !query.install_exe_paths.is_empty()
        && let Some(m) = pick(&mut |img| {
            query
                .install_exe_paths
                .iter()
                .any(|cand| crate::open_target::same_install_root(cand, img))
        })
    {
        return Some(m);
    }

    // Tier 3: lazy PE VS_VERSION_INFO display-name fallback (memoized by path).
    // Split into Tier 3a (exact / compact match) and Tier 3b (unambiguous prefix match
    // across distinct executables so a generic vendor prefix like "Adobe" never guesses
    // between two different running apps).
    if !query.display_names.is_empty() {
        use crate::open_target::{DisplayNameMatch, display_name_match_kind};

        let mut meta_cache: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
        let mut best_exact_min: Option<AppWindowMatch> = None;
        let mut prefix_hits: Vec<AppWindowMatch> = Vec::new();
        let mut prefix_distinct_exes: std::collections::HashSet<String> = std::collections::HashSet::new();

        for (hwnd, iconic, img) in &eligible {
            let key = img.to_ascii_lowercase();
            let names = meta_cache.entry(key.clone()).or_insert_with(|| pe_names(img));
            let mut strength: Option<DisplayNameMatch> = None;
            for meta in names {
                for q in &query.display_names {
                    match display_name_match_kind(meta, q) {
                        Some(DisplayNameMatch::Exact) => {
                            strength = Some(DisplayNameMatch::Exact);
                            break;
                        }
                        Some(DisplayNameMatch::Prefix) => {
                            strength.get_or_insert(DisplayNameMatch::Prefix);
                        }
                        None => {}
                    }
                }
                if strength == Some(DisplayNameMatch::Exact) {
                    break;
                }
            }
            match strength {
                Some(DisplayNameMatch::Exact) => {
                    let m = AppWindowMatch {
                        hwnd: *hwnd,
                        iconic: *iconic,
                        image_path: img.clone(),
                    };
                    if !*iconic {
                        return Some(m);
                    }
                    best_exact_min.get_or_insert(m);
                }
                Some(DisplayNameMatch::Prefix) => {
                    prefix_distinct_exes.insert(key);
                    prefix_hits.push(AppWindowMatch {
                        hwnd: *hwnd,
                        iconic: *iconic,
                        image_path: img.clone(),
                    });
                }
                None => {}
            }
        }
        if let Some(m) = best_exact_min {
            return Some(m);
        }
        if prefix_distinct_exes.len() == 1 {
            if let Some(vis) = prefix_hits.iter().find(|m| !m.iconic) {
                return Some(vis.clone());
            }
            if let Some(min) = prefix_hits.into_iter().next() {
                return Some(min);
            }
        }
    }

    None
}

/// Local suggestions for `--private` (#1296). Keep the spelling of the topmost
/// instance and use the same ASCII case folding as `exe_matches`.
pub fn private_app_names(windows: &[(isize, WindowInfo)], image: &dyn Fn(u32) -> Option<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut names = std::collections::BTreeMap::new();
    for (_, window) in windows {
        if !window.on_screen || !seen.insert(window.owner.pid) {
            continue;
        }
        let Some(path) = image(window.owner.pid) else {
            continue;
        };
        let name = path.rsplit(['\\', '/']).next().unwrap_or_default();
        let key = name.to_ascii_lowercase();
        // Do not suggest a shared host or print control characters to the terminal.
        if !key.ends_with(".exe")
            || key == ".exe"
            || name.chars().any(char::is_control)
            || is_frame_host_image(name)
            || exe_matches(&key, TERMINAL)
        {
            continue;
        }
        names.entry(key).or_insert_with(|| name.to_string());
    }
    names.into_values().collect()
}

/// One descendant child window under the target's topmost window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildWindow {
    pub hwnd: isize,
    /// An `Edit` or `RichEdit*` control by its own class or by the class it
    /// was made from (`RealGetWindowClassW`: WinForms `WindowsForms10.EDIT...`
    /// and VCL `TEdit` are edits underneath).
    pub text_control: bool,
    pub visible: bool,
    pub enabled: bool,
    pub has_area: bool,
    /// True when this is, holds or may be a password field: `ES_PASSWORD` on
    /// an edit, UI Automation `IsPassword` on it or anything inside it, for
    /// every class. Fails closed: true whenever that could not be read, and
    /// for windows the caller did not check.
    pub password: bool,
    pub read_only: bool,
    /// True when this child is (or sits inside) the last clicked child window.
    pub under_clicked: bool,
}

impl ChildWindow {
    /// True when this child is a visible, enabled, non-password, writable
    /// text control with non-zero bounds (excludes hidden tabs and secrets).
    pub fn is_writable_text(&self) -> bool {
        self.visible && self.enabled && self.has_area && !self.password && !self.read_only && self.text_control
    }
}

/// The error when the window keys would go to beyond focus and caret (the
/// clicked one, or the one picked for it) is, holds or may be a password field
/// (public #1155 review): Background never types there, and never moves on to
/// another field, where the secret would land in plain text.
pub const MAY_BE_PASSWORD: &str = "type_not_delivered: the field these keys would go to is or may be a password \
     field; Background mode types into a password field only when the app reports it has keyboard focus";

/// The last click or double line's window, as the key target sees it now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastClick {
    /// No click line since the session began (or on another target).
    None,
    /// A live window of the target under its topmost window.
    Window(isize),
    /// Gone, or no longer under the topmost window.
    Lost,
}

/// The target thread's `GUITHREADINFO` windows, each with whether it belongs
/// to the target app instance (0 = none reported).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThreadFocus {
    pub focus: (isize, bool),
    pub caret: (isize, bool),
    pub active: (isize, bool),
}

/// Target window chosen for background key/char messages (public #1155).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyTarget {
    /// `GUITHREADINFO` reported an active focus or caret control.
    Focus(isize),
    /// A prior click landed on (or inside a wrapper around) this writable text control.
    ClickedText(isize),
    /// The window has a single visible writable text control (e.g. Notepad).
    UniqueText(isize),
    /// A prior click hit this non-top-level child (e.g. a custom editor pane).
    Clicked(isize),
    /// Multiple writable text controls exist and none was focused or clicked.
    AmbiguousText(isize),
    /// No child editor found; fell back to `hwndActive` or `top`.
    TopFallback(isize),
}

impl KeyTarget {
    pub fn hwnd(self) -> isize {
        match self {
            KeyTarget::Focus(h)
            | KeyTarget::ClickedText(h)
            | KeyTarget::UniqueText(h)
            | KeyTarget::Clicked(h)
            | KeyTarget::AmbiguousText(h)
            | KeyTarget::TopFallback(h) => h,
        }
    }
}

/// Choose the target window for background keyboard input (public #1155).
///
/// When an app is in the background, `GetGUIThreadInfo` reports null
/// `hwndFocus` and `hwndCaret`, and `hwndActive` is the outer frame window
/// (`Notepad`, `FreefallFixture`, etc.) which discards `WM_CHAR`. Prefer a
/// focused/caret control first, then a clicked text child, then a unique
/// visible writable text child (`RichEditD2DPT`, `Edit`), never guessing
/// blindly when multiple writable fields exist.
///
/// Never laxer than `first_window` with its ownership check: focus, caret or
/// active in another process (a WebView2 or browser embed, a preview
/// handler) refuses the line with `off_target_window`; a focus or caret of the
/// target's own is used as is; with neither, the active window (else `top`)
/// stays the fallback. `last_click` is the window under the last click or
/// double line only (as the core's `clicked`); when it is, holds or may be a
/// password field the line is refused rather than sent elsewhere, and when it
/// is lost (closed, or outside `top`) nothing is guessed: main's fallback.
pub fn background_key_target(
    thread: ThreadFocus,
    last_click: LastClick,
    children: &[ChildWindow],
    top: isize,
) -> Result<KeyTarget, &'static str> {
    let ThreadFocus { focus, caret, active } = thread;
    if [focus, caret, active].iter().any(|&(h, own)| h != 0 && !own) {
        return Err("off_target_window");
    }
    if let Some(h) = [focus.0, caret.0].into_iter().find(|h| *h != 0) {
        return Ok(KeyTarget::Focus(h));
    }
    let fallback = if active.0 != 0 { active.0 } else { top };
    let clicked = match last_click {
        LastClick::None => None,
        // The click went to the top window itself (a field it draws without
        // a window of its own, maybe a password box the gate asked about), to
        // a window that is gone or to one no longer under `top`: whatever it
        // was, never pick another field; main's fallback instead.
        LastClick::Window(c) if c == 0 || c == top => return Ok(KeyTarget::TopFallback(fallback)),
        LastClick::Lost => return Ok(KeyTarget::TopFallback(fallback)),
        LastClick::Window(c) => Some(c),
    };
    let writable: Vec<&ChildWindow> = children.iter().filter(|c| c.is_writable_text()).collect();
    let mut clicked_window = None;
    if let Some(clicked) = clicked {
        // A window this list does not hold could not be checked: fail closed.
        let Some(exact) = children.iter().find(|c| c.hwnd == clicked) else {
            return Err(MAY_BE_PASSWORD);
        };
        if exact.password || children.iter().any(|c| c.under_clicked && c.password) {
            return Err(MAY_BE_PASSWORD);
        }
        if exact.is_writable_text() {
            return Ok(KeyTarget::ClickedText(clicked));
        }
        let under: Vec<isize> = writable.iter().filter(|c| c.under_clicked).map(|c| c.hwnd).collect();
        if under.len() == 1 {
            return Ok(KeyTarget::ClickedText(under[0]));
        }
        clicked_window = Some(exact);
    }
    if writable.len() == 1 {
        return Ok(KeyTarget::UniqueText(writable[0].hwnd));
    }
    if writable.len() > 1 {
        return Ok(KeyTarget::AmbiguousText(fallback));
    }
    if let Some(c) = clicked_window
        && c.visible
        && c.enabled
    {
        return Ok(KeyTarget::Clicked(c.hwnd));
    }
    Ok(KeyTarget::TopFallback(fallback))
}

/// Only the file name belongs in the session. A directory supplied to
/// `--private` is a local constraint on which process we may bind (#1671).
pub(crate) fn app_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// Return the 0.2.0 stem and the case-insensitive stem. A mixed-case suffix
/// could be part of the name a user already matched in 0.2.0 (#577).
fn exe_stems(file: &str) -> (&str, &str) {
    match file.rsplit_once('.') {
        Some((stem, "exe" | "EXE")) => (stem, stem),
        Some((stem, ext)) if ext.eq_ignore_ascii_case("exe") => (file, stem),
        _ => (file, file),
    }
}

/// Bare names select the topmost matching app (handling mixed-case `.exe`
/// suffixes, #577). A path must also match the directory reported by Windows
/// (#1671); never resolve a path or fall back to a different copy if the
/// requested executable is not running.
pub fn exe_matches(image_path: &str, name: &str) -> bool {
    let file = app_name(image_path);
    let want = app_name(name);
    let (old_file_stem, file_stem) = exe_stems(file);
    let (old_want_stem, want_stem) = exe_stems(want);
    if let Some((requested, _)) = name.rsplit_once(['\\', '/']) {
        if want_stem.is_empty() || !file_stem.eq_ignore_ascii_case(want_stem) {
            return false;
        }
        let Some((dir, _)) = image_path.rsplit_once(['\\', '/']) else {
            return false;
        };
        // An explicit Editor.exe must not bind an extensionless Editor.
        return (want == want_stem || file.eq_ignore_ascii_case(want))
            && dir
                .replace('/', "\\")
                .eq_ignore_ascii_case(&requested.replace('/', "\\"));
    }
    (!old_want_stem.is_empty() && old_file_stem.eq_ignore_ascii_case(old_want_stem))
        || (!want_stem.is_empty() && file_stem.eq_ignore_ascii_case(want_stem))
}

/// Pick the app instance for `--private`: `NAME` takes the process of the
/// topmost visible window whose executable matches; `pid:N` names one
/// process directly, for two instances of one app or an executable the name
/// does not match (as on Linux). `image` answers the image path of a pid
/// (QueryFullProcessImageNameW); the pid path asks it only to recognise
/// Windows Terminal, which Private mode refuses by any name (public #919).
pub fn find_target(
    windows: &[(isize, WindowInfo)],
    spec: &str,
    image: &dyn Fn(u32) -> Option<String>,
) -> Result<TargetBinding, String> {
    // Windows Terminal holds many tabs, each running its own program, so
    // binding it could show or type into the wrong tab. Private mode refuses
    // it outright, whatever windows are on screen (public #919).
    if is_windows_terminal(spec) {
        return Err(terminal_refusal());
    }
    if let Some(pid) = spec.strip_prefix("pid:") {
        let pid: u32 = pid.parse().map_err(|_| "pid:N needs a number")?;
        let found = windows.iter().find(|(_, w)| w.on_screen && w.owner.pid == pid);
        // The same refusal by pid: the reason is what the window holds, not
        // what the process is called.
        if found
            .as_ref()
            .is_some_and(|(_, w)| image(w.owner.pid).is_some_and(|p| is_windows_terminal(&p)))
        {
            return Err(terminal_refusal());
        }
        return found
            .map(|(_, w)| w.owner)
            .ok_or_else(|| format!("no visible window of process {pid}; start it first"));
    }
    windows
        .iter()
        .filter(|(_, w)| w.on_screen)
        .find(|(_, w)| image(w.owner.pid).is_some_and(|p| exe_matches(&p, spec)))
        .map(|(_, w)| w.owner)
        .ok_or_else(|| {
            let missing = format!("no visible window of an app named {spec:?}; start it first");
            // Windows Terminal draws cmd, PowerShell and every other console
            // program it hosts, so those have no window of their own and
            // `--private cmd` finds nothing (public #919). Binding Windows
            // Terminal instead would share every Terminal window and every
            // tab, other programs' included, so Private mode never does that
            // and the hint does not suggest it.
            let terminal = windows
                .iter()
                .any(|(_, w)| w.on_screen && image(w.owner.pid).is_some_and(|p| is_windows_terminal(&p)));
            if terminal && !is_windows_terminal(spec) {
                let stem = spec.rsplit(['\\', '/']).next().unwrap_or(spec);
                format!(
                    "{missing}. If it runs in Windows Terminal, Private mode cannot share it: Windows \
                     Terminal shows it inside a window whose tabs can hold other programs. Start it in \
                     a console window of its own (conhost.exe {stem}) and try again"
                )
            } else {
                missing
            }
        })
}

/// The executable that hosts console programs on Windows 11 (public #919).
const TERMINAL: &str = "WindowsTerminal";

/// Whether an executable name or full image path names Windows Terminal
/// (public #919).
pub fn is_windows_terminal(spec_or_path: &str) -> bool {
    exe_matches(spec_or_path, TERMINAL)
}

/// Why Private mode never binds Windows Terminal, by name or by pid (public
/// #919): its tabs can hold other programs, so the agent could see or type
/// into the wrong one.
pub fn terminal_refusal() -> String {
    "Private mode cannot share Windows Terminal: its tabs can hold other programs, so \
     the agent could see or type into the wrong one. Start the shell in a console window \
     of its own (for example conhost.exe powershell) and name the shell instead (--private \
     powershell)"
        .to_string()
}

/// Resolve the target binding for a Windows GUI session, pure (tested on any OS):
/// - `private_app = Some(raw)`: Private mode fails closed. An empty app refuses
///   instead of falling back to full screen; a non-empty spec resolves via
///   [`find_target`] (`NAME` or `pid:N`, refusing Windows Terminal) and returns
///   the exact error reason unchanged.
/// - `private_app = None` with `background = true`: Background mode binds the
///   foreground process, refusing Windows Terminal (#919) and exited processes.
/// - Otherwise: full screen (`Ok(None)`).
pub fn resolve_gui_target(
    private_app: Option<&str>,
    background: bool,
    foreground_pid: Option<u32>,
    windows: &dyn Fn() -> Vec<(isize, WindowInfo)>,
    image: &dyn Fn(u32) -> Option<String>,
    start_time: &dyn Fn(u32) -> Option<u64>,
) -> Result<Option<(TargetBinding, Option<String>)>, String> {
    if let Some(raw) = private_app {
        let spec = raw.trim();
        if spec.is_empty() {
            return Err("Private mode: pick an app to share in Settings.".into());
        }
        let binding = find_target(&windows(), spec, image)?;
        return Ok(Some((binding, Some(spec.to_string()))));
    }
    if background {
        let Some(pid) = foreground_pid.filter(|&p| p != 0) else {
            return Err("Background mode acts in one app: click into it, then open Freefall again.".into());
        };
        if image(pid).is_some_and(|p| is_windows_terminal(&p)) {
            return Err(terminal_refusal());
        }
        let start = start_time(pid).ok_or_else(|| "that app has closed".to_string())?;
        return Ok(Some((TargetBinding { pid, start_time: start }, None)));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(hwnd: isize, pid: u32, bounds: [i32; 4]) -> RawWindow {
        RawWindow {
            hwnd,
            pid,
            visible: true,
            bounds,
            ..Default::default()
        }
    }

    #[test]
    fn filetime_joins_the_halves() {
        assert_eq!(filetime(0x0000_0001, 0x01DB_0000), 0x01DB_0000_0000_0001);
    }

    #[test]
    fn lists_visible_uncloaked_windows_with_their_instance() {
        let mut cloaked = raw(3, 20, [0, 0, 100, 100]);
        cloaked.cloaked = true;
        let mut minimized = raw(4, 10, [0, 0, 100, 100]);
        minimized.iconic = true;
        let mut hidden = raw(5, 10, [0, 0, 100, 100]);
        hidden.visible = false;
        let raws = [
            raw(1, 10, [100, 50, 500, 350]),
            raw(2, 99, [0, 0, 10, 10]),
            cloaked,
            minimized,
            hidden,
        ];
        let start = |pid: u32| (pid != 99).then_some(pid as u64 * 1000);
        let list = window_infos(&raws, &start);
        assert_eq!(list.len(), 3, "hidden and unreadable processes dropped: {list:?}");
        assert_eq!(
            list[0].1,
            WindowInfo {
                owner: TargetBinding {
                    pid: 10,
                    start_time: 10000
                },
                rect: [100.0, 50.0, 400.0, 300.0],
                on_screen: true
            }
        );
        assert!(!list[1].1.on_screen, "cloaked is not on screen");
        assert!(!list[2].1.on_screen, "minimized is not on screen");
    }

    #[test]
    fn memo_by_pid_looks_up_each_pid_once() {
        use std::cell::Cell;
        let calls = Cell::new(0);
        let memo = memo_by_pid(|pid| {
            calls.set(calls.get() + 1);
            Some(pid as u64)
        });
        assert_eq!(memo(7), Some(7));
        assert_eq!(memo(7), Some(7));
        assert_eq!(memo(8), Some(8));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn a_store_app_frame_belongs_to_the_app_not_the_frame_host() {
        let mut frame = raw(1, 500, [0, 0, 300, 400]);
        frame.class = FRAME_HOST_CLASS.into();
        frame.frame_host = true;
        frame.hosted = vec![
            ("ApplicationFrameTitleBarWindow".into(), 500, 11),
            (CORE_WINDOW_CLASS.into(), 42, 12),
        ];
        assert_eq!(owner(&frame), (42, 12), "the app's process, read from its CoreWindow");
        // The class name alone is not enough: any program can register it.
        let mut imposter = frame.clone();
        imposter.frame_host = false;
        assert_eq!(
            owner(&imposter),
            (500, 1),
            "not ApplicationFrameHost.exe: never re-attributed"
        );
        let list = window_infos(&[frame.clone()], &|pid| Some(pid as u64));
        let names = private_app_names(&list, &|pid| match pid {
            42 => Some(r"C:\Apps\CalculatorApp.exe".into()),
            _ => Some(FRAME_HOST_IMAGE.into()),
        });
        assert_eq!(names, ["CalculatorApp.exe"]);
        assert_eq!(
            (list[0].0, list[0].1.owner.pid),
            (1, 42),
            "the frame is listed (captured) as the app's window"
        );
        // Suspended: the CoreWindow is gone, the frame stays with the host.
        frame.hosted.truncate(1);
        assert_eq!(owner(&frame), (500, 1));
        // Only the frame class is re-attributed, never an ordinary window.
        let mut other = raw(2, 7, [0, 0, 1, 1]);
        other.hosted = vec![(CORE_WINDOW_CLASS.into(), 42, 12)];
        assert_eq!(owner(&other), (7, 2));
    }

    #[test]
    fn names_the_frame_host_image_in_any_folder_and_case() {
        assert!(is_frame_host_image(r"C:\Windows\System32\ApplicationFrameHost.exe"));
        assert!(is_frame_host_image(r"C:\WINDOWS\system32\applicationframehost.EXE"));
        // A look-alike name in a writable folder (not a user profile path, which the leak scan refuses).
        assert!(!is_frame_host_image(r"C:\Windows\Temp\ApplicationFrameHost.exe.evil"));
        assert!(!is_frame_host_image(r"C:\x\NotApplicationFrameHost.exe"));
        assert!(!is_frame_host_image(""));
    }

    #[test]
    fn binding_one_store_app_never_captures_another() {
        let frame = |hwnd, app_pid, core| RawWindow {
            class: FRAME_HOST_CLASS.into(),
            frame_host: true,
            hosted: vec![(CORE_WINDOW_CLASS.into(), app_pid, core)],
            ..raw(hwnd, 500, [0, 0, 100, 100])
        };
        let list = window_infos(&[frame(1, 42, 11), frame(2, 43, 12)], &|pid| Some(pid as u64));
        let calculator = TargetBinding {
            pid: 42,
            start_time: 42,
        };
        let order = paint_order(&list, calculator);
        assert_eq!(
            order.iter().map(|(h, _)| *h).collect::<Vec<_>>(),
            vec![1],
            "only Calculator's frame, not every Store app"
        );
        let host = TargetBinding {
            pid: 500,
            start_time: 500,
        };
        assert!(
            paint_order(&list, host).is_empty(),
            "the frame host owns no attributed frame"
        );
    }

    #[test]
    fn private_mode_paints_only_the_target_bottom_first() {
        let me = TargetBinding { pid: 10, start_time: 1 };
        let other = TargetBinding { pid: 11, start_time: 1 };
        let reused = TargetBinding { pid: 10, start_time: 2 };
        let w = |owner, x| WindowInfo {
            owner,
            rect: [x, 0.0, 10.0, 10.0],
            on_screen: true,
        };
        let list = vec![
            (1, w(me, 1.0)),
            (2, w(other, 2.0)),
            (3, w(reused, 3.0)),
            (4, w(me, 4.0)),
        ];
        assert_eq!(
            paint_order(&list, me),
            vec![(4, [4.0, 0.0, 10.0, 10.0]), (1, [1.0, 0.0, 10.0, 10.0])]
        );
    }

    #[test]
    fn keys_go_to_the_focus_then_caret_then_active_window() {
        assert_eq!(first_window(&[7, 8, 9], 1), 7);
        assert_eq!(
            first_window(&[0, 8, 9], 1),
            8,
            "no focus (app in the background): the caret's window"
        );
        assert_eq!(first_window(&[0, 0, 9], 1), 9);
        assert_eq!(first_window(&[0, 0, 0], 1), 1, "the topmost window last");
    }

    #[test]
    fn background_hit_test_finds_occluded_target_and_respects_target_z_order() {
        let me = TargetBinding { pid: 10, start_time: 1 };
        let other = TargetBinding { pid: 11, start_time: 1 };
        let reused = TargetBinding { pid: 10, start_time: 2 };
        let win = |owner, rect, on_screen| WindowInfo { owner, rect, on_screen };
        let list = vec![
            (99, win(other, [0.0, 0.0, 500.0, 500.0], true)),
            (98, win(reused, [0.0, 0.0, 500.0, 500.0], true)),
            (1, win(me, [10.0, 10.0, 200.0, 200.0], false)),
            (2, win(me, [50.0, 50.0, 100.0, 100.0], true)),
            (3, win(me, [10.0, 10.0, 200.0, 200.0], true)),
        ];
        assert_eq!(window_at(&list, me, 75.0, 75.0), Some(2));
        assert_eq!(window_at(&list, me, 20.0, 20.0), Some(3));
        assert_eq!(window_at(&list, me, 10.0, 10.0), Some(3));
        assert_eq!(window_at(&list, me, 210.0, 210.0), None);
        assert_eq!(window_at(&list, me, 400.0, 400.0), None);
        assert_eq!(window_at(&list, me, f64::NAN, 75.0), None);
    }

    #[test]
    fn finds_the_target_by_executable_name() {
        assert!(exe_matches(r"C:\Windows\System32\notepad.exe", "Notepad"));
        assert!(exe_matches(r"C:\x\freefall-fixture.exe", "freefall-fixture.exe"));
        assert!(!exe_matches(r"C:\x\notepad++.exe", "notepad"));
        assert!(!exe_matches(r"C:\x\a.exe", ""));
        let a = TargetBinding { pid: 1, start_time: 5 };
        let b = TargetBinding { pid: 2, start_time: 6 };
        let w = |owner, on_screen| WindowInfo {
            owner,
            rect: [0.0, 0.0, 1.0, 1.0],
            on_screen,
        };
        let list = vec![(1, w(a, false)), (2, w(b, true)), (3, w(a, true))];
        let image = |pid: u32| {
            Some(if pid == 1 {
                r"C:\a\notepad.exe".to_string()
            } else {
                r"C:\b\calc.exe".to_string()
            })
        };
        assert_eq!(find_target(&list, "notepad", &image).unwrap(), a);
        assert_eq!(find_target(&list, "Notepad.ExE", &image).unwrap(), a);
        assert!(
            find_target(&list, "word", &image)
                .unwrap_err()
                .ends_with("start it first")
        );
    }

    #[test]
    fn private_matches_a_mixed_case_exe_suffix_on_either_side() {
        assert!(exe_matches(r"C:\Windows\notepad.exe", "C:/Windows/Notepad.Exe"));
        assert!(exe_matches("notepad.exe", "Notepad.Exe"));
        assert!(exe_matches(r"C:\Apps\笔记.Pro.eXe", "笔记.pro"));
        assert!(!exe_matches("editor.exe.bak", "editor"));
        assert!(!exe_matches("editor.exe.exe", "editor"));
    }

    #[test]
    fn private_keeps_names_that_matched_before_mixed_case_suffixes_were_stripped() {
        assert!(exe_matches("a.EXe", "a.EXe.exe"));
        assert!(exe_matches("a.EXe.exe", "a.EXe"));
        assert!(exe_matches(".ExE", ".ExE"));
        assert!(!exe_matches(".exe", ".EXE"));
        assert!(!exe_matches(".ExE", ""));
    }

    #[test]
    fn private_path_selects_only_the_requested_copy() {
        let first = TargetBinding { pid: 1, start_time: 5 };
        let second = TargetBinding { pid: 2, start_time: 6 };
        let window = |owner| WindowInfo {
            owner,
            rect: [0.0, 0.0, 20.0, 30.0],
            on_screen: true,
        };
        let list = [(1, window(first)), (2, window(second))];
        let image = |pid| match pid {
            1 => Some(r"C:\Portable\Editor.exe".into()),
            2 => Some(r"D:\工具 新版\Editor.exe".into()),
            _ => None,
        };
        assert_eq!(find_target(&list, "editor", &image).unwrap(), first);
        for name in [
            r"D:\工具 新版\Editor.exe",
            "d:/工具 新版/editor.EXE",
            r"D:\工具 新版\Editor",
        ] {
            assert_eq!(find_target(&list, name, &image).unwrap(), second, "{name}");
        }
        for name in [r"C:\Other\Editor.exe", r"C:\工具 新版\Editor.exe", r".\Editor.exe"] {
            assert!(find_target(&list, name, &image).is_err(), "{name}");
        }
        assert!(!exe_matches(r"C:\Portable\Editor", r"C:\Portable\Editor.exe"));
        assert!(!exe_matches(r"\\server\a\Editor.exe", r"\\server\b\Editor.exe"));
        assert!(exe_matches(r"\\server\a\Editor.exe", "//SERVER/a/editor.exe"));
        assert!(
            find_target(&list, r"C:\Apps\WindowsTerminal.Exe", &image)
                .unwrap_err()
                .contains("cannot share Windows Terminal")
        );
    }

    #[test]
    fn a_console_program_in_windows_terminal_is_never_bound_to_the_terminal() {
        // public #919, Windows 11: `--private cmd` and `--private powershell`
        // found nothing while both ran, because Windows Terminal owns their
        // windows. Private mode must never fall back to the Terminal (it
        // would share every Terminal window and every tab), and the hint
        // must not tell the user to bind it either.
        let terminal = TargetBinding { pid: 1, start_time: 5 };
        let w = |on_screen| WindowInfo {
            owner: terminal,
            rect: [0.0, 0.0, 1.0, 1.0],
            on_screen,
        };
        let list = vec![(1, w(true)), (2, w(true))];
        let image = |_| Some(r"C:\Program Files\WindowsApps\Terminal\WindowsTerminal.exe".to_string());
        for (name, stem) in [
            ("cmd", "cmd"),
            ("powershell.exe", "powershell.exe"),
            (r"C:\x\pwsh", "pwsh"),
        ] {
            let e = find_target(&list, name, &image).unwrap_err();
            assert!(e.contains("Private mode cannot share it"), "{e}");
            assert!(e.contains(&format!("(conhost.exe {stem})")), "{e}");
            assert!(!e.contains("--private"), "never points at the Terminal: {e}");
        }
        // Naming the Terminal itself is refused (see the test below).
        assert!(find_target(&list, "windowsterminal", &image).is_err());
        // No Terminal on screen: the plain message.
        let hidden = vec![(1, w(false))];
        assert!(
            find_target(&hidden, "cmd", &image)
                .unwrap_err()
                .ends_with("start it first")
        );
    }

    #[test]
    fn windows_terminal_itself_is_refused_in_any_case() {
        // Windows Terminal holds many tabs, so binding it could show or type
        // into the wrong one: `--private WindowsTerminal` is refused even
        // when a Terminal window is on screen, and no window is bound.
        let terminal = TargetBinding { pid: 1, start_time: 5 };
        let w = WindowInfo {
            owner: terminal,
            rect: [0.0, 0.0, 1.0, 1.0],
            on_screen: true,
        };
        let list = vec![(1, w.clone())];
        let image = |_| Some(r"C:\Program Files\WindowsApps\Terminal\WindowsTerminal.exe".to_string());
        for name in [
            "WindowsTerminal",
            "windowsterminal",
            "WINDOWSTERMINAL",
            "WindowsTerminal.exe",
            "windowsterminal.EXE",
            r"C:\Program Files\WindowsApps\Terminal\WindowsTerminal.exe",
        ] {
            let e = find_target(&list, name, &image).unwrap_err();
            assert!(e.contains("cannot share Windows Terminal"), "{name}: {e}");
            assert!(e.contains("console window of its own"), "{name}: {e}");
            assert!(!e.contains("--private WindowsTerminal"), "{name}: {e}");
        }
        // Refused with no Terminal on screen too.
        assert!(
            find_target(&[], "WindowsTerminal", &image)
                .unwrap_err()
                .contains("cannot share Windows Terminal")
        );
        // The shell's own console window (conhost) is still accepted.
        let shell = TargetBinding { pid: 2, start_time: 7 };
        let list = vec![(1, w.clone()), (2, WindowInfo { owner: shell, ..w })];
        let image = |pid: u32| {
            Some(if pid == 1 {
                r"C:\Program Files\WindowsApps\Terminal\WindowsTerminal.exe".to_string()
            } else {
                r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".to_string()
            })
        };
        assert_eq!(find_target(&list, "powershell", &image).unwrap(), shell);
        assert_eq!(find_target(&list, "PowerShell.exe", &image).unwrap(), shell);
    }

    #[test]
    fn finds_one_process_by_pid_when_a_name_cannot_pick_it() {
        let first = TargetBinding { pid: 1, start_time: 5 };
        let second = TargetBinding { pid: 2, start_time: 6 };
        let w = |owner, on_screen| WindowInfo {
            owner,
            rect: [0.0, 0.0, 1.0, 1.0],
            on_screen,
        };
        // Two instances of one app: one executable, two processes, in
        // z-order (topmost first), plus an off-screen window of the first.
        let list = vec![(1, w(first, true)), (2, w(second, true)), (3, w(first, false))];
        let image = |_pid: u32| Some(r"C:\a\same.exe".to_string());
        // The name can only take the topmost instance; pid:N takes that process.
        assert_eq!(find_target(&list, "same", &image).unwrap(), first);
        assert_eq!(find_target(&list, "pid:2", &image).unwrap(), second);
        assert_eq!(find_target(&list, "pid:1", &image).unwrap(), first);
        // The pid's window must be on screen, like the name path's.
        let hidden = TargetBinding { pid: 3, start_time: 7 };
        let only_hidden = vec![(1, w(hidden, false))];
        assert_eq!(
            find_target(&only_hidden, "pid:3", &image).unwrap_err(),
            "no visible window of process 3; start it first"
        );
        assert!(find_target(&list, "pid:99", &image).is_err());
        // `pid:` needs a number; anything else is still a name.
        assert_eq!(find_target(&list, "pid:x", &image).unwrap_err(), "pid:N needs a number");
        assert!(find_target(&list, "pid:", &image).is_err());
        // Windows Terminal is refused by pid too: the reason is what its
        // window holds, not what the process is called (public #919).
        let terminal_image = |pid: u32| {
            Some(if pid == 2 {
                r"C:\Program Files\WindowsApps\Terminal\WindowsTerminal.exe".to_string()
            } else {
                r"C:\a\same.exe".to_string()
            })
        };
        let e = find_target(&list, "pid:2", &terminal_image).unwrap_err();
        assert!(e.contains("cannot share Windows Terminal"), "{e}");
        assert_eq!(find_target(&list, "pid:1", &terminal_image).unwrap(), first);
    }

    #[test]
    fn gui_target_resolution_fails_closed_preserves_errors_and_blocks_terminal() {
        let app = TargetBinding {
            pid: 10,
            start_time: 100,
        };
        let term = TargetBinding {
            pid: 20,
            start_time: 200,
        };
        let w = |owner| WindowInfo {
            owner,
            rect: [0.0, 0.0, 1.0, 1.0],
            on_screen: true,
        };
        let wins = || vec![(1, w(app)), (2, w(term))];
        let image = |pid: u32| match pid {
            10 => Some(r"C:\Windows\System32\notepad.exe".to_string()),
            20 => Some(r"C:\Program Files\WindowsApps\Terminal\WindowsTerminal.exe".to_string()),
            _ => None,
        };
        let start = |pid: u32| match pid {
            10 => Some(100),
            20 => Some(200),
            _ => None,
        };

        // Private mode with empty app must fail closed, never fall back to full screen.
        assert_eq!(
            resolve_gui_target(Some("  "), false, Some(10), &wins, &image, &start).unwrap_err(),
            "Private mode: pick an app to share in Settings."
        );
        // Private mode preserves exact find_target errors (Terminal refusal, bad pid, Terminal hint).
        assert!(
            resolve_gui_target(Some("WindowsTerminal"), false, None, &wins, &image, &start)
                .unwrap_err()
                .contains("cannot share Windows Terminal")
        );
        assert!(
            resolve_gui_target(Some("pid:20"), false, None, &wins, &image, &start)
                .unwrap_err()
                .contains("cannot share Windows Terminal")
        );
        assert_eq!(
            resolve_gui_target(Some("pid:abc"), false, None, &wins, &image, &start).unwrap_err(),
            "pid:N needs a number"
        );
        assert!(
            resolve_gui_target(Some("cmd"), false, None, &wins, &image, &start)
                .unwrap_err()
                .contains("conhost.exe cmd")
        );
        // Valid Private mode by pid:N binds that exact process and keeps the spec as scope name.
        assert_eq!(
            resolve_gui_target(Some(" pid:10 "), false, None, &wins, &image, &start).unwrap(),
            Some((app, Some("pid:10".to_string())))
        );
        // Background mode refuses Windows Terminal foreground windows too (#919).
        assert!(
            resolve_gui_target(None, true, Some(20), &wins, &image, &start)
                .unwrap_err()
                .contains("cannot share Windows Terminal")
        );
        assert_eq!(
            resolve_gui_target(None, true, Some(10), &wins, &image, &start).unwrap(),
            Some((app, None))
        );
        assert_eq!(
            resolve_gui_target(None, true, None, &wins, &image, &start).unwrap_err(),
            "Background mode acts in one app: click into it, then open Freefall again."
        );
        assert_eq!(
            resolve_gui_target(None, true, Some(99), &wins, &image, &start).unwrap_err(),
            "that app has closed"
        );
        // Full-screen mode returns None without needing a target.
        assert_eq!(
            resolve_gui_target(None, false, None, &|| panic!("should not enumerate"), &image, &start).unwrap(),
            None
        );
    }

    #[test]
    fn ambiguous_or_stale_core_windows_do_not_bind_by_enumeration_order() {
        let mut frame = raw(1, 500, [0, 0, 300, 400]);
        frame.class = FRAME_HOST_CLASS.into();
        frame.frame_host = true;
        let core = |pid, hwnd| (CORE_WINDOW_CLASS.to_owned(), pid, hwnd);
        for children in [
            vec![core(42, 12), core(43, 13)],
            vec![core(43, 13), core(42, 12)],
            vec![core(42, 12), core(42, 13)],
            vec![core(0, 12)],
            vec![core(42, 0)],
        ] {
            frame.hosted = children;
            assert_eq!(owner(&frame), (500, 1));
        }
        frame.hosted = vec![core(42, 12)];
        assert_eq!(owner(&frame), (42, 12));
    }

    #[test]
    fn window_owner_pid_attributes_store_frames_and_host_children_only() {
        let mut frame = raw(1, 500, [0, 0, 300, 400]);
        frame.class = FRAME_HOST_CLASS.into();
        frame.frame_host = true;
        frame.hosted = vec![
            ("ApplicationFrameTitleBarWindow".into(), 500, 11),
            (CORE_WINDOW_CLASS.into(), 42, 12),
        ];
        assert_eq!(window_owner_pid(500, &frame), 42);
        assert_eq!(window_owner_pid(42, &frame), 42);
        assert_eq!(window_owner_pid(999, &frame), 999);

        let mut other_frame = frame.clone();
        other_frame.hwnd = 2;
        other_frame.hosted = vec![(CORE_WINDOW_CLASS.into(), 43, 13)];
        assert_eq!(window_owner_pid(500, &other_frame), 43);

        let mut suspended = frame.clone();
        suspended.hosted.truncate(1);
        assert_eq!(window_owner_pid(500, &suspended), 500);

        let mut imposter = frame;
        imposter.frame_host = false;
        assert_eq!(window_owner_pid(500, &imposter), 500);

        let ordinary = raw(10, 10, [0, 0, 200, 200]);
        assert_eq!(window_owner_pid(10, &ordinary), 10);
        assert_eq!(window_owner_pid(11, &ordinary), 11);
    }

    #[test]
    fn the_taskbar_and_desktop_never_belong_to_an_app() {
        let shell = |class: &str, bounds| RawWindow {
            class: class.into(),
            ..raw(1, 10, bounds)
        };
        let explorer = RawWindow {
            class: "CabinetWClass".into(),
            ..raw(2, 20, [673, 0, 1798, 634])
        };
        let mut raws = vec![
            shell("Shell_TrayWnd", [0, 0, 48, 1080]),
            explorer,
            shell("Shell_SecondaryTrayWnd", [1920, 1040, 3840, 1080]),
            shell("WorkerW", [0, 0, 1920, 1080]),
            shell("Progman", [0, 0, 1920, 1080]),
        ];
        for (i, w) in raws.iter_mut().enumerate() {
            w.hwnd = i as isize + 1;
        }
        let list = window_infos(&raws, &|pid| Some(pid as u64));
        assert_eq!(list.iter().map(|(h, _)| *h).collect::<Vec<_>>(), [2], "{list:?}");
        let image = |_| Some(r"C:\Windows\explorer.exe".to_string());
        let target = find_target(&list, "explorer", &image).unwrap();
        assert_eq!(target.pid, 20, "the File Explorer window, not the taskbar");
        let same = window_infos(
            &raws
                .iter()
                .map(|w| RawWindow { pid: 10, ..w.clone() })
                .collect::<Vec<_>>(),
            &|pid| Some(pid as u64),
        );
        let shell_binding = TargetBinding {
            pid: 10,
            start_time: 10,
        };
        assert_eq!(paint_order(&same, shell_binding), [(2, [673.0, 0.0, 1125.0, 634.0])]);
    }

    #[test]
    fn private_app_names_are_unique_visible_targets_without_paths() {
        let mut hidden = raw(1, 1, [0, 0, 10, 10]);
        hidden.iconic = true;
        let list = window_infos(
            &[
                hidden,
                raw(2, 2, [0, 0, 10, 10]),
                raw(3, 2, [0, 0, 10, 10]),
                raw(4, 3, [0, 0, 10, 10]),
                raw(5, 4, [0, 0, 10, 10]),
            ],
            &|_| Some(1),
        );
        let image = |pid| match pid {
            2 => Some(r"C:\Apps\笔记.exe".into()),
            3 => Some(r"D:\Apps\My Editor.EXE".into()),
            4 => Some("C:/Tools/my editor.exe".into()),
            _ => panic!("queried a minimized window"),
        };
        let names = private_app_names(&list, &image);
        assert_eq!(names, ["My Editor.EXE", "笔记.exe"]);
        for name in names {
            assert!(find_target(&list, &name, &image).is_ok());
        }
    }

    #[test]
    fn private_app_names_skip_shared_hosts_and_unreadable_images() {
        let images = [
            Some("WindowsTerminal.exe"),
            Some(FRAME_HOST_IMAGE),
            None,
            Some("bad\nname.exe"),
        ];
        let raw_windows: Vec<_> = (0..images.len())
            .map(|i| raw(i as isize, i as u32, [0, 0, 10, 10]))
            .collect();
        let windows = window_infos(&raw_windows, &|_| Some(1));
        assert!(private_app_names(&windows, &|pid| images[pid as usize].map(String::from)).is_empty());
    }
}

#[cfg(test)]
mod shell_tests {
    use super::{ax_windows, is_shell_window};

    #[test]
    fn desktop_taskbar_and_desktop_window_classes_are_the_shell() {
        for class in [
            "Progman",
            "WorkerW",
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "#32769",
        ] {
            assert!(is_shell_window(class), "{class}");
        }
        for class in [
            "CabinetWClass",
            "ExploreWClass",
            "Notepad",
            "Chrome_WidgetWin_1",
            "progman",
            "",
        ] {
            assert!(!is_shell_window(class), "{class}");
        }
    }

    #[test]
    fn file_explorer_reads_its_folder_window_not_the_desktop_icons() {
        // explorer.exe owns the desktop and the taskbars as well as the open
        // folder; the element table must come from the folder window.
        let explorer = [
            (1, "Progman"),
            (2, "Shell_TrayWnd"),
            (3, "CabinetWClass"),
            (4, "WorkerW"),
            (5, "Shell_SecondaryTrayWnd"),
            (6, "CabinetWClass"),
        ];
        assert_eq!(ax_windows(&explorer), vec![3, 6]);
    }

    #[test]
    fn without_a_folder_window_explorer_keeps_every_window() {
        // Windows 11 explorer.exe also owns XAML helper windows; with no folder
        // open, the desktop is still the thing to read, not a helper window.
        let no_folder = [
            (1, "Progman"),
            (2, "Shell_TrayWnd"),
            (3, "XamlExplorerHostIslandWindow"),
        ];
        assert_eq!(ax_windows(&no_folder), vec![1, 2, 3]);
    }

    #[test]
    fn with_a_folder_window_an_unnamed_window_is_left_out_too() {
        // A class that could not be read may be one of the shell's windows.
        let explorer = [(1, "Progman"), (2, ""), (3, "CabinetWClass"), (4, "ExploreWClass")];
        assert_eq!(ax_windows(&explorer), vec![3, 4]);
    }

    #[test]
    fn other_apps_and_a_shell_only_target_are_unchanged() {
        let notepad = [(7, "Notepad"), (8, "#32770")];
        assert_eq!(ax_windows(&notepad), vec![7, 8]);
        // Nothing but the desktop: still read it rather than nothing.
        let desktop = [(1, "Progman"), (2, "Shell_TrayWnd")];
        assert_eq!(ax_windows(&desktop), vec![1, 2]);
        assert!(ax_windows(&[]).is_empty());
    }
}

#[cfg(test)]
mod layout_tests {
    use super::{display_id, stale_monitor_keys};

    fn m(handle: isize, rect: [i32; 4]) -> (isize, [i32; 4]) {
        (handle, rect)
    }

    #[test]
    fn private_display_tracks_the_original_monitor_after_an_insertion() {
        let initial = [10, 20];
        let live = [
            m(10, [0, 0, 100, 100]),
            m(30, [-100, 0, 0, 100]),
            m(20, [100, 20, 300, 120]),
        ];
        let (_, bounds) = live
            .iter()
            .enumerate()
            .find_map(|(i, m)| (display_id(Some(&initial), i, m.0) == Some(2)).then_some(m))
            .unwrap();
        assert_eq!(*bounds, [100, 20, 300, 120]);
    }

    #[test]
    fn a_replacement_monitor_cannot_take_over_a_private_display_id() {
        assert_eq!(display_id(Some(&[10, 20]), 1, 30), None);
    }

    #[test]
    fn only_full_screen_follows_a_new_primary_monitor() {
        assert_eq!(display_id(None, 0, 20), Some(1));
        assert_eq!(display_id(Some(&[10, 20]), 0, 20), Some(2));
    }

    #[test]
    fn unchanged_layout_keeps_every_stream() {
        let a = vec![m(1, [0, 0, 100, 100]), m(2, [100, 0, 100, 100])];
        assert!(stale_monitor_keys(&a, &a).is_empty());
    }

    #[test]
    fn moved_monitor_drops_only_its_stream() {
        let old = vec![m(1, [0, 0, 100, 100]), m(2, [100, 156, 200, 200])];
        let new = vec![m(1, [0, 0, 100, 100]), m(2, [100, 0, 200, 200])];
        assert_eq!(stale_monitor_keys(&old, &new), vec![-2]);
    }

    #[test]
    fn replugged_or_reordered_monitors_drop_their_streams() {
        let old = vec![m(1, [0, 0, 100, 100]), m(2, [100, 0, 100, 100])];
        let new = vec![m(7, [0, 0, 100, 100]), m(8, [100, 0, 100, 100])];
        assert_eq!(stale_monitor_keys(&old, &new), vec![-1, -2]);
        let shorter = vec![m(1, [0, 0, 100, 100])];
        assert_eq!(stale_monitor_keys(&old, &shorter), vec![-2]);
    }
}

#[cfg(test)]
mod key_target_tests {
    use super::{
        ChildWindow, KeyTarget, LastClick, MAY_BE_PASSWORD, ThreadFocus, background_key_target, is_text_control_class,
        shared_windows,
    };

    fn child(hwnd: isize, class: &str) -> ChildWindow {
        ChildWindow {
            hwnd,
            text_control: is_text_control_class(class),
            visible: true,
            enabled: true,
            has_area: true,
            password: false,
            read_only: false,
            under_clicked: false,
        }
    }

    fn bg(active: isize) -> ThreadFocus {
        ThreadFocus {
            active: (active, active != 0),
            ..ThreadFocus::default()
        }
    }

    #[test]
    fn background_key_target_selects_writable_child_and_skips_passwords() {
        let focus = ThreadFocus {
            focus: (7, true),
            active: (1, true),
            ..ThreadFocus::default()
        };
        assert_eq!(
            background_key_target(focus, LastClick::Window(9), &[child(10, "RichEditD2DPT")], 1),
            Ok(KeyTarget::Focus(7))
        );
        let caret = ThreadFocus {
            caret: (8, true),
            ..ThreadFocus::default()
        };
        assert_eq!(
            background_key_target(caret, LastClick::None, &[child(10, "RichEditD2DPT")], 1),
            Ok(KeyTarget::Focus(8))
        );

        let mut hidden_tab = child(11, "RichEditD2DPT");
        hidden_tab.visible = false;
        let notepad_children = vec![
            child(10, "NotepadTextBox"),
            child(12, "RichEditD2DPT"),
            hidden_tab,
            child(13, "Windows.UI.Composition.DesktopWindowContentBridge"),
        ];
        assert_eq!(
            background_key_target(bg(1), LastClick::None, &notepad_children, 1),
            Ok(KeyTarget::UniqueText(12))
        );

        let mut clicked_wrapper = notepad_children.clone();
        clicked_wrapper[0].under_clicked = true;
        clicked_wrapper[1].under_clicked = true;
        assert_eq!(
            background_key_target(bg(1), LastClick::Window(10), &clicked_wrapper, 1),
            Ok(KeyTarget::ClickedText(12))
        );

        let mut pw = child(21, "EDIT");
        pw.password = true;
        let mut ro = child(22, "Edit");
        ro.read_only = true;
        let fixture_children = vec![child(20, "EDIT"), pw, ro, child(23, "BUTTON")];
        assert_eq!(
            background_key_target(bg(1), LastClick::None, &fixture_children, 1),
            Ok(KeyTarget::UniqueText(20))
        );

        let two_fields = vec![child(30, "EDIT"), child(31, "EDIT")];
        assert_eq!(
            background_key_target(bg(1), LastClick::None, &two_fields, 1),
            Ok(KeyTarget::AmbiguousText(1))
        );
        let mut clicked_31 = two_fields.clone();
        clicked_31[1].under_clicked = true;
        assert_eq!(
            background_key_target(bg(1), LastClick::Window(31), &clicked_31, 1),
            Ok(KeyTarget::ClickedText(31))
        );

        let mut custom = vec![child(40, "CustomEditorPane")];
        custom[0].under_clicked = true;
        assert_eq!(
            background_key_target(bg(1), LastClick::Window(40), &custom, 1),
            Ok(KeyTarget::Clicked(40))
        );
        assert_eq!(
            background_key_target(bg(99), LastClick::None, &custom, 1),
            Ok(KeyTarget::TopFallback(99))
        );
        assert_eq!(
            background_key_target(bg(0), LastClick::Window(1), &custom, 1),
            Ok(KeyTarget::TopFallback(1))
        );
    }

    #[test]
    fn a_click_on_the_top_window_never_moves_keys_to_another_field() {
        let plain = [child(52, "Edit")];
        assert_eq!(
            background_key_target(bg(1), LastClick::None, &plain, 9),
            Ok(KeyTarget::UniqueText(52))
        );
        assert_eq!(
            background_key_target(bg(1), LastClick::Window(9), &plain, 9),
            Ok(KeyTarget::TopFallback(1))
        );
        assert_eq!(
            background_key_target(bg(0), LastClick::Window(9), &plain, 9),
            Ok(KeyTarget::TopFallback(9))
        );
    }

    #[test]
    fn background_key_target_refuses_focus_in_another_process() {
        let notepad = [child(10, "RichEditD2DPT")];
        let foreign_focus = ThreadFocus {
            focus: (77, false),
            active: (1, true),
            ..ThreadFocus::default()
        };
        assert_eq!(
            background_key_target(foreign_focus, LastClick::None, &notepad, 1),
            Err("off_target_window")
        );
        assert_eq!(
            background_key_target(foreign_focus, LastClick::Window(10), &notepad, 1),
            Err("off_target_window")
        );
        let foreign_caret = ThreadFocus {
            caret: (78, false),
            ..ThreadFocus::default()
        };
        assert_eq!(
            background_key_target(foreign_caret, LastClick::None, &notepad, 1),
            Err("off_target_window")
        );
        let foreign_active = ThreadFocus {
            active: (79, false),
            ..ThreadFocus::default()
        };
        assert_eq!(
            background_key_target(foreign_active, LastClick::None, &notepad, 1),
            Err("off_target_window")
        );
        let mixed = ThreadFocus {
            focus: (7, true),
            caret: (78, false),
            ..ThreadFocus::default()
        };
        assert_eq!(
            background_key_target(mixed, LastClick::None, &notepad, 1),
            Err("off_target_window")
        );
    }

    #[test]
    fn background_key_target_refuses_a_clicked_password_field_of_any_class() {
        let mut winforms_pw = child(50, "WindowsForms10.EDIT.app.0.141b42a_r6_ad1");
        winforms_pw.text_control = false;
        winforms_pw.password = true;
        winforms_pw.under_clicked = true;
        assert_eq!(
            background_key_target(bg(1), LastClick::Window(50), &[winforms_pw.clone()], 1),
            Err(MAY_BE_PASSWORD)
        );
        let mut vcl_pw = child(51, "TEdit");
        vcl_pw.password = true;
        vcl_pw.under_clicked = true;
        let login = vec![child(52, "Edit"), vcl_pw];
        assert_eq!(
            background_key_target(bg(1), LastClick::Window(51), &login, 1),
            Err(MAY_BE_PASSWORD)
        );
        assert_eq!(
            background_key_target(bg(1), LastClick::Lost, &login, 1),
            Ok(KeyTarget::TopFallback(1))
        );
        let mut panel = child(60, "TPanel");
        panel.under_clicked = true;
        let mut inner_pw = child(61, "Edit");
        inner_pw.password = true;
        inner_pw.under_clicked = true;
        let mut inner_user = child(62, "Edit");
        inner_user.under_clicked = true;
        assert_eq!(
            background_key_target(bg(1), LastClick::Window(60), &[panel, inner_pw, inner_user], 1),
            Err(MAY_BE_PASSWORD)
        );
        assert_eq!(
            background_key_target(bg(1), LastClick::Window(70), &[child(52, "Edit")], 1),
            Err(MAY_BE_PASSWORD)
        );
        let mut unread = child(80, "CustomEditorPane");
        unread.password = true;
        unread.under_clicked = true;
        assert_eq!(
            background_key_target(bg(1), LastClick::Window(80), &[unread], 1),
            Err(MAY_BE_PASSWORD)
        );
        let focused = ThreadFocus {
            focus: (50, true),
            ..ThreadFocus::default()
        };
        assert_eq!(
            background_key_target(focused, LastClick::Window(50), &[winforms_pw], 1),
            Ok(KeyTarget::Focus(50))
        );
    }

    #[test]
    fn private_file_explorer_shared_windows_prefers_folder_window() {
        let rect = |w: f64, h: f64| [0.0, 0.0, w, h];
        let order = vec![
            (1, rect(1536.0, 864.0)),
            (3, rect(753.0, 420.0)),
            (2, rect(1536.0, 72.0)),
        ];
        let class = |h: isize| ["", "Progman", "Shell_TrayWnd", "CabinetWClass"][h as usize].to_string();
        assert_eq!(shared_windows(order.clone(), class), vec![(3, rect(753.0, 420.0))]);
        let desktop = vec![order[0], order[2]];
        assert_eq!(shared_windows(desktop.clone(), class), desktop);
    }
}

#[cfg(test)]
mod open_window_tests {
    use std::cell::Cell;

    use freefall_client_core::privacy::TargetBinding;

    use super::{AppWindowQuery, RawWindow, find_app_window};

    fn win(hwnd: isize, pid: u32, bounds: [i32; 4]) -> RawWindow {
        RawWindow {
            hwnd,
            pid,
            visible: true,
            bounds,
            ..Default::default()
        }
    }

    #[test]
    fn find_app_window_prefers_visible_main_over_minimized_and_skips_tiny_helpers() {
        let tiny_helper = win(99, 20, [0, 0, 1, 1]);
        let mut minimized = win(101, 20, [0, 0, 0, 0]);
        minimized.iconic = true;
        let visible = win(102, 20, [100, 100, 1200, 900]);
        let mut tray = win(201, 30, [0, 0, 1920, 40]);
        tray.class = "NotifyIconOverflowWindow".into();
        let mut folder = win(202, 30, [50, 50, 800, 600]);
        folder.class = "CabinetWClass".into();

        let image = |pid: u32| -> Option<String> {
            match pid {
                20 => Some(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe".into()),
                30 => Some(r"C:\Windows\explorer.exe".into()),
                _ => None,
            }
        };
        let pe_calls = Cell::new(0usize);
        let pe = |_: &str| {
            pe_calls.set(pe_calls.get() + 1);
            Vec::new()
        };

        let q = AppWindowQuery {
            exe_names: vec!["Microsoft Edge".into(), "msedge.exe".into()],
            display_names: vec!["Microsoft Edge".into()],
            ..Default::default()
        };
        assert_eq!(
            find_app_window(
                &[tiny_helper.clone(), minimized.clone(), visible],
                &q,
                &image,
                &|_| Some(1),
                &pe
            )
            .map(|m| (m.hwnd, m.iconic)),
            Some((102, false))
        );
        assert_eq!(pe_calls.get(), 0, "Tier 1 hit must not read PE metadata");
        assert_eq!(
            find_app_window(&[tiny_helper.clone(), minimized], &q, &image, &|_| Some(1), &pe)
                .map(|m| (m.hwnd, m.iconic)),
            Some((101, true))
        );
        assert_eq!(find_app_window(&[tiny_helper], &q, &image, &|_| Some(1), &pe), None);

        let exp_q = AppWindowQuery {
            exe_names: vec!["explorer.exe".into()],
            ..Default::default()
        };
        assert_eq!(
            find_app_window(&[tray.clone()], &exp_q, &image, &|_| Some(1), &pe),
            None
        );
        assert_eq!(
            find_app_window(&[tray, folder], &exp_q, &image, &|_| Some(1), &pe).map(|m| m.hwnd),
            Some(202)
        );
    }

    #[test]
    fn find_app_window_matches_wps_launcher_by_install_root_and_arbitrary_apps_by_pe_metadata() {
        let wps_win = win(301, 40, [80, 80, 1280, 900]);
        let word_win = win(302, 41, [80, 80, 1280, 900]);
        let image = |pid: u32| -> Option<String> {
            match pid {
                40 => Some(r"C:\Apps\Kingsoft\WPS Office\12.1.0.17147\office6\wps.exe".into()),
                41 => Some(r"C:\Program Files\Microsoft Office\root\Office16\WINWORD.EXE".into()),
                _ => None,
            }
        };

        // Tier 2: WPS shortcut target `ksolaunch.exe` matches running `wps.exe` under the same install tree.
        let wps_q = AppWindowQuery {
            exe_names: vec!["WPS Office".into(), "ksolaunch.exe".into()],
            install_exe_paths: vec![r"C:\Apps\Kingsoft\WPS Office\ksolaunch.exe".into()],
            ..Default::default()
        };
        assert_eq!(
            find_app_window(
                &[word_win.clone(), wps_win.clone()],
                &wps_q,
                &image,
                &|_| Some(1),
                &|_| Vec::new()
            )
            .map(|m| m.hwnd),
            Some(301)
        );

        // Tier 2 MUST NOT match Word when looking for Excel in the same Office16 directory.
        let excel_q = AppWindowQuery {
            exe_names: vec!["Excel".into(), "EXCEL.EXE".into()],
            install_exe_paths: vec![r"C:\Program Files\Microsoft Office\root\Office16\EXCEL.EXE".into()],
            ..Default::default()
        };
        assert_eq!(
            find_app_window(std::slice::from_ref(&word_win), &excel_q, &image, &|_| Some(1), &|_| {
                Vec::new()
            }),
            None
        );

        // Tier 3: even with no shortcut or install path, PE ProductName matches a running WPS window.
        let pe = |path: &str| {
            if path.ends_with("wps.exe") {
                vec!["WPS Office".into(), "WPS Writer".into()]
            } else {
                vec!["Microsoft Office".into(), "Microsoft Word".into()]
            }
        };
        let meta_only_q = AppWindowQuery {
            exe_names: vec!["WPS Office".into()],
            display_names: vec!["WPS Office".into()],
            ..Default::default()
        };
        assert_eq!(
            find_app_window(&[word_win, wps_win.clone()], &meta_only_q, &image, &|_| Some(1), &pe).map(|m| m.hwnd),
            Some(301)
        );

        // Private mode target binding prevents matching any other process.
        let private_q = AppWindowQuery {
            exe_names: vec!["wps.exe".into()],
            private_target: Some(TargetBinding {
                pid: 999,
                start_time: 1,
            }),
            ..Default::default()
        };
        assert_eq!(
            find_app_window(&[wps_win], &private_q, &image, &|p| Some(p as u64), &pe),
            None
        );

        // Tier 3b refuses ambiguous prefix matches across two distinct running apps,
        // while allowing multiple windows of the same unambiguous executable.
        let acro = win(401, 50, [0, 0, 900, 700]);
        let photo = win(402, 51, [0, 0, 900, 700]);
        let acro2 = win(403, 50, [20, 20, 920, 720]);
        let adobe_img = |pid: u32| match pid {
            50 => Some(r"C:\Program Files\Adobe\Acrobat\Acrobat.exe".into()),
            51 => Some(r"C:\Program Files\Adobe\Photoshop\Photoshop.exe".into()),
            _ => None,
        };
        let adobe_pe = |path: &str| {
            if path.ends_with("Acrobat.exe") {
                vec!["Adobe Acrobat".into()]
            } else {
                vec!["Adobe Photoshop".into()]
            }
        };
        let adobe_q = AppWindowQuery {
            display_names: vec!["Adobe".into()],
            ..Default::default()
        };
        assert_eq!(
            find_app_window(&[acro.clone(), photo], &adobe_q, &adobe_img, &|_| Some(1), &adobe_pe),
            None,
            "ambiguous vendor prefix across distinct apps must not guess"
        );
        assert_eq!(
            find_app_window(&[acro, acro2], &adobe_q, &adobe_img, &|_| Some(1), &adobe_pe).map(|m| m.hwnd),
            Some(401),
            "multiple windows of one app remain unambiguous"
        );
    }

    #[test]
    fn password_manager_rects_masks_exposed_vaults_and_ignores_browsers_and_see_through_covers() {
        let make = |hwnd: isize, pid: u32, bounds: [i32; 4]| RawWindow {
            hwnd,
            pid,
            visible: true,
            bounds,
            ..Default::default()
        };
        let raws = vec![
            // Topmost: Freefall's own capture-excluded overlay covering [0..400, 0..300] — must NOT uncover vault.
            RawWindow {
                excluded_from_capture: true,
                ..make(1, 100, [0, 0, 400, 300])
            },
            // Transparent layered overlay covering [0..400, 0..300] — must NOT uncover vault.
            RawWindow {
                see_through: true,
                ..make(2, 101, [0, 0, 400, 300])
            },
            // Opaque Chrome browser covering the left half [0..200, 0..300] (even with "1Password" in title!).
            make(3, 102, [0, 0, 200, 300]),
            // 1Password vault at [0..400, 0..300] -> only right half [200..400, 0..300] is exposed!
            make(4, 103, [0, 0, 400, 300]),
            // Windows Explorer showing Chinese Credential Manager at [500..800, 0..200].
            make(5, 104, [500, 0, 800, 200]),
            // Minimized Bitwarden vault — off screen, must not be masked.
            RawWindow {
                iconic: true,
                ..make(6, 105, [0, 400, 300, 600])
            },
            // KeePassXC fully covered by Chrome [0..200, 0..300] -> 0 exposed strips.
            make(7, 106, [10, 10, 150, 150]),
        ];
        let exe = |pid: u32| {
            Some(
                match pid {
                    100 => r"C:\Program Files\Freefall\bin\freefall-app.exe",
                    101 => r"C:\Windows\overlay.exe",
                    102 => r"C:\Program Files\Google\Chrome\Application\chrome.exe",
                    103 => r"C:\fixture\1Password\1Password.exe",
                    104 => r"C:\Windows\explorer.exe",
                    105 => r"C:\Program Files\Bitwarden\Bitwarden.exe",
                    _ => r"C:\Program Files\KeePassXC\KeePassXC.exe",
                }
                .to_string(),
            )
        };
        let title_calls = std::cell::RefCell::new(Vec::<isize>::new());
        let title = |hwnd: isize| {
            title_calls.borrow_mut().push(hwnd);
            match hwnd {
                3 => "1Password docs - Google Chrome".into(),
                5 => "控制面板 - 凭据管理器".into(),
                _ => String::new(),
            }
        };

        let rects = crate::winlist::password_manager_rects(&raws, &exe, &title);
        assert_eq!(rects, vec![[200.0, 0.0, 200.0, 300.0], [500.0, 0.0, 300.0, 200.0]]);
        // Only the Credential Manager host (explorer.exe, hwnd=5) should trigger a title lookup.
        assert_eq!(*title_calls.borrow(), vec![5]);
        assert!(crate::winlist::is_password_manager(
            r"C:\Windows\System32\CredentialUIBroker.exe",
            ""
        ));
        assert!(!crate::winlist::is_password_manager(
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            "Bitwarden Web Vault"
        ));

        // Private mode: unrelated vaults do not punch holes in Chrome (pid 102),
        // while a directly bound vault (pid 103) is masked in full even under Chrome.
        assert!(crate::winlist::password_manager_rects_for_pid(&raws, 102, &exe, &title).is_empty());
        assert_eq!(
            crate::winlist::password_manager_rects_for_pid(&raws, 103, &exe, &title),
            vec![[0.0, 0.0, 400.0, 300.0]]
        );
        assert_eq!(
            crate::winlist::password_manager_rects_for_pid(&raws, 104, &exe, &title),
            vec![[500.0, 0.0, 300.0, 200.0]]
        );
    }

    #[test]
    fn password_manager_rects_caps_fragmentation_by_failing_closed_to_bounding_box() {
        let mut raws = Vec::new();
        // 80 tiny opaque windows punching holes across a vault exceeds MAX_EXPOSED_PIECES (64).
        for i in 0..80 {
            let x = (i % 10) * 80 + 15;
            let y = (i / 10) * 60 + 15;
            raws.push(RawWindow {
                hwnd: i as isize + 1,
                pid: 1,
                visible: true,
                bounds: [x, y, x + 20, y + 20],
                ..Default::default()
            });
        }
        raws.push(RawWindow {
            hwnd: 999,
            pid: 2,
            visible: true,
            bounds: [0, 0, 800, 500],
            ..Default::default()
        });
        let exe = |pid: u32| {
            Some(if pid == 2 {
                r"C:\fixture\Bitwarden\Bitwarden.exe".into()
            } else {
                r"C:\Windows\notepad.exe".into()
            })
        };
        let rects = crate::winlist::password_manager_rects(&raws, &exe, &|_| String::new());
        assert!(!rects.is_empty());
        assert!(rects.len() <= 64, "piece count must stay bounded: {}", rects.len());
        assert_eq!(rects, vec![[0.0, 0.0, 800.0, 500.0]]);
    }
}
