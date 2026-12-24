//! Starting the local brain from the app, as the macOS app's
//! `BrainLaunch` does: the providers it offers, the `serve` command line,
//! the keys it hands over, the mode a session really gets, and what to tell
//! the user when the brain does not start. Pure, so it is tested anywhere;
//! the process itself lives in `win::gui::app`.

use freefall_client_core::protocol::Mode;

/// A provider the app offers, with the brain's vendor prefix and key name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Provider {
    /// Shown in the UI and saved in settings.json.
    pub name: &'static str,
    /// The brain's spec prefix.
    pub vendor: &'static str,
    /// The Credential Manager entry, which is also the environment variable.
    pub key_account: Option<&'static str>,
    pub default_model: &'static str,
    /// Where to get a key, in plain words.
    pub key_hint: &'static str,
}

impl Provider {
    /// Replays a fixed script without looking at the screen: dry run only.
    pub fn scripted(&self) -> bool {
        self.vendor == "fake"
    }
}

/// The provider name for the user's ChatGPT subscription via Codex CLI.
pub const CHATGPT_PROVIDER: &str = "ChatGPT plan";

/// The provider name for a user-configured private or self-hosted OpenAI-compatible model.
pub const CUSTOM_PROVIDER: &str = "Custom";

/// Credential Manager entry (and brain environment variable) for the Custom provider API key.
pub const CUSTOM_MODEL_KEY_ACCOUNT: &str = "CUSTOM_OPENAPI_KEY";

/// Maximum accepted length for a configured API or speech URL (matches Win32 EDIT `EM_SETLIMITTEXT`).
pub const MAX_URL_CHARS: usize = 512;

/// What Settings says when a configured URL exceeds [`MAX_URL_CHARS`].
pub const URL_TOO_LONG_RULE: &str = "URL is too long (maximum 512 characters).";

/// What Setup / Settings > Models says about a custom model API URL it refuses.
pub const CUSTOM_URL_RULE: &str = "Enter an http:// or https:// URL without a username, password, query or fragment.";

/// What Setup / Settings > Models says when a remote custom model URL uses cleartext http://.
pub const CUSTOM_URL_TLS_RULE: &str = "Use https:// for a remote API, or turn on Allow HTTP for private networks.";

/// The explainer shown next to the ChatGPT plan option.
pub const CHATGPT_EXPLAINER: &str = "Plans with your ChatGPT plan through the Codex CLI you signed in with. No API key; Freefall only runs the CLI and never reads your Codex sign-in.";

/// Default loopback Whisper server URL for "Voice stays on this PC".
pub const VOICE_LOCAL_URL: &str = "http://127.0.0.1:8178/v1";

/// Dedicated Credential Manager entry for the independent Cloud Speech API key.
/// Passed to the brain child process as `FREEFALL_STT_API_KEY`.
pub const VOICE_STT_KEY_ACCOUNT: &str = "FREEFALL_STT_API_KEY";

/// Vendor prefix for a self-hosted / private OpenAI-compatible Realtime server (e.g. vLLM-Omni).
pub const CUSTOM_LIVE_VENDOR: &str = "custom-realtime";

/// Sentinel stored in `Settings.live_provider` when Custom (OpenAI Realtime) is selected.
pub const CUSTOM_LIVE_SENTINEL: &str = "custom-realtime:";

/// Dedicated Credential Manager entry for the optional Custom Live Realtime API key.
/// Passed to the brain child process as `FREEFALL_LIVE_API_KEY`.
pub const LIVE_API_KEY_ACCOUNT: &str = "FREEFALL_LIVE_API_KEY";

/// What Settings > Voice says about a custom Live Realtime API URL it refuses.
pub const LIVE_URL_RULE: &str = "Enter an http://, https://, ws:// or wss:// URL without a username, password or fragment (optional ?duplex=1 or ?model=...).";

/// What Settings > Voice says when a remote custom Live Realtime URL uses cleartext http:// or ws://.
pub const LIVE_URL_TLS_RULE: &str =
    "Use https:// or wss:// for a remote Live server, or turn on Allow HTTP for private networks.";

/// What Settings > Voice says about a custom speech API URL it refuses.
pub const STT_URL_RULE: &str =
    "Enter an http://, https://, ws:// or wss:// URL without a username, password, query or fragment.";

/// What Settings > Voice says when a remote speech API URL uses cleartext http:// or ws://.
pub const STT_URL_TLS_RULE: &str =
    "Use https:// or wss:// for a remote speech API, or turn on Allow HTTP for private networks.";

/// Live voice models offered in Settings > Voice.
pub const LIVE_PROVIDERS: [(&str, &str); 5] = [
    ("gemini-live:gemini-4-live", "Gemini Live"),
    ("openai-realtime:gpt-realtime-2.1", "OpenAI Realtime"),
    ("qwen:qwen3.8-omni-flash-realtime", "Qwen Omni"),
    ("ark:doubao-seed-2-2-turbo-261215", "Doubao Seed"),
    (CUSTOM_LIVE_SENTINEL, "Custom (OpenAI Realtime)"),
];

/// True when a Live provider spec selects a custom OpenAI-compatible Realtime server.
pub fn is_custom_live_provider(spec: &str) -> bool {
    let vendor = spec.trim().split(':').next().unwrap_or("").to_ascii_lowercase();
    matches!(vendor.as_str(), "custom-realtime" | "openai-compatible")
}

/// Display label for a saved Live voice provider spec.
pub fn live_provider_label(spec: &str) -> &str {
    let trimmed = spec.trim();
    if is_custom_live_provider(trimmed) {
        return "Custom (OpenAI Realtime)";
    }
    LIVE_PROVIDERS
        .iter()
        .find(|(id, _)| id.eq_ignore_ascii_case(trimmed))
        .map(|(_, label)| *label)
        .unwrap_or_else(|| if trimmed.is_empty() { "Gemini Live" } else { trimmed })
}

/// Spoken languages offered in Settings > Voice (ISO 639-1; empty = auto-detect).
pub const VOICE_LANGUAGES: [(&str, &str); 13] = [
    ("", "Detect automatically"),
    ("en", "English"),
    ("zh", "Chinese"),
    ("es", "Spanish"),
    ("fr", "French"),
    ("de", "German"),
    ("pt", "Portuguese (Brazil)"),
    ("ar", "Arabic"),
    ("hi", "Hindi"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("ru", "Russian"),
    ("it", "Italian"),
];

/// How an on-device speech model runs and whether it needs downloading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalSpeechKind {
    /// ONNX model run on CPU via the brain's `local-stt` (`onnx-asr`) extra.
    Onnx,
    /// Safetensors model run via an optional local Python environment with `torch` + `qwen-asr`.
    QwenAsr,
    /// Built into Windows (zero download, zero extra runtime).
    BuiltIn,
}

/// On-device speech models managed by `freefall speech-model` or built into Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalSpeechModel {
    pub id: &'static str,
    pub name: &'static str,
    pub size: &'static str,
    pub note: &'static str,
    pub is_default: bool,
    pub kind: LocalSpeechKind,
}

impl LocalSpeechModel {
    pub const fn is_built_in(self) -> bool {
        matches!(self.kind, LocalSpeechKind::BuiltIn)
    }

    pub const fn needs_onnx_runtime(self) -> bool {
        matches!(self.kind, LocalSpeechKind::Onnx)
    }
}

pub const LOCAL_SPEECH_MODELS: [LocalSpeechModel; 8] = [
    LocalSpeechModel {
        id: "parakeet:v3",
        name: "Parakeet v3",
        size: "670 MB",
        note: "Fast, accurate, 25 European languages.",
        is_default: true,
        kind: LocalSpeechKind::Onnx,
    },
    LocalSpeechModel {
        id: "canary:180m-flash",
        name: "Canary 180M Flash",
        size: "580 MB",
        note: "Lightweight multilingual model (English, German, French, Spanish).",
        is_default: false,
        kind: LocalSpeechKind::Onnx,
    },
    LocalSpeechModel {
        id: "whisper:small",
        name: "Whisper Small",
        size: "250 MB",
        note: "Smallest download, 99 languages including Chinese.",
        is_default: false,
        kind: LocalSpeechKind::Onnx,
    },
    LocalSpeechModel {
        id: "whisper:medium",
        name: "Whisper Medium",
        size: "940 MB",
        note: "Balanced Chinese and multilingual accuracy on CPU.",
        is_default: false,
        kind: LocalSpeechKind::Onnx,
    },
    LocalSpeechModel {
        id: "whisper:turbo",
        name: "Whisper Turbo",
        size: "1.1 GB",
        note: "Best accuracy across 99 languages including Chinese.",
        is_default: false,
        kind: LocalSpeechKind::Onnx,
    },
    LocalSpeechModel {
        id: "qwen3-asr:0.6b",
        name: "Qwen3-ASR 0.6B",
        size: "1.8 GB",
        note: "Strong Chinese and dialects (needs optional PyTorch and qwen-asr runtime).",
        is_default: false,
        kind: LocalSpeechKind::QwenAsr,
    },
    LocalSpeechModel {
        id: "qwen3-asr:1.7b",
        name: "Qwen3-ASR 1.7B",
        size: "4.4 GB",
        note: "Highest Chinese and multilingual accuracy (needs optional PyTorch and qwen-asr runtime).",
        is_default: false,
        kind: LocalSpeechKind::QwenAsr,
    },
    LocalSpeechModel {
        id: "windows:zh-CN",
        name: "Windows Speech (zh-CN)",
        size: "Built-in",
        note: "Windows offline recognition, zero download, Chinese.",
        is_default: false,
        kind: LocalSpeechKind::BuiltIn,
    },
];

/// Status of the local Codex CLI sign-in (`codex login status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChatGptSignIn {
    #[default]
    Unchecked,
    Missing,
    ChatGpt,
    ApiKey,
    SignedOut,
    Unknown,
}

impl ChatGptSignIn {
    pub fn summary(self) -> &'static str {
        match self {
            ChatGptSignIn::Unchecked => "Checking for the Codex CLI",
            ChatGptSignIn::Missing => "Codex CLI not found. Install it, then run codex login in Terminal.",
            ChatGptSignIn::ChatGpt => "Codex CLI found, signed in with ChatGPT.",
            ChatGptSignIn::ApiKey => {
                "Codex is signed in with an API key, not a ChatGPT plan. Run codex login and pick ChatGPT."
            }
            ChatGptSignIn::SignedOut => "Codex CLI found but not signed in. Run codex login in Terminal.",
            ChatGptSignIn::Unknown => "Codex CLI found; could not tell if it is signed in.",
        }
    }

    pub fn usable(self) -> bool {
        self == ChatGptSignIn::ChatGpt
    }
}

/// Classify `codex login status` output into a category; raw output is never kept.
pub fn classify_codex_login(exit_code: i32, output: &str) -> ChatGptSignIn {
    let t = output.to_ascii_lowercase();
    if exit_code != 0 || t.contains("not logged in") {
        return ChatGptSignIn::SignedOut;
    }
    if t.contains("chatgpt") {
        return ChatGptSignIn::ChatGpt;
    }
    if t.contains("api key") {
        return ChatGptSignIn::ApiKey;
    }
    ChatGptSignIn::Unknown
}

/// Every provider the Windows app offers, including Qwen, Doubao, ChatGPT plan and Custom private models.
pub const PROVIDERS: [Provider; 11] = [
    Provider {
        name: "OpenRouter",
        vendor: "openrouter",
        key_account: Some("OPENROUTER_API_KEY"),
        default_model: "google/gemini-3.1-flash-lite",
        key_hint: "One key for many models: openrouter.ai/keys",
    },
    Provider {
        name: "OpenAI",
        vendor: "openai",
        key_account: Some("OPENAI_API_KEY"),
        default_model: "gpt-6-luna",
        key_hint: "platform.openai.com/api-keys",
    },
    Provider {
        name: "Anthropic",
        vendor: "anthropic",
        key_account: Some("ANTHROPIC_API_KEY"),
        default_model: "claude-haiku-5-5",
        key_hint: "console.anthropic.com/settings/keys",
    },
    Provider {
        name: "Gemini",
        vendor: "gemini",
        key_account: Some("GEMINI_API_KEY"),
        default_model: "gemini-3.1-flash-lite",
        key_hint: "aistudio.google.com/apikey",
    },
    Provider {
        name: "DeepSeek",
        vendor: "deepseek",
        key_account: Some("DEEPSEEK_API_KEY"),
        default_model: "deepseek-flash",
        key_hint: "platform.deepseek.com/api_keys",
    },
    Provider {
        name: "Qwen",
        vendor: "qwen",
        key_account: Some("DASHSCOPE_API_KEY"),
        default_model: "qwen3.7-flash",
        key_hint: "bailian.console.aliyun.com (DashScope)",
    },
    Provider {
        name: "Doubao",
        vendor: "ark",
        key_account: Some("ARK_API_KEY"),
        default_model: "doubao-seed-2-2-turbo-261215",
        key_hint: "console.volcengine.com/ark",
    },
    Provider {
        name: CUSTOM_PROVIDER,
        vendor: "openai-compatible",
        key_account: Some(CUSTOM_MODEL_KEY_ACCOUNT),
        default_model: "",
        key_hint: "Your private or self-hosted OpenAI-compatible server",
    },
    Provider {
        name: "Local",
        vendor: "ollama",
        key_account: None,
        default_model: "qwen2.5vl:7b",
        key_hint: "Runs on this PC with Ollama, no key needed",
    },
    Provider {
        name: CHATGPT_PROVIDER,
        vendor: "chatgpt",
        key_account: None,
        default_model: "default",
        key_hint: "Uses your own Codex CLI (codex login), no API key",
    },
    Provider {
        name: "Demo",
        vendor: "fake",
        key_account: None,
        default_model: "demo",
        key_hint: "A scripted model for a first look: no key, no network",
    },
];

/// True when `name` refers to the user-configured Custom private model provider.
pub fn is_custom_provider(name: &str) -> bool {
    name.eq_ignore_ascii_case(CUSTOM_PROVIDER)
}

/// Human-friendly display name for the active provider (custom alias when set).
pub fn provider_display_name<'a>(provider_name: &'a str, custom_alias: &'a str) -> &'a str {
    if is_custom_provider(provider_name) {
        let alias = custom_alias.trim();
        if !alias.is_empty() {
            return alias;
        }
    }
    provider(provider_name).name
}

/// The provider called `name` (any case), else the first one.
pub fn provider(name: &str) -> Provider {
    PROVIDERS
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
        .copied()
        .unwrap_or(PROVIDERS[0])
}

/// Every key the app can keep (Settings > Models > API keys).
pub fn key_accounts() -> Vec<&'static str> {
    let mut out: Vec<&'static str> = PROVIDERS.iter().filter_map(|p| p.key_account).collect();
    if !out.contains(&"GROQ_API_KEY") {
        out.push("GROQ_API_KEY");
    }
    out
}

/// "OpenRouter" + "google/gemini-3.1-flash-lite" -> "openrouter:google/gemini-3.1-flash-lite".
pub fn spec(provider_name: &str, model: &str) -> String {
    let p = provider(provider_name);
    let m = sanitize_model_name(model);
    format!("{}:{}", p.vendor, if m.is_empty() { p.default_model } else { &m })
}

/// The mode a session really gets. The Demo model is always a dry run (its
/// script would click and type blindly) or Guide (which never acts), and
/// Drive needs consent.
pub fn effective_mode(requested: Mode, provider_name: &str, drive_consent: bool) -> Mode {
    if provider(provider_name).scripted() {
        return if requested == Mode::Guide {
            Mode::Guide
        } else {
            Mode::DryRun
        };
    }
    if requested == Mode::Drive && !drive_consent {
        return Mode::Background;
    }
    requested
}

/// The keys handed to the brain the app starts: the selected provider's,
/// the Live model's key, and the OpenAI key, which the brain uses for
/// push-to-talk speech-to-text and the safety checker (it falls back to an
/// offline checker without one). Other saved keys stay in Credential Manager.
pub fn brain_key_accounts(provider_name: &str, live_provider: &str) -> Vec<&'static str> {
    let live_vendor = live_provider.split(':').next().unwrap_or("").to_ascii_lowercase();
    let live_key = match live_vendor.as_str() {
        "gemini-live" | "gemini" => Some("GEMINI_API_KEY"),
        "openai-realtime" | "realtime" | "openai" => Some("OPENAI_API_KEY"),
        "qwen" | "qwen-omni" | "dashscope" => Some("DASHSCOPE_API_KEY"),
        "ark" | "doubao" => Some("ARK_API_KEY"),
        _ => None,
    };
    let mut out = Vec::new();
    for a in [provider(provider_name).key_account, live_key, Some("OPENAI_API_KEY")]
        .into_iter()
        .flatten()
    {
        if !out.contains(&a) {
            out.push(a);
        }
    }
    out
}

/// Keys handed to the brain including optional independent Cloud Speech API and Custom Live credentials.
pub fn brain_key_accounts_with_voice(
    provider_name: &str,
    live_provider: &str,
    voice_local: bool,
    stt_provider: super::store::VoiceSttProvider,
    has_voice_key: bool,
) -> Vec<&'static str> {
    brain_key_accounts_with_voice_and_live(
        provider_name,
        live_provider,
        voice_local,
        stt_provider,
        has_voice_key,
        false,
    )
}

/// Single source of truth for the Credential Manager account required by a resolved
/// `--stt` spec (used by both `start_brain` and `Settings > Voice > Test mic`).
/// Local/offline/scripted STT passes ZERO cloud keys.
pub fn stt_key_account(stt_spec: Option<&str>, voice_local: bool, has_voice_key: bool) -> Option<&'static str> {
    if voice_local {
        return None;
    }
    let vendor = stt_spec
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.split(':').next().unwrap_or("").to_ascii_lowercase());
    if matches!(
        vendor.as_deref(),
        Some("whisper-local" | "windows" | "fake" | "parakeet" | "canary" | "whisper" | "qwen3-asr")
    ) {
        return None;
    }
    if has_voice_key {
        return Some(VOICE_STT_KEY_ACCOUNT);
    }
    match vendor.as_deref() {
        Some("qwen" | "dashscope") => Some("DASHSCOPE_API_KEY"),
        Some("ark" | "doubao") => Some("ARK_API_KEY"),
        Some("groq") => Some("GROQ_API_KEY"),
        Some("gemini") => Some("GEMINI_API_KEY"),
        Some("deepseek") => Some("DEEPSEEK_API_KEY"),
        Some("openai-compatible") => Some(CUSTOM_MODEL_KEY_ACCOUNT),
        Some("openai") | None => Some("OPENAI_API_KEY"),
        _ => None,
    }
}

/// Full key-account list including optional dedicated Cloud Speech API and Custom Live keys,
/// derived from the resolved `stt_spec` when provided (or `stt_provider` fallback).
/// Never passes cloud Live or cloud STT keys while `voice_local` is enabled.
pub fn brain_key_accounts_for_settings(
    provider_name: &str,
    live_provider: &str,
    voice_local: bool,
    stt_spec: Option<&str>,
    stt_provider: super::store::VoiceSttProvider,
    has_voice_key: bool,
    has_live_key: bool,
) -> Vec<&'static str> {
    // When voice stays on this PC, cloud Live is disabled: do not inject an unrelated cloud Live key.
    let mut out = brain_key_accounts(provider_name, if voice_local { "" } else { live_provider });
    if !voice_local && is_custom_live_provider(live_provider) {
        let account = if has_live_key {
            LIVE_API_KEY_ACCOUNT
        } else {
            CUSTOM_MODEL_KEY_ACCOUNT
        };
        if !out.contains(&account) {
            out.push(account);
        }
    }
    if !voice_local {
        let stt_account = if stt_spec.is_some() {
            stt_key_account(stt_spec, false, has_voice_key)
        } else if has_voice_key {
            Some(VOICE_STT_KEY_ACCOUNT)
        } else {
            match stt_provider {
                super::store::VoiceSttProvider::Qwen => Some("DASHSCOPE_API_KEY"),
                super::store::VoiceSttProvider::Doubao => Some("ARK_API_KEY"),
                super::store::VoiceSttProvider::Groq => Some("GROQ_API_KEY"),
                super::store::VoiceSttProvider::Gemini => Some("GEMINI_API_KEY"),
                super::store::VoiceSttProvider::Deepseek => Some("DEEPSEEK_API_KEY"),
                super::store::VoiceSttProvider::OpenaiCompatible => Some(CUSTOM_MODEL_KEY_ACCOUNT),
                super::store::VoiceSttProvider::Default => None,
            }
        };
        if let Some(a) = stt_account
            && !out.contains(&a)
        {
            out.push(a);
        }
    }
    out
}

/// Full key-account list including optional dedicated Custom Live API key (`FREEFALL_LIVE_API_KEY`).
pub fn brain_key_accounts_with_voice_and_live(
    provider_name: &str,
    live_provider: &str,
    voice_local: bool,
    stt_provider: super::store::VoiceSttProvider,
    has_voice_key: bool,
    has_live_key: bool,
) -> Vec<&'static str> {
    brain_key_accounts_for_settings(
        provider_name,
        live_provider,
        voice_local,
        None,
        stt_provider,
        has_voice_key,
        has_live_key,
    )
}

fn validate_url(
    value: &str,
    allow_ws: bool,
    allow_cleartext: bool,
    syntax_err: &'static str,
    tls_err: &'static str,
) -> Result<String, &'static str> {
    let v = value.trim();
    if v.is_empty() {
        return Ok(String::new());
    }
    if v.chars().count() > MAX_URL_CHARS {
        return Err(URL_TOO_LONG_RULE);
    }
    if !v.chars().all(|c| c.is_ascii_graphic()) || v.contains('#') || v.contains('?') || v.contains('\\') {
        return Err(syntax_err);
    }
    let Some((scheme, rest)) = v.split_once("://") else {
        return Err(syntax_err);
    };
    let canonical_scheme = if scheme.eq_ignore_ascii_case("https") {
        "https"
    } else if scheme.eq_ignore_ascii_case("http") {
        "http"
    } else if allow_ws && scheme.eq_ignore_ascii_case("wss") {
        "wss"
    } else if allow_ws && scheme.eq_ignore_ascii_case("ws") {
        "ws"
    } else {
        return Err(syntax_err);
    };
    let is_cleartext = matches!(canonical_scheme, "http" | "ws");
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(syntax_err);
    }
    let Some((host, port)) = split_host_port(authority) else {
        return Err(syntax_err);
    };
    let host_ok = if authority.starts_with('[') {
        host.parse::<std::net::Ipv6Addr>().is_ok()
    } else {
        !host.is_empty()
            && !host.contains([':', '[', ']'])
            && host != "."
            && !host.starts_with('.')
            && !host.contains("..")
            && !host.starts_with('-')
            && !host.ends_with('-')
    };
    if !host_ok || port.is_some_and(|p| !p.parse::<u16>().is_ok_and(|n| n > 0)) {
        return Err(syntax_err);
    }
    if is_cleartext && !super::disclosure::is_loopback(host) && !allow_cleartext {
        return Err(tls_err);
    }
    Ok(format!("{canonical_scheme}://{}", rest.trim_end_matches('/')))
}

/// Split an optional `?model=<id>` query parameter from a pasted speech API URL
/// (for example `wss://dashscope.aliyuncs.com/api-ws/v1/realtime?model=qwen-audio-3.1-realtime-flash`).
/// Only a single safe `model=<id>` parameter is accepted; any other query string
/// (such as `?api_key=...`) is rejected so credentials never enter settings.
pub fn split_stt_url_model(raw: &str) -> Result<(String, Option<String>), &'static str> {
    let v = raw.trim();
    if v.is_empty() {
        return Ok((String::new(), None));
    }
    if v.chars().count() > MAX_URL_CHARS {
        return Err(URL_TOO_LONG_RULE);
    }
    if v.contains('#') {
        return Err(STT_URL_RULE);
    }
    let Some((base, query)) = v.split_once('?') else {
        return Ok((v.to_string(), None));
    };
    if query.is_empty() || query.contains('&') || query.contains('?') {
        return Err(STT_URL_RULE);
    }
    let Some((key, val)) = query.split_once('=') else {
        return Err(STT_URL_RULE);
    };
    let decoded = val
        .replace("%2F", "/")
        .replace("%2f", "/")
        .replace("%3A", ":")
        .replace("%3a", ":");
    let ok_val = !decoded.is_empty()
        && decoded.len() <= 200
        && decoded
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'));
    if key != "model" || !ok_val {
        return Err(STT_URL_RULE);
    }
    Ok((base.to_string(), Some(sanitize_stt_model(&decoded))))
}

/// Split optional safe query parameters (`?model=<id>` and/or `?duplex=0|1|true|false`)
/// from a pasted Custom Live Realtime URL (for example `ws://127.0.0.1:8091/v1/realtime?duplex=1&model=openbmb/MiniCPM-o-4_5`).
/// Rejects any unknown or credential query parameters (such as `?api_key=...`) so secrets never enter settings.
pub fn split_live_url_model(raw: &str) -> Result<(String, Option<String>), &'static str> {
    let v = raw.trim();
    if v.is_empty() {
        return Ok((String::new(), None));
    }
    if v.chars().count() > MAX_URL_CHARS {
        return Err(URL_TOO_LONG_RULE);
    }
    if v.contains('#') {
        return Err(LIVE_URL_RULE);
    }
    let Some((base, query)) = v.split_once('?') else {
        return Ok((v.to_string(), None));
    };
    if query.is_empty() || query.contains('?') {
        return Err(LIVE_URL_RULE);
    }
    let mut extracted_model: Option<String> = None;
    let mut kept_duplex: Option<String> = None;
    for part in query.split('&') {
        let Some((key, val)) = part.split_once('=') else {
            return Err(LIVE_URL_RULE);
        };
        if key == "model" {
            let decoded = val
                .replace("%2F", "/")
                .replace("%2f", "/")
                .replace("%3A", ":")
                .replace("%3a", ":");
            let ok_val = !decoded.is_empty()
                && decoded.len() <= 200
                && decoded
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'));
            if !ok_val || extracted_model.is_some() {
                return Err(LIVE_URL_RULE);
            }
            extracted_model = Some(sanitize_stt_model(&decoded));
        } else if key == "duplex" {
            let low = val.to_ascii_lowercase();
            if !matches!(low.as_str(), "0" | "1" | "true" | "false") || kept_duplex.is_some() {
                return Err(LIVE_URL_RULE);
            }
            kept_duplex = Some(low);
        } else {
            return Err(LIVE_URL_RULE);
        }
    }
    let cleaned_url = match kept_duplex {
        Some(d) => format!("{base}?duplex={d}"),
        None => base.to_string(),
    };
    Ok((cleaned_url, extracted_model))
}

/// Validate a Custom Live Realtime API URL (`https://`, `wss://`, or `http://`/`ws://`
/// on loopback or when `allow_cleartext` is enabled), preserving an optional safe `?duplex=...` flag.
pub fn validate_live_url(value: &str, allow_cleartext: bool) -> Result<String, &'static str> {
    let v = value.trim();
    if v.is_empty() {
        return Ok(String::new());
    }
    let (clean_with_query, _) = split_live_url_model(v)?;
    let (base, query) = match clean_with_query.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (clean_with_query.as_str(), None),
    };
    let validated_base = validate_url(base, true, allow_cleartext, LIVE_URL_RULE, LIVE_URL_TLS_RULE)?;
    Ok(match query {
        Some(q) => format!("{validated_base}?{q}"),
        None => validated_base,
    })
}

/// True when `value` is a valid non-loopback cleartext Live URL (`http://` or `ws://`).
pub fn is_remote_cleartext_live_url(value: &str) -> bool {
    let Ok(clean) = validate_live_url(value, true) else {
        return false;
    };
    let Some((scheme, _)) = clean.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("ws") {
        return false;
    }
    super::disclosure::url_host(&clean).is_some_and(|h| !super::disclosure::is_loopback(h))
}

/// Validate a custom Cloud Speech API base URL (`https://...`, `wss://...`, or
/// `http://` / `ws://` on loopback only unless `allow_cleartext` is set).
/// Empty returns `Ok("")`.
pub fn validate_stt_url(value: &str, allow_cleartext: bool) -> Result<String, &'static str> {
    validate_url(value, true, allow_cleartext, STT_URL_RULE, STT_URL_TLS_RULE)
}

/// Validate a Custom private model API base URL (`https://...`, or `http://`
/// on loopback or when `allow_http` is enabled). Empty returns `Ok("")`.
pub fn validate_custom_model_url(value: &str, allow_http: bool) -> Result<String, &'static str> {
    validate_url(value, false, allow_http, CUSTOM_URL_RULE, CUSTOM_URL_TLS_RULE)
}

/// True when `value` is a valid non-loopback `http://` URL.
pub fn is_remote_http_url(value: &str) -> bool {
    let Ok(clean) = validate_custom_model_url(value, true) else {
        return false;
    };
    let Some((scheme, _)) = clean.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") {
        return false;
    }
    super::disclosure::url_host(&clean).is_some_and(|h| !super::disclosure::is_loopback(h))
}

/// True when `value` is a valid non-loopback cleartext speech URL (`http://` or `ws://`).
pub fn is_remote_cleartext_url(value: &str) -> bool {
    let Ok(clean) = validate_stt_url(value, true) else {
        return false;
    };
    let Some((scheme, _)) = clean.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("ws") {
        return false;
    }
    super::disclosure::url_host(&clean).is_some_and(|h| !super::disclosure::is_loopback(h))
}

/// Normalize a Custom OpenAI-compatible base URL for brain requests and key checks:
/// strips trailing slashes and accidental `/chat/completions`, and appends `/v1`
/// when only `scheme://host[:port]` was entered without an explicit path.
pub fn normalize_custom_model_url(value: &str) -> String {
    let trimmed = value.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    let mut s = if let Some((scheme, rest)) = trimmed.split_once("://") {
        format!("{}://{rest}", scheme.to_ascii_lowercase())
    } else {
        trimmed.to_string()
    };
    const SUFFIX: &str = "/chat/completions";
    if s.len() > SUFFIX.len() && s.as_bytes()[s.len() - SUFFIX.len()..].eq_ignore_ascii_case(SUFFIX.as_bytes()) {
        s.truncate(s.len() - SUFFIX.len());
        while s.ends_with('/') {
            s.pop();
        }
    }
    if let Some((_, rest)) = s.split_once("://")
        && !rest.contains('/')
    {
        s.push_str("/v1");
    }
    s
}

fn sanitize_line_text(value: &str, max_chars: usize) -> String {
    value
        .trim()
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}'
                )
        })
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Sanitize a custom Cloud Speech model id (trimmed, no control or invisible format chars).
pub fn sanitize_stt_model(value: &str) -> String {
    sanitize_line_text(value, 200)
}

/// Sanitize a Custom model display alias (trimmed, no control or invisible format chars).
pub fn sanitize_custom_alias(value: &str) -> String {
    sanitize_line_text(value, 80)
}

/// Sanitize a model id (trimmed, no control or invisible format chars).
pub fn sanitize_model_name(value: &str) -> String {
    sanitize_line_text(value, 200)
}

/// Sanitize a Custom model id (trimmed, no control or invisible format chars).
pub fn sanitize_custom_model_name(value: &str) -> String {
    sanitize_model_name(value)
}

/// Environment added for the brain the app starts: the saved keys (that
/// process only; never arguments, files or the WebSocket), the key names
/// (never values) so the brain can say where its key came from, and the
/// exit-with-app switch: the brain quits when the app's end of its stdin
/// closes, so a crashed app never leaves a brain with old keys behind.
pub fn child_environment(keys: &[(String, String)]) -> Vec<(String, String)> {
    let mut given: Vec<&(String, String)> = keys.iter().filter(|(_, v)| !v.is_empty()).collect();
    given.sort();
    let mut env: Vec<(String, String)> = given.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let names: Vec<&str> = given.iter().map(|(k, _)| k.as_str()).collect();
    env.push(("FREEFALL_APP_KEYS".into(), names.join(",")));
    env.push(("FREEFALL_EXIT_WITH_APP".into(), "1".into()));
    env.push(("PYTHONUNBUFFERED".into(), "1".into()));
    env
}

/// What the brain was started with, so a changed model or key restarts it.
/// Kept in memory only.
pub fn fingerprint(spec: &str, keys: &[(String, String)]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    spec.hash(&mut h);
    let mut given: Vec<&(String, String)> = keys.iter().filter(|(_, v)| !v.is_empty()).collect();
    given.sort();
    given.hash(&mut h);
    h.finish()
}

/// What a change of provider, model or key does to a running setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsChange {
    /// Nothing runs yet: the next task uses the new settings.
    Nothing,
    /// A brain someone else started: check it again (Demo = dry run applies per task).
    Reconnect,
    /// The brain the app started: stop it and start it again.
    Restart,
}

pub fn settings_change(brain_running: bool, connected: bool) -> SettingsChange {
    if brain_running {
        SettingsChange::Restart
    } else if connected {
        SettingsChange::Reconnect
    } else {
        SettingsChange::Nothing
    }
}

/// Plain words when the app talks to a brain it did not start: keys saved
/// in the app are not pushed to it.
pub fn external_brain_note(brain_url: &str, provider_name: &str, key_saved: bool) -> String {
    let p = provider(provider_name);
    let mut note = format!("Using the brain already running at {brain_url}.");
    if let (Some(account), true) = (p.key_account, key_saved) {
        note += &format!(
            " Your {} key is saved in Freefall, but this brain was started outside the app and uses its own environment ({account}).",
            p.name
        );
    }
    note
}

/// Take key values and common token shapes out of text shown in the UI.
pub fn redact(text: &str, secrets: &[String]) -> String {
    let mut t = text.to_string();
    let mut candidates: Vec<&str> = Vec::new();
    for s in secrets {
        if s.chars().count() >= 8 {
            candidates.push(s.as_str());
        }
        let trimmed = s.trim();
        if trimmed.len() != s.len() && trimmed.chars().count() >= 8 {
            candidates.push(trimmed);
        }
    }
    candidates.sort_by_key(|s| std::cmp::Reverse(s.len()));
    candidates.dedup();
    for s in candidates {
        t = t.replace(s, "[redacted]");
    }
    // sk-..., AIza... and Bearer tokens, without a regex engine.
    let mut out = String::with_capacity(t.len());
    let mut rest = t.as_str();
    while !rest.is_empty() {
        let token_at = |prefix: &str, min: usize| -> Option<usize> {
            let tail = rest.strip_prefix(prefix)?;
            let n = tail
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
                .count();
            (n >= min).then_some(prefix.len() + n)
        };
        let boundary = out.chars().last().is_none_or(|c| !c.is_ascii_alphanumeric());
        if boundary && let Some(n) = token_at("sk-", 8).or_else(|| token_at("AIza", 30)) {
            out.push_str("[redacted]");
            rest = &rest[n..];
            continue;
        }
        if boundary && rest.len() >= 7 && rest.is_char_boundary(7) && rest[..7].eq_ignore_ascii_case("bearer ") {
            let tail = &rest[7..];
            let n = tail
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || "._~+/=-".contains(*c))
                .count();
            if n >= 6 {
                out.push_str(&rest[..7]);
                out.push_str("[redacted]");
                rest = &tail[n..];
                continue;
            }
        }
        let c = rest.chars().next().unwrap_or(' ');
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// What Settings says about a brain address it does not accept.
pub const BRAIN_URL_RULE: &str =
    "Enter a ws:// address on this PC (127.0.0.1, localhost or [::1]) in Settings > Brain.";

/// A WebSocket address the app may connect to: ws:// on this PC (127.0.0.1,
/// localhost or [::1]) with a valid port, no user info, no fragment. The
/// client has no TLS stack and the transport refuses any other host, so a
/// remote address would send screenshots unencrypted: Settings refuses it.
pub fn valid_brain_url(value: &str) -> bool {
    valid_ws_url(value) && local_endpoint_of(value).is_some()
}

fn valid_ws_url(value: &str) -> bool {
    let v = value.trim();
    if v.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let Some((scheme, rest)) = v.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("ws") || v.contains('#') {
        return false;
    }
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let Some((host, port)) = split_host_port(authority) else {
        return false;
    };
    !host.is_empty() && port.is_none_or(|p| p.parse::<u16>().is_ok_and(|n| n > 0))
}

fn split_host_port(authority: &str) -> Option<(&str, Option<&str>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        // [::1]:8765
        let (h, tail) = rest.split_once(']')?;
        if tail.is_empty() {
            return Some((h, None));
        }
        return tail.strip_prefix(':').map(|p| (h, Some(p)));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) => Some((h, Some(p))),
        None => Some((authority, None)),
    }
}

/// Host and port when the brain URL points at this PC (the only case the
/// app starts a brain).
pub fn local_endpoint(url: &str) -> Option<(String, u16)> {
    if !valid_ws_url(url) {
        return None;
    }
    local_endpoint_of(url)
}

fn local_endpoint_of(url: &str) -> Option<(String, u16)> {
    let rest = url.trim().split_once("://")?.1;
    let (host, port) = split_host_port(rest.split(['/', '?']).next()?)?;
    let host = host.to_ascii_lowercase();
    if !matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    let host = if host == "localhost" {
        "127.0.0.1".to_string()
    } else {
        host
    };
    Some((host, port.and_then(|p| p.parse().ok()).unwrap_or(8765)))
}

/// The address of the brain the app started, with the literal host it
/// bound (127.0.0.1, not "localhost"), so the name cannot resolve to another
/// listener, such as one on [::1], that would relay the owner proof.
pub fn own_brain_url(url: &str) -> Option<String> {
    let (host, port) = local_endpoint(url)?;
    let rest = url.trim().split_once("://")?.1;
    let tail = &rest[rest.find(['/', '?']).unwrap_or(rest.len())..];
    let host = if host.contains(':') { format!("[{host}]") } else { host };
    Some(format!("ws://{host}:{port}{tail}"))
}

/// What the app says when another program holds the port of the brain it
/// would start. That program gets no session (as on the Mac).
pub fn foreign_listener_note(port: u16) -> String {
    format!(
        "Another program is using port {port}, so Freefall did not connect to it. Quit that program, or to use a brain you started yourself, turn off Start the brain automatically in Settings > Brain."
    )
}

/// What the app says when auto-start is on but the brain it started is not
/// there to prove itself; it opens no session then.
pub const OWN_BRAIN_MISSING: &str = "The brain Freefall started is not running, so Freefall did not connect. Retry, or to use a brain you started yourself, turn off Start the brain automatically in Settings > Brain.";

/// `serve` arguments for the brain the app starts.
pub fn serve_arguments(host: &str, port: u16, provider_spec: &str) -> Vec<String> {
    serve_arguments_with_voice(host, port, provider_spec, None, None)
}

/// Default decider override for a provider spec when the app launches its own
/// brain. Private/self-hosted Custom servers (`openai-compatible:`) and local
/// Ollama (`ollama:`) use the offline `local` checker so screenshots are not
/// sent to OpenAI's Decisions endpoint (and never stall on unreachable networks)
/// merely because an `OPENAI_API_KEY` happens to be saved for another provider.
pub fn default_decider_for_spec(provider_spec: &str) -> Option<&'static str> {
    let vendor = provider_spec.split(':').next().unwrap_or("").trim();
    if vendor.eq_ignore_ascii_case("openai-compatible") || vendor.eq_ignore_ascii_case("ollama") {
        Some("local")
    } else {
        None
    }
}

/// `serve` arguments including optional STT spec (`whisper-local` or on-device
/// speech model id) and ISO 639-1 speech language.
pub fn serve_arguments_with_voice(
    host: &str,
    port: u16,
    provider_spec: &str,
    stt: Option<&str>,
    stt_language: Option<&str>,
) -> Vec<String> {
    let mut args: Vec<String> = [
        "-m",
        "freefall.cli",
        "serve",
        "--host",
        host,
        "--port",
        &port.to_string(),
        "--provider",
        provider_spec,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if let Some(decider) = default_decider_for_spec(provider_spec) {
        args.push("--decider".into());
        args.push(decider.into());
    }
    if let Some(s) = stt.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--stt".into());
        args.push(s.into());
    }
    if let Some(l) = stt_language.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--stt-language".into());
        args.push(l.into());
    }
    args
}

pub const NOT_INSTALLED: &str =
    "Freefall could not find its brain. Put freefall-app.exe in the Freefall folder, next to its .venv.";

/// The tail of the brain's log, in one plain sentence. `bundled`: the
/// brain shipped with the app, so the fix is a fresh download.
pub fn explain(log_tail: &str, port: u16, bundled: bool) -> String {
    let t = log_tail;
    let missing = t.contains("No module named") || t.contains("ModuleNotFoundError");
    if bundled && (missing || t.contains("DLL load failed")) {
        return "Freefall's built-in brain is damaged. Download Freefall again and replace it.".into();
    }
    if missing {
        return "The brain's Python setup is incomplete. In the Freefall folder, run: uv sync".into();
    }
    if t.contains("already in use")
        || t.contains("Errno 10048")
        || t.contains("WinError 10048")
        || t.contains("only one usage of each socket address")
    {
        return format!("Port {port} is taken by another program. Quit it, or change the brain URL in Settings.");
    }
    if t.contains("requires a different Python") || t.contains("SyntaxError") {
        return "The brain needs Python 3.11 or newer. In the Freefall folder, run: uv sync".into();
    }
    if let Some(last) = t.lines().map(str::trim).rfind(|l| !l.is_empty()) {
        let short: String = last.chars().take(160).collect();
        return format!("The brain stopped: {short}");
    }
    "The brain did not start. See brain.log in Freefall's data folder (Settings > Privacy).".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn providers_and_specs_match_the_mac_app() {
        assert_eq!(provider("anthropic").name, "Anthropic");
        assert_eq!(provider("nope").name, "OpenRouter");
        assert_eq!(spec("OpenRouter", ""), "openrouter:google/gemini-3.1-flash-lite");
        assert_eq!(spec("Local", " llava "), "ollama:llava");
        assert_eq!(spec("Demo", "demo"), "fake:demo");
        assert_eq!(
            spec(CUSTOM_PROVIDER, "my-private-model"),
            "openai-compatible:my-private-model"
        );
        assert_eq!(key_accounts().len(), 9);
        assert!(key_accounts().contains(&CUSTOM_MODEL_KEY_ACCOUNT));
        assert!(key_accounts().contains(&"DASHSCOPE_API_KEY"));
        assert!(key_accounts().contains(&"ARK_API_KEY"));
        assert!(key_accounts().contains(&"GROQ_API_KEY"));
        assert!(PROVIDERS.iter().any(|p| p.vendor == "qwen"));
        assert!(PROVIDERS.iter().any(|p| p.vendor == "ark"));
        assert!(PROVIDERS.iter().any(|p| p.vendor == "chatgpt"));
        assert!(PROVIDERS.iter().any(|p| p.vendor == "openai-compatible"));
        assert_eq!(live_provider_label("qwen:qwen3.8-omni-flash-realtime"), "Qwen Omni");
        assert_eq!(live_provider_label("ark:doubao-seed-2-2-turbo-261215"), "Doubao Seed");
        assert_eq!(
            classify_codex_login(0, "Logged in using ChatGPT"),
            ChatGptSignIn::ChatGpt
        );
        assert_eq!(classify_codex_login(1, "Not logged in"), ChatGptSignIn::SignedOut);
    }

    #[test]
    fn the_demo_model_never_acts() {
        assert_eq!(effective_mode(Mode::Background, "Demo", false), Mode::DryRun);
        assert_eq!(effective_mode(Mode::Guide, "Demo", false), Mode::Guide);
        assert_eq!(effective_mode(Mode::Background, "OpenAI", false), Mode::Background);
        assert_eq!(effective_mode(Mode::Drive, "OpenAI", false), Mode::Background);
        assert_eq!(effective_mode(Mode::Drive, "OpenAI", true), Mode::Drive);
    }

    #[test]
    fn keys_for_the_brain() {
        assert_eq!(
            brain_key_accounts("Anthropic", "gemini-live:gemini-4-live"),
            ["ANTHROPIC_API_KEY", "GEMINI_API_KEY", "OPENAI_API_KEY"]
        );
        assert_eq!(
            brain_key_accounts("Anthropic", "qwen:qwen3.8-omni-flash-realtime"),
            ["ANTHROPIC_API_KEY", "DASHSCOPE_API_KEY", "OPENAI_API_KEY"]
        );
        assert_eq!(
            brain_key_accounts("Anthropic", "ark:doubao-seed-2-2-turbo-261215"),
            ["ANTHROPIC_API_KEY", "ARK_API_KEY", "OPENAI_API_KEY"]
        );
        assert_eq!(brain_key_accounts("OpenAI", ""), ["OPENAI_API_KEY"]);
        assert_eq!(brain_key_accounts("Demo", ""), ["OPENAI_API_KEY"]);
        let env = child_environment(&[
            ("OPENAI_API_KEY".into(), "".into()),
            ("ANTHROPIC_API_KEY".into(), "sk-ant".into()),
        ]);
        assert!(env.contains(&("ANTHROPIC_API_KEY".into(), "sk-ant".into())));
        assert!(!env.iter().any(|(k, _)| k == "OPENAI_API_KEY"));
        assert!(env.contains(&("FREEFALL_APP_KEYS".into(), "ANTHROPIC_API_KEY".into())));
        assert!(env.contains(&("FREEFALL_EXIT_WITH_APP".into(), "1".into())));
        let a = fingerprint("openai:x", &[("A".into(), "1".into())]);
        assert_eq!(
            a,
            fingerprint("openai:x", &[("A".into(), "1".into()), ("B".into(), "".into())])
        );
        assert_ne!(a, fingerprint("openai:x", &[("A".into(), "2".into())]));
        assert_ne!(a, fingerprint("openai:y", &[("A".into(), "1".into())]));
    }

    #[test]
    fn settings_changes() {
        assert_eq!(settings_change(true, true), SettingsChange::Restart);
        assert_eq!(settings_change(false, true), SettingsChange::Reconnect);
        assert_eq!(settings_change(false, false), SettingsChange::Nothing);
    }

    #[test]
    fn brain_urls() {
        assert!(valid_brain_url("ws://127.0.0.1:8765/ws"));
        // Only this PC: no TLS here, and the transport refuses other hosts.
        assert!(!valid_brain_url("wss://brain.example.com/ws"));
        assert!(!valid_brain_url("ws://brain.lan:8765/ws"));
        assert!(!valid_brain_url("ws://192.168.1.5:8765/ws"));
        assert!(!valid_brain_url("wss://127.0.0.1:8765/ws"));
        assert!(valid_brain_url("ws://localhost:8765/v1/session"));
        assert!(valid_brain_url("ws://[::1]:8765/v1/session"));
        assert_eq!(
            own_brain_url("ws://localhost:9000/v1/session").as_deref(),
            Some("ws://127.0.0.1:9000/v1/session")
        );
        assert_eq!(
            own_brain_url("ws://[::1]/v1/session").as_deref(),
            Some("ws://[::1]:8765/v1/session")
        );
        assert_eq!(own_brain_url("ws://brain.lan:8765/ws"), None);
        assert!(!valid_brain_url("http://127.0.0.1:8765"));
        assert!(!valid_brain_url("ws://:8765"));
        assert!(!valid_brain_url("ws://u:p@127.0.0.1/ws"));
        assert!(!valid_brain_url("ws://127.0.0.1:99999/ws"));
        assert!(!valid_brain_url("ws://[::1/ws"));
        assert!(!valid_brain_url("ws://[::1]extra/ws"));
        assert!(!valid_brain_url("ws://127.0.0.1:8765/ws bad"));
        assert!(valid_brain_url("ws://127.0.0.1:8765?token=1"));
        assert_eq!(
            local_endpoint("ws://localhost:9000/ws"),
            Some(("127.0.0.1".into(), 9000))
        );
        assert_eq!(local_endpoint("ws://127.0.0.1/ws"), Some(("127.0.0.1".into(), 8765)));
        assert_eq!(local_endpoint("ws://[::1]:8765/ws"), Some(("::1".into(), 8765)));
        assert_eq!(local_endpoint("ws://brain.lan:8765/ws"), None);
        assert_eq!(
            serve_arguments("127.0.0.1", 8765, "fake:demo")[3..],
            ["--host", "127.0.0.1", "--port", "8765", "--provider", "fake:demo"]
        );
        assert_eq!(
            serve_arguments("127.0.0.1", 8765, "openai-compatible:qwen3-vl-plus")[3..],
            [
                "--host",
                "127.0.0.1",
                "--port",
                "8765",
                "--provider",
                "openai-compatible:qwen3-vl-plus",
                "--decider",
                "local",
            ]
        );
        assert_eq!(
            serve_arguments("127.0.0.1", 8765, "ollama:qwen2.5vl:7b")[3..],
            [
                "--host",
                "127.0.0.1",
                "--port",
                "8765",
                "--provider",
                "ollama:qwen2.5vl:7b",
                "--decider",
                "local",
            ]
        );
    }

    #[test]
    fn notes_and_redaction() {
        assert_eq!(
            external_brain_note("ws://x/ws", "Anthropic", true),
            "Using the brain already running at ws://x/ws. Your Anthropic key is saved in Freefall, but this brain was started outside the app and uses its own environment (ANTHROPIC_API_KEY)."
        );
        assert_eq!(
            external_brain_note("ws://x/ws", "Local", true),
            "Using the brain already running at ws://x/ws."
        );
        let r = redact(
            "bad key sk-abcdefghijkl and Bearer abc.def-123 and bearer xyz987654 and mysecretvalue",
            &["mysecretvalue".into()],
        );
        assert_eq!(
            r,
            "bad key [redacted] and Bearer [redacted] and bearer [redacted] and [redacted]"
        );
        assert_eq!(redact("task-1234567890", &[]), "task-1234567890");
    }

    #[test]
    fn explains_the_log() {
        assert!(explain("ModuleNotFoundError: No module named 'x'", 8765, false).contains("uv sync"));
        assert!(explain("OSError: [WinError 10048] only one usage", 8765, false).starts_with("Port 8765"));
        assert_eq!(
            explain("a\nValueError: boom\n\n", 8765, false),
            "The brain stopped: ValueError: boom"
        );
        assert!(explain("", 8765, false).contains("brain.log"));
    }

    #[test]
    fn validates_cloud_stt_url_and_voice_keys() {
        assert_eq!(validate_stt_url("", false), Ok(String::new()));
        assert_eq!(
            validate_stt_url("  https://api.siliconflow.cn/v1/  ", false),
            Ok("https://api.siliconflow.cn/v1".into())
        );
        assert_eq!(
            validate_stt_url("http://127.0.0.1:8000/v1/", false),
            Ok("http://127.0.0.1:8000/v1".into())
        );
        assert_eq!(
            validate_stt_url("http://localhost:8178/v1", false),
            Ok("http://localhost:8178/v1".into())
        );
        assert_eq!(
            validate_stt_url("http://localhost./v1", false),
            Ok("http://localhost./v1".into())
        );
        assert_eq!(
            validate_stt_url("http://[::ffff:127.0.0.1]:8000/v1", false),
            Ok("http://[::ffff:127.0.0.1]:8000/v1".into())
        );
        // Remote cleartext HTTP rejected unless allow_cleartext is set.
        assert_eq!(
            validate_stt_url("http://api.siliconflow.cn/v1", false),
            Err(STT_URL_TLS_RULE)
        );
        assert_eq!(
            validate_stt_url("http://api.siliconflow.cn/v1", true),
            Ok("http://api.siliconflow.cn/v1".into())
        );
        // Credentials, query, fragment, backslash authority confusion, bare IPv6, non-http schemes rejected.
        assert_eq!(
            validate_stt_url("https://user:pass@example.com/v1", false),
            Err(STT_URL_RULE)
        );
        assert_eq!(
            validate_stt_url("https://evil.com\\@api.openai.com/v1", false),
            Err(STT_URL_RULE)
        );
        assert_eq!(validate_stt_url("https://::1/v1", false), Err(STT_URL_RULE));
        assert_eq!(validate_stt_url("https://2001:db8::1/v1", false), Err(STT_URL_RULE));
        // Invalid bracketed IPv6, empty/malformed host labels, fullwidth/zero-width Unicode rejected.
        assert_eq!(validate_stt_url("https://[not-ipv6]/v1", false), Err(STT_URL_RULE));
        assert_eq!(validate_stt_url("https://[]/v1", false), Err(STT_URL_RULE));
        assert_eq!(
            validate_stt_url("https://api..example.com/v1", false),
            Err(STT_URL_RULE)
        );
        assert_eq!(
            validate_stt_url("https://api.openai.com\u{200B}/v1", false),
            Err(STT_URL_RULE)
        );
        assert_eq!(
            validate_stt_url("https://api。openai。com/v1", false),
            Err(STT_URL_RULE)
        );
        assert_eq!(sanitize_stt_model("  \u{FEFF}whisper-1\u{200B}\n\t "), "whisper-1");
        assert_eq!(
            validate_stt_url("https://api.example.com/v1?key=abc", false),
            Err(STT_URL_RULE)
        );
        assert_eq!(
            validate_stt_url("https://api.example.com/v1#frag", false),
            Err(STT_URL_RULE)
        );
        // WebSocket speech URLs: wss:// always allowed, ws:// on loopback or with allow_cleartext.
        assert_eq!(
            validate_stt_url("WSS://dashscope.aliyuncs.com/api-ws/v1/realtime/", false),
            Ok("wss://dashscope.aliyuncs.com/api-ws/v1/realtime".into())
        );
        assert_eq!(
            validate_stt_url("ws://127.0.0.1:8000/v1/realtime/", false),
            Ok("ws://127.0.0.1:8000/v1/realtime".into())
        );
        assert_eq!(
            validate_stt_url("ws://10.0.0.5:8000/api-ws/v1/realtime", false),
            Err(STT_URL_TLS_RULE)
        );
        assert_eq!(
            validate_stt_url("ws://10.0.0.5:8000/api-ws/v1/realtime/", true),
            Ok("ws://10.0.0.5:8000/api-ws/v1/realtime".into())
        );
        assert!(is_remote_cleartext_url("ws://10.0.0.5:8000/api-ws/v1/realtime"));
        assert!(is_remote_cleartext_url("http://10.0.0.5:8000/v1"));
        assert!(!is_remote_cleartext_url("ws://127.0.0.1:8000/api-ws/v1/realtime"));
        assert!(!is_remote_cleartext_url(
            "wss://dashscope.aliyuncs.com/api-ws/v1/realtime"
        ));
        // Unsupported schemes and overly long URLs are rejected.
        assert_eq!(validate_stt_url("ftp://example.com/v1", false), Err(STT_URL_RULE));
        let overlong = format!("https://example.com/{}", "a".repeat(MAX_URL_CHARS));
        assert_eq!(validate_stt_url(&overlong, false), Err(URL_TOO_LONG_RULE));
        assert_eq!(validate_custom_model_url(&overlong, false), Err(URL_TOO_LONG_RULE));
        // Splitting optional `?model=<id>` from a pasted realtime URL while refusing other query keys.
        assert_eq!(
            split_stt_url_model("wss://dashscope.aliyuncs.com/api-ws/v1/realtime?model=qwen-audio-3.1-realtime-flash"),
            Ok((
                "wss://dashscope.aliyuncs.com/api-ws/v1/realtime".into(),
                Some("qwen-audio-3.1-realtime-flash".into()),
            ))
        );
        assert_eq!(
            split_stt_url_model("wss://dashscope.aliyuncs.com/api-ws/v1/realtime?model=a&api_key=sk-secret"),
            Err(STT_URL_RULE)
        );
        assert_eq!(
            split_stt_url_model("wss://dashscope.aliyuncs.com/api-ws/v1/realtime?api_key=sk-secret"),
            Err(STT_URL_RULE)
        );
        // Extracts ?model=... including percent-encoded %2F / %3A.
        assert_eq!(
            split_stt_url_model("https://api.example.com/v1?model=FunAudioLLM%2FSenseVoiceSmall"),
            Ok((
                "https://api.example.com/v1".into(),
                Some("FunAudioLLM/SenseVoiceSmall".into())
            ))
        );
        assert_eq!(split_stt_url_model(&overlong), Err(URL_TOO_LONG_RULE));
        assert_eq!(sanitize_stt_model("  whisper-1\n\t "), "whisper-1");

        // Voice keys handed to brain only when voice is not local.
        assert!(
            brain_key_accounts_with_voice(
                "Anthropic",
                "",
                false,
                super::super::store::VoiceSttProvider::Default,
                true
            )
            .contains(&VOICE_STT_KEY_ACCOUNT)
        );
        assert!(
            !brain_key_accounts_with_voice(
                "Anthropic",
                "",
                true,
                super::super::store::VoiceSttProvider::Default,
                true
            )
            .contains(&VOICE_STT_KEY_ACCOUNT)
        );
        assert!(
            brain_key_accounts_with_voice(
                "Anthropic",
                "",
                false,
                super::super::store::VoiceSttProvider::Gemini,
                false
            )
            .contains(&"GEMINI_API_KEY")
        );
        assert!(
            brain_key_accounts_with_voice(
                "Anthropic",
                "",
                false,
                super::super::store::VoiceSttProvider::Deepseek,
                false
            )
            .contains(&"DEEPSEEK_API_KEY")
        );
        assert!(
            brain_key_accounts_with_voice(
                "Anthropic",
                "",
                false,
                super::super::store::VoiceSttProvider::Qwen,
                false
            )
            .contains(&"DASHSCOPE_API_KEY")
        );
        assert!(
            brain_key_accounts_with_voice(
                "Anthropic",
                "",
                false,
                super::super::store::VoiceSttProvider::Doubao,
                false
            )
            .contains(&"ARK_API_KEY")
        );
        assert!(
            brain_key_accounts_with_voice(
                "Anthropic",
                "",
                false,
                super::super::store::VoiceSttProvider::Groq,
                false
            )
            .contains(&"GROQ_API_KEY")
        );
    }

    #[test]
    fn validates_and_normalizes_custom_model_urls() {
        assert_eq!(validate_custom_model_url("", false), Ok(String::new()));
        assert_eq!(
            validate_custom_model_url("https://api.example.com/v1/", false),
            Ok("https://api.example.com/v1".into())
        );
        assert_eq!(
            validate_custom_model_url("http://127.0.0.1:8000/", false),
            Ok("http://127.0.0.1:8000".into())
        );
        assert_eq!(
            validate_custom_model_url("http://10.0.0.5:8080", false),
            Err(CUSTOM_URL_TLS_RULE)
        );
        assert_eq!(
            validate_custom_model_url("http://10.0.0.5:8080/", true),
            Ok("http://10.0.0.5:8080".into())
        );
        assert_eq!(
            validate_custom_model_url("http://user:pass@10.0.0.5:8080", true),
            Err(CUSTOM_URL_RULE)
        );
        assert_eq!(
            validate_custom_model_url("http://10.0.0.5:", true),
            Err(CUSTOM_URL_RULE)
        );
        assert_eq!(
            validate_custom_model_url("http://10.0.0.5:0", true),
            Err(CUSTOM_URL_RULE)
        );
        assert_eq!(
            validate_custom_model_url("HTTPS://Api.Example.com/v1/", false),
            Ok("https://Api.Example.com/v1".into())
        );
        assert_eq!(
            validate_custom_model_url("HTTP://[::1]:8000/", false),
            Ok("http://[::1]:8000".into())
        );
        assert!(is_remote_http_url("http://10.0.0.5:8080"));
        assert!(!is_remote_http_url("http://127.0.0.1:8080"));
        assert!(!is_remote_http_url("http://[::1]:8000"));
        assert!(!is_remote_http_url("https://10.0.0.5:8080"));
        assert_eq!(
            normalize_custom_model_url("HTTP://10.0.0.5:8080"),
            "http://10.0.0.5:8080/v1"
        );
        assert_eq!(normalize_custom_model_url("http://[::1]:8000"), "http://[::1]:8000/v1");
        assert_eq!(
            normalize_custom_model_url("https://open.bigmodel.cn/api/paas/v4/"),
            "https://open.bigmodel.cn/api/paas/v4"
        );
        assert_eq!(
            normalize_custom_model_url("https://dashscope.aliyuncs.com/compatible-mode/v1"),
            "https://dashscope.aliyuncs.com/compatible-mode/v1"
        );
        assert_eq!(
            normalize_custom_model_url("http://10.0.0.5:8080/"),
            "http://10.0.0.5:8080/v1"
        );
        assert_eq!(
            normalize_custom_model_url("https://gw.example.com/api/v1/"),
            "https://gw.example.com/api/v1"
        );
        assert_eq!(
            normalize_custom_model_url("https://gw.example.com/v1/chat/completions"),
            "https://gw.example.com/v1"
        );
        assert_eq!(
            normalize_custom_model_url("http://10.0.0.5:8080/chat/completions"),
            "http://10.0.0.5:8080/v1"
        );
        assert_eq!(sanitize_custom_alias("  \u{FEFF}My Private LLM\r\n "), "My Private LLM");
        assert_eq!(
            provider_display_name(CUSTOM_PROVIDER, "My Private LLM"),
            "My Private LLM"
        );
        assert_eq!(provider_display_name(CUSTOM_PROVIDER, "  "), CUSTOM_PROVIDER);
        assert_eq!(provider_display_name("OpenAI", "Ignored"), "OpenAI");
        assert_eq!(
            brain_key_accounts(CUSTOM_PROVIDER, ""),
            [CUSTOM_MODEL_KEY_ACCOUNT, "OPENAI_API_KEY"]
        );
    }

    #[test]
    fn custom_live_realtime_url_validation_and_key_isolation() {
        assert!(is_custom_live_provider(CUSTOM_LIVE_SENTINEL));
        assert!(is_custom_live_provider("custom-realtime:openbmb/MiniCPM-o-4_5"));
        assert!(!is_custom_live_provider("gemini-live:gemini-4-live"));
        assert_eq!(
            live_provider_label("custom-realtime:openbmb/MiniCPM-o-4_5"),
            "Custom (OpenAI Realtime)"
        );

        // Extracts ?model=... (including percent-encoded %2F) while preserving safe ?duplex=1.
        assert_eq!(
            split_live_url_model("ws://127.0.0.1:8091/v1/realtime?duplex=1&model=openbmb%2FMiniCPM-o-4_5"),
            Ok((
                "ws://127.0.0.1:8091/v1/realtime?duplex=1".into(),
                Some("openbmb/MiniCPM-o-4_5".into())
            ))
        );
        // Rejects credential query params and fragments.
        assert!(split_live_url_model("ws://127.0.0.1:8091/v1/realtime?api_key=sk-secret").is_err());
        assert!(split_live_url_model("ws://127.0.0.1:8091/v1/realtime#frag").is_err());

        // Loopback ws:// allowed without allow_cleartext; remote ws:// requires allow_cleartext.
        assert_eq!(
            validate_live_url("WS://127.0.0.1:8091/v1/realtime/?duplex=1", false),
            Ok("ws://127.0.0.1:8091/v1/realtime?duplex=1".into())
        );
        assert_eq!(
            validate_live_url("ws://192.168.1.50:8091/v1/realtime?duplex=1", false),
            Err(LIVE_URL_TLS_RULE)
        );
        assert_eq!(
            validate_live_url("ws://192.168.1.50:8091/v1/realtime?duplex=1", true),
            Ok("ws://192.168.1.50:8091/v1/realtime?duplex=1".into())
        );
        assert!(is_remote_cleartext_live_url(
            "ws://192.168.1.50:8091/v1/realtime?duplex=1"
        ));
        assert!(!is_remote_cleartext_live_url(
            "ws://127.0.0.1:8091/v1/realtime?duplex=1"
        ));

        // Key isolation: dedicated FREEFALL_LIVE_API_KEY takes precedence, falls back to
        // CUSTOM_OPENAPI_KEY only when unset and voice_local is off, and stays absent when voice_local is on.
        let with_live_key = brain_key_accounts_with_voice_and_live(
            "Anthropic",
            "custom-realtime:openbmb/MiniCPM-o-4_5",
            false,
            super::super::store::VoiceSttProvider::Default,
            false,
            true,
        );
        assert!(with_live_key.contains(&LIVE_API_KEY_ACCOUNT));
        assert!(!with_live_key.contains(&CUSTOM_MODEL_KEY_ACCOUNT));

        let fallback_custom = brain_key_accounts_with_voice_and_live(
            "Anthropic",
            "custom-realtime:openbmb/MiniCPM-o-4_5",
            false,
            super::super::store::VoiceSttProvider::Default,
            false,
            false,
        );
        assert!(fallback_custom.contains(&CUSTOM_MODEL_KEY_ACCOUNT));
        assert!(!fallback_custom.contains(&LIVE_API_KEY_ACCOUNT));

        let local_voice = brain_key_accounts_with_voice_and_live(
            "Anthropic",
            "custom-realtime:openbmb/MiniCPM-o-4_5",
            true,
            super::super::store::VoiceSttProvider::Default,
            false,
            true,
        );
        assert!(!local_voice.contains(&LIVE_API_KEY_ACCOUNT));
        assert!(!local_voice.contains(&CUSTOM_MODEL_KEY_ACCOUNT));

        // Voice stays local must also omit unrelated built-in cloud Live provider keys.
        let local_with_gemini_live = brain_key_accounts_for_settings(
            "Anthropic",
            "gemini-live:gemini-4-live",
            true,
            Some("qwen3-asr:1.7b"),
            super::super::store::VoiceSttProvider::Qwen,
            true,
            false,
        );
        assert!(!local_with_gemini_live.contains(&"GEMINI_API_KEY"));
        assert!(!local_with_gemini_live.contains(&"DASHSCOPE_API_KEY"));
        assert!(!local_with_gemini_live.contains(&VOICE_STT_KEY_ACCOUNT));

        // OpenAI-compatible cloud STT without a dedicated STT key reuses CUSTOM_OPENAPI_KEY.
        assert_eq!(
            stt_key_account(Some("openai-compatible:FunAudioLLM/SenseVoiceSmall"), false, false),
            Some(CUSTOM_MODEL_KEY_ACCOUNT)
        );
        assert_eq!(
            stt_key_account(Some("openai-compatible:FunAudioLLM/SenseVoiceSmall"), false, true),
            Some(VOICE_STT_KEY_ACCOUNT)
        );
        assert_eq!(stt_key_account(Some("qwen3-asr:1.7b"), false, true), None);
        assert_eq!(stt_key_account(Some("windows:zh-CN"), false, true), None);
        assert_eq!(stt_key_account(Some("openai:whisper-1"), true, true), None);
        let oai_compat_stt = brain_key_accounts_for_settings(
            "Anthropic",
            "gemini-live:gemini-4-live",
            false,
            Some("openai-compatible:FunAudioLLM/SenseVoiceSmall"),
            super::super::store::VoiceSttProvider::Default,
            false,
            false,
        );
        assert!(oai_compat_stt.contains(&CUSTOM_MODEL_KEY_ACCOUNT));
        assert!(oai_compat_stt.contains(&"GEMINI_API_KEY"));
    }

    #[test]
    fn sanitize_model_name_and_longest_first_redaction() {
        assert_eq!(sanitize_model_name(" qwen3.8-flash\u{200B}\r\n "), "qwen3.8-flash");
        assert_eq!(spec("Qwen", " qwen3.8-flash\u{FEFF} "), "qwen:qwen3.8-flash");
        assert_eq!(spec("Qwen", " \u{200B} "), "qwen:qwen3.7-flash");

        // Longest-first redaction prevents a shorter substring secret from leaving prefix/suffix exposed,
        // and whitespace-padded secrets also redact their trimmed form.
        let secrets = vec![
            "secret12".to_string(),
            "prefix-secret12-suffix".to_string(),
            "  padded-token-99  ".to_string(),
        ];
        let out = redact("err: prefix-secret12-suffix and padded-token-99", &secrets);
        assert_eq!(out, "err: [redacted] and [redacted]");

        // Multi-byte UTF-8 URLs must never panic on char-boundary slicing during normalization.
        assert_eq!(
            normalize_custom_model_url("https://a.cn/中中中中中中"),
            "https://a.cn/中中中中中中"
        );
        assert_eq!(
            normalize_custom_model_url("https://a.cn/中文/chat/completions/"),
            "https://a.cn/中文"
        );
    }
}
