//! Global shortcuts, persistent worker sessions, confirmations, drawings, and memory.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::channel;
use std::time::Duration;

use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::{DrawEvent, Mode, Point};
use freefall_client_core::transport::WsTransport;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey, VK_CONTROL, VK_ESCAPE,
    VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{WDA_EXCLUDEFROMCAPTURE, WDA_NONE};

use super::{
    App, EventSource, HOTKEY_OPEN_ID, HOTKEY_STOP_ID, HOTKEY_TALK_ID, LAST_FOREGROUND, WM_APP_EVENT, unix_now,
};
use crate::ui::app_notes;
use crate::ui::brain;
use crate::ui::model::SessionEvent;
use crate::ui::store::{CaptureMode, ShortcutSpec};
use crate::ui::vocab::MicTestState;
use crate::ui::worker::{self, WorkerCmd};
use crate::win::gui::{system, win32};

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
        epoch: u64,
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
        for id in [HOTKEY_OPEN_ID, HOTKEY_TALK_ID, HOTKEY_STOP_ID] {
            win32::unregister_hotkey(self.popover, id);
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
            if note.is_none() {
                note = Some("That shortcut is already used by another Freefall action.".into());
            }
        }

        // 3. Optional extra Stop shortcut
        if let Some(stop_sc) = self.settings.stop_shortcut {
            if stop_sc == talk || stop_sc == open {
                if note.is_none() {
                    note = Some("That shortcut is already used by another Freefall action.".into());
                }
            } else if register_spec(self.popover, HOTKEY_STOP_ID, stop_sc).is_err() && note.is_none() {
                note = Some(format!(
                    "Another app holds {}. Change it in Settings > Shortcuts.",
                    stop_sc.display()
                ));
            }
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
        let down = |k: u16| win32::key_down(k as i32);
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
        let ime = system::has_east_asian_ime();
        let cur_talk = self.settings.talk_shortcut.unwrap_or_else(|| {
            if ime || self.talk_hotkey_display == ShortcutSpec::FALLBACK_TALK.display() {
                ShortcutSpec::FALLBACK_TALK
            } else {
                ShortcutSpec::DEFAULT_TALK
            }
        });
        let default_open = if cur_talk == ShortcutSpec::DEFAULT_OPEN {
            ShortcutSpec::FALLBACK_TALK
        } else {
            ShortcutSpec::DEFAULT_OPEN
        };
        let cur_open = self.settings.open_shortcut.unwrap_or(default_open);
        let conflict = match slot {
            0 => spec == cur_open || self.settings.stop_shortcut == Some(spec),
            1 => spec == cur_talk || self.settings.stop_shortcut == Some(spec),
            2 => spec == cur_talk || spec == cur_open,
            _ => false,
        };
        if conflict {
            self.hotkey_note = Some("That shortcut is already used by another Freefall action.".into());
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
        let repaint_ms = self.repaint_ms.clone();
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
                    win32::post_raw(hwnd, WM_APP_EVENT);
                });
                let mut emit = |e: SessionEvent| {
                    let _ = tx.send((EventSource::Worker(worker_gen), e));
                    win32::post_raw(hwnd, WM_APP_EVENT);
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
                            let pt = win32::cursor_pos();
                            let fg = win32::foreground_window();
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
                        worker::run_persistent_with_speed(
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
                            Some(repaint_ms),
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
        let visible = self.settings.drawing_on
            && self.settings.drawings_visible
            && self.settings.capture_mode != CaptureMode::App;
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
        win32::set_display_affinity(self.popover, aff);
        win32::set_display_affinity(self.companion.hwnd, aff);
        for pg in &self.pages {
            win32::set_display_affinity(pg.hwnd, aff);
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
