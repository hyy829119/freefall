//! The Settings window, 1:1 with the macOS app's `SettingsView.swift`:
//! 7 sidebar tabs (General, Voice, Models, Safety, Shortcuts, Privacy, About)
//! with scrollable grouped forms.

use super::app_notes;
use super::brain::{self, ChatGptSignIn, LOCAL_SPEECH_MODELS};
use super::draw::{Align, FieldId, Glyph, Hit, Input, Measure, Op, Paint, Rect, Scene, Setting};
use super::grounding_models::{GroundingInstall, GroundingModelState, LOCAL_GROUNDING_MODELS, grounding_model_label};
use super::keycheck::Draft;
use super::memory::MemoryContents;
use super::model::{self, Model, Status};
use super::speech_models::{SpeechInstall, SpeechModelState};
use super::store::{CaptureMode, CursorSpeed, PointerTolerance, Settings, VoiceEngine, VoiceSttProvider};
use super::theme::{BuddyState, Font, Palette, Rgba, ThemeMode, hex, radius};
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

struct Form<'a> {
    s: &'a mut Scene,
    p: &'a Palette,
    ms: &'a dyn Measure,
    v: &'a View,
    x: f32,
    w: f32,
    y: f32,
    rows: Vec<Rect>,
    card_top: f32,
}

enum Trailing<'a> {
    None,
    Text(&'a str),
    Switch(bool, Option<Setting>),
    Button(&'a str, Hit),
    Keycap(&'a str),
    Controls(Vec<Ctl<'a>>),
}

enum Ctl<'a> {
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
    fn section(&mut self, title: &str) {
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

    fn row(&mut self, label: &str, note: Option<&str>, trailing: Trailing) {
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

    fn error_row(&mut self, text: &str) {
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

    fn note(&mut self, text: &str) {
        let h = self.ms.height(text, Font::CALLOUT, self.w - 8.0).ceil();
        self.s.wrapped(
            Rect::new(self.x + 4.0, self.y + 6.0, self.w - 8.0, h),
            text,
            Font::CALLOUT,
            self.p.ink2,
        );
        self.y += h + 6.0;
    }

    fn end(&mut self, first_op: usize) {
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

    macro_rules! section {
        ($title:expr, $body:block) => {{
            f.section($title);
            let first = f.s.ops.len();
            $body
            f.end(first);
        }};
    }

    match v.tab {
        // 0: General
        0 => {
            section!("Appearance", {
                let themes: Vec<(&str, bool, Hit)> = ThemeMode::ALL
                    .iter()
                    .map(|&tm| (tm.title(), settings.theme == tm, Hit::ThemeMode(tm)))
                    .collect();
                f.row(
                    "Theme mode",
                    Some("Choose pure white, dark, or match Windows."),
                    Trailing::Controls(vec![Ctl::Segment {
                        items: themes,
                        w: 270.0,
                    }]),
                );
            });
            section!("Behaviour", {
                let modes: Vec<(&str, bool, Hit)> = model::MODES
                    .iter()
                    .map(|&md| (model::mode_title(md), settings.mode == md, Hit::Mode(md)))
                    .collect();
                f.row(
                    "Input mode",
                    None,
                    Trailing::Controls(vec![Ctl::Segment { items: modes, w: 300.0 }]),
                );
                let spd = (settings.speed * 2.0).round() as u8;
                f.row(
                    "Speed",
                    Some("Careful waits for the screen to settle after every step."),
                    Trailing::Controls(vec![Ctl::Segment {
                        items: vec![
                            ("Careful", spd == 0, Hit::Speed(0)),
                            ("Balanced", spd == 1, Hit::Speed(1)),
                            ("Fast", spd >= 2, Hit::Speed(2)),
                        ],
                        w: 220.0,
                    }]),
                );
                f.row(
                    "Show the companion",
                    Some("The Drop beside your pointer, with what Freefall is doing."),
                    Trailing::Switch(settings.show_companion, Some(Setting::Companion)),
                );
                f.row(
                    "Show top-center control bar",
                    Some("Floating pill at the top center of the screen for quick voice, mode, and display switching (never captured in screenshots)."),
                    Trailing::Switch(settings.show_top_bar, Some(Setting::TopBar)),
                );
                f.row(
                    "Follow my pointer when idle",
                    None,
                    Trailing::Switch(settings.follow_pointer, Some(Setting::FollowPointer)),
                );
                f.row(
                    "Smooth pointer movement",
                    Some("Glides the real pointer smoothly between targets in Drive mode instead of jumping."),
                    Trailing::Switch(settings.smooth_pointer, Some(Setting::SmoothPointer)),
                );
            });
            section!("Drawing on screen", {
                f.row(
                    "Let Freefall draw on my screen",
                    Some("Boxes, arrows, numbered steps, notes and written answers. Esc clears them; click one to dismiss it."),
                    Trailing::Switch(settings.drawing_on, Some(Setting::DrawingOn)),
                );
                f.row(
                    "Let the model see its drawings",
                    Some("On: the drawings are in the screenshots, so the model can check where it drew. Private mode never includes them."),
                    Trailing::Switch(settings.drawings_visible, Some(Setting::DrawingsVisible)),
                );
                f.row(
                    "Action visual feedback",
                    Some("Shows a subtle click ripple and drag trail on screen (always excluded from screenshots)."),
                    Trailing::Switch(settings.action_feedback, Some(Setting::ActionFeedback)),
                );
                f.row(
                    "Pointer speed",
                    None,
                    Trailing::Controls(vec![Ctl::Segment {
                        items: vec![
                            ("Slow", settings.cursor_speed == CursorSpeed::Slow, Hit::CursorSpeed(0)),
                            (
                                "Normal",
                                settings.cursor_speed == CursorSpeed::Normal,
                                Hit::CursorSpeed(1),
                            ),
                            ("Fast", settings.cursor_speed == CursorSpeed::Fast, Hit::CursorSpeed(2)),
                        ],
                        w: 210.0,
                    }]),
                );
            });
            let display_label = settings.capture_display.label();
            let actions_note = if facts.local_actions_count == 0 {
                "Allowlisted local commands invoked via @ff <id> or exact voice triggers (0 configured).".to_string()
            } else {
                format!(
                    "{} allowlisted local action(s) ready (@ff <id> or registered voice trigger).",
                    facts.local_actions_count
                )
            };
            section!("Local tools", {
                f.row(
                    "Capture display",
                    Some("Which monitor full-screen mode captures. Private mode always follows the bound app."),
                    Trailing::Controls(vec![Ctl::Popup {
                        text: &display_label,
                        w: 150.0,
                        mono: false,
                        hit: Hit::PickCaptureDisplay,
                    }]),
                );
                f.row(
                    "File search tool",
                    Some("Used for fast local file search commands without calling the model."),
                    Trailing::Controls(vec![Ctl::Popup {
                        text: settings.file_search.title(),
                        w: 140.0,
                        mono: false,
                        hit: Hit::PickFileSearch,
                    }]),
                );
                f.row(
                    "Screen text assist (OCR)",
                    Some("Uses Windows built-in offline OCR when an app has few accessibility labels."),
                    Trailing::Switch(settings.ocr_assist, Some(Setting::OcrAssist)),
                );
                f.row(
                    "Local shortcut actions (@ff)",
                    Some(&actions_note),
                    Trailing::Controls(vec![
                        Ctl::Button {
                            text: "Add starters",
                            hit: Hit::AddStarterActions,
                            enabled: true,
                        },
                        Ctl::Button {
                            text: "Open file",
                            hit: Hit::OpenLocalActions,
                            enabled: true,
                        },
                    ]),
                );
            });
            section!("Startup", {
                f.row(
                    "Open Freefall at sign-in",
                    None,
                    Trailing::Switch(facts.open_at_sign_in, Some(Setting::OpenAtSignIn)),
                );
                f.row(
                    "Auto-heal local brain",
                    Some("Automatically restarts the local brain with bounded backoff after crashes or Windows sleep resume."),
                    Trailing::Switch(settings.auto_reconnect_brain, Some(Setting::AutoReconnectBrain)),
                );
                f.row(
                    "Check for updates once a day",
                    Some("Asks GitHub for a newer release and only tells you; nothing downloads without your OK."),
                    Trailing::Switch(settings.update_daily, Some(Setting::UpdateDaily)),
                );
            });
            section!("Language", {
                f.row(
                    "Interface language",
                    None,
                    Trailing::Controls(vec![Ctl::Popup {
                        text: settings.language.name(),
                        w: 120.0,
                        mono: false,
                        hit: Hit::PickLanguage,
                    }]),
                );
            });
            section!("Setup", {
                f.row(
                    "Onboarding",
                    Some("Opens the first-run setup from the start. Your settings and consent stay."),
                    Trailing::Button("Run onboarding again", Hit::RunOnboarding),
                );
            });
        }
        // 1: Voice
        1 => {
            let mic_label = settings
                .microphone
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("System default");
            section!("Voice", {
                f.row(
                    "Microphone",
                    Some("The microphone opens while you hold the talk keys, and stays open while Live is on."),
                    Trailing::Controls(vec![Ctl::Popup {
                        text: mic_label,
                        w: 190.0,
                        mono: false,
                        hit: Hit::PickMicrophone,
                    }]),
                );
                f.row("Format", None, Trailing::Text("24 kHz mono, 40 ms chunks"));
                if settings.voice_stays_local() {
                    if settings.local_live_voice {
                        let active_local_name = LOCAL_SPEECH_MODELS
                            .iter()
                            .find(|sm| sm.id == settings.speech_model)
                            .map(|sm| sm.name);
                        let local_live_note = match active_local_name {
                            Some(name) => format!("Using {name} for hands-free Live voice (audio stays on this PC)."),
                            None => {
                                "Using your on-device speech model for hands-free Live voice (audio stays on this PC)."
                                    .to_string()
                            }
                        };
                        f.row(
                            "Live voice",
                            Some(&local_live_note),
                            Trailing::Controls(vec![Ctl::Status {
                                text: "On-device live",
                                dot: p.landed,
                            }]),
                        );
                    } else {
                        f.row(
                            "Live voice",
                            Some("Paused while Voice stays on this PC is on. Turn on Allow local Live voice below for hands-free local voice."),
                            Trailing::Text("Paused"),
                        );
                    }
                } else {
                    let live_label = brain::live_provider_label(&settings.live_provider);
                    let live_key_saved = (facts.key_saved)(brain::LIVE_API_KEY_ACCOUNT);
                    let live_custom_dirty = settings.has_custom_live_config(live_key_saved)
                        || v.live_url_draft.is_some()
                        || v.live_model_draft.is_some()
                        || v.live_url_error.is_some();
                    let mut live_ctls = vec![Ctl::Popup {
                        text: live_label,
                        w: 210.0,
                        mono: false,
                        hit: Hit::PickLiveProvider,
                    }];
                    if settings.is_custom_live() && live_custom_dirty {
                        live_ctls.push(Ctl::Button {
                            text: "Reset",
                            hit: Hit::ResetLiveCustom,
                            enabled: true,
                        });
                    }
                    let live_note = if settings.is_custom_live() {
                        "Full-duplex Live mode via your own OpenAI Realtime server (separate from Cloud STT below)."
                    } else {
                        "Full-duplex Live mode. Uses the official endpoint and key from Settings > Models > API keys (separate from Cloud STT below)."
                    };
                    f.row("Live voice", Some(live_note), Trailing::Controls(live_ctls));
                    if settings.is_custom_live() {
                        let live_url_val = v.live_url_draft.as_deref().unwrap_or(&settings.live_url);
                        let live_model_val = v.live_model_draft.as_deref().unwrap_or(&settings.live_model);
                        f.row(
                            "Live API URL",
                            Some("Supports https://, wss://, or ws:// (e.g. vLLM-Omni /v1/realtime)."),
                            Trailing::Controls(vec![Ctl::Field {
                                id: FieldId::LiveUrl,
                                w: 310.0,
                                secret: false,
                                mono: true,
                                placeholder: "ws://127.0.0.1:8091/v1/realtime",
                                value: live_url_val,
                            }]),
                        );
                        if let Some(err) = v.live_url_error.as_deref() {
                            f.error_row(err);
                        }
                        f.row(
                            "Allow HTTP (unencrypted)",
                            Some("Allow http:// or ws:// for private or LAN Live servers. Leave off to require https:// or wss://."),
                            Trailing::Switch(settings.live_allow_http, Some(Setting::LiveAllowHttp)),
                        );
                        f.row(
                            "Live model",
                            Some("Model name served by your Realtime endpoint (e.g. openbmb/MiniCPM-o-4_5)."),
                            Trailing::Controls(vec![Ctl::Field {
                                id: FieldId::LiveModel,
                                w: 310.0,
                                secret: false,
                                mono: true,
                                placeholder: "openbmb/MiniCPM-o-4_5",
                                value: live_model_val,
                            }]),
                        );
                        if live_key_saved && !v.live_key_draft.replacing {
                            f.row(
                                "Live API key",
                                Some("Saved in Credential Manager"),
                                Trailing::Controls(vec![
                                    Ctl::Button {
                                        text: "Replace",
                                        hit: Hit::ReplaceLiveKey,
                                        enabled: true,
                                    },
                                    Ctl::Button {
                                        text: "Remove",
                                        hit: Hit::RemoveLiveKey,
                                        enabled: true,
                                    },
                                ]),
                            );
                        } else {
                            let mut key_ctls = vec![
                                Ctl::Field {
                                    id: FieldId::LiveKey,
                                    w: if live_key_saved { 142.0 } else { 204.0 },
                                    secret: true,
                                    mono: false,
                                    placeholder: "Paste the key",
                                    value: &v.live_key_draft.value,
                                },
                                Ctl::Button {
                                    text: "Save",
                                    hit: Hit::SaveLiveKey,
                                    enabled: v.live_key_draft.can_save(),
                                },
                            ];
                            if live_key_saved {
                                key_ctls.push(Ctl::Button {
                                    text: "Cancel",
                                    hit: Hit::CancelLiveKeyReplace,
                                    enabled: true,
                                });
                            }
                            f.row(
                                "Live API key",
                                Some("Optional. Leave blank for unauthenticated local servers or to reuse CUSTOM_OPENAPI_KEY."),
                                Trailing::Controls(key_ctls),
                            );
                        }
                        if v.live_key_draft.save_failed {
                            f.row("Could not save to Credential Manager. Try again.", None, Trailing::None);
                        }
                    }
                }
                f.row(
                    "Filter speaker echo (AEC)",
                    Some("Cancels PC audio during voice capture and lets you interrupt spoken replies by speaking."),
                    Trailing::Switch(settings.echo_cancel, Some(Setting::EchoCancel)),
                );
                f.row(
                    "Share system audio in Live",
                    Some("Opt-in: mixes desktop playback audio into Live sessions so the model can hear meetings or videos."),
                    Trailing::Switch(settings.share_system_audio, Some(Setting::ShareSystemAudio)),
                );
                let mic_busy_elsewhere = !facts.mic_test.is_recording() && (model.listening || model.live);
                let mic_test_note = match facts.mic_test {
                    MicTestState::Idle if mic_busy_elsewhere => {
                        "Stop Live or voice capture before running a microphone test.".to_string()
                    }
                    MicTestState::Idle => {
                        "Records up to 6 seconds and shows what was heard. Never clicks or types.".to_string()
                    }
                    MicTestState::Recording => {
                        "Listening\u{2026} speak a short phrase, or click Stop test.".to_string()
                    }
                    MicTestState::Transcribing => "Transcribing microphone test\u{2026}".to_string(),
                    MicTestState::Heard { text, ms } => format!("Heard: \u{201C}{text}\u{201D} ({ms} ms)"),
                    MicTestState::Ignored { reason, ms } => {
                        format!("Filtered ({reason}, {ms} ms) — no command triggered.")
                    }
                    MicTestState::Failed(err) => err.clone(),
                };
                let mut mic_ctls = vec![Ctl::Button {
                    text: if facts.mic_test.is_recording() {
                        "Stop test"
                    } else {
                        "Test mic"
                    },
                    hit: Hit::MicTestToggle,
                    enabled: !matches!(facts.mic_test, MicTestState::Transcribing) && !mic_busy_elsewhere,
                }];
                if facts.mic_test.last_heard().is_some() {
                    mic_ctls.push(Ctl::Button {
                        text: "Use in vocab",
                        hit: Hit::MicTestUseVocab,
                        enabled: true,
                    });
                }
                f.row("Microphone test", Some(&mic_test_note), Trailing::Controls(mic_ctls));
            });
            let lang_name = brain::VOICE_LANGUAGES
                .iter()
                .find(|(code, _)| *code == settings.voice_language)
                .map(|(_, name)| *name)
                .unwrap_or("Automatic");
            section!("Speech to text", {
                let voice_local_note = if settings.local_live_voice {
                    "Your speech is turned into text on this PC, never sent to a cloud service. Local Live voice is enabled."
                } else {
                    "Your speech is turned into text on this PC, never sent to a cloud service. Live mode stays off while this is on."
                };
                f.row(
                    "Voice stays on this PC",
                    Some(voice_local_note),
                    Trailing::Switch(settings.voice_stays_local(), Some(Setting::VoiceLocal)),
                );
                f.row(
                    "Language",
                    Some("The language you speak. Applies to the brain Freefall starts."),
                    Trailing::Controls(vec![Ctl::Popup {
                        text: lang_name,
                        w: 150.0,
                        mono: false,
                        hit: Hit::PickVoiceLanguage,
                    }]),
                );
            });
            let voice_key_saved = (facts.key_saved)(brain::VOICE_STT_KEY_ACCOUNT);
            let stt_custom = settings.has_custom_cloud_stt(voice_key_saved)
                || settings.voice_stt_allow_http
                || v.voice_stt_url_draft.is_some()
                || v.voice_stt_model_draft.is_some()
                || v.voice_stt_url_error.is_some();
            if settings.voice_stays_local() {
                section!("Cloud speech-to-text (non-Live)", {
                    let trailing = if stt_custom {
                        Trailing::Controls(vec![Ctl::Button {
                            text: "Reset",
                            hit: Hit::ResetVoiceStt,
                            enabled: true,
                        }])
                    } else {
                        Trailing::Text("Paused")
                    };
                    f.row("Status", Some("Paused while Voice stays on this PC is on."), trailing);
                });
            } else {
                let stt_note = "Used only for push-to-talk / non-Live voice commands and mic test. Does not affect Live voice above.";
                let mut provider_ctls = vec![Ctl::Popup {
                    text: settings.voice_stt_provider.title(),
                    w: 170.0,
                    mono: false,
                    hit: Hit::PickVoiceSttProvider,
                }];
                if stt_custom {
                    provider_ctls.push(Ctl::Button {
                        text: "Reset",
                        hit: Hit::ResetVoiceStt,
                        enabled: true,
                    });
                }
                let url_value = v.voice_stt_url_draft.as_deref().unwrap_or(&settings.voice_stt_url);
                let model_value = v.voice_stt_model_draft.as_deref().unwrap_or(&settings.voice_stt_model);
                let url_ph = settings.voice_stt_provider.default_url();
                let model_ph = settings.voice_stt_provider.default_model();
                let model_note = match settings.voice_stt_provider {
                    VoiceSttProvider::Qwen => {
                        Some("Supports qwen3-asr-flash, qwen-audio-3.1-realtime-flash, etc. Leave blank for default.")
                    }
                    VoiceSttProvider::Doubao => Some("Supports Doubao Seed multimodal models or Ark endpoint IDs."),
                    VoiceSttProvider::Groq => Some("Supports Whisper models on Groq (e.g. whisper-large-v3-turbo)."),
                    _ => None,
                };
                let key_note = if settings.voice_stt_provider == VoiceSttProvider::OpenaiCompatible
                    || (!url_value.trim().is_empty() && settings.voice_stt_provider == VoiceSttProvider::Default)
                {
                    "Optional if CUSTOM_OPENAPI_KEY is saved in API keys; otherwise paste a key here."
                } else {
                    match settings.voice_stt_provider {
                        VoiceSttProvider::Qwen => {
                            "Optional if DASHSCOPE_API_KEY is saved; otherwise paste your DashScope key."
                        }
                        VoiceSttProvider::Doubao => {
                            "Optional if ARK_API_KEY is saved; otherwise paste your Volcengine Ark key."
                        }
                        VoiceSttProvider::Groq => "Optional if GROQ_API_KEY is saved; otherwise paste your Groq key.",
                        _ => "Optional. Kept in Windows Credential Manager; leave blank to reuse your main key.",
                    }
                };
                section!("Cloud speech-to-text (non-Live)", {
                    f.row("Provider", Some(stt_note), Trailing::Controls(provider_ctls));
                    f.row(
                        "API URL",
                        Some("Supports https:// or wss://"),
                        Trailing::Controls(vec![Ctl::Field {
                            id: FieldId::VoiceSttUrl,
                            w: 310.0,
                            secret: false,
                            mono: true,
                            placeholder: url_ph,
                            value: url_value,
                        }]),
                    );
                    if let Some(err) = v.voice_stt_url_error.as_deref() {
                        f.error_row(err);
                    }
                    f.row(
                        "Allow HTTP (unencrypted)",
                        Some("Allow http:// or ws:// for private or LAN speech servers. Leave off to require https:// or wss://."),
                        Trailing::Switch(settings.voice_stt_allow_http, Some(Setting::VoiceSttAllowHttp)),
                    );
                    if settings.voice_stt_provider == VoiceSttProvider::Deepseek {
                        f.row(
                            "Model",
                            Some("DeepSeek ASR uses a single built-in model."),
                            Trailing::Text("asr"),
                        );
                    } else {
                        f.row(
                            "Model",
                            model_note,
                            Trailing::Controls(vec![Ctl::Field {
                                id: FieldId::VoiceSttModel,
                                w: 310.0,
                                secret: false,
                                mono: true,
                                placeholder: model_ph,
                                value: model_value,
                            }]),
                        );
                    }
                    if voice_key_saved && !v.voice_key_draft.replacing {
                        f.row(
                            "API key",
                            Some("Saved in Credential Manager"),
                            Trailing::Controls(vec![
                                Ctl::Button {
                                    text: "Replace",
                                    hit: Hit::ReplaceVoiceSttKey,
                                    enabled: true,
                                },
                                Ctl::Button {
                                    text: "Remove",
                                    hit: Hit::RemoveVoiceSttKey,
                                    enabled: true,
                                },
                            ]),
                        );
                    } else {
                        let mut key_ctls = vec![
                            Ctl::Field {
                                id: FieldId::VoiceSttKey,
                                w: if voice_key_saved { 142.0 } else { 204.0 },
                                secret: true,
                                mono: false,
                                placeholder: "Paste the key",
                                value: &v.voice_key_draft.value,
                            },
                            Ctl::Button {
                                text: "Save",
                                hit: Hit::SaveVoiceSttKey,
                                enabled: v.voice_key_draft.can_save(),
                            },
                        ];
                        if voice_key_saved {
                            key_ctls.push(Ctl::Button {
                                text: "Cancel",
                                hit: Hit::CancelVoiceSttKeyReplace,
                                enabled: true,
                            });
                        }
                        f.row("API key", Some(key_note), Trailing::Controls(key_ctls));
                    }
                    if v.voice_key_draft.save_failed {
                        f.row("Could not save to Credential Manager. Try again.", None, Trailing::None);
                    }
                });
            }
            section!("On-device speech models", {
                let local_live_toggle_note = if settings.local_live_voice && !settings.voice_stays_local() {
                    "Turn on Voice stays on this PC or click Use on a local model below to activate local Live voice."
                } else {
                    "Keep listening hands-free across turns using your on-device speech model (auto-stops after 800 ms pause and resumes after each reply). Audio stays on this PC."
                };
                f.row(
                    "Allow local Live voice",
                    Some(local_live_toggle_note),
                    Trailing::Switch(settings.local_live_voice, Some(Setting::LocalLiveVoice)),
                );
                f.row(
                    "Offline wake phrase gate",
                    Some("In local Live standby, ignore ambient speech until you say \u{201C}Hey Freefall\u{201D} or \u{201C}你好 Freefall\u{201D} (say \u{201C}Stop Freefall\u{201D} to stop). Zero cloud audio."),
                    Trailing::Switch(settings.wake_word_enabled, Some(Setting::WakeWordEnabled)),
                );
                for (idx, sm) in LOCAL_SPEECH_MODELS.iter().enumerate() {
                    let st = facts.speech.state(sm.id);
                    let partial_pct = facts.speech.partial_progress(sm.id);
                    let active = settings.speech_model == sm.id;
                    let note = match &st {
                        SpeechModelState::Downloading(pct) => {
                            format!("{} \u{00B7} Downloading {}%", sm.size, (pct * 100.0).round() as u32)
                        }
                        SpeechModelState::Importing(pct) => {
                            format!("{} \u{00B7} Importing {}%", sm.size, (pct * 100.0).round() as u32)
                        }
                        SpeechModelState::Missing if partial_pct.is_some() => {
                            let pct = partial_pct.unwrap_or(0.0);
                            format!(
                                "{} \u{00B7} Paused at {}% (resumable)",
                                sm.size,
                                (pct * 100.0).round() as u32
                            )
                        }
                        SpeechModelState::NeedsRuntime(msg)
                        | SpeechModelState::Unavailable(msg)
                        | SpeechModelState::Failed(msg) => {
                            format!("{} \u{00B7} {}", sm.size, msg)
                        }
                        _ => format!("{} \u{00B7} {}", sm.size, sm.note),
                    };
                    let trailing = match st {
                        SpeechModelState::Ready => {
                            let mut ctls = Vec::new();
                            if active {
                                ctls.push(Ctl::Status {
                                    text: "Active",
                                    dot: p.landed,
                                });
                            } else {
                                ctls.push(Ctl::Button {
                                    text: "Use",
                                    hit: Hit::UseSpeechModel(idx),
                                    enabled: true,
                                });
                            }
                            if !sm.is_built_in() {
                                ctls.push(Ctl::Button {
                                    text: "Remove",
                                    hit: Hit::RemoveSpeechModel(idx),
                                    enabled: true,
                                });
                            }
                            Trailing::Controls(ctls)
                        }
                        SpeechModelState::Downloading(_) | SpeechModelState::Importing(_) => {
                            Trailing::Button("Cancel", Hit::CancelSpeechDownload)
                        }
                        SpeechModelState::Checking => Trailing::Text("Checking\u{2026}"),
                        SpeechModelState::Missing | SpeechModelState::Failed(_) => Trailing::Controls(vec![
                            Ctl::Button {
                                text: if partial_pct.is_some() { "Resume" } else { "Download" },
                                hit: Hit::DownloadSpeechModel(idx),
                                enabled: facts.speech.working.is_none(),
                            },
                            Ctl::Button {
                                text: "Import",
                                hit: Hit::ImportSpeechModel(idx),
                                enabled: facts.speech.working.is_none(),
                            },
                        ]),
                        SpeechModelState::Unavailable(_) | SpeechModelState::NeedsRuntime(_) => {
                            Trailing::Text("Unavailable")
                        }
                    };
                    f.row(sm.name, Some(&note), trailing);
                }
                let (qwen_note, qwen_trailing) = if facts.speech.qwen_setup_running {
                    (
                        "Auto-provisioning Python 3.13, PyTorch and qwen-asr in a PowerShell window (China mirrors first, official fallback).",
                        Trailing::Controls(vec![Ctl::Status {
                            text: "Setting up\u{2026}",
                            dot: p.hold,
                        }]),
                    )
                } else if facts.speech.qwen_runtime_ready == Some(true) {
                    (
                        "Isolated environment in ~/.freefall/qwen-asr-venv (Python 3.13 + PyTorch + qwen-asr).",
                        Trailing::Controls(vec![Ctl::Status {
                            text: "Ready",
                            dot: p.landed,
                        }]),
                    )
                } else if facts.speech.qwen_runtime_ready == Some(false) {
                    (
                        facts.speech.qwen_setup_error.as_deref().unwrap_or(
                            "Reuses local Python 3.13 or auto-installs via China mirrors first (official fallback), detecting GPU or CPU.",
                        ),
                        Trailing::Controls(vec![Ctl::Button {
                            text: "Auto setup",
                            hit: Hit::SetupQwenAsrRuntime,
                            enabled: true,
                        }]),
                    )
                } else {
                    (
                        "Optional isolated runtime for Qwen3-ASR models (PyTorch + qwen-asr).",
                        Trailing::Text("Checking\u{2026}"),
                    )
                };
                f.row("Qwen3-ASR runtime", Some(qwen_note), qwen_trailing);
            });
            f.y -= 8.0;
            f.note(
                "Downloads support resume, try Hugging Face first and fall back to a China mirror automatically, with SHA-256 verification.",
            );
            f.y += 12.0;
            if facts.speech.needs_runtime {
                f.y -= 8.0;
                f.note("On-device speech needs the local-stt runtime (onnx-asr, onnxruntime). In a source install, run: uv sync --extra local-stt");
                f.y += 12.0;
            }
            let engine_label = match settings.voice_engine {
                VoiceEngine::System => "On this PC",
                VoiceEngine::OpenAI => "OpenAI (cloud)",
            };
            let voice_label = if settings.voice_name.trim().is_empty() {
                "Default"
            } else {
                settings.voice_name.as_str()
            };
            let rate_idx = if settings.voice_rate < 0.35 {
                0
            } else if settings.voice_rate > 0.65 {
                2
            } else {
                1
            };
            section!("Spoken replies", {
                f.row(
                    "Speak replies",
                    Some("Off by default. Answers are always written on screen; this reads them out loud too."),
                    Trailing::Switch(settings.voice_on, Some(Setting::VoiceOn)),
                );
                f.row(
                    "Voice engine",
                    None,
                    Trailing::Controls(vec![Ctl::Popup {
                        text: engine_label,
                        w: 150.0,
                        mono: false,
                        hit: Hit::PickVoiceEngine,
                    }]),
                );
                f.row(
                    "Voice",
                    None,
                    Trailing::Controls(vec![Ctl::Popup {
                        text: voice_label,
                        w: 180.0,
                        mono: false,
                        hit: Hit::PickVoiceName,
                    }]),
                );
                f.row(
                    "Rate",
                    None,
                    Trailing::Controls(vec![Ctl::Segment {
                        items: vec![
                            ("Slow", rate_idx == 0, Hit::VoiceRate(0)),
                            ("Normal", rate_idx == 1, Hit::VoiceRate(1)),
                            ("Fast", rate_idx == 2, Hit::VoiceRate(2)),
                        ],
                        w: 200.0,
                    }]),
                );
                f.row(
                    "Test",
                    Some("Speaks one sample line in the chosen voice. No microphone needed."),
                    Trailing::Button("Play a test reply", Hit::TestVoice),
                );
            });
            section!("Custom vocabulary", {
                let can_add_vocab = !v.vocab_spoken.trim().is_empty() && !v.vocab_target.trim().is_empty();
                f.row(
                    "Accent rule",
                    Some("Fixes recurring speech mishearings (saved in custom_vocab.json)."),
                    Trailing::Controls(vec![
                        Ctl::Field {
                            id: FieldId::VocabSpoken,
                            w: 112.0,
                            secret: false,
                            mono: false,
                            placeholder: "Heard as",
                            value: &v.vocab_spoken,
                        },
                        Ctl::Field {
                            id: FieldId::VocabTarget,
                            w: 112.0,
                            secret: false,
                            mono: false,
                            placeholder: "Target text",
                            value: &v.vocab_target,
                        },
                        Ctl::Button {
                            text: "Add",
                            hit: Hit::AddVocab,
                            enabled: can_add_vocab,
                        },
                    ]),
                );
                if let Some(err) = facts.vocab_error {
                    f.error_row(err);
                }
                if facts.vocab_entries.is_empty() {
                    f.row(
                        "No custom vocabulary rules yet",
                        Some("Built-in accent rules are active automatically. Add your own above."),
                        Trailing::None,
                    );
                } else {
                    for (idx, (spoken, target)) in facts.vocab_entries.iter().enumerate() {
                        let pair = format!("{spoken} \u{2192} {target}");
                        f.row(&pair, None, Trailing::Button("Remove", Hit::RemoveVocab(idx)));
                    }
                }
            });
        }
        // 2: Models
        2 => {
            let (word, dot) = match model.status {
                Status::Connected => ("Connected", p.landed),
                Status::Connecting => ("Connecting", p.hold),
                Status::Unreachable => ("Not reachable", p.cutaway),
                Status::Off => ("Not connected", p.ink3),
            };
            section!("Brain", {
                let mut controls = vec![
                    Ctl::Status { text: word, dot },
                    Ctl::Field {
                        id: FieldId::BrainUrl,
                        w: 220.0,
                        secret: false,
                        mono: true,
                        placeholder: "ws://127.0.0.1:8765/v1/session",
                        value: &settings.brain,
                    },
                ];
                if model.status == Status::Unreachable {
                    controls.push(Ctl::Link {
                        text: "Retry",
                        hit: Hit::Retry,
                    });
                }
                f.row("Brain", None, Trailing::Controls(controls));
                f.row(
                    "Start the brain automatically",
                    Some("When nothing answers at a local brain URL, Freefall starts one with your model and keys."),
                    Trailing::Switch(settings.start_brain, Some(Setting::StartBrain)),
                );
                let is_custom = brain::is_custom_provider(&settings.provider);
                if is_custom {
                    let raw_label = if !settings.custom_model_alias.trim().is_empty() {
                        settings.custom_model_alias.trim()
                    } else if !settings.effective_custom_model().is_empty() {
                        settings.effective_custom_model()
                    } else {
                        "Not configured"
                    };
                    let short_label: String = if raw_label.chars().count() > 14 {
                        format!("{}\u{2026}", raw_label.chars().take(13).collect::<String>())
                    } else {
                        raw_label.to_string()
                    };
                    let (st_text, st_dot) = if settings.custom_model_ready() {
                        (short_label.as_str(), p.landed)
                    } else {
                        ("Not configured", p.hold)
                    };
                    f.row(
                        "Provider and model",
                        None,
                        Trailing::Controls(vec![
                            Ctl::Status {
                                text: st_text,
                                dot: st_dot,
                            },
                            Ctl::Popup {
                                text: brain::provider(&settings.provider).name,
                                w: 130.0,
                                mono: false,
                                hit: Hit::PickProvider,
                            },
                        ]),
                    );
                } else {
                    f.row(
                        "Provider and model",
                        None,
                        Trailing::Controls(vec![
                            Ctl::Popup {
                                text: brain::provider(&settings.provider).name,
                                w: 124.0,
                                mono: false,
                                hit: Hit::PickProvider,
                            },
                            Ctl::Field {
                                id: FieldId::Model,
                                w: 148.0,
                                secret: false,
                                mono: true,
                                placeholder: brain::provider(&settings.provider).default_model,
                                value: &settings.model,
                            },
                        ]),
                    );
                }
                if settings.provider == brain::CHATGPT_PROVIDER {
                    let chat_note = facts.chatgpt.summary();
                    f.row(
                        "ChatGPT plan",
                        Some(chat_note),
                        Trailing::Button("Check sign-in", Hit::CheckChatGpt),
                    );
                }
            });
            if brain::is_custom_provider(&settings.provider) {
                let url_val = v.custom_url_draft.as_deref().unwrap_or(&settings.custom_model_url);
                let alias_val = v.custom_alias_draft.as_deref().unwrap_or(&settings.custom_model_alias);
                let model_val = v
                    .custom_model_draft
                    .as_deref()
                    .unwrap_or(settings.effective_custom_model());
                section!("Custom private model", {
                    f.row(
                        "API URL",
                        Some("OpenAI-compatible base URL (/v1 is added automatically when omitted)."),
                        Trailing::Controls(vec![Ctl::Field {
                            id: FieldId::CustomModelUrl,
                            w: 310.0,
                            secret: false,
                            mono: true,
                            placeholder: "https://api.example.com/v1",
                            value: url_val,
                        }]),
                    );
                    if let Some(err) = v.custom_url_error.as_deref() {
                        f.error_row(err);
                    }
                    f.row(
                        "Allow HTTP (unencrypted)",
                        Some("Allow http:// for private or LAN servers. Leave off to require https://."),
                        Trailing::Switch(settings.custom_allow_http, Some(Setting::CustomAllowHttp)),
                    );
                    f.row(
                        "Model alias",
                        Some("Display name shown in Freefall (optional)."),
                        Trailing::Controls(vec![Ctl::Field {
                            id: FieldId::CustomModelAlias,
                            w: 310.0,
                            secret: false,
                            mono: false,
                            placeholder: "My private model",
                            value: alias_val,
                        }]),
                    );
                    f.row(
                        "Model name",
                        Some("Exact model ID sent to the API."),
                        Trailing::Controls(vec![Ctl::Field {
                            id: FieldId::Model,
                            w: 310.0,
                            secret: false,
                            mono: true,
                            placeholder: "Model ID (required)",
                            value: model_val,
                        }]),
                    );
                });
            }
            if let Some(note) = facts.brain_note {
                f.y -= 8.0;
                f.note(note);
                f.y += 12.0;
            }
            if brain::provider(&settings.provider).scripted() {
                f.y -= 8.0;
                f.note(super::choice::DEMO_NOTICE);
                f.y += 12.0;
            }
            let accounts = brain::key_accounts();
            let account = accounts[v.key_account.min(accounts.len() - 1)];
            let key_saved = (facts.key_saved)(account);
            section!("API keys", {
                f.row(
                    "Key",
                    None,
                    Trailing::Controls(vec![Ctl::Popup {
                        text: account,
                        w: 200.0,
                        mono: true,
                        hit: Hit::PickKeyAccount,
                    }]),
                );
                if key_saved && !v.draft.replacing {
                    f.row(
                        "Saved in Credential Manager",
                        None,
                        Trailing::Controls(vec![
                            Ctl::Button {
                                text: "Replace",
                                hit: Hit::ReplaceKey,
                                enabled: true,
                            },
                            Ctl::Button {
                                text: "Remove",
                                hit: Hit::RemoveKey,
                                enabled: true,
                            },
                        ]),
                    );
                } else {
                    let field_w = if key_saved {
                        f.w - 24.0 - 156.0
                    } else {
                        f.w - 24.0 - 84.0
                    };
                    let mut key_ctls = vec![
                        Ctl::Field {
                            id: FieldId::Key,
                            w: field_w,
                            secret: true,
                            mono: false,
                            placeholder: "Paste the key",
                            value: &v.draft.value,
                        },
                        Ctl::Button {
                            text: "Save",
                            hit: Hit::SaveKey,
                            enabled: v.draft.can_save(),
                        },
                    ];
                    if key_saved {
                        key_ctls.push(Ctl::Button {
                            text: "Cancel",
                            hit: Hit::CancelKeyReplace,
                            enabled: true,
                        });
                    }
                    f.row("", None, Trailing::Controls(key_ctls));
                }
                if v.draft.save_failed {
                    f.row("Could not save to Credential Manager. Try again.", None, Trailing::None);
                }
            });
            f.y -= 8.0;
            f.note("Keys stay in Windows Credential Manager. Freefall hands the selected model's key (and the OpenAI key, for voice and the safety check) only to the brain it starts on this PC, as that process's environment: never over the network, never to files or logs. Saving a key or changing the model restarts that brain.");
            f.y += 12.0;
            section!("Reasoning", {
                f.row(
                    "Reasoning effort",
                    Some("Lower effort answers faster; Off skips extra thinking when supported."),
                    Trailing::Controls(vec![Ctl::Popup {
                        text: settings.reasoning_effort.title(),
                        w: 140.0,
                        mono: false,
                        hit: Hit::PickReasoningEffort,
                    }]),
                );
                f.row(
                    "Adaptive reasoning",
                    Some("Runs fast on routine steps and thinks harder only on risky or confirmed turns."),
                    Trailing::Switch(settings.adaptive_reasoning, Some(Setting::AdaptiveReasoning)),
                );
            });
            section!("Visual grounding model (optional)", {
                let active_grounding = settings.grounding_model.trim();
                let active_label = grounding_model_label(active_grounding);
                let active_missing_weights = !active_grounding.is_empty()
                    && matches!(
                        facts.grounding.state(active_grounding),
                        GroundingModelState::Missing | GroundingModelState::Failed(_)
                    );
                let active_missing_runtime =
                    !active_grounding.is_empty() && facts.grounding.runtime_ready == Some(false);
                let (active_note, active_dot) = if active_grounding.is_empty() {
                    (
                        "Optional and off by default: your main model plans and clicks on its own with zero extra VRAM.",
                        p.ink3,
                    )
                } else if active_missing_weights {
                    (
                        "Selected, but model files are missing — download or import below (using main model until ready).",
                        p.hold,
                    )
                } else if active_missing_runtime {
                    (
                        "Selected, but llama.cpp runtime is not installed yet — click Auto setup below (using main model until ready).",
                        p.hold,
                    )
                } else {
                    (
                        "Local llama-server starts on demand to refine click/drag coordinates; falls back to the main model if unavailable.",
                        p.landed,
                    )
                };
                let active_trailing = if active_grounding.is_empty() {
                    Trailing::Text(active_label)
                } else {
                    Trailing::Controls(vec![
                        Ctl::Status {
                            text: active_label,
                            dot: active_dot,
                        },
                        Ctl::Button {
                            text: "Turn off",
                            hit: Hit::DisableGroundingModel,
                            enabled: true,
                        },
                    ])
                };
                f.row("Active grounder", Some(active_note), active_trailing);
                f.row(
                    "High-res crop refinement",
                    Some("Runs a second zoomed pass on small buttons when a local grounding model is active."),
                    Trailing::Switch(settings.grounding_refine, Some(Setting::GroundingRefine)),
                );
                let (rt_note, rt_trailing) = if facts.grounding.setup_running {
                    (
                        "Downloading prebuilt llama.cpp (llama-server) in a PowerShell window (GitHub first, China mirror fallback).",
                        Trailing::Controls(vec![Ctl::Status {
                            text: "Setting up\u{2026}",
                            dot: p.hold,
                        }]),
                    )
                } else if facts.grounding.runtime_ready == Some(true) {
                    (
                        "Local llama-server runtime detected (loopback 127.0.0.1 only, starts only when a grounding model is enabled).",
                        Trailing::Controls(vec![Ctl::Status {
                            text: "Ready",
                            dot: p.landed,
                        }]),
                    )
                } else if facts.grounding.runtime_ready == Some(false) {
                    (
                        facts.grounding.setup_error.as_deref().unwrap_or(
                            "Required only if you enable a local grounding model. Auto-detects NVIDIA CUDA or Vulkan/CPU.",
                        ),
                        Trailing::Controls(vec![Ctl::Button {
                            text: "Auto setup",
                            hit: Hit::SetupLlamaRuntime,
                            enabled: true,
                        }]),
                    )
                } else {
                    (
                        "Optional local GGUF runner (llama.cpp) for visual grounding models.",
                        Trailing::Text("Checking\u{2026}"),
                    )
                };
                f.row("Local grounding runtime (llama.cpp)", Some(rt_note), rt_trailing);
                for (idx, gm) in LOCAL_GROUNDING_MODELS.iter().enumerate() {
                    let st = facts.grounding.state(gm.id);
                    let partial_pct = facts.grounding.partial_progress(gm.id);
                    let active = active_grounding.eq_ignore_ascii_case(gm.id);
                    let note = match &st {
                        GroundingModelState::Downloading(pct) => {
                            format!("{} \u{00B7} Downloading {}%", gm.size, (pct * 100.0).round() as u32)
                        }
                        GroundingModelState::Importing(pct) => {
                            format!("{} \u{00B7} Importing {}%", gm.size, (pct * 100.0).round() as u32)
                        }
                        GroundingModelState::Missing if partial_pct.is_some() => {
                            let pct = partial_pct.unwrap_or(0.0);
                            format!(
                                "{} \u{00B7} Paused at {}% (resumable)",
                                gm.size,
                                (pct * 100.0).round() as u32
                            )
                        }
                        GroundingModelState::Failed(msg) => format!("{} \u{00B7} {}", gm.size, msg),
                        _ => format!("{} \u{00B7} {}", gm.size, gm.note),
                    };
                    let trailing = match st {
                        GroundingModelState::Ready => {
                            let mut ctls = Vec::new();
                            if active {
                                ctls.push(Ctl::Status {
                                    text: "Active",
                                    dot: p.landed,
                                });
                            } else {
                                ctls.push(Ctl::Button {
                                    text: "Use",
                                    hit: Hit::UseGroundingModel(idx),
                                    enabled: !facts.grounding.is_busy(),
                                });
                            }
                            ctls.push(Ctl::Button {
                                text: "Remove",
                                hit: Hit::RemoveGroundingModel(idx),
                                enabled: !facts.grounding.is_busy(),
                            });
                            Trailing::Controls(ctls)
                        }
                        GroundingModelState::Downloading(_) | GroundingModelState::Importing(_) => {
                            Trailing::Button("Cancel", Hit::CancelGroundingDownload)
                        }
                        GroundingModelState::Checking => Trailing::Text("Checking\u{2026}"),
                        GroundingModelState::Missing | GroundingModelState::Failed(_) => Trailing::Controls(vec![
                            Ctl::Button {
                                text: if partial_pct.is_some() { "Resume" } else { "Download" },
                                hit: Hit::DownloadGroundingModel(idx),
                                enabled: !facts.grounding.is_busy() && !facts.grounding.no_brain,
                            },
                            Ctl::Button {
                                text: "Import",
                                hit: Hit::ImportGroundingModel(idx),
                                enabled: !facts.grounding.is_busy() && !facts.grounding.no_brain,
                            },
                        ]),
                    };
                    f.row(gm.name, Some(&note), trailing);
                }
            });
            f.y -= 8.0;
            f.note(
                "Completely optional: without a grounding model, Freefall runs normally using your main model. Downloads support resume, try Hugging Face first and fall back to a China mirror automatically.",
            );
            f.y += 12.0;
        }
        // 3: Safety
        3 => {
            let cd = format!("{} s", settings.countdown);
            let tol_note = format!("{} Used in Drive and Dry-run.", settings.pointer_tolerance.note());
            section!("Safety", {
                f.row(
                    "Ask before sending, deleting, paying or entering a password",
                    Some("Everything else runs without asking. Off: Freefall never asks."),
                    Trailing::Switch(settings.confirm_risky, Some(Setting::ConfirmRisky)),
                );
                f.row(
                    "Countdown",
                    Some("How long a confirmation waits. If you don't choose Do it now, Freefall does not do it."),
                    Trailing::Controls(vec![
                        Ctl::Button {
                            text: "-",
                            hit: Hit::CountdownStep(-1),
                            enabled: settings.countdown > 1,
                        },
                        Ctl::Keycap { text: &cd },
                        Ctl::Button {
                            text: "+",
                            hit: Hit::CountdownStep(1),
                            enabled: settings.countdown < 10,
                        },
                    ]),
                );
                f.row(
                    "Allow Drive mode",
                    Some("Drive uses your real mouse and keyboard. Press Esc twice to stop."),
                    Trailing::Switch(settings.drive_consent, Some(Setting::DriveConsent)),
                );
                f.row(
                    "Let my input interrupt a running task",
                    Some("On: touching the mouse or keyboard stops Drive and Dry-run (Background never stops on input). Off: only Esc twice stops. Esc twice always stops everything."),
                    Trailing::Switch(settings.interrupt_on_input, Some(Setting::InterruptOnInput)),
                );
                f.row("Stop", None, Trailing::Text("Esc twice, always on"));
                f.row(
                    "Pointer tolerance",
                    Some(&tol_note),
                    Trailing::Controls(vec![Ctl::Segment {
                        items: vec![
                            (
                                "Sensitive",
                                settings.pointer_tolerance == PointerTolerance::Sensitive,
                                Hit::PointerTolerance(0),
                            ),
                            (
                                "Standard",
                                settings.pointer_tolerance == PointerTolerance::Standard,
                                Hit::PointerTolerance(1),
                            ),
                            (
                                "Assistive",
                                settings.pointer_tolerance == PointerTolerance::Assistive,
                                Hit::PointerTolerance(2),
                            ),
                        ],
                        w: 240.0,
                    }]),
                );
            });
        }
        // 4: Shortcuts
        4 => {
            let talk_spec = settings
                .talk_shortcut
                .unwrap_or(super::store::ShortcutSpec::DEFAULT_TALK);
            let talk_disp = if v.recording_shortcut == Some(0) {
                "Press shortcut\u{2026}".to_string()
            } else if settings.talk_shortcut.is_none() && !model.talk_hotkey.is_empty() {
                model.talk_hotkey.clone()
            } else {
                talk_spec.display()
            };
            let open_disp = if v.recording_shortcut == Some(1) {
                "Press shortcut\u{2026}".to_string()
            } else if let Some(sc) = settings.open_shortcut {
                sc.display()
            } else if !model.hotkey.is_empty() {
                model.hotkey.clone()
            } else {
                super::store::ShortcutSpec::DEFAULT_OPEN.display()
            };
            let stop_disp = if v.recording_shortcut == Some(2) {
                "Press shortcut\u{2026}".to_string()
            } else {
                settings
                    .stop_shortcut
                    .as_ref()
                    .map(|sc| sc.display())
                    .unwrap_or_else(|| "Not set".into())
            };
            section!("Keys", {
                f.row(
                    "Push to talk (hold)",
                    None,
                    Trailing::Button(&talk_disp, Hit::RecordShortcut(0)),
                );
                let mut open_ctls = vec![Ctl::Button {
                    text: &open_disp,
                    hit: Hit::RecordShortcut(1),
                    enabled: true,
                }];
                if settings.open_shortcut.is_some() {
                    open_ctls.push(Ctl::Link {
                        text: "Clear",
                        hit: Hit::ClearShortcut(1),
                    });
                }
                f.row("Open the command box", None, Trailing::Controls(open_ctls));
                f.row("Stop everything", None, Trailing::Keycap("Esc Esc"));
                let mut stop_ctls = vec![Ctl::Button {
                    text: &stop_disp,
                    hit: Hit::RecordShortcut(2),
                    enabled: true,
                }];
                if settings.stop_shortcut.is_some() {
                    stop_ctls.push(Ctl::Link {
                        text: "Clear",
                        hit: Hit::ClearShortcut(2),
                    });
                }
                f.row("Also stop with", None, Trailing::Controls(stop_ctls));
                f.row(
                    "Confirm / cancel",
                    None,
                    Trailing::Controls(vec![Ctl::Keycap { text: "Enter" }, Ctl::Keycap { text: "Esc" }]),
                );
                if talk_spec != super::store::ShortcutSpec::DEFAULT_TALK {
                    f.row(
                        "",
                        None,
                        Trailing::Button("Restore Ctrl+Space", Hit::RestoreTalkShortcut),
                    );
                }
            });
            if let Some(note) = facts.shortcut_note {
                f.y -= 8.0;
                f.note(note);
                f.y += 8.0;
            }
            f.note("Esc twice always stops everything and cannot be changed. Click a shortcut button, then press your new modifier + key combination.");
        }
        // 5: Privacy
        5 => {
            let private = settings.capture_mode == CaptureMode::App;
            let private_label = if settings.private_app.trim().is_empty() {
                "Pick an app"
            } else {
                settings.private_app.as_str()
            };
            let sending_summary = format!("{}.", model.sending_text());
            section!("What leaves your PC", {
                f.row(
                    "Share",
                    Some(&sending_summary),
                    Trailing::Controls(vec![Ctl::Segment {
                        items: vec![
                            ("Whole screen", !private, Hit::CaptureScope(false)),
                            ("Private mode", private, Hit::CaptureScope(true)),
                        ],
                        w: 220.0,
                    }]),
                );
                if private {
                    f.row(
                        "App to share",
                        Some("Only that app's windows are sent; everything else is blacked out, and Freefall reads and acts in that app only."),
                        Trailing::Controls(vec![Ctl::Popup {
                            text: private_label,
                            w: 170.0,
                            mono: false,
                            hit: Hit::PickPrivateApp,
                        }]),
                    );
                }
            });
            section!("What the model sees", {
                f.row(
                    "Let the model see Freefall",
                    Some("Off: the companion, pills and popover are hidden from screen capture."),
                    Trailing::Switch(settings.let_model_see_freefall, Some(Setting::LetModelSeeFreefall)),
                );
            });
            section!("Memory", {
                f.row(
                    "Remember my recent tasks and preferences",
                    Some("Kept only on this PC in ~/.freefall/memory.json. A short summary goes to the model you picked with each request."),
                    Trailing::Switch(settings.memory_enabled, Some(Setting::Memory)),
                );
                if facts.memory.is_empty() {
                    f.row("Nothing remembered yet.", None, Trailing::None);
                } else {
                    for pref in facts.memory.preferences.iter().take(4) {
                        f.row("Preference", Some(&pref.text), Trailing::None);
                    }
                    for task in facts.memory.tasks.iter().take(4) {
                        f.row("Task", Some(&task.text), Trailing::None);
                    }
                    f.row("Memory", None, Trailing::Button("Clear memory", Hit::ClearMemory));
                }
            });
            let note_app_label = if v.note_app.trim().is_empty() {
                "Choose a running app"
            } else {
                v.note_app.as_str()
            };
            section!("Notes for one app", {
                f.row(
                    "Per-app instructions",
                    Some("Instructions the model follows in one app only. Sent only while that app is the target or in front."),
                    Trailing::None,
                );
                for (idx, app) in facts.app_notes.app_names().into_iter().enumerate() {
                    let joined = facts
                        .app_notes
                        .apps
                        .get(app)
                        .map(|lines| lines.join(" \u{00B7} "))
                        .unwrap_or_default();
                    f.row(app, Some(&joined), Trailing::Button("Remove", Hit::RemoveAppNote(idx)));
                }
                f.row(
                    "App",
                    None,
                    Trailing::Controls(vec![Ctl::Popup {
                        text: note_app_label,
                        w: 180.0,
                        mono: false,
                        hit: Hit::PickNoteApp,
                    }]),
                );
                f.row(
                    "Note",
                    None,
                    Trailing::Controls(vec![
                        Ctl::Field {
                            id: FieldId::AppNote,
                            w: f.w - 24.0 - 150.0,
                            secret: false,
                            mono: false,
                            placeholder: "One line, up to 200 characters",
                            value: &v.note_draft,
                        },
                        Ctl::Button {
                            text: "Add note",
                            hit: Hit::AddAppNote,
                            enabled: !v.note_app.trim().is_empty() && !v.note_draft.trim().is_empty(),
                        },
                    ]),
                );
                if let Some(err) = facts.app_notes_error {
                    f.row(err, None, Trailing::None);
                }
            });
            section!("Permissions", {
                f.row(
                    "Microphone",
                    Some("Manage microphone access in Windows Privacy Settings."),
                    Trailing::Button("Open Settings", Hit::OpenPermission(2)),
                );
            });
            section!("On this PC", {
                f.row(
                    facts.data_dir,
                    Some("Settings and history."),
                    Trailing::Button("Open folder", Hit::OpenData),
                );
                f.row("History", None, Trailing::Button("Clear history", Hit::ClearHistory));
            });
        }
        // 6: About
        _ => {
            f.y += 10.0;
            let cx = f.x + f.w / 2.0;
            f.s.push(Op::Drop {
                x: cx - 22.0,
                y: f.y,
                size: 48.0,
                state: BuddyState::Idle,
                shimmer: None,
            });
            f.y += 60.0;
            f.s.text(
                Rect::new(f.x, f.y, f.w, 24.0),
                "Freefall",
                Font::TITLE,
                p.ink,
                Align::Center,
            );
            f.y += 24.0;
            f.s.text(
                Rect::new(f.x, f.y, f.w, 18.0),
                facts.version,
                Font::CALLOUT,
                p.ink2,
                Align::Center,
            );
            f.y += 24.0;
            section!("Diagnostics", {
                let doc_note = facts
                    .doctor_summary
                    .unwrap_or("Checks capture, displays, privilege/UIPI, audio, GPU/Qwen-ASR, and brain locally without taking a screenshot.");
                f.row(
                    "System health check",
                    Some(doc_note),
                    Trailing::Button("Run doctor", Hit::RunDoctor),
                );
                let exp_note = facts
                    .diagnostics_note
                    .unwrap_or("Exports a redacted JSON report (strips API keys, typed text, and user paths).");
                f.row(
                    "Diagnostic bundle",
                    Some(exp_note),
                    Trailing::Button("Export report", Hit::ExportDiagnostics),
                );
            });
            section!("Updates", {
                f.row(
                    "Check for Updates",
                    facts.update_status,
                    Trailing::Button("Check now", Hit::CheckUpdates),
                );
            });
            f.note("Freefall sees your screen and works in your apps when you ask. Open source, MIT licensed.");
        }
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

#[cfg(test)]
mod tests {
    use super::super::draw::Estimate;
    use super::*;

    fn facts() -> Facts<'static> {
        static CG: ChatGptSignIn = ChatGptSignIn::Unchecked;
        static SP: std::sync::OnceLock<SpeechInstall> = std::sync::OnceLock::new();
        static GR: std::sync::OnceLock<GroundingInstall> = std::sync::OnceLock::new();
        static MEM: std::sync::OnceLock<MemoryContents> = std::sync::OnceLock::new();
        static AN: std::sync::OnceLock<app_notes::Answer> = std::sync::OnceLock::new();
        static MT: MicTestState = MicTestState::Idle;
        static VC: [(String, String); 0] = [];
        Facts {
            open_at_sign_in: false,
            data_dir: "%APPDATA%\\Freefall",
            version: "Version 0.2.0",
            brain_note: None,
            chatgpt: &CG,
            speech: SP.get_or_init(SpeechInstall::new),
            grounding: GR.get_or_init(GroundingInstall::new),
            memory: MEM.get_or_init(MemoryContents::default),
            app_notes: AN.get_or_init(app_notes::Answer::default),
            app_notes_error: None,
            update_status: None,
            shortcut_note: None,
            mic_test: &MT,
            vocab_entries: &VC,
            vocab_error: None,
            doctor_summary: None,
            diagnostics_note: None,
            local_actions_count: 0,
            key_saved: &|a| a == "OPENAI_API_KEY",
        }
    }

    #[test]
    fn every_tab_lays_out() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        for (tab, name) in TABS.iter().enumerate() {
            let v = View { tab, ..View::default() };
            let s = layout(&Settings::default(), &m, &facts(), &v, &Palette::light(), &Estimate);
            assert!(s.texts().contains(name));
            assert_eq!(
                s.hits.iter().filter(|(_, h)| matches!(h, Hit::Tab(_))).count(),
                TABS.len()
            );
        }
    }

    #[test]
    fn switches_and_buttons_are_clickable() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let s = layout(
            &Settings::default(),
            &m,
            &facts(),
            &View::default(),
            &Palette::dark(),
            &Estimate,
        );
        let r = s
            .hits
            .iter()
            .find(|(_, h)| *h == Hit::Toggle(Setting::Companion))
            .unwrap()
            .0;
        assert_eq!(
            s.hit(r.right() - 10.0, r.mid_y()),
            Some(Hit::Toggle(Setting::Companion))
        );
        // Safety tab now exposes DriveConsent and ConfirmRisky switches!
        let v = View {
            tab: 3,
            ..View::default()
        };
        let s = layout(&Settings::default(), &m, &facts(), &v, &Palette::dark(), &Estimate);
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::Toggle(Setting::DriveConsent)));
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::Toggle(Setting::ConfirmRisky)));
    }

    #[test]
    fn models_pick_a_provider_and_keep_keys() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let mut v = View {
            tab: 2,
            ..View::default()
        };
        let s = layout(&Settings::default(), &m, &facts(), &v, &Palette::light(), &Estimate);
        let t = s.texts();
        assert!(t.contains(&"OpenAI"), "the provider popup");
        assert!(t.contains(&"OPENROUTER_API_KEY"), "the first key account");
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::PickProvider));
        assert!(
            s.inputs
                .iter()
                .any(|i| i.id == FieldId::BrainUrl && i.value.starts_with("ws://"))
        );
        assert!(
            s.inputs
                .iter()
                .any(|i| i.id == FieldId::Model && i.value == "gpt-6-luna")
        );
        assert!(s.inputs.iter().any(|i| i.id == FieldId::Key && i.secret));
        assert!(!s.hits.iter().any(|(_, h)| *h == Hit::SaveKey), "nothing typed yet");
        v.key_account = brain::key_accounts()
            .iter()
            .position(|a| *a == "OPENAI_API_KEY")
            .unwrap();
        let s = layout(&Settings::default(), &m, &facts(), &v, &Palette::light(), &Estimate);
        assert!(s.texts().contains(&"Saved in Credential Manager"));
        assert!(s.inputs.iter().all(|i| i.id != FieldId::Key));
    }

    #[test]
    fn voice_tab_exposes_independent_cloud_speech_api() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let v_top = View {
            tab: 1,
            scroll: 0.0,
            ..View::default()
        };
        let v = View {
            tab: 1,
            scroll: 560.0,
            ..View::default()
        };
        let settings = Settings {
            voice_stt_provider: VoiceSttProvider::OpenaiCompatible,
            voice_stt_url: "https://api.siliconflow.cn/v1".into(),
            voice_stt_model: "FunAudioLLM/SenseVoiceSmall".into(),
            ..Settings::default()
        };
        let s_top = layout(&settings, &m, &facts(), &v_top, &Palette::light(), &Estimate);
        assert!(s_top.hits.iter().any(|(_, h)| *h == Hit::PickLiveProvider));

        let s = layout(&settings, &m, &facts(), &v, &Palette::light(), &Estimate);
        assert!(s.texts().contains(&"Cloud speech-to-text (non-Live)"));
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::PickVoiceSttProvider));
        assert!(
            s.hits
                .iter()
                .any(|(_, h)| *h == Hit::Toggle(Setting::VoiceSttAllowHttp))
        );
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::ResetVoiceStt));
        assert!(
            s.inputs
                .iter()
                .any(|i| i.id == FieldId::VoiceSttUrl && i.value == "https://api.siliconflow.cn/v1")
        );
        assert!(
            s.inputs
                .iter()
                .any(|i| i.id == FieldId::VoiceSttModel && i.value == "FunAudioLLM/SenseVoiceSmall")
        );
        assert!(s.inputs.iter().any(|i| i.id == FieldId::VoiceSttKey && i.secret));

        // When the independent voice key is saved, Replace and Remove buttons appear instead of the secret field.
        let mut f_saved = facts();
        f_saved.key_saved = &|a| a == brain::VOICE_STT_KEY_ACCOUNT;
        let s2 = layout(&settings, &m, &f_saved, &v, &Palette::light(), &Estimate);
        assert!(s2.hits.iter().any(|(_, h)| *h == Hit::ReplaceVoiceSttKey));
        assert!(s2.hits.iter().any(|(_, h)| *h == Hit::RemoveVoiceSttKey));
        assert!(s2.inputs.iter().all(|i| i.id != FieldId::VoiceSttKey));

        // Replacing a saved voice key shows Cancel + Save + secret field, and preserves scroll drafts & error.
        let mut v_rep = v.clone();
        v_rep.scroll = 620.0;
        v_rep.voice_key_draft.begin_replacement();
        v_rep.voice_key_draft.value = "sk-new".into();
        v_rep.voice_stt_url_draft = Some("http://bad-remote.example/v1".into());
        v_rep.voice_stt_url_error = Some(brain::STT_URL_TLS_RULE.into());
        let s3 = layout(&settings, &m, &f_saved, &v_rep, &Palette::light(), &Estimate);
        assert!(s3.hits.iter().any(|(_, h)| *h == Hit::CancelVoiceSttKeyReplace));
        assert!(s3.hits.iter().any(|(_, h)| *h == Hit::SaveVoiceSttKey));
        assert!(
            s3.inputs
                .iter()
                .any(|i| i.id == FieldId::VoiceSttUrl && i.value == "http://bad-remote.example/v1")
        );
        assert!(
            s3.inputs
                .iter()
                .any(|i| i.id == FieldId::VoiceSttKey && i.secret && i.value == "sk-new")
        );
        assert!(s3.texts().contains(&brain::STT_URL_TLS_RULE));

        // DeepSeek protocol uses its single built-in `asr` model without a Model edit control.
        let ds_settings = Settings {
            voice_stt_provider: VoiceSttProvider::Deepseek,
            ..Settings::default()
        };
        let s4 = layout(&ds_settings, &m, &facts(), &v, &Palette::light(), &Estimate);
        assert!(s4.inputs.iter().all(|i| i.id != FieldId::VoiceSttModel));
        assert!(s4.texts().contains(&"asr"));

        // Even with saved defaults, an uncommitted/invalid URL draft surfaces the Reset button.
        let v_err = View {
            tab: 1,
            scroll: 400.0,
            voice_stt_url_draft: Some("http://bad".into()),
            voice_stt_url_error: Some(brain::STT_URL_TLS_RULE.into()),
            ..View::default()
        };
        let s5 = layout(&Settings::default(), &m, &facts(), &v_err, &Palette::light(), &Estimate);
        assert!(s5.hits.iter().any(|(_, h)| *h == Hit::ResetVoiceStt));
    }

    #[test]
    fn voice_tab_offers_download_and_import_for_on_device_models() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let v = View {
            tab: 1,
            scroll: 880.0,
            ..View::default()
        };
        let mut speech = SpeechInstall::new();
        speech.feed_status("parakeet:v3 missing");
        speech.feed_status("whisper:small missing");
        let mut f = facts();
        f.speech = &speech;
        let s = layout(&Settings::default(), &m, &f, &v, &Palette::light(), &Estimate);
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::DownloadSpeechModel(0)));
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::ImportSpeechModel(0)));
        assert!(s.texts().contains(&"Download"));
        assert!(s.texts().contains(&"Import"));

        // While importing one model, Cancel appears and other models' Download/Import buttons disable.
        speech.begin_import("parakeet:v3");
        speech.feed_install("progress 0.50");
        let mut f2 = facts();
        f2.speech = &speech;
        let s2 = layout(&Settings::default(), &m, &f2, &v, &Palette::light(), &Estimate);
        assert!(s2.hits.iter().any(|(_, h)| *h == Hit::CancelSpeechDownload));
        assert!(s2.texts().iter().any(|t| t.contains("Importing 50%")));
        assert!(!s2.hits.iter().any(|(_, h)| *h == Hit::DownloadSpeechModel(2)));
        assert!(!s2.hits.iter().any(|(_, h)| *h == Hit::ImportSpeechModel(2)));

        // Built-in Windows Speech (zh-CN) offers Use without Download/Import/Remove.
        let win_idx = LOCAL_SPEECH_MODELS
            .iter()
            .position(|m| m.id == "windows:zh-CN")
            .expect("windows:zh-CN in LOCAL_SPEECH_MODELS");
        let v_win = View {
            tab: 1,
            scroll: (s2.content_height - HEIGHT - 440.0).max(0.0),
            ..View::default()
        };
        let s3 = layout(&Settings::default(), &m, &f2, &v_win, &Palette::light(), &Estimate);
        assert!(s3.hits.iter().any(|(_, h)| *h == Hit::UseSpeechModel(win_idx)));
        assert!(!s3.hits.iter().any(|(_, h)| *h == Hit::DownloadSpeechModel(win_idx)));
        assert!(!s3.hits.iter().any(|(_, h)| *h == Hit::RemoveSpeechModel(win_idx)));
        assert!(s3.texts().iter().any(|t| t.contains("China mirror")));

        // Qwen3-ASR runtime row exposes Auto setup when missing and Ready once installed.
        speech.feed_status("qwen-asr-runtime missing");
        let mut f3 = facts();
        f3.speech = &speech;
        let s4 = layout(&Settings::default(), &m, &f3, &v_win, &Palette::light(), &Estimate);
        assert!(s4.hits.iter().any(|(_, h)| *h == Hit::SetupQwenAsrRuntime));
        assert!(s4.texts().contains(&"Auto setup"));

        speech.feed_status("qwen-asr-runtime ready");
        let mut f4 = facts();
        f4.speech = &speech;
        let s5 = layout(&Settings::default(), &m, &f4, &v_win, &Palette::light(), &Estimate);
        assert!(!s5.hits.iter().any(|(_, h)| *h == Hit::SetupQwenAsrRuntime));
        assert!(s5.texts().contains(&"Ready"));
    }

    #[test]
    fn models_tab_exposes_custom_private_model_section() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let custom_key_idx = brain::key_accounts()
            .iter()
            .position(|a| *a == brain::CUSTOM_MODEL_KEY_ACCOUNT)
            .expect("CUSTOM_OPENAPI_KEY must be in key_accounts");
        let v = View {
            tab: 2,
            scroll: 220.0,
            key_account: custom_key_idx,
            ..View::default()
        };
        let settings = Settings {
            provider: brain::CUSTOM_PROVIDER.into(),
            model: "private-qwen-27b".into(),
            custom_model_url: "http://10.0.0.5:8080".into(),
            custom_model_alias: "Lab Qwen".into(),
            custom_model_name: "private-qwen-27b".into(),
            custom_allow_http: true,
            ..Settings::default()
        };
        let s = layout(&settings, &m, &facts(), &v, &Palette::light(), &Estimate);
        let t = s.texts();
        assert!(t.contains(&"Custom private model"));
        assert!(t.contains(&"API URL"));
        assert!(t.contains(&"Model alias"));
        assert!(t.contains(&"Model name"));
        assert!(t.contains(&"Allow HTTP (unencrypted)"));
        // Unified under API keys (CUSTOM_OPENAPI_KEY) — no duplicate Password/API key row inside Custom section.
        assert!(!t.contains(&"Password / API key"));
        assert!(t.contains(&"CUSTOM_OPENAPI_KEY"));
        assert!(
            s.inputs
                .iter()
                .any(|i| i.id == FieldId::CustomModelUrl && i.value == "http://10.0.0.5:8080")
        );
        assert!(
            s.inputs
                .iter()
                .any(|i| i.id == FieldId::CustomModelAlias && i.value == "Lab Qwen")
        );
        assert!(
            s.inputs
                .iter()
                .any(|i| i.id == FieldId::Model && i.value == "private-qwen-27b")
        );
        assert!(s.inputs.iter().any(|i| i.id == FieldId::Key && i.secret));
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::Toggle(Setting::CustomAllowHttp)));

        // When CUSTOM_OPENAPI_KEY is saved, API keys shows Replace and Remove buttons instead of the secret field.
        let mut f_saved = facts();
        f_saved.key_saved = &|a| a == brain::CUSTOM_MODEL_KEY_ACCOUNT;
        let s2 = layout(&settings, &m, &f_saved, &v, &Palette::light(), &Estimate);
        assert!(s2.hits.iter().any(|(_, h)| *h == Hit::ReplaceKey));
        assert!(s2.hits.iter().any(|(_, h)| *h == Hit::RemoveKey));
        assert!(s2.inputs.iter().all(|i| i.id != FieldId::Key));

        // Replacing in API keys preserves typed/pasted draft value in FieldId::Key (never wiped back to "")
        // and exposes Save + Cancel, alongside any Custom URL inline error.
        let mut v_rep = View {
            tab: 2,
            scroll: 260.0,
            key_account: custom_key_idx,
            ..View::default()
        };
        v_rep.draft.begin_replacement();
        v_rep.draft.value = "sk-custom-test".into();
        v_rep.custom_url_draft = Some("http://10.0.0.5:8080".into());
        v_rep.custom_url_error = Some(brain::CUSTOM_URL_TLS_RULE.into());
        let s3 = layout(&settings, &m, &f_saved, &v_rep, &Palette::light(), &Estimate);
        assert!(s3.hits.iter().any(|(_, h)| *h == Hit::CancelKeyReplace));
        assert!(s3.hits.iter().any(|(_, h)| *h == Hit::SaveKey));
        assert!(
            s3.inputs
                .iter()
                .any(|i| i.id == FieldId::Key && i.secret && i.value == "sk-custom-test")
        );
        assert!(s3.texts().contains(&brain::CUSTOM_URL_TLS_RULE));

        // Long aliases truncate cleanly in the compact Provider and model status pill.
        let long_alias = Settings {
            custom_model_alias: "Very Long Private Enterprise Model Alias".into(),
            ..settings
        };
        let s4 = layout(
            &long_alias,
            &m,
            &facts(),
            &View {
                tab: 2,
                scroll: 0.0,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        assert!(s4.texts().contains(&"Very Long Pri\u{2026}"));
    }

    #[test]
    fn voice_and_custom_url_inputs_stay_inside_card_bounds() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let card_left = SIDEBAR + 24.0 + 12.0;
        let card_right = WIDTH - 24.0 - 12.0;

        let voice_settings = Settings {
            voice_stt_provider: VoiceSttProvider::Qwen,
            voice_stt_url: "wss://ws-demo.cn-beijing.maas.aliyuncs.com/api-ws/v1/realtime".into(),
            voice_stt_model: "qwen-audio-3.1-realtime-flash".into(),
            ..Settings::default()
        };
        let sv = layout(
            &voice_settings,
            &m,
            &facts(),
            &View {
                tab: 1,
                scroll: 450.0,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        let url_input = sv
            .inputs
            .iter()
            .find(|i| i.id == FieldId::VoiceSttUrl)
            .expect("VoiceSttUrl input present");
        assert!(url_input.rect.x >= card_left, "left bound: {:?}", url_input.rect);
        assert!(
            url_input.rect.right() <= card_right + 0.5,
            "right bound: {:?}",
            url_input.rect
        );
        assert!(url_input.rect.w >= 300.0, "wide enough for URLs: {:?}", url_input.rect);
        assert!(sv.texts().contains(&"Supports https:// or wss://"));

        for inp in &sv.inputs {
            assert!(inp.rect.x >= card_left - 0.5 && inp.rect.right() <= card_right + 0.5);
        }

        // Selecting an on-device speech_model reflects as ON in the "Voice stays on this PC" switch,
        // collapses paused cloud Live & Cloud STT inputs, and preserves Reset when custom cloud STT exists.
        let local_model_settings = Settings {
            voice_local: false,
            speech_model: "whisper:small".into(),
            local_live_voice: true,
            live_provider: brain::CUSTOM_LIVE_SENTINEL.into(),
            live_url: "ws://127.0.0.1:8091/v1/realtime".into(),
            live_model: "openbmb/MiniCPM-o-4_5".into(),
            voice_stt_provider: VoiceSttProvider::OpenaiCompatible,
            voice_stt_url: "https://api.siliconflow.cn/v1".into(),
            ..Settings::default()
        };
        assert!(local_model_settings.voice_stays_local());
        let sl_top = layout(
            &local_model_settings,
            &m,
            &facts(),
            &View {
                tab: 1,
                scroll: 0.0,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        assert!(sl_top.texts().contains(&"On-device live"));
        assert!(
            sl_top
                .texts()
                .contains(&"Using Whisper Small for hands-free Live voice (audio stays on this PC).")
        );
        assert!(sl_top.hits.iter().all(|(_, h)| *h != Hit::PickLiveProvider));
        assert!(sl_top.inputs.iter().all(|i| i.id != FieldId::LiveUrl));
        assert!(sl_top.inputs.iter().all(|i| i.id != FieldId::LiveModel));
        let sl = layout(
            &local_model_settings,
            &m,
            &facts(),
            &View {
                tab: 1,
                scroll: 320.0,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        assert!(sl.texts().contains(&"Paused while Voice stays on this PC is on."));
        assert!(sl.hits.iter().any(|(_, h)| *h == Hit::ResetVoiceStt));
        assert!(sl.inputs.iter().all(|i| i.id != FieldId::VoiceSttUrl));
        assert!(sl.inputs.iter().all(|i| i.id != FieldId::VoiceSttModel));
        assert!(sl.inputs.iter().all(|i| i.id != FieldId::VoiceSttKey));

        // While Live or listening is active, Test mic is disabled with an actionable explanation.
        let mut m_live = Model::new("Ctrl+Space", true, Vec::new());
        m_live.live = true;
        let sl_live = layout(
            &local_model_settings,
            &m_live,
            &facts(),
            &View {
                tab: 1,
                scroll: 0.0,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        assert!(
            sl_live
                .texts()
                .contains(&"Stop Live or voice capture before running a microphone test.")
        );
        assert!(sl_live.hits.iter().all(|(_, h)| *h != Hit::MicTestToggle));

        // Enabling Allow local Live voice while Voice stays on this PC is off tells the user how to activate it.
        let inactive_local_live = Settings {
            local_live_voice: true,
            ..Settings::default()
        };
        let mut saw_hint = false;
        let mut y = 0.0f32;
        let probe = layout(
            &inactive_local_live,
            &m,
            &facts(),
            &View {
                tab: 1,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        while y <= probe.content_height {
            let s = layout(
                &inactive_local_live,
                &m,
                &facts(),
                &View {
                    tab: 1,
                    scroll: y,
                    ..View::default()
                },
                &Palette::light(),
                &Estimate,
            );
            if s.texts().contains(
                &"Turn on Voice stays on this PC or click Use on a local model below to activate local Live voice.",
            ) {
                saw_hint = true;
                break;
            }
            y += HEIGHT * 0.5;
        }
        assert!(saw_hint);
    }

    #[test]
    fn smooth_pointer_and_interrupt_on_input_toggles_appear_in_general_and_safety() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let st = Settings::default();
        assert!(st.smooth_pointer);
        assert!(st.interrupt_on_input);

        let general = layout(
            &st,
            &m,
            &facts(),
            &View {
                tab: 0,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        assert!(
            general
                .hits
                .iter()
                .any(|(_, h)| *h == Hit::Toggle(Setting::SmoothPointer))
        );
        assert!(general.texts().contains(&"Smooth pointer movement"));

        let safety = layout(
            &st,
            &m,
            &facts(),
            &View {
                tab: 3,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        assert!(
            safety
                .hits
                .iter()
                .any(|(_, h)| *h == Hit::Toggle(Setting::InterruptOnInput))
        );
        assert!(safety.texts().contains(&"Let my input interrupt a running task"));
    }

    #[test]
    fn general_tab_exposes_three_theme_modes_and_adapts_text_colors() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let light_settings = Settings {
            theme: ThemeMode::Light,
            ..Settings::default()
        };
        let light_p = Palette::for_theme(light_settings.theme, super::super::theme::Appearance::Dark);
        let s_light = layout(&light_settings, &m, &facts(), &View::default(), &light_p, &Estimate);
        assert!(s_light.texts().contains(&"Theme mode"));
        for tm in ThemeMode::ALL {
            assert!(s_light.texts().contains(&tm.title()));
            assert!(s_light.hits.iter().any(|(_, h)| *h == Hit::ThemeMode(tm)));
        }
        let title_color = |sc: &Scene, needle: &str| {
            sc.ops.iter().find_map(|op| match op {
                Op::Text { text, color, .. } if text == needle => Some(*color),
                _ => None,
            })
        };
        assert_eq!(title_color(&s_light, "Theme mode"), Some(light_p.ink));
        assert_eq!(title_color(&s_light, "Light"), Some(light_p.ink));
        assert_eq!(title_color(&s_light, "Dark"), Some(light_p.ink2));

        let dark_settings = Settings {
            theme: ThemeMode::Dark,
            ..Settings::default()
        };
        let dark_p = Palette::for_theme(dark_settings.theme, super::super::theme::Appearance::Light);
        let s_dark = layout(&dark_settings, &m, &facts(), &View::default(), &dark_p, &Estimate);
        assert_eq!(title_color(&s_dark, "Theme mode"), Some(dark_p.ink));
        assert_eq!(title_color(&s_dark, "Dark"), Some(dark_p.ink));
        assert_eq!(title_color(&s_dark, "Light"), Some(dark_p.ink2));
        assert_ne!(light_p.ink, dark_p.ink);
        assert_ne!(light_p.surface, dark_p.surface);

        // All three theme buttons are visible without scrolling and non-overlapping.
        let mut rects = Vec::new();
        for tm in ThemeMode::ALL {
            let r = s_light
                .hits
                .iter()
                .find(|(_, h)| *h == Hit::ThemeMode(tm))
                .expect("theme mode hit visible")
                .0;
            assert!(r.y >= 44.0 && r.bottom() <= HEIGHT, "hit outside viewport: {r:?}");
            assert_eq!(s_light.hit(r.mid_x(), r.mid_y()), Some(Hit::ThemeMode(tm)));
            rects.push(r);
        }
        assert!(rects[0].right() <= rects[1].x && rects[1].right() <= rects[2].x);

        // Chinese localization covers the section, label, note, and all three options.
        use super::super::i18n::{Lang, translate};
        assert_eq!(translate(Lang::Zh, "Appearance"), "外观");
        assert_eq!(translate(Lang::Zh, "Theme mode"), "主题模式");
        assert_eq!(translate(Lang::Zh, "Light"), "纯白模式");
        assert_eq!(translate(Lang::Zh, "Dark"), "暗黑模式");
        assert_eq!(translate(Lang::Zh, "Follow system"), "跟随系统");
    }

    #[test]
    fn voice_tab_shows_resume_button_and_paused_percentage_for_partial_models() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let st = Settings::default();
        let mut speech = SpeechInstall::new();
        speech.feed_status("qwen3-asr:0.6b missing");
        speech.feed_status("partial qwen3-asr:0.6b 0.43");
        speech.feed_status("qwen-asr-runtime missing");
        let f = Facts {
            speech: &speech,
            ..facts()
        };
        let scene = layout(
            &st,
            &m,
            &f,
            &View {
                tab: 1,
                scroll: 400.0,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        let texts = scene.texts();
        assert!(texts.contains(&"Resume"), "missing Resume button: {texts:?}");
        assert!(
            texts.iter().any(|t| t.contains("Paused at 43% (resumable)")),
            "missing paused percentage note: {texts:?}"
        );

        // Even when the brain Python is unsupported for ONNX (e.g. 3.14 -> `unavailable`),
        // Auto setup for Qwen3-ASR stays clickable so users never have to install Python 3.13 manually.
        let mut speech_314 = SpeechInstall::new();
        speech_314.feed_status("unavailable");
        speech_314.feed_status("qwen3-asr:0.6b missing");
        speech_314.feed_status("qwen-asr-runtime missing");
        let f_314 = Facts {
            speech: &speech_314,
            ..facts()
        };
        let mut found_auto_setup = false;
        for scroll in [500.0_f32, 750.0, 1050.0, 1300.0, 1550.0] {
            let scene_314 = layout(
                &st,
                &m,
                &f_314,
                &View {
                    tab: 1,
                    scroll,
                    ..View::default()
                },
                &Palette::light(),
                &Estimate,
            );
            if scene_314.hits.iter().any(|(_, h)| *h == Hit::SetupQwenAsrRuntime)
                && scene_314.texts().contains(&"Auto setup")
            {
                found_auto_setup = true;
                break;
            }
        }
        assert!(
            found_auto_setup,
            "Auto setup hit missing under unavailable brain Python"
        );
    }

    #[test]
    fn general_voice_and_models_tabs_expose_new_tools_aec_mictest_vocab_and_reasoning() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let st = Settings::default();

        // Tab 0 (General): Local tools (File search tool + Screen text assist OCR).
        let mut found_file_search = false;
        let mut found_ocr = false;
        for scroll in [200.0_f32, 350.0, 500.0, 650.0, 800.0] {
            let s = layout(
                &st,
                &m,
                &facts(),
                &View {
                    tab: 0,
                    scroll,
                    ..View::default()
                },
                &Palette::light(),
                &Estimate,
            );
            found_file_search |= s.hits.iter().any(|(_, h)| *h == Hit::PickFileSearch);
            found_ocr |= s.hits.iter().any(|(_, h)| *h == Hit::Toggle(Setting::OcrAssist));
        }
        assert!(found_file_search, "missing File search tool popup in General tab");
        assert!(found_ocr, "missing OCR assist switch in General tab");

        // Tab 1 (Voice): AEC switch, Mic test + Use in vocab, and Custom vocabulary add/remove.
        let heard = MicTestState::Heard {
            text: "打开鹅捷浏览器".into(),
            ms: 128,
        };
        let entries = vec![("鹅捷浏览器".to_string(), "Edge浏览器".to_string())];
        let mut f = facts();
        f.mic_test = &heard;
        f.vocab_entries = &entries;

        let sv_top = layout(
            &st,
            &m,
            &f,
            &View {
                tab: 1,
                scroll: 0.0,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        assert!(sv_top.hits.iter().any(|(_, h)| *h == Hit::Toggle(Setting::EchoCancel)));
        assert!(sv_top.hits.iter().any(|(_, h)| *h == Hit::MicTestToggle));
        assert!(sv_top.hits.iter().any(|(_, h)| *h == Hit::MicTestUseVocab));
        assert!(sv_top.texts().iter().any(|t| t.contains("128 ms")));

        let sv_bot = layout(
            &st,
            &m,
            &f,
            &View {
                tab: 1,
                scroll: (sv_top.content_height - HEIGHT).max(0.0),
                vocab_spoken: "比利比利".into(),
                vocab_target: "bilibili".into(),
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        assert!(sv_bot.texts().contains(&"Custom vocabulary"));
        assert!(sv_bot.hits.iter().any(|(_, h)| *h == Hit::AddVocab));
        assert!(sv_bot.hits.iter().any(|(_, h)| *h == Hit::RemoveVocab(0)));

        // Tab 2 (Models): Reasoning effort popup + Adaptive reasoning switch + optional visual grounding models.
        let sm_top = layout(
            &st,
            &m,
            &facts(),
            &View {
                tab: 2,
                scroll: 0.0,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        let mut models_hits = Vec::new();
        let mut my = 0.0_f32;
        while my <= sm_top.content_height {
            let s = layout(
                &st,
                &m,
                &facts(),
                &View {
                    tab: 2,
                    scroll: my,
                    ..View::default()
                },
                &Palette::light(),
                &Estimate,
            );
            models_hits.extend(s.hits.into_iter().map(|(_, h)| h));
            my += HEIGHT * 0.5;
        }
        assert!(models_hits.contains(&Hit::PickReasoningEffort));
        assert!(models_hits.contains(&Hit::Toggle(Setting::AdaptiveReasoning)));
        assert!(models_hits.contains(&Hit::Toggle(Setting::GroundingRefine)));

        // Tab 1 (Voice -> On-device speech models): Allow local Live voice switch (default off).
        let mut found_local_live = false;
        let mut y = 0.0f32;
        while y <= sv_top.content_height {
            let s = layout(
                &st,
                &m,
                &f,
                &View {
                    tab: 1,
                    scroll: y,
                    ..View::default()
                },
                &Palette::light(),
                &Estimate,
            );
            if s.hits.iter().any(|(_, h)| *h == Hit::Toggle(Setting::LocalLiveVoice))
                && s.texts().contains(&"Allow local Live voice")
            {
                found_local_live = true;
                break;
            }
            y += HEIGHT * 0.5;
        }
        assert!(found_local_live, "expected Allow local Live voice toggle in Voice tab");
    }

    #[test]
    fn custom_live_realtime_fields_appear_only_when_selected() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let f = facts();

        // Default Gemini Live hides Custom Live inputs.
        let def = Settings::default();
        let s_def = layout(
            &def,
            &m,
            &f,
            &View {
                tab: 1,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        assert!(s_def.inputs.iter().all(|i| i.id != FieldId::LiveUrl));
        assert!(s_def.inputs.iter().all(|i| i.id != FieldId::LiveModel));
        assert!(s_def.inputs.iter().all(|i| i.id != FieldId::LiveKey));

        // Selecting Custom (OpenAI Realtime) reveals LiveUrl, LiveAllowHttp, LiveModel, LiveKey, and ResetLiveCustom.
        let custom = Settings {
            live_provider: brain::CUSTOM_LIVE_SENTINEL.into(),
            live_url: "ws://127.0.0.1:8091/v1/realtime?duplex=1".into(),
            live_model: "openbmb/MiniCPM-o-4_5".into(),
            ..Settings::default()
        };
        let s_custom = layout(
            &custom,
            &m,
            &f,
            &View {
                tab: 1,
                live_url_error: Some(brain::LIVE_URL_TLS_RULE.into()),
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        assert!(s_custom.hits.iter().any(|(_, h)| *h == Hit::ResetLiveCustom));
        assert!(
            s_custom
                .hits
                .iter()
                .any(|(_, h)| *h == Hit::Toggle(Setting::LiveAllowHttp))
        );
        assert!(s_custom.inputs.iter().any(|i| i.id == FieldId::LiveUrl));
        assert!(s_custom.texts().contains(&brain::LIVE_URL_TLS_RULE));

        let s_custom_low = layout(
            &custom,
            &m,
            &f,
            &View {
                tab: 1,
                scroll: 220.0,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        assert!(s_custom_low.inputs.iter().any(|i| i.id == FieldId::LiveModel));
        assert!(s_custom_low.inputs.iter().any(|i| i.id == FieldId::LiveKey && i.secret));

        // Saved Live API key collapses input to Replace / Remove buttons.
        let f_saved = Facts {
            key_saved: &|acc| acc == brain::LIVE_API_KEY_ACCOUNT,
            ..f
        };
        let s_saved = layout(
            &custom,
            &m,
            &f_saved,
            &View {
                tab: 1,
                scroll: 220.0,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        assert!(s_saved.hits.iter().any(|(_, h)| *h == Hit::ReplaceLiveKey));
        assert!(s_saved.hits.iter().any(|(_, h)| *h == Hit::RemoveLiveKey));
        assert!(s_saved.inputs.iter().all(|i| i.id != FieldId::LiveKey));
    }

    #[test]
    fn tier1_and_tier2_settings_controls_render_and_hit_test() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let st = Settings::default();
        let f = facts();

        // Tab 0 (General): ActionFeedback, PickCaptureDisplay, AddStarterActions, OpenLocalActions, AutoReconnectBrain.
        let mut general_hits = Vec::new();
        for scroll in [0.0_f32, 300.0, 600.0, 900.0, 1200.0] {
            let s = layout(
                &st,
                &m,
                &f,
                &View {
                    tab: 0,
                    scroll,
                    ..View::default()
                },
                &Palette::light(),
                &Estimate,
            );
            general_hits.extend(s.hits.into_iter().map(|(_, h)| h));
        }
        assert!(general_hits.contains(&Hit::Toggle(Setting::TopBar)));
        assert!(general_hits.contains(&Hit::Toggle(Setting::ActionFeedback)));
        assert!(general_hits.contains(&Hit::PickCaptureDisplay));
        assert!(general_hits.contains(&Hit::AddStarterActions));
        assert!(general_hits.contains(&Hit::OpenLocalActions));
        assert!(general_hits.contains(&Hit::Toggle(Setting::AutoReconnectBrain)));

        // Tab 1 (Voice): ShareSystemAudio, WakeWordEnabled.
        let mut voice_hits = Vec::new();
        for scroll in [0.0_f32, 300.0, 600.0, 900.0] {
            let s = layout(
                &st,
                &m,
                &f,
                &View {
                    tab: 1,
                    scroll,
                    ..View::default()
                },
                &Palette::light(),
                &Estimate,
            );
            voice_hits.extend(s.hits.into_iter().map(|(_, h)| h));
        }
        assert!(voice_hits.contains(&Hit::Toggle(Setting::ShareSystemAudio)));
        assert!(voice_hits.contains(&Hit::Toggle(Setting::WakeWordEnabled)));

        // Tab 6 (About): RunDoctor, ExportDiagnostics.
        let s_about = layout(
            &st,
            &m,
            &f,
            &View {
                tab: 6,
                scroll: 0.0,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        assert!(s_about.hits.iter().any(|(_, h)| *h == Hit::RunDoctor));
        assert!(s_about.hits.iter().any(|(_, h)| *h == Hit::ExportDiagnostics));
    }

    #[test]
    fn models_tab_exposes_optional_visual_grounding_models_and_controls() {
        let m = Model::new("Ctrl+Space", true, Vec::new());
        let mut g = GroundingInstall::new();
        g.feed_status("holo3.1:4b ready");
        g.feed_status("ui-tars:1.5-7b missing");
        g.feed_status("partial ui-tars:1.5-7b 0.42");
        g.feed_status("openskydive:9b missing");
        g.feed_status("llama-runtime missing");
        g.finish_refresh(true);
        let f = Facts {
            grounding: &g,
            ..facts()
        };

        // Default: grounding_model is empty ("Off (planner only)"), no Turn off button.
        let def = Settings::default();
        assert!(def.grounding_model.is_empty());
        assert!(!def.grounding_refine);
        let probe = layout(
            &def,
            &m,
            &f,
            &View {
                tab: 2,
                ..View::default()
            },
            &Palette::light(),
            &Estimate,
        );
        let mut all_hits = Vec::new();
        let mut all_texts = Vec::new();
        let mut y = 0.0_f32;
        while y <= probe.content_height {
            let s = layout(
                &def,
                &m,
                &f,
                &View {
                    tab: 2,
                    scroll: y,
                    ..View::default()
                },
                &Palette::light(),
                &Estimate,
            );
            all_hits.extend(s.hits.iter().map(|(_, h)| *h));
            all_texts.extend(s.texts().into_iter().map(str::to_string));
            y += HEIGHT * 0.5;
        }
        assert!(all_texts.iter().any(|t| t == "Visual grounding model (optional)"));
        assert!(all_texts.iter().any(|t| t == "Off (planner only)"));
        assert!(all_hits.contains(&Hit::SetupLlamaRuntime));
        assert!(all_hits.contains(&Hit::UseGroundingModel(0)));
        assert!(all_hits.contains(&Hit::RemoveGroundingModel(0)));
        assert!(all_hits.contains(&Hit::DownloadGroundingModel(1)));
        assert!(all_hits.contains(&Hit::ImportGroundingModel(1)));
        assert!(all_hits.contains(&Hit::DownloadGroundingModel(2)));
        assert!(!all_hits.contains(&Hit::DisableGroundingModel));
        assert!(all_texts.iter().any(|t| t.contains("Paused at 42% (resumable)")));

        // When enabled while llama-server runtime is missing, shows Turn off button AND honest amber note.
        let active = Settings {
            grounding_model: "holo3.1:4b".into(),
            ..def
        };
        let mut active_hits = Vec::new();
        let mut active_texts = Vec::new();
        let mut y2 = 0.0_f32;
        while y2 <= probe.content_height {
            let s = layout(
                &active,
                &m,
                &f,
                &View {
                    tab: 2,
                    scroll: y2,
                    ..View::default()
                },
                &Palette::light(),
                &Estimate,
            );
            active_hits.extend(s.hits.iter().map(|(_, h)| *h));
            active_texts.extend(s.texts().into_iter().map(str::to_string));
            y2 += HEIGHT * 0.5;
        }
        assert!(active_hits.contains(&Hit::DisableGroundingModel));
        assert!(!active_hits.contains(&Hit::UseGroundingModel(0)));
        assert!(
            active_texts
                .iter()
                .any(|t| t.contains("llama.cpp runtime is not installed yet"))
        );
    }
}
