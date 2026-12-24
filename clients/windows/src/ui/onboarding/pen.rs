//! Onboarding drawing primitives (`Pen`): cards, buttons, pills, inputs, and typography.

use super::{BODY_BOLD, BODY_MEDIUM, BODY_SEMI, CALLOUT, CALLOUT_SEMI, Ob, TITLE3_SEMI};
use crate::ui::draw::{Align, FieldId, Glyph, Hit, Input, Measure, Op, Rect, Scene, Setting};
use crate::ui::theme::{Font, Rgba};

pub(super) struct Pen<'a> {
    pub(super) s: Scene,
    pub(super) o: Ob,
    pub(super) ms: &'a dyn Measure,
    pub(super) hover: Option<Hit>,
}

impl Pen<'_> {
    pub(super) fn hovered(&self, h: Hit) -> bool {
        self.hover == Some(h)
    }

    pub(super) fn text_h(&self, text: &str, font: Font, w: f32) -> f32 {
        self.ms.height(text, font, w).ceil()
    }

    pub(super) fn width(&self, text: &str, font: Font) -> f32 {
        self.ms.width(text, font).ceil() + 1.0
    }

    pub(super) fn para(&mut self, x: f32, y: f32, w: f32, text: &str, font: Font, color: Rgba) -> f32 {
        let h = self.text_h(text, font, w);
        self.s.wrapped(Rect::new(x, y, w, h), text, font, color);
        y + h
    }

    pub(super) fn primary(&mut self, right: f32, cy: f32, title: &str, enabled: bool) -> Rect {
        let w = self.width(title, BODY_BOLD) + 40.0;
        let r = Rect::new(right - w, cy - 19.0, w, 38.0);
        let a = if enabled { 1.0 } else { 0.45 };
        let fill = if enabled && self.hovered(Hit::Primary) {
            self.o.action.opacity(0.9)
        } else {
            self.o.action.opacity(a)
        };
        self.s.fill(r, 10.0, fill);
        self.s.text(
            r,
            title,
            BODY_BOLD,
            self.o.action_text.opacity(a.max(0.8)),
            Align::Center,
        );
        if enabled {
            self.s.hit_area(r, Hit::Primary);
        }
        r
    }

    pub(super) fn primary_centered(&mut self, cx: f32, cy: f32, title: &str, enabled: bool) -> Rect {
        let w = self.width(title, BODY_BOLD) + 40.0;
        self.primary(cx + w / 2.0, cy, title, enabled)
    }

    pub(super) fn secondary(
        &mut self,
        x: f32,
        cy: f32,
        title: &str,
        glyph: Option<Glyph>,
        hit: Hit,
        enabled: bool,
    ) -> Rect {
        let gw = if glyph.is_some() { 16.0 } else { 0.0 };
        let w = self.width(title, BODY_SEMI) + 32.0 + gw;
        let r = Rect::new(x, cy - 18.0, w, 36.0);
        let a = if enabled { 1.0 } else { 0.45 };
        let fill = if enabled && self.hovered(hit) {
            self.o.line.opacity(0.5).over(self.o.card)
        } else {
            self.o.card
        };
        self.s.fill(r, 10.0, fill.opacity(a));
        self.s.stroke(r.inset(0.5, 0.5), 10.0, self.o.line.opacity(a), 1.0);
        if let Some(g) = glyph {
            self.s.glyph(g, r.x + 16.0 + 5.0, cy, 10.0, self.o.ink.opacity(a));
        }
        self.s.text(
            Rect::new(r.x + 16.0 + gw, r.y, w - 32.0 - gw + 2.0, r.h),
            title,
            BODY_SEMI,
            self.o.ink.opacity(a),
            Align::Leading,
        );
        if enabled {
            self.s.hit_area(r, hit);
        }
        r
    }

    pub(super) fn text_button(&mut self, x: f32, cy: f32, title: &str, accent: bool, hit: Hit, enabled: bool) -> Rect {
        let w = self.width(title, BODY_MEDIUM) + 8.0;
        let r = Rect::new(x, cy - 13.0, w, 26.0);
        let base = if accent { self.o.accent_text } else { self.o.ink2 };
        let c = if !enabled {
            base.opacity(0.45)
        } else if self.hovered(hit) {
            if accent { base.opacity(0.75) } else { self.o.ink }
        } else {
            base
        };
        self.s.text(r.inset(4.0, 0.0), title, BODY_MEDIUM, c, Align::Leading);
        if enabled {
            self.s.hit_area(r, hit);
        }
        r
    }

    pub(super) fn segments_xy(&mut self, x: f32, y: f32, options: &[(&str, bool, Hit)]) -> (f32, f32) {
        let mut cx = x;
        for (title, on, hit) in options {
            let font = if *on { CALLOUT_SEMI } else { CALLOUT };
            let gw = if *on { 15.0 } else { 0.0 };
            let w = self.width(title, font) + 24.0 + gw;
            let r = Rect::new(cx, y, w, 30.0);
            if *on {
                self.s.fill(r, 15.0, self.o.action);
                self.s
                    .glyph(Glyph::Check, r.x + 12.0 + 5.0, r.mid_y(), 9.0, self.o.action_text);
            } else {
                let fill = if self.hovered(*hit) {
                    self.o.card
                } else {
                    self.o.surface
                };
                self.s.fill(r, 15.0, fill);
                self.s.stroke(r.inset(0.5, 0.5), 14.5, self.o.line, 1.0);
            }
            self.s.text(
                Rect::new(r.x + 12.0 + gw, r.y, w - 24.0 - gw + 2.0, r.h),
                *title,
                font,
                if *on { self.o.action_text } else { self.o.ink },
                Align::Leading,
            );
            self.s.hit_area(r, *hit);
            cx += w + 4.0;
        }
        (cx, y + 30.0)
    }

    pub(super) fn segments(&mut self, x: f32, y: f32, options: &[(&str, bool, Hit)]) -> f32 {
        self.segments_xy(x, y, options).1
    }

    pub(super) fn status_tag(&mut self, x: f32, cy: f32, on: bool, text: &str) -> Rect {
        let w = self.width(text, CALLOUT_SEMI) + 20.0 + 18.0;
        let r = Rect::new(x, cy - 13.0, w, 26.0);
        let c = if on { self.o.ok } else { self.o.ink2 };
        self.s.fill(r, 13.0, self.o.surface);
        self.s
            .stroke(r.inset(0.5, 0.5), 12.5, if on { self.o.ok } else { self.o.line }, 1.0);
        self.check_circle(r.x + 10.0 + 6.5, cy, on, c);
        self.s.text(
            Rect::new(r.x + 10.0 + 18.0, r.y, w - 28.0, r.h),
            text,
            CALLOUT_SEMI,
            c,
            Align::Leading,
        );
        r
    }

    pub(super) fn check_circle(&mut self, cx: f32, cy: f32, on: bool, c: Rgba) {
        if on {
            self.s.circle(cx, cy, 6.5, Some(c), None);
            self.s.glyph(Glyph::Check, cx, cy, 6.5, self.o.surface);
        } else {
            self.s.circle(cx, cy, 6.0, None, Some((c, 1.3)));
        }
    }

    pub(super) fn keycap(&mut self, x: f32, cy: f32, text: &str, small: bool) -> f32 {
        let font = if small { CALLOUT_SEMI } else { TITLE3_SEMI };
        let (pad, min_w, h) = if small { (7.0, 32.0, 26.0) } else { (12.0, 44.0, 40.0) };
        let w = (self.width(text, font) + 2.0 * pad).max(min_w);
        let r = Rect::new(x, cy - h / 2.0, w, h);
        self.s.fill(r.offset(0.0, 2.0), 9.0, Rgba::BLACK.opacity(0.08));
        self.s.fill(r, 9.0, self.o.surface);
        self.s.stroke(r.inset(0.5, 0.5), 9.0, self.o.line, 1.0);
        self.s.text(r, text, font, self.o.ink, Align::Center);
        w
    }

    pub(super) fn field(&mut self, r: Rect, id: FieldId, secret: bool, mono: bool, placeholder: &str, value: &str) {
        self.s.fill(r, 6.0, self.o.surface);
        self.s.stroke(r.inset(0.5, 0.5), 6.0, self.o.line, 1.0);
        self.s.hit_area(r, Hit::Input(id));
        self.s.inputs.push(Input {
            id,
            rect: r,
            secret,
            mono,
            placeholder: placeholder.to_string(),
            value: value.to_string(),
        });
    }

    pub(super) fn popup_button(&mut self, r: Rect, text: &str, placeholder: bool, hit: Hit) {
        let fill = if self.hovered(hit) { self.o.card } else { self.o.surface };
        self.s.fill(r, 6.0, fill);
        self.s.stroke(r.inset(0.5, 0.5), 6.0, self.o.line, 1.0);
        self.s.text(
            Rect::new(r.x + 10.0, r.y, r.w - 30.0, r.h),
            text,
            BODY_MEDIUM,
            if placeholder { self.o.ink2 } else { self.o.ink },
            Align::Leading,
        );
        self.s
            .glyph(Glyph::Updown, r.right() - 12.0, r.mid_y(), 9.0, self.o.ink2);
        self.s.hit_area(r, hit);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn switch(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        title: &str,
        detail: Option<&str>,
        on: bool,
        s: Setting,
    ) -> f32 {
        let tw = w - 38.0 - 12.0 - 30.0;
        let mut bottom = y + 17.0;
        self.s
            .text(Rect::new(x, y, tw, 17.0), title, BODY_SEMI, self.o.ink, Align::Leading);
        if let Some(d) = detail {
            bottom = self.para(x, y + 19.0, tw, d, CALLOUT, self.o.ink2);
        }
        let cy = (y + bottom) / 2.0;
        let track = Rect::new(x + w - 38.0, cy - 11.0, 38.0, 22.0);
        self.s.text(
            Rect::new(track.x - 34.0, track.y, 28.0, 22.0),
            if on { "On" } else { "Off" },
            CALLOUT_SEMI,
            self.o.ink2,
            Align::Trailing,
        );
        self.s.fill(track, 11.0, if on { self.o.action } else { self.o.line });
        let kx = if on { track.right() - 11.0 } else { track.x + 11.0 };
        self.s.push(Op::Shadow {
            rect: Rect::new(kx - 9.0, cy - 9.0, 18.0, 18.0),
            radius: 9.0,
            color: Rgba::BLACK.opacity(0.2),
            blur: 1.0,
            dy: 0.5,
        });
        self.s.circle(kx, cy, 9.0, Some(Rgba::WHITE), None);
        self.s
            .hit_area(Rect::new(x, y - 4.0, w, bottom - y + 8.0), Hit::Toggle(s));
        bottom
    }

    /// Measure how tall a choice card needs to be at width `w`.
    pub(super) fn choice_card_height(&self, w: f32, line: &str, footnote: Option<&str>) -> f32 {
        let iw = w - 24.0;
        let lh = self.text_h(line, CALLOUT, iw);
        let fh = footnote.map_or(0.0, |f| 5.0 + self.text_h(f, CALLOUT_SEMI, iw));
        (12.0 + 30.0 + 6.0 + lh + fh + 12.0).max(96.0)
    }

    /// Selectable card matching `OBChoiceCard`: 30×30 icon badge, title,
    /// optional "Selected" badge, body line, bold footnote, thick border when selected.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn choice_card(
        &mut self,
        r: Rect,
        glyph: Glyph,
        title: &str,
        line: &str,
        footnote: Option<&str>,
        selected: bool,
        enabled: bool,
        hit: Hit,
    ) {
        let a = if enabled { 1.0 } else { 0.55 };
        let fill = if selected {
            self.o.card_on
        } else if enabled && self.hovered(hit) {
            self.o.line.opacity(0.25).over(self.o.card)
        } else {
            self.o.card
        };
        self.s.fill(r, 14.0, fill.opacity(a));
        if selected {
            self.s.stroke(r.inset(1.25, 1.25), 12.75, self.o.action, 2.5);
        } else {
            self.s.stroke(r.inset(0.5, 0.5), 13.5, self.o.line.opacity(a), 1.0);
        }
        let icon = Rect::new(r.x + 12.0, r.y + 12.0, 30.0, 30.0);
        self.s.fill(
            icon,
            8.0,
            if selected {
                self.o.action
            } else {
                self.o.surface.opacity(a)
            },
        );
        self.s.glyph(
            glyph,
            icon.mid_x(),
            icon.mid_y(),
            14.0,
            if selected {
                self.o.action_text
            } else {
                self.o.ink.opacity(a)
            },
        );
        let sel_w = if selected {
            self.width("Selected", CALLOUT_SEMI) + 18.0
        } else {
            0.0
        };
        let tx = icon.right() + 10.0;
        let tw = (r.right() - 12.0 - sel_w - tx).max(40.0);
        self.s.text(
            Rect::new(tx, r.y + 12.0, tw, 30.0),
            title,
            TITLE3_SEMI,
            self.o.ink.opacity(a),
            Align::Leading,
        );
        if selected {
            let sx = r.right() - 12.0 - sel_w;
            let sy = icon.mid_y();
            self.s.circle(sx + 6.5, sy, 6.5, Some(self.o.accent_text), None);
            self.s.glyph(Glyph::Check, sx + 6.5, sy, 6.5, self.o.surface);
            self.s.text(
                Rect::new(sx + 17.0, r.y + 12.0, sel_w - 17.0, 30.0),
                "Selected",
                CALLOUT_SEMI,
                self.o.accent_text,
                Align::Leading,
            );
        }
        let mut cy = self.para(
            r.x + 12.0,
            icon.bottom() + 6.0,
            r.w - 24.0,
            line,
            CALLOUT,
            self.o.ink2.opacity(a),
        );
        if let Some(f) = footnote {
            cy += 5.0;
            self.para(r.x + 12.0, cy, r.w - 24.0, f, CALLOUT_SEMI, self.o.ink.opacity(a));
        }
        if enabled {
            self.s.hit_area(r, hit);
        }
    }
}
