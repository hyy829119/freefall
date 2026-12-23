//! Every interface text in the app's code has its Chinese (Chinese is the
//! default language). Scans the string literals of `src/ui` and `src/win/gui`
//! that read as interface text, fills their format slots, and fails on any
//! that still shows three English words in a row after translation.
//!
//! A text that is not interface text (a font, a header, a model's own name)
//! goes in NOT_UI below with the reason.

use std::path::{Path, PathBuf};

use freefall_windows::ui::i18n::{Lang, translate};

/// Literals that look like interface text but are not translated, and why.
const NOT_UI: &[&str] = &[
    // Font family names.
    "Segoe UI",
    "Segoe UI Variable Text",
    "Segoe UI Variable Display",
    "Cascadia Mono",
    "Microsoft YaHei UI",
    // HTTP headers and Python error texts the app matches in the brain's log.
    "Bearer {k}",
    "Authorization: Bearer {key}\r\nContent-Type: application/json\r\n",
    "No module named",
    "DLL load failed",
    "Errno 10048",
    "WinError 10048",
    // On-device speech models' own names.
    "Parakeet v3",
    "Canary 180M Flash",
    "Whisper Small",
    "Whisper Medium",
    "Whisper Turbo",
    "Qwen3-ASR 0.6B",
    "Qwen3-ASR 1.7B",
    // On-device visual grounding models' own names.
    "Holo-3.1 4B (Q4_K_M)",
    "UI-TARS-1.5 7B (Q4_K_M)",
    "OpenSkydive 9B (Q4_K_M)",
    // Key names shown as they are printed on the keyboard.
    "Esc Esc",
    "Key {vk}",
    // Examples of what the user might write; the user's own words.
    "Remember that I use Arc",
    "I prefer dark mode",
    // Sent to the brain as context, not shown.
    "Stated preferences: {}",
    "Recent tasks (newest first): {}",
];

/// Names that stay as they are in Chinese text.
const NAMES: &[&str] = &[
    "Freefall",
    "Windows",
    "Credential",
    "Manager",
    "Ctrl",
    "Shift",
    "Space",
    "Alt",
    "Esc",
    "Enter",
    "OpenAI",
    "OpenRouter",
    "Anthropic",
    "Google",
    "Gemini",
    "DeepSeek",
    "Claude",
    "ChatGPT",
    "Codex",
    "CLI",
    "API",
    "Live",
    "Notepad",
    "Arc",
    "Edge",
    "Chrome",
    "PC",
    "URL",
    "Whisper",
    "Parakeet",
    "Canary",
    "Qwen3-ASR",
    "PyTorch",
    "PowerShell",
    "NVIDIA",
    "GPU",
    "CPU",
    "PyPI",
    "Hugging",
    "Face",
    "SHA-256",
    "Ollama",
    "Microsoft",
    "SAPI",
    "GGUF",
    "VRAM",
    "CUDA",
    "Vulkan",
    "GitHub",
];

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") && !p.ends_with("i18n.rs") {
            out.push(p);
        }
    }
}

/// The string literals of `src` (code before its tests), escapes decoded.
fn literals(src: &str) -> Vec<String> {
    let code = src.split("#[cfg(test)]").next().unwrap();
    let b: Vec<char> = code.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            '/' if b.get(i + 1) == Some(&'/') => {
                while i < b.len() && b[i] != '\n' {
                    i += 1;
                }
            }
            '\'' => {
                // A char literal ('"', '\'') or a lifetime: skip it.
                if b.get(i + 2) == Some(&'\'') {
                    i += 3;
                } else if b.get(i + 1) == Some(&'\\') {
                    i += 2;
                    while i < b.len() && b[i] != '\'' {
                        i += 1;
                    }
                    i += 1;
                } else {
                    i += 1;
                }
            }
            'r' if b.get(i + 1) == Some(&'#')
                || (b.get(i + 1) == Some(&'"') && (i == 0 || !b[i - 1].is_alphanumeric())) =>
            {
                let mut j = i + 1;
                let mut hashes = 0;
                while b.get(j) == Some(&'#') {
                    hashes += 1;
                    j += 1;
                }
                if b.get(j) != Some(&'"') {
                    i += 1;
                    continue;
                }
                j += 1;
                let start = j;
                loop {
                    if j >= b.len() {
                        break;
                    }
                    if b[j] == '"' && (0..hashes).all(|k| b.get(j + 1 + k) == Some(&'#')) {
                        break;
                    }
                    j += 1;
                }
                out.push(b[start..j.min(b.len())].iter().collect());
                i = j + 1 + hashes;
            }
            '"' => {
                let mut j = i + 1;
                let mut s = String::new();
                while j < b.len() && b[j] != '"' {
                    if b[j] == '\\' {
                        j += 1;
                        match b.get(j) {
                            Some('n') => s.push('\n'),
                            Some('r') => s.push('\r'),
                            Some('t') => s.push('\t'),
                            Some('u') => {
                                let close = (j..b.len()).find(|&k| b[k] == '}').unwrap();
                                let hex: String = b[j + 2..close].iter().collect();
                                s.push(char::from_u32(u32::from_str_radix(&hex, 16).unwrap()).unwrap());
                                j = close;
                            }
                            Some('\n') => {
                                // A line continuation: skip the next line's indent.
                                while b.get(j + 1).is_some_and(|c| c.is_whitespace()) {
                                    j += 1;
                                }
                            }
                            Some(c) => s.push(*c),
                            None => {}
                        }
                    } else {
                        s.push(b[j]);
                    }
                    j += 1;
                }
                out.push(s);
                i = j + 1;
            }
            _ => i += 1,
        }
    }
    out
}

/// Reads as interface text: starts with a capital letter and has at least
/// two English words.
fn interface_text(s: &str) -> bool {
    let words = s
        .split_whitespace()
        .filter(|w| w.chars().any(|c| c.is_ascii_alphabetic()))
        .count();
    s.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && words >= 2
        && !s.contains("::")
        && !s.contains("{:")
        && !s.starts_with("SELECT ")
}

/// A format string with its slots filled ("{port}" -> "8765").
fn filled(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        if rest[open..].starts_with("{{") {
            out.push('{');
            rest = &rest[open + 2..];
            continue;
        }
        match rest[open..].find('}') {
            Some(close) => {
                out.push_str("42");
                rest = &rest[open + close + 1..];
            }
            None => {
                out.push_str(&rest[open..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out.replace("}}", "}")
}

/// Three English words in a row (names aside) after translation.
fn still_english(t: &str) -> bool {
    let mut run = 0;
    // Addresses and paths (openrouter.ai/keys, ~/.freefall/memory.json) are not words.
    let words = t.split_whitespace().filter(|w| {
        !w.trim_end_matches(['.', ',', ')', '）', '。'])
            .contains(['/', '.', '@', '~'])
    });
    for w in words.flat_map(|w| w.split(|c: char| "，。、“”：；（）,.:;()\u{2026}?!·—\"'/".contains(c))) {
        if w.is_empty() {
            continue;
        }
        let english = w.chars().all(|c| c.is_ascii_alphabetic() || c == '-' || c == '\'')
            && w.chars().any(|c| c.is_ascii_alphabetic())
            && !NAMES.contains(&w);
        run = if english { run + 1 } else { 0 };
        if run >= 3 {
            return true;
        }
    }
    false
}

#[test]
fn every_interface_text_has_its_chinese() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&root.join("ui"), &mut files);
    sources(&root.join("win").join("gui"), &mut files);
    files.sort();
    let mut missing = Vec::new();
    let mut checked = 0;
    for f in &files {
        for lit in literals(&std::fs::read_to_string(f).unwrap()) {
            if !interface_text(&lit) || NOT_UI.contains(&lit.as_str()) {
                continue;
            }
            checked += 1;
            let text = filled(&lit);
            let zh = translate(Lang::Zh, &text);
            if still_english(&zh) {
                missing.push(format!(
                    "{}: {lit:?} -> {zh:?}",
                    f.strip_prefix(&root).unwrap().display()
                ));
            }
        }
    }
    assert!(checked > 300, "the scan found only {checked} interface texts");
    assert!(
        missing.is_empty(),
        "{} interface texts have no Chinese (add them to ZH or TEMPLATES in src/ui/i18n.rs, or to NOT_UI here):\n{}",
        missing.len(),
        missing.join("\n")
    );
}
