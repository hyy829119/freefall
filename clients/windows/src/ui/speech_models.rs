//! On-device speech model manager (`freefall speech-model status|install|remove`),
//! mirror of `app/Sources/FreefallCore/SpeechInstall.swift`, plus voice constants.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use super::brain::{LOCAL_SPEECH_MODELS, LocalSpeechModel};

pub const DEFAULT_SPEECH_MODEL: &str = "parakeet:v3";

pub const CLOUD_VOICES: [&str; 9] = [
    "alloy", "ash", "coral", "echo", "fable", "nova", "onyx", "sage", "shimmer",
];

#[derive(Debug, Clone, PartialEq)]
pub enum SpeechModelState {
    Checking,
    Missing,
    Downloading(f64),
    Importing(f64),
    Ready,
    Unavailable(String),
    NeedsRuntime(String),
    Failed(String),
}

impl SpeechModelState {
    /// Parse a status or install output line from `freefall speech-model`.
    pub fn parse_line(line: &str) -> Option<Self> {
        let s = line.trim();
        if s == "ready" {
            return Some(SpeechModelState::Ready);
        }
        if s == "missing" {
            return Some(SpeechModelState::Missing);
        }
        if let Some(rest) = s.strip_prefix("progress ") {
            let p = rest.trim().parse::<f64>().ok()?.clamp(0.0, 1.0);
            return Some(SpeechModelState::Downloading(p));
        }
        if let Some(rest) = s.strip_prefix("unavailable") {
            let msg = rest.trim();
            return Some(SpeechModelState::Unavailable(if msg.is_empty() {
                "Not available on this PC".into()
            } else {
                msg.to_string()
            }));
        }
        if let Some(rest) = s.strip_prefix("needs-runtime") {
            let msg = rest.trim();
            return Some(SpeechModelState::NeedsRuntime(if msg.is_empty() {
                "Install the local-stt extra (onnx-asr) in the brain runtime".into()
            } else {
                msg.to_string()
            }));
        }
        if let Some(rest) = s.strip_prefix("error") {
            let msg = rest.trim();
            return Some(SpeechModelState::Failed(if msg.is_empty() {
                "Download failed".into()
            } else {
                msg.to_string()
            }));
        }
        None
    }
}

/// Pure state machine for downloading/checking local speech models.
#[derive(Debug, Clone, Default)]
pub struct SpeechInstall {
    pub states: HashMap<String, SpeechModelState>,
    /// The model currently being downloaded, if any.
    pub working: Option<String>,
    /// True when `speech-model status` reported `needs-runtime` (missing local-stt extra).
    pub needs_runtime: bool,
    /// True when `speech-model status` reported `unavailable` (brain Python lacks local-stt wheels).
    pub unavailable: bool,
    /// True when no brain Python executable was found at all on this PC.
    pub no_brain: bool,
    /// Whether the isolated Qwen3-ASR runtime (`torch` + `qwen-asr`) is ready (`None` = checking).
    pub qwen_runtime_ready: Option<bool>,
    /// True while the user-triggered Qwen3-ASR PowerShell setup window is running.
    pub qwen_setup_running: bool,
    /// Error note from the last Qwen3-ASR setup attempt, if it failed.
    pub qwen_setup_error: Option<String>,
    /// Resumable on-disk partial download progress in `(0.0, 1.0)` per model id.
    pub partial: HashMap<String, f64>,
    /// Model id currently being deleted on a background thread.
    pub removing: Option<String>,
}

impl SpeechInstall {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_refresh(&mut self) {
        self.needs_runtime = false;
        self.unavailable = false;
        self.no_brain = false;
        self.qwen_runtime_ready = None;
        let working = self.working.clone();
        self.partial.retain(|id, _| working.as_deref() == Some(id.as_str()));
    }

    /// Called when no brain Python executable is present at all (so CLI download/import cannot run,
    /// though standalone Qwen3-ASR Auto setup can still provision Python 3.13 independently).
    pub fn mark_no_brain(&mut self) {
        self.no_brain = true;
        self.unavailable = true;
        if self.qwen_runtime_ready.is_none() {
            self.qwen_runtime_ready = Some(false);
        }
        for m in LOCAL_SPEECH_MODELS {
            if !m.is_built_in() && self.working.as_deref() != Some(m.id) {
                self.states.insert(
                    m.id.to_string(),
                    SpeechModelState::Unavailable("Not available on this PC".into()),
                );
            }
        }
    }

    /// Finish a `speech-model status` probe when the subprocess exited without emitting
    /// a `qwen-asr-runtime` line (or failed to launch), preventing permanent "Checking…".
    pub fn finish_refresh(&mut self, ok: bool) {
        if !ok {
            if self.qwen_runtime_ready.is_none() {
                self.qwen_runtime_ready = Some(false);
            }
            for m in LOCAL_SPEECH_MODELS {
                if !m.is_built_in()
                    && self.working.as_deref() != Some(m.id)
                    && matches!(self.states.get(m.id), None | Some(SpeechModelState::Checking))
                {
                    self.states.insert(
                        m.id.to_string(),
                        SpeechModelState::Unavailable("Could not check speech models".into()),
                    );
                }
            }
        } else if self.qwen_runtime_ready.is_none() {
            self.qwen_runtime_ready = Some(false);
        }
    }

    pub fn begin_remove(&mut self, id: &str) -> bool {
        if self.working.is_some() || self.removing.is_some() || Self::find_model(id).is_none_or(|m| m.is_built_in()) {
            return false;
        }
        self.removing = Some(id.to_string());
        true
    }

    pub fn is_removing(&self, id: &str) -> bool {
        self.removing.as_deref() == Some(id)
    }

    pub fn partial_progress(&self, id: &str) -> Option<f64> {
        self.partial
            .get(id)
            .copied()
            .filter(|p| p.is_finite() && *p > 0.0 && *p < 1.0)
    }

    fn record_partial(&mut self, id: &str, frac: f64) {
        if !frac.is_finite() || frac <= 0.0 {
            self.partial.remove(id);
            return;
        }
        if Self::find_model(id).is_some_and(|m| !m.is_built_in()) {
            self.partial.insert(id.to_string(), frac.clamp(0.01, 0.99));
        }
    }

    fn parse_partial_line(rest: &str) -> Option<(&str, f64)> {
        let mut sub = rest.trim().splitn(2, char::is_whitespace);
        let spec = sub.next()?;
        let val = sub.next()?.trim().parse::<f64>().ok()?;
        if !val.is_finite() {
            return None;
        }
        Some((spec, val))
    }

    pub fn begin_qwen_setup(&mut self) -> bool {
        if self.qwen_setup_running || self.qwen_runtime_ready == Some(true) {
            return false;
        }
        self.qwen_setup_running = true;
        self.qwen_setup_error = None;
        true
    }

    pub fn finish_qwen_setup(&mut self, ok: bool, error: Option<String>) {
        self.qwen_setup_running = false;
        if ok {
            self.qwen_runtime_ready = Some(true);
            self.qwen_setup_error = None;
        } else {
            self.qwen_setup_error = error.or_else(|| Some("Qwen3-ASR runtime setup did not finish.".into()));
        }
    }

    pub fn state(&self, id: &str) -> SpeechModelState {
        if Self::find_model(id).is_some_and(|m| m.is_built_in()) {
            return SpeechModelState::Ready;
        }
        self.states.get(id).cloned().unwrap_or(SpeechModelState::Checking)
    }

    pub fn installed(&self) -> Vec<&'static str> {
        LOCAL_SPEECH_MODELS
            .iter()
            .filter(|m| !m.is_built_in() && self.states.get(m.id) == Some(&SpeechModelState::Ready))
            .map(|m| m.id)
            .collect()
    }

    pub fn find_model(id: &str) -> Option<&'static LocalSpeechModel> {
        LOCAL_SPEECH_MODELS.iter().find(|m| m.id == id)
    }

    /// True when model `id` can currently start a download or local import.
    pub fn can_install(&self, id: &str) -> bool {
        let Some(model) = Self::find_model(id) else {
            return false;
        };
        if model.is_built_in()
            || self.working.is_some()
            || self.removing.is_some()
            || self.no_brain
            || ((self.unavailable || self.needs_runtime) && model.needs_onnx_runtime())
            || self.states.get(id) == Some(&SpeechModelState::Ready)
        {
            return false;
        }
        true
    }

    /// Feed a `speech-model status` line: standalone `"unavailable"` / `"needs-runtime"`
    /// or per-model `"<spec> <state...>"`.
    pub fn feed_status(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed == "unavailable" {
            self.unavailable = true;
            if self.qwen_runtime_ready.is_none() {
                self.qwen_runtime_ready = Some(false);
            }
            for m in LOCAL_SPEECH_MODELS {
                if m.needs_onnx_runtime() && self.working.as_deref() != Some(m.id) {
                    self.states.insert(
                        m.id.to_string(),
                        SpeechModelState::Unavailable("On-device speech needs Python 3.12 or 3.13".into()),
                    );
                }
            }
            return;
        }
        if trimmed == "needs-runtime" {
            self.needs_runtime = true;
            for m in LOCAL_SPEECH_MODELS {
                if m.needs_onnx_runtime() && self.working.as_deref() != Some(m.id) {
                    self.states.insert(
                        m.id.to_string(),
                        SpeechModelState::NeedsRuntime(
                            "Install the local-stt extra (onnx-asr) in the brain runtime".into(),
                        ),
                    );
                }
            }
            return;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let Some(id) = parts.next() else { return };
        let Some(rest) = parts.next() else { return };
        if id == "qwen-asr-runtime" {
            match rest.trim() {
                "ready" => {
                    self.qwen_runtime_ready = Some(true);
                    self.qwen_setup_error = None;
                }
                "missing" => {
                    self.qwen_runtime_ready = Some(false);
                }
                _ => {}
            }
            return;
        }
        if id == "partial" {
            if let Some((spec, p)) = Self::parse_partial_line(rest)
                && self.working.as_deref() != Some(spec)
                && !matches!(
                    self.states.get(spec),
                    Some(
                        SpeechModelState::Ready | SpeechModelState::Unavailable(_) | SpeechModelState::NeedsRuntime(_)
                    )
                )
            {
                self.record_partial(spec, p);
            }
            return;
        }
        if self.working.as_deref() == Some(id) {
            return;
        }
        let Some(model) = Self::find_model(id) else { return };
        if model.is_built_in() {
            return;
        }
        if let Some(st) = SpeechModelState::parse_line(rest) {
            if st == SpeechModelState::Ready {
                self.partial.remove(id);
            }
            let final_state = if self.needs_runtime && model.needs_onnx_runtime() && st == SpeechModelState::Missing {
                SpeechModelState::NeedsRuntime("Install the local-stt extra (onnx-asr) in the brain runtime".into())
            } else {
                st
            };
            self.states.insert(id.to_string(), final_state);
        }
    }

    /// Begin downloading (or resuming) model `id`.
    pub fn begin(&mut self, id: &str) -> bool {
        let initial = self.partial_progress(id).unwrap_or(0.0);
        self.begin_with(id, SpeechModelState::Downloading(initial))
    }

    /// Begin importing & SHA-256 verifying model `id` from a local folder or archive.
    pub fn begin_import(&mut self, id: &str) -> bool {
        self.begin_with(id, SpeechModelState::Importing(0.0))
    }

    fn begin_with(&mut self, id: &str, initial: SpeechModelState) -> bool {
        if !self.can_install(id) {
            return false;
        }
        self.working = Some(id.to_string());
        self.states.insert(id.to_string(), initial);
        true
    }

    /// Feed one line from `speech-model install <id>` or `speech-model import <id>`.
    pub fn feed_install(&mut self, line: &str) {
        let Some(id) = self.working.clone() else { return };
        if let Some(rest) = line.trim().strip_prefix("partial ") {
            if let Some((spec, p)) = Self::parse_partial_line(rest)
                && spec == id
            {
                self.record_partial(&id, p);
            }
            return;
        }
        let Some(st) = SpeechModelState::parse_line(line) else {
            return;
        };
        let was_importing = matches!(self.states.get(&id), Some(SpeechModelState::Importing(_)));
        let mapped = match st {
            SpeechModelState::Downloading(p) if was_importing => SpeechModelState::Importing(p),
            other => other,
        };
        if let (SpeechModelState::Downloading(p), Some(SpeechModelState::Downloading(prev)))
        | (SpeechModelState::Importing(p), Some(SpeechModelState::Importing(prev))) = (&mapped, self.states.get(&id))
            && p < prev
        {
            return;
        }
        match &mapped {
            SpeechModelState::Ready => {
                self.partial.remove(&id);
            }
            SpeechModelState::Failed(_) | SpeechModelState::Unavailable(_) => {
                // Python emits `partial <spec> <frac>` immediately after `error ...` when
                // resumable bytes remain on disk; clear any stale optimistic value here.
                self.partial.remove(&id);
            }
            _ => {}
        }
        self.states.insert(id, mapped);
    }

    /// Called when the installer/importer process exits. Returns `Some(id)` if ready.
    pub fn ended(&mut self) -> Option<String> {
        let id = self.working.take()?;
        match self.states.get(&id).cloned() {
            Some(SpeechModelState::Ready) => {
                self.partial.remove(&id);
                Some(id)
            }
            Some(SpeechModelState::Failed(_)) | Some(SpeechModelState::Unavailable(_)) => None,
            Some(SpeechModelState::Importing(_)) => {
                self.states
                    .insert(id, SpeechModelState::Failed("Import stopped. Try again.".into()));
                None
            }
            Some(SpeechModelState::Downloading(p)) if p > 0.0 => {
                self.record_partial(&id, p);
                self.states.insert(
                    id,
                    SpeechModelState::Failed(
                        "The download stopped. Partial progress was saved; click Resume to continue.".into(),
                    ),
                );
                None
            }
            _ => {
                self.states
                    .insert(id, SpeechModelState::Failed("The download stopped. Try again.".into()));
                None
            }
        }
    }

    pub fn cancel(&mut self) {
        if let Some(id) = self.working.take() {
            if let Some(&SpeechModelState::Downloading(p)) = self.states.get(&id)
                && p > 0.0
            {
                self.record_partial(&id, p);
            }
            self.states.insert(id, SpeechModelState::Missing);
        }
    }

    pub fn removed(&mut self, id: &str) {
        if self.removing.as_deref() == Some(id) {
            self.removing = None;
        }
        if self.working.as_deref() == Some(id) || Self::find_model(id).is_some_and(|m| m.is_built_in()) {
            return;
        }
        self.partial.remove(id);
        self.states.insert(id.to_string(), SpeechModelState::Missing);
    }

    pub fn remove_failed(&mut self, id: &str, msg: String) {
        if self.removing.as_deref() == Some(id) {
            self.removing = None;
        }
        if self.working.as_deref() == Some(id) || Self::find_model(id).is_some_and(|m| m.is_built_in()) {
            return;
        }
        self.states.insert(id.to_string(), SpeechModelState::Failed(msg));
    }

    pub fn progress(&self, id: &str) -> Option<f64> {
        match self.states.get(id) {
            Some(SpeechModelState::Downloading(p) | SpeechModelState::Importing(p)) => Some(*p),
            _ => None,
        }
    }
}

/// Convert a 0..=1 voice rate into SAPI5 `-10..=10` (0.5 -> 0).
pub fn sapi_rate(rate: f32) -> i32 {
    let clamped = rate.clamp(0.0, 1.0);
    ((clamped - 0.5) * 14.0).round().clamp(-10.0, 10.0) as i32
}

/// Convert a 0..=1 voice rate into OpenAI TTS speed `0.5..=2.0` (0.5 -> 1.0).
pub fn openai_speed(rate: f32) -> f64 {
    let clamped = rate.clamp(0.0, 1.0) as f64;
    let s = 2.0_f64.powf((clamped - 0.5) * 2.0);
    (s * 100.0).round() / 100.0
}

/// Script classification for automatic en-US <-> zh-CN SAPI5 voice pairing
/// when the user keeps the voice on "System default".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeechLanguage {
    English,
    Chinese,
}

/// Choose one voice language per reply, keeping embedded names in Chinese
/// (`"欢迎使用 Freefall！"` -> `Chinese`) while leaving non-ASCII/non-CJK
/// scripts (Japanese Kana, accented Latin, etc.) and symbol-only lines on the
/// system default voice (`None`).
pub fn detect_speech_language(text: &str) -> Option<SpeechLanguage> {
    let mut result = None;
    for c in text.chars() {
        match c {
            '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' => result = Some(SpeechLanguage::Chinese),
            c if c.is_ascii_alphabetic() && result.is_none() => result = Some(SpeechLanguage::English),
            c if c.is_alphabetic() && !c.is_ascii() => return None,
            _ => {}
        }
    }
    result
}

/// Encode plain text as NUL-terminated UTF-16 for SAPI5, replacing embedded
/// NULs with U+FFFD so a NUL in a reply never silently truncates the rest.
pub fn speech_wide(text: &str) -> Vec<u16> {
    text.encode_utf16()
        .map(|unit| if unit == 0 { 0xFFFD } else { unit })
        .chain(std::iter::once(0))
        .collect()
}

/// One queued SAPI5 utterance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeechJob {
    pub text: String,
    pub voice: String,
    pub rate: i32,
}

/// Platform speech engine driven by [`SpeechWorker`] on a dedicated thread.
pub trait SpeechBackend {
    /// Queue `job` for asynchronous playback; returns `false` if playback could not start.
    fn speak(&mut self, job: &SpeechJob) -> bool;
    fn stop(&mut self);
    fn speaking(&self) -> bool;
}

enum WorkerMsg {
    Speak {
        epoch: u64,
        job: SpeechJob,
        pending: Sender<()>,
    },
    Shutdown,
}

/// Runs a [`SpeechBackend`] on a dedicated thread with ordered queuing within
/// an epoch, instant barge-in cancellation via `epoch` + `unpark`, and a
/// bounded shutdown timeout so a stalled audio driver never hangs app exit.
pub struct SpeechWorker {
    tx: Sender<WorkerMsg>,
    thread: thread::Thread,
    epoch: Arc<AtomicU64>,
    pending: Mutex<Option<Receiver<()>>>,
    done: Mutex<Option<Receiver<()>>>,
}

impl SpeechWorker {
    pub fn spawn(
        epoch: Arc<AtomicU64>,
        open: impl FnOnce() -> Option<Box<dyn SpeechBackend>> + Send + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<WorkerMsg>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let epoch_bg = epoch.clone();
        let builder = thread::Builder::new().name("freefall-speech".into());
        let handle = builder
            .spawn(move || {
                if let Some(backend) = open() {
                    run_speech_loop(backend, rx, &epoch_bg);
                }
                let _ = done_tx.send(());
            })
            .expect("spawn freefall-speech thread");
        Self {
            tx,
            thread: handle.thread().clone(),
            epoch,
            pending: Mutex::new(None),
            done: Mutex::new(Some(done_rx)),
        }
    }

    /// Queue one utterance under `epoch`. Lines sharing the current epoch play
    /// sequentially; lines from an older epoch are skipped automatically.
    pub fn enqueue(&self, epoch: u64, job: SpeechJob) {
        // Hold `pending` across the epoch check, send, and slot update so a stale
        // fallback thread can never overwrite a newer epoch's completion receiver.
        let Ok(mut slot) = self.pending.lock() else { return };
        if self.epoch.load(Ordering::Acquire) != epoch {
            return;
        }
        let (pending_tx, finished_rx) = mpsc::channel::<()>();
        if self
            .tx
            .send(WorkerMsg::Speak {
                epoch,
                job,
                pending: pending_tx,
            })
            .is_ok()
        {
            *slot = Some(finished_rx);
        }
    }

    /// Wake the worker so an active utterance notices a bumped epoch right away.
    pub fn wake(&self) {
        self.thread.unpark();
    }

    /// True while any queued or active utterance has not yet finished or been skipped.
    pub fn speaking(&self) -> bool {
        self.pending
            .lock()
            .ok()
            .and_then(|slot| {
                slot.as_ref()
                    .map(|rx| matches!(rx.try_recv(), Err(TryRecvError::Empty)))
            })
            .unwrap_or(false)
    }

    /// Stop active speech, discard queued utterances, and wait up to `timeout`
    /// for clean backend/COM teardown (idempotent across `shutdown` + `Drop`).
    pub fn shutdown_with_timeout(&self, timeout: Duration) {
        let done_rx = self.done.lock().ok().and_then(|mut slot| slot.take());
        let Some(done_rx) = done_rx else { return };
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.thread.unpark();
        let _ = self.tx.send(WorkerMsg::Shutdown);
        let _ = done_rx.recv_timeout(timeout);
    }

    pub fn shutdown(&self) {
        self.shutdown_with_timeout(Duration::from_secs(1));
    }
}

impl Drop for SpeechWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_speech_loop(mut backend: Box<dyn SpeechBackend>, rx: Receiver<WorkerMsg>, epoch: &AtomicU64) {
    // Speak one line at a time so voice/rate changes never affect a line
    // already playing. Any epoch bump cancels playback and skips stale lines.
    while let Ok(msg) = rx.recv() {
        match msg {
            WorkerMsg::Speak {
                epoch: job_epoch,
                job,
                pending,
            } => {
                if epoch.load(Ordering::Acquire) != job_epoch || !backend.speak(&job) {
                    drop(pending);
                    continue;
                }
                loop {
                    if epoch.load(Ordering::Acquire) != job_epoch {
                        backend.stop();
                        break;
                    }
                    if !backend.speaking() {
                        break;
                    }
                    // Cancellation calls unpark(), waking the worker immediately.
                    thread::park_timeout(Duration::from_millis(10));
                }
                drop(pending);
            }
            WorkerMsg::Shutdown => {
                backend.stop();
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_machine_tracks_progress_and_ready() {
        let mut sm = SpeechInstall::new();
        sm.feed_status("parakeet:v3 missing");
        assert_eq!(sm.state("parakeet:v3"), SpeechModelState::Missing);
        assert!(sm.begin("parakeet:v3"));
        sm.feed_install("progress 0.42");
        assert_eq!(sm.progress("parakeet:v3"), Some(0.42));
        sm.feed_install("progress 0.20"); // never goes backwards
        assert_eq!(sm.progress("parakeet:v3"), Some(0.42));
        sm.feed_install("ready");
        assert_eq!(sm.ended().as_deref(), Some("parakeet:v3"));
        assert_eq!(sm.installed(), vec!["parakeet:v3"]);

        // Local import tracks Importing(p) progress, SHA-256 errors, and completion.
        sm.removed("parakeet:v3");
        assert!(sm.begin_import("parakeet:v3"));
        assert_eq!(sm.state("parakeet:v3"), SpeechModelState::Importing(0.0));
        sm.feed_install("progress 0.55");
        assert_eq!(sm.state("parakeet:v3"), SpeechModelState::Importing(0.55));
        sm.feed_install("progress 0.30");
        assert_eq!(sm.progress("parakeet:v3"), Some(0.55));
        sm.feed_install("error SHA-256 mismatch for vocab.txt");
        assert_eq!(sm.ended(), None);
        assert!(matches!(sm.state("parakeet:v3"), SpeechModelState::Failed(m) if m.contains("SHA-256")));
        assert!(sm.begin_import("parakeet:v3"));
        sm.feed_install("ready");
        assert_eq!(sm.ended().as_deref(), Some("parakeet:v3"));
    }

    #[test]
    fn voice_rates_map_cleanly() {
        assert_eq!(sapi_rate(0.5), 0);
        assert!(sapi_rate(0.0) < 0 && sapi_rate(1.0) > 0);
        assert!((openai_speed(0.5) - 1.0).abs() < 1e-6);
        assert!((openai_speed(0.0) - 0.5).abs() < 1e-6);
        assert!((openai_speed(1.0) - 2.0).abs() < 1e-6);
    }

    #[test]
    fn standalone_needs_runtime_and_unavailable_block_downloads() {
        let mut sm = SpeechInstall::new();
        sm.begin_refresh();
        sm.feed_status("needs-runtime");
        sm.feed_status("parakeet:v3 missing");
        sm.feed_status("whisper:medium missing");
        sm.feed_status("qwen3-asr:0.6b missing");
        assert!(matches!(sm.state("parakeet:v3"), SpeechModelState::NeedsRuntime(_)));
        assert!(matches!(sm.state("whisper:medium"), SpeechModelState::NeedsRuntime(_)));
        assert!(!sm.begin("parakeet:v3"));
        assert!(!sm.begin("whisper:medium"));
        // Qwen3-ASR does not depend on onnx-asr, so its verified weights can still download/import.
        assert_eq!(sm.state("qwen3-asr:0.6b"), SpeechModelState::Missing);
        assert!(sm.can_install("qwen3-asr:0.6b"));
        // Built-in Windows Speech is always Ready and never downloadable or removable.
        assert_eq!(sm.state("windows:zh-CN"), SpeechModelState::Ready);
        assert!(!sm.can_install("windows:zh-CN"));
        assert!(!sm.begin("windows:zh-CN"));
        assert!(!sm.installed().contains(&"windows:zh-CN"));

        sm.begin_refresh();
        sm.feed_status("unavailable");
        sm.feed_status("qwen3-asr:0.6b missing");
        sm.feed_status("qwen-asr-runtime missing");
        assert!(matches!(sm.state("parakeet:v3"), SpeechModelState::Unavailable(_)));
        assert!(!sm.begin("parakeet:v3"));
        // Even on an unsupported brain Python (e.g. 3.14), Qwen3-ASR runs in its own isolated
        // Python 3.13 venv so weight downloads and Auto setup remain available.
        assert_eq!(sm.state("qwen3-asr:0.6b"), SpeechModelState::Missing);
        assert!(sm.can_install("qwen3-asr:0.6b"));
        assert_eq!(sm.qwen_runtime_ready, Some(false));
        assert_eq!(sm.state("windows:zh-CN"), SpeechModelState::Ready);
        sm.removed("windows:zh-CN");
        assert_eq!(sm.state("windows:zh-CN"), SpeechModelState::Ready);

        // When no brain Python exists at all, CLI downloads are blocked while Auto setup can still run.
        sm.begin_refresh();
        sm.mark_no_brain();
        assert!(!sm.can_install("parakeet:v3"));
        assert!(!sm.can_install("qwen3-asr:0.6b"));
        assert_eq!(sm.qwen_runtime_ready, Some(false));
        assert!(sm.begin_qwen_setup());

        // Failed removal records Failed state without dropping a downloadable model silently to Missing.
        let mut sm2 = SpeechInstall::new();
        sm2.feed_status("whisper:medium ready");
        sm2.remove_failed("whisper:medium", "Cannot remove: in use".into());
        assert!(matches!(
            sm2.state("whisper:medium"),
            SpeechModelState::Failed(m) if m.contains("in use")
        ));

        // Qwen3-ASR runtime status and one-click setup lifecycle.
        sm2.begin_refresh();
        assert_eq!(sm2.qwen_runtime_ready, None);
        sm2.feed_status("qwen-asr-runtime missing");
        assert_eq!(sm2.qwen_runtime_ready, Some(false));
        assert!(sm2.begin_qwen_setup());
        assert!(!sm2.begin_qwen_setup()); // prevents duplicate console launches
        sm2.finish_qwen_setup(false, Some("Setup cancelled".into()));
        assert!(!sm2.qwen_setup_running);
        assert_eq!(sm2.qwen_setup_error.as_deref(), Some("Setup cancelled"));
        assert!(sm2.begin_qwen_setup());
        sm2.finish_qwen_setup(true, None);
        assert_eq!(sm2.qwen_runtime_ready, Some(true));
        assert_eq!(sm2.qwen_setup_error, None);
        assert!(!sm2.begin_qwen_setup()); // already ready

        // Partial resumable download state survives refresh, cancel, failed exit, and clears on ready/remove.
        let mut sm3 = SpeechInstall::new();
        sm3.begin_refresh();
        sm3.feed_status("qwen3-asr:0.6b missing");
        sm3.feed_status("partial qwen3-asr:0.6b 0.43");
        assert_eq!(sm3.partial_progress("qwen3-asr:0.6b"), Some(0.43));
        assert!(sm3.begin("qwen3-asr:0.6b"));
        assert_eq!(sm3.state("qwen3-asr:0.6b"), SpeechModelState::Downloading(0.43));
        sm3.feed_install("progress 0.60");
        sm3.cancel();
        assert_eq!(sm3.state("qwen3-asr:0.6b"), SpeechModelState::Missing);
        assert_eq!(sm3.partial_progress("qwen3-asr:0.6b"), Some(0.60));

        assert!(sm3.begin("qwen3-asr:0.6b"));
        sm3.feed_install("error Download failed (ReadTimeout). Check your connection and try again.");
        assert_eq!(sm3.partial_progress("qwen3-asr:0.6b"), None);
        sm3.feed_install("partial qwen3-asr:0.6b 0.60");
        assert_eq!(sm3.ended(), None);
        assert_eq!(sm3.partial_progress("qwen3-asr:0.6b"), Some(0.60));

        // Unexpected process exit without `error` preserves partial progress and points user to Resume.
        assert!(sm3.begin("qwen3-asr:0.6b"));
        sm3.feed_install("progress 0.72");
        assert_eq!(sm3.ended(), None);
        assert_eq!(sm3.partial_progress("qwen3-asr:0.6b"), Some(0.72));
        assert!(matches!(
            sm3.state("qwen3-asr:0.6b"),
            SpeechModelState::Failed(m) if m.contains("Resume")
        ));

        // Completing the resumed download clears partial progress.
        assert!(sm3.begin("qwen3-asr:0.6b"));
        sm3.feed_install("ready");
        assert_eq!(sm3.ended().as_deref(), Some("qwen3-asr:0.6b"));
        assert_eq!(sm3.partial_progress("qwen3-asr:0.6b"), None);
    }

    #[test]
    fn speech_language_picks_one_voice_and_leaves_other_scripts_alone() {
        assert_eq!(
            detect_speech_language("Good morning. The train leaves at nine."),
            Some(SpeechLanguage::English)
        );
        assert_eq!(
            detect_speech_language("你好，下午三点见。"),
            Some(SpeechLanguage::Chinese)
        );
        assert_eq!(
            detect_speech_language("欢迎使用 Freefall！"),
            Some(SpeechLanguage::Chinese)
        );
        assert_eq!(detect_speech_language("Freefall 你好"), Some(SpeechLanguage::Chinese));
        assert_eq!(detect_speech_language("123 🪂"), None);
        assert_eq!(detect_speech_language("日本語のテスト"), None);
        assert_eq!(detect_speech_language("Résumé"), None);
    }

    #[test]
    fn speech_wide_preserves_utf16_and_replaces_embedded_nuls() {
        let mut wide = speech_wide("<voice>你好\0 Freefall 🪂</voice>");
        assert_eq!(wide.pop(), Some(0));
        assert_eq!(
            String::from_utf16(&wide).unwrap(),
            "<voice>你好\u{FFFD} Freefall 🪂</voice>"
        );
    }

    struct FakeBackend {
        events: Sender<String>,
        resume: Receiver<()>,
    }

    impl SpeechBackend for FakeBackend {
        fn speak(&mut self, job: &SpeechJob) -> bool {
            let _ = self.events.send(job.text.clone());
            if job.text == "failed" {
                return false;
            }
            if job.text == "stalled" {
                let _ = self.resume.recv_timeout(Duration::from_secs(5));
            }
            true
        }

        fn stop(&mut self) {
            let _ = self.events.send("stop".into());
        }

        fn speaking(&self) -> bool {
            self.resume.try_recv().is_err()
        }
    }

    fn job(text: &str) -> SpeechJob {
        SpeechJob {
            text: text.into(),
            voice: String::new(),
            rate: 0,
        }
    }

    #[test]
    fn worker_plays_queued_lines_in_order_within_same_epoch() {
        let (events, seen) = mpsc::channel();
        let (go, resume) = mpsc::channel();
        let epoch = Arc::new(AtomicU64::new(0));
        let worker = SpeechWorker::spawn(epoch, move || Some(Box::new(FakeBackend { events, resume })));

        worker.enqueue(0, job("first"));
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "first");
        worker.enqueue(0, job("second"));
        assert!(worker.speaking());
        // "second" must wait until "first" finishes playing.
        assert!(seen.try_recv().is_err());

        go.send(()).unwrap();
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "second");
        go.send(()).unwrap();
        worker.shutdown();
    }

    #[test]
    fn worker_queues_lines_in_order_and_cancels_stale_lines_on_epoch_bump() {
        let (events, seen) = mpsc::channel();
        let (go, resume) = mpsc::channel();
        let epoch = Arc::new(AtomicU64::new(0));
        let worker = SpeechWorker::spawn(epoch.clone(), move || Some(Box::new(FakeBackend { events, resume })));

        worker.enqueue(0, job("first"));
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "first");
        worker.enqueue(0, job("queued"));
        assert!(worker.speaking());

        // Barge-in bumps the epoch and wakes the worker: "first" stops and "queued" is skipped.
        let next = epoch.fetch_add(1, Ordering::SeqCst) + 1;
        worker.wake();
        worker.enqueue(next, job("new"));
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "stop");
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "new");

        // Let "new" finish naturally, then verify shutdown is clean and idempotent.
        go.send(()).unwrap();
        worker.shutdown();
        worker.shutdown();
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "stop");
    }

    #[test]
    fn worker_recovers_after_failed_line_and_bounds_stalled_shutdown() {
        let (events, seen) = mpsc::channel();
        let (_hold, resume) = mpsc::channel();
        let epoch = Arc::new(AtomicU64::new(0));
        let worker = SpeechWorker::spawn(epoch.clone(), move || Some(Box::new(FakeBackend { events, resume })));

        worker.enqueue(0, job("failed"));
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "failed");
        worker.enqueue(0, job("stalled"));
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "stalled");

        // Shutdown must return promptly even when the audio backend is blocked.
        let start = std::time::Instant::now();
        worker.shutdown_with_timeout(Duration::from_millis(60));
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn worker_stays_silent_when_backend_fails_to_open() {
        let epoch = Arc::new(AtomicU64::new(0));
        let worker = SpeechWorker::spawn(epoch, || None);
        worker.enqueue(0, job("hello"));
        worker.shutdown();
        assert!(!worker.speaking());
    }

    #[test]
    fn speech_install_finish_refresh_remove_guard_and_stale_epoch_enqueue() {
        let mut inst = SpeechInstall::new();
        inst.begin_refresh();
        assert_eq!(inst.qwen_runtime_ready, None);
        inst.finish_refresh(false);
        assert_eq!(inst.qwen_runtime_ready, Some(false));
        assert!(matches!(inst.state("parakeet:v3"), SpeechModelState::Unavailable(_)));

        // Duplicate concurrent removal and installing while removing are rejected.
        inst.feed_status("parakeet:v3 ready");
        assert!(inst.begin_remove("parakeet:v3"));
        assert!(inst.is_removing("parakeet:v3"));
        assert!(!inst.begin_remove("parakeet:v3"));
        assert!(!inst.can_install("whisper:small"));
        inst.removed("parakeet:v3");
        assert!(!inst.is_removing("parakeet:v3"));
        assert_eq!(inst.state("parakeet:v3"), SpeechModelState::Missing);

        // Enqueueing a stale epoch must never overwrite an active newer epoch's speaking() state.
        let (events, seen) = mpsc::channel();
        let (go, resume) = mpsc::channel();
        let epoch = Arc::new(AtomicU64::new(1));
        let worker = SpeechWorker::spawn(epoch.clone(), move || Some(Box::new(FakeBackend { events, resume })));
        worker.enqueue(1, job("active"));
        assert_eq!(seen.recv_timeout(Duration::from_secs(2)).unwrap(), "active");
        assert!(worker.speaking());
        // Stale epoch 0 arrives late from a fallback thread: must be ignored without clobbering `speaking()`.
        worker.enqueue(0, job("stale-fallback"));
        assert!(worker.speaking());
        go.send(()).unwrap();
        worker.shutdown();
    }
}
