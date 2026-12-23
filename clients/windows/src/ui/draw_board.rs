//! On-screen drawing board and layout (`docs/draw.md`), OS-neutral mirror of
//! `DrawLayer.swift` and `DrawOverlay.swift`. Holds live drawings, enforces
//! `MAX_ON_SCREEN` (24) and `MAX_KEPT` (8), fades non-kept items after 6 s,
//! performs click-through-aware hit testing, and builds a display [`Scene`]
//! for the transparent Windows overlay.

use freefall_client_core::draw::{DEFAULT_LIFE_S, DrawShape, DrawSpec, MAX_KEPT, MAX_ON_SCREEN};
use freefall_client_core::plan::Mapping;
use freefall_client_core::protocol::{DrawBy, DrawEvent, DrawKind, InkDraw, InkShape};
use freefall_client_core::session::DrawAction;

use super::draw::{Align, Glyph, Measure, Op, Paint, Rect, Scene};
use super::theme::{Font, Palette, Rgba, hex, radius};

const MARK_D: f32 = 14.0;
const MARK_SPAN: f32 = 18.0;
const BADGE_D: f32 = 26.0;
const CARD_WIDTH: f32 = 260.0;
const ANSWER_WIDTH: f32 = 380.0;
const ANSWER_MAX_HEIGHT: f32 = 420.0;
const CLOSE_D: f32 = 18.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardHit {
    Close(u64),
    Copy(u64),
    Shape(u64),
    Card(u64),
}

impl BoardHit {
    pub fn id(self) -> u64 {
        match self {
            BoardHit::Close(id) | BoardHit::Copy(id) | BoardHit::Shape(id) | BoardHit::Card(id) => id,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DrawItem {
    pub id: u64,
    pub spec: DrawSpec,
    /// Bounding rect in global DIPs `[x, y, w, h]`.
    pub rect: [f64; 4],
    /// Polyline / endpoints in global DIPs (for line, arrow, stroke, pen, marker).
    pub points: Vec<(f64, f64)>,
    /// Anchor point in global DIPs (center of badge, label anchor, card target).
    pub anchor: (f64, f64),
    pub created_at: f64,
    /// `None` when `spec.keep == true`.
    pub ttl: Option<f64>,
    pub display: u32,
}

impl DrawItem {
    pub fn name(&self) -> Option<&str> {
        self.spec.id.as_deref()
    }

    pub fn is_card(&self) -> bool {
        matches!(self.spec.shape, DrawShape::Card | DrawShape::Answer)
    }

    pub fn opacity(&self, now: f64) -> f32 {
        let age = (now - self.created_at).max(0.0);
        let fade_in = (age / 0.16).clamp(0.0, 1.0) as f32;
        let fade_out = match self.ttl {
            None => 1.0,
            Some(life) if age <= life => 1.0,
            Some(life) => (1.0 - (age - life) / 0.45).clamp(0.0, 1.0) as f32,
        };
        fade_in * fade_out
    }

    pub fn is_expired(&self, now: f64) -> bool {
        self.ttl.is_some_and(|life| now - self.created_at > life + 0.5)
    }

    pub fn progress(&self, now: f64) -> f32 {
        let age = (now - self.created_at).max(0.0);
        let dur = if self.spec.shape.paced() {
            let speed = self.spec.speed.unwrap_or(700) as f64;
            let len = path_length(&self.points).max(40.0);
            (len / speed).clamp(0.18, 2.2)
        } else if self.is_card() {
            0.20
        } else {
            0.28
        };
        (age / dur).clamp(0.0, 1.0) as f32
    }

    pub fn color(&self, p: &Palette) -> Rgba {
        parse_color(self.spec.color.as_deref(), p.canopy)
    }

    pub fn line_width(&self) -> f32 {
        if let Some(w) = self.spec.width {
            return w as f32;
        }
        match self.spec.shape {
            DrawShape::Marker => 16.0,
            DrawShape::Arrow | DrawShape::Stroke | DrawShape::Pen => 3.5,
            _ => 3.0,
        }
    }
}

pub fn parse_color(name: Option<&str>, fallback: Rgba) -> Rgba {
    let Some(s) = name else { return fallback };
    match s.to_ascii_lowercase().as_str() {
        "red" => hex(0xE5484D, 1.0),
        "orange" => hex(0xF76808, 1.0),
        "yellow" => hex(0xF5D90A, 1.0),
        "green" => hex(0x30A46C, 1.0),
        "mint" => hex(0x2EC4B6, 1.0),
        "teal" => hex(0x12A594, 1.0),
        "cyan" => hex(0x00A2C7, 1.0),
        "blue" => hex(0x0090FF, 1.0),
        "indigo" => hex(0x3E63DD, 1.0),
        "purple" => hex(0x8E4EC6, 1.0),
        "pink" => hex(0xE93D82, 1.0),
        "brown" => hex(0xAD7F58, 1.0),
        "gray" => hex(0x8B8D98, 1.0),
        "white" => Rgba::WHITE,
        "black" => Rgba::BLACK,
        raw if raw.starts_with('#') && (raw.len() == 7 || raw.len() == 9) => {
            let r = u8::from_str_radix(&raw[1..3], 16).unwrap_or(255) as f32 / 255.0;
            let g = u8::from_str_radix(&raw[3..5], 16).unwrap_or(255) as f32 / 255.0;
            let b = u8::from_str_radix(&raw[5..7], 16).unwrap_or(255) as f32 / 255.0;
            let a = if raw.len() == 9 {
                u8::from_str_radix(&raw[7..9], 16).unwrap_or(255) as f32 / 255.0
            } else {
                1.0
            };
            Rgba { r, g, b, a }
        }
        _ => fallback,
    }
}

fn path_length(pts: &[(f64, f64)]) -> f64 {
    pts.windows(2).map(|w| (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1)).sum()
}

fn map_pt(x: i64, y: i64, m: Option<Mapping>) -> (f64, f64) {
    match m {
        Some(map) => {
            let sx = map.region[2] / map.frame[0].max(1) as f64;
            let sy = map.region[3] / map.frame[1].max(1) as f64;
            (map.region[0] + x as f64 * sx, map.region[1] + y as f64 * sy)
        }
        None => (x as f64, y as f64),
    }
}

fn map_rect(x: i64, y: i64, w: i64, h: i64, m: Option<Mapping>) -> [f64; 4] {
    match m {
        Some(map) => {
            let sx = map.region[2] / map.frame[0].max(1) as f64;
            let sy = map.region[3] / map.frame[1].max(1) as f64;
            [
                map.region[0] + x as f64 * sx,
                map.region[1] + y as f64 * sy,
                w as f64 * sx,
                h as f64 * sy,
            ]
        }
        None => [x as f64, y as f64, w as f64, h as f64],
    }
}

/// Ephemeral click-through visual feedback pulse for real-time user situational
/// awareness (expanding click ripple, drag trajectory arc, or target ring).
/// Always excluded from screen capture (`WDA_EXCLUDEFROMCAPTURE`) when shown
/// alone and never hit-tested so real OS clicks pass straight through.
#[derive(Debug, Clone, PartialEq)]
pub enum ActionPulseKind {
    /// Concentric expanding ring at global physical pixel `(x, y)`.
    ClickRipple { x: f64, y: f64, secondary: bool },
    /// Brief glowing trajectory line from `(x1, y1)` to `(x2, y2)`.
    DragTrail { x1: f64, y1: f64, x2: f64, y2: f64 },
    /// Subtle focus ring around a target rectangle `[x, y, w, h]`.
    TargetRing { rect: [f64; 4] },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActionPulse {
    pub kind: ActionPulseKind,
    pub created_at: f64,
    pub duration: f64,
}

impl ActionPulse {
    pub const CLICK_DURATION_S: f64 = 0.40;
    pub const DRAG_DURATION_S: f64 = 0.50;
    pub const RING_DURATION_S: f64 = 0.42;

    pub fn progress(&self, now: f64) -> f32 {
        let dur = self.duration.max(0.05);
        ((now - self.created_at) / dur).clamp(0.0, 1.0) as f32
    }

    pub fn is_expired(&self, now: f64) -> bool {
        now - self.created_at >= self.duration
    }

    fn bounds_rect(&self) -> [f64; 4] {
        match self.kind {
            ActionPulseKind::ClickRipple { x, y, .. } => [x - 40.0, y - 40.0, 80.0, 80.0],
            ActionPulseKind::DragTrail { x1, y1, x2, y2 } => {
                let min_x = x1.min(x2) - 24.0;
                let min_y = y1.min(y2) - 24.0;
                [min_x, min_y, (x1.max(x2) - min_x) + 24.0, (y1.max(y2) - min_y) + 24.0]
            }
            ActionPulseKind::TargetRing { rect } => [rect[0] - 12.0, rect[1] - 12.0, rect[2] + 24.0, rect[3] + 24.0],
        }
    }
}

const MAX_PULSES: usize = 16;

#[derive(Debug, Default)]
pub struct DrawBoard {
    next_id: u64,
    revision: u64,
    pub items: Vec<DrawItem>,
    pub pulses: Vec<ActionPulse>,
    pub paused: bool,
    pub hover: Option<u64>,
}

impl DrawBoard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn animating(&self, now: f64) -> bool {
        !self.pulses.is_empty()
            || self.items.iter().any(|it| {
                it.progress(now) < 1.0
                    || it.opacity(now) < 1.0
                    || it.ttl.is_some_and(|life| now - it.created_at >= life - 0.05)
            })
    }

    fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.pulses.is_empty()
    }

    /// True when only ephemeral click-through action pulses are present (no model drawings).
    pub fn has_only_pulses(&self) -> bool {
        self.items.is_empty() && !self.pulses.is_empty()
    }

    /// Add an ephemeral click ripple at global physical coordinates `(x, y)`.
    pub fn add_click_ripple(&mut self, x: f64, y: f64, secondary: bool, now: f64) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        self.push_pulse(ActionPulse {
            kind: ActionPulseKind::ClickRipple { x, y, secondary },
            created_at: now,
            duration: ActionPulse::CLICK_DURATION_S,
        });
    }

    /// Add an ephemeral drag trajectory flash from `(x1, y1)` to `(x2, y2)`.
    pub fn add_drag_trail(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, now: f64) {
        if !x1.is_finite() || !y1.is_finite() || !x2.is_finite() || !y2.is_finite() {
            return;
        }
        self.push_pulse(ActionPulse {
            kind: ActionPulseKind::DragTrail { x1, y1, x2, y2 },
            created_at: now,
            duration: ActionPulse::DRAG_DURATION_S,
        });
    }

    /// Add an ephemeral target focus highlight around `[x, y, w, h]`.
    pub fn add_target_ring(&mut self, rect: [f64; 4], now: f64) {
        if rect.iter().any(|v| !v.is_finite()) || rect[2] < 2.0 || rect[3] < 2.0 {
            return;
        }
        self.push_pulse(ActionPulse {
            kind: ActionPulseKind::TargetRing { rect },
            created_at: now,
            duration: ActionPulse::RING_DURATION_S,
        });
    }

    fn push_pulse(&mut self, pulse: ActionPulse) {
        if self.pulses.len() >= MAX_PULSES {
            self.pulses.remove(0);
        }
        self.pulses.push(pulse);
        self.touch();
    }

    pub fn add_action(&mut self, action: DrawAction, now: f64) -> Result<(), String> {
        match action {
            DrawAction::Clear => {
                self.items.clear();
                self.hover = None;
                self.touch();
                Ok(())
            }
            DrawAction::Draw {
                spec,
                mapping,
                element_rect,
                display,
            } => {
                if self.paused {
                    return Err("draw_paused".into());
                }
                if spec.shape == DrawShape::Erase {
                    if let Some(name) = spec.id.as_deref() {
                        self.items.retain(|it| it.name() != Some(name));
                    } else if spec.nums.len() == 4 {
                        let r = map_rect(spec.nums[0], spec.nums[1], spec.nums[2], spec.nums[3], mapping);
                        self.items.retain(|it| !rects_overlap(it.rect, r));
                    }
                    self.touch();
                    return Ok(());
                }
                let item = self.build_item(spec, mapping, element_rect, display, now);
                self.insert(item)
            }
        }
    }

    /// Legacy v1 `ink.draw` support (`circle`, `rect`, `arrow`, `line`, `text`, `clear`).
    pub fn add_ink(&mut self, ink: &InkDraw, display_bounds: [f64; 4], now: f64) {
        if self.paused {
            return;
        }
        if ink.shape == InkShape::Clear {
            self.items.clear();
            self.hover = None;
            self.touch();
            return;
        }
        let num = |k: &str| ink.params.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
        let ttl = ink
            .ttl_ms
            .map(|ms| (ms as f64 / 1000.0).max(0.5))
            .unwrap_or(DEFAULT_LIFE_S);
        let (shape, rect, points, anchor, text) = match ink.shape {
            InkShape::Rect => {
                let r = [
                    display_bounds[0] + num("x"),
                    display_bounds[1] + num("y"),
                    num("w").max(8.0),
                    num("h").max(8.0),
                ];
                (
                    DrawShape::Box,
                    r,
                    Vec::new(),
                    (r[0] + r[2] / 2.0, r[1] + r[3] / 2.0),
                    None,
                )
            }
            InkShape::Circle => {
                let (cx, cy, r) = (
                    display_bounds[0] + num("x"),
                    display_bounds[1] + num("y"),
                    num("r").max(6.0),
                );
                (
                    DrawShape::Circle,
                    [cx - r, cy - r, r * 2.0, r * 2.0],
                    Vec::new(),
                    (cx, cy),
                    None,
                )
            }
            InkShape::Line | InkShape::Arrow => {
                let p1 = (display_bounds[0] + num("x1"), display_bounds[1] + num("y1"));
                let p2 = (display_bounds[0] + num("x2"), display_bounds[1] + num("y2"));
                let r = points_bounds(&[p1, p2]);
                let sh = if ink.shape == InkShape::Arrow {
                    DrawShape::Arrow
                } else {
                    DrawShape::Line
                };
                (sh, r, vec![p1, p2], p1, None)
            }
            InkShape::Text => {
                let p = (display_bounds[0] + num("x"), display_bounds[1] + num("y"));
                let txt = ink.params.get("text").and_then(|v| v.as_str()).map(str::to_string);
                (DrawShape::Text, [p.0, p.1 - 10.0, 160.0, 22.0], Vec::new(), p, txt)
            }
            InkShape::Clear => unreachable!(),
        };
        let mut spec = DrawSpec::new(shape);
        spec.color = ink.color.clone();
        spec.text = text;
        self.next_id += 1;
        let item = DrawItem {
            id: self.next_id,
            spec,
            rect,
            points,
            anchor,
            created_at: now,
            ttl: Some(ttl),
            display: 1,
        };
        let _ = self.insert(item);
    }

    fn build_item(
        &mut self,
        spec: DrawSpec,
        mapping: Option<Mapping>,
        element_rect: Option<[f64; 4]>,
        display: u32,
        now: f64,
    ) -> DrawItem {
        self.next_id += 1;
        // Answer cards stay visible until dismissed by the user (X or Esc) or `clear`.
        let ttl = (!spec.keep && spec.shape != DrawShape::Answer).then_some(DEFAULT_LIFE_S);
        let mut rect = [0.0; 4];
        let mut points = Vec::new();
        let mut anchor = (0.0, 0.0);

        if let Some(er) = element_rect {
            rect = er;
            anchor = (er[0] + er[2] / 2.0, er[1] + er[3] / 2.0);
            if spec.shape == DrawShape::Arrow {
                // Arrow pointing at the element from slightly above-left (preserves negative multi-monitor coords).
                let from = (er[0] - 48.0, er[1] - 32.0);
                let to = (er[0] + 6.0, er[1] + er[3] * 0.4);
                points = vec![from, to];
                anchor = from;
            }
        } else {
            let n = &spec.nums;
            match spec.shape {
                DrawShape::Box | DrawShape::Highlight | DrawShape::Ellipse if n.len() == 4 => {
                    rect = map_rect(n[0], n[1], n[2], n[3], mapping);
                    anchor = (rect[0] + rect[2] / 2.0, rect[1] + rect[3] / 2.0);
                }
                DrawShape::Circle if n.len() == 3 => {
                    let (cx, cy) = map_pt(n[0], n[1], mapping);
                    let r = mapping.map_or(n[2] as f64, |m| n[2] as f64 * (m.region[2] / m.frame[0].max(1) as f64));
                    rect = [cx - r, cy - r, r * 2.0, r * 2.0];
                    anchor = (cx, cy);
                }
                DrawShape::Line | DrawShape::Arrow if n.len() == 4 => {
                    let p1 = map_pt(n[0], n[1], mapping);
                    let p2 = map_pt(n[2], n[3], mapping);
                    points = vec![p1, p2];
                    rect = points_bounds(&points);
                    anchor = p1;
                }
                DrawShape::Stroke if n.len() >= 4 => {
                    for pair in n.chunks_exact(2) {
                        points.push(map_pt(pair[0], pair[1], mapping));
                    }
                    rect = points_bounds(&points);
                    anchor = points[0];
                }
                DrawShape::Pen | DrawShape::Marker if n.len() >= 4 => {
                    let (mut cx, mut cy) = (n[0], n[1]);
                    points.push(map_pt(cx, cy, mapping));
                    for pair in n[2..].chunks_exact(2) {
                        cx += pair[0];
                        cy += pair[1];
                        points.push(map_pt(cx, cy, mapping));
                    }
                    rect = points_bounds(&points);
                    anchor = points[0];
                }
                DrawShape::Step | DrawShape::Label | DrawShape::Card | DrawShape::Text | DrawShape::Answer
                    if n.len() == 2 =>
                {
                    let pt = map_pt(n[0], n[1], mapping);
                    anchor = pt;
                    rect = [pt.0 - 16.0, pt.1 - 16.0, 32.0, 32.0];
                }
                DrawShape::Answer => {
                    // Unanchored answer card: centered near upper-right of mapped region.
                    if let Some(m) = mapping {
                        anchor = (m.region[0] + m.region[2] - 220.0, m.region[1] + 64.0);
                    } else {
                        anchor = (400.0, 120.0);
                    }
                    rect = [anchor.0 - 190.0, anchor.1, ANSWER_WIDTH as f64, 160.0];
                }
                _ => {}
            }
        }

        DrawItem {
            id: self.next_id,
            spec,
            rect,
            points,
            anchor,
            created_at: now,
            ttl,
            display,
        }
    }

    fn insert(&mut self, item: DrawItem) -> Result<(), String> {
        if let Some(name) = item.name() {
            let name = name.to_string();
            self.items.retain(|it| it.name() != Some(name.as_str()));
        }
        if item.spec.keep && self.items.iter().filter(|it| it.spec.keep).count() >= MAX_KEPT {
            return Err("draw_limit".into());
        }
        while self.items.len() >= MAX_ON_SCREEN {
            if let Some(pos) = self.items.iter().position(|it| !it.spec.keep) {
                let removed = self.items.remove(pos);
                if self.hover == Some(removed.id) {
                    self.hover = None;
                }
            } else {
                return Err("draw_limit".into());
            }
        }
        self.items.push(item);
        self.touch();
        Ok(())
    }

    pub fn tick(&mut self, now: f64) -> bool {
        let before_items = self.items.len();
        let before_pulses = self.pulses.len();
        self.items.retain(|it| !it.is_expired(now));
        self.pulses.retain(|p| !p.is_expired(now));
        if before_items != self.items.len() || before_pulses != self.pulses.len() {
            self.touch();
        }
        if let Some(h) = self.hover
            && !self.items.iter().any(|it| it.id == h)
        {
            self.hover = None;
        }
        !self.is_empty() || before_items != self.items.len() || before_pulses != self.pulses.len()
    }

    pub fn set_paused(&mut self, paused: bool) -> DrawEvent {
        self.paused = paused;
        if paused {
            self.items.clear();
            self.hover = None;
            self.touch();
        }
        DrawEvent {
            kind: if paused { DrawKind::Paused } else { DrawKind::Resumed },
            ids: None,
            by: Some(DrawBy::User),
        }
    }

    pub fn clear_by_user(&mut self) -> Option<DrawEvent> {
        if self.items.is_empty() {
            return None;
        }
        let ids: Vec<String> = self
            .items
            .iter()
            .filter_map(|it| it.name().map(str::to_string))
            .take(32)
            .collect();
        self.items.clear();
        self.hover = None;
        self.touch();
        Some(DrawEvent {
            kind: DrawKind::Cleared,
            ids: (!ids.is_empty()).then_some(ids),
            by: Some(DrawBy::User),
        })
    }

    pub fn dismiss(&mut self, id: u64) -> Option<DrawEvent> {
        let idx = self.items.iter().position(|it| it.id == id)?;
        let it = self.items.remove(idx);
        if self.hover == Some(id) {
            self.hover = None;
        }
        self.touch();
        let ids = it.name().map(|n| vec![n.to_string()]);
        Some(DrawEvent {
            kind: DrawKind::Dismissed,
            ids,
            by: Some(DrawBy::User),
        })
    }

    pub fn text_of(&self, id: u64) -> Option<&str> {
        self.items
            .iter()
            .find(|it| it.id == id)
            .and_then(|it| it.spec.text.as_deref())
    }

    /// Hit-test a global DIP point `(gx, gy)` on `bounds`.
    pub fn hit_test(&self, gx: f32, gy: f32, bounds: Rect, now: f64, ms: &dyn Measure) -> Option<BoardHit> {
        if let Some(h) = self.hover
            && let Some(it) = self.items.iter().find(|it| it.id == h && !it.is_card())
            && item_on_display(it, bounds)
            && close_rect(it).inset(-3.0, -3.0).contains(gx, gy)
        {
            return Some(BoardHit::Close(h));
        }
        for it in self.items.iter().rev() {
            if it.opacity(now) <= 0.25 || !item_on_display(it, bounds) {
                continue;
            }
            if it.is_card() {
                let cr = card_rect(it, bounds, ms);
                if cr.contains(gx, gy) {
                    let close = Rect::new(cr.right() - 26.0, cr.y + 4.0, 22.0, 22.0);
                    if close.contains(gx, gy) {
                        return Some(BoardHit::Close(it.id));
                    }
                    if it.spec.shape == DrawShape::Answer {
                        let copy = Rect::new(cr.x + 12.0, cr.bottom() - 34.0, 66.0, 24.0);
                        if copy.contains(gx, gy) {
                            return Some(BoardHit::Copy(it.id));
                        }
                    }
                    return Some(BoardHit::Card(it.id));
                }
                continue;
            }
            if shape_hit(it, gx, gy, bounds, ms) {
                return Some(BoardHit::Shape(it.id));
            }
        }
        None
    }

    /// Build a display [`Scene`] in local coordinates `(0..bounds.w, 0..bounds.h)`.
    pub fn scene(&self, bounds: Rect, now: f64, p: &Palette, ms: &dyn Measure) -> Scene {
        let mut s = Scene {
            width: bounds.w,
            height: bounds.h,
            ..Scene::default()
        };
        let ox = bounds.x;
        let oy = bounds.y;

        // 1. Shapes & connectors first (only for items belonging to this display).
        for it in &self.items {
            let alpha = it.opacity(now);
            if alpha <= 0.01 || !item_on_display(it, bounds) {
                continue;
            }
            if it.is_card() {
                if it.spec.element.is_some() || !it.spec.nums.is_empty() {
                    let cr = card_rect(it, bounds, ms);
                    let target = (it.anchor.0 as f32 - ox, it.anchor.1 as f32 - oy);
                    let from = (
                        (cr.mid_x() - ox).clamp(cr.x - ox + 12.0, cr.right() - ox - 12.0),
                        (cr.mid_y() - oy).clamp(cr.y - oy + 12.0, cr.bottom() - oy - 12.0),
                    );
                    draw_dashed_line(&mut s, from, target, it.color(p).opacity(0.65 * alpha), 1.5);
                    s.circle(target.0, target.1, 3.5, Some(it.color(p).opacity(alpha)), None);
                }
                continue;
            }
            render_shape(&mut s, it, bounds, ox, oy, now, alpha, self.hover == Some(it.id), p, ms);
        }

        // 2. Cards on top.
        for it in &self.items {
            if !it.is_card() {
                continue;
            }
            let alpha = it.opacity(now);
            if alpha <= 0.01 || !item_on_display(it, bounds) {
                continue;
            }
            render_card(&mut s, it, bounds, ox, oy, alpha, p, ms);
        }
        // 3. Ephemeral click-through action feedback pulses (topmost, never hit-tested).
        let display_rect = [bounds.x as f64, bounds.y as f64, bounds.w as f64, bounds.h as f64];
        for pulse in &self.pulses {
            if !rects_overlap(pulse.bounds_rect(), display_rect) {
                continue;
            }
            let t = pulse.progress(now);
            if t >= 1.0 {
                continue;
            }
            // Smooth cubic ease-out for expansion and fade.
            let inv = 1.0 - t;
            let ease = 1.0 - inv * inv * inv;
            let fade = (inv * inv).clamp(0.0, 1.0);
            match pulse.kind {
                ActionPulseKind::ClickRipple { x, y, secondary } => {
                    let cx = x as f32 - ox;
                    let cy = y as f32 - oy;
                    let base = if secondary { p.hold } else { p.sky };
                    let outer_r = 7.0 + ease * 25.0;
                    let inner_r = 3.5 + ease * 11.0;
                    s.circle(
                        cx,
                        cy,
                        outer_r,
                        Some(base.opacity(0.14 * fade)),
                        Some((base.opacity(0.88 * fade), 2.2 * (0.5 + 0.5 * inv))),
                    );
                    s.circle(cx, cy, inner_r, None, Some((Rgba::WHITE.opacity(0.75 * fade), 1.4)));
                    // Crisp center target dot that vanishes quickly.
                    if t < 0.55 {
                        let dot_a = (1.0 - t / 0.55).clamp(0.0, 1.0);
                        s.circle(cx, cy, 3.2, Some(base.opacity(0.95 * dot_a)), None);
                    }
                }
                ActionPulseKind::DragTrail { x1, y1, x2, y2 } => {
                    let a = (x1 as f32 - ox, y1 as f32 - oy);
                    let b = (x2 as f32 - ox, y2 as f32 - oy);
                    let cur = (a.0 + (b.0 - a.0) * ease, a.1 + (b.1 - a.1) * ease);
                    s.ops.push(Op::Line {
                        from: a,
                        to: cur,
                        color: p.sky.opacity(0.78 * fade),
                        width: 2.5,
                    });
                    s.circle(a.0, a.1, 4.0, Some(p.sky.opacity(0.65 * fade)), None);
                    s.circle(
                        cur.0,
                        cur.1,
                        6.0 + ease * 8.0,
                        Some(p.sky.opacity(0.18 * fade)),
                        Some((p.sky.opacity(0.85 * fade), 1.8)),
                    );
                }
                ActionPulseKind::TargetRing { rect } => {
                    let expand = ease * 5.0;
                    let r = Rect::new(
                        rect[0] as f32 - ox - expand,
                        rect[1] as f32 - oy - expand,
                        rect[2] as f32 + expand * 2.0,
                        rect[3] as f32 + expand * 2.0,
                    );
                    s.ops.push(Op::RoundRect {
                        rect: r,
                        radius: 6.0,
                        fill: Some(Paint::Solid(p.canopy.opacity(0.10 * fade))),
                        stroke: Some((p.canopy.opacity(0.85 * fade), 2.0)),
                    });
                }
            }
        }
        s
    }
}

/// Whether `it` belongs on the monitor `bounds` (prevents multi-monitor card duplication
/// and lets empty secondary monitors stay hidden).
fn item_on_display(it: &DrawItem, bounds: Rect) -> bool {
    if it.is_card() {
        return bounds.contains(it.anchor.0 as f32, it.anchor.1 as f32);
    }
    let margin = 320.0_f64;
    let expanded = [
        it.rect[0] - margin,
        it.rect[1] - margin,
        it.rect[2] + margin * 2.0,
        it.rect[3] + margin * 2.0,
    ];
    let display = [bounds.x as f64, bounds.y as f64, bounds.w as f64, bounds.h as f64];
    rects_overlap(expanded, display)
}

fn rects_overlap(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] <= b[0] + b[2] && a[0] + a[2] >= b[0] && a[1] <= b[1] + b[3] && a[1] + a[3] >= b[1]
}

fn points_bounds(pts: &[(f64, f64)]) -> [f64; 4] {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &(x, y) in pts {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    if !min_x.is_finite() {
        return [0.0; 4];
    }
    [min_x, min_y, (max_x - min_x).max(4.0), (max_y - min_y).max(4.0)]
}

fn label_rect(text: &str, ax: f32, ay: f32, ms: &dyn Measure) -> Rect {
    let tw = ms.width(text, Font::ui(12.5, 600)).ceil().min(280.0);
    let w = tw + 20.0 + MARK_SPAN;
    let h = 24.0;
    Rect::new(ax - w / 2.0, ay, w, h)
}

fn label_anchor(it: &DrawItem, bounds: Rect, ms: &dyn Measure) -> (f32, f32) {
    let text = it.spec.text.as_deref().unwrap_or("");
    let lr = label_rect(text, 0.0, 0.0, ms);
    let (raw_x, raw_y) = match it.spec.shape {
        DrawShape::Arrow | DrawShape::Line => {
            let a = it.points.first().copied().unwrap_or(it.anchor);
            let b = it.points.last().copied().unwrap_or(it.anchor);
            let up = a.1 <= b.1;
            (a.0 as f32, if up { a.1 as f32 - lr.h - 8.0 } else { a.1 as f32 + 8.0 })
        }
        DrawShape::Step => {
            let left_x = it.anchor.0 as f32 - BADGE_D / 2.0 - 6.0 - lr.w / 2.0;
            if left_x - lr.w / 2.0 >= bounds.x + 8.0 {
                (left_x, it.anchor.1 as f32 - lr.h / 2.0)
            } else {
                (
                    it.anchor.0 as f32 + BADGE_D / 2.0 + 6.0 + lr.w / 2.0,
                    it.anchor.1 as f32 - lr.h / 2.0,
                )
            }
        }
        _ => {
            let r = Rect::new(
                it.rect[0] as f32,
                it.rect[1] as f32,
                it.rect[2] as f32,
                it.rect[3] as f32,
            );
            let side_x = r.right() + 10.0 + lr.w / 2.0;
            if side_x + lr.w / 2.0 <= bounds.right() - 8.0 {
                (side_x, r.mid_y() - lr.h / 2.0)
            } else {
                let below = r.bottom() + 8.0;
                if below + lr.h + 8.0 > bounds.bottom() {
                    (r.mid_x(), r.y - lr.h - 8.0)
                } else {
                    (r.mid_x(), below)
                }
            }
        }
    };
    let min_x = bounds.x + lr.w / 2.0 + 8.0;
    let max_x = (bounds.right() - lr.w / 2.0 - 8.0).max(min_x);
    let min_y = bounds.y + 8.0;
    let max_y = (bounds.bottom() - lr.h - 8.0).max(min_y);
    (raw_x.clamp(min_x, max_x), raw_y.clamp(min_y, max_y))
}

fn close_rect(it: &DrawItem) -> Rect {
    let (cx, cy) = match it.spec.shape {
        DrawShape::Arrow | DrawShape::Line => {
            let a = it.points.first().copied().unwrap_or(it.anchor);
            (a.0 as f32, a.1 as f32)
        }
        DrawShape::Step | DrawShape::Label | DrawShape::Text => (it.anchor.0 as f32 + 14.0, it.anchor.1 as f32 - 14.0),
        _ => ((it.rect[0] + it.rect[2]) as f32, it.rect[1] as f32),
    };
    Rect::new(cx - CLOSE_D / 2.0, cy - CLOSE_D / 2.0, CLOSE_D, CLOSE_D)
}

fn card_rect(it: &DrawItem, bounds: Rect, ms: &dyn Measure) -> Rect {
    let text = it.spec.text.as_deref().unwrap_or("");
    let (w, h) = if it.spec.shape == DrawShape::Answer {
        let th = ms.height(text, Font::BODY, ANSWER_WIDTH - 28.0).ceil();
        let h = (th + 78.0).clamp(104.0, ANSWER_MAX_HEIGHT);
        (ANSWER_WIDTH, h)
    } else {
        let th = ms.height(text, Font::CALLOUT, CARD_WIDTH - 28.0).ceil();
        (CARD_WIDTH, (th + 46.0).clamp(64.0, 260.0))
    };
    let mut x = it.anchor.0 as f32 + 16.0;
    let mut y = it.anchor.1 as f32 - h / 2.0;
    if x + w > bounds.right() - 12.0 {
        x = it.anchor.0 as f32 - w - 16.0;
    }
    x = x.clamp(bounds.x + 12.0, (bounds.right() - w - 12.0).max(bounds.x + 12.0));
    y = y.clamp(bounds.y + 12.0, (bounds.bottom() - h - 12.0).max(bounds.y + 12.0));
    Rect::new(x, y, w, h)
}

fn shape_hit(it: &DrawItem, gx: f32, gy: f32, bounds: Rect, ms: &dyn Measure) -> bool {
    match it.spec.shape {
        DrawShape::Step => {
            let d = (gx - it.anchor.0 as f32).hypot(gy - it.anchor.1 as f32);
            if d <= BADGE_D / 2.0 + 4.0 {
                return true;
            }
            if let Some(lbl) = it.spec.text.as_deref() {
                let (ax, ay) = label_anchor(it, bounds, ms);
                return label_rect(lbl, ax, ay, ms).contains(gx, gy);
            }
            false
        }
        DrawShape::Label => {
            let txt = it.spec.text.as_deref().unwrap_or("");
            label_rect(txt, it.anchor.0 as f32, it.anchor.1 as f32, ms).contains(gx, gy)
        }
        DrawShape::Text => {
            let txt = it.spec.text.as_deref().unwrap_or("");
            let w = ms.width(txt, Font::ui(15.0, 600)).ceil() + MARK_SPAN + 8.0;
            Rect::new(it.anchor.0 as f32, it.anchor.1 as f32 - 12.0, w, 24.0).contains(gx, gy)
        }
        DrawShape::Box | DrawShape::Highlight => {
            if let Some(lbl) = it.spec.text.as_deref() {
                let (ax, ay) = label_anchor(it, bounds, ms);
                if label_rect(lbl, ax, ay, ms).contains(gx, gy) {
                    return true;
                }
            }
            let r = Rect::new(
                it.rect[0] as f32,
                it.rect[1] as f32,
                it.rect[2] as f32,
                it.rect[3] as f32,
            );
            let outer = r.inset(-7.0, -7.0);
            let inner = r.inset(7.0, 7.0);
            outer.contains(gx, gy) && !(inner.w > 0.0 && inner.h > 0.0 && inner.contains(gx, gy))
        }
        DrawShape::Circle | DrawShape::Ellipse => {
            if let Some(lbl) = it.spec.text.as_deref() {
                let (ax, ay) = label_anchor(it, bounds, ms);
                if label_rect(lbl, ax, ay, ms).contains(gx, gy) {
                    return true;
                }
            }
            let cx = (it.rect[0] + it.rect[2] / 2.0) as f32;
            let cy = (it.rect[1] + it.rect[3] / 2.0) as f32;
            let rx = (it.rect[2] / 2.0).max(4.0) as f32;
            let ry = (it.rect[3] / 2.0).max(4.0) as f32;
            let norm = ((gx - cx) / rx).hypot((gy - cy) / ry);
            let band = 8.0 / rx.min(ry);
            (norm - 1.0).abs() <= band.max(0.12)
        }
        DrawShape::Line | DrawShape::Arrow | DrawShape::Stroke | DrawShape::Pen | DrawShape::Marker => {
            if let Some(lbl) = it.spec.text.as_deref() {
                let (ax, ay) = label_anchor(it, bounds, ms);
                if label_rect(lbl, ax, ay, ms).contains(gx, gy) {
                    return true;
                }
            }
            let tol = (it.line_width() / 2.0 + 7.0).max(10.0);
            if it.spec.shape == DrawShape::Arrow
                && !it.spec.straight
                && let (Some(&a), Some(&b)) = (it.points.first(), it.points.last())
            {
                let curved = quad_arrow_points((a.0 as f32, a.1 as f32), (b.0 as f32, b.1 as f32), 1.0);
                return curved
                    .windows(2)
                    .any(|w| dist_to_segment(gx, gy, w[0].0, w[0].1, w[1].0, w[1].1) <= tol);
            }
            it.points
                .windows(2)
                .any(|w| dist_to_segment(gx, gy, w[0].0 as f32, w[0].1 as f32, w[1].0 as f32, w[1].1 as f32) <= tol)
        }
        _ => false,
    }
}

fn dist_to_segment(px: f32, py: f32, x1: f32, y1: f32, x2: f32, y2: f32) -> f32 {
    let (dx, dy) = (x2 - x1, y2 - y1);
    let len2 = dx * dx + dy * dy;
    if len2 < 1e-4 {
        return (px - x1).hypot(py - y1);
    }
    let t = (((px - x1) * dx + (py - y1) * dy) / len2).clamp(0.0, 1.0);
    (px - (x1 + t * dx)).hypot(py - (y1 + t * dy))
}

#[allow(clippy::too_many_arguments)]
fn render_shape(
    s: &mut Scene,
    it: &DrawItem,
    bounds: Rect,
    ox: f32,
    oy: f32,
    now: f64,
    alpha: f32,
    hovered: bool,
    p: &Palette,
    ms: &dyn Measure,
) {
    let color = it.color(p);
    let lw = it.line_width();
    let k = it.progress(now);

    match it.spec.shape {
        DrawShape::Step => {
            let cx = it.anchor.0 as f32 - ox;
            let cy = it.anchor.1 as f32 - oy;
            let r = (BADGE_D / 2.0) * (0.85 + 0.15 * k);
            s.circle(cx, cy, r + 2.0, Some(Rgba::BLACK.opacity(0.22 * alpha)), None);
            s.circle(
                cx,
                cy,
                r,
                Some(color.opacity(alpha)),
                Some((Rgba::WHITE.opacity(0.92 * alpha), 1.6)),
            );
            s.text(
                Rect::new(cx - r, cy - r, r * 2.0, r * 2.0),
                it.spec.step.unwrap_or(1).to_string(),
                Font::ui(12.5, 700),
                Rgba::WHITE.opacity(alpha),
                Align::Center,
            );
            if let Some(lbl) = it.spec.text.as_deref() {
                let (ax, ay) = label_anchor(it, bounds, ms);
                draw_pill(s, lbl, ax - ox, ay - oy, color, alpha, ms);
            }
        }
        DrawShape::Label => {
            if let Some(lbl) = it.spec.text.as_deref() {
                draw_pill(
                    s,
                    lbl,
                    it.anchor.0 as f32 - ox,
                    it.anchor.1 as f32 - oy,
                    color,
                    alpha,
                    ms,
                );
            }
        }
        DrawShape::Text => {
            if let Some(txt) = it.spec.text.as_deref() {
                let x = it.anchor.0 as f32 - ox;
                let y = it.anchor.1 as f32 - oy;
                draw_f_mark(s, x + MARK_D / 2.0, y, color.opacity(alpha), Rgba::WHITE.opacity(alpha));
                let w = ms.width(txt, Font::ui(15.0, 600)).ceil() + 4.0;
                // Subtle shadow behind text for legibility on any background.
                s.text(
                    Rect::new(x + MARK_SPAN + 1.0, y - 10.0 + 1.0, w, 22.0),
                    txt,
                    Font::ui(15.0, 600),
                    Rgba::BLACK.opacity(0.50 * alpha),
                    Align::Leading,
                );
                s.text(
                    Rect::new(x + MARK_SPAN, y - 10.0, w, 22.0),
                    txt,
                    Font::ui(15.0, 600),
                    color.opacity(alpha),
                    Align::Leading,
                );
            }
        }
        DrawShape::Box | DrawShape::Highlight => {
            let r = Rect::new(
                it.rect[0] as f32 - ox,
                it.rect[1] as f32 - oy,
                it.rect[2] as f32,
                it.rect[3] as f32,
            );
            let rad = (r.w.min(r.h) / 3.0).min(8.0);
            s.stroke(r, rad, color.opacity(0.32 * alpha), lw + 5.0);
            s.stroke(r, rad, Rgba::BLACK.opacity(0.26 * alpha), lw + 2.2);
            s.fill(r, rad, color.opacity(0.08 * alpha * k));
            s.stroke(r, rad, color.opacity(alpha), lw);
            if let Some(lbl) = it.spec.text.as_deref()
                && k > 0.5
            {
                let (ax, ay) = label_anchor(it, bounds, ms);
                draw_pill(s, lbl, ax - ox, ay - oy, color, alpha, ms);
            }
        }
        DrawShape::Circle | DrawShape::Ellipse => {
            let cx = (it.rect[0] + it.rect[2] / 2.0) as f32 - ox;
            let cy = (it.rect[1] + it.rect[3] / 2.0) as f32 - oy;
            let rx = (it.rect[2] / 2.0).max(2.0) as f32;
            let ry = (it.rect[3] / 2.0).max(2.0) as f32;
            let segs = 48;
            let max_i = ((segs as f32 * k).ceil() as usize).clamp(2, segs);
            let mut pts = Vec::with_capacity(max_i + 1);
            for i in 0..=max_i {
                let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * (i as f32 / segs as f32);
                pts.push((cx + rx * a.cos(), cy + ry * a.sin()));
            }
            stroke_polyline(s, &pts, color, lw, alpha, false);
            if let Some(lbl) = it.spec.text.as_deref()
                && k > 0.5
            {
                let (ax, ay) = label_anchor(it, bounds, ms);
                draw_pill(s, lbl, ax - ox, ay - oy, color, alpha, ms);
            }
        }
        DrawShape::Line | DrawShape::Arrow => {
            if let (Some(&a), Some(&b)) = (it.points.first(), it.points.last()) {
                let p1 = (a.0 as f32 - ox, a.1 as f32 - oy);
                let p2 = (b.0 as f32 - ox, b.1 as f32 - oy);
                let pts = if it.spec.shape == DrawShape::Arrow && !it.spec.straight {
                    quad_arrow_points(p1, p2, k)
                } else {
                    vec![p1, (p1.0 + (p2.0 - p1.0) * k, p1.1 + (p2.1 - p1.1) * k)]
                };
                stroke_polyline(s, &pts, color, lw, alpha, false);
                if it.spec.shape == DrawShape::Arrow && k > 0.75 && pts.len() >= 2 {
                    let tip = *pts.last().unwrap();
                    let prev = pts[pts.len() - 2];
                    let angle = (tip.1 - prev.1).atan2(tip.0 - prev.0);
                    let head_len = 11.0 + lw * 1.6;
                    let spread = 0.45_f32;
                    let l = (
                        tip.0 - head_len * (angle - spread).cos(),
                        tip.1 - head_len * (angle - spread).sin(),
                    );
                    let r = (
                        tip.0 - head_len * (angle + spread).cos(),
                        tip.1 - head_len * (angle + spread).sin(),
                    );
                    s.push(Op::Line {
                        from: tip,
                        to: l,
                        color: color.opacity(alpha),
                        width: lw,
                    });
                    s.push(Op::Line {
                        from: tip,
                        to: r,
                        color: color.opacity(alpha),
                        width: lw,
                    });
                }
                if let Some(lbl) = it.spec.text.as_deref()
                    && k > 0.5
                {
                    let (ax, ay) = label_anchor(it, bounds, ms);
                    draw_pill(s, lbl, ax - ox, ay - oy, color, alpha, ms);
                }
            }
        }
        DrawShape::Stroke | DrawShape::Pen | DrawShape::Marker => {
            let local: Vec<(f32, f32)> = it.points.iter().map(|&(x, y)| (x as f32 - ox, y as f32 - oy)).collect();
            let trimmed = trim_polyline(&local, k);
            stroke_polyline(s, &trimmed, color, lw, alpha, it.spec.shape == DrawShape::Marker);
        }
        DrawShape::Erase | DrawShape::Card | DrawShape::Answer => {}
    }

    if hovered {
        let cr = close_rect(it);
        let cx = cr.mid_x() - ox;
        let cy = cr.mid_y() - oy;
        s.circle(
            cx,
            cy,
            CLOSE_D / 2.0,
            Some(p.ink.opacity(0.85)),
            Some((Rgba::WHITE, 1.2)),
        );
        s.glyph(Glyph::Cross, cx, cy, 7.0, Rgba::WHITE);
    }
}

fn quad_arrow_points(a: (f32, f32), b: (f32, f32), k: f32) -> Vec<(f32, f32)> {
    let dx = b.0 - a.0;
    let dy = b.1 - a.1;
    let dist = dx.hypot(dy).max(1.0);
    let bend = (dist * 0.16).clamp(10.0, 56.0);
    let mx = (a.0 + b.0) / 2.0 - dy / dist * bend;
    let my = (a.1 + b.1) / 2.0 + dx / dist * bend;
    let steps = 20;
    let max_i = ((steps as f32 * k).ceil() as usize).clamp(1, steps);
    let mut out = Vec::with_capacity(max_i + 1);
    for i in 0..=max_i {
        let t = (i as f32 / steps as f32).min(k);
        let u = 1.0 - t;
        let x = u * u * a.0 + 2.0 * u * t * mx + t * t * b.0;
        let y = u * u * a.1 + 2.0 * u * t * my + t * t * b.1;
        out.push((x, y));
    }
    out
}

fn trim_polyline(pts: &[(f32, f32)], k: f32) -> Vec<(f32, f32)> {
    if pts.len() < 2 || k >= 0.999 {
        return pts.to_vec();
    }
    let total: f32 = pts.windows(2).map(|w| (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1)).sum();
    let target = total * k.clamp(0.0, 1.0);
    let mut out = vec![pts[0]];
    let mut acc = 0.0;
    for w in pts.windows(2) {
        let seg = (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1);
        if acc + seg >= target {
            let f = if seg > 1e-4 { (target - acc) / seg } else { 0.0 };
            out.push((w[0].0 + (w[1].0 - w[0].0) * f, w[0].1 + (w[1].1 - w[0].1) * f));
            break;
        }
        out.push(w[1]);
        acc += seg;
    }
    out
}

fn stroke_polyline(s: &mut Scene, pts: &[(f32, f32)], color: Rgba, lw: f32, alpha: f32, marker: bool) {
    if pts.len() < 2 {
        return;
    }
    if marker {
        for w in pts.windows(2) {
            s.push(Op::Line {
                from: w[0],
                to: w[1],
                color: color.opacity(0.38 * alpha),
                width: lw,
            });
        }
        return;
    }
    for w in pts.windows(2) {
        s.push(Op::Line {
            from: w[0],
            to: w[1],
            color: color.opacity(0.30 * alpha),
            width: lw + 5.0,
        });
    }
    for w in pts.windows(2) {
        s.push(Op::Line {
            from: w[0],
            to: w[1],
            color: Rgba::BLACK.opacity(0.26 * alpha),
            width: lw + 2.2,
        });
    }
    for w in pts.windows(2) {
        s.push(Op::Line {
            from: w[0],
            to: w[1],
            color: color.opacity(alpha),
            width: lw,
        });
    }
}

fn draw_dashed_line(s: &mut Scene, from: (f32, f32), to: (f32, f32), color: Rgba, width: f32) {
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let len = dx.hypot(dy);
    if len < 2.0 {
        return;
    }
    let dash = 5.0;
    let gap = 4.0;
    let mut d = 0.0;
    while d < len {
        let end = (d + dash).min(len);
        let t0 = d / len;
        let t1 = end / len;
        s.push(Op::Line {
            from: (from.0 + dx * t0, from.1 + dy * t0),
            to: (from.0 + dx * t1, from.1 + dy * t1),
            color,
            width,
        });
        d += dash + gap;
    }
}

fn draw_f_mark(s: &mut Scene, cx: f32, cy: f32, disc: Rgba, ink: Rgba) {
    s.circle(cx, cy, MARK_D / 2.0, Some(disc), None);
    s.text(
        Rect::new(cx - MARK_D / 2.0, cy - MARK_D / 2.0, MARK_D, MARK_D),
        "F",
        Font::ui(9.5, 700),
        ink,
        Align::Center,
    );
}

fn draw_pill(s: &mut Scene, text: &str, ax: f32, ay: f32, color: Rgba, alpha: f32, ms: &dyn Measure) {
    if text.is_empty() {
        return;
    }
    let r = label_rect(text, ax, ay, ms);
    let rad = r.h / 2.0;
    s.push(Op::Shadow {
        rect: r,
        radius: rad,
        color: Rgba::BLACK.opacity(0.22 * alpha),
        blur: 5.0,
        dy: 2.0,
    });
    s.fill(r, rad, color.opacity(alpha));
    s.stroke(r.inset(0.5, 0.5), rad, Rgba::WHITE.opacity(0.85 * alpha), 1.0);
    draw_f_mark(
        s,
        r.x + 8.0 + MARK_D / 2.0,
        r.mid_y(),
        Rgba::WHITE.opacity(alpha),
        color.opacity(alpha),
    );
    s.text(
        Rect::new(r.x + 8.0 + MARK_SPAN + 2.0, r.y, r.w - 18.0 - MARK_SPAN, r.h),
        text,
        Font::ui(12.5, 600),
        Rgba::WHITE.opacity(alpha),
        Align::Leading,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_card(
    s: &mut Scene,
    it: &DrawItem,
    bounds: Rect,
    ox: f32,
    oy: f32,
    alpha: f32,
    p: &Palette,
    ms: &dyn Measure,
) {
    let global = card_rect(it, bounds, ms);
    let r = Rect::new(global.x - ox, global.y - oy, global.w, global.h);
    let accent = it.color(p);
    let is_answer = it.spec.shape == DrawShape::Answer;
    let rad = if is_answer { 14.0 } else { radius::CARD };

    s.push(Op::Shadow {
        rect: r,
        radius: rad,
        color: Rgba::BLACK.opacity(0.20 * alpha),
        blur: 14.0,
        dy: 6.0,
    });
    s.fill(r, rad, p.surface.opacity(0.97 * alpha));
    s.stroke(r.inset(0.5, 0.5), rad, p.hairline_strong.opacity(alpha), 1.0);
    // Accent bar along left edge
    s.push(Op::RoundRect {
        rect: Rect::new(r.x + 1.0, r.y + 10.0, 3.0, (r.h - 20.0).max(8.0)),
        radius: 1.5,
        fill: Some(Paint::Solid(accent.opacity(alpha))),
        stroke: None,
    });

    // Header: Freefall F mark + "Freefall" + close X
    draw_f_mark(
        s,
        r.x + 18.0,
        r.y + 16.0,
        accent.opacity(alpha),
        Rgba::WHITE.opacity(alpha),
    );
    s.text(
        Rect::new(r.x + 30.0, r.y + 8.0, r.w - 60.0, 16.0),
        "Freefall",
        Font::CAPTION,
        p.ink2.opacity(alpha),
        Align::Leading,
    );
    s.glyph(Glyph::Cross, r.right() - 16.0, r.y + 16.0, 8.0, p.ink2.opacity(alpha));

    // Body text
    let body = it.spec.text.as_deref().unwrap_or("");
    let font = if is_answer { Font::BODY } else { Font::CALLOUT };
    let body_h = (r.h - if is_answer { 66.0 } else { 36.0 }).max(18.0);
    s.wrapped(
        Rect::new(r.x + 14.0, r.y + 28.0, r.w - 28.0, body_h),
        body,
        font,
        p.ink.opacity(alpha),
    );

    if is_answer {
        let copy = Rect::new(r.x + 12.0, r.bottom() - 34.0, 66.0, 24.0);
        s.fill(copy, radius::BUTTON, p.surface_sunken.opacity(alpha));
        s.stroke(
            copy.inset(0.25, 0.25),
            radius::BUTTON,
            p.hairline_strong.opacity(alpha),
            0.5,
        );
        s.text(copy, "Copy", Font::LABEL, p.ink.opacity(alpha), Align::Center);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::draw::Estimate;
    use freefall_client_core::draw::parse_draw;

    const BOUNDS: Rect = Rect {
        x: 0.0,
        y: 0.0,
        w: 1280.0,
        h: 800.0,
    };

    #[test]
    fn enforces_limits_fade_and_click_through() {
        let mut board = DrawBoard::new();
        let map = Mapping {
            region: [0.0, 0.0, 1280.0, 800.0],
            frame: [1280, 800],
        };
        let spec = parse_draw("box", r#"100 100 200 120 "Save" @save blue"#).unwrap();
        board
            .add_action(
                DrawAction::Draw {
                    spec,
                    mapping: Some(map),
                    element_rect: None,
                    display: 1,
                },
                1.0,
            )
            .unwrap();
        assert_eq!(board.items.len(), 1);
        // Inside of box is click-through; edge is hit!
        assert_eq!(board.hit_test(200.0, 160.0, BOUNDS, 2.0, &Estimate), None);
        assert!(matches!(
            board.hit_test(100.0, 160.0, BOUNDS, 2.0, &Estimate),
            Some(BoardHit::Shape(_))
        ));
        let scene = board.scene(BOUNDS, 2.0, &Palette::light(), &Estimate);
        assert!(scene.texts().contains(&"Save"));
        // Non-kept item expires after DEFAULT_LIFE_S + fade
        board.tick(10.0);
        assert!(board.is_empty());
    }

    #[test]
    fn paused_refuses_new_drawings_and_clear_emits_event() {
        let mut board = DrawBoard::new();
        let ev = board.set_paused(true);
        assert_eq!(ev.kind, DrawKind::Paused);
        let spec = parse_draw("circle", "50 50 20").unwrap();
        assert_eq!(
            board.add_action(
                DrawAction::Draw {
                    spec: spec.clone(),
                    mapping: None,
                    element_rect: None,
                    display: 1,
                },
                0.0
            ),
            Err("draw_paused".into())
        );
        board.set_paused(false);
        board
            .add_action(
                DrawAction::Draw {
                    spec,
                    mapping: None,
                    element_rect: None,
                    display: 1,
                },
                0.0,
            )
            .unwrap();
        let cleared = board.clear_by_user().unwrap();
        assert_eq!(cleared.kind, DrawKind::Cleared);
        assert!(board.is_empty());
    }

    #[test]
    fn multi_display_isolation_negative_coords_and_persistent_answer() {
        let mut board = DrawBoard::new();
        let left_mon = Rect::new(-1920.0, 0.0, 1920.0, 1080.0);
        let main_mon = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        let ans = parse_draw("answer", r#"400 200 "Step 1: Click File""#).unwrap();
        board
            .add_action(
                DrawAction::Draw {
                    spec: ans,
                    mapping: None,
                    element_rect: None,
                    display: 1,
                },
                0.0,
            )
            .unwrap();
        // Answer card shows on main monitor only, NOT duplicated onto left monitor.
        assert!(!board.scene(main_mon, 1.0, &Palette::light(), &Estimate).ops.is_empty());
        assert!(board.scene(left_mon, 1.0, &Palette::light(), &Estimate).ops.is_empty());
        // Answer card stays alive past DEFAULT_LIFE_S until user closes it.
        board.tick(20.0);
        assert_eq!(board.items.len(), 1);

        // Element arrow on negative-X left monitor preserves negative coordinates.
        let arrow = parse_draw("arrow", "#1").unwrap();
        board
            .add_action(
                DrawAction::Draw {
                    spec: arrow,
                    mapping: None,
                    element_rect: Some([-500.0, 300.0, 80.0, 24.0]),
                    display: 2,
                },
                20.0,
            )
            .unwrap();
        let item = board.items.last().unwrap();
        assert!(item.points[0].0 < 0.0, "expected negative X on left monitor");
        assert!(!board.scene(left_mon, 21.0, &Palette::light(), &Estimate).ops.is_empty());
    }

    #[test]
    fn clear_by_user_caps_reported_ids_at_protocol_limit() {
        let mut board = DrawBoard::new();
        for idx in 0..40 {
            let spec = parse_draw("box", &format!("10 10 40 40 @id{idx}")).unwrap();
            board
                .add_action(
                    DrawAction::Draw {
                        spec,
                        mapping: None,
                        element_rect: None,
                        display: 1,
                    },
                    idx as f64 * 0.01,
                )
                .unwrap();
        }
        let ev = board.clear_by_user().unwrap();
        let ids = ev.ids.unwrap();
        assert!(ids.len() <= 32, "expected <= 32 draw ids, got {}", ids.len());
    }

    #[test]
    fn action_pulses_animate_stay_click_through_and_expire_cleanly() {
        let mut board = DrawBoard::new();
        let mon = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        let mon2 = Rect::new(1920.0, 0.0, 1920.0, 1080.0);
        board.add_click_ripple(420.0, 310.0, false, 10.0);
        board.add_drag_trail(100.0, 100.0, 300.0, 220.0, 10.0);
        board.add_target_ring([500.0, 200.0, 120.0, 36.0], 10.0);

        assert!(!board.is_empty());
        assert!(board.has_only_pulses());
        assert!(board.animating(10.1));
        // Never intercept real mouse clicks (always click-through).
        assert!(board.hit_test(420.0, 310.0, mon, 10.1, &Estimate).is_none());
        // Renders on target monitor, empty on unrelated secondary monitor.
        assert!(!board.scene(mon, 10.1, &Palette::light(), &Estimate).ops.is_empty());
        assert!(board.scene(mon2, 10.1, &Palette::light(), &Estimate).ops.is_empty());
        // Clearing user drawings leaves transient pulses unaffected and returns None when no items exist.
        assert!(board.clear_by_user().is_none());
        // Expires cleanly after max pulse duration.
        board.tick(11.0);
        assert!(board.is_empty());
        assert!(!board.animating(11.0));
    }
}
