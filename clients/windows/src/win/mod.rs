//! The real Windows backends. Compiled on Windows only; every decision they
//! make lives in the OS-neutral modules next to this one, tested on any OS.

pub mod ax;
pub mod capture;
pub mod gui;
pub mod input;
pub mod jpeg;
pub mod monitor;
pub mod probe;

use freefall_client_core::backend::Backends;
use freefall_client_core::offthread::{LIMIT, OffThread};
use freefall_client_core::privacy::TargetBinding;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY, RegGetValueW,
};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RO_INIT_SINGLETHREADED, RoInitialize};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::core::w;

use crate::frame::{self, CaptureMode, ConsentDenial, ConsentSnapshot};
use crate::winlist;

/// Once per process, on worker threads: per-monitor DPI awareness and WinRT/COM
/// MTA (`RoInitialize` initializes both WinRT activation and the COM MTA,
/// avoiding `CO_E_NOTINITIALIZED` from WinRT APIs such as Windows.Graphics.Capture).
pub fn init() -> Result<(), String> {
    // SAFETY: process-wide settings, called before any window or WinRT/COM object.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if let Err(e) = RoInitialize(RO_INIT_MULTITHREADED)
            && e.code() != RPC_E_CHANGED_MODE
        {
            return Err(format!("WinRT/COM: {e}"));
        }
    }
    Ok(())
}

/// On the Win32 UI thread: per-monitor DPI awareness and WinRT/COM STA
/// (required by ShellExecuteW, OLE drag/clipboard, SAPI, and UI-thread WinRT).
pub fn init_sta() -> Result<(), String> {
    // SAFETY: called once on the UI thread before creating windows.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if let Err(e) = RoInitialize(RO_INIT_SINGLETHREADED)
            && e.code() != RPC_E_CHANGED_MODE
        {
            return Err(format!("WinRT/COM STA: {e}"));
        }
    }
    Ok(())
}

fn read_reg_sz(root: HKEY, key: &str) -> Option<String> {
    let key: Vec<u16> = key.encode_utf16().chain(std::iter::once(0)).collect();
    let mut buf = [0u16; 64];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: reads one REG_SZ value ("Value") into a stack buffer of `len` bytes.
    unsafe {
        RegGetValueW(
            root,
            windows::core::PCWSTR(key.as_ptr()),
            w!("Value"),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut len),
        )
        .ok()
        .ok()?;
    }
    let n = (len as usize / 2).min(buf.len());
    let text = String::from_utf16_lossy(&buf[..n]);
    Some(text.trim_end_matches('\0').to_string())
}

fn read_reg_dword(root: HKEY, key: &str, value_name: &str) -> Option<u32> {
    let key: Vec<u16> = key.encode_utf16().chain(std::iter::once(0)).collect();
    let val: Vec<u16> = value_name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut data = 0u32;
    let mut len = std::mem::size_of::<u32>() as u32;
    // SAFETY: reads one REG_DWORD value into a local u32.
    unsafe {
        RegGetValueW(
            root,
            windows::core::PCWSTR(key.as_ptr()),
            windows::core::PCWSTR(val.as_ptr()),
            RRF_RT_REG_DWORD | RRF_SUBKEY_WOW6464KEY,
            None,
            Some(&mut data as *mut u32 as *mut _),
            Some(&mut len),
        )
        .ok()
        .ok()?;
    }
    Some(data)
}

/// Evaluate Windows Privacy & Group Policy status for a capability
/// (`graphicsCaptureProgrammatic`, `microphone`, etc.) across `AppPrivacy`
/// Group Policy (`HKLM` and `HKCU`), machine/user `ConsentStore`, `NonPackaged`,
/// and the current executable's per-app `NonPackaged\<encoded-exe>` key.
pub fn consent_status(capability: &str) -> Result<(), ConsentDenial> {
    let base =
        format!("Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\{capability}");
    let nonpackaged = format!("{base}\\NonPackaged");
    let policy_name = frame::app_privacy_policy_value_name(capability);
    let group_policy_hklm = policy_name.and_then(|name| {
        read_reg_dword(
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Policies\Microsoft\Windows\AppPrivacy",
            name,
        )
    });
    let group_policy_hkcu = policy_name.and_then(|name| {
        read_reg_dword(
            HKEY_CURRENT_USER,
            r"SOFTWARE\Policies\Microsoft\Windows\AppPrivacy",
            name,
        )
    });
    let hklm = read_reg_sz(HKEY_LOCAL_MACHINE, &base);
    let hklm_nonpackaged = read_reg_sz(HKEY_LOCAL_MACHINE, &nonpackaged);
    let hkcu = read_reg_sz(HKEY_CURRENT_USER, &base);
    let hkcu_nonpackaged = read_reg_sz(HKEY_CURRENT_USER, &nonpackaged);
    let app_key = std::env::current_exe()
        .ok()
        .and_then(|p| frame::encode_nonpackaged_exe_key(&p.to_string_lossy()))
        .map(|encoded| format!("{nonpackaged}\\{encoded}"));
    let hklm_app = app_key.as_deref().and_then(|k| read_reg_sz(HKEY_LOCAL_MACHINE, k));
    let hkcu_app = app_key.as_deref().and_then(|k| read_reg_sz(HKEY_CURRENT_USER, k));
    frame::evaluate_consent(ConsentSnapshot {
        group_policy_hklm,
        group_policy_hkcu,
        hklm: hklm.as_deref(),
        hklm_nonpackaged: hklm_nonpackaged.as_deref(),
        hklm_app: hklm_app.as_deref(),
        hkcu: hkcu.as_deref(),
        hkcu_nonpackaged: hkcu_nonpackaged.as_deref(),
        hkcu_app: hkcu_app.as_deref(),
    })
}

/// A Windows privacy switch under `AppPrivacy` Group Policy and
/// `CapabilityAccessManager`'s `ConsentStore`: false wherever Windows explicitly
/// denies this capability for Group Policy, this PC, this user, desktop
/// (`NonPackaged`) apps, or this executable.
pub fn consent_allows(capability: &str) -> bool {
    consent_status(capability).is_ok()
}

/// The app instance for `--private NAME` (the executable) or `--private
/// pid:N` (one process): the process of the topmost visible window, or of
/// the named pid.
pub fn find_target(spec: &str) -> Result<TargetBinding, String> {
    winlist::find_target(&probe::windows(), spec, &probe::image_path)
}

/// File Explorer for `--private explorer` in Background and Drive: the
/// explorer.exe process that owns the topmost folder window, which is not the
/// shell's process when folder windows run in a separate process.
pub fn find_folder_target() -> Option<TargetBinding> {
    let pid = crate::launch::folder_owner(&probe::raw_windows(), &probe::image_path)?;
    Some(TargetBinding {
        pid,
        start_time: probe::start_time(pid)?,
    })
}

/// Spawn `cmd` without handing it this process's own standard handles so a
/// launched app never keeps the client's stdout/stderr pipes open.
pub fn spawn_alone(cmd: &mut std::process::Command) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{
        GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation,
    };
    let raws = [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ];
    let mut cleared = Vec::new();
    for raw in raws {
        let h = HANDLE(raw);
        if raw.is_null() || h.is_invalid() {
            continue;
        }
        let mut flags = 0u32;
        // SAFETY: this process's own standard handles; only their inherit
        // flag changes, and it is restored below.
        let inherits = unsafe { GetHandleInformation(h, &mut flags) }.is_ok() && flags & HANDLE_FLAG_INHERIT.0 != 0;
        if inherits && unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0)) }.is_ok() {
            cleared.push(h);
        }
    }
    let spawned = cmd.spawn().map(drop);
    for h in cleared {
        // SAFETY: as above.
        let _ = unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) };
    }
    spawned
}

/// Capture, UI Automation, input and the process probe. `target` is the
/// bound instance in Private mode; None for full screen. Honors `FREEFALL_CAPTURE`
/// (default: WGC).
pub fn backends(target: Option<TargetBinding>, background: bool) -> Result<Backends, String> {
    backends_with_capture(target, background, CaptureMode::from_env())
}

/// Same as [`backends`], with custom GUI Drive controls (smooth glide, speed, interruption).
pub(crate) fn backends_with_controls_on_display(
    target: Option<TargetBinding>,
    background: bool,
    selected: Option<capture::DisplayHandle>,
    controls: input::DriveControls,
) -> Result<Backends, String> {
    backends_full(target, background, CaptureMode::from_env(), selected, controls)
}

/// Same as [`backends`], with an explicit [`CaptureMode`].
pub fn backends_with_capture(
    target: Option<TargetBinding>,
    background: bool,
    capture_mode: CaptureMode,
) -> Result<Backends, String> {
    backends_with_capture_on_display(target, background, capture_mode, None)
}

/// Same as [`backends_with_capture`], optionally pinning full-screen capture to
/// one monitor handle (`--display N`, #1308).
pub(crate) fn backends_with_capture_on_display(
    target: Option<TargetBinding>,
    background: bool,
    capture_mode: CaptureMode,
    selected: Option<capture::DisplayHandle>,
) -> Result<Backends, String> {
    backends_full(
        target,
        background,
        capture_mode,
        selected,
        input::DriveControls::default(),
    )
}

fn backends_full(
    target: Option<TargetBinding>,
    background: bool,
    capture_mode: CaptureMode,
    selected: Option<capture::DisplayHandle>,
    controls: input::DriveControls,
) -> Result<Backends, String> {
    let capture = capture::WinCapture::new_with_mode_on_display(target, capture_mode, selected)?;
    // Only UI Automation waits for other programs, so it gets its own thread (#1782).
    let ax = OffThread::start(LIMIT, Box::new(monitor::signals), move |permit| {
        init()?;
        ax::WinAx::new(background, permit)
    })?;
    Ok(Backends {
        capture: Box::new(capture),
        ax: Box::new(ax),
        input: Box::new(input::WinInput::with_controls(controls)),
        probe: Box::new(probe::WinProbe),
    })
}
