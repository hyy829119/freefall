//! Adaptive GUI frame timer, companion spring physics, and floating top-center bar.

use std::sync::atomic::Ordering;

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::WindowsAndMessaging::WDA_EXCLUDEFROMCAPTURE;

use super::{App, PageKind, TIMER_FRAME, opt_str_hash};
use crate::ui::companion;
use crate::ui::draw::Hit;
use crate::ui::model::Status;
use crate::ui::onboarding;
use crate::ui::store::{CaptureDisplay, CaptureMode};
use crate::ui::theme::BuddyState;
use crate::ui::top_bar::{self, TopBarFacts};
use crate::ui::worker::WorkerCmd;
use crate::win::gui::draw_overlay::OverlayAction;
use crate::win::gui::surface::Surface;
use crate::win::gui::{system, win32};

impl App {
    // ---- frame tick: the companion, the popover's live parts ----

    pub(super) fn sync_frame_timer(&mut self) {
        let now = self.now();
        let top_bar_active = self.top_bar.visible
            && (now < self.top_bar.display_flash_until
                || self.top_bar.hover.is_some()
                || self.top_bar.pressed.is_some()
                || self.top_bar.dirty);
        let onboarding_animating = self.pages.iter().any(|p| {
            p.kind == PageKind::Onboarding
                && (p.setup.guide_start.is_some() || p.setup.flow.step == onboarding::Step::Welcome)
        });
        let animating_overlay = self.model.bubble.is_some()
            || self.model.flight_target.is_some()
            || self.model.click_ripple_at.is_some()
            || !self.draw_board.is_empty()
            || self.draw_overlay.is_some()
            || top_bar_active
            || onboarding_animating
            || self.model.buddy != BuddyState::Idle;
        let voice_active = self.model.live
            || self.model.local_live
            || self.model.listening
            || self.model.transcribing
            || self.mic_test.is_busy();
        let companion_following = self.settings.show_companion && self.settings.follow_pointer;
        let want_ms = crate::ui::model::frame_timer_interval_ms(crate::ui::model::TimerDemand {
            popover_visible: self.visible(),
            busy: self.model.busy() || self.model.status == Status::Connecting,
            confirm_open: self.model.confirm.is_some(),
            voice_active,
            speaking: self.speaker.is_speaking(),
            animating_overlay,
            companion_following,
            companion_settled: self.companion_settled,
        });
        if want_ms != self.frame_timer_ms {
            self.frame_timer_ms = want_ms;
            win32::set_timer(self.popover, TIMER_FRAME, want_ms);
        }
    }

    pub(super) fn tick(&mut self) {
        // Drain any background/session events whose WM_APP_EVENT wakeup was dropped
        // while a modal TrackPopupMenu held APP's RefCell borrow.
        self.on_events();
        let now = self.now();
        let dt = if self.last_tick > 0.0 {
            (now - self.last_tick).clamp(0.001, 0.1)
        } else {
            1.0 / 60.0
        };
        self.last_tick = now;
        let before = self.model.buddy;
        let before_transcribing = self.model.transcribing;
        let before_live = self.model.live;
        let before_listening = self.model.listening;
        let before_live_detail_sig = opt_str_hash(self.model.live_detail.as_deref());
        self.model.tick(now);
        if let Some(expired_id) = self.model.tick_confirm(dt) {
            let _ = self.send_worker(WorkerCmd::ConfirmReply {
                id: expired_id,
                approved: false,
            });
            self.model.set_buddy(BuddyState::Paused, "Timed out", now);
            self.relayout();
        }
        self.tick_voice();
        let speaking = self.speaker.is_speaking();
        let want_keys = self.model.live
            || self.model.local_live
            || self.model.listening
            || self.model.busy()
            || self.model.transcribing
            || self.mic_test.is_busy()
            || self.model.confirm.is_some()
            || !self.draw_board.is_empty()
            || speaking;
        if want_keys {
            // Global Esc cancels ConfirmPill / clears drawings. Enter approves ConfirmPill only
            // when pressed at least CONFIRM_ARM_S after it appeared, with Freefall's popover in
            // front and its ask field empty (model::enter_approves): never a key typed ahead,
            // never Enter meant for the ask field or for another application.
            let (esc_down, enter_down) = (win32::key_down(VK_ESCAPE.0 as i32), win32::key_down(VK_RETURN.0 as i32));
            let esc_edge = esc_down && !self.esc_was_down;
            let enter_edge = enter_down && !self.enter_was_down;
            self.esc_was_down = esc_down;
            self.enter_was_down = enter_down;
            let double_esc = if esc_edge {
                let hit = self.last_esc_at.is_some_and(|prev| now - prev <= 0.65);
                self.last_esc_at = if hit { None } else { Some(now) };
                hit
            } else {
                false
            };
            if (double_esc
                && (self.model.live
                    || self.model.listening
                    || self.model.busy()
                    || self.model.transcribing
                    || self.mic_test.is_busy()))
                || (self.stop.load(Ordering::SeqCst)
                    && (self.model.live || self.model.listening || self.mic_test.is_busy()))
            {
                self.stop_everything();
            } else if let Some(conf) = self.model.confirm.as_ref() {
                let front = win32::foreground_window() == self.popover;
                let empty = win32::window_text_len(self.edit) == 0 || self.edit_voice_synced;
                if esc_edge {
                    self.reply_confirm(false);
                } else if enter_edge
                    && crate::ui::model::enter_approves(conf, self.now(), front && self.visible(), empty)
                {
                    self.reply_confirm(true);
                }
            } else if esc_edge {
                self.stop_speech();
                if !self.draw_board.is_empty() {
                    self.clear_drawings_by_user();
                }
            }
        } else {
            self.esc_was_down = false;
            self.enter_was_down = false;
            self.last_esc_at = None;
        }

        self.frames = self.frames.wrapping_add(1);
        if now - self.last_brain_poll >= 0.5 {
            self.last_brain_poll = now;
            self.poll_brain();
            if self.settings.update_daily
                && self
                    .last_update_check
                    .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(24 * 3600))
            {
                self.check_updates(false);
            }
            if self.model.status == Status::Connected {
                self.watchdog.note_healthy(now);
            } else if self.settings.auto_reconnect_brain
                && self.settings.start_brain
                && self.brain.is_none()
                && self.watchdog.should_retry(now)
            {
                self.brain_failed = false;
                self.brain_why = None;
                self.check_brain();
            }
        }
        self.tick_guide();
        if before != self.model.buddy {
            self.refresh_tray();
        }
        if self.visible()
            && (self.model.busy()
                || self.model.confirm.is_some()
                || before != self.model.buddy
                || before_transcribing != self.model.transcribing
                || before_live != self.model.live
                || before_listening != self.model.listening
                || before_live_detail_sig != opt_str_hash(self.model.live_detail.as_deref()))
        {
            self.relayout();
        }
        self.tick_companion(now, dt);
        self.tick_top_bar(now);
        if let Some(ov) = self.draw_overlay.as_mut() {
            let cur = win32::cursor_pos();
            if now - self.last_overlay_sync >= 2.0 {
                self.last_overlay_sync = now;
                ov.sync_monitors();
            }
            let actions = ov.step(
                &mut self.draw_board,
                now,
                (cur.x as f32, cur.y as f32),
                &self.renderer,
                &self.palette,
            );
            for act in actions {
                match act {
                    OverlayAction::Dismissed(ev) => self.send_draw_event(ev),
                    OverlayAction::Copy(txt) => {
                        let _ = system::copy(self.popover, &txt);
                    }
                }
            }
        }
        self.sync_frame_timer();
    }

    pub(super) fn tick_companion(&mut self, now: f64, dt: f64) {
        let c = &mut self.companion;
        if !self.settings.show_companion && self.model.confirm.is_none() {
            self.companion_settled = true;
            return;
        }
        let p = win32::cursor_pos();
        let cursor_moved = (p.x, p.y) != self.last_cursor_pos;
        self.last_cursor_pos = (p.x, p.y);
        let pointer_scale = system::scale_at(p) as f64;
        let state = self.model.buddy;
        let target = if let Some(ft) = &self.model.flight_target {
            (ft.x, ft.y)
        } else {
            (
                p.x as f64 + crate::ui::theme::buddy::REST_OFFSET.0 as f64 * pointer_scale,
                p.y as f64 + crate::ui::theme::buddy::REST_OFFSET.1 as f64 * pointer_scale,
            )
        };
        if !c.tip_ready {
            c.tip = target;
            c.tip_ready = true;
        }
        let prev_scale = c.surface.as_ref().map_or(pointer_scale, |x| x.scale as f64);
        let local = (
            ((p.x - c.origin.0) as f64 / prev_scale) as f32,
            ((p.y - c.origin.1) as f64 / prev_scale) as f32,
        );
        let hit = c.scene.hit(local.0, local.1);
        let interactive = matches!(
            hit,
            Some(Hit::Stop | Hit::ConfirmApprove | Hit::ConfirmCancel | Hit::ConfirmBody)
        );
        if let Some(conf) = self.model.confirm.as_mut() {
            conf.hovering = matches!(hit, Some(Hit::ConfirmApprove | Hit::ConfirmCancel | Hit::ConfirmBody));
        }
        let follow = self.settings.follow_pointer || state != BuddyState::Idle || self.model.flight_target.is_some();
        let speed_mul = self.settings.cursor_speed.factor();
        if (companion::follows(state) || self.model.flight_target.is_some())
            && follow
            && !interactive
            && self.model.confirm.is_none()
        {
            let k = 120.0 * speed_mul * speed_mul;
            let damp = 2.0 * f64::sqrt(k) * 0.72;
            let ax = k * (target.0 - c.tip.0) - damp * c.velocity.0;
            let ay = k * (target.1 - c.tip.1) - damp * c.velocity.1;
            c.velocity = (c.velocity.0 + ax * dt, c.velocity.1 + ay * dt);
            c.tip = (c.tip.0 + c.velocity.0 * dt, c.tip.1 + c.velocity.1 * dt);
            // Snap cleanly once settled so the spring never micro-oscillates indefinitely.
            if (target.0 - c.tip.0).hypot(target.1 - c.tip.1) < 0.25 && c.velocity.0.hypot(c.velocity.1) < 4.0 {
                c.tip = target;
                c.velocity = (0.0, 0.0);
            }
        } else {
            c.velocity = (0.0, 0.0);
        }
        self.companion_settled =
            !cursor_moved && c.velocity == (0.0, 0.0) && (target.0 - c.tip.0).hypot(target.1 - c.tip.1) < 0.5;
        let scale = system::scale_at(POINT {
            x: c.tip.0.round() as i32,
            y: c.tip.1.round() as i32,
        }) as f64;
        let s = scale as f32;
        if c.surface.as_ref().is_none_or(|x| x.scale != s) {
            c.surface = Surface::new(&self.renderer, companion::WIDTH, companion::HEIGHT, s).ok();
        }
        let click_ripple_age = self
            .model
            .click_ripple_at
            .map(|at| now - at)
            .filter(|&age| (0.0..companion::CLICK_RIPPLE_S).contains(&age));
        c.hover = hit;
        c.scene = companion::layout_full(
            state,
            &self.model.buddy_text,
            self.model.confirm.as_ref(),
            self.model.bubble.as_ref(),
            self.model.mic_level,
            click_ripple_age,
            now - self.model.buddy_since,
            now,
            &self.palette,
            &self.renderer,
            hit,
        );
        let raw_ox = c.tip.0 - companion::TIP.0 as f64 * scale;
        let raw_oy = c.tip.1 - companion::TIP.1 as f64 * scale;
        let mut ox = raw_ox.round() as i32;
        let mut oy = raw_oy.round() as i32;
        if self.model.confirm.is_some() || self.model.bubble.is_some() {
            let (work, _) = system::monitor_at(POINT {
                x: c.tip.0.round() as i32,
                y: c.tip.1.round() as i32,
            });
            let sw = (companion::WIDTH * s).ceil() as i32;
            let sh = (companion::HEIGHT * s).ceil() as i32;
            ox = ox.clamp(work.left, (work.right - sw).max(work.left));
            oy = oy.clamp(work.top, (work.bottom - sh).max(work.top));
        } else if c.velocity.0.hypot(c.velocity.1) > 1.0 {
            let sub_x = ((raw_ox - ox as f64) / scale) as f32;
            let sub_y = ((raw_oy - oy as f64) / scale) as f32;
            companion::offset_drop(&mut c.scene, sub_x, sub_y);
        }
        c.origin = (ox, oy);
        if let Some(surface) = &c.surface
            && surface.paint(&self.renderer, &c.scene, &self.palette).is_ok()
        {
            let _ = surface.present(c.hwnd, c.origin.0, c.origin.1);
            if interactive == c.click_through {
                c.click_through = !interactive;
                win32::set_click_through(c.hwnd, c.click_through);
            }
            if !win32::is_visible(c.hwnd) {
                win32::show_no_activate(c.hwnd);
            }
        }
    }

    /// Resolve the monitor work area and DPI scale where the top-center bar anchors.
    pub(super) fn resolve_top_bar_monitor(&self) -> (RECT, f32, usize) {
        let rects = crate::win::capture::display_rects();
        let count = rects.len().max(1);
        let idx = match (self.settings.capture_mode, self.settings.capture_display) {
            (CaptureMode::Screen, CaptureDisplay::Display(n)) => (n.saturating_sub(1) as usize).min(count - 1),
            _ => 0,
        };
        let pt = rects
            .get(idx)
            .or_else(|| rects.first())
            .map(|r| POINT {
                x: (r[0] + r[2]) / 2,
                y: (r[1] + r[3]) / 2,
            })
            .unwrap_or(POINT { x: 0, y: 0 });
        let (work, _) = system::monitor_at(pt);
        let scale = system::scale_at(pt);
        (work, scale, count)
    }

    pub(super) fn tick_top_bar(&mut self, now: f64) {
        let onboarding_active = !self.settings.onboarded || self.pages.iter().any(|p| p.kind == PageKind::Onboarding);
        if !self.settings.show_top_bar || onboarding_active {
            if self.top_bar.visible {
                self.top_bar.visible = false;
                self.top_bar.hover = None;
                self.top_bar.pressed = None;
                win32::hide_window(self.top_bar.hwnd);
            }
            return;
        }
        if self.top_bar.dirty || !self.top_bar.visible || now - self.last_top_bar_sync >= 2.0 {
            self.last_top_bar_sync = now;
            let (work, scale, count) = self.resolve_top_bar_monitor();
            self.top_bar.work = work;
            self.top_bar.scale = scale;
            self.top_bar.monitor_count = count;
        }
        // Clear hover (and stale press) cleanly as soon as the pointer moves outside the bar.
        if self.top_bar.hover.is_some() || self.top_bar.pressed.is_some() {
            let cur = win32::cursor_pos();
            let s = self.top_bar.scale.max(1.0);
            let lx = (cur.x - self.top_bar.origin.0) as f32 / s;
            let ly = (cur.y - self.top_bar.origin.1) as f32 / s;
            let cur_hit = self.top_bar.scene.hit(lx, ly);
            if cur_hit != self.top_bar.hover {
                self.top_bar.hover = cur_hit;
                if cur_hit.is_none() {
                    self.top_bar.pressed = None;
                }
                self.top_bar.dirty = true;
            }
        }

        let display_flash = now < self.top_bar.display_flash_until;
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (self.model.buddy as u8).hash(&mut h);
        (self.model.status as u8).hash(&mut h);
        (self.model.mode as u8).hash(&mut h);
        self.model.listening.hash(&mut h);
        self.model.transcribing.hash(&mut h);
        self.model.live.hash(&mut h);
        self.model.local_live.hash(&mut h);
        self.model.busy().hash(&mut h);
        self.model.confirm.is_some().hash(&mut h);
        (self.settings.capture_mode as u8).hash(&mut h);
        self.settings.capture_display.hash(&mut h);
        self.settings.private_app.hash(&mut h);
        self.settings.top_bar_collapsed.hash(&mut h);
        (self.settings.language as u8).hash(&mut h);
        (self.palette.appearance as u8).hash(&mut h);
        top_bar::hover_tag(self.top_bar.hover).hash(&mut h);
        display_flash.hash(&mut h);
        self.top_bar.scale.to_bits().hash(&mut h);
        self.top_bar.work.left.hash(&mut h);
        self.top_bar.work.top.hash(&mut h);
        self.top_bar.work.right.hash(&mut h);
        self.top_bar.monitor_count.hash(&mut h);
        let sig = h.finish();

        let animate =
            !self.settings.top_bar_collapsed && matches!(self.model.buddy, BuddyState::Thinking | BuddyState::Working);
        if !self.top_bar.dirty && self.top_bar.visible && sig == self.top_bar.last_sig && !animate {
            return;
        }
        self.top_bar.dirty = false;
        self.top_bar.last_sig = sig;

        let facts = TopBarFacts {
            capture_mode: self.settings.capture_mode,
            capture_display: self.settings.capture_display,
            private_app: &self.settings.private_app,
            monitor_count: self.top_bar.monitor_count,
            collapsed: self.settings.top_bar_collapsed,
            hover: self.top_bar.hover,
            display_flash,
        };
        let scene = top_bar::layout(&self.model, &facts, &self.palette, &self.renderer, now);
        let s = self.top_bar.scale.max(1.0);
        let need_w = (scene.width * s).ceil().max(1.0) as i32;
        let need_h = (scene.height * s).ceil().max(1.0) as i32;
        if self
            .top_bar
            .surface
            .as_ref()
            .is_none_or(|sf| sf.scale != s || sf.width != need_w || sf.height != need_h)
        {
            self.top_bar.surface = Surface::new(&self.renderer, scene.width, scene.height, s).ok();
        }
        let (ox, oy) = top_bar::origin_for_work_area(
            self.top_bar.work.left,
            self.top_bar.work.right,
            self.top_bar.work.top,
            scene.width,
            s,
            self.settings.top_bar_collapsed,
        );
        self.top_bar.origin = (ox, oy);
        self.top_bar.scene = scene;
        if let Some(surface) = &self.top_bar.surface
            && surface
                .paint(&self.renderer, &self.top_bar.scene, &self.palette)
                .is_ok()
        {
            let _ = surface.present(self.top_bar.hwnd, ox, oy);
            win32::set_display_affinity(self.top_bar.hwnd, WDA_EXCLUDEFROMCAPTURE);
            if !self.top_bar.visible || !win32::is_visible(self.top_bar.hwnd) {
                win32::show_no_activate(self.top_bar.hwnd);
                self.top_bar.visible = true;
            }
        }
    }

    pub(super) fn top_bar_click(&mut self, hit: Hit) {
        match hit {
            Hit::TopBarOpen => self.show_popover_below_top_bar(),
            Hit::TopBarMic => {
                if self.model.local_live {
                    // Clicking the top-bar Mic while Local Live is active exits continuous mode immediately.
                    self.set_live(false);
                } else if self.model.listening {
                    self.stop_listening();
                } else if !self.model.consent {
                    self.model.notice = Some("Read what is sent and to whom, then press I understand.".into());
                    self.show_popover_below_top_bar();
                } else {
                    self.start_listening(false);
                }
            }
            Hit::LiveToggle => {
                if !self.model.live && !self.model.consent {
                    self.model.notice = Some("Read what is sent and to whom, then press I understand.".into());
                    self.show_popover_below_top_bar();
                } else {
                    self.set_live(!self.model.live);
                }
            }
            Hit::Stop => self.stop_everything(),
            Hit::TopBarSwitchDisplay => self.top_bar_display_menu(),
            Hit::TopBarCycleMode => self.top_bar_mode_menu(),
            Hit::Settings => self.open_page(PageKind::Settings),
            Hit::TopBarToggleCollapse => {
                self.settings.top_bar_collapsed = !self.settings.top_bar_collapsed;
                self.store.save_settings(&self.settings);
                self.top_bar.hover = None;
                self.top_bar.pressed = None;
                self.top_bar.dirty = true;
            }
            _ => {}
        }
        self.top_bar.dirty = true;
    }
}
