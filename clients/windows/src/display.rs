//! Full-screen selection (#1308). The number is a position in the startup list.
//! Once selected, only a live monitor with the same handle can supply frames.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Monitor<H> {
    pub handle: H,
    /// Physical pixels, `[left, top, right, bottom]`.
    pub rect: [i32; 4],
}

pub fn describe(index: usize, rect: [i32; 4]) -> String {
    let [x, y, right, bottom] = rect;
    let primary = if index == 0 { " (primary)" } else { "" };
    format!("{}{primary}  {}x{} at ({x}, {y})", index + 1, right - x, bottom - y)
}

pub fn select<H: Copy>(monitors: &[Monitor<H>], number: u32) -> Result<H, String> {
    number
        .checked_sub(1)
        .and_then(|i| monitors.get(i as usize))
        .map(|m| m.handle)
        .ok_or_else(|| format!("display {number} is unavailable. Run --list-displays to see the current layout."))
}

/// Choose the monitor containing physical screen coordinate `(x, y)`, falling
/// back to the primary monitor (index 0) when outside all bounds.
pub fn select_at_point<H: Copy>(monitors: &[Monitor<H>], x: i32, y: i32) -> Option<H> {
    monitors
        .iter()
        .find(|m| x >= m.rect[0] && x < m.rect[2] && y >= m.rect[1] && y < m.rect[3])
        .or_else(|| monitors.first())
        .map(|m| m.handle)
}

/// Human-friendly display labels for Settings & diagnostics (1-based, primary first).
pub fn labels<H>(monitors: &[Monitor<H>]) -> Vec<String> {
    monitors.iter().enumerate().map(|(i, m)| describe(i, m.rect)).collect()
}

/// Keep live coordinates. The one selected screen becomes the only display
/// in the session, so a replacement cannot inherit the previous selection.
pub fn restrict<H: Eq>(monitors: &mut Vec<Monitor<H>>, selected: Option<H>) {
    if let Some(handle) = selected {
        monitors.retain(|m| m.handle == handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIMARY: Monitor<u32> = Monitor {
        handle: 10,
        rect: [0, 0, 1920, 1080],
    };
    const LEFT: Monitor<u32> = Monitor {
        handle: 20,
        rect: [-1280, -200, 0, 824],
    };

    #[test]
    fn list_and_selection_use_the_same_one_based_numbers() {
        let layout = [PRIMARY, LEFT];
        assert_eq!(describe(0, PRIMARY.rect), "1 (primary)  1920x1080 at (0, 0)");
        assert_eq!(describe(1, LEFT.rect), "2  1280x1024 at (-1280, -200)");
        assert_eq!(select(&layout, 2), Ok(20));
        for id in [0, 3, u32::MAX] {
            assert!(select(&layout, id).is_err());
        }
    }

    #[test]
    fn selected_display_can_move_but_cannot_be_replaced() {
        let selected = select(&[PRIMARY, LEFT], 2).unwrap();
        let mut initial = vec![PRIMARY, LEFT];
        restrict(&mut initial, Some(selected));
        assert_eq!(initial, [LEFT]);
        let moved = Monitor {
            handle: 20,
            rect: [0, 0, 1280, 1024],
        };
        let mut layout = vec![moved, PRIMARY];
        restrict(&mut layout, Some(selected));
        assert_eq!(layout, [moved]);
        let mut replaced = vec![PRIMARY, Monitor { handle: 30, ..LEFT }];
        restrict(&mut replaced, Some(selected));
        assert!(replaced.is_empty());
    }

    #[test]
    fn explicit_display_one_does_not_switch_to_a_new_primary() {
        let selected = select(&[PRIMARY, LEFT], 1).unwrap();
        let mut layout = vec![LEFT, PRIMARY];
        restrict(&mut layout, Some(selected));
        assert_eq!(layout, [PRIMARY]);
        let mut disconnected = vec![LEFT];
        restrict(&mut disconnected, Some(selected));
        assert!(disconnected.is_empty());
    }

    #[test]
    fn the_default_keeps_all_displays_for_private_mode() {
        let mut layout = vec![PRIMARY, LEFT];
        restrict(&mut layout, None);
        assert_eq!(layout, [PRIMARY, LEFT]);
    }

    #[test]
    fn select_at_point_picks_monitor_containing_cursor_with_primary_fallback() {
        let layout = [PRIMARY, LEFT];
        assert_eq!(select_at_point(&layout, 500, 400), Some(10));
        assert_eq!(select_at_point(&layout, -400, 100), Some(20));
        // Out-of-bounds falls back to primary.
        assert_eq!(select_at_point(&layout, 9999, 9999), Some(10));
        assert_eq!(select_at_point::<u32>(&[], 0, 0), None);
        assert_eq!(labels(&layout).len(), 2);
    }
}
