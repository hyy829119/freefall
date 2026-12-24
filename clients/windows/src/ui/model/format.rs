//! Human-readable formatting, status indicators, and mode/target helpers for [`Model`].

use freefall_client_core::draw::DrawShape;
use freefall_client_core::lines::{self, Line};
use freefall_client_core::protocol::Mode;

use super::{StepStatus, Task};
use crate::ui::theme::BuddyState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusDot {
    Ink3,
    Hold,
    Cutaway,
    Landed,
    State(BuddyState),
}

/// The first unfinished step runs now.
pub(super) fn mark_active(t: &mut Task) {
    let mut first = true;
    for s in t.steps.iter_mut() {
        if matches!(s.status, StepStatus::Todo | StepStatus::Active) {
            s.status = if first { StepStatus::Active } else { StepStatus::Todo };
            first = false;
        }
    }
}

/// A task title: the request on one line, 60 characters at most.
pub fn short_title(text: &str) -> String {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    cut_words(&one, 60)
}

/// A few plain words on the pill: 40 characters at most, never cut mid-word.
pub fn pill_words(text: &str) -> String {
    cut_words(text.trim(), 40)
}

fn cut_words(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let cut: String = text.chars().take(max).collect();
    let at = cut
        .rfind(' ')
        .filter(|&i| cut[..i].chars().count() > max / 2)
        .unwrap_or(cut.len());
    format!("{}\u{2026}", cut[..at].trim_end())
}

/// Plain words for a failure the user sees.
pub fn problem_words(err: &str) -> String {
    let e = err.trim();
    if e.contains("timed out") {
        return "It took too long, so Freefall stopped. Try a smaller step.".into();
    }
    if e.starts_with("cannot reach the brain") {
        return "Freefall can't reach its brain on this PC. Start it, then try again.".into();
    }
    if e == "task stopped" {
        return "The brain stopped this task.".into();
    }
    e.to_string()
}

/// The confirmation pill waits the shorter of the brain's countdown and Settings
/// (matching macOS `ClientSession.confirmWait`). Missing or non-finite values fall
/// back to the 10 s cap; minimum wait is 1 s.
pub fn confirm_wait(requested: f64, limit: f64) -> f64 {
    let cap = if limit.is_finite() && limit > 0.0 { limit } else { 10.0 };
    let asked = if requested.is_finite() && requested > 0.0 {
        requested
    } else {
        cap
    };
    asked.min(cap).max(1.0)
}

/// A step in words, as the Mac app says it ("Clicked", "Typed \"Jev\"").
/// None for bookkeeping lines the user doesn't need to see.
pub fn step_words(line: &str) -> Option<String> {
    let verb = line.split_whitespace().next().unwrap_or("");
    let quoted = || {
        let rest = line.trim_start()[verb.len()..].trim();
        rest.trim_matches('"').to_string()
    };
    match verb {
        "task" | "note" => return None,
        "say" => return Some(format!("Said \u{201C}{}\u{201D}", quoted())),
        "done" => {
            let t = quoted();
            return Some(if t.is_empty() { "Done".into() } else { t });
        }
        "inspect" => return Some("Looked closer".into()),
        "point" => {
            let t = quoted();
            let label = t.rsplit('"').next().unwrap_or("").trim();
            return Some(
                if label.is_empty() || label.chars().all(|c| c.is_ascii_digit() || c == ' ' || c == '#') {
                    "Pointed".into()
                } else {
                    format!("Pointed at \u{201C}{label}\u{201D}")
                },
            );
        }
        _ => {}
    }
    Some(match lines::parse(line) {
        Ok(Line::Type { text }) | Ok(Line::TypeElement { text, .. }) => format!("Typed \u{201C}{text}\u{201D}"),
        Ok(Line::Click { count: 2, .. }) | Ok(Line::Double { .. }) => "Double-clicked".into(),
        Ok(Line::Click { .. }) => "Clicked".into(),
        Ok(Line::Press { keys }) => format!("Pressed {}", keys.join("+")),
        Ok(Line::Scroll { .. }) => "Scrolled".into(),
        Ok(Line::Drag { .. }) => "Dragged".into(),
        Ok(Line::Move { .. }) => "Moved".into(),
        Ok(Line::Wait { ms }) => format!("Waited {ms} ms"),
        Ok(Line::PressElement { .. }) => "Pressed".into(),
        Ok(Line::FocusElement { .. }) => "Focused".into(),
        Ok(Line::Open { target }) => format!("Opened {target}"),
        Ok(Line::Copy { .. }) => "Copied area".into(),
        Ok(Line::Hold { key }) => format!("Held {key}"),
        Ok(Line::Release { key }) => format!("Let go of {key}"),
        Ok(Line::ClearInk) => "Cleared drawings".into(),
        Ok(Line::Draw(spec)) => match spec.shape {
            DrawShape::Box | DrawShape::Highlight => "Highlighted".into(),
            DrawShape::Circle | DrawShape::Ellipse => "Circled".into(),
            DrawShape::Arrow | DrawShape::Line => "Pointed".into(),
            DrawShape::Step => format!("Marked step {}", spec.step.unwrap_or(1)),
            DrawShape::Label | DrawShape::Card | DrawShape::Text => "Added note".into(),
            DrawShape::Pen | DrawShape::Marker | DrawShape::Stroke => "Drew on screen".into(),
            DrawShape::Erase => "Erased drawing".into(),
            DrawShape::Answer => "Showed answer".into(),
        },
        _ => line.to_string(),
    })
}

/// "0:07"
pub fn elapsed(s: f64) -> String {
    let s = s.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

/// "0.9 s", "12 s", "3 min", "2 h"
pub fn format_duration(s: f64) -> String {
    if s < 10.0 {
        format!("{s:.1} s")
    } else if s < 60.0 {
        format!("{s:.0} s")
    } else if s < 3600.0 {
        format!("{:.0} min", s / 60.0)
    } else {
        format!("{:.0} h", s / 3600.0)
    }
}

/// "5 m", "3 h", "2 d"
pub fn ago(started: i64, unix_now: i64) -> String {
    let s = (unix_now - started).max(0);
    if s < 3600 {
        format!("{} m", (s / 60).max(1))
    } else if s < 86400 {
        format!("{} h", s / 3600)
    } else {
        format!("{} d", s / 86400)
    }
}

pub fn mode_title(m: Mode) -> &'static str {
    match m {
        Mode::DryRun => "Dry-run",
        Mode::Background => "Background",
        Mode::Drive => "Drive",
        Mode::Guide => "Guide",
    }
}

pub fn mode_note(m: Mode) -> &'static str {
    match m {
        Mode::DryRun => "Shows what it would do. Nothing is clicked.",
        Mode::Background => "Acts in your apps while you keep working. Your pointer stays put.",
        Mode::Drive => "Uses your real mouse and keyboard. Move to take over.",
        Mode::Guide => "Explains, points and draws. You do the clicking; it never acts.",
    }
}

pub const MODES: [Mode; 4] = [Mode::DryRun, Mode::Background, Mode::Drive, Mode::Guide];

fn normalize_app_stem(name: &str) -> &str {
    let trimmed = name.trim();
    let base = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    if base.len() >= 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
        &base[..base.len() - 4]
    } else {
        base
    }
}

/// Whether Drive mode may restore foreground focus from Freefall's hidden
/// popover back to `target_app`. In Private (`CaptureMode::App`) mode, only
/// windows belonging to the bound `private_app` may be brought forward so
/// another unshared app is never activated.
pub fn should_restore_drive_target(
    effective_mode: Mode,
    capture_mode: crate::ui::store::CaptureMode,
    private_app: &str,
    target_app: Option<&str>,
) -> bool {
    if effective_mode != Mode::Drive {
        return false;
    }
    if capture_mode != crate::ui::store::CaptureMode::App {
        return true;
    }
    let want = normalize_app_stem(private_app);
    let Some(got) = target_app.map(normalize_app_stem).filter(|s| !s.is_empty()) else {
        return false;
    };
    !want.is_empty() && got.eq_ignore_ascii_case(want)
}
