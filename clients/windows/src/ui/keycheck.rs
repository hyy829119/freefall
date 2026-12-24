//! Checks a pasted API key before it is saved: one free request that lists
//! models or describes the key. No screenshot, no prompt, nothing billed.
//! The macOS app's `KeyCheck`, with the same routes and verdicts; the
//! request goes where the brain will send the key (the company, or a base
//! URL the user set for a gateway). The network call is `win::gui::net`.

use super::disclosure::{is_loopback, url_host};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Valid,
    /// Accepted, but over its limit or out of credit.
    Limited,
    Refused,
    /// No answer to trust (offline, a server error): the user decides.
    Unreachable,
    /// Saved without a check: a custom base URL that could not confirm it.
    NotVerified,
}

impl Verdict {
    /// Save without asking again.
    pub fn saves(self) -> bool {
        matches!(self, Verdict::Valid | Verdict::Limited | Verdict::NotVerified)
    }

    pub fn message(self) -> &'static str {
        match self {
            Verdict::Valid => "Key checked and saved in Windows Credential Manager.",
            Verdict::Limited => "Key accepted and saved, but the company says it is over its limit or out of credit.",
            Verdict::Refused => "The company refused this key. Check it and paste it again.",
            Verdict::Unreachable => "Could not check the key (no connection?). Save it anyway, or try again.",
            Verdict::NotVerified => {
                "Saved in Windows Credential Manager, not verified: your custom base URL could not confirm the key."
            }
        }
    }
}

/// The brain's vendor and default base URL for a provider, the check's
/// path under it and the key's headers.
struct Route {
    vendor: &'static str,
    base: &'static str,
    path: &'static str,
    headers: fn(&str) -> Vec<(String, String)>,
}

fn bearer(k: &str) -> Vec<(String, String)> {
    vec![("Authorization".into(), format!("Bearer {k}"))]
}

fn route(provider: &str) -> Option<Route> {
    Some(match provider {
        "OpenAI" => Route {
            vendor: "openai",
            base: "https://api.openai.com/v1",
            path: "/models",
            headers: bearer,
        },
        "Anthropic" => Route {
            vendor: "anthropic",
            base: "https://api.anthropic.com/v1",
            path: "/models",
            headers: |k| {
                vec![
                    ("x-api-key".into(), k.to_string()),
                    ("anthropic-version".into(), "2023-06-01".into()),
                ]
            },
        },
        "Gemini" => Route {
            vendor: "gemini",
            base: "https://generativelanguage.googleapis.com/v1beta",
            path: "/models",
            headers: |k| vec![("x-goog-api-key".into(), k.to_string())],
        },
        "OpenRouter" => Route {
            vendor: "openrouter",
            base: "https://openrouter.ai/api/v1",
            path: "/key",
            headers: bearer,
        },
        "DeepSeek" => Route {
            vendor: "deepseek",
            base: "https://api.deepseek.com",
            path: "/models",
            headers: bearer,
        },
        "Qwen" => Route {
            vendor: "qwen",
            base: "https://dashscope.aliyuncs.com/compatible-mode/v1",
            path: "/models",
            headers: bearer,
        },
        "Doubao" => Route {
            vendor: "ark",
            base: "https://ark.cn-beijing.volces.com/api/v3",
            path: "/models",
            headers: bearer,
        },
        "Custom" => Route {
            vendor: "openai-compatible",
            base: "",
            path: "/models",
            headers: bearer,
        },
        _ => return None,
    })
}

/// The brain's vendor name for a provider, None without a key check.
pub fn vendor(provider: &str) -> Option<&'static str> {
    route(provider).map(|r| r.vendor)
}

/// Would the brain send keys to this base URL? Its `check_base_url` rule:
/// http or https with a host, no credentials in it, and cleartext http only
/// to this PC (or with FREEFALL_ALLOW_CLEARTEXT_BASE_URL=1).
pub fn brain_allows(base_url: &str, allow_cleartext: bool) -> bool {
    let trimmed = base_url.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > super::brain::MAX_URL_CHARS
        || !trimmed.chars().all(|c| c.is_ascii_graphic())
        || trimmed.contains(['?', '#', '\\'])
    {
        return false;
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    let Some(host) = url_host(trimmed) else {
        return false;
    };
    match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => allow_cleartext || is_loopback(host.trim_end_matches('.')),
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Send this GET (to the company, or to an allowed custom base URL).
    Send { request: Request, custom: bool },
    /// Save without sending the key anywhere: a base URL the brain would refuse.
    SaveUnchecked,
    /// Malformed key (e.g. contains newlines or control characters): refuse without sending.
    Invalid,
    /// Nothing to check.
    None,
}

fn strip_chat_completions_suffix(url: &str) -> &str {
    const SUFFIX: &str = "/chat/completions";
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.len() > SUFFIX.len()
        && trimmed.as_bytes()[trimmed.len() - SUFFIX.len()..].eq_ignore_ascii_case(SUFFIX.as_bytes())
    {
        trimmed[..trimmed.len() - SUFFIX.len()].trim_end_matches('/')
    } else {
        trimmed
    }
}

pub fn plan(provider: &str, key: &str, base_url: Option<&str>, allow_cleartext: bool) -> Plan {
    let k = key.trim();
    let Some(r) = route(provider).filter(|_| !k.is_empty()) else {
        return Plan::None;
    };
    if !k.chars().all(|c| c.is_ascii_graphic()) {
        return Plan::Invalid;
    }
    let custom = base_url.map(strip_chat_completions_suffix).unwrap_or("");
    if r.base.is_empty() {
        if custom.is_empty() || !brain_allows(custom, allow_cleartext) {
            return Plan::SaveUnchecked;
        }
        return Plan::Send {
            request: Request {
                url: format!("{custom}{}", r.path),
                headers: (r.headers)(k),
            },
            custom: true,
        };
    }
    let is_custom = !custom.is_empty() && custom != r.base;
    if is_custom && !brain_allows(custom, allow_cleartext) {
        return Plan::SaveUnchecked;
    }
    Plan::Send {
        request: Request {
            url: format!("{}{}", if is_custom { custom } else { r.base }, r.path),
            headers: (r.headers)(k),
        },
        custom: is_custom,
    }
}

/// The HTTP status of the check -> a verdict. None = no response at all.
pub fn verdict(status: Option<u16>, custom: bool) -> Verdict {
    let Some(s) = status else {
        return if custom {
            Verdict::NotVerified
        } else {
            Verdict::Unreachable
        };
    };
    match s {
        200..=299 => Verdict::Valid,
        401 | 403 => Verdict::Refused,
        402 | 429 => Verdict::Limited,
        400 if !custom => Verdict::Refused, // Gemini answers 400 API_KEY_INVALID
        _ if custom => Verdict::NotVerified,
        _ => Verdict::Unreachable,
    }
}

/// Run the check; `send` is the network (WinHTTP in the app, a stub in tests).
pub fn check(
    provider: &str,
    key: &str,
    base_url: Option<&str>,
    allow_cleartext: bool,
    send: impl FnOnce(&Request) -> Option<u16>,
) -> Verdict {
    match plan(provider, key, base_url, allow_cleartext) {
        Plan::None => Verdict::Unreachable,
        Plan::Invalid => Verdict::Refused,
        Plan::SaveUnchecked => Verdict::NotVerified,
        Plan::Send { request, custom } => verdict(send(&request), custom),
    }
}

/// A key being typed: what the field holds, and whether a saved key is
/// being replaced. The macOS app's `KeychainDraft`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Draft {
    pub value: String,
    pub replacing: bool,
    pub save_failed: bool,
}

impl Draft {
    pub fn can_save(&self) -> bool {
        let t = self.value.trim();
        !t.is_empty() && t.chars().all(|c| c.is_ascii_graphic())
    }

    pub fn clear(&mut self) {
        // SAFETY: volatile zeroing of our own String buffer before clearing.
        unsafe {
            for b in self.value.as_bytes_mut() {
                std::ptr::write_volatile(b, 0);
            }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        self.value.clear();
        self.replacing = false;
        self.save_failed = false;
    }

    pub fn begin_replacement(&mut self) {
        self.clear();
        self.replacing = true;
    }

    /// Save with `store`; on success the field is cleared (the key never
    /// stays in the window).
    pub fn save(&mut self, store: impl FnOnce(&str) -> bool) -> bool {
        if !self.can_save() {
            return false;
        }
        if store(self.value.trim()) {
            self.clear();
            true
        } else {
            self.save_failed = true;
            false
        }
    }
}

impl Drop for Draft {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Where a pasted key is: not checked yet, being checked, or the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Checking,
    Done(Verdict),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_match_the_mac_app() {
        let Plan::Send { request, custom } = plan("Anthropic", " sk-ant ", None, false) else {
            panic!()
        };
        assert!(!custom);
        assert_eq!(request.url, "https://api.anthropic.com/v1/models");
        assert!(request.headers.contains(&("x-api-key".into(), "sk-ant".into())));
        let Plan::Send { request, .. } = plan("OpenRouter", "k", None, false) else {
            panic!()
        };
        assert_eq!(request.url, "https://openrouter.ai/api/v1/key");
        assert_eq!(
            request.headers,
            vec![("Authorization".to_string(), "Bearer k".to_string())]
        );
        assert_eq!(plan("Local", "k", None, false), Plan::None);
        assert_eq!(plan("OpenAI", "  ", None, false), Plan::None);
        assert_eq!(plan("OpenAI", "sk-abc\r\nX-Evil: 1", None, false), Plan::Invalid);
        let mut called = false;
        assert_eq!(
            check("OpenAI", "sk-abc\nnext", None, false, |_| {
                called = true;
                Some(200)
            }),
            Verdict::Refused
        );
        assert!(!called);
    }

    #[test]
    fn custom_base_urls() {
        let Plan::Send { request, custom } = plan("OpenAI", "k", Some("https://gw.example/v1/"), false) else {
            panic!()
        };
        assert!(custom);
        assert_eq!(request.url, "https://gw.example/v1/models");
        assert_eq!(
            plan("OpenAI", "k", Some("http://gw.example/v1"), false),
            Plan::SaveUnchecked
        );
        assert!(matches!(
            plan("OpenAI", "k", Some("http://127.0.0.1:4000/v1"), false),
            Plan::Send { .. }
        ));
        assert!(matches!(
            plan("OpenAI", "k", Some("http://gw.example/v1"), true),
            Plan::Send { .. }
        ));
        assert!(!brain_allows("https://u:p@gw/v1", false));
        assert!(matches!(
            plan("OpenAI", "k", Some("https://api.openai.com/v1"), false),
            Plan::Send { custom: false, .. }
        ));
        // Custom provider requires a configured base URL and honors allow_cleartext.
        assert_eq!(plan("Custom", "k", None, false), Plan::SaveUnchecked);
        assert_eq!(plan("Custom", "k", Some(""), false), Plan::SaveUnchecked);
        assert_eq!(
            plan("Custom", "k", Some("http://10.0.0.5:8080/v1"), false),
            Plan::SaveUnchecked
        );
        let Plan::Send { request, custom } = plan("Custom", "k", Some("http://10.0.0.5:8080/v1/"), true) else {
            panic!()
        };
        assert!(custom);
        assert_eq!(request.url, "http://10.0.0.5:8080/v1/models");
        assert_eq!(
            request.headers,
            vec![("Authorization".to_string(), "Bearer k".to_string())]
        );
        assert!(matches!(
            plan("Custom", "k", Some("http://127.0.0.1:8000/v1"), false),
            Plan::Send { custom: true, .. }
        ));
        // Built-in Qwen route and custom DashScope / Token Plan overrides (stripping /chat/completions).
        let Plan::Send { request, custom } = plan("Qwen", "sk-dashscope", None, false) else {
            panic!()
        };
        assert!(!custom);
        assert_eq!(request.url, "https://dashscope.aliyuncs.com/compatible-mode/v1/models");
        assert_eq!(
            request.headers,
            vec![("Authorization".to_string(), "Bearer sk-dashscope".to_string())]
        );
        let Plan::Send { request, custom } = plan(
            "Qwen",
            "sk-sp-tokenplan",
            Some("https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1/chat/completions/"),
            false,
        ) else {
            panic!()
        };
        assert!(custom);
        assert_eq!(
            request.url,
            "https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1/models"
        );
        // Non-ASCII and embedded whitespace keys are refused before sending.
        assert_eq!(plan("Qwen", "sk-has space", None, false), Plan::Invalid);
        assert_eq!(plan("Qwen", "你的密钥", None, false), Plan::Invalid);
        // WebSocket URLs in base_urls.qwen (for Live) stay SaveUnchecked for HTTP key check.
        assert_eq!(
            plan(
                "Qwen",
                "sk-valid",
                Some("wss://dashscope.aliyuncs.com/api-ws/v1/realtime"),
                false
            ),
            Plan::SaveUnchecked
        );
        // Multi-byte UTF-8 and query-string base URLs never panic and fail closed to SaveUnchecked.
        assert_eq!(
            plan("Qwen", "sk-valid", Some("https://a.cn/中中中中中中"), false),
            Plan::SaveUnchecked
        );
        assert_eq!(
            plan("Qwen", "sk-valid", Some("https://gw.example/v1?api_key=leak"), false),
            Plan::SaveUnchecked
        );
    }

    #[test]
    fn verdicts() {
        assert_eq!(verdict(Some(200), false), Verdict::Valid);
        assert_eq!(verdict(Some(401), true), Verdict::Refused);
        assert_eq!(verdict(Some(429), false), Verdict::Limited);
        assert_eq!(verdict(Some(400), false), Verdict::Refused);
        assert_eq!(verdict(Some(400), true), Verdict::NotVerified);
        assert_eq!(verdict(Some(500), false), Verdict::Unreachable);
        assert_eq!(verdict(None, false), Verdict::Unreachable);
        assert_eq!(verdict(None, true), Verdict::NotVerified);
        assert!(!Verdict::Refused.saves() && Verdict::Limited.saves());
        assert_eq!(
            check("Gemini", "k", None, false, |r| {
                assert!(r.url.starts_with("https://generativelanguage.googleapis.com/"));
                Some(200)
            }),
            Verdict::Valid
        );
    }

    #[test]
    fn drafts() {
        let mut d = Draft::default();
        assert!(!d.save(|_| true));
        d.value = " k ".into();
        let mut saved = String::new();
        assert!(d.save(|v| {
            saved = v.into();
            true
        }));
        assert_eq!(saved, "k");
        assert_eq!(d, Draft::default());
        d.value = "k".into();
        assert!(!d.save(|_| false));
        assert!(d.save_failed);
        d.begin_replacement();
        assert!(d.replacing && d.value.is_empty());
        // Embedded control characters, spaces and invisible Unicode are rejected; outer whitespace is trimmed.
        d.value = "sk-abc\ndef".into();
        assert!(!d.can_save());
        assert!(!d.save(|_| true));
        d.value = "sk-zero\u{200B}width".into();
        assert!(!d.can_save());
        d.value = "sk-has space".into();
        assert!(!d.can_save());
        d.value = "  sk-clean-key\r\n".into();
        assert!(d.can_save());
        d.clear();
        assert_eq!(d, Draft::default());
    }
}
