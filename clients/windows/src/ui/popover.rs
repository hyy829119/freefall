//! The command popover above the tray icon: the same sections, sizes and
//! spacing as the macOS menu-bar popover (`PopoverView.swift`), 360 wide.

use freefall_client_core::protocol::Mode;

use super::draw::{Align, Glyph, Hit, Measure, Op, Paint, Rect, Scene};
use super::model::{self, Model, Status, StatusDot, StepStatus};
use super::theme::{BuddyState, Font, Palette, Rgba, radius};

pub const WIDTH: f32 = 360.0;
const PAD: f32 = 14.0;
const INNER: f32 = WIDTH - 2.0 * PAD;

/// Lay out the popover. `now` is the app clock (for the elapsed time and
/// the pulsing step), `unix` the wall clock (for "5 m" ago).
pub fn layout(m: &Model, p: &Palette, ms: &dyn Measure, now: f64, unix: i64) -> Scene {
    let mut s = Scene {
        width: WIDTH,
        ..Scene::default()
    };
    // The surface itself; the window's corners are rounded by Windows.
    let mut y = 12.0;
    y = header(&mut s, m, p, ms, y) + 10.0;
    if let Some(note) = m.brain_note.as_deref().filter(|_| m.status != Status::Connected) {
        y = brain_problem(&mut s, m, p, ms, note, y) + 10.0;
    }
    if m.status == Status::Connected {
        y = sending(&mut s, m, p, ms, y) + 10.0;
    }
    if !m.consent {
        y = consent(&mut s, m, p, ms, y) + 10.0;
    } else if let Some(offer) = &m.offer {
        y = model_offer(&mut s, m, p, ms, offer, y) + 10.0;
    }
    y = ask_field(&mut s, m, p, y);
    y = talk_hint(&mut s, m, p, ms, y + 6.0);
    if let Some(note) = m.notice.as_deref() {
        y = notice(&mut s, p, ms, note, y + 6.0);
    }
    if let Some(note) = m.update_note.as_deref() {
        y = update_notice(&mut s, m, p, ms, note, y + 6.0);
    }
    if let Some(note) = m.uipi_note.as_deref().filter(|_| !m.running_as_admin) {
        y = uipi_notice(&mut s, m, p, ms, note, y + 6.0);
    }
    y = mode(&mut s, m, p, ms, y + 10.0) + 12.0;
    if let Some(a) = m.answer.as_deref() {
        s.hline(y, 0.0, WIDTH, p.hairline);
        y = answer_card(&mut s, m, p, ms, a, y + PAD) + PAD;
    }
    if m.current.is_some() {
        s.hline(y, 0.0, WIDTH, p.hairline);
        y = now_card(&mut s, m, p, ms, now, y + PAD) + PAD;
    }
    s.hline(y, 0.0, WIDTH, p.hairline);
    y = recent(&mut s, m, p, ms, unix, y + PAD) + PAD;
    s.hline(y, 0.0, WIDTH, p.hairline);
    y = footer(&mut s, m, p, ms, y + 9.0) + 9.0;
    s.height = y.ceil();
    // Background first, under everything drawn so far.
    s.ops.insert(
        0,
        Op::RoundRect {
            rect: Rect::new(0.0, 0.0, WIDTH, s.height),
            radius: 0.0,
            fill: Some(Paint::Solid(p.surface)),
            stroke: None,
        },
    );
    s
}

fn dot_color(p: &Palette, d: StatusDot) -> Rgba {
    match d {
        StatusDot::Ink3 => p.ink3,
        StatusDot::Hold => p.hold,
        StatusDot::Cutaway => p.cutaway,
        StatusDot::Landed => p.landed,
        StatusDot::State(s) => p.dot(s),
    }
}

fn header(s: &mut Scene, m: &Model, p: &Palette, ms: &dyn Measure, y: f32) -> f32 {
    let h = 24.0;
    let mid = y + h / 2.0;
    s.push(Op::Drop {
        x: PAD,
        y: mid - 8.0,
        size: 16.0,
        state: BuddyState::Idle,
        shimmer: None,
    });
    s.text(
        Rect::new(PAD + 24.0, y, 120.0, h),
        "Freefall",
        Font::HEADLINE,
        p.ink,
        Align::Leading,
    );
    // Gear at the right edge, status to its left.
    let gear = Rect::new(WIDTH - PAD - 24.0, y, 24.0, 24.0);
    let gear_color = if m.hover == Some(Hit::Settings) { p.ink } else { p.ink2 };
    s.glyph(Glyph::Gear, gear.mid_x(), gear.mid_y(), 15.0, gear_color);
    s.hit_area(gear, Hit::Settings);
    let (word, dot) = m.status_word();
    let w = ms.width(&word, Font::CAPTION).ceil();
    let tx = gear.x - 8.0 - w;
    s.text(
        Rect::new(tx, y, w + 2.0, h),
        word,
        Font::CAPTION,
        p.ink2,
        Align::Leading,
    );
    s.circle(tx - 5.0 - 3.0, mid, 3.0, Some(dot_color(p, dot)), None);
    y + h
}

fn brain_problem(s: &mut Scene, m: &Model, p: &Palette, ms: &dyn Measure, note: &str, y: f32) -> f32 {
    let failed = m.status == Status::Unreachable;
    let retry_w = if failed {
        ms.width("Retry", Font::CALLOUT).ceil() + 2.0
    } else {
        0.0
    };
    let tx = PAD + 19.0;
    let tw = INNER - 19.0 - if failed { retry_w + 8.0 } else { 0.0 };
    let th = ms.height(note, Font::CALLOUT, tw).ceil().max(16.0);
    if failed {
        s.glyph(Glyph::Warning, PAD + 6.0, y + 8.0, 11.0, p.cutaway);
        let r = Rect::new(WIDTH - PAD - retry_w, y, retry_w, 16.0);
        s.text(r, "Retry", Font::CALLOUT, link_color(m, p, Hit::Retry), Align::Trailing);
        s.hit_area(r.inset(-4.0, -4.0), Hit::Retry);
    } else {
        // A small ring stands in for the spinner.
        s.circle(PAD + 6.0, y + 8.0, 5.0, None, Some((p.hold, 1.5)));
    }
    s.wrapped(Rect::new(tx, y, tw, th), note, Font::CALLOUT, p.ink2);
    y + th
}

fn sending(s: &mut Scene, m: &Model, p: &Palette, ms: &dyn Measure, y: f32) -> f32 {
    let text = m.sending_text();
    let tw = INNER - 12.0;
    let th = ms.height(&text, Font::CALLOUT, tw).ceil().clamp(16.0, 32.0);
    s.circle(PAD + 3.0, y + 8.0, 3.0, Some(p.canopy), None);
    s.wrapped(Rect::new(PAD + 12.0, y, tw, th), text, Font::CALLOUT, p.ink2);
    y + th
}

/// What is sent and to whom, before anything is: the disclosure the
/// first-run window shows, again here when the model changed to a company
/// not agreed to yet.
fn consent(s: &mut Scene, _m: &Model, p: &Palette, ms: &dyn Measure, y: f32) -> f32 {
    let mut text = _m.disclosure.clone();
    if let Some(new) = &_m.disclosure_new {
        text = format!("{new} {text}");
    }
    text += " Press Esc twice to stop at any time.";
    let tw = INNER - 20.0 - 19.0;
    let th = ms.height(&text, Font::CALLOUT, tw).ceil();
    let card = Rect::new(PAD, y, INNER, 10.0 + th + 8.0 + 28.0 + 10.0);
    s.fill(card, radius::CARD, p.surface_sunken);
    s.stroke(card, radius::CARD, p.hold.opacity(0.6), 1.0);
    s.glyph(Glyph::Warning, PAD + 16.0, y + 18.0, 11.0, p.hold);
    s.wrapped(Rect::new(PAD + 29.0, y + 10.0, tw, th), text, Font::CALLOUT, p.ink);
    let bw = ms.width("I understand", Font::ui(12.5, 600)).ceil() + 24.0;
    let b = Rect::new(PAD + 29.0, y + 10.0 + th + 8.0, bw, 28.0);
    primary_button(s, p, b, "I understand");
    s.hit_area(b, Hit::Allow);
    card.bottom()
}

/// The selected model cannot do real work (the Demo model, or no key):
/// say so plainly and offer one click to a model that can.
fn model_offer(s: &mut Scene, m: &Model, p: &Palette, ms: &dyn Measure, offer: &super::choice::Offer, y: f32) -> f32 {
    let tw = INNER - 20.0 - 19.0;
    let th = ms.height(&offer.note, Font::CALLOUT, tw).ceil();
    let card = Rect::new(PAD, y, INNER, 10.0 + th + 8.0 + 28.0 + 10.0);
    s.fill(card, radius::CARD, p.surface_sunken);
    s.stroke(card, radius::CARD, p.hold.opacity(0.6), 1.0);
    s.glyph(Glyph::Warning, PAD + 16.0, y + 18.0, 11.0, p.hold);
    s.wrapped(
        Rect::new(PAD + 29.0, y + 10.0, tw, th),
        offer.note.clone(),
        Font::CALLOUT,
        p.ink,
    );
    let bw = ms.width(&offer.title, Font::ui(12.5, 600)).ceil() + 24.0;
    let b = Rect::new(PAD + 29.0, y + 10.0 + th + 8.0, bw, 28.0);
    primary_button(s, p, b, &offer.title);
    s.hit_area(b, Hit::UseOffer);
    if offer.provider.is_some() {
        let w = ms.width("Other models", Font::CALLOUT).ceil() + 2.0;
        let r = Rect::new(b.right() + 12.0, b.y, w, b.h);
        s.text(
            r,
            "Other models",
            Font::CALLOUT,
            link_color(m, p, Hit::OtherModels),
            Align::Leading,
        );
        s.hit_area(r.inset(-4.0, 0.0), Hit::OtherModels);
    }
    card.bottom()
}

fn ask_field(s: &mut Scene, m: &Model, p: &Palette, y: f32) -> f32 {
    let r = Rect::new(PAD, y, INNER, 40.0);
    s.fill(r, radius::FIELD, p.surface_sunken);
    if m.field_focused {
        s.stroke(r.inset(0.75, 0.75), radius::FIELD, p.canopy.opacity(0.6), 1.5);
    } else {
        s.stroke(r.inset(0.25, 0.25), radius::FIELD, p.hairline, 0.5);
    }
    // The mic: an outlined canopy circle (filled only while the mic is genuinely open).
    let (cx, cy) = (PAD + 6.0 + 14.0, r.mid_y());
    let listening = m.listening;
    if listening {
        s.circle(cx, cy, 14.0, Some(p.canopy), None);
    } else {
        s.circle(cx, cy, 13.4, None, Some((p.canopy, 1.2)));
    }
    s.glyph(Glyph::Mic, cx, cy, 11.0, if listening { Rgba::WHITE } else { p.canopy });
    s.hit_area(Rect::new(cx - 14.0, cy - 14.0, 28.0, 28.0), Hit::Mic);
    let field = Rect::new(PAD + 6.0 + 28.0 + 8.0, y, INNER - 6.0 - 28.0 - 8.0 - 8.0, 40.0);
    s.field = Some(field);
    s.hit_area(field, Hit::Field);
    r.bottom()
}

fn keycap(s: &mut Scene, p: &Palette, ms: &dyn Measure, x: f32, cy: f32, text: &str) -> f32 {
    let w = ms.width(text, Font::MONO).ceil() + 12.0;
    let r = Rect::new(x, cy - 10.0, w, 20.0);
    s.fill(r, radius::KEYCAP, p.surface);
    s.stroke(r.inset(0.25, 0.25), radius::KEYCAP, p.hairline_strong, 0.5);
    s.text(r, text, Font::MONO, p.ink2, Align::Center);
    w
}

/// The talk shortcut in words, right under the field, plus the instant hint.
fn talk_hint(s: &mut Scene, m: &Model, p: &Palette, ms: &dyn Measure, y: f32) -> f32 {
    let h = 20.0;
    let cy = y + h / 2.0;
    let mut x = PAD;
    let w = ms.width("Hold", Font::CAPTION).ceil();
    s.text(
        Rect::new(x, y, w + 2.0, h),
        "Hold",
        Font::CAPTION,
        p.ink2,
        Align::Leading,
    );
    x += w + 5.0;
    let key = if m.talk_hotkey.is_empty() {
        &m.hotkey
    } else {
        &m.talk_hotkey
    };
    x += keycap(s, p, ms, x, cy, key) + 5.0;
    let rest = "to talk from any app";
    let avail = (WIDTH - PAD - x).max(0.0);
    let w = ms.width(rest, Font::CAPTION).ceil().min(avail);
    s.text(Rect::new(x, y, w + 2.0, h), rest, Font::CAPTION, p.ink2, Align::Leading);
    let right = "Instant: \u{201C}scroll down\u{201D}";
    let rw = ms.width(right, Font::CAPTION).ceil() + 2.0;
    if x + w + 6.0 + rw <= WIDTH - PAD {
        s.text(
            Rect::new(WIDTH - PAD - rw, y, rw, h),
            right,
            Font::CAPTION,
            p.ink3,
            Align::Trailing,
        );
    }
    y + h
}

fn notice(s: &mut Scene, p: &Palette, ms: &dyn Measure, note: &str, y: f32) -> f32 {
    let ok_w = ms.width("OK", Font::CALLOUT).ceil() + 2.0;
    let tw = INNER - 16.0 - ok_w - 8.0;
    let th = ms.height(note, Font::CAPTION, tw).ceil().max(15.0);
    s.glyph(Glyph::Keyboard, PAD + 5.0, y + 7.5, 10.0, p.hold);
    s.wrapped(Rect::new(PAD + 16.0, y, tw, th), note, Font::CAPTION, p.ink2);
    let r = Rect::new(WIDTH - PAD - ok_w, y, ok_w, 16.0);
    s.text(r, "OK", Font::CALLOUT, p.ink2, Align::Trailing);
    s.hit_area(r.inset(-4.0, -4.0), Hit::DismissNotice);
    y + th
}

fn update_notice(s: &mut Scene, m: &Model, p: &Palette, ms: &dyn Measure, note: &str, y: f32) -> f32 {
    let later_w = ms.width("Later", Font::CALLOUT).ceil() + 2.0;
    let dl_w = ms.width("Download\u{2026}", Font::CALLOUT).ceil() + 2.0;
    let right_total = later_w + 8.0 + dl_w + 8.0;
    let tw = (INNER - 16.0 - right_total).max(80.0);
    let th = ms.height(note, Font::CAPTION, tw).ceil().max(15.0);
    s.glyph(Glyph::ArrowDown, PAD + 5.0, y + 7.5, 10.0, p.sky);
    s.wrapped(Rect::new(PAD + 16.0, y, tw, th), note, Font::CAPTION, p.ink2);
    let lr = Rect::new(WIDTH - PAD - later_w, y, later_w, 16.0);
    s.text(
        lr,
        "Later",
        Font::CALLOUT,
        link_color(m, p, Hit::DismissUpdate),
        Align::Trailing,
    );
    s.hit_area(lr.inset(-4.0, -4.0), Hit::DismissUpdate);
    let dr = Rect::new(lr.x - 8.0 - dl_w, y, dl_w, 16.0);
    s.text(
        dr,
        "Download\u{2026}",
        Font::CALLOUT,
        if m.hover == Some(Hit::DownloadUpdate) {
            p.canopy
        } else {
            p.sky
        },
        Align::Trailing,
    );
    s.hit_area(dr.inset(-4.0, -4.0), Hit::DownloadUpdate);
    y + th
}

fn uipi_notice(s: &mut Scene, m: &Model, p: &Palette, ms: &dyn Measure, note: &str, y: f32) -> f32 {
    let tw = INNER - 16.0;
    let th = ms.height(note, Font::CAPTION, tw).ceil().max(15.0);
    s.glyph(Glyph::Warning, PAD + 5.0, y + 7.5, 10.0, p.hold);
    s.wrapped(Rect::new(PAD + 16.0, y, tw, th), note, Font::CAPTION, p.ink2);
    let btn_y = y + th + 4.0;
    let restart_w = ms.width("Restart as administrator", Font::CALLOUT).ceil() + 2.0;
    let rr = Rect::new(PAD + 16.0, btn_y, restart_w, 16.0);
    s.text(
        rr,
        "Restart as administrator",
        Font::CALLOUT,
        if m.hover == Some(Hit::RestartAsAdmin) {
            p.canopy
        } else {
            p.sky
        },
        Align::Leading,
    );
    s.hit_area(rr.inset(-4.0, -4.0), Hit::RestartAsAdmin);
    let later_w = ms.width("Later", Font::CALLOUT).ceil() + 2.0;
    let lr = Rect::new(WIDTH - PAD - later_w, btn_y, later_w, 16.0);
    s.text(
        lr,
        "Later",
        Font::CALLOUT,
        link_color(m, p, Hit::DismissUipiNotice),
        Align::Trailing,
    );
    s.hit_area(lr.inset(-4.0, -4.0), Hit::DismissUipiNotice);
    btn_y + 18.0
}

fn switch(s: &mut Scene, p: &Palette, x: f32, cy: f32, on: bool, h: Hit) {
    let r = Rect::new(x, cy - 10.0, 34.0, 20.0);
    s.fill(r, 10.0, if on { p.canopy } else { p.hairline_strong });
    let kx = if on { r.right() - 10.0 } else { r.x + 10.0 };
    s.circle(kx, cy, 7.5, Some(Rgba::WHITE), None);
    s.hit_area(r.inset(-4.0, -4.0), h);
}

fn live_toggle(s: &mut Scene, m: &Model, p: &Palette, y: f32) -> f32 {
    let h = 30.0;
    let cy = y + h / 2.0;
    s.circle(PAD + 3.0, cy, 3.0, Some(if m.live { p.canopy } else { p.ink3 }), None);
    let tx = PAD + 14.0;
    let tw = INNER - 14.0 - 44.0;
    s.text(Rect::new(tx, y, tw, 15.0), "Live", Font::LABEL, p.ink, Align::Leading);
    let sub = if m.live {
        m.live_detail.as_deref().unwrap_or("Listening and watching")
    } else {
        "Talk while it watches and acts"
    };
    s.text(
        Rect::new(tx, y + 15.0, tw, 15.0),
        sub,
        Font::CAPTION,
        p.ink2,
        Align::Leading,
    );
    switch(s, p, WIDTH - PAD - 34.0, cy, m.live, Hit::LiveToggle);
    y + h
}

fn mode(s: &mut Scene, m: &Model, p: &Palette, ms: &dyn Measure, y: f32) -> f32 {
    let y = live_toggle(s, m, p, y) + 7.0;
    // Segments: a sunken track, the chosen one white and raised.
    let track = Rect::new(PAD, y, INNER, 28.0);
    s.fill(track, 9.0, p.surface_sunken);
    let n = model::MODES.len() as f32;
    let sw = (INNER - 4.0 - 2.0 * (n - 1.0)) / n;
    for (i, md) in model::MODES.iter().enumerate() {
        let r = Rect::new(PAD + 2.0 + i as f32 * (sw + 2.0), y + 2.0, sw, 24.0);
        let selected = m.mode == *md;
        let disabled = *md == Mode::Drive && !m.drive_consent;
        if selected {
            s.push(Op::Shadow {
                rect: r,
                radius: radius::SEGMENT,
                color: Rgba::BLACK.opacity(0.08),
                blur: 1.5,
                dy: 1.0,
            });
            s.fill(r, radius::SEGMENT, p.surface);
            s.stroke(r.inset(0.25, 0.25), radius::SEGMENT, p.hairline_strong, 0.5);
        } else if m.hover == Some(Hit::Mode(*md)) && !disabled {
            s.fill(r, radius::SEGMENT, p.ink.opacity(0.04));
        }
        let font = Font::ui(12.0, if selected { 600 } else { 400 });
        s.text(
            r,
            model::mode_title(*md),
            font,
            if disabled {
                p.ink3
            } else if selected {
                p.ink
            } else {
                p.ink2
            },
            Align::Center,
        );
        s.hit_area(r, Hit::Mode(*md));
    }
    let note = if m.hover == Some(Hit::Mode(Mode::Drive)) && !m.drive_consent {
        "Turn on Drive mode in Settings > Safety first."
    } else if m.provider_scripted && m.mode != Mode::Guide {
        "The Demo model always runs as a dry run (or Guide): it plans and clicks nothing."
    } else {
        model::mode_note(m.mode)
    };
    let th = ms.height(note, Font::CALLOUT, INNER).ceil().max(16.0);
    s.wrapped(Rect::new(PAD, y + 28.0 + 7.0, INNER, th), note, Font::CALLOUT, p.ink2);
    y + 28.0 + 7.0 + th
}

fn section_header(s: &mut Scene, p: &Palette, text: &str, y: f32) {
    s.text(
        Rect::new(PAD, y, 200.0, 15.0),
        text,
        Font::CAPTION,
        p.ink3,
        Align::Leading,
    );
}

fn link_color(m: &Model, p: &Palette, h: Hit) -> Rgba {
    if m.hover == Some(h) { p.ink } else { p.ink2 }
}

/// A text button aligned to `right`; returns its left edge.
#[allow(clippy::too_many_arguments)]
fn link(s: &mut Scene, m: &Model, p: &Palette, ms: &dyn Measure, right: f32, y: f32, text: &str, h: Hit) -> f32 {
    let w = ms.width(text, Font::CALLOUT).ceil() + 2.0;
    let r = Rect::new(right - w, y, w, 15.0);
    s.text(r, text, Font::CALLOUT, link_color(m, p, h), Align::Trailing);
    s.hit_area(r.inset(-4.0, -4.0), h);
    r.x
}

fn primary_button(s: &mut Scene, p: &Palette, r: Rect, text: &str) {
    s.push(Op::Shadow {
        rect: r,
        radius: radius::BUTTON,
        color: p.canopy.opacity(0.35),
        blur: 4.0,
        dy: 2.0,
    });
    s.push(Op::RoundRect {
        rect: r,
        radius: radius::BUTTON,
        fill: Some(Paint::Vertical(p.canopy_hi, p.canopy)),
        stroke: None,
    });
    s.text(r, text, Font::ui(12.5, 600), Rgba::WHITE, Align::Center);
}

#[allow(clippy::too_many_arguments)]
fn secondary_button(
    s: &mut Scene,
    m: &Model,
    p: &Palette,
    ms: &dyn Measure,
    x: f32,
    y: f32,
    text: &str,
    h: Hit,
) -> f32 {
    let w = ms.width(text, Font::ui(12.5, 500)).ceil() + 24.0;
    let r = Rect::new(x, y, w, 28.0);
    s.fill(
        r,
        radius::BUTTON,
        if m.hover == Some(h) {
            p.surface.over(p.surface_sunken)
        } else {
            p.surface
        },
    );
    s.stroke(r.inset(0.25, 0.25), radius::BUTTON, p.hairline_strong, 0.5);
    s.text(r, text, Font::ui(12.5, 500), p.ink, Align::Center);
    s.hit_area(r, h);
    w
}

fn answer_card(s: &mut Scene, m: &Model, p: &Palette, ms: &dyn Measure, a: &str, y: f32) -> f32 {
    let title = if m.answer_is_problem { "What happened" } else { "Answer" };
    section_header(s, p, title, y);
    link(s, m, p, ms, WIDTH - PAD, y, "Dismiss", Hit::DismissAnswer);
    let top = y + 15.0 + 8.0;
    let tw = INNER - 20.0;
    let th = ms.height(a, Font::BODY, tw).ceil().min(6.0 * 13.0 * 1.3);
    let card = Rect::new(PAD, top, INNER, 10.0 + th + 8.0 + 28.0 + 10.0);
    s.fill(card, radius::CARD, p.surface_sunken);
    s.wrapped(Rect::new(PAD + 10.0, top + 10.0, tw, th), a, Font::BODY, p.ink);
    let by = top + 10.0 + th + 8.0;
    let mut bx = PAD + 10.0;
    bx += secondary_button(s, m, p, ms, bx, by, "Copy", Hit::CopyAnswer) + 8.0;
    if !m.answer_is_problem {
        bx += secondary_button(s, m, p, ms, bx, by, "Insert", Hit::InsertAnswer) + 8.0;
    }
    if let Some(note) = m.answer_note.as_deref() {
        let max_w = (card.right() - 10.0 - bx).max(40.0);
        let w = ms.width(note, Font::CAPTION).ceil().min(max_w) + 2.0;
        s.text(
            Rect::new(card.right() - 10.0 - w, by, w, 28.0),
            note,
            Font::CAPTION,
            p.ink2,
            Align::Trailing,
        );
    }
    card.bottom()
}

/// 16-DIP status glyph for a step or a task, as the Mac's `StepGlyph`.
fn step_glyph(s: &mut Scene, p: &Palette, status: StepStatus, cx: f32, cy: f32, now: f64) {
    match status {
        StepStatus::Done => {
            s.circle(cx, cy, 8.0, Some(p.canopy_soft), None);
            s.glyph(Glyph::Check, cx, cy, 7.5, p.canopy);
        }
        StepStatus::Active => {
            s.circle(cx, cy, 8.0, Some(p.canopy_soft), None);
            let a = 0.5 + 0.5 * (now * 4.0).cos() as f32;
            s.circle(cx, cy, 3.0, Some(p.canopy.opacity(a)), None);
        }
        StepStatus::Waiting => s.circle(cx, cy, 5.0, None, Some((p.hold, 2.0))),
        StepStatus::Todo => s.circle(cx, cy, 6.0, None, Some((p.ink3, 1.0))),
        StepStatus::Failed => {
            s.circle(cx, cy, 8.0, Some(p.cutaway.opacity(0.14)), None);
            s.glyph(Glyph::Cross, cx, cy, 7.0, p.cutaway);
        }
    }
}

fn now_card(s: &mut Scene, m: &Model, p: &Palette, ms: &dyn Measure, now: f64, y: f32) -> f32 {
    let Some(t) = m.current.as_ref() else { return y };
    section_header(s, p, "Now", y);
    let top = y + 15.0 + 8.0;
    let rows = t.steps.len() as f32;
    let card = Rect::new(PAD, top, INNER, 10.0 + 22.0 + 8.0 + rows * 24.0 + 10.0);
    s.fill(card, radius::CARD, p.surface_sunken);
    let x0 = PAD + 10.0;
    let x1 = card.right() - 10.0;
    // Title row: title, elapsed, Stop.
    let row = Rect::new(x0, top + 10.0, x1 - x0, 22.0);
    let stop_w = 7.0 + 4.0 + ms.width("Stop", Font::LABEL).ceil() + 14.0;
    let stop = Rect::new(x1 - stop_w, row.y, stop_w, 22.0);
    s.fill(stop, 11.0, p.surface);
    s.stroke(
        stop.inset(0.25, 0.25),
        11.0,
        if m.hover == Some(Hit::Stop) {
            p.cutaway
        } else {
            p.hairline_strong
        },
        0.5,
    );
    s.push(Op::RoundRect {
        rect: Rect::new(stop.x + 7.0, stop.mid_y() - 3.5, 7.0, 7.0),
        radius: 1.5,
        fill: Some(Paint::Solid(p.cutaway)),
        stroke: None,
    });
    s.text(
        Rect::new(stop.x + 18.0, stop.y, stop_w - 18.0 - 7.0, 22.0),
        "Stop",
        Font::LABEL,
        p.ink,
        Align::Leading,
    );
    s.hit_area(stop, Hit::Stop);
    let el = model::elapsed(now - t.started);
    let ew = ms.width(&el, Font::MONO).ceil() + 2.0;
    s.text(
        Rect::new(stop.x - 8.0 - ew, row.y, ew, 22.0),
        el,
        Font::MONO,
        p.ink2,
        Align::Trailing,
    );
    s.text(
        Rect::new(x0, row.y, stop.x - 16.0 - ew - x0, 22.0),
        t.title.clone(),
        Font::HEADLINE,
        p.ink,
        Align::Leading,
    );
    // Steps on a hairline timeline.
    let sy = row.bottom() + 8.0;
    if t.steps.len() > 1 {
        s.push(Op::Line {
            from: (x0 + 8.0, sy + 12.0),
            to: (x0 + 8.0, sy + rows * 24.0 - 12.0),
            color: p.hairline_strong,
            width: 1.0,
        });
    }
    for (i, st) in t.steps.iter().enumerate() {
        let ry = sy + i as f32 * 24.0;
        let cy = ry + 12.0;
        s.circle(x0 + 8.0, cy, 8.0, Some(p.surface_sunken), None);
        step_glyph(s, p, st.status, x0 + 8.0, cy, now);
        let strong = matches!(st.status, StepStatus::Active | StepStatus::Waiting);
        let color = if st.status == StepStatus::Todo { p.ink3 } else { p.ink };
        let right = if st.status == StepStatus::Waiting {
            let secs = m
                .confirm
                .as_ref()
                .map(|c| c.remaining.ceil().max(0.0) as u32)
                .unwrap_or(0);
            let d = format!("in {secs} s");
            let w = ms.width(&d, Font::MONO).ceil() + 2.0;
            s.text(Rect::new(x1 - w, ry, w, 24.0), d, Font::MONO, p.hold, Align::Trailing);
            w + 8.0
        } else if matches!(st.status, StepStatus::Done | StepStatus::Failed) {
            let d = format!("{:.1} s", st.seconds);
            let w = ms.width(&d, Font::MONO).ceil() + 2.0;
            s.text(Rect::new(x1 - w, ry, w, 24.0), d, Font::MONO, p.ink3, Align::Trailing);
            w + 8.0
        } else {
            0.0
        };
        s.text(
            Rect::new(x0 + 24.0, ry, x1 - x0 - 24.0 - right, 24.0),
            st.text.clone(),
            if strong { Font::HEADLINE } else { Font::BODY },
            color,
            Align::Leading,
        );
    }
    card.bottom()
}

fn recent(s: &mut Scene, m: &Model, p: &Palette, ms: &dyn Measure, unix: i64, y: f32) -> f32 {
    section_header(s, p, "Recent", y);
    if !m.history.is_empty() {
        link(s, m, p, ms, WIDTH - PAD, y, "See all", Hit::History);
    }
    let mut y = y + 15.0 + 6.0;
    if m.history.is_empty() {
        s.text(
            Rect::new(PAD, y, INNER, 26.0),
            "Nothing yet. Ask for something above.",
            Font::CALLOUT,
            p.ink2,
            Align::Leading,
        );
        return y + 26.0;
    }
    for r in m.recent() {
        step_glyph(
            s,
            p,
            if r.landed { StepStatus::Done } else { StepStatus::Failed },
            PAD + 8.0,
            y + 13.0,
            0.0,
        );
        let ago = model::ago(r.started, unix);
        s.text(
            Rect::new(WIDTH - PAD - 34.0, y, 34.0, 26.0),
            ago,
            Font::CAPTION,
            p.ink3,
            Align::Trailing,
        );
        let d = model::format_duration(r.duration);
        let dw = ms.width(&d, Font::MONO).ceil() + 2.0;
        let dx = WIDTH - PAD - 34.0 - 8.0 - dw;
        s.text(Rect::new(dx, y, dw, 26.0), d, Font::MONO, p.ink3, Align::Trailing);
        s.text(
            Rect::new(PAD + 24.0, y, dx - 8.0 - PAD - 24.0, 26.0),
            r.title.clone(),
            Font::BODY,
            p.ink,
            Align::Leading,
        );
        y += 26.0;
    }
    y
}

fn footer(s: &mut Scene, m: &Model, p: &Palette, ms: &dyn Measure, y: f32) -> f32 {
    let mut x = PAD;
    for (text, h) in [("History", Hit::History), ("Settings", Hit::Settings)] {
        let w = ms.width(text, Font::CALLOUT).ceil() + 2.0;
        let r = Rect::new(x, y, w, 15.0);
        s.text(r, text, Font::CALLOUT, link_color(m, p, h), Align::Leading);
        s.hit_area(r.inset(-4.0, -4.0), h);
        x += w + 14.0;
    }
    link(s, m, p, ms, WIDTH - PAD, y, "Quit", Hit::Quit);
    y + 15.0
}

#[cfg(test)]
mod tests {
    use super::super::draw::Estimate;
    use super::super::model::{Model, SessionEvent};
    use super::*;

    fn model() -> Model {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        m.apply(
            SessionEvent::Connected {
                brain: "demo".into(),
                voice_local: false,
            },
            0.0,
            0,
        );
        m
    }

    #[test]
    fn the_idle_popover_has_the_mac_sections() {
        let m = model();
        let s = layout(&m, &Palette::light(), &Estimate, 0.0, 0);
        let texts = s.texts();
        for want in [
            "Freefall",
            "Ready",
            "Hold",
            "Ctrl+Space",
            "Live",
            "Dry-run",
            "Background",
            "Drive",
            "Guide",
            "Recent",
            "Quit",
        ] {
            assert!(texts.contains(&want), "{want} missing from {texts:?}");
        }
        assert!(texts.contains(&"Nothing yet. Ask for something above."));
        assert!(s.field.is_some());
        assert!(s.height > 200.0 && s.height < 460.0, "{}", s.height);
        assert_eq!(s.width, WIDTH);
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::LiveToggle));
    }

    #[test]
    fn clicks_land_on_what_is_drawn() {
        let mut m = model();
        m.apply(
            SessionEvent::Submitted {
                text: "Search for Jev".into(),
            },
            1.0,
            1,
        );
        m.apply(
            SessionEvent::Planned {
                cmd_id: "c1".into(),
                line: "click 1 2".into(),
            },
            1.0,
            1,
        );
        let s = layout(&m, &Palette::dark(), &Estimate, 3.0, 3);
        let stop = s.hits.iter().find(|(_, h)| *h == Hit::Stop).unwrap().0;
        assert_eq!(s.hit(stop.mid_x(), stop.mid_y()), Some(Hit::Stop));
        let field = s.field.unwrap();
        assert_eq!(s.hit(field.mid_x(), field.mid_y()), Some(Hit::Field));
        assert!(s.texts().contains(&"0:02"));
        assert!(s.texts().contains(&"Clicked"));
        let modes: Vec<_> = s.hits.iter().filter(|(_, h)| matches!(h, Hit::Mode(_))).collect();
        assert_eq!(modes.len(), 4);
    }

    #[test]
    fn answer_card_offers_insert_for_answers_not_errors() {
        let mut m = model();
        m.apply(
            SessionEvent::Said {
                text: "The meeting is at 3 pm.".into(),
            },
            1.0,
            1,
        );
        let s = layout(&m, &Palette::light(), &Estimate, 1.0, 1);
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::InsertAnswer));
        m.answer_is_problem = true;
        let s2 = layout(&m, &Palette::light(), &Estimate, 1.0, 1);
        assert!(!s2.hits.iter().any(|(_, h)| *h == Hit::InsertAnswer));
    }

    #[test]
    fn first_run_asks_before_sharing() {
        let m = Model::new("Ctrl+Space", false, Vec::new());
        let s = layout(&m, &Palette::light(), &Estimate, 0.0, 0);
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::Allow));
        assert!(s.texts().contains(&"I understand"));
        assert!(
            !s.hits.iter().any(|(_, h)| *h == Hit::UseOffer),
            "the offer waits for the consent"
        );
    }

    #[test]
    fn a_model_that_cannot_work_is_offered_a_way_out() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        m.offer = super::super::choice::offer("Demo", false, &|a| a == "GEMINI_API_KEY");
        let s = layout(&m, &Palette::light(), &Estimate, 0.0, 0);
        assert!(s.texts().contains(&"Use Gemini"));
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::UseOffer));
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::OtherModels));
    }

    #[test]
    fn uipi_notice_offers_restart_as_administrator_when_not_elevated() {
        let mut m = Model::new("Ctrl+Space", true, Vec::new());
        m.running_as_admin = false;
        m.uipi_note = Some("Taskmgr.exe runs as administrator and blocks input from standard Freefall".into());
        let s = layout(&m, &Palette::light(), &Estimate, 0.0, 0);
        assert!(s.texts().contains(&"Restart as administrator"));
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::RestartAsAdmin));
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::DismissUipiNotice));

        m.running_as_admin = true;
        let s_admin = layout(&m, &Palette::light(), &Estimate, 0.0, 0);
        assert!(!s_admin.hits.iter().any(|(_, h)| *h == Hit::RestartAsAdmin));
    }
}
