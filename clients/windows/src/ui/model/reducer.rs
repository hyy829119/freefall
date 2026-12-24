//! State machine transitions for [`Model`] (`Model::apply`, timers, confirmations, and voice state).

use freefall_client_core::protocol::Mode;

use super::format::mark_active;
use super::*;
use crate::ui::store::CaptureMode;
use crate::ui::theme::BuddyState;
use crate::ui::{companion, disclosure};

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
        let to = disclosure::list(&self.recipients);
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
            .is_some_and(|at| now - at >= companion::CLICK_RIPPLE_S)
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
                if s == BuddyState::Listening && matches!(detail.as_deref(), Some("wake_standby" | "wake_armed")) {
                    // Wake-phrase standby filtered ambient speech or armed the 15 s wake window:
                    // release `transcribing` immediately and re-arm Local Live without error spam.
                    self.transcribing = false;
                    self.transcribing_since = None;
                    self.local_live_errors = 0;
                    if self.local_live {
                        if !self.busy() && self.confirm.is_none() {
                            let delay = if detail.as_deref() == Some("wake_armed") {
                                LOCAL_LIVE_POST_TTS_COOLDOWN_S
                            } else {
                                LOCAL_LIVE_QUIET_REARM_S
                            };
                            self.schedule_local_live_rearm(now, delay);
                        }
                    } else if detail.as_deref() == Some("wake_standby") && !self.busy() {
                        self.notice = Some(
                            "Offline wake phrase gate is on. Say \u{201C}Hey Freefall\u{201D} or \u{201C}你好 Freefall\u{201D} first, or turn it off in Settings > Voice."
                                .into(),
                        );
                    }
                    if !self.busy() && !self.listening && !self.cloud_live() {
                        self.set_buddy(BuddyState::Idle, "", now);
                    }
                    return;
                }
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
