//! Hold-to-talk mic, local/cloud Live voice, TTS playback, mic test, and custom vocabulary.

use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::session::BgMsg;
use super::{App, PageKind, WM_APP_EVENT, unix_now};
use crate::ui::brain::{self, LOCAL_SPEECH_MODELS};
use crate::ui::draw::FieldId;
use crate::ui::vocab::{self, MicTestState};
use crate::ui::worker::WorkerCmd;
use crate::win::gui::audio::{self, MicCapture};
use crate::win::gui::speech::SpeakConfig;
use crate::win::gui::{keys, system, win32};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

impl App {
    // ---- Voice (Mic, Live, TTS, Speech Models) ----

    pub(super) fn play_test_reply(&mut self, custom: Option<&str>) {
        let raw = custom.unwrap_or("Hi, this is Freefall. Answers appear on screen, and I can read them out loud too.");
        let text = crate::ui::i18n::tr(raw);
        let cfg = self.speak_config();
        self.speaker.stop();
        self.speaker.speak(&text, &cfg);
    }

    pub(super) fn speak_if_enabled(&mut self, text: &str) {
        if text.trim().is_empty() || !self.settings.voice_on || self.model.cloud_live() {
            return;
        }
        let cfg = self.speak_config();
        self.speaker.speak(text, &cfg);
        if self.model.local_live && self.model.listening {
            self.pause_local_live_mic_for_speech();
        }
    }

    pub(super) fn stop_speech(&mut self) {
        self.speaker.stop();
    }

    pub(super) fn speak_config(&self) -> SpeakConfig {
        SpeakConfig {
            engine: self.settings.voice_engine,
            voice: self.settings.voice_name.clone(),
            rate: self.settings.voice_rate,
            openai_key: keys::read("OPENAI_API_KEY"),
        }
    }

    pub(super) fn make_barge_in_callback(&self) -> Box<dyn FnMut() + Send> {
        let flag = self.barge_in_flag.clone();
        let hwnd = self.popover.0 as isize;
        Box::new(move || {
            if !flag.swap(true, Ordering::AcqRel) {
                win32::post_raw(hwnd, WM_APP_EVENT);
            }
        })
    }

    pub(super) fn start_listening(&mut self, hold_key: bool) {
        if self.model.listening || self.model.live {
            return;
        }
        self.start_listening_inner(hold_key, false);
    }

    pub(super) fn start_local_live_turn(&mut self) -> bool {
        if !self.model.local_live || self.model.listening {
            return false;
        }
        self.start_listening_inner(false, true)
    }

    pub(super) fn pause_local_live_mic_for_speech(&mut self) {
        if !self.model.local_live || !self.model.listening {
            return;
        }
        // Drop `self.mic` first so its WinMM flush finishes before checking whether speech streamed.
        self.talk_held = false;
        self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
        self.mic_auto_stop_gen.store(0, Ordering::Release);
        self.mic = None;
        let streamed = self.mic_streamed_speech.swap(false, Ordering::AcqRel);
        self.mic_level_bits.store(0, Ordering::Relaxed);
        let now = self.now();
        if streamed && !self.model.busy() && self.model.confirm.is_none() {
            self.restore_drive_foreground(self.settings.mode);
            let sent = self.send_worker(WorkerCmd::AudioEnd);
            self.model.end_listening(sent, now);
            if sent {
                self.model
                    .set_buddy(crate::ui::theme::BuddyState::Thinking, "Thinking", now);
            }
        } else {
            self.model.end_listening(false, now);
            if streamed && !self.model.busy() {
                self.reset_idle_worker();
            }
            if !self.model.busy() && self.model.confirm.is_none() {
                self.model
                    .schedule_local_live_rearm(now, crate::ui::model::LOCAL_LIVE_POST_TTS_COOLDOWN_S);
            }
        }
        self.relayout();
    }

    pub(super) fn start_listening_inner(&mut self, hold_key: bool, local_live_turn: bool) -> bool {
        if self.mic_test.is_recording() {
            self.stop_mic_test_if_recording();
        }
        if self.wants_live && !self.model.live {
            self.wants_live = false;
            self.refresh_disclosure();
        }
        if !self.model.consent {
            self.model.notice = Some("Read what is sent and to whom, then press I understand.".into());
            self.show_popover();
            self.relayout();
            return false;
        }
        self.stop.store(false, Ordering::SeqCst);
        if !local_live_turn {
            self.stop_speech();
        }
        self.ensure_session(None);
        let Some(tx) = self.worker_tx.clone() else {
            return false;
        };
        let level_ref = self.mic_level_bits.clone();
        let pref = self.settings.microphone.as_deref().unwrap_or("");
        let barge_cb = self.make_barge_in_callback();
        self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
        let listen_gen = self.mic_listen_gen;
        self.mic_auto_stop_gen.store(0, Ordering::Release);
        self.mic_chunks_sent.store(0, Ordering::Release);
        self.mic_streamed_speech.store(!local_live_turn, Ordering::Release);
        if let Ok(mut snap) = self.mic_vad_snapshot.lock() {
            *snap = None;
        }
        let auto_stop_gen = self.mic_auto_stop_gen.clone();
        let chunks_sent = self.mic_chunks_sent.clone();
        let streamed_speech = self.mic_streamed_speech.clone();
        let vad_snap = self.mic_vad_snapshot.clone();
        let hwnd = self.popover.0 as isize;
        let mut vad = (!hold_key).then(|| {
            if local_live_turn {
                crate::ui::aec::ClickToTalkVad::new_continuous()
            } else {
                crate::ui::aec::ClickToTalkVad::new()
            }
        });
        // Buffer 600 ms of pre-onset speech for BOTH continuous Local Live and click-to-talk
        // so opening syllables are never clipped while pre-speech silence stays local.
        let mut pre_roll = (!hold_key).then(crate::ui::aec::LocalLivePreRoll::new);
        match MicCapture::start_with_aec(
            pref,
            self.settings.echo_cancel,
            None,
            Some(barge_cb),
            Box::new(move |pcm, lv| {
                level_ref.store(lv.to_bits(), Ordering::Relaxed);
                let mut should_stop = false;
                let mut heard_speech = false;
                if let Some(ref mut v) = vad {
                    let dec = v.feed_pcm16(&pcm, audio::SAMPLE_RATE);
                    let snap = v.snapshot();
                    heard_speech = snap.heard_speech;
                    if let Ok(mut g) = vad_snap.lock() {
                        *g = Some(snap);
                    }
                    should_stop = dec != crate::ui::aec::VadDecision::Continue;
                }
                if let Some(ref mut gate) = pre_roll {
                    let ready = gate.push(pcm, heard_speech);
                    if !ready.is_empty() {
                        streamed_speech.store(true, Ordering::Release);
                        chunks_sent.fetch_add(ready.len() as u32, Ordering::Relaxed);
                        for chunk in ready {
                            let _ = tx.send(WorkerCmd::AudioChunk(chunk));
                        }
                    }
                } else {
                    chunks_sent.fetch_add(1, Ordering::Relaxed);
                    let _ = tx.send(WorkerCmd::AudioChunk(pcm));
                }
                if should_stop {
                    auto_stop_gen.store(listen_gen, Ordering::Release);
                    // SAFETY: wakes UI thread on our own window to end click-to-talk cleanly.
                    win32::post_raw(hwnd, WM_APP_EVENT);
                }
            }),
        ) {
            Ok(cap) => {
                self.mic = Some(cap);
                self.talk_held = hold_key;
                self.model.begin_listening();
                if !local_live_turn || self.edit_voice_synced {
                    self.clear_ask_edit();
                }
                self.model
                    .set_buddy(crate::ui::theme::BuddyState::Listening, "Listening", self.now());
                self.relayout();
                true
            }
            Err(e) => {
                self.talk_held = false;
                self.model.notice = Some(e);
                if local_live_turn {
                    self.model.stop_local_live(self.now());
                }
                self.relayout();
                false
            }
        }
    }

    pub(super) fn stop_listening(&mut self) {
        self.stop_listening_with_reason("manual");
    }

    pub(super) fn stop_listening_with_reason(&mut self, reason: &str) {
        if !self.model.listening {
            return;
        }
        let mode = if self.model.local_live {
            "local_live"
        } else if self.talk_held {
            "hold"
        } else {
            "click"
        };
        self.talk_held = false;
        self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
        self.mic_auto_stop_gen.store(0, Ordering::Release);
        if !self.model.cloud_live() {
            // Dropping `self.mic` flushes the final partial WinMM buffer into `worker_tx`
            // strictly before `WorkerCmd::AudioEnd` is queued and before zeroing `mic_level_bits`.
            self.mic = None;
            self.mic_level_bits.store(0, Ordering::Relaxed);
            let streamed = !self.model.local_live || self.mic_streamed_speech.swap(false, Ordering::AcqRel);
            let chunks = self.mic_chunks_sent.load(Ordering::Acquire);
            let vad_snap = self.mic_vad_snapshot.lock().ok().and_then(|g| *g);
            let effective_reason = vad_snap
                .and_then(|s| s.decision.map(|d| d.as_str()))
                .filter(|_| reason == "vad")
                .unwrap_or(reason);
            let line = crate::ui::aec::format_voice_diag_line(
                unix_now(),
                mode,
                effective_reason,
                self.settings.echo_cancel,
                chunks,
                vad_snap,
            );
            append_voice_diag_log(&line);
            let now = self.now();
            if self.model.local_live && !streamed {
                // Silent local Live cycle (no speech onset): never send `AudioEnd`,
                // never trigger a spurious "No speech heard" error; re-arm cleanly.
                self.model.end_listening(false, now);
                if reason == "vad" {
                    self.model
                        .schedule_local_live_rearm(now, crate::ui::model::LOCAL_LIVE_QUIET_REARM_S);
                }
            } else {
                // Return keyboard focus to the user's target document window BEFORE
                // queuing AudioEnd so fast instant commands (e.g. `换行` / `输入...`)
                // never race with focus and type into Freefall's hidden popover.
                self.restore_drive_foreground(self.settings.mode);
                let sent = self.send_worker(WorkerCmd::AudioEnd);
                self.model.end_listening(sent, now);
                if sent {
                    self.model
                        .set_buddy(crate::ui::theme::BuddyState::Thinking, "Thinking", now);
                }
            }
        } else {
            self.model.end_listening(false, self.now());
        }
        self.relayout();
    }

    pub(super) fn set_live(&mut self, on: bool) {
        if on == self.model.live {
            return;
        }
        if on {
            // Flush any uncommitted Settings > Voice Live drafts before checking readiness
            // so pasting a URL/model and clicking Live immediately works on the first try.
            if let Some(idx) = self
                .pages
                .iter()
                .position(|p| p.kind == PageKind::Settings && p.settings.tab == 1)
                && self.settings.is_custom_live()
                && self.flush_live_fields(idx)
            {
                self.brain_settings_changed();
            }
            if self.settings.voice_stays_local() {
                if !self.settings.local_live_voice {
                    self.model.notice =
                        Some("Live mode is unavailable while Voice stays on this PC is turned on.".into());
                    self.relayout();
                    return;
                }
                if !self.model.consent {
                    self.model.notice = Some("Read what is sent and to whom, then press I understand.".into());
                    self.relayout();
                    return;
                }
                self.wants_live = false;
                if self.mic_test.is_recording() {
                    self.stop_mic_test_if_recording();
                }
                self.stop_speech();
                if self.model.listening {
                    self.stop_listening_with_reason("switch_local_live");
                }
                let model_label = LOCAL_SPEECH_MODELS
                    .iter()
                    .find(|m| m.id == self.settings.speech_model)
                    .map(|m| m.name.to_string())
                    .or_else(|| {
                        let s = self.settings.speech_model.trim();
                        (!s.is_empty()).then(|| s.to_string())
                    });
                self.model.start_local_live(model_label, self.now());
                if !self.model.transcribing && !self.model.busy() && self.model.confirm.is_none() {
                    self.clear_ask_edit();
                    if !self.start_local_live_turn() {
                        self.model.stop_local_live(self.now());
                    }
                }
                self.refresh_disclosure();
                self.relayout();
                return;
            }
            if self.settings.is_custom_live() && !self.settings.custom_live_ready() {
                self.model.notice = Some("Custom Live needs a Live API URL and model name in Settings > Voice.".into());
                self.relayout();
                return;
            }
            // Refresh disclosure with the requested Live provider BEFORE starting audio/screen
            // streaming so any newly configured remote Live server gets explicit consent first.
            self.wants_live = true;
            self.refresh_disclosure();
            if !self.model.consent {
                self.model.notice = Some("Read what is sent and to whom, then press I understand.".into());
                self.relayout();
                return;
            }
            if self.mic_test.is_recording() {
                self.stop_mic_test_if_recording();
            }
            if self.model.listening {
                // Cleanly abort any active click-to-talk / hold-to-talk capture before
                // opening Cloud Live so `model.listening` never sticks true and leaks hot mic.
                self.talk_held = false;
                self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
                self.mic_auto_stop_gen.store(0, Ordering::Release);
                self.mic = None;
                self.mic_streamed_speech.store(false, Ordering::Release);
                self.mic_level_bits.store(0, Ordering::Relaxed);
                self.model.end_listening(false, self.now());
            }
            self.stop.store(false, Ordering::SeqCst);
            self.stop_speech();
            self.ensure_session(None);
            let Some(tx) = self.worker_tx.clone() else { return };
            let level_ref = self.mic_level_bits.clone();
            let pref = self.settings.microphone.as_deref().unwrap_or("");
            let barge_cb = self.make_barge_in_callback();
            let share_sys = self.settings.share_system_audio;
            match MicCapture::start_with_options(
                pref,
                self.settings.echo_cancel,
                share_sys,
                None,
                Some(barge_cb),
                Box::new(move |pcm, lv| {
                    level_ref.store(lv.to_bits(), Ordering::Relaxed);
                    let _ = tx.send(WorkerCmd::AudioChunk(pcm));
                }),
            ) {
                Ok(cap) => {
                    self.mic = Some(cap);
                    let effective_live = self.settings.effective_live_provider();
                    let provider = (!effective_live.is_empty()).then_some(effective_live);
                    let _ = self.send_worker(WorkerCmd::LiveStart {
                        provider,
                        speak: Some(self.settings.voice_on),
                    });
                    self.model.live = true;
                    self.clear_ask_edit();
                    self.model.live_detail = Some(if share_sys {
                        "Starting Live (sharing system audio)\u{2026}".into()
                    } else {
                        "Starting Live\u{2026}".into()
                    });
                }
                Err(e) => {
                    self.wants_live = false;
                    self.model.notice = Some(e);
                }
            }
        } else {
            let was_local = self.model.local_live;
            self.wants_live = false;
            if was_local {
                self.talk_held = false;
                self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
                self.mic_auto_stop_gen.store(0, Ordering::Release);
                // Drop `self.mic` first so its WinMM flush completes before inspecting `mic_streamed_speech`.
                self.mic = None;
                let had_partial_audio = self.mic_streamed_speech.swap(false, Ordering::AcqRel);
                self.mic_level_bits.store(0, Ordering::Relaxed);
                self.model.stop_local_live(self.now());
                self.stop_speech();
                self.voice_player.flush();
                // If user cancelled mid-sentence after audio chunks were already sent,
                // reset the idle worker so partial PCM never prepends to the next utterance.
                if had_partial_audio && !self.model.busy() {
                    self.reset_idle_worker();
                }
            } else {
                self.model.live = false;
                self.model.live_detail = None;
                if !self.model.listening {
                    self.mic = None;
                    self.mic_level_bits.store(0, Ordering::Relaxed);
                }
                let _ = self.send_worker(WorkerCmd::LiveStop);
                self.voice_player.flush();
                if !self.model.busy() {
                    self.model.set_buddy(crate::ui::theme::BuddyState::Idle, "", self.now());
                }
            }
        }
        self.refresh_disclosure();
        self.relayout();
    }

    pub(super) fn check_mic_auto_stop(&mut self) {
        if self.mic_listen_gen != 0
            && self.mic_auto_stop_gen.load(Ordering::Acquire) == self.mic_listen_gen
            && self.model.listening
            && !self.talk_held
            && !self.model.cloud_live()
        {
            self.mic_auto_stop_gen.store(0, Ordering::Release);
            self.stop_listening_with_reason("vad");
        }
    }

    pub(super) fn tick_voice(&mut self) {
        if self.barge_in_flag.swap(false, Ordering::AcqRel) {
            self.stop_speech();
            self.voice_player.flush();
        }
        self.check_mic_auto_stop();
        if self.model.local_live {
            let speaking = self.speaker.is_speaking();
            match self.model.step_local_live(self.now(), speaking) {
                crate::ui::model::LocalLiveStep::StartMic => {
                    if !self.start_local_live_turn() {
                        self.model.stop_local_live(self.now());
                        self.refresh_disclosure();
                        self.relayout();
                    }
                }
                crate::ui::model::LocalLiveStep::PauseMicForSpeech => {
                    self.pause_local_live_mic_for_speech();
                }
                crate::ui::model::LocalLiveStep::None => {}
            }
        }
        let bits = self.mic_level_bits.load(Ordering::Relaxed);
        self.model.mic_level = f32::from_bits(bits);
        // Detect Bluetooth headset / USB microphone hot-plug while mic is active (~every 0.75 s).
        if self.mic.is_some() && self.frames % 45 == 0 {
            let now_ms = (self.now() * 1000.0) as u64;
            let (cap_id, ren_id) = audio::default_audio_endpoints();
            let _ = self.audio_hotplug.observe(cap_id, ren_id, now_ms);
            if self
                .audio_hotplug
                .poll_rebind_ready(now_ms, crate::ui::aec::AudioHotplugTracker::DEFAULT_DEBOUNCE_MS)
            {
                self.restart_active_mic_if_needed();
            }
        }
        if self.mic_test.is_recording()
            && self
                .mic_test_started
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(6))
        {
            self.finish_mic_test();
        }
        // Release hold-to-talk when the user lets go of the talk key.
        if self.talk_held && self.talk_vk != 0 {
            // SAFETY: plain read of key state.
            let still_down = win32::key_down(self.talk_vk as i32);
            if !still_down {
                self.stop_listening_with_reason("key_release");
            }
        }
    }

    // ---- Microphone test ("试音", transcribe-only, zero actions) & Custom vocabulary ----

    pub(super) fn stop_mic_test_if_recording(&mut self) {
        if self.mic_test.is_recording() {
            self.mic_test_gen = self.mic_test_gen.wrapping_add(1);
            self.mic = None;
            self.mic_test_pcm = None;
            self.mic_test_started = None;
            self.mic_test = MicTestState::Idle;
        }
    }

    /// Cancel any recording or in-flight transcribing mic test (used by Esc-Esc / Stop).
    pub(super) fn cancel_mic_test(&mut self) {
        if self.mic_test.is_busy() {
            self.mic_test_gen = self.mic_test_gen.wrapping_add(1);
            self.mic = None;
            self.mic_test_pcm = None;
            self.mic_test_started = None;
            self.mic_test = MicTestState::Idle;
        }
    }

    /// Re-open active microphone capture after the user changes the input device or AEC switch.
    pub(super) fn restart_active_mic_if_needed(&mut self) {
        self.stop_mic_test_if_recording();
        if self.model.local_live && self.model.listening {
            self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
            self.mic_auto_stop_gen.store(0, Ordering::Release);
            // Drop `self.mic` first so WinMM flush completes before checking `mic_streamed_speech`.
            self.mic = None;
            let had_partial = self.mic_streamed_speech.swap(false, Ordering::AcqRel);
            self.mic_level_bits.store(0, Ordering::Relaxed);
            self.model.end_listening(false, self.now());
            // Discard any partial PCM already buffered in the brain so old-mic fragments
            // never prepend to the next utterance after switching device / AEC.
            if had_partial && !self.model.busy() {
                self.reset_idle_worker();
            }
            if !self.start_local_live_turn() {
                self.model.stop_local_live(self.now());
                self.refresh_disclosure();
                self.relayout();
            }
        } else if self.model.cloud_live()
            && let Some(tx) = self.worker_tx.clone()
        {
            self.mic = None;
            self.mic_level_bits.store(0, Ordering::Relaxed);
            let level_ref = self.mic_level_bits.clone();
            let pref = self.settings.microphone.as_deref().unwrap_or("");
            let barge_cb = self.make_barge_in_callback();
            let share_sys = self.settings.share_system_audio;
            match MicCapture::start_with_options(
                pref,
                self.settings.echo_cancel,
                share_sys,
                None,
                Some(barge_cb),
                Box::new(move |pcm, lv| {
                    level_ref.store(lv.to_bits(), Ordering::Relaxed);
                    let _ = tx.send(WorkerCmd::AudioChunk(pcm));
                }),
            ) {
                Ok(cap) => {
                    self.mic = Some(cap);
                    self.model.live_detail = Some(if share_sys {
                        "Live (sharing system audio)".into()
                    } else {
                        "Live".into()
                    });
                    self.relayout();
                }
                Err(e) => {
                    // Never leave cloud Live half-open with no microphone capture.
                    self.set_live(false);
                    self.model.notice = Some(e);
                    self.relayout();
                }
            }
        } else if self.model.listening {
            self.stop_listening_with_reason("mic_switch");
        }
    }

    pub(super) fn toggle_mic_test(&mut self) {
        if self.mic_test.is_recording() {
            self.finish_mic_test();
            return;
        }
        if matches!(self.mic_test, MicTestState::Transcribing) || self.model.listening || self.model.live {
            return;
        }
        // Flush uncommitted Settings > Voice STT drafts so Test mic immediately tests
        // what the user just typed without requiring Enter first.
        if let Some(idx) = self
            .pages
            .iter()
            .position(|p| p.kind == PageKind::Settings && p.settings.tab == 1)
            && !self.settings.voice_stays_local()
            && self.flush_voice_stt_fields(idx)
        {
            self.brain_settings_changed();
        }
        self.stop_speech();
        let buf = Arc::new(std::sync::Mutex::new(Vec::<u8>::with_capacity(24_000 * 2 * 6)));
        let buf_cb = buf.clone();
        let pref = self.settings.microphone.as_deref().unwrap_or("");
        match MicCapture::start_with_aec(
            pref,
            self.settings.echo_cancel,
            None,
            None,
            Box::new(move |pcm, _lv| {
                if let Ok(mut g) = buf_cb.lock() {
                    const MAX_BYTES: usize = 24_000 * 2 * 6;
                    let room = MAX_BYTES.saturating_sub(g.len());
                    if room > 0 {
                        g.extend_from_slice(&pcm[..pcm.len().min(room)]);
                    }
                }
            }),
        ) {
            Ok(cap) => {
                self.mic = Some(cap);
                self.mic_test_pcm = Some(buf);
                self.mic_test_started = Some(std::time::Instant::now());
                self.mic_test = MicTestState::Recording;
            }
            Err(e) => {
                self.mic_test = MicTestState::Failed(e);
            }
        }
        self.relayout_pages();
    }

    pub(super) fn finish_mic_test(&mut self) {
        if !self.mic_test.is_recording() {
            return;
        }
        self.mic = None;
        self.mic_test_started = None;
        let pcm = self
            .mic_test_pcm
            .take()
            .and_then(|arc| arc.lock().ok().map(|g| g.clone()))
            .unwrap_or_default();
        if pcm.len() < 480 {
            self.mic_test = MicTestState::Ignored {
                reason: "empty".into(),
                ms: 0,
            };
            self.relayout_pages();
            return;
        }
        let Some((py, flags)) = self.brain_python() else {
            self.mic_test = MicTestState::Failed("Freefall brain runtime not found.".into());
            self.relayout_pages();
            return;
        };
        self.mic_test_gen = self.mic_test_gen.wrapping_add(1);
        let epoch = self.mic_test_gen;
        self.mic_test = MicTestState::Transcribing;
        self.relayout_pages();

        let has_voice_key = self.key_saved(brain::VOICE_STT_KEY_ACCOUNT);
        let (stt_spec, stt_url) = self.settings.effective_stt(has_voice_key);
        let voice_stays_local = self.settings.voice_stays_local();
        let has_custom_cloud_stt = self.settings.has_custom_cloud_stt(has_voice_key);
        let allow_http = self.settings.voice_stt_allow_http;
        let voice_lang = self.settings.effective_voice_language().unwrap_or("").to_string();
        let brain_port = brain::local_endpoint(&self.settings.brain).map(|(_, p)| p);
        // Least-privilege credentials: local speech passes ZERO cloud API keys;
        // cloud speech passes only the single resolved STT-relevant key account
        // (including CUSTOM_OPENAPI_KEY when openai-compatible has no dedicated key).
        let stt_key_account = brain::stt_key_account(stt_spec.as_deref(), voice_stays_local, has_voice_key);
        let env_keys: Vec<(String, String)> = stt_key_account
            .into_iter()
            .filter_map(|acc| keys::read(acc).filter(|v| !v.is_empty()).map(|v| (acc.to_string(), v)))
            .collect();
        let data_dir = system::data_dir();
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;

        std::thread::spawn(move || {
            let _ = std::fs::create_dir_all(&data_dir);
            let wav_path = data_dir.join(format!("mictest-{}-{epoch}.wav", std::process::id()));
            let raw_state = match vocab::encode_wav_pcm16_mono(&pcm, audio::SAMPLE_RATE)
                .and_then(|wav| std::fs::write(&wav_path, wav).map_err(|e| format!("write wav: {e}")))
            {
                Err(e) => {
                    let _ = std::fs::remove_file(&wav_path);
                    MicTestState::Failed(e)
                }
                Ok(()) => {
                    let mut cmd = Command::new(&py);
                    cmd.args(&flags)
                        .args(["-m", "freefall.cli", "speech-model", "transcribe", "--from"])
                        .arg(&wav_path)
                        .creation_flags(CREATE_NO_WINDOW);
                    if let Some(ref s) = stt_spec {
                        cmd.args(["--stt", s]);
                    }
                    // Scrub inherited planner/live/owner credentials before injecting only the scoped STT key.
                    for acc in brain::key_accounts() {
                        cmd.env_remove(acc);
                    }
                    cmd.env_remove(brain::VOICE_STT_KEY_ACCOUNT);
                    cmd.env_remove(brain::LIVE_API_KEY_ACCOUNT);
                    cmd.env_remove("FREEFALL_LIVE_BASE_URL");
                    cmd.env_remove("FREEFALL_ALLOW_CLEARTEXT_BASE_URL");
                    cmd.env_remove(freefall_client_core::owner::OWNER_TOKEN_ENV);
                    cmd.env_remove("FREEFALL_APP_KEYS");
                    for (k, v) in &env_keys {
                        cmd.env(k, v);
                    }
                    if !voice_lang.is_empty() {
                        cmd.env("FREEFALL_STT_LANGUAGE", &voice_lang);
                    } else {
                        cmd.env_remove("FREEFALL_STT_LANGUAGE");
                    }
                    if let Some(port) = brain_port {
                        cmd.env("FREEFALL_PORT", port.to_string());
                    }
                    if voice_stays_local {
                        cmd.env_remove("FREEFALL_STT_BASE_URL");
                        cmd.env_remove(brain::VOICE_STT_KEY_ACCOUNT);
                    } else if has_custom_cloud_stt {
                        if let Some(ref u) = stt_url {
                            cmd.env("FREEFALL_STT_BASE_URL", u);
                            if allow_http && brain::is_remote_cleartext_url(u) {
                                cmd.env("FREEFALL_ALLOW_CLEARTEXT_BASE_URL", "1");
                            }
                        } else {
                            cmd.env_remove("FREEFALL_STT_BASE_URL");
                        }
                        if !has_voice_key {
                            cmd.env_remove(brain::VOICE_STT_KEY_ACCOUNT);
                        }
                    } else {
                        cmd.env_remove("FREEFALL_STT_BASE_URL");
                        cmd.env_remove(brain::VOICE_STT_KEY_ACCOUNT);
                    }
                    let res = cmd.output();
                    let _ = std::fs::remove_file(&wav_path);
                    match res {
                        Ok(o) => MicTestState::parse_cli_output_with_stderr(
                            &String::from_utf8_lossy(&o.stdout),
                            &String::from_utf8_lossy(&o.stderr),
                            o.status.success(),
                        ),
                        Err(e) => MicTestState::Failed(format!("Could not run microphone test: {e}")),
                    }
                }
            };
            let mut secret_vals: Vec<String> = env_keys.into_iter().map(|(_, v)| v).collect();
            let state = match raw_state {
                MicTestState::Failed(msg) => MicTestState::Failed(brain::redact(&msg, &secret_vals)),
                other => other,
            };
            for v in &mut secret_vals {
                win32::zero_string(v);
            }
            let _ = tx.send(BgMsg::MicTestDone { epoch, state });
            // SAFETY: wakes UI thread on our own window.
            win32::post_raw(hwnd, WM_APP_EVENT);
        });
    }

    pub(super) fn refresh_vocab(&mut self) {
        self.vocab_entries = vocab::load_entries(&vocab::brain_data_dir());
        self.vocab_error = None;
    }

    pub(super) fn add_vocab_entry(&mut self, i: usize) {
        let spoken = self
            .field_text(i, FieldId::VocabSpoken)
            .unwrap_or_else(|| self.pages[i].settings.vocab_spoken.clone());
        let target = self
            .field_text(i, FieldId::VocabTarget)
            .unwrap_or_else(|| self.pages[i].settings.vocab_target.clone());
        match vocab::add_entry(&vocab::brain_data_dir(), &spoken, &target) {
            Ok(entries) => {
                self.vocab_entries = entries;
                self.vocab_error = None;
                self.pages[i].settings.vocab_spoken.clear();
                self.pages[i].settings.vocab_target.clear();
                self.clear_field(i, FieldId::VocabSpoken);
                self.clear_field(i, FieldId::VocabTarget);
            }
            Err(e) => {
                self.vocab_error = Some(e);
            }
        }
    }

    pub(super) fn remove_vocab_entry(&mut self, idx: usize) {
        match vocab::remove_entry(&vocab::brain_data_dir(), idx) {
            Ok(entries) => {
                self.vocab_entries = entries;
                self.vocab_error = None;
            }
            Err(e) => {
                self.vocab_error = Some(e);
            }
        }
    }

    pub(super) fn use_mic_test_in_vocab(&mut self, i: usize) {
        if let Some(heard) = self.mic_test.last_heard().map(str::to_string)
            && let Some(pg) = self.pages.get_mut(i)
        {
            pg.settings.vocab_spoken = heard;
            // Scroll down so the Custom vocabulary fields mount inside the viewport before focusing Target.
            pg.settings.scroll = pg.max_scroll;
            self.vocab_error = None;
            self.layout_page(i);
            self.focus_field(i, FieldId::VocabTarget);
        }
    }
}

fn append_voice_diag_log(line: &str) {
    use std::io::Write;
    const MAX_LOG_BYTES: u64 = 256 * 1024;
    let dir = system::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("voice_diag.log");
    let truncate = std::fs::metadata(&path).is_ok_and(|m| m.len() >= MAX_LOG_BYTES);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    if let Ok(mut f) = opts.open(&path) {
        let _ = writeln!(f, "{line}");
    }
}
