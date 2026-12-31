//! What is under a point, pure: full-screen Drive mode checks that a pointer
//! line planned on an older frame still lands on the window and control that
//! were there when that frame went out (public #2741). Frames stay mappable
//! for a minute or more (`session::KEEP_FRAMES`), and a click in full-screen
//! Drive goes to whatever window is under the point now.
//!
//! The real backend (win/input.rs) reads top-level windows with EnumWindows
//! and their child windows with EnumChildWindows, GetAncestor, IsWindowVisible
//! and GetWindowRect, and hands them here. None of these send a message to
//! the window's thread, so a hung app cannot stall the check, and no UI
//! Automation call is made (no ElementFromPoint, nothing that waits on
//! UIA_TIMEOUT_MS). The client is per-monitor DPI aware (v2), so rects and
//! points are both physical pixels; a DPI change that moves or resizes a
//! window shows as a changed rect and fails closed.
//!
//! The same hit model runs on both snapshots, so it only has to agree with
//! itself, not with every app's own hit testing: what is compared is the
//! topmost top-level window under the point and the deepest visible child
//! window under it, by handle, process and rect. An Electron, Chromium or
//! Canvas app draws its controls inside one child window, so a change inside
//! it is not seen here (and causes no refusal); a menu or popup that opened
//! or closed over the point, a window moved, resized, raised or closed, or a
//! child control that came, went or moved, is.

use std::collections::VecDeque;
use std::sync::Arc;

use freefall_client_core::plan::PlannedEvent;

/// Past this many child windows in one snapshot it is not kept whole, and a
/// check against it fails closed. Desktops have a few hundred.
pub const MAX_CHILDREN: usize = 20_000;

/// The error a pointer line gets when the screen under it changed: the brain
/// waits for a newer frame and plans again.
pub const STALE: &str = "stale_target";

/// One window as the snapshot keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Win {
    pub hwnd: isize,
    /// GetAncestor(GA_PARENT) for a child window; 0 for a top-level one.
    pub parent: isize,
    pub pid: u32,
    /// `[left, top, right, bottom]` in physical pixels.
    pub rect: [i32; 4],
    /// A top-level window mouse input passes through (WS_EX_LAYERED with
    /// WS_EX_TRANSPARENT: overlays, some tooltips). Never under a point.
    pub click_through: bool,
}

impl Win {
    fn contains(&self, x: i32, y: i32) -> bool {
        let [l, t, r, b] = self.rect;
        x >= l && x < r && y >= t && y < b
    }
}

/// The windows on screen at one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layout {
    /// On-screen top-level windows (visible, not cloaked, not minimized),
    /// topmost first.
    pub tops: Vec<Win>,
    /// Their visible child windows, each parent's children in z-order
    /// (topmost first), as EnumChildWindows walks them.
    pub children: Vec<Win>,
    /// Every child window was read (no more than MAX_CHILDREN).
    pub complete: bool,
}

/// What a click at a point would land on: the top-level window and the
/// deepest child window under it (None: the top-level window itself).
pub type Under = Option<(Win, Option<Win>)>;

impl Layout {
    pub fn new(tops: Vec<Win>, mut children: Vec<Win>) -> Self {
        let complete = children.len() <= MAX_CHILDREN;
        children.truncate(MAX_CHILDREN);
        Layout {
            tops,
            children,
            complete,
        }
    }

    /// The topmost window under the point that takes clicks, and the deepest
    /// visible child of it there, as ChildWindowFromPointEx with
    /// CWP_SKIPINVISIBLE walks down from it.
    pub fn under(&self, x: f64, y: f64) -> Under {
        let (x, y) = (x.floor() as i32, y.floor() as i32);
        let top = *self.tops.iter().find(|w| !w.click_through && w.contains(x, y))?;
        let mut control = None;
        let mut at = top.hwnd;
        // A handle loop (a child listed as its own ancestor) cannot spin:
        // each step goes one level down and there are only so many windows.
        for _ in 0..=self.children.len() {
            match self.children.iter().find(|c| c.parent == at && c.contains(x, y)) {
                Some(c) => {
                    control = Some(*c);
                    at = c.hwnd;
                }
                None => break,
            }
        }
        Some((top, control))
    }
}

/// The points a batch of planned events sends the pointer to.
pub fn points(events: &[PlannedEvent]) -> impl Iterator<Item = (f64, f64)> + '_ {
    events.iter().filter_map(|e| match e {
        PlannedEvent::MouseMove { x, y } => Some((*x, *y)),
        _ => None,
    })
}

/// Whether every point of `events` lands on the same window and control in
/// `now` as in `then`. Fails closed on a snapshot that was not read whole.
pub fn same_under(then: &Layout, now: &Layout, events: &[PlannedEvent]) -> Result<(), &'static str> {
    if !then.complete || !now.complete {
        return Err(STALE);
    }
    for (x, y) in points(events) {
        if then.under(x, y) != now.under(x, y) {
            return Err(STALE);
        }
    }
    Ok(())
}

/// The layout of each frame the session can still map, by seq. Consecutive
/// frames of an unchanged desktop share one snapshot.
#[derive(Debug, Default)]
pub struct FrameLayouts {
    kept: VecDeque<(u32, Arc<Layout>)>,
}

impl FrameLayouts {
    /// Frame `seq` went out with `layout` on screen; frames before
    /// `oldest_kept` are no longer mapped and are forgotten.
    pub fn sent(&mut self, seq: u32, oldest_kept: u32, layout: Layout) {
        while self.kept.front().is_some_and(|(s, _)| *s < oldest_kept) {
            self.kept.pop_front();
        }
        let shared = match self.kept.back() {
            Some((_, last)) if **last == layout => Arc::clone(last),
            _ => Arc::new(layout),
        };
        self.kept.push_back((seq, shared));
    }

    /// How many frames are remembered, and how many distinct snapshots.
    pub fn counts(&self) -> (usize, usize) {
        let mut distinct = 0;
        let mut last: Option<&Arc<Layout>> = None;
        for (_, l) in &self.kept {
            if !last.is_some_and(|p| Arc::ptr_eq(p, l)) {
                distinct += 1;
            }
            last = Some(l);
        }
        (self.kept.len(), distinct)
    }

    /// Before a pointer line planned on frame `seq` is posted: its points
    /// land where they did then. `dragging`: the agent holds a mouse button
    /// from an earlier line, so windows under the pointer may be moving with
    /// it on purpose; not checked. A frame with no snapshot fails closed.
    pub fn check(
        &self,
        seq: u32,
        events: &[PlannedEvent],
        dragging: bool,
        now: impl FnOnce() -> Layout,
    ) -> Result<(), String> {
        if dragging || points(events).next().is_none() {
            return Ok(());
        }
        let then = self.kept.iter().find(|(s, _)| *s == seq).ok_or(STALE)?;
        same_under(&then.1, &now(), events).map_err(String::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::lines::Button;

    fn top(hwnd: isize, rect: [i32; 4]) -> Win {
        Win {
            hwnd,
            parent: 0,
            pid: hwnd as u32 * 10,
            rect,
            click_through: false,
        }
    }

    fn child(hwnd: isize, parent: isize, rect: [i32; 4]) -> Win {
        Win {
            parent,
            ..top(hwnd, rect)
        }
    }

    /// A dialog-like app with a button and a text box, over a browser whose
    /// page is one render child (Electron, Chromium, a Canvas app).
    fn desktop() -> Layout {
        Layout::new(
            vec![top(1, [100, 100, 500, 400]), top(2, [0, 0, 1920, 1080])],
            vec![
                child(11, 1, [120, 120, 220, 150]),
                child(12, 1, [120, 200, 480, 230]),
                child(21, 2, [0, 80, 1920, 1080]),
            ],
        )
    }

    fn click(x: f64, y: f64) -> Vec<PlannedEvent> {
        vec![
            PlannedEvent::MouseMove { x, y },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseUp { button: Button::Left },
        ]
    }

    #[test]
    fn a_point_lands_on_the_topmost_window_and_its_deepest_child() {
        let d = desktop();
        assert_eq!(
            d.under(130.0, 130.0).map(|(t, c)| (t.hwnd, c.map(|c| c.hwnd))),
            Some((1, Some(11)))
        );
        assert_eq!(
            d.under(300.0, 300.0).map(|(t, c)| (t.hwnd, c.map(|c| c.hwnd))),
            Some((1, None))
        );
        assert_eq!(
            d.under(800.0, 600.0).map(|(t, c)| (t.hwnd, c.map(|c| c.hwnd))),
            Some((2, Some(21)))
        );
        assert_eq!(d.under(-5.0, -5.0), None);
        // Right and bottom edges are outside, as in a RECT; points are floored.
        assert_eq!(d.under(499.9, 130.0).map(|(t, _)| t.hwnd), Some(1));
        assert_eq!(d.under(500.0, 130.0).map(|(t, _)| t.hwnd), Some(2));
    }

    #[test]
    fn nested_child_windows_are_walked_down_to_the_deepest() {
        let mut d = desktop();
        d.children.push(child(111, 11, [125, 125, 150, 145]));
        d.children.push(child(1111, 111, [126, 126, 140, 140]));
        let under = d.under(130.0, 130.0).unwrap();
        assert_eq!(under.1.map(|c| c.hwnd), Some(1111));
        // A child listed as its own parent does not spin.
        d.children.push(child(7, 7, [0, 0, 5000, 5000]));
        d.tops.insert(0, top(7, [0, 0, 10, 10]));
        assert_eq!(d.under(1.0, 1.0).map(|(t, _)| t.hwnd), Some(7));
    }

    #[test]
    fn an_unchanged_screen_passes_and_so_does_a_change_inside_one_render_child() {
        let then = desktop();
        // The page inside the browser's render child changed: same windows.
        let now = desktop();
        for (x, y) in [(130.0, 130.0), (300.0, 300.0), (800.0, 600.0), (-5.0, -5.0)] {
            assert_eq!(same_under(&then, &now, &click(x, y)), Ok(()), "{x} {y}");
        }
        // Keys and scrolls without a point are not checked at all.
        let keys = [
            PlannedEvent::KeyDown { key: "a".into() },
            PlannedEvent::Scroll { dx: 0, dy: 3 },
        ];
        let mut moved = desktop();
        moved.tops.clear();
        assert_eq!(same_under(&then, &moved, &keys), Ok(()));
    }

    #[test]
    fn a_window_raised_moved_resized_closed_or_reused_fails_closed() {
        let then = desktop();
        let raised = {
            let mut d = desktop();
            d.tops.swap(0, 1);
            d
        };
        let moved = {
            let mut d = desktop();
            d.tops[0].rect = [110, 100, 510, 400];
            d
        };
        let resized = {
            let mut d = desktop();
            d.tops[0].rect = [100, 100, 600, 400];
            d
        };
        let closed = {
            let mut d = desktop();
            d.tops.remove(0);
            d.children.retain(|c| c.parent != 1);
            d
        };
        let reused = {
            let mut d = desktop();
            d.tops[0].pid = 999; // same handle value, another process
            d
        };
        for (name, now) in [
            ("raised", raised),
            ("moved", moved),
            ("resized", resized),
            ("closed", closed),
            ("reused", reused),
        ] {
            assert_eq!(same_under(&then, &now, &click(300.0, 300.0)), Err(STALE), "{name}");
        }
    }

    #[test]
    fn a_control_that_came_went_or_moved_under_the_point_fails_closed() {
        let then = desktop();
        let gone = {
            let mut d = desktop();
            d.children.retain(|c| c.hwnd != 11);
            d
        };
        let other = {
            let mut d = desktop();
            d.children[0].hwnd = 13; // another button in the same place
            d
        };
        let shifted = {
            let mut d = desktop();
            d.children[0].rect = [120, 125, 220, 155];
            d
        };
        for (name, now) in [("gone", gone), ("other", other), ("shifted", shifted)] {
            assert_eq!(same_under(&then, &now, &click(130.0, 130.0)), Err(STALE), "{name}");
        }
        // A control that appeared under the point.
        let mut came = desktop();
        came.children.push(child(14, 1, [250, 250, 350, 350]));
        assert_eq!(same_under(&then, &came, &click(300.0, 300.0)), Err(STALE));
        // A change elsewhere in the same window does not refuse a click here.
        assert_eq!(same_under(&then, &came, &click(130.0, 130.0)), Ok(()));
    }

    #[test]
    fn a_menu_that_opened_or_closed_over_the_point_fails_closed_but_one_still_open_passes() {
        let then = desktop();
        let mut with_menu = desktop();
        with_menu.tops.insert(0, top(30, [280, 280, 420, 380])); // #32768
        assert_eq!(same_under(&then, &with_menu, &click(300.0, 300.0)), Err(STALE));
        assert_eq!(same_under(&with_menu, &then, &click(300.0, 300.0)), Err(STALE));
        assert_eq!(same_under(&with_menu, &with_menu.clone(), &click(300.0, 300.0)), Ok(()));
        // Clicks beside the menu are unaffected.
        assert_eq!(same_under(&then, &with_menu, &click(130.0, 130.0)), Ok(()));
    }

    #[test]
    fn a_click_through_overlay_is_never_under_the_point() {
        let then = desktop();
        let mut now = desktop();
        now.tops.insert(
            0,
            Win {
                click_through: true,
                ..top(40, [0, 0, 1920, 1080])
            },
        );
        assert_eq!(same_under(&then, &now, &click(130.0, 130.0)), Ok(()));
    }

    #[test]
    fn every_point_of_a_drag_is_checked() {
        let then = desktop();
        let mut now = desktop();
        now.tops[1].rect = [0, 0, 1900, 1080]; // the window under the drop point resized
        let drag = vec![
            PlannedEvent::MouseMove { x: 130.0, y: 130.0 },
            PlannedEvent::MouseDown { button: Button::Left },
            PlannedEvent::MouseMove { x: 800.0, y: 600.0 },
            PlannedEvent::MouseUp { button: Button::Left },
        ];
        assert_eq!(same_under(&then, &now, &drag), Err(STALE));
        assert_eq!(same_under(&then, &now, &drag[..2]), Ok(()));
    }

    #[test]
    fn a_snapshot_that_was_not_read_whole_fails_closed() {
        let then = desktop();
        let mut many = vec![child(5, 1, [0, 0, 1, 1]); MAX_CHILDREN + 1];
        many[0].hwnd = 6;
        let now = Layout::new(desktop().tops, many);
        assert!(!now.complete);
        assert_eq!(now.children.len(), MAX_CHILDREN);
        assert_eq!(same_under(&then, &now, &click(300.0, 300.0)), Err(STALE));
        assert_eq!(same_under(&now, &then, &click(300.0, 300.0)), Err(STALE));
    }

    #[test]
    fn frame_layouts_check_against_the_named_frame_and_fail_closed_without_one() {
        let mut f = FrameLayouts::default();
        f.sent(1, 1, desktop());
        let mut raised = desktop();
        raised.tops.swap(0, 1);
        f.sent(2, 1, raised.clone());
        // Each frame is checked against its own snapshot.
        assert_eq!(f.check(1, &click(300.0, 300.0), false, desktop), Ok(()));
        assert_eq!(
            f.check(1, &click(300.0, 300.0), false, || raised.clone()),
            Err(STALE.into())
        );
        assert_eq!(f.check(2, &click(300.0, 300.0), false, || raised.clone()), Ok(()));
        // An unknown frame fails closed; one with no point is not checked.
        assert_eq!(f.check(9, &click(300.0, 300.0), false, desktop), Err(STALE.into()));
        assert_eq!(
            f.check(9, &[PlannedEvent::KeyDown { key: "a".into() }], false, desktop),
            Ok(())
        );
        // While the agent holds a button from an earlier line, not checked.
        assert_eq!(f.check(1, &click(300.0, 300.0), true, || raised.clone()), Ok(()));
    }

    #[test]
    fn frame_layouts_forget_unmapped_frames_and_share_an_unchanged_snapshot() {
        let mut f = FrameLayouts::default();
        for seq in 1..=300 {
            f.sent(seq, seq.saturating_sub(255).max(1), desktop());
        }
        assert_eq!(f.counts(), (256, 1), "256 frames, one snapshot");
        assert_eq!(
            f.check(44, &click(300.0, 300.0), false, desktop),
            Err(STALE.into()),
            "forgotten"
        );
        assert_eq!(f.check(45, &click(300.0, 300.0), false, desktop), Ok(()));
        let mut moved = desktop();
        moved.tops[0].rect[0] += 1;
        f.sent(301, 46, moved);
        f.sent(302, 47, desktop());
        assert_eq!(f.counts(), (256, 3));
    }
}
