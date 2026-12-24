//! Zero-capture, zero-network-leak client health diagnostics (`--doctor` +
//! GUI Diagnostics panel), redacted diagnostic bundle exporter, and bounded
//! brain self-heal / sleep-resume reconnect watchdog (100% OS-neutral).

use std::path::{Path, PathBuf};

use serde::Serialize;

use super::aec::is_loopback_mic_name;
use super::brain;
use super::local_actions::redact_output;
use super::store::Settings;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

impl CheckStatus {
    pub fn tag(self) -> &'static str {
        match self {
            CheckStatus::Ok => "OK",
            CheckStatus::Warn => "WARN",
            CheckStatus::Fail => "FAIL",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorCheck {
    pub id: String,
    pub title: String,
    pub status: CheckStatus,
    pub detail: String,
    pub fix_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub version: String,
    pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
    pub fn ok_count(&self) -> usize {
        self.checks.iter().filter(|c| c.status == CheckStatus::Ok).count()
    }

    pub fn warn_count(&self) -> usize {
        self.checks.iter().filter(|c| c.status == CheckStatus::Warn).count()
    }

    pub fn fail_count(&self) -> usize {
        self.checks.iter().filter(|c| c.status == CheckStatus::Fail).count()
    }

    pub fn has_failures(&self) -> bool {
        self.fail_count() > 0
    }

    pub fn summary_line(&self) -> String {
        let ok = self.ok_count();
        let warn = self.warn_count();
        let fail = self.fail_count();
        if fail == 0 && warn == 0 {
            format!("All {ok} checks passed.")
        } else if fail == 0 {
            format!("{ok} passed, {warn} warning(s).")
        } else {
            format!("{ok} passed, {warn} warning(s), {fail} failed.")
        }
    }

    pub fn format_text(&self) -> String {
        let mut out = format!("Freefall Windows Doctor ({})\n", self.version);
        out.push_str(&format!("Summary: {}\n\n", self.summary_line()));
        for c in &self.checks {
            out.push_str(&format!("[{:4}] {}: {}\n", c.status.tag(), c.title, c.detail));
            if let Some(ref hint) = c.fix_hint {
                out.push_str(&format!("       Fix: {hint}\n"));
            }
        }
        out
    }

    pub fn to_json_pretty(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self).map_err(|e| format!("doctor json: {e}"))
    }
}

/// Raw OS probe facts collected locally without capturing any pixels or sending network packets.
#[derive(Debug, Clone)]
pub struct DoctorFacts {
    pub version: String,
    pub capture_check: Result<String, String>,
    pub displays: Vec<String>,
    pub elevated: Option<bool>,
    pub microphones: Vec<String>,
    pub selected_mic: Option<String>,
    pub loopback_available: bool,
    pub shortcut_note: Option<String>,
    pub brain_url: String,
    pub brain_running: bool,
    pub brain_python_found: bool,
    pub qwen_asr_venv_ready: bool,
    pub nvidia_gpu_hint: Option<String>,
    pub local_actions_count: usize,
}

/// Evaluate all local client health checks purely from [`DoctorFacts`].
pub fn evaluate(facts: &DoctorFacts) -> DoctorReport {
    let mut checks = Vec::with_capacity(8);

    // 1. Capture backend readiness (no frame taken).
    match &facts.capture_check {
        Ok(desc) => checks.push(DoctorCheck {
            id: "capture".into(),
            title: "Screen capture".into(),
            status: CheckStatus::Ok,
            detail: desc.clone(),
            fix_hint: None,
        }),
        Err(err) => checks.push(DoctorCheck {
            id: "capture".into(),
            title: "Screen capture".into(),
            status: CheckStatus::Fail,
            detail: err.clone(),
            fix_hint: Some(
                "Check Windows Privacy > Screen capture permissions or run in an interactive desktop session.".into(),
            ),
        }),
    }

    // 2. Display layout.
    if facts.displays.is_empty() {
        checks.push(DoctorCheck {
            id: "displays".into(),
            title: "Displays".into(),
            status: CheckStatus::Fail,
            detail: "No active displays detected.".into(),
            fix_hint: Some("Ensure an active desktop monitor is attached.".into()),
        });
    } else {
        checks.push(DoctorCheck {
            id: "displays".into(),
            title: "Displays".into(),
            status: CheckStatus::Ok,
            detail: format!("{} display(s): {}", facts.displays.len(), facts.displays.join("; ")),
            fix_hint: None,
        });
    }

    // 3. Elevation / UIPI awareness.
    match facts.elevated {
        Some(true) => checks.push(DoctorCheck {
            id: "elevation".into(),
            title: "Privilege & UIPI".into(),
            status: CheckStatus::Ok,
            detail: "Running as Administrator (can interact with elevated windows).".into(),
            fix_hint: None,
        }),
        Some(false) => checks.push(DoctorCheck {
            id: "elevation".into(),
            title: "Privilege & UIPI".into(),
            status: CheckStatus::Ok,
            detail: "Running as standard user (recommended; elevated admin windows are safely blocked by UIPI guard)."
                .into(),
            fix_hint: None,
        }),
        None => checks.push(DoctorCheck {
            id: "elevation".into(),
            title: "Privilege & UIPI".into(),
            status: CheckStatus::Warn,
            detail: "Could not inspect process elevation token.".into(),
            fix_hint: None,
        }),
    }

    // 4. Microphone & loopback echo-safety.
    let sel_mic = facts.selected_mic.as_deref().unwrap_or("").trim();
    if facts.microphones.is_empty() {
        checks.push(DoctorCheck {
            id: "audio_mic".into(),
            title: "Microphone".into(),
            status: CheckStatus::Warn,
            detail: "No microphone input devices detected.".into(),
            fix_hint: Some("Connect a microphone and check Windows Privacy > Microphone settings.".into()),
        });
    } else if !sel_mic.is_empty() && is_loopback_mic_name(sel_mic) {
        checks.push(DoctorCheck {
            id: "audio_mic".into(),
            title: "Microphone".into(),
            status: CheckStatus::Warn,
            detail: format!("Selected input '{sel_mic}' is a loopback/Stereo Mix device (causes voice echo)."),
            fix_hint: Some("Switch to a physical microphone in Settings > Voice.".into()),
        });
    } else if !sel_mic.is_empty() && !facts.microphones.iter().any(|m| m.eq_ignore_ascii_case(sel_mic)) {
        checks.push(DoctorCheck {
            id: "audio_mic".into(),
            title: "Microphone".into(),
            status: CheckStatus::Warn,
            detail: format!("Saved microphone '{sel_mic}' is disconnected; will fall back to system default."),
            fix_hint: Some("Reconnect your microphone or pick another input in Settings > Voice.".into()),
        });
    } else {
        let active = if sel_mic.is_empty() {
            format!("System default ({} device(s) available)", facts.microphones.len())
        } else {
            sel_mic.to_string()
        };
        let lb = if facts.loopback_available {
            "WASAPI loopback AEC ready"
        } else {
            "no render endpoint for WASAPI loopback"
        };
        checks.push(DoctorCheck {
            id: "audio_mic".into(),
            title: "Microphone".into(),
            status: CheckStatus::Ok,
            detail: format!("{active}; {lb}."),
            fix_hint: None,
        });
    }

    // 5. Global hotkeys.
    if let Some(ref note) = facts.shortcut_note
        && !note.trim().is_empty()
    {
        checks.push(DoctorCheck {
            id: "hotkeys".into(),
            title: "Global shortcuts".into(),
            status: CheckStatus::Warn,
            detail: note.clone(),
            fix_hint: Some("Assign an unused shortcut in Settings > Shortcuts.".into()),
        });
    } else {
        checks.push(DoctorCheck {
            id: "hotkeys".into(),
            title: "Global shortcuts".into(),
            status: CheckStatus::Ok,
            detail: "Registered cleanly (Esc twice kill switch always active).".into(),
            fix_hint: None,
        });
    }

    // 6. Local brain runtime.
    let is_local_brain = brain::local_endpoint(&facts.brain_url).is_some();
    if !is_local_brain {
        checks.push(DoctorCheck {
            id: "brain".into(),
            title: "Brain server".into(),
            status: CheckStatus::Ok,
            detail: format!("Configured for remote brain endpoint ({}).", facts.brain_url),
            fix_hint: None,
        });
    } else if facts.brain_running {
        checks.push(DoctorCheck {
            id: "brain".into(),
            title: "Brain server".into(),
            status: CheckStatus::Ok,
            detail: format!("Local brain running at {}.", facts.brain_url),
            fix_hint: None,
        });
    } else if facts.brain_python_found {
        checks.push(DoctorCheck {
            id: "brain".into(),
            title: "Brain server".into(),
            status: CheckStatus::Warn,
            detail: "Local Python runtime found, but brain process is not currently running.".into(),
            fix_hint: Some("Start a task or click Restart Brain in Settings.".into()),
        });
    } else {
        checks.push(DoctorCheck {
            id: "brain".into(),
            title: "Brain server".into(),
            status: CheckStatus::Fail,
            detail: "Bundled or .venv Python brain runtime not found.".into(),
            fix_hint: Some("Reinstall Freefall or create the repository .venv.".into()),
        });
    }

    // 7. On-device Qwen3-ASR / GPU runtime.
    if facts.qwen_asr_venv_ready {
        let gpu = facts.nvidia_gpu_hint.as_deref().unwrap_or("GPU/CPU runtime");
        checks.push(DoctorCheck {
            id: "qwen_asr".into(),
            title: "Local Qwen3-ASR runtime".into(),
            status: CheckStatus::Ok,
            detail: format!("Ready ({gpu})."),
            fix_hint: None,
        });
    } else {
        checks.push(DoctorCheck {
            id: "qwen_asr".into(),
            title: "Local Qwen3-ASR runtime".into(),
            status: CheckStatus::Warn,
            detail: "Optional Qwen3-ASR isolated runtime not configured yet.".into(),
            fix_hint: Some("Use Settings > Voice > One-click setup if you want local Qwen3-ASR.".into()),
        });
    }

    // 8. Allowlisted local actions count.
    checks.push(DoctorCheck {
        id: "local_actions".into(),
        title: "Allowlisted local actions (@ff)".into(),
        status: CheckStatus::Ok,
        detail: if facts.local_actions_count == 0 {
            "0 actions registered (optional).".into()
        } else {
            format!("{} allowlisted action(s) registered.", facts.local_actions_count)
        },
        fix_hint: None,
    });

    DoctorReport {
        version: facts.version.clone(),
        checks,
    }
}

/// Redact paths/usernames and secrets from arbitrary log tail lines before exporting.
pub fn redact_log_tail(raw: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let mut out = String::new();
    for line in &lines[start..] {
        let mut clean = redact_output(line);
        // Strip Windows / POSIX user home names (`C:\Users\<name>\` -> `C:\Users\<user>\`).
        clean = redact_user_paths(&clean);
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&clean);
    }
    out
}

fn redact_user_paths(s: &str) -> String {
    let mut out = s.to_string();
    // `to_ascii_lowercase` preserves UTF-8 byte offsets 1:1; keep `lower` in sync for O(n) scanning.
    let mut lower = out.to_ascii_lowercase();
    for marker in [r":\\users\\", r":\users\", "/users/", "/home/"] {
        let mut search_from = 0usize;
        while search_from < out.len() {
            let Some(rel) = lower[search_from..].find(marker) else {
                break;
            };
            let after = search_from + rel + marker.len();
            let rest = &out[after..];
            let end = rest
                .find(['\\', '/', ' ', '"', '\'', ':', ',', ')', ']', '>', ';', '}'])
                .unwrap_or(rest.len());
            let name = &rest[..end];
            if name.is_empty() || name == "<user>" {
                search_from = after + end;
                continue;
            }
            out.replace_range(after..after + end, "<user>");
            lower.replace_range(after..after + end, "<user>");
            search_from = after + "<user>".len();
        }
    }
    out
}

/// Build a privacy-safe, redacted diagnostic bundle (never includes API keys,
/// typed text, screenshots, or password fields) and write it to `out_dir`.
pub fn export_redacted_bundle(
    out_dir: &Path,
    report: &DoctorReport,
    settings: &Settings,
    brain_log_tail: &str,
    unix_ts: u64,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(out_dir).map_err(|e| format!("diagnostic dir: {e}"))?;
    let safe_settings = serde_json::json!({
        "provider": settings.provider,
        "model": settings.model,
        "mode": format!("{:?}", settings.mode),
        "speed": settings.speed,
        "confirm_risky": settings.confirm_risky,
        "drawing_on": settings.drawing_on,
        "drawings_visible": settings.drawings_visible,
        "capture_mode": format!("{:?}", settings.capture_mode),
        "capture_display": format!("{:?}", settings.capture_display),
        "file_search": format!("{:?}", settings.file_search),
        "voice_local": settings.voice_local,
        "local_live_voice": settings.local_live_voice,
        "speech_model": settings.speech_model,
        "echo_cancel": settings.echo_cancel,
        "share_system_audio": settings.share_system_audio,
        "wake_word_enabled": settings.wake_word_enabled,
        "action_feedback": settings.action_feedback,
        "ocr_assist": settings.ocr_assist,
        "reasoning_effort": format!("{:?}", settings.reasoning_effort),
        "adaptive_reasoning": settings.adaptive_reasoning,
        "grounding_model": settings.grounding_model,
        "grounding_refine": settings.grounding_refine,
        "theme": format!("{:?}", settings.theme),
    });
    let bundle = serde_json::json!({
        "exported_unix": unix_ts,
        "doctor": report,
        "settings_redacted": safe_settings,
        "brain_log_tail_redacted": redact_log_tail(brain_log_tail, 120),
    });
    let body = serde_json::to_string_pretty(&bundle).map_err(|e| format!("bundle json: {e}"))?;
    let path = out_dir.join(format!("freefall-diagnostics-{unix_ts}.json"));
    std::fs::write(&path, body).map_err(|e| format!("write diagnostics: {e}"))?;
    Ok(path)
}

/// Bounded exponential-backoff watchdog for local brain self-heal & OS sleep/resume recovery.
/// Prevents restart storms while recovering seamlessly from transient brain crashes
/// or Windows `WM_POWERBROADCAST` (`PBT_APMRESUMEAUTOMATIC`) resume events.
#[derive(Debug, Clone)]
pub struct ReconnectWatchdog {
    attempts: u32,
    max_attempts: u32,
    next_retry_at: Option<f64>,
    stable_since: Option<f64>,
}

impl Default for ReconnectWatchdog {
    fn default() -> Self {
        Self::new(4)
    }
}

impl ReconnectWatchdog {
    /// Seconds of healthy uptime required to reset failure backoff counter.
    pub const STABLE_RESET_S: f64 = 45.0;

    pub fn new(max_attempts: u32) -> Self {
        Self {
            attempts: 0,
            max_attempts: max_attempts.max(1),
            next_retry_at: None,
            stable_since: None,
        }
    }

    /// Record a healthy connection/tick. Resets retry counter after [`STABLE_RESET_S`].
    pub fn note_healthy(&mut self, now: f64) {
        self.next_retry_at = None;
        match self.stable_since {
            None => self.stable_since = Some(now),
            Some(since) if now - since >= Self::STABLE_RESET_S => {
                self.attempts = 0;
            }
            _ => {}
        }
    }

    /// Schedule a bounded backoff restart after an unexpected brain exit or disconnect.
    /// Returns the delay in seconds, or `None` once max retries are exhausted.
    pub fn note_failure(&mut self, now: f64) -> Option<f64> {
        self.stable_since = None;
        if self.attempts >= self.max_attempts {
            self.next_retry_at = None;
            return None;
        }
        let delay = (1.5_f64 * (1u64 << self.attempts.min(4)) as f64).min(24.0);
        self.attempts += 1;
        self.next_retry_at = Some(now + delay);
        Some(delay)
    }

    /// OS resumed from sleep/hibernate: reset backoff and schedule a prompt reconnect.
    pub fn note_power_resume(&mut self, now: f64) {
        self.attempts = 0;
        self.stable_since = None;
        self.next_retry_at = Some(now + 1.0);
    }

    /// True when the scheduled backoff window has elapsed and a restart should execute.
    pub fn should_retry(&mut self, now: f64) -> bool {
        let Some(at) = self.next_retry_at else {
            return false;
        };
        if now >= at {
            self.next_retry_at = None;
            true
        } else {
            false
        }
    }

    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    pub fn exhausted(&self) -> bool {
        self.attempts >= self.max_attempts && self.next_retry_at.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_detects_loopback_mic_and_missing_capture() {
        let report = evaluate(&DoctorFacts {
            version: "0.4.0".into(),
            capture_check: Err("access denied".into()),
            displays: vec!["1 (primary) 2560x1440 at (0, 0)".into()],
            elevated: Some(false),
            microphones: vec!["Stereo Mix (Realtek)".into(), "USB Mic".into()],
            selected_mic: Some("Stereo Mix (Realtek)".into()),
            loopback_available: true,
            shortcut_note: None,
            brain_url: "ws://127.0.0.1:8765/ws".into(),
            brain_running: true,
            brain_python_found: true,
            qwen_asr_venv_ready: true,
            nvidia_gpu_hint: Some("RTX 5060".into()),
            local_actions_count: 2,
        });
        assert!(report.has_failures());
        assert_eq!(report.fail_count(), 1);
        assert_eq!(report.warn_count(), 1);
        let text = report.format_text();
        assert!(text.contains("[FAIL] Screen capture"));
        assert!(text.contains("Stereo Mix"));
        assert!(report.to_json_pretty().unwrap().contains("RTX 5060"));
    }

    #[test]
    fn redacted_bundle_strips_keys_and_user_paths() {
        let dir = std::env::temp_dir().join(format!("freefall-doctor-bundle-{}", std::process::id()));
        let report = evaluate(&DoctorFacts {
            version: "0.4.0".into(),
            capture_check: Ok("WGC ready".into()),
            displays: vec!["1 (primary) 1920x1080 at (0, 0)".into()],
            elevated: Some(false),
            microphones: vec!["USB Mic".into()],
            selected_mic: None,
            loopback_available: true,
            shortcut_note: None,
            brain_url: "ws://127.0.0.1:8765/ws".into(),
            brain_running: true,
            brain_python_found: true,
            qwen_asr_venv_ready: false,
            nvidia_gpu_hint: None,
            local_actions_count: 0,
        });
        let raw_log = concat!(
            "2026-12-23 loaded C:",
            "\\Users\\secretalice\\AppData\\Freefall -> D:",
            "\\USERS\\张三\\Logs and {\"p\":\"C:",
            "\\\\Users\\\\secretbob\\\\cfg\"} (/Users",
            "/carol) key=sk-1234567890abcdef99999"
        );
        let path = export_redacted_bundle(&dir, &report, &Settings::default(), raw_log, 123456).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("secretalice"));
        assert!(!saved.contains("secretbob"));
        assert!(!saved.contains("张三"));
        assert!(!saved.contains("carol"));
        assert!(!saved.contains("sk-1234567890abcdef99999"));
        assert!(saved.contains("<user>"));
        assert!(saved.contains("[REDACTED]"));
        assert!(saved.contains("\"grounding_model\""));
        assert!(saved.contains("\"speed\""));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconnect_watchdog_backs_off_caps_and_resets_after_stability_or_resume() {
        let mut wd = ReconnectWatchdog::new(3);
        assert_eq!(wd.note_failure(10.0), Some(1.5));
        assert!(!wd.should_retry(11.0));
        assert!(wd.should_retry(11.5));
        assert_eq!(wd.note_failure(12.0), Some(3.0));
        assert!(wd.should_retry(15.0));
        assert_eq!(wd.note_failure(16.0), Some(6.0));
        assert!(wd.should_retry(22.0));
        assert_eq!(wd.note_failure(23.0), None);
        assert!(wd.exhausted());

        // Power resume resets backoff for clean recovery after Windows sleep.
        wd.note_power_resume(100.0);
        assert!(!wd.exhausted());
        assert!(wd.should_retry(101.0));

        // Sustained stability resets attempt counter.
        assert_eq!(wd.note_failure(105.0), Some(1.5));
        wd.note_healthy(110.0);
        wd.note_healthy(160.0);
        assert_eq!(wd.attempts(), 0);
    }
}
