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

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenTarget {
    Link(String),
    Folder(PathBuf),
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

/// Spoken Windows folder names under `%USERPROFILE%`.
pub fn known_folder(name: &str, home: &Path) -> Option<PathBuf> {
    let sub = match name.trim().to_ascii_lowercase().as_str() {
        "home" | "home folder" => "",
        "desktop" => "Desktop",
        "documents" => "Documents",
        "downloads" => "Downloads",
        "pictures" | "photos" => "Pictures",
        "music" => "Music",
        "videos" | "movies" => "Videos",
        _ => return None,
    };
    Some(if sub.is_empty() {
        home.to_path_buf()
    } else {
        home.join(sub)
    })
}

/// True when `name` asks for the user's default web browser generically rather
/// than naming a specific browser product.
pub fn is_generic_browser_request(name: &str) -> bool {
    matches!(
        name.trim().to_lowercase().as_str(),
        "browser" | "web browser" | "default browser" | "internet browser" | "浏览器" | "默认浏览器" | "网页浏览器"
    )
}

/// Expand Windows `%VAR%` environment placeholders in `s` using `env`.
/// Unknown variables or unclosed `%` signs are left intact.
pub fn expand_env_vars(s: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            out.push('%');
            out.push_str(after);
            return out;
        };
        let var = &after[..end];
        if !var.is_empty()
            && var
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'(' | b')' | b'-' | b' '))
            && let Some(val) = env(var)
        {
            out.push_str(&val);
        } else {
            out.push('%');
            out.push_str(var);
            out.push('%');
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// True when `file_name` names a shell, scripting host, or generic update/installer
/// proxy that does not own the target application's GUI window.
pub fn is_script_proxy_exe(file_name: &str) -> bool {
    let base = file_name.rsplit(['\\', '/']).next().unwrap_or(file_name).trim();
    matches!(
        base.to_ascii_lowercase().as_str(),
        "cmd.exe"
            | "powershell.exe"
            | "pwsh.exe"
            | "wscript.exe"
            | "cscript.exe"
            | "rundll32.exe"
            | "mshta.exe"
            | "update.exe"
            | "msiexec.exe"
            | "explorer.exe"
    )
}

/// True when `path` is a safe local Windows drive path (`C:\...` or `C:/...`),
/// rejecting UNC network shares (`\\server\share\...`), NT device paths
/// (`\\?\...`, `\\.\...`), relative paths, and `..` traversal segments.
pub fn is_local_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.len() < 4 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || !matches!(bytes[2], b'\\' | b'/') {
        return false;
    }
    if path.starts_with(r"\\") || path.starts_with("//") {
        return false;
    }
    !path.split(['\\', '/']).any(|seg| seg == "..")
}

/// Extract a concrete local `.exe` path from a Windows registry
/// `shell\open\command` or `App Paths` value (handling quoted paths, unquoted
/// paths containing spaces before `.exe`, and `%ENV%` placeholders). Refuses
/// UNC/device/relative paths, traversal segments, shell/script proxies, and
/// malformed/unexpanded values.
pub fn parse_command_exe(cmd_line: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let trimmed = cmd_line.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let raw = if let Some(after_quote) = trimmed.strip_prefix('"') {
        let end = after_quote.find('"')?;
        after_quote[..end].trim()
    } else {
        // Unquoted command lines on Windows often contain spaces before `.exe`,
        // e.g. `C:\Program Files\My Browser\browser.exe -- %1`.
        extract_unquoted_exe(trimmed)?
    };
    if raw.is_empty() {
        return None;
    }
    let expanded = expand_env_vars(raw, env);
    let expanded = expanded.trim();
    if expanded.is_empty()
        || expanded.contains('%')
        || expanded.chars().any(char::is_control)
        || !is_local_drive_path(expanded)
    {
        return None;
    }
    let file = expanded.rsplit(['\\', '/']).next().unwrap_or(expanded).trim();
    if !file.to_ascii_lowercase().ends_with(".exe") || file.len() <= 4 {
        return None;
    }
    if is_script_proxy_exe(file) {
        return None;
    }
    Some(expanded.to_string())
}

fn extract_unquoted_exe(s: &str) -> Option<&str> {
    let lower = s.to_ascii_lowercase();
    let mut offset = 0;
    while let Some(pos) = lower[offset..].find(".exe") {
        let end = offset + pos + 4;
        if end == s.len() || s.as_bytes()[end].is_ascii_whitespace() {
            return Some(s[..end].trim());
        }
        offset = end;
    }
    None
}

/// Minimal built-in Windows system component & system-shipped alias fallback
/// (`name -> safe executable or ms-settings:`).
///
/// Third-party apps and browsers are discovered dynamically via Windows
/// `UserChoice`, Start Menu / Desktop `.lnk` shortcuts, Registry `App Paths`,
/// install-root matching, and PE `VS_VERSION_INFO` metadata instead of adding
/// every vendor here.
pub fn builtin_windows_app(name: &str) -> Option<&'static str> {
    let clean = name.trim().to_ascii_lowercase();
    let base = clean.strip_suffix(".exe").unwrap_or(&clean);
    Some(match base {
        "notepad" | "记事本" => "notepad.exe",
        "calculator" | "calc" | "计算器" => "calc.exe",
        "paint" | "mspaint" | "画图" => "mspaint.exe",
        "explorer" | "file explorer" | "files" | "文件资源管理器" => "explorer.exe",
        "terminal" | "windows terminal" | "wt" => "wt.exe",
        "settings" | "system settings" | "设置" => "ms-settings:",
        "edge" | "microsoft edge" | "msedge" => "msedge.exe",
        "word" | "microsoft word" | "winword" => "winword.exe",
        "excel" | "microsoft excel" => "excel.exe",
        "powerpoint" | "microsoft powerpoint" | "powerpnt" => "powerpnt.exe",
        "outlook" | "microsoft outlook" => "outlook.exe",
        "code" | "vscode" | "visual studio code" => "code.cmd",
        _ => return None,
    })
}

/// Running executable names for built-in Windows apps and UWP/system components
/// whose display name differs from their process image name (for example
/// `Calculator` -> `CalculatorApp.exe`, `Settings` -> `SystemSettings.exe`).
pub fn running_process_names(name: &str) -> &'static [&'static str] {
    let clean = name.trim().to_ascii_lowercase();
    let base = clean.strip_suffix(".exe").unwrap_or(&clean);
    match base {
        "notepad" | "记事本" => &["notepad.exe"],
        "calculator" | "calc" | "计算器" => &["CalculatorApp.exe", "calc.exe"],
        "paint" | "mspaint" | "画图" => &["mspaint.exe"],
        "explorer" | "file explorer" | "files" | "文件资源管理器" => &["explorer.exe"],
        "terminal" | "windows terminal" | "wt" => &["WindowsTerminal.exe", "wt.exe"],
        "settings" | "system settings" | "设置" => &["SystemSettings.exe"],
        "edge" | "microsoft edge" | "msedge" => &["msedge.exe"],
        "word" | "microsoft word" | "winword" => &["winword.exe"],
        "excel" | "microsoft excel" => &["excel.exe"],
        "powerpoint" | "microsoft powerpoint" | "powerpnt" => &["powerpnt.exe"],
        "outlook" | "microsoft outlook" => &["olk.exe", "outlook.exe"],
        "code" | "vscode" | "visual studio code" => &["Code.exe"],
        _ => &[],
    }
}

/// Split a Windows command-line argument string into quote-aware tokens so
/// `--processStart` inside another option's quoted value is never misinterpreted.
fn split_win_args(args: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut has_token = false;
    for ch in args.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                has_token = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if has_token {
                    tokens.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            c => {
                cur.push(c);
                has_token = true;
            }
        }
    }
    if has_token {
        tokens.push(cur);
    }
    tokens
}

/// Extract the target GUI executable named by a Squirrel/Electron launcher
/// argument list such as `--processStart Discord.exe`,
/// `--processStart "My App.exe"`, or `--processStart="Slack.exe"`.
pub fn squirrel_process_start(args: &str) -> Option<String> {
    let tokens = split_win_args(args);
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].trim();
        let low = tok.to_ascii_lowercase();
        let candidate = if low == "--processstart" {
            i += 1;
            tokens.get(i).map(String::as_str)
        } else {
            tok.get(..15)
                .filter(|p| p.eq_ignore_ascii_case("--processstart="))
                .map(|_| &tok[15..])
        };
        if let Some(raw) = candidate {
            let file = raw.rsplit(['\\', '/']).next().unwrap_or(raw).trim();
            if file.to_ascii_lowercase().ends_with(".exe")
                && file.len() > 4
                && !file.chars().any(char::is_control)
                && !is_script_proxy_exe(file)
            {
                return Some(file.to_string());
            }
        }
        i += 1;
    }
    None
}

/// Candidate executable names to match against already-running windows for
/// `open "<app>"`, combining the requested name, built-in system aliases, an
/// optional resolved shortcut (`LnkInfo`, including Squirrel `--processStart`),
/// and an optional resolved executable path (such as default browser or
/// Registry `App Paths`).
pub fn running_exe_candidates(app: &str, shortcut: Option<&LnkInfo>, extra_exe: Option<&str>) -> Vec<String> {
    fn push_unique(out: &mut Vec<String>, cand: &str) {
        let trimmed = cand.trim();
        if trimmed.is_empty() || trimmed.ends_with(':') {
            return;
        }
        let stem = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
        if stem.is_empty() {
            return;
        }
        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(stem)) {
            out.push(stem.to_string());
        }
    }
    fn push_resolved_exe(out: &mut Vec<String>, path: &str) {
        let file = path.rsplit(['\\', '/']).next().unwrap_or(path).trim();
        if file.to_ascii_lowercase().ends_with(".exe") && file.len() > 4 && !is_script_proxy_exe(file) {
            push_unique(out, file);
        }
    }

    let mut out: Vec<String> = Vec::new();
    if !is_generic_browser_request(app) {
        push_unique(&mut out, app);
    }
    for &exe in running_process_names(app) {
        push_unique(&mut out, exe);
    }
    if let Some(lnk) = shortcut {
        push_resolved_exe(&mut out, &lnk.target);
        if let Some(args) = lnk.arguments.as_deref()
            && let Some(exe) = squirrel_process_start(args)
        {
            push_unique(&mut out, &exe);
        }
    }
    if let Some(exe) = extra_exe {
        push_resolved_exe(&mut out, exe);
    }
    out
}

/// True when `file_name` looks like an application-specific launcher or
/// bootstrapper stub (such as `ksolaunch.exe`, `DingtalkLauncher.exe`, or
/// Squirrel `Update.exe`) rather than one sibling app inside a multi-app suite.
pub fn is_launcher_stub_exe(file_name: &str) -> bool {
    let file = file_name.rsplit(['\\', '/']).next().unwrap_or(file_name).trim();
    let low = file.to_ascii_lowercase();
    let stem = low.strip_suffix(".exe").unwrap_or(&low);
    stem == "update"
        || stem.ends_with("launcher")
        || stem.ends_with("launch")
        || stem.ends_with("loader")
        || stem.ends_with("bootstrap")
        || stem.ends_with("bootstrapper")
}

fn split_win_path(path: &str) -> Option<Vec<String>> {
    let trimmed_raw = path.trim();
    if !is_local_drive_path(trimmed_raw) {
        return None;
    }
    let norm = trimmed_raw.replace('/', "\\");
    let trimmed = norm.trim_end_matches('\\');
    let parts: Vec<String> = trimmed
        .split('\\')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect();
    // Require a drive root (`c:`, ...) and at least one directory + filename.
    if parts.len() < 3 {
        return None;
    }
    Some(parts)
}

/// True when `file_name` is an auxiliary maintenance/crash binary inside an
/// app's directory tree that Tier 2 install-root matching should never mistake
/// for the application's main GUI window.
fn is_auxiliary_maintenance_exe(file_name: &str) -> bool {
    let low = file_name.to_ascii_lowercase();
    let stem = low.strip_suffix(".exe").unwrap_or(&low);
    stem.starts_with("unins")
        || stem.contains("uninstall")
        || stem.contains("crashpad")
        || stem.contains("crashreport")
        || stem.contains("crash_report")
}

/// True when `dir_parts` (normalized lowercase components starting with drive
/// `c:`) is a shared OS or user container directory that holds unrelated apps
/// and therefore must never be used for install-root matching.
fn is_shared_container_dir(dir_parts: &[String]) -> bool {
    if dir_parts.len() <= 1 {
        return true;
    }
    let tail: Vec<&str> = dir_parts[1..].iter().map(String::as_str).collect();
    matches!(
        tail.as_slice(),
        ["windows"]
            | ["windows", "system32"]
            | ["windows", "syswow64"]
            | ["windows", "temp"]
            | ["windows", "systemapps"]
            | ["windows", "winsxs"]
            | ["program files"]
            | ["program files", "common files"]
            | ["program files", "windowsapps"]
            | ["program files (x86)"]
            | ["program files (x86)", "common files"]
            | ["programdata"]
            | ["temp"]
            | ["tmp"]
            | ["users"]
            | ["users", _]
            | ["users", _, "desktop"]
            | ["users", _, "downloads"]
            | ["users", _, "documents"]
            | ["users", _, "appdata"]
            | ["users", _, "appdata", "local"]
            | ["users", _, "appdata", "local", "programs"]
            | ["users", _, "appdata", "local", "temp"]
            | ["users", _, "appdata", "local", "microsoft", "windowsapps"]
            | ["users", _, "appdata", "roaming"]
    )
}

/// True when `running_exe` belongs to the same installed application tree as
/// `candidate_exe`, safely catching launcher stubs (`WPS Office\ksolaunch.exe`
/// -> `WPS Office\12.1\office6\wps.exe`, `DingDing\DingtalkLauncher.exe` ->
/// `DingDing\main\current\DingTalk.exe`, `Discord\Update.exe` ->
/// `Discord\app-1.0\Discord.exe`, `LibreOffice\program\soffice.exe` ->
/// `soffice.bin`) without ever conflating unrelated apps in shared OS folders
/// (`System32`, `Program Files`, `Downloads`) or sibling apps in a suite
/// (`Office16\WINWORD.EXE` vs `Office16\EXCEL.EXE`).
pub fn same_install_root(candidate_exe: &str, running_exe: &str) -> bool {
    let (Some(cand), Some(run)) = (split_win_path(candidate_exe), split_win_path(running_exe)) else {
        return false;
    };
    let (cand_file, cand_dir) = cand.split_last().expect("len >= 3");
    let (run_file, run_dir) = run.split_last().expect("len >= 3");
    if is_shared_container_dir(cand_dir) || is_shared_container_dir(run_dir) {
        return false;
    }
    // Never match a running script/system host or uninstaller/crash reporter as the target app.
    if is_script_proxy_exe(run_file) || is_auxiliary_maintenance_exe(run_file) {
        return false;
    }
    if !run_dir.starts_with(cand_dir) {
        return false;
    }
    // (a) Strict subdirectory below candidate_dir (e.g. `WPS Office\ksolaunch.exe`
    //     -> `WPS Office\12.1\office6\wps.exe`).
    if run_dir.len() > cand_dir.len() {
        return true;
    }
    // Same leaf directory: only match when either the stem matches (e.g.
    // `soffice.exe` -> `soffice.bin`) or the candidate itself is a launcher stub
    // (`ksolaunch.exe` -> `wps.exe` in `office6\`). Never conflate siblings like
    // `Office16\EXCEL.EXE` and `Office16\WINWORD.EXE`.
    let cand_stem = cand_file.rsplit_once('.').map(|(s, _)| s).unwrap_or(cand_file);
    let run_stem = run_file.rsplit_once('.').map(|(s, _)| s).unwrap_or(run_file);
    (!cand_stem.is_empty() && cand_stem == run_stem) || is_launcher_stub_exe(cand_file)
}

/// Normalize a display/shortcut name for punctuation- and space-insensitive comparison.
fn compact_alnum(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect()
}

/// Choose an unambiguous `.lnk` shortcut from `(stem, path)` candidates for
/// `needle`, blocking uninstallers unless requested.
///
/// Tier 1: exact case-insensitive stem match.
/// Tier 2: compact alphanumeric match (`"WPSOffice"` == `"WPS Office"`).
/// Tier 3: single unambiguous substring match (when `needle` is >= 3 ASCII chars
/// or >= 2 non-ASCII chars).
pub fn pick_shortcut<P: Clone>(entries: &[(String, P)], app: &str) -> Option<(String, P)> {
    let needle_raw = app.trim().to_lowercase();
    let needle = needle_raw.strip_suffix(".exe").unwrap_or(&needle_raw).trim();
    if needle.is_empty() {
        return None;
    }
    let needle_compact = compact_alnum(needle);
    let allow_fuzzy = needle.chars().count() >= 3 || (!needle.is_ascii() && needle.chars().count() >= 2);

    let mut compact_hits: Vec<(String, P)> = Vec::new();
    let mut fuzzy_hits: Vec<(String, P)> = Vec::new();

    for (stem, path) in entries {
        let low = stem.trim().to_lowercase();
        if low.is_empty() || !shortcut_allowed(&low, needle) {
            continue;
        }
        if low == needle {
            return Some((stem.clone(), path.clone()));
        }
        if !needle_compact.is_empty() && compact_alnum(&low) == needle_compact {
            compact_hits.push((stem.clone(), path.clone()));
        } else if allow_fuzzy && low.contains(needle) {
            fuzzy_hits.push((stem.clone(), path.clone()));
        }
    }
    if compact_hits.len() == 1 {
        return compact_hits.into_iter().next();
    }
    if compact_hits.is_empty() && fuzzy_hits.len() == 1 {
        return fuzzy_hits.into_iter().next();
    }
    None
}

/// Strength of a local PE `VS_VERSION_INFO` display-name match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayNameMatch {
    /// Exact case-insensitive or compact-alphanumeric match (`"WPS Office"` == `"WPSOffice"`).
    Exact,
    /// Word-boundary prefix match (`"WPS"` -> `"WPS Office"`).
    Prefix,
}

/// Classify how a running executable's local PE `VS_VERSION_INFO` display
/// string (`ProductName` or `FileDescription`) matches `query`.
///
/// Skips generic Windows OS umbrella strings (`"Microsoft® Windows® Operating System"`)
/// so `open "Microsoft"` cannot match arbitrary system utilities.
pub fn display_name_match_kind(meta: &str, query: &str) -> Option<DisplayNameMatch> {
    let meta_low = meta.trim().to_lowercase();
    let query_raw = query.trim().to_lowercase();
    let query_low = query_raw.strip_suffix(".exe").unwrap_or(&query_raw).trim();
    if meta_low.is_empty() || query_low.is_empty() {
        return None;
    }
    // Generic OS umbrella string shared by every inbox Windows binary.
    if meta_low.contains("windows") && meta_low.contains("operating system") {
        return None;
    }
    if meta_low == query_low {
        return Some(DisplayNameMatch::Exact);
    }
    let meta_compact = compact_alnum(&meta_low);
    let query_compact = compact_alnum(query_low);
    if !query_compact.is_empty() && meta_compact == query_compact {
        return Some(DisplayNameMatch::Exact);
    }
    let allow_prefix = query_low.chars().count() >= 3 || (!query_low.is_ascii() && query_low.chars().count() >= 2);
    if allow_prefix
        && let Some(rest) = meta_low.strip_prefix(query_low)
        && rest
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || matches!(c, '-' | '_' | '(' | '（' | '®' | '™'))
    {
        return Some(DisplayNameMatch::Prefix);
    }
    None
}

/// Convenience boolean wrapper around [`display_name_match_kind`].
pub fn display_name_matches(meta: &str, query: &str) -> bool {
    display_name_match_kind(meta, query).is_some()
}

/// Extract `ProductName` and `FileDescription` strings from a PE32 or PE32+
/// binary's `.rsrc` `RT_VERSION` (`VS_VERSION_INFO`) resource using only bounded
/// streaming `Read + Seek` calls and zero `unsafe` code.
///
/// Reads at most a few KB even from multi-hundred-megabyte Electron/Chromium
/// binaries. Returns an empty vector for non-PE, truncated, or resource-less inputs.
pub fn pe_version_names<R: Read + Seek>(reader: &mut R) -> Vec<String> {
    const RT_VERSION: u32 = 16;
    const MAX_SECTIONS: usize = 128;
    const MAX_DIR_ENTRIES: usize = 256;
    const MAX_VERSION_BYTES: usize = 64 * 1024;
    const MAX_LANGUAGES: usize = 4;

    let read_exact_at = |r: &mut R, off: u64, len: usize| -> Option<Vec<u8>> {
        r.seek(SeekFrom::Start(off)).ok()?;
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf).ok()?;
        Some(buf)
    };
    let u16_le = |b: &[u8], o: usize| -> Option<u16> { Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?)) };
    let u32_le = |b: &[u8], o: usize| -> Option<u32> { Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?)) };

    let Some(dos) = read_exact_at(reader, 0, 64) else {
        return Vec::new();
    };
    if &dos[0..2] != b"MZ" {
        return Vec::new();
    }
    let Some(pe_off) = u32_le(&dos, 60).map(u64::from) else {
        return Vec::new();
    };
    let Some(pe_hdr) = read_exact_at(reader, pe_off, 24) else {
        return Vec::new();
    };
    if &pe_hdr[0..4] != b"PE\0\0" {
        return Vec::new();
    }
    let Some(num_sections) = u16_le(&pe_hdr, 6).map(usize::from) else {
        return Vec::new();
    };
    let Some(opt_size) = u16_le(&pe_hdr, 20).map(usize::from) else {
        return Vec::new();
    };
    if num_sections == 0 || num_sections > MAX_SECTIONS || !(120..=4096).contains(&opt_size) {
        return Vec::new();
    }
    let Some(opt_off) = pe_off.checked_add(24) else {
        return Vec::new();
    };
    let Some(opt) = read_exact_at(reader, opt_off, opt_size) else {
        return Vec::new();
    };
    let (num_rva_off, data_dir_off) = match u16_le(&opt, 0) {
        Some(0x010B) => (92usize, 96usize),   // PE32
        Some(0x020B) => (108usize, 112usize), // PE32+
        _ => return Vec::new(),
    };
    if u32_le(&opt, num_rva_off).unwrap_or(0) <= 2 {
        return Vec::new();
    }
    let Some(rsrc_rva) = u32_le(&opt, data_dir_off + 16) else {
        return Vec::new();
    };
    let Some(rsrc_size) = u32_le(&opt, data_dir_off + 20) else {
        return Vec::new();
    };
    if rsrc_rva == 0 || rsrc_size == 0 {
        return Vec::new();
    }

    let Some(sec_table_off) = opt_off.checked_add(opt_size as u64) else {
        return Vec::new();
    };
    let Some(sec_bytes) = read_exact_at(reader, sec_table_off, num_sections * 40) else {
        return Vec::new();
    };
    let mut sections: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(num_sections);
    for chunk in sec_bytes.chunks_exact(40) {
        let Some(vsize) = u32_le(chunk, 8) else { continue };
        let Some(vaddr) = u32_le(chunk, 12) else { continue };
        let Some(rsize) = u32_le(chunk, 16) else { continue };
        let Some(rptr) = u32_le(chunk, 20) else { continue };
        sections.push((vaddr, vsize, rptr, rsize));
    }
    let rva_to_off = |rva: u32| -> Option<u64> {
        for &(vaddr, vsize, rptr, rsize) in &sections {
            let span = rsize.max(vsize);
            if rva >= vaddr {
                let delta = rva - vaddr;
                if delta < span && delta < rsize {
                    return u64::from(rptr).checked_add(u64::from(delta));
                }
            }
        }
        None
    };

    let Some(rsrc_base) = rva_to_off(rsrc_rva) else {
        return Vec::new();
    };
    let read_dir = |r: &mut R, dir_off: u64, id_only: bool| -> Option<Vec<(u32, u32)>> {
        let hdr = read_exact_at(r, dir_off, 16)?;
        let named = u16_le(&hdr, 12)? as usize;
        let by_id = u16_le(&hdr, 14)? as usize;
        let (skip_bytes, count) = if id_only {
            // Skip named entries directly so >256 named resource types never hide RT_VERSION.
            ((named as u64).checked_mul(8)?, by_id.min(MAX_DIR_ENTRIES))
        } else {
            (0u64, named.saturating_add(by_id).min(MAX_DIR_ENTRIES))
        };
        let entries_off = dir_off.checked_add(16)?.checked_add(skip_bytes)?;
        let raw = read_exact_at(r, entries_off, count * 8)?;
        let mut entries = Vec::with_capacity(count);
        for e in raw.chunks_exact(8) {
            entries.push((u32_le(e, 0)?, u32_le(e, 4)?));
        }
        Some(entries)
    };

    // Level 1: resource type == RT_VERSION (16).
    let Some(l1) = read_dir(reader, rsrc_base, true) else {
        return Vec::new();
    };
    let Some(&(_, ver_sub)) = l1
        .iter()
        .find(|&&(id, off)| id == RT_VERSION && (off & 0x8000_0000) != 0)
    else {
        return Vec::new();
    };
    let Some(l2_off) = rsrc_base.checked_add(u64::from(ver_sub & 0x7FFF_FFFF)) else {
        return Vec::new();
    };
    let Some(l2) = read_dir(reader, l2_off, false) else {
        return Vec::new();
    };
    // Level 2: version resource ID (normally 1); walk first subdirectory.
    let Some(&(_, lang_sub)) = l2.iter().find(|&&(_, off)| (off & 0x8000_0000) != 0) else {
        return Vec::new();
    };
    let Some(l3_off) = rsrc_base.checked_add(u64::from(lang_sub & 0x7FFF_FFFF)) else {
        return Vec::new();
    };
    let Some(l3) = read_dir(reader, l3_off, false) else {
        return Vec::new();
    };

    let mut out: Vec<String> = Vec::new();
    for &(_, data_entry_rel) in l3
        .iter()
        .filter(|&&(_, off)| (off & 0x8000_0000) == 0)
        .take(MAX_LANGUAGES)
    {
        let Some(entry_off) = rsrc_base.checked_add(u64::from(data_entry_rel)) else {
            continue;
        };
        let Some(entry) = read_exact_at(reader, entry_off, 16) else {
            continue;
        };
        let (Some(data_rva), Some(data_size)) = (u32_le(&entry, 0), u32_le(&entry, 4)) else {
            continue;
        };
        let len = (data_size as usize).min(MAX_VERSION_BYTES);
        if len < 6 {
            continue;
        }
        let Some(data_off) = rva_to_off(data_rva) else {
            continue;
        };
        let Some(ver_bytes) = read_exact_at(reader, data_off, len) else {
            continue;
        };
        for name in parse_vs_version_info(&ver_bytes) {
            if !out.iter().any(|e| e.eq_ignore_ascii_case(&name)) {
                out.push(name);
            }
        }
    }
    out
}

/// Parse `ProductName` and `FileDescription` from raw `VS_VERSION_INFO` bytes.
pub fn parse_vs_version_info(bytes: &[u8]) -> Vec<String> {
    fn align4(n: usize) -> usize {
        (n + 3) & !3
    }
    fn parse_node(slice: &[u8]) -> Option<(usize, String, u16, u16, usize, usize)> {
        if slice.len() < 6 {
            return None;
        }
        let w_length = u16::from_le_bytes([slice[0], slice[1]]) as usize;
        let w_value_length = u16::from_le_bytes([slice[2], slice[3]]);
        let w_type = u16::from_le_bytes([slice[4], slice[5]]);
        if w_length < 6 || w_length > slice.len() {
            return None;
        }
        let mut pos = 6;
        let mut key_units = Vec::new();
        while pos + 2 <= w_length {
            let u = u16::from_le_bytes([slice[pos], slice[pos + 1]]);
            pos += 2;
            if u == 0 {
                break;
            }
            key_units.push(u);
        }
        let key = String::from_utf16_lossy(&key_units);
        let val_start = align4(pos).min(w_length);
        let val_bytes = usize::from(w_value_length).saturating_mul(if w_type == 1 { 2 } else { 1 });
        let val_end = val_start.saturating_add(val_bytes).min(w_length);
        let children_start = align4(val_end).min(w_length);
        Some((w_length, key, w_value_length, w_type, val_start, children_start))
    }
    fn read_utf16_trimmed(slice: &[u8]) -> Option<String> {
        let mut units = Vec::new();
        for pair in slice.chunks_exact(2) {
            let u = u16::from_le_bytes([pair[0], pair[1]]);
            if u == 0 {
                break;
            }
            units.push(u);
        }
        let s = String::from_utf16_lossy(&units).trim().to_string();
        (!s.is_empty() && !s.chars().any(char::is_control)).then_some(s)
    }

    let mut out: Vec<String> = Vec::new();
    let Some((root_len, root_key, _, _, _, mut pos)) = parse_node(bytes) else {
        return out;
    };
    if root_key != "VS_VERSION_INFO" {
        return out;
    }
    let root = &bytes[..root_len];
    while pos + 6 <= root.len() {
        let Some((len, key, _, _, _, mut sfi_pos)) = parse_node(&root[pos..]) else {
            break;
        };
        let block = &root[pos..pos + len];
        if key == "StringFileInfo" {
            while sfi_pos + 6 <= block.len() {
                let Some((st_len, _, _, _, _, mut st_pos)) = parse_node(&block[sfi_pos..]) else {
                    break;
                };
                let table = &block[sfi_pos..sfi_pos + st_len];
                while st_pos + 6 <= table.len() {
                    let Some((item_len, item_key, val_len, w_type, val_start, _)) = parse_node(&table[st_pos..]) else {
                        break;
                    };
                    if w_type == 1
                        && val_len > 0
                        && matches!(
                            item_key.to_ascii_lowercase().as_str(),
                            "productname" | "filedescription"
                        )
                    {
                        let item = &table[st_pos..st_pos + item_len];
                        let val_end = val_start.saturating_add(usize::from(val_len) * 2).min(item.len());
                        if let Some(val) = read_utf16_trimmed(&item[val_start..val_end])
                            && !out.iter().any(|e| e.eq_ignore_ascii_case(&val))
                        {
                            out.push(val);
                        }
                    }
                    let next = align4(st_pos + item_len);
                    if next <= st_pos {
                        break;
                    }
                    st_pos = next;
                }
                let next = align4(sfi_pos + st_len);
                if next <= sfi_pos {
                    break;
                }
                sfi_pos = next;
            }
        }
        let next = align4(pos + len);
        if next <= pos {
            break;
        }
        pos = next;
    }
    out
}

/// Extract target path and optional command-line arguments from a Windows Shell
/// Link (`.lnk`, MS-SHLLINK) file without COM or Win32 dependencies.
///
/// Reads `LinkInfo` (`LocalBasePathUnicode` + `CommonPathSuffixUnicode`, or
/// ANSI `LocalBasePath` + `CommonPathSuffix`), `StringData` (`RELATIVE_PATH`
/// and `ARGUMENTS` for Squirrel `--processStart` launchers), and
/// `EnvironmentVariableDataBlock` (`0xA0000001`).
pub fn parse_lnk(bytes: &[u8]) -> Option<LnkInfo> {
    const HEADER_SIZE: usize = 0x4C;
    const HAS_LINK_TARGET_ID_LIST: u32 = 1 << 0;
    const HAS_LINK_INFO: u32 = 1 << 1;
    const HAS_NAME: u32 = 1 << 2;
    const HAS_RELATIVE_PATH: u32 = 1 << 3;
    const HAS_WORKING_DIR: u32 = 1 << 4;
    const HAS_ARGUMENTS: u32 = 1 << 5;
    const HAS_ICON_LOCATION: u32 = 1 << 6;
    const IS_UNICODE: u32 = 1 << 7;
    const VOLUME_ID_AND_LOCAL_BASE_PATH: u32 = 1 << 0;
    const ENV_VAR_BLOCK_SIG: u32 = 0xA000_0001;

    let read_u16 = |off: usize| -> Option<u16> {
        let b: [u8; 2] = bytes.get(off..off + 2)?.try_into().ok()?;
        Some(u16::from_le_bytes(b))
    };
    let read_u32 = |off: usize| -> Option<u32> {
        let b: [u8; 4] = bytes.get(off..off + 4)?.try_into().ok()?;
        Some(u32::from_le_bytes(b))
    };
    let read_cstr = |slice: &[u8]| -> Option<String> {
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        let s = String::from_utf8_lossy(&slice[..end]).trim().to_string();
        (!s.is_empty()).then_some(s)
    };
    let read_utf16_cstr = |slice: &[u8]| -> Option<String> {
        let mut units = Vec::new();
        for pair in slice.chunks_exact(2) {
            let u = u16::from_le_bytes([pair[0], pair[1]]);
            if u == 0 {
                break;
            }
            units.push(u);
        }
        let s = String::from_utf16_lossy(&units).trim().to_string();
        (!s.is_empty()).then_some(s)
    };
    let join_local_and_suffix = |base: String, suffix: Option<String>| -> String {
        match suffix {
            Some(suf) if !suf.is_empty() => {
                if base.ends_with(['\\', '/']) || suf.starts_with(['\\', '/']) {
                    format!("{base}{suf}")
                } else {
                    format!("{base}\\{suf}")
                }
            }
            _ => base,
        }
    };

    if bytes.len() < HEADER_SIZE || read_u32(0)? != HEADER_SIZE as u32 {
        return None;
    }
    let flags = read_u32(0x14)?;
    let mut pos = HEADER_SIZE;

    if flags & HAS_LINK_TARGET_ID_LIST != 0 {
        let id_list_len = read_u16(pos)? as usize;
        pos = pos.checked_add(2)?.checked_add(id_list_len)?;
        if pos > bytes.len() {
            return None;
        }
    }

    let mut link_info_target: Option<String> = None;
    let mut link_info_lossy_ansi = false;
    if flags & HAS_LINK_INFO != 0 {
        let info_size = read_u32(pos)? as usize;
        if info_size < 4 {
            return None;
        }
        let info = bytes.get(pos..pos.checked_add(info_size)?)?;
        if info.len() >= 28 {
            let hdr_size = u32::from_le_bytes(info[4..8].try_into().ok()?) as usize;
            let info_flags = u32::from_le_bytes(info[8..12].try_into().ok()?);
            if info_flags & VOLUME_ID_AND_LOCAL_BASE_PATH != 0 {
                if hdr_size >= 0x24
                    && let Some(off_bytes) = info.get(28..32)
                {
                    let off = u32::from_le_bytes(off_bytes.try_into().ok()?) as usize;
                    if off >= hdr_size
                        && let Some(slice) = info.get(off..)
                        && let Some(base) = read_utf16_cstr(slice)
                    {
                        let suffix = info
                            .get(32..36)
                            .and_then(|b| b.try_into().ok())
                            .map(|b| u32::from_le_bytes(b) as usize)
                            .filter(|&o| o >= hdr_size)
                            .and_then(|o| info.get(o..))
                            .and_then(read_utf16_cstr);
                        link_info_target = Some(join_local_and_suffix(base, suffix));
                    }
                }
                if link_info_target.is_none() {
                    let off = u32::from_le_bytes(info[16..20].try_into().ok()?) as usize;
                    if off >= hdr_size
                        && let Some(slice) = info.get(off..)
                        && let Some(base) = read_cstr(slice)
                    {
                        let suffix_off = u32::from_le_bytes(info[24..28].try_into().ok()?) as usize;
                        let suffix = (suffix_off >= hdr_size)
                            .then(|| info.get(suffix_off..).and_then(read_cstr))
                            .flatten();
                        let joined = join_local_and_suffix(base, suffix);
                        // Non-UTF-8 legacy codepage bytes (e.g. GBK/Shift-JIS) decode with U+FFFD;
                        // remember so we prefer a lossless UTF-16LE EnvironmentVariableDataBlock if present.
                        link_info_lossy_ansi = joined.contains('\u{FFFD}');
                        link_info_target = Some(joined);
                    }
                }
            }
        }
        pos = pos.checked_add(info_size)?;
    }

    // Read StringData sections (each is u16 char count + chars). Keep both
    // RELATIVE_PATH (fallback target) and ARGUMENTS (e.g. Squirrel --processStart).
    let unicode = flags & IS_UNICODE != 0;
    let mut relative_path: Option<String> = None;
    let mut arguments: Option<String> = None;
    for flag in [
        HAS_NAME,
        HAS_RELATIVE_PATH,
        HAS_WORKING_DIR,
        HAS_ARGUMENTS,
        HAS_ICON_LOCATION,
    ] {
        if flags & flag != 0 {
            let Some(count) = read_u16(pos).map(usize::from) else {
                break;
            };
            let Some(byte_len) = count.checked_mul(if unicode { 2 } else { 1 }) else {
                break;
            };
            let Some(data_start) = pos.checked_add(2) else {
                break;
            };
            let Some(data_end) = data_start.checked_add(byte_len) else {
                break;
            };
            if data_end > bytes.len() {
                // If LinkInfo already gave a valid target, tolerate truncated trailing StringData.
                if link_info_target.is_some() {
                    break;
                }
                return None;
            }
            if flag == HAS_RELATIVE_PATH || flag == HAS_ARGUMENTS {
                let raw = &bytes[data_start..data_end];
                let s = if unicode {
                    let units: Vec<u16> = raw.chunks_exact(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect();
                    String::from_utf16_lossy(&units).trim().to_string()
                } else {
                    String::from_utf8_lossy(raw).trim().to_string()
                };
                if !s.is_empty() {
                    if flag == HAS_RELATIVE_PATH {
                        relative_path = Some(s);
                    } else {
                        arguments = Some(s);
                    }
                }
            }
            pos = data_end;
        }
    }

    let mut env_target: Option<String> = None;
    let mut env_target_utf16 = false;
    if link_info_target.is_none() || link_info_lossy_ansi {
        // Scan ExtraData blocks for EnvironmentVariableDataBlock (788 bytes: 8 header + 260 ANSI + 520 UTF-16).
        while pos + 4 <= bytes.len() {
            let Some(block_size) = read_u32(pos).map(|v| v as usize) else {
                break;
            };
            if block_size < 4 {
                break;
            }
            let Some(end) = pos.checked_add(block_size) else {
                break;
            };
            let Some(block) = bytes.get(pos..end) else {
                break;
            };
            if block.len() >= 8 {
                let sig = u32::from_le_bytes(block[4..8].try_into().ok()?);
                if sig == ENV_VAR_BLOCK_SIG && block.len() >= 8 + 260 {
                    if block.len() >= 8 + 260 + 2
                        && let Some(s) = read_utf16_cstr(&block[8 + 260..])
                    {
                        env_target = Some(s);
                        env_target_utf16 = true;
                        break;
                    }
                    if let Some(s) = read_cstr(&block[8..8 + 260]) {
                        env_target = Some(s);
                        break;
                    }
                }
            }
            pos = end;
        }
    }

    let target = if link_info_lossy_ansi && env_target_utf16 {
        env_target.or(link_info_target)
    } else {
        link_info_target.or(env_target).or(relative_path)
    }?;
    Some(LnkInfo { target, arguments })
}

/// Convenience wrapper returning only the target path from a `.lnk` file.
pub fn parse_lnk_target(bytes: &[u8]) -> Option<String> {
    parse_lnk(bytes).map(|info| info.target)
}

fn is_reserved_dos_device_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name).trim().to_ascii_uppercase();
    matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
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

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn build_version_node(
        key: &str,
        value_utf16: Option<&str>,
        value_binary: Option<&[u8]>,
        children: &[Vec<u8>],
    ) -> Vec<u8> {
        let mut buf = vec![0u8; 6];
        for u in key.encode_utf16().chain(std::iter::once(0)) {
            buf.extend_from_slice(&u.to_le_bytes());
        }
        while buf.len() % 4 != 0 {
            buf.push(0);
        }
        let (w_val_len, w_type) = match (value_utf16, value_binary) {
            (Some(v), _) => {
                let units: Vec<u16> = v.encode_utf16().chain(std::iter::once(0)).collect();
                for u in &units {
                    buf.extend_from_slice(&u.to_le_bytes());
                }
                (units.len() as u16, 1u16)
            }
            (None, Some(raw)) => {
                buf.extend_from_slice(raw);
                (raw.len() as u16, 0u16)
            }
            (None, None) => (0u16, 0u16),
        };
        for child in children {
            while buf.len() % 4 != 0 {
                buf.push(0);
            }
            buf.extend_from_slice(child);
        }
        let w_len = buf.len() as u16;
        buf[0..2].copy_from_slice(&w_len.to_le_bytes());
        buf[2..4].copy_from_slice(&w_val_len.to_le_bytes());
        buf[4..6].copy_from_slice(&w_type.to_le_bytes());
        buf
    }

    fn build_synthetic_pe(pe64: bool, product: &str, desc: &str) -> Vec<u8> {
        // Include a realistic 52-byte VS_FIXEDFILEINFO payload and a VarFileInfo sibling
        // before StringFileInfo, matching real Windows `.exe` version resources.
        let fixed_info = [0xBDu8, 0x04, 0xEF, 0xFE];
        let mut fixed = vec![0u8; 52];
        fixed[0..4].copy_from_slice(&fixed_info);
        let var_fi = build_version_node("VarFileInfo", None, None, &[]);
        let s_prod = build_version_node("ProductName", Some(product), None, &[]);
        let s_desc = build_version_node("FileDescription", Some(desc), None, &[]);
        let st = build_version_node("040904b0", None, None, &[s_prod, s_desc]);
        let sfi = build_version_node("StringFileInfo", None, None, &[st]);
        let ver_blob = build_version_node("VS_VERSION_INFO", None, Some(&fixed), &[var_fi, sfi]);

        // Layout:
        // 0x000: DOS header (64 bytes, e_lfanew = 0x80)
        // 0x080: PE signature (4) + COFF (20) + Optional (pe64: 240, pe32: 224) + 1 section (40)
        // 0x200: .rsrc section raw bytes (RVA = 0x1000)
        let rsrc_rva: u32 = 0x1000;
        let rsrc_raw: u32 = 0x200;
        let mut rsrc = Vec::new();
        // L1 dir at 0x00 (16 + 8 = 24 bytes): type 16 -> subdir 0x18
        rsrc.extend_from_slice(&[0u8; 12]);
        rsrc.extend_from_slice(&0u16.to_le_bytes()); // named
        rsrc.extend_from_slice(&1u16.to_le_bytes()); // by id
        rsrc.extend_from_slice(&16u32.to_le_bytes()); // RT_VERSION
        rsrc.extend_from_slice(&(0x8000_0000u32 | 24u32).to_le_bytes());
        // L2 dir at 24 (24 bytes): id 1 -> subdir 48
        rsrc.extend_from_slice(&[0u8; 12]);
        rsrc.extend_from_slice(&0u16.to_le_bytes());
        rsrc.extend_from_slice(&1u16.to_le_bytes());
        rsrc.extend_from_slice(&1u32.to_le_bytes());
        rsrc.extend_from_slice(&(0x8000_0000u32 | 48u32).to_le_bytes());
        // L3 dir at 48 (24 bytes): lang 0x0409 -> data entry 72
        rsrc.extend_from_slice(&[0u8; 12]);
        rsrc.extend_from_slice(&0u16.to_le_bytes());
        rsrc.extend_from_slice(&1u16.to_le_bytes());
        rsrc.extend_from_slice(&0x0409u32.to_le_bytes());
        rsrc.extend_from_slice(&72u32.to_le_bytes());
        // DataEntry at 72 (16 bytes): data starts at 88
        let blob_rel = 88u32;
        rsrc.extend_from_slice(&(rsrc_rva + blob_rel).to_le_bytes());
        rsrc.extend_from_slice(&(ver_blob.len() as u32).to_le_bytes());
        rsrc.extend_from_slice(&0u32.to_le_bytes());
        rsrc.extend_from_slice(&0u32.to_le_bytes());
        rsrc.extend_from_slice(&ver_blob);

        let mut pe = vec![0u8; rsrc_raw as usize + rsrc.len()];
        pe[0..2].copy_from_slice(b"MZ");
        pe[60..64].copy_from_slice(&0x80u32.to_le_bytes());
        let p = 0x80usize;
        pe[p..p + 4].copy_from_slice(b"PE\0\0");
        pe[p + 6..p + 8].copy_from_slice(&1u16.to_le_bytes()); // 1 section
        let opt_size: u16 = if pe64 { 240 } else { 224 };
        pe[p + 20..p + 22].copy_from_slice(&opt_size.to_le_bytes());
        let opt = p + 24;
        pe[opt..opt + 2].copy_from_slice(&(if pe64 { 0x020Bu16 } else { 0x010Bu16 }).to_le_bytes());
        let (rva_cnt_off, dd_off) = if pe64 { (108, 112) } else { (92, 96) };
        pe[opt + rva_cnt_off..opt + rva_cnt_off + 4].copy_from_slice(&16u32.to_le_bytes());
        pe[opt + dd_off + 16..opt + dd_off + 20].copy_from_slice(&rsrc_rva.to_le_bytes());
        pe[opt + dd_off + 20..opt + dd_off + 24].copy_from_slice(&(rsrc.len() as u32).to_le_bytes());
        let sec = opt + opt_size as usize;
        pe[sec..sec + 5].copy_from_slice(b".rsrc");
        pe[sec + 8..sec + 12].copy_from_slice(&(rsrc.len() as u32).to_le_bytes());
        pe[sec + 12..sec + 16].copy_from_slice(&rsrc_rva.to_le_bytes());
        pe[sec + 16..sec + 20].copy_from_slice(&(rsrc.len() as u32).to_le_bytes());
        pe[sec + 20..sec + 24].copy_from_slice(&rsrc_raw.to_le_bytes());
        pe[rsrc_raw as usize..].copy_from_slice(&rsrc);
        pe
    }

    #[test]
    fn validates_urls_and_refuses_bad_schemes() {
        assert_eq!(
            validate_link("https://example.com/docs").unwrap(),
            Some("https://example.com/docs".into())
        );
        assert_eq!(
            validate_link("https://[::1]:8443/path").unwrap(),
            Some("https://[::1]:8443/path".into())
        );
        assert_eq!(
            validate_link("mailto:jev@example.com?subject=Hi&body=Hello").unwrap(),
            Some("mailto:jev@example.com?subject=Hi&body=Hello".into())
        );
        assert_eq!(validate_link("file:///C:/Windows/win.ini"), Err("open_scheme_refused"));
        assert_eq!(validate_link("javascript:alert(1)"), Err("open_scheme_refused"));
        assert_eq!(validate_link("ms-msdt:/id"), Err("open_scheme_refused"));
        assert_eq!(validate_link("https://user:pass@example.com"), Err("open_invalid_url"));
        assert_eq!(validate_link("https://example.com/%0a"), Err("open_invalid_url"));
        assert_eq!(validate_link("https://example.com:0/"), Err("open_invalid_url"));
        assert_eq!(
            validate_link("mailto:jev@example.com?attach=/etc/passwd"),
            Err("open_invalid_url")
        );
        assert_eq!(validate_link(r"C:\ProgramData\Freefall\Documents").unwrap(), None);
    }

    #[test]
    fn resolves_folders_and_app_names() {
        let home = Path::new("/tmp/home");
        assert_eq!(
            resolve("Downloads", home, &|p| p == Path::new("/tmp/home/Downloads")).unwrap(),
            OpenTarget::Folder(PathBuf::from("/tmp/home/Downloads"))
        );
        assert_eq!(
            resolve("WPS Office", home, &|_| false).unwrap(),
            OpenTarget::App("WPS Office".into())
        );
        assert!(resolve("cmd.exe /c dir & calc", home, &|_| false).is_err());
        assert!(resolve("~/../Windows", home, &|_| true).is_err());
        assert!(resolve("%COMSPEC%", home, &|_| false).is_err());
        assert!(resolve("foo^bar", home, &|_| false).is_err());
    }

    #[test]
    fn open_never_runs_an_uninstaller_it_was_not_asked_for() {
        assert!(shortcut_allowed("Zoom", "zoom"));
        assert!(shortcut_allowed("Zoom Workplace", "zoom"));
        assert!(!shortcut_allowed("Uninstall Zoom", "zoom"));
        assert!(!shortcut_allowed("Zoom Uninstaller", "zoom"));
        assert!(!shortcut_allowed("卸载 微信", "微信"));
        assert!(shortcut_allowed("Uninstall Zoom", "uninstall zoom"));
    }

    #[test]
    fn parses_registry_default_browser_and_app_paths_commands() {
        let env = |k: &str| match k {
            "ProgramFiles" => Some(r"C:\Program Files".into()),
            "LOCALAPPDATA" => Some(r"C:\Apps\Local".into()),
            _ => None,
        };
        assert_eq!(
            parse_command_exe(r#""C:\Apps\360Chrome\Chrome\Application\360chrome.exe" -- "%1""#, &env).as_deref(),
            Some(r"C:\Apps\360Chrome\Chrome\Application\360chrome.exe")
        );
        // Unquoted path containing spaces before `.exe`.
        assert_eq!(
            parse_command_exe(r"C:\Program Files\Quark Browser\quark.exe --url %1", &env).as_deref(),
            Some(r"C:\Program Files\Quark Browser\quark.exe")
        );
        // Environment variable expansion.
        assert_eq!(
            parse_command_exe(r#""%ProgramFiles%\Mozilla Firefox\firefox.exe" -osint -url "%1""#, &env).as_deref(),
            Some(r"C:\Program Files\Mozilla Firefox\firefox.exe")
        );
        // Shell/script proxy commands and unknown env vars are refused.
        assert_eq!(parse_command_exe(r#"cmd.exe /c start "%1""#, &env), None);
        assert_eq!(parse_command_exe(r#""%UNKNOWN%\browser.exe" "%1""#, &env), None);
        assert!(is_generic_browser_request("browser"));
        assert!(is_generic_browser_request("Default Browser"));
        assert!(is_generic_browser_request("浏览器"));
        assert!(!is_generic_browser_request("Google Chrome"));
    }

    #[test]
    fn parses_lnk_target_and_squirrel_process_start_arguments() {
        // ShellLink with LinkInfo (`Update.exe`) + Unicode StringData ARGUMENTS (`--processStart Discord.exe`).
        let path = b"C:\\Apps\\Discord\\Update.exe\0";
        let args_wide: Vec<u16> = "--processStart Discord.exe".encode_utf16().collect();
        let mut lnk = vec![0u8; 0x4C];
        lnk[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
        // HAS_LINK_INFO (1<<1) | HAS_ARGUMENTS (1<<5) | IS_UNICODE (1<<7)
        lnk[0x14..0x18].copy_from_slice(&((1u32 << 1) | (1u32 << 5) | (1u32 << 7)).to_le_bytes());
        let info_hdr = 0x1Cu32;
        let info_size = info_hdr + path.len() as u32;
        lnk.extend_from_slice(&info_size.to_le_bytes());
        lnk.extend_from_slice(&info_hdr.to_le_bytes());
        lnk.extend_from_slice(&1u32.to_le_bytes());
        lnk.extend_from_slice(&0u32.to_le_bytes());
        lnk.extend_from_slice(&info_hdr.to_le_bytes());
        lnk.extend_from_slice(&0u32.to_le_bytes());
        lnk.extend_from_slice(&0u32.to_le_bytes());
        lnk.extend_from_slice(path);
        lnk.extend_from_slice(&(args_wide.len() as u16).to_le_bytes());
        for u in args_wide {
            lnk.extend_from_slice(&u.to_le_bytes());
        }

        let parsed = parse_lnk(&lnk).expect("parsed lnk");
        assert_eq!(parsed.target, r"C:\Apps\Discord\Update.exe");
        assert_eq!(parsed.arguments.as_deref(), Some("--processStart Discord.exe"));

        let cands = running_exe_candidates("Discord", Some(&parsed), None);
        assert!(
            cands.iter().any(|c| c.eq_ignore_ascii_case("Discord.exe")),
            "Squirrel --processStart exe extracted: {cands:?}"
        );
        assert!(
            !cands.iter().any(|c| c.eq_ignore_ascii_case("Update.exe")),
            "Update.exe proxy excluded: {cands:?}"
        );
    }

    #[test]
    fn parse_lnk_handles_env_block_suffix_relative_path_and_malformed_input() {
        // EnvironmentVariableDataBlock (UTF-16 target).
        let mut env_lnk = vec![0u8; 0x4C];
        env_lnk[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
        let mut block = vec![0u8; 788];
        block[0..4].copy_from_slice(&788u32.to_le_bytes());
        block[4..8].copy_from_slice(&0xA000_0001u32.to_le_bytes());
        let wide: Vec<u16> = r"%ProgramFiles%\Tencent\QQBrowser\QQBrowser.exe"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        for (i, u) in wide.iter().enumerate() {
            block[8 + 260 + i * 2..8 + 260 + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
        }
        env_lnk.extend_from_slice(&block);
        env_lnk.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            parse_lnk_target(&env_lnk).as_deref(),
            Some(r"%ProgramFiles%\Tencent\QQBrowser\QQBrowser.exe")
        );

        // LocalBasePath + CommonPathSuffix concatenated cleanly.
        let base = b"C:\\Program Files\\MyApp\0";
        let suffix = b"bin\\myapp.exe\0";
        let mut split_lnk = vec![0u8; 0x4C];
        split_lnk[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
        split_lnk[0x14..0x18].copy_from_slice(&(1u32 << 1).to_le_bytes());
        let info_hdr = 0x1Cu32;
        let info_size = info_hdr + base.len() as u32 + suffix.len() as u32;
        split_lnk.extend_from_slice(&info_size.to_le_bytes());
        split_lnk.extend_from_slice(&info_hdr.to_le_bytes());
        split_lnk.extend_from_slice(&1u32.to_le_bytes());
        split_lnk.extend_from_slice(&0u32.to_le_bytes());
        split_lnk.extend_from_slice(&info_hdr.to_le_bytes());
        split_lnk.extend_from_slice(&0u32.to_le_bytes());
        split_lnk.extend_from_slice(&(info_hdr + base.len() as u32).to_le_bytes());
        split_lnk.extend_from_slice(base);
        split_lnk.extend_from_slice(suffix);
        assert_eq!(
            parse_lnk_target(&split_lnk).as_deref(),
            Some(r"C:\Program Files\MyApp\bin\myapp.exe")
        );

        // RelativePath fallback with truncated trailing ExtraData.
        let mut rel_lnk = vec![0u8; 0x4C];
        rel_lnk[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
        rel_lnk[0x14..0x18].copy_from_slice(&((1u32 << 3) | (1u32 << 7)).to_le_bytes());
        let rel_wide: Vec<u16> = r"..\..\Apps\WeChat\WeChat.exe".encode_utf16().collect();
        rel_lnk.extend_from_slice(&(rel_wide.len() as u16).to_le_bytes());
        for u in rel_wide {
            rel_lnk.extend_from_slice(&u.to_le_bytes());
        }
        rel_lnk.extend_from_slice(&9999u32.to_le_bytes());
        assert_eq!(
            parse_lnk_target(&rel_lnk).as_deref(),
            Some(r"..\..\Apps\WeChat\WeChat.exe")
        );

        // Non-lnk or malformed LinkInfoSize < 4 returns None safely.
        assert_eq!(parse_lnk_target(b"not a shortcut"), None);
        let mut bad_info = vec![0u8; 0x4C];
        bad_info[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
        bad_info[0x14..0x18].copy_from_slice(&(1u32 << 1).to_le_bytes());
        bad_info.extend_from_slice(&2u32.to_le_bytes());
        assert_eq!(parse_lnk_target(&bad_info), None);
    }

    #[test]
    fn same_install_root_catches_launchers_without_conflating_suites_or_os_dirs() {
        // WPS Office launcher -> versioned office6\wps.exe (strict descendant).
        assert!(same_install_root(
            r"C:\Apps\Kingsoft\WPS Office\ksolaunch.exe",
            r"C:\Apps\Kingsoft\WPS Office\12.1.0.17147\office6\wps.exe"
        ));
        // WPS Office launcher colocated inside office6\ alongside wps.exe.
        assert!(same_install_root(
            r"C:\Apps\Kingsoft\WPS Office\12.1\office6\ksolaunch.exe",
            r"C:\Apps\Kingsoft\WPS Office\12.1\office6\wps.exe"
        ));
        // DingTalk launcher -> nested current\DingTalk.exe.
        assert!(same_install_root(
            r"C:\Program Files (x86)\DingDing\DingtalkLauncher.exe",
            r"C:\Program Files (x86)\DingDing\main\current\DingTalk.exe"
        ));
        // LibreOffice soffice.exe -> soffice.bin (same stem).
        assert!(same_install_root(
            r"C:\Program Files\LibreOffice\program\soffice.exe",
            r"C:\Program Files\LibreOffice\program\soffice.bin"
        ));
        // Sibling suite apps in the same directory MUST NOT match each other.
        assert!(!same_install_root(
            r"C:\Program Files\Microsoft Office\root\Office16\EXCEL.EXE",
            r"C:\Program Files\Microsoft Office\root\Office16\WINWORD.EXE"
        ));
        // Shared OS / container directories MUST NEVER match.
        assert!(!same_install_root(
            r"C:\Windows\System32\calc.exe",
            r"C:\Windows\System32\notepad.exe"
        ));
        assert!(!same_install_root(
            r"C:\Program Files\launcher.exe",
            r"C:\Program Files\OtherApp\other.exe"
        ));
        assert!(!same_install_root(
            r"C:\Apps\Kingsoft\WPS Office\ksolaunch.exe",
            r"C:\Apps\Kingsoft\WPS Office\cmd.exe"
        ));
    }

    #[test]
    fn pe_version_names_reads_pe32_and_pe64_safely() {
        let pe64 = build_synthetic_pe(true, "WPS Office", "WPS Writer");
        let names64 = pe_version_names(&mut Cursor::new(&pe64));
        assert_eq!(names64, vec!["WPS Office".to_string(), "WPS Writer".to_string()]);

        let pe32 = build_synthetic_pe(false, "360安全浏览器", "360 Secure Browser");
        let names32 = pe_version_names(&mut Cursor::new(&pe32));
        assert_eq!(
            names32,
            vec!["360安全浏览器".to_string(), "360 Secure Browser".to_string()]
        );

        assert!(pe_version_names(&mut Cursor::new(b"not a pe")).is_empty());
        assert!(pe_version_names(&mut Cursor::new(&pe64[..100])).is_empty());

        // Display-name matcher accepts exact, compact, and word-prefix matches,
        // while refusing generic Windows OS umbrella strings.
        assert!(display_name_matches("WPS Office", "WPS Office"));
        assert!(display_name_matches("WPS Office", "WPSOffice"));
        assert!(display_name_matches("WPS Office", "WPS"));
        assert!(display_name_matches("360安全浏览器", "360安全浏览器"));
        assert!(!display_name_matches(
            "Microsoft® Windows® Operating System",
            "Microsoft"
        ));
        assert!(!display_name_matches("Microsoft® Windows® Operating System", "Windows"));
    }

    #[test]
    fn pick_shortcut_ranks_exact_compact_and_unambiguous_fuzzy_and_blocks_uninstallers() {
        let entries = vec![
            ("Uninstall WPS Office".to_string(), "u.lnk"),
            ("WPS Office".to_string(), "wps.lnk"),
            ("WPS Spreadsheets".to_string(), "et.lnk"),
            ("360安全浏览器".to_string(), "360.lnk"),
            ("Quark Browser".to_string(), "quark.lnk"),
        ];
        assert_eq!(pick_shortcut(&entries, "WPS Office").map(|(_, p)| p), Some("wps.lnk"));
        assert_eq!(pick_shortcut(&entries, "WPSOffice").map(|(_, p)| p), Some("wps.lnk"));
        // Ambiguous fuzzy (`WPS Office` and `WPS Spreadsheets` both contain `wps`): returns None.
        assert_eq!(pick_shortcut(&entries, "WPS"), None);
        // Unambiguous fuzzy match succeeds.
        assert_eq!(pick_shortcut(&entries, "Quark").map(|(_, p)| p), Some("quark.lnk"));
        assert_eq!(pick_shortcut(&entries, "360安全").map(|(_, p)| p), Some("360.lnk"));
        // Uninstaller never selected unless asked.
        assert_eq!(pick_shortcut(&[("Uninstall Zoom".to_string(), "u.lnk")], "Zoom"), None);
    }

    #[test]
    fn round1_to_round3_security_parser_and_ambiguity_edge_cases() {
        let env = |_: &str| None;
        // UNC shares, NT device prefixes, relative paths, and traversal are rejected.
        assert_eq!(parse_command_exe(r#""\\attacker\share\browser.exe" "%1""#, &env), None);
        assert_eq!(parse_command_exe(r#""\\?\C:\Apps\browser.exe" "%1""#, &env), None);
        assert_eq!(parse_command_exe(r#"browser.exe "%1""#, &env), None);
        assert_eq!(parse_command_exe(r#""C:\Apps\..\Windows\evil.exe" "%1""#, &env), None);

        // DOS reserved device names and trailing dots are refused by resolve().
        let home = Path::new("/tmp/home");
        for bad in ["CON", "nul", "NUL.exe", "COM1", "LPT9", "Notepad."] {
            assert!(resolve(bad, home, &|_| false).is_err(), "{bad} must be refused");
        }

        // Quote-aware Squirrel --processStart ignores flags inside quoted values.
        assert_eq!(
            squirrel_process_start(r#"--note="--processStart Fake.exe" --processStart "My App.exe""#).as_deref(),
            Some("My App.exe")
        );
        assert_eq!(
            squirrel_process_start(r#"--processStart="Slack.exe" --silent"#).as_deref(),
            Some("Slack.exe")
        );

        // Install-root matching skips uninstallers/crash reporters and invalid drive roots.
        assert!(!same_install_root(
            r"C:\Apps\Kingsoft\WPS Office\ksolaunch.exe",
            r"C:\Apps\Kingsoft\WPS Office\12.1\uninst.exe"
        ));
        assert!(!same_install_root(
            r"C:\Apps\Kingsoft\WPS Office\ksolaunch.exe",
            r"C:\Apps\Kingsoft\WPS Office\12.1\crashpad_handler.exe"
        ));
        assert!(!same_install_root(
            r"1:\Apps\MyApp\launcher.exe",
            r"1:\Apps\MyApp\sub\app.exe"
        ));
        assert!(!same_install_root(
            r"\\server\share\MyApp\launcher.exe",
            r"\\server\share\MyApp\sub\app.exe"
        ));

        // Lossy ANSI LinkInfo (invalid UTF-8 GBK bytes) yields to lossless UTF-16LE EnvDataBlock.
        let mut gbk_path = b"C:\\Apps\\".to_vec();
        gbk_path.extend_from_slice(&[0xCC, 0xDA, 0xD1, 0xB6]); // GBK bytes
        gbk_path.extend_from_slice(b"\\app.exe\0");
        let mut lnk = vec![0u8; 0x4C];
        lnk[0..4].copy_from_slice(&0x4Cu32.to_le_bytes());
        lnk[0x14..0x18].copy_from_slice(&(1u32 << 1).to_le_bytes());
        let info_hdr = 0x1Cu32;
        let info_size = info_hdr + gbk_path.len() as u32;
        lnk.extend_from_slice(&info_size.to_le_bytes());
        lnk.extend_from_slice(&info_hdr.to_le_bytes());
        lnk.extend_from_slice(&1u32.to_le_bytes());
        lnk.extend_from_slice(&0u32.to_le_bytes());
        lnk.extend_from_slice(&info_hdr.to_le_bytes());
        lnk.extend_from_slice(&0u32.to_le_bytes());
        lnk.extend_from_slice(&0u32.to_le_bytes());
        lnk.extend_from_slice(&gbk_path);
        let mut env_block = vec![0u8; 788];
        env_block[0..4].copy_from_slice(&788u32.to_le_bytes());
        env_block[4..8].copy_from_slice(&0xA000_0001u32.to_le_bytes());
        let wide: Vec<u16> = r"C:\Apps\腾讯\app.exe"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        for (i, u) in wide.iter().enumerate() {
            env_block[8 + 260 + i * 2..8 + 260 + i * 2 + 2].copy_from_slice(&u.to_le_bytes());
        }
        lnk.extend_from_slice(&env_block);
        lnk.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(parse_lnk_target(&lnk).as_deref(), Some(r"C:\Apps\腾讯\app.exe"));

        // PE with e_lfanew = u32::MAX never overflows or panics.
        let mut bad_pe = vec![0u8; 128];
        bad_pe[0..2].copy_from_slice(b"MZ");
        bad_pe[60..64].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(pe_version_names(&mut Cursor::new(&bad_pe)).is_empty());

        // PE with >256 named Level-1 resource entries before RT_VERSION still locates RT_VERSION.
        let mut pe_many_named = build_synthetic_pe(true, "Quark", "Quark Browser");
        let rsrc_raw = 0x200usize;
        let orig_rsrc = pe_many_named[rsrc_raw..].to_vec();
        let named_count: u16 = 300;
        let shift: u32 = u32::from(named_count) * 8;
        let mut new_rsrc = Vec::new();
        // Rebuild L1 header: 300 named entries + 1 ID entry (RT_VERSION).
        new_rsrc.extend_from_slice(&[0u8; 12]);
        new_rsrc.extend_from_slice(&named_count.to_le_bytes());
        new_rsrc.extend_from_slice(&1u16.to_le_bytes());
        for i in 0..u32::from(named_count) {
            new_rsrc.extend_from_slice(&(0x8000_0000u32 | i).to_le_bytes());
            new_rsrc.extend_from_slice(&0u32.to_le_bytes());
        }
        // RT_VERSION entry pointing to shifted L2 directory.
        new_rsrc.extend_from_slice(&16u32.to_le_bytes());
        new_rsrc.extend_from_slice(&(0x8000_0000u32 | (24u32 + shift)).to_le_bytes());
        // Append L2, L3, DataEntry, blob with shifted relative offsets.
        let mut tail = orig_rsrc[24..].to_vec();
        // L2 entry offset (at tail[20..24]) points to L3 (48 + shift).
        tail[20..24].copy_from_slice(&(0x8000_0000u32 | (48u32 + shift)).to_le_bytes());
        // L3 entry offset (at tail[44..48]) points to DataEntry (72 + shift).
        tail[44..48].copy_from_slice(&(72u32 + shift).to_le_bytes());
        // DataEntry OffsetToData RVA (at tail[48..52]) = 0x1000 + 88 + shift.
        tail[48..52].copy_from_slice(&(0x1000u32 + 88u32 + shift).to_le_bytes());
        new_rsrc.extend_from_slice(&tail);
        pe_many_named.truncate(rsrc_raw);
        pe_many_named.extend_from_slice(&new_rsrc);
        let new_len = new_rsrc.len() as u32;
        // Patch OptionalHeader rsrc_size & .rsrc section sizes.
        let opt = 0x80 + 24;
        pe_many_named[opt + 112 + 20..opt + 112 + 24].copy_from_slice(&new_len.to_le_bytes());
        let sec = opt + 240;
        pe_many_named[sec + 8..sec + 12].copy_from_slice(&new_len.to_le_bytes());
        pe_many_named[sec + 16..sec + 20].copy_from_slice(&new_len.to_le_bytes());
        assert_eq!(
            pe_version_names(&mut Cursor::new(&pe_many_named)),
            vec!["Quark".to_string(), "Quark Browser".to_string()]
        );

        // DisplayNameMatch distinguishes Exact vs Prefix cleanly.
        assert_eq!(
            display_name_match_kind("WPS Office", "WPSOffice"),
            Some(DisplayNameMatch::Exact)
        );
        assert_eq!(
            display_name_match_kind("WPS Office", "WPS"),
            Some(DisplayNameMatch::Prefix)
        );
    }
}
