//! First-run onboarding window flow, interactive practice guide, and Settings > Models clicks.

use freefall_client_core::protocol::Mode;
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, MF_CHECKED, MF_STRING, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_TOPALIGN,
    TrackPopupMenu,
};
use windows::core::PCWSTR;

use super::brain_proc::SetupState;
use super::fields::client_height;
use super::{App, Page, PageKind, WM_APP_EVENT};
use crate::ui::draw::{FieldId, Hit};
use crate::ui::keycheck::{Draft, Phase, Verdict};
use crate::ui::model::Status;
use crate::ui::onboarding::{self, Demo, Flow, Guide, Step};
use crate::ui::{brain, disclosure};
use crate::win::gui::render::wide;
use crate::win::gui::{system, win32};

impl App {
    // ---- the first-run window ----

    pub(super) fn open_onboarding(&mut self, fresh: bool) {
        let flow = if fresh {
            Flow::default()
        } else {
            Flow::resume(self.settings.onboarding_step.as_deref(), self.model.consent)
        };
        if let Some(i) = self.pages.iter().position(|p| p.kind == PageKind::Onboarding) {
            if fresh {
                self.pages[i].setup = SetupState {
                    flow,
                    ..SetupState::default()
                };
                self.layout_page(i);
            }
        } else {
            self.open_page(PageKind::Onboarding);
            if let Some(i) = self.pages.iter().position(|p| p.kind == PageKind::Onboarding) {
                self.pages[i].setup.flow = flow;
                self.layout_page(i);
            }
        }
        self.remember_step();
    }

    pub(super) fn remember_step(&mut self) {
        if self.settings.onboarded {
            return;
        }
        if let Some(pg) = self.pages.iter().find(|p| p.kind == PageKind::Onboarding) {
            self.settings.onboarding_step = Some(pg.setup.flow.step.key().to_string());
            self.store.save_settings(&self.settings);
        }
    }

    pub(super) fn check_chatgpt_plan(&mut self) {
        self.chatgpt_sign_in = brain::ChatGptSignIn::Unchecked;
        let tx = self.chatgpt_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let status = system::check_codex_sign_in();
            let _ = tx.send(status);
            // SAFETY: wakes UI thread.
            win32::post_raw(hwnd, WM_APP_EVENT);
        });
    }

    pub(super) fn onboarding_scene(&self, pg: &Page) -> (crate::ui::draw::Scene, f32) {
        let st = &pg.setup;
        let saved = self.saved_keys.clone();
        let key_saved = move |a: &str| saved.contains(&a);
        let open_at_sign_in = system::opens_at_sign_in();
        let config = system::brain_config_text();
        let env = |k: &str| std::env::var(k).ok();
        let local_base = disclosure::base_url("ollama", &env, config.as_deref());
        let sending_text = self.model.sending_text();
        let demo_note = match self.demo {
            Demo::Running => self
                .model
                .brain_note
                .as_deref()
                .filter(|_| self.model.status != Status::Connected),
            Demo::Done { .. } if self.demo_instant => Some("instant"),
            _ => None,
        };
        let custom_url = st
            .custom_url_draft
            .as_deref()
            .unwrap_or(&self.settings.custom_model_url);
        let custom_alias = st
            .custom_alias_draft
            .as_deref()
            .unwrap_or(&self.settings.custom_model_alias);
        let model_val = if brain::is_custom_provider(&self.settings.provider) {
            st.custom_model_draft
                .as_deref()
                .unwrap_or(self.settings.effective_custom_model())
        } else {
            st.model_draft.as_deref().unwrap_or(&self.settings.model)
        };
        let u = onboarding::Setup {
            flow: &st.flow,
            provider: &self.settings.provider,
            model: model_val,
            custom_model_url: custom_url,
            custom_model_alias: custom_alias,
            custom_allow_http: self.settings.custom_allow_http,
            custom_url_error: st.custom_url_error.as_deref(),
            key_saved: &key_saved,
            chatgpt_sign_in: self.chatgpt_sign_in,
            local_base_url: local_base.as_deref(),
            recipients: &self.model.recipients,
            disclosure: &self.model.disclosure,
            disclosure_new: self.model.disclosure_new.as_deref(),
            consent: self.model.consent,
            capture_mode: self.settings.capture_mode,
            private_app: &self.settings.private_app,
            sending_text: &sending_text,
            draft: &st.draft,
            grants: if st.flow.step == Step::Permissions {
                system::permissions()
            } else {
                [true; 3]
            },
            check: st.check,
            mode: self.model.mode,
            confirm_risky: self.settings.confirm_risky,
            voice_local: self.settings.voice_stays_local(),
            voice_on: self.settings.voice_on,
            voice_engine: self.settings.voice_engine,
            talk_hotkey: &self.talk_hotkey_display,
            open_at_sign_in,
            memory_enabled: self.settings.memory_enabled,
            hotkey: &self.model.hotkey,
            hotkey_note: self.hotkey_note.as_deref(),
            guide: st.guide,
            demo: &self.demo,
            demo_note,
            clock: self.now(),
            hover: st.hover,
            scroll: st.scroll,
            height: client_height(pg.hwnd, pg.scale).unwrap_or(onboarding::HEIGHT),
        };
        onboarding::layout(&u, onboarding::Ob::new(self.palette.appearance), &self.renderer)
    }

    /// A move on the first-run page; finishing closes the window.
    pub(super) fn move_flow(&mut self, i: usize, change: impl FnOnce(&mut Flow, bool) -> bool) {
        let consent = self.model.consent;
        let st = &mut self.pages[i].setup;
        if !change(&mut st.flow, consent) {
            return;
        }
        st.scroll = 0.0;
        if st.flow.finished {
            self.finish_onboarding(i);
            return;
        }
        self.remember_step();
    }

    pub(super) fn finish_onboarding(&mut self, i: usize) {
        self.settings.onboarded = true;
        self.settings.onboarding_step = None;
        self.store.save_settings(&self.settings);
        let hwnd = self.pages[i].hwnd;
        self.close_page(i);
        win32::destroy_window(hwnd);
        self.show_popover();
    }

    pub(super) fn onboarding_click(&mut self, i: usize, hit: Hit) {
        if matches!(
            hit,
            Hit::ModelCard(_)
                | Hit::Provider(_)
                | Hit::UseDemo
                | Hit::SaveUnchecked
                | Hit::Primary
                | Hit::Back
                | Hit::Skip
        ) && self.flush_onboarding_model_fields(i)
        {
            self.brain_settings_changed();
        }
        match hit {
            Hit::ModelCard(n) => match n {
                0 => {
                    if self.chatgpt_sign_in.usable() {
                        self.choose_provider(brain::CHATGPT_PROVIDER);
                    }
                }
                1 => self.choose_provider("OpenAI"),
                2 => {
                    if onboarding::model_kind(&self.settings.provider) != onboarding::ModelKind::Other {
                        self.choose_provider("OpenRouter");
                    }
                }
                3 => self.choose_provider("Local"),
                _ => {}
            },
            Hit::CheckChatGpt => self.check_chatgpt_plan(),
            Hit::Provider(n) => {
                if let Some(name) = onboarding::OTHER_PROVIDERS.get(n) {
                    self.choose_provider(name);
                }
            }
            Hit::UseDemo => self.choose_provider("Demo"),
            Hit::CheckKey => {
                let tx = self.checks_tx.clone();
                self.check_key(i, tx);
            }
            Hit::SaveUnchecked => {
                self.save_setup_key(i);
                if self.pages.get(i).is_some_and(|p| p.setup.draft == Draft::default()) {
                    self.pages[i].setup.check = Phase::Done(Verdict::NotVerified);
                }
            }
            Hit::ReplaceKey => {
                self.pages[i].setup.draft.begin_replacement();
                self.pages[i].setup.check = Phase::Idle;
                self.layout_page(i);
                self.focus_field(i, FieldId::Key);
            }
            Hit::RemoveKey => self.remove_setup_key(i),
            Hit::CaptureScope(private) => {
                self.settings.capture_mode = if private {
                    crate::ui::store::CaptureMode::App
                } else {
                    crate::ui::store::CaptureMode::Screen
                };
                self.store.save_settings(&self.settings);
                self.sync_capture_model();
                self.sync_draw_overlay_capture();
                self.sync_capture_affinity();
                self.reset_session();
            }
            Hit::PickPrivateApp => self.pick_private_app(i, hit),
            Hit::VoiceLocal(local) => {
                if self.settings.voice_stays_local() == local && (local || !self.settings.voice_local) {
                    return;
                }
                self.stop_mic_test_if_recording();
                self.settings.voice_local = local;
                if !local {
                    self.settings.speech_model.clear();
                } else {
                    self.clear_cloud_voice_drafts();
                }
                if (local && self.model.cloud_live()) || (!local && self.model.local_live) {
                    self.set_live(false);
                }
                self.store.save_settings(&self.settings);
                self.brain_settings_changed();
            }
            Hit::VoiceEngine(openai) => {
                let next = if openai {
                    crate::ui::store::VoiceEngine::OpenAI
                } else {
                    crate::ui::store::VoiceEngine::System
                };
                if self.settings.voice_engine != next {
                    self.settings.voice_engine = next;
                    self.settings.voice_name.clear();
                    self.store.save_settings(&self.settings);
                    self.refresh_disclosure();
                }
            }
            Hit::TestVoice => self.play_test_reply(None),
            Hit::Primary => {
                let cur = self.pages[i].setup.flow.step;
                if cur == Step::Share {
                    self.accept_disclosure();
                }
                self.move_flow(i, |f, c| f.next(c));
                if self.pages.get(i).is_some_and(|p| p.setup.flow.step == Step::Model)
                    && self.chatgpt_sign_in == brain::ChatGptSignIn::Unchecked
                {
                    self.check_chatgpt_plan();
                }
            }
            Hit::Back => self.move_flow(i, |f, _| f.back()),
            Hit::Skip => self.move_flow(i, |f, c| f.skip(c)),
            Hit::ShowMe => {
                let now = self.now();
                let st = &mut self.pages[i].setup;
                st.guide_start = Some(now);
                st.guide = Guide::at(0.0);
            }
            Hit::TryDryRun => self.run_demo(i),
            Hit::OpenPermission(n) => {
                if let Some(uri) = onboarding::PERMISSIONS.get(n).and_then(|p| p.settings) {
                    system::open_settings(uri);
                }
            }
            Hit::Mode(m) => {
                if m == Mode::Drive && !self.settings.drive_consent {
                    return;
                }
                self.model.mode = m;
                self.settings.mode = m;
                self.store.save_settings(&self.settings);
                self.reset_session();
            }
            Hit::Input(id) => self.focus_field(i, id),
            _ => {}
        }
    }

    pub(super) fn pick_private_app(&mut self, i: usize, hit: Hit) {
        let mut apps = system::running_apps(&self.settings.private_app);
        // Private mode refuses Windows Terminal (#919), so never offer it in the picker.
        apps.retain(|a| !crate::winlist::is_windows_terminal(a));
        let mut items: Vec<&str> = vec!["Pick an app"];
        items.extend(apps.iter().map(String::as_str));
        let checked = if self.settings.private_app.is_empty() {
            Some(0)
        } else {
            apps.iter()
                .position(|a| a.eq_ignore_ascii_case(&self.settings.private_app))
                .map(|idx| idx + 1)
        };
        if let Some(sel) = self.popup(i, hit, &items, checked) {
            self.settings.private_app = if sel == 0 {
                String::new()
            } else {
                apps.get(sel - 1).cloned().unwrap_or_default()
            };
            self.store.save_settings(&self.settings);
            self.sync_capture_model();
            self.sync_draw_overlay_capture();
            self.sync_capture_affinity();
            self.reset_session();
        }
    }

    pub(super) fn sync_capture_model(&mut self) {
        self.model.capture_mode = self.settings.capture_mode;
        self.model.private_app = self.settings.private_app.clone();
        self.refresh_disclosure();
    }

    /// The practice dry run on your own screen: the picked model in a dry
    /// run, or the instant command with no key.
    pub(super) fn run_demo(&mut self, i: usize) {
        if !self.pages[i].setup.flow.may_send(self.model.consent) || self.demo == Demo::Running || self.model.busy() {
            return;
        }
        let p = brain::provider(&self.settings.provider);
        let has_key = if p.vendor == "openai-compatible" {
            self.settings.custom_model_ready()
        } else {
            p.key_account.is_none_or(|a| self.key_saved(a))
        };
        self.demo_instant = !has_key;
        self.demo = Demo::Running;
        let text = if has_key {
            onboarding::DRY_RUN_TEXT
        } else {
            onboarding::INSTANT_DEMO
        };
        self.start_task_in(text.to_string(), Some(Mode::DryRun), false);
    }

    /// A task ended: if it was the practice run, say how it went.
    pub(super) fn demo_ended(&mut self, error: Option<String>) {
        if self.demo != Demo::Running {
            return;
        }
        self.demo = match error {
            Some(e) => Demo::Failed(e),
            None => Demo::Done {
                planned: self.model.history.first().map_or(0, |r| r.steps.len()),
            },
        };
    }

    /// The practice script steps every 1.1 s.
    pub(super) fn tick_guide(&mut self) {
        let now = self.now();
        let mut changed = Vec::new();
        let mut speak_demo = false;
        for (i, pg) in self.pages.iter_mut().enumerate() {
            if let Some(start) = pg.setup.guide_start {
                let g = Guide::at(now - start);
                if g != pg.setup.guide {
                    pg.setup.guide = g;
                    changed.push(i);
                }
                if g == Guide::Done {
                    pg.setup.guide_start = None;
                    if self.settings.voice_on {
                        speak_demo = true;
                    }
                }
            }
            // Gently animate the Welcome Drop float.
            if pg.kind == PageKind::Onboarding
                && pg.setup.flow.step == Step::Welcome
                && self.frames % 2 == 0
                && !changed.contains(&i)
            {
                changed.push(i);
            }
        }
        if speak_demo {
            self.play_test_reply(Some("Found one result: Jev Lindqvist."));
        }
        // The permissions page follows what is switched on in Windows
        // Settings meanwhile, about once a second (clock-based so adaptive
        // idle timer cadence never stretches the poll interval).
        if now - self.last_perm_poll >= 1.0 {
            self.last_perm_poll = now;
            for (i, pg) in self.pages.iter().enumerate() {
                if pg.kind == PageKind::Onboarding && pg.setup.flow.step == Step::Permissions && !changed.contains(&i) {
                    changed.push(i);
                }
            }
        }
        for i in changed {
            self.layout_page(i);
        }
    }

    // ---- Settings > Models ----

    pub(super) fn models_click(&mut self, i: usize, hit: Hit) {
        match hit {
            Hit::PickProvider => {
                let (flushed, brain_changed) = self.flush_model_tab_fields(i);
                let names: Vec<&str> = brain::PROVIDERS.iter().map(|p| p.name).collect();
                let current = names.iter().position(|n| *n == self.settings.provider);
                if let Some(n) = self.popup(i, hit, &names, current)
                    && let Some(&name) = names.get(n)
                {
                    if name != self.settings.provider {
                        self.choose_provider_inner(name, brain_changed);
                    } else {
                        self.finish_model_tab_flush(flushed, brain_changed);
                    }
                } else {
                    self.finish_model_tab_flush(flushed, brain_changed);
                }
            }
            Hit::PickKeyAccount => {
                let accounts = brain::key_accounts();
                let current = self.pages[i].settings.key_account;
                if let Some(n) = self.popup(i, hit, &accounts, Some(current))
                    && let Some(pg) = self.pages.get_mut(i)
                {
                    pg.settings.key_account = n;
                    pg.settings.draft.clear();
                    self.clear_field(i, FieldId::Key);
                }
            }
            Hit::SaveKey => self.save_settings_key(i),
            Hit::ReplaceKey => {
                self.pages[i].settings.draft.begin_replacement();
                self.layout_page(i);
                self.focus_field(i, FieldId::Key);
            }
            Hit::CancelKeyReplace => {
                self.pages[i].settings.draft.clear();
                self.clear_field(i, FieldId::Key);
            }
            Hit::RemoveKey => self.remove_settings_key(i),
            Hit::Input(id) => self.focus_field(i, id),
            _ => {}
        }
    }

    /// A popup menu under a control; the chosen index.
    pub(super) fn popup(&self, i: usize, hit: Hit, items: &[&str], checked: Option<usize>) -> Option<usize> {
        let pg = &self.pages[i];
        let r = pg.scene.hits.iter().find(|(_, h)| *h == hit)?.0;
        // SAFETY: a menu shown and destroyed here, on our own window.
        unsafe {
            let menu = CreatePopupMenu().ok()?;
            for (n, item) in items.iter().enumerate() {
                let text = wide(&crate::ui::i18n::tr(item));
                let flags = if checked == Some(n) {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let _ = AppendMenuW(menu, flags, 100 + n, PCWSTR(text.as_ptr()));
            }
            let mut p = POINT {
                x: (r.x * pg.scale) as i32,
                y: (r.bottom() * pg.scale) as i32,
            };
            let _ = ClientToScreen(pg.hwnd, &mut p);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN,
                p.x,
                p.y,
                None,
                pg.hwnd,
                None,
            );
            let _ = DestroyMenu(menu);
            // Re-post event wakeup in case WM_APP_EVENT arrived while TrackPopupMenu held APP.
            win32::post_msg(self.popover, WM_APP_EVENT);
            (cmd.0 as usize).checked_sub(100).filter(|n| *n < items.len())
        }
    }
}
