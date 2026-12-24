//! Brain process lifecycle, disclosure/provider selection, and shared setup state.

use std::io::{Read, Seek, SeekFrom};
use std::process::Stdio;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::WM_APP;

use super::{App, Page, PageKind};
use crate::ui::draw::{FieldId, Hit};
use crate::ui::keycheck::{Draft, Phase, Verdict};
use crate::ui::model::Status;
use crate::ui::onboarding::{Demo, Flow, Guide};
use crate::ui::{brain, choice, disclosure};
use crate::win::gui::{keys, system, win32};

pub(super) const WM_APP_FIELD: u32 = WM_APP + 6;

/// A native text field on a page.
pub(super) struct Field {
    pub id: FieldId,
    pub hwnd: HWND,
    /// The value the app last put in it.
    pub pushed: String,
    pub placeholder: String,
    pub mono: bool,
    pub font_scale: f32,
    pub font: windows::Win32::Graphics::Gdi::HFONT,
}

/// The first-run window's state.
#[derive(Default)]
pub(super) struct SetupState {
    pub flow: Flow,
    pub draft: Draft,
    pub check: Phase,
    pub model_draft: Option<String>,
    pub custom_url_draft: Option<String>,
    pub custom_alias_draft: Option<String>,
    pub custom_model_draft: Option<String>,
    pub custom_url_error: Option<String>,
    pub guide_start: Option<f64>,
    pub guide: Guide,
    pub scroll: f32,
    pub hover: Option<Hit>,
}

/// A finished key check: provider, the key that was checked, optional custom base URL, and verdict.
pub(super) type KeyChecked = (String, String, Option<String>, Verdict);

pub(super) fn custom_drafts_mut(
    pg: &mut Page,
) -> (
    &mut Option<String>,
    &mut Option<String>,
    &mut Option<String>,
    &mut Option<String>,
) {
    match pg.kind {
        PageKind::Onboarding => (
            &mut pg.setup.custom_url_draft,
            &mut pg.setup.custom_alias_draft,
            &mut pg.setup.custom_model_draft,
            &mut pg.setup.custom_url_error,
        ),
        _ => (
            &mut pg.settings.custom_url_draft,
            &mut pg.settings.custom_alias_draft,
            &mut pg.settings.custom_model_draft,
            &mut pg.settings.custom_url_error,
        ),
    }
}

pub(super) fn field_id(n: usize) -> FieldId {
    match n {
        0 => FieldId::BrainUrl,
        1 => FieldId::Model,
        2 => FieldId::Key,
        3 => FieldId::AppNote,
        4 => FieldId::HistorySearch,
        5 => FieldId::VoiceSttUrl,
        6 => FieldId::VoiceSttModel,
        7 => FieldId::VoiceSttKey,
        8 => FieldId::CustomModelUrl,
        9 => FieldId::CustomModelAlias,
        10 => FieldId::VocabSpoken,
        11 => FieldId::VocabTarget,
        12 => FieldId::LiveUrl,
        13 => FieldId::LiveModel,
        _ => FieldId::LiveKey,
    }
}

pub(super) fn field_index(id: FieldId) -> usize {
    match id {
        FieldId::BrainUrl => 0,
        FieldId::Model => 1,
        FieldId::Key => 2,
        FieldId::AppNote => 3,
        FieldId::HistorySearch => 4,
        FieldId::VoiceSttUrl => 5,
        FieldId::VoiceSttModel => 6,
        FieldId::VoiceSttKey => 7,
        FieldId::CustomModelUrl => 8,
        FieldId::CustomModelAlias => 9,
        FieldId::VocabSpoken => 10,
        FieldId::VocabTarget => 11,
        FieldId::LiveUrl => 12,
        FieldId::LiveModel => 13,
        FieldId::LiveKey => 14,
    }
}

impl App {
    // ---- what the selected model means ----

    pub(super) fn key_saved(&self, account: &str) -> bool {
        self.saved_keys.contains(&account)
    }

    pub(super) fn refresh_keys(&mut self) {
        let mut saved: Vec<&'static str> = brain::key_accounts().into_iter().filter(|a| keys::has(a)).collect();
        if keys::has(brain::VOICE_STT_KEY_ACCOUNT) {
            saved.push(brain::VOICE_STT_KEY_ACCOUNT);
        }
        if keys::has(brain::LIVE_API_KEY_ACCOUNT) {
            saved.push(brain::LIVE_API_KEY_ACCOUNT);
        }
        self.saved_keys = saved;
    }

    /// Who receives data with the selected model, the disclosure for them,
    /// whether the consent covers them, and the offer when it cannot work.
    pub(super) fn refresh_disclosure(&mut self) {
        let config = system::brain_config_text();
        let env = |k: &str| std::env::var(k).ok();
        let ollama = disclosure::base_url("ollama", &env, config.as_deref());
        let voice_local = self.settings.voice_stays_local();
        let cloud_live = (self.model.live || self.wants_live) && !self.model.local_live && !voice_local;
        let effective_live = self.settings.effective_live_provider();
        let live_spec = cloud_live.then_some(effective_live.as_str());
        let live_url_owned = if !voice_local && self.settings.is_custom_live() {
            if !self.settings.live_url.trim().is_empty() {
                Some(self.settings.live_url.clone())
            } else {
                disclosure::base_url("live", &env, config.as_deref())
            }
        } else {
            None
        };
        let cloud_stt = disclosure::cloud_stt_recipient(
            self.settings.voice_stt_provider,
            &self.settings.voice_stt_url,
            self.key_saved(brain::VOICE_STT_KEY_ACCOUNT),
            !self.settings.voice_stt_model.trim().is_empty(),
        );
        let custom_url_owned = if !self.settings.custom_model_url.trim().is_empty() {
            Some(self.settings.custom_model_url.clone())
        } else if brain::is_custom_provider(&self.settings.provider) {
            disclosure::base_url("openai-compatible", &env, config.as_deref())
        } else {
            None
        };
        let custom_alias =
            (!self.settings.custom_model_alias.trim().is_empty()).then_some(self.settings.custom_model_alias.as_str());
        let recipients = disclosure::recipients_with_custom_live(
            &self.settings.provider,
            &self.settings.model,
            live_spec,
            live_url_owned.as_deref(),
            self.key_saved("OPENAI_API_KEY"),
            ollama.as_deref(),
            custom_url_owned.as_deref(),
            custom_alias,
            voice_local,
            cloud_stt,
        );
        let consent = &self.settings.disclosure;
        self.model.consent = consent.covers(&recipients);
        self.model.disclosure_new = if consent.accepted.is_some() {
            disclosure::new_recipients_line(&consent.unaccepted(&recipients))
        } else {
            None
        };
        self.model.disclosure = disclosure::first_run(&recipients, voice_local, self.settings.memory_enabled);
        self.model.recipients = recipients;
        self.model.provider_scripted = brain::provider(&self.settings.provider).scripted();
        let saved = self.saved_keys.clone();
        self.model.offer = choice::offer_with_custom(
            &self.settings.provider,
            self.chatgpt_sign_in.usable(),
            self.settings.custom_model_ready(),
            &|a| saved.contains(&a),
        );
    }

    /// "I understand": the consent grows to name everyone who receives data now.
    pub(super) fn accept_disclosure(&mut self) {
        let r = self.model.recipients.clone();
        self.settings.disclosure.accept(&r);
        self.store.save_settings(&self.settings);
        if self.wants_live && !self.model.live {
            self.wants_live = false;
        }
        self.refresh_disclosure();
    }

    /// A provider picked in Settings or on the first-run page: its default
    /// model (or saved Custom model name), and the brain the app started restarts with it.
    pub(super) fn choose_provider(&mut self, name: &str) {
        self.choose_provider_inner(name, false);
    }

    pub(super) fn choose_provider_inner(&mut self, name: &str, brain_changed: bool) {
        let p = brain::provider(name);
        if p.name == self.settings.provider {
            if brain_changed {
                self.finish_model_tab_flush(false, true);
            }
            return;
        }
        self.settings.provider = p.name.to_string();
        self.settings.model = if brain::is_custom_provider(p.name) {
            self.settings.custom_model_name.clone()
        } else {
            p.default_model.to_string()
        };
        self.store.save_settings(&self.settings);
        let key_idx = p
            .key_account
            .and_then(|acc| brain::key_accounts().iter().position(|a| *a == acc));
        for pg in self.pages.iter_mut() {
            pg.setup.draft.clear();
            pg.setup.check = Phase::Idle;
            pg.setup.model_draft = None;
            pg.settings.draft.clear();
            pg.settings.model_draft = None;
            if let Some(idx) = key_idx {
                pg.settings.key_account = idx;
            }
            let (url_d, alias_d, model_d, err) = custom_drafts_mut(pg);
            *url_d = None;
            *alias_d = None;
            *model_d = None;
            *err = None;
        }
        if brain_changed {
            self.finish_model_tab_flush(true, true);
        } else {
            self.brain_settings_changed();
        }
    }

    pub(super) fn apply_model_name(&mut self, i: usize, text: &str) -> bool {
        if brain::is_custom_provider(&self.settings.provider) {
            return self.apply_custom_model_name(i, text);
        }
        if let Some(pg) = self.pages.get_mut(i) {
            match pg.kind {
                PageKind::Onboarding => pg.setup.model_draft = None,
                _ => pg.settings.model_draft = None,
            }
        }
        let clean = brain::sanitize_model_name(text);
        let m = if clean.is_empty() {
            brain::provider(&self.settings.provider).default_model.to_string()
        } else {
            clean
        };
        if m != self.settings.model {
            self.settings.model = m;
            self.store.save_settings(&self.settings);
            return true;
        }
        false
    }

    pub(super) fn commit_model(&mut self, i: usize, text: &str) {
        if self.apply_model_name(i, text) {
            self.brain_settings_changed();
        }
    }

    pub(super) fn apply_brain_url(&mut self, i: usize, text: &str) -> bool {
        if let Some(pg) = self.pages.get_mut(i) {
            pg.settings.brain_url_draft = None;
        }
        let t = text.trim();
        let next = if t.is_empty() {
            freefall_client_core::protocol::DEFAULT_BRAIN_URL
        } else {
            t
        };
        if next == self.settings.brain {
            return false;
        }
        self.settings.brain = next.to_string();
        self.store.save_settings(&self.settings);
        true
    }

    pub(super) fn commit_brain_url(&mut self, i: usize, text: &str) {
        if self.apply_brain_url(i, text) {
            self.finish_model_tab_flush(false, true);
        }
    }

    /// Commit any uncommitted built-in model name or Custom private model fields on Onboarding.
    pub(super) fn flush_onboarding_model_fields(&mut self, i: usize) -> bool {
        if brain::is_custom_provider(&self.settings.provider) {
            self.flush_custom_model_fields(i)
        } else if let Some(model) = self
            .field_text(i, FieldId::Model)
            .or_else(|| self.pages.get(i).and_then(|p| p.setup.model_draft.clone()))
        {
            self.apply_model_name(i, &model)
        } else {
            false
        }
    }

    /// Commit any uncommitted Brain URL, built-in model name, or Custom private model
    /// fields on Settings > Models (including drafts preserved across scrolling).
    /// Returns `(model_or_custom_changed, brain_url_changed)`; callers invoke
    /// [`Self::finish_model_tab_flush`] (or `retry_brain`) once any companion key write completes.
    pub(super) fn flush_model_tab_fields(&mut self, i: usize) -> (bool, bool) {
        let mut model_changed = false;
        let mut brain_changed = false;
        if let Some(url) = self
            .field_text(i, FieldId::BrainUrl)
            .or_else(|| self.pages.get(i).and_then(|p| p.settings.brain_url_draft.clone()))
        {
            brain_changed = self.apply_brain_url(i, &url);
        }
        if brain::is_custom_provider(&self.settings.provider) {
            model_changed |= self.flush_custom_model_fields(i);
        } else if let Some(model) = self
            .field_text(i, FieldId::Model)
            .or_else(|| self.pages.get(i).and_then(|p| p.settings.model_draft.clone()))
        {
            model_changed |= self.apply_model_name(i, &model);
        }
        (model_changed, brain_changed)
    }

    pub(super) fn finish_model_tab_flush(&mut self, model_changed: bool, brain_changed: bool) {
        if brain_changed {
            self.refresh_disclosure();
            self.reset_session();
            self.stop_brain();
            self.brain_failed = false;
            self.brain_why = None;
            self.model.brain_note = None;
            self.check_brain();
            self.relayout_pages();
            self.relayout();
        } else if model_changed {
            self.brain_settings_changed();
        }
    }

    /// A key was saved for `account`. On the Demo model this selects that
    /// key's provider; a brain the app started picks the key up.
    pub(super) fn key_was_saved(&mut self, account: &str) {
        self.key_was_saved_inner(account, false);
    }

    pub(super) fn key_was_saved_inner(&mut self, account: &str, brain_changed: bool) {
        self.refresh_keys();
        if let Some(name) = choice::provider_after_saving_key_with_custom(
            &self.settings.provider,
            account,
            self.settings.custom_model_ready(),
        ) {
            self.settings.provider = name.to_string();
            self.settings.model = if brain::is_custom_provider(name) {
                self.settings.custom_model_name.clone()
            } else {
                brain::provider(name).default_model.to_string()
            };
            for pg in self.pages.iter_mut() {
                pg.settings.model_draft = None;
                pg.setup.model_draft = None;
            }
            self.store.save_settings(&self.settings);
        }
        if brain_changed {
            self.finish_model_tab_flush(true, true);
        } else {
            self.brain_settings_changed();
        }
    }

    /// A key or the model changed: restart the brain the app started so it
    /// picks them up, or look at the one someone else started again.
    pub(super) fn brain_settings_changed(&mut self) {
        self.refresh_disclosure();
        // A new model or key deserves a new try.
        self.brain_failed = false;
        self.brain_why = None;
        self.model.brain_note = None;
        let running = self.brain.is_some();
        match brain::settings_change(running, self.model.status == Status::Connected) {
            brain::SettingsChange::Nothing => {
                if self.settings.start_brain
                    && self.model.status == Status::Unreachable
                    && (!brain::is_custom_provider(&self.settings.provider) || self.settings.custom_model_ready())
                {
                    self.check_brain();
                }
            }
            brain::SettingsChange::Reconnect => self.check_brain(),
            brain::SettingsChange::Restart => {
                if self.brain_fingerprint != Some(self.wanted_fingerprint()) {
                    self.reset_session();
                    self.stop_brain();
                    self.brain_failed = false;
                    self.brain_why = None;
                    self.check_brain();
                }
            }
        }
        self.relayout_pages();
        self.relayout();
    }

    // ---- the brain the app starts ----

    pub(super) fn brain_keys(&self) -> Vec<(String, String)> {
        let effective_live = self.settings.effective_live_provider();
        let has_voice_key = self.key_saved(brain::VOICE_STT_KEY_ACCOUNT);
        let (stt_spec, _) = self.settings.effective_stt(has_voice_key);
        brain::brain_key_accounts_for_settings(
            &self.settings.provider,
            &effective_live,
            self.settings.voice_stays_local(),
            stt_spec.as_deref(),
            self.settings.voice_stt_provider,
            has_voice_key,
            self.key_saved(brain::LIVE_API_KEY_ACCOUNT),
        )
        .into_iter()
        .map(|a| (a.to_string(), keys::read(a).unwrap_or_default()))
        .collect()
    }

    pub(super) fn wanted_fingerprint(&self) -> u64 {
        let mut keys = self.brain_keys();
        let voice_local = self.settings.voice_stays_local();
        let (stt_spec, stt_url) = self
            .settings
            .effective_stt(self.key_saved(brain::VOICE_STT_KEY_ACCOUNT));
        if let Some(stt) = stt_spec {
            keys.push(("__stt".into(), stt));
        }
        if !voice_local {
            if let Some(url) = stt_url {
                keys.push(("__stt_url".into(), url));
            }
            if self.settings.voice_stt_allow_http {
                keys.push(("__stt_http".into(), "1".into()));
            }
            let effective_live = self.settings.effective_live_provider();
            if !effective_live.is_empty() {
                keys.push(("__live".into(), effective_live));
            }
            if self.settings.is_custom_live() {
                let live_url = self.settings.live_url.trim();
                if !live_url.is_empty() {
                    keys.push(("__live_url".into(), live_url.to_string()));
                }
                if self.settings.live_allow_http {
                    keys.push(("__live_http".into(), "1".into()));
                }
            }
        }
        if let Some(lang) = self.settings.effective_voice_language() {
            keys.push(("__lang".into(), lang.to_string()));
        }
        if brain::is_custom_provider(&self.settings.provider) {
            let custom_url = self.settings.effective_custom_url();
            if !custom_url.is_empty() {
                keys.push(("__custom_url".into(), custom_url));
            }
            if self.settings.custom_allow_http {
                keys.push(("__custom_http".into(), "1".into()));
            }
        }
        let effort = self.settings.reasoning_effort.env_value();
        if !effort.is_empty() {
            keys.push(("__reasoning_effort".into(), effort.into()));
        }
        if self.settings.adaptive_reasoning {
            keys.push(("__adaptive_reasoning".into(), "1".into()));
        }
        if !self.settings.ocr_assist {
            keys.push(("__ocr_assist".into(), "0".into()));
        }
        if self.settings.wake_word_active() {
            keys.push(("__wake_word".into(), "1".into()));
            if !self.settings.wake_phrase.trim().is_empty() {
                keys.push(("__wake_phrase".into(), self.settings.wake_phrase.trim().into()));
            }
        }
        let grounding = self.settings.grounding_model.trim();
        if !grounding.is_empty() {
            keys.push(("__grounding_model".into(), grounding.to_string()));
            if self.settings.grounding_refine {
                keys.push(("__grounding_refine".into(), "1".into()));
            }
        }
        let fp = brain::fingerprint(&brain::spec(&self.settings.provider, &self.settings.model), &keys);
        for (_, mut v) in keys {
            win32::zero_string(&mut v);
        }
        fp
    }

    pub(super) fn log_path() -> std::path::PathBuf {
        system::data_dir().join("brain.log")
    }

    /// Start the brain with the selected model and its keys. False when
    /// there is nothing to start (a remote brain URL, no brain installed).
    pub(super) fn start_brain(&mut self) -> bool {
        if self.brain.is_some() || self.brain_failed {
            return false;
        }
        if brain::is_custom_provider(&self.settings.provider) && !self.settings.custom_model_ready() {
            self.model.brain_note = Some("Custom model needs an API URL and model name before it can work.".into());
            return false;
        }
        let Some((host, port)) = brain::local_endpoint(&self.settings.brain) else {
            return false;
        };
        let Some((python, flags, bundled)) = std::env::current_exe().ok().and_then(|e| system::brain_command(&e))
        else {
            self.model.brain_note = Some(brain::NOT_INSTALLED.into());
            return false;
        };
        let spec = brain::spec(&self.settings.provider, &self.settings.model);
        let keys = self.brain_keys();
        let has_voice_key = self.key_saved(brain::VOICE_STT_KEY_ACCOUNT);
        let (stt_spec, stt_url) = self.settings.effective_stt(has_voice_key);
        // A fresh owner token per start: the brain serves only the session
        // that proves it, and proves it back (core/src/owner.rs).
        let mut token = match freefall_client_core::owner::random_hex() {
            Ok(t) => t,
            Err(e) => {
                for (_, mut v) in keys {
                    win32::zero_string(&mut v);
                }
                self.brain_failed = true;
                self.model.brain_note = Some(format!("The brain did not start: {e}"));
                return false;
            }
        };
        let _ = std::fs::create_dir_all(system::data_dir());
        let log = std::fs::File::create(Self::log_path()).ok();
        let err = log.as_ref().and_then(|f| f.try_clone().ok());
        use std::io::Write;
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new(&python);
        cmd.args(&flags)
            .args(brain::serve_arguments_with_voice(
                &host,
                port,
                &spec,
                stt_spec.as_deref(),
                self.settings.effective_voice_language(),
            ))
            .arg("--owner-token-stdin")
            .envs(brain::child_environment(&keys))
            .env_remove(freefall_client_core::owner::OWNER_TOKEN_ENV)
            .creation_flags(0x0800_0000 /* CREATE_NO_WINDOW */)
            // The brain reads the owner token as the first line on stdin (#2275)
            // and quits when this pipe closes: with the app, even after a crash.
            .stdin(Stdio::piped())
            .stdout(log.map_or_else(Stdio::null, Stdio::from))
            .stderr(err.map_or_else(Stdio::null, Stdio::from));
        // Prevent stale inherited shell env vars from leaking into local-voice or customized cloud STT modes.
        let mut allow_cleartext_env = false;
        let effective_live = self.settings.effective_live_provider();
        if !effective_live.is_empty() {
            cmd.env("FREEFALL_LIVE_PROVIDER", &effective_live);
        } else {
            cmd.env_remove("FREEFALL_LIVE_PROVIDER");
        }
        if self.settings.voice_stays_local() {
            cmd.env_remove("FREEFALL_STT_BASE_URL");
            cmd.env_remove(brain::VOICE_STT_KEY_ACCOUNT);
            cmd.env_remove("FREEFALL_LIVE_BASE_URL");
            cmd.env_remove(brain::LIVE_API_KEY_ACCOUNT);
        } else {
            if self.settings.has_custom_cloud_stt(has_voice_key) {
                if let Some(ref url) = stt_url {
                    cmd.env("FREEFALL_STT_BASE_URL", url);
                    if self.settings.voice_stt_allow_http && brain::is_remote_cleartext_url(url) {
                        allow_cleartext_env = true;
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
            if self.settings.is_custom_live() {
                let live_url = self.settings.live_url.trim();
                if !live_url.is_empty() {
                    cmd.env("FREEFALL_LIVE_BASE_URL", live_url);
                    if self.settings.live_allow_http && brain::is_remote_cleartext_live_url(live_url) {
                        allow_cleartext_env = true;
                    }
                } else {
                    cmd.env_remove("FREEFALL_LIVE_BASE_URL");
                }
                if !self.key_saved(brain::LIVE_API_KEY_ACCOUNT) {
                    cmd.env_remove(brain::LIVE_API_KEY_ACCOUNT);
                }
            } else {
                cmd.env_remove("FREEFALL_LIVE_BASE_URL");
                cmd.env_remove(brain::LIVE_API_KEY_ACCOUNT);
            }
        }
        if brain::is_custom_provider(&self.settings.provider) {
            let custom_url = self.settings.effective_custom_url();
            if !custom_url.is_empty() {
                cmd.env("FREEFALL_OPENAI_COMPATIBLE_BASE_URL", &custom_url);
            } else {
                cmd.env_remove("FREEFALL_OPENAI_COMPATIBLE_BASE_URL");
            }
            if !self.key_saved(brain::CUSTOM_MODEL_KEY_ACCOUNT) {
                cmd.env_remove(brain::CUSTOM_MODEL_KEY_ACCOUNT);
                cmd.env_remove("OPENAI_COMPATIBLE_API_KEY");
            }
            if self.settings.custom_allow_http && brain::is_remote_http_url(&custom_url) {
                allow_cleartext_env = true;
            }
        }
        if allow_cleartext_env {
            cmd.env("FREEFALL_ALLOW_CLEARTEXT_BASE_URL", "1");
        } else {
            cmd.env_remove("FREEFALL_ALLOW_CLEARTEXT_BASE_URL");
        }
        let effort = self.settings.reasoning_effort.env_value();
        if effort.is_empty() {
            cmd.env_remove("FREEFALL_REASONING_EFFORT");
        } else {
            cmd.env("FREEFALL_REASONING_EFFORT", effort);
        }
        cmd.env(
            "FREEFALL_ADAPTIVE_REASONING",
            if self.settings.adaptive_reasoning { "1" } else { "0" },
        );
        cmd.env("FREEFALL_OCR_ASSIST", if self.settings.ocr_assist { "1" } else { "0" });
        if self.settings.wake_word_active() {
            cmd.env("FREEFALL_WAKE_WORD", "1");
            let phrase = self.settings.wake_phrase.trim();
            if phrase.is_empty() {
                cmd.env_remove("FREEFALL_WAKE_PHRASE");
            } else {
                cmd.env("FREEFALL_WAKE_PHRASE", phrase);
            }
        } else {
            cmd.env_remove("FREEFALL_WAKE_WORD");
            cmd.env_remove("FREEFALL_WAKE_PHRASE");
        }
        let grounding = self.settings.grounding_model.trim();
        if grounding.is_empty() {
            cmd.env_remove("FREEFALL_POINTER");
            cmd.env_remove("FREEFALL_POINTER_REFINE");
        } else {
            cmd.env("FREEFALL_POINTER", format!("grounding:local:{grounding}"));
            cmd.env(
                "FREEFALL_POINTER_REFINE",
                if self.settings.grounding_refine { "1" } else { "0" },
            );
        }
        if let Some(dir) = python.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) {
            // A checkout's root, so a relative config path works as from a terminal.
            if !bundled {
                cmd.current_dir(dir);
            }
        }
        match cmd.spawn() {
            Ok(mut child) => {
                if let Some(stdin) = child.stdin.as_mut()
                    && let Err(e) = writeln!(stdin, "{token}").and_then(|()| stdin.flush())
                {
                    drop(child.stdin.take());
                    let _ = child.kill();
                    let _ = child.wait();
                    for (_, mut v) in keys {
                        win32::zero_string(&mut v);
                    }
                    win32::zero_string(&mut token);
                    self.brain_failed = true;
                    self.model.brain_note = Some(format!("The brain did not accept its owner token: {e}"));
                    return false;
                }
                self.brain = Some(child);
                self.brain_started = Some(Instant::now());
                self.brain_fingerprint = Some(self.wanted_fingerprint());
                self.brain_bundled = bundled;
                self.brain_port = port;
                self.zero_brain_secrets();
                self.brain_secrets = keys.into_iter().map(|(_, v)| v).filter(|v| !v.is_empty()).collect();
                self.brain_secrets.push(token.clone());
                self.brain_token = Some(token);
                true
            }
            Err(e) => {
                for (_, mut v) in keys {
                    win32::zero_string(&mut v);
                }
                win32::zero_string(&mut token);
                self.brain_failed = true;
                self.model.brain_note = Some(format!("The brain did not start: {e}"));
                false
            }
        }
    }

    fn zero_brain_secrets(&mut self) {
        for mut s in self.brain_secrets.drain(..) {
            win32::zero_string(&mut s);
        }
        if let Some(mut tok) = self.brain_token.take() {
            win32::zero_string(&mut tok);
        }
    }

    /// Close the brain's stdin immediately so it begins graceful cleanup in parallel
    /// with the rest of app shutdown; pair with [`Self::finish_stop_brain`].
    pub(super) fn begin_stop_brain(&mut self) -> Option<(std::process::Child, Instant)> {
        self.brain_started = None;
        self.brain_fingerprint = None;
        self.zero_brain_secrets();
        let mut child = self.brain.take()?;
        drop(child.stdin.take());
        Some((child, Instant::now()))
    }

    pub(super) fn finish_stop_brain(mut child: std::process::Child, closed_at: Instant, grace: Duration) {
        let deadline = closed_at + grace;
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        if matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
            let kill_deadline = Instant::now() + Duration::from_millis(500);
            while matches!(child.try_wait(), Ok(None)) && Instant::now() < kill_deadline {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    }

    pub(super) fn stop_brain(&mut self) {
        if let Some((child, closed_at)) = self.begin_stop_brain() {
            // Closing stdin lets the brain exit through its cleanup and delete
            // ~/.freefall/control-<port>.json (#1476); kill only if it hangs,
            // and bound the wait so quit never blocks indefinitely (#1559).
            Self::finish_stop_brain(child, closed_at, Duration::from_secs(2));
        }
    }

    /// Where a session goes and with which owner token. The brain the app
    /// started: its literal address and its token, and it must prove the
    /// token back. With "Start the brain automatically" on, no other program
    /// on that port gets a session (as on the Mac); a brain the user runs on
    /// purpose works with it off. `checking`: a connection check, which may
    /// go on to start the brain when nothing answers.
    pub(super) fn brain_connection(&self, checking: bool) -> Result<(String, Option<String>), String> {
        if self.brain.is_some()
            && let Some(token) = &self.brain_token
            && let Some(url) = brain::own_brain_url(&self.settings.brain)
        {
            return Ok((url, Some(token.clone())));
        }
        if self.settings.start_brain
            && let Some((host, port)) = brain::local_endpoint(&self.settings.brain)
        {
            if super::listening(&host, port) {
                return Err(brain::foreign_listener_note(port));
            }
            if !checking {
                return Err(brain::OWN_BRAIN_MISSING.into());
            }
        }
        Ok((self.settings.brain.clone(), None))
    }

    /// Called now and then: did the brain the app started stop? Then say
    /// why, from the end of its log, in one sentence.
    pub(super) fn poll_brain(&mut self) {
        let Some(child) = self.brain.as_mut() else {
            return;
        };
        if !matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        self.brain = None;
        self.brain_started = None;
        self.brain_fingerprint = None;
        self.brain_failed = true;
        let tail = read_tail(&Self::log_path(), 4096);
        let why = brain::explain(&tail, self.brain_port, self.brain_bundled);
        self.model.brain_note = Some(brain::redact(&why, &self.brain_secrets));
        self.brain_why = self.model.brain_note.clone();
        self.zero_brain_secrets();
        self.model.status = Status::Unreachable;
        if self.demo == Demo::Running {
            self.demo = Demo::Failed(self.model.brain_note.clone().unwrap_or_default());
        } else if self.settings.auto_reconnect_brain
            && self.settings.start_brain
            && let Some(delay) = self.watchdog.note_failure(self.now())
        {
            self.model.brain_note = Some(format!(
                "Local brain stopped unexpectedly; auto-restarting in {:.0} s\u{2026}",
                delay.ceil()
            ));
        }
        self.relayout_pages();
        self.relayout();
    }

    /// What Settings says under the brain: why it is not there, or that it
    /// is one the app did not start (keys saved here do not reach it).
    pub(super) fn brain_facts_note(&self) -> Option<String> {
        if self.model.status == Status::Connected {
            if self.brain.is_none() {
                let p = brain::provider(&self.settings.provider);
                let saved = p.key_account.is_some_and(|a| self.key_saved(a));
                return Some(brain::external_brain_note(&self.settings.brain, p.name, saved));
            }
            return None;
        }
        self.model.brain_note.clone()
    }

    /// Before a task: if the app is starting the brain, the task thread
    /// waits for it to listen (up to 45 s). Starts it first when nothing
    /// answers and the app may.
    pub(super) fn brain_to_wait_for(&mut self) -> Option<(String, u16)> {
        let endpoint = brain::local_endpoint(&self.settings.brain)?;
        if self.model.status == Status::Connected || (self.brain.is_none() && super::listening(&endpoint.0, endpoint.1))
        {
            // Up already (maybe one someone else started): nothing to start or wait for.
            return None;
        }
        if self.brain.is_none() && self.settings.start_brain {
            self.brain_failed = false;
            self.start_brain();
        }
        self.brain.is_some().then_some(endpoint)
    }
}

fn read_tail(p: &std::path::Path, n: u64) -> String {
    let Ok(mut f) = std::fs::File::open(p) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(SeekFrom::Start(len.saturating_sub(n)));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}
