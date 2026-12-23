//! On-device GUI visual grounding model manager (`freefall grounding-model status|install|import|remove`),
//! 100% OS-neutral so it tests cleanly on macOS, Linux, and Windows.
//!
//! Optional enhancement (OFF by default): when no grounding model is selected,
//! Freefall runs with the main planning model alone and uses zero extra VRAM.

use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalGroundingModel {
    pub id: &'static str,
    pub name: &'static str,
    pub size: &'static str,
    pub note: &'static str,
}

pub const LOCAL_GROUNDING_MODELS: [LocalGroundingModel; 3] = [
    LocalGroundingModel {
        id: "holo3.1:4b",
        name: "Holo-3.1 4B (Q4_K_M)",
        size: "3.7 GB",
        note: "Compact 4B GUI grounder; fits 8 GB GPUs alongside local Qwen3-ASR.",
    },
    LocalGroundingModel {
        id: "ui-tars:1.5-7b",
        name: "UI-TARS-1.5 7B (Q4_K_M)",
        size: "5.7 GB",
        note: "High-accuracy 7B desktop click grounding model (~6.5 GB VRAM).",
    },
    LocalGroundingModel {
        id: "openskydive:9b",
        name: "OpenSkydive 9B (Q4_K_M)",
        size: "6.8 GB",
        note: "9B open desktop motor/grounding model (best on 8–12 GB+ GPUs).",
    },
];

pub fn grounding_model_label(id: &str) -> &str {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return "Off (planner only)";
    }
    LOCAL_GROUNDING_MODELS
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(trimmed))
        .map(|m| m.name)
        .unwrap_or(trimmed)
}

#[derive(Debug, Clone, PartialEq)]
pub enum GroundingModelState {
    Checking,
    Missing,
    Downloading(f64),
    Importing(f64),
    Ready,
    Failed(String),
}

/// Pure state machine tracking on-device GGUF grounding model weights and `llama-server` runtime.
#[derive(Debug, Clone, Default)]
pub struct GroundingInstall {
    pub states: HashMap<String, GroundingModelState>,
    /// Model currently downloading or importing, if any.
    pub working: Option<String>,
    /// Resumable `.resume` partial fraction `(0.0..1.0)` per model id.
    pub partial: HashMap<String, f64>,
    /// Whether `llama-server` runtime is installed (`None` = checking).
    pub runtime_ready: Option<bool>,
    /// True while one-click `setup-llama-server.ps1` is running.
    pub setup_running: bool,
    /// Error note from last `llama-server` setup run, if any.
    pub setup_error: Option<String>,
    /// Model id currently being deleted in the background.
    pub removing: Option<String>,
    /// True if no brain Python runtime exists to execute `grounding-model`.
    pub no_brain: bool,
}

impl GroundingInstall {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_refresh(&mut self) {
        self.no_brain = false;
        self.runtime_ready = None;
        let working = self.working.clone();
        self.partial.retain(|id, _| working.as_deref() == Some(id.as_str()));
    }

    pub fn mark_no_brain(&mut self) {
        self.no_brain = true;
        if self.runtime_ready.is_none() {
            self.runtime_ready = Some(false);
        }
        for m in LOCAL_GROUNDING_MODELS {
            if self.working.as_deref() != Some(m.id) {
                self.states.insert(m.id.into(), GroundingModelState::Missing);
            }
        }
    }

    pub fn state(&self, id: &str) -> GroundingModelState {
        self.states.get(id).cloned().unwrap_or(GroundingModelState::Checking)
    }

    pub fn partial_progress(&self, id: &str) -> Option<f64> {
        self.partial.get(id).copied().filter(|&p| p > 0.0 && p < 1.0)
    }

    pub fn is_busy(&self) -> bool {
        self.working.is_some() || self.removing.is_some()
    }

    pub fn is_removing(&self, id: &str) -> bool {
        self.removing.as_deref() == Some(id)
    }

    pub fn installed(&self) -> Vec<&'static str> {
        LOCAL_GROUNDING_MODELS
            .iter()
            .filter(|m| matches!(self.states.get(m.id), Some(GroundingModelState::Ready)))
            .map(|m| m.id)
            .collect()
    }

    pub fn can_install(&self, id: &str) -> bool {
        self.working.is_none()
            && self.removing.is_none()
            && !self.no_brain
            && matches!(
                self.state(id),
                GroundingModelState::Missing | GroundingModelState::Failed(_)
            )
    }

    pub fn feed_status(&mut self, line: &str) {
        let s = line.trim();
        if let Some(rest) = s.strip_prefix("llama-runtime ") {
            self.runtime_ready = Some(rest.trim() == "ready");
            return;
        }
        if let Some(rest) = s.strip_prefix("partial ") {
            let mut parts = rest.split_whitespace();
            if let (Some(id), Some(frac_s)) = (parts.next(), parts.next())
                && let Ok(frac) = frac_s.parse::<f64>()
                && frac > 0.0
                && frac < 1.0
            {
                self.partial.insert(id.to_string(), frac);
            }
            return;
        }
        let mut parts = s.splitn(2, ' ');
        let Some(id) = parts.next() else { return };
        let Some(status) = parts.next().map(str::trim) else {
            return;
        };
        if !LOCAL_GROUNDING_MODELS.iter().any(|m| m.id == id) {
            return;
        }
        if self.working.as_deref() == Some(id) || self.removing.as_deref() == Some(id) {
            return;
        }
        match status {
            "ready" => {
                self.partial.remove(id);
                self.states.insert(id.to_string(), GroundingModelState::Ready);
            }
            "missing" => {
                self.states.insert(id.to_string(), GroundingModelState::Missing);
            }
            _ => {}
        }
    }

    pub fn finish_refresh(&mut self, ok: bool) {
        if self.runtime_ready.is_none() {
            self.runtime_ready = Some(false);
        }
        for m in LOCAL_GROUNDING_MODELS {
            if matches!(self.state(m.id), GroundingModelState::Checking) {
                self.states.insert(
                    m.id.to_string(),
                    if ok {
                        GroundingModelState::Missing
                    } else {
                        GroundingModelState::Failed("Could not check local grounding models.".into())
                    },
                );
            }
        }
    }

    pub fn begin_download(&mut self, id: &str) -> bool {
        if !self.can_install(id) {
            return false;
        }
        let initial = self.partial.get(id).copied().unwrap_or(0.0);
        self.working = Some(id.to_string());
        self.states
            .insert(id.to_string(), GroundingModelState::Downloading(initial));
        true
    }

    pub fn begin_import(&mut self, id: &str) -> bool {
        if !self.can_install(id) {
            return false;
        }
        self.working = Some(id.to_string());
        self.states.insert(id.to_string(), GroundingModelState::Importing(0.0));
        true
    }

    pub fn feed_install(&mut self, line: &str) {
        let Some(id) = self.working.clone() else { return };
        let s = line.trim();
        if let Some(rest) = s.strip_prefix("progress ") {
            if let Ok(p) = rest.trim().parse::<f64>() {
                let clamped = p.clamp(0.0, 1.0);
                let next = match self.states.get(&id) {
                    Some(GroundingModelState::Importing(_)) => GroundingModelState::Importing(clamped),
                    _ => {
                        if clamped > 0.0 && clamped < 1.0 {
                            self.partial.insert(id.clone(), clamped);
                        }
                        GroundingModelState::Downloading(clamped)
                    }
                };
                self.states.insert(id, next);
            }
            return;
        }
        if let Some(rest) = s.strip_prefix("partial ") {
            let mut parts = rest.split_whitespace();
            if let (Some(pid), Some(frac_s)) = (parts.next(), parts.next())
                && let Ok(frac) = frac_s.parse::<f64>()
                && frac > 0.0
                && frac < 1.0
            {
                self.partial.insert(pid.to_string(), frac);
            }
            return;
        }
        if s == "ready" {
            self.partial.remove(&id);
            self.states.insert(id, GroundingModelState::Ready);
            return;
        }
        if let Some(rest) = s.strip_prefix("error") {
            let msg = rest.trim();
            self.states.insert(
                id,
                GroundingModelState::Failed(if msg.is_empty() {
                    "Download failed".into()
                } else {
                    msg.to_string()
                }),
            );
        }
    }

    /// Called when the install/import child exits; returns the model id if it reached `Ready`.
    pub fn ended(&mut self, exit_ok: bool) -> Option<String> {
        let id = self.working.take()?;
        match self.states.get(&id) {
            Some(GroundingModelState::Ready) => Some(id),
            Some(GroundingModelState::Failed(_)) => None,
            _ => {
                if exit_ok {
                    self.states.insert(id, GroundingModelState::Missing);
                } else {
                    self.states.insert(
                        id,
                        GroundingModelState::Failed(
                            "The download stopped unexpectedly. Partial progress was kept; try again.".into(),
                        ),
                    );
                }
                None
            }
        }
    }

    pub fn fail_working(&mut self, msg: String) {
        if let Some(id) = self.working.take() {
            self.states.insert(id, GroundingModelState::Failed(msg));
        }
    }

    pub fn cancel(&mut self) {
        if let Some(id) = self.working.take() {
            self.states.insert(id, GroundingModelState::Missing);
        }
    }

    pub fn begin_remove(&mut self, id: &str) -> bool {
        if self.is_busy() || self.no_brain {
            return false;
        }
        self.removing = Some(id.to_string());
        true
    }

    pub fn removed(&mut self, id: &str) {
        if self.removing.as_deref() == Some(id) {
            self.removing = None;
        }
        self.partial.remove(id);
        self.states.insert(id.to_string(), GroundingModelState::Missing);
    }

    pub fn remove_failed(&mut self, id: &str, err: String) {
        if self.removing.as_deref() == Some(id) {
            self.removing = None;
        }
        self.states.insert(id.to_string(), GroundingModelState::Failed(err));
    }

    pub fn begin_setup(&mut self) -> bool {
        if self.setup_running {
            return false;
        }
        self.setup_running = true;
        self.setup_error = None;
        true
    }

    pub fn finish_setup(&mut self, ok: bool, err: Option<String>) {
        self.setup_running = false;
        if ok {
            self.runtime_ready = Some(true);
            self.setup_error = None;
        } else {
            self.setup_error = err.or_else(|| Some("llama-server setup failed.".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_download_resume_and_cancel_lifecycle() {
        let mut g = GroundingInstall::new();
        g.begin_refresh();
        g.feed_status("holo3.1:4b missing");
        g.feed_status("partial holo3.1:4b 0.35");
        g.feed_status("ui-tars:1.5-7b ready");
        g.feed_status("openskydive:9b missing");
        g.feed_status("llama-runtime missing");
        g.finish_refresh(true);

        assert_eq!(g.state("holo3.1:4b"), GroundingModelState::Missing);
        assert_eq!(g.partial_progress("holo3.1:4b"), Some(0.35));
        assert_eq!(g.state("ui-tars:1.5-7b"), GroundingModelState::Ready);
        assert_eq!(g.runtime_ready, Some(false));

        assert!(g.begin_download("holo3.1:4b"));
        assert!(!g.begin_download("ui-tars:1.5-7b"));
        assert_eq!(g.state("holo3.1:4b"), GroundingModelState::Downloading(0.35));
        g.feed_install("progress 0.72");
        assert_eq!(g.state("holo3.1:4b"), GroundingModelState::Downloading(0.72));
        g.cancel();
        assert_eq!(g.state("holo3.1:4b"), GroundingModelState::Missing);
        assert_eq!(g.partial_progress("holo3.1:4b"), Some(0.72));

        assert!(g.begin_download("holo3.1:4b"));
        g.feed_install("ready");
        assert_eq!(g.ended(true), Some("holo3.1:4b".into()));
        assert_eq!(g.state("holo3.1:4b"), GroundingModelState::Ready);
        assert_eq!(g.partial_progress("holo3.1:4b"), None);
    }

    #[test]
    fn unexpected_non_zero_exit_records_failure_and_remove_ignores_stale_status() {
        let mut g = GroundingInstall::new();
        g.begin_refresh();
        g.feed_status("holo3.1:4b missing");
        g.feed_status("ui-tars:1.5-7b ready");
        g.finish_refresh(true);

        assert!(g.begin_download("holo3.1:4b"));
        g.feed_install("progress 0.25");
        assert_eq!(g.ended(false), None);
        assert!(matches!(g.state("holo3.1:4b"), GroundingModelState::Failed(_)));
        assert_eq!(g.partial_progress("holo3.1:4b"), Some(0.25));

        // While removing ui-tars, stale status lines must not clobber the state.
        assert!(g.begin_remove("ui-tars:1.5-7b"));
        g.feed_status("ui-tars:1.5-7b ready");
        assert!(g.is_removing("ui-tars:1.5-7b"));
        g.removed("ui-tars:1.5-7b");
        assert!(!g.is_removing("ui-tars:1.5-7b"));
        assert_eq!(g.state("ui-tars:1.5-7b"), GroundingModelState::Missing);
    }

    #[test]
    fn label_defaults_to_off_planner_only() {
        assert_eq!(grounding_model_label(""), "Off (planner only)");
        assert_eq!(grounding_model_label("holo3.1:4b"), "Holo-3.1 4B (Q4_K_M)");
        assert_eq!(grounding_model_label("ui-tars:1.5-7b"), "UI-TARS-1.5 7B (Q4_K_M)");
        assert_eq!(grounding_model_label("openskydive:9b"), "OpenSkydive 9B (Q4_K_M)");
    }
}
