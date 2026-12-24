//! Native Win32 child edit controls, placeholder painting, and page settings toggles.

use std::time::Duration;

use freefall_client_core::protocol::Mode;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, DEFAULT_CHARSET, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
    DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, GetDC, HDC, InvalidateRect, OUT_DEFAULT_PRECIS, ReleaseDC,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_ESCAPE, VK_RETURN, VK_SHIFT, VK_TAB};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use super::brain_proc::{Field, WM_APP_FIELD, custom_drafts_mut, field_id, field_index};
use super::{APP, App, EM_SETSEL, PageKind};
use crate::ui::brain;
use crate::ui::draw::{FieldId, Hit, Input, Setting};
use crate::ui::keycheck::Phase;
use crate::ui::onboarding;
use crate::win::gui::render::wide;
use crate::win::gui::{system, win32};

impl App {
    // ---- native text fields ----

    /// Make, place and fill the page's edit controls for its scene's inputs.
    pub(super) fn sync_fields(&mut self, i: usize) {
        let inputs: Vec<Input> = self.pages[i].scene.inputs.clone();
        let scale = self.pages[i].scale;
        let parent = self.pages[i].hwnd;
        // Gone from the scene: destroy.
        let mut k = 0;
        while k < self.pages[i].fields.len() {
            if inputs.iter().any(|inp| inp.id == self.pages[i].fields[k].id) {
                k += 1;
            } else {
                let mut f = self.pages[i].fields.remove(k);
                if matches!(f.id, FieldId::Key | FieldId::VoiceSttKey | FieldId::LiveKey) {
                    win32::zero_string(&mut f.pushed);
                }
                // SAFETY: our own child window and font.
                unsafe {
                    let _ = RemoveWindowSubclass(f.hwnd, Some(field_proc), field_index(f.id));
                    let _ = DestroyWindow(f.hwnd);
                    if !f.font.is_invalid() {
                        let _ = DeleteObject(f.font.into());
                    }
                }
            }
        }
        for inp in inputs {
            let pos = self.pages[i].fields.iter().position(|f| f.id == inp.id);
            let n = match pos {
                Some(n) => n,
                None => {
                    // SAFETY: a child edit control of our own window.
                    let made = unsafe {
                        let style = WS_CHILD
                            | WS_VISIBLE
                            | WS_TABSTOP
                            | WS_CLIPSIBLINGS
                            | WINDOW_STYLE(0x0080 /* ES_AUTOHSCROLL */)
                            | if inp.secret {
                                WINDOW_STYLE(0x0020 /* ES_PASSWORD */)
                            } else {
                                WINDOW_STYLE(0)
                            };
                        let instance = GetModuleHandleW(None).ok().map(Into::into);
                        CreateWindowExW(
                            WINDOW_EX_STYLE(0),
                            w!("EDIT"),
                            w!(""),
                            style,
                            0,
                            0,
                            10,
                            10,
                            Some(parent),
                            None,
                            instance,
                            None,
                        )
                    };
                    let Ok(hwnd) = made else { continue };
                    // SAFETY: subclassing and configuring our own control.
                    unsafe {
                        let _ = SetWindowSubclass(hwnd, Some(field_proc), field_index(inp.id), 0);
                        SendMessageW(
                            hwnd,
                            0x00C5, /* EM_SETLIMITTEXT */
                            Some(WPARAM(field_max_chars(inp.id))),
                            None,
                        );
                        if inp.secret {
                            // A bullet, as in Windows' own password boxes.
                            SendMessageW(hwnd, 0x00CC /* EM_SETPASSWORDCHAR */, Some(WPARAM(0x25CF)), None);
                        }
                    }
                    self.pages[i].fields.push(Field {
                        id: inp.id,
                        hwnd,
                        pushed: String::new(),
                        placeholder: String::new(),
                        mono: inp.mono,
                        font_scale: 0.0,
                        font: Default::default(),
                    });
                    self.pages[i].fields.len() - 1
                }
            };
            let f = &mut self.pages[i].fields[n];
            f.placeholder = crate::ui::i18n::tr(&inp.placeholder).into_owned();
            // SAFETY: placing and filling our own control.
            unsafe {
                if f.font_scale != scale {
                    let family = wide(system::edit_font_family(f.mono));
                    let size = if f.mono { 12.0 } else { 13.0 };
                    let font = CreateFontW(
                        -(size * scale).round() as i32,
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
                    SendMessageW(f.hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
                    // Keep text flush inside our 7px box inset instead of extra Win32 default edit margins.
                    SendMessageW(
                        f.hwnd,
                        0x00D3, /* EM_SETMARGINS */
                        Some(WPARAM(3 /* EC_LEFTMARGIN | EC_RIGHTMARGIN */)),
                        Some(LPARAM(0)),
                    );
                    if !f.font.is_invalid() {
                        let _ = DeleteObject(f.font.into());
                    }
                    f.font = font;
                    f.font_scale = scale;
                }
                let line = (18.0 * scale).round() as i32;
                let r = inp.rect;
                let _ = SetWindowPos(
                    f.hwnd,
                    None,
                    ((r.x + 7.0) * scale).round() as i32,
                    (r.mid_y() * scale).round() as i32 - line / 2,
                    ((r.w - 14.0).max(8.0) * scale).round() as i32,
                    line,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                if inp.value != f.pushed {
                    let text = wide(&inp.value);
                    let _ = SetWindowTextW(f.hwnd, PCWSTR(text.as_ptr()));
                    if matches!(f.id, FieldId::Key | FieldId::VoiceSttKey | FieldId::LiveKey) {
                        win32::zero_string(&mut f.pushed);
                    }
                    f.pushed = inp.value.clone();
                }
                let _ = InvalidateRect(Some(f.hwnd), None, true);
            }
        }
    }

    pub(super) fn field_text(&self, i: usize, id: FieldId) -> Option<String> {
        let f = self.pages[i].fields.iter().find(|f| f.id == id)?;
        Some(win32::window_text(f.hwnd))
    }

    pub(super) fn clear_field(&mut self, i: usize, id: FieldId) {
        if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == id) {
            win32::set_window_text(f.hwnd, "");
            if matches!(id, FieldId::Key | FieldId::VoiceSttKey | FieldId::LiveKey) {
                win32::zero_string(&mut f.pushed);
            } else {
                f.pushed.clear();
            }
        }
    }

    pub(super) fn focus_field(&self, i: usize, id: FieldId) {
        if let Some(f) = self.pages.get(i).and_then(|p| p.fields.iter().find(|f| f.id == id)) {
            win32::set_focus(f.hwnd);
        }
    }

    /// A field's text changed (EN_CHANGE): keys, notes, and history search update live.
    pub(super) fn field_changed(&mut self, i: usize, id: FieldId) {
        let text = self.field_text(i, id).unwrap_or_default();
        match id {
            FieldId::Key => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::Key) {
                    win32::zero_string(&mut f.pushed);
                    f.pushed = text.clone();
                }
                let needs_layout = {
                    let pg = &mut self.pages[i];
                    match pg.kind {
                        PageKind::Onboarding => {
                            let was_ready = pg.setup.draft.can_save();
                            let had_fail = pg.setup.draft.save_failed;
                            let had_done = pg.setup.check != Phase::Idle && pg.setup.check != Phase::Checking;
                            win32::zero_string(&mut pg.setup.draft.value);
                            pg.setup.draft.value = text;
                            pg.setup.draft.save_failed = false;
                            if pg.setup.check != Phase::Checking {
                                pg.setup.check = Phase::Idle;
                            }
                            pg.setup.draft.can_save() != was_ready || had_fail || had_done
                        }
                        _ => {
                            let was_ready = pg.settings.draft.can_save();
                            let had_fail = pg.settings.draft.save_failed;
                            win32::zero_string(&mut pg.settings.draft.value);
                            pg.settings.draft.value = text;
                            pg.settings.draft.save_failed = false;
                            pg.settings.draft.can_save() != was_ready || had_fail
                        }
                    }
                };
                if needs_layout {
                    self.layout_page(i);
                }
            }
            FieldId::AppNote => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::AppNote) {
                    f.pushed = text.clone();
                }
                self.pages[i].settings.note_draft = text;
                self.layout_page(i);
            }
            FieldId::VocabSpoken => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::VocabSpoken) {
                    f.pushed = text.clone();
                }
                let was_ready = !self.pages[i].settings.vocab_spoken.trim().is_empty()
                    && !self.pages[i].settings.vocab_target.trim().is_empty();
                self.pages[i].settings.vocab_spoken = text;
                let now_ready = !self.pages[i].settings.vocab_spoken.trim().is_empty()
                    && !self.pages[i].settings.vocab_target.trim().is_empty();
                if was_ready != now_ready || self.vocab_error.take().is_some() {
                    self.layout_page(i);
                }
            }
            FieldId::VocabTarget => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::VocabTarget) {
                    f.pushed = text.clone();
                }
                let was_ready = !self.pages[i].settings.vocab_spoken.trim().is_empty()
                    && !self.pages[i].settings.vocab_target.trim().is_empty();
                self.pages[i].settings.vocab_target = text;
                let now_ready = !self.pages[i].settings.vocab_spoken.trim().is_empty()
                    && !self.pages[i].settings.vocab_target.trim().is_empty();
                if was_ready != now_ready || self.vocab_error.take().is_some() {
                    self.layout_page(i);
                }
            }
            FieldId::HistorySearch => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::HistorySearch) {
                    f.pushed = text.clone();
                }
                self.pages[i].history.query = text;
                self.pages[i].history.list_scroll = 0.0;
                self.layout_page(i);
            }
            FieldId::VoiceSttKey => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::VoiceSttKey) {
                    win32::zero_string(&mut f.pushed);
                    f.pushed = text.clone();
                }
                let was_ready = self.pages[i].settings.voice_key_draft.can_save();
                let had_fail = self.pages[i].settings.voice_key_draft.save_failed;
                win32::zero_string(&mut self.pages[i].settings.voice_key_draft.value);
                self.pages[i].settings.voice_key_draft.value = text;
                self.pages[i].settings.voice_key_draft.save_failed = false;
                if self.pages[i].settings.voice_key_draft.can_save() != was_ready || had_fail {
                    self.layout_page(i);
                }
            }
            FieldId::VoiceSttUrl => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::VoiceSttUrl) {
                    f.pushed = text.clone();
                }
                let pg = &mut self.pages[i];
                pg.settings.voice_stt_url_draft = (text != self.settings.voice_stt_url).then_some(text);
                if pg.settings.voice_stt_url_error.take().is_some() {
                    self.layout_page(i);
                }
            }
            FieldId::VoiceSttModel => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::VoiceSttModel) {
                    f.pushed = text.clone();
                }
                let pg = &mut self.pages[i];
                pg.settings.voice_stt_model_draft = (text != self.settings.voice_stt_model).then_some(text);
            }
            FieldId::LiveKey => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::LiveKey) {
                    win32::zero_string(&mut f.pushed);
                    f.pushed = text.clone();
                }
                let was_ready = self.pages[i].settings.live_key_draft.can_save();
                let had_fail = self.pages[i].settings.live_key_draft.save_failed;
                win32::zero_string(&mut self.pages[i].settings.live_key_draft.value);
                self.pages[i].settings.live_key_draft.value = text;
                self.pages[i].settings.live_key_draft.save_failed = false;
                if self.pages[i].settings.live_key_draft.can_save() != was_ready || had_fail {
                    self.layout_page(i);
                }
            }
            FieldId::LiveUrl => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::LiveUrl) {
                    f.pushed = text.clone();
                }
                let pg = &mut self.pages[i];
                pg.settings.live_url_draft = (text != self.settings.live_url).then_some(text);
                if pg.settings.live_url_error.take().is_some() {
                    self.layout_page(i);
                }
            }
            FieldId::LiveModel => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::LiveModel) {
                    f.pushed = text.clone();
                }
                let pg = &mut self.pages[i];
                pg.settings.live_model_draft = (text != self.settings.live_model).then_some(text);
            }
            FieldId::CustomModelUrl => {
                if let Some(f) = self.pages[i]
                    .fields
                    .iter_mut()
                    .find(|f| f.id == FieldId::CustomModelUrl)
                {
                    f.pushed = text.clone();
                }
                let pg = &mut self.pages[i];
                let draft = (text != self.settings.custom_model_url).then_some(text);
                let cleared_err = match pg.kind {
                    PageKind::Onboarding => {
                        pg.setup.custom_url_draft = draft;
                        pg.setup.custom_url_error.take().is_some()
                    }
                    _ => {
                        pg.settings.custom_url_draft = draft;
                        pg.settings.custom_url_error.take().is_some()
                    }
                };
                if cleared_err {
                    self.layout_page(i);
                }
            }
            FieldId::CustomModelAlias => {
                if let Some(f) = self.pages[i]
                    .fields
                    .iter_mut()
                    .find(|f| f.id == FieldId::CustomModelAlias)
                {
                    f.pushed = text.clone();
                }
                let pg = &mut self.pages[i];
                let draft = (text != self.settings.custom_model_alias).then_some(text);
                match pg.kind {
                    PageKind::Onboarding => pg.setup.custom_alias_draft = draft,
                    _ => pg.settings.custom_alias_draft = draft,
                }
            }
            FieldId::Model if brain::is_custom_provider(&self.settings.provider) => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::Model) {
                    f.pushed = text.clone();
                }
                let pg = &mut self.pages[i];
                let draft = (text != self.settings.effective_custom_model()).then_some(text);
                match pg.kind {
                    PageKind::Onboarding => pg.setup.custom_model_draft = draft,
                    _ => pg.settings.custom_model_draft = draft,
                }
            }
            FieldId::Model => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::Model) {
                    f.pushed = text.clone();
                }
                let pg = &mut self.pages[i];
                let draft = (text != self.settings.model).then_some(text);
                match pg.kind {
                    PageKind::Onboarding => pg.setup.model_draft = draft,
                    PageKind::Settings => pg.settings.model_draft = draft,
                    PageKind::History => {}
                }
            }
            FieldId::BrainUrl => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::BrainUrl) {
                    f.pushed = text.clone();
                }
                let pg = &mut self.pages[i];
                if pg.kind == PageKind::Settings {
                    pg.settings.brain_url_draft = (text != self.settings.brain).then_some(text);
                }
            }
        }
    }

    /// Enter in a field, or the field lost the focus: apply it.
    pub(super) fn field_done(&mut self, i: usize, id: FieldId, enter: bool) {
        let text = self.field_text(i, id).unwrap_or_default();
        match id {
            FieldId::Model => self.commit_model(i, &text),
            FieldId::BrainUrl => self.commit_brain_url(i, &text),
            FieldId::VoiceSttUrl => self.commit_voice_stt_url(i, &text),
            FieldId::VoiceSttModel => self.commit_voice_stt_model(i, &text),
            FieldId::VoiceSttKey if enter => self.save_voice_stt_key(i),
            FieldId::LiveUrl => self.commit_live_url(i, &text),
            FieldId::LiveModel => self.commit_live_model(i, &text),
            FieldId::LiveKey if enter => self.save_live_key(i),
            FieldId::CustomModelUrl => self.commit_custom_model_url(i, &text),
            FieldId::CustomModelAlias => self.commit_custom_model_alias(i, &text),
            FieldId::Key if enter => match self.pages[i].kind {
                PageKind::Onboarding => {
                    let tx = self.checks_tx.clone();
                    self.check_key(i, tx);
                }
                _ => self.save_settings_key(i),
            },
            FieldId::AppNote if enter => self.add_app_note(i),
            FieldId::VocabSpoken | FieldId::VocabTarget if enter => self.add_vocab_entry(i),
            FieldId::Key
            | FieldId::AppNote
            | FieldId::HistorySearch
            | FieldId::VoiceSttKey
            | FieldId::LiveKey
            | FieldId::VocabSpoken
            | FieldId::VocabTarget => {}
        }
        self.relayout_pages();
        self.relayout();
    }

    /// Colours for a field's text and background.
    pub(super) fn field_colors(&mut self, i: usize, hdc: HDC) -> LRESULT {
        let (ink, bg) = match self.pages[i].kind {
            PageKind::Onboarding => {
                let o = onboarding::Ob::new(self.palette.appearance);
                (o.ink, o.surface)
            }
            _ => (self.palette.ink, self.palette.surface),
        };
        let key = bg.colorref();
        let brush = *self
            .field_brushes
            .entry(key)
            .or_insert_with(|| win32::create_solid_brush(key));
        win32::set_dc_colors(hdc, ink.colorref(), key);
        LRESULT(brush.0 as isize)
    }

    /// The page's messages for its fields; None when not one of them.
    pub(super) fn field_message(&mut self, i: usize, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_COMMAND => {
                let code = (wparam.0 >> 16) as u32;
                let hwnd = HWND(lparam.0 as *mut _);
                let id = self.pages[i].fields.iter().find(|f| f.hwnd == hwnd)?.id;
                match code {
                    EN_CHANGE => self.field_changed(i, id),
                    EN_KILLFOCUS => self.field_done(i, id, false),
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_APP_FIELD => {
                self.field_done(i, field_id(wparam.0), true);
                Some(LRESULT(0))
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
                let target = HWND(lparam.0 as *mut _);
                self.pages[i]
                    .fields
                    .iter()
                    .any(|f| f.hwnd == target)
                    .then(|| self.field_colors(i, HDC(wparam.0 as *mut _)))
            }
            _ => None,
        }
    }

    pub(super) fn destroy_fields(&mut self, i: usize) {
        for mut f in self.pages[i].fields.drain(..) {
            if matches!(f.id, FieldId::Key | FieldId::VoiceSttKey | FieldId::LiveKey) {
                win32::zero_string(&mut f.pushed);
            }
            // SAFETY: remove our subclass before the parent destroys the child, then free our font.
            unsafe {
                let _ = RemoveWindowSubclass(f.hwnd, Some(field_proc), field_index(f.id));
                if !f.font.is_invalid() {
                    let _ = DeleteObject(f.font.into());
                }
            }
        }
    }

    pub(super) fn free_brushes(&mut self) {
        for (_, b) in self.field_brushes.drain() {
            win32::delete_gdi_object(b.into());
        }
    }

    /// A placeholder for a field, for its paint handler.
    pub(super) fn placeholder(&self, hwnd: HWND) -> Option<(String, crate::ui::theme::Rgba)> {
        let (kind, f) = self
            .pages
            .iter()
            .find_map(|p| p.fields.iter().find(|f| f.hwnd == hwnd).map(|f| (p.kind, f)))?;
        let color = match kind {
            PageKind::Onboarding => {
                let o = onboarding::Ob::new(self.palette.appearance);
                o.ink2.opacity(0.75).over(o.surface)
            }
            _ => self.palette.ink3,
        };
        Some((f.placeholder.clone(), color))
    }

    /// Keys on the first-run window itself: Enter is the primary button,
    /// Esc goes back (as on macOS).
    pub(super) fn onboarding_key(&mut self, i: usize, vk: u16) {
        let hit = if vk == VK_RETURN.0 {
            Hit::Primary
        } else if vk == VK_ESCAPE.0 {
            Hit::Back
        } else {
            return;
        };
        let enabled = self.pages[i].scene.hits.iter().any(|(_, h)| *h == hit);
        if enabled {
            self.page_click(i, hit);
        }
    }

    /// A task waits this long at most for the brain the app is starting.
    pub(super) const BRAIN_WAIT: Duration = Duration::from_secs(45);

    pub(super) fn toggle(&mut self, s: Setting) {
        match s {
            Setting::Companion => {
                self.settings.show_companion = !self.settings.show_companion;
                if !self.settings.show_companion {
                    win32::hide_window(self.companion.hwnd);
                } else {
                    self.companion_settled = false;
                }
            }
            Setting::TopBar => {
                self.settings.show_top_bar = !self.settings.show_top_bar;
                self.top_bar.dirty = true;
                if !self.settings.show_top_bar {
                    self.top_bar.visible = false;
                    win32::hide_window(self.top_bar.hwnd);
                }
            }
            Setting::FollowPointer => self.settings.follow_pointer = !self.settings.follow_pointer,
            Setting::SmoothPointer => {
                self.settings.smooth_pointer = !self.settings.smooth_pointer;
                self.smooth_pointer_flag
                    .store(self.settings.smooth_pointer, std::sync::atomic::Ordering::Relaxed);
            }
            Setting::StartBrain => {
                let mut brain_changed = false;
                if let Some(idx) = self
                    .pages
                    .iter()
                    .position(|p| p.kind == PageKind::Settings && p.settings.tab == 2)
                {
                    brain_changed = self.flush_model_tab_fields(idx).1;
                }
                self.settings.start_brain = !self.settings.start_brain;
                self.brain_failed = false;
                self.brain_why = None;
                self.model.brain_note = None;
                self.store.save_settings(&self.settings);
                if brain_changed {
                    self.finish_model_tab_flush(false, true);
                } else if self.model.status != crate::ui::model::Status::Connected {
                    self.check_brain();
                }
                return;
            }
            Setting::OpenAtSignIn => system::set_open_at_sign_in(!system::opens_at_sign_in()),
            Setting::DriveConsent => {
                self.settings.drive_consent = !self.settings.drive_consent;
                self.model.drive_consent = self.settings.drive_consent;
                if !self.settings.drive_consent && self.settings.mode == Mode::Drive {
                    self.settings.mode = Mode::Background;
                    self.model.mode = Mode::Background;
                }
                self.reset_session();
            }
            Setting::InterruptOnInput => {
                self.settings.interrupt_on_input = !self.settings.interrupt_on_input;
                self.reset_session();
            }
            Setting::ConfirmRisky => {
                self.settings.confirm_risky = !self.settings.confirm_risky;
                self.reset_session();
            }
            Setting::DrawingOn => {
                self.settings.drawing_on = !self.settings.drawing_on;
                if !self.settings.drawing_on {
                    self.clear_drawings_by_user();
                }
                self.set_drawing_paused(!self.settings.drawing_on);
                self.sync_draw_overlay_capture();
                self.reset_session();
            }
            Setting::DrawingsVisible => {
                self.settings.drawings_visible = !self.settings.drawings_visible;
                self.sync_draw_overlay_capture();
                self.reset_session();
            }
            Setting::ActionFeedback => {
                self.settings.action_feedback = !self.settings.action_feedback;
            }
            Setting::ShareSystemAudio => {
                self.settings.share_system_audio = !self.settings.share_system_audio;
                self.store.save_settings(&self.settings);
                if self.model.cloud_live() {
                    self.restart_active_mic_if_needed();
                }
                return;
            }
            Setting::WakeWordEnabled => {
                self.settings.wake_word_enabled = !self.settings.wake_word_enabled;
                self.store.save_settings(&self.settings);
                if self.settings.local_live_ready() {
                    self.brain_settings_changed();
                }
                return;
            }
            Setting::AutoReconnectBrain => {
                self.settings.auto_reconnect_brain = !self.settings.auto_reconnect_brain;
            }
            Setting::LetModelSeeFreefall => {
                self.settings.let_model_see_freefall = !self.settings.let_model_see_freefall;
                self.sync_capture_affinity();
            }
            Setting::Memory => {
                self.settings.memory_enabled = !self.settings.memory_enabled;
                self.refresh_disclosure();
                self.sync_memory_to_worker();
            }
            Setting::PrivateMode => {
                self.settings.capture_mode = match self.settings.capture_mode {
                    crate::ui::store::CaptureMode::Screen => crate::ui::store::CaptureMode::App,
                    crate::ui::store::CaptureMode::App => crate::ui::store::CaptureMode::Screen,
                };
                self.sync_capture_model();
                self.sync_draw_overlay_capture();
                self.sync_capture_affinity();
                self.reset_session();
            }
            Setting::VoiceLocal => {
                if self.settings.voice_stays_local() {
                    // Turning off "Voice stays on this PC" also deactivates the selected
                    // on-device model without deleting its weights, so Cloud Speech API
                    // and Live mode can resume cleanly.
                    self.stop_mic_test_if_recording();
                    self.settings.voice_local = false;
                    self.settings.speech_model.clear();
                    if self.model.local_live {
                        self.set_live(false);
                    }
                } else {
                    self.clear_cloud_voice_drafts();
                    self.settings.voice_local = true;
                    if self.model.cloud_live() {
                        self.set_live(false);
                    }
                }
                self.store.save_settings(&self.settings);
                self.brain_settings_changed();
                return;
            }
            Setting::LocalLiveVoice => {
                self.settings.local_live_voice = !self.settings.local_live_voice;
                if !self.settings.local_live_voice && self.model.local_live {
                    self.set_live(false);
                }
                self.store.save_settings(&self.settings);
                if self.settings.wake_word_enabled {
                    self.brain_settings_changed();
                } else {
                    self.refresh_disclosure();
                }
                return;
            }
            Setting::VoiceOn => {
                self.settings.voice_on = !self.settings.voice_on;
                if !self.settings.voice_on {
                    self.stop_speech();
                }
            }
            Setting::UpdateDaily => {
                self.settings.update_daily = !self.settings.update_daily;
                self.store.save_settings(&self.settings);
                if self.settings.update_daily
                    && self
                        .last_update_check
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(24 * 3600))
                {
                    self.check_updates(false);
                }
                return;
            }
            Setting::CustomAllowHttp => {
                self.settings.custom_allow_http = !self.settings.custom_allow_http;
                if self.settings.custom_allow_http {
                    for idx in 0..self.pages.len() {
                        if self.pages[idx].kind == PageKind::Onboarding
                            || (self.pages[idx].kind == PageKind::Settings && self.pages[idx].settings.tab == 2)
                        {
                            let _ = self.flush_custom_model_fields(idx);
                        }
                    }
                } else {
                    let env_cleartext = std::env::var("FREEFALL_ALLOW_CLEARTEXT_BASE_URL").is_ok_and(|v| v == "1");
                    if !env_cleartext && brain::is_remote_http_url(&self.settings.custom_model_url) {
                        let prev = std::mem::take(&mut self.settings.custom_model_url);
                        for pg in self.pages.iter_mut() {
                            if pg.kind != PageKind::History {
                                let (url_d, _, _, err) = custom_drafts_mut(pg);
                                *url_d = Some(prev.clone());
                                *err = Some(brain::CUSTOM_URL_TLS_RULE.to_string());
                            }
                        }
                    }
                }
                self.store.save_settings(&self.settings);
                self.brain_settings_changed();
                return;
            }
            Setting::EchoCancel => {
                self.settings.echo_cancel = !self.settings.echo_cancel;
                self.store.save_settings(&self.settings);
                self.restart_active_mic_if_needed();
                return;
            }
            Setting::OcrAssist => {
                self.settings.ocr_assist = !self.settings.ocr_assist;
                self.store.save_settings(&self.settings);
                self.brain_settings_changed();
                return;
            }
            Setting::AdaptiveReasoning => {
                let mut brain_changed = false;
                if let Some(idx) = self
                    .pages
                    .iter()
                    .position(|p| p.kind == PageKind::Settings && p.settings.tab == 2)
                {
                    brain_changed = self.flush_model_tab_fields(idx).1;
                }
                self.settings.adaptive_reasoning = !self.settings.adaptive_reasoning;
                self.store.save_settings(&self.settings);
                self.finish_model_tab_flush(true, brain_changed);
                return;
            }
            Setting::GroundingRefine => {
                let mut model_changed = false;
                let mut brain_changed = false;
                if let Some(idx) = self
                    .pages
                    .iter()
                    .position(|p| p.kind == PageKind::Settings && p.settings.tab == 2)
                {
                    (model_changed, brain_changed) = self.flush_model_tab_fields(idx);
                }
                self.settings.grounding_refine = !self.settings.grounding_refine;
                self.store.save_settings(&self.settings);
                self.finish_model_tab_flush(
                    model_changed || !self.settings.grounding_model.trim().is_empty(),
                    brain_changed,
                );
                return;
            }
            Setting::VoiceSttAllowHttp => {
                self.settings.voice_stt_allow_http = !self.settings.voice_stt_allow_http;
                if self.settings.voice_stt_allow_http {
                    for idx in 0..self.pages.len() {
                        if self.pages[idx].kind == PageKind::Settings && self.pages[idx].settings.tab == 1 {
                            let _ = self.flush_voice_stt_fields(idx);
                        }
                    }
                } else {
                    let env_cleartext = std::env::var("FREEFALL_ALLOW_CLEARTEXT_BASE_URL").is_ok_and(|v| v == "1");
                    if !env_cleartext && brain::is_remote_cleartext_url(&self.settings.voice_stt_url) {
                        let prev = std::mem::take(&mut self.settings.voice_stt_url);
                        for pg in self.pages.iter_mut() {
                            if pg.kind == PageKind::Settings {
                                pg.settings.voice_stt_url_draft = Some(prev.clone());
                                pg.settings.voice_stt_url_error = Some(brain::STT_URL_TLS_RULE.to_string());
                            }
                        }
                    }
                }
                self.store.save_settings(&self.settings);
                self.brain_settings_changed();
                return;
            }
            Setting::LiveAllowHttp => {
                self.settings.live_allow_http = !self.settings.live_allow_http;
                if self.settings.live_allow_http {
                    for idx in 0..self.pages.len() {
                        if self.pages[idx].kind == PageKind::Settings && self.pages[idx].settings.tab == 1 {
                            let _ = self.flush_live_fields(idx);
                        }
                    }
                } else {
                    let env_cleartext = std::env::var("FREEFALL_ALLOW_CLEARTEXT_BASE_URL").is_ok_and(|v| v == "1");
                    if !env_cleartext && brain::is_remote_cleartext_live_url(&self.settings.live_url) {
                        let prev = std::mem::take(&mut self.settings.live_url);
                        for pg in self.pages.iter_mut() {
                            if pg.kind == PageKind::Settings {
                                pg.settings.live_url_draft = Some(prev.clone());
                                pg.settings.live_url_error = Some(brain::LIVE_URL_TLS_RULE.to_string());
                            }
                        }
                    }
                }
                self.store.save_settings(&self.settings);
                self.brain_settings_changed();
                return;
            }
        }
        self.store.save_settings(&self.settings);
    }

    pub(super) fn retry_brain(&mut self) {
        self.brain_failed = false;
        self.brain_why = None;
        self.model.brain_note = None;
        self.check_brain();
    }
}

pub(super) fn client_height(hwnd: HWND, scale: f32) -> Option<f32> {
    let r = win32::client_rect(hwnd)?;
    (r.bottom > 0).then(|| r.bottom as f32 / scale)
}

/// Maximum UTF-16 character count accepted by each native Win32 EDIT control.
fn field_max_chars(id: FieldId) -> usize {
    match id {
        FieldId::VoiceSttUrl | FieldId::LiveUrl | FieldId::CustomModelUrl | FieldId::BrainUrl => brain::MAX_URL_CHARS,
        FieldId::Key | FieldId::VoiceSttKey | FieldId::LiveKey => 512,
        FieldId::CustomModelAlias | FieldId::VocabSpoken | FieldId::VocabTarget => 80,
        FieldId::Model | FieldId::VoiceSttModel | FieldId::LiveModel | FieldId::AppNote | FieldId::HistorySearch => 200,
    }
}

/// A text field in Settings or the first-run window: Enter applies it, Tab
/// moves on, an empty field shows its placeholder clipped cleanly inside the box.
unsafe extern "system" fn field_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _data: usize,
) -> LRESULT {
    // SAFETY: subclass procedure on our own edit control.
    unsafe {
        match msg {
            WM_KEYDOWN if wparam.0 == VK_RETURN.0 as usize => {
                let _ = PostMessageW(GetParent(hwnd).ok(), WM_APP_FIELD, WPARAM(id), LPARAM(0));
                return LRESULT(0);
            }
            WM_KEYDOWN if wparam.0 == VK_TAB.0 as usize => {
                let prev = GetKeyState(VK_SHIFT.0 as i32) < 0;
                if let Ok(parent) = GetParent(hwnd)
                    && let Ok(next) = GetNextDlgTabItem(parent, Some(hwnd), prev)
                {
                    win32::set_focus(next);
                }
                return LRESULT(0);
            }
            WM_CHAR if wparam.0 == 1 => {
                SendMessageW(hwnd, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
                return LRESULT(0);
            }
            WM_CHAR if wparam.0 == 13 || wparam.0 == 9 || wparam.0 == 27 => return LRESULT(0),
            WM_PAINT => {
                let r = DefSubclassProc(hwnd, msg, wparam, lparam);
                if GetWindowTextLengthW(hwnd) == 0 {
                    let ph = APP.with(|a| {
                        a.try_borrow()
                            .ok()
                            .and_then(|g| g.as_ref().and_then(|a| a.placeholder(hwnd)))
                    });
                    if let Some((text, color)) = ph {
                        let mut rc = RECT::default();
                        if GetClientRect(hwnd, &mut rc).is_ok() {
                            rc.left += 2;
                            rc.right = (rc.right - 2).max(rc.left);
                            let dc = GetDC(Some(hwnd));
                            let font = SendMessageW(hwnd, WM_GETFONT, None, None);
                            let old = SelectObject(dc, windows::Win32::Graphics::Gdi::HGDIOBJ(font.0 as *mut _));
                            SetBkMode(dc, TRANSPARENT);
                            SetTextColor(dc, COLORREF(color.colorref()));
                            let mut t: Vec<u16> = text.encode_utf16().collect();
                            let _ = DrawTextW(
                                dc,
                                &mut t,
                                &mut rc,
                                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                            );
                            SelectObject(dc, old);
                            ReleaseDC(Some(hwnd), dc);
                        }
                    }
                }
                return r;
            }
            WM_KILLFOCUS => {
                let r = DefSubclassProc(hwnd, msg, wparam, lparam);
                // Scroll long unfocused URLs back to the beginning so the scheme/host stay visible.
                SendMessageW(hwnd, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(0)));
                let _ = InvalidateRect(Some(hwnd), None, true);
                return r;
            }
            WM_SETFOCUS | WM_CHAR | WM_KEYUP | WM_PASTE | WM_CUT => {
                let r = DefSubclassProc(hwnd, msg, wparam, lparam);
                let _ = InvalidateRect(Some(hwnd), None, true);
                return r;
            }
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }
}
