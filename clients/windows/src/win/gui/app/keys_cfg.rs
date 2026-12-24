//! API key validation, Credential Manager persistence, and custom voice/live/model endpoint commits.

use std::sync::mpsc::Sender;

use super::brain_proc::{KeyChecked, custom_drafts_mut};
use super::{App, PageKind, WM_APP_EVENT};
use crate::ui::draw::FieldId;
use crate::ui::keycheck::{self, Phase};
use crate::ui::{brain, disclosure};
use crate::win::gui::{keys, net, system, win32};

impl App {
    // ---- key checks (first-run page) ----

    pub(super) fn check_key(&mut self, i: usize, sender: Sender<KeyChecked>) {
        let provider = self.settings.provider.clone();
        if self.flush_onboarding_model_fields(i) {
            self.brain_settings_changed();
        }
        let st = &mut self.pages[i].setup;
        if brain::is_custom_provider(&provider) && (st.custom_url_error.is_some() || st.custom_url_draft.is_some()) {
            // Never send the key to a stale previously-saved URL while the current URL draft is invalid.
            st.check = Phase::Idle;
            return;
        }
        if !st.draft.can_save() || st.check == Phase::Checking || brain::provider(&provider).key_account.is_none() {
            return;
        }
        st.check = Phase::Checking;
        let key = st.draft.value.trim().to_string();
        let custom_base = (brain::is_custom_provider(&provider) && !self.settings.custom_model_url.trim().is_empty())
            .then(|| self.settings.effective_custom_url());
        let custom_allow_http = brain::is_custom_provider(&provider) && self.settings.custom_allow_http;
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            // Where the brain will send this key: a custom base URL (a gateway) when one is set.
            let config = system::brain_config_text();
            let env = |k: &str| std::env::var(k).ok();
            let base = custom_base.clone().or_else(|| {
                let v = keycheck::vendor(&provider)?;
                disclosure::base_url(v, &env, config.as_deref()).or_else(|| {
                    (v == "qwen")
                        .then(|| disclosure::base_url("dashscope", &env, config.as_deref()))
                        .flatten()
                        .filter(|u| {
                            let low = u.trim().to_ascii_lowercase();
                            low.starts_with("http://") || low.starts_with("https://")
                        })
                })
            });
            let cleartext =
                custom_allow_http || std::env::var("FREEFALL_ALLOW_CLEARTEXT_BASE_URL").is_ok_and(|v| v == "1");
            let verdict = keycheck::check(&provider, &key, base.as_deref(), cleartext, net::status);
            if let Err(err) = sender.send((provider, key, custom_base, verdict)) {
                let mut leaked = err.0.1;
                win32::zero_string(&mut leaked);
            }
            // SAFETY: wakes the UI thread; the window outlives the check.
            win32::post_raw(hwnd, WM_APP_EVENT);
        });
    }

    pub(super) fn key_checked(&mut self, (provider, mut key, checked_base, verdict): KeyChecked) {
        let Some(i) = self.pages.iter().position(|p| p.kind == PageKind::Onboarding) else {
            win32::zero_string(&mut key);
            return;
        };
        let current_custom_base = (brain::is_custom_provider(&provider)
            && !self.settings.custom_model_url.trim().is_empty())
        .then(|| self.settings.effective_custom_url());
        let st = &self.pages[i].setup;
        let stale = self.settings.provider != provider
            || st.draft.value.trim() != key
            || (brain::is_custom_provider(&provider) && current_custom_base != checked_base);
        win32::zero_string(&mut key);
        if stale {
            return; // changed meanwhile
        }
        self.pages[i].setup.check = Phase::Done(verdict);
        if verdict.saves() {
            self.save_setup_key(i);
        }
    }

    pub(super) fn save_setup_key(&mut self, i: usize) {
        let flushed = self.flush_onboarding_model_fields(i);
        let Some(account) = brain::provider(&self.settings.provider).key_account else {
            if flushed {
                self.brain_settings_changed();
            }
            return;
        };
        if self.pages[i].setup.draft.save(|v| keys::save(account, v)) {
            self.clear_field(i, FieldId::Key);
            self.key_was_saved(account);
        } else if flushed {
            self.brain_settings_changed();
        }
    }

    pub(super) fn save_settings_key(&mut self, i: usize) {
        let (model_changed, brain_changed) = self.flush_model_tab_fields(i);
        let accounts = brain::key_accounts();
        let account = accounts[self.pages[i].settings.key_account.min(accounts.len() - 1)];
        if self.pages[i].settings.draft.save(|v| keys::save(account, v)) {
            self.clear_field(i, FieldId::Key);
            self.key_was_saved_inner(account, brain_changed);
        } else {
            self.finish_model_tab_flush(model_changed, brain_changed);
        }
    }

    pub(super) fn apply_voice_stt_url(&mut self, i: usize, text: &str) -> bool {
        let allow_cleartext = self.settings.voice_stt_allow_http
            || std::env::var("FREEFALL_ALLOW_CLEARTEXT_BASE_URL").is_ok_and(|v| v == "1");
        let parsed = brain::split_stt_url_model(text).and_then(|(base, extracted_model)| {
            brain::validate_stt_url(&base, allow_cleartext).map(|clean| (clean, extracted_model))
        });
        match parsed {
            Ok((clean, extracted_model)) => {
                let mut changed = false;
                let fill_model = extracted_model.filter(|_| {
                    let draft_empty = self
                        .pages
                        .get(i)
                        .and_then(|pg| pg.settings.voice_stt_model_draft.as_deref())
                        .is_none_or(|d| d.trim().is_empty());
                    self.settings.voice_stt_model.trim().is_empty() && draft_empty
                });
                if let Some(pg) = self.pages.get_mut(i) {
                    pg.settings.voice_stt_url_error = None;
                    pg.settings.voice_stt_url_draft = None;
                    if fill_model.is_some() {
                        pg.settings.voice_stt_model_draft = None;
                    }
                }
                if clean != self.settings.voice_stt_url {
                    self.settings.voice_stt_url = clean;
                    changed = true;
                }
                if let Some(model) = fill_model
                    && model != self.settings.voice_stt_model
                {
                    self.settings.voice_stt_model = model;
                    changed = true;
                }
                if changed {
                    self.store.save_settings(&self.settings);
                }
                changed
            }
            Err(msg) => {
                if let Some(pg) = self.pages.get_mut(i) {
                    pg.settings.voice_stt_url_draft = Some(text.to_string());
                    pg.settings.voice_stt_url_error = Some(msg.to_string());
                }
                false
            }
        }
    }

    pub(super) fn apply_voice_stt_model(&mut self, i: usize, text: &str) -> bool {
        if let Some(pg) = self.pages.get_mut(i) {
            pg.settings.voice_stt_model_draft = None;
        }
        let clean = brain::sanitize_stt_model(text);
        if clean != self.settings.voice_stt_model {
            self.settings.voice_stt_model = clean;
            self.store.save_settings(&self.settings);
            return true;
        }
        false
    }

    /// Commit any uncommitted URL / Model text from the Voice tab's native fields
    /// (or preserved scroll drafts when a field scrolled out of the viewport).
    /// Returns true if settings changed.
    pub(super) fn flush_voice_stt_fields(&mut self, i: usize) -> bool {
        let mut changed = false;
        // Commit model before URL so an empty native model field never overwrites
        // a `?model=...` value extracted from a pasted realtime WebSocket URL.
        let model = self
            .field_text(i, FieldId::VoiceSttModel)
            .or_else(|| self.pages.get(i).and_then(|p| p.settings.voice_stt_model_draft.clone()));
        if let Some(model) = model {
            changed |= self.apply_voice_stt_model(i, &model);
        }
        let url = self
            .field_text(i, FieldId::VoiceSttUrl)
            .or_else(|| self.pages.get(i).and_then(|p| p.settings.voice_stt_url_draft.clone()));
        if let Some(url) = url {
            changed |= self.apply_voice_stt_url(i, &url);
        }
        changed
    }

    pub(super) fn commit_voice_stt_url(&mut self, i: usize, text: &str) {
        if self.apply_voice_stt_url(i, text) {
            self.brain_settings_changed();
        }
    }

    pub(super) fn commit_voice_stt_model(&mut self, i: usize, text: &str) {
        if self.apply_voice_stt_model(i, text) {
            self.brain_settings_changed();
        }
    }

    pub(super) fn save_voice_stt_key(&mut self, i: usize) {
        if i >= self.pages.len() {
            return;
        }
        let mut changed = self.flush_voice_stt_fields(i);
        if self.pages[i]
            .settings
            .voice_key_draft
            .save(|v| keys::save(brain::VOICE_STT_KEY_ACCOUNT, v))
        {
            self.clear_field(i, FieldId::VoiceSttKey);
            self.refresh_keys();
            changed = true;
        }
        if changed {
            self.brain_settings_changed();
        }
    }

    pub(super) fn remove_voice_stt_key(&mut self, i: usize) {
        let _ = keys::delete(brain::VOICE_STT_KEY_ACCOUNT);
        if let Some(pg) = self.pages.get_mut(i) {
            pg.settings.voice_key_draft.clear();
        }
        self.clear_field(i, FieldId::VoiceSttKey);
        self.refresh_keys();
        self.brain_settings_changed();
    }

    /// Clear transient cloud voice drafts/errors and stop any active mic test
    /// when collapsing cloud Voice inputs (e.g. turning on local voice or picking a local model).
    pub(super) fn clear_cloud_voice_drafts(&mut self) {
        self.stop_mic_test_if_recording();
        for pg in self.pages.iter_mut() {
            if pg.kind == PageKind::Settings {
                pg.settings.voice_key_draft.clear();
                pg.settings.live_key_draft.clear();
                pg.settings.voice_stt_url_draft = None;
                pg.settings.voice_stt_model_draft = None;
                pg.settings.live_url_draft = None;
                pg.settings.live_model_draft = None;
                pg.settings.voice_stt_url_error = None;
                pg.settings.live_url_error = None;
            }
        }
    }

    pub(super) fn reset_voice_stt(&mut self, i: usize) {
        self.stop_mic_test_if_recording();
        let _ = keys::delete(brain::VOICE_STT_KEY_ACCOUNT);
        self.settings.voice_stt_provider = crate::ui::store::VoiceSttProvider::Default;
        self.settings.voice_stt_url.clear();
        self.settings.voice_stt_model.clear();
        self.settings.voice_stt_allow_http = false;
        self.store.save_settings(&self.settings);
        if let Some(pg) = self.pages.get_mut(i) {
            pg.settings.voice_stt_url_draft = None;
            pg.settings.voice_stt_model_draft = None;
            pg.settings.voice_key_draft.clear();
            pg.settings.voice_stt_url_error = None;
        }
        self.clear_field(i, FieldId::VoiceSttUrl);
        self.clear_field(i, FieldId::VoiceSttModel);
        self.clear_field(i, FieldId::VoiceSttKey);
        self.refresh_keys();
        self.brain_settings_changed();
    }

    // ---- Custom Live Realtime (Settings > Voice) ----

    pub(super) fn apply_live_url(&mut self, i: usize, text: &str) -> bool {
        let allow_cleartext =
            self.settings.live_allow_http || std::env::var("FREEFALL_ALLOW_CLEARTEXT_BASE_URL").is_ok_and(|v| v == "1");
        let parsed = brain::split_live_url_model(text).and_then(|(base, extracted_model)| {
            brain::validate_live_url(&base, allow_cleartext).map(|clean| (clean, extracted_model))
        });
        match parsed {
            Ok((clean, extracted_model)) => {
                let mut changed = false;
                let fill_model = extracted_model.filter(|_| {
                    let draft_empty = self
                        .pages
                        .get(i)
                        .and_then(|pg| pg.settings.live_model_draft.as_deref())
                        .is_none_or(|d| d.trim().is_empty());
                    self.settings.live_model.trim().is_empty() && draft_empty
                });
                if let Some(pg) = self.pages.get_mut(i) {
                    pg.settings.live_url_error = None;
                    pg.settings.live_url_draft = None;
                    if fill_model.is_some() {
                        pg.settings.live_model_draft = None;
                    }
                }
                if clean != self.settings.live_url {
                    self.settings.live_url = clean;
                    changed = true;
                }
                if let Some(model) = fill_model
                    && model != self.settings.live_model
                {
                    self.settings.live_model = model;
                    changed = true;
                }
                if changed {
                    self.store.save_settings(&self.settings);
                }
                changed
            }
            Err(msg) => {
                if let Some(pg) = self.pages.get_mut(i) {
                    pg.settings.live_url_draft = Some(text.to_string());
                    pg.settings.live_url_error = Some(msg.to_string());
                }
                false
            }
        }
    }

    pub(super) fn apply_live_model(&mut self, i: usize, text: &str) -> bool {
        if let Some(pg) = self.pages.get_mut(i) {
            pg.settings.live_model_draft = None;
        }
        let clean = brain::sanitize_stt_model(text);
        if clean != self.settings.live_model {
            self.settings.live_model = clean;
            self.store.save_settings(&self.settings);
            return true;
        }
        false
    }

    pub(super) fn flush_live_fields(&mut self, i: usize) -> bool {
        let mut changed = false;
        let model = self
            .field_text(i, FieldId::LiveModel)
            .or_else(|| self.pages.get(i).and_then(|p| p.settings.live_model_draft.clone()));
        if let Some(model) = model {
            changed |= self.apply_live_model(i, &model);
        }
        let url = self
            .field_text(i, FieldId::LiveUrl)
            .or_else(|| self.pages.get(i).and_then(|p| p.settings.live_url_draft.clone()));
        if let Some(url) = url {
            changed |= self.apply_live_url(i, &url);
        }
        changed
    }

    pub(super) fn commit_live_url(&mut self, i: usize, text: &str) {
        if self.apply_live_url(i, text) {
            self.brain_settings_changed();
        }
    }

    pub(super) fn commit_live_model(&mut self, i: usize, text: &str) {
        if self.apply_live_model(i, text) {
            self.brain_settings_changed();
        }
    }

    pub(super) fn save_live_key(&mut self, i: usize) {
        if i >= self.pages.len() {
            return;
        }
        let mut changed = self.flush_live_fields(i);
        if self.pages[i]
            .settings
            .live_key_draft
            .save(|v| keys::save(brain::LIVE_API_KEY_ACCOUNT, v))
        {
            self.clear_field(i, FieldId::LiveKey);
            self.refresh_keys();
            changed = true;
        }
        if changed {
            self.brain_settings_changed();
        }
    }

    pub(super) fn remove_live_key(&mut self, i: usize) {
        let _ = keys::delete(brain::LIVE_API_KEY_ACCOUNT);
        if let Some(pg) = self.pages.get_mut(i) {
            pg.settings.live_key_draft.clear();
        }
        self.clear_field(i, FieldId::LiveKey);
        self.refresh_keys();
        self.brain_settings_changed();
    }

    pub(super) fn reset_live_custom(&mut self, i: usize) {
        if self.model.cloud_live() {
            self.set_live(false);
        } else {
            self.wants_live = false;
        }
        let _ = keys::delete(brain::LIVE_API_KEY_ACCOUNT);
        self.settings.live_url.clear();
        self.settings.live_model.clear();
        self.settings.live_allow_http = false;
        self.store.save_settings(&self.settings);
        if let Some(pg) = self.pages.get_mut(i) {
            pg.settings.live_url_draft = None;
            pg.settings.live_model_draft = None;
            pg.settings.live_key_draft.clear();
            pg.settings.live_url_error = None;
        }
        self.clear_field(i, FieldId::LiveUrl);
        self.clear_field(i, FieldId::LiveModel);
        self.clear_field(i, FieldId::LiveKey);
        self.refresh_keys();
        self.brain_settings_changed();
    }

    // ---- Custom private model (Onboarding + Settings > Models) ----

    pub(super) fn apply_custom_model_url(&mut self, i: usize, text: &str) -> bool {
        let allow_http = self.settings.custom_allow_http
            || std::env::var("FREEFALL_ALLOW_CLEARTEXT_BASE_URL").is_ok_and(|v| v == "1");
        match brain::validate_custom_model_url(text, allow_http) {
            Ok(clean) => {
                if let Some(pg) = self.pages.get_mut(i) {
                    let (url_d, _, _, err) = custom_drafts_mut(pg);
                    *err = None;
                    *url_d = None;
                }
                if clean != self.settings.custom_model_url {
                    self.settings.custom_model_url = clean;
                    self.store.save_settings(&self.settings);
                    return true;
                }
            }
            Err(msg) => {
                if let Some(pg) = self.pages.get_mut(i) {
                    let (url_d, _, _, err) = custom_drafts_mut(pg);
                    *url_d = Some(text.to_string());
                    *err = Some(msg.to_string());
                }
            }
        }
        false
    }

    pub(super) fn apply_custom_model_alias(&mut self, i: usize, text: &str) -> bool {
        if let Some(pg) = self.pages.get_mut(i) {
            let (_, alias_d, _, _) = custom_drafts_mut(pg);
            *alias_d = None;
        }
        let clean = brain::sanitize_custom_alias(text);
        if clean != self.settings.custom_model_alias {
            self.settings.custom_model_alias = clean;
            self.store.save_settings(&self.settings);
            return true;
        }
        false
    }

    pub(super) fn apply_custom_model_name(&mut self, i: usize, text: &str) -> bool {
        if let Some(pg) = self.pages.get_mut(i) {
            let (_, _, model_d, _) = custom_drafts_mut(pg);
            *model_d = None;
        }
        let clean = brain::sanitize_custom_model_name(text);
        let mut changed = false;
        if clean != self.settings.custom_model_name {
            self.settings.custom_model_name = clean.clone();
            changed = true;
        }
        if brain::is_custom_provider(&self.settings.provider) && clean != self.settings.model {
            self.settings.model = clean;
            changed = true;
        }
        if changed {
            self.store.save_settings(&self.settings);
        }
        changed
    }

    /// Commit any uncommitted Custom private model URL / Alias / Model fields from
    /// Settings > Models or Onboarding Step 1 (including scroll drafts).
    pub(super) fn flush_custom_model_fields(&mut self, i: usize) -> bool {
        let Some(kind) = self.pages.get(i).map(|p| p.kind) else {
            return false;
        };
        let mut changed = false;
        let url = self.field_text(i, FieldId::CustomModelUrl).or_else(|| {
            self.pages.get(i).and_then(|p| match kind {
                PageKind::Onboarding => p.setup.custom_url_draft.clone(),
                _ => p.settings.custom_url_draft.clone(),
            })
        });
        if let Some(url) = url {
            changed |= self.apply_custom_model_url(i, &url);
        }
        let alias = self.field_text(i, FieldId::CustomModelAlias).or_else(|| {
            self.pages.get(i).and_then(|p| match kind {
                PageKind::Onboarding => p.setup.custom_alias_draft.clone(),
                _ => p.settings.custom_alias_draft.clone(),
            })
        });
        if let Some(alias) = alias {
            changed |= self.apply_custom_model_alias(i, &alias);
        }
        if brain::is_custom_provider(&self.settings.provider) {
            let model = self.field_text(i, FieldId::Model).or_else(|| {
                self.pages.get(i).and_then(|p| match kind {
                    PageKind::Onboarding => p.setup.custom_model_draft.clone(),
                    _ => p.settings.custom_model_draft.clone(),
                })
            });
            if let Some(model) = model {
                changed |= self.apply_custom_model_name(i, &model);
            }
        }
        changed
    }

    pub(super) fn commit_custom_model_url(&mut self, i: usize, text: &str) {
        if self.apply_custom_model_url(i, text) {
            self.brain_settings_changed();
        }
    }

    pub(super) fn commit_custom_model_alias(&mut self, i: usize, text: &str) {
        if self.apply_custom_model_alias(i, text) {
            self.refresh_disclosure();
        }
    }

    pub(super) fn remove_settings_key(&mut self, i: usize) {
        let (_, brain_changed) = self.flush_model_tab_fields(i);
        let accounts = brain::key_accounts();
        let account = accounts[self.pages[i].settings.key_account.min(accounts.len() - 1)];
        let _ = keys::delete(account);
        if let Some(pg) = self.pages.get_mut(i) {
            pg.settings.draft.clear();
        }
        self.clear_field(i, FieldId::Key);
        self.refresh_keys();
        if brain_changed {
            self.finish_model_tab_flush(true, true);
        } else {
            self.brain_settings_changed();
        }
    }

    pub(super) fn remove_setup_key(&mut self, i: usize) {
        let Some(account) = brain::provider(&self.settings.provider).key_account else {
            return;
        };
        let _ = keys::delete(account);
        if let Some(pg) = self.pages.get_mut(i) {
            pg.setup.draft.clear();
            pg.setup.check = Phase::Idle;
        }
        self.clear_field(i, FieldId::Key);
        self.refresh_keys();
        self.brain_settings_changed();
    }
}
