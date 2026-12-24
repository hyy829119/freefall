//! What the Windows app shows, as one model: the brain's status, the mode,
//! the task running now with its steps, the latest answer, recent tasks,
//! interactive confirmations, live voice state and companion speech bubble.
//! The session worker ([`super::worker`]) sends [`SessionEvent`]s; the
//! window code calls [`Model::apply`] and redraws. Same states and words as
//! the macOS app's `AppState`.

mod format;
mod reducer;
#[cfg(test)]
mod tests;

pub use format::*;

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
pub(super) fn strip_uipi_prefix(text: &str) -> String {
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
