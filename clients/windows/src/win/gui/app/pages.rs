//! Secondary GUI windows: History, Settings, and Onboarding pages.

use freefall_client_core::protocol::Mode;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{NIM_MODIFY, Shell_NotifyIconW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

use super::brain_proc::SetupState;
use super::wndproc::{dip, paint_window};
use super::{App, PAGE_CLASS, Page, PageKind, unix_now};
use crate::ui::draw::{Hit, Scene};
use crate::ui::i18n::{self, tr};
use crate::ui::onboarding;
use crate::ui::store::CaptureMode;
use crate::ui::theme::ThemeMode;
use crate::ui::{history, settings};
use crate::win::gui::render::wide;
use crate::win::gui::{system, win32};

impl App {
    // ---- History and Settings windows ----

    pub(super) fn open_page(&mut self, kind: PageKind) {
        self.hide_popover();
        if let Some(pg) = self.pages.iter().find(|p| p.kind == kind) {
            win32::show_normal(pg.hwnd);
            win32::set_foreground(pg.hwnd);
            return;
        }
        let (w, h, title) = match kind {
            PageKind::History => (history::WIDTH, history::HEIGHT, kind.title()),
            PageKind::Settings => (settings::WIDTH, settings::HEIGHT, kind.title()),
            PageKind::Onboarding => (onboarding::WIDTH, onboarding::HEIGHT, kind.title()),
        };
        let title = wide(&tr(title));
        let title = PCWSTR(title.as_ptr());
        // SAFETY: creating and placing our own window.
        unsafe {
            let mut cursor = POINT::default();
            let _ = GetCursorPos(&mut cursor);
            let scale = system::scale_at(cursor);
            let (work, _) = system::monitor_at(cursor);
            let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
            let mut r = RECT {
                left: 0,
                top: 0,
                right: (w * scale).ceil() as i32,
                bottom: (h * scale).ceil() as i32,
            };
            // A short screen gets a shorter first-run window; its middle scrolls.
            let room = (work.bottom - work.top) - (48.0 * scale) as i32;
            if kind == PageKind::Onboarding && r.bottom > room {
                r.bottom = room.max((420.0 * scale) as i32);
            }
            let _ = windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi(
                &mut r,
                style,
                false,
                WINDOW_EX_STYLE(0),
                (96.0 * scale) as u32,
            );
            let (ww, wh) = (r.right - r.left, r.bottom - r.top);
            let x = work.left + ((work.right - work.left) - ww) / 2;
            let y = work.top + ((work.bottom - work.top) - wh) / 2;
            let instance: Option<HINSTANCE> = GetModuleHandleW(None).ok().map(Into::into);
            let Ok(hwnd) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PAGE_CLASS,
                title,
                style,
                x,
                y,
                ww,
                wh,
                None,
                None,
                instance,
                None,
            ) else {
                return;
            };
            let aff = if self.settings.let_model_see_freefall && self.settings.capture_mode != CaptureMode::App {
                WDA_NONE
            } else {
                WDA_EXCLUDEFROMCAPTURE
            };
            let _ = SetWindowDisplayAffinity(hwnd, aff);
            if let Some(icon) = self.app_icon_small.or(self.tray_icon) {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_SMALL as usize)),
                    Some(LPARAM(icon.0 as isize)),
                );
            }
            if let Some(icon) = self.app_icon_big.or(self.tray_icon) {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_BIG as usize)),
                    Some(LPARAM(icon.0 as isize)),
                );
            }
            self.pages.push(Page {
                kind,
                hwnd,
                target: None,
                scene: Scene::default(),
                scale,
                history: history::View::default(),
                settings: settings::View::default(),
                setup: SetupState::default(),
                fields: Vec::new(),
                max_scroll: 0.0,
            });
            self.style_page(self.pages.len() - 1);
            self.on_page_opened(kind);
            self.layout_page(self.pages.len() - 1);
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(hwnd);
            self.sync_frame_timer();
        }
    }

    /// Title bar in the page's own colours, so window and content read as one.
    pub(super) fn style_page(&self, i: usize) {
        let mut p = self.palette;
        let mut caption_color = p.surface;
        if self.pages[i].kind == PageKind::Onboarding {
            let o = onboarding::Ob::new(p.appearance);
            p.surface = o.surface;
            p.ink = o.ink;
            caption_color = o.sky[0];
        }
        let hwnd = self.pages[i].hwnd;
        win32::set_dwm_dark_mode(hwnd, p.appearance == crate::ui::theme::Appearance::Dark);
        win32::set_dwm_chrome_colors(
            hwnd,
            p.hairline_strong.over(p.surface).colorref(),
            Some(caption_color.colorref()),
            Some(p.ink.colorref()),
        );
    }

    pub(super) fn layout_page(&mut self, i: usize) {
        let data_dir = system::data_dir().display().to_string();
        let version = format!("Version {}", env!("CARGO_PKG_VERSION"));
        let note = self.brain_facts_note();
        let saved = self.saved_keys.clone();
        let key_saved = move |a: &str| saved.contains(&a);
        let facts = settings::Facts {
            open_at_sign_in: system::opens_at_sign_in(),
            data_dir: &data_dir,
            version: &version,
            brain_note: note.as_deref(),
            chatgpt: &self.chatgpt_sign_in,
            speech: &self.speech_install,
            grounding: &self.grounding_install,
            memory: &self.memory.contents,
            app_notes: &self.app_notes,
            app_notes_error: self.app_notes_error.as_deref(),
            update_status: self.update_status.as_deref(),
            shortcut_note: self.hotkey_note.as_deref(),
            mic_test: &self.mic_test,
            vocab_entries: &self.vocab_entries,
            vocab_error: self.vocab_error.as_deref(),
            doctor_summary: self.doctor_summary.as_deref(),
            diagnostics_note: self.diagnostics_note.as_deref(),
            local_actions_count: self.local_actions.actions.len(),
            key_saved: &key_saved,
        };
        let pg = &self.pages[i];
        let max_scroll;
        let scene = match pg.kind {
            PageKind::Onboarding => {
                let (s, m) = self.onboarding_scene(pg);
                max_scroll = m;
                s
            }
            PageKind::History => {
                let s = history::layout(
                    &self.model.history,
                    &pg.history,
                    &self.palette,
                    &self.renderer,
                    unix_now(),
                    system::utc_offset(),
                );
                max_scroll = (s.content_height - history::HEIGHT).max(0.0);
                s
            }
            PageKind::Settings => {
                let s = settings::layout(
                    &self.settings,
                    &self.model,
                    &facts,
                    &pg.settings,
                    &self.palette,
                    &self.renderer,
                );
                max_scroll = (s.content_height - settings::HEIGHT).max(0.0);
                s
            }
        };
        let pg = &mut self.pages[i];
        pg.scene = scene;
        pg.max_scroll = max_scroll;
        if pg.setup.scroll > max_scroll {
            pg.setup.scroll = max_scroll;
        }
        if pg.settings.scroll > max_scroll {
            pg.settings.scroll = max_scroll;
        }
        win32::invalidate(pg.hwnd, false);
        self.sync_fields(i);
    }

    pub(super) fn relayout_pages(&mut self) {
        for i in 0..self.pages.len() {
            self.layout_page(i);
        }
    }

    pub(super) fn page_click(&mut self, i: usize, hit: Hit) {
        if self.pages[i].kind == PageKind::Onboarding && !matches!(hit, Hit::Toggle(_)) {
            self.onboarding_click(i, hit);
            self.relayout_pages();
            self.relayout();
            return;
        }
        match hit {
            Hit::Select(n) => {
                self.pages[i].history.selected = n;
                self.pages[i].history.detail_scroll = 0.0;
                self.pages[i].history.copied = false;
            }
            Hit::Replay => {
                let visible = history::filtered_indices(&self.model.history, &self.pages[i].history.query);
                let sel = self.pages[i].history.selected;
                let idx = if visible.contains(&sel) {
                    Some(sel)
                } else {
                    visible.first().copied()
                };
                if let Some(r) = idx.and_then(|k| self.model.history.get(k)).cloned()
                    && !self.model.busy()
                    && self.model.consent
                {
                    self.start_task_in(r.prompt().to_string(), Some(Mode::DryRun), true);
                    self.show_popover();
                }
            }
            Hit::CopyLog => {
                let visible = history::filtered_indices(&self.model.history, &self.pages[i].history.query);
                let sel = self.pages[i].history.selected;
                let idx = if visible.contains(&sel) {
                    Some(sel)
                } else {
                    visible.first().copied()
                };
                if let Some(r) = idx.and_then(|k| self.model.history.get(k)) {
                    self.pages[i].history.copied = system::copy(self.pages[i].hwnd, &history::log(r));
                }
            }
            Hit::Toggle(setting) => self.toggle(setting),
            Hit::RunOnboarding => {
                let hwnd = self.pages[i].hwnd;
                self.close_page(i);
                // SAFETY: our own window.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                self.open_onboarding(true);
                return;
            }
            Hit::PickLanguage => {
                let names: Vec<&str> = i18n::Lang::ALL.iter().map(|l| l.name()).collect();
                let current = i18n::Lang::ALL.iter().position(|l| *l == self.settings.language);
                if let Some(n) = self.popup(i, hit, &names, current)
                    && let Some(&lang) = i18n::Lang::ALL.get(n)
                {
                    self.set_language(lang);
                }
            }
            Hit::ThemeMode(mode) => {
                self.set_theme(mode);
                return;
            }
            Hit::PickProvider
            | Hit::PickKeyAccount
            | Hit::SaveKey
            | Hit::ReplaceKey
            | Hit::CancelKeyReplace
            | Hit::RemoveKey
            | Hit::Input(_) => self.models_click(i, hit),
            Hit::OpenData => system::open_folder(&system::data_dir()),
            Hit::ClearHistory => {
                self.model.history.clear();
                self.store.save_history(&self.model.history);
                for pg in self.pages.iter_mut() {
                    pg.history = history::View::default();
                }
            }
            Hit::Retry => {
                if self.pages[i].kind == PageKind::Settings && self.pages[i].settings.tab == 2 {
                    let _ = self.flush_model_tab_fields(i);
                }
                self.retry_brain();
            }
            other => {
                let _ = self.settings_click(i, other);
            }
        }
        self.relayout_pages();
        self.top_bar.dirty = true;
        self.relayout();
    }

    /// Settings, on its Models tab.
    pub(super) fn open_models(&mut self) {
        self.open_page(PageKind::Settings);
        if let Some(i) = self.pages.iter().position(|p| p.kind == PageKind::Settings) {
            if self.pages[i].settings.tab == 1 {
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
            self.pages[i].settings.tab = 2;
            self.pages[i].settings.scroll = 0.0;
            if let Some(acc) = crate::ui::brain::provider(&self.settings.provider).key_account
                && let Some(idx) = crate::ui::brain::key_accounts().iter().position(|a| *a == acc)
            {
                self.pages[i].settings.key_account = idx;
                self.pages[i].settings.draft.clear();
            }
            self.refresh_grounding_models();
            self.layout_page(i);
        }
    }

    /// Switch the interface theme mode and repaint every window immediately.
    pub(super) fn set_theme(&mut self, mode: ThemeMode) {
        if self.settings.theme == mode {
            return;
        }
        self.settings.theme = mode;
        self.store.save_settings(&self.settings);
        self.apply_theme();
        self.relayout();
    }

    /// Show every window in `lang` from now on.
    pub(super) fn set_language(&mut self, lang: i18n::Lang) {
        if self.settings.language == lang {
            return;
        }
        self.settings.language = lang;
        self.store.save_settings(&self.settings);
        i18n::set(lang);
        for pg in &self.pages {
            win32::set_window_text(pg.hwnd, &tr(pg.kind.title()));
            for f in &pg.fields {
                win32::invalidate(f.hwnd, true);
            }
        }
        self.relayout_pages();
        self.top_bar.dirty = true;
        self.relayout();
        // Sync brain when UI language changes effective Qwen3-ASR default language (fingerprint-gated).
        self.brain_settings_changed();
        // SAFETY: updates our own tray icon tooltip.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &self.tray_data());
        }
        win32::invalidate(self.edit, true);
    }

    /// Forget a page whose window is going away.
    pub(super) fn close_page(&mut self, i: usize) {
        if self.pages[i].kind == PageKind::Settings && self.pages[i].settings.tab == 1 {
            self.stop_mic_test_if_recording();
        }
        let mut voice_changed = self.pages[i].kind == PageKind::Settings
            && self.pages[i].settings.tab == 1
            && !self.settings.voice_stays_local()
            && self.flush_voice_stt_fields(i);
        if self.pages[i].kind == PageKind::Settings
            && self.pages[i].settings.tab == 1
            && !self.settings.voice_stays_local()
            && self.settings.is_custom_live()
        {
            voice_changed |= self.flush_live_fields(i);
        }
        let (model_changed, brain_changed) =
            if self.pages[i].kind == PageKind::Settings && self.pages[i].settings.tab == 2 {
                self.flush_model_tab_fields(i)
            } else if self.pages[i].kind == PageKind::Onboarding {
                (self.flush_onboarding_model_fields(i), false)
            } else {
                (false, false)
            };
        self.pages[i].settings.voice_key_draft.clear();
        self.pages[i].settings.live_key_draft.clear();
        self.pages[i].settings.draft.clear();
        self.pages[i].setup.draft.clear();
        self.destroy_fields(i);
        self.pages.remove(i);
        self.finish_model_tab_flush(voice_changed || model_changed, brain_changed);
    }

    pub(super) fn page_message(&mut self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let i = self.pages.iter().position(|p| p.hwnd == hwnd)?;
        if let Some(r) = self.field_message(i, msg, wparam, lparam) {
            return Some(r);
        }
        match msg {
            WM_KEYDOWN if self.pages[i].kind == PageKind::Onboarding => {
                self.onboarding_key(i, wparam.0 as u16);
                Some(LRESULT(0))
            }
            WM_KEYDOWN | WM_SYSKEYDOWN if self.pages[i].kind == PageKind::Settings => {
                if self.record_shortcut_key(i, wparam.0 as u16) {
                    Some(LRESULT(0))
                } else {
                    None
                }
            }
            WM_PAINT => {
                let palette = self.palette;
                let pg = &mut self.pages[i];
                paint_window(&self.renderer, &mut pg.target, pg.hwnd, pg.scale, &pg.scene, &palette);
                Some(LRESULT(0))
            }
            WM_ERASEBKGND | WM_SETCURSOR => Some(LRESULT(1)),
            WM_MOUSEMOVE => {
                let pg = &mut self.pages[i];
                let (x, y) = dip(lparam, pg.scale);
                let hover = pg.scene.hit(x, y);
                let changed = match pg.kind {
                    PageKind::History => std::mem::replace(&mut pg.history.hover, hover) != hover,
                    PageKind::Settings => std::mem::replace(&mut pg.settings.hover, hover) != hover,
                    PageKind::Onboarding => std::mem::replace(&mut pg.setup.hover, hover) != hover,
                };
                let hover = hover.filter(|h| !matches!(h, Hit::Input(_)));
                win32::set_cursor_id(if hover.is_some() { IDC_HAND } else { IDC_ARROW });
                if changed {
                    self.layout_page(i);
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let pg = &self.pages[i];
                let (x, y) = dip(lparam, pg.scale);
                if let Some(h) = pg.scene.hit(x, y) {
                    self.page_click(i, h);
                }
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as f32 / 120.0 * 40.0;
                let mut pt = POINT {
                    x: (lparam.0 & 0xFFFF) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                // SAFETY: plain conversion.
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
                }
                let pg = &mut self.pages[i];
                if pg.kind == PageKind::Onboarding {
                    pg.setup.scroll = (pg.setup.scroll - delta).clamp(0.0, pg.max_scroll);
                    self.layout_page(i);
                } else if pg.kind == PageKind::Settings {
                    pg.settings.scroll = (pg.settings.scroll - delta).clamp(0.0, pg.max_scroll);
                    self.layout_page(i);
                } else if pg.kind == PageKind::History {
                    if (pt.x as f32 / pg.scale) < 240.0 {
                        let filtered = history::filtered_indices(&self.model.history, &pg.history.query).len() as f32;
                        let max = (filtered * 34.0 + 3.0 * 24.0 + 64.0 - history::HEIGHT).max(0.0);
                        pg.history.list_scroll = (pg.history.list_scroll - delta).clamp(0.0, max);
                    } else {
                        pg.history.detail_scroll = (pg.history.detail_scroll - delta).clamp(0.0, pg.max_scroll);
                    }
                    self.layout_page(i);
                }
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                let pg = &mut self.pages[i];
                pg.scale = ((wparam.0 & 0xFFFF) as f32 / 96.0).max(1.0);
                // SAFETY: Windows suggests the new rect in lParam.
                unsafe {
                    let r = &*(lparam.0 as *const RECT);
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                self.layout_page(i);
                Some(LRESULT(0))
            }
            WM_ACTIVATE => {
                // Fresh facts (sign-in, brain status) when the window comes forward.
                self.layout_page(i);
                None
            }
            WM_CLOSE => {
                self.close_page(i);
                win32::destroy_window(hwnd);
                Some(LRESULT(0))
            }
            _ => None,
        }
    }
}
