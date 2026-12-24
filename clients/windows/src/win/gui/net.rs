//! The key check's network: one HTTPS GET with WinHTTP (the system's proxy
//! settings, no cookies, no cache, no redirects), returning only the status.
//! The body is never read.

use windows::Win32::Networking::WinHttp::{
    URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_ADDREQ_FLAG_ADD,
    WINHTTP_DISABLE_COOKIES, WINHTTP_FLAG_REFRESH, WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS,
    WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders,
    WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::core::{PCWSTR, w};

use crate::ui::disclosure;
use crate::ui::keycheck::Request;

struct Handle(*mut core::ffi::c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: a handle WinHTTP gave us, closed once.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// GET `r.url` with its headers; the HTTP status, or None without an answer.
pub fn status(r: &Request) -> Option<u16> {
    let url: Vec<u16> = r.url.encode_utf16().collect();
    let mut host = vec![0u16; 256];
    let mut path = vec![0u16; 2048];
    let mut parts = URL_COMPONENTS {
        dwStructSize: size_of::<URL_COMPONENTS>() as u32,
        lpszHostName: windows::core::PWSTR(host.as_mut_ptr()),
        dwHostNameLength: host.len() as u32,
        lpszUrlPath: windows::core::PWSTR(path.as_mut_ptr()),
        dwUrlPathLength: path.len() as u32,
        ..Default::default()
    };
    // SAFETY: WinHTTP calls with buffers and handles that live through them.
    unsafe {
        WinHttpCrackUrl(&url, 0, &mut parts).ok()?;
        if parts.nScheme.0 != 1 && parts.nScheme.0 != 2 {
            // Only HTTP (1) or HTTPS (2).
            return None;
        }
        let secure = parts.nScheme.0 == 2; // INTERNET_SCHEME_HTTPS
        host.truncate(parts.dwHostNameLength as usize);
        let host_str = String::from_utf16_lossy(&host);
        let access_type = if disclosure::is_loopback(&host_str) {
            // Never route loopback key checks through a system proxy (matches Python trust_env=False).
            WINHTTP_ACCESS_TYPE_NO_PROXY
        } else {
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
        };
        host.push(0);
        path.truncate(parts.dwUrlPathLength as usize);
        if path.is_empty() {
            path.push(b'/' as u16);
        }
        path.push(0);
        let session = Handle(WinHttpOpen(
            w!("Freefall"),
            access_type,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        ));
        if session.0.is_null() {
            return None;
        }
        let _ = WinHttpSetTimeouts(session.0, 10_000, 10_000, 10_000, 10_000);
        let connect = Handle(WinHttpConnect(session.0, PCWSTR(host.as_ptr()), parts.nPort, 0));
        if connect.0.is_null() {
            return None;
        }
        let flags = WINHTTP_FLAG_REFRESH.0 | if secure { WINHTTP_FLAG_SECURE.0 } else { 0 };
        let request = Handle(WinHttpOpenRequest(
            connect.0,
            w!("GET"),
            PCWSTR(path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_OPEN_REQUEST_FLAGS(flags),
        ));
        if request.0.is_null() {
            return None;
        }
        let no_cookies = WINHTTP_DISABLE_COOKIES;
        let _ = WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_DISABLE_FEATURE,
            Some(std::slice::from_raw_parts(
                &no_cookies as *const u32 as *const u8,
                size_of::<u32>(),
            )),
        );
        // A redirect could carry the key somewhere else: fail closed if disabling redirects fails.
        let never: u32 = windows::Win32::Networking::WinHttp::WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        WinHttpSetOption(
            Some(request.0),
            windows::Win32::Networking::WinHttp::WINHTTP_OPTION_REDIRECT_POLICY,
            Some(std::slice::from_raw_parts(
                &never as *const u32 as *const u8,
                size_of::<u32>(),
            )),
        )
        .ok()?;
        for (k, v) in &r.headers {
            if !k.is_ascii() || !v.is_ascii() || k.chars().any(|c| c.is_control()) || v.chars().any(|c| c.is_control())
            {
                return None;
            }
            let mut line: Vec<u16> = format!("{k}: {v}").encode_utf16().collect();
            let added = WinHttpAddRequestHeaders(request.0, &line, WINHTTP_ADDREQ_FLAG_ADD);
            for w in &mut line {
                std::ptr::write_volatile(w, 0);
            }
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
            added.ok()?;
        }
        WinHttpSendRequest(request.0, None, None, 0, 0, 0).ok()?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut()).ok()?;
        let mut code: u32 = 0;
        let mut size = size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut code as *mut u32 as *mut _),
            &mut size,
            std::ptr::null_mut(),
        )
        .ok()?;
        u16::try_from(code).ok()
    }
}
