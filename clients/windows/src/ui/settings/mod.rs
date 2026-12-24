//! The Settings window, 1:1 with the macOS app's `SettingsView.swift`:
//! 7 sidebar tabs (General, Voice, Models, Safety, Shortcuts, Privacy, About)
//! with scrollable grouped forms.

macro_rules! section {
    ($f:expr, $title:expr, $body:block) => {{
        $f.section($title);
        let first = $f.s.ops.len();
        $body
        $f.end(first);
    }};
}

mod general;
mod models;
mod tabs;
#[cfg(test)]
mod tests;
mod voice;

use super::app_notes;
use super::brain::ChatGptSignIn;
use super::draw::{Align, FieldId, Glyph, Hit, Input, Measure, Op, Paint, Rect, Scene, Setting};
use super::grounding_models::GroundingInstall;
use super::keycheck::Draft;
use super::memory::MemoryContents;
use super::model::Model;
use super::speech_models::SpeechInstall;
use super::store::Settings;
use super::theme::{Font, Palette, Rgba, hex, radius};
use super::vocab::MicTestState;

pub const WIDTH: f32 = 700.0;
pub const HEIGHT: f32 = 520.0;
const SIDEBAR: f32 = 176.0;

pub const TABS: [&str; 7] = ["General", "Voice", "Models", "Safety", "Shortcuts", "Privacy", "About"];

/// Everything the settings page shows besides the saved settings.
pub struct Facts<'a> {
    pub open_at_sign_in: bool,
    pub data_dir: &'a str,
    pub version: &'a str,
    pub brain_note: Option<&'a str>,
    pub chatgpt: &'a ChatGptSignIn,
    pub speech: &'a SpeechInstall,
    pub grounding: &'a GroundingInstall,
    pub memory: &'a MemoryContents,
    pub app_notes: &'a app_notes::Answer,
    pub app_notes_error: Option<&'a str>,
    pub update_status: Option<&'a str>,
    pub shortcut_note: Option<&'a str>,
    pub mic_test: &'a MicTestState,
    pub vocab_entries: &'a [(String, String)],
    pub vocab_error: Option<&'a str>,
    pub doctor_summary: Option<&'a str>,
    pub diagnostics_note: Option<&'a str>,
    pub local_actions_count: usize,
    pub key_saved: &'a dyn Fn(&str) -> bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct View {
    pub tab: usize,
    pub scroll: f32,
    pub hover: Option<Hit>,
    /// Settings > Models > API keys: which key (index in `brain::key_accounts`).
    pub key_account: usize,
    pub draft: Draft,
    /// Settings > Shortcuts: which shortcut slot is currently recording (0=talk, 1=open, 2=stop).
    pub recording_shortcut: Option<u8>,
    /// Settings > Privacy > Notes for one app: chosen app + draft note text.
    pub note_app: String,
    pub note_draft: String,
    /// Settings > Voice > Custom Live Realtime: uncommitted drafts & inline URL validation note.
    pub live_url_draft: Option<String>,
    pub live_model_draft: Option<String>,
    pub live_key_draft: Draft,
    pub live_url_error: Option<String>,
    /// Settings > Voice > Cloud speech API: uncommitted drafts & inline URL validation note.
    pub voice_stt_url_draft: Option<String>,
    pub voice_stt_model_draft: Option<String>,
    pub voice_key_draft: Draft,
    pub voice_stt_url_error: Option<String>,
    /// Settings > Models > Brain / built-in model: uncommitted drafts preserved across scrolls.
    pub brain_url_draft: Option<String>,
    pub model_draft: Option<String>,
    /// Settings > Models > Custom private model: uncommitted drafts & inline URL note.
    pub custom_url_draft: Option<String>,
    pub custom_alias_draft: Option<String>,
    pub custom_model_draft: Option<String>,
    pub custom_url_error: Option<String>,
    /// Settings > Voice > Custom vocabulary drafts.
    pub vocab_spoken: String,
    pub vocab_target: String,
}

fn tab_icon(p: &Palette, i: usize) -> (Glyph, Rgba) {
    match i {
        0 => (Glyph::Gear, hex(0x8E8E93, 1.0)),
        1 => (Glyph::Mic, p.canopy),
        2 => (Glyph::Cpu, p.sky),
        3 => (Glyph::Shield, p.hold),
        4 => (Glyph::Keyboard, hex(0x8E8E93, 1.0)),
        5 => (Glyph::Lock, p.landed),
        _ => (Glyph::Exclaim, hex(0x8E8E93, 1.0)),
    }
}

pub(super) struct Form<'a> {
    pub(super) s: &'a mut Scene,
    pub(super) p: &'a Palette,
    pub(super) ms: &'a dyn Measure,
    pub(super) v: &'a View,
    pub(super) x: f32,
    pub(super) w: f32,
    pub(super) y: f32,
    rows: Vec<Rect>,
    card_top: f32,
}

pub(super) enum Trailing<'a> {
    None,
    Text(&'a str),
    Switch(bool, Option<Setting>),
    Button(&'a str, Hit),
    Keycap(&'a str),
    Controls(Vec<Ctl<'a>>),
}

pub(super) enum Ctl<'a> {
    Field {
        id: FieldId,
        w: f32,
        secret: bool,
        mono: bool,
        placeholder: &'a str,
        value: &'a str,
    },
    Popup {
        text: &'a str,
        w: f32,
        mono: bool,
        hit: Hit,
    },
    Button {
        text: &'a str,
        hit: Hit,
        enabled: bool,
    },
    Segment {
        items: Vec<(&'a str, bool, Hit)>,
        w: f32,
    },
    Status {
        text: &'a str,
        dot: Rgba,
    },
    Link {
        text: &'a str,
        hit: Hit,
    },
    Keycap {
        text: &'a str,
    },
}

impl Ctl<'_> {
    fn width(&self, ms: &dyn Measure) -> f32 {
        match self {
            Ctl::Field { w, .. } | Ctl::Popup { w, .. } | Ctl::Segment { w, .. } => *w,
            Ctl::Button { text, .. } => ms.width(text, Font::ui(12.5, 500)).ceil() + 20.0,
            Ctl::Status { text, .. } => ms.width(text, Font::CAPTION).ceil() + 14.0,
            Ctl::Link { text, .. } => ms.width(text, Font::CALLOUT).ceil() + 2.0,
            Ctl::Keycap { text } => ms.width(text, Font::MONO).ceil() + 12.0,
        }
    }
}

impl Form<'_> {
    pub(super) fn section(&mut self, title: &str) {
        self.y += 6.0;
        self.s.text(
            Rect::new(self.x + 4.0, self.y, self.w, 16.0),
            title,
            Font::CAPTION,
            self.p.ink3,
            Align::Leading,
        );
        self.y += 20.0;
        self.card_top = self.y;
        self.rows.clear();
    }

    pub(super) fn row(&mut self, label: &str, note: Option<&str>, trailing: Trailing) {
        let (p, ms) = (self.p, self.ms);
        let tw_trailing = match &trailing {
            Trailing::Switch(..) => 40.0,
            Trailing::Text(t) => ms.width(t, Font::BODY).ceil() + 2.0,
            Trailing::Button(t, _) => ms.width(t, Font::ui(12.5, 500)).ceil() + 22.0,
            Trailing::Keycap(t) => ms.width(t, Font::MONO).ceil() + 12.0,
            Trailing::Controls(cs) => cs.iter().map(|c| c.width(ms)).sum::<f32>() + 8.0 * (cs.len().max(1) - 1) as f32,
            Trailing::None => 0.0,
        };
        let lx = self.x + 12.0;
        let lw = (self.w - 24.0 - tw_trailing - 12.0).max(0.0);
        let nh = note
            .map(|n| ms.height(n, Font::CALLOUT, lw.max(120.0)).ceil())
            .unwrap_or(0.0);
        let h = (10.0 + 17.0 + if nh > 0.0 { 2.0 + nh } else { 0.0 } + 10.0).max(40.0);
        let r = Rect::new(self.x, self.y, self.w, h);
        let top = if note.is_some() { self.y + 10.0 } else { self.y };
        let lh = if note.is_some() { 17.0 } else { h };
        let mut ops = Vec::new();
        if !label.is_empty() {
            ops.push(Op::Text {
                rect: Rect::new(lx, top, lw, lh),
                text: label.to_string(),
                font: Font::BODY,
                color: p.ink,
                align: Align::Leading,
                wrap: false,
            });
        }
        if let Some(n) = note {
            ops.push(Op::Text {
                rect: Rect::new(lx, top + 19.0, lw.max(120.0), nh),
                text: n.to_string(),
                font: Font::CALLOUT,
                color: p.ink2,
                align: Align::Leading,
                wrap: true,
            });
        }
        let right = self.x + self.w - 12.0;
        let cy = r.mid_y();
        let mut sub = Scene::default();
        match trailing {
            Trailing::None => {}
            Trailing::Text(t) => sub.text(
                Rect::new(right - tw_trailing, r.y, tw_trailing, h),
                t,
                Font::BODY,
                p.ink2,
                Align::Trailing,
            ),
            Trailing::Switch(on, setting) => {
                let track = Rect::new(right - 32.0, cy - 9.5, 32.0, 19.0);
                let enabled = setting.is_some();
                let fill = if on { p.canopy } else { p.ink.opacity(0.12) };
                sub.fill(track, 9.5, if enabled { fill } else { fill.opacity(0.45) });
                let kx = if on { track.right() - 9.5 } else { track.x + 9.5 };
                sub.push(Op::Shadow {
                    rect: Rect::new(kx - 8.5, cy - 8.5, 17.0, 17.0),
                    radius: 8.5,
                    color: Rgba::BLACK.opacity(0.2),
                    blur: 1.0,
                    dy: 0.5,
                });
                sub.circle(kx, cy, 8.5, Some(Rgba::WHITE), None);
                if let Some(st) = setting {
                    sub.hit_area(r, Hit::Toggle(st));
                }
            }
            Trailing::Button(t, hit) => {
                let b = Rect::new(right - tw_trailing, cy - 14.0, tw_trailing, 28.0);
                sub.fill(
                    b,
                    radius::BUTTON,
                    if self.v.hover == Some(hit) {
                        p.surface_sunken
                    } else {
                        p.surface
                    },
                );
                sub.stroke(b.inset(0.25, 0.25), radius::BUTTON, p.hairline_strong, 0.5);
                sub.text(b, t, Font::ui(12.5, 500), p.ink, Align::Center);
                sub.hit_area(b, hit);
            }
            Trailing::Keycap(t) => {
                let k = Rect::new(right - tw_trailing, cy - 10.0, tw_trailing, 20.0);
                sub.fill(k, radius::KEYCAP, p.surface);
                sub.stroke(k.inset(0.25, 0.25), radius::KEYCAP, p.hairline_strong, 0.5);
                sub.text(k, t, Font::MONO, p.ink2, Align::Center);
            }
            Trailing::Controls(cs) => {
                let mut x = (right - tw_trailing).max(self.x + 12.0);
                for c in cs {
                    let w = c.width(ms);
                    match c {
                        Ctl::Field {
                            id,
                            secret,
                            mono,
                            placeholder,
                            value,
                            ..
                        } => {
                            let fw = w.min((right - x).max(40.0));
                            let f = Rect::new(x, cy - 12.0, fw, 24.0);
                            sub.fill(f, 5.0, p.surface);
                            sub.stroke(f.inset(0.25, 0.25), 5.0, p.hairline_strong, 0.5);
                            sub.hit_area(f, Hit::Input(id));
                            sub.inputs.push(Input {
                                id,
                                rect: f,
                                secret,
                                mono,
                                placeholder: placeholder.to_string(),
                                value: value.to_string(),
                            });
                        }
                        Ctl::Popup { text, mono, hit, .. } => {
                            let b = Rect::new(x, cy - 12.0, w, 24.0);
                            let hover = self.v.hover == Some(hit);
                            sub.fill(b, radius::BUTTON, if hover { p.surface_sunken } else { p.surface });
                            sub.stroke(b.inset(0.25, 0.25), radius::BUTTON, p.hairline_strong, 0.5);
                            let font = if mono { Font::MONO } else { Font::BODY };
                            sub.text(
                                Rect::new(b.x + 9.0, b.y, b.w - 28.0, b.h),
                                text,
                                font,
                                p.ink,
                                Align::Leading,
                            );
                            sub.glyph(Glyph::Updown, b.right() - 12.0, cy, 9.0, p.ink2);
                            sub.hit_area(b, hit);
                        }
                        Ctl::Button { text, hit, enabled } => {
                            let b = Rect::new(x, cy - 13.0, w, 26.0);
                            let a = if enabled { 1.0 } else { 0.45 };
                            let fill = if enabled && self.v.hover == Some(hit) {
                                p.surface_sunken
                            } else {
                                p.surface
                            };
                            sub.fill(b, radius::BUTTON, fill);
                            sub.stroke(b.inset(0.25, 0.25), radius::BUTTON, p.hairline_strong, 0.5);
                            sub.text(b, text, Font::ui(12.5, 500), p.ink.opacity(a), Align::Center);
                            if enabled {
                                sub.hit_area(b, hit);
                            }
                        }
                        Ctl::Segment { items, .. } => {
                            let track = Rect::new(x, cy - 13.0, w, 26.0);
                            sub.fill(track, 8.0, p.surface_sunken);
                            let n = items.len().max(1) as f32;
                            let sw = (w - 4.0 - 2.0 * (n - 1.0)) / n;
                            for (idx, (lbl, sel, hit)) in items.into_iter().enumerate() {
                                let sr = Rect::new(x + 2.0 + idx as f32 * (sw + 2.0), track.y + 2.0, sw, 22.0);
                                if sel {
                                    sub.fill(sr, radius::SEGMENT, p.surface);
                                    sub.stroke(sr.inset(0.25, 0.25), radius::SEGMENT, p.hairline_strong, 0.5);
                                } else if self.v.hover == Some(hit) {
                                    sub.fill(sr, radius::SEGMENT, p.ink.opacity(0.04));
                                }
                                sub.text(
                                    sr,
                                    lbl,
                                    Font::ui(11.5, if sel { 600 } else { 400 }),
                                    if sel { p.ink } else { p.ink2 },
                                    Align::Center,
                                );
                                sub.hit_area(sr, hit);
                            }
                        }
                        Ctl::Status { text, dot } => {
                            sub.circle(x + 3.0, cy, 3.0, Some(dot), None);
                            sub.text(
                                Rect::new(x + 11.0, r.y, w - 11.0, r.h),
                                text,
                                Font::CAPTION,
                                p.ink2,
                                Align::Leading,
                            );
                        }
                        Ctl::Link { text, hit } => {
                            let rr = Rect::new(x, r.y, w, r.h);
                            sub.text(
                                rr,
                                text,
                                Font::CALLOUT,
                                if self.v.hover == Some(hit) { p.ink } else { p.ink2 },
                                Align::Leading,
                            );
                            sub.hit_area(rr.inset(-4.0, 8.0), hit);
                        }
                        Ctl::Keycap { text } => {
                            let k = Rect::new(x, cy - 10.0, w, 20.0);
                            sub.fill(k, radius::KEYCAP, p.surface);
                            sub.stroke(k.inset(0.25, 0.25), radius::KEYCAP, p.hairline_strong, 0.5);
                            sub.text(k, text, Font::MONO, p.ink2, Align::Center);
                        }
                    }
                    x += w + 8.0;
                }
            }
        }
        self.s.ops.extend(ops);
        self.s.ops.extend(sub.ops);
        self.s.hits.extend(sub.hits);
        self.s.inputs.extend(sub.inputs);
        self.rows.push(r);
        self.y += h;
    }

    pub(super) fn error_row(&mut self, text: &str) {
        let lw = (self.w - 24.0).max(120.0);
        let nh = self.ms.height(text, Font::CALLOUT, lw).ceil();
        let h = (nh + 16.0).max(32.0);
        let r = Rect::new(self.x, self.y, self.w, h);
        self.s.ops.push(Op::Text {
            rect: Rect::new(self.x + 12.0, self.y + 8.0, lw, nh),
            text: text.to_string(),
            font: Font::CALLOUT,
            color: self.p.cutaway,
            align: Align::Leading,
            wrap: true,
        });
        self.rows.push(r);
        self.y += h;
    }

    pub(super) fn note(&mut self, text: &str) {
        let h = self.ms.height(text, Font::CALLOUT, self.w - 8.0).ceil();
        self.s.wrapped(
            Rect::new(self.x + 4.0, self.y + 6.0, self.w - 8.0, h),
            text,
            Font::CALLOUT,
            self.p.ink2,
        );
        self.y += h + 6.0;
    }

    pub(super) fn end(&mut self, first_op: usize) {
        if self.rows.is_empty() {
            return;
        }
        let card = Rect::new(self.x, self.card_top, self.w, self.rows.iter().map(|r| r.h).sum());
        let mut under = vec![Op::RoundRect {
            rect: card,
            radius: radius::CARD,
            fill: Some(Paint::Solid(self.p.surface)),
            stroke: Some((self.p.hairline, 0.5)),
        }];
        for r in &self.rows[1..] {
            under.push(Op::Line {
                from: (r.x + 12.0, r.y),
                to: (r.right() - 12.0, r.y),
                color: self.p.hairline,
                width: 1.0,
            });
        }
        self.s.ops.splice(first_op..first_op, under);
        self.y += 14.0;
    }
}

pub fn layout(settings: &Settings, model: &Model, facts: &Facts, v: &View, p: &Palette, ms: &dyn Measure) -> Scene {
    let mut s = Scene {
        width: WIDTH,
        height: HEIGHT,
        ..Scene::default()
    };
    s.fill(Rect::new(0.0, 0.0, WIDTH, HEIGHT), 0.0, p.surface_sunken);
    // Sidebar.
    s.fill(Rect::new(0.0, 0.0, SIDEBAR, HEIGHT), 0.0, p.surface);
    s.push(Op::Line {
        from: (SIDEBAR, 0.0),
        to: (SIDEBAR, HEIGHT),
        color: p.hairline,
        width: 1.0,
    });
    for (i, name) in TABS.iter().enumerate() {
        let r = Rect::new(10.0, 12.0 + i as f32 * 32.0, SIDEBAR - 20.0, 28.0);
        if v.tab == i {
            s.fill(r, 6.0, p.canopy.opacity(0.14));
        } else if v.hover == Some(Hit::Tab(i)) {
            s.fill(r, 6.0, p.ink.opacity(0.05));
        }
        let (g, c) = tab_icon(p, i);
        let icon = Rect::new(r.x + 6.0, r.mid_y() - 10.0, 20.0, 20.0);
        s.fill(icon, 5.0, c);
        s.glyph(g, icon.mid_x(), icon.mid_y(), 12.0, Rgba::WHITE);
        s.text(
            Rect::new(r.x + 34.0, r.y, r.w - 40.0, r.h),
            *name,
            Font::ui(13.0, if v.tab == i { 600 } else { 400 }),
            p.ink,
            Align::Leading,
        );
        s.hit_area(r, Hit::Tab(i));
    }

    let x = SIDEBAR + 24.0;
    let w = WIDTH - x - 24.0;
    // Sticky tab title header
    s.text(
        Rect::new(x, 14.0, w, 24.0),
        TABS[v.tab.min(TABS.len() - 1)],
        Font::TITLE,
        p.ink,
        Align::Leading,
    );

    // Scrollable right pane
    let viewport = Rect::new(SIDEBAR + 1.0, 44.0, WIDTH - SIDEBAR - 1.0, HEIGHT - 44.0);
    s.push(Op::Clip(Some(viewport)));

    let start_y = 48.0 - v.scroll;
    let mut f = Form {
        s: &mut s,
        p,
        ms,
        v,
        x,
        w,
        y: start_y,
        rows: Vec::new(),
        card_top: start_y,
    };

    match v.tab {
        0 => general::layout(&mut f, settings, facts),
        1 => voice::layout(&mut f, settings, model, facts, v, p),
        2 => models::layout(&mut f, settings, model, facts, v, p),
        3 => tabs::layout_safety(&mut f, settings),
        4 => tabs::layout_shortcuts(&mut f, settings, model, facts, v),
        5 => tabs::layout_privacy(&mut f, settings, model, facts, v),
        _ => tabs::layout_about(&mut f, facts, p),
    }

    let content_end = f.y + v.scroll + 20.0;
    s.push(Op::Clip(None));
    s.content_height = content_end.max(HEIGHT);
    // Clamp non-tab hits to the viewport and hide partially scrolled-off native
    // EDIT inputs so they never paint over the sticky tab title header.
    s.hits.retain_mut(|(r, h)| {
        if matches!(h, Hit::Tab(_)) {
            return true;
        }
        let top = r.y.max(viewport.y);
        let bottom = r.bottom().min(viewport.bottom());
        if bottom <= top {
            return false;
        }
        r.y = top;
        r.h = bottom - top;
        true
    });
    s.inputs
        .retain(|i| i.rect.y >= viewport.y && i.rect.bottom() <= viewport.bottom());
    s
}
