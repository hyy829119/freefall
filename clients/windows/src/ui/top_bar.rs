//! Top-center floating control bar (Dynamic-Island style capsule pill),
//! 100% OS-neutral so layout, hit-testing, and positioning compile and test
//! on macOS, Linux, and Windows.
//!
//! Always rendered with `WDA_EXCLUDEFROMCAPTURE` on Windows so it never
//! appears in screenshots sent to any model, and created with
//! `WS_EX_NOACTIVATE` so clicking Mic, Stop, Display Switch, or Mode never
//! steals keyboard focus from the user's active app.

use super::draw::{Align, Glyph, Hit, Measure, Op, Rect, Scene};
use super::model::{self, Model, Status};
use super::store::{CaptureDisplay, CaptureMode};
use super::theme::{BuddyState, Font, Palette, Rgba};

pub const EXPANDED_HEIGHT: f32 = 58.0;
pub const COLLAPSED_HEIGHT: f32 = 34.0;
const PILL_H: f32 = 38.0;
const PILL_Y: f32 = 6.0;
const PAD_X: f32 = 12.0;

/// External facts needed to lay out the top-center control bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopBarFacts<'a> {
    pub capture_mode: CaptureMode,
    pub capture_display: CaptureDisplay,
    pub private_app: &'a str,
    pub monitor_count: usize,
    pub collapsed: bool,
    pub hover: Option<Hit>,
    /// True briefly (~1.2 s) right after switching displays so the screen pill highlights cleanly.
    pub display_flash: bool,
}

/// Exact visible pill rectangle inside the scene canvas (used by `WM_NCHITTEST`
/// so transparent shadow margins never swallow clicks on browser tabs behind the bar).
pub fn pill_rect(scene_width: f32, collapsed: bool) -> Rect {
    if collapsed {
        Rect::new(8.0, 2.0, (scene_width - 16.0).max(0.0), 22.0)
    } else {
        Rect::new(PAD_X, PILL_Y, (scene_width - 2.0 * PAD_X).max(0.0), PILL_H)
    }
}

/// Allocation-free discriminant tag for hashing top-bar hover state at 60 Hz.
pub fn hover_tag(hit: Option<Hit>) -> u8 {
    match hit {
        None => 0,
        Some(Hit::TopBarOpen) => 1,
        Some(Hit::TopBarMic) => 2,
        Some(Hit::Stop) => 3,
        Some(Hit::LiveToggle) => 4,
        Some(Hit::TopBarSwitchDisplay) => 5,
        Some(Hit::TopBarCycleMode) => 6,
        Some(Hit::Settings) => 7,
        Some(Hit::TopBarToggleCollapse) => 8,
        Some(_) => 9,
    }
}

/// Concise label shown on the screen/scope switcher pill.
/// Clamps stale `Display(N)` selections back to `Primary display` if monitor `N` was unplugged.
pub fn display_chip_label(
    capture_mode: CaptureMode,
    capture_display: CaptureDisplay,
    private_app: &str,
    monitor_count: usize,
) -> String {
    match capture_mode {
        CaptureMode::App => {
            let trimmed = private_app.trim();
            if trimmed.is_empty() {
                "Private mode".to_string()
            } else {
                let short: String = if trimmed.chars().count() > 12 {
                    format!("{}\u{2026}", trimmed.chars().take(11).collect::<String>())
                } else {
                    trimmed.to_string()
                };
                format!("App: {short}")
            }
        }
        CaptureMode::Screen => match capture_display {
            CaptureDisplay::Display(n) if (n as usize) > monitor_count.max(1) => "Primary display".to_string(),
            other => other.label(),
        },
    }
}

/// Short status text shown beside the Drop icon on the left side of the bar.
pub fn status_chip_label(m: &Model) -> &'static str {
    if m.confirm.is_some() {
        "Confirm"
    } else if m.transcribing {
        "Transcribing\u{2026}"
    } else if m.listening {
        "Listening\u{2026}"
    } else if m.local_live {
        "Local Live"
    } else if m.live {
        "Live"
    } else if m.busy() {
        match m.buddy {
            BuddyState::Thinking => "Thinking",
            BuddyState::Working => "Working",
            BuddyState::Waiting => "Waiting",
            _ => "Working",
        }
    } else {
        "Freefall"
    }
}

/// Top-center physical pixel origin `(x, y)` for the bar within a monitor's work area.
pub fn origin_for_work_area(
    work_left: i32,
    work_right: i32,
    work_top: i32,
    scene_width: f32,
    scale: f32,
    collapsed: bool,
) -> (i32, i32) {
    let s = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let px_w = (scene_width * s).ceil() as i32;
    let work_w = (work_right - work_left).max(0);
    let x = work_left + ((work_w - px_w) / 2).max(0);
    let top_margin = if collapsed { 2.0 } else { 6.0 };
    let y = work_top + (top_margin * s).round() as i32;
    (x, y)
}

/// Lay out the top-center floating control bar (either expanded capsule or collapsed notch).
pub fn layout(m: &Model, facts: &TopBarFacts, p: &Palette, ms: &dyn Measure, now: f64) -> Scene {
    if facts.collapsed {
        return layout_collapsed(m, facts, p, ms);
    }
    layout_expanded(m, facts, p, ms, now)
}

fn layout_collapsed(m: &Model, facts: &TopBarFacts, p: &Palette, ms: &dyn Measure) -> Scene {
    let tag = if m.live {
        "Live".to_string()
    } else if m.listening {
        "Listening".to_string()
    } else if m.busy() {
        "Working".to_string()
    } else {
        display_chip_label(
            facts.capture_mode,
            facts.capture_display,
            facts.private_app,
            facts.monitor_count,
        )
    };
    let font = Font::ui(11.5, 600);
    let tw = ms.width(&tag, font).ceil().clamp(36.0, 140.0);
    let pill_w = 10.0 + 8.0 + 6.0 + tw + 12.0;
    let width = (pill_w + 16.0).ceil();
    let mut s = Scene {
        width,
        height: COLLAPSED_HEIGHT,
        ..Scene::default()
    };
    let pill = Rect::new(8.0, 2.0, pill_w, 22.0);
    let hover = facts.hover == Some(Hit::TopBarToggleCollapse);
    s.push(Op::Shadow {
        rect: pill,
        radius: 11.0,
        color: Rgba::BLACK.opacity(0.18),
        blur: 5.0,
        dy: 2.0,
    });
    s.fill(pill, 11.0, if hover { p.surface_sunken } else { p.surface });
    s.stroke(pill.inset(0.25, 0.25), 11.0, p.hairline_strong, 0.75);

    let dot = if m.status == Status::Unreachable {
        p.cutaway
    } else if m.listening || m.live {
        p.canopy
    } else if m.busy() {
        p.dot(m.buddy)
    } else if facts.capture_mode == CaptureMode::App {
        p.landed
    } else {
        p.sky
    };
    s.circle(pill.x + 14.0, pill.mid_y(), 3.5, Some(dot), None);
    s.text(
        Rect::new(pill.x + 24.0, pill.y, tw + 4.0, pill.h),
        &tag,
        font,
        p.ink,
        Align::Leading,
    );
    s.hit_area(pill, Hit::TopBarToggleCollapse);
    s
}

fn layout_expanded(m: &Model, facts: &TopBarFacts, p: &Palette, ms: &dyn Measure, now: f64) -> Scene {
    let font_main = Font::ui(12.5, 600);
    let font_chip = Font::ui(12.0, 500);
    let cy = PILL_Y + PILL_H / 2.0;
    let btn_h = 28.0;
    let btn_y = cy - btn_h / 2.0;

    // Pre-measure every segment so the outer capsule fits both English and Chinese cleanly.
    let status_lbl = status_chip_label(m);
    let status_tw = ms.width(status_lbl, font_main).ceil().clamp(42.0, 118.0);
    let open_w = 8.0 + 18.0 + 6.0 + status_tw + 10.0;

    let show_stop = m.busy() || m.confirm.is_some();
    let stop_lbl = "Stop";
    let stop_w = ms.width(stop_lbl, font_chip).ceil() + 26.0;
    let mic_w = if m.listening {
        ms.width("Listening", font_chip).ceil() + 28.0
    } else {
        28.0
    };
    let voice_w = if show_stop { stop_w } else { mic_w };

    let show_live = !show_stop || m.live;
    let live_lbl = "Live";
    let live_w = if show_live {
        ms.width(live_lbl, font_chip).ceil() + 24.0
    } else {
        0.0
    };

    let disp_lbl = display_chip_label(
        facts.capture_mode,
        facts.capture_display,
        facts.private_app,
        facts.monitor_count,
    );
    let disp_tw = ms.width(&disp_lbl, font_chip).ceil().clamp(44.0, 132.0);
    let disp_w = 8.0 + 14.0 + 5.0 + disp_tw + 16.0;

    let mode_lbl = model::mode_title(m.mode);
    let mode_tw = ms.width(mode_lbl, font_chip).ceil().clamp(34.0, 96.0);
    let mode_w = 9.0 + mode_tw + 16.0;

    let gear_w = 26.0;
    let collapse_w = 24.0;

    let gap = 5.0;
    let div_space = 11.0; // 5 + 1 + 5
    let inner_w = 6.0
        + open_w
        + gap
        + voice_w
        + if show_live { gap + live_w } else { 0.0 }
        + div_space
        + disp_w
        + gap
        + mode_w
        + div_space
        + gear_w
        + 2.0
        + collapse_w
        + 6.0;

    let width = (inner_w + 2.0 * PAD_X).ceil();
    let mut s = Scene {
        width,
        height: EXPANDED_HEIGHT,
        ..Scene::default()
    };

    let pill = Rect::new(PAD_X, PILL_Y, inner_w, PILL_H);
    let pill_r = PILL_H / 2.0;
    s.push(Op::Shadow {
        rect: pill,
        radius: pill_r,
        color: Rgba::BLACK.opacity(0.22),
        blur: 8.0,
        dy: 3.0,
    });
    s.fill(pill, pill_r, p.surface);
    s.stroke(pill.inset(0.25, 0.25), pill_r, p.hairline_strong, 0.75);

    let mut x = pill.x + 6.0;

    // 1. Brand Drop + Status / Open Command Box
    let open_r = Rect::new(x, btn_y, open_w, btn_h);
    if facts.hover == Some(Hit::TopBarOpen) {
        s.fill(open_r, 14.0, p.surface_sunken);
    }
    let shimmer = matches!(m.buddy, BuddyState::Thinking | BuddyState::Working).then(|| ((now * 0.9) % 1.0) as f32);
    s.push(Op::Drop {
        x: open_r.x + 6.0,
        y: cy - 9.0,
        size: 18.0,
        state: m.buddy,
        shimmer,
    });
    s.text(
        Rect::new(open_r.x + 29.0, open_r.y, status_tw + 4.0, open_r.h),
        status_lbl,
        font_main,
        if m.status == Status::Unreachable {
            p.cutaway
        } else {
            p.ink
        },
        Align::Leading,
    );
    s.hit_area(open_r, Hit::TopBarOpen);
    x += open_w + gap;

    // 2. Voice / Stop button
    let voice_r = Rect::new(x, btn_y, voice_w, btn_h);
    if show_stop {
        let fill = if facts.hover == Some(Hit::Stop) {
            p.cutaway.opacity(0.86)
        } else {
            p.cutaway
        };
        s.fill(voice_r, 14.0, fill);
        s.glyph(Glyph::Square, voice_r.x + 12.0, cy, 9.0, Rgba::WHITE);
        s.text(
            Rect::new(voice_r.x + 20.0, voice_r.y, voice_r.w - 24.0, voice_r.h),
            stop_lbl,
            font_chip,
            Rgba::WHITE,
            Align::Leading,
        );
        s.hit_area(voice_r, Hit::Stop);
    } else if m.listening {
        let fill = if facts.hover == Some(Hit::TopBarMic) {
            p.canopy.opacity(0.86)
        } else {
            p.canopy
        };
        s.fill(voice_r, 14.0, fill);
        s.glyph(Glyph::Mic, voice_r.x + 13.0, cy, 12.0, Rgba::WHITE);
        s.text(
            Rect::new(voice_r.x + 22.0, voice_r.y, voice_r.w - 26.0, voice_r.h),
            "Listening",
            font_chip,
            Rgba::WHITE,
            Align::Leading,
        );
        s.hit_area(voice_r, Hit::TopBarMic);
    } else {
        let fill = if facts.hover == Some(Hit::TopBarMic) {
            p.surface_sunken
        } else {
            p.ink.opacity(0.05)
        };
        s.fill(voice_r, 14.0, fill);
        s.glyph(Glyph::Mic, voice_r.mid_x(), cy, 13.0, p.ink);
        s.hit_area(voice_r, Hit::TopBarMic);
    }
    x += voice_w;

    // 3. Live Toggle Chip
    if show_live {
        x += gap;
        let live_r = Rect::new(x, btn_y, live_w, btn_h);
        let fill = if m.live {
            if facts.hover == Some(Hit::LiveToggle) {
                p.canopy.opacity(0.24)
            } else {
                p.canopy.opacity(0.16)
            }
        } else if facts.hover == Some(Hit::LiveToggle) {
            p.surface_sunken
        } else {
            p.ink.opacity(0.05)
        };
        s.fill(live_r, 14.0, fill);
        if m.live {
            s.stroke(live_r.inset(0.25, 0.25), 14.0, p.canopy.opacity(0.6), 0.75);
        }
        s.circle(
            live_r.x + 10.0,
            cy,
            3.2,
            Some(if m.live { p.canopy } else { p.ink3 }),
            None,
        );
        s.text(
            Rect::new(live_r.x + 17.0, live_r.y, live_r.w - 21.0, live_r.h),
            live_lbl,
            font_chip,
            if m.live { p.canopy } else { p.ink },
            Align::Leading,
        );
        s.hit_area(live_r, Hit::LiveToggle);
        x += live_w;
    }

    // Divider 1
    x += 5.0;
    s.push(Op::Line {
        from: (x + 0.5, pill.y + 9.0),
        to: (x + 0.5, pill.bottom() - 9.0),
        color: p.hairline,
        width: 1.0,
    });
    x += 6.0;

    // 4. Screen / Scope Switcher pill
    let disp_r = Rect::new(x, btn_y, disp_w, btn_h);
    let disp_hover = facts.hover == Some(Hit::TopBarSwitchDisplay);
    let disp_fill = if disp_hover {
        p.surface_sunken
    } else if facts.display_flash {
        if facts.capture_mode == CaptureMode::App {
            p.landed.opacity(0.24)
        } else {
            p.sky.opacity(0.24)
        }
    } else if facts.capture_mode == CaptureMode::App {
        p.landed.opacity(0.12)
    } else {
        p.sky.opacity(0.10)
    };
    s.fill(disp_r, 14.0, disp_fill);
    if facts.display_flash {
        let ring = if facts.capture_mode == CaptureMode::App {
            p.landed
        } else {
            p.sky
        };
        s.stroke(disp_r.inset(0.25, 0.25), 14.0, ring.opacity(0.85), 1.25);
    }
    let (disp_glyph, disp_color) = if facts.capture_mode == CaptureMode::App {
        (Glyph::Lock, p.landed)
    } else {
        (Glyph::Screen, p.sky)
    };
    s.glyph(disp_glyph, disp_r.x + 14.0, cy, 12.0, disp_color);
    s.text(
        Rect::new(disp_r.x + 25.0, disp_r.y, disp_tw + 2.0, disp_r.h),
        &disp_lbl,
        font_chip,
        p.ink,
        Align::Leading,
    );
    s.glyph(Glyph::Updown, disp_r.right() - 9.0, cy, 8.0, p.ink2);
    s.hit_area(disp_r, Hit::TopBarSwitchDisplay);
    x += disp_w + gap;

    // 5. Mode Switcher pill
    let mode_r = Rect::new(x, btn_y, mode_w, btn_h);
    let drive = m.mode == freefall_client_core::protocol::Mode::Drive;
    let mode_fill = if facts.hover == Some(Hit::TopBarCycleMode) {
        p.surface_sunken
    } else if drive {
        p.hold.opacity(0.16)
    } else {
        p.ink.opacity(0.05)
    };
    s.fill(mode_r, 14.0, mode_fill);
    if drive {
        s.stroke(mode_r.inset(0.25, 0.25), 14.0, p.hold.opacity(0.55), 0.75);
    }
    s.text(
        Rect::new(mode_r.x + 8.0, mode_r.y, mode_tw + 2.0, mode_r.h),
        mode_lbl,
        font_chip,
        if drive { p.hold } else { p.ink },
        Align::Leading,
    );
    s.glyph(Glyph::Updown, mode_r.right() - 8.5, cy, 8.0, p.ink2);
    s.hit_area(mode_r, Hit::TopBarCycleMode);
    x += mode_w;

    // Divider 2
    x += 5.0;
    s.push(Op::Line {
        from: (x + 0.5, pill.y + 9.0),
        to: (x + 0.5, pill.bottom() - 9.0),
        color: p.hairline,
        width: 1.0,
    });
    x += 6.0;

    // 6. Settings Gear button
    let gear_r = Rect::new(x, btn_y, gear_w, btn_h);
    if facts.hover == Some(Hit::Settings) {
        s.fill(gear_r, 13.0, p.surface_sunken);
    }
    s.glyph(
        Glyph::Gear,
        gear_r.mid_x(),
        cy,
        13.5,
        if facts.hover == Some(Hit::Settings) {
            p.ink
        } else {
            p.ink2
        },
    );
    s.hit_area(gear_r, Hit::Settings);
    x += gear_w + 2.0;

    // 7. Collapse toggle (subtle top-bar hide handle)
    let col_r = Rect::new(x, btn_y, collapse_w, btn_h);
    if facts.hover == Some(Hit::TopBarToggleCollapse) {
        s.fill(col_r, 12.0, p.surface_sunken);
    }
    let handle_c = if facts.hover == Some(Hit::TopBarToggleCollapse) {
        p.ink
    } else {
        p.ink3
    };
    s.push(Op::Line {
        from: (col_r.mid_x() - 4.5, cy - 1.5),
        to: (col_r.mid_x() + 4.5, cy - 1.5),
        color: handle_c,
        width: 1.5,
    });
    s.push(Op::Line {
        from: (col_r.mid_x() - 3.0, cy + 2.0),
        to: (col_r.mid_x() + 3.0, cy + 2.0),
        color: handle_c.opacity(0.65),
        width: 1.3,
    });
    s.hit_area(col_r, Hit::TopBarToggleCollapse);

    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::draw::Estimate;

    fn facts() -> TopBarFacts<'static> {
        TopBarFacts {
            capture_mode: CaptureMode::Screen,
            capture_display: CaptureDisplay::AutoFollowCursor,
            private_app: "",
            monitor_count: 2,
            collapsed: false,
            hover: None,
            display_flash: false,
        }
    }

    #[test]
    fn expanded_top_bar_hits_are_present_and_non_overlapping() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let sc = layout(&m, &facts(), &Palette::light(), &Estimate, 0.0);
        assert!(sc.width > 200.0 && sc.height == EXPANDED_HEIGHT);
        for expected in [
            Hit::TopBarOpen,
            Hit::TopBarMic,
            Hit::LiveToggle,
            Hit::TopBarSwitchDisplay,
            Hit::TopBarCycleMode,
            Hit::Settings,
            Hit::TopBarToggleCollapse,
        ] {
            let r = sc
                .hits
                .iter()
                .find(|(_, h)| *h == expected)
                .unwrap_or_else(|| panic!("missing hit {expected:?}"))
                .0;
            assert_eq!(sc.hit(r.mid_x(), r.mid_y()), Some(expected));
        }
        // Adjacent hit boxes must not overlap horizontally.
        for pair in sc.hits.windows(2) {
            assert!(
                pair[0].0.right() <= pair[1].0.x + 0.5,
                "overlap between {:?} and {:?}",
                pair[0].1,
                pair[1].1
            );
        }
    }

    #[test]
    fn busy_top_bar_swaps_mic_for_stop_button() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        m.apply(
            crate::ui::model::SessionEvent::TaskUpdated {
                title: "Open Notepad".into(),
                state: "active".into(),
                origin: Some("user".into()),
            },
            1.0,
            100,
        );
        m.set_buddy(BuddyState::Working, "Working", 1.0);
        let sc = layout(&m, &facts(), &Palette::dark(), &Estimate, 1.5);
        assert!(sc.hits.iter().any(|(_, h)| *h == Hit::Stop));
        assert!(sc.hits.iter().all(|(_, h)| *h != Hit::TopBarMic));
    }

    #[test]
    fn collapsed_top_bar_is_compact_and_expands_on_click() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let f = TopBarFacts {
            collapsed: true,
            capture_display: CaptureDisplay::Display(2),
            ..facts()
        };
        let sc = layout(&m, &f, &Palette::light(), &Estimate, 0.0);
        assert_eq!(sc.height, COLLAPSED_HEIGHT);
        assert!(sc.texts().contains(&"Display 2"));
        assert_eq!(sc.hits.len(), 1);
        assert_eq!(sc.hits[0].1, Hit::TopBarToggleCollapse);
    }

    #[test]
    fn private_mode_display_chip_shows_app_or_fallback_and_clamps_unplugged_monitor() {
        assert_eq!(
            display_chip_label(CaptureMode::App, CaptureDisplay::Primary, "Notepad", 2),
            "App: Notepad"
        );
        assert_eq!(
            display_chip_label(CaptureMode::App, CaptureDisplay::Primary, "", 2),
            "Private mode"
        );
        assert_eq!(
            display_chip_label(CaptureMode::Screen, CaptureDisplay::Display(2), "Notepad", 2),
            "Display 2"
        );
        // When monitor 2 is unplugged (monitor_count == 1), label falls back to Primary display.
        assert_eq!(
            display_chip_label(CaptureMode::Screen, CaptureDisplay::Display(2), "", 1),
            "Primary display"
        );
    }

    #[test]
    fn pill_rect_excludes_transparent_shadow_margins_for_nchittest() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let sc = layout(&m, &facts(), &Palette::light(), &Estimate, 0.0);
        let pill = pill_rect(sc.width, false);
        assert!(!pill.contains(2.0, 20.0)); // left transparent shadow margin
        assert!(!pill.contains(sc.width - 2.0, 20.0)); // right transparent shadow margin
        assert!(!pill.contains(sc.width / 2.0, sc.height - 2.0)); // bottom transparent shadow margin
        assert!(pill.contains(sc.width / 2.0, PILL_Y + PILL_H / 2.0));
        for (r, _) in &sc.hits {
            assert!(r.x >= pill.x && r.right() <= pill.right() + 0.5);
            assert!(r.y >= pill.y && r.bottom() <= pill.bottom() + 0.5);
        }

        let sc_col = layout(
            &m,
            &TopBarFacts {
                collapsed: true,
                ..facts()
            },
            &Palette::light(),
            &Estimate,
            0.0,
        );
        let pill_col = pill_rect(sc_col.width, true);
        assert!(!pill_col.contains(sc_col.width / 2.0, sc_col.height - 1.0));
        assert!(pill_col.contains(sc_col.width / 2.0, 12.0));
    }

    #[test]
    fn display_flash_adds_accent_border_and_hover_tags_are_distinct() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let sc_plain = layout(&m, &facts(), &Palette::light(), &Estimate, 0.0);
        let sc_flash = layout(
            &m,
            &TopBarFacts {
                display_flash: true,
                ..facts()
            },
            &Palette::light(),
            &Estimate,
            0.0,
        );
        assert!(sc_flash.ops.len() > sc_plain.ops.len());
        let tags: std::collections::HashSet<u8> = [
            None,
            Some(Hit::TopBarOpen),
            Some(Hit::TopBarMic),
            Some(Hit::Stop),
            Some(Hit::LiveToggle),
            Some(Hit::TopBarSwitchDisplay),
            Some(Hit::TopBarCycleMode),
            Some(Hit::Settings),
            Some(Hit::TopBarToggleCollapse),
        ]
        .into_iter()
        .map(hover_tag)
        .collect();
        assert_eq!(tags.len(), 9);
    }

    #[test]
    fn origin_centers_horizontally_on_selected_monitor() {
        // Secondary 2560x1440 monitor at x=1920..4480, 125% DPI
        let (x, y) = origin_for_work_area(1920, 4480, 0, 400.0, 1.25, false);
        // 400 * 1.25 = 500 px wide; centered in 2560 px => 1920 + (2560 - 500) / 2 = 2950
        assert_eq!(x, 2950);
        assert_eq!(y, 8);
    }
}
