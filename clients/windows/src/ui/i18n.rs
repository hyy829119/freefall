//! Interface language: Chinese (the default) or English.
//!
//! The layouts in `ui` are written in English and stay English, so tests
//! read the same everywhere. The renderer turns each piece of text into
//! the chosen language as it measures and draws it (`tr`), and the window
//! code does the same for native text: menus, titles, placeholders.
//!
//! A text is looked up whole first, then against templates with slots
//! (`{0}` takes any text, translated in turn; `{n}` takes a number), then
//! line by line, part by part around " · ", and sentence by sentence.
//! What is not in the tables (names, the user's own words, the brain's
//! answers) is shown as it is.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    #[default]
    Zh,
    En,
}

impl Lang {
    pub const ALL: [Lang; 2] = [Lang::Zh, Lang::En];

    /// The language's own name, as the Language popup lists it.
    pub fn name(self) -> &'static str {
        match self {
            Lang::Zh => "中文",
            Lang::En => "English",
        }
    }
}

/// English until the app reads the settings, so headless code and tests
/// see the layouts' own text.
static CURRENT: AtomicU8 = AtomicU8::new(1);

pub fn set(lang: Lang) {
    CURRENT.store(
        match lang {
            Lang::Zh => 0,
            Lang::En => 1,
        },
        Ordering::Relaxed,
    );
    CACHE.with(|c| c.borrow_mut().clear());
}

pub fn current() -> Lang {
    if CURRENT.load(Ordering::Relaxed) == 0 {
        Lang::Zh
    } else {
        Lang::En
    }
}

thread_local! {
    static CACHE: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
}

/// `text` in the current language.
pub fn tr(text: &str) -> Cow<'_, str> {
    if current() == Lang::En || !text.bytes().any(|b| b.is_ascii_alphabetic()) {
        return Cow::Borrowed(text);
    }
    if let Some(hit) = CACHE.with(|c| c.borrow().get(text).cloned()) {
        return Cow::Owned(hit);
    }
    let out = translate(Lang::Zh, text);
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() > 4096 {
            c.clear();
        }
        c.insert(text.to_string(), out.clone());
    });
    Cow::Owned(out)
}

/// `text` in `lang`, without the cache.
pub fn translate(lang: Lang, text: &str) -> String {
    match lang {
        Lang::En => text.to_string(),
        Lang::Zh => zh(text, 0).unwrap_or_else(|| text.to_string()),
    }
}

fn exact(text: &str) -> Option<&'static str> {
    use std::sync::OnceLock;
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| ZH.iter().copied().collect()).get(text).copied()
}

/// The Chinese for `text`, or None when nothing in it is known.
fn zh(text: &str, depth: u8) -> Option<String> {
    if depth > 6 || text.is_empty() {
        return None;
    }
    if text.contains('\n') {
        let lines: Vec<String> = text
            .split('\n')
            .map(|l| zh(l, depth).unwrap_or_else(|| l.to_string()))
            .collect();
        let out = lines.join("\n");
        return (out != text).then_some(out);
    }
    let body = text.trim();
    if body.len() != text.len() {
        let lead = &text[..text.len() - text.trim_start().len()];
        let trail = &text[text.trim_end().len()..];
        return zh(body, depth).map(|t| format!("{lead}{t}{trail}"));
    }
    if let Some(t) = exact(text) {
        return Some(t.to_string());
    }
    for (en, cn) in TEMPLATES {
        if let Some(caps) = matches(en, text) {
            return Some(fill(cn, &caps, depth));
        }
    }
    if depth > 0 {
        for (en, cn) in LISTS {
            if let Some(caps) = matches(en, text) {
                return Some(fill(cn, &caps, depth));
            }
        }
    }
    for sep in [" \u{b7} ", " \u{2014} "] {
        if text.contains(sep) {
            let parts: Vec<String> = text
                .split(sep)
                .map(|p| zh(p, depth).unwrap_or_else(|| p.to_string()))
                .collect();
            let out = parts.join(sep);
            return (out != text).then_some(out);
        }
    }
    let sentences = sentences(text);
    if sentences.len() > 1 {
        // The longest run of sentences that is known as a whole, from each
        // start: a notice of several sentences may be followed by another.
        let mut any = false;
        let mut out = String::new();
        let mut i = 0;
        while i < sentences.len() {
            let found = (i + 1..=sentences.len()).rev().find_map(|j| {
                if j - i == sentences.len() {
                    return None;
                }
                zh(&sentences[i..j].join(" "), depth).map(|t| (j, t))
            });
            match found {
                Some((j, t)) => {
                    any = true;
                    out.push_str(&t);
                    i = j;
                }
                None => {
                    if !out.is_empty() && !out.ends_with(' ') {
                        out.push(' ');
                    }
                    out.push_str(sentences[i]);
                    out.push(' ');
                    i += 1;
                }
            }
        }
        return any.then(|| out.trim_end().to_string());
    }
    None
}

/// Split after ". ", "? " and "! ", keeping the mark with its sentence.
fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let b = text.as_bytes();
    for i in 0..b.len().saturating_sub(1) {
        if matches!(b[i], b'.' | b'?' | b'!') && b[i + 1] == b' ' {
            out.push(&text[start..=i]);
            start = i + 2;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

#[derive(Debug)]
enum Piece<'a> {
    Lit(&'a str),
    Any,
    Num,
    Raw,
}

fn pieces(t: &str) -> Vec<Piece<'_>> {
    let mut out = Vec::new();
    let mut rest = t;
    while let Some(i) = rest.find('{') {
        if i > 0 {
            out.push(Piece::Lit(&rest[..i]));
        }
        let end = rest[i..].find('}').map(|e| i + e).unwrap_or(rest.len() - 1);
        out.push(match &rest[i..=end] {
            "{n}" => Piece::Num,
            "{q}" => Piece::Raw,
            _ => Piece::Any,
        });
        rest = &rest[end + 1..];
    }
    if !rest.is_empty() {
        out.push(Piece::Lit(rest));
    }
    out
}

/// The slots' text when `text` fits the template `en` exactly.
fn matches<'t>(en: &str, text: &'t str) -> Option<Vec<(&'t str, bool)>> {
    fn go<'t>(p: &[Piece], text: &'t str, caps: &mut Vec<(&'t str, bool)>) -> bool {
        match p.first() {
            None => text.is_empty(),
            Some(Piece::Lit(l)) => text.strip_prefix(*l).is_some_and(|r| go(&p[1..], r, caps)),
            Some(slot) => {
                let num = matches!(slot, Piece::Num);
                for (i, _) in text.char_indices().skip(1).chain(std::iter::once((text.len(), ' '))) {
                    let (cap, rest) = text.split_at(i);
                    if num && !cap.chars().all(|c| c.is_ascii_digit() || c == '.' || c == ',') {
                        break;
                    }
                    caps.push((cap, num || matches!(slot, Piece::Raw)));
                    if go(&p[1..], rest, caps) {
                        return true;
                    }
                    caps.pop();
                }
                false
            }
        }
    }
    let p = pieces(en);
    let mut caps = Vec::new();
    go(&p, text, &mut caps).then_some(caps)
}

fn fill(cn: &str, caps: &[(&str, bool)], depth: u8) -> String {
    let mut out = cn.to_string();
    for (i, (cap, keep)) in caps.iter().enumerate() {
        let t = if *keep {
            cap.to_string()
        } else {
            zh(cap, depth + 1).unwrap_or_else(|| cap.to_string())
        };
        out = out.replacen(&format!("{{{i}}}"), &t, 1);
    }
    out
}

/// Templates, tried in order after the whole-text table. In the English
/// `{n}` takes a number, `{q}` any text kept as it is (what the user typed,
/// a name on screen) and any other `{…}` any text; in the Chinese the
/// slots are `{0}`, `{1}` in the English order.
const TEMPLATES: &[(&str, &str)] = &[
    // brain
    (
        "Using the brain already running at {q}.",
        "正在使用已在 {0} 运行的大脑。",
    ),
    (
        "Your {0} key is saved in Freefall, but this brain was started outside the app and uses its own environment ({1}).",
        "你的 {0} 密钥已保存在 Freefall 中，但这个大脑是在应用外启动的，使用它自己的环境（{1}）。",
    ),
    (
        "Port {n} is taken by another program. Quit it, or change the brain URL in Settings.",
        "端口 {0} 已被其他程序占用。请退出该程序，或在“设置”中更改大脑地址。",
    ),
    (
        "Another program is using port {n}, so Freefall did not connect to it. Quit that program, or to use a brain you started yourself, turn off Start the brain automatically in Settings > Brain.",
        "另一个程序正在使用端口 {0}，因此 Freefall 没有连接它。请退出该程序；如果要使用你自己启动的大脑，请在“设置 > 大脑”中关闭“自动启动大脑”。",
    ),
    (
        "Another app holds {q}. Change it in Settings > Shortcuts.",
        "另一个应用占用了 {0}。请在“设置 > 快捷键”中更改。",
    ),
    (
        "Private mode: open {q} first, then try again.",
        "私密模式：请先打开 {0}，然后重试。",
    ),
    (
        "no visible window of process {n}; start it first",
        "未找到进程 {0} 的可见窗口；请先启动该应用。",
    ),
    (
        "no visible window of an app named {q}; start it first. If it runs in Windows Terminal, Private mode cannot share it: Windows Terminal shows it inside a window whose tabs can hold other programs. Start it in a console window of its own (conhost.exe {q}) and try again",
        "未找到名为 {0} 的可见窗口；请先启动该应用。如果它运行在 Windows Terminal 中，隐私模式无法共享它：Windows Terminal 的标签页可能包含其他程序。请在独立控制台窗口中启动它（conhost.exe {1}）后再重试。",
    ),
    (
        "no visible window of an app named {q}; start it first",
        "未找到名为 {0} 的可见窗口；请先启动该应用。",
    ),
    (
        "no visible window of {q} on any display",
        "在任何显示器上都未找到 {0} 的可见窗口。",
    ),
    ("The brain stopped: {q}", "大脑已停止：{0}"),
    ("The brain did not start: {q}", "大脑未能启动：{0}"),
    (
        "The brain did not accept its owner token: {q}",
        "大脑未接受所有者令牌：{0}",
    ),
    ("The brain didn't answer: {q}", "大脑没有回应：{0}"),
    // models and keys
    ("{0} needs a key before it can work.", "{0} 需要密钥才能工作。"),
    ("{0} needs a key.", "{0} 需要密钥。"),
    ("Your {0} key is already saved.", "你的 {0} 密钥已保存。"),
    ("Use {0}", "使用 {0}"),
    ("Paste your {0} key", "粘贴你的 {0} 密钥"),
    (
        "Get one at {0}. Kept as {1} in Windows Credential Manager.",
        "在 {0} 获取。以 {1} 保存在 Windows 凭据管理器中。",
    ),
    // disclosure
    ("{0} ({1} model)", "{0}（{1} 模型）"),
    ("the Ollama server at {0}", "位于 {0} 的 Ollama 服务器"),
    ("the speech server at {q}", "位于 {0} 的语音服务器"),
    ("the Live server at {q}", "位于 {0} 的实时语音服务器"),
    ("the custom server at {q}", "位于 {0} 的自定义服务器"),
    (
        "Using {q} for hands-free Live voice (audio stays on this PC).",
        "已由本机模型 {0} 驱动连续实时语音（音频全程留在本机）。",
    ),
    ("Transcription failed ({q}).", "语音转写失败（{0}）。"),
    ("Heard: \u{201C}{q}\u{201D} ({n} ms)", "识别结果：“{0}”（{1} ms）"),
    (
        "Filtered ({0}, {n} ms) — no command triggered.",
        "已过滤（{0}，{1} ms）— 未触发任何操作。",
    ),
    ("Could not run microphone test: {q}", "无法运行试音：{0}"),
    ("Microphone test failed: {q}", "麦克风试音失败：{0}"),
    (
        "No key for {0}. Set {q}, then restart the brain.",
        "缺少 {0} 密钥。请在“设置 > 模型”中添加，或设置环境变量 {1} 后重启大脑。",
    ),
    (
        "No key for {0}. Add it in Settings > Models, or set {q}.",
        "缺少 {0} 密钥。请在“设置 > 模型”中添加，或设置环境变量 {1}。",
    ),
    (
        "No key for {0} speech to text. Add it in Settings > Voice or Settings > Models, or pick a speech model on this PC in Settings > Voice. You can still type.",
        "缺少 {0} 语音转文字密钥。请在“设置 > 语音”或“设置 > 模型”中添加，或在“设置 > 语音”中选择本机语音模型。你仍然可以打字输入。",
    ),
    (
        "Freefall sends your screen and the text of the app you are using to {0}, while it is running.",
        "Freefall 运行时，会把你的屏幕和正在使用的应用中的文字发送给{0}。",
    ),
    (
        "Freefall sends your screen, your voice and the text of the app you are using to {0}, while it is running.",
        "Freefall 运行时，会把你的屏幕、语音和正在使用的应用中的文字发送给{0}。",
    ),
    (
        "Freefall sends your screen and the text of the app you are using to {0}, while it is running. Your voice stays on this PC.",
        "Freefall 运行时，会把你的屏幕和正在使用的应用中的文字发送给{0}。你的语音留在这台电脑上。",
    ),
    (
        "When you have notes for an app, they go to {0} with requests in that app only.",
        "当你为某个应用添加了笔记，这些笔记只会在该应用的请求中发送给{0}。",
    ),
    ("Only {q}", "仅 {0}"),
    ("{n} of 6  \u{b7}  {0}", "第 {0}/6 步 \u{b7} {1}"),
    ("in {n} s", "{0} 秒后"),
    ("{size} \u{00B7} Downloading {pct}%", "{0} \u{00B7} 正在下载 {1}%"),
    ("Downloading {n}%", "正在下载 {0}%"),
    ("{size} \u{00B7} Importing {pct}%", "{0} \u{00B7} 正在校验导入 {1}%"),
    ("Importing {n}%", "正在校验导入 {0}%"),
    (
        "{size} \u{00B7} Paused at {pct}% (resumable)",
        "{0} \u{00B7} 已暂停在 {1}%（可断点续传）",
    ),
    ("Paused at {n}% (resumable)", "已暂停在 {0}%（可断点续传）"),
    (
        "Download failed ({q}). Check your connection and try again. Partial progress was saved and will resume next time.",
        "下载失败（{0}），请检查网络后重试。已保存下载进度，下次可继续下载。",
    ),
    (
        "Download failed ({q}). Check your connection and try again.",
        "下载失败（{0}），请检查网络后重试。",
    ),
    ("Missing required model file(s): {q}", "缺少必需的模型文件：{0}"),
    (
        "SHA-256 mismatch for {q} (got {q}, expected {q}).",
        "文件 {0} 的 SHA-256 校验失败（实际 {1}，期望 {2}）。",
    ),
    (
        "File {q} has unexpected size ({n} bytes, expected {n}).",
        "文件 {0} 大小不匹配（实际 {1} 字节，期望 {2} 字节）。",
    ),
    (
        "File {q} is larger than expected ({n} bytes).",
        "文件 {0} 超出预期大小（应为 {1} 字节）。",
    ),
    ("New version {q} is available.", "有新版本 {0} 可用。"),
    ("Freefall {q} is available.", "Freefall {0} 新版本可用。"),
    ("Freefall {q} is up to date.", "Freefall {0} 已是最新版本。"),
    ("Marked step {n}", "标记了第 {0} 步"),
    ("Declined confirmation for \u{201C}{q}\u{201D}.", "已拒绝确认“{0}”。"),
    ("Listening and watching ({q})", "正在聆听并观察（{0}）"),
    ("Local Live ({q})", "本机实时语音（{0}）"),
    ("New since you last agreed: {0}.", "自你上次同意后新增：{0}。"),
    ("Data goes to {0}", "数据发送给{0}"),
    // model and popover
    (
        "Private: only {q}, and it stays on this PC",
        "隐私：仅 {0}，且留在这台电脑上",
    ),
    ("Private: sending only {q} to {1}", "隐私：仅将 {0} 发送给{1}"),
    (
        "Private: {q} only, shared with {1} when you ask",
        "隐私：仅 {0}，在你提问时与{1}共享",
    ),
    (
        "Sending your screen and app text to {0}",
        "正在把你的屏幕和应用文字发送给{0}",
    ),
    (
        "Shared with {0} when you ask: your screen and app text",
        "在你提问时与{0}共享：你的屏幕和应用文字",
    ),
    (
        "Freefall asked to confirm \u{201C}{q}\u{201D}. Confirmations aren't on Windows yet, so it was declined.",
        "Freefall 请求确认“{0}”。Windows 版尚不支持确认，因此已拒绝。",
    ),
    ("Pointed at \u{201C}{q}\u{201D}", "指向了“{0}”"),
    ("Said \u{201C}{q}\u{201D}", "说了“{0}”"),
    ("Typed \u{201C}{q}\u{201D}", "输入了“{0}”"),
    ("Typed \"{q}\"", "输入了“{0}”"),
    ("Pressed {q}", "按下了 {0}"),
    ("Waited {n} ms", "等待了 {0} 毫秒"),
    ("Opened {q}", "打开了 {0}"),
    ("Held {q}", "按住了 {0}"),
    ("Let go of {q}", "松开了 {0}"),
    ("{n} min", "{0} 分钟"),
    ("{n} h", "{0} 小时"),
    ("{n} m", "{0} 分钟"),
    ("{n} d", "{0} 天"),
    ("{n} actions", "{0} 个操作"),
    ("{n} of 3 allowed", "已允许 {0}/3"),
    ("{n} action", "{0} 个操作"),
    ("Today {0}", "今天 {0}"),
    ("Yesterday {0}", "昨天 {0}"),
    ("Version {0}", "版本 {0}"),
    ("Freefall: {0}", "Freefall：{0}"),
    // onboarding
    ("Planned {n} steps.", "已规划 {0} 步。"),
    ("Planned {n} step.", "已规划 {0} 步。"),
    ("Or try \u{201C}{0}\u{201D} on your screen", "或在你的屏幕上试试“{0}”"),
    ("Results for {q}: {q}", "“{0}”的搜索结果：{1}"),
    // Tier 1 + Tier 2 diagnostics, displays, local actions, brain self-heal
    ("Display {n}", "显示器 {0}"),
    ("App: {q}", "应用：{0}"),
    ("All {n} checks passed.", "全部 {0} 项检测均通过。"),
    ("{n} passed, {n} warning(s).", "{0} 项通过，{1} 项警告。"),
    (
        "{n} passed, {n} warning(s), {n} failed.",
        "{0} 项通过，{1} 项警告，{2} 项失败。",
    ),
    ("Doctor: {0}", "系统体检：{0}"),
    (
        "Selected input '{0}' is a loopback/Stereo Mix device (causes voice echo).",
        "当前选择的输入“{0}”是内录/立体声混音设备（会引发语音回声）。",
    ),
    (
        "Saved microphone '{0}' is disconnected; will fall back to system default.",
        "已保存的麦克风“{0}”已断开，将自动回退到系统默认设备。",
    ),
    (
        "System default ({n} device(s) available)",
        "系统默认（共 {0} 个可用设备）",
    ),
    (
        "Configured for remote brain endpoint ({0}).",
        "已配置为远程大脑端点（{0}）。",
    ),
    ("Local brain running at {0}.", "本地大脑正运行于 {0}。"),
    ("Invalid local action: {0}", "无效的本地快捷动作：{0}"),
    ("Failed to start '{0}': {1}", "无法启动“{0}”：{1}"),
    (
        "Local action '{0}' timed out after {n} ms",
        "本地快捷动作“{0}”在 {1} ms 后超时",
    ),
    ("Ran local action '{0}'", "已执行本地快捷动作“{0}”"),
    (
        "Local action '{0}' exited with status {1}",
        "本地快捷动作“{0}”退出，状态码 {1}",
    ),
    (
        "Saved {n} allowlisted local actions to local_actions.json.",
        "已将 {0} 项白名单本地动作保存到 local_actions.json。",
    ),
    (
        "{n} allowlisted local action(s) ready (@ff <id> or registered voice trigger).",
        "已有 {0} 项白名单本地动作就绪（可用 @ff <id> 或注册语音口令触发）。",
    ),
    ("Available @ff local actions: {0}", "可用的 @ff 本地快捷动作：{0}"),
    (
        "Unknown @ff action '{0}'. Available: {1}",
        "未知的 @ff 动作“{0}”。可用列表：{1}",
    ),
    (
        "Run allowlisted local action \u{201C}{0}\u{201D}?",
        "确认执行白名单本地动作“{0}”？",
    ),
    ("Command: {0}", "命令：{0}"),
    ("Cancelled local action '{0}'.", "已取消本地动作“{0}”。"),
    ("Running local action '{0}'\u{2026}", "正在执行本地动作“{0}”\u{2026}"),
    ("Saved redacted bundle: {0}", "已导出脱敏诊断包：{0}"),
    ("Export failed: {0}", "导出失败：{0}"),
    (
        "Local brain stopped unexpectedly; auto-restarting in {n} s\u{2026}",
        "本地大脑意外退出，将在 {0} 秒后自动重启\u{2026}",
    ),
];

/// Joins inside a slot only ("OpenAI and Google"), so that a sentence
/// with "and" in it is never cut in two.
const LISTS: &[(&str, &str)] = &[("{0}, {1}", "{0}、{1}"), ("{0} and {1}", "{0}和{1}")];

/// Whole texts.
const ZH: &[(&str, &str)] = &[
    // providers and companies
    ("Local", "本地"),
    ("Demo", "演示"),
    ("Demo model", "演示模型"),
    (
        "One key for many models: openrouter.ai/keys",
        "一个密钥即可使用多种模型：openrouter.ai/keys",
    ),
    (
        "Runs on this PC with Ollama, no key needed",
        "用 Ollama 在这台电脑上运行，无需密钥",
    ),
    (
        "A scripted model for a first look: no key, no network",
        "用于初次体验的脚本模型：无需密钥，不联网",
    ),
    ("Alibaba Cloud", "阿里云"),
    ("ByteDance", "字节跳动"),
    ("Qwen", "通义千问 (Qwen)"),
    ("Doubao", "豆包 (Doubao)"),
    (
        "bailian.console.aliyun.com (DashScope)",
        "阿里云百炼控制台（DashScope）",
    ),
    ("console.volcengine.com/ark", "火山引擎方舟控制台（Ark）"),
    ("Moonshot AI", "月之暗面"),
    ("Zhipu AI", "智谱 AI"),
    ("Microsoft", "微软"),
    ("Amazon", "亚马逊"),
    ("Google", "谷歌"),
    // brain
    (
        "Freefall could not find its brain. Put freefall-app.exe in the Freefall folder, next to its .venv.",
        "Freefall 找不到它的大脑。请把 freefall-app.exe 放到 Freefall 文件夹中，与 .venv 放在一起。",
    ),
    (
        "Freefall's built-in brain is damaged. Download Freefall again and replace it.",
        "Freefall 内置的大脑已损坏。请重新下载 Freefall 并替换它。",
    ),
    (
        "The brain's Python setup is incomplete. In the Freefall folder, run: uv sync",
        "大脑的 Python 环境不完整。请在 Freefall 文件夹中运行：uv sync",
    ),
    (
        "The brain needs Python 3.11 or newer. In the Freefall folder, run: uv sync",
        "大脑需要 Python 3.11 或更高版本。请在 Freefall 文件夹中运行：uv sync",
    ),
    (
        "The brain did not start. See brain.log in Freefall's data folder (Settings > Privacy).",
        "大脑未能启动。请查看 Freefall 数据文件夹中的 brain.log（设置 > 隐私）。",
    ),
    (
        "Starting the Freefall brain on this PC\u{2026}",
        "正在这台电脑上启动 Freefall 大脑\u{2026}",
    ),
    (
        "Enter a valid ws:// or wss:// address in Settings > Brain.",
        "请在“设置 > 大脑”中输入有效的 ws:// 或 wss:// 地址。",
    ),
    // choice
    (
        "This is the Demo model. It is a scripted demo: it shows a plan and where it would act, but it never clicks or types. Pick a real model to get work done.",
        "这是演示模型。它只是脚本演示：会展示计划和将要操作的位置，但从不点击或输入。要真正完成工作，请选择一个真实模型。",
    ),
    (
        "Demo runs on this PC and never acts. It shows a plan and where it would act. Pick a real model to get work done.",
        "演示模型在这台电脑上运行，从不实际操作。它会展示计划和将要操作的位置。要真正完成工作，请选择一个真实模型。",
    ),
    ("Pick a real model", "选择真实模型"),
    (
        "Paste it in Settings > Models, or pick another model.",
        "请在“设置 > 模型”中粘贴，或选择其他模型。",
    ),
    ("Paste it in Settings > Models.", "请在“设置 > 模型”中粘贴。"),
    // disclosure
    (
        "Freefall reads your screen and the text of the app you are using on this PC only, while it is running.",
        "Freefall 运行时，只在这台电脑上读取你的屏幕和正在使用的应用中的文字。",
    ),
    ("Data stays on this PC", "数据留在这台电脑上"),
    // history
    ("Today", "今天"),
    ("Yesterday", "昨天"),
    ("Earlier", "更早"),
    ("No tasks yet", "还没有任务"),
    ("did not finish", "未完成"),
    (
        "No actions: the brain answered without acting.",
        "没有操作：大脑只作了回答，没有执行操作。",
    ),
    ("Replay in Dry-run", "以演练模式重放"),
    ("Copy log", "复制日志"),
    ("Copied", "已复制"),
    ("Couldn't copy", "无法复制"),
    // key check
    (
        "Key checked and saved in Windows Credential Manager.",
        "密钥已验证，并保存在 Windows 凭据管理器中。",
    ),
    (
        "Key accepted and saved, but the company says it is over its limit or out of credit.",
        "密钥有效并已保存，但服务商表示它已超出限额或余额不足。",
    ),
    (
        "The company refused this key. Check it and paste it again.",
        "服务商拒绝了这个密钥。请检查后重新粘贴。",
    ),
    (
        "Could not check the key (no connection?). Save it anyway, or try again.",
        "无法验证密钥（没有网络？）。你可以直接保存，或者重试。",
    ),
    (
        "Saved in Windows Credential Manager, not verified: your custom base URL could not confirm the key.",
        "已保存在 Windows 凭据管理器中，但未验证：你的自定义 Base URL 无法确认这个密钥。",
    ),
    // status and modes
    ("I understand", "我知道了"),
    ("Not connected", "未连接"),
    ("Connecting", "正在连接"),
    ("Connected", "已连接"),
    ("Not reachable", "无法连接"),
    ("Ready", "就绪"),
    (
        "Background: click into an app, then open Freefall",
        "后台：先点进一个应用，再打开 Freefall",
    ),
    (
        "Your screen and app text stay on this PC",
        "你的屏幕和应用文字留在这台电脑上",
    ),
    ("Listening", "正在聆听"),
    ("Listening\u{2026}", "正在聆听\u{2026}"),
    ("Transcribing\u{2026}", "正在识别\u{2026}"),
    ("Thinking", "正在思考"),
    ("Working", "正在工作"),
    ("Paused", "已暂停"),
    ("Waiting for you", "等你操作"),
    ("Error", "出错"),
    ("Done", "完成"),
    ("timed out", "超时"),
    ("timed out before the task ended", "任务结束前已超时"),
    (
        "It took too long, so Freefall stopped. Try a smaller step.",
        "用时太长，Freefall 已停止。请尝试更小的一步。",
    ),
    ("cannot reach the brain", "无法连接大脑"),
    (
        "Freefall can't reach its brain on this PC. Start it, then try again.",
        "Freefall 无法连接这台电脑上的大脑。请启动它，然后重试。",
    ),
    (
        "The Freefall brain isn't running on this PC. Start it (Freefall Brain in the Start menu), then retry.",
        "这台电脑上没有运行 Freefall 大脑。请启动它（开始菜单中的 Freefall Brain），然后重试。",
    ),
    ("task stopped", "任务已停止"),
    ("The brain stopped this task.", "大脑停止了这个任务。"),
    ("Clicked", "已点击"),
    ("Looked closer", "仔细看了看"),
    ("Pointed", "已指向"),
    ("Double-clicked", "已双击"),
    ("Scrolled", "已滚动"),
    ("Dragged", "已拖动"),
    ("Moved", "已移动"),
    ("Pressed", "已按键"),
    ("Focused", "已聚焦"),
    ("Dry-run", "演练"),
    ("Background", "后台"),
    ("Drive", "接管"),
    ("Guide", "指引"),
    (
        "Shows what it would do. Nothing is clicked.",
        "展示它会怎么做，不会点击任何东西。",
    ),
    (
        "Acts in your apps while you keep working. Your pointer stays put.",
        "在你继续工作的同时操作你的应用，鼠标指针保持不动。",
    ),
    (
        "Uses your real mouse and keyboard. Move to take over.",
        "使用你真实的鼠标和键盘。移动鼠标即可接手。",
    ),
    (
        "Explains, points and draws. You do the clicking; it never acts.",
        "讲解、指示并标注。由你来点击，它从不操作。",
    ),
    // onboarding
    ("Agent", "智能体"),
    ("What is sent", "发送内容"),
    ("Try it", "试一试"),
    ("Watch it search a practice app.", "看它在练习应用中搜索。"),
    ("You said: search the directory for Jev.", "你说：在通讯录中搜索 Jev。"),
    ("Clicking the search field", "正在点击搜索框"),
    ("Typing Jev", "正在输入 Jev"),
    ("Pressing Search", "正在按“搜索”"),
    ("Done. Your pointer never moved.", "完成。你的鼠标指针一直没动。"),
    ("scroll down", "向下滚动"),
    (
        "Find the most obvious button on screen and say what it does. Dry run: do not change anything.",
        "找到屏幕上最显眼的按钮，并说明它的作用。演练：不要改变任何东西。",
    ),
    ("Continue", "继续"),
    ("Planning on your screen", "正在你的屏幕上规划"),
    (
        "Ran instantly. Dry run, nothing moved.",
        "已立即运行。演练模式，没有任何移动。",
    ),
    ("Nothing was clicked.", "没有点击任何东西。"),
    ("Pick your agent", "选择你的智能体"),
    (
        "It plans every step. Paste a key for a model you use, or run one on this PC.",
        "它负责规划每一步。粘贴你所用模型的密钥，或在这台电脑上运行一个模型。",
    ),
    ("What is sent, and to whom", "发送什么，发给谁"),
    (
        "Nothing leaves your PC until you agree.",
        "在你同意之前，任何内容都不会离开你的电脑。",
    ),
    ("Try it safely", "安全地试一试"),
    (
        "Optional. A practice app, right here; nothing on your PC is touched.",
        "可选。这里有一个练习应用，不会动你电脑上的任何东西。",
    ),
    ("On", "开"),
    ("Off", "关"),
    ("Back", "返回"),
    ("Skip", "跳过"),
    ("Agree to what is sent first", "请先同意发送内容"),
    (
        "Ollama on this PC. No key, no cloud. Install Ollama and pull the model once; Freefall never downloads it for you.",
        "在这台电脑上使用 Ollama。无需密钥，不上云。请安装 Ollama 并拉取一次模型；Freefall 不会替你下载。",
    ),
    ("Model", "模型"),
    ("Just looking? Use the Demo model", "只是看看？使用演示模型"),
    ("Key saved, not verified", "密钥已保存，未验证"),
    ("Key saved in Credential Manager", "密钥已保存在凭据管理器中"),
    ("Replace", "替换"),
    ("Checking", "正在验证"),
    ("Check and save", "验证并保存"),
    ("Save without checking", "不验证直接保存"),
    (
        "Could not save to Credential Manager. Try again.",
        "无法保存到凭据管理器。请重试。",
    ),
    (
        "Dry-run and Guide send your whole screen. Background sends only the app you were in when you opened Freefall (Private mode). Freefall's own windows are never in the pictures.",
        "演练和指引模式会发送你的整个屏幕。后台模式只发送你打开 Freefall 时所在的应用（隐私模式）。Freefall 自己的窗口从不出现在截图中。",
    ),
    ("This PC only", "仅限这台电脑"),
    ("Your screen", "你的屏幕"),
    ("Show me", "演示给我看"),
    ("Run again", "再运行一次"),
    ("Or try a dry run on your own screen", "或在你自己的屏幕上试试演练"),
    ("Mode", "模式"),
    ("Background: acts for you", "后台：替你操作"),
    ("Guide: points, you click", "指引：它来指，你来点"),
    (
        "Press Esc twice to stop everything, any time.",
        "随时按两次 Esc 停止一切。",
    ),
    ("Press Esc twice to stop at any time.", "随时按两次 Esc 即可停止。"),
    (
        "It never sends, deletes, pays or types a password on its own: on Windows it declines those for now.",
        "它从不擅自发送、删除、付款或输入密码：在 Windows 上目前会拒绝这些操作。",
    ),
    ("Open Freefall at sign-in", "登录时打开 Freefall"),
    ("Show the companion", "显示伙伴"),
    (
        "The Drop beside your pointer, with what Freefall is doing.",
        "鼠标指针旁的小水滴，显示 Freefall 正在做什么。",
    ),
    (
        "opens Freefall from any app, even when its taskbar icon is hidden.",
        "可在任何应用中打开 Freefall，即使任务栏图标已隐藏。",
    ),
    ("Practice: Directory", "练习：通讯录"),
    ("Search people", "搜索联系人"),
    ("Search", "搜索"),
    ("No search yet", "尚未搜索"),
    ("\u{201C}Search the directory for Jev\u{201D}", "“在通讯录中搜索 Jev”"),
    // permissions and voice pages
    ("Permissions", "权限"),
    ("Voice", "语音"),
    ("Practice", "练习"),
    ("Act in your apps", "在应用中操作"),
    (
        "Press buttons and type for you. Stops the moment you touch the mouse. Windows needs no switch for this; apps run as administrator stay out of reach.",
        "替你点按钮和输入文字。你一碰鼠标就停下。Windows 不需要为此打开任何开关；以管理员身份运行的应用无法操作。",
    ),
    ("Screen capture", "屏幕捕获"),
    (
        "See your screen, so it knows where to click.",
        "看到你的屏幕，从而知道该点哪里。",
    ),
    ("Microphone", "麦克风"),
    (
        "Hear you, once voice comes to Windows. Desktop apps need \u{201C}Let desktop apps access your microphone\u{201D} on.",
        "在 Windows 版支持语音后听你说话。需要打开“允许桌面应用访问你的麦克风”。",
    ),
    ("Act", "操作"),
    ("See", "看"),
    ("Hear", "听"),
    ("Allowed", "已允许"),
    ("Next", "下一个"),
    ("Not yet", "尚未允许"),
    ("Open Settings", "打开设置"),
    ("All allowed", "全部已允许"),
    (
        "Freefall can see and act. Nothing more to do here.",
        "Freefall 已能看见并操作。这里无需再做什么。",
    ),
    ("Let Freefall see, hear and act", "让 Freefall 能看、能听、能操作"),
    (
        "Allowed ones fold away. Each button opens the right page in Windows Settings.",
        "已允许的项目会收起。每个按钮都会打开 Windows 设置中对应的页面。",
    ),
    (
        "Not now? Continue, and turn them on later in Windows Settings > Privacy & security.",
        "现在不想设置？继续即可，之后可在“Windows 设置 > 隐私和安全性”中打开。",
    ),
    ("Talk to it", "和它说话"),
    (
        "Voice isn't on Windows yet. Until it comes, you type what you want.",
        "Windows 版暂不支持语音。在此之前，请输入你想做的事。",
    ),
    ("Voice isn't on Windows yet", "Windows 版暂不支持语音"),
    (
        "On a Mac you hold a shortcut to talk and pick a speech model here. On Windows this comes later; nothing is recorded and no speech model is downloaded.",
        "在 Mac 上，你可以在这里设置按住快捷键说话并选择语音模型。Windows 版之后才会支持；现在不会录音，也不会下载任何语音模型。",
    ),
    ("Type instead:", "改为输入："),
    ("opens Freefall in any app.", "可在任何应用中打开 Freefall。"),
    (
        "Answers appear written on screen. Skip this step, or continue to the practice run.",
        "回答会以文字显示在屏幕上。你可以跳过这一步，或继续进入练习。",
    ),
    // popover
    ("Retry", "重试"),
    ("Other models", "其他模型"),
    ("Press", "按"),
    ("to ask from any app", "即可在任何应用中提问"),
    ("Esc twice stops", "按两次 Esc 停止"),
    ("OK", "好"),
    (
        "Drive mode isn't on Windows yet: it needs your consent screen first.",
        "Windows 版尚无接管模式：它需要先有你的授权界面。",
    ),
    ("What happened", "发生了什么"),
    ("Answer", "回答"),
    ("Dismiss", "关闭"),
    ("Copy", "复制"),
    ("Now", "当前"),
    ("Stop", "停止"),
    ("Recent", "最近"),
    ("See all", "查看全部"),
    (
        "Nothing yet. Ask for something above.",
        "还没有内容。在上方提出你的请求。",
    ),
    ("History", "历史记录"),
    ("Settings", "设置"),
    ("Quit", "退出"),
    ("Ask Freefall to do something", "让 Freefall 帮你做点什么"),
    // settings
    ("General", "通用"),
    ("Models", "模型"),
    ("Safety", "安全"),
    ("Shortcuts", "快捷键"),
    ("Privacy", "隐私"),
    ("About", "关于"),
    ("Appearance", "外观"),
    ("Theme mode", "主题模式"),
    (
        "Choose pure white, dark, or match Windows.",
        "可选择纯白模式、暗黑模式，或跟随 Windows 系统主题。",
    ),
    ("Light", "纯白模式"),
    ("Dark", "暗黑模式"),
    ("Follow system", "跟随系统"),
    ("Behaviour", "行为"),
    ("Follow my pointer when idle", "空闲时跟随鼠标指针"),
    ("Smooth pointer movement", "平滑移动鼠标指针"),
    (
        "Glides the real pointer smoothly between targets in Drive mode instead of jumping.",
        "在接管模式下，鼠标指针会平滑滑行到目标位置，而不是瞬间跳过去。",
    ),
    ("Startup", "启动"),
    ("Setup", "设置向导"),
    ("Onboarding", "新手引导"),
    (
        "Opens the first-run setup from the start. Your settings and consent stay.",
        "从头打开首次运行设置。你的设置和同意记录会保留。",
    ),
    ("Run onboarding again", "重新运行引导"),
    ("Language", "语言"),
    ("Interface language", "界面语言"),
    ("Brain", "大脑"),
    ("Start the brain automatically", "自动启动大脑"),
    (
        "When nothing answers at a local brain URL, Freefall starts one with your model and keys.",
        "当本地大脑地址没有响应时，Freefall 会用你的模型和密钥启动一个大脑。",
    ),
    ("Provider and model", "服务商和模型"),
    ("API keys", "API 密钥"),
    ("Key", "密钥"),
    ("Saved in Credential Manager", "已保存在凭据管理器中"),
    ("Paste the key", "粘贴密钥"),
    ("Save", "保存"),
    (
        "Keys stay in Windows Credential Manager. Freefall hands the selected model's key (and the OpenAI key, for voice and the safety check) only to the brain it starts on this PC, as that process's environment: never over the network, never to files or logs. Saving a key or changing the model restarts that brain.",
        "密钥保存在 Windows 凭据管理器中。Freefall 只会把所选模型的密钥（以及用于语音和安全检查的 OpenAI 密钥）作为进程环境变量，交给它在这台电脑上启动的大脑：从不经过网络，从不写入文件或日志。保存密钥或更换模型会重启该大脑。",
    ),
    ("Esc twice, always on", "按两次 Esc，始终有效"),
    ("Confirmations", "确认"),
    (
        "Freefall declines anything the brain asks to confirm (send, delete, pay, password) until confirmation pills come to Windows.",
        "在 Windows 版支持确认按钮之前，Freefall 会拒绝大脑请求确认的任何操作（发送、删除、付款、密码）。",
    ),
    ("Allow Drive mode", "允许接管模式"),
    ("Let my input interrupt a running task", "允许我的输入中断运行中的任务"),
    (
        "On: touching the mouse or keyboard stops Drive and Dry-run (Background never stops on input). Off: only Esc twice stops. Esc twice always stops everything.",
        "开启：移动鼠标或按键会立即停止接管与演练任务（后台模式不会因输入而停止）。关闭：仅按两次 Esc 会停止。无论开关状态，连按两次 Esc 始终会立即停止一切。",
    ),
    (
        "Not on Windows yet: Drive needs its consent screen and a test on a real desktop first.",
        "Windows 版暂不支持：接管模式需要先有授权界面，并在真实桌面上测试。",
    ),
    ("Keys", "按键"),
    ("Open Freefall", "打开 Freefall"),
    ("Stop everything", "停止一切"),
    (
        "Esc twice always stops everything and cannot be changed. Where an input method uses Ctrl+Space, Freefall takes Ctrl+Alt+Space instead.",
        "按两次 Esc 总能停止一切，且无法更改。如果输入法占用了 Ctrl+Space，Freefall 会改用 Ctrl+Alt+Space。",
    ),
    ("What leaves your PC", "什么会离开你的电脑"),
    ("Dry-run and Guide", "演练和指引"),
    (
        "Your screen and the text of the app you're in, each time you ask.",
        "每次提问时，你的屏幕和当前应用中的文字。",
    ),
    (
        "Only the app you were in when you opened Freefall (Private mode).",
        "只有你打开 Freefall 时所在的应用（隐私模式）。",
    ),
    ("Freefall's own windows", "Freefall 自己的窗口"),
    (
        "The popover and the companion are never in the pictures.",
        "弹出面板和伙伴从不出现在截图中。",
    ),
    ("On this PC", "在这台电脑上"),
    ("Settings and history.", "设置和历史记录。"),
    ("Open folder", "打开文件夹"),
    ("Clear history", "清除历史记录"),
    (
        "Freefall sees your screen and works in your apps when you ask. Open source, MIT licensed.",
        "在你需要时，Freefall 能看懂你的屏幕并在你的应用中工作。开源，MIT 许可。",
    ),
    // app notices, tray and windows
    (
        "Ctrl+Space switches your input method, so Freefall talks with Ctrl+Shift+Space on this PC.",
        "Ctrl+Space 用于切换输入法，因此在这台电脑上按 Ctrl+Shift+Space 与 Freefall 对话。",
    ),
    (
        "Another app holds Ctrl+Space, so Freefall talks with Ctrl+Shift+Space on this PC.",
        "另一个应用占用了 Ctrl+Space，因此在这台电脑上按 Ctrl+Shift+Space 与 Freefall 对话。",
    ),
    (
        "Live mode is unavailable while Voice stays on this PC is turned on.",
        "开启“语音留在这台电脑上”时，无法使用实时模式。",
    ),
    (
        "Want to share one app only? Private mode blacks out everything else.",
        "只想共享一个应用？私密模式会把其他内容全部遮黑。",
    ),
    (
        "When you have notes for an app, they stay on this PC with requests in that app only.",
        "当你为某个应用添加了笔记，这些笔记留在这台电脑上，只用于该应用中的请求。",
    ),
    (
        "Private mode: pick an app to share in Settings.",
        "私密模式：请在“设置”中选择要共享的应用。",
    ),
    (
        "Plans with your ChatGPT plan through the Codex CLI you signed in with. No API key; Freefall only runs the CLI and never reads your Codex sign-in.",
        "通过你已登录的 Codex CLI，使用你的 ChatGPT 套餐进行规划。无需 API 密钥；Freefall 只运行该 CLI，从不读取你的 Codex 登录信息。",
    ),
    (
        "The brain Freefall started is not running, so Freefall did not connect. Retry, or to use a brain you started yourself, turn off Start the brain automatically in Settings > Brain.",
        "Freefall 启动的大脑没有在运行，因此 Freefall 没有连接。请重试；如果要使用你自己启动的大脑，请在“设置 > 大脑”中关闭“自动启动大脑”。",
    ),
    (
        "Enter a ws:// address on this PC (127.0.0.1, localhost or [::1]) in Settings > Brain.",
        "请在“设置 > 大脑”中输入这台电脑上的 ws:// 地址（127.0.0.1、localhost 或 [::1]）。",
    ),
    (
        "Another program is answering on the brain's port and could not prove it is the brain Freefall started. Nothing was sent to it.",
        "另一个程序在大脑的端口上应答，但无法证明它是 Freefall 启动的大脑。没有向它发送任何内容。",
    ),
    (
        "The brain closed the connection before the session started.",
        "会话开始前，大脑关闭了连接。",
    ),
    (
        "No shortcut is free for Freefall; open it from its icon in the taskbar corner.",
        "没有可供 Freefall 使用的快捷键；请从任务栏角落的图标打开它。",
    ),
    ("History\u{2026}", "历史记录\u{2026}"),
    ("Settings\u{2026}", "设置\u{2026}"),
    ("Restart as administrator", "以管理员身份重启"),
    ("Running as administrator", "正在以管理员身份运行"),
    ("Administrator restart was canceled.", "已取消以管理员身份重启。"),
    (
        "Could not restart Freefall as administrator.",
        "无法以管理员身份重启 Freefall。",
    ),
    ("Quit Freefall", "退出 Freefall"),
    ("Freefall companion", "Freefall 伙伴"),
    (
        "Voice isn't on Windows yet. Type what you want, then press Enter.",
        "Windows 版暂不支持语音。请输入你想做的事，然后按 Enter。",
    ),
    (
        "Read what is sent and to whom, then press I understand.",
        "请阅读发送什么、发给谁，然后点“我知道了”。",
    ),
    ("Freefall History", "Freefall 历史记录"),
    ("Freefall Settings", "Freefall 设置"),
    ("Set up Freefall", "设置 Freefall"),
    (
        "Background mode acts in one app: click into it, then open Freefall again.",
        "后台模式只在一个应用中操作：请先点进该应用，再重新打开 Freefall。",
    ),
    ("Freefall could not start", "Freefall 无法启动"),
    ("that app has closed", "那个应用已关闭"),
    ("pid:N needs a number", "pid:N 需要一个进程号数字"),
    (
        "Private mode cannot share Windows Terminal: its tabs can hold other programs, so the agent could see or type into the wrong one. Start the shell in a console window of its own (for example conhost.exe powershell) and name the shell instead (--private powershell)",
        "隐私模式无法共享 Windows Terminal：它的标签页可能包含其他程序，智能体可能会看到或输入到错误的标签页。请在独立的控制台窗口中启动该终端（例如 conhost.exe powershell），并改选对应的终端程序（--private powershell）。",
    ),
    ("the app", "该应用"),
    ("no display", "没有显示器"),
    // 7-screen / 6-step onboarding & Mac 1:1 parity
    ("Welcome", "欢迎"),
    ("Say what you want done.", "说出你想做的事。"),
    (
        "Freefall sees your screen and does it.",
        "Freefall 能看懂你的屏幕并帮你完成。",
    ),
    ("Get started", "开始使用"),
    (
        "Six short steps. Change anything later in Settings.",
        "只需简短六步，之后随时可在“设置”中修改。",
    ),
    ("Pick your model", "选择你的模型"),
    (
        "It plans every step. Each option says who gets your data.",
        "它负责规划每一步。每个选项都会写明数据发给谁。",
    ),
    ("ChatGPT plan", "ChatGPT 订阅"),
    ("Use my ChatGPT plan", "使用我的 ChatGPT 订阅"),
    ("OpenAI key", "OpenAI 密钥"),
    ("Other providers", "其他服务商"),
    ("Fully local", "完全本地"),
    ("Selected", "已选择"),
    ("Ollama, on this PC", "Ollama（本机）"),
    ("Checking for the Codex CLI", "正在检测 Codex CLI"),
    (
        "Codex CLI not found. Install it, then run codex login in Terminal.",
        "未找到 Codex CLI。请先安装，然后在终端中运行 codex login。",
    ),
    (
        "Codex CLI found, signed in with ChatGPT.",
        "已找到 Codex CLI，已使用 ChatGPT 登录。",
    ),
    (
        "Codex is signed in with an API key, not a ChatGPT plan. Run codex login and pick ChatGPT.",
        "Codex 当前使用 API 密钥登录，而非 ChatGPT 订阅。请运行 codex login 并选择 ChatGPT。",
    ),
    (
        "Codex CLI found but not signed in. Run codex login in Terminal.",
        "已找到 Codex CLI，但尚未登录。请在终端中运行 codex login。",
    ),
    (
        "Codex CLI found; could not tell if it is signed in.",
        "已找到 Codex CLI，但无法确认登录状态。",
    ),
    (
        "Your ChatGPT subscription, through the Codex CLI. No API key.",
        "通过 Codex CLI 使用你的 ChatGPT 订阅，无需 API 密钥。",
    ),
    (
        "ChatGPT plan needs Codex CLI signed in with ChatGPT.",
        "ChatGPT 订阅需要 Codex CLI 使用 ChatGPT 登录。",
    ),
    (
        "Codex CLI is signed in with ChatGPT on this PC.",
        "这台电脑上的 Codex CLI 已使用 ChatGPT 登录。",
    ),
    (
        "Uses your own Codex CLI (codex login), no API key",
        "使用你本机的 Codex CLI（codex login），无需 API 密钥",
    ),
    (
        "Your own API key, kept in Windows Credential Manager.",
        "使用你自己的 API 密钥，保存在 Windows 凭据管理器中。",
    ),
    (
        "OpenRouter, Anthropic, Gemini or DeepSeek, with your key.",
        "使用你自己的密钥接入 OpenRouter、Anthropic、Gemini 或 DeepSeek。",
    ),
    (
        "OpenRouter, Anthropic, Gemini, DeepSeek or a custom private model.",
        "接入 OpenRouter、Anthropic、Gemini、DeepSeek 或自定义私有模型。",
    ),
    (
        "Ollama on this PC. No key, no cloud.",
        "在这台电脑上运行 Ollama。无需密钥，不上云。",
    ),
    (
        "Install Ollama and pull the model once. Freefall never downloads it for you.",
        "请安装 Ollama 并拉取一次模型。Freefall 不会替你下载。",
    ),
    ("Signed in", "已登录"),
    ("Not signed in", "未登录"),
    ("Check again", "重新检测"),
    ("Save key", "保存密钥"),
    ("Share", "共享范围"),
    ("Whole screen", "整个屏幕"),
    ("Private mode: one app", "隐私模式：仅一个应用"),
    ("App to share", "要共享的应用"),
    ("Pick an app", "选择应用"),
    ("One app", "单个应用"),
    ("Only One app", "仅单个应用"),
    (
        "Private mode: pick an app to share.",
        "隐私模式：请选择一个要共享的应用。",
    ),
    (
        "Want to share one app only? Private mode blacks out everything else. Turn it on here or later in Settings > Privacy.",
        "只想共享一个应用？隐私模式会把其他所有内容涂黑。可在此处开启，或稍后在“设置 > 隐私”中开启。",
    ),
    (
        "Freefall reads your screen, your voice and the text of the app you are using on this PC only, while it is running.",
        "Freefall 运行时，只在这台电脑上读取你的屏幕、语音和正在使用的应用中的文字。",
    ),
    (
        "Memory is on: your requests also carry a short list of your recent tasks and stated preferences, kept only on this PC in ~/.freefall.",
        "记忆已开启：你的请求还会附带近期任务与偏好的简短列表，仅保存在本机 ~/.freefall 中。",
    ),
    (
        "Memory is on: a short list of your recent tasks and stated preferences is kept only on this PC in ~/.freefall.",
        "记忆已开启：近期任务与偏好的简短列表仅保存在本机 ~/.freefall 中。",
    ),
    ("Accessibility", "辅助功能"),
    ("Screen Recording", "屏幕录制"),
    (
        "Press buttons and type for you. Stops the moment you touch the mouse.",
        "替你点击按钮和输入文字。你一碰鼠标就会立即停止。",
    ),
    (
        "Hear you while you hold the talk keys.",
        "在你按住说话快捷键时听你说话。",
    ),
    (
        "Each one opens the right page in Windows Settings.",
        "每一项都会打开 Windows 设置中对应的页面。",
    ),
    (
        "Not now? Continue, and turn them on later in Settings > Privacy.",
        "现在不想设置？继续即可，之后可在“设置 > 隐私”中开启。",
    ),
    (
        "Answers appear written on screen. Speaking them is up to you.",
        "回答会以文字显示在屏幕上。是否朗读出来由你决定。",
    ),
    ("Hold", "按住"),
    ("to talk, in any app.", "即可在任何应用中说话。"),
    ("Speech to text", "语音转文字"),
    ("Cloud", "云端"),
    (
        "Speech turns into text on this PC (local Whisper or on-device model). Live stays off.",
        "语音会在这台电脑上转为文字（本地 Whisper 或端侧模型）。实时模式保持关闭。",
    ),
    (
        "Your voice is sent with your request, to the companies on the previous screen.",
        "你的语音会随请求一起发送给上一页列出的服务商。",
    ),
    ("Also speak replies", "同时朗读回答"),
    (
        "Off by default. Answers are always written on screen; this reads them out loud too.",
        "默认关闭。回答始终会以文字显示在屏幕上；开启后也会朗读出来。",
    ),
    ("Play a test reply", "播放测试语音"),
    (
        "Spoken on this PC. Nothing leaves it.",
        "在本机朗读，没有任何数据离开电脑。",
    ),
    ("Each reply's text goes to OpenAI.", "每条回答的文字会发送给 OpenAI。"),
    (
        "Needs an OpenAI key. Until then it speaks on this PC.",
        "需要 OpenAI 密钥。在此之前将使用本机朗读。",
    ),
    ("Found one result", "找到 1 条结果"),
    (
        "Jev Lindqvist, Design. Opened in Directory.",
        "Jev Lindqvist，设计部。已在通讯录中打开。",
    ),
    ("Modes", "模式"),
    ("How it works with you", "与你协作的方式"),
    (
        "Background is the default. You can stop it any time.",
        "默认为后台模式，你可以随时停止它。",
    ),
    ("Default", "默认"),
    (
        "Explains, points and draws. You do the clicking.",
        "讲解、指示并标注，由你点击。",
    ),
    ("Never acts", "从不直接操作"),
    ("Private mode", "隐私模式"),
    (
        "Shares one app you pick. Everything else is blacked out.",
        "只共享你指定的一个应用，其余内容全部涂黑。",
    ),
    (
        "It asks first only before sends, deletes, purchases, payments and passwords.",
        "仅在发送、删除、购买、付款和输入密码前先征求你的同意。",
    ),
    (
        "Asking first is off. Turn it on in Settings > Safety.",
        "事前确认已关闭。可在“设置 > 安全”中开启。",
    ),
    ("First try", "初次体验"),
    (
        "A practice app, right here. Nothing on your PC is touched.",
        "这里有一个练习应用，不会动你电脑上的任何东西。",
    ),
    (
        "Starts Freefall automatically when you sign in to Windows.",
        "登录 Windows 时自动启动 Freefall。",
    ),
    ("Remember my recent tasks", "记住我最近的任务"),
    (
        "Kept on this PC. A short summary goes with each request.",
        "保存在本机，每次请求附带简短摘要。",
    ),
    (
        "You can change all of this in Settings.",
        "这些设置之后都可以在“设置”中更改。",
    ),
    // Popover, Confirmations, Live, Settings parity strings
    ("Live", "实时对话"),
    ("Listening and watching", "正在听你说话并观察屏幕"),
    ("Talk while it watches and acts", "边看边操作，同时与你语音对话"),
    ("Insert", "插入"),
    ("Inserting", "正在插入"),
    ("Inserted", "已插入"),
    ("Cancel", "取消"),
    ("Do it now", "立即执行"),
    ("Download\u{2026}", "下载\u{2026}"),
    ("Later", "稍后"),
    ("Check for Updates\u{2026}", "检查更新\u{2026}"),
    ("Check for updates once a day", "每天检查一次更新"),
    ("Check for updates now", "立即检查更新"),
    ("You're up to date.", "已是最新版本。"),
    ("Input mode", "运行模式"),
    ("Speed", "速度"),
    ("Careful", "谨慎"),
    ("Normal", "正常"),
    ("Fast", "快速"),
    ("Slow", "较慢"),
    ("Drawing on screen", "屏幕标注"),
    ("Let Freefall draw on my screen", "允许 Freefall 在屏幕上标注"),
    (
        "Boxes, arrows, numbered steps, notes and written answers. Esc clears them; click one to dismiss it.",
        "方框、箭头、步骤编号、提示卡和文字回答。按 Esc 清除全部；点击可关闭单条。",
    ),
    ("Let the model see its drawings", "允许模型看到自己的标注"),
    (
        "On: the drawings are in the screenshots, so the model can check where it drew. Private mode never includes them.",
        "开启后截图会包含标注，便于模型核对位置。隐私模式下绝不包含标注。",
    ),
    (
        "Paused while Let Freefall draw on my screen is off.",
        "关闭“允许在屏幕上标注”时已暂停。",
    ),
    ("Pointer speed", "伙伴移动速度"),
    (
        "Ask before sending, deleting, paying or entering a password",
        "发送、删除、付款或输入密码前先询问",
    ),
    (
        "Everything else runs without asking. Off: Freefall never asks.",
        "其他操作直接执行。关闭后 Freefall 不再询问。",
    ),
    (
        "Everything else runs without asking. Off: only payments, signatures and passwords still ask.",
        "其他操作直接执行。关闭后仅付款、签名与密码等高危操作仍会询问。",
    ),
    (
        "That shortcut is already used by another Freefall action.",
        "该快捷键已被 Freefall 的其他功能占用，请换一个组合键。",
    ),
    ("Countdown", "倒计时"),
    (
        "How long a confirmation waits. If you don't choose Now, Freefall does not do it.",
        "确认等待秒数。如果你未点击“立即执行”，Freefall 不会执行该操作。",
    ),
    (
        "Drive uses your real mouse and keyboard. Press Esc twice to stop.",
        "接管模式会使用你的真实鼠标和键盘。按两次 Esc 立即停止。",
    ),
    ("Pointer tolerance", "接手灵敏度"),
    ("Sensitive", "灵敏"),
    ("Standard", "标准"),
    ("Assistive", "宽松"),
    ("Push to talk (hold)", "按住说话"),
    ("Open the command box", "打开命令框"),
    ("Also stop with", "额外停止快捷键"),
    ("Confirm / cancel", "确认 / 取消"),
    ("Press keys\u{2026}", "请按下快捷键\u{2026}"),
    ("Clear", "清除"),
    ("Restore default", "恢复默认"),
    ("System default", "系统默认"),
    ("Format", "音频格式"),
    ("24 kHz mono, 40 ms chunks", "24 kHz 单声道，40 毫秒分片"),
    ("Voice stays on this PC", "语音留在本机"),
    ("Speech language", "语音识别语言"),
    ("Detect automatically", "自动检测"),
    ("Models on this PC", "本机语音模型"),
    ("Download", "下载"),
    ("Try again", "重试"),
    ("In use", "使用中"),
    ("Use", "使用"),
    ("Remove", "移除"),
    ("Spoken replies", "语音播报"),
    ("Speak replies", "朗读回答"),
    ("Voice engine", "语音引擎"),
    (
        "Needs OPENAI_API_KEY in Settings > Models > API keys (falls back to this PC's voice until saved).",
        "需要在“设置 > 模型 > API 密钥”中保存 OPENAI_API_KEY（未保存前自动回退到本机语音播报）。",
    ),
    ("OpenAI (cloud)", "OpenAI（云端）"),
    ("Voice choice", "声音"),
    ("Rate", "语速"),
    ("Test", "测试"),
    ("What the model sees", "模型可见内容"),
    ("Let the model see Freefall", "允许模型看到 Freefall 窗口"),
    (
        "Off: the companion, pills and popover are hidden from screen capture.",
        "关闭时，伙伴、提示胶囊和弹出面板都会从截图中隐藏。",
    ),
    ("Memory", "记忆"),
    ("Remember my recent tasks and preferences", "记住我最近的任务和偏好"),
    ("Nothing remembered yet.", "还没有记住任何内容。"),
    ("Clear memory", "清除记忆"),
    ("Preference", "偏好"),
    ("Task", "任务"),
    ("Notes for one app", "单应用笔记"),
    ("Choose a running app", "选择运行中的应用"),
    ("One line, up to 200 characters", "单行笔记，最多 200 字"),
    ("Add note", "添加笔记"),
    ("Search tasks", "搜索任务"),
    ("Send", "发送"),
    ("Think", "思考"),
    ("App", "应用"),
    ("Check", "核对"),
    ("Balanced", "均衡"),
    (
        "Careful waits for the screen to settle after every step.",
        "谨慎模式在每一步后等待屏幕稳定。",
    ),
    (
        "Asks GitHub for a newer release and only tells you; nothing downloads without your OK.",
        "向 GitHub 查询更新并仅做提示；未经你同意绝不下载。",
    ),
    (
        "The microphone opens while you hold the talk keys, and stays open while Live is on.",
        "按住说话键时开启麦克风，开启实时对话时持续打开。",
    ),
    (
        "Your speech is turned into text on this PC, never sent to a cloud service. Live mode stays off while this is on.",
        "你的语音在本机转为文字，不会发送到云端。开启此项时实时对话保持关闭。",
    ),
    (
        "The language you speak. Applies to the brain Freefall starts.",
        "你使用的口语语言，应用于 Freefall 启动的大脑。",
    ),
    ("Automatic", "自动"),
    ("On-device speech models", "本机语音模型"),
    ("Active", "使用中"),
    ("Checking\u{2026}", "检查中\u{2026}"),
    ("Unavailable", "不可用"),
    (
        "Speaks one sample line in the chosen voice. No microphone needed.",
        "用所选声音朗读一句示例，无需麦克风。",
    ),
    ("Check sign-in", "检查登录状态"),
    (
        "How long a confirmation waits. If you don't choose Do it now, Freefall does not do it.",
        "确认等待秒数。如果你未选择“立即执行”，Freefall 不会执行该操作。",
    ),
    ("Press shortcut\u{2026}", "请按下快捷键\u{2026}"),
    ("Not set", "未设置"),
    ("Restore Ctrl+Space", "恢复 Ctrl+Space"),
    (
        "Esc twice always stops everything and cannot be changed. Click a shortcut button, then press your new modifier + key combination.",
        "连按两次 Esc 始终立即停止且不可更改。点击快捷键按钮后按下新的组合键。",
    ),
    (
        "Only that app's windows are sent; everything else is blacked out, and Freefall reads and acts in that app only.",
        "只发送该应用的窗口，其余区域全部遮黑；Freefall 仅在该应用内读取和操作。",
    ),
    (
        "Kept only on this PC in ~/.freefall/memory.json. A short summary goes to the model you picked with each request.",
        "仅保存在本机 ~/.freefall/memory.json 中，每次请求附带简短摘要发给你选择的模型。",
    ),
    ("Per-app instructions", "单应用说明"),
    (
        "Instructions the model follows in one app only. Sent only while that app is the target or in front.",
        "模型仅在特定应用中遵循的说明，只有在该应用为目标或位于前台时才会发送。",
    ),
    ("Note", "笔记"),
    (
        "Manage microphone access in Windows Privacy Settings.",
        "在 Windows 隐私设置中管理麦克风权限。",
    ),
    ("Updates", "更新"),
    ("Check for Updates", "检查更新"),
    ("Check now", "立即检查"),
    ("Clear drawings", "清除屏幕标注"),
    ("Setup guide\u{2026}", "设置引导\u{2026}"),
    (
        "Install the local-stt extra (onnx-asr) in the brain runtime",
        "请在 Brain 环境中安装 local-stt（onnx-asr）扩展",
    ),
    (
        "On-device speech needs Python 3.12 or 3.13",
        "本机语音识别需要 Python 3.12 或 3.13",
    ),
    ("Search history", "搜索历史记录"),
    ("No matching tasks", "没有匹配的任务"),
    ("to talk from any app", "在任意应用中说话"),
    ("Instant: \u{201C}scroll down\u{201D}", "快捷指令：“向下滚动”"),
    (
        "Turn on Drive mode in Settings > Safety first.",
        "请先在“设置 > 安全”中开启接管模式。",
    ),
    (
        "The Demo model always runs as a dry run (or Guide): it plans and clicks nothing.",
        "演示模型始终以试运行（或引导模式）运行：只规划，不执行任何点击。",
    ),
    ("Copied area", "复制了区域"),
    ("Highlighted", "高亮了区域"),
    ("Circled", "圈出了区域"),
    ("Added note", "添加了标注"),
    ("Drew on screen", "在屏幕上绘制"),
    ("Erased drawing", "擦除了标注"),
    ("Cleared drawings", "清除了全部标注"),
    ("Showed answer", "显示了回答"),
    ("Hearing you", "正在听你说话"),
    ("Speaking", "正在播报"),
    ("Starting Live\u{2026}", "正在开启实时对话\u{2026}"),
    ("Inserting\u{2026}", "正在插入\u{2026}"),
    ("Cancelled", "已取消"),
    ("Timed out", "已超时"),
    ("Checking for updates\u{2026}", "正在检查更新\u{2026}"),
    ("Could not check for updates right now.", "暂时无法检查更新。"),
    ("Freefall brain runtime not found.", "未找到 Freefall 大脑运行环境。"),
    (
        "Hi, this is Freefall. Answers appear on screen, and I can read them out loud too.",
        "你好，我是 Freefall。回答会显示在屏幕上，我也可以把它们读出来。",
    ),
    ("Found one result: Jev Lindqvist.", "找到 1 条结果：Jev Lindqvist。"),
    // Voice languages, local speech model notes, pointer tolerance & runtime notices
    ("Spanish", "西班牙语"),
    ("French", "法语"),
    ("German", "德语"),
    ("Portuguese (Brazil)", "葡萄牙语（巴西）"),
    ("Arabic", "阿拉伯语"),
    ("Hindi", "印地语"),
    ("Japanese", "日语"),
    ("Korean", "韩语"),
    ("Russian", "俄语"),
    ("Italian", "意大利语"),
    (
        "Fast, accurate, 25 European languages.",
        "快速准确，支持 25 种欧洲语言。",
    ),
    (
        "Lightweight multilingual model (English, German, French, Spanish).",
        "轻量多语种模型（英、德、法、西语）。",
    ),
    (
        "Smallest download, 99 languages including Chinese.",
        "体积最小，支持含中文在内的 99 种语言。",
    ),
    (
        "Balanced Chinese and multilingual accuracy on CPU.",
        "CPU 即可运行，中文与多语种识别准确率均衡。",
    ),
    (
        "Best accuracy across 99 languages including Chinese.",
        "准确率最高，支持含中文在内的 99 种语言。",
    ),
    (
        "Strong Chinese and dialects (needs optional PyTorch and qwen-asr runtime).",
        "中文及方言识别表现优异（需额外配置 PyTorch 与 qwen-asr 运行环境）。",
    ),
    (
        "Highest Chinese and multilingual accuracy (needs optional PyTorch and qwen-asr runtime).",
        "中文及多语种识别准确率最高（需额外配置 PyTorch 与 qwen-asr 运行环境）。",
    ),
    ("Windows Speech (zh-CN)", "Windows 系统离线识别（中文）"),
    ("Built-in", "系统内置"),
    (
        "Windows offline recognition, zero download, Chinese.",
        "Windows 自带离线识别，免下载、零显存占用，支持中文。",
    ),
    (
        "Downloads try Hugging Face first and fall back to a China mirror automatically, with SHA-256 verification.",
        "下载时优先走 Hugging Face 官方源，失败自动切换国内镜像源兜底，并严格校验 SHA-256。",
    ),
    (
        "Downloads support resume, try Hugging Face first and fall back to a China mirror automatically, with SHA-256 verification.",
        "支持断点续传；下载时优先走 Hugging Face 官方源，失败自动切换国内镜像源兜底，并严格校验 SHA-256。",
    ),
    ("Resume", "继续下载"),
    (
        "The download stopped. Partial progress was saved; click Resume to continue.",
        "下载已中断，已保存进度；点击“继续下载”可断点续传。",
    ),
    (
        "Cannot save the speech model: not enough disk space. Free up space and try again. Partial progress was saved and will resume next time.",
        "无法保存语音模型：磁盘空间不足。请清理空间后重试，已保存的进度下次可继续下载。",
    ),
    (
        "Cannot save the speech model: not enough disk space. Free up space and try again.",
        "无法保存语音模型：磁盘空间不足，请清理空间后重试。",
    ),
    ("Qwen3-ASR runtime", "Qwen3-ASR 运行环境"),
    ("Auto setup", "一键配置"),
    ("Setting up\u{2026}", "配置中\u{2026}"),
    (
        "Installing PyTorch and qwen-asr in a PowerShell window (official first, China mirror fallback).",
        "正在 PowerShell 窗口中自动安装 PyTorch 与 qwen-asr（官方源优先，国内镜像兜底）。",
    ),
    (
        "Auto-provisioning Python 3.13, PyTorch and qwen-asr in a PowerShell window (official first, China mirror fallback).",
        "正在 PowerShell 窗口中自动补全 Python 3.13、PyTorch 与 qwen-asr（官方源优先，国内镜像兜底）。",
    ),
    (
        "Auto-provisioning Python 3.13, PyTorch and qwen-asr in a PowerShell window (China mirrors first, official fallback).",
        "正在 PowerShell 窗口中自动配置 Python 3.13、PyTorch 与 qwen-asr（国内镜像优先，官方源兜底）。",
    ),
    (
        "Isolated environment in ~/.freefall/qwen-asr-venv (PyTorch + qwen-asr).",
        "独立隔离环境已就绪：~/.freefall/qwen-asr-venv（PyTorch + qwen-asr）。",
    ),
    (
        "Isolated environment in ~/.freefall/qwen-asr-venv (Python 3.13 + PyTorch + qwen-asr).",
        "独立隔离环境已就绪：~/.freefall/qwen-asr-venv（Python 3.13 + PyTorch + qwen-asr）。",
    ),
    (
        "Auto-detects NVIDIA GPU or CPU (official PyPI first, China mirror fallback).",
        "自动识别 NVIDIA 显卡或 CPU 并创建独立环境（官方源优先，国内镜像兜底）。",
    ),
    (
        "Auto-installs Python 3.13 and detects NVIDIA GPU or CPU (official first, China mirror fallback).",
        "缺少时自动补全 Python 3.13，自动识别 NVIDIA 显卡或 CPU 创建独立环境（官方源优先，国内镜像兜底）。",
    ),
    (
        "Reuses local Python 3.13 or auto-installs via China mirrors first (official fallback), detecting GPU or CPU.",
        "自动复用本地 Python 3.13 或安装包，国内镜像优先下载（官方源兜底），自动识别显卡或 CPU。",
    ),
    (
        "Optional isolated runtime for Qwen3-ASR models (PyTorch + qwen-asr).",
        "Qwen3-ASR 可选独立运行环境（PyTorch + qwen-asr）。",
    ),
    (
        "Qwen3-ASR runtime setup did not finish.",
        "Qwen3-ASR 运行环境配置未完成，请重试。",
    ),
    (
        "Could not prepare the Qwen3-ASR setup script.",
        "无法准备 Qwen3-ASR 自动配置脚本。",
    ),
    (
        "Could not launch PowerShell for Qwen3-ASR setup.",
        "无法启动 PowerShell 执行 Qwen3-ASR 自动配置。",
    ),
    ("Download failed", "下载失败"),
    ("Not available on this PC", "此电脑暂不支持"),
    ("Could not check speech models", "无法检查语音模型"),
    ("The download stopped. Try again.", "下载已中断，请重试。"),
    ("Small mouse nudges stop Drive at once.", "轻微移动鼠标即立刻停止接管。"),
    (
        "Ignores accidental bump; deliberate movement stops Drive.",
        "忽略轻微误触；明显移动鼠标时停止接管。",
    ),
    (
        "Allows wider pointer drift before taking over.",
        "允许更大幅度的指针漂移后再接管。",
    ),
    ("Insert did not run", "未能插入内容"),
    (
        "Private mode inserts only into the shared app; switch to it first",
        "隐私模式仅可插入到已共享的应用，请先切换到该应用",
    ),
    (
        "Include Ctrl, Alt, Shift or Win in a shortcut.",
        "快捷键需包含 Ctrl、Alt、Shift 或 Win 修饰键。",
    ),
    ("No speech heard", "未检测到语音"),
    ("Still transcribing, try again", "仍在转写中，请稍后再试"),
    ("No audio: hold the talk keys", "未录到声音：请按住说话快捷键"),
    ("Could not update app notes.", "无法更新单应用说明。"),
    ("Could not read notes response.", "无法读取笔记响应。"),
    // Independent Cloud Speech API & Live voice (Settings > Voice)
    ("Live voice", "实时语音模型"),
    ("Gemini Live", "Gemini 实时"),
    ("OpenAI Realtime", "OpenAI 实时"),
    ("Qwen Omni", "通义千问 Omni"),
    ("Doubao Seed", "豆包 Seed"),
    ("Custom (OpenAI Realtime)", "自定义（OpenAI 实时协议）"),
    ("Live API URL", "实时接口地址"),
    ("Live model", "实时模型名称"),
    ("Live API key", "实时 API Key"),
    (
        "Supports https://, wss://, or ws:// (e.g. vLLM-Omni /v1/realtime).",
        "支持 https://、wss:// 或 ws://（如 vLLM-Omni 的 /v1/realtime）。",
    ),
    (
        "Allow http:// or ws:// for private or LAN Live servers. Leave off to require https:// or wss://.",
        "允许私有或局域网实时服务使用 http:// 或 ws://；关闭时仅允许 https:// 或 wss://。",
    ),
    (
        "Model name served by your Realtime endpoint (e.g. openbmb/MiniCPM-o-4_5).",
        "实时服务端点提供的模型名称（例如 openbmb/MiniCPM-o-4_5）。",
    ),
    (
        "Optional. Leave blank for unauthenticated local servers or to reuse CUSTOM_OPENAPI_KEY.",
        "可选。本地免鉴权服务或复用 CUSTOM_OPENAPI_KEY 时留空即可。",
    ),
    (
        "Enter an http://, https://, ws:// or wss:// URL without a username, password or fragment (optional ?duplex=1 or ?model=...).",
        "请输入 http://、https://、ws:// 或 wss:// 地址，且不要包含用户名、密码或 # 片段（支持可选 ?duplex=1 或 ?model=...）。",
    ),
    (
        "Use https:// or wss:// for a remote Live server, or turn on Allow HTTP for private networks.",
        "远程实时服务请使用 https:// 或 wss://，或为私有内网开启“允许 HTTP（不加密）”。",
    ),
    (
        "Custom Live needs a Live API URL and model name in Settings > Voice.",
        "自定义实时模式需要先在“设置 > 语音”中填写实时接口地址和模型名称。",
    ),
    (
        "Model used when Live mode is on (paused while Voice stays on this PC is on).",
        "开启实时模式时使用的语音模型（开启“语音留在本机”时暂停生效）。",
    ),
    (
        "Full-duplex Live mode via your own OpenAI Realtime server (separate from Cloud STT below).",
        "全双工实时对话模式，接入自建或兼容 OpenAI Realtime 服务（与下方云端语音转文字独立）。",
    ),
    (
        "Full-duplex Live mode. Uses the official endpoint and key from Settings > Models > API keys (separate from Cloud STT below).",
        "全双工实时对话模式，使用官方接口与“设置 > 模型 > API 密钥”中的密钥（不读取下方云端语音转文字配置）。",
    ),
    (
        "Using your on-device speech model for hands-free Live voice (audio stays on this PC).",
        "已由本机语音模型驱动连续实时对话（音频全程留在本机）。",
    ),
    ("On-device live", "本机实时语音"),
    (
        "Stop Live or voice capture before running a microphone test.",
        "请先停止实时对话或语音收音，再运行麦克风试音。",
    ),
    (
        "Turn on Voice stays on this PC or click Use on a local model below to activate local Live voice.",
        "请在上方开启“语音留在本机”，或在下方点击启用任意本机模型以生效。",
    ),
    (
        "Paused while Voice stays on this PC is on. Turn on Allow local Live voice below for hands-free local voice.",
        "已开启“语音留在本机”，云端实时模型当前暂停；如需免按键连续说话，请在下方开启“允许本机实时语音”。",
    ),
    ("Cloud speech API", "云端语音 API"),
    (
        "Cloud speech-to-text (non-Live)",
        "云端语音转文字（仅非实时 / 按住说话）",
    ),
    ("Status", "当前状态"),
    (
        "Used only for push-to-talk / non-Live voice commands and mic test. Does not affect Live voice above.",
        "仅用于按住说话等非实时语音指令与麦克风试音，不影响上方实时语音模型。",
    ),
    (
        "Optional if CUSTOM_OPENAPI_KEY is saved in API keys; otherwise paste a key here.",
        "已在“API 密钥”保存 CUSTOM_OPENAPI_KEY 时可留空复用，否则在此粘贴密钥。",
    ),
    ("Provider", "服务商"),
    ("OpenAI-compatible", "OpenAI 兼容"),
    ("Reset", "恢复默认"),
    ("API URL", "接口地址"),
    ("API key", "独立 API Key"),
    (
        "Paused while Voice stays on this PC is on.",
        "已开启“语音留在本机”，云端语音 API 当前暂停生效。",
    ),
    (
        "Optional. Configure a separate speech-to-text endpoint, model and key without changing your main model.",
        "可选。独立配置语音转文字接口地址、模型和密钥，不影响主模型设置。",
    ),
    (
        "DeepSeek ASR uses a single built-in model.",
        "DeepSeek 语音识别固定使用内置模型。",
    ),
    (
        "Supports qwen3-asr-flash, qwen-audio-3.1-realtime-flash, etc. Leave blank for default.",
        "支持 qwen3-asr-flash、qwen-audio-3.1-realtime-flash 等，留空使用默认模型。",
    ),
    ("Supports https:// or wss://", "支持 https:// 或 wss://"),
    (
        "Supports Doubao Seed multimodal models or Ark endpoint IDs.",
        "支持豆包 Seed 多模态模型或方舟推理接入点 ID（ep-...）。",
    ),
    (
        "Supports Whisper models on Groq (e.g. whisper-large-v3-turbo).",
        "支持 Groq 托管的 Whisper 模型（如 whisper-large-v3-turbo）。",
    ),
    (
        "Allow http:// or ws:// for private or LAN speech servers. Leave off to require https:// or wss://.",
        "允许私有或局域网语音服务使用 http:// 或 ws://；关闭时仅允许 https:// 或 wss://。",
    ),
    (
        "Kept in Windows Credential Manager (usually required for custom cloud APIs).",
        "保存在 Windows 凭据管理器中（自定义云端语音接口通常需要填写）。",
    ),
    (
        "Optional if DASHSCOPE_API_KEY is saved; otherwise paste your DashScope key.",
        "已配置 DASHSCOPE_API_KEY 时可留空，否则在此粘贴百炼密钥。",
    ),
    (
        "Optional if ARK_API_KEY is saved; otherwise paste your Volcengine Ark key.",
        "已配置 ARK_API_KEY 时可留空，否则在此粘贴火山方舟密钥。",
    ),
    (
        "Optional if GROQ_API_KEY is saved; otherwise paste your Groq key.",
        "已配置 GROQ_API_KEY 时可留空，否则在此粘贴 Groq 密钥。",
    ),
    (
        "Optional. Kept in Windows Credential Manager; leave blank to reuse your main key.",
        "可选，保存在 Windows 凭据管理器中；留空时复用主模型密钥。",
    ),
    (
        "URL is too long (maximum 512 characters).",
        "接口地址过长（最多 512 个字符）。",
    ),
    (
        "Enter an http://, https://, ws:// or wss:// URL without a username, password, query or fragment.",
        "请输入 http://、https://、ws:// 或 wss:// 地址，且不能包含用户名、密码、查询参数或锚点。",
    ),
    (
        "Use https:// or wss:// for a remote speech API, or turn on Allow HTTP for private networks.",
        "远程语音接口请使用 https:// 或 wss://，或为内网/私有服务开启“允许 HTTP”。",
    ),
    (
        "Enter an https:// URL (or http:// on this PC only), without a username, password, query or fragment.",
        "请输入 https:// 地址（仅本机允许 http://），且不能包含用户名、密码、查询参数或锚点。",
    ),
    (
        "Use https:// for a remote speech API (http:// is allowed only on this PC).",
        "远程语音 API 必须使用 https://（仅本机允许 http://）。",
    ),
    (
        "Local speech URL must be 127.0.0.1.",
        "本机语音服务地址必须为 127.0.0.1。",
    ),
    ("Speech setting invalid. See Settings.", "语音配置无效，请检查设置。"),
    ("Speech service timed out. Try again.", "语音服务超时，请重试。"),
    ("Cannot reach the speech service.", "无法连接语音服务，请检查接口地址。"),
    (
        "Speech service connection failed.",
        "语音服务连接失败，请检查网络或接口地址。",
    ),
    ("Transcription failed. Try typing.", "语音转写失败，请尝试打字输入。"),
    (
        "On-device speech failed. Try typing.",
        "本机语音转写失败，请尝试打字输入。",
    ),
    // Custom private model (Onboarding + Settings > Models)
    ("Custom", "自定义模型"),
    ("Custom private model", "自定义私有模型"),
    ("Model alias", "模型别名"),
    ("Model name", "模型名称"),
    ("Password / API key", "密钥 / 密码"),
    ("Allow HTTP (unencrypted)", "允许 HTTP（未加密）"),
    ("Not configured", "未配置"),
    ("Display name (optional)", "显示别名（可选）"),
    ("Model ID (required)", "模型 ID（必填）"),
    ("My private model", "我的私有模型"),
    ("Paste API key or password", "粘贴密钥或密码"),
    ("Paste API key or password (optional)", "粘贴密钥或密码（可选）"),
    (
        "Your private or self-hosted OpenAI-compatible server",
        "你自建或私有的 OpenAI 兼容模型服务",
    ),
    (
        "Enter an http:// or https:// URL without a username, password, query or fragment.",
        "请输入 http:// 或 https:// 地址，且不能包含用户名、密码、查询参数或锚点。",
    ),
    (
        "Use https:// for a remote API, or turn on Allow HTTP for private networks.",
        "远程接口请使用 https://，或为内网/私有服务开启“允许 HTTP”。",
    ),
    (
        "OpenAI-compatible base URL (/v1 is added automatically when omitted).",
        "OpenAI 兼容接口地址（未填写路径时自动补全 /v1）。",
    ),
    (
        "Display name shown in Freefall (optional).",
        "在 Freefall 中显示的自定义名称（可选）。",
    ),
    (
        "Exact model ID sent to the API.",
        "请求接口时发送的实际模型名称（model ID）。",
    ),
    (
        "For private or LAN servers without HTTPS.",
        "适用于无 HTTPS 证书的内网或私有服务器。",
    ),
    (
        "Allow http:// for private or LAN servers. Leave off to require https://.",
        "允许私有或局域网服务使用 http://；关闭时仅允许 https://。",
    ),
    (
        "Optional for keyless servers. Saved in Windows Credential Manager.",
        "无鉴权服务可留空；填写后保存在 Windows 凭据管理器中。",
    ),
    (
        "Optional for keyless servers. Kept as CUSTOM_OPENAPI_KEY in Windows Credential Manager.",
        "无鉴权服务可留空；填写后以 CUSTOM_OPENAPI_KEY 保存在 Windows 凭据管理器中。",
    ),
    (
        "Custom model needs an API URL and model name before it can work.",
        "自定义私有模型需要先填写接口地址和模型名称才能工作。",
    ),
    (
        "Your custom private model is configured.",
        "你的自定义私有模型已配置完成。",
    ),
    (
        "Configure it in Settings > Models, or pick another model.",
        "请在“设置 > 模型”中完成配置，或选择其他模型。",
    ),
    (
        "Set an API URL to see where data goes",
        "请先填写接口地址，以查看数据去向",
    ),
    // On-device speech model local import & SHA-256 verification
    ("Import", "导入"),
    ("Choose speech model folder", "选择本机语音模型文件夹"),
    ("Import stopped. Try again.", "导入已中断，请重试。"),
    ("Could not remove the speech model.", "无法移除该语音模型。"),
    ("The selected path does not exist.", "所选路径不存在。"),
    (
        "Select a folder containing the model files or a .zip archive.",
        "请选择包含模型文件的文件夹或 .zip 压缩包。",
    ),
    (
        "On-device speech needs the local-stt runtime (onnx-asr, onnxruntime). In a source install, run: uv sync --extra local-stt",
        "本机语音识别需要 local-stt 运行时（onnx-asr、onnxruntime）。源码环境请运行 uv sync 并加上 --extra local-stt 参数。",
    ),
    // Local tools (File search + WinRT OCR), Reasoning effort, AEC, Mic test & Custom vocabulary
    ("Local tools", "本地工具"),
    ("File search tool", "文件搜索工具"),
    (
        "Used for fast local file search commands without calling the model.",
        "用于免调用大模型的本地极速文件搜索指令。",
    ),
    ("Auto", "自动选择"),
    ("Everything", "Everything（极速索引）"),
    ("Explorer", "文件资源管理器"),
    ("Screen text assist (OCR)", "屏幕文字辅助识别（OCR）"),
    (
        "Uses Windows built-in offline OCR when an app has few accessibility labels.",
        "当应用缺少无障碍控件标签时，自动启用 Windows 内置离线 OCR 辅助定位。",
    ),
    ("Filter speaker echo (AEC)", "过滤电脑播放声音（回声消除）"),
    (
        "Cancels PC audio during voice capture and lets you interrupt spoken replies by speaking.",
        "收音时自动消除扬声器回声，并支持开口说话直接打断语音播报。",
    ),
    ("Microphone test", "麦克风试音"),
    ("Test mic", "试音"),
    ("Stop test", "停止试音"),
    ("Use in vocab", "填入纠偏"),
    (
        "Records up to 6 seconds and shows what was heard. Never clicks or types.",
        "录制最多 6 秒并展示识别结果与耗时，绝不执行任何点击或输入。",
    ),
    (
        "Listening\u{2026} speak a short phrase, or click Stop test.",
        "正在录音\u{2026}请说一句短语，或点击“停止试音”。",
    ),
    ("Transcribing microphone test\u{2026}", "正在识别试音内容\u{2026}"),
    ("Microphone test failed.", "麦克风试音失败。"),
    ("Ignored background speech noise", "已过滤背景人声或静音误识别"),
    (
        "This input is a loopback device (Stereo Mix); choose a physical microphone to avoid echo.",
        "当前输入设备为内录/立体声混音，请改选物理麦克风以避免回声循环。",
    ),
    ("Custom vocabulary", "自定义词汇与口音纠偏"),
    ("Accent rule", "纠偏规则"),
    (
        "Fixes recurring speech mishearings (saved in custom_vocab.json).",
        "自动将高频误识别口音纠正为目标词（保存在 custom_vocab.json）。",
    ),
    ("Heard as", "误识别词"),
    ("Target text", "目标词"),
    ("Add", "添加"),
    ("Enter a spoken phrase.", "请输入误识别的口音词。"),
    ("Enter the target text.", "请输入纠正后的目标词。"),
    ("No custom vocabulary rules yet", "尚未添加自定义词汇规则"),
    (
        "Built-in accent rules are active automatically. Add your own above.",
        "内置常用中文口音纠偏已自动生效，你可在上方添加专属规则。",
    ),
    ("Reasoning", "模型思考与推理"),
    ("Reasoning effort", "思考强度"),
    (
        "Lower effort answers faster; Off skips extra thinking when supported.",
        "思考强度越低响应越快；“关闭（极速）”在模型支持时跳过冗长推理。",
    ),
    ("Off (Fast)", "关闭（极速）"),
    ("Low", "低"),
    ("Medium", "中"),
    ("High", "高"),
    ("Adaptive reasoning", "智能动态思考"),
    (
        "Runs fast on routine steps and thinks harder only on risky or confirmed turns.",
        "常规步骤默认极速执行，仅在涉及高风险或需确认的轮次自动提升思考深度。",
    ),
    ("Allow local Live voice", "允许本机实时语音"),
    (
        "Keep listening hands-free across turns using your on-device speech model (auto-stops after 800 ms pause and resumes after each reply). Audio stays on this PC.",
        "开启后可基于本机语音模型持续免提对话（停顿 800 ms 自动切句，任务完成后自动续听），音频全程留在本机。",
    ),
    (
        "Your speech is turned into text on this PC, never sent to a cloud service. Local Live voice is enabled.",
        "你的语音在本机转为文字，不会发送到云端。已允许本机实时语音。",
    ),
    ("Action visual feedback", "操作视觉微动画反馈"),
    (
        "Shows a subtle click ripple and drag trail on screen (always excluded from screenshots).",
        "执行点击和拖拽时在屏幕显示轻量涟漪与轨迹反馈（始终不进入截屏）。",
    ),
    ("Capture display", "采图显示器"),
    (
        "Which monitor full-screen mode captures. Private mode always follows the bound app.",
        "全屏模式下默认采集的显示器；隐私模式始终跟随已绑定的目标应用窗口。",
    ),
    ("Follow cursor", "跟随鼠标所在屏"),
    ("Primary display", "主显示器"),
    ("Local shortcut actions (@ff)", "本地白名单快捷动作（@ff）"),
    (
        "Allowlisted local commands invoked via @ff <id> or exact voice triggers (0 configured).",
        "可通过 @ff <id> 或精确语音口令秒级触发的本地白名单动作（当前 0 项）。",
    ),
    ("Add starters", "添加示例"),
    ("Open file", "打开配置"),
    ("Auto-heal local brain", "本地大脑断线自愈"),
    (
        "Automatically restarts the local brain with bounded backoff after crashes or Windows sleep resume.",
        "本地大脑异常退出或系统休眠唤醒后，自动按退避策略重启并恢复连接。",
    ),
    ("Share system audio in Live", "实时模式共享电脑声音"),
    (
        "Paused while Voice stays on this PC is on (only applies to cloud Live sessions).",
        "开启“语音留在本机”时已暂停（仅对云端实时对话生效）。",
    ),
    (
        "Opt-in: mixes desktop playback audio into Live sessions so the model can hear meetings or videos.",
        "可选隐私开关：将系统播放音频混入实时语音流，便于模型同步听懂会议或视频内容（默认关闭）。",
    ),
    ("Offline wake phrase gate", "离线唤醒词门控"),
    (
        "Turn on Voice stays on this PC and Allow local Live voice above to activate the wake phrase gate.",
        "请先开启上方的“语音留在本机”与“允许本机实时对话”，离线唤醒词门控才会生效。",
    ),
    (
        "Offline wake phrase gate is on. Say \u{201C}Hey Freefall\u{201D} or \u{201C}你好 Freefall\u{201D} first, or turn it off in Settings > Voice.",
        "离线唤醒词门控已开启：请先说“你好 Freefall”或“Hey Freefall”再下达指令，或在“设置 > 语音”中关闭。",
    ),
    (
        "In local Live standby, ignore ambient speech until you say \u{201C}Hey Freefall\u{201D} or \u{201C}你好 Freefall\u{201D} (say \u{201C}Stop Freefall\u{201D} to stop). Zero cloud audio.",
        "本机实时待机时过滤环境闲聊，说到“你好 Freefall”或“Hey Freefall”再唤醒执行（说“停止 Freefall”立即停止），待机零云端流量。",
    ),
    ("Diagnostics", "系统诊断"),
    ("System health check", "一键健康体检"),
    (
        "Checks capture, displays, privilege/UIPI, audio, GPU/Qwen-ASR, and brain locally without taking a screenshot.",
        "零截屏、零外发，一键检测采图、多屏、提权/UIPI、音频、GPU/Qwen-ASR 与本地大脑健康状态。",
    ),
    ("Run doctor", "立即体检"),
    ("Diagnostic bundle", "脱敏诊断包"),
    (
        "Exports a redacted JSON report (strips API keys, typed text, and user paths).",
        "导出脱敏 JSON 诊断报告（自动剔除 API Key、输入明文与本机用户名路径）。",
    ),
    ("Export report", "导出报告"),
    (
        "Check Windows Privacy > Screen capture permissions or run in an interactive desktop session.",
        "请检查 Windows 隐私 > 屏幕录制权限，或确保在交互式桌面会话中运行。",
    ),
    ("No active displays detected.", "未检测到活动显示器。"),
    (
        "Ensure an active desktop monitor is attached.",
        "请确保已连接可用的桌面显示器。",
    ),
    (
        "Running as Administrator (can interact with elevated windows).",
        "当前以管理员权限运行（可操作管理员提权窗口）。",
    ),
    (
        "Running as standard user (recommended; elevated admin windows are safely blocked by UIPI guard).",
        "当前以标准用户权限运行（推荐；遇到管理员提权窗口时将由 UIPI 防护即时拦截提示）。",
    ),
    (
        "Could not inspect process elevation token.",
        "无法检测当前进程的权限令牌状态。",
    ),
    ("No microphone input devices detected.", "未检测到任何麦克风输入设备。"),
    (
        "Connect a microphone and check Windows Privacy > Microphone settings.",
        "请连接麦克风并检查 Windows 隐私 > 麦克风权限设置。",
    ),
    (
        "Switch to a physical microphone in Settings > Voice.",
        "请在“设置 > 语音”中切换为物理麦克风。",
    ),
    (
        "Reconnect your microphone or pick another input in Settings > Voice.",
        "请重新连接麦克风，或在“设置 > 语音”中选择其他输入设备。",
    ),
    ("WASAPI loopback AEC ready", "WASAPI 回环回声消除就绪"),
    (
        "Assign an unused shortcut in Settings > Shortcuts.",
        "请在“设置 > 快捷键”中重新绑定未被占用的组合键。",
    ),
    (
        "Registered cleanly (Esc twice kill switch always active).",
        "全局快捷键注册正常（双击 Esc 急停开关始终生效）。",
    ),
    (
        "Local Python runtime found, but brain process is not currently running.",
        "已检测到本地 Python 环境，但大脑进程当前未运行。",
    ),
    (
        "Start a task or click Restart Brain in Settings.",
        "发起任意任务即可自动拉起，或在设置中重启大脑。",
    ),
    (
        "Bundled or .venv Python brain runtime not found.",
        "未找到内置或 .venv 下的本地大脑 Python 运行环境。",
    ),
    (
        "Reinstall Freefall or create the repository .venv.",
        "请重新安装 Freefall，或在项目目录下创建 .venv 环境。",
    ),
    (
        "Optional Qwen3-ASR isolated runtime not configured yet.",
        "可选的本地 Qwen3-ASR 独立运行环境尚未配置。",
    ),
    (
        "Use Settings > Voice > One-click setup if you want local Qwen3-ASR.",
        "如需启用本地 Qwen3-ASR，请在“设置 > 语音”点击“一键配置”。",
    ),
    ("Allowlisted local actions (@ff)", "白名单本地快捷动作（@ff）"),
    ("Open Downloads folder", "打开下载文件夹"),
    (
        "Starting Live (sharing system audio)\u{2026}",
        "正在启动实时模式（已共享电脑声音）\u{2026}",
    ),
    ("Live (sharing system audio)", "实时对话（已共享电脑声音）"),
    ("Freefall \u{2014} Confirm Local Action", "Freefall — 确认执行本地动作"),
    (
        "Windows.Graphics.Capture supported (no frame captured).",
        "Windows.Graphics.Capture 采图接口可用（未截取任何画面）。",
    ),
    ("Local Live", "本机实时语音"),
    ("Listening hands-free (on this PC)", "本机免提连续收音中"),
    ("Speaking reply \u{2014} mic paused", "正在播报语音 \u{2014} 已暂停收音"),
    ("Waiting for reply\u{2026}", "正在等待执行完成\u{2026}"),
    ("empty", "未检测到语音"),
    ("hallucination", "静音幻觉"),
    ("repetition", "重复复读"),
    // Optional local visual grounding models (Settings > Models)
    ("Visual grounding model (optional)", "本机视觉定位模型（可选）"),
    ("Active grounder", "当前定位模型"),
    ("Off (planner only)", "已关闭（仅使用主模型）"),
    ("Turn off", "关闭"),
    (
        "Optional and off by default: your main model plans and clicks on its own with zero extra VRAM.",
        "完全可选且默认关闭：不配置时仅由主模型独立完成规划与点击，零额外显存占用。",
    ),
    (
        "Local llama-server starts on demand to refine click/drag coordinates; falls back to the main model if unavailable.",
        "由本地大脑按需拉起本机 llama-server 精修点击与拖拽坐标；若权重或运行时缺失则自动回退到主模型。",
    ),
    ("High-res crop refinement", "高分辨率局部裁切二次精修"),
    (
        "Runs a second zoomed pass on small buttons when a local grounding model is active.",
        "启用本机视觉定位模型时，对小按钮自动追加一次局部放大精修。",
    ),
    ("Local grounding runtime (llama.cpp)", "本机视觉定位运行时（llama.cpp）"),
    (
        "Downloading prebuilt llama.cpp (llama-server) in a PowerShell window (GitHub first, China mirror fallback).",
        "正在 PowerShell 窗口中下载预编译 llama.cpp（llama-server，优先 GitHub，失败自动切换国内镜像兜底）。",
    ),
    (
        "Local llama-server runtime detected (loopback 127.0.0.1 only, starts only when a grounding model is enabled).",
        "已检测到本机 llama-server 运行时（仅监听 127.0.0.1，仅在启用定位模型时启动）。",
    ),
    (
        "Required only if you enable a local grounding model. Auto-detects NVIDIA CUDA or Vulkan/CPU.",
        "仅在启用本机视觉定位模型时需要；自动识别 NVIDIA CUDA 或 Vulkan/CPU 预编译包。",
    ),
    (
        "Optional local GGUF runner (llama.cpp) for visual grounding models.",
        "面向本机 GGUF 视觉定位模型的可选推理引擎（llama.cpp）。",
    ),
    (
        "Compact 4B GUI grounder; fits 8 GB GPUs alongside local Qwen3-ASR.",
        "轻量 4B 桌面定位模型；8 GB 显存可与本机 Qwen3-ASR 并行。",
    ),
    (
        "High-accuracy 7B desktop click grounding model (~6.5 GB VRAM).",
        "高精度 7B 桌面视觉定位模型（约占 6.5 GB 显存）。",
    ),
    (
        "9B open desktop motor/grounding model (best on 8–12 GB+ GPUs).",
        "9B 开源桌面执行/定位模型（建议 8–12 GB 及以上显存）。",
    ),
    (
        "Completely optional: without a grounding model, Freefall runs normally using your main model. Downloads support resume, try Hugging Face first and fall back to a China mirror automatically.",
        "完全可选：不配置定位模型时 Freefall 仍由主模型正常运行。下载支持断点续传，优先 Hugging Face 官方源，失败自动切换国内镜像兜底。",
    ),
    (
        "Could not check local grounding models.",
        "无法检查本机视觉定位模型状态。",
    ),
    ("llama-server setup failed.", "llama-server 运行时配置失败。"),
    ("Choose grounding model folder", "选择本地视觉定位模型文件夹"),
    ("Could not remove the grounding model.", "无法删除该视觉定位模型。"),
    (
        "Could not prepare the llama-server setup script.",
        "无法准备 llama-server 自动配置脚本。",
    ),
    (
        "llama-server runtime setup did not finish.",
        "llama-server 运行时配置未完成，请重试。",
    ),
    (
        "Could not launch PowerShell for llama-server setup.",
        "无法启动 PowerShell 执行 llama-server 配置脚本。",
    ),
    (
        "The download stopped unexpectedly. Partial progress was kept; try again.",
        "下载意外中断，已保留断点进度，请重试。",
    ),
    (
        "Could not start grounding model download.",
        "无法启动视觉定位模型下载进程。",
    ),
    (
        "Selected, but model files are missing \u{2014} download or import below (using main model until ready).",
        "已选中但缺少模型权重文件 — 请在下方下载或导入（就绪前继续使用主模型）。",
    ),
    (
        "Selected, but llama.cpp runtime is not installed yet \u{2014} click Auto setup below (using main model until ready).",
        "已选中但尚未安装 llama.cpp 运行时 — 请先点击下方“一键配置”（就绪前继续使用主模型）。",
    ),
    // Top-center floating control bar
    ("Show top-center control bar", "显示顶部居中悬浮控制条"),
    ("Show top control bar", "显示顶部悬浮控制条"),
    (
        "Floating pill at the top center of the screen for quick voice, mode, and display switching (never captured in screenshots).",
        "屏幕顶部居中的悬浮胶囊控制条，支持一键语音、切屏与模式切换（永不进入截屏）。",
    ),
    ("Confirm", "待确认"),
    ("Waiting", "等待中"),
    (
        "Choose app in Settings > Privacy\u{2026}",
        "在“设置 > 隐私”中选择应用\u{2026}",
    ),
    (
        "Drive mode (enable in Settings > Safety)",
        "接管模式（需先在“设置 > 安全”开启）",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn z(s: &str) -> String {
        translate(Lang::Zh, s)
    }

    #[test]
    fn english_is_unchanged() {
        assert_eq!(translate(Lang::En, "Settings"), "Settings");
        assert_eq!(tr("Settings"), "Settings");
    }

    #[test]
    fn whole_texts_and_spacing() {
        assert_eq!(z("Settings"), "设置");
        assert_eq!(z("   Back"), "   返回");
        assert_eq!(z("Freefall"), "Freefall");
        assert_eq!(z("some words from a user"), "some words from a user");
    }

    #[test]
    fn templates_fill_and_translate_slots() {
        assert_eq!(z("Use OpenAI"), "使用 OpenAI");
        assert_eq!(
            z("Port 8765 is taken by another program. Quit it, or change the brain URL in Settings."),
            "端口 8765 已被其他程序占用。请退出该程序，或在“设置”中更改大脑地址。"
        );
        assert_eq!(z("Data goes to OpenAI and Google"), "数据发送给OpenAI和谷歌");
        assert_eq!(
            z("Data goes to OpenRouter, Google and OpenAI"),
            "数据发送给OpenRouter、谷歌和OpenAI"
        );
        assert_eq!(z("3 min"), "3 分钟");
        assert_eq!(z("Planned 4 steps."), "已规划 4 步。");
        // A number slot takes only a number.
        assert_eq!(z("many min"), "many min");
    }

    #[test]
    fn lines_parts_and_sentences() {
        assert_eq!(
            z("Today 14:02 \u{b7} Dry-run \u{b7} 3 actions \u{b7} 1.2 s"),
            "今天 14:02 \u{b7} 演练 \u{b7} 3 个操作 \u{b7} 1.2 s"
        );
        assert_eq!(z("Settings\nHistory"), "设置\n历史记录");
        assert_eq!(
            z("Planned 2 steps. Nothing was clicked."),
            "已规划 2 步。没有点击任何东西。"
        );
        assert_eq!(
            z("OpenAI needs a key. Paste it in Settings > Models."),
            "OpenAI 需要密钥。请在“设置 > 模型”中粘贴。"
        );
        assert_eq!(
            z(
                "Freefall sends your screen and the text of the app you are using to OpenAI, while it is running. Press Esc twice to stop at any time."
            ),
            "Freefall 运行时，会把你的屏幕和正在使用的应用中的文字发送给OpenAI。随时按两次 Esc 即可停止。"
        );
        // An unknown sentence stays, the known one is translated.
        assert_eq!(
            z("Something odd. Nothing was clicked."),
            "Something odd. 没有点击任何东西。"
        );
    }

    #[test]
    fn what_the_user_typed_is_kept() {
        assert_eq!(z("Typed \u{201C}Done\u{201D}"), "输入了“Done”");
        assert_eq!(z("Said \u{201C}Settings\u{201D}"), "说了“Settings”");
    }

    #[test]
    fn a_long_notice_then_a_sentence() {
        let t = format!("{} Your OpenAI key is already saved.", crate::ui::choice::DEMO_NOTICE);
        assert!(z(&t).starts_with("这是演示模型。"), "{}", z(&t));
        assert!(z(&t).ends_with("你的 OpenAI 密钥已保存。"));
    }

    #[test]
    fn a_sentence_with_and_is_not_split() {
        assert_eq!(z("cats and dogs"), "cats and dogs");
    }

    #[test]
    fn every_template_parses() {
        for (en, cn) in TEMPLATES.iter().chain(LISTS) {
            let slots = pieces(en).iter().filter(|p| !matches!(p, Piece::Lit(_))).count();
            for i in 0..slots {
                assert!(cn.contains(&format!("{{{i}}}")), "{en}");
            }
        }
    }

    #[test]
    fn no_duplicate_keys() {
        let mut seen = std::collections::HashSet::new();
        for (en, _) in ZH {
            assert!(seen.insert(*en), "duplicate {en}");
        }
    }

    #[test]
    fn settings_default_to_chinese() {
        assert_eq!(Lang::default(), Lang::Zh);
        assert_eq!(serde_json::to_string(&Lang::En).unwrap(), "\"en\"");
    }

    #[test]
    fn cloud_speech_api_and_disclosure_translate_to_chinese() {
        assert_eq!(z("Cloud speech API"), "云端语音 API");
        assert_eq!(z("Qwen"), "通义千问 (Qwen)");
        assert_eq!(z("Doubao"), "豆包 (Doubao)");
        assert_eq!(z("Live voice"), "实时语音模型");
        assert_eq!(
            z("Local speech URL must be 127.0.0.1."),
            "本机语音服务地址必须为 127.0.0.1。"
        );
        assert_eq!(z("Speech setting invalid. See Settings."), "语音配置无效，请检查设置。");
        assert_eq!(
            z("Data goes to OpenAI and the speech server at api.siliconflow.cn"),
            "数据发送给OpenAI和位于 api.siliconflow.cn 的语音服务器"
        );
        assert_eq!(
            z("New since you last agreed: the speech server at api.siliconflow.cn."),
            "自你上次同意后新增：位于 api.siliconflow.cn 的语音服务器。"
        );
        assert_eq!(z("Transcription failed (HTTP 401)."), "语音转写失败（HTTP 401）。");
        assert!(
            z("No key for OpenAI speech to text. Add it in Settings > Voice or Settings > Models, or pick a speech model on this PC in Settings > Voice. You can still type.")
                .contains("设置 > 语音")
        );
    }

    #[test]
    fn private_mode_target_errors_translate_to_chinese() {
        assert!(z(&crate::winlist::terminal_refusal()).contains("Windows Terminal"));
        assert!(z(&crate::winlist::terminal_refusal()).contains("隐私模式无法共享"));
        assert_eq!(z("pid:N needs a number"), "pid:N 需要一个进程号数字");
        assert_eq!(
            z("no visible window of process 42; start it first"),
            "未找到进程 42 的可见窗口；请先启动该应用。"
        );
        assert_eq!(
            z("no visible window of an app named \"notepad\"; start it first"),
            "未找到名为 \"notepad\" 的可见窗口；请先启动该应用。"
        );
        let hint = z(
            "no visible window of an app named \"cmd\"; start it first. If it runs in Windows Terminal, Private mode cannot share it: Windows Terminal shows it inside a window whose tabs can hold other programs. Start it in a console window of its own (conhost.exe cmd) and try again",
        );
        assert!(hint.contains("conhost.exe cmd"), "{hint}");
        assert!(hint.contains("隐私模式无法共享它"), "{hint}");
    }

    #[test]
    fn custom_private_model_strings_translate_to_chinese() {
        assert_eq!(z("Custom"), "自定义模型");
        assert_eq!(z("Custom private model"), "自定义私有模型");
        assert_eq!(z("Model alias"), "模型别名");
        assert_eq!(z("Model name"), "模型名称");
        assert_eq!(z("Password / API key"), "密钥 / 密码");
        assert_eq!(
            z("Set an API URL to see where data goes"),
            "请先填写接口地址，以查看数据去向"
        );
        assert_eq!(
            z("Data goes to the custom server at 10.0.0.5:8080"),
            "数据发送给位于 10.0.0.5:8080 的自定义服务器"
        );
        assert_eq!(
            z(
                "Custom model needs an API URL and model name before it can work. Configure it in Settings > Models, or pick another model."
            ),
            "自定义私有模型需要先填写接口地址和模型名称才能工作。请在“设置 > 模型”中完成配置，或选择其他模型。"
        );
        assert_eq!(z("Use Custom"), "使用 自定义模型");
        assert_eq!(z("Import"), "导入");
        assert_eq!(z("250 MB \u{00B7} Importing 45%"), "250 MB \u{00B7} 正在校验导入 45%");
        assert_eq!(
            z("SHA-256 mismatch for vocab.txt (got aabbcc..., expected 112233...)."),
            "文件 vocab.txt 的 SHA-256 校验失败（实际 aabbcc...，期望 112233...）。"
        );
        assert_eq!(z("Windows Speech (zh-CN)"), "Windows 系统离线识别（中文）");
        assert_eq!(
            z("Built-in \u{00B7} Windows offline recognition, zero download, Chinese."),
            "系统内置 \u{00B7} Windows 自带离线识别，免下载、零显存占用，支持中文。"
        );
        assert!(
            z("Downloads support resume, try Hugging Face first and fall back to a China mirror automatically, with SHA-256 verification.")
                .contains("断点续传")
        );
        assert_eq!(z("Resume"), "继续下载");
        assert_eq!(
            z("4.7 GB \u{00B7} Paused at 43% (resumable)"),
            "4.7 GB \u{00B7} 已暂停在 43%（可断点续传）"
        );
        assert_eq!(
            z(
                "4.7 GB \u{00B7} Download failed (ReadTimeout). Check your connection and try again. Partial progress was saved and will resume next time."
            ),
            "4.7 GB \u{00B7} 下载失败（ReadTimeout），请检查网络后重试。已保存下载进度，下次可继续下载。"
        );
        assert_eq!(z("Qwen3-ASR runtime"), "Qwen3-ASR 运行环境");
        assert_eq!(z("Auto setup"), "一键配置");
        assert_eq!(z("Setting up\u{2026}"), "配置中\u{2026}");
        // New 9-feature Chinese translations & templates.
        assert_eq!(z("Local tools"), "本地工具");
        assert_eq!(z("File search tool"), "文件搜索工具");
        assert_eq!(z("Screen text assist (OCR)"), "屏幕文字辅助识别（OCR）");
        assert_eq!(z("Filter speaker echo (AEC)"), "过滤电脑播放声音（回声消除）");
        assert_eq!(z("Listening\u{2026}"), "正在聆听\u{2026}");
        assert_eq!(z("Transcribing\u{2026}"), "正在识别\u{2026}");
        assert_eq!(z("Allow local Live voice"), "允许本机实时语音");
        assert_eq!(z("Local Live (Qwen3-ASR 1.7B)"), "本机实时语音（Qwen3-ASR 1.7B）");
        assert_eq!(
            z("Speaking reply \u{2014} mic paused"),
            "正在播报语音 \u{2014} 已暂停收音"
        );
        assert_eq!(z("Waiting for reply\u{2026}"), "正在等待执行完成\u{2026}");
        assert_eq!(z("Test mic"), "试音");
        assert_eq!(z("Stop test"), "停止试音");
        assert_eq!(z("Custom vocabulary"), "自定义词汇与口音纠偏");
        assert_eq!(z("Reasoning effort"), "思考强度");
        assert_eq!(z("Adaptive reasoning"), "智能动态思考");
        assert_eq!(
            z("Heard: \u{201C}打开记事本\u{201D} (128 ms)"),
            "识别结果：“打开记事本”（128 ms）"
        );
        assert_eq!(
            z("Filtered (hallucination, 35 ms) — no command triggered."),
            "已过滤（静音幻觉，35 ms）— 未触发任何操作。"
        );
        assert_eq!(z("Custom (OpenAI Realtime)"), "自定义（OpenAI 实时协议）");
        assert_eq!(z("Live API URL"), "实时接口地址");
        assert_eq!(z("Live model"), "实时模型名称");
        assert_eq!(z("Live API key"), "实时 API Key");
    }
}
