//! API keys in Windows Credential Manager (the Mac app keeps them in the
//! login Keychain): one generic credential per key, named
//! `Freefall/<ACCOUNT>` (for example `Freefall/OPENAI_API_KEY`), kept for
//! this user on this PC. Values are read only to hand them to the brain the
//! app starts; they never go to a file, a log or the WebSocket.

use windows::Win32::Security::Credentials::{
    CRED_FLAGS, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW,
    CredWriteW,
};
use windows::core::{PCWSTR, PWSTR};

use super::render::wide;

fn target(account: &str) -> Vec<u16> {
    wide(&format!("Freefall/{account}"))
}

/// Save (or replace) the key for `account`.
pub fn save(account: &str, value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() || !trimmed.chars().all(|c| c.is_ascii_graphic()) {
        return false;
    }
    let mut name = target(account);
    let mut user = wide(account);
    let mut blob: Vec<u8> = trimmed.as_bytes().to_vec();
    let Ok(size) = u32::try_from(blob.len()) else {
        return false;
    };
    let cred = CREDENTIALW {
        Flags: CRED_FLAGS(0),
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(name.as_mut_ptr()),
        CredentialBlobSize: size,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        UserName: PWSTR(user.as_mut_ptr()),
        ..Default::default()
    };
    // SAFETY: every pointer in `cred` points at locals that outlive the call.
    let ok = unsafe { CredWriteW(&cred, 0).is_ok() };
    for b in &mut blob {
        // SAFETY: volatile zeroing of our own Vec buffer before drop.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    ok
}

/// The key for `account`, if one is saved.
pub fn read(account: &str) -> Option<String> {
    let name = target(account);
    let mut p: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: CredReadW fills `p`, which we free with CredFree.
    unsafe {
        CredReadW(PCWSTR(name.as_ptr()), CRED_TYPE_GENERIC, None, &mut p).ok()?;
        if p.is_null() {
            return None;
        }
        let c = &*p;
        let bytes = if c.CredentialBlob.is_null() || c.CredentialBlobSize == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec()
        };
        CredFree(p as *const _);
        match String::from_utf8(bytes) {
            Ok(mut raw) => {
                let trimmed = raw.trim();
                let valid = !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_graphic());
                if !valid {
                    super::win32::zero_string(&mut raw);
                    return None;
                }
                if trimmed.len() == raw.len() {
                    Some(raw)
                } else {
                    let clean = trimmed.to_string();
                    super::win32::zero_string(&mut raw);
                    Some(clean)
                }
            }
            Err(err) => {
                let mut raw = err.into_bytes();
                for b in &mut raw {
                    std::ptr::write_volatile(b, 0);
                }
                std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
                None
            }
        }
    }
}

pub fn has(account: &str) -> bool {
    if let Some(mut v) = read(account) {
        super::win32::zero_string(&mut v);
        true
    } else {
        false
    }
}

/// Delete the saved key for `account`, if present.
pub fn delete(account: &str) -> bool {
    let name = target(account);
    // SAFETY: deletes our own generic credential entry by target name.
    unsafe { CredDeleteW(PCWSTR(name.as_ptr()), CRED_TYPE_GENERIC, None).is_ok() }
}
