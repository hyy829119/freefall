//! Settings tab click handlers, top-bar popup menus, local actions, and GUI diagnostics.

use std::process::Command;
use std::sync::atomic::Ordering;

use freefall_client_core::protocol::Mode;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetForegroundWindow, IDYES, IsIconic, IsWindow, IsWindowVisible,
    MB_ICONQUESTION, MB_YESNO, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MessageBoxW, SetForegroundWindow,
    TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN, TrackPopupMenu,
};
use windows::core::PCWSTR;

use super::session::BgMsg;
use super::{App, PageKind, RESTORING_FOCUS, WM_APP_EVENT, unix_now};
use crate::ui::brain::{self, LOCAL_SPEECH_MODELS};
use crate::ui::draw::{FieldId, Hit};
use crate::ui::grounding_models::LOCAL_GROUNDING_MODELS;
use crate::ui::speech_models::CLOUD_VOICES;
use crate::ui::store::{
    CaptureMode, CursorSpeed, FileSearchEngine, PointerTolerance, ReasoningEffort, ShortcutSpec, VoiceEngine,
    VoiceSttProvider,
};
use crate::win::gui::{audio, speech, system, win32};

impl App {
    // ---- Complete Settings tab clicks ----

    pub(super) fn settings_click(&mut self, i: usize, hit: Hit) -> bool {
        match hit {
            Hit::Mode(m) => {
                if m == Mode::Drive && !self.settings.drive_consent {
                    self.switch_settings_tab(i, 3); // Jump to Safety tab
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
                self.repaint_ms.store(
                    crate::ui::worker::repaint_for_speed(self.settings.speed).as_millis() as u64,
                    Ordering::Relaxed,
                );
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
                let (flushed, brain_changed) = self.flush_model_tab_fields(i);
                let names: Vec<&str> = ReasoningEffort::ALL.iter().map(|e| e.title()).collect();
                let cur = ReasoningEffort::ALL
                    .iter()
                    .position(|e| *e == self.settings.reasoning_effort);
                let mut changed = flushed;
                if let Some(sel) = self.popup(i, hit, &names, cur)
                    && let Some(&effort) = ReasoningEffort::ALL.get(sel)
                    && self.settings.reasoning_effort != effort
                {
                    self.settings.reasoning_effort = effort;
                    self.store.save_settings(&self.settings);
                    changed = true;
                }
                self.finish_model_tab_flush(changed, brain_changed);
            }
            Hit::DisableGroundingModel => {
                let (flushed, brain_changed) = self.flush_model_tab_fields(i);
                let mut changed = flushed;
                if !self.settings.grounding_model.trim().is_empty() {
                    self.settings.grounding_model.clear();
                    self.store.save_settings(&self.settings);
                    changed = true;
                }
                self.finish_model_tab_flush(changed, brain_changed);
            }
            Hit::DownloadGroundingModel(idx) => self.install_grounding_model(idx),
            Hit::ImportGroundingModel(idx) => self.pick_grounding_model_import(i, idx),
            Hit::UseGroundingModel(idx) => {
                let (flushed, brain_changed) = self.flush_model_tab_fields(i);
                let mut changed = flushed;
                if let Some(gm) = LOCAL_GROUNDING_MODELS.get(idx)
                    && !self.grounding_install.is_busy()
                    && !self.grounding_install.is_removing(gm.id)
                {
                    self.settings.grounding_model = gm.id.to_string();
                    self.store.save_settings(&self.settings);
                    changed = true;
                }
                self.finish_model_tab_flush(changed, brain_changed);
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
                    let next = if sel == 1 {
                        VoiceEngine::OpenAI
                    } else {
                        VoiceEngine::System
                    };
                    if self.settings.voice_engine != next {
                        self.settings.voice_engine = next;
                        self.settings.voice_name.clear();
                        self.store.save_settings(&self.settings);
                        self.refresh_disclosure();
                    }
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
                    && self.speech_install.working.as_deref() != Some(sm.id)
                    && !self.speech_install.is_removing(sm.id)
                {
                    self.stop_mic_test_if_recording();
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
                self.hotkey_note = None;
                self.pages[i].settings.recording_shortcut = Some(slot);
            }
            Hit::ClearShortcut(slot) => {
                self.pages[i].settings.recording_shortcut = None;
                match slot {
                    1 => self.settings.open_shortcut = None,
                    2 => self.settings.stop_shortcut = None,
                    _ => {}
                }
                self.store.save_settings(&self.settings);
                self.register_shortcuts();
            }
            Hit::RestoreTalkShortcut => {
                self.pages[i].settings.recording_shortcut = None;
                if self.settings.open_shortcut == Some(ShortcutSpec::DEFAULT_TALK) {
                    self.settings.open_shortcut = None;
                }
                if self.settings.stop_shortcut == Some(ShortcutSpec::DEFAULT_TALK) {
                    self.settings.stop_shortcut = None;
                }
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
                let mut cmd = Command::new("explorer.exe");
                cmd.arg(&path);
                super::models::scrub_helper_env(&mut cmd);
                let _ = cmd.spawn();
            }
            Hit::RunDoctor => self.run_gui_doctor(),
            Hit::ExportDiagnostics => self.export_gui_diagnostics(),
            Hit::Tab(t) => self.switch_settings_tab(i, t),
            _ => return false,
        }
        true
    }

    /// Single source of truth for switching Settings sidebar tabs: cleanly flushes
    /// uncommitted Voice/Model edits, stops active mic tests, clears secret drafts,
    /// and refreshes destination tab facts.
    pub(super) fn switch_settings_tab(&mut self, i: usize, t: usize) {
        if i >= self.pages.len() || self.pages[i].kind != PageKind::Settings {
            return;
        }
        let prev = self.pages[i].settings.tab;
        if prev == 1 && t != 1 {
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
        if prev == 2 && t != 2 {
            let (changed, brain_changed) = self.flush_model_tab_fields(i);
            self.pages[i].settings.draft.clear();
            self.finish_model_tab_flush(changed, brain_changed);
        }
        self.pages[i].settings.tab = t;
        self.pages[i].settings.scroll = 0.0;
        self.pages[i].settings.recording_shortcut = None;
        if t == 0 {
            self.local_actions = crate::ui::local_actions::LocalActionStore::load(
                &crate::ui::local_actions::LocalActionStore::file_path(&system::data_dir()),
            );
        } else if t == 1 {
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

    pub(super) fn on_page_opened(&mut self, kind: PageKind) {
        if kind == PageKind::Settings {
            if let Some(acc) = brain::provider(&self.settings.provider).key_account
                && let Some(idx) = brain::key_accounts().iter().position(|a| *a == acc)
                && let Some(pg) = self.pages.iter_mut().find(|p| p.kind == PageKind::Settings)
            {
                pg.settings.key_account = idx;
            }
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

    pub(super) fn restore_foreground_after_menu(&self, prev_fg: HWND) {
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

    pub(super) fn apply_capture_display(&mut self, display: crate::ui::store::CaptureDisplay, force_screen: bool) {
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
            win32::post_msg(self.popover, WM_APP_EVENT);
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
                        self.switch_settings_tab(pi, 5);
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
                    self.switch_settings_tab(pi, 5);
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
            win32::post_msg(self.popover, WM_APP_EVENT);
            (prev, cmd.0 as usize)
        };
        let mut opened_settings = false;
        if let Some(&md) = picked.checked_sub(1).and_then(|k| model::MODES.get(k)) {
            if md == Mode::Drive && !self.settings.drive_consent {
                opened_settings = true;
                self.open_page(PageKind::Settings);
                if let Some(pi) = self.pages.iter().position(|p| p.kind == PageKind::Settings) {
                    self.switch_settings_tab(pi, 3);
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

    pub(super) fn top_bar_anchor_for(&self, hit: Hit) -> POINT {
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
                        win32::post_raw(hwnd, WM_APP_EVENT);
                    });
                true
            }
        }
    }

    pub(super) fn collect_doctor_report(&self) -> crate::ui::doctor::DoctorReport {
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
                let mut cmd = Command::new("explorer.exe");
                cmd.arg("/select,").arg(&path);
                super::models::scrub_helper_env(&mut cmd);
                let _ = cmd.spawn();
            }
            Err(e) => {
                self.diagnostics_note = Some(format!("Export failed: {e}"));
            }
        }
        self.doctor_report = Some(report);
        self.relayout_pages();
    }
}
