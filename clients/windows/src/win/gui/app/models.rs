//! Local speech models, optional local grounding models (llama-server/GGUF), app notes, and updates.

use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

use windows::Win32::Foundation::HWND;

use super::session::BgMsg;
use super::{App, WM_APP_EVENT};
use crate::ui::app_notes;
use crate::ui::brain::{self, LOCAL_SPEECH_MODELS};
use crate::ui::draw::FieldId;
use crate::ui::grounding_models::LOCAL_GROUNDING_MODELS;
use crate::win::gui::{system, win32};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

/// Scrub inherited API keys and owner tokens from non-model helper subprocesses.
pub(super) fn scrub_helper_env(cmd: &mut Command) {
    for account in brain::key_accounts() {
        cmd.env_remove(account);
    }
    cmd.env_remove(brain::VOICE_STT_KEY_ACCOUNT)
        .env_remove(brain::LIVE_API_KEY_ACCOUNT)
        .env_remove(freefall_client_core::owner::OWNER_TOKEN_ENV)
        .env_remove("FREEFALL_APP_KEYS");
}

impl App {
    // ---- Speech Models, App Notes & Updates (brain CLI off UI thread) ----

    pub(super) fn brain_python(&self) -> Option<(std::path::PathBuf, Vec<&'static str>)> {
        let (py, flags, _) = std::env::current_exe().ok().and_then(|e| system::brain_command(&e))?;
        Some((py, flags))
    }

    pub(super) fn refresh_speech_models(&mut self) {
        self.speech_install.begin_refresh();
        self.speech_status_gen = self.speech_status_gen.wrapping_add(1);
        let epoch = self.speech_status_gen;
        let Some((py, flags)) = self.brain_python() else {
            self.speech_install.mark_no_brain();
            return;
        };
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let mut cmd = Command::new(&py);
            cmd.args(&flags)
                .args(["-m", "freefall.cli", "speech-model", "status", "--all-runtimes"])
                .creation_flags(CREATE_NO_WINDOW);
            scrub_helper_env(&mut cmd);
            let out = cmd.output();
            let ok = match out {
                Ok(o) => {
                    let success = o.status.success();
                    for line in String::from_utf8_lossy(&o.stdout).lines() {
                        let _ = tx.send(BgMsg::SpeechStatus {
                            epoch,
                            line: line.to_string(),
                        });
                    }
                    success
                }
                Err(_) => false,
            };
            let _ = tx.send(BgMsg::SpeechStatusDone { epoch, ok });
            win32::post_raw(hwnd, WM_APP_EVENT);
        });
    }

    pub(super) fn install_speech_model(&mut self, idx: usize) {
        let Some(sm) = LOCAL_SPEECH_MODELS.get(idx) else { return };
        if !self.speech_install.begin(sm.id) {
            return;
        }
        let id = sm.id.to_string();
        self.spawn_speech_worker(vec![
            "-m".into(),
            "freefall.cli".into(),
            "speech-model".into(),
            "install".into(),
            id,
        ]);
    }

    pub(super) fn pick_speech_model_import(&mut self, page_idx: usize, idx: usize) {
        let Some(sm) = LOCAL_SPEECH_MODELS.get(idx) else { return };
        if self.speech_picking || !self.speech_install.can_install(sm.id) {
            return;
        }
        self.speech_picking = true;
        let owner_raw = self.pages.get(page_idx).map(|p| p.hwnd).unwrap_or(self.popover).0 as isize;
        let popover_raw = self.popover.0 as isize;
        let title = crate::ui::i18n::tr("Choose speech model folder").into_owned();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let path = system::pick_folder(HWND(owner_raw as *mut _), &title);
            let _ = tx.send(BgMsg::SpeechImportPicked { idx, path });
            // SAFETY: wakes UI thread on our own window.
            win32::post_raw(popover_raw, WM_APP_EVENT);
        });
    }

    pub(super) fn start_speech_import(&mut self, idx: usize, source: std::path::PathBuf) {
        let Some(sm) = LOCAL_SPEECH_MODELS.get(idx) else { return };
        if !self.speech_install.begin_import(sm.id) {
            return;
        }
        let id = sm.id.to_string();
        self.spawn_speech_worker(vec![
            "-m".into(),
            "freefall.cli".into(),
            "speech-model".into(),
            "import".into(),
            id,
            "--from".into(),
            source.to_string_lossy().into_owned(),
        ]);
    }

    pub(super) fn spawn_speech_worker(&mut self, args: Vec<String>) {
        let Some((py, flags)) = self.brain_python() else {
            self.speech_install.cancel();
            return;
        };
        self.speech_job_id = self.speech_job_id.wrapping_add(1);
        let job_id = self.speech_job_id;
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        let mut cmd = Command::new(&py);
        cmd.args(&flags)
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        scrub_helper_env(&mut cmd);
        let child = cmd.spawn();
        match child {
            Ok(mut ch) => {
                let stdout = ch.stdout.take();
                self.speech_child = Some(ch);
                std::thread::spawn(move || {
                    if let Some(out) = stdout {
                        let mut reader = BufReader::new(out);
                        let mut buf = Vec::new();
                        loop {
                            buf.clear();
                            match reader.read_until(b'\n', &mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let line = String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n']).to_string();
                                    let _ = tx.send(BgMsg::SpeechInstallLine { job_id, line });
                                    // SAFETY: wakes UI thread on our own window.
                                    win32::post_raw(hwnd, WM_APP_EVENT);
                                }
                            }
                        }
                    }
                    let _ = tx.send(BgMsg::SpeechInstallEnded { job_id });
                    // SAFETY: wakes UI thread on our own window.
                    win32::post_raw(hwnd, WM_APP_EVENT);
                });
            }
            Err(_) => {
                self.speech_install.cancel();
            }
        }
    }

    /// Terminate any active speech model download/import during app shutdown without spawning a refresh.
    pub(super) fn stop_speech_download(&mut self) {
        self.speech_job_id = self.speech_job_id.wrapping_add(1);
        if let Some(mut ch) = self.speech_child.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        self.speech_install.cancel();
    }

    pub(super) fn cancel_speech_download(&mut self) {
        self.stop_speech_download();
        self.refresh_speech_models();
    }

    pub(super) fn remove_speech_model(&mut self, idx: usize) {
        let Some(sm) = LOCAL_SPEECH_MODELS.get(idx) else { return };
        if !self.speech_install.begin_remove(sm.id) {
            return;
        }
        let Some((py, flags)) = self.brain_python() else {
            self.speech_install
                .remove_failed(sm.id, "Freefall brain runtime not found.".into());
            return;
        };
        let id = sm.id.to_string();
        // If the brain we started currently uses this model, switch away and stop it
        // BEFORE deleting files so Windows releases open ONNX / worker file handles.
        let mut restart_brain = false;
        if self.settings.speech_model == id {
            if self.model.local_live {
                self.set_live(false);
            }
            self.stop_mic_test_if_recording();
            let fallback = self
                .speech_install
                .installed()
                .into_iter()
                .find(|other| *other != id.as_str())
                .unwrap_or_default()
                .to_string();
            self.settings.speech_model = fallback;
            self.store.save_settings(&self.settings);
            self.refresh_disclosure();
            if self.brain.is_some() {
                self.reset_session();
                self.stop_brain();
                restart_brain = true;
            }
        }
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let mut cmd = Command::new(&py);
            cmd.args(&flags)
                .args(["-m", "freefall.cli", "speech-model", "remove", &id])
                .creation_flags(CREATE_NO_WINDOW);
            scrub_helper_env(&mut cmd);
            let res = cmd.output();
            let error = match res {
                Ok(o) if o.status.success() => None,
                Ok(o) => {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let msg = stdout
                        .lines()
                        .find_map(|l| l.trim().strip_prefix("error "))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Could not remove the speech model.")
                        .to_string();
                    Some(msg)
                }
                Err(e) => Some(e.to_string()),
            };
            let _ = tx.send(BgMsg::SpeechRemoved {
                id,
                error,
                restart_brain,
            });
            win32::post_raw(hwnd, WM_APP_EVENT);
        });
    }

    pub(super) fn setup_qwen_asr_runtime(&mut self) {
        if !self.speech_install.begin_qwen_setup() {
            return;
        }
        let Some(script) = system::qwen_asr_setup_script() else {
            self.speech_install
                .finish_qwen_setup(false, Some("Could not prepare the Qwen3-ASR setup script.".into()));
            return;
        };
        let base_python = self.brain_python().map(|(py, _)| py);
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let ps_exe = system::powershell_exe_path();
            let mut cmd = Command::new(&ps_exe);
            cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(script.path())
                .creation_flags(CREATE_NEW_CONSOLE);
            if let Some(ref py) = base_python {
                cmd.arg("-BasePython").arg(py);
            }
            // Never pass Freefall API keys or owner tokens into the external package installer window.
            scrub_helper_env(&mut cmd);
            cmd.env_remove("HF_TOKEN").env_remove("HUGGING_FACE_HUB_TOKEN");
            let (ok, error) = match cmd.status() {
                Ok(st) if st.success() => (true, None),
                Ok(_) => (false, Some("Qwen3-ASR runtime setup did not finish.".into())),
                Err(_) => (false, Some("Could not launch PowerShell for Qwen3-ASR setup.".into())),
            };
            // Release read-share lock and delete the temporary embedded script after exit.
            drop(script);
            let _ = tx.send(BgMsg::QwenSetupEnded { ok, error });
            // SAFETY: wakes UI thread on our own window.
            win32::post_raw(hwnd, WM_APP_EVENT);
        });
    }

    // ---- Optional Local Visual Grounding Models (GGUF + llama-server) ----

    pub(super) fn refresh_grounding_models(&mut self) {
        self.grounding_install.begin_refresh();
        self.grounding_status_gen = self.grounding_status_gen.wrapping_add(1);
        let epoch = self.grounding_status_gen;
        let Some((py, flags)) = self.brain_python() else {
            self.grounding_install.mark_no_brain();
            return;
        };
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let mut cmd = Command::new(&py);
            cmd.args(&flags)
                .args(["-m", "freefall.cli", "grounding-model", "status"])
                .creation_flags(CREATE_NO_WINDOW);
            scrub_helper_env(&mut cmd);
            let out = cmd.output();
            let ok = match out {
                Ok(o) => {
                    let success = o.status.success();
                    for line in String::from_utf8_lossy(&o.stdout).lines() {
                        let _ = tx.send(BgMsg::GroundingStatus {
                            epoch,
                            line: line.to_string(),
                        });
                    }
                    success
                }
                Err(_) => false,
            };
            let _ = tx.send(BgMsg::GroundingStatusDone { epoch, ok });
            // SAFETY: wakes UI thread on our own window.
            win32::post_raw(hwnd, WM_APP_EVENT);
        });
    }

    pub(super) fn install_grounding_model(&mut self, idx: usize) {
        let Some(gm) = LOCAL_GROUNDING_MODELS.get(idx) else {
            return;
        };
        if !self.grounding_install.begin_download(gm.id) {
            return;
        }
        let id = gm.id.to_string();
        self.spawn_grounding_worker(vec![
            "-m".into(),
            "freefall.cli".into(),
            "grounding-model".into(),
            "install".into(),
            id,
        ]);
    }

    pub(super) fn pick_grounding_model_import(&mut self, page_idx: usize, idx: usize) {
        let Some(gm) = LOCAL_GROUNDING_MODELS.get(idx) else {
            return;
        };
        if self.grounding_picking || !self.grounding_install.can_install(gm.id) {
            return;
        }
        self.grounding_picking = true;
        let owner_raw = self.pages.get(page_idx).map(|p| p.hwnd).unwrap_or(self.popover).0 as isize;
        let popover_raw = self.popover.0 as isize;
        let title = crate::ui::i18n::tr("Choose grounding model folder").into_owned();
        let tx = self.bg_tx.clone();
        std::thread::spawn(move || {
            let path = system::pick_folder(HWND(owner_raw as *mut _), &title);
            let _ = tx.send(BgMsg::GroundingImportPicked { idx, path });
            // SAFETY: wakes UI thread on our own window.
            win32::post_raw(popover_raw, WM_APP_EVENT);
        });
    }

    pub(super) fn start_grounding_import(&mut self, idx: usize, source: std::path::PathBuf) {
        let Some(gm) = LOCAL_GROUNDING_MODELS.get(idx) else {
            return;
        };
        if !self.grounding_install.begin_import(gm.id) {
            return;
        }
        let id = gm.id.to_string();
        self.spawn_grounding_worker(vec![
            "-m".into(),
            "freefall.cli".into(),
            "grounding-model".into(),
            "import".into(),
            id,
            "--from".into(),
            source.to_string_lossy().into_owned(),
        ]);
    }

    pub(super) fn spawn_grounding_worker(&mut self, args: Vec<String>) {
        let Some((py, flags)) = self.brain_python() else {
            self.grounding_install
                .fail_working("Freefall brain runtime not found.".into());
            return;
        };
        self.grounding_job_id = self.grounding_job_id.wrapping_add(1);
        let job_id = self.grounding_job_id;
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        let mut cmd = Command::new(&py);
        cmd.args(&flags)
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        scrub_helper_env(&mut cmd);
        let child = cmd.spawn();
        match child {
            Ok(mut ch) => {
                let stdout = ch.stdout.take();
                self.grounding_child = Some(ch);
                std::thread::spawn(move || {
                    if let Some(out) = stdout {
                        let mut reader = BufReader::new(out);
                        let mut buf = Vec::new();
                        loop {
                            buf.clear();
                            match reader.read_until(b'\n', &mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let line = String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n']).to_string();
                                    let _ = tx.send(BgMsg::GroundingInstallLine { job_id, line });
                                    // SAFETY: wakes UI thread on our own window.
                                    win32::post_raw(hwnd, WM_APP_EVENT);
                                }
                            }
                        }
                    }
                    let _ = tx.send(BgMsg::GroundingInstallEnded { job_id });
                    // SAFETY: wakes UI thread on our own window.
                    win32::post_raw(hwnd, WM_APP_EVENT);
                });
            }
            Err(_) => {
                self.grounding_install
                    .fail_working("Could not start grounding model download.".into());
            }
        }
    }

    /// Terminate any active grounding model download/import during app shutdown without spawning a refresh.
    pub(super) fn stop_grounding_download(&mut self) {
        self.grounding_job_id = self.grounding_job_id.wrapping_add(1);
        if let Some(mut ch) = self.grounding_child.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        self.grounding_install.cancel();
    }

    pub(super) fn cancel_grounding_download(&mut self) {
        self.stop_grounding_download();
        self.refresh_grounding_models();
    }

    pub(super) fn remove_grounding_model(&mut self, idx: usize) {
        let Some(gm) = LOCAL_GROUNDING_MODELS.get(idx) else {
            return;
        };
        if !self.grounding_install.begin_remove(gm.id) {
            return;
        }
        let Some((py, flags)) = self.brain_python() else {
            self.grounding_install
                .remove_failed(gm.id, "Freefall brain runtime not found.".into());
            return;
        };
        let id = gm.id.to_string();
        let mut restart_brain = false;
        if self.settings.grounding_model.trim().eq_ignore_ascii_case(&id) {
            self.settings.grounding_model.clear();
            self.store.save_settings(&self.settings);
            if self.brain.is_some() {
                // Stop the brain (and its child llama-server) before deleting GGUF weights on Windows.
                self.reset_session();
                self.stop_brain();
                restart_brain = true;
            }
        }
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let mut cmd = Command::new(&py);
            cmd.args(&flags)
                .args(["-m", "freefall.cli", "grounding-model", "remove", &id])
                .creation_flags(CREATE_NO_WINDOW);
            scrub_helper_env(&mut cmd);
            let res = cmd.output();
            let error = match res {
                Ok(o) if o.status.success() => None,
                Ok(o) => {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let msg = stdout
                        .lines()
                        .find_map(|l| l.trim().strip_prefix("error "))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Could not remove the grounding model.")
                        .to_string();
                    Some(msg)
                }
                Err(e) => Some(e.to_string()),
            };
            let _ = tx.send(BgMsg::GroundingRemoved {
                id,
                error,
                restart_brain,
            });
            // SAFETY: wakes UI thread on our own window.
            win32::post_raw(hwnd, WM_APP_EVENT);
        });
    }

    pub(super) fn setup_llama_runtime(&mut self) {
        if !self.grounding_install.begin_setup() {
            return;
        }
        let Some(script) = system::llama_setup_script() else {
            self.grounding_install
                .finish_setup(false, Some("Could not prepare the llama-server setup script.".into()));
            return;
        };
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let ps_exe = system::powershell_exe_path();
            let mut cmd = Command::new(&ps_exe);
            cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(script.path())
                .creation_flags(CREATE_NEW_CONSOLE);
            scrub_helper_env(&mut cmd);
            cmd.env_remove("HF_TOKEN").env_remove("HUGGING_FACE_HUB_TOKEN");
            let (ok, error) = match cmd.status() {
                Ok(st) if st.success() => (true, None),
                Ok(_) => (false, Some("llama-server runtime setup did not finish.".into())),
                Err(_) => (
                    false,
                    Some("Could not launch PowerShell for llama-server setup.".into()),
                ),
            };
            // Release read-share lock and delete the temporary embedded script after exit.
            drop(script);
            let _ = tx.send(BgMsg::LlamaSetupEnded { ok, error });
            // SAFETY: wakes UI thread on our own window.
            win32::post_raw(hwnd, WM_APP_EVENT);
        });
    }

    pub(super) fn refresh_app_notes(&mut self) {
        self.run_notes_cli(app_notes::list_args());
    }

    pub(super) fn add_app_note(&mut self, i: usize) {
        let app = self.pages[i].settings.note_app.trim().to_string();
        let note = self.pages[i].settings.note_draft.trim().to_string();
        if app.is_empty() || note.is_empty() {
            return;
        }
        if self.brain_python().is_none() {
            self.app_notes_error = Some("Freefall brain runtime not found.".into());
            return;
        }
        self.pages[i].settings.note_draft.clear();
        self.clear_field(i, FieldId::AppNote);
        self.run_notes_cli(app_notes::add_args(&app, &note));
    }

    pub(super) fn remove_app_note(&mut self, idx: usize) {
        let names: Vec<String> = self.app_notes.app_names().into_iter().map(str::to_string).collect();
        let Some(app) = names.get(idx) else { return };
        if self.brain_python().is_none() {
            self.app_notes_error = Some("Freefall brain runtime not found.".into());
            return;
        }
        self.run_notes_cli(app_notes::remove_args(app));
    }

    pub(super) fn run_notes_cli(&mut self, args: Vec<String>) {
        let Some((py, flags)) = self.brain_python() else { return };
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let mut cmd = Command::new(&py);
            cmd.args(&flags).args(&args).creation_flags(CREATE_NO_WINDOW);
            scrub_helper_env(&mut cmd);
            let res = cmd.output();
            let msg = match res {
                Ok(o) => match app_notes::parse(&o.stdout) {
                    Some(ans) if ans.ok => Ok(ans),
                    Some(ans) => Err(ans.error.unwrap_or_else(|| "Could not update app notes.".into())),
                    None => Err("Could not read notes response.".into()),
                },
                Err(e) => Err(e.to_string()),
            };
            let _ = tx.send(BgMsg::AppNotes(msg));
            win32::post_raw(hwnd, WM_APP_EVENT);
        });
    }

    pub(super) fn check_updates(&mut self, manual: bool) {
        self.last_update_check = Some(std::time::Instant::now());
        self.update_check_gen = self.update_check_gen.wrapping_add(1);
        let epoch = self.update_check_gen;
        if manual {
            self.update_status = Some("Checking for updates\u{2026}".into());
        }
        let Some((py, flags)) = self.brain_python() else {
            if manual {
                self.update_status = Some("Freefall brain runtime not found.".into());
            }
            return;
        };
        let tx = self.bg_tx.clone();
        let hwnd = self.popover.0 as isize;
        let current = env!("CARGO_PKG_VERSION").to_string();
        std::thread::spawn(move || {
            let mut cmd = Command::new(&py);
            cmd.args(&flags)
                .args(["-m", "freefall.cli", "update", "check", "--json"])
                .creation_flags(CREATE_NO_WINDOW);
            scrub_helper_env(&mut cmd);
            let out = cmd.output();
            let msg = match out {
                Ok(o) => {
                    let txt = String::from_utf8_lossy(&o.stdout);
                    let parsed = txt
                        .lines()
                        .rev()
                        .find(|l| l.trim_start().starts_with('{'))
                        .and_then(|l| serde_json::from_str::<serde_json::Value>(l).ok());
                    if let Some(v) = parsed {
                        let available = v.get("available").and_then(|b| b.as_bool()).unwrap_or(false);
                        let ver = v.get("latest").and_then(|s| s.as_str()).map(str::to_string);
                        let url = v.get("url").and_then(|s| s.as_str()).map(str::to_string);
                        if available && let Some(ref latest) = ver {
                            BgMsg::UpdateChecked {
                                epoch,
                                manual,
                                version: Some(latest.clone()),
                                url,
                                note: format!("Freefall {latest} is available."),
                            }
                        } else {
                            BgMsg::UpdateChecked {
                                epoch,
                                manual,
                                version: None,
                                url: None,
                                note: format!("Freefall {current} is up to date."),
                            }
                        }
                    } else {
                        BgMsg::UpdateChecked {
                            epoch,
                            manual,
                            version: None,
                            url: None,
                            note: format!("Freefall {current} is up to date."),
                        }
                    }
                }
                Err(_) => BgMsg::UpdateChecked {
                    epoch,
                    manual,
                    version: None,
                    url: None,
                    note: "Could not check for updates right now.".into(),
                },
            };
            let _ = tx.send(msg);
            win32::post_raw(hwnd, WM_APP_EVENT);
        });
    }

    pub(super) fn open_update_url(&self) {
        const FALLBACK: &str = "https://github.com/freefall-ai/freefall/releases";
        let url = self
            .update_url
            .as_deref()
            .and_then(|u| crate::ui::open_target::validate_link(u).ok().flatten())
            .filter(|u| u.starts_with("https://"))
            .unwrap_or_else(|| FALLBACK.to_string());
        system::open_settings(&url);
    }

    pub(super) fn drain_bg_messages(&mut self) -> bool {
        let mut any = false;
        while let Ok(status) = self.chatgpt_rx.try_recv() {
            any = true;
            self.chatgpt_sign_in = status;
            self.refresh_disclosure();
        }
        while let Ok(msg) = self.bg_rx.try_recv() {
            any = true;
            match msg {
                BgMsg::SpeechStatus { epoch, line } => {
                    if epoch == self.speech_status_gen {
                        self.speech_install.feed_status(&line);
                    }
                }
                BgMsg::SpeechStatusDone { epoch, ok } => {
                    if epoch == self.speech_status_gen {
                        self.speech_install.finish_refresh(ok);
                    }
                }
                BgMsg::SpeechInstallLine { job_id, line } => {
                    if job_id == self.speech_job_id {
                        self.speech_install.feed_install(&line);
                    }
                }
                BgMsg::SpeechInstallEnded { job_id } => {
                    if job_id != self.speech_job_id {
                        continue;
                    }
                    if let Some(mut ch) = self.speech_child.take() {
                        let _ = ch.wait();
                    }
                    if let Some(ready_id) = self.speech_install.ended() {
                        let was_same = self.settings.speech_model == ready_id;
                        self.stop_mic_test_if_recording();
                        self.clear_cloud_voice_drafts();
                        self.settings.speech_model = ready_id;
                        self.store.save_settings(&self.settings);
                        if self.model.live {
                            self.set_live(false);
                        }
                        if was_same && self.brain.is_some() {
                            // Force a clean reload & preload of freshly installed/re-imported weights.
                            self.brain_fingerprint = None;
                        }
                        self.brain_settings_changed();
                    }
                }
                BgMsg::SpeechImportPicked { idx, path } => {
                    self.speech_picking = false;
                    if let Some(dir) = path {
                        self.start_speech_import(idx, dir);
                    }
                }
                BgMsg::SpeechRemoved {
                    id,
                    error,
                    restart_brain,
                } => {
                    if let Some(msg) = error {
                        self.speech_install.remove_failed(&id, msg);
                        self.refresh_speech_models();
                    } else {
                        self.speech_install.removed(&id);
                    }
                    if restart_brain {
                        self.brain_failed = false;
                        self.brain_why = None;
                        self.model.brain_note = None;
                        if self.settings.start_brain {
                            self.check_brain();
                        }
                    }
                }
                BgMsg::QwenSetupEnded { ok, error } => {
                    self.speech_install.finish_qwen_setup(ok, error);
                    self.refresh_speech_models();
                    if ok && self.settings.speech_model.starts_with("qwen3-asr:") && self.brain.is_some() {
                        self.brain_fingerprint = None;
                        self.brain_settings_changed();
                    }
                }
                BgMsg::GroundingStatus { epoch, line } => {
                    if epoch == self.grounding_status_gen {
                        self.grounding_install.feed_status(&line);
                    }
                }
                BgMsg::GroundingStatusDone { epoch, ok } => {
                    if epoch == self.grounding_status_gen {
                        self.grounding_install.finish_refresh(ok);
                    }
                }
                BgMsg::GroundingInstallLine { job_id, line } => {
                    if job_id == self.grounding_job_id {
                        self.grounding_install.feed_install(&line);
                    }
                }
                BgMsg::GroundingInstallEnded { job_id } => {
                    if job_id != self.grounding_job_id {
                        continue;
                    }
                    let exit_ok = self
                        .grounding_child
                        .take()
                        .and_then(|mut ch| ch.wait().ok())
                        .is_some_and(|st| st.success());
                    if let Some(ready_id) = self.grounding_install.ended(exit_ok) {
                        let was_same = self.settings.grounding_model.trim().eq_ignore_ascii_case(&ready_id);
                        self.settings.grounding_model = ready_id;
                        self.store.save_settings(&self.settings);
                        if was_same && self.brain.is_some() {
                            self.brain_fingerprint = None;
                        }
                        self.brain_settings_changed();
                    }
                }
                BgMsg::GroundingImportPicked { idx, path } => {
                    self.grounding_picking = false;
                    if let Some(dir) = path {
                        self.start_grounding_import(idx, dir);
                    }
                }
                BgMsg::GroundingRemoved {
                    id,
                    error,
                    restart_brain,
                } => {
                    if let Some(msg) = error {
                        self.grounding_install.remove_failed(&id, msg);
                        self.refresh_grounding_models();
                    } else {
                        self.grounding_install.removed(&id);
                    }
                    if restart_brain {
                        self.brain_failed = false;
                        self.brain_why = None;
                        self.model.brain_note = None;
                        if self.settings.start_brain {
                            self.check_brain();
                        }
                    }
                }
                BgMsg::LlamaSetupEnded { ok, error } => {
                    self.grounding_install.finish_setup(ok, error);
                    self.refresh_grounding_models();
                    if ok && !self.settings.grounding_model.trim().is_empty() && self.brain.is_some() {
                        self.brain_fingerprint = None;
                        self.brain_settings_changed();
                    }
                }
                BgMsg::MicTestDone { epoch, state } => {
                    if epoch == self.mic_test_gen {
                        self.mic_test = state;
                    }
                }
                BgMsg::AppNotes(Ok(ans)) => {
                    self.app_notes = ans;
                    self.app_notes_error = None;
                }
                BgMsg::LocalActionDone(out) => {
                    if out.ok && !out.output.is_empty() {
                        self.model.answer = Some(out.output.clone());
                    }
                    self.model.notice = Some(out.summary);
                    self.relayout();
                }
                BgMsg::AppNotes(Err(e)) => {
                    self.app_notes_error = Some(e);
                }
                BgMsg::UpdateChecked {
                    epoch,
                    manual,
                    version,
                    url,
                    note,
                } => {
                    if epoch != self.update_check_gen {
                        continue;
                    }
                    self.update_url = url;
                    if version.is_some() {
                        self.model.update_note = Some(note.clone());
                        self.update_status = Some(note);
                    } else if manual {
                        self.update_status = Some(note);
                    }
                }
            }
        }
        any
    }
}
