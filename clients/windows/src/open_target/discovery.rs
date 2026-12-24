//! OS-neutral Windows app discovery: alias expansion, command-line parsing,
//! Squirrel/launcher-stub matching, and shortcut/display-name ranking.

use super::{LnkInfo, shortcut_allowed};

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
        "task manager" | "任务管理器" => "taskmgr.exe",
        "control panel" | "控制面板" => "control.exe",
        "device manager" | "设备管理器" => "devmgmt.msc",
        "disk management" | "磁盘管理" => "diskmgmt.msc",
        "services" | "服务管理" | "系统服务" => "services.msc",
        "system information" | "系统信息" => "msinfo32.exe",
        "snipping tool" | "截图工具" => "snippingtool.exe",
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
        "task manager" | "任务管理器" => &["Taskmgr.exe"],
        "system information" | "系统信息" => &["msinfo32.exe"],
        "snipping tool" | "截图工具" => &["SnippingTool.exe", "ScreenClippingHost.exe"],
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

/// Cross-lingual display-name and executable-stem aliases for apps whose spoken
/// name (commonly Chinese) differs from their English Windows shortcut stem,
/// Registry `App Paths` key, or PE `ProductName` (for example `"谷歌浏览器"` ->
/// `&["Google Chrome", "chrome"]`).
///
/// Every candidate still goes through dynamic local discovery (running windows,
/// Start Menu / Desktop `.lnk`, Registry `App Paths`, PE metadata, or built-in
/// system apps) — no vendor install paths are hardcoded and uninstalled apps
/// still return `open_not_found`.
pub fn query_aliases(name: &str) -> &'static [&'static str] {
    let clean = name.trim().to_lowercase();
    let base = clean.strip_suffix(".exe").unwrap_or(&clean).trim();
    match base {
        "谷歌浏览器" | "google浏览器" | "chrome浏览器" | "谷歌chrome" | "google chrome" | "chrome" => {
            &["Google Chrome", "chrome"]
        }
        "微软浏览器" | "edge浏览器" | "微软edge" | "microsoft edge" | "edge" | "msedge" => {
            &["Microsoft Edge", "msedge", "edge"]
        }
        "火狐浏览器" | "火狐" | "firefox浏览器" | "mozilla firefox" | "firefox" => {
            &["Mozilla Firefox", "Firefox", "firefox"]
        }
        "勇敢浏览器" | "brave浏览器" | "brave" | "brave browser" => &["Brave", "brave"],
        "欧朋浏览器" | "opera浏览器" | "opera" => &["Opera", "opera"],
        "夸克浏览器" | "夸克" => &["Quark", "quark"],
        "360浏览器" | "360安全浏览器" => &["360安全浏览器", "360se", "360Chrome"],
        "360极速浏览器" => &["360极速浏览器", "360chrome", "360ChromeX"],
        "搜狗浏览器" | "搜狗高速浏览器" => &["搜狗高速浏览器", "SogouExplorer"],
        "qq浏览器" => &["QQ浏览器", "QQBrowser"],
        "uc浏览器" => &["UC浏览器", "UCBrowser"],
        "wps" | "wps office" | "wps文字" | "wps表格" | "wps演示" | "金山wps" => {
            &["WPS Office", "wps", "ksolaunch"]
        }
        "微信" => &["WeChat", "Weixin", "wechat", "weixin"],
        "企业微信" => &["企业微信", "WXWork", "wxwork"],
        "钉钉" => &["钉钉", "DingTalk", "DingtalkLauncher"],
        "飞书" => &["飞书", "Feishu", "Lark"],
        "腾讯会议" => &["腾讯会议", "WeMeet", "wemeetapp"],
        "腾讯qq" | "qq" => &["QQ", "腾讯QQ", "QQScLauncher"],
        "网易云音乐" => &["网易云音乐", "cloudmusic"],
        "qq音乐" => &["QQ音乐", "QQMusic"],
        "酷狗音乐" | "酷狗" => &["酷狗音乐", "KuGou"],
        "剪映" | "剪映专业版" => &["剪映专业版", "JianyingPro"],
        "百度网盘" => &["百度网盘", "BaiduNetdisk"],
        "有道词典" | "网易有道词典" => &["网易有道词典", "YoudaoDict"],
        "迅雷" => &["迅雷", "Thunder"],
        "向日葵" | "向日葵远程控制" => &["向日葵远程控制", "SunloginClient"],
        "vscode" | "vs code" | "visual studio code" | "code" => &["Visual Studio Code", "Code"],
        "终端" | "windows终端" | "微软终端" => &["Windows Terminal", "wt"],
        "资源管理器" | "文件管理器" => &["File Explorer", "explorer"],
        "应用商店" | "微软商店" => &["Microsoft Store"],
        "微软word" | "word" => &["Word", "Microsoft Word", "winword"],
        "微软excel" | "excel" => &["Excel", "Microsoft Excel", "excel"],
        "微软ppt" | "ppt" | "powerpoint" => &["PowerPoint", "Microsoft PowerPoint", "powerpnt"],
        "邮件" | "微软邮箱" => &["Outlook", "Mail", "olk"],
        "photoshop" | "ps" => &["Adobe Photoshop", "Photoshop"],
        "电报" | "telegram" => &["Telegram", "Telegram Desktop"],
        "steam" => &["Steam", "steam"],
        _ => &[],
    }
}

/// Ordered discovery query names for `app`: always starts with the caller's
/// literal name, then optionally appends cross-lingual aliases outside Private
/// mode (case-insensitively deduplicated).
pub fn discovery_queries(app: &str, include_aliases: bool) -> Vec<String> {
    let trimmed = app.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = vec![trimmed.to_string()];
    if include_aliases {
        for &alias in query_aliases(trimmed) {
            if !out.iter().any(|existing| existing.eq_ignore_ascii_case(alias)) {
                out.push(alias.to_string());
            }
        }
    }
    out
}

/// Candidate executable names to match against already-running windows for
/// `open "<app>"`, combining the requested name, built-in system aliases, an
/// optional resolved shortcut (`LnkInfo`, including Squirrel `--processStart`),
/// and an optional resolved executable path (such as default browser or
/// Registry `App Paths`).
pub fn running_exe_candidates(app: &str, shortcut: Option<&LnkInfo>, extra_exe: Option<&str>) -> Vec<String> {
    running_exe_candidates_for_queries(&[app.to_string()], shortcut, extra_exe)
}

/// Like [`running_exe_candidates`], aggregating candidates across ordered
/// discovery query names (such as `"谷歌浏览器"` + `"Google Chrome"` + `"chrome"`).
pub fn running_exe_candidates_for_queries(
    queries: &[String],
    shortcut: Option<&LnkInfo>,
    extra_exe: Option<&str>,
) -> Vec<String> {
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
    for app in queries {
        if !is_generic_browser_request(app) {
            push_unique(&mut out, app);
        }
        for &exe in running_process_names(app) {
            push_unique(&mut out, exe);
        }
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

/// Like [`pick_shortcut`], trying an ordered slice of query names against one
/// collected shortcut list so cross-lingual aliases never rescan the disk.
pub fn pick_shortcut_any<P: Clone>(entries: &[(String, P)], queries: &[String]) -> Option<(String, P)> {
    queries.iter().find_map(|q| pick_shortcut(entries, q))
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
