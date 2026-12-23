//! Small Windows lookups the app needs: light or dark, the DPI where a
//! point is, the work area, input methods, the app in front, the brain's
//! Python, the clipboard.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardLayoutList, HKL};
use windows::core::w;

use crate::ui::theme::Appearance;

/// Settings > Personalization > Colors > "Choose your app mode".
pub fn appearance() -> Appearance {
    let mut value = 1u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: a DWORD read into a local.
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    if err.is_ok() && value == 0 {
        Appearance::Dark
    } else {
        Appearance::Light
    }
}

/// The scale (1.0 at 96 DPI) of the monitor showing `p`.
pub fn scale_at(p: POINT) -> f32 {
    let (mut x, mut y) = (96u32, 96u32);
    // SAFETY: plain lookups.
    unsafe {
        let m = MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST);
        let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut x, &mut y);
    }
    x.max(96) as f32 / 96.0
}

/// The work area (screen minus taskbar) and full bounds of the monitor showing `p`.
pub fn monitor_at(p: POINT) -> (RECT, RECT) {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: plain lookups.
    unsafe {
        let m = MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST);
        let _ = GetMonitorInfoW(m, &mut info);
    }
    (info.rcWork, info.rcMonitor)
}

/// Is a Chinese, Japanese or Korean input method installed? Those use
/// Ctrl+Space to switch, so the app picks another shortcut (as the Mac app
/// moves its talk key off an input-source shortcut).
pub fn has_east_asian_ime() -> bool {
    let mut list = [HKL::default(); 32];
    // SAFETY: fills the local array.
    let n = unsafe { GetKeyboardLayoutList(Some(&mut list)) }.max(0) as usize;
    list[..n.min(32)].iter().any(|h| {
        let primary = (h.0 as usize & 0x3FF) as u16;
        matches!(primary, 0x04 | 0x11 | 0x12)
    })
}

/// Put `text` on the clipboard (retrying briefly when another app holds it).
pub fn copy(owner: HWND, text: &str) -> bool {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: the clipboard owns the memory once SetClipboardData succeeds; otherwise we free it.
    unsafe {
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(Some(owner)).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if !opened {
            return false;
        }
        let ok = (|| {
            EmptyClipboard().ok()?;
            let mem = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2).ok()?;
            let p = GlobalLock(mem) as *mut u16;
            if p.is_null() {
                let _ = GlobalFree(Some(mem));
                return None;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
            let _ = GlobalUnlock(mem);
            match SetClipboardData(13 /* CF_UNICODETEXT */, Some(HANDLE(mem.0))) {
                Ok(h) => Some(h),
                Err(_) => {
                    let _ = GlobalFree(Some(mem));
                    None
                }
            }
        })()
        .is_some();
        let _ = CloseClipboard();
        ok
    }
}

/// How to start the brain on this PC, if the app can: the Python bundled
/// with the installer (`brain\python\python.exe` beside the app or one folder
/// above `bin\`), else a development checkout's `.venv` in a folder above the app.
pub fn brain_command(exe: &Path) -> Option<(PathBuf, Vec<&'static str>, bool)> {
    let dir = exe.parent()?;
    for root in [Some(dir), dir.parent()].into_iter().flatten() {
        let bundled = root.join("brain").join("python").join("python.exe");
        if bundled.is_file() {
            // -I: isolated, so user site-packages and PYTHONPATH cannot load code
            // into the brain; -u keeps its log unbuffered (-I ignores PYTHONUNBUFFERED);
            // -X utf8 guarantees UTF-8 pipes on Chinese/non-UTF-8 Windows code pages.
            return Some((bundled, vec!["-I", "-B", "-u", "-X", "utf8"], true));
        }
    }
    dir.ancestors()
        .take(5)
        .map(|d| d.join(".venv").join("Scripts").join("python.exe"))
        .find(|p| p.is_file())
        .map(|p| (p, vec!["-B", "-u", "-X", "utf8"], false))
}

const QWEN_ASR_SETUP_SCRIPT: &str = include_str!("../../../../../scripts/setup-qwen-asr.ps1");

/// Locate `scripts\setup-qwen-asr.ps1` beside the install or repo checkout, or
/// materialize the embedded copy into `%APPDATA%\Freefall\setup-qwen-asr.ps1`.
pub fn qwen_asr_setup_script(exe: &Path) -> Option<PathBuf> {
    if let Some(dir) = exe.parent()
        && let Some(found) = dir
            .ancestors()
            .take(6)
            .map(|d| d.join("scripts").join("setup-qwen-asr.ps1"))
            .find(|p| p.is_file())
    {
        return Some(found);
    }
    let dir = data_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let target = dir.join("setup-qwen-asr.ps1");
    let tmp = dir.join(format!("setup-qwen-asr.{}.tmp", std::process::id()));
    std::fs::write(&tmp, QWEN_ASR_SETUP_SCRIPT).ok()?;
    if std::fs::rename(&tmp, &target).is_err() {
        let _ = std::fs::remove_file(&target);
        if std::fs::rename(&tmp, &target).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
    }
    Some(target)
}

const LLAMA_SETUP_SCRIPT: &str = include_str!("../../../../../scripts/setup-llama-server.ps1");

/// Locate `scripts\setup-llama-server.ps1` beside the install or repo checkout, or
/// materialize the embedded copy into `%APPDATA%\Freefall\setup-llama-server.ps1`.
pub fn llama_setup_script(exe: &Path) -> Option<PathBuf> {
    if let Some(dir) = exe.parent()
        && let Some(found) = dir
            .ancestors()
            .take(6)
            .map(|d| d.join("scripts").join("setup-llama-server.ps1"))
            .find(|p| p.is_file())
    {
        return Some(found);
    }
    let dir = data_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let target = dir.join("setup-llama-server.ps1");
    let tmp = dir.join(format!("setup-llama-server.{}.tmp", std::process::id()));
    std::fs::write(&tmp, LLAMA_SETUP_SCRIPT).ok()?;
    if std::fs::rename(&tmp, &target).is_err() {
        let _ = std::fs::remove_file(&target);
        if std::fs::rename(&tmp, &target).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
    }
    Some(target)
}

/// The brain's own config file (`~/.config/freefall/config.toml`), where a
/// custom base URL for a model can be set.
pub fn brain_config_text() -> Option<String> {
    let home = std::env::var_os("USERPROFILE")?;
    std::fs::read_to_string(PathBuf::from(home).join(".config").join("freefall").join("config.toml")).ok()
}

/// `%APPDATA%\Freefall`.
pub fn data_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Freefall")
}

/// Seconds to add to UTC for local time, daylight saving included.
pub fn utc_offset() -> i64 {
    use windows::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
    let mut tz = TIME_ZONE_INFORMATION::default();
    // SAFETY: fills a local struct.
    let id = unsafe { GetTimeZoneInformation(&mut tz) };
    let extra = match id {
        2 => tz.DaylightBias,
        1 => tz.StandardBias,
        _ => 0,
    };
    -((tz.Bias + extra) as i64) * 60
}

const RUN_KEY: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");

/// Does Freefall open at sign-in (its value under the Run key)?
pub fn opens_at_sign_in() -> bool {
    use windows::Win32::System::Registry::RRF_RT_REG_SZ;
    // SAFETY: a presence check, no data read.
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            w!("Freefall"),
            RRF_RT_REG_SZ,
            None,
            None,
            None,
        )
        .is_ok()
    }
}

pub fn set_open_at_sign_in(on: bool) {
    use windows::Win32::System::Registry::{REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW};
    // SAFETY: writes or removes our own value under HKCU's Run key.
    unsafe {
        if on {
            let Ok(exe) = std::env::current_exe() else { return };
            let value: Vec<u16> = format!("\"{}\"", exe.display())
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let _ = RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                w!("Freefall"),
                REG_SZ.0,
                Some(value.as_ptr() as *const _),
                (value.len() * 2) as u32,
            );
        } else {
            let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, w!("Freefall"));
        }
    }
}

/// Open a folder in Explorer.
pub fn open_folder(p: &Path) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let _ = std::fs::create_dir_all(p);
    let path: Vec<u16> = p
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: opens a folder with the shell.
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            windows::core::PCWSTR(path.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

/// Open a `ms-settings:` page.
pub fn open_settings(uri: &str) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let uri: Vec<u16> = uri.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: hands a settings URI to the shell.
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            windows::core::PCWSTR(uri.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

/// The first-run permissions, in `onboarding::PERMISSIONS` order: acting in
/// apps (Windows has no switch for it), screen capture, the microphone.
pub fn permissions() -> [bool; 3] {
    let capture = crate::win::consent_allows("graphicsCaptureProgrammatic")
        && (crate::frame::CaptureMode::from_env().may_omit_yellow_border()
            || crate::win::capture::is_supported().unwrap_or(false));
    [true, capture, crate::win::consent_allows("microphone")]
}

/// Names of visible running desktop apps (sorted, unique, excluding Freefall
/// itself) for the Private mode & App Notes pickers.
pub fn running_apps(saved: &str) -> Vec<String> {
    let me = std::process::id();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let saved = saved.trim();
    if !saved.is_empty() && seen.insert(saved.to_ascii_lowercase()) {
        out.push(saved.to_string());
    }
    for w in crate::win::probe::raw_windows() {
        if !w.visible || w.cloaked {
            continue;
        }
        let pid = w.pid;
        if pid == me || pid == 0 {
            continue;
        }
        let Some(path) = crate::win::probe::image_path(pid) else {
            continue;
        };
        let Some(stem) = Path::new(&path).file_stem().map(|s| s.to_string_lossy().into_owned()) else {
            continue;
        };
        if stem.is_empty()
            || stem.eq_ignore_ascii_case("ApplicationFrameHost")
            || stem.eq_ignore_ascii_case("TextInputHost")
            || stem.eq_ignore_ascii_case("ShellExperienceHost")
            || stem.eq_ignore_ascii_case("SearchHost")
            || stem.eq_ignore_ascii_case("StartMenuExperienceHost")
            || stem.eq_ignore_ascii_case("freefall-app")
            || stem.eq_ignore_ascii_case("freefall-windows")
        {
            continue;
        }
        if seen.insert(stem.to_ascii_lowercase()) {
            out.push(stem);
        }
    }
    out.sort_by_key(|a| a.to_ascii_lowercase());
    out
}

/// Probe `codex login status` on Windows (never opens credential files; returns category only).
pub fn check_codex_sign_in() -> crate::ui::brain::ChatGptSignIn {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    let candidates = codex_candidates();
    let Some(exe) = candidates.into_iter().find(|p| p.is_file()) else {
        return crate::ui::brain::ChatGptSignIn::Missing;
    };
    let mut cmd = if exe
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
    {
        let mut c = std::process::Command::new("cmd.exe");
        c.args(["/C", &exe.to_string_lossy(), "login", "status"]);
        c
    } else {
        let mut c = std::process::Command::new(&exe);
        c.args(["login", "status"]);
        c
    };
    cmd.creation_flags(0x0800_0000 /* CREATE_NO_WINDOW */)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match cmd.output() {
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            if !out.stderr.is_empty() {
                text.push('\n');
                text.push_str(&String::from_utf8_lossy(&out.stderr));
            }
            crate::ui::brain::classify_codex_login(out.status.code().unwrap_or(1), &text)
        }
        Err(_) => crate::ui::brain::ChatGptSignIn::Missing,
    }
}

fn codex_candidates() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(explicit) = std::env::var("FREEFALL_CODEX_BIN") {
        let p = PathBuf::from(explicit.trim());
        if p.is_absolute() {
            return vec![p];
        }
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(appdata).join("npm"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let l = PathBuf::from(local);
        dirs.push(l.join("Programs").join("codex"));
        dirs.push(l.join("Microsoft").join("WinGet").join("Links"));
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let h = PathBuf::from(home);
        dirs.push(h.join(".local").join("bin"));
        dirs.push(h.join(".cargo").join("bin"));
        dirs.push(h.join(".bun").join("bin"));
        dirs.push(h.join(".volta").join("bin"));
    }
    if let Ok(path) = std::env::var("PATH") {
        for entry in std::env::split_paths(&path) {
            if entry.is_absolute() {
                dirs.push(entry);
            }
        }
    }
    let mut out = Vec::new();
    for d in dirs {
        for name in ["codex.exe", "codex.cmd", "codex"] {
            out.push(d.join(name));
        }
    }
    out
}

/// Safe fallback font family for GDI native edit controls on Windows 10/11.
pub fn edit_font_family(mono: bool) -> &'static str {
    if mono { "Consolas" } else { "Segoe UI" }
}

/// Show a native Windows folder picker (`IFileOpenDialog` with `FOS_PICKFOLDERS`).
/// Must be called on a dedicated STA thread (not directly inside a WndProc handler).
pub fn pick_folder(owner: HWND, title: &str) -> Option<PathBuf> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::{
        FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
    };
    use windows::core::PCWSTR;

    struct StaGuard;
    impl Drop for StaGuard {
        fn drop(&mut self) {
            // SAFETY: balances the matching successful CoInitializeEx on this helper thread.
            unsafe { CoUninitialize() };
        }
    }

    // SAFETY: COM dialog lives solely on this STA helper thread; returned shell string is freed with CoTaskMemFree.
    unsafe {
        if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
            return None;
        }
        let _guard = StaGuard;
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dialog.GetOptions().unwrap_or_default();
        dialog
            .SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)
            .ok()?;
        let title_w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let _ = dialog.SetTitle(PCWSTR(title_w.as_ptr()));
        dialog.Show(Some(owner)).ok()?;
        let item = dialog.GetResult().ok()?;
        let ptr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = ptr.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(ptr.0 as *const core::ffi::c_void));
        path
    }
}
