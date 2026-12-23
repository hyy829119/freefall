//! The real Windows backends. Compiled on Windows only; every decision they
//! make lives in the OS-neutral modules next to this one, tested on any OS.

pub mod ax;
pub mod capture;
pub mod input;
pub mod jpeg;
pub mod monitor;
pub mod probe;

use freefall_client_core::backend::Backends;
use freefall_client_core::privacy::TargetBinding;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::core::w;

use crate::frame::{self, ConsentDenial, ConsentSnapshot};
use crate::winlist;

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
            RRF_RT_REG_SZ,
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
            RRF_RT_REG_DWORD,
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

/// Once per process, on the thread that runs the session: per-monitor DPI
/// awareness (every coordinate is a physical pixel) and a COM apartment.
pub fn init() -> Result<(), String> {
    // SAFETY: process-wide settings, called before any window or COM object.
    unsafe {
        // Fails when already set (by a manifest): fine either way.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() {
            return Err(format!("COM: {}", windows::core::Error::from(hr)));
        }
    }
    Ok(())
}

/// The app instance for `--private NAME`: the process of the topmost visible
/// window whose executable is NAME.exe (a Store app's through its frame).
/// When none matches, the error lists the windows that were considered.
pub fn find_target(name: &str) -> Result<TargetBinding, String> {
    winlist::find_target_in(
        &probe::raw_windows(),
        name,
        &probe::memo_start_time(),
        &probe::image_path,
        &probe::title,
    )
}

/// Capture, UI Automation, input and the process probe. `target` is the
/// bound instance in Private mode; None for full screen.
pub fn backends(target: Option<TargetBinding>, background: bool) -> Result<Backends, String> {
    Ok(Backends {
        capture: Box::new(capture::WinCapture::new(target)?),
        ax: Box::new(ax::WinAx::new(background)?),
        input: Box::new(input::WinInput::default()),
        probe: Box::new(probe::WinProbe),
    })
}
