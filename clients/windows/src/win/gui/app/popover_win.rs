//! Command popover window: show/hide, layout, task submission, and worker event drain.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use freefall_client_core::protocol::Mode;
use freefall_client_core::session::ClientConfig;
use freefall_client_core::transport::WsTransport;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, DEFAULT_CHARSET, DeleteObject, OUT_DEFAULT_PRECIS,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{IsWindowEnabled, SetFocus};
use windows::Win32::UI::Shell::{NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

use super::wndproc::paint_window;
use super::{
    App, EM_SETSEL, EventSource, LAST_FOREGROUND, PageKind, RESTORING_FOCUS, TRAY_ID, WM_APP_EVENT, app_name, unix_now,
};
use crate::ui::draw::Hit;
use crate::ui::model::{SessionEvent, Status};
use crate::ui::onboarding;
use crate::ui::popover;
use crate::ui::worker::{self, WorkerCmd};
use crate::win::gui::render::wide;
use crate::win::gui::{system, win32};

impl App {
    // ---- popover ----

    pub(super) fn show_popover(&mut self) {
        if self.model.status != Status::Connected && self.model.current.is_none() {
            self.check_brain();
        }
        self.refresh_target_app();
        // SAFETY: positioning and showing our own window.
        unsafe {
            let ident = NOTIFYICONIDENTIFIER {
                cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
                hWnd: self.popover,
                uID: TRAY_ID,
                ..Default::default()
            };
            let mut cursor = POINT::default();
            let _ = GetCursorPos(&mut cursor);
            let icon = Shell_NotifyIconGetRect(&ident).ok();
            let at = icon
                .map(|r| POINT {
                    x: (r.left + r.right) / 2,
                    y: (r.top + r.bottom) / 2,
                })
                .unwrap_or(cursor);
            let (work, _) = system::monitor_at(at);
            self.scale = system::scale_at(at);
            self.relayout_scene();
            let w = (popover::WIDTH * self.scale).ceil() as i32;
            let h = (self.scene.height * self.scale).ceil() as i32;
            let gap = (12.0 * self.scale) as i32;
            let x = (at.x - w / 2).clamp(work.left + gap, (work.right - w - gap).max(work.left));
            let (y, anchor) = if at.y >= work.bottom - gap {
                (work.bottom - h - gap, Some(work.bottom - gap))
            } else if at.y <= work.top + gap {
                (work.top + gap, None)
            } else {
                // No tray (opened from the shortcut): bottom right, above the taskbar.
                (work.bottom - h - gap, Some(work.bottom - gap))
            };
            let x = if icon.is_none() { work.right - w - gap } else { x };
            self.anchor_bottom = anchor;
            let _ = SetWindowPos(self.popover, Some(HWND_TOPMOST), x, y, w, h, SWP_SHOWWINDOW);
            self.shown_at = Instant::now();
            let _ = SetForegroundWindow(self.popover);
            let _ = SetFocus(Some(self.edit));
        }
        self.relayout();
        self.sync_frame_timer();
    }

    /// Open (or toggle closed) the command popover centered directly below the top-center bar.
    pub(super) fn show_popover_below_top_bar(&mut self) {
        if self.visible() {
            self.hide_popover();
            return;
        }
        if self.model.status != Status::Connected && self.model.current.is_none() {
            self.check_brain();
        }
        self.refresh_target_app();
        // SAFETY: positioning and showing our own window.
        unsafe {
            let scale = if self.top_bar.scale > 0.0 {
                self.top_bar.scale
            } else {
                self.scale
            };
            let work = if self.top_bar.work.right > self.top_bar.work.left {
                self.top_bar.work
            } else {
                system::monitor_at(POINT {
                    x: self.top_bar.origin.0,
                    y: self.top_bar.origin.1,
                })
                .0
            };
            self.scale = scale;
            self.relayout_scene();
            let w = (popover::WIDTH * self.scale).ceil() as i32;
            let h = (self.scene.height * self.scale).ceil() as i32;
            let gap = (8.0 * self.scale).ceil() as i32;
            let bar_w = (self.top_bar.scene.width * scale).ceil() as i32;
            let bar_h = ((if self.settings.top_bar_collapsed { 26.0 } else { 46.0 }) * scale).ceil() as i32;
            let bar_cx = self.top_bar.origin.0 + bar_w / 2;
            let x = (bar_cx - w / 2).clamp(work.left + gap, (work.right - w - gap).max(work.left));
            let y = (self.top_bar.origin.1 + bar_h + gap).clamp(work.top + gap, (work.bottom - h - gap).max(work.top));
            self.anchor_bottom = None;
            let _ = SetWindowPos(self.popover, Some(HWND_TOPMOST), x, y, w, h, SWP_SHOWWINDOW);
            self.shown_at = Instant::now();
            let _ = SetForegroundWindow(self.popover);
            let _ = SetFocus(Some(self.edit));
        }
        self.relayout();
        self.sync_frame_timer();
    }

    pub(super) fn hide_popover(&mut self) {
        win32::hide_window(self.popover);
        self.model.hover = None;
        self.sync_frame_timer();
    }

    /// Background mode acts in the app that was in front.
    pub(super) fn refresh_target_app(&mut self) {
        let h = LAST_FOREGROUND.get();
        self.model.target_app = (h != 0).then(|| app_name(h)).flatten();
    }

    pub(super) fn relayout_scene(&mut self) {
        self.scene = popover::layout(&self.model, &self.palette, &self.renderer, self.now(), unix_now());
    }

    /// Lay out again, resize the window to fit, place the ask field, repaint.
    pub(super) fn relayout(&mut self) {
        self.relayout_scene();
        self.sync_frame_timer();
        let scale = self.scale;
        if self.visible() {
            let r = win32::window_rect(self.popover);
            let w = (popover::WIDTH * scale).ceil() as i32;
            let h = (self.scene.height * scale).ceil() as i32;
            if r.right - r.left != w || r.bottom - r.top != h {
                let y = match self.anchor_bottom {
                    Some(b) => b - h,
                    None => {
                        let (work, _) = system::monitor_at(POINT { x: r.left, y: r.top });
                        let gap = (8.0 * scale).ceil() as i32;
                        r.top.clamp(work.top + gap, (work.bottom - h - gap).max(work.top + gap))
                    }
                };
                // SAFETY: resizes our own popover window.
                unsafe {
                    let _ = SetWindowPos(self.popover, None, r.left, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
                }
            }
        }
        // SAFETY: sizing our own child edit control.
        unsafe {
            if let Some(f) = self.scene.field {
                if self.edit_font_scale != scale {
                    let family = wide(system::edit_font_family(false));
                    let font = CreateFontW(
                        -(13.0 * scale).round() as i32,
                        0,
                        0,
                        0,
                        400,
                        0,
                        0,
                        0,
                        DEFAULT_CHARSET,
                        OUT_DEFAULT_PRECIS,
                        CLIP_DEFAULT_PRECIS,
                        CLEARTYPE_QUALITY,
                        0,
                        PCWSTR(family.as_ptr()),
                    );
                    SendMessageW(self.edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
                    if !self.edit_font.is_invalid() {
                        let _ = DeleteObject(self.edit_font.into());
                    }
                    self.edit_font = font;
                    self.edit_font_scale = scale;
                }
                let line = (18.0 * scale).round() as i32;
                let _ = SetWindowPos(
                    self.edit,
                    None,
                    (f.x * scale).round() as i32,
                    ((f.mid_y()) * scale).round() as i32 - line / 2,
                    (f.w * scale).round() as i32,
                    line,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        self.invalidate();
    }

    pub(super) fn paint(&mut self) {
        paint_window(
            &self.renderer,
            &mut self.target,
            self.popover,
            self.scale,
            &self.scene,
            &self.palette,
        );
    }

    pub(super) fn click(&mut self, hit: Hit) {
        match hit {
            Hit::Settings => self.open_page(PageKind::Settings),
            Hit::Retry => {
                if crate::ui::brain::is_custom_provider(&self.settings.provider)
                    && let Some(idx) = self
                        .pages
                        .iter()
                        .position(|p| p.kind == PageKind::Settings && p.settings.tab == 2)
                {
                    let _ = self.flush_custom_model_fields(idx);
                }
                self.retry_brain();
            }
            Hit::UseOffer => match self.model.offer.as_ref().and_then(|o| o.provider) {
                Some(name) => self.choose_provider(name),
                None => self.open_models(),
            },
            Hit::OtherModels => self.open_models(),
            Hit::Allow => {
                self.accept_disclosure();
                win32::set_focus(self.edit);
            }
            Hit::Mic => {
                if self.model.local_live {
                    // Clicking Mic while local Live continuous listening is active exits immediately.
                    self.set_live(false);
                } else if self.model.listening {
                    self.stop_listening();
                } else {
                    self.start_listening(false);
                }
            }
            Hit::LiveToggle => self.set_live(!self.model.live),
            Hit::InsertAnswer => self.insert_answer(),
            Hit::DownloadUpdate => self.open_update_url(),
            Hit::DismissUpdate => self.model.update_note = None,
            Hit::ConfirmApprove => self.reply_confirm(true),
            Hit::ConfirmCancel => self.reply_confirm(false),
            Hit::Mode(m) => {
                if m == Mode::Drive && !self.settings.drive_consent {
                    self.open_page(PageKind::Settings);
                    if let Some(i) = self.pages.iter().position(|p| p.kind == PageKind::Settings) {
                        self.pages[i].settings.tab = 3;
                        self.layout_page(i);
                    }
                    return;
                }
                if !self.model.busy() {
                    self.model.mode = m;
                    self.settings.mode = m;
                    self.store.save_settings(&self.settings);
                    self.reset_session();
                }
            }
            Hit::CopyAnswer => {
                if let Some(a) = self.model.answer.clone() {
                    self.model.answer_note = Some(
                        if system::copy(self.popover, &a) {
                            "Copied"
                        } else {
                            "Couldn't copy"
                        }
                        .into(),
                    );
                }
            }
            Hit::DismissAnswer => {
                self.model.answer = None;
                self.model.answer_note = None;
            }
            Hit::DismissNotice => {
                self.model.notice = None;
                if self.wants_live && !self.model.live {
                    self.wants_live = false;
                    self.refresh_disclosure();
                }
            }
            Hit::DismissUipiNotice => {
                self.model.uipi_note = None;
            }
            Hit::RestartAsAdmin => {
                self.restart_as_admin();
            }
            Hit::Stop => self.stop_everything(),
            Hit::History => self.open_page(PageKind::History),
            Hit::Quit => win32::post_quit(0),
            Hit::Field => win32::set_focus(self.edit),
            _ => {}
        }
        self.relayout();
    }

    pub(super) fn clear_ask_edit(&mut self) {
        self.edit_voice_synced = false;
        self.setting_edit_text = true;
        win32::set_window_text(self.edit, "");
        win32::invalidate(self.edit, true);
        self.setting_edit_text = false;
    }

    pub(super) fn sync_ask_edit(&mut self) {
        let Some(text) = self.model.take_pending_ask_text() else {
            return;
        };
        let len = win32::window_text_len(self.edit);
        if len > 0 && !self.edit_voice_synced {
            return;
        }
        self.setting_edit_text = true;
        win32::set_window_text(self.edit, &text);
        // SAFETY: resets caret position on our own child edit control.
        unsafe {
            SendMessageW(self.edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        win32::invalidate(self.edit, true);
        self.setting_edit_text = false;
        self.edit_voice_synced = true;
    }

    pub(super) fn submit(&mut self) {
        let text = win32::window_text(self.edit).trim().to_string();
        if text.is_empty() || self.model.busy() {
            return;
        }
        if self.wants_live && !self.model.live {
            self.wants_live = false;
            self.refresh_disclosure();
        }
        if !self.model.consent {
            self.model.notice = Some("Read what is sent and to whom, then press I understand.".into());
            self.relayout();
            return;
        }
        self.clear_ask_edit();
        if self.try_run_local_action(&text) {
            return;
        }
        self.start_task(text);
    }

    pub(super) fn start_task(&mut self, text: String) {
        self.start_task_in(text, None, false);
    }

    /// Return foreground focus to the app the user was editing when Freefall's
    /// own popover currently holds focus during a Drive task. Prevents `SendInput`
    /// typing and Enter from landing in Freefall's hidden Ask field instead of
    /// WPS/Word/Notepad, while preserving Private mode app isolation.
    pub(super) fn restore_drive_foreground(&self, effective_mode: Mode) {
        if effective_mode != Mode::Drive {
            return;
        }
        let target = LAST_FOREGROUND.get();
        if target == 0 {
            return;
        }
        let target_app = app_name(target);
        if !crate::ui::model::should_restore_drive_target(
            effective_mode,
            self.settings.capture_mode,
            &self.settings.private_app,
            target_app.as_deref(),
        ) {
            return;
        }
        let target_hwnd = HWND(target as *mut _);
        // SAFETY: querying foreground state, process id, and window flags before
        // restoring focus to a live enabled non-minimized non-Freefall window.
        unsafe {
            if GetForegroundWindow() != self.popover {
                return;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(target_hwnd, Some(&mut pid));
            if pid == 0 || pid == std::process::id() {
                return;
            }
            if IsWindow(Some(target_hwnd)).as_bool()
                && IsWindowVisible(target_hwnd).as_bool()
                && IsWindowEnabled(target_hwnd).as_bool()
                && !IsIconic(target_hwnd).as_bool()
            {
                struct Guard;
                impl Drop for Guard {
                    fn drop(&mut self) {
                        RESTORING_FOCUS.set(false);
                    }
                }
                RESTORING_FOCUS.set(true);
                let _guard = Guard;
                let _ = SetForegroundWindow(target_hwnd);
            }
        }
    }

    /// Run a task; `forced` overrides the mode (the practice dry run). The
    /// Demo model always runs as a dry run or Guide.
    pub(super) fn start_task_in(&mut self, text: String, forced: Option<Mode>, replay: bool) {
        self.stop_speech();
        if self.model.listening {
            self.abort_active_listening_for_task();
        }
        self.restore_drive_foreground(forced.unwrap_or(self.settings.mode));
        if forced.is_some() {
            // Forced mode (e.g. Dry-run demo or replay) gets a fresh session in that mode.
            self.reset_idle_worker();
        }
        self.ensure_session(forced);
        if !self.send_worker(WorkerCmd::Submit {
            text: text.clone(),
            replay,
        }) {
            self.reset_idle_worker();
            self.ensure_session(forced);
            let _ = self.send_worker(WorkerCmd::Submit { text, replay });
        }
    }

    /// Is the brain there? Start it if the app can and it is not.
    pub(super) fn check_brain(&mut self) {
        if !crate::ui::brain::valid_brain_url(&self.settings.brain) {
            self.model.status = Status::Unreachable;
            self.model.brain_note = Some(crate::ui::brain::BRAIN_URL_RULE.into());
            self.relayout_pages();
            return;
        }
        let (brain, token) = match self.brain_connection(true) {
            Ok(c) => c,
            Err(why) => {
                self.model.status = Status::Unreachable;
                self.model.brain_note = Some(why);
                self.relayout_pages();
                self.relayout();
                return;
            }
        };
        self.model.apply(SessionEvent::Connecting, self.now(), unix_now());
        self.probe_gen = self.probe_gen.wrapping_add(1).max(1);
        let probe_gen = self.probe_gen;
        let tx = self.sender.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let (backends, _) = freefall_client_core::fakes::backends(None);
            let mut cfg = ClientConfig::new(crate::CLIENT_NAME);
            cfg.owner_token = token;
            let e = worker::check(cfg, || WsTransport::connect(&brain, Duration::from_secs(3)), backends);
            let _ = tx.send((EventSource::Probe(probe_gen), e));
            win32::post_raw(hwnd, WM_APP_EVENT);
        });
    }

    pub(super) fn on_events(&mut self) {
        let mut any = false;
        let mut ended = false;
        while let Ok(c) = self.checks.try_recv() {
            any = true;
            self.key_checked(c);
        }
        any |= self.drain_bg_messages();
        let now = self.now();
        let unix = unix_now();
        while let Ok((src, e)) = self.events.try_recv() {
            match src {
                EventSource::Worker(g) if g != self.worker_gen => continue,
                EventSource::Probe(g) => {
                    if g != self.probe_gen {
                        continue;
                    }
                    // Never let an older connectivity probe tear down an active worker session.
                    if self.worker_tx.is_some() && self.worker_alive.load(Ordering::Acquire) {
                        continue;
                    }
                }
                _ => {}
            }
            any = true;
            let was_local_live = self.model.local_live;
            let unreachable = matches!(e, SessionEvent::Unreachable { .. });
            let end = match &e {
                SessionEvent::Ended { error, stopped } => Some((error.clone(), *stopped)),
                _ => None,
            };
            match &e {
                SessionEvent::Connected { .. } => {
                    self.watchdog.note_healthy(now);
                }
                SessionEvent::PointerAction { x, y, click, .. } => {
                    if self.settings.action_feedback {
                        self.draw_board.add_click_ripple(*x, *y, !*click, now);
                    }
                }
                SessionEvent::Said { text } => self.speak_if_enabled(text),
                SessionEvent::TaskUpdated { title, state, origin } => {
                    if state == "active" {
                        self.restore_drive_foreground(self.settings.mode);
                    }
                    if state == "active" && origin.as_deref() == Some("user") && self.demo != onboarding::Demo::Running
                    {
                        self.record_memory_if_needed(title, true);
                    }
                }
                SessionEvent::Draw(action) => {
                    let _ = self.draw_board.add_action(action.clone(), now);
                }
                SessionEvent::InkDraw(ink) => {
                    let bounds = self
                        .draw_overlay
                        .as_ref()
                        .map(|o| o.primary_bounds())
                        .unwrap_or([0.0, 0.0, 1920.0, 1080.0]);
                    self.draw_board.add_ink(ink, bounds, now);
                }
                SessionEvent::LiveActivity {
                    user: true,
                    active: true,
                    ..
                }
                | SessionEvent::LiveActivity { interrupted: true, .. } => {
                    self.voice_player.flush();
                }
                SessionEvent::LiveState { on: false, error, .. } => {
                    self.wants_live = false;
                    let benign_local = self.model.local_live && error.as_deref().is_none_or(|e| e.trim().is_empty());
                    if !benign_local {
                        if !self.model.listening {
                            self.mic = None;
                            self.mic_level_bits.store(0, Ordering::Relaxed);
                        }
                        self.voice_player.flush();
                    }
                }
                SessionEvent::Unreachable { .. } => {
                    if matches!(src, EventSource::Worker(_)) {
                        self.worker_gen = self.worker_gen.wrapping_add(1);
                        self.worker_alive.store(false, Ordering::Release);
                        self.worker_tx = None;
                        self.worker_mode = None;
                    }
                    self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
                    self.mic_auto_stop_gen.store(0, Ordering::Release);
                    self.mic = None;
                    self.mic_streamed_speech.store(false, Ordering::Release);
                    self.talk_held = false;
                    self.mic_level_bits.store(0, Ordering::Relaxed);
                    self.wants_live = false;
                    self.voice_player.flush();
                }
                _ => {}
            }
            ended |= end.is_some();
            self.model.apply(e, now, unix);
            if was_local_live && !self.model.local_live {
                self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
                self.mic_auto_stop_gen.store(0, Ordering::Release);
                self.mic = None;
                self.mic_streamed_speech.store(false, Ordering::Release);
                self.mic_level_bits.store(0, Ordering::Relaxed);
                self.refresh_disclosure();
            }
            if let Some((error, stopped)) = end {
                if stopped {
                    self.worker_gen = self.worker_gen.wrapping_add(1);
                    self.worker_alive.store(false, Ordering::Release);
                    self.worker_tx = None;
                    self.worker_mode = None;
                    self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
                    self.mic_auto_stop_gen.store(0, Ordering::Release);
                    self.mic = None;
                    self.mic_streamed_speech.store(false, Ordering::Release);
                    self.talk_held = false;
                    self.mic_level_bits.store(0, Ordering::Relaxed);
                    self.wants_live = false;
                    self.model.live = false;
                    self.model.live_detail = None;
                    self.model.clear_voice_activity();
                    self.stop_speech();
                    self.voice_player.flush();
                    self.refresh_disclosure();
                }
                self.demo_ended(error);
            }
            if unreachable && self.brain_failed && self.brain_why.is_some() {
                self.model.brain_note = self.brain_why.clone();
            }
            if unreachable && self.model.current.is_none() && self.settings.start_brain {
                if self.start_brain() {
                    self.model.status = Status::Connecting;
                    self.model.brain_note = Some("Starting the Freefall brain on this PC\u{2026}".into());
                    self.recheck_later();
                } else if self
                    .brain_started
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(40))
                {
                    // Started by us and still loading: keep the note, look again.
                    self.model.status = Status::Connecting;
                    self.model.brain_note = Some("Starting the Freefall brain on this PC\u{2026}".into());
                    self.recheck_later();
                }
            }
        }
        if !any {
            self.sync_frame_timer();
            return;
        }
        if ended {
            self.store.save_history(&self.model.history);
        }
        self.sync_ask_edit();
        self.check_mic_auto_stop();
        self.relayout_pages();
        self.refresh_tray();
        self.relayout();
        self.sync_frame_timer();
    }

    pub(super) fn recheck_later(&mut self) {
        self.probe_gen = self.probe_gen.wrapping_add(1).max(1);
        let probe_gen = self.probe_gen;
        let hwnd = self.popover.0 as isize;
        let tx = self.sender.clone();
        // Only while the brain the app started loads: always ours, with its token.
        let brain =
            crate::ui::brain::own_brain_url(&self.settings.brain).unwrap_or_else(|| self.settings.brain.clone());
        let token = self.brain_token.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            let (backends, _) = freefall_client_core::fakes::backends(None);
            let mut cfg = ClientConfig::new(crate::CLIENT_NAME);
            cfg.owner_token = token;
            let e = worker::check(cfg, || WsTransport::connect(&brain, Duration::from_secs(3)), backends);
            let _ = tx.send((EventSource::Probe(probe_gen), e));
            win32::post_raw(hwnd, WM_APP_EVENT);
        });
    }
}
