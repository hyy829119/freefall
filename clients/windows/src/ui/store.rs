//! What the app keeps between runs, in `%APPDATA%\Freefall`: settings
//! (consent, mode, companion) and the task history. Plain JSON; a missing
//! or unreadable file means defaults, never an error.

use std::path::{Path, PathBuf};

use freefall_client_core::protocol::Mode;
use serde::{Deserialize, Deserializer, Serialize};

use super::disclosure::Consent;
use super::model::{HISTORY_LIMIT, Record};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptureMode {
    #[default]
    Screen,
    App,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VoiceEngine {
    #[default]
    System,
    OpenAI,
}

/// Independent cloud speech-to-text API protocol in Settings > Voice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceSttProvider {
    /// Follow the brain's default (OpenAI / DeepSeek ASR / config.toml) unless
    /// a custom URL, model or independent key is configured.
    #[default]
    Default,
    Qwen,
    Doubao,
    OpenaiCompatible,
    Groq,
    Gemini,
    Deepseek,
}

impl VoiceSttProvider {
    pub const ALL: [VoiceSttProvider; 7] = [
        VoiceSttProvider::Default,
        VoiceSttProvider::Qwen,
        VoiceSttProvider::Doubao,
        VoiceSttProvider::OpenaiCompatible,
        VoiceSttProvider::Groq,
        VoiceSttProvider::Gemini,
        VoiceSttProvider::Deepseek,
    ];

    pub fn title(self) -> &'static str {
        match self {
            VoiceSttProvider::Default => "Default",
            VoiceSttProvider::Qwen => "Qwen",
            VoiceSttProvider::Doubao => "Doubao",
            VoiceSttProvider::OpenaiCompatible => "OpenAI-compatible",
            VoiceSttProvider::Groq => "Groq",
            VoiceSttProvider::Gemini => "Gemini",
            VoiceSttProvider::Deepseek => "DeepSeek",
        }
    }

    pub fn default_url(self) -> &'static str {
        match self {
            VoiceSttProvider::Default | VoiceSttProvider::OpenaiCompatible => "https://api.openai.com/v1",
            VoiceSttProvider::Qwen => "https://dashscope.aliyuncs.com/compatible-mode/v1",
            VoiceSttProvider::Doubao => "https://ark.cn-beijing.volces.com/api/v3",
            VoiceSttProvider::Groq => "https://api.groq.com/openai/v1",
            VoiceSttProvider::Gemini => "https://generativelanguage.googleapis.com/v1beta",
            VoiceSttProvider::Deepseek => "https://api.deepseek.com",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            VoiceSttProvider::Default | VoiceSttProvider::OpenaiCompatible => "gpt-4o-mini-transcribe",
            VoiceSttProvider::Qwen => "qwen3-asr-flash",
            VoiceSttProvider::Doubao => "doubao-seed-2-2-turbo-261215",
            VoiceSttProvider::Groq => "whisper-large-v3-turbo",
            VoiceSttProvider::Gemini => "gemini-3.5-flash-lite",
            VoiceSttProvider::Deepseek => "asr",
        }
    }

    /// True when switching from `self` to `other` keeps compatible URL/model conventions
    /// (same provider, or Default <-> OpenaiCompatible). Cross-vendor switches clear stale
    /// endpoints/models so a DashScope WebSocket URL is never sent to Groq/Doubao/Gemini.
    pub const fn shares_endpoint_family(self, other: Self) -> bool {
        matches!(
            (self, other),
            (
                VoiceSttProvider::Default,
                VoiceSttProvider::Default | VoiceSttProvider::OpenaiCompatible
            ) | (
                VoiceSttProvider::OpenaiCompatible,
                VoiceSttProvider::Default | VoiceSttProvider::OpenaiCompatible
            ) | (VoiceSttProvider::Qwen, VoiceSttProvider::Qwen)
                | (VoiceSttProvider::Doubao, VoiceSttProvider::Doubao)
                | (VoiceSttProvider::Groq, VoiceSttProvider::Groq)
                | (VoiceSttProvider::Gemini, VoiceSttProvider::Gemini)
                | (VoiceSttProvider::Deepseek, VoiceSttProvider::Deepseek)
        )
    }
}

/// Local file search engine used by `open "findfile <query>"` fast paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FileSearchEngine {
    #[default]
    Auto,
    Everything,
    Explorer,
    BuiltIn,
}

impl<'de> Deserialize<'de> for FileSearchEngine {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Option::<String>::deserialize(deserializer)?;
        Ok(match raw.as_deref().map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("everything") => FileSearchEngine::Everything,
            Some(s) if s.eq_ignore_ascii_case("explorer") => FileSearchEngine::Explorer,
            Some(s) if s.eq_ignore_ascii_case("builtin") || s.eq_ignore_ascii_case("built-in") => {
                FileSearchEngine::BuiltIn
            }
            _ => FileSearchEngine::Auto,
        })
    }
}

impl FileSearchEngine {
    pub const ALL: [FileSearchEngine; 4] = [
        FileSearchEngine::Auto,
        FileSearchEngine::Everything,
        FileSearchEngine::Explorer,
        FileSearchEngine::BuiltIn,
    ];

    pub fn title(self) -> &'static str {
        match self {
            FileSearchEngine::Auto => "Auto",
            FileSearchEngine::Everything => "Everything",
            FileSearchEngine::Explorer => "Explorer",
            FileSearchEngine::BuiltIn => "Built-in",
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            FileSearchEngine::Auto => 0,
            FileSearchEngine::Everything => 1,
            FileSearchEngine::Explorer => 2,
            FileSearchEngine::BuiltIn => 3,
        }
    }

    pub fn from_u8(n: u8) -> Self {
        match n {
            1 => FileSearchEngine::Everything,
            2 => FileSearchEngine::Explorer,
            3 => FileSearchEngine::BuiltIn,
            _ => FileSearchEngine::Auto,
        }
    }
}

/// Planner reasoning effort handed to the local brain via `FREEFALL_REASONING_EFFORT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    /// Leave unset so each provider's own default applies.
    #[default]
    Auto,
    /// Disable thinking for fastest planner replies (`reasoning_effort = "none"`).
    None,
    Low,
    Medium,
    High,
}

impl<'de> Deserialize<'de> for ReasoningEffort {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Option::<String>::deserialize(deserializer)?;
        Ok(match raw.as_deref().map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("none") => ReasoningEffort::None,
            Some(s) if s.eq_ignore_ascii_case("low") => ReasoningEffort::Low,
            Some(s) if s.eq_ignore_ascii_case("medium") => ReasoningEffort::Medium,
            Some(s) if s.eq_ignore_ascii_case("high") => ReasoningEffort::High,
            _ => ReasoningEffort::Auto,
        })
    }
}

impl ReasoningEffort {
    pub const ALL: [ReasoningEffort; 5] = [
        ReasoningEffort::Auto,
        ReasoningEffort::None,
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
    ];

    pub fn title(self) -> &'static str {
        match self {
            ReasoningEffort::Auto => "Auto",
            ReasoningEffort::None => "Off (Fast)",
            ReasoningEffort::Low => "Low",
            ReasoningEffort::Medium => "Medium",
            ReasoningEffort::High => "High",
        }
    }

    pub fn env_value(self) -> &'static str {
        match self {
            ReasoningEffort::Auto => "",
            ReasoningEffort::None => "none",
            ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High => "high",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CursorSpeed {
    Slow,
    #[default]
    Normal,
    Fast,
}

impl CursorSpeed {
    pub fn factor(self) -> f64 {
        match self {
            CursorSpeed::Slow => 0.65,
            CursorSpeed::Normal => 1.0,
            CursorSpeed::Fast => 1.6,
        }
    }
}

/// Which display full-screen capture targets in the Windows GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureDisplay {
    /// Automatically capture whichever monitor holds the mouse pointer when a run starts.
    #[default]
    AutoFollowCursor,
    /// Always capture Display 1 (primary monitor).
    Primary,
    /// Pin capture to a specific 1-based monitor number (`Display(2)` etc.).
    Display(u32),
}

impl CaptureDisplay {
    pub fn label(self) -> String {
        match self {
            CaptureDisplay::AutoFollowCursor => "Follow cursor".into(),
            CaptureDisplay::Primary => "Primary display".into(),
            CaptureDisplay::Display(n) => format!("Display {}", n.max(1)),
        }
    }

    pub fn next(self, monitor_count: usize) -> Self {
        let max_n = monitor_count.max(1) as u32;
        match self {
            CaptureDisplay::AutoFollowCursor => CaptureDisplay::Primary,
            CaptureDisplay::Primary => {
                if max_n >= 2 {
                    CaptureDisplay::Display(2)
                } else {
                    CaptureDisplay::AutoFollowCursor
                }
            }
            CaptureDisplay::Display(n) => {
                if n < max_n {
                    CaptureDisplay::Display(n + 1)
                } else {
                    CaptureDisplay::AutoFollowCursor
                }
            }
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PointerTolerance {
    Sensitive,
    #[default]
    Standard,
    Assistive,
}

impl PointerTolerance {
    pub fn title(self) -> &'static str {
        match self {
            PointerTolerance::Sensitive => "Sensitive",
            PointerTolerance::Standard => "Standard",
            PointerTolerance::Assistive => "Assistive",
        }
    }

    pub fn note(self) -> &'static str {
        match self {
            PointerTolerance::Sensitive => "Small mouse nudges stop Drive at once.",
            PointerTolerance::Standard => "Ignores accidental bump; deliberate movement stops Drive.",
            PointerTolerance::Assistive => "Allows wider pointer drift before taking over.",
        }
    }

    pub fn threshold_px(self) -> f64 {
        match self {
            PointerTolerance::Sensitive => 8.0,
            PointerTolerance::Standard => 24.0,
            PointerTolerance::Assistive => 64.0,
        }
    }

    pub fn to_rule(self) -> freefall_client_core::safety::PointerRule {
        match self {
            PointerTolerance::Sensitive => freefall_client_core::safety::PointerRule::Sensitive,
            PointerTolerance::Standard => freefall_client_core::safety::PointerRule::Standard,
            PointerTolerance::Assistive => freefall_client_core::safety::PointerRule::Assistive,
        }
    }
}

/// A saved keyboard shortcut (Win32 VK + MOD_* bitmask, stored as portable fields).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortcutSpec {
    /// Virtual-key code (e.g. `0x20` for Space).
    pub vk: u16,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

impl ShortcutSpec {
    pub const DEFAULT_TALK: ShortcutSpec = ShortcutSpec {
        vk: 0x20,
        ctrl: true,
        alt: false,
        shift: false,
        win: false,
    };
    pub const FALLBACK_TALK: ShortcutSpec = ShortcutSpec {
        vk: 0x20,
        ctrl: true,
        alt: false,
        shift: true,
        win: false,
    };
    pub const DEFAULT_OPEN: ShortcutSpec = ShortcutSpec {
        vk: 0x20,
        ctrl: true,
        alt: true,
        shift: false,
        win: false,
    };

    pub fn display(self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        if self.win {
            parts.push("Win");
        }
        let key = vk_label(self.vk);
        if parts.is_empty() {
            key
        } else {
            format!("{}+{key}", parts.join("+"))
        }
    }

    pub fn has_modifier(self) -> bool {
        self.ctrl || self.alt || self.shift || self.win
    }

    pub fn is_function_key(self) -> bool {
        (0x70..=0x87).contains(&self.vk)
    }
}

pub fn vk_label(vk: u16) -> String {
    match vk {
        0x20 => "Space".into(),
        0x0D => "Enter".into(),
        0x09 => "Tab".into(),
        0x08 => "Backspace".into(),
        0x1B => "Esc".into(),
        0x2E => "Delete".into(),
        0x24 => "Home".into(),
        0x23 => "End".into(),
        0x21 => "PageUp".into(),
        0x22 => "PageDown".into(),
        0x25 => "Left".into(),
        0x26 => "Up".into(),
        0x27 => "Right".into(),
        0x28 => "Down".into(),
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        0x30..=0x39 | 0x41..=0x5A => (vk as u8 as char).to_string(),
        0xBA => ";".into(),
        0xBB => "=".into(),
        0xBC => ",".into(),
        0xBD => "-".into(),
        0xBE => ".".into(),
        0xBF => "/".into(),
        0xC0 => "`".into(),
        0xDB => "[".into(),
        0xDC => "\\".into(),
        0xDD => "]".into(),
        0xDE => "'".into(),
        _ => format!("Key {vk}"),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The plain flag an earlier version kept for its first-run card; read
    /// once into `disclosure` and never written again.
    #[serde(skip_serializing)]
    pub consent: bool,
    /// The companies named in the disclosure the user accepted.
    pub disclosure: Consent,
    /// The first-run window was finished.
    pub onboarded: bool,
    /// Where an unfinished first run left off (`onboarding::Step::key`).
    pub onboarding_step: Option<String>,
    /// The planner, as `brain::PROVIDERS` names it, and its model id.
    pub provider: String,
    pub model: String,
    /// Custom / private OpenAI-compatible API base URL (e.g. `https://api.example.com/v1`).
    pub custom_model_url: String,
    /// User-friendly display alias for the custom private model.
    pub custom_model_alias: String,
    /// Remembered model id for the Custom provider, preserved across provider switches.
    pub custom_model_name: String,
    /// Explicitly allow unencrypted `http://` for a remote Custom model URL on private networks.
    pub custom_allow_http: bool,
    pub mode: Mode,
    /// Drive mode uses your real mouse and keyboard; opt-in via Settings > Safety.
    pub drive_consent: bool,
    /// Let user mouse/keyboard input interrupt a running Drive or Dry-run task
    /// (Esc twice always stops everything regardless of this setting).
    pub interrupt_on_input: bool,
    /// Ask before sending, deleting, paying or entering a password.
    pub confirm_risky: bool,
    /// Seconds a confirmation pill waits before auto-cancelling (1..=10).
    pub countdown: u8,
    /// How much pointer movement counts as user takeover in Drive / Dry-run.
    pub pointer_tolerance: PointerTolerance,
    /// Step settling speed: 0.0 (Careful), 0.5 (Normal), 1.0 (Fast).
    pub speed: f32,
    /// Show the Drop beside the pointer.
    pub show_companion: bool,
    /// Show the top-center floating control bar (quick GUI + screen switcher).
    #[serde(default = "default_true")]
    pub show_top_bar: bool,
    /// Collapse the top-center control bar into a compact mini notch.
    #[serde(default)]
    pub top_bar_collapsed: bool,
    /// The Drop follows the pointer when idle (else it stays where it is).
    pub follow_pointer: bool,
    /// Smoothly glide the real OS pointer between targets in Drive mode.
    pub smooth_pointer: bool,
    /// Let Freefall draw annotations and answer cards on screen.
    pub drawing_on: bool,
    /// Include drawings in screenshots so the model can verify them (never in Private mode).
    pub drawings_visible: bool,
    /// Companion flight animation speed.
    pub cursor_speed: CursorSpeed,
    /// Include Freefall's popover and companion in screenshots.
    pub let_model_see_freefall: bool,
    /// Show non-intrusive click ripples / drag trails on the Direct2D overlay
    /// (excluded from screen capture so screenshots stay untouched).
    #[serde(default = "default_true")]
    pub action_feedback: bool,
    /// Which monitor full-screen capture targets (`AutoFollowCursor` / `Primary` / `Display(N)`).
    #[serde(default)]
    pub capture_display: CaptureDisplay,
    /// Whole screen vs Private mode (one app only).
    pub capture_mode: CaptureMode,
    /// App executable/title picked for Private mode.
    pub private_app: String,
    /// Remember recent tasks and stated preferences locally.
    pub memory_enabled: bool,
    /// Speech-to-text stays on this PC (local Whisper server or on-device model).
    pub voice_local: bool,
    /// Allow continuous hands-free Live voice using an on-device speech model
    /// (opt-in, off by default; keeps all voice audio on this PC).
    #[serde(default)]
    pub local_live_voice: bool,
    /// Spoken language ISO 639-1 code (empty = auto-detect).
    pub voice_language: String,
    /// On-device speech model id (`parakeet:v3`, etc.), empty = cloud.
    pub speech_model: String,
    /// Independent cloud speech-to-text protocol (Default = follow brain default unless customized).
    pub voice_stt_provider: VoiceSttProvider,
    /// Optional custom base URL for cloud speech-to-text (e.g. `https://api.siliconflow.cn/v1`).
    pub voice_stt_url: String,
    /// Optional custom model id for cloud speech-to-text (e.g. `whisper-1`).
    pub voice_stt_model: String,
    /// Explicitly allow unencrypted `http://` for a remote Cloud Speech API URL on private networks.
    pub voice_stt_allow_http: bool,
    /// Selected microphone name (None = system default).
    pub microphone: Option<String>,
    /// Cancel speaker playback echo (WASAPI loopback + NLMS AEC) and enable voice barge-in.
    pub echo_cancel: bool,
    /// Opt-in: mix desktop playback audio (WASAPI loopback) into Live voice sessions
    /// so the model can hear meetings, videos, or app alerts (off by default).
    #[serde(default)]
    pub share_system_audio: bool,
    /// Opt-in: zero-cloud offline wake phrase gating during continuous local voice standby
    /// ("你好 Freefall" / "Hey Freefall" to wake, "停止 Freefall" / "Stop Freefall" to stop).
    #[serde(default)]
    pub wake_word_enabled: bool,
    /// Optional custom comma-separated wake phrases added to the built-in defaults.
    #[serde(default)]
    pub wake_phrase: String,
    /// Automatically recover local brain crashes and sleep/resume disconnects with bounded backoff.
    #[serde(default = "default_true")]
    pub auto_reconnect_brain: bool,
    /// Speak replies out loud (opt-in, off by default).
    pub voice_on: bool,
    /// Spoken reply voice engine: on-device Windows SAPI or OpenAI cloud.
    pub voice_engine: VoiceEngine,
    /// Specific voice name (empty = default).
    pub voice_name: String,
    /// Spoken reply rate (0.0..=1.0, 0.5 = normal).
    pub voice_rate: f32,
    /// Live mode model spec (`gemini-live:gemini-4-live` default).
    pub live_provider: String,
    /// Optional custom base URL for Custom (OpenAI Realtime) Live mode (e.g. `ws://127.0.0.1:8091/v1/realtime`).
    #[serde(default)]
    pub live_url: String,
    /// Model id for Custom (OpenAI Realtime) Live mode (e.g. `openbmb/MiniCPM-o-4_5`).
    #[serde(default)]
    pub live_model: String,
    /// Explicitly allow unencrypted `http://` or `ws://` for a remote Custom Live server on private networks.
    #[serde(default)]
    pub live_allow_http: bool,
    /// Opt-in daily signed release check.
    pub update_daily: bool,
    /// Start the brain when nothing answers at the brain URL.
    pub start_brain: bool,
    pub brain: String,
    /// Custom global shortcuts (None = platform default).
    pub talk_shortcut: Option<ShortcutSpec>,
    pub open_shortcut: Option<ShortcutSpec>,
    pub stop_shortcut: Option<ShortcutSpec>,
    /// The interface language; Chinese unless the user picks English.
    pub language: super::i18n::Lang,
    /// Interface theme mode: follow Windows, pure white (Light), or Dark.
    pub theme: super::theme::ThemeMode,
    /// Local file search engine for fast-path file searches.
    pub file_search: FileSearchEngine,
    /// Windows built-in WinRT OCR grounding supplementing sparse UIA element tables.
    pub ocr_assist: bool,
    /// Model reasoning/thinking effort sent to the brain (`FREEFALL_REASONING_EFFORT`).
    pub reasoning_effort: ReasoningEffort,
    /// Adaptive reasoning: fast by default, escalates on risky/confirmed turns.
    pub adaptive_reasoning: bool,
    /// Optional local GUI visual grounding model id (`holo3.1:4b`, `ui-tars:1.5-7b`,
    /// `openskydive:9b`). Empty = Off (planner model alone, zero VRAM/download).
    #[serde(default)]
    pub grounding_model: String,
    /// Optional 2-stage high-res crop refinement when a grounding model is enabled.
    #[serde(default)]
    pub grounding_refine: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            consent: false,
            disclosure: Consent::default(),
            onboarded: false,
            onboarding_step: None,
            provider: "OpenAI".into(),
            model: "gpt-6-luna".into(),
            custom_model_url: String::new(),
            custom_model_alias: String::new(),
            custom_model_name: String::new(),
            custom_allow_http: false,
            mode: Mode::Background,
            drive_consent: false,
            interrupt_on_input: true,
            confirm_risky: true,
            countdown: 3,
            pointer_tolerance: PointerTolerance::Standard,
            speed: 0.5,
            show_companion: true,
            show_top_bar: true,
            top_bar_collapsed: false,
            follow_pointer: true,
            smooth_pointer: true,
            drawing_on: true,
            drawings_visible: true,
            cursor_speed: CursorSpeed::Normal,
            let_model_see_freefall: false,
            action_feedback: true,
            capture_display: CaptureDisplay::AutoFollowCursor,
            capture_mode: CaptureMode::Screen,
            private_app: String::new(),
            memory_enabled: true,
            voice_local: false,
            local_live_voice: false,
            voice_language: String::new(),
            speech_model: String::new(),
            voice_stt_provider: VoiceSttProvider::Default,
            voice_stt_url: String::new(),
            voice_stt_model: String::new(),
            voice_stt_allow_http: false,
            microphone: None,
            echo_cancel: true,
            share_system_audio: false,
            wake_word_enabled: false,
            wake_phrase: String::new(),
            auto_reconnect_brain: true,
            voice_on: false,
            voice_engine: VoiceEngine::System,
            voice_name: String::new(),
            voice_rate: 0.5,
            live_provider: "gemini-live:gemini-4-live".into(),
            live_url: String::new(),
            live_model: String::new(),
            live_allow_http: false,
            update_daily: false,
            start_brain: true,
            brain: freefall_client_core::protocol::DEFAULT_BRAIN_URL.to_string(),
            talk_shortcut: None,
            open_shortcut: None,
            stop_shortcut: None,
            language: super::i18n::Lang::Zh,
            theme: super::theme::ThemeMode::System,
            file_search: FileSearchEngine::Auto,
            ocr_assist: true,
            reasoning_effort: ReasoningEffort::Auto,
            adaptive_reasoning: false,
            grounding_model: String::new(),
            grounding_refine: false,
        }
    }
}

impl Settings {
    pub fn sanitized(mut self) -> Settings {
        if self.mode == Mode::Drive && !self.drive_consent {
            self.mode = Mode::Background;
        }
        self.countdown = self.countdown.clamp(1, 10);
        if !self.speed.is_finite() {
            self.speed = 0.5;
        }
        self.speed = self.speed.clamp(0.0, 1.0);
        if !self.voice_rate.is_finite() {
            self.voice_rate = 0.5;
        }
        self.voice_rate = self.voice_rate.clamp(0.0, 1.0);
        if self.consent && self.disclosure.accepted.is_none() {
            // That card named no company: it covers a setup that sends nothing.
            self.disclosure = Consent::from_legacy(true, &[]);
        }
        self.consent = false;
        // A provider this version does not offer (or a typo) falls back to the default.
        let p = super::brain::provider(&self.provider);
        if !p.name.eq_ignore_ascii_case(&self.provider) {
            self.provider = Settings::default().provider;
            self.model = Settings::default().model;
        } else {
            self.provider = p.name.to_string();
        }
        let allow_cleartext = std::env::var("FREEFALL_ALLOW_CLEARTEXT_BASE_URL").is_ok_and(|v| v == "1");
        self.voice_stt_model = super::brain::sanitize_stt_model(&self.voice_stt_model);
        if let Ok((base, extracted_model)) = super::brain::split_stt_url_model(&self.voice_stt_url) {
            self.voice_stt_url =
                super::brain::validate_stt_url(&base, self.voice_stt_allow_http || allow_cleartext).unwrap_or_default();
            if self.voice_stt_model.is_empty()
                && !self.voice_stt_url.is_empty()
                && let Some(m) = extracted_model
            {
                self.voice_stt_model = m;
            }
        } else {
            self.voice_stt_url.clear();
        }
        self.custom_model_url =
            super::brain::validate_custom_model_url(&self.custom_model_url, self.custom_allow_http || allow_cleartext)
                .unwrap_or_default();
        self.custom_model_alias = super::brain::sanitize_custom_alias(&self.custom_model_alias);
        self.custom_model_name = super::brain::sanitize_custom_model_name(&self.custom_model_name);
        self.speech_model = sanitize_speech_model(&self.speech_model);
        self.grounding_model = sanitize_grounding_model(&self.grounding_model);
        self.wake_phrase = sanitize_single_line(&self.wake_phrase, 200);
        self.private_app = sanitize_single_line(&self.private_app, 200);
        self.talk_shortcut = sanitize_shortcut(self.talk_shortcut);
        self.open_shortcut = sanitize_shortcut(self.open_shortcut);
        self.stop_shortcut = sanitize_shortcut(self.stop_shortcut);
        self.live_model = super::brain::sanitize_stt_model(&self.live_model);
        if let Ok((base, extracted_model)) = super::brain::split_live_url_model(&self.live_url) {
            self.live_url =
                super::brain::validate_live_url(&base, self.live_allow_http || allow_cleartext).unwrap_or_default();
            if self.live_model.is_empty()
                && !self.live_url.is_empty()
                && let Some(m) = extracted_model
            {
                self.live_model = m;
            }
        } else {
            self.live_url.clear();
        }
        if super::brain::is_custom_live_provider(&self.live_provider) {
            if self.live_model.is_empty()
                && let Some((_, embedded)) = self.live_provider.trim().split_once(':')
            {
                let clean = super::brain::sanitize_stt_model(embedded);
                if !clean.is_empty() {
                    self.live_model = clean;
                }
            }
            self.live_provider = super::brain::CUSTOM_LIVE_SENTINEL.to_string();
        }
        if super::brain::is_custom_provider(&self.provider) {
            let clean_model = super::brain::sanitize_custom_model_name(&self.model);
            if clean_model.is_empty() && !self.custom_model_name.is_empty() {
                self.model = self.custom_model_name.clone();
            } else {
                self.custom_model_name = clean_model.clone();
                self.model = clean_model;
            }
        } else {
            let clean_model = super::brain::sanitize_model_name(&self.model);
            self.model = if clean_model.is_empty() {
                super::brain::provider(&self.provider).default_model.to_string()
            } else {
                clean_model
            };
        }
        let clean_brain = self.brain.trim();
        self.brain = if clean_brain.is_empty() {
            freefall_client_core::protocol::DEFAULT_BRAIN_URL.to_string()
        } else {
            clean_brain.to_string()
        };
        self
    }

    /// Active model id for the Custom provider.
    pub fn effective_custom_model(&self) -> &str {
        let name = self.custom_model_name.trim();
        if !name.is_empty() {
            name
        } else if super::brain::is_custom_provider(&self.provider) {
            self.model.trim()
        } else {
            ""
        }
    }

    /// Normalized Custom API base URL ready for the brain and key checks (empty if unset).
    pub fn effective_custom_url(&self) -> String {
        super::brain::normalize_custom_model_url(&self.custom_model_url)
    }

    /// True when the Custom provider has both a valid base URL and a model name.
    pub fn custom_model_ready(&self) -> bool {
        !self.custom_model_url.trim().is_empty() && !self.effective_custom_model().is_empty()
    }

    /// True if any on-device speech mode is enabled (local Whisper server or installed model).
    pub fn voice_stays_local(&self) -> bool {
        self.voice_local || !self.speech_model.trim().is_empty()
    }

    /// True when continuous hands-free Live voice is enabled on top of local speech
    /// (all voice audio stays on this PC; never contacts a cloud Live provider).
    pub fn local_live_ready(&self) -> bool {
        self.local_live_voice && self.voice_stays_local()
    }

    /// True when offline wake-phrase gating should actually be armed on the brain.
    /// Scoped strictly to local Live mode so normal push-to-talk / cloud voice are
    /// never silently dropped waiting for a wake phrase.
    pub fn wake_word_active(&self) -> bool {
        self.wake_word_enabled && self.local_live_ready()
    }

    /// Effective `--stt-language` passed to the brain and mic test.
    ///
    /// Explicit `voice_language` always wins. When left on Auto (`""`) with a local
    /// Qwen3-ASR model on a Chinese UI (`language == "zh"`), default to `"zh"` so
    /// 52-language auto-detection does not misclassify short Mandarin commands as
    /// Russian or another unrelated script (Qwen3-ASR Chinese mode remains natively
    /// code-switching friendly for English app names such as WPS, Chrome, and Edge).
    pub fn effective_voice_language(&self) -> Option<&str> {
        let explicit = self.voice_language.trim();
        if !explicit.is_empty() {
            return Some(explicit);
        }
        if self.voice_stays_local()
            && self.speech_model.trim().starts_with("qwen3-asr:")
            && self.language == super::i18n::Lang::Zh
        {
            return Some("zh");
        }
        None
    }

    /// The `--stt` value for the brain, if local STT is selected.
    pub fn stt_spec(&self) -> Option<&str> {
        if !self.speech_model.trim().is_empty() {
            Some(self.speech_model.trim())
        } else if self.voice_local {
            Some("whisper-local")
        } else {
            None
        }
    }

    /// True when Live voice is set to Custom (OpenAI Realtime).
    pub fn is_custom_live(&self) -> bool {
        super::brain::is_custom_live_provider(&self.live_provider)
    }

    /// Effective Live provider spec sent to the brain (`live.start` and `FREEFALL_LIVE_PROVIDER`).
    pub fn effective_live_provider(&self) -> String {
        if self.is_custom_live() {
            let model = self.live_model.trim();
            if model.is_empty() {
                super::brain::CUSTOM_LIVE_SENTINEL.to_string()
            } else {
                format!("{}:{model}", super::brain::CUSTOM_LIVE_VENDOR)
            }
        } else {
            self.live_provider.trim().to_string()
        }
    }

    /// True when Custom (OpenAI Realtime) Live mode has both a valid URL and a model name.
    pub fn custom_live_ready(&self) -> bool {
        !self.live_url.trim().is_empty() && !self.live_model.trim().is_empty()
    }

    /// True when any custom Live Realtime field (URL, model, allow_http, or dedicated key) is set.
    pub fn has_custom_live_config(&self, has_live_key: bool) -> bool {
        !self.live_url.trim().is_empty() || !self.live_model.trim().is_empty() || self.live_allow_http || has_live_key
    }

    /// True when any independent cloud speech API setting (provider, URL, model or key) is configured.
    pub fn has_custom_cloud_stt(&self, has_voice_key: bool) -> bool {
        self.voice_stt_provider != VoiceSttProvider::Default
            || !self.voice_stt_url.trim().is_empty()
            || !self.voice_stt_model.trim().is_empty()
            || has_voice_key
    }

    /// Effective `(stt_spec, stt_base_url)` handed to the brain the app starts.
    /// Local voice settings always take precedence; when cloud voice has no custom
    /// overrides, returns `(None, None)` so the brain's defaults / `config.toml` apply.
    pub fn effective_stt(&self, has_voice_key: bool) -> (Option<String>, Option<String>) {
        if let Some(local) = self.stt_spec() {
            return (Some(local.to_string()), None);
        }
        if !self.has_custom_cloud_stt(has_voice_key) {
            return (None, None);
        }
        let url = self.voice_stt_url.trim().trim_end_matches('/');
        let model = self.voice_stt_model.trim();
        let is_official_openai_url = url.eq_ignore_ascii_case("https://api.openai.com/v1")
            || url.eq_ignore_ascii_case("https://api.openai.com/v1/audio/transcriptions");
        match self.voice_stt_provider {
            VoiceSttProvider::Default => {
                let m = if model.is_empty() {
                    VoiceSttProvider::Default.default_model()
                } else {
                    model
                };
                if url.is_empty() || (!has_voice_key && is_official_openai_url) {
                    (Some(format!("openai:{m}")), None)
                } else {
                    (Some(format!("openai-compatible:{m}")), Some(url.to_string()))
                }
            }
            VoiceSttProvider::OpenaiCompatible => {
                let m = if model.is_empty() {
                    VoiceSttProvider::OpenaiCompatible.default_model()
                } else {
                    model
                };
                if !has_voice_key && (url.is_empty() || is_official_openai_url) {
                    // Reuse official OpenAI endpoint + OPENAI_API_KEY without leaking keys to custom URLs.
                    (Some(format!("openai:{m}")), None)
                } else {
                    let effective_url = if url.is_empty() {
                        VoiceSttProvider::OpenaiCompatible.default_url()
                    } else {
                        url
                    };
                    (Some(format!("openai-compatible:{m}")), Some(effective_url.to_string()))
                }
            }
            VoiceSttProvider::Qwen => {
                let m = if model.is_empty() {
                    VoiceSttProvider::Qwen.default_model()
                } else {
                    model
                };
                let u = (!url.is_empty()).then(|| url.to_string());
                (Some(format!("qwen:{m}")), u)
            }
            VoiceSttProvider::Doubao => {
                let m = if model.is_empty() {
                    VoiceSttProvider::Doubao.default_model()
                } else {
                    model
                };
                let u = (!url.is_empty()).then(|| url.to_string());
                (Some(format!("ark:{m}")), u)
            }
            VoiceSttProvider::Groq => {
                let m = if model.is_empty() {
                    VoiceSttProvider::Groq.default_model()
                } else {
                    model
                };
                let u = (!url.is_empty()).then(|| url.to_string());
                (Some(format!("groq:{m}")), u)
            }
            VoiceSttProvider::Gemini => {
                let m = if model.is_empty() {
                    VoiceSttProvider::Gemini.default_model()
                } else {
                    model
                };
                let u = (!url.is_empty()).then(|| url.to_string());
                (Some(format!("gemini:{m}")), u)
            }
            VoiceSttProvider::Deepseek => {
                let u = (!url.is_empty()).then(|| url.to_string());
                (Some("deepseek:asr".to_string()), u)
            }
        }
    }
}

fn sanitize_speech_model(raw: &str) -> String {
    let clean = super::brain::sanitize_stt_model(raw);
    if clean.is_empty() {
        return String::new();
    }
    let canonical = if clean.eq_ignore_ascii_case("whisper:large-v3-turbo") {
        "whisper:turbo"
    } else {
        clean.as_str()
    };
    if let Some(m) = super::brain::LOCAL_SPEECH_MODELS
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(canonical))
    {
        return m.id.to_string();
    }
    if let Some(rest) = canonical.strip_prefix("windows:").or_else(|| {
        canonical
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("windows:"))
            .then(|| &canonical[8..])
    }) {
        let loc = rest.trim().replace('_', "-");
        if loc.eq_ignore_ascii_case("auto") {
            return "windows:auto".into();
        }
        let parts: Vec<&str> = loc.split('-').collect();
        if (1..=3).contains(&parts.len())
            && (2..=3).contains(&parts[0].len())
            && parts[0].chars().all(|c| c.is_ascii_alphabetic())
            && parts[1..]
                .iter()
                .all(|p| (2..=8).contains(&p.len()) && p.chars().all(|c| c.is_ascii_alphanumeric()))
        {
            return format!("windows:{loc}");
        }
    }
    String::new()
}

fn sanitize_grounding_model(raw: &str) -> String {
    let clean = super::brain::sanitize_model_name(raw);
    if clean.is_empty() {
        return String::new();
    }
    super::grounding_models::LOCAL_GROUNDING_MODELS
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(&clean))
        .map(|m| m.id.to_string())
        .unwrap_or_default()
}

fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(max_chars)
        .collect()
}

fn sanitize_shortcut(spec: Option<ShortcutSpec>) -> Option<ShortcutSpec> {
    let sc = spec?;
    // Reject zero VK, bare modifier VKs, Esc (reserved for stop), or modifier-less bindings.
    if sc.vk == 0
        || sc.vk == 0x1B
        || matches!(sc.vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0..=0xA5)
        || !sc.has_modifier()
    {
        return None;
    }
    Some(sc)
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Store {
        Store { dir: dir.into() }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub fn settings(&self) -> Settings {
        read(&self.path("settings.json"))
            .map(Settings::sanitized)
            .unwrap_or_default()
    }

    pub fn save_settings(&self, s: &Settings) {
        write(&self.dir, &self.path("settings.json"), s);
    }

    pub fn history(&self) -> Vec<Record> {
        read(&self.path("history.json")).unwrap_or_default()
    }

    pub fn save_history(&self, h: &[Record]) {
        write(&self.dir, &self.path("history.json"), &h[..h.len().min(HISTORY_LIMIT)]);
    }
}

fn read<T: for<'de> Deserialize<'de>>(p: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

/// Write to a PID-scoped temporary file, then rename with brief retry on Windows lock contention.
fn write<T: Serialize + ?Sized>(dir: &Path, p: &Path, v: &T) {
    let Ok(bytes) = serde_json::to_vec_pretty(v) else {
        return;
    };
    let _ = std::fs::create_dir_all(dir);
    let tmp = p.with_extension(format!("json.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, bytes).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    for attempt in 0..3 {
        if std::fs::rename(&tmp, p).is_ok() {
            return;
        }
        if attempt == 2 {
            let _ = std::fs::remove_file(p);
            if std::fs::rename(&tmp, p).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_and_history_round_trip() {
        let dir = std::env::temp_dir().join(format!("freefall-store-{}", std::process::id()));
        let store = Store::new(&dir);
        assert_eq!(store.settings(), Settings::default());
        let mut s = Settings {
            mode: Mode::Guide,
            provider: "Anthropic".into(),
            model: "claude-haiku-5-5".into(),
            onboarded: true,
            ..Settings::default()
        };
        s.disclosure.accept(&["Anthropic".to_string()]);
        store.save_settings(&s);
        assert_eq!(store.settings(), s);
        let r = Record {
            title: "x".into(),
            full_prompt: None,
            started: 1,
            duration: 2.0,
            landed: true,
            steps: vec![],
            step_seconds: vec![],
            step_clocks: vec![],
            lines: vec![],
            mode: "Dry-run".into(),
        };
        store.save_history(std::slice::from_ref(&r));
        assert_eq!(store.history(), vec![r]);
        store.save_settings(&Settings {
            mode: Mode::Drive,
            drive_consent: false,
            ..Settings::default()
        });
        assert_eq!(
            store.settings().mode,
            Mode::Background,
            "drive without consent falls back to background"
        );
        store.save_settings(&Settings {
            mode: Mode::Drive,
            drive_consent: true,
            ..Settings::default()
        });
        assert_eq!(store.settings().mode, Mode::Drive, "drive with consent is preserved");
        // An earlier version's plain consent flag, and an unknown provider.
        std::fs::write(
            dir.join("settings.json"),
            r#"{"consent": true, "provider": "UnknownVendor"}"#,
        )
        .unwrap();
        let old = store.settings();
        assert!(old.disclosure.covers(&[]) && !old.disclosure.covers(&["OpenAI".to_string()]));
        assert_eq!(old.provider, "OpenAI");
        store.save_settings(&old);
        assert!(
            !std::fs::read_to_string(dir.join("settings.json"))
                .unwrap()
                .contains("\"consent\"")
        );
        // Non-finite floats sanitize safely back to 0.5.
        let bad = Settings {
            speed: f32::NAN,
            voice_rate: f32::INFINITY,
            ..Settings::default()
        }
        .sanitized();
        assert!((bad.speed - 0.5).abs() < 1e-6);
        assert!((bad.voice_rate - 0.5).abs() < 1e-6);

        // Local speech_model sanitization: canonicalizes alias, keeps known models and valid Windows locales, rejects garbage/injection.
        assert_eq!(
            Settings {
                speech_model: "  whisper:large-v3-turbo\r\n".into(),
                ..Settings::default()
            }
            .sanitized()
            .speech_model,
            "whisper:turbo"
        );
        assert_eq!(
            Settings {
                speech_model: "QWEN3-ASR:0.6B".into(),
                ..Settings::default()
            }
            .sanitized()
            .speech_model,
            "qwen3-asr:0.6b"
        );
        assert_eq!(
            Settings {
                speech_model: "windows:zh_CN".into(),
                ..Settings::default()
            }
            .sanitized()
            .speech_model,
            "windows:zh-CN"
        );
        assert_eq!(
            Settings {
                speech_model: "windows:zh-CN; calc.exe".into(),
                ..Settings::default()
            }
            .sanitized()
            .speech_model,
            ""
        );
        assert_eq!(
            Settings {
                speech_model: "unknown:model".into(),
                ..Settings::default()
            }
            .sanitized()
            .speech_model,
            ""
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cloud_stt_effective_spec_and_sanitization() {
        let base = Settings::default();
        // Default untouched -> (None, None) so brain defaults / config.toml apply.
        assert_eq!(base.effective_stt(false), (None, None));
        assert!(!base.has_custom_cloud_stt(false));

        // Independent key alone on Default uses official OpenAI endpoint.
        assert_eq!(
            base.effective_stt(true),
            (Some("openai:gpt-4o-mini-transcribe".into()), None)
        );

        // Custom URL + model on Default -> openai-compatible + dedicated URL.
        let custom = Settings {
            voice_stt_url: "https://api.siliconflow.cn/v1".into(),
            voice_stt_model: "FunAudioLLM/SenseVoiceSmall".into(),
            ..Settings::default()
        };
        assert_eq!(
            custom.effective_stt(true),
            (
                Some("openai-compatible:FunAudioLLM/SenseVoiceSmall".into()),
                Some("https://api.siliconflow.cn/v1".into())
            )
        );

        // OpenAI-compatible without URL and without independent key reuses official OpenAI endpoint.
        let oa = Settings {
            voice_stt_provider: VoiceSttProvider::OpenaiCompatible,
            voice_stt_model: "whisper-1".into(),
            ..Settings::default()
        };
        assert_eq!(oa.effective_stt(false), (Some("openai:whisper-1".into()), None));
        assert_eq!(
            oa.effective_stt(true),
            (
                Some("openai-compatible:whisper-1".into()),
                Some("https://api.openai.com/v1".into())
            )
        );
        // Explicitly entering official OpenAI URL without independent key safely reuses OPENAI_API_KEY.
        let official_openai = Settings {
            voice_stt_url: "https://api.openai.com/v1".into(),
            voice_stt_model: "whisper-1".into(),
            ..Settings::default()
        };
        assert_eq!(
            official_openai.effective_stt(false),
            (Some("openai:whisper-1".into()), None)
        );
        // With an independent voice key, official OpenAI URL uses openai-compatible + dedicated key.
        assert_eq!(
            official_openai.effective_stt(true),
            (
                Some("openai-compatible:whisper-1".into()),
                Some("https://api.openai.com/v1".into())
            )
        );

        // Qwen, Doubao, Groq, Gemini, and DeepSeek protocols.
        let qwen = Settings {
            voice_stt_provider: VoiceSttProvider::Qwen,
            ..Settings::default()
        };
        assert_eq!(qwen.effective_stt(false), (Some("qwen:qwen3-asr-flash".into()), None));
        let qwen_intl = Settings {
            voice_stt_provider: VoiceSttProvider::Qwen,
            voice_stt_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1".into(),
            voice_stt_model: "qwen3-omni-flash".into(),
            ..Settings::default()
        };
        assert_eq!(
            qwen_intl.effective_stt(true),
            (
                Some("qwen:qwen3-omni-flash".into()),
                Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1".into())
            )
        );
        let doubao = Settings {
            voice_stt_provider: VoiceSttProvider::Doubao,
            ..Settings::default()
        };
        assert_eq!(
            doubao.effective_stt(false),
            (Some("ark:doubao-seed-2-2-turbo-261215".into()), None)
        );
        let groq = Settings {
            voice_stt_provider: VoiceSttProvider::Groq,
            ..Settings::default()
        };
        assert_eq!(
            groq.effective_stt(false),
            (Some("groq:whisper-large-v3-turbo".into()), None)
        );
        let gem = Settings {
            voice_stt_provider: VoiceSttProvider::Gemini,
            voice_stt_url: "https://proxy.example.com/v1beta".into(),
            voice_stt_model: "gemini-2.5-flash".into(),
            ..Settings::default()
        };
        assert_eq!(
            gem.effective_stt(false),
            (
                Some("gemini:gemini-2.5-flash".into()),
                Some("https://proxy.example.com/v1beta".into())
            )
        );
        let ds = Settings {
            voice_stt_provider: VoiceSttProvider::Deepseek,
            voice_stt_model: "ignored".into(),
            ..Settings::default()
        };
        assert_eq!(ds.effective_stt(false), (Some("deepseek:asr".into()), None));

        // Local voice always overrides cloud speech API.
        let local = Settings {
            voice_local: true,
            voice_stt_url: "https://api.siliconflow.cn/v1".into(),
            ..Settings::default()
        };
        assert_eq!(local.effective_stt(true), (Some("whisper-local".into()), None));

        // Remote HTTP is stripped unless voice_stt_allow_http is explicitly enabled.
        let bad_url = Settings {
            voice_stt_url: "http://remote.example.com/v1".into(),
            voice_stt_model: "  whisper-1\r\n".into(),
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(bad_url.voice_stt_url, "");
        assert_eq!(bad_url.voice_stt_model, "whisper-1");

        let lan_http = Settings {
            voice_stt_provider: VoiceSttProvider::OpenaiCompatible,
            voice_stt_url: "http://10.0.0.5:8080/v1/".into(),
            voice_stt_allow_http: true,
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(lan_http.voice_stt_url, "http://10.0.0.5:8080/v1");

        // wss:// URL with `?model=...` splits cleanly into URL + model when model is empty.
        let qwen_ws = Settings {
            voice_stt_provider: VoiceSttProvider::Qwen,
            voice_stt_url: "wss://dashscope.aliyuncs.com/api-ws/v1/realtime?model=qwen-audio-3.1-realtime-flash".into(),
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(qwen_ws.voice_stt_url, "wss://dashscope.aliyuncs.com/api-ws/v1/realtime");
        assert_eq!(qwen_ws.voice_stt_model, "qwen-audio-3.1-realtime-flash");
        assert_eq!(
            qwen_ws.effective_stt(false),
            (
                Some("qwen:qwen-audio-3.1-realtime-flash".into()),
                Some("wss://dashscope.aliyuncs.com/api-ws/v1/realtime".into()),
            )
        );

        // Remote ws:// requires voice_stt_allow_http; query params other than `model` are stripped out.
        let blocked_ws = Settings {
            voice_stt_url: "ws://10.0.0.5:8080/api-ws/v1/realtime".into(),
            voice_stt_allow_http: false,
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(blocked_ws.voice_stt_url, "");

        let allowed_ws = Settings {
            voice_stt_url: "ws://10.0.0.5:8080/api-ws/v1/realtime/".into(),
            voice_stt_allow_http: true,
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(allowed_ws.voice_stt_url, "ws://10.0.0.5:8080/api-ws/v1/realtime");
    }

    #[test]
    fn custom_model_settings_sanitize_and_sync() {
        // Remote HTTP is cleared when custom_allow_http is false.
        let blocked = Settings {
            provider: super::super::brain::CUSTOM_PROVIDER.into(),
            model: "  private-qwen\n".into(),
            custom_model_url: "http://10.0.0.5:8080/".into(),
            custom_model_alias: "  Lab Qwen\t ".into(),
            custom_allow_http: false,
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(blocked.custom_model_url, "");
        assert_eq!(blocked.custom_model_alias, "Lab Qwen");
        assert_eq!(blocked.custom_model_name, "private-qwen");
        assert_eq!(blocked.model, "private-qwen");
        assert!(!blocked.custom_model_ready());

        // Remote HTTP is preserved when custom_allow_http is true.
        let allowed = Settings {
            provider: super::super::brain::CUSTOM_PROVIDER.into(),
            model: String::new(),
            custom_model_url: "http://10.0.0.5:8080/".into(),
            custom_model_alias: "Lab Qwen".into(),
            custom_model_name: "private-qwen".into(),
            custom_allow_http: true,
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(allowed.custom_model_url, "http://10.0.0.5:8080");
        assert_eq!(allowed.effective_custom_url(), "http://10.0.0.5:8080/v1");
        assert_eq!(allowed.model, "private-qwen");
        assert!(allowed.custom_model_ready());

        // Manually editing `model` in settings.json stays synced with `custom_model_name`.
        let edited = Settings {
            provider: super::super::brain::CUSTOM_PROVIDER.into(),
            model: "updated-model".into(),
            custom_model_name: "stale-model".into(),
            custom_model_url: "https://llm.example.com/v1".into(),
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(edited.model, "updated-model");
        assert_eq!(edited.custom_model_name, "updated-model");
        assert_eq!(edited.effective_custom_model(), "updated-model");
    }

    #[test]
    fn theme_mode_defaults_to_system_and_round_trips() {
        use super::super::theme::ThemeMode;
        let legacy: Settings = serde_json::from_str(r#"{"provider":"OpenAI"}"#).unwrap();
        assert_eq!(legacy.theme, ThemeMode::System);

        for mode in ThemeMode::ALL {
            let s = Settings {
                theme: mode,
                ..Settings::default()
            };
            let json = serde_json::to_string(&s).unwrap();
            let back: Settings = serde_json::from_str(&json).unwrap();
            assert_eq!(back.theme, mode);
        }

        // Case-insensitive and unknown/null values stay resilient without resetting other settings.
        let mixed: Settings = serde_json::from_str(r#"{"provider":"Anthropic","theme":"DARK"}"#).unwrap();
        assert_eq!(mixed.provider, "Anthropic");
        assert_eq!(mixed.theme, ThemeMode::Dark);
        let unknown: Settings = serde_json::from_str(r#"{"provider":"Anthropic","theme":"future-theme"}"#).unwrap();
        assert_eq!(unknown.provider, "Anthropic");
        assert_eq!(unknown.theme, ThemeMode::System);
        let null_val: Settings = serde_json::from_str(r#"{"provider":"Anthropic","theme":null}"#).unwrap();
        assert_eq!(null_val.provider, "Anthropic");
        assert_eq!(null_val.theme, ThemeMode::System);
    }

    #[test]
    fn aec_file_search_ocr_and_reasoning_settings_round_trip() {
        // Legacy settings.json without new fields loads with safe defaults.
        let legacy: Settings = serde_json::from_str(r#"{"provider":"OpenAI"}"#).unwrap();
        assert!(legacy.echo_cancel);
        assert!(legacy.ocr_assist);
        assert_eq!(legacy.file_search, FileSearchEngine::Auto);
        assert_eq!(legacy.reasoning_effort, ReasoningEffort::Auto);
        assert!(!legacy.adaptive_reasoning);

        let custom = Settings {
            echo_cancel: false,
            file_search: FileSearchEngine::Everything,
            ocr_assist: false,
            reasoning_effort: ReasoningEffort::None,
            adaptive_reasoning: true,
            ..Settings::default()
        };
        let json = serde_json::to_string(&custom).unwrap();
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert!(!back.echo_cancel);
        assert_eq!(back.file_search, FileSearchEngine::Everything);
        assert!(!back.ocr_assist);
        assert_eq!(back.reasoning_effort, ReasoningEffort::None);
        assert!(back.adaptive_reasoning);
        assert_eq!(ReasoningEffort::None.env_value(), "none");
        assert_eq!(ReasoningEffort::Auto.env_value(), "");
        assert_eq!(
            FileSearchEngine::from_u8(FileSearchEngine::BuiltIn.as_u8()),
            FileSearchEngine::BuiltIn
        );

        // Resilient deserialization: uppercase, unknown, or null values fall back safely without losing other settings.
        let mixed: Settings =
            serde_json::from_str(r#"{"provider":"Anthropic","file_search":"EVERYTHING","reasoning_effort":"HIGH"}"#)
                .unwrap();
        assert_eq!(mixed.provider, "Anthropic");
        assert_eq!(mixed.file_search, FileSearchEngine::Everything);
        assert_eq!(mixed.reasoning_effort, ReasoningEffort::High);

        let unknown: Settings = serde_json::from_str(
            r#"{"provider":"Anthropic","file_search":"future-search","reasoning_effort":"ultra"}"#,
        )
        .unwrap();
        assert_eq!(unknown.provider, "Anthropic");
        assert_eq!(unknown.file_search, FileSearchEngine::Auto);
        assert_eq!(unknown.reasoning_effort, ReasoningEffort::Auto);

        let nulls: Settings =
            serde_json::from_str(r#"{"provider":"Anthropic","file_search":null,"reasoning_effort":null}"#).unwrap();
        assert_eq!(nulls.provider, "Anthropic");
        assert_eq!(nulls.file_search, FileSearchEngine::Auto);
        assert_eq!(nulls.reasoning_effort, ReasoningEffort::Auto);
    }

    #[test]
    fn local_live_voice_defaults_off_and_requires_local_speech() {
        let def = Settings::default();
        assert!(!def.local_live_voice);
        assert!(!def.local_live_ready());

        // Enabling local_live_voice without local speech stays not-ready (cloud Live path).
        let cloud_only = Settings {
            local_live_voice: true,
            ..Settings::default()
        };
        assert!(!cloud_only.local_live_ready());

        // With an on-device speech model (e.g. qwen3-asr:1.7b), local_live_ready() turns true.
        let local_model = Settings {
            speech_model: "qwen3-asr:1.7b".into(),
            local_live_voice: true,
            ..Settings::default()
        };
        assert!(local_model.voice_stays_local());
        assert!(local_model.local_live_ready());

        // Round-trips cleanly and defaults false when omitted from older settings.json.
        let old: Settings = serde_json::from_str(r#"{"speech_model":"qwen3-asr:1.7b"}"#).unwrap();
        assert!(!old.local_live_voice);
        let rt: Settings = serde_json::from_str(&serde_json::to_string(&local_model).unwrap()).unwrap();
        assert!(rt.local_live_voice && rt.local_live_ready());
    }

    #[test]
    fn effective_voice_language_defaults_to_zh_for_qwen_asr_on_chinese_ui() {
        use super::super::i18n::Lang;

        // Explicit voice_language always wins regardless of UI language or speech model.
        let explicit = Settings {
            language: Lang::Zh,
            voice_language: "en".into(),
            speech_model: "qwen3-asr:1.7b".into(),
            ..Settings::default()
        };
        assert_eq!(explicit.effective_voice_language(), Some("en"));

        // Auto ("") + Chinese UI + local Qwen3-ASR defaults to "zh" to prevent 52-language drift.
        let zh_qwen = Settings {
            language: Lang::Zh,
            voice_language: String::new(),
            speech_model: "qwen3-asr:1.7b".into(),
            ..Settings::default()
        };
        assert_eq!(zh_qwen.effective_voice_language(), Some("zh"));

        // English UI + Auto ("") stays None (Auto).
        let en_qwen = Settings {
            language: Lang::En,
            voice_language: String::new(),
            speech_model: "qwen3-asr:1.7b".into(),
            ..Settings::default()
        };
        assert_eq!(en_qwen.effective_voice_language(), None);

        // Non-Qwen speech models leave Auto as None.
        let zh_whisper = Settings {
            language: Lang::Zh,
            voice_language: String::new(),
            speech_model: "whisper:small".into(),
            ..Settings::default()
        };
        assert_eq!(zh_whisper.effective_voice_language(), None);
    }

    #[test]
    fn custom_live_settings_sanitize_and_roundtrip_compatibly() {
        // Legacy settings.json without live_url/live_model/live_allow_http deserializes cleanly.
        let legacy: Settings = serde_json::from_str(r#"{"live_provider":"gemini-live:gemini-4-live"}"#).unwrap();
        assert!(!legacy.is_custom_live());
        assert_eq!(legacy.live_url, "");
        assert_eq!(legacy.live_model, "");
        assert!(!legacy.live_allow_http);

        // Pasted URL with ?duplex=1&model=... splits cleanly when allow_http is enabled.
        let custom = Settings {
            live_provider: "custom-realtime:".into(),
            live_url: "ws://192.168.1.50:8091/v1/realtime?duplex=1&model=openbmb/MiniCPM-o-4_5".into(),
            live_model: String::new(),
            live_allow_http: true,
            ..Settings::default()
        }
        .sanitized();
        assert!(custom.is_custom_live());
        assert_eq!(custom.live_url, "ws://192.168.1.50:8091/v1/realtime?duplex=1");
        assert_eq!(custom.live_model, "openbmb/MiniCPM-o-4_5");
        assert!(custom.custom_live_ready());
        assert_eq!(
            custom.effective_live_provider(),
            "custom-realtime:openbmb/MiniCPM-o-4_5"
        );

        // Remote ws:// without live_allow_http is dropped by sanitized().
        let blocked = Settings {
            live_provider: "custom-realtime:".into(),
            live_url: "ws://192.168.1.50:8091/v1/realtime".into(),
            live_model: "openbmb/MiniCPM-o-4_5".into(),
            live_allow_http: false,
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(blocked.live_url, "");
        assert!(!blocked.custom_live_ready());

        assert!(VoiceSttProvider::Default.shares_endpoint_family(VoiceSttProvider::OpenaiCompatible));
        assert!(VoiceSttProvider::OpenaiCompatible.shares_endpoint_family(VoiceSttProvider::Default));
        assert!(VoiceSttProvider::Qwen.shares_endpoint_family(VoiceSttProvider::Qwen));
        assert!(!VoiceSttProvider::Qwen.shares_endpoint_family(VoiceSttProvider::Groq));
        assert!(!VoiceSttProvider::Qwen.shares_endpoint_family(VoiceSttProvider::Doubao));
        assert!(!VoiceSttProvider::Doubao.shares_endpoint_family(VoiceSttProvider::OpenaiCompatible));

        // Built-in provider model names strip invisible Unicode / control chars and reset blank values.
        let dirty_qwen = Settings {
            provider: "qwen".into(),
            model: " qwen3.8-flash\u{200B}\n ".into(),
            brain: "   ".into(),
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(dirty_qwen.provider, "Qwen");
        assert_eq!(dirty_qwen.model, "qwen3.8-flash");
        assert_eq!(dirty_qwen.brain, freefall_client_core::protocol::DEFAULT_BRAIN_URL);

        let blank_qwen = Settings {
            provider: "Qwen".into(),
            model: "\u{200B}  ".into(),
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(blank_qwen.model, "qwen3.7-flash");
    }

    #[test]
    fn wake_word_requires_local_live_and_grounding_model_is_sanitized() {
        // Wake word must never arm in cloud voice or non-Live local push-to-talk.
        let cloud_wake = Settings {
            wake_word_enabled: true,
            ..Settings::default()
        };
        assert!(!cloud_wake.wake_word_active());

        let local_ptt_wake = Settings {
            voice_local: true,
            local_live_voice: false,
            wake_word_enabled: true,
            ..Settings::default()
        };
        assert!(!local_ptt_wake.wake_word_active());

        let local_live_wake = Settings {
            speech_model: "qwen3-asr:0.6b".into(),
            local_live_voice: true,
            wake_word_enabled: true,
            ..Settings::default()
        };
        assert!(local_live_wake.wake_word_active());

        // Invalid grounding_model values are dropped on load; valid IDs normalize to canonical form.
        let bad_grounding = Settings {
            grounding_model: "unknown:99b;rm -rf".into(),
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(bad_grounding.grounding_model, "");

        let ok_grounding = Settings {
            grounding_model: "  UI-TARS:1.5-7B ".into(),
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(ok_grounding.grounding_model, "ui-tars:1.5-7b");

        // Control chars are stripped from wake_phrase/private_app and malformed shortcuts drop to None.
        let dirty = Settings {
            wake_phrase: "  嗨助手\r\n\0 ".into(),
            private_app: "notepad\0.exe\n".into(),
            talk_shortcut: Some(ShortcutSpec {
                vk: 0x41,
                ctrl: false,
                alt: false,
                shift: false,
                win: false,
            }),
            open_shortcut: Some(ShortcutSpec {
                vk: 0x1B, // Esc reserved
                ctrl: true,
                alt: false,
                shift: false,
                win: false,
            }),
            stop_shortcut: Some(ShortcutSpec {
                vk: 0x4B, // Ctrl+Alt+K valid
                ctrl: true,
                alt: true,
                shift: false,
                win: false,
            }),
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(dirty.wake_phrase, "嗨助手");
        assert_eq!(dirty.private_app, "notepad.exe");
        assert_eq!(dirty.talk_shortcut, None);
        assert_eq!(dirty.open_shortcut, None);
        assert_eq!(
            dirty.stop_shortcut,
            Some(ShortcutSpec {
                vk: 0x4B,
                ctrl: true,
                alt: true,
                shift: false,
                win: false,
            })
        );
    }
}
