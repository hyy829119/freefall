//! What the Windows app shows, as one model: the brain's status, the mode,
//! the task running now with its steps, the latest answer, recent tasks,
//! interactive confirmations, live voice state and companion speech bubble.
//! The session worker ([`super::worker`]) sends [`SessionEvent`]s; the
//! window code calls [`Model::apply`] and redraws. Same states and words as
//! the macOS app's `AppState`.

use freefall_client_core::draw::DrawShape;
use freefall_client_core::lines::{self, Line};
use freefall_client_core::protocol::{InkDraw, Mode};
use freefall_client_core::session::DrawAction;
use serde::{Deserialize, Serialize};

use super::store::CaptureMode;
use super::theme::BuddyState;

/// Six-clock breakdown of one command, in milliseconds (`clock.report`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StepClocks {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub obs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub net: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inf: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disp: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fb: Option<f64>,
}

impl StepClocks {
    pub fn total_ms(&self) -> f64 {
        [self.obs, self.net, self.inf, self.line, self.disp, self.app, self.fb]
            .into_iter()
            .flatten()
            .sum()
    }

    pub fn any(&self) -> bool {
        [self.obs, self.net, self.inf, self.line, self.disp, self.app, self.fb]
            .into_iter()
            .any(|v| v.is_some())
    }
}

/// Interactive confirmation currently awaiting the user's decision.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmPending {
    pub id: String,
    pub summary: String,
    pub total: f64,
    pub remaining: f64,
    pub hovering: bool,
    /// When the confirmation appeared (model time): Enter answers it only
    /// after `CONFIRM_ARM_S`, so a key typed ahead never does.
    pub shown_at: f64,
}

/// How long a confirmation must be on screen before Enter can approve it.
pub const CONFIRM_ARM_S: f64 = 0.4;

/// Safety timeout for clearing the "Transcribing…" ask-field placeholder if
/// the brain never replies after `input.audio.end` (e.g. a dropped message).
/// Kept comfortably above the brain's 30 s STT timeout and 30 s MaxDuration VAD cap.
const TRANSCRIBING_TIMEOUT_S: f64 = 45.0;
/// Cooldown after a task finishes before local Live re-arms the microphone.
pub const LOCAL_LIVE_POST_TASK_COOLDOWN_S: f64 = 0.45;
/// Cooldown after spoken TTS playback ends so speaker tail/reverb dies out.
pub const LOCAL_LIVE_POST_TTS_COOLDOWN_S: f64 = 0.45;
/// Brief pause after an idle no-speech timeout before opening the next local Live listen cycle.
pub const LOCAL_LIVE_QUIET_REARM_S: f64 = 0.25;
/// Cooldown after a filtered noise or transient audio error in local Live.
pub const LOCAL_LIVE_ERROR_COOLDOWN_S: f64 = 0.80;
/// Exit local Live after this many consecutive errors with no accepted command.
pub const LOCAL_LIVE_MAX_CONSECUTIVE_ERRORS: u32 = 3;

/// Action returned by [`Model::step_local_live`] on each UI tick while local
/// continuous Live voice is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalLiveStep {
    None,
    /// Open microphone capture for the next hands-free utterance.
    StartMic,
    /// Temporarily pause microphone capture while spoken TTS playback is active
    /// to prevent acoustic self-triggering; resumes automatically once silent.
    PauseMicForSpeech,
}

/// May a fresh Enter key-down (pressed after the confirmation appeared)
/// approve it? Only once it has been on screen for `CONFIRM_ARM_S`, only
/// while Freefall's own popover is the window in front, and only while its
/// ask field is empty: Enter with text there asks that text instead, and
/// Enter typed in another app, even with the pointer over the pill, is that
/// app's. The Approve button always works.
pub fn enter_approves(c: &ConfirmPending, now: f64, popover_in_front: bool, ask_field_empty: bool) -> bool {
    now - c.shown_at >= CONFIRM_ARM_S && popover_in_front && ask_field_empty
}

/// Short speech bubble beside the Drop (Live transcript or spoken reply).
#[derive(Debug, Clone, PartialEq)]
pub struct Bubble {
    pub text: String,
    /// `true` while live-transcribing user speech; `false` for agent replies.
    pub transcript: bool,
    pub shown_at: f64,
    /// When the bubble starts fading (`None` while streaming transcript).
    pub hold_until: Option<f64>,
}

impl Bubble {
    pub fn say(text: String, now: f64) -> Self {
        let words = text.split_whitespace().count().max(1) as f64;
        let hold = (2.6 + words * 0.22).clamp(3.2, 8.5);
        Self {
            text,
            transcript: false,
            shown_at: now,
            hold_until: Some(now + hold),
        }
    }

    pub fn transcript(text: String, is_final: bool, now: f64) -> Self {
        Self {
            text,
            transcript: !is_final,
            shown_at: now,
            hold_until: is_final.then_some(now + 2.5),
        }
    }

    /// Number of characters currently revealed (typewriter effect for replies).
    pub fn visible_chars(&self, now: f64) -> usize {
        if self.transcript {
            return self.text.chars().count();
        }
        let elapsed = (now - self.shown_at).max(0.0);
        let n = (elapsed * 75.0).ceil() as usize;
        n.clamp(1, self.text.chars().count())
    }

    /// 0..=1 opacity (fades in over 0.18 s, fades out over 0.45 s after `hold_until`).
    pub fn opacity(&self, now: f64) -> f32 {
        let fade_in = ((now - self.shown_at) / 0.18).clamp(0.0, 1.0) as f32;
        let fade_out = match self.hold_until {
            None => 1.0,
            Some(end) if now <= end => 1.0,
            Some(end) => (1.0 - (now - end) / 0.45).clamp(0.0, 1.0) as f32,
        };
        fade_in * fade_out
    }

    pub fn expired(&self, now: f64) -> bool {
        self.hold_until.is_some_and(|end| now > end + 0.5)
    }
}

/// Companion flight target from `computer.safety.started` or a live pointer action.
#[derive(Debug, Clone, PartialEq)]
pub struct FlightTarget {
    pub cmd_id: String,
    pub x: f64,
    pub y: f64,
    /// When set, holds the Drop on the action target briefly so fast Background /
    /// Dry-run clicks visibly land and pulse a ripple before returning.
    pub hold_until: Option<f64>,
}

/// What the session worker reports, in order.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    Connecting,
    Connected {
        brain: String,
        voice_local: bool,
    },
    Unreachable {
        note: String,
    },
    /// The user asked; the session is starting.
    Submitted {
        text: String,
    },
    TaskUpdated {
        title: String,
        state: String,
        origin: Option<String>,
    },
    Label {
        label: String,
        detail: Option<String>,
    },
    /// The brain sent a command; it is about to run.
    Planned {
        cmd_id: String,
        line: String,
    },
    Result {
        cmd_id: String,
        ok: bool,
        error: Option<String>,
    },
    Clock {
        cmd_id: String,
        clocks: StepClocks,
    },
    SafetyStarted {
        cmd_id: String,
        target: Option<(f64, f64)>,
    },
    SafetyFinished {
        cmd_id: String,
        outcome: Option<String>,
        withdrawn: bool,
    },
    /// Resolved action target in global coordinates (Drive, Background, Dry-run).
    PointerAction {
        cmd_id: String,
        x: f64,
        y: f64,
        click: bool,
    },
    Said {
        text: String,
    },
    /// Headless/auto confirm result (kept for non-interactive tests).
    Confirm {
        summary: String,
        approved: bool,
    },
    /// Interactive confirmation request awaiting Cancel / Do it now.
    ConfirmRequested {
        id: String,
        summary: String,
        countdown_s: f64,
    },
    /// Brain-level error event (`error`).
    BrainError {
        code: String,
        message: String,
    },
    LiveState {
        on: bool,
        provider: Option<String>,
        error: Option<String>,
    },
    LiveTranscript {
        user: bool,
        text: String,
        is_final: bool,
    },
    LiveActivity {
        user: bool,
        active: bool,
        interrupted: bool,
    },
    Draw(DrawAction),
    InkDraw(InkDraw),
    /// The task is over: done (`error` None), stopped by the user, or failed.
    Ended {
        error: Option<String>,
        stopped: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    #[default]
    Off,
    Connecting,
    Unreachable,
    Connected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Todo,
    Active,
    Waiting,
    Done,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub id: String,
    pub line: String,
    pub text: String,
    pub status: StepStatus,
    /// How long it took, once finished.
    pub seconds: f64,
    pub clocks: StepClocks,
    started: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub title: String,
    pub full_prompt: String,
    /// App clock (seconds) when it was asked.
    pub started: f64,
    pub steps: Vec<Step>,
    pub user_origin: bool,
}

/// A finished task, kept in `%APPDATA%\Freefall\history.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_prompt: Option<String>,
    /// Unix seconds.
    pub started: i64,
    pub duration: f64,
    pub landed: bool,
    #[serde(default)]
    pub steps: Vec<String>,
    /// Each step's seconds, as `steps`.
    #[serde(default)]
    pub step_seconds: Vec<f64>,
    /// Six-clock timings for each step, when reported by the brain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub step_clocks: Vec<StepClocks>,
    /// The command lines as the brain sent them (for Copy log).
    #[serde(default)]
    pub lines: Vec<String>,
    #[serde(default)]
    pub mode: String,
}

impl Record {
    pub fn prompt(&self) -> &str {
        self.full_prompt.as_deref().unwrap_or(&self.title)
    }
}

/// How many finished tasks the history file keeps.
pub const HISTORY_LIMIT: usize = 200;
/// How many the popover lists under Recent.
pub const RECENT_SHOWN: usize = 4;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Model {
    pub status: Status,
    pub brain: Option<String>,
    pub brain_note: Option<String>,
    pub voice_local_brain: bool,
    pub mode: Mode,
    pub drive_consent: bool,
    pub capture_mode: CaptureMode,
    pub private_app: String,
    /// The app Background / Private mode acts in.
    pub target_app: Option<String>,
    pub provider_scripted: bool,
    pub live: bool,
    /// True when `live` is running hands-free via the on-device speech model
    /// (never opens a cloud Live provider stream).
    pub local_live: bool,
    pub live_detail: Option<String>,
    /// Label of the active on-device speech model used for `local_live`.
    local_live_label: Option<String>,
    /// App clock when local Live should next open the microphone.
    local_live_rearm_at: Option<f64>,
    /// Consecutive error count in local Live (prevents runaway retry loops).
    local_live_errors: u32,
    pub listening: bool,
    /// True between `input.audio.end` and the brain's transcribed task/error reply.
    pub transcribing: bool,
    /// App clock when `transcribing` started (timeout fail-safe).
    transcribing_since: Option<f64>,
    /// Recognized voice text waiting to be synced into the popover ask field.
    pending_ask_text: Option<String>,
    pub mic_level: f32,
    pub buddy: BuddyState,
    pub buddy_text: String,
    /// App clock when the Drop's state last changed.
    pub buddy_since: f64,
    pub current: Option<Task>,
    pub history: Vec<Record>,
    pub answer: Option<String>,
    pub answer_is_problem: bool,
    pub answer_note: Option<String>,
    pub notice: Option<String>,
    pub update_note: Option<String>,
    /// True when this process runs elevated (as administrator).
    pub running_as_admin: bool,
    /// Actionable UIPI elevation notice shown when a target window runs elevated
    /// while Freefall runs as a standard user (`asInvoker`).
    pub uipi_note: Option<String>,
    pub confirm: Option<ConfirmPending>,
    /// Settings > Safety > Countdown cap in seconds (0 falls back to 10 s).
    pub confirm_countdown_s: f64,
    pub bubble: Option<Bubble>,
    pub flight_target: Option<FlightTarget>,
    /// App clock timestamp of the most recent click/press action (drives click ripple).
    pub click_ripple_at: Option<f64>,
    /// The shortcut that opens the ask box, in words ("Ctrl+Shift+Space").
    pub hotkey: String,
    /// The shortcut held to talk ("Ctrl+Space").
    pub talk_hotkey: String,
    /// The accepted disclosure covers everyone who would receive data now.
    pub consent: bool,
    /// Who receives data with the selected model (`disclosure::recipients`).
    pub recipients: Vec<String>,
    /// The disclosure text for them, and who is new since the last "I understand".
    pub disclosure: String,
    pub disclosure_new: Option<String>,
    /// The selected model cannot do real work: what to offer instead.
    pub offer: Option<super::choice::Offer>,
    pub field_focused: bool,
    pub hover: Option<super::draw::Hit>,
}

/// Active 60 Hz frame cadence (~16 ms), gentle pointer-watch cadence (200 ms)
/// when the companion has settled at a stationary pointer, and low-power 1 Hz
/// watchdog cadence (1000 ms) when completely idle (M3).
pub const TIMER_ACTIVE_MS: u32 = 16;
pub const TIMER_COMPANION_REST_MS: u32 = 200;
pub const TIMER_IDLE_MS: u32 = 1_000;

/// Inputs to [`frame_timer_interval_ms`]: determines the GUI timer cadence so
/// idle laptops do not wake 60 times a second when nothing is animating.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TimerDemand {
    pub popover_visible: bool,
    pub busy: bool,
    pub confirm_open: bool,
    pub voice_active: bool,
    pub speaking: bool,
    pub animating_overlay: bool,
    pub companion_following: bool,
    pub companion_settled: bool,
}

/// Choose the Win32 `SetTimer` interval in milliseconds for the current UI state.
pub fn frame_timer_interval_ms(d: TimerDemand) -> u32 {
    if d.popover_visible
        || d.busy
        || d.confirm_open
        || d.voice_active
        || d.speaking
        || d.animating_overlay
        || (d.companion_following && !d.companion_settled)
    {
        TIMER_ACTIVE_MS
    } else if d.companion_following {
        TIMER_COMPANION_REST_MS
    } else {
        TIMER_IDLE_MS
    }
}

/// Strip an ASCII case-insensitive `uipi:` prefix from a UIPI notice.
fn strip_uipi_prefix(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("uipi:") {
        trimmed[5..].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

/// True when `text` reports a Windows UIPI elevation block where restarting
/// Freefall as administrator for this session is the actionable remedy.
pub fn is_uipi_elevation_message(text: &str) -> bool {
    let low = text.trim().to_ascii_lowercase();
    if low.is_empty() {
        return false;
    }
    if low.starts_with("uipi:") {
        return true;
    }
    low.contains("runs as administrator")
        && (low.contains("restart freefall as administrator") || low.contains("blocks input"))
}

impl Model {
    pub fn new(hotkey: &str, consent: bool, history: Vec<Record>) -> Model {
        Model {
            hotkey: hotkey.to_string(),
            talk_hotkey: hotkey.to_string(),
            consent,
            history,
            ..Model::default()
        }
    }

    pub fn busy(&self) -> bool {
        self.current.is_some()
    }

    /// True when Live mode is connected to a cloud bidirectional Live provider
    /// (as opposed to continuous local on-device Live voice).
    pub fn cloud_live(&self) -> bool {
        self.live && !self.local_live
    }

    fn local_live_ready_detail(&self) -> String {
        match self
            .local_live_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(name) => format!("Local Live ({name})"),
            None => "Listening hands-free (on this PC)".into(),
        }
    }

    /// Enter continuous hands-free local Live mode (all audio stays on this PC).
    pub fn start_local_live(&mut self, model_label: Option<String>, now: f64) {
        self.live = true;
        self.local_live = true;
        self.local_live_label = model_label.filter(|s| !s.trim().is_empty());
        self.local_live_rearm_at = Some(now);
        self.local_live_errors = 0;
        self.live_detail = Some(self.local_live_ready_detail());
    }

    /// Exit continuous hands-free local Live mode completely.
    pub fn stop_local_live(&mut self, now: f64) {
        if !self.local_live {
            return;
        }
        self.local_live = false;
        self.live = false;
        self.live_detail = None;
        self.local_live_label = None;
        self.local_live_rearm_at = None;
        self.local_live_errors = 0;
        self.clear_voice_activity();
        if !self.busy() && !matches!(self.buddy, BuddyState::Done | BuddyState::Error) {
            self.set_buddy(BuddyState::Idle, "", now);
        }
    }

    /// Schedule the next hands-free mic open after a quiet timeout or speech pause.
    pub fn schedule_local_live_rearm(&mut self, now: f64, delay_s: f64) {
        if self.local_live {
            let at = now + delay_s.max(0.0);
            self.local_live_rearm_at = Some(self.local_live_rearm_at.map_or(at, |prev| prev.max(at)));
        }
    }

    /// Advance the continuous local Live voice controller on each UI tick.
    pub fn step_local_live(&mut self, now: f64, speaking: bool) -> LocalLiveStep {
        if !self.local_live {
            return LocalLiveStep::None;
        }
        if speaking {
            self.local_live_rearm_at = Some(now + LOCAL_LIVE_POST_TTS_COOLDOWN_S);
            self.live_detail = Some("Speaking reply \u{2014} mic paused".into());
            return if self.listening {
                LocalLiveStep::PauseMicForSpeech
            } else {
                LocalLiveStep::None
            };
        }
        if self.busy() || self.confirm.is_some() {
            self.local_live_rearm_at = None;
            self.live_detail = Some("Waiting for reply\u{2026}".into());
            return if self.listening {
                LocalLiveStep::PauseMicForSpeech
            } else {
                LocalLiveStep::None
            };
        }
        if self.listening {
            let want = self.local_live_ready_detail();
            if self.live_detail.as_deref() != Some(want.as_str()) {
                self.live_detail = Some(want);
            }
            return LocalLiveStep::None;
        }
        if self.transcribing {
            self.local_live_rearm_at = None;
            self.live_detail = Some("Waiting for reply\u{2026}".into());
            return LocalLiveStep::None;
        }
        match self.local_live_rearm_at {
            None => {
                self.local_live_rearm_at = Some(now + LOCAL_LIVE_POST_TASK_COOLDOWN_S);
                LocalLiveStep::None
            }
            Some(at) if now >= at => {
                self.local_live_rearm_at = None;
                self.live_detail = Some(self.local_live_ready_detail());
                LocalLiveStep::StartMic
            }
            Some(_) => LocalLiveStep::None,
        }
    }

    /// Mark voice recording as active and clear any stale transcription state.
    pub fn begin_listening(&mut self) {
        self.listening = true;
        self.transcribing = false;
        self.transcribing_since = None;
        self.pending_ask_text = None;
        if self.local_live {
            self.local_live_rearm_at = None;
            self.live_detail = Some(self.local_live_ready_detail());
        }
    }

    /// Mark voice recording as ended; when `awaiting_transcript` is true
    /// (`input.audio.end` was queued to the brain), shows "Transcribing…".
    pub fn end_listening(&mut self, awaiting_transcript: bool, now: f64) {
        self.listening = false;
        self.mic_level = 0.0;
        self.transcribing = awaiting_transcript;
        self.transcribing_since = awaiting_transcript.then_some(now);
        if !awaiting_transcript {
            self.pending_ask_text = None;
        }
    }

    /// Clear all in-flight voice capture and transcription state (Stop / disconnect).
    pub fn clear_voice_activity(&mut self) {
        self.listening = false;
        self.mic_level = 0.0;
        self.transcribing = false;
        self.transcribing_since = None;
        self.pending_ask_text = None;
    }

    /// Clear transient session-owned state when the persistent worker is reset
    /// (mode/scope change, provider switch, or brain restart) so UI never locks up.
    pub fn reset_session_state(&mut self, now: f64) {
        self.current = None;
        self.confirm = None;
        self.flight_target = None;
        self.click_ripple_at = None;
        self.live = false;
        self.local_live = false;
        self.live_detail = None;
        self.local_live_label = None;
        self.local_live_rearm_at = None;
        self.local_live_errors = 0;
        self.clear_voice_activity();
        if self.answer_note.as_deref() == Some("Inserting\u{2026}") {
            self.answer_note = None;
        }
        if !matches!(self.buddy, BuddyState::Done | BuddyState::Error) {
            self.set_buddy(BuddyState::Idle, "", now);
        }
    }

    /// Take the latest recognized voice text waiting to populate the ask field.
    pub fn take_pending_ask_text(&mut self) -> Option<String> {
        self.pending_ask_text.take()
    }

    /// Dynamic placeholder text shown in the popover ask field when empty.
    pub fn ask_placeholder(&self) -> &'static str {
        if self.listening || self.cloud_live() {
            "Listening\u{2026}"
        } else if self.transcribing {
            "Transcribing\u{2026}"
        } else if self.local_live {
            "Waiting for reply\u{2026}"
        } else {
            "Ask Freefall to do something"
        }
    }

    /// The header's status words and their dot.
    pub fn status_word(&self) -> (String, StatusDot) {
        match self.status {
            Status::Off => ("Not connected".into(), StatusDot::Ink3),
            Status::Connecting => ("Connecting".into(), StatusDot::Hold),
            Status::Unreachable => ("Not reachable".into(), StatusDot::Cutaway),
            Status::Connected => match self.buddy {
                BuddyState::Idle | BuddyState::Done => ("Ready".into(), StatusDot::Landed),
                s => (s.word().into(), StatusDot::State(s)),
            },
        }
    }

    /// What is shared, and with whom, in the words of the macOS app.
    pub fn sending_text(&self) -> String {
        let to = super::disclosure::list(&self.recipients);
        let local = self.recipients.is_empty();
        let private = self.capture_mode == CaptureMode::App || self.mode == Mode::Background;
        let app = if self.capture_mode == CaptureMode::App && !self.private_app.trim().is_empty() {
            Some(self.private_app.as_str())
        } else {
            self.target_app.as_deref()
        };
        match (private, app) {
            (true, Some(app)) if local => format!("Private: only {app}, and it stays on this PC"),
            (true, Some(app)) => {
                if self.busy() || self.live {
                    format!("Private: sending only {app} to {to}")
                } else {
                    format!("Private: {app} only, shared with {to} when you ask")
                }
            }
            (true, None) if self.capture_mode == CaptureMode::App => {
                "Private mode: pick an app to share in Settings.".into()
            }
            (true, None) => "Background: click into an app, then open Freefall".into(),
            (false, _) if local => "Your screen and app text stay on this PC".into(),
            (false, _) if self.busy() || self.live => format!("Sending your screen and app text to {to}"),
            (false, _) => format!("Shared with {to} when you ask: your screen and app text"),
        }
    }

    pub fn set_buddy(&mut self, s: BuddyState, text: &str, now: f64) {
        if self.buddy != s || self.buddy_text != text {
            self.buddy = s;
            self.buddy_text = text.to_string();
            self.buddy_since = now;
        }
    }

    /// Done and Error fall back to idle after a moment; speech bubbles, held
    /// action flight targets and click ripples expire automatically.
    pub fn tick(&mut self, now: f64) {
        if matches!(self.buddy, BuddyState::Done | BuddyState::Error) && now - self.buddy_since > 2.5 {
            self.set_buddy(BuddyState::Idle, "", now);
        }
        if self.transcribing
            && self
                .transcribing_since
                .is_some_and(|since| now - since >= TRANSCRIBING_TIMEOUT_S)
        {
            self.transcribing = false;
            self.transcribing_since = None;
        }
        if self.bubble.as_ref().is_some_and(|b| b.expired(now)) {
            self.bubble = None;
        }
        if self
            .flight_target
            .as_ref()
            .and_then(|f| f.hold_until)
            .is_some_and(|until| now >= until)
        {
            self.flight_target = None;
        }
        if self
            .click_ripple_at
            .is_some_and(|at| now - at >= super::companion::CLICK_RIPPLE_S)
        {
            self.click_ripple_at = None;
        }
    }

    /// Advance the confirmation countdown by `dt` seconds. When the countdown
    /// reaches zero (unless hovered), clears the pending confirmation and
    /// returns its `confirm_id` so the caller sends a denial (fail closed).
    pub fn tick_confirm(&mut self, dt: f64) -> Option<String> {
        let expired = if let Some(c) = self.confirm.as_mut() {
            if !c.hovering {
                c.remaining = (c.remaining - dt.max(0.0)).max(0.0);
            }
            c.remaining <= 0.0
        } else {
            false
        };
        if expired {
            let c = self.confirm.take()?;
            return Some(c.id);
        }
        None
    }

    /// `now` is the app clock in seconds, `unix` the wall clock.
    pub fn apply(&mut self, e: SessionEvent, now: f64, unix: i64) {
        match e {
            SessionEvent::Connecting => {
                self.status = Status::Connecting;
            }
            SessionEvent::Connected { brain, voice_local } => {
                self.status = Status::Connected;
                self.brain = Some(brain);
                self.brain_note = None;
                self.voice_local_brain = voice_local;
            }
            SessionEvent::Unreachable { note } => {
                self.status = Status::Unreachable;
                self.brain_note = Some(note);
                self.live = false;
                self.local_live = false;
                self.live_detail = None;
                self.local_live_label = None;
                self.local_live_rearm_at = None;
                self.local_live_errors = 0;
                self.clear_voice_activity();
                self.confirm = None;
                self.flight_target = None;
                self.click_ripple_at = None;
                if self.answer_note.as_deref() == Some("Inserting\u{2026}") {
                    self.answer_note = None;
                }
            }
            SessionEvent::Submitted { text } => {
                self.transcribing = false;
                self.transcribing_since = None;
                self.pending_ask_text = None;
                self.local_live_errors = 0;
                self.answer = None;
                self.answer_note = None;
                self.uipi_note = None;
                self.confirm = None;
                self.flight_target = None;
                self.click_ripple_at = None;
                self.current = Some(Task {
                    title: short_title(&text),
                    full_prompt: text,
                    started: now,
                    steps: Vec::new(),
                    user_origin: true,
                });
                self.set_buddy(BuddyState::Thinking, "Thinking", now);
            }
            SessionEvent::TaskUpdated { title, state, origin } => {
                let trimmed = title.trim();
                let is_user_origin = origin.as_deref() == Some("user");
                let is_active = matches!(state.as_str(), "active" | "running" | "in_progress");
                if self.transcribing
                    && is_user_origin
                    && !trimmed.is_empty()
                    && (is_active || (state == "done" && self.current.is_none()))
                {
                    self.transcribing = false;
                    self.transcribing_since = None;
                    self.local_live_errors = 0;
                    self.pending_ask_text = Some(trimmed.to_string());
                } else if matches!(state.as_str(), "done" | "stopped") {
                    self.transcribing = false;
                    self.transcribing_since = None;
                }
                if let Some(t) = self.current.as_mut() {
                    if let Some(orig) = origin {
                        t.user_origin = orig == "user";
                    }
                    if !trimmed.is_empty() && state != "done" {
                        t.title = short_title(&title);
                    }
                } else if is_active && !trimmed.is_empty() {
                    self.current = Some(Task {
                        title: short_title(&title),
                        full_prompt: title,
                        started: now,
                        steps: Vec::new(),
                        user_origin: is_user_origin,
                    });
                }
            }
            SessionEvent::Label { label, detail } => {
                let s = BuddyState::from_label(&label);
                if matches!(s, BuddyState::Paused | BuddyState::Error | BuddyState::Done) {
                    self.transcribing = false;
                    self.transcribing_since = None;
                }
                // Spoken stop word ("stop" / "停止") while in local Live exits continuous listening.
                if s == BuddyState::Paused && self.local_live {
                    self.stop_local_live(now);
                }
                // Protocol label "Listening" means the brain is idle and ready for
                // the next request, NOT that the user's microphone is open. Only show
                // BuddyState::Listening ("正在聆听") while mic capture or cloud Live is active.
                if s == BuddyState::Listening && !self.listening && !self.cloud_live() {
                    if !matches!(self.buddy, BuddyState::Done | BuddyState::Error) && !self.transcribing {
                        self.set_buddy(BuddyState::Idle, "", now);
                    }
                    return;
                }
                if self.current.is_some() || self.cloud_live() || s != BuddyState::Idle {
                    let text = detail
                        .filter(|d| !d.trim().is_empty())
                        .unwrap_or_else(|| s.word().to_string());
                    self.set_buddy(s, &pill_words(&text), now);
                }
            }
            SessionEvent::Planned { cmd_id, line } => {
                if let (Some(t), Some(text)) = (self.current.as_mut(), step_words(&line)) {
                    t.steps.push(Step {
                        id: cmd_id,
                        line,
                        text,
                        status: StepStatus::Todo,
                        seconds: 0.0,
                        clocks: StepClocks::default(),
                        started: now,
                    });
                    mark_active(t);
                }
            }
            SessionEvent::Result { cmd_id, ok, .. } => {
                if self
                    .flight_target
                    .as_ref()
                    .is_some_and(|f| f.cmd_id == cmd_id && f.hold_until.is_none())
                {
                    self.flight_target = None;
                }
                if let Some(t) = self.current.as_mut() {
                    let prev_end = t
                        .steps
                        .iter()
                        .filter(|s| matches!(s.status, StepStatus::Done | StepStatus::Failed))
                        .map(|s| s.started + s.seconds)
                        .fold(t.started, f64::max);
                    if let Some(s) = t.steps.iter_mut().find(|s| s.id == cmd_id) {
                        let from = s.started.max(prev_end);
                        s.started = from;
                        s.seconds = (now - from).max(0.0);
                        s.status = if ok { StepStatus::Done } else { StepStatus::Failed };
                    }
                    mark_active(t);
                }
            }
            SessionEvent::Clock { cmd_id, clocks } => {
                if let Some(t) = self.current.as_mut()
                    && let Some(s) = t.steps.iter_mut().find(|s| s.id == cmd_id)
                {
                    s.clocks = clocks;
                }
            }
            SessionEvent::SafetyStarted { cmd_id, target } => {
                if let Some((x, y)) = target {
                    self.flight_target = Some(FlightTarget {
                        cmd_id,
                        x,
                        y,
                        hold_until: None,
                    });
                }
            }
            SessionEvent::SafetyFinished {
                cmd_id,
                outcome: _,
                withdrawn,
            } => {
                if withdrawn && self.flight_target.as_ref().is_some_and(|f| f.cmd_id == cmd_id) {
                    self.flight_target = None;
                }
            }
            SessionEvent::PointerAction { cmd_id, x, y, click } => {
                if x.is_finite() && y.is_finite() {
                    self.flight_target = Some(FlightTarget {
                        cmd_id,
                        x,
                        y,
                        hold_until: Some(now + 0.75),
                    });
                    if click {
                        self.click_ripple_at = Some(now);
                    }
                }
            }
            SessionEvent::Said { text } => {
                if !text.trim().is_empty() {
                    if !self.running_as_admin && is_uipi_elevation_message(&text) {
                        let clean = strip_uipi_prefix(&text);
                        self.uipi_note = Some(clean.clone());
                        self.bubble = Some(Bubble::say(clean, now));
                    } else {
                        self.answer = Some(text.clone());
                        self.answer_is_problem = false;
                        self.bubble = Some(Bubble::say(text, now));
                    }
                }
            }
            SessionEvent::Confirm { summary, approved } => {
                self.confirm = None;
                if !approved {
                    self.notice = Some(format!("Declined confirmation for \u{201C}{summary}\u{201D}."));
                }
            }
            SessionEvent::ConfirmRequested {
                id,
                summary,
                countdown_s,
            } => {
                let secs = confirm_wait(countdown_s, self.confirm_countdown_s);
                self.confirm = Some(ConfirmPending {
                    id,
                    summary: summary.clone(),
                    total: secs,
                    remaining: secs,
                    hovering: false,
                    shown_at: now,
                });
                if let Some(t) = self.current.as_mut()
                    && let Some(s) = t
                        .steps
                        .iter_mut()
                        .find(|s| matches!(s.status, StepStatus::Active | StepStatus::Todo))
                {
                    s.status = StepStatus::Waiting;
                }
                self.set_buddy(BuddyState::Waiting, &pill_words(&summary), now);
            }
            SessionEvent::BrainError { code, message } => {
                self.transcribing = false;
                self.transcribing_since = None;
                if self.local_live && code != "insert" {
                    if code == "missing_key" {
                        self.stop_local_live(now);
                    } else {
                        self.local_live_errors = self.local_live_errors.saturating_add(1);
                        if self.local_live_errors >= LOCAL_LIVE_MAX_CONSECUTIVE_ERRORS {
                            self.stop_local_live(now);
                        } else {
                            self.schedule_local_live_rearm(now, LOCAL_LIVE_ERROR_COOLDOWN_S);
                        }
                    }
                }
                if code == "insert" {
                    self.answer_note = Some(message);
                } else if !self.running_as_admin && is_uipi_elevation_message(&message) {
                    let clean = strip_uipi_prefix(&message);
                    self.uipi_note = Some(clean.clone());
                    self.set_buddy(BuddyState::Paused, &pill_words(&clean), now);
                } else if self.busy() && matches!(code.as_str(), "audio" | "audio_empty" | "audio_busy") {
                    // Keep the active task's Now card and Buddy status intact when a stray voice tap fails.
                    self.notice = Some(message);
                } else {
                    self.answer = Some(problem_words(&message));
                    self.answer_is_problem = true;
                    self.set_buddy(BuddyState::Error, &pill_words(&message), now);
                }
            }
            SessionEvent::LiveState { on, provider, error } => {
                // Ignore stale cloud Live-off notifications while local Live is active.
                if !on && self.local_live && error.as_deref().is_none_or(|e| e.trim().is_empty()) {
                    return;
                }
                if !on && self.local_live {
                    // Maintain invariant: `local_live` never stays true when `live` turns false.
                    self.stop_local_live(now);
                }
                self.live = on;
                if on {
                    self.local_live = false;
                    self.local_live_rearm_at = None;
                }
                if let Some(err) = error.filter(|e| !e.trim().is_empty()) {
                    self.live_detail = Some(err.clone());
                    self.notice = Some(err);
                } else if on {
                    self.live_detail = Some(
                        provider
                            .map(|p| format!("Listening and watching ({p})"))
                            .unwrap_or_else(|| "Listening and watching".into()),
                    );
                    self.set_buddy(BuddyState::Listening, "Live", now);
                } else {
                    self.live_detail = None;
                    if !self.busy() {
                        self.set_buddy(BuddyState::Idle, "", now);
                    }
                }
            }
            SessionEvent::LiveTranscript { user, text, is_final } => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    if user {
                        self.pending_ask_text = Some(trimmed.to_string());
                        self.bubble = Some(Bubble::transcript(text, is_final, now));
                    } else {
                        self.bubble = Some(Bubble::say(text.clone(), now));
                        if is_final {
                            self.answer = Some(text);
                            self.answer_is_problem = false;
                        }
                    }
                }
            }
            SessionEvent::LiveActivity {
                user,
                active,
                interrupted,
            } => {
                if interrupted {
                    self.live_detail = Some("Listening".into());
                } else if user && active {
                    self.live_detail = Some("Hearing you".into());
                    self.set_buddy(BuddyState::Listening, "Listening", now);
                } else if !user && active {
                    self.live_detail = Some("Speaking".into());
                    self.set_buddy(BuddyState::Working, "Speaking", now);
                } else if self.live {
                    self.live_detail = Some("Listening and watching".into());
                }
            }
            SessionEvent::Draw(_) | SessionEvent::InkDraw(_) => {}
            SessionEvent::Ended { error, stopped } => {
                self.transcribing = false;
                self.transcribing_since = None;
                self.confirm = None;
                if self.local_live {
                    if stopped {
                        self.stop_local_live(now);
                    } else {
                        self.schedule_local_live_rearm(now, LOCAL_LIVE_POST_TASK_COOLDOWN_S);
                    }
                }
                if stopped || error.is_some() {
                    self.flight_target = None;
                    self.click_ripple_at = None;
                } else if let Some(ft) = self.flight_target.as_mut() {
                    ft.hold_until = Some(ft.hold_until.unwrap_or(now).min(now + 0.45));
                }
                if self.answer_note.as_deref() == Some("Inserting\u{2026}") {
                    self.answer_note = if error.is_none() && !stopped {
                        Some("Inserted".into())
                    } else {
                        None
                    };
                }
                let Some(mut t) = self.current.take() else {
                    if stopped {
                        self.set_buddy(BuddyState::Idle, "", now);
                    } else if let Some(err) = error {
                        if !self.running_as_admin && is_uipi_elevation_message(&err) {
                            let clean = strip_uipi_prefix(&err);
                            self.uipi_note = Some(clean.clone());
                            self.set_buddy(BuddyState::Paused, &pill_words(&clean), now);
                        } else {
                            self.answer = Some(problem_words(&err));
                            self.answer_is_problem = true;
                            self.set_buddy(BuddyState::Error, &pill_words(&problem_words(&err)), now);
                        }
                    }
                    return;
                };
                for s in t.steps.iter_mut() {
                    if matches!(s.status, StepStatus::Active | StepStatus::Waiting) {
                        s.status = StepStatus::Todo;
                    }
                }
                let landed = error.is_none() && !stopped;
                let step_clocks: Vec<StepClocks> = t.steps.iter().map(|s| s.clocks.clone()).collect();
                let has_clocks = step_clocks.iter().any(StepClocks::any);
                self.history.insert(
                    0,
                    Record {
                        title: t.title.clone(),
                        full_prompt: Some(t.full_prompt.clone()),
                        started: unix - (now - t.started).round() as i64,
                        duration: (now - t.started).max(0.0),
                        landed,
                        steps: t.steps.iter().map(|s| s.text.clone()).collect(),
                        step_seconds: t.steps.iter().map(|s| s.seconds).collect(),
                        step_clocks: if has_clocks { step_clocks } else { Vec::new() },
                        lines: t.steps.iter().map(|s| s.line.clone()).collect(),
                        mode: mode_title(self.mode).to_string(),
                    },
                );
                self.history.truncate(HISTORY_LIMIT);
                if stopped {
                    self.set_buddy(BuddyState::Idle, "", now);
                } else if let Some(err) = error {
                    if !self.running_as_admin && is_uipi_elevation_message(&err) {
                        let clean = strip_uipi_prefix(&err);
                        self.uipi_note = Some(clean.clone());
                        self.set_buddy(BuddyState::Paused, &pill_words(&clean), now);
                    } else {
                        self.answer = Some(problem_words(&err));
                        self.answer_is_problem = true;
                        self.set_buddy(BuddyState::Error, &pill_words(&problem_words(&err)), now);
                    }
                } else {
                    self.set_buddy(BuddyState::Done, "Done", now);
                }
            }
        }
    }

    pub fn recent(&self) -> &[Record] {
        &self.history[..self.history.len().min(RECENT_SHOWN)]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusDot {
    Ink3,
    Hold,
    Cutaway,
    Landed,
    State(BuddyState),
}

/// The first unfinished step runs now.
fn mark_active(t: &mut Task) {
    let mut first = true;
    for s in t.steps.iter_mut() {
        if matches!(s.status, StepStatus::Todo | StepStatus::Active) {
            s.status = if first { StepStatus::Active } else { StepStatus::Todo };
            first = false;
        }
    }
}

/// A task title: the request on one line, 60 characters at most.
pub fn short_title(text: &str) -> String {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    cut_words(&one, 60)
}

/// A few plain words on the pill: 40 characters at most, never cut mid-word.
pub fn pill_words(text: &str) -> String {
    cut_words(text.trim(), 40)
}

fn cut_words(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max).collect();
    let at = cut
        .rfind(' ')
        .filter(|&i| cut[..i].chars().count() > max / 2)
        .unwrap_or(cut.len());
    format!("{}\u{2026}", cut[..at].trim_end())
}

/// Plain words for a failure the user sees.
pub fn problem_words(err: &str) -> String {
    let e = err.trim();
    if e.contains("timed out") {
        return "It took too long, so Freefall stopped. Try a smaller step.".into();
    }
    if e.starts_with("cannot reach the brain") {
        return "Freefall can't reach its brain on this PC. Start it, then try again.".into();
    }
    if e == "task stopped" {
        return "The brain stopped this task.".into();
    }
    e.to_string()
}

/// The confirmation pill waits the shorter of the brain's countdown and Settings
/// (matching macOS `ClientSession.confirmWait`). Missing or non-finite values fall
/// back to the 10 s cap; minimum wait is 1 s.
pub fn confirm_wait(requested: f64, limit: f64) -> f64 {
    let cap = if limit.is_finite() && limit > 0.0 { limit } else { 10.0 };
    let asked = if requested.is_finite() && requested > 0.0 {
        requested
    } else {
        cap
    };
    asked.min(cap).max(1.0)
}

/// A step in words, as the Mac app says it ("Clicked", "Typed \"Jev\"").
/// None for bookkeeping lines the user doesn't need to see.
pub fn step_words(line: &str) -> Option<String> {
    let verb = line.split_whitespace().next().unwrap_or("");
    let quoted = || {
        let rest = line.trim_start()[verb.len()..].trim();
        rest.trim_matches('"').to_string()
    };
    match verb {
        "task" | "note" => return None,
        "say" => return Some(format!("Said \u{201C}{}\u{201D}", quoted())),
        "done" => {
            let t = quoted();
            return Some(if t.is_empty() { "Done".into() } else { t });
        }
        "inspect" => return Some("Looked closer".into()),
        "point" => {
            let t = quoted();
            let label = t.rsplit('"').next().unwrap_or("").trim();
            return Some(
                if label.is_empty() || label.chars().all(|c| c.is_ascii_digit() || c == ' ' || c == '#') {
                    "Pointed".into()
                } else {
                    format!("Pointed at \u{201C}{label}\u{201D}")
                },
            );
        }
        _ => {}
    }
    Some(match lines::parse(line) {
        Ok(Line::Type { text }) | Ok(Line::TypeElement { text, .. }) => format!("Typed \u{201C}{text}\u{201D}"),
        Ok(Line::Click { count: 2, .. }) | Ok(Line::Double { .. }) => "Double-clicked".into(),
        Ok(Line::Click { .. }) => "Clicked".into(),
        Ok(Line::Press { keys }) => format!("Pressed {}", keys.join("+")),
        Ok(Line::Scroll { .. }) => "Scrolled".into(),
        Ok(Line::Drag { .. }) => "Dragged".into(),
        Ok(Line::Move { .. }) => "Moved".into(),
        Ok(Line::Wait { ms }) => format!("Waited {ms} ms"),
        Ok(Line::PressElement { .. }) => "Pressed".into(),
        Ok(Line::FocusElement { .. }) => "Focused".into(),
        Ok(Line::Open { target }) => format!("Opened {target}"),
        Ok(Line::Copy { .. }) => "Copied area".into(),
        Ok(Line::Hold { key }) => format!("Held {key}"),
        Ok(Line::Release { key }) => format!("Let go of {key}"),
        Ok(Line::ClearInk) => "Cleared drawings".into(),
        Ok(Line::Draw(spec)) => match spec.shape {
            DrawShape::Box | DrawShape::Highlight => "Highlighted".into(),
            DrawShape::Circle | DrawShape::Ellipse => "Circled".into(),
            DrawShape::Arrow | DrawShape::Line => "Pointed".into(),
            DrawShape::Step => format!("Marked step {}", spec.step.unwrap_or(1)),
            DrawShape::Label | DrawShape::Card | DrawShape::Text => "Added note".into(),
            DrawShape::Pen | DrawShape::Marker | DrawShape::Stroke => "Drew on screen".into(),
            DrawShape::Erase => "Erased drawing".into(),
            DrawShape::Answer => "Showed answer".into(),
        },
        _ => line.to_string(),
    })
}

/// "0:07"
pub fn elapsed(s: f64) -> String {
    let s = s.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// "0.9 s", "12 s", "3 min", "2 h"
pub fn format_duration(s: f64) -> String {
    if s < 10.0 {
        format!("{s:.1} s")
    } else if s < 60.0 {
        format!("{s:.0} s")
    } else if s < 3600.0 {
        format!("{:.0} min", s / 60.0)
    } else {
        format!("{:.0} h", s / 3600.0)
    }
}

/// "5 m", "3 h", "2 d"
pub fn ago(started: i64, unix_now: i64) -> String {
    let s = (unix_now - started).max(0);
    if s < 3600 {
        format!("{} m", (s / 60).max(1))
    } else if s < 86400 {
        format!("{} h", s / 3600)
    } else {
        format!("{} d", s / 86400)
    }
}

pub fn mode_title(m: Mode) -> &'static str {
    match m {
        Mode::DryRun => "Dry-run",
        Mode::Background => "Background",
        Mode::Drive => "Drive",
        Mode::Guide => "Guide",
    }
}

pub fn mode_note(m: Mode) -> &'static str {
    match m {
        Mode::DryRun => "Shows what it would do. Nothing is clicked.",
        Mode::Background => "Acts in your apps while you keep working. Your pointer stays put.",
        Mode::Drive => "Uses your real mouse and keyboard. Move to take over.",
        Mode::Guide => "Explains, points and draws. You do the clicking; it never acts.",
    }
}

pub const MODES: [Mode; 4] = [Mode::DryRun, Mode::Background, Mode::Drive, Mode::Guide];

fn normalize_app_stem(name: &str) -> &str {
    let trimmed = name.trim();
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    if base.len() >= 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
        &base[..base.len() - 4]
    } else {
        base
    }
}

/// Whether Drive mode may restore foreground focus from Freefall's hidden
/// popover back to `target_app`. In Private (`CaptureMode::App`) mode, only
/// windows belonging to the bound `private_app` may be brought forward so
/// another unshared app is never activated.
pub fn should_restore_drive_target(
    effective_mode: Mode,
    capture_mode: crate::ui::store::CaptureMode,
    private_app: &str,
    target_app: Option<&str>,
) -> bool {
    if effective_mode != Mode::Drive {
        return false;
    }
    if capture_mode != crate::ui::store::CaptureMode::App {
        return true;
    }
    let want = normalize_app_stem(private_app);
    let Some(got) = target_app.map(normalize_app_stem).filter(|s| !s.is_empty()) else {
        return false;
    };
    !want.is_empty() && got.eq_ignore_ascii_case(want)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(m: &mut Model, events: Vec<SessionEvent>) {
        for (i, e) in events.into_iter().enumerate() {
            m.apply(e, i as f64, 1_000_000 + i as i64);
        }
    }

    #[test]
    fn a_task_moves_from_now_to_recent() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        run(
            &mut m,
            vec![
                SessionEvent::Connected {
                    brain: "demo".into(),
                    voice_local: false,
                },
                SessionEvent::Submitted {
                    text: "search   for Jev".into(),
                },
                SessionEvent::Label {
                    label: "Working".into(),
                    detail: None,
                },
                SessionEvent::Planned {
                    cmd_id: "c1".into(),
                    line: "click 10 20".into(),
                },
                SessionEvent::Planned {
                    cmd_id: "c2".into(),
                    line: "type \"Jev\"".into(),
                },
                SessionEvent::Planned {
                    cmd_id: "c3".into(),
                    line: "task done 1".into(),
                },
            ],
        );
        let t = m.current.as_ref().unwrap();
        assert_eq!(t.title, "search for Jev");
        assert_eq!(
            t.steps.iter().map(|s| (s.text.as_str(), s.status)).collect::<Vec<_>>(),
            vec![
                ("Clicked", StepStatus::Active),
                ("Typed \u{201C}Jev\u{201D}", StepStatus::Todo)
            ]
        );
        assert_eq!(m.buddy, BuddyState::Working);
        assert_eq!(m.status_word().0, "Working");
        m.apply(
            SessionEvent::Result {
                cmd_id: "c1".into(),
                ok: true,
                error: None,
            },
            7.0,
            1_000_007,
        );
        assert_eq!(m.current.as_ref().unwrap().steps[1].status, StepStatus::Active);
        m.apply(
            SessionEvent::Said {
                text: "Found it".into(),
            },
            8.0,
            1_000_008,
        );
        m.apply(
            SessionEvent::Ended {
                error: None,
                stopped: false,
            },
            9.0,
            1_000_009,
        );
        assert!(m.current.is_none());
        assert_eq!(m.recent()[0].title, "search for Jev");
        assert_eq!(m.recent()[0].prompt(), "search   for Jev");
        assert!(m.recent()[0].landed);
        assert_eq!(m.answer.as_deref(), Some("Found it"));
        assert_eq!(m.buddy, BuddyState::Done);
        m.tick(20.0);
        assert_eq!(m.buddy, BuddyState::Idle);
        assert_eq!(m.status_word().0, "Ready");
    }

    #[test]
    fn confirm_countdown_pauses_on_hover_and_expires_closed() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        m.apply(
            SessionEvent::ConfirmRequested {
                id: "k1".into(),
                summary: "Press Return".into(),
                countdown_s: 5.0,
            },
            1.0,
            100,
        );
        assert_eq!(m.buddy, BuddyState::Waiting);
        m.confirm.as_mut().unwrap().hovering = true;
        assert_eq!(m.tick_confirm(10.0), None);
        assert_eq!(m.confirm.as_ref().unwrap().remaining, 5.0);
        m.confirm.as_mut().unwrap().hovering = false;
        assert_eq!(m.tick_confirm(5.0), Some("k1".into()));
        assert!(m.confirm.is_none());
    }

    #[test]
    fn a_failure_is_said_plainly() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        run(
            &mut m,
            vec![
                SessionEvent::Submitted { text: "x".into() },
                SessionEvent::Ended {
                    error: Some("cannot reach the brain: refused".into()),
                    stopped: false,
                },
            ],
        );
        assert!(m.answer_is_problem);
        assert!(m.answer.unwrap().contains("can't reach its brain"));
        assert!(!m.history[0].landed);
        assert_eq!(m.buddy, BuddyState::Error);
    }

    #[test]
    fn words_for_lines() {
        assert_eq!(step_words("press ctrl+s").unwrap(), "Pressed control+s");
        assert_eq!(step_words("wait 300").unwrap(), "Waited 300 ms");
        assert_eq!(step_words("say \"hi there\"").unwrap(), "Said \u{201C}hi there\u{201D}");
        assert_eq!(step_words("note \"x\""), None);
        assert_eq!(step_words("box 10 20 30 40").unwrap(), "Highlighted");
        assert_eq!(step_words("copy 10 20 30 40").unwrap(), "Copied area");
        assert_eq!(elapsed(67.0), "1:07");
        assert_eq!(format_duration(0.94), "0.9 s");
        assert_eq!(ago(0, 7200), "2 h");
        assert_eq!(
            pill_words("one two three four five six seven eight nine ten eleven"),
            "one two three four five six seven eight\u{2026}"
        );
    }

    #[test]
    fn sharing_is_named() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        assert_eq!(m.sending_text(), "Your screen and app text stay on this PC");
        m.recipients = vec!["Anthropic".into(), "OpenAI".into()];
        assert_eq!(
            m.sending_text(),
            "Shared with Anthropic and OpenAI when you ask: your screen and app text"
        );
        m.mode = Mode::Background;
        m.target_app = Some("Notepad".into());
        assert_eq!(
            m.sending_text(),
            "Private: Notepad only, shared with Anthropic and OpenAI when you ask"
        );
    }

    #[test]
    fn voice_running_task_and_unreachable_cleanup() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        m.apply(
            SessionEvent::TaskUpdated {
                title: "Open Notepad".into(),
                state: "running".into(),
                origin: Some("user".into()),
            },
            1.0,
            1000,
        );
        assert!(m.current.is_some());
        m.apply(
            SessionEvent::ConfirmRequested {
                id: "cf_1".into(),
                summary: "Send".into(),
                countdown_s: 3.0,
            },
            2.0,
            1001,
        );
        assert!(m.confirm.is_some());
        m.listening = true;
        m.apply(
            SessionEvent::Unreachable {
                note: "lost brain".into(),
            },
            3.0,
            1002,
        );
        assert!(m.confirm.is_none());
        assert!(!m.listening);
        assert!(m.flight_target.is_none());

        // Stopped when no current task still returns buddy to Idle.
        m.current = None;
        m.set_buddy(BuddyState::Thinking, "Thinking", 4.0);
        m.apply(
            SessionEvent::Ended {
                error: None,
                stopped: true,
            },
            5.0,
            1004,
        );
        assert_eq!(m.buddy, BuddyState::Idle);
    }

    #[test]
    fn brain_idle_listening_label_never_fakes_active_mic_state() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        m.apply(
            SessionEvent::Connected {
                brain: "freefall/0.2".into(),
                voice_local: true,
            },
            1.0,
            1000,
        );
        // Brain emits protocol label "Listening" when idle/ready; mic is NOT open.
        m.apply(
            SessionEvent::Label {
                label: "Listening".into(),
                detail: None,
            },
            1.1,
            1000,
        );
        assert_eq!(m.buddy, BuddyState::Idle);
        assert_eq!(m.status_word().0, "Ready");

        // After a task ends with Done, trailing brain "Listening" must not overwrite Done.
        m.apply(SessionEvent::Submitted { text: "hi".into() }, 2.0, 1001);
        m.apply(
            SessionEvent::Ended {
                error: None,
                stopped: false,
            },
            3.0,
            1002,
        );
        assert_eq!(m.buddy, BuddyState::Done);
        m.apply(
            SessionEvent::Label {
                label: "Listening".into(),
                detail: None,
            },
            3.1,
            1002,
        );
        assert_eq!(m.buddy, BuddyState::Done);
        m.tick(6.0);
        assert_eq!(m.buddy, BuddyState::Idle);
        assert_eq!(m.status_word().0, "Ready");

        // When Live or active mic listening IS on, BuddyState::Listening is preserved.
        m.listening = true;
        m.apply(
            SessionEvent::Label {
                label: "Listening".into(),
                detail: None,
            },
            7.0,
            1006,
        );
        assert_eq!(m.buddy, BuddyState::Listening);
        assert_eq!(m.status_word().0, "Listening");
    }

    #[test]
    fn voice_lifecycle_updates_placeholder_and_syncs_transcript_to_ask_field() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        assert_eq!(m.ask_placeholder(), "Ask Freefall to do something");

        m.begin_listening();
        assert_eq!(m.ask_placeholder(), "Listening\u{2026}");

        m.end_listening(true, 1.0);
        assert!(m.transcribing);
        assert_eq!(m.ask_placeholder(), "Transcribing\u{2026}");

        // Stray idle "Listening" label while transcribing must not clear transcribing state.
        m.apply(
            SessionEvent::Label {
                label: "Listening".into(),
                detail: None,
            },
            1.1,
            1000,
        );
        assert!(m.transcribing);
        assert_eq!(m.ask_placeholder(), "Transcribing\u{2026}");

        // Brain starts the transcribed user task -> queues full transcript for the ask field.
        m.apply(
            SessionEvent::TaskUpdated {
                title: "  打开记事本并写一段话  ".into(),
                state: "active".into(),
                origin: Some("user".into()),
            },
            1.3,
            1000,
        );
        assert!(!m.transcribing);
        assert_eq!(m.ask_placeholder(), "Ask Freefall to do something");
        assert_eq!(m.take_pending_ask_text().as_deref(), Some("打开记事本并写一段话"));
        assert_eq!(m.take_pending_ask_text(), None);

        // Task completes -> does not re-queue stale text or enter transcribing again.
        m.apply(
            SessionEvent::Ended {
                error: None,
                stopped: false,
            },
            3.0,
            1002,
        );
        assert!(!m.transcribing);
        assert_eq!(m.take_pending_ask_text(), None);

        // Starting the next voice turn clears any leftover queued text.
        m.begin_listening();
        assert_eq!(m.ask_placeholder(), "Listening\u{2026}");
        assert_eq!(m.take_pending_ask_text(), None);
    }

    #[test]
    fn voice_transcribing_clears_on_error_stop_word_and_timeout() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());

        // Audio error clears transcribing.
        m.begin_listening();
        m.end_listening(true, 1.0);
        m.apply(
            SessionEvent::BrainError {
                code: "audio".into(),
                message: "No speech heard".into(),
            },
            1.4,
            1000,
        );
        assert!(!m.transcribing);
        assert_eq!(m.ask_placeholder(), "Ask Freefall to do something");
        assert_eq!(m.take_pending_ask_text(), None);

        // Spoken stop word emits Paused label without starting a task -> clears transcribing.
        m.begin_listening();
        m.end_listening(true, 2.0);
        m.apply(
            SessionEvent::Label {
                label: "Paused".into(),
                detail: None,
            },
            2.3,
            1001,
        );
        assert!(!m.transcribing);
        assert_eq!(m.take_pending_ask_text(), None);

        // Model-origin task must not overwrite the ask field.
        m.begin_listening();
        m.end_listening(true, 3.0);
        m.apply(
            SessionEvent::TaskUpdated {
                title: "internal subtask".into(),
                state: "active".into(),
                origin: Some("model".into()),
            },
            3.2,
            1002,
        );
        assert!(m.transcribing);
        assert_eq!(m.take_pending_ask_text(), None);

        // Must NOT prematurely time out at 20 s (below the 30 s STT / MaxDuration window),
        // and must still clear once past TRANSCRIBING_TIMEOUT_S.
        m.tick(23.5);
        assert!(m.transcribing);
        m.tick(3.0 + TRANSCRIBING_TIMEOUT_S + 0.5);
        assert!(!m.transcribing);
        assert_eq!(m.ask_placeholder(), "Ask Freefall to do something");
    }

    #[test]
    fn typed_submit_and_live_transcript_ask_field_rules() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());

        // Typed submission does NOT re-populate the ask field on TaskUpdated.
        m.apply(
            SessionEvent::Submitted {
                text: "open calc".into(),
            },
            1.0,
            1000,
        );
        m.apply(
            SessionEvent::TaskUpdated {
                title: "open calc".into(),
                state: "active".into(),
                origin: Some("user".into()),
            },
            1.1,
            1000,
        );
        assert_eq!(m.take_pending_ask_text(), None);

        // Fast instant voice command that lands straight in "done" while idle still syncs.
        m.apply(
            SessionEvent::Ended {
                error: None,
                stopped: false,
            },
            1.5,
            1000,
        );
        m.begin_listening();
        m.end_listening(true, 2.0);
        m.apply(
            SessionEvent::TaskUpdated {
                title: "scroll down".into(),
                state: "done".into(),
                origin: Some("user".into()),
            },
            2.1,
            1001,
        );
        assert!(!m.transcribing);
        assert_eq!(m.take_pending_ask_text().as_deref(), Some("scroll down"));

        // Live user transcript syncs to the ask field; assistant reply does not.
        m.apply(
            SessionEvent::LiveTranscript {
                user: true,
                text: "打开浏览器".into(),
                is_final: true,
            },
            3.0,
            1002,
        );
        assert_eq!(m.take_pending_ask_text().as_deref(), Some("打开浏览器"));
        m.apply(
            SessionEvent::LiveTranscript {
                user: false,
                text: "好的，我来打开。".into(),
                is_final: true,
            },
            3.5,
            1002,
        );
        assert_eq!(m.take_pending_ask_text(), None);
    }

    #[test]
    fn local_live_auto_rearms_after_task_and_pauses_during_tts_speech() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 10.0);
        assert!(m.live && m.local_live && !m.cloud_live());
        assert_eq!(m.live_detail.as_deref(), Some("Local Live (Qwen3-ASR 1.7B)"));

        // Immediate start on first tick.
        assert_eq!(m.step_local_live(10.0, false), LocalLiveStep::StartMic);
        m.begin_listening();
        assert_eq!(m.ask_placeholder(), "Listening\u{2026}");

        // While actively listening with no TTS, tick is a no-op.
        assert_eq!(m.step_local_live(10.5, false), LocalLiveStep::None);

        // 800 ms pause ends turn -> enters transcribing -> waits while task runs.
        m.end_listening(true, 12.0);
        assert_eq!(m.ask_placeholder(), "Transcribing\u{2026}");
        assert_eq!(m.step_local_live(12.2, false), LocalLiveStep::None);
        assert_eq!(m.live_detail.as_deref(), Some("Waiting for reply\u{2026}"));

        // Brain starts user task -> syncs recognized text, still does not re-arm while busy.
        m.apply(
            SessionEvent::TaskUpdated {
                title: "打开记事本".into(),
                state: "active".into(),
                origin: Some("user".into()),
            },
            12.3,
            1000,
        );
        assert_eq!(m.take_pending_ask_text().as_deref(), Some("打开记事本"));
        assert_eq!(m.ask_placeholder(), "Waiting for reply\u{2026}");
        assert_eq!(m.step_local_live(13.0, false), LocalLiveStep::None);

        // Task finishes -> schedules post-task cooldown.
        m.apply(
            SessionEvent::Ended {
                error: None,
                stopped: false,
            },
            14.0,
            1002,
        );
        // If TTS is speaking after the task ends, hold off re-arming until cooldown after TTS finishes.
        assert_eq!(m.step_local_live(14.5, true), LocalLiveStep::None);
        assert_eq!(m.live_detail.as_deref(), Some("Speaking reply \u{2014} mic paused"));
        assert_eq!(m.step_local_live(15.0, true), LocalLiveStep::None);
        // TTS stops at t=15.0 -> cooldown until 15.45.
        assert_eq!(m.step_local_live(15.3, false), LocalLiveStep::None);
        assert_eq!(m.step_local_live(15.46, false), LocalLiveStep::StartMic);

        // If TTS unexpectedly begins while mic is open, pause mic immediately to prevent echo loop.
        m.begin_listening();
        assert_eq!(m.step_local_live(16.0, true), LocalLiveStep::PauseMicForSpeech);
        m.end_listening(false, 16.0);
        assert_eq!(m.step_local_live(16.2, false), LocalLiveStep::None);
        assert_eq!(m.step_local_live(16.46, false), LocalLiveStep::StartMic);
    }

    #[test]
    fn local_live_exits_cleanly_on_stop_word_ended_stopped_and_error_cap() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());

        // 1) Spoken stop word emits Paused label -> exits local Live completely.
        m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 1.0);
        m.apply(
            SessionEvent::Label {
                label: "Paused".into(),
                detail: None,
            },
            2.0,
            1000,
        );
        assert!(!m.live && !m.local_live);
        assert_eq!(m.step_local_live(5.0, false), LocalLiveStep::None);

        // 2) Ended with stopped=true exits local Live.
        m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 6.0);
        m.apply(SessionEvent::Submitted { text: "hi".into() }, 6.1, 1001);
        m.apply(
            SessionEvent::Ended {
                error: None,
                stopped: true,
            },
            6.5,
            1001,
        );
        assert!(!m.live && !m.local_live);

        // 3) Missing key exits local Live immediately.
        m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 7.0);
        m.apply(
            SessionEvent::BrainError {
                code: "missing_key".into(),
                message: "No API key".into(),
            },
            7.2,
            1002,
        );
        assert!(!m.live && !m.local_live);

        // 4) Transient audio errors retry up to cap, reset on accepted task, and exit on cap.
        m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 10.0);
        for k in 0..(LOCAL_LIVE_MAX_CONSECUTIVE_ERRORS - 1) {
            m.apply(
                SessionEvent::BrainError {
                    code: "audio".into(),
                    message: "Ignored background speech noise".into(),
                },
                10.5 + k as f64,
                1005,
            );
            assert!(m.local_live, "transient error {} should keep local Live alive", k + 1);
        }
        // Accepted task resets consecutive error counter.
        m.begin_listening();
        m.end_listening(true, 15.0);
        m.apply(
            SessionEvent::TaskUpdated {
                title: "打开计算器".into(),
                state: "active".into(),
                origin: Some("user".into()),
            },
            15.2,
            1006,
        );
        m.apply(
            SessionEvent::Ended {
                error: None,
                stopped: false,
            },
            16.0,
            1007,
        );
        for _ in 0..LOCAL_LIVE_MAX_CONSECUTIVE_ERRORS {
            m.apply(
                SessionEvent::BrainError {
                    code: "audio".into(),
                    message: "speech backend failed".into(),
                },
                17.0,
                1008,
            );
        }
        assert!(
            !m.live && !m.local_live,
            "consecutive error cap must stop runaway retries"
        );

        // 5) Stale benign cloud LiveState(on=false) never kills active local Live,
        //    while an error LiveState(on=false, error=Some) exits cleanly without split-brain.
        m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 20.0);
        m.apply(
            SessionEvent::LiveState {
                on: false,
                provider: None,
                error: None,
            },
            20.1,
            1009,
        );
        assert!(m.live && m.local_live);
        m.apply(
            SessionEvent::LiveState {
                on: false,
                provider: None,
                error: Some("live session closed".into()),
            },
            20.2,
            1010,
        );
        assert!(!m.live && !m.local_live);
        assert_eq!(m.step_local_live(25.0, false), LocalLiveStep::None);
    }

    #[test]
    fn confirm_wait_caps_to_settings_and_handles_invalid_values() {
        assert_eq!(confirm_wait(15.0, 3.0), 3.0);
        assert_eq!(confirm_wait(2.0, 5.0), 2.0);
        assert_eq!(confirm_wait(f64::NAN, 4.0), 4.0);
        assert_eq!(confirm_wait(0.0, 0.0), 10.0);
        assert_eq!(confirm_wait(0.2, 5.0), 1.0);

        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        m.confirm_countdown_s = 3.0;
        m.apply(
            SessionEvent::ConfirmRequested {
                id: "cf_cap".into(),
                summary: "Send email".into(),
                countdown_s: 30.0,
            },
            1.0,
            1000,
        );
        let c = m.confirm.unwrap();
        assert_eq!(c.total, 3.0);
        assert_eq!(c.remaining, 3.0);
    }

    #[test]
    fn cut_words_handles_cjk_char_boundaries_and_insert_note_lifecycle() {
        // 45 CJK chars with an early ASCII space at char 10 must not chop off 75% of the title.
        let s = format!("{} {}", "中".repeat(10), "文".repeat(35));
        let cut = pill_words(&s);
        assert!(cut.chars().count() >= 35, "cut too aggressively: {cut}");

        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        m.answer = Some("Hello".into());
        m.answer_note = Some("Inserting\u{2026}".into());
        m.apply(
            SessionEvent::Ended {
                error: None,
                stopped: false,
            },
            1.0,
            1000,
        );
        assert_eq!(m.answer_note.as_deref(), Some("Inserted"));

        // Failed insert keeps its specific error note on subsequent Ended.
        m.answer_note = Some("Inserting\u{2026}".into());
        m.apply(
            SessionEvent::BrainError {
                code: "insert".into(),
                message: "Insert did not run".into(),
            },
            2.0,
            1001,
        );
        m.apply(
            SessionEvent::Ended {
                error: None,
                stopped: false,
            },
            2.1,
            1001,
        );
        assert_eq!(m.answer_note.as_deref(), Some("Insert did not run"));
    }

    #[test]
    fn enter_approves_only_a_confirmation_it_was_pressed_for() {
        let c = ConfirmPending {
            id: "c1".into(),
            summary: "Send".into(),
            total: 10.0,
            remaining: 10.0,
            hovering: true,
            shown_at: 5.0,
        };
        // Typed ahead: too soon after it appeared.
        assert!(!enter_approves(&c, 5.1, true, true));
        assert!(enter_approves(&c, 5.4, true, true));
        // Text in the ask field: Enter asks it instead.
        assert!(!enter_approves(&c, 6.0, true, false));
        // Another app in front, even with the pointer over the pill.
        assert!(!enter_approves(&c, 6.0, false, true));
    }

    #[test]
    fn pointer_action_holds_flight_target_and_triggers_expiring_click_ripple() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        m.apply(
            SessionEvent::PointerAction {
                cmd_id: "c1".into(),
                x: 640.0,
                y: 360.0,
                click: true,
            },
            1.0,
            1000,
        );
        assert_eq!(m.flight_target.as_ref().map(|f| (f.x, f.y)), Some((640.0, 360.0)));
        assert_eq!(m.click_ripple_at, Some(1.0));

        // Fast command Result does not immediately yank the Drop off a PointerAction target.
        m.apply(
            SessionEvent::Result {
                cmd_id: "c1".into(),
                ok: true,
                error: None,
            },
            1.01,
            1000,
        );
        assert!(m.flight_target.is_some());

        // Click ripple expires after CLICK_RIPPLE_S, flight target expires after hold window.
        m.tick(1.50);
        assert_eq!(m.click_ripple_at, None);
        assert!(m.flight_target.is_some());
        m.tick(1.80);
        assert_eq!(m.flight_target, None);

        // User stop immediately clears both.
        m.apply(
            SessionEvent::PointerAction {
                cmd_id: "c2".into(),
                x: 100.0,
                y: 200.0,
                click: true,
            },
            2.0,
            1001,
        );
        m.apply(
            SessionEvent::Ended {
                error: None,
                stopped: true,
            },
            2.05,
            1001,
        );
        assert_eq!(m.flight_target, None);
        assert_eq!(m.click_ripple_at, None);
    }

    #[test]
    fn restore_drive_target_respects_mode_and_private_isolation() {
        use crate::ui::store::CaptureMode;
        assert!(should_restore_drive_target(
            Mode::Drive,
            CaptureMode::Screen,
            "",
            Some("WPS")
        ));
        assert!(should_restore_drive_target(Mode::Drive, CaptureMode::Screen, "", None));
        assert!(!should_restore_drive_target(
            Mode::Background,
            CaptureMode::Screen,
            "",
            Some("WPS")
        ));
        assert!(!should_restore_drive_target(
            Mode::DryRun,
            CaptureMode::Screen,
            "",
            Some("WPS")
        ));
        assert!(!should_restore_drive_target(
            Mode::Guide,
            CaptureMode::Screen,
            "",
            Some("WPS")
        ));
        // Private mode fails closed: only restores focus to the bound private_app (stem or .exe/path).
        assert!(should_restore_drive_target(
            Mode::Drive,
            CaptureMode::App,
            "Notepad",
            Some("notepad")
        ));
        assert!(should_restore_drive_target(
            Mode::Drive,
            CaptureMode::App,
            r"C:\Windows\System32\notepad.exe",
            Some("Notepad")
        ));
        assert!(should_restore_drive_target(
            Mode::Drive,
            CaptureMode::App,
            "notepad.EXE",
            Some("notepad.exe")
        ));
        assert!(!should_restore_drive_target(
            Mode::Drive,
            CaptureMode::App,
            "Notepad",
            Some("Chrome")
        ));
        assert!(!should_restore_drive_target(
            Mode::Drive,
            CaptureMode::App,
            "Notepad",
            None
        ));
        assert!(!should_restore_drive_target(
            Mode::Drive,
            CaptureMode::App,
            "",
            Some("Notepad")
        ));
    }

    #[test]
    fn reset_session_state_and_local_live_busy_guard_prevent_lockout() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        m.start_local_live(Some("Qwen3-ASR 1.7B".into()), 1.0);
        m.begin_listening();
        m.apply(
            SessionEvent::Submitted {
                text: "Open WPS".into(),
            },
            1.2,
            1000,
        );
        m.answer_note = Some("Inserting\u{2026}".into());
        // Local Live must pause an unexpectedly open mic while a task is busy.
        assert_eq!(m.step_local_live(1.3, false), LocalLiveStep::PauseMicForSpeech);

        // Stray voice error during an active task surfaces as notice without overwriting buddy to Error.
        m.set_buddy(BuddyState::Working, "Working", 1.4);
        m.apply(
            SessionEvent::BrainError {
                code: "audio_empty".into(),
                message: "No audio".into(),
            },
            1.5,
            1000,
        );
        assert_eq!(m.notice.as_deref(), Some("No audio"));
        assert_eq!(m.buddy, BuddyState::Working);

        // Full session reset clears task, live, local_live, listening, confirm, and Inserting… note.
        m.reset_session_state(2.0);
        assert!(!m.busy());
        assert!(!m.live);
        assert!(!m.local_live);
        assert!(!m.listening);
        assert!(m.confirm.is_none());
        assert!(m.answer_note.is_none());
        assert_eq!(m.buddy, BuddyState::Idle);
    }

    #[test]
    fn uipi_elevation_message_sets_actionable_uipi_note_only_when_not_admin() {
        assert!(is_uipi_elevation_message(
            "uipi: Taskmgr.exe runs as administrator and blocks input from standard Freefall"
        ));
        assert!(is_uipi_elevation_message(
            "Taskmgr.exe runs as administrator and blocks input from standard Freefall; act on it yourself or restart Freefall as administrator"
        ));
        assert!(!is_uipi_elevation_message("Opened Notepad successfully."));

        let mut std_user = Model::new("Ctrl+Space", true, Vec::new());
        std_user.running_as_admin = false;
        std_user.apply(
            SessionEvent::Said {
                text: "Taskmgr.exe runs as administrator and blocks input from standard Freefall; act on it yourself or restart Freefall as administrator".into(),
            },
            1.0,
            100,
        );
        assert!(std_user.uipi_note.is_some());
        assert!(
            std_user.answer.is_none(),
            "avoid duplicating the UIPI banner into the answer card"
        );

        // Submitting a new task clears the previous UIPI notice.
        std_user.apply(
            SessionEvent::Submitted {
                text: "open notepad".into(),
            },
            2.0,
            101,
        );
        assert!(std_user.uipi_note.is_none());

        // Active task ending with an uppercase UIPI error also surfaces the banner without duplicating answer.
        std_user.apply(
            SessionEvent::Ended {
                error: Some("UIPI: regedit.exe runs as administrator and blocks input".into()),
                stopped: false,
            },
            2.5,
            102,
        );
        assert_eq!(
            std_user.uipi_note.as_deref(),
            Some("regedit.exe runs as administrator and blocks input")
        );
        assert!(std_user.answer.is_none());

        // When already running as administrator, never surface a restart-as-admin banner.
        let mut admin = Model::new("Ctrl+Space", true, Vec::new());
        admin.running_as_admin = true;
        admin.apply(
            SessionEvent::Said {
                text: "Taskmgr.exe runs as administrator and blocks input from standard Freefall; act on it yourself or restart Freefall as administrator".into(),
            },
            1.0,
            100,
        );
        assert!(admin.uipi_note.is_none());
    }

    #[test]
    fn frame_timer_interval_drops_to_low_power_when_idle_and_promotes_when_active() {
        let idle = TimerDemand::default();
        assert_eq!(frame_timer_interval_ms(idle), TIMER_IDLE_MS);

        // Settled companion following a stationary pointer runs at gentle 200 ms.
        assert_eq!(
            frame_timer_interval_ms(TimerDemand {
                companion_following: true,
                companion_settled: true,
                ..idle
            }),
            TIMER_COMPANION_REST_MS
        );
        // Moving companion, visible popover, active task, voice, confirm, speech, or overlay -> 16 ms (60 Hz).
        for active in [
            TimerDemand {
                companion_following: true,
                companion_settled: false,
                ..idle
            },
            TimerDemand {
                popover_visible: true,
                ..idle
            },
            TimerDemand { busy: true, ..idle },
            TimerDemand {
                confirm_open: true,
                ..idle
            },
            TimerDemand {
                voice_active: true,
                ..idle
            },
            TimerDemand { speaking: true, ..idle },
            TimerDemand {
                animating_overlay: true,
                ..idle
            },
        ] {
            assert_eq!(frame_timer_interval_ms(active), TIMER_ACTIVE_MS, "{active:?}");
        }
    }
}
