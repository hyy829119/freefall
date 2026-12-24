//! What Freefall tells people about the data it sends, and to whom: the
//! macOS app's `Disclosure`, in the same words, less voice (not on Windows
//! yet). Pure, so the wording is tested and the same in the first-run
//! window and the popover.

use serde::{Deserialize, Serialize};

use super::brain;

/// The company that receives data for a brain vendor prefix; None when
/// nothing leaves the PC (a local model, the scripted Demo).
pub fn company(vendor: &str) -> Option<&'static str> {
    Some(match vendor.to_ascii_lowercase().as_str() {
        "openrouter" => "OpenRouter",
        "openai" | "openai-realtime" | "realtime" | "chatgpt" | "codex" => "OpenAI",
        "anthropic" => "Anthropic",
        "gemini" | "gemini-live" | "gemini-computer-use" => "Google",
        "deepseek" => "DeepSeek",
        "dashscope" | "qwen" | "qwen-omni" => "Alibaba Cloud",
        "ark" | "doubao" => "ByteDance",
        "groq" => "Groq",
        _ => return None,
    })
}

/// The company behind a routed model id (`google/gemini-3.1-flash-lite`
/// on OpenRouter -> Google).
pub fn model_company(model: &str) -> Option<&'static str> {
    let (prefix, _) = model.split_once('/')?;
    Some(match prefix.to_ascii_lowercase().as_str() {
        "google" => "Google",
        "openai" => "OpenAI",
        "anthropic" => "Anthropic",
        "meta-llama" | "meta" => "Meta",
        "mistralai" | "mistral" => "Mistral",
        "qwen" => "Alibaba Cloud",
        "x-ai" | "xai" => "xAI",
        "deepseek" => "DeepSeek",
        "moonshotai" => "Moonshot AI",
        "z-ai" => "Zhipu AI",
        "amazon" => "Amazon",
        "microsoft" => "Microsoft",
        "cohere" => "Cohere",
        _ => return None,
    })
}

/// "OpenAI", or for a router that passes the request on, "OpenRouter (Google model)".
pub fn planner_name(provider: &str, model: &str) -> Option<String> {
    let c = company(brain::provider(provider).vendor)?;
    match model_company(model) {
        Some(routed) if routed != c => Some(format!("{c} ({routed} model)")),
        _ => Some(c.to_string()),
    }
}

/// True for localhost and loopback addresses, the brain's rule.
pub fn is_loopback(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    let h = h.trim_matches(|c| c == '[' || c == ']').trim_end_matches('.');
    if h == "localhost" {
        return true;
    }
    match h.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_loopback(),
        Ok(std::net::IpAddr::V6(v6)) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
        Err(_) => false,
    }
}

/// The host of an http(s) URL.
pub fn url_host(url: &str) -> Option<&str> {
    let rest = url.trim().split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let host = if authority.starts_with('[') {
        authority.split_once(']').map(|(h, _)| &h[1..])?
    } else {
        authority.split(':').next()?
    };
    (!host.is_empty()).then_some(host)
}

/// The Local model's server when it is not on this PC.
pub fn local_server(base_url: Option<&str>) -> Option<String> {
    let raw = base_url?.trim();
    if raw.is_empty() {
        return None;
    }
    match url_host(raw) {
        None => Some(format!("the Ollama server at {raw}")),
        Some(h) if is_loopback(h) => None,
        Some(h) => Some(format!("the Ollama server at {h}")),
    }
}

/// The host (and explicit non-default port) of an http(s) or ws(s) URL, without credentials or path.
pub fn url_host_port(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (h, tail) = inner.split_once(']')?;
        let p = tail.strip_prefix(':');
        (h, p)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return None;
    }
    let default_port = if scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("wss") {
        Some(443u16)
    } else if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("ws") {
        Some(80u16)
    } else {
        None
    };
    let parsed_port = port.and_then(|p| p.parse::<u16>().ok()).filter(|&n| n > 0);
    let host_disp = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    match parsed_port {
        Some(p) if Some(p) != default_port => Some(format!("{host_disp}:{p}")),
        _ => Some(host_disp),
    }
}

/// The Custom private model's server when it is not on this PC.
/// Includes non-default ports so changing services on a shared host triggers fresh consent.
pub fn custom_server(base_url: Option<&str>, alias: Option<&str>) -> Option<String> {
    let raw = base_url?.trim();
    if raw.is_empty() {
        return None;
    }
    let alias = alias.map(str::trim).filter(|a| !a.is_empty());
    match (url_host(raw), url_host_port(raw)) {
        (Some(h), _) if is_loopback(h) => None,
        (_, Some(hp)) => Some(match alias {
            Some(a) => format!("{a} ({hp})"),
            None => format!("the custom server at {hp}"),
        }),
        _ => Some(format!("the custom server at {raw}")),
    }
}

/// Hint under "Share" when whole screen is selected.
pub const PRIVATE_MODE_HINT: &str = "Want to share one app only? Private mode blacks out everything else.";

/// Appended to the first-run disclosure when memory is enabled and data goes to a company.
pub const MEMORY_SENT: &str = "Memory is on: your requests also carry a short list of your recent tasks and stated preferences, kept only on this PC in ~/.freefall.";

/// Appended to the first-run disclosure when memory is enabled and everything stays local.
pub const MEMORY_LOCAL: &str =
    "Memory is on: a short list of your recent tasks and stated preferences is kept only on this PC in ~/.freefall.";

/// Privacy disclosure line for per-app notes.
pub fn app_notes_line(recipient: Option<&str>) -> String {
    match recipient {
        Some(r) => format!("When you have notes for an app, they go to {r} with requests in that app only."),
        None => "When you have notes for an app, they stay on this PC with requests in that app only.".into(),
    }
}

/// Classify well-known cloud speech / Live API hosts to their company name.
fn known_voice_host(host: &str) -> Option<&'static str> {
    let lower = host.to_ascii_lowercase();
    let clean = lower.trim_end_matches('.');
    match clean {
        "api.openai.com" => Some("OpenAI"),
        "generativelanguage.googleapis.com" => Some("Google"),
        "api.deepseek.com" => Some("DeepSeek"),
        "api.groq.com" => Some("Groq"),
        "dashscope.aliyuncs.com" | "dashscope-intl.aliyuncs.com" => Some("Alibaba Cloud"),
        "ark.cn-beijing.volces.com" => Some("ByteDance"),
        _ if clean.ends_with(".maas.aliyuncs.com")
            || clean.ends_with(".qianwenaiapi.com")
            || clean == "qianwenaiapi.com" =>
        {
            Some("Alibaba Cloud")
        }
        _ if clean.ends_with(".volces.com") => Some("ByteDance"),
        _ => None,
    }
}

/// Who receives voice when an independent Cloud Speech API is configured.
pub fn cloud_stt_recipient(
    provider: super::store::VoiceSttProvider,
    custom_url: &str,
    has_custom_key: bool,
    has_custom_model: bool,
) -> Option<String> {
    let url = custom_url.trim();
    if provider == super::store::VoiceSttProvider::Default && url.is_empty() && !has_custom_key && !has_custom_model {
        return None;
    }
    if !url.is_empty() {
        return match url_host(url) {
            None => Some(format!("the speech server at {url}")),
            Some(h) if is_loopback(h) => None,
            Some(h) => Some(known_voice_host(h).map(str::to_string).unwrap_or_else(|| {
                format!(
                    "the speech server at {}",
                    url_host_port(url).unwrap_or_else(|| h.to_string())
                )
            })),
        };
    }
    Some(
        match provider {
            super::store::VoiceSttProvider::Qwen => "Alibaba Cloud",
            super::store::VoiceSttProvider::Doubao => "ByteDance",
            super::store::VoiceSttProvider::Groq => "Groq",
            super::store::VoiceSttProvider::Gemini => "Google",
            super::store::VoiceSttProvider::Deepseek => "DeepSeek",
            super::store::VoiceSttProvider::Default | super::store::VoiceSttProvider::OpenaiCompatible => "OpenAI",
        }
        .into(),
    )
}

/// Same as [`recipients`], plus any independent Cloud Speech API destination when voice is not local.
#[allow(clippy::too_many_arguments)]
pub fn recipients_with_stt(
    provider: &str,
    model: &str,
    live_provider: Option<&str>,
    openai_key: bool,
    local_base_url: Option<&str>,
    voice_local: bool,
    cloud_stt: Option<String>,
) -> Vec<String> {
    recipients_with_custom(
        provider,
        model,
        live_provider,
        openai_key,
        local_base_url,
        None,
        None,
        voice_local,
        cloud_stt,
    )
}

/// Who receives voice/screen frames when Custom (OpenAI Realtime) Live mode is active.
/// Returns `None` for loopback servers (`127.0.0.1`, `localhost`, `::1`) or non-custom Live providers.
pub fn custom_live_recipient(live_provider: Option<&str>, live_url: &str) -> Option<String> {
    let spec = live_provider?;
    if !brain::is_custom_live_provider(spec) {
        return None;
    }
    let url = live_url.trim();
    if url.is_empty() {
        return None;
    }
    match url_host(url) {
        None => Some(format!("the Live server at {url}")),
        Some(h) if is_loopback(h) => None,
        Some(h) => Some(known_voice_host(h).map(str::to_string).unwrap_or_else(|| {
            format!(
                "the Live server at {}",
                url_host_port(url).unwrap_or_else(|| h.to_string())
            )
        })),
    }
}

/// Full recipients list including any remote Custom private server, Custom Live server, and Cloud Speech API.
#[allow(clippy::too_many_arguments)]
pub fn recipients_with_custom_live(
    provider: &str,
    model: &str,
    live_provider: Option<&str>,
    live_url: Option<&str>,
    openai_key: bool,
    local_base_url: Option<&str>,
    custom_base_url: Option<&str>,
    custom_alias: Option<&str>,
    voice_local: bool,
    cloud_stt: Option<String>,
) -> Vec<String> {
    let mut out = recipients_with_custom(
        provider,
        model,
        live_provider,
        openai_key,
        local_base_url,
        custom_base_url,
        custom_alias,
        voice_local,
        cloud_stt,
    );
    if !voice_local
        && let Some(r) = custom_live_recipient(live_provider, live_url.unwrap_or(""))
        && !out.contains(&r)
    {
        out.push(r);
    }
    out
}

/// Full recipients list including any remote Custom private server and Cloud Speech API.
#[allow(clippy::too_many_arguments)]
pub fn recipients_with_custom(
    provider: &str,
    model: &str,
    live_provider: Option<&str>,
    openai_key: bool,
    local_base_url: Option<&str>,
    custom_base_url: Option<&str>,
    custom_alias: Option<&str>,
    voice_local: bool,
    cloud_stt: Option<String>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |n: Option<String>| {
        if let Some(n) = n
            && !out.contains(&n)
        {
            out.push(n);
        }
    };
    if brain::provider(provider).vendor == "openai-compatible" {
        add(custom_server(custom_base_url, custom_alias));
    }
    for r in recipients(provider, model, live_provider, openai_key, local_base_url, voice_local) {
        add(Some(r));
    }
    if !voice_local
        && let Some(r) = cloud_stt
        && !out.contains(&r)
    {
        out.push(r);
    }
    out
}

/// Who receives data while Freefall runs: the planner's company (with the
/// model's company when a router forwards it), the Live provider's company
/// when Live is active/requested, the Ollama server when it is not on this
/// PC, and OpenAI when its key is saved (speech-to-text & safety check).
pub fn recipients(
    provider: &str,
    model: &str,
    live_provider: Option<&str>,
    openai_key: bool,
    local_base_url: Option<&str>,
    voice_local: bool,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |n: Option<String>| {
        if let Some(n) = n
            && !out.contains(&n)
        {
            out.push(n);
        }
    };
    add(planner_name(provider, model));
    if !voice_local && let Some(live) = live_provider {
        let vendor = live.split(':').next().unwrap_or("");
        add(company(vendor).map(str::to_string));
    }
    if brain::provider(provider).vendor == "ollama" {
        add(local_server(local_base_url));
    }
    if openai_key {
        // Safety check (and cloud STT when voice_local is off) uses OpenAI when its key is saved.
        add(Some("OpenAI".into()));
    }
    out
}

/// A vendor's base URL as the brain the app starts reads it:
/// FREEFALL_<VENDOR>_BASE_URL, else `<vendor>` under `[base_urls]` (or
/// `base_urls.<vendor>`) in the brain's config file.
pub fn base_url(vendor: &str, env: &dyn Fn(&str) -> Option<String>, config_text: Option<&str>) -> Option<String> {
    let name = format!("FREEFALL_{}_BASE_URL", vendor.to_ascii_uppercase().replace('-', "_"));
    if let Some(v) = env(&name).map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
        return Some(v);
    }
    let text = config_text?.strip_prefix('\u{FEFF}').unwrap_or(config_text?);
    let mut section = String::new();
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') && line.ends_with(']') {
            section = line
                .trim_matches(|c| c == '[' || c == ']' || c == ' ' || c == '"' || c == '\'')
                .to_string();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key: String = k
            .split('.')
            .map(|part| part.trim().trim_matches(['"', '\'']))
            .collect::<Vec<_>>()
            .join(".");
        let value = v.trim().trim_matches(|c| c == '"' || c == '\'').trim();
        if (section == "base_urls" && key == vendor) || (section.is_empty() && key == format!("base_urls.{vendor}")) {
            return (!value.is_empty()).then(|| value.to_string());
        }
    }
    None
}

/// "OpenAI", "OpenAI and Google", "OpenRouter, Google and OpenAI".
pub fn list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The first-run text, shown before any frame is sent.
pub fn first_run(recipients: &[String], voice_local: bool, memory_enabled: bool) -> String {
    let mut out = if recipients.is_empty() {
        "Freefall reads your screen, your voice and the text of the app you are using on this PC only, while it is running."
            .to_string()
    } else if voice_local {
        format!(
            "Freefall sends your screen and the text of the app you are using to {}, while it is running. Your voice stays on this PC.",
            list(recipients)
        )
    } else {
        format!(
            "Freefall sends your screen, your voice and the text of the app you are using to {}, while it is running.",
            list(recipients)
        )
    };
    if memory_enabled {
        out.push(' ');
        out.push_str(if recipients.is_empty() {
            MEMORY_LOCAL
        } else {
            MEMORY_SENT
        });
    }
    out
}

/// What the user agreed to: the companies named in the disclosure they
/// accepted (None before the first acceptance). Switching the model can add
/// a company; nothing goes to it until the user accepts a text that names it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Consent {
    pub accepted: Option<Vec<String>>,
}

impl Consent {
    /// Companies in `recipients` not accepted yet, in order.
    pub fn unaccepted(&self, recipients: &[String]) -> Vec<String> {
        let a = self.accepted.as_deref().unwrap_or(&[]);
        recipients.iter().filter(|r| !a.contains(r)).cloned().collect()
    }

    /// Accepted once and covering everyone in `recipients`. An empty list
    /// (everything stays on this PC) still needs the first acceptance.
    pub fn covers(&self, recipients: &[String]) -> bool {
        self.accepted.is_some() && self.unaccepted(recipients).is_empty()
    }

    pub fn accept(&mut self, recipients: &[String]) {
        let mut a = self.accepted.take().unwrap_or_default();
        for r in recipients {
            if !a.contains(r) {
                a.push(r.clone());
            }
        }
        a.sort();
        self.accepted = Some(a);
    }

    /// Before an accepted set existed the app kept a plain flag, which
    /// agreed to what that screen named.
    pub fn from_legacy(legacy_accepted: bool, legacy_recipients: &[String]) -> Consent {
        let mut c = Consent::default();
        if legacy_accepted {
            c.accept(legacy_recipients);
        }
        c
    }
}

/// The extra line when the disclosure is shown again: who is new.
pub fn new_recipients_line(new: &[String]) -> Option<String> {
    (!new.is_empty()).then(|| format!("New since you last agreed: {}.", list(new)))
}

/// Who receives data with this provider, for the agent page.
pub fn data_line(recipients: &[String]) -> String {
    if recipients.is_empty() {
        "Data stays on this PC".into()
    } else {
        format!("Data goes to {}", list(recipients))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn recipients_follow_the_mac_rules() {
        assert_eq!(
            recipients("OpenAI", "gpt-6-luna", None, true, None, false),
            s(&["OpenAI"])
        );
        assert_eq!(
            recipients("OpenRouter", "google/gemini-3.1-flash-lite", None, false, None, false),
            s(&["OpenRouter (Google model)"])
        );
        assert_eq!(
            recipients("Anthropic", "claude-haiku-5-5", None, true, None, false),
            s(&["Anthropic", "OpenAI"])
        );
        assert_eq!(
            recipients(
                "Anthropic",
                "claude-haiku-5-5",
                Some("gemini-live:gemini-4-live"),
                false,
                None,
                false
            ),
            s(&["Anthropic", "Google"])
        );
        assert!(recipients("Demo", "demo", None, false, None, false).is_empty());
        assert!(recipients("Local", "x", None, false, Some("http://127.0.0.1:11434/v1"), true).is_empty());
        assert_eq!(
            recipients("Local", "x", None, false, Some("http://gpu-box.lan:11434/v1"), false),
            s(&["the Ollama server at gpu-box.lan"])
        );
    }

    #[test]
    fn wording() {
        assert_eq!(list(&s(&["A", "B", "C"])), "A, B and C");
        assert_eq!(
            first_run(&s(&["Anthropic", "OpenAI"]), false, false),
            "Freefall sends your screen, your voice and the text of the app you are using to Anthropic and OpenAI, while it is running."
        );
        assert!(first_run(&s(&["OpenAI"]), false, true).contains("Memory is on:"));
        assert!(first_run(&[], false, false).contains("on this PC only"));
        assert_eq!(data_line(&[]), "Data stays on this PC");
        assert_eq!(
            new_recipients_line(&s(&["Google"])).unwrap(),
            "New since you last agreed: Google."
        );
    }

    #[test]
    fn consent_covers_only_what_was_named() {
        let mut c = Consent::default();
        assert!(!c.covers(&[]));
        c.accept(&s(&["OpenAI"]));
        assert!(c.covers(&[]));
        assert!(c.covers(&s(&["OpenAI"])));
        assert!(!c.covers(&s(&["Anthropic", "OpenAI"])));
        assert_eq!(c.unaccepted(&s(&["Anthropic", "OpenAI"])), s(&["Anthropic"]));
        assert!(Consent::from_legacy(true, &[]).covers(&[]));
        assert!(!Consent::from_legacy(false, &[]).covers(&[]));
    }

    #[test]
    fn base_urls_from_env_and_config() {
        let none = |_: &str| None;
        let env = |k: &str| (k == "FREEFALL_OLLAMA_BASE_URL").then(|| "http://box:1/v1".to_string());
        assert_eq!(base_url("ollama", &env, None).as_deref(), Some("http://box:1/v1"));
        let cfg = "provider = \"x\"\n[base_urls]\nopenai = \"https://gw.example/v1\" # gateway\n";
        assert_eq!(
            base_url("openai", &none, Some(cfg)).as_deref(),
            Some("https://gw.example/v1")
        );
        assert_eq!(base_url("anthropic", &none, Some(cfg)), None);
        assert_eq!(
            base_url("ollama", &none, Some("base_urls.ollama = 'http://h:2'")).as_deref(),
            Some("http://h:2")
        );
        assert_eq!(url_host("https://user@example.com:9/x"), Some("example.com"));
        assert_eq!(url_host("http://[::1]:1/"), Some("::1"));
    }

    #[test]
    fn cloud_stt_disclosure_names_custom_servers() {
        use super::super::store::VoiceSttProvider;
        assert_eq!(cloud_stt_recipient(VoiceSttProvider::Default, "", false, false), None);
        assert_eq!(
            cloud_stt_recipient(VoiceSttProvider::Default, "https://api.siliconflow.cn/v1", true, true),
            Some("the speech server at api.siliconflow.cn".into())
        );
        assert_eq!(
            cloud_stt_recipient(
                VoiceSttProvider::OpenaiCompatible,
                "http://127.0.0.1:8000/v1",
                false,
                true
            ),
            None
        );
        assert_eq!(
            cloud_stt_recipient(VoiceSttProvider::Qwen, "", false, false),
            Some("Alibaba Cloud".into())
        );
        assert_eq!(
            cloud_stt_recipient(
                VoiceSttProvider::Qwen,
                "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
                true,
                true
            ),
            Some("Alibaba Cloud".into())
        );
        assert_eq!(
            cloud_stt_recipient(VoiceSttProvider::Doubao, "", false, false),
            Some("ByteDance".into())
        );
        assert_eq!(
            cloud_stt_recipient(VoiceSttProvider::Groq, "", false, false),
            Some("Groq".into())
        );
        assert_eq!(
            cloud_stt_recipient(
                VoiceSttProvider::OpenaiCompatible,
                "http://10.0.0.5:8080/v1",
                false,
                true
            ),
            Some("the speech server at 10.0.0.5:8080".into())
        );
        assert_eq!(
            cloud_stt_recipient(VoiceSttProvider::Gemini, "", false, false),
            Some("Google".into())
        );
        assert_eq!(
            cloud_stt_recipient(VoiceSttProvider::Deepseek, "", false, false),
            Some("DeepSeek".into())
        );
        let r = recipients_with_stt(
            "Anthropic",
            "claude-haiku-5-5",
            None,
            false,
            None,
            false,
            Some("the speech server at api.siliconflow.cn".into()),
        );
        assert_eq!(r, s(&["Anthropic", "the speech server at api.siliconflow.cn"]));
        // Local voice suppresses cloud STT recipient.
        let r_local = recipients_with_stt(
            "Anthropic",
            "claude-haiku-5-5",
            None,
            false,
            None,
            true,
            Some("the speech server at api.siliconflow.cn".into()),
        );
        assert_eq!(r_local, s(&["Anthropic"]));
    }

    #[test]
    fn custom_server_disclosure_respects_loopback_and_alias() {
        assert_eq!(custom_server(None, None), None);
        assert_eq!(custom_server(Some("http://127.0.0.1:8000/v1"), Some("Local")), None);
        assert_eq!(custom_server(Some("http://[::1]:8000/v1"), Some("Local")), None);
        assert_eq!(
            custom_server(Some("http://10.0.0.5:8080"), None),
            Some("the custom server at 10.0.0.5:8080".into())
        );
        assert_eq!(
            custom_server(Some("https://llm.corp.internal:443/v1"), Some("Corp Qwen")),
            Some("Corp Qwen (llm.corp.internal)".into())
        );
        assert_eq!(
            custom_server(Some("http://10.0.0.5:80/v1"), Some("Corp Qwen")),
            Some("Corp Qwen (10.0.0.5)".into())
        );
        assert_eq!(
            custom_server(Some("http://[2001:db8::1]:9000/v1"), None),
            Some("the custom server at [2001:db8::1]:9000".into())
        );
        // Changing port on the same host produces a distinct recipient so consent is re-checked.
        let r1 = recipients_with_custom(
            brain::CUSTOM_PROVIDER,
            "qwen-private",
            None,
            false,
            None,
            Some("http://10.0.0.5:8080"),
            Some("Lab Qwen"),
            true,
            None,
        );
        let r2 = recipients_with_custom(
            brain::CUSTOM_PROVIDER,
            "qwen-private",
            None,
            false,
            None,
            Some("http://10.0.0.5:9090"),
            Some("Lab Qwen"),
            true,
            None,
        );
        assert_eq!(r1, s(&["Lab Qwen (10.0.0.5:8080)"]));
        assert_eq!(r2, s(&["Lab Qwen (10.0.0.5:9090)"]));
        let mut consent = Consent::default();
        consent.accept(&r1);
        assert!(consent.covers(&r1));
        assert!(!consent.covers(&r2));
        // Alias matching a built-in provider still includes the real remote host:port.
        assert_eq!(
            custom_server(Some("http://10.0.0.5:8080"), Some("OpenAI")),
            Some("OpenAI (10.0.0.5:8080)".into())
        );
        let r_local = recipients_with_custom(
            brain::CUSTOM_PROVIDER,
            "qwen-private",
            None,
            false,
            None,
            Some("http://localhost:8000/v1"),
            Some("Local Qwen"),
            true,
            None,
        );
        assert!(r_local.is_empty());
    }

    #[test]
    fn websocket_speech_urls_disclose_host_and_non_default_ports() {
        assert_eq!(
            url_host_port("wss://speech.example.com:443/api-ws/v1/realtime"),
            Some("speech.example.com".into())
        );
        assert_eq!(
            url_host_port("wss://speech.example.com:8443/api-ws/v1/realtime"),
            Some("speech.example.com:8443".into())
        );
        assert_eq!(
            url_host_port("ws://10.0.0.5:80/api-ws/v1/realtime"),
            Some("10.0.0.5".into())
        );
        assert_eq!(
            cloud_stt_recipient(
                super::super::store::VoiceSttProvider::Qwen,
                "wss://dashscope.aliyuncs.com/api-ws/v1/realtime",
                false,
                true,
            ),
            Some("Alibaba Cloud".into())
        );
        assert_eq!(
            cloud_stt_recipient(
                super::super::store::VoiceSttProvider::Qwen,
                "wss://ws-demo.cn-beijing.maas.aliyuncs.com/api-ws/v1/realtime",
                false,
                true,
            ),
            Some("Alibaba Cloud".into())
        );
        assert_eq!(
            cloud_stt_recipient(
                super::super::store::VoiceSttProvider::Qwen,
                "wss://cn-beijing.maas.qianwenaiapi.com/api-ws/v1/realtime",
                false,
                true,
            ),
            Some("Alibaba Cloud".into())
        );
        assert_eq!(
            cloud_stt_recipient(
                super::super::store::VoiceSttProvider::OpenaiCompatible,
                "ws://10.0.0.5:8080/api-ws/v1/realtime",
                false,
                true,
            ),
            Some("the speech server at 10.0.0.5:8080".into())
        );
        assert_eq!(
            cloud_stt_recipient(
                super::super::store::VoiceSttProvider::OpenaiCompatible,
                "ws://127.0.0.1:8080/api-ws/v1/realtime",
                false,
                true,
            ),
            None
        );
    }

    #[test]
    fn custom_live_recipient_discloses_remote_host_and_omits_loopback() {
        assert_eq!(
            custom_live_recipient(
                Some("custom-realtime:openbmb/MiniCPM-o-4_5"),
                "ws://127.0.0.1:8091/v1/realtime?duplex=1"
            ),
            None
        );
        assert_eq!(
            custom_live_recipient(
                Some("custom-realtime:openbmb/MiniCPM-o-4_5"),
                "ws://192.168.1.50:8091/v1/realtime?duplex=1"
            ),
            Some("the Live server at 192.168.1.50:8091".into())
        );
        assert_eq!(
            custom_live_recipient(Some("gemini-live:gemini-4-live"), "ws://192.168.1.50:8091/v1"),
            None
        );

        let r = recipients_with_custom_live(
            "Local",
            "qwen3-vl:8b",
            Some("custom-realtime:openbmb/MiniCPM-o-4_5"),
            Some("ws://192.168.1.50:8091/v1/realtime"),
            false,
            Some("http://127.0.0.1:11434/v1"),
            None,
            None,
            false,
            None,
        );
        assert_eq!(r, vec!["the Live server at 192.168.1.50:8091"]);

        // Voice stays on this PC hides cloud/remote Live recipient (both custom and built-in).
        let r_local = recipients_with_custom_live(
            "Local",
            "qwen3-vl:8b",
            Some("custom-realtime:openbmb/MiniCPM-o-4_5"),
            Some("ws://192.168.1.50:8091/v1/realtime"),
            false,
            Some("http://127.0.0.1:11434/v1"),
            None,
            None,
            true,
            None,
        );
        assert!(r_local.is_empty());

        let r_local_builtin = recipients(
            "Local",
            "qwen3-vl:8b",
            Some("gemini-live:gemini-4-live"),
            false,
            Some("http://127.0.0.1:11434/v1"),
            true,
        );
        assert!(r_local_builtin.is_empty());

        // Known Alibaba / ByteDance voice hosts classify consistently for Custom Live too.
        assert_eq!(
            custom_live_recipient(
                Some("custom-realtime:qwen-omni"),
                "wss://cn-beijing.maas.qianwenaiapi.com/api-ws/v1/realtime"
            ),
            Some("Alibaba Cloud".into())
        );
        assert_eq!(
            custom_live_recipient(
                Some("custom-realtime:doubao"),
                "wss://ark.cn-beijing.volces.com/api/v3/realtime"
            ),
            Some("ByteDance".into())
        );

        // Windows UTF-8 BOM, single-quoted TOML keys, and whitespace-only env vars in base_url().
        let blank_env = |k: &str| (k == "FREEFALL_QWEN_BASE_URL").then(|| "   ".to_string());
        let bom_cfg = "\u{FEFF}[base_urls]\n'qwen' = 'https://dashscope-intl.aliyuncs.com/compatible-mode/v1'\n";
        assert_eq!(
            base_url("qwen", &blank_env, Some(bom_cfg)).as_deref(),
            Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1")
        );
        let padded_env = |k: &str| {
            (k == "FREEFALL_QWEN_BASE_URL")
                .then(|| "  https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1  ".to_string())
        };
        assert_eq!(
            base_url("qwen", &padded_env, Some(bom_cfg)).as_deref(),
            Some("https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1")
        );
        // Dotted key with spaces around dot and canonical IPv6-mapped IPv4 loopback.
        let none_env = |_: &str| None;
        assert_eq!(
            base_url("qwen", &none_env, Some("base_urls . 'qwen' = 'https://gw.example/v1'")).as_deref(),
            Some("https://gw.example/v1")
        );
        assert!(is_loopback("[::ffff:7f00:1]"));
        assert!(is_loopback("[0000::1]"));
        assert!(!is_loopback("[::ffff:c0a8:101]"));
    }
}
