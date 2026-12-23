//! Interactive Windows app features wired to the OS-neutral UI & core:
//! Voice (hold-to-talk mic, Live mode, SAPI5 + OpenAI TTS, speech models),
//! Confirmations, Answer Insert, Drawings overlay, Memory, Per-app Notes,
//! Custom Shortcuts, Updates, and the 7-tab Settings actions.

use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::channel;
use std::time::Duration;

use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::{DrawEvent, Mode, Point};
use freefall_client_core::transport::WsTransport;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey, VK_CONTROL, VK_ESCAPE, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, GetForegroundWindow, IDYES, IsIconic, IsWindow,
    IsWindowVisible, MB_ICONQUESTION, MB_YESNO, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MessageBoxW,
    PostMessageW, SetForegroundWindow, SetWindowDisplayAffinity, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN,
    TrackPopupMenu, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
};
use windows::core::PCWSTR;

use super::{
    App, EventSource, HOTKEY_OPEN_ID, HOTKEY_STOP_ID, HOTKEY_TALK_ID, LAST_FOREGROUND, PageKind, RESTORING_FOCUS,
    WM_APP_EVENT, unix_now,
};
use crate::ui::app_notes;
use crate::ui::brain::{self, LOCAL_SPEECH_MODELS};
use crate::ui::draw::{FieldId, Hit};
use crate::ui::grounding_models::LOCAL_GROUNDING_MODELS;
use crate::ui::model::SessionEvent;
use crate::ui::speech_models::CLOUD_VOICES;
use crate::ui::store::{
    CaptureMode, CursorSpeed, FileSearchEngine, PointerTolerance, ReasoningEffort, ShortcutSpec, VoiceEngine,
    VoiceSttProvider,
};
use crate::ui::vocab::{self, MicTestState};
use crate::ui::worker::{self, WorkerCmd};
use crate::win::gui::audio::{self, MicCapture};
use crate::win::gui::speech::{self, SpeakConfig};
use crate::win::gui::{keys, system};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

/// Messages delivered from background helper threads to the UI thread.
pub(super) enum BgMsg {
    SpeechStatus {
        epoch: u64,
        line: String,
    },
    SpeechStatusDone {
        epoch: u64,
        ok: bool,
    },
    SpeechInstallLine {
        job_id: u64,
        line: String,
    },
    SpeechInstallEnded {
        job_id: u64,
    },
    SpeechImportPicked {
        idx: usize,
        path: Option<std::path::PathBuf>,
    },
    SpeechRemoved {
        id: String,
        error: Option<String>,
        restart_brain: bool,
    },
    QwenSetupEnded {
        ok: bool,
        error: Option<String>,
    },
    GroundingStatus {
        epoch: u64,
        line: String,
    },
    GroundingStatusDone {
        epoch: u64,
        ok: bool,
    },
    GroundingInstallLine {
        job_id: u64,
        line: String,
    },
    GroundingInstallEnded {
        job_id: u64,
    },
    GroundingImportPicked {
        idx: usize,
        path: Option<std::path::PathBuf>,
    },
    GroundingRemoved {
        id: String,
        error: Option<String>,
        restart_brain: bool,
    },
    LlamaSetupEnded {
        ok: bool,
        error: Option<String>,
    },
    MicTestDone {
        epoch: u64,
        state: MicTestState,
    },
    AppNotes(Result<app_notes::Answer, String>),
    UpdateChecked {
        manual: bool,
        version: Option<String>,
        url: Option<String>,
        note: String,
    },
    LocalActionDone(crate::ui::local_actions::LocalActionOutcome),
}

impl App {
    // ---- Shortcuts ----

    pub(super) fn unregister_shortcuts(&mut self) {
        // SAFETY: unregister our own hotkey IDs.
        unsafe {
            for id in [HOTKEY_OPEN_ID, HOTKEY_TALK_ID, HOTKEY_STOP_ID] {
                let _ = UnregisterHotKey(Some(self.popover), id);
            }
        }
    }

    pub(super) fn register_shortcuts(&mut self) {
        self.unregister_shortcuts();
        let ime = system::has_east_asian_ime();
        let mut note: Option<String> = None;

        // 1. Push-to-talk (hold) shortcut
        let mut talk = self.settings.talk_shortcut.unwrap_or(if ime {
            ShortcutSpec::FALLBACK_TALK
        } else {
            ShortcutSpec::DEFAULT_TALK
        });
        if register_spec(self.popover, HOTKEY_TALK_ID, talk).is_err() {
            if talk == ShortcutSpec::DEFAULT_TALK
                && register_spec(self.popover, HOTKEY_TALK_ID, ShortcutSpec::FALLBACK_TALK).is_ok()
            {
                talk = ShortcutSpec::FALLBACK_TALK;
                note = Some(if ime {
                    "Ctrl+Space switches your input method, so Freefall talks with Ctrl+Shift+Space on this PC.".into()
                } else {
                    "Another app holds Ctrl+Space, so Freefall talks with Ctrl+Shift+Space on this PC.".into()
                });
            } else {
                note = Some(format!(
                    "Another app holds {}. Change it in Settings > Shortcuts.",
                    talk.display()
                ));
            }
        }
        self.talk_hotkey_display = talk.display();
        self.talk_vk = talk.vk;
        self.model.talk_hotkey = self.talk_hotkey_display.clone();

        // 2. Open command box shortcut (always registered so keyboard opening works out of the box)
        let default_open = if talk == ShortcutSpec::DEFAULT_OPEN {
            ShortcutSpec::FALLBACK_TALK
        } else {
            ShortcutSpec::DEFAULT_OPEN
        };
        let open = self.settings.open_shortcut.unwrap_or(default_open);
        if open != talk {
            if register_spec(self.popover, HOTKEY_OPEN_ID, open).is_ok() {
                self.model.hotkey = open.display();
            } else {
                self.model.hotkey = open.display();
                if note.is_none() {
                    note = Some(format!(
                        "Another app holds {}. Change it in Settings > Shortcuts.",
                        open.display()
                    ));
                }
            }
        } else {
            self.model.hotkey = talk.display();
        }

        // 3. Optional extra Stop shortcut
        if let Some(stop_sc) = self.settings.stop_shortcut {
            let _ = register_spec(self.popover, HOTKEY_STOP_ID, stop_sc);
        }

        self.hotkey_note = note;
    }

    pub(super) fn record_shortcut_key(&mut self, i: usize, vk: u16) -> bool {
        let Some(slot) = self.pages[i].settings.recording_shortcut else {
            return false;
        };
        if vk == VK_ESCAPE.0 {
            self.pages[i].settings.recording_shortcut = None;
            self.layout_page(i);
            return true;
        }
        // Ignore bare modifier presses until a non-modifier key arrives.
        if matches!(vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0..=0xA5) {
            return true;
        }
        // SAFETY: plain read of current modifier state.
        let down = |k: u16| unsafe { GetAsyncKeyState(k as i32) < 0 };
        let spec = ShortcutSpec {
            vk,
            ctrl: down(VK_CONTROL.0),
            alt: down(VK_MENU.0),
            shift: down(VK_SHIFT.0),
            win: down(VK_LWIN.0) || down(VK_RWIN.0),
        };
        if !spec.ctrl && !spec.alt && !spec.shift && !spec.win {
            self.hotkey_note = Some("Include Ctrl, Alt, Shift or Win in a shortcut.".into());
            self.layout_page(i);
            return true;
        }
        match slot {
            0 => self.settings.talk_shortcut = Some(spec),
            1 => self.settings.open_shortcut = Some(spec),
            2 => self.settings.stop_shortcut = Some(spec),
            _ => {}
        }
        self.pages[i].settings.recording_shortcut = None;
        self.store.save_settings(&self.settings);
        self.register_shortcuts();
        self.relayout_pages();
        self.relayout();
        true
    }

    // ---- Persistent interactive session ----

    pub(super) fn send_worker(&self, cmd: WorkerCmd) -> bool {
        self.worker_tx.as_ref().is_some_and(|tx| tx.send(cmd).is_ok())
    }

    pub(super) fn ensure_session(&mut self, forced_mode: Option<Mode>) {
        let mode = brain::effective_mode(
            forced_mode.unwrap_or(self.model.mode),
            &self.settings.provider,
            self.settings.drive_consent,
        );
        if self.worker_tx.is_some() && self.worker_alive.load(Ordering::Acquire) && self.worker_mode == Some(mode) {
            return;
        }
        self.reset_idle_worker();
        self.worker_gen = self.worker_gen.wrapping_add(1).max(1);
        let worker_gen = self.worker_gen;
        self.stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = self.stop.clone();
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
        self.worker_alive = alive.clone();
        let draw_paused = self.draw_paused.clone();
        let tx = self.sender.clone();
        let hwnd = self.popover.0 as isize;
        let (cmd_tx, cmd_rx) = channel::<WorkerCmd>();
        self.worker_tx = Some(cmd_tx);
        self.worker_mode = Some(mode);
        let wait = self.brain_to_wait_for();
        // Private mode fails closed: keep Some("") when no app is chosen so
        // prepare_full refuses instead of falling back to full-screen capture.
        let private_app =
            (self.settings.capture_mode == CaptureMode::App).then(|| self.settings.private_app.trim().to_string());
        let capture_display = self.settings.capture_display;
        let target_hwnd = if mode == Mode::Background || self.settings.capture_mode == CaptureMode::App {
            LAST_FOREGROUND.get()
        } else {
            0
        };
        // The brain this app started (its address and owner token), or one the
        // user runs with auto-start off; never another program on its port.
        let connection = self.brain_connection(false);
        let drive_consent = self.settings.drive_consent;
        let interrupt_on_input = self.settings.interrupt_on_input;
        let confirmations = Some(self.settings.confirm_risky);
        let drawing_on = self.settings.drawing_on;
        let drawings_visible = self.settings.drawings_visible && self.settings.capture_mode != CaptureMode::App;
        let pointer_rule = self.settings.pointer_tolerance.to_rule();
        let smooth_pointer_flag = self.smooth_pointer_flag.clone();
        let cursor_speed_bits = self.cursor_speed_bits.clone();
        let file_search_mode = self.file_search_mode.clone();
        let initial_memory = self
            .settings
            .memory_enabled
            .then(|| self.memory.context())
            .filter(|s| !s.is_empty());
        let player = self.voice_player.clone();

        std::thread::Builder::new()
            .name("freefall-session".into())
            .spawn(move || {
                struct AliveGuard(Arc<std::sync::atomic::AtomicBool>);
                impl Drop for AliveGuard {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::Release);
                    }
                }
                let _alive_guard = AliveGuard(alive);
                let pointer_tx = tx.clone();
                let pointer_push: worker::PointerPush = Arc::new(move |e: SessionEvent| {
                    let _ = pointer_tx.send((EventSource::Worker(worker_gen), e));
                    // SAFETY: wakes UI thread on our own window so the Drop begins
                    // flying before a Drive-mode smooth glide finishes.
                    unsafe {
                        let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
                    }
                });
                let mut emit = |e: SessionEvent| {
                    let _ = tx.send((EventSource::Worker(worker_gen), e));
                    unsafe {
                        let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
                    }
                };
                let (brain_url, owner_token) = match connection {
                    Ok(c) => c,
                    Err(note) => {
                        emit(SessionEvent::Unreachable { note });
                        return;
                    }
                };
                if let Some((host, port)) = wait {
                    let until = std::time::Instant::now() + App::BRAIN_WAIT;
                    while std::time::Instant::now() < until && !super::listening(&host, port) {
                        std::thread::sleep(Duration::from_millis(400));
                    }
                }
                match super::prepare_full(
                    mode,
                    target_hwnd,
                    private_app.as_deref(),
                    capture_display,
                    drive_consent,
                    interrupt_on_input,
                    confirmations,
                    drawing_on,
                    drawings_visible,
                    pointer_rule,
                    smooth_pointer_flag,
                    cursor_speed_bits,
                    file_search_mode,
                    stop,
                ) {
                    Ok((mut cfg, backends, monitor)) => {
                        cfg.owner_token = owner_token;
                        let voice_cb = Box::new(move |_ts: f64, _seq: u32, pcm: &[u8]| {
                            player.play(pcm.to_vec());
                        });
                        let state_probe: worker::StateProbe = Box::new(|| {
                            let mut pt = POINT::default();
                            // SAFETY: plain cursor and foreground queries.
                            let fg = unsafe {
                                let _ = GetCursorPos(&mut pt);
                                GetForegroundWindow()
                            };
                            let front = (!fg.is_invalid()).then(|| {
                                let (pid, _) = crate::win::probe::owner_of(fg);
                                crate::win::probe::start_time(pid).map(|start_time| TargetBinding { pid, start_time })
                            });
                            (
                                Point {
                                    x: pt.x as f64,
                                    y: pt.y as f64,
                                },
                                front.flatten(),
                            )
                        });
                        worker::run_persistent(
                            cfg,
                            || WsTransport::connect(&brain_url, Duration::from_secs(5)),
                            backends,
                            monitor,
                            initial_memory.as_deref(),
                            cmd_rx,
                            Some(voice_cb),
                            Some(state_probe),
                            draw_paused,
                            Some(pointer_push),
                            &mut emit,
                        );
                    }
                    Err(e) => {
                        emit(SessionEvent::Unreachable { note: e });
                    }
                }
            })
            .ok();
    }

    /// Shut down only the background worker thread and invalidate its event generation
    /// (used internally when replacing an idle worker while preserving caller-owned state).
    pub(super) fn reset_idle_worker(&mut self) {
        self.worker_gen = self.worker_gen.wrapping_add(1);
        self.worker_alive.store(false, Ordering::Release);
        self.worker_mode = None;
        if let Some(tx) = self.worker_tx.take() {
            let _ = tx.send(WorkerCmd::Shutdown);
        }
    }

    /// Tear down the persistent worker AND all session-owned UI/audio state (mic, Live,
    /// current task, confirmation, demo) when settings, capture scope, or brain config change.
    pub(super) fn reset_session(&mut self) {
        self.stop_speech();
        self.voice_player.flush();
        self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
        self.mic_auto_stop_gen.store(0, Ordering::Release);
        self.mic = None;
        self.mic_streamed_speech.store(false, Ordering::Release);
        self.talk_held = false;
        self.mic_level_bits.store(0, Ordering::Relaxed);
        self.wants_live = false;
        self.reset_idle_worker();
        let now = self.now();
        self.model.reset_session_state(now);
        if self.demo == crate::ui::onboarding::Demo::Running {
            self.demo = crate::ui::onboarding::Demo::Idle;
        }
    }

    /// Abort an open microphone capture before starting a typed task so VAD auto-stop
    /// never fires `AudioEnd` concurrently with the new task.
    pub(super) fn abort_active_listening_for_task(&mut self) {
        if !self.model.listening {
            return;
        }
        self.talk_held = false;
        self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
        self.mic_auto_stop_gen.store(0, Ordering::Release);
        self.mic = None;
        let had_partial = self.mic_streamed_speech.swap(false, Ordering::AcqRel);
        self.mic_level_bits.store(0, Ordering::Relaxed);
        self.model.end_listening(false, self.now());
        if had_partial && !self.model.busy() {
            self.reset_idle_worker();
        }
    }

    // ---- Confirmations ----

    pub(super) fn reply_confirm(&mut self, approved: bool) {
        let Some(c) = self.model.confirm.take() else { return };
        let _ = self.send_worker(WorkerCmd::ConfirmReply { id: c.id, approved });
        if approved {
            self.model
                .set_buddy(crate::ui::theme::BuddyState::Working, "Working", self.now());
        } else {
            self.model
                .set_buddy(crate::ui::theme::BuddyState::Paused, "Cancelled", self.now());
        }
        self.relayout();
    }

    // ---- Answer Insert ----

    pub(super) fn insert_answer(&mut self) {
        let Some(text) = self.model.answer.clone() else { return };
        if self.model.answer_is_problem || text.trim().is_empty() {
            return;
        }
        self.hide_popover();
        self.ensure_session(None);
        if self.send_worker(WorkerCmd::AnswerInsert { text }) {
            self.model.answer_note = Some("Inserting\u{2026}".into());
        } else {
            self.model.answer_note = Some("Not connected".into());
        }
        self.relayout();
    }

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

    fn speak_config(&self) -> SpeakConfig {
        SpeakConfig {
            engine: self.settings.voice_engine,
            voice: self.settings.voice_name.clone(),
            rate: self.settings.voice_rate,
            openai_key: keys::read("OPENAI_API_KEY"),
        }
    }

    fn make_barge_in_callback(&self) -> Box<dyn FnMut() + Send> {
        let flag = self.barge_in_flag.clone();
        let hwnd = self.popover.0 as isize;
        Box::new(move || {
            if !flag.swap(true, Ordering::AcqRel) {
                // SAFETY: wakes UI thread on our own window to halt TTS playback cleanly.
                unsafe {
                    let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
                }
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

    fn start_listening_inner(&mut self, hold_key: bool, local_live_turn: bool) -> bool {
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
                    unsafe {
                        let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
                    }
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
            let still_down = unsafe { GetAsyncKeyState(self.talk_vk as i32) < 0 };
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
            match MicCapture::start_with_options(
                pref,
                self.settings.echo_cancel,
                self.settings.share_system_audio,
                None,
                Some(barge_cb),
                Box::new(move |pcm, lv| {
                    level_ref.store(lv.to_bits(), Ordering::Relaxed);
                    let _ = tx.send(WorkerCmd::AudioChunk(pcm));
                }),
            ) {
                Ok(cap) => self.mic = Some(cap),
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
                // SAFETY: volatile zeroing of our own secret string buffer before drop.
                unsafe {
                    for b in v.as_bytes_mut() {
                        std::ptr::write_volatile(b, 0);
                    }
                }
                v.clear();
            }
            let _ = tx.send(BgMsg::MicTestDone { epoch, state });
            // SAFETY: wakes UI thread on our own window.
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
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

    // ---- Drawings & Capture Affinity ----

    pub(super) fn set_drawing_paused(&mut self, paused: bool) {
        self.draw_paused.store(paused, Ordering::Relaxed);
        let ev = self.draw_board.set_paused(paused);
        let _ = self.send_worker(WorkerCmd::DrawEvent(ev));
    }

    pub(super) fn clear_drawings_by_user(&mut self) {
        if let Some(ev) = self.draw_board.clear_by_user() {
            let _ = self.send_worker(WorkerCmd::DrawEvent(ev));
        }
    }

    pub(super) fn send_draw_event(&self, ev: DrawEvent) {
        let _ = self.send_worker(WorkerCmd::DrawEvent(ev));
    }

    pub(super) fn sync_draw_overlay_capture(&mut self) {
        let visible = self.settings.drawings_visible && self.settings.capture_mode != CaptureMode::App;
        if let Some(ov) = self.draw_overlay.as_mut() {
            ov.set_visible_to_capture(visible);
        }
    }

    pub(super) fn sync_capture_affinity(&self) {
        let aff = if self.settings.let_model_see_freefall && self.settings.capture_mode != CaptureMode::App {
            WDA_NONE
        } else {
            WDA_EXCLUDEFROMCAPTURE
        };
        // SAFETY: setting display affinity on our own windows.
        unsafe {
            let _ = SetWindowDisplayAffinity(self.popover, aff);
            let _ = SetWindowDisplayAffinity(self.companion.hwnd, aff);
            for pg in &self.pages {
                let _ = SetWindowDisplayAffinity(pg.hwnd, aff);
            }
        }
    }

    // ---- Memory ----

    pub(super) fn record_memory_if_needed(&mut self, text: &str, user_origin: bool) {
        if !self.settings.memory_enabled || !user_origin {
            return;
        }
        self.memory.record(text, unix_now());
        self.sync_memory_to_worker();
    }

    pub(super) fn sync_memory_to_worker(&self) {
        let ctx = if self.settings.memory_enabled {
            self.memory.context()
        } else {
            String::new()
        };
        let _ = self.send_worker(WorkerCmd::MemorySet(ctx));
    }

    // ---- Speech Models, App Notes & Updates (brain CLI off UI thread) ----

    fn brain_python(&self) -> Option<(std::path::PathBuf, Vec<&'static str>)> {
        let (py, flags, _) = std::env::current_exe().ok().and_then(|e| system::brain_command(&e))?;
        Some((py, flags))
    }

    pub(super) fn refresh_speech_models(&mut self) {
        self.speech_install.begin_refresh();
        self.speech_status_gen = self.speech_status_gen.wrapping_add(1);
        let epoch = self.speech_status_gen;
        let Some((py, flags)) = self.brain_python() else {
            self.speech_install.mark_no_brain();
            return;
        };
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let out = Command::new(&py)
                .args(&flags)
                .args(["-m", "freefall.cli", "speech-model", "status", "--all-runtimes"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            let ok = match out {
                Ok(o) => {
                    let success = o.status.success();
                    for line in String::from_utf8_lossy(&o.stdout).lines() {
                        let _ = tx.send(BgMsg::SpeechStatus {
                            epoch,
                            line: line.to_string(),
                        });
                    }
                    success
                }
                Err(_) => false,
            };
            let _ = tx.send(BgMsg::SpeechStatusDone { epoch, ok });
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        });
    }

    pub(super) fn install_speech_model(&mut self, idx: usize) {
        let Some(sm) = LOCAL_SPEECH_MODELS.get(idx) else { return };
        if !self.speech_install.begin(sm.id) {
            return;
        }
        let id = sm.id.to_string();
        self.spawn_speech_worker(vec![
            "-m".into(),
            "freefall.cli".into(),
            "speech-model".into(),
            "install".into(),
            id,
        ]);
    }

    pub(super) fn pick_speech_model_import(&mut self, page_idx: usize, idx: usize) {
        let Some(sm) = LOCAL_SPEECH_MODELS.get(idx) else { return };
        if self.speech_picking || !self.speech_install.can_install(sm.id) {
            return;
        }
        self.speech_picking = true;
        let owner_raw = self.pages.get(page_idx).map(|p| p.hwnd).unwrap_or(self.popover).0 as isize;
        let popover_raw = self.popover.0 as isize;
        let title = crate::ui::i18n::tr("Choose speech model folder").into_owned();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let path = system::pick_folder(HWND(owner_raw as *mut _), &title);
            let _ = tx.send(BgMsg::SpeechImportPicked { idx, path });
            // SAFETY: wakes UI thread on our own window.
            unsafe {
                let _ = PostMessageW(Some(HWND(popover_raw as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        });
    }

    fn start_speech_import(&mut self, idx: usize, source: std::path::PathBuf) {
        let Some(sm) = LOCAL_SPEECH_MODELS.get(idx) else { return };
        if !self.speech_install.begin_import(sm.id) {
            return;
        }
        let id = sm.id.to_string();
        self.spawn_speech_worker(vec![
            "-m".into(),
            "freefall.cli".into(),
            "speech-model".into(),
            "import".into(),
            id,
            "--from".into(),
            source.to_string_lossy().into_owned(),
        ]);
    }

    fn spawn_speech_worker(&mut self, args: Vec<String>) {
        let Some((py, flags)) = self.brain_python() else {
            self.speech_install.cancel();
            return;
        };
        self.speech_job_id = self.speech_job_id.wrapping_add(1);
        let job_id = self.speech_job_id;
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        let child = Command::new(&py)
            .args(&flags)
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        match child {
            Ok(mut ch) => {
                let stdout = ch.stdout.take();
                self.speech_child = Some(ch);
                std::thread::spawn(move || {
                    if let Some(out) = stdout {
                        let mut reader = BufReader::new(out);
                        let mut buf = Vec::new();
                        loop {
                            buf.clear();
                            match reader.read_until(b'\n', &mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let line = String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n']).to_string();
                                    let _ = tx.send(BgMsg::SpeechInstallLine { job_id, line });
                                    // SAFETY: wakes UI thread on our own window.
                                    unsafe {
                                        let _ = PostMessageW(
                                            Some(HWND(hwnd as *mut _)),
                                            WM_APP_EVENT,
                                            WPARAM(0),
                                            LPARAM(0),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    let _ = tx.send(BgMsg::SpeechInstallEnded { job_id });
                    // SAFETY: wakes UI thread on our own window.
                    unsafe {
                        let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
                    }
                });
            }
            Err(_) => {
                self.speech_install.cancel();
            }
        }
    }

    /// Terminate any active speech model download/import during app shutdown without spawning a refresh.
    pub(super) fn stop_speech_download(&mut self) {
        self.speech_job_id = self.speech_job_id.wrapping_add(1);
        if let Some(mut ch) = self.speech_child.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        self.speech_install.cancel();
    }

    pub(super) fn cancel_speech_download(&mut self) {
        self.stop_speech_download();
        self.refresh_speech_models();
    }

    pub(super) fn remove_speech_model(&mut self, idx: usize) {
        let Some(sm) = LOCAL_SPEECH_MODELS.get(idx) else { return };
        if !self.speech_install.begin_remove(sm.id) {
            return;
        }
        let Some((py, flags)) = self.brain_python() else {
            self.speech_install
                .remove_failed(sm.id, "Freefall brain runtime not found.".into());
            return;
        };
        let id = sm.id.to_string();
        // If the brain we started currently uses this model, switch away and stop it
        // BEFORE deleting files so Windows releases open ONNX / worker file handles.
        let mut restart_brain = false;
        if self.settings.speech_model == id {
            if self.model.local_live {
                self.set_live(false);
            }
            self.stop_mic_test_if_recording();
            let fallback = self
                .speech_install
                .installed()
                .into_iter()
                .find(|other| *other != id.as_str())
                .unwrap_or_default()
                .to_string();
            self.settings.speech_model = fallback;
            self.store.save_settings(&self.settings);
            self.refresh_disclosure();
            if self.brain.is_some() {
                self.reset_session();
                self.stop_brain();
                restart_brain = true;
            }
        }
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let res = Command::new(&py)
                .args(&flags)
                .args(["-m", "freefall.cli", "speech-model", "remove", &id])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            let error = match res {
                Ok(o) if o.status.success() => None,
                Ok(o) => {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let msg = stdout
                        .lines()
                        .find_map(|l| l.trim().strip_prefix("error "))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Could not remove the speech model.")
                        .to_string();
                    Some(msg)
                }
                Err(e) => Some(e.to_string()),
            };
            let _ = tx.send(BgMsg::SpeechRemoved {
                id,
                error,
                restart_brain,
            });
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        });
    }

    pub(super) fn setup_qwen_asr_runtime(&mut self) {
        if !self.speech_install.begin_qwen_setup() {
            return;
        }
        let script = std::env::current_exe()
            .ok()
            .and_then(|e| system::qwen_asr_setup_script(&e));
        let Some(script) = script else {
            self.speech_install
                .finish_qwen_setup(false, Some("Could not prepare the Qwen3-ASR setup script.".into()));
            return;
        };
        let base_python = self.brain_python().map(|(py, _)| py);
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let ps_exe = std::env::var_os("SystemRoot")
                .map(|r| {
                    std::path::PathBuf::from(r)
                        .join("System32")
                        .join("WindowsPowerShell")
                        .join("v1.0")
                        .join("powershell.exe")
                })
                .filter(|p| p.is_file())
                .unwrap_or_else(|| std::path::PathBuf::from("powershell.exe"));
            let mut cmd = Command::new(&ps_exe);
            cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(&script)
                .creation_flags(CREATE_NEW_CONSOLE);
            if let Some(ref py) = base_python {
                cmd.arg("-BasePython").arg(py);
            }
            // Never pass Freefall API keys or owner tokens into the external package installer window.
            for account in brain::key_accounts() {
                cmd.env_remove(account);
            }
            cmd.env_remove(brain::VOICE_STT_KEY_ACCOUNT)
                .env_remove(brain::LIVE_API_KEY_ACCOUNT)
                .env_remove(freefall_client_core::owner::OWNER_TOKEN_ENV)
                .env_remove("FREEFALL_APP_KEYS")
                .env_remove("HF_TOKEN")
                .env_remove("HUGGING_FACE_HUB_TOKEN");
            let (ok, error) = match cmd.status() {
                Ok(st) if st.success() => (true, None),
                Ok(_) => (false, Some("Qwen3-ASR runtime setup did not finish.".into())),
                Err(_) => (false, Some("Could not launch PowerShell for Qwen3-ASR setup.".into())),
            };
            let _ = tx.send(BgMsg::QwenSetupEnded { ok, error });
            // SAFETY: wakes UI thread on our own window.
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        });
    }

    // ---- Optional Local Visual Grounding Models (GGUF + llama-server) ----

    pub(super) fn refresh_grounding_models(&mut self) {
        self.grounding_install.begin_refresh();
        self.grounding_status_gen = self.grounding_status_gen.wrapping_add(1);
        let epoch = self.grounding_status_gen;
        let Some((py, flags)) = self.brain_python() else {
            self.grounding_install.mark_no_brain();
            return;
        };
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let out = Command::new(&py)
                .args(&flags)
                .args(["-m", "freefall.cli", "grounding-model", "status"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            let ok = match out {
                Ok(o) => {
                    let success = o.status.success();
                    for line in String::from_utf8_lossy(&o.stdout).lines() {
                        let _ = tx.send(BgMsg::GroundingStatus {
                            epoch,
                            line: line.to_string(),
                        });
                    }
                    success
                }
                Err(_) => false,
            };
            let _ = tx.send(BgMsg::GroundingStatusDone { epoch, ok });
            // SAFETY: wakes UI thread on our own window.
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        });
    }

    pub(super) fn install_grounding_model(&mut self, idx: usize) {
        let Some(gm) = LOCAL_GROUNDING_MODELS.get(idx) else {
            return;
        };
        if !self.grounding_install.begin_download(gm.id) {
            return;
        }
        let id = gm.id.to_string();
        self.spawn_grounding_worker(vec![
            "-m".into(),
            "freefall.cli".into(),
            "grounding-model".into(),
            "install".into(),
            id,
        ]);
    }

    pub(super) fn pick_grounding_model_import(&mut self, page_idx: usize, idx: usize) {
        let Some(gm) = LOCAL_GROUNDING_MODELS.get(idx) else {
            return;
        };
        if self.grounding_picking || !self.grounding_install.can_install(gm.id) {
            return;
        }
        self.grounding_picking = true;
        let owner_raw = self.pages.get(page_idx).map(|p| p.hwnd).unwrap_or(self.popover).0 as isize;
        let popover_raw = self.popover.0 as isize;
        let title = crate::ui::i18n::tr("Choose grounding model folder").into_owned();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let path = system::pick_folder(HWND(owner_raw as *mut _), &title);
            let _ = tx.send(BgMsg::GroundingImportPicked { idx, path });
            // SAFETY: wakes UI thread on our own window.
            unsafe {
                let _ = PostMessageW(Some(HWND(popover_raw as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        });
    }

    fn start_grounding_import(&mut self, idx: usize, source: std::path::PathBuf) {
        let Some(gm) = LOCAL_GROUNDING_MODELS.get(idx) else {
            return;
        };
        if !self.grounding_install.begin_import(gm.id) {
            return;
        }
        let id = gm.id.to_string();
        self.spawn_grounding_worker(vec![
            "-m".into(),
            "freefall.cli".into(),
            "grounding-model".into(),
            "import".into(),
            id,
            "--from".into(),
            source.to_string_lossy().into_owned(),
        ]);
    }

    fn spawn_grounding_worker(&mut self, args: Vec<String>) {
        let Some((py, flags)) = self.brain_python() else {
            self.grounding_install
                .fail_working("Freefall brain runtime not found.".into());
            return;
        };
        self.grounding_job_id = self.grounding_job_id.wrapping_add(1);
        let job_id = self.grounding_job_id;
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        let mut cmd = Command::new(&py);
        cmd.args(&flags)
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for account in brain::key_accounts() {
            cmd.env_remove(account);
        }
        cmd.env_remove(brain::VOICE_STT_KEY_ACCOUNT)
            .env_remove(brain::LIVE_API_KEY_ACCOUNT)
            .env_remove(freefall_client_core::owner::OWNER_TOKEN_ENV)
            .env_remove("FREEFALL_APP_KEYS");
        let child = cmd.spawn();
        match child {
            Ok(mut ch) => {
                let stdout = ch.stdout.take();
                self.grounding_child = Some(ch);
                std::thread::spawn(move || {
                    if let Some(out) = stdout {
                        let mut reader = BufReader::new(out);
                        let mut buf = Vec::new();
                        loop {
                            buf.clear();
                            match reader.read_until(b'\n', &mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let line = String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n']).to_string();
                                    let _ = tx.send(BgMsg::GroundingInstallLine { job_id, line });
                                    // SAFETY: wakes UI thread on our own window.
                                    unsafe {
                                        let _ = PostMessageW(
                                            Some(HWND(hwnd as *mut _)),
                                            WM_APP_EVENT,
                                            WPARAM(0),
                                            LPARAM(0),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    let _ = tx.send(BgMsg::GroundingInstallEnded { job_id });
                    // SAFETY: wakes UI thread on our own window.
                    unsafe {
                        let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
                    }
                });
            }
            Err(_) => {
                self.grounding_install
                    .fail_working("Could not start grounding model download.".into());
            }
        }
    }

    /// Terminate any active grounding model download/import during app shutdown without spawning a refresh.
    pub(super) fn stop_grounding_download(&mut self) {
        self.grounding_job_id = self.grounding_job_id.wrapping_add(1);
        if let Some(mut ch) = self.grounding_child.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        self.grounding_install.cancel();
    }

    pub(super) fn cancel_grounding_download(&mut self) {
        self.stop_grounding_download();
        self.refresh_grounding_models();
    }

    pub(super) fn remove_grounding_model(&mut self, idx: usize) {
        let Some(gm) = LOCAL_GROUNDING_MODELS.get(idx) else {
            return;
        };
        if !self.grounding_install.begin_remove(gm.id) {
            return;
        }
        let Some((py, flags)) = self.brain_python() else {
            self.grounding_install
                .remove_failed(gm.id, "Freefall brain runtime not found.".into());
            return;
        };
        let id = gm.id.to_string();
        let mut restart_brain = false;
        if self.settings.grounding_model.trim().eq_ignore_ascii_case(&id) {
            self.settings.grounding_model.clear();
            self.store.save_settings(&self.settings);
            if self.brain.is_some() {
                // Stop the brain (and its child llama-server) before deleting GGUF weights on Windows.
                self.reset_session();
                self.stop_brain();
                restart_brain = true;
            }
        }
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let mut cmd = Command::new(&py);
            cmd.args(&flags)
                .args(["-m", "freefall.cli", "grounding-model", "remove", &id])
                .creation_flags(CREATE_NO_WINDOW);
            for account in brain::key_accounts() {
                cmd.env_remove(account);
            }
            cmd.env_remove(brain::VOICE_STT_KEY_ACCOUNT)
                .env_remove(brain::LIVE_API_KEY_ACCOUNT)
                .env_remove(freefall_client_core::owner::OWNER_TOKEN_ENV)
                .env_remove("FREEFALL_APP_KEYS");
            let res = cmd.output();
            let error = match res {
                Ok(o) if o.status.success() => None,
                Ok(o) => {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let msg = stdout
                        .lines()
                        .find_map(|l| l.trim().strip_prefix("error "))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Could not remove the grounding model.")
                        .to_string();
                    Some(msg)
                }
                Err(e) => Some(e.to_string()),
            };
            let _ = tx.send(BgMsg::GroundingRemoved {
                id,
                error,
                restart_brain,
            });
            // SAFETY: wakes UI thread on our own window.
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        });
    }

    pub(super) fn setup_llama_runtime(&mut self) {
        if !self.grounding_install.begin_setup() {
            return;
        }
        let script = std::env::current_exe()
            .ok()
            .and_then(|e| system::llama_setup_script(&e));
        let Some(script) = script else {
            self.grounding_install
                .finish_setup(false, Some("Could not prepare the llama-server setup script.".into()));
            return;
        };
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let ps_exe = std::env::var_os("SystemRoot")
                .map(|r| {
                    std::path::PathBuf::from(r)
                        .join("System32")
                        .join("WindowsPowerShell")
                        .join("v1.0")
                        .join("powershell.exe")
                })
                .filter(|p| p.is_file())
                .unwrap_or_else(|| std::path::PathBuf::from("powershell.exe"));
            let mut cmd = Command::new(&ps_exe);
            cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(&script)
                .creation_flags(CREATE_NEW_CONSOLE);
            for account in brain::key_accounts() {
                cmd.env_remove(account);
            }
            cmd.env_remove(brain::VOICE_STT_KEY_ACCOUNT)
                .env_remove(brain::LIVE_API_KEY_ACCOUNT)
                .env_remove(freefall_client_core::owner::OWNER_TOKEN_ENV)
                .env_remove("FREEFALL_APP_KEYS")
                .env_remove("HF_TOKEN")
                .env_remove("HUGGING_FACE_HUB_TOKEN");
            let (ok, error) = match cmd.status() {
                Ok(st) if st.success() => (true, None),
                Ok(_) => (false, Some("llama-server runtime setup did not finish.".into())),
                Err(_) => (
                    false,
                    Some("Could not launch PowerShell for llama-server setup.".into()),
                ),
            };
            let _ = tx.send(BgMsg::LlamaSetupEnded { ok, error });
            // SAFETY: wakes UI thread on our own window.
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        });
    }

    pub(super) fn refresh_app_notes(&mut self) {
        self.run_notes_cli(app_notes::list_args());
    }

    pub(super) fn add_app_note(&mut self, i: usize) {
        let app = self.pages[i].settings.note_app.trim().to_string();
        let note = self.pages[i].settings.note_draft.trim().to_string();
        if app.is_empty() || note.is_empty() {
            return;
        }
        self.pages[i].settings.note_draft.clear();
        self.clear_field(i, FieldId::AppNote);
        self.run_notes_cli(app_notes::add_args(&app, &note));
    }

    pub(super) fn remove_app_note(&mut self, idx: usize) {
        let names: Vec<String> = self.app_notes.app_names().into_iter().map(str::to_string).collect();
        let Some(app) = names.get(idx) else { return };
        self.run_notes_cli(app_notes::remove_args(app));
    }

    fn run_notes_cli(&mut self, args: Vec<String>) {
        let Some((py, flags)) = self.brain_python() else { return };
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let res = Command::new(&py)
                .args(&flags)
                .args(&args)
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            let msg = match res {
                Ok(o) => match app_notes::parse(&o.stdout) {
                    Some(ans) if ans.ok => Ok(ans),
                    Some(ans) => Err(ans.error.unwrap_or_else(|| "Could not update app notes.".into())),
                    None => Err("Could not read notes response.".into()),
                },
                Err(e) => Err(e.to_string()),
            };
            let _ = tx.send(BgMsg::AppNotes(msg));
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        });
    }

    pub(super) fn check_updates(&mut self, manual: bool) {
        if manual {
            self.update_status = Some("Checking for updates\u{2026}".into());
        }
        let Some((py, flags)) = self.brain_python() else {
            if manual {
                self.update_status = Some("Freefall brain runtime not found.".into());
            }
            return;
        };
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        let current = env!("CARGO_PKG_VERSION").to_string();
        std::thread::spawn(move || {
            let out = Command::new(&py)
                .args(&flags)
                .args(["-m", "freefall.cli", "update", "check", "--json"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            let msg = match out {
                Ok(o) => {
                    let txt = String::from_utf8_lossy(&o.stdout);
                    let parsed = txt
                        .lines()
                        .rev()
                        .find(|l| l.trim_start().starts_with('{'))
                        .and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok());
                    if let Some(v) = parsed {
                        let available = v.get("available").and_then(|b| b.as_bool()).unwrap_or(false);
                        let ver = v.get("latest").and_then(|s| s.as_str()).map(str::to_string);
                        let url = v.get("url").and_then(|s| s.as_str()).map(str::to_string);
                        if available && let Some(ref latest) = ver {
                            BgMsg::UpdateChecked {
                                manual,
                                version: Some(latest.clone()),
                                url,
                                note: format!("Freefall {latest} is available."),
                            }
                        } else {
                            BgMsg::UpdateChecked {
                                manual,
                                version: None,
                                url: None,
                                note: format!("Freefall {current} is up to date."),
                            }
                        }
                    } else {
                        BgMsg::UpdateChecked {
                            manual,
                            version: None,
                            url: None,
                            note: format!("Freefall {current} is up to date."),
                        }
                    }
                }
                Err(_) => BgMsg::UpdateChecked {
                    manual,
                    version: None,
                    url: None,
                    note: "Could not check for updates right now.".into(),
                },
            };
            let _ = tx.send(msg);
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        });
    }

    pub(super) fn open_update_url(&self) {
        const FALLBACK: &str = "https://github.com/freefall-ai/freefall/releases";
        let url = self
            .update_url
            .as_deref()
            .and_then(|u| crate::ui::open_target::validate_link(u).ok().flatten())
            .filter(|u| u.starts_with("https://"))
            .unwrap_or_else(|| FALLBACK.to_string());
        system::open_settings(&url);
    }

    pub(super) fn drain_bg_messages(&mut self) -> bool {
        let mut any = false;
        while let Ok(status) = self.chatgpt_rx.try_recv() {
            any = true;
            self.chatgpt_sign_in = status;
            self.refresh_disclosure();
        }
        while let Ok(msg) = self.bg_rx.try_recv() {
            any = true;
            match msg {
                BgMsg::SpeechStatus { epoch, line } => {
                    if epoch == self.speech_status_gen {
                        self.speech_install.feed_status(&line);
                    }
                }
                BgMsg::SpeechStatusDone { epoch, ok } => {
                    if epoch == self.speech_status_gen {
                        self.speech_install.finish_refresh(ok);
                    }
                }
                BgMsg::SpeechInstallLine { job_id, line } => {
                    if job_id == self.speech_job_id {
                        self.speech_install.feed_install(&line);
                    }
                }
                BgMsg::SpeechInstallEnded { job_id } => {
                    if job_id != self.speech_job_id {
                        continue;
                    }
                    if let Some(mut ch) = self.speech_child.take() {
                        let _ = ch.wait();
                    }
                    if let Some(ready_id) = self.speech_install.ended() {
                        let was_same = self.settings.speech_model == ready_id;
                        self.clear_cloud_voice_drafts();
                        self.settings.speech_model = ready_id;
                        self.store.save_settings(&self.settings);
                        if self.model.live {
                            self.set_live(false);
                        }
                        if was_same && self.brain.is_some() {
                            // Force a clean reload & preload of freshly installed/re-imported weights.
                            self.brain_fingerprint = None;
                        }
                        self.brain_settings_changed();
                    }
                }
                BgMsg::SpeechImportPicked { idx, path } => {
                    self.speech_picking = false;
                    if let Some(dir) = path {
                        self.start_speech_import(idx, dir);
                    }
                }
                BgMsg::SpeechRemoved {
                    id,
                    error,
                    restart_brain,
                } => {
                    if let Some(msg) = error {
                        self.speech_install.remove_failed(&id, msg);
                        self.refresh_speech_models();
                    } else {
                        self.speech_install.removed(&id);
                    }
                    if restart_brain {
                        self.brain_failed = false;
                        self.brain_why = None;
                        self.model.brain_note = None;
                        if self.settings.start_brain {
                            self.check_brain();
                        }
                    }
                }
                BgMsg::QwenSetupEnded { ok, error } => {
                    self.speech_install.finish_qwen_setup(ok, error);
                    self.refresh_speech_models();
                    if ok && self.settings.speech_model.starts_with("qwen3-asr:") && self.brain.is_some() {
                        self.brain_fingerprint = None;
                        self.brain_settings_changed();
                    }
                }
                BgMsg::GroundingStatus { epoch, line } => {
                    if epoch == self.grounding_status_gen {
                        self.grounding_install.feed_status(&line);
                    }
                }
                BgMsg::GroundingStatusDone { epoch, ok } => {
                    if epoch == self.grounding_status_gen {
                        self.grounding_install.finish_refresh(ok);
                    }
                }
                BgMsg::GroundingInstallLine { job_id, line } => {
                    if job_id == self.grounding_job_id {
                        self.grounding_install.feed_install(&line);
                    }
                }
                BgMsg::GroundingInstallEnded { job_id } => {
                    if job_id != self.grounding_job_id {
                        continue;
                    }
                    let exit_ok = self
                        .grounding_child
                        .take()
                        .and_then(|mut ch| ch.wait().ok())
                        .is_some_and(|st| st.success());
                    if let Some(ready_id) = self.grounding_install.ended(exit_ok) {
                        let was_same = self.settings.grounding_model.trim().eq_ignore_ascii_case(&ready_id);
                        self.settings.grounding_model = ready_id;
                        self.store.save_settings(&self.settings);
                        if was_same && self.brain.is_some() {
                            self.brain_fingerprint = None;
                        }
                        self.brain_settings_changed();
                    }
                }
                BgMsg::GroundingImportPicked { idx, path } => {
                    self.grounding_picking = false;
                    if let Some(dir) = path {
                        self.start_grounding_import(idx, dir);
                    }
                }
                BgMsg::GroundingRemoved {
                    id,
                    error,
                    restart_brain,
                } => {
                    if let Some(msg) = error {
                        self.grounding_install.remove_failed(&id, msg);
                        self.refresh_grounding_models();
                    } else {
                        self.grounding_install.removed(&id);
                    }
                    if restart_brain {
                        self.brain_failed = false;
                        self.brain_why = None;
                        self.model.brain_note = None;
                        if self.settings.start_brain {
                            self.check_brain();
                        }
                    }
                }
                BgMsg::LlamaSetupEnded { ok, error } => {
                    self.grounding_install.finish_setup(ok, error);
                    self.refresh_grounding_models();
                    if ok && !self.settings.grounding_model.trim().is_empty() && self.brain.is_some() {
                        self.brain_fingerprint = None;
                        self.brain_settings_changed();
                    }
                }
                BgMsg::MicTestDone { epoch, state } => {
                    if epoch == self.mic_test_gen {
                        self.mic_test = state;
                    }
                }
                BgMsg::AppNotes(Ok(ans)) => {
                    self.app_notes = ans;
                    self.app_notes_error = None;
                }
                BgMsg::LocalActionDone(out) => {
                    if out.ok && !out.output.is_empty() {
                        self.model.answer = Some(out.output.clone());
                    }
                    self.model.notice = Some(out.summary);
                    self.relayout();
                }
                BgMsg::AppNotes(Err(e)) => {
                    self.app_notes_error = Some(e);
                }
                BgMsg::UpdateChecked {
                    manual,
                    version,
                    url,
                    note,
                } => {
                    self.update_url = url;
                    if version.is_some() {
                        self.model.update_note = Some(note.clone());
                        self.update_status = Some(note);
                    } else if manual {
                        self.update_status = Some(note);
                    }
                }
            }
        }
        any
    }

    // ---- Complete Settings tab clicks ----

    pub(super) fn settings_click(&mut self, i: usize, hit: Hit) -> bool {
        match hit {
            Hit::Mode(m) => {
                if m == Mode::Drive && !self.settings.drive_consent {
                    self.pages[i].settings.tab = 3; // Jump to Safety tab
                    self.pages[i].settings.scroll = 0.0;
                    return true;
                }
                self.model.mode = m;
                self.settings.mode = m;
                self.store.save_settings(&self.settings);
                self.reset_session();
            }
            Hit::Speed(n) => {
                self.settings.speed = match n {
                    0 => 0.0,
                    1 => 0.5,
                    _ => 1.0,
                };
                self.store.save_settings(&self.settings);
            }
            Hit::CursorSpeed(n) => {
                self.settings.cursor_speed = match n {
                    0 => CursorSpeed::Slow,
                    2 => CursorSpeed::Fast,
                    _ => CursorSpeed::Normal,
                };
                self.cursor_speed_bits
                    .store(self.settings.cursor_speed.factor().to_bits(), Ordering::Relaxed);
                self.store.save_settings(&self.settings);
            }
            Hit::PointerTolerance(n) => {
                self.settings.pointer_tolerance = match n {
                    0 => PointerTolerance::Sensitive,
                    2 => PointerTolerance::Assistive,
                    _ => PointerTolerance::Standard,
                };
                self.store.save_settings(&self.settings);
                self.reset_session();
            }
            Hit::CountdownStep(delta) => {
                let next = (self.settings.countdown as i32 + delta as i32).clamp(1, 10) as u8;
                self.settings.countdown = next;
                self.model.confirm_countdown_s = next as f64;
                self.store.save_settings(&self.settings);
            }
            Hit::PickFileSearch => {
                let names: Vec<&str> = FileSearchEngine::ALL.iter().map(|e| e.title()).collect();
                let cur = FileSearchEngine::ALL
                    .iter()
                    .position(|e| *e == self.settings.file_search);
                if let Some(sel) = self.popup(i, hit, &names, cur)
                    && let Some(&engine) = FileSearchEngine::ALL.get(sel)
                    && self.settings.file_search != engine
                {
                    self.settings.file_search = engine;
                    self.file_search_mode.store(engine.as_u8(), Ordering::Relaxed);
                    self.store.save_settings(&self.settings);
                }
            }
            Hit::PickReasoningEffort => {
                let names: Vec<&str> = ReasoningEffort::ALL.iter().map(|e| e.title()).collect();
                let cur = ReasoningEffort::ALL
                    .iter()
                    .position(|e| *e == self.settings.reasoning_effort);
                if let Some(sel) = self.popup(i, hit, &names, cur)
                    && let Some(&effort) = ReasoningEffort::ALL.get(sel)
                    && self.settings.reasoning_effort != effort
                {
                    self.settings.reasoning_effort = effort;
                    self.store.save_settings(&self.settings);
                    self.brain_settings_changed();
                }
            }
            Hit::DisableGroundingModel => {
                if !self.settings.grounding_model.trim().is_empty() {
                    self.settings.grounding_model.clear();
                    self.store.save_settings(&self.settings);
                    self.brain_settings_changed();
                }
            }
            Hit::DownloadGroundingModel(idx) => self.install_grounding_model(idx),
            Hit::ImportGroundingModel(idx) => self.pick_grounding_model_import(i, idx),
            Hit::UseGroundingModel(idx) => {
                if let Some(gm) = LOCAL_GROUNDING_MODELS.get(idx)
                    && !self.grounding_install.is_removing(gm.id)
                {
                    self.settings.grounding_model = gm.id.to_string();
                    self.store.save_settings(&self.settings);
                    self.brain_settings_changed();
                }
            }
            Hit::CancelGroundingDownload => self.cancel_grounding_download(),
            Hit::RemoveGroundingModel(idx) => self.remove_grounding_model(idx),
            Hit::SetupLlamaRuntime => self.setup_llama_runtime(),
            Hit::MicTestToggle => self.toggle_mic_test(),
            Hit::MicTestUseVocab => self.use_mic_test_in_vocab(i),
            Hit::AddVocab => self.add_vocab_entry(i),
            Hit::RemoveVocab(idx) => self.remove_vocab_entry(idx),
            Hit::PickMicrophone => {
                let mics = audio::list_microphones();
                let mut items: Vec<&str> = vec!["System default"];
                items.extend(mics.iter().map(String::as_str));
                let cur = match self.settings.microphone.as_deref() {
                    None | Some("") => Some(0),
                    Some(name) => mics.iter().position(|m| m.eq_ignore_ascii_case(name)).map(|k| k + 1),
                };
                if let Some(sel) = self.popup(i, hit, &items, cur) {
                    self.settings.microphone = if sel == 0 { None } else { mics.get(sel - 1).cloned() };
                    self.store.save_settings(&self.settings);
                    if self
                        .settings
                        .microphone
                        .as_deref()
                        .is_some_and(crate::ui::aec::is_loopback_mic_name)
                    {
                        self.model.notice = Some(
                            "This input is a loopback device (Stereo Mix); choose a physical microphone to avoid echo."
                                .into(),
                        );
                    }
                    self.restart_active_mic_if_needed();
                }
            }
            Hit::PickVoiceLanguage => {
                let names: Vec<&str> = brain::VOICE_LANGUAGES.iter().map(|(_, n)| *n).collect();
                let cur = brain::VOICE_LANGUAGES
                    .iter()
                    .position(|(c, _)| *c == self.settings.voice_language);
                if let Some(sel) = self.popup(i, hit, &names, cur)
                    && let Some(&(code, _)) = brain::VOICE_LANGUAGES.get(sel)
                {
                    self.settings.voice_language = code.to_string();
                    self.store.save_settings(&self.settings);
                    self.brain_settings_changed();
                }
            }
            Hit::PickLiveProvider => {
                let flushed = if self.settings.is_custom_live() {
                    self.flush_live_fields(i)
                } else {
                    false
                };
                let names: Vec<&str> = brain::LIVE_PROVIDERS.iter().map(|(_, label)| *label).collect();
                let cur = if self.settings.is_custom_live() {
                    brain::LIVE_PROVIDERS
                        .iter()
                        .position(|(spec, _)| brain::is_custom_live_provider(spec))
                } else {
                    brain::LIVE_PROVIDERS
                        .iter()
                        .position(|(spec, _)| spec.eq_ignore_ascii_case(self.settings.live_provider.trim()))
                };
                let mut changed = flushed;
                if let Some(sel) = self.popup(i, hit, &names, cur)
                    && let Some(&(spec, _)) = brain::LIVE_PROVIDERS.get(sel)
                    && cur != Some(sel)
                {
                    if self.model.cloud_live() {
                        self.set_live(false);
                    } else if self.wants_live {
                        self.wants_live = false;
                    }
                    self.settings.live_provider = spec.to_string();
                    if !brain::is_custom_live_provider(spec)
                        && let Some(pg) = self.pages.get_mut(i)
                    {
                        pg.settings.live_url_error = None;
                        pg.settings.live_key_draft.clear();
                    }
                    self.store.save_settings(&self.settings);
                    changed = true;
                }
                if changed {
                    self.brain_settings_changed();
                }
            }
            Hit::SaveLiveKey => self.save_live_key(i),
            Hit::ReplaceLiveKey => {
                if let Some(pg) = self.pages.get_mut(i) {
                    pg.settings.live_key_draft.begin_replacement();
                }
                self.layout_page(i);
                self.focus_field(i, FieldId::LiveKey);
            }
            Hit::CancelLiveKeyReplace => {
                if let Some(pg) = self.pages.get_mut(i) {
                    pg.settings.live_key_draft.clear();
                }
                self.clear_field(i, FieldId::LiveKey);
            }
            Hit::RemoveLiveKey => self.remove_live_key(i),
            Hit::ResetLiveCustom => self.reset_live_custom(i),
            Hit::PickVoiceSttProvider => {
                let flushed = self.flush_voice_stt_fields(i);
                let names: Vec<&str> = VoiceSttProvider::ALL.iter().map(|p| p.title()).collect();
                let cur = VoiceSttProvider::ALL
                    .iter()
                    .position(|p| *p == self.settings.voice_stt_provider);
                let mut changed = flushed;
                if let Some(sel) = self.popup(i, hit, &names, cur)
                    && let Some(&prov) = VoiceSttProvider::ALL.get(sel)
                    && self.settings.voice_stt_provider != prov
                {
                    let prev = self.settings.voice_stt_provider;
                    self.settings.voice_stt_provider = prov;
                    if !prev.shares_endpoint_family(prov) {
                        // Drop incompatible previous-vendor URL/model overrides so e.g. a
                        // DashScope WebSocket URL never gets sent to Groq, Doubao, or Gemini.
                        self.settings.voice_stt_url.clear();
                        self.settings.voice_stt_model.clear();
                        self.settings.voice_stt_allow_http = false;
                        if let Some(pg) = self.pages.get_mut(i) {
                            pg.settings.voice_stt_url_draft = None;
                            pg.settings.voice_stt_model_draft = None;
                            pg.settings.voice_stt_url_error = None;
                        }
                        self.clear_field(i, FieldId::VoiceSttUrl);
                        self.clear_field(i, FieldId::VoiceSttModel);
                    }
                    self.store.save_settings(&self.settings);
                    changed = true;
                }
                if changed {
                    self.brain_settings_changed();
                }
            }
            Hit::SaveVoiceSttKey => self.save_voice_stt_key(i),
            Hit::ReplaceVoiceSttKey => {
                if let Some(pg) = self.pages.get_mut(i) {
                    pg.settings.voice_key_draft.begin_replacement();
                }
                self.layout_page(i);
                self.focus_field(i, FieldId::VoiceSttKey);
            }
            Hit::CancelVoiceSttKeyReplace => {
                if let Some(pg) = self.pages.get_mut(i) {
                    pg.settings.voice_key_draft.clear();
                }
                self.clear_field(i, FieldId::VoiceSttKey);
            }
            Hit::RemoveVoiceSttKey => self.remove_voice_stt_key(i),
            Hit::ResetVoiceStt => self.reset_voice_stt(i),
            Hit::PickVoiceEngine => {
                let items = ["On this PC", "OpenAI (cloud)"];
                let cur = Some(usize::from(self.settings.voice_engine == VoiceEngine::OpenAI));
                if let Some(sel) = self.popup(i, hit, &items, cur) {
                    self.settings.voice_engine = if sel == 1 {
                        VoiceEngine::OpenAI
                    } else {
                        VoiceEngine::System
                    };
                    self.settings.voice_name.clear();
                    self.store.save_settings(&self.settings);
                    self.refresh_disclosure();
                }
            }
            Hit::PickVoiceName => {
                let voices: Vec<String> = match self.settings.voice_engine {
                    VoiceEngine::System => speech::list_system_voices(),
                    VoiceEngine::OpenAI => CLOUD_VOICES.iter().map(|s| s.to_string()).collect(),
                };
                let mut items: Vec<&str> = vec!["Default"];
                items.extend(voices.iter().map(String::as_str));
                let cur = if self.settings.voice_name.is_empty() {
                    Some(0)
                } else {
                    voices
                        .iter()
                        .position(|v| v.eq_ignore_ascii_case(&self.settings.voice_name))
                        .map(|k| k + 1)
                };
                if let Some(sel) = self.popup(i, hit, &items, cur) {
                    self.settings.voice_name = if sel == 0 {
                        String::new()
                    } else {
                        voices.get(sel - 1).cloned().unwrap_or_default()
                    };
                    self.store.save_settings(&self.settings);
                }
            }
            Hit::VoiceRate(n) => {
                self.settings.voice_rate = match n {
                    0 => 0.2,
                    2 => 0.8,
                    _ => 0.5,
                };
                self.store.save_settings(&self.settings);
            }
            Hit::TestVoice => self.play_test_reply(None),
            Hit::DownloadSpeechModel(idx) => self.install_speech_model(idx),
            Hit::ImportSpeechModel(idx) => self.pick_speech_model_import(i, idx),
            Hit::UseSpeechModel(idx) => {
                if let Some(sm) = LOCAL_SPEECH_MODELS.get(idx)
                    && !self.speech_install.is_removing(sm.id)
                {
                    self.clear_cloud_voice_drafts();
                    self.settings.speech_model = sm.id.to_string();
                    self.store.save_settings(&self.settings);
                    if self.model.live {
                        self.set_live(false);
                    }
                    self.brain_settings_changed();
                }
            }
            Hit::CancelSpeechDownload => self.cancel_speech_download(),
            Hit::RemoveSpeechModel(idx) => self.remove_speech_model(idx),
            Hit::SetupQwenAsrRuntime => self.setup_qwen_asr_runtime(),
            Hit::CheckChatGpt => self.check_chatgpt_plan(),
            Hit::RecordShortcut(slot) => {
                self.pages[i].settings.recording_shortcut = Some(slot);
            }
            Hit::ClearShortcut(slot) => {
                match slot {
                    1 => self.settings.open_shortcut = None,
                    2 => self.settings.stop_shortcut = None,
                    _ => {}
                }
                self.store.save_settings(&self.settings);
                self.register_shortcuts();
            }
            Hit::RestoreTalkShortcut => {
                self.settings.talk_shortcut = Some(ShortcutSpec::DEFAULT_TALK);
                self.store.save_settings(&self.settings);
                self.register_shortcuts();
            }
            Hit::CaptureScope(private) => {
                self.settings.capture_mode = if private { CaptureMode::App } else { CaptureMode::Screen };
                self.store.save_settings(&self.settings);
                self.sync_capture_model();
                self.sync_draw_overlay_capture();
                self.sync_capture_affinity();
                self.reset_session();
            }
            Hit::PickPrivateApp => self.pick_private_app(i, hit),
            Hit::ClearMemory => {
                self.memory.clear();
                self.sync_memory_to_worker();
            }
            Hit::PickNoteApp => {
                let current_note_app = self
                    .pages
                    .get(i)
                    .map(|p| p.settings.note_app.clone())
                    .unwrap_or_default();
                let apps = system::running_apps(&current_note_app);
                let mut items: Vec<&str> = vec!["Choose a running app"];
                items.extend(apps.iter().map(String::as_str));
                let cur = if current_note_app.is_empty() {
                    Some(0)
                } else {
                    apps.iter()
                        .position(|a| a.eq_ignore_ascii_case(&current_note_app))
                        .map(|k| k + 1)
                };
                if let Some(sel) = self.popup(i, hit, &items, cur)
                    && let Some(pg) = self.pages.get_mut(i)
                {
                    pg.settings.note_app = if sel == 0 {
                        String::new()
                    } else {
                        apps.get(sel - 1).cloned().unwrap_or_default()
                    };
                }
            }
            Hit::AddAppNote => self.add_app_note(i),
            Hit::RemoveAppNote(idx) => self.remove_app_note(idx),
            Hit::OpenPermission(n) => {
                if let Some(uri) = crate::ui::onboarding::PERMISSIONS.get(n).and_then(|p| p.settings) {
                    system::open_settings(uri);
                }
            }
            Hit::CheckUpdates => self.check_updates(true),
            Hit::PickCaptureDisplay => {
                let labels = crate::win::capture::display_labels();
                let mut items: Vec<String> = vec!["Follow cursor".to_string()];
                if labels.is_empty() {
                    items.push("Primary display".to_string());
                } else {
                    items.extend(labels);
                }
                let refs: Vec<&str> = items.iter().map(String::as_str).collect();
                let cur = match self.settings.capture_display {
                    crate::ui::store::CaptureDisplay::AutoFollowCursor => Some(0),
                    crate::ui::store::CaptureDisplay::Primary => Some(1),
                    crate::ui::store::CaptureDisplay::Display(n) => Some((n as usize).min(refs.len() - 1)),
                };
                if let Some(sel) = self.popup(i, hit, &refs, cur) {
                    let next = match sel {
                        0 => crate::ui::store::CaptureDisplay::AutoFollowCursor,
                        1 => crate::ui::store::CaptureDisplay::Primary,
                        n => crate::ui::store::CaptureDisplay::Display(n as u32),
                    };
                    self.apply_capture_display(next, false);
                }
            }
            Hit::AddStarterActions => {
                let path = crate::ui::local_actions::LocalActionStore::file_path(&system::data_dir());
                for tmpl in crate::ui::local_actions::LocalActionStore::starter_templates() {
                    let _ = self.local_actions.upsert(tmpl);
                }
                if let Err(e) = self.local_actions.save(&path) {
                    self.model.notice = Some(e);
                } else {
                    self.model.notice = Some(format!(
                        "Saved {} allowlisted local actions to local_actions.json.",
                        self.local_actions.actions.len()
                    ));
                }
            }
            Hit::OpenLocalActions => {
                let path = crate::ui::local_actions::LocalActionStore::file_path(&system::data_dir());
                if !path.is_file() {
                    let _ = self.local_actions.save(&path);
                }
                let _ = Command::new("explorer.exe").arg(&path).spawn();
            }
            Hit::RunDoctor => self.run_gui_doctor(),
            Hit::ExportDiagnostics => self.export_gui_diagnostics(),
            Hit::Tab(t) => {
                if self.pages[i].settings.tab == 1 && t != 1 {
                    self.stop_mic_test_if_recording();
                    let mut changed = !self.settings.voice_stays_local() && self.flush_voice_stt_fields(i);
                    if !self.settings.voice_stays_local() && self.settings.is_custom_live() {
                        changed |= self.flush_live_fields(i);
                    }
                    self.pages[i].settings.voice_key_draft.clear();
                    self.pages[i].settings.live_key_draft.clear();
                    if changed {
                        self.brain_settings_changed();
                    }
                }
                if self.pages[i].settings.tab == 2 && t != 2 {
                    let changed =
                        brain::is_custom_provider(&self.settings.provider) && self.flush_custom_model_fields(i);
                    self.pages[i].settings.draft.clear();
                    if changed {
                        self.brain_settings_changed();
                    }
                }
                self.pages[i].settings.tab = t;
                self.pages[i].settings.scroll = 0.0;
                self.pages[i].settings.recording_shortcut = None;
                if t == 1 {
                    self.refresh_speech_models();
                    self.refresh_vocab();
                } else if t == 2 {
                    if let Some(acc) = brain::provider(&self.settings.provider).key_account
                        && let Some(idx) = brain::key_accounts().iter().position(|a| *a == acc)
                    {
                        self.pages[i].settings.key_account = idx;
                        self.pages[i].settings.draft.clear();
                    }
                    if self.chatgpt_sign_in == brain::ChatGptSignIn::Unchecked {
                        self.check_chatgpt_plan();
                    }
                    self.refresh_grounding_models();
                } else if t == 5 {
                    self.refresh_app_notes();
                }
            }
            _ => return false,
        }
        true
    }

    pub(super) fn on_page_opened(&mut self, kind: PageKind) {
        if kind == PageKind::Settings {
            self.refresh_speech_models();
            self.refresh_grounding_models();
            self.refresh_vocab();
            self.refresh_app_notes();
            self.local_actions = crate::ui::local_actions::LocalActionStore::load(
                &crate::ui::local_actions::LocalActionStore::file_path(&system::data_dir()),
            );
        }
    }

    /// Handle Windows `WM_POWERBROADCAST` resume from sleep/hibernate: refresh monitors
    /// and schedule prompt local brain reconnection without losing history.
    pub(super) fn on_power_resume(&mut self) {
        self.top_bar.dirty = true;
        if let Some(ov) = self.draw_overlay.as_mut() {
            ov.sync_monitors();
        }
        if self.settings.auto_reconnect_brain && self.settings.start_brain {
            self.watchdog.note_power_resume(self.now());
            self.brain_failed = false;
            self.brain_why = None;
            if self.model.status != crate::ui::model::Status::Connected {
                self.check_brain();
            }
        }
    }

    fn restore_foreground_after_menu(&self, prev_fg: HWND) {
        if prev_fg.is_invalid() || prev_fg == self.popover || prev_fg == self.top_bar.hwnd {
            return;
        }
        // SAFETY: restore focus to the previously active non-Freefall window so top-bar menus never strand focus.
        unsafe {
            if IsWindow(Some(prev_fg)).as_bool() && IsWindowVisible(prev_fg).as_bool() && !IsIconic(prev_fg).as_bool() {
                struct Guard;
                impl Drop for Guard {
                    fn drop(&mut self) {
                        RESTORING_FOCUS.set(false);
                    }
                }
                RESTORING_FOCUS.set(true);
                let _guard = Guard;
                let _ = SetForegroundWindow(prev_fg);
            }
        }
    }

    fn apply_capture_display(&mut self, display: crate::ui::store::CaptureDisplay, force_screen: bool) {
        let next_mode = if force_screen {
            CaptureMode::Screen
        } else {
            self.settings.capture_mode
        };
        if self.settings.capture_mode == next_mode && self.settings.capture_display == display {
            return;
        }
        self.settings.capture_mode = next_mode;
        self.settings.capture_display = display;
        self.store.save_settings(&self.settings);
        self.sync_capture_model();
        self.sync_draw_overlay_capture();
        self.sync_capture_affinity();
        if self.settings.capture_mode == CaptureMode::Screen {
            self.reset_session();
            self.top_bar.display_flash_until = self.now() + 1.2;
        } else {
            self.reset_idle_worker();
        }
        self.top_bar.dirty = true;
        self.relayout_pages();
        self.relayout();
    }

    pub(super) fn top_bar_display_menu(&mut self) {
        use crate::ui::i18n::tr;
        use crate::ui::store::CaptureDisplay;
        use crate::win::gui::render::wide;

        let labels = crate::win::capture::display_labels();
        let display_count = labels.len().max(1);
        let anchor = self.top_bar_anchor_for(Hit::TopBarSwitchDisplay);
        // SAFETY: popup menu built, shown, and destroyed within this call.
        let (prev_fg, picked) = unsafe {
            let prev = GetForegroundWindow();
            let Ok(menu) = CreatePopupMenu() else { return };
            let auto_sel = self.settings.capture_mode == CaptureMode::Screen
                && self.settings.capture_display == CaptureDisplay::AutoFollowCursor;
            let _ = AppendMenuW(
                menu,
                MF_STRING | if auto_sel { MF_CHECKED } else { MF_UNCHECKED },
                1,
                PCWSTR(wide(&tr("Follow cursor")).as_ptr()),
            );
            for idx in 0..display_count {
                let n = (idx + 1) as u32;
                let text = labels
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| tr(&format!("Display {n}")).into_owned());
                let sel = self.settings.capture_mode == CaptureMode::Screen
                    && ((n == 1 && self.settings.capture_display == CaptureDisplay::Primary)
                        || self.settings.capture_display == CaptureDisplay::Display(n));
                let _ = AppendMenuW(
                    menu,
                    MF_STRING | if sel { MF_CHECKED } else { MF_UNCHECKED },
                    10 + idx,
                    PCWSTR(wide(&text).as_ptr()),
                );
            }
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let priv_sel = self.settings.capture_mode == CaptureMode::App;
            let priv_label = if self.settings.private_app.trim().is_empty() {
                tr("Private mode: one app").into_owned()
            } else {
                format!("{} ({})", tr("Private mode"), self.settings.private_app.trim())
            };
            let _ = AppendMenuW(
                menu,
                MF_STRING | if priv_sel { MF_CHECKED } else { MF_UNCHECKED },
                900,
                PCWSTR(wide(&priv_label).as_ptr()),
            );
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                901,
                PCWSTR(wide(&tr("Choose app in Settings > Privacy\u{2026}")).as_ptr()),
            );
            let _ = SetForegroundWindow(self.popover);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN,
                anchor.x,
                anchor.y,
                None,
                self.popover,
                None,
            );
            let _ = DestroyMenu(menu);
            let _ = PostMessageW(Some(self.popover), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            (prev, cmd.0 as usize)
        };
        let mut opened_settings = false;
        match picked {
            1 => self.apply_capture_display(CaptureDisplay::AutoFollowCursor, true),
            id if (10..10 + display_count).contains(&id) => {
                let n = (id - 10 + 1) as u32;
                let next = if n == 1 {
                    CaptureDisplay::Primary
                } else {
                    CaptureDisplay::Display(n)
                };
                self.apply_capture_display(next, true);
            }
            900 => {
                if self.settings.private_app.trim().is_empty() {
                    opened_settings = true;
                    self.open_page(PageKind::Settings);
                    if let Some(pi) = self.pages.iter().position(|p| p.kind == PageKind::Settings) {
                        self.pages[pi].settings.tab = 5;
                        self.pages[pi].settings.scroll = 0.0;
                        self.layout_page(pi);
                    }
                } else if self.settings.capture_mode != CaptureMode::App {
                    self.settings.capture_mode = CaptureMode::App;
                    self.store.save_settings(&self.settings);
                    self.sync_capture_model();
                    self.sync_draw_overlay_capture();
                    self.sync_capture_affinity();
                    self.reset_session();
                    self.top_bar.display_flash_until = self.now() + 1.2;
                    self.top_bar.dirty = true;
                    self.relayout_pages();
                    self.relayout();
                }
            }
            901 => {
                opened_settings = true;
                self.open_page(PageKind::Settings);
                if let Some(pi) = self.pages.iter().position(|p| p.kind == PageKind::Settings) {
                    self.pages[pi].settings.tab = 5;
                    self.pages[pi].settings.scroll = 0.0;
                    self.layout_page(pi);
                }
            }
            _ => {}
        }
        if !opened_settings {
            self.restore_foreground_after_menu(prev_fg);
        }
    }

    pub(super) fn top_bar_mode_menu(&mut self) {
        use crate::ui::i18n::tr;
        use crate::ui::model;
        use crate::win::gui::render::wide;

        let anchor = self.top_bar_anchor_for(Hit::TopBarCycleMode);
        // SAFETY: popup menu built, shown, and destroyed within this call.
        let (prev_fg, picked) = unsafe {
            let prev = GetForegroundWindow();
            let Ok(menu) = CreatePopupMenu() else { return };
            for (idx, &md) in model::MODES.iter().enumerate() {
                let label = if md == Mode::Drive && !self.settings.drive_consent {
                    tr("Drive mode (enable in Settings > Safety)").into_owned()
                } else {
                    tr(model::mode_title(md)).into_owned()
                };
                let sel = self.model.mode == md;
                let _ = AppendMenuW(
                    menu,
                    MF_STRING | if sel { MF_CHECKED } else { MF_UNCHECKED },
                    idx + 1,
                    PCWSTR(wide(&label).as_ptr()),
                );
            }
            let _ = SetForegroundWindow(self.popover);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN,
                anchor.x,
                anchor.y,
                None,
                self.popover,
                None,
            );
            let _ = DestroyMenu(menu);
            let _ = PostMessageW(Some(self.popover), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            (prev, cmd.0 as usize)
        };
        let mut opened_settings = false;
        if let Some(&md) = picked.checked_sub(1).and_then(|k| model::MODES.get(k)) {
            if md == Mode::Drive && !self.settings.drive_consent {
                opened_settings = true;
                self.open_page(PageKind::Settings);
                if let Some(pi) = self.pages.iter().position(|p| p.kind == PageKind::Settings) {
                    self.pages[pi].settings.tab = 3;
                    self.pages[pi].settings.scroll = 0.0;
                    self.layout_page(pi);
                }
            } else if self.model.mode != md || self.settings.mode != md {
                self.model.mode = md;
                self.settings.mode = md;
                self.store.save_settings(&self.settings);
                self.reset_session();
                self.top_bar.dirty = true;
                self.relayout_pages();
                self.relayout();
            }
        }
        if !opened_settings {
            self.restore_foreground_after_menu(prev_fg);
        }
    }

    fn top_bar_anchor_for(&self, hit: Hit) -> POINT {
        let s = self.top_bar.scale.max(1.0);
        if let Some((r, _)) = self.top_bar.scene.hits.iter().find(|(_, h)| *h == hit) {
            POINT {
                x: self.top_bar.origin.0 + (r.x * s).round() as i32,
                y: self.top_bar.origin.1 + ((r.bottom() + 6.0) * s).round() as i32,
            }
        } else {
            POINT {
                x: self.top_bar.origin.0,
                y: self.top_bar.origin.1 + (44.0 * s).round() as i32,
            }
        }
    }

    /// Match `@ff <id>` or exact registered voice triggers against allowlisted local actions.
    /// Returns true when handled locally (bypassing the VLM planner cleanly).
    pub(super) fn try_run_local_action(&mut self, text: &str) -> bool {
        use crate::ui::local_actions::{ActionMatch, LocalActionStore};
        let path = LocalActionStore::file_path(&system::data_dir());
        self.local_actions = LocalActionStore::load(&path);
        match self.local_actions.match_input(text) {
            ActionMatch::None => false,
            ActionMatch::UnknownExplicit(query) => {
                let ids: Vec<&str> = self.local_actions.actions.iter().map(|a| a.id.as_str()).collect();
                let list = if ids.is_empty() {
                    "none registered yet — add starters in Settings > General".to_string()
                } else {
                    ids.join(", ")
                };
                self.model.notice = Some(if query.is_empty() {
                    format!("Available @ff local actions: {list}")
                } else {
                    format!("Unknown @ff action '{query}'. Available: {list}")
                });
                self.relayout();
                true
            }
            ActionMatch::Matched(act) => {
                let action = act.clone();
                if action.effective_confirm() {
                    let args_preview = if action.args.is_empty() {
                        String::new()
                    } else {
                        format!(" {}", action.args.join(" "))
                    };
                    let prompt = crate::win::gui::render::wide(&format!(
                        "Run allowlisted local action “{}”?\n\nCommand: {}{}",
                        action.label, action.program, args_preview
                    ));
                    let title = crate::win::gui::render::wide("Freefall — Confirm Local Action");
                    // SAFETY: modal confirmation on our own popover window before running allowlisted action.
                    let ans = unsafe {
                        MessageBoxW(
                            Some(self.popover),
                            windows::core::PCWSTR(prompt.as_ptr()),
                            windows::core::PCWSTR(title.as_ptr()),
                            MB_YESNO | MB_ICONQUESTION,
                        )
                    };
                    if ans != IDYES {
                        self.model.notice = Some(format!("Cancelled local action '{}'.", action.label));
                        self.relayout();
                        return true;
                    }
                }
                let tx = self.bg_tx.clone();
                let hwnd = self.popover.0 as isize;
                self.model.notice = Some(format!("Running local action '{}'\u{2026}", action.label));
                self.relayout();
                let _ = std::thread::Builder::new()
                    .name("freefall-local-action".to_string())
                    .spawn(move || {
                        let out = crate::ui::local_actions::execute_action(&action);
                        let _ = tx.send(BgMsg::LocalActionDone(out));
                        unsafe {
                            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
                        }
                    });
                true
            }
        }
    }

    fn collect_doctor_report(&self) -> crate::ui::doctor::DoctorReport {
        let capture_check = crate::win::capture::check_support()
            .map(|()| "Windows.Graphics.Capture supported (no frame captured).".to_string());
        let displays = crate::win::capture::display_labels();
        let elevated = crate::win::probe::elevated(std::process::id());
        let microphones = audio::list_microphones();
        let loopback_available = audio::wasapi_loopback_available();
        let exe = std::env::current_exe().unwrap_or_default();
        let brain_python_found = system::brain_command(&exe).is_some();
        let qwen_asr_venv_ready = std::env::var_os("USERPROFILE")
            .map(std::path::PathBuf::from)
            .map(|h| {
                h.join(".freefall")
                    .join("qwen-asr-venv")
                    .join("Scripts")
                    .join("python.exe")
                    .is_file()
            })
            .unwrap_or(false);
        crate::ui::doctor::evaluate(&crate::ui::doctor::DoctorFacts {
            version: env!("CARGO_PKG_VERSION").to_string(),
            capture_check,
            displays,
            elevated,
            microphones,
            selected_mic: self.settings.microphone.clone(),
            loopback_available,
            shortcut_note: self.hotkey_note.clone(),
            brain_url: self.settings.brain.clone(),
            brain_running: self.brain.is_some() || self.model.status == crate::ui::model::Status::Connected,
            brain_python_found,
            qwen_asr_venv_ready,
            nvidia_gpu_hint: None,
            local_actions_count: self.local_actions.actions.len(),
        })
    }

    pub(super) fn run_gui_doctor(&mut self) {
        let report = self.collect_doctor_report();
        let summary = report.summary_line();
        self.doctor_summary = Some(summary.clone());
        self.doctor_report = Some(report);
        self.model.notice = Some(format!("Doctor: {summary}"));
        self.relayout_pages();
        self.relayout();
    }

    pub(super) fn export_gui_diagnostics(&mut self) {
        let report = self
            .doctor_report
            .clone()
            .unwrap_or_else(|| self.collect_doctor_report());
        self.doctor_summary = Some(report.summary_line());
        let log_tail = std::fs::read_to_string(Self::log_path()).unwrap_or_default();
        let out_dir = system::data_dir().join("diagnostics");
        match crate::ui::doctor::export_redacted_bundle(
            &out_dir,
            &report,
            &self.settings,
            &log_tail,
            unix_now().max(0) as u64,
        ) {
            Ok(path) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| path.display().to_string());
                self.diagnostics_note = Some(format!("Saved redacted bundle: {name}"));
                let _ = Command::new("explorer.exe").arg("/select,").arg(&path).spawn();
            }
            Err(e) => {
                self.diagnostics_note = Some(format!("Export failed: {e}"));
            }
        }
        self.doctor_report = Some(report);
        self.relayout_pages();
    }
}

fn register_spec(hwnd: HWND, id: i32, spec: ShortcutSpec) -> windows::core::Result<()> {
    let mut mods = MOD_NOREPEAT;
    if spec.ctrl {
        mods |= MOD_CONTROL;
    }
    if spec.alt {
        mods |= MOD_ALT;
    }
    if spec.shift {
        mods |= MOD_SHIFT;
    }
    if spec.win {
        mods |= MOD_WIN;
    }
    // SAFETY: register a hotkey on our own message window.
    unsafe { RegisterHotKey(Some(hwnd), id, HOT_KEY_MODIFIERS(mods.0), spec.vk as u32) }
}

/// Append one privacy-safe numeric diagnostic line to `%APPDATA%\Freefall\voice_diag.log`,
/// keeping the file strictly bounded (<= 256 KiB).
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
