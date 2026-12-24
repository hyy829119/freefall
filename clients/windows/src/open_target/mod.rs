//! Safe target validation and OS-neutral dynamic app discovery helpers for
//! `open "<target>"` on Windows, mirror of `app/Sources/FreefallCore/OpenTarget.swift`.
//!
//! Refuses dangerous URI schemes (`file:`, `javascript:`, `cmd:`, `ms-msdt:`,
//! etc.), allows only validated `http:`, `https:`, `mailto:`, existing plain
//! folders, and safe app names.
//!
//! Third-party apps and browsers are never enumerated in a hardcoded table:
//! - Generic browser requests (`"browser"`, `"default browser"`, `"浏览器"`)
//!   resolve through the Windows `UserChoice` registry command (`parse_command_exe`).
//! - Arbitrary installed apps resolve through Start Menu / Desktop `.lnk`
//!   shortcuts (`parse_lnk`, including Squirrel `--processStart` arguments),
//!   Windows `App Paths` registry entries, install-root descendant matching for
//!   launcher stubs (for example `WPS Office\ksolaunch.exe -> ...\wps.exe`,
//!   `DingtalkLauncher.exe -> ...\DingTalk.exe`), and zero-unsafe PE
//!   `VS_VERSION_INFO` (`ProductName` / `FileDescription`) inspection.
//! - Built-in Windows components (`notepad`, `calc`, `mspaint`, `explorer`,
//!   `wt`, `ms-settings:`) plus a small set of system-shipped/non-obvious
//!   executable aliases remain as a fast path.

mod discovery;
mod parsers;
#[cfg(test)]
mod tests;

pub use discovery::*;
pub use parsers::*;

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenTarget {
    Link(String),
    Folder(PathBuf),
    /// Allowlisted Windows Settings URI (`ms-settings:*`, `windowsdefender:`, `shell:MyComputerFolder`, `shell:RecycleBinFolder`).
    SystemUri(String),
    /// Sanitized local file search query (`findfile <query>`).
    FileSearch(String),
    App(String),
}

/// Decoded fields from a Windows Shell Link (`.lnk`, MS-SHLLINK) file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LnkInfo {
    /// Target executable or file path (may contain `%ENV%` variables).
    pub target: String,
    /// Optional command-line arguments from `StringData.ARGUMENTS`.
    pub arguments: Option<String>,
}

/// Validate a URL if `name` starts with a scheme (`scheme:...`).
/// Returns `Ok(None)` if it is not a URI, `Ok(Some(url))` for safe
/// `http:`/`https:`/`mailto:`, or `Err("open_scheme_refused" | "open_invalid_url")`.
pub fn validate_link(name: &str) -> Result<Option<String>, &'static str> {
    let text = name.trim();
    // Do not mistake a Windows drive letter (`C:\...` or `C:/...`) for a URI scheme.
    if text.len() >= 2
        && text.as_bytes()[0].is_ascii_alphabetic()
        && text.as_bytes()[1] == b':'
        && (text.len() == 2 || matches!(text.as_bytes()[2], b'\\' | b'/'))
    {
        return Ok(None);
    }
    let Some((scheme_raw, rest)) = text.split_once(':') else {
        return Ok(None);
    };
    if scheme_raw.is_empty()
        || !scheme_raw.as_bytes()[0].is_ascii_alphabetic()
        || !scheme_raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
    {
        return Ok(None);
    }
    let scheme = scheme_raw.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "mailto") {
        return Err("open_scheme_refused");
    }
    if text.len() > 200
        || text.contains('\\')
        || text.chars().any(char::is_control)
        || text.contains(' ')
        || has_encoded_control_or_bad_percent(text)
    {
        return Err("open_invalid_url");
    }
    if scheme == "mailto" {
        if rest.contains('#') {
            return Err("open_invalid_url");
        }
        let (addr, query) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest, None),
        };
        if !valid_mailto_addr(addr) {
            return Err("open_invalid_url");
        }
        if let Some(q) = query {
            for pair in q.split('&') {
                let Some((k, _v)) = pair.split_once('=') else {
                    return Err("open_invalid_url");
                };
                if !matches!(k.to_ascii_lowercase().as_str(), "subject" | "body") {
                    return Err("open_invalid_url");
                }
            }
        }
        return Ok(Some(text.to_string()));
    }
    let Some(after) = rest.strip_prefix("//") else {
        return Err("open_invalid_url");
    };
    let authority = after.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains('%') {
        return Err("open_invalid_url");
    }
    if !valid_http_authority(authority) {
        return Err("open_invalid_url");
    }
    Ok(Some(text.to_string()))
}

fn has_encoded_control_or_bad_percent(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let (Some(&h1), Some(&h2)) = (bytes.get(i + 1), bytes.get(i + 2)) else {
                return true;
            };
            let (Some(d1), Some(d2)) = (hex_val(h1), hex_val(h2)) else {
                return true;
            };
            let decoded = (d1 << 4) | d2;
            if decoded < 0x20 || decoded == 0x7F {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn valid_mailto_addr(addr: &str) -> bool {
    let Some((local, domain)) = addr.split_once('@') else {
        return false;
    };
    if local.is_empty()
        || domain.is_empty()
        || domain.contains('@')
        || local.contains(['/', ':', ',', ';', '?', '&', '%'])
        || !domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return false;
    }
    true
}

fn valid_http_authority(authority: &str) -> bool {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return false;
        };
        if host.is_empty() {
            return false;
        }
        if tail.is_empty() {
            return true;
        }
        let Some(port) = tail.strip_prefix(':') else {
            return false;
        };
        return port.parse::<u16>().is_ok_and(|p| p >= 1);
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => !host.is_empty() && !host.contains(':') && port.parse::<u16>().is_ok_and(|p| p >= 1),
        None => !authority.is_empty(),
    }
}

/// Start Menu / Desktop shortcuts that remove or repair an app ("Uninstall Zoom",
/// "Zoom 卸载"), never what `open "Zoom"` means. Only an `open` that names one
/// of these words itself may reach such a shortcut.
const UNINSTALL_WORDS: [&str; 9] = [
    "uninstall",
    "uninstaller",
    "deinstall",
    "désinstaller",
    "desinstalar",
    "disinstalla",
    "卸载",
    "解除安裝",
    "アンインストール",
];

/// May `open "{needle}"` launch a shortcut named `stem`?
/// (Both compared case-insensitively.) An uninstaller only when asked for by name.
pub fn shortcut_allowed(stem: &str, needle: &str) -> bool {
    let (stem, needle) = (stem.to_lowercase(), needle.to_lowercase());
    !UNINSTALL_WORDS.iter().any(|w| stem.contains(w) && !needle.contains(w))
}

/// Spoken Windows folder names under `%USERPROFILE%` (English and Chinese).
pub fn known_folder(name: &str, home: &Path) -> Option<PathBuf> {
    let low = name.trim().to_lowercase();
    let sub = match low.as_str() {
        "home" | "home folder" | "主目录" | "用户目录" => "",
        "desktop" | "桌面" => "Desktop",
        "documents" | "文档" | "我的文档" => "Documents",
        "downloads" | "下载" | "下载文件夹" => "Downloads",
        "pictures" | "photos" | "图片" => "Pictures",
        "music" | "音乐" => "Music",
        "videos" | "movies" | "视频" => "Videos",
        _ => return None,
    };
    Some(if sub.is_empty() {
        home.to_path_buf()
    } else {
        home.join(sub)
    })
}

/// Parse a drive-letter folder request (`"D drive"`, `"D:"`, `"D:\\"`, `"D:/"` -> `D:\`).
pub fn drive_folder(name: &str) -> Option<PathBuf> {
    let trimmed = name.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        return Some(PathBuf::from(format!("{drive}:\\")));
    }
    if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/') {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        return Some(PathBuf::from(format!("{drive}:\\")));
    }
    let low = trimmed.to_ascii_lowercase();
    if let Some(prefix) = low.strip_suffix(" drive") {
        let p = prefix.trim();
        if p.len() == 1 && p.as_bytes()[0].is_ascii_alphabetic() {
            let drive = (p.as_bytes()[0] as char).to_ascii_uppercase();
            return Some(PathBuf::from(format!("{drive}:\\")));
        }
    }
    None
}

/// Allowlisted Windows Settings pages and shell views (40+ pages, all mapped
/// from colon-free canonical names so arbitrary URI schemes remain blocked).
pub fn builtin_windows_settings(name: &str) -> Option<&'static str> {
    let key = name.trim().to_lowercase();
    Some(match key.as_str() {
        "this pc" | "my computer" | "此电脑" | "我的电脑" => "shell:MyComputerFolder",
        "recycle bin" | "回收站" => "shell:RecycleBinFolder",
        "bluetooth settings" | "蓝牙设置" => "ms-settings:bluetooth",
        "wi-fi settings" | "wifi settings" | "wifi设置" | "wi-fi设置" | "无线网络设置" => {
            "ms-settings:network-wifi"
        }
        "network settings" | "网络设置" => "ms-settings:network-status",
        "sound settings" | "audio settings" | "声音设置" | "音频设置" => "ms-settings:sound",
        "display settings" | "显示设置" | "屏幕设置" => "ms-settings:display",
        "notifications settings" | "通知设置" => "ms-settings:notifications",
        "power settings" | "battery settings" | "电源设置" | "电池设置" => "ms-settings:powersleep",
        "storage settings" | "存储设置" | "磁盘空间" => "ms-settings:storagesense",
        "windows update" | "系统更新" | "windows更新" => "ms-settings:windowsupdate",
        "apps settings" | "installed apps" | "应用管理" | "已安装应用" => "ms-settings:appsfeatures",
        "default apps" | "默认应用" => "ms-settings:defaultapps",
        "startup apps" | "启动项" | "开机启动" => "ms-settings:startupapps",
        "personalization settings" | "个性化设置" | "主题设置" => "ms-settings:personalization",
        "background settings" | "壁纸设置" | "背景设置" => "ms-settings:personalization-background",
        "colors settings" | "颜色设置" | "深色模式设置" => "ms-settings:colors",
        "taskbar settings" | "任务栏设置" => "ms-settings:taskbar",
        "lock screen settings" | "锁屏设置" => "ms-settings:lockscreen",
        "date and time" | "日期和时间" | "时间设置" => "ms-settings:dateandtime",
        "language settings" | "语言设置" | "区域和语言" => "ms-settings:regionlanguage",
        "typing settings" | "输入法设置" | "键盘设置" => "ms-settings:typing",
        "mouse settings" | "鼠标设置" => "ms-settings:mousetouchpad",
        "touchpad settings" | "触摸板设置" => "ms-settings:devices-touchpad",
        "printers settings" | "打印机设置" | "打印机和扫描仪" => "ms-settings:printers",
        "privacy settings" | "隐私设置" => "ms-settings:privacy",
        "microphone privacy" | "麦克风隐私" | "麦克风权限" => "ms-settings:privacy-microphone",
        "camera privacy" | "摄像头隐私" | "相机权限" => "ms-settings:privacy-webcam",
        "location privacy" | "定位设置" | "位置隐私" => "ms-settings:privacy-location",
        "windows security" | "windows安全中心" | "安全中心" => "windowsdefender:",
        "proxy settings" | "代理设置" => "ms-settings:network-proxy",
        "vpn settings" | "vpn设置" => "ms-settings:network-vpn",
        "mobile hotspot" | "热点设置" | "移动热点" => "ms-settings:network-mobilehotspot",
        "airplane mode" | "飞行模式设置" | "飞行模式" => "ms-settings:network-airplanemode",
        "accessibility settings" | "辅助功能" | "无障碍设置" => "ms-settings:easeofaccess",
        "about pc" | "关于本机" => "ms-settings:about",
        "account settings" | "账户设置" => "ms-settings:yourinfo",
        "multitasking settings" | "多任务设置" => "ms-settings:multitasking",
        "clipboard settings" | "剪贴板设置" => "ms-settings:clipboard",
        "remote desktop settings" | "远程桌面设置" => "ms-settings:remotedesktop",
        "developer settings" | "开发者选项" | "开发人员设置" => "ms-settings:developers",
        "night light settings" | "夜间模式设置" => "ms-settings:nightlight",
        _ => return None,
    })
}

/// Parse a local file search wire target (`"findfile <query>"`), returning the
/// sanitized search query or `None` when not a file-search target.
pub fn parse_file_search_target(name: &str) -> Option<String> {
    let trimmed = name.trim();
    let rest = trimmed
        .get(..9)
        .filter(|p| p.eq_ignore_ascii_case("findfile "))
        .map(|_| trimmed[9..].trim())?;
    let clean: String = rest.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty()
        || clean.chars().count() > 80
        || clean.chars().any(char::is_control)
        || clean.contains([':', ';', '&', '|', '`', '$', '>', '<', '"', '\''])
        || clean
            .split_whitespace()
            .any(|tok| tok.starts_with('-') || tok.starts_with('/'))
    {
        return None;
    }
    Some(clean)
}

/// Percent-encode `s` strictly for a Windows `search-ms:` URI query value.
fn percent_encode_uri_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

/// Build a safe, percent-encoded Windows Explorer `search-ms:` URI for `query`.
pub fn explorer_search_uri(query: &str, scope: Option<&Path>) -> String {
    let q = percent_encode_uri_value(query.trim());
    let mut uri = format!("search-ms:displayname=Search%20Results&crumb=System.Generic.String%3A{q}");
    if let Some(dir) = scope {
        let loc = percent_encode_uri_value(&dir.to_string_lossy());
        uri.push_str("&crumb=location:");
        uri.push_str(&loc);
    }
    uri
}

/// Bounded local filename search under `roots` (no symlink traversal, bounded
/// depth and entry count so large drives never stall).
pub fn builtin_file_search(
    query: &str,
    roots: &[PathBuf],
    max_depth: usize,
    max_entries: usize,
    max_results: usize,
) -> Vec<PathBuf> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() || max_results == 0 || max_entries == 0 {
        return Vec::new();
    }
    let mut visited = 0usize;
    let mut results = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = roots.iter().rev().cloned().map(|r| (r, 0)).collect();
    while let Some((dir, depth)) = stack.pop() {
        if visited >= max_entries || results.len() >= max_results {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > max_entries {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|s| s.to_str())
                && name.to_lowercase().contains(&needle)
            {
                results.push(path.clone());
                if results.len() >= max_results {
                    break;
                }
            }
            if ft.is_dir() && depth < max_depth {
                stack.push((path, depth + 1));
            }
        }
    }
    results
}

/// Parse user-configured `%APPDATA%\Freefall\app_aliases.json`.
///
/// Accepts either `{"TargetApp": ["alias1", "alias2"]}` or `{"alias": "TargetApp"}`
/// (or a mix), sanitizing keys and targets so aliases can never smuggle URI schemes,
/// shell metacharacters, or path traversal.
pub fn parse_app_aliases_json(raw: &str) -> Vec<(String, String)> {
    const MAX_ALIASES: usize = 256;
    fn clean_name(s: &str) -> Option<String> {
        let t = s.trim();
        if t.is_empty()
            || t.len() > 128
            || t.chars().any(char::is_control)
            || t.contains(['/', '\\', ':', ';', '&', '|', '`', '$', '%', '^', '>', '<', '"', '\''])
            || t.contains("..")
        {
            return None;
        }
        Some(t.to_string())
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    let Some(obj) = val.as_object() else {
        return Vec::new();
    };
    let mut pairs = Vec::new();
    for (key, value) in obj {
        if let Some(target_str) = value.as_str() {
            if let (Some(alias), Some(target)) = (clean_name(key), clean_name(target_str)) {
                pairs.push((alias, target));
            }
        } else if let Some(arr) = value.as_array()
            && let Some(target) = clean_name(key)
        {
            for item in arr {
                if let Some(alias) = item.as_str().and_then(clean_name) {
                    pairs.push((alias, target.clone()));
                    if pairs.len() >= MAX_ALIASES {
                        return pairs;
                    }
                }
            }
        }
        if pairs.len() >= MAX_ALIASES {
            break;
        }
    }
    pairs
}

/// Look up `name` in parsed user `app_aliases` (case-insensitive).
pub fn resolve_app_alias(name: &str, aliases: &[(String, String)]) -> Option<String> {
    let needle = name.trim().to_lowercase();
    if needle.is_empty() {
        return None;
    }
    aliases
        .iter()
        .find(|(alias, _)| alias.to_lowercase() == needle)
        .map(|(_, target)| target.clone())
}

/// Resolve `name` into a safe `OpenTarget` using an injected `is_dir` check.
pub fn resolve(name: &str, home: &Path, is_dir: &dyn Fn(&Path) -> bool) -> Result<OpenTarget, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.chars().any(char::is_control) {
        return Err("bad_command: invalid open target".into());
    }
    if let Some(url) = validate_link(trimmed).map_err(str::to_string)? {
        return Ok(OpenTarget::Link(url));
    }
    if trimmed.get(..9).is_some_and(|p| p.eq_ignore_ascii_case("findfile ")) {
        return parse_file_search_target(trimmed)
            .map(OpenTarget::FileSearch)
            .ok_or_else(|| "bad_command: invalid file search query".into());
    }
    if let Some(uri) = builtin_windows_settings(trimmed) {
        return Ok(OpenTarget::SystemUri(uri.to_string()));
    }
    if let Some(drive) = drive_folder(trimmed)
        && is_dir(&drive)
    {
        return Ok(OpenTarget::Folder(drive));
    }
    if let Some(dir) = known_folder(trimmed, home)
        && is_dir(&dir)
    {
        return Ok(OpenTarget::Folder(dir));
    }
    let as_path = if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        let rel = Path::new(rest);
        if rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::RootDir))
        {
            return Err("bad_command: invalid folder path".into());
        }
        home.join(rel)
    } else if trimmed == "~" {
        home.to_path_buf()
    } else {
        PathBuf::from(trimmed)
    };
    if (as_path.is_absolute() || trimmed.starts_with('~')) && is_dir(&as_path) {
        return Ok(OpenTarget::Folder(as_path));
    }
    if trimmed.len() > 128
        || trimmed.ends_with('.')
        || is_reserved_dos_device_name(trimmed)
        || trimmed.contains(['/', '\\', ':', ';', '&', '|', '`', '$', '%', '^', '>', '<', '"', '\''])
        || trimmed.contains("..")
    {
        return Err("bad_command: open target is not an existing folder or app name".into());
    }
    Ok(OpenTarget::App(trimmed.to_string()))
}
