//! Onboarding hero illustrations (model cards, share diagram, permissions, voice, modes, practice stage).

use super::pen::Pen;
use super::{Guide, MONO_SMALL, PERMISSIONS, WIDTH};
use crate::ui::brain;
use crate::ui::draw::{Align, Glyph, Op, Rect};
use crate::ui::theme::{BuddyState, Font, Rgba, hex};

pub(super) fn model_art(pen: &mut Pen, band: Rect, selected: &str, custom_alias: &str) {
    let cx = band.mid_x();
    let cy = band.mid_y();
    let is = |name: &str| selected.eq_ignore_ascii_case(name);
    sky_chip_centered(
        pen,
        cx - 205.0,
        cy - 24.0,
        "ChatGPT plan",
        Some(Glyph::Chat),
        is(brain::CHATGPT_PROVIDER),
    );
    sky_chip_centered(
        pen,
        cx - 255.0,
        cy + 28.0,
        "Ollama, on this PC",
        Some(Glyph::Screen),
        is("Local"),
    );
    sky_chip_centered(pen, cx - 95.0, cy + 22.0, "OpenAI", Some(Glyph::Key), is("OpenAI"));
    sky_chip_centered(pen, cx + 118.0, cy - 26.0, "OpenRouter", None, is("OpenRouter"));
    sky_chip_centered(pen, cx + 235.0, cy + 10.0, "Anthropic", None, is("Anthropic"));
    let custom_on = is(brain::CUSTOM_PROVIDER);
    let last_label = if custom_on {
        brain::provider_display_name(selected, custom_alias)
    } else {
        "Gemini"
    };
    sky_chip_centered(pen, cx + 112.0, cy + 30.0, last_label, None, is("Gemini") || custom_on);
    let size = 56.0;
    pen.s.push(Op::Drop {
        x: cx - size * (16.0 / 28.0),
        y: cy - size * (16.0 / 28.0),
        size,
        state: BuddyState::Thinking,
        shimmer: None,
    });
}

pub(super) fn share_art(pen: &mut Pen, band: Rect, recipients: &[String], private_app: Option<&str>) {
    let chips: Vec<String> = if recipients.is_empty() {
        vec!["This PC only".into()]
    } else {
        recipients.iter().take(3).cloned().collect()
    };
    let font = Font::ui(13.0, 600);
    let chip_w = chips
        .iter()
        .map(|c| pen.width(c, font) + 26.0 + 18.0 + if recipients.is_empty() { 18.0 } else { 0.0 })
        .fold(0.0, f32::max);
    let arrow_w = 5.0 * 5.0 + 5.0 * 6.0 + 10.0;
    let total = 190.0 + 22.0 + arrow_w + 22.0 + chip_w;
    let x0 = (WIDTH - total) / 2.0;
    let cy = band.mid_y();
    let win = Rect::new(x0, cy - 56.0 - 8.0, 190.0, 112.0);
    if private_app.is_some() {
        // Every other window is blacked out before anything is sent (Screenshot 3).
        pen.s.fill(
            Rect::new(win.mid_x() - 46.0 - 75.0, win.mid_y() - 18.0 - 48.0, 150.0, 96.0),
            10.0,
            Rgba::BLACK.opacity(0.82),
        );
        pen.s.fill(
            Rect::new(win.mid_x() + 62.0 - 60.0, win.mid_y() + 26.0 - 40.0, 120.0, 80.0),
            10.0,
            Rgba::BLACK.opacity(0.82),
        );
    }
    let content = mini_window(pen, win);
    let tile = Rect::new(content.x + 10.0, content.y + 4.0, 56.0, 72.0);
    pen.s.fill(tile, 5.0, Rgba::BLACK.opacity(0.06));
    for (i, lw) in [96.0, 80.0, 104.0, 60.0].iter().enumerate() {
        pen.s.fill(
            Rect::new(tile.right() + 8.0, content.y + 8.0 + i as f32 * 12.0, *lw, 5.0),
            2.5,
            Rgba::BLACK.opacity(0.10),
        );
    }
    let label = private_app.map_or_else(|| "Your screen".to_string(), |a| format!("Only {a}"));
    let lf = Font::ui(12.0, 700);
    let lw = pen.width(&label, lf) + 18.0;
    let pill = Rect::new(win.mid_x() - lw / 2.0, win.bottom() - 4.0, lw, 22.0);
    pen.s.fill(pill, 11.0, Rgba::WHITE);
    pen.s.stroke(pill.inset(0.5, 0.5), 10.5, hex(0xD5D8DE, 1.0), 1.0);
    pen.s.text(pill, label, lf, hex(0x15171C, 1.0), Align::Center);

    let mut ax = win.right() + 22.0;
    for _ in 0..5 {
        pen.s.circle(ax + 2.5, cy, 2.5, Some(Rgba::WHITE.opacity(0.9)), None);
        ax += 11.0;
    }
    pen.s.glyph(Glyph::Play, ax + 4.0, cy, 11.0, Rgba::WHITE);
    let cx = win.right() + 22.0 + arrow_w + 22.0;
    let n = chips.len() as f32;
    let top = cy - (n * 32.0 + (n - 1.0) * 8.0) / 2.0 + 16.0;
    let icon = if recipients.is_empty() {
        Some(Glyph::Screen)
    } else {
        Some(Glyph::Building)
    };
    for (i, c) in chips.iter().enumerate() {
        sky_chip(pen, cx, top + i as f32 * 40.0, c, icon, recipients.is_empty());
    }
}

pub(super) fn permissions_art(pen: &mut Pen, band: Rect, granted: [bool; 3]) {
    let paper = Rgba::WHITE;
    let ink = hex(0x15171C, 1.0);
    let ink2 = hex(0x50555F, 1.0);
    let green = hex(0x137A50, 1.0);
    let tile = 78.0;
    let gap = 26.0;
    let total = tile * 3.0 + gap * 2.0;
    let mut x = band.mid_x() - total / 2.0;
    let top = band.y + 30.0;
    for (i, p) in PERMISSIONS.iter().enumerate() {
        let r = Rect::new(x, top, tile, tile);
        pen.s.push(Op::Shadow {
            rect: r.offset(0.0, 5.0),
            radius: 20.0,
            color: Rgba::BLACK.opacity(0.14),
            blur: 10.0,
            dy: 0.0,
        });
        pen.s.fill(r, 20.0, paper);
        pen.s.glyph(p.glyph, r.mid_x(), r.mid_y(), 30.0, ink);
        let (bx, by) = (r.right() - 1.0, r.y + 1.0);
        pen.s.circle(bx, by, 11.0, Some(paper), None);
        if granted[i] {
            pen.s.circle(bx, by, 9.5, Some(green), None);
            pen.s.glyph(Glyph::Check, bx, by, 9.0, Rgba::WHITE);
        } else {
            pen.s.glyph(Glyph::DashedCircle, bx, by, 18.0, ink2);
        }
        let font = Font::ui(13.0, 700);
        let ww = pen.width(p.word, font) + 18.0;
        let c = Rect::new(r.mid_x() - ww / 2.0, r.bottom() + 8.0, ww, 22.0);
        pen.s.fill(c, 11.0, paper.opacity(0.9));
        pen.s.text(c, p.word, font, ink, Align::Center);
        x += tile + gap;
    }
}

pub(super) fn voice_art(pen: &mut Pen, band: Rect) {
    let cx = band.mid_x();
    let cy = band.mid_y();
    let paper = Rgba::WHITE;
    let ink = hex(0x15171C, 1.0);
    let ink2 = hex(0x50555F, 1.0);
    let canopy = hex(0xFF6233, 1.0);
    // Concentric rings around the listening Drop.
    for (i, d) in [84.0f32, 122.0, 160.0].iter().enumerate() {
        let a = 0.50 - i as f32 * 0.14;
        pen.s.circle(cx, cy, d / 2.0, None, Some((paper.opacity(a), 2.0)));
    }
    // Canopy listening waves.
    pen.s.circle(cx, cy, 40.0, None, Some((canopy.opacity(0.45), 3.0)));
    pen.s.circle(cx, cy, 52.0, None, Some((canopy.opacity(0.22), 2.0)));
    let size = 28.0 * 2.4;
    pen.s.push(Op::Drop {
        x: cx - size * (16.0 / 28.0),
        y: cy - size * (16.0 / 28.0),
        size,
        state: BuddyState::Listening,
        shimmer: None,
    });
    // Left waveform bars.
    let bars = [10.0f32, 22.0, 34.0, 18.0, 28.0, 12.0, 24.0];
    let total_w = bars.len() as f32 * 5.0 + (bars.len() - 1) as f32 * 4.0;
    let mut bx = cx - 190.0 - total_w / 2.0;
    for h in bars {
        pen.s
            .fill(Rect::new(bx, cy - h / 2.0, 5.0, h), 2.5, paper.opacity(0.95));
        bx += 9.0;
    }
    // Right result card ("Found one result").
    let card = Rect::new(cx + 205.0 - 105.0, cy - 52.0, 210.0, 104.0);
    pen.s.push(Op::Shadow {
        rect: card.offset(0.0, 5.0),
        radius: 12.0,
        color: Rgba::BLACK.opacity(0.14),
        blur: 10.0,
        dy: 0.0,
    });
    pen.s.fill(card, 12.0, paper);
    pen.s.text(
        Rect::new(card.x + 12.0, card.y + 12.0, card.w - 24.0, 18.0),
        "Found one result",
        Font::ui(14.0, 700),
        ink,
        Align::Leading,
    );
    pen.s.wrapped(
        Rect::new(card.x + 12.0, card.y + 34.0, card.w - 24.0, 34.0),
        "Jev Lindqvist, Design. Opened in Directory.",
        Font::ui(12.0, 400),
        ink2,
    );
    pen.s.fill(
        Rect::new(card.x + 12.0, card.y + 74.0, 150.0, 5.0),
        2.5,
        Rgba::BLACK.opacity(0.10),
    );
    pen.s.fill(
        Rect::new(card.x + 12.0, card.y + 85.0, 110.0, 5.0),
        2.5,
        Rgba::BLACK.opacity(0.10),
    );
}

pub(super) fn modes_art(pen: &mut Pen, band: Rect) {
    let paper = Rgba::WHITE;
    let ink = hex(0x15171C, 1.0);
    let orange = hex(0xC93C12, 1.0);
    let total = 170.0 + 44.0 + 170.0 + 44.0 + 114.0;
    let x0 = band.mid_x() - total / 2.0;
    let cy = band.mid_y();

    // Left: Background mini-window + Working Drop.
    let w1 = Rect::new(x0, cy - 52.0, 170.0, 104.0);
    let c1 = mini_window(pen, w1);
    for (i, lw) in [110.0, 80.0, 120.0].iter().enumerate() {
        pen.s.fill(
            Rect::new(c1.x + 12.0, c1.y + 10.0 + i as f32 * 12.0, *lw, 5.0),
            2.5,
            Rgba::BLACK.opacity(0.10),
        );
    }
    pen.s.push(Op::Drop {
        x: w1.x + 116.0,
        y: w1.y + 56.0,
        size: 47.6,
        state: BuddyState::Working,
        shimmer: None,
    });

    // Middle: Guide mini-window with highlighted Search button + Idle Drop.
    let w2 = Rect::new(w1.right() + 44.0, cy - 52.0, 170.0, 104.0);
    let c2 = mini_window(pen, w2);
    let btn = Rect::new(c2.x + 16.0, c2.y + 14.0, 68.0, 24.0);
    pen.s.fill(btn, 6.0, Rgba::BLACK.opacity(0.06));
    pen.s.text(btn, "Search", Font::ui(12.0, 600), ink, Align::Center);
    pen.s.stroke(btn.inset(-5.0, -5.0), 9.0, orange, 2.0);
    pen.s.push(Op::Drop {
        x: w2.x + 88.0,
        y: w2.y + 58.0,
        size: 47.6,
        state: BuddyState::Idle,
        shimmer: None,
    });

    // Right: two 3D esc keycaps.
    let kx = w2.right() + 44.0;
    for i in 0..2 {
        let kr = Rect::new(kx + i as f32 * 60.0, cy - 23.0, 54.0, 46.0);
        pen.s.fill(kr.offset(0.0, 3.0), 10.0, Rgba::BLACK.opacity(0.16));
        pen.s.fill(kr, 10.0, paper);
        pen.s.text(kr, "esc", Font::ui(17.0, 600), ink, Align::Center);
    }
}

// ---- Shared hero art helpers ----

pub(super) fn mini_window(pen: &mut Pen, r: Rect) -> Rect {
    let paper = Rgba::WHITE;
    pen.s.push(Op::Shadow {
        rect: r.offset(0.0, 6.0),
        radius: 10.0,
        color: Rgba::BLACK.opacity(0.16),
        blur: 12.0,
        dy: 2.0,
    });
    pen.s.fill(r, 10.0, paper);
    // Three signature window dots matching the onboarding artwork.
    for (i, c) in [0xFF5F57u32, 0xFEBC2E, 0x28C840].iter().enumerate() {
        pen.s
            .circle(r.x + 14.0 + i as f32 * 13.0, r.y + 13.0, 4.0, Some(hex(*c, 1.0)), None);
    }
    Rect::new(r.x, r.y + 22.0, r.w, r.h - 22.0)
}

pub(super) fn sky_chip(pen: &mut Pen, x: f32, cy: f32, text: &str, icon: Option<Glyph>, on: bool) -> f32 {
    let orange = hex(0xC93C12, 1.0);
    let ink = hex(0x15171C, 1.0);
    let font = Font::ui(13.0, 600);
    let iw = if icon.is_some() { 18.0 } else { 0.0 };
    let cw = if on { 18.0 } else { 0.0 };
    let w = pen.width(text, font) + 26.0 + iw + cw;
    let r = Rect::new(x, cy - 16.0, w, 32.0);
    pen.s.push(Op::Shadow {
        rect: r.offset(0.0, 3.0),
        radius: 16.0,
        color: Rgba::BLACK.opacity(0.12),
        blur: 6.0,
        dy: 0.0,
    });
    pen.s.fill(r, 16.0, Rgba::WHITE.opacity(if on { 1.0 } else { 0.88 }));
    if on {
        pen.s.stroke(r.inset(1.0, 1.0), 15.0, orange, 2.0);
    }
    if let Some(g) = icon {
        pen.s.glyph(g, r.x + 13.0 + 6.0, cy, 12.0, ink);
    }
    pen.s.text(
        Rect::new(r.x + 13.0 + iw, r.y, w - 26.0 - iw - cw + 2.0, r.h),
        text,
        font,
        ink,
        Align::Leading,
    );
    if on {
        pen.s.circle(r.right() - 13.0 - 6.0, cy, 6.0, Some(orange), None);
        pen.s.glyph(Glyph::Check, r.right() - 13.0 - 6.0, cy, 6.0, Rgba::WHITE);
    }
    w
}

pub(super) fn sky_chip_centered(pen: &mut Pen, cx: f32, cy: f32, text: &str, icon: Option<Glyph>, on: bool) {
    let font = Font::ui(13.0, 600);
    let iw = if icon.is_some() { 18.0 } else { 0.0 };
    let cw = if on { 18.0 } else { 0.0 };
    let w = pen.width(text, font) + 26.0 + iw + cw;
    sky_chip(pen, cx - w / 2.0, cy, text, icon, on);
}

pub(super) fn practice_stage(pen: &mut Pen, band: Rect, phase: Guide) {
    let (ox, oy) = (band.x, band.y);
    let paper = Rgba::WHITE;
    let ink = hex(0x15171C, 1.0);
    let ink2 = hex(0x50555F, 1.0);
    let line = hex(0xD5D8DE, 1.0);
    let orange = hex(0xC93C12, 1.0);
    let card = Rect::new(ox + 150.0, oy + 22.0, 380.0, 126.0);
    pen.s.push(Op::Shadow {
        rect: card.offset(0.0, 8.0),
        radius: 12.0,
        color: Rgba::BLACK.opacity(0.18),
        blur: 16.0,
        dy: 2.0,
    });
    pen.s.fill(card, 12.0, paper);
    let (cx, mut cy) = (card.x + 16.0, card.y + 14.0);
    for (i, c) in [0xFF5F57u32, 0xFEBC2E, 0x28C840].iter().enumerate() {
        pen.s
            .circle(cx + 4.5 + i as f32 * 14.0, cy + 8.5, 4.5, Some(hex(*c, 1.0)), None);
    }
    pen.s.text(
        Rect::new(cx + 48.0, cy, 240.0, 17.0),
        "Practice: Directory",
        Font::ui(13.0, 600),
        ink,
        Align::Leading,
    );
    cy += 17.0 + 10.0;
    let typing = matches!(phase, Guide::ClickField | Guide::Typing);
    let field = Rect::new(cx, cy, 230.0, 28.0);
    pen.s.fill(field, 7.0, paper);
    pen.s.stroke(
        field.inset(0.5, 0.5),
        7.0,
        if typing { orange } else { line },
        if typing { 2.0 } else { 1.0 },
    );
    pen.s
        .circle(field.x + 13.0, field.mid_y() - 1.0, 4.0, None, Some((ink2, 1.3)));
    pen.s.push(Op::Line {
        from: (field.x + 16.0, field.mid_y() + 2.0),
        to: (field.x + 19.0, field.mid_y() + 5.0),
        color: ink2,
        width: 1.3,
    });
    let query = phase as u8 >= Guide::Typing as u8;
    pen.s.text(
        Rect::new(field.x + 26.0, field.y, 190.0, field.h),
        if query { "Jev" } else { "Search people" },
        Font::ui(13.0, 400),
        if query { ink } else { ink2 },
        Align::Leading,
    );
    let button = Rect::new(field.right() + 8.0, cy, 76.0, 28.0);
    let pressing = phase == Guide::PressSearch;
    pen.s.fill(button, 7.0, hex(0xEEF0F3, 1.0));
    pen.s.stroke(
        button.inset(0.5, 0.5),
        7.0,
        if pressing { orange } else { line },
        if pressing { 2.0 } else { 1.0 },
    );
    pen.s.text(button, "Search", Font::ui(13.0, 600), ink, Align::Center);
    cy += 28.0 + 10.0;
    let mut rx = cx;
    if phase == Guide::Done {
        pen.s.circle(rx + 6.0, cy + 8.0, 6.0, Some(hex(0x137A50, 1.0)), None);
        pen.s.glyph(Glyph::Check, rx + 6.0, cy + 8.0, 6.0, paper);
        rx += 18.0;
    }
    pen.s.text(
        Rect::new(rx, cy, 300.0, 16.0),
        if phase == Guide::Done {
            "Results for Jev: Jev Lindqvist"
        } else {
            "No search yet"
        },
        MONO_SMALL,
        ink2,
        Align::Leading,
    );
    if phase == Guide::Asked {
        let t = "\u{201C}Search the directory for Jev\u{201D}";
        let f = Font::ui(13.0, 600);
        let w = pen.width(t, f) + 24.0;
        let r = Rect::new(ox + 470.0, oy + 64.0, w, 32.0);
        pen.s.push(Op::Shadow {
            rect: r.offset(0.0, 4.0),
            radius: 16.0,
            color: Rgba::BLACK.opacity(0.14),
            blur: 8.0,
            dy: 0.0,
        });
        pen.s.fill(r, 16.0, paper);
        pen.s.text(r, t, f, ink, Align::Center);
    }
    let (tx, ty) = match phase {
        Guide::Idle | Guide::Asked => (610.0, 116.0),
        Guide::ClickField | Guide::Typing => (150.0 + 16.0 + 150.0, 22.0 + 14.0 + 17.0 + 10.0 + 14.0),
        Guide::PressSearch | Guide::Done => (150.0 + 16.0 + 230.0 + 8.0 + 66.0, 22.0 + 14.0 + 17.0 + 10.0 + 20.0),
    };
    let state = match phase {
        Guide::Idle => BuddyState::Idle,
        Guide::Asked => BuddyState::Thinking,
        Guide::Done => BuddyState::Done,
        _ => BuddyState::Working,
    };
    let size = 28.0 * 1.4;
    let k = size / 28.0;
    pen.s.push(Op::Drop {
        x: ox + tx - 3.0 * k,
        y: oy + ty - 3.0 * k,
        size,
        state,
        shimmer: None,
    });
    if phase.running() && phase != Guide::Asked {
        let t = phase.caption();
        let f = Font::ui(12.0, 600);
        let w = pen.width(t, f) + 20.0;
        let r = Rect::new(ox + tx + 30.0, oy + ty + 22.0 - 13.0, w, 26.0);
        pen.s.fill(r, 13.0, orange);
        pen.s.text(r, t, f, Rgba::WHITE, Align::Center);
    }
}
