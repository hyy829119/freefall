//! The app's model, key and brain setup, as the macOS app does it: the
//! first-run window, Settings > Models, keys in Credential Manager (checked
//! before saving on the first-run page), the disclosure for the selected
//! model, and the brain the app starts with that model and its keys.

use std::io::{Read, Seek, SeekFrom};
use std::process::Stdio;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use freefall_client_core::protocol::Mode;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, ClientToScreen, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, GetDC, HDC,
    InvalidateRect, OUT_DEFAULT_PRECIS, ReleaseDC, SelectObject, SetBkColor, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, SetFocus, VK_ESCAPE, VK_RETURN, VK_SHIFT, VK_TAB};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use super::{APP, App, EM_SETSEL, Page, PageKind, WM_APP_EVENT};
use crate::ui::draw::{FieldId, Hit, Input, Setting};
use crate::ui::keycheck::{self, Draft, Phase, Verdict};
use crate::ui::model::Status;
use crate::ui::onboarding::{self, Demo, Flow, Guide, Step};
use crate::ui::{brain, choice, disclosure};
use crate::win::gui::render::wide;
use crate::win::gui::{keys, net, system};

/// Enter in a text field: wParam is the field.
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

fn custom_drafts_mut(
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

fn zero_string(s: &mut String) {
    // SAFETY: volatile zeroing of our own UTF-8 buffer before clearing.
    unsafe {
        for b in s.as_bytes_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    s.clear();
}

fn field_id(n: usize) -> FieldId {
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

fn field_index(id: FieldId) -> usize {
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
        let p = brain::provider(name);
        if p.name == self.settings.provider {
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
            if let Some(idx) = key_idx {
                pg.settings.key_account = idx;
                pg.settings.draft.clear();
            }
            let (url_d, alias_d, model_d, err) = custom_drafts_mut(pg);
            *url_d = None;
            *alias_d = None;
            *model_d = None;
            *err = None;
        }
        self.brain_settings_changed();
    }

    pub(super) fn commit_model(&mut self, i: usize, text: &str) {
        if brain::is_custom_provider(&self.settings.provider) {
            if self.apply_custom_model_name(i, text) {
                self.brain_settings_changed();
            }
            return;
        }
        let t = text.trim();
        let m = if t.is_empty() {
            brain::provider(&self.settings.provider).default_model.to_string()
        } else {
            t.to_string()
        };
        if m != self.settings.model {
            self.settings.model = m;
            self.store.save_settings(&self.settings);
            self.brain_settings_changed();
        }
    }

    pub(super) fn commit_brain_url(&mut self, text: &str) {
        let t = text.trim();
        if t.is_empty() || t == self.settings.brain {
            return;
        }
        self.settings.brain = t.to_string();
        self.store.save_settings(&self.settings);
        // A brain the app started serves the old address: stop it and drop any old session.
        self.reset_session();
        self.stop_brain();
        self.brain_failed = false;
        self.check_brain();
    }

    /// A key was saved for `account`. On the Demo model this selects that
    /// key's provider; a brain the app started picks the key up.
    pub(super) fn key_was_saved(&mut self, account: &str) {
        self.refresh_keys();
        if let Some(name) = choice::provider_after_saving_key(&self.settings.provider, account) {
            self.settings.provider = name.to_string();
            self.settings.model = if brain::is_custom_provider(name) {
                self.settings.custom_model_name.clone()
            } else {
                brain::provider(name).default_model.to_string()
            };
            self.store.save_settings(&self.settings);
        }
        self.brain_settings_changed();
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

    fn brain_keys(&self) -> Vec<(String, String)> {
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

    fn wanted_fingerprint(&self) -> u64 {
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
        if self.settings.wake_word_enabled {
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
        brain::fingerprint(&brain::spec(&self.settings.provider, &self.settings.model), &keys)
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
        let token = match freefall_client_core::owner::random_hex() {
            Ok(t) => t,
            Err(e) => {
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
        if self.settings.wake_word_enabled {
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
                    self.brain_failed = true;
                    self.model.brain_note = Some(format!("The brain did not accept its owner token: {e}"));
                    return false;
                }
                self.brain = Some(child);
                self.brain_started = Some(Instant::now());
                self.brain_fingerprint = Some(self.wanted_fingerprint());
                self.brain_bundled = bundled;
                self.brain_port = port;
                self.brain_secrets = keys.into_iter().map(|(_, v)| v).filter(|v| !v.is_empty()).collect();
                self.brain_secrets.push(token.clone());
                self.brain_token = Some(token);
                true
            }
            Err(e) => {
                self.brain_failed = true;
                self.model.brain_note = Some(format!("The brain did not start: {e}"));
                false
            }
        }
    }

    /// Close the brain's stdin immediately so it begins graceful cleanup in parallel
    /// with the rest of app shutdown; pair with [`Self::finish_stop_brain`].
    pub(super) fn begin_stop_brain(&mut self) -> Option<(std::process::Child, Instant)> {
        self.brain_started = None;
        self.brain_fingerprint = None;
        self.brain_secrets.clear();
        self.brain_token = None;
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
        self.brain_token = None;
        self.brain_failed = true;
        let tail = read_tail(&Self::log_path(), 4096);
        let why = brain::explain(&tail, self.brain_port, self.brain_bundled);
        self.model.brain_note = Some(brain::redact(&why, &self.brain_secrets));
        self.brain_why = self.model.brain_note.clone();
        self.brain_secrets.clear();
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

    // ---- key checks (first-run page) ----

    pub(super) fn check_key(&mut self, i: usize, sender: Sender<KeyChecked>) {
        let provider = self.settings.provider.clone();
        if brain::is_custom_provider(&provider) && self.flush_custom_model_fields(i) {
            self.brain_settings_changed();
        }
        let st = &mut self.pages[i].setup;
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
            let base = custom_base
                .clone()
                .or_else(|| keycheck::vendor(&provider).and_then(|v| disclosure::base_url(v, &env, config.as_deref())));
            let cleartext =
                custom_allow_http || std::env::var("FREEFALL_ALLOW_CLEARTEXT_BASE_URL").is_ok_and(|v| v == "1");
            let verdict = keycheck::check(&provider, &key, base.as_deref(), cleartext, net::status);
            let _ = sender.send((provider, key, custom_base, verdict));
            // SAFETY: wakes the UI thread; the window outlives the check.
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        });
    }

    pub(super) fn key_checked(&mut self, (provider, mut key, checked_base, verdict): KeyChecked) {
        let Some(i) = self.pages.iter().position(|p| p.kind == PageKind::Onboarding) else {
            zero_string(&mut key);
            return;
        };
        let current_custom_base = (brain::is_custom_provider(&provider)
            && !self.settings.custom_model_url.trim().is_empty())
        .then(|| self.settings.effective_custom_url());
        let st = &self.pages[i].setup;
        let stale = self.settings.provider != provider
            || st.draft.value.trim() != key
            || (brain::is_custom_provider(&provider) && current_custom_base != checked_base);
        zero_string(&mut key);
        if stale {
            return; // changed meanwhile
        }
        self.pages[i].setup.check = Phase::Done(verdict);
        if verdict.saves() {
            self.save_setup_key(i);
        }
    }

    pub(super) fn save_setup_key(&mut self, i: usize) {
        let Some(account) = brain::provider(&self.settings.provider).key_account else {
            return;
        };
        if self.pages[i].setup.draft.save(|v| keys::save(account, v)) {
            self.clear_field(i, FieldId::Key);
            self.key_was_saved(account);
        }
    }

    pub(super) fn save_settings_key(&mut self, i: usize) {
        if brain::is_custom_provider(&self.settings.provider) {
            let _ = self.flush_custom_model_fields(i);
        }
        let accounts = brain::key_accounts();
        let account = accounts[self.pages[i].settings.key_account.min(accounts.len() - 1)];
        if self.pages[i].settings.draft.save(|v| keys::save(account, v)) {
            self.clear_field(i, FieldId::Key);
            self.key_was_saved(account);
        }
    }

    fn apply_voice_stt_url(&mut self, i: usize, text: &str) -> bool {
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

    fn apply_voice_stt_model(&mut self, i: usize, text: &str) -> bool {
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

    fn apply_live_url(&mut self, i: usize, text: &str) -> bool {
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

    fn apply_live_model(&mut self, i: usize, text: &str) -> bool {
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

    fn apply_custom_model_url(&mut self, i: usize, text: &str) -> bool {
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

    fn apply_custom_model_alias(&mut self, i: usize, text: &str) -> bool {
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

    fn apply_custom_model_name(&mut self, i: usize, text: &str) -> bool {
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
        let accounts = brain::key_accounts();
        let account = accounts[self.pages[i].settings.key_account.min(accounts.len() - 1)];
        let _ = keys::delete(account);
        if let Some(pg) = self.pages.get_mut(i) {
            pg.settings.draft.clear();
        }
        self.clear_field(i, FieldId::Key);
        self.refresh_keys();
        self.brain_settings_changed();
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

    fn remember_step(&mut self) {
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
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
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
            &self.settings.model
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
    fn move_flow(&mut self, i: usize, change: impl FnOnce(&mut Flow, bool) -> bool) {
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

    fn finish_onboarding(&mut self, i: usize) {
        self.settings.onboarded = true;
        self.settings.onboarding_step = None;
        self.store.save_settings(&self.settings);
        let hwnd = self.pages[i].hwnd;
        self.close_page(i);
        // SAFETY: our own window.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        self.show_popover();
    }

    pub(super) fn onboarding_click(&mut self, i: usize, hit: Hit) {
        if brain::is_custom_provider(&self.settings.provider)
            && matches!(
                hit,
                Hit::ModelCard(_)
                    | Hit::Provider(_)
                    | Hit::UseDemo
                    | Hit::SaveUnchecked
                    | Hit::Primary
                    | Hit::Back
                    | Hit::Skip
            )
            && self.flush_custom_model_fields(i)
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
                self.settings.voice_engine = if openai {
                    crate::ui::store::VoiceEngine::OpenAI
                } else {
                    crate::ui::store::VoiceEngine::System
                };
                self.settings.voice_name.clear();
                self.store.save_settings(&self.settings);
                self.refresh_disclosure();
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
    fn run_demo(&mut self, i: usize) {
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
                let flushed = brain::is_custom_provider(&self.settings.provider) && self.flush_custom_model_fields(i);
                let names: Vec<&str> = brain::PROVIDERS.iter().map(|p| p.name).collect();
                let current = names.iter().position(|n| *n == self.settings.provider);
                if let Some(n) = self.popup(i, hit, &names, current)
                    && let Some(&name) = names.get(n)
                {
                    if name != self.settings.provider {
                        self.choose_provider(name);
                    } else if flushed {
                        self.brain_settings_changed();
                    }
                } else if flushed {
                    self.brain_settings_changed();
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
            let _ = PostMessageW(Some(self.popover), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            (cmd.0 as usize).checked_sub(100).filter(|n| *n < items.len())
        }
    }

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
                    zero_string(&mut f.pushed);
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
                        zero_string(&mut f.pushed);
                    }
                    f.pushed = inp.value.clone();
                }
                let _ = InvalidateRect(Some(f.hwnd), None, true);
            }
        }
    }

    pub(super) fn field_text(&self, i: usize, id: FieldId) -> Option<String> {
        let f = self.pages[i].fields.iter().find(|f| f.id == id)?;
        let mut buf = vec![0u16; 4096];
        // SAFETY: reads our own control into a local buffer.
        let n = unsafe { GetWindowTextW(f.hwnd, &mut buf) }.max(0) as usize;
        Some(String::from_utf16_lossy(&buf[..n]))
    }

    pub(super) fn clear_field(&mut self, i: usize, id: FieldId) {
        if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == id) {
            // SAFETY: our own control.
            unsafe {
                let _ = SetWindowTextW(f.hwnd, w!(""));
            }
            if matches!(id, FieldId::Key | FieldId::VoiceSttKey | FieldId::LiveKey) {
                zero_string(&mut f.pushed);
            } else {
                f.pushed.clear();
            }
        }
    }

    pub(super) fn focus_field(&self, i: usize, id: FieldId) {
        if let Some(f) = self.pages.get(i).and_then(|p| p.fields.iter().find(|f| f.id == id)) {
            // SAFETY: our own control.
            unsafe {
                let _ = SetFocus(Some(f.hwnd));
            }
        }
    }

    /// A field's text changed (EN_CHANGE): keys, notes, and history search update live.
    pub(super) fn field_changed(&mut self, i: usize, id: FieldId) {
        let text = self.field_text(i, id).unwrap_or_default();
        match id {
            FieldId::Key => {
                if let Some(f) = self.pages[i].fields.iter_mut().find(|f| f.id == FieldId::Key) {
                    zero_string(&mut f.pushed);
                    f.pushed = text.clone();
                }
                let needs_layout = {
                    let pg = &mut self.pages[i];
                    match pg.kind {
                        PageKind::Onboarding => {
                            let was_ready = pg.setup.draft.can_save();
                            let had_fail = pg.setup.draft.save_failed;
                            let had_done = pg.setup.check != Phase::Idle && pg.setup.check != Phase::Checking;
                            zero_string(&mut pg.setup.draft.value);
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
                            zero_string(&mut pg.settings.draft.value);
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
                    zero_string(&mut f.pushed);
                    f.pushed = text.clone();
                }
                let was_ready = self.pages[i].settings.voice_key_draft.can_save();
                let had_fail = self.pages[i].settings.voice_key_draft.save_failed;
                zero_string(&mut self.pages[i].settings.voice_key_draft.value);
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
                    zero_string(&mut f.pushed);
                    f.pushed = text.clone();
                }
                let was_ready = self.pages[i].settings.live_key_draft.can_save();
                let had_fail = self.pages[i].settings.live_key_draft.save_failed;
                zero_string(&mut self.pages[i].settings.live_key_draft.value);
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
            _ => {}
        }
    }

    /// Enter in a field, or the field lost the focus: apply it.
    pub(super) fn field_done(&mut self, i: usize, id: FieldId, enter: bool) {
        let text = self.field_text(i, id).unwrap_or_default();
        match id {
            FieldId::Model => self.commit_model(i, &text),
            FieldId::BrainUrl => self.commit_brain_url(&text),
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
            // SAFETY: a brush kept for the app's life.
            .or_insert_with(|| unsafe { CreateSolidBrush(COLORREF(key)) });
        // SAFETY: colours for our field's DC.
        unsafe {
            SetTextColor(hdc, COLORREF(ink.colorref()));
            SetBkColor(hdc, COLORREF(key));
        }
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
                zero_string(&mut f.pushed);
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
            // SAFETY: brushes this app made.
            unsafe {
                let _ = DeleteObject(b.into());
            }
        }
    }

    /// A placeholder for a field, for its paint handler.
    fn placeholder(&self, hwnd: HWND) -> Option<(String, crate::ui::theme::Rgba)> {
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
                    // SAFETY: hide our own window.
                    unsafe {
                        let _ = ShowWindow(self.companion.hwnd, SW_HIDE);
                    }
                }
            }
            Setting::TopBar => {
                self.settings.show_top_bar = !self.settings.show_top_bar;
                self.top_bar.dirty = true;
                if !self.settings.show_top_bar {
                    self.top_bar.visible = false;
                    // SAFETY: hide our own floating control bar.
                    unsafe {
                        let _ = ShowWindow(self.top_bar.hwnd, SW_HIDE);
                    }
                }
            }
            Setting::FollowPointer => self.settings.follow_pointer = !self.settings.follow_pointer,
            Setting::SmoothPointer => {
                self.settings.smooth_pointer = !self.settings.smooth_pointer;
                self.smooth_pointer_flag
                    .store(self.settings.smooth_pointer, std::sync::atomic::Ordering::Relaxed);
            }
            Setting::StartBrain => {
                self.settings.start_brain = !self.settings.start_brain;
                self.brain_failed = false;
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
                self.set_drawing_paused(!self.settings.drawing_on);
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
                self.restart_active_mic_if_needed();
                return;
            }
            Setting::WakeWordEnabled => {
                self.settings.wake_word_enabled = !self.settings.wake_word_enabled;
                self.store.save_settings(&self.settings);
                self.brain_settings_changed();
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
                self.refresh_disclosure();
            }
            Setting::VoiceOn => {
                self.settings.voice_on = !self.settings.voice_on;
                if !self.settings.voice_on {
                    self.stop_speech();
                }
            }
            Setting::UpdateDaily => self.settings.update_daily = !self.settings.update_daily,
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
                self.settings.adaptive_reasoning = !self.settings.adaptive_reasoning;
                self.store.save_settings(&self.settings);
                self.brain_settings_changed();
                return;
            }
            Setting::GroundingRefine => {
                self.settings.grounding_refine = !self.settings.grounding_refine;
                self.store.save_settings(&self.settings);
                if !self.settings.grounding_model.trim().is_empty() {
                    self.brain_settings_changed();
                }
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

/// The client height of a window in DIPs.
fn client_height(hwnd: HWND, scale: f32) -> Option<f32> {
    let mut r = RECT::default();
    // SAFETY: plain query on our own window.
    unsafe { GetClientRect(hwnd, &mut r).ok()? };
    (r.bottom > 0).then(|| r.bottom as f32 / scale)
}

/// The last `n` bytes of a file, as text.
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
                    let _ = SetFocus(Some(next));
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
