//! Onboarding step page layouts (Welcome, Model, Share, Permissions, Voice, Modes, First Try).

use freefall_client_core::protocol::Mode;

use super::pen::Pen;
use super::{
    BODY_MEDIUM, BODY_SEMI, CALLOUT, CALLOUT_SEMI, Demo, Guide, INSTANT_DEMO, ModelKind, OTHER_PROVIDERS, PERMISSIONS,
    Setup, TITLE3, TITLE3_SEMI, WELCOME_SUB, WELCOME_TITLE, WIDTH, model_kind,
};
use crate::ui::brain;
use crate::ui::choice;
use crate::ui::disclosure;
use crate::ui::draw::{Align, FieldId, Glyph, Hit, Op, Paint, Rect, Setting};
use crate::ui::keycheck::{Phase, Verdict};
use crate::ui::store::{CaptureMode, VoiceEngine};
use crate::ui::theme::{BuddyState, Font, Rgba, hex};

// ---- 0. Welcome (Screenshot 1) ----

pub(super) fn welcome_page(pen: &mut Pen, u: &Setup, height: f32) {
    let o = pen.o;
    pen.s.push(Op::RoundRect {
        rect: Rect::new(0.0, 0.0, WIDTH, height),
        radius: 0.0,
        fill: Some(Paint::Stops(o.sky)),
        stroke: None,
    });
    let cx = WIDTH / 2.0;
    let cy = (height * 0.30).max(165.0);
    for (i, d) in [150.0f32, 220.0, 290.0].iter().enumerate() {
        let alpha = 0.35 - i as f32 * 0.10;
        pen.s
            .circle(cx, cy, d / 2.0, None, Some((Rgba::WHITE.opacity(alpha), 1.5)));
    }
    let float_y = 6.0 * (u.clock * 2.6).sin() as f32;
    let drop_size = 28.0 * 3.4;
    // Soft glow under the large welcome Drop.
    pen.s.push(Op::Shadow {
        rect: Rect::new(cx - 28.0, cy + float_y - 28.0, 56.0, 56.0),
        radius: 28.0,
        color: hex(0xFF6233, 0.35),
        blur: 18.0,
        dy: 8.0,
    });
    pen.s.push(Op::Drop {
        x: cx - drop_size * (16.0 / 28.0),
        y: cy + float_y - drop_size * (16.0 / 28.0),
        size: drop_size,
        state: BuddyState::Idle,
        shimmer: None,
    });

    let title_y = cy + 104.0;
    pen.s.text(
        Rect::new(48.0, title_y, WIDTH - 96.0, 62.0),
        "Freefall",
        WELCOME_TITLE,
        o.hero_ink,
        Align::Center,
    );
    let sub1_y = title_y + 72.0;
    pen.s.text(
        Rect::new(48.0, sub1_y, WIDTH - 96.0, 28.0),
        "Say what you want done.",
        WELCOME_SUB,
        o.hero_ink,
        Align::Center,
    );
    pen.s.text(
        Rect::new(48.0, sub1_y + 28.0, WIDTH - 96.0, 28.0),
        "Freefall sees your screen and does it.",
        WELCOME_SUB,
        o.hero_ink,
        Align::Center,
    );
    pen.primary_centered(cx, sub1_y + 28.0 + 28.0 + 36.0, u.primary_title(), true);
    pen.s.text(
        Rect::new(48.0, height - 46.0, WIDTH - 96.0, 20.0),
        "Six short steps. Change anything later in Settings.",
        Font::ui(12.5, 500),
        o.hero_ink,
        Align::Center,
    );
}

// ---- 1. Model (Screenshot 2) ----

pub(super) fn model_page(pen: &mut Pen, u: &Setup, x: f32, y: f32, w: f32) -> f32 {
    let o = pen.o;
    let kind = model_kind(u.provider);
    let other_name = if kind == ModelKind::Other {
        u.provider
    } else {
        "OpenRouter"
    };
    let chatgpt_line = if u.chatgpt_sign_in.usable() || kind == ModelKind::ChatGpt {
        "Your ChatGPT subscription, through the Codex CLI. No API key."
    } else {
        u.chatgpt_sign_in.summary()
    };
    let chatgpt_foot = u.data_line(brain::CHATGPT_PROVIDER);
    let openai_foot = u.data_line("OpenAI");
    let other_foot = u.data_line(other_name);
    let local_foot = u.data_line("Local");

    let gap = 12.0;
    let cw = (w - gap) / 2.0;

    let r1_h = pen
        .choice_card_height(cw, chatgpt_line, Some(&chatgpt_foot))
        .max(pen.choice_card_height(
            cw,
            "Your own API key, kept in Windows Credential Manager.",
            Some(&openai_foot),
        ));
    pen.choice_card(
        Rect::new(x, y, cw, r1_h),
        Glyph::Chat,
        "ChatGPT plan",
        chatgpt_line,
        Some(&chatgpt_foot),
        kind == ModelKind::ChatGpt,
        kind == ModelKind::ChatGpt || u.chatgpt_sign_in.usable(),
        Hit::ModelCard(0),
    );
    pen.choice_card(
        Rect::new(x + cw + gap, y, cw, r1_h),
        Glyph::Key,
        "OpenAI key",
        "Your own API key, kept in Windows Credential Manager.",
        Some(&openai_foot),
        kind == ModelKind::OpenAi,
        true,
        Hit::ModelCard(1),
    );

    let y2 = y + r1_h + gap;
    let other_desc = "OpenRouter, Anthropic, Gemini, DeepSeek or a custom private model.";
    let r2_h = pen
        .choice_card_height(cw, other_desc, Some(&other_foot))
        .max(pen.choice_card_height(cw, "Ollama on this PC. No key, no cloud.", Some(&local_foot)));
    pen.choice_card(
        Rect::new(x, y2, cw, r2_h),
        Glyph::Grid,
        "Other providers",
        other_desc,
        Some(&other_foot),
        kind == ModelKind::Other,
        true,
        Hit::ModelCard(2),
    );
    pen.choice_card(
        Rect::new(x + cw + gap, y2, cw, r2_h),
        Glyph::Screen,
        "Fully local",
        "Ollama on this PC. No key, no cloud.",
        Some(&local_foot),
        kind == ModelKind::Local,
        true,
        Hit::ModelCard(3),
    );

    let mut cy = y2 + r2_h + 14.0;
    match kind {
        ModelKind::ChatGpt => {
            let tag = pen.status_tag(
                x,
                cy + 13.0,
                u.chatgpt_sign_in.usable(),
                if u.chatgpt_sign_in.usable() {
                    "Signed in"
                } else {
                    "Not signed in"
                },
            );
            let cw_btn = pen.width("Check again", BODY_MEDIUM) + 12.0;
            let tw = (w - tag.w - 10.0 - cw_btn - 8.0).max(80.0);
            let bottom = pen.para(
                tag.right() + 10.0,
                cy + 4.0,
                tw,
                u.chatgpt_sign_in.summary(),
                CALLOUT,
                o.ink2,
            );
            pen.text_button(x + w - cw_btn, cy + 13.0, "Check again", true, Hit::CheckChatGpt, true);
            cy = bottom.max(cy + 28.0) + 10.0;
        }
        ModelKind::OpenAi => {
            cy = key_row(pen, u, x, cy, w) + 10.0;
        }
        ModelKind::Other => {
            let opts: Vec<(&str, bool, Hit)> = OTHER_PROVIDERS
                .iter()
                .enumerate()
                .map(|(i, p)| (*p, p.eq_ignore_ascii_case(u.provider), Hit::Provider(i)))
                .collect();
            cy = pen.segments(x, cy, &opts) + 10.0;
            if brain::is_custom_provider(u.provider) {
                cy = custom_model_block(pen, u, x, cy, w) + 10.0;
            } else {
                cy = key_row(pen, u, x, cy, w) + 10.0;
            }
        }
        ModelKind::Local => {
            cy = pen.para(
                x,
                cy,
                w,
                "Install Ollama and pull the model once. Freefall never downloads it for you.",
                CALLOUT,
                o.ink2,
            ) + 10.0;
        }
        ModelKind::Demo => {
            let tag = pen.status_tag(x, cy + 13.0, true, "Demo model");
            let bottom = pen.para(
                tag.right() + 10.0,
                cy + 4.0,
                w - tag.w - 10.0,
                choice::DEMO_LINE,
                CALLOUT,
                o.ink2,
            );
            cy = bottom.max(cy + 28.0) + 10.0;
        }
    }

    // Bottom row: Model field on the left (for non-Demo, non-ChatGPT, non-Custom), Demo link on the right.
    let show_model = matches!(kind, ModelKind::OpenAi | ModelKind::Local)
        || (kind == ModelKind::Other && !brain::is_custom_provider(u.provider));
    if show_model {
        pen.s.text(
            Rect::new(x, cy, 60.0, 28.0),
            "Model",
            CALLOUT_SEMI,
            o.ink2,
            Align::Leading,
        );
        let lw = pen.width("Model", CALLOUT_SEMI) + 10.0;
        pen.field(
            Rect::new(x + lw, cy, 220.0, 28.0),
            FieldId::Model,
            false,
            true,
            "Model",
            u.model,
        );
    }
    if kind != ModelKind::Demo {
        let label = "Just looking? Use the Demo model";
        let dw = pen.width(label, BODY_MEDIUM) + 8.0;
        pen.text_button(x + w - dw, cy + 14.0, label, true, Hit::UseDemo, true);
    }
    cy + 30.0
}

pub(super) fn custom_model_block(pen: &mut Pen, u: &Setup, x: f32, y: f32, w: f32) -> f32 {
    let o = pen.o;
    let mut y = y;
    pen.s.text(
        Rect::new(x, y, w, 16.0),
        "API URL",
        CALLOUT_SEMI,
        o.ink2,
        Align::Leading,
    );
    y += 18.0;
    pen.field(
        Rect::new(x, y, w, 28.0),
        FieldId::CustomModelUrl,
        false,
        true,
        "https://api.example.com/v1",
        u.custom_model_url,
    );
    y += 34.0;
    if let Some(err) = u.custom_url_error {
        pen.s.glyph(Glyph::Warning, x + 6.5, y + 8.0, 12.0, o.accent_text);
        y = pen.para(x + 20.0, y, w - 20.0, err, CALLOUT, o.accent_text) + 8.0;
    }
    y = pen.switch(
        x,
        y,
        w,
        "Allow HTTP (unencrypted)",
        Some("For private or LAN servers without HTTPS."),
        u.custom_allow_http,
        Setting::CustomAllowHttp,
    ) + 12.0;
    let col_gap = 12.0;
    let col_w = (w - col_gap) / 2.0;
    pen.s.text(
        Rect::new(x, y, col_w, 16.0),
        "Model alias",
        CALLOUT_SEMI,
        o.ink2,
        Align::Leading,
    );
    pen.s.text(
        Rect::new(x + col_w + col_gap, y, col_w, 16.0),
        "Model name",
        CALLOUT_SEMI,
        o.ink2,
        Align::Leading,
    );
    y += 18.0;
    pen.field(
        Rect::new(x, y, col_w, 28.0),
        FieldId::CustomModelAlias,
        false,
        false,
        "Display name (optional)",
        u.custom_model_alias,
    );
    pen.field(
        Rect::new(x + col_w + col_gap, y, col_w, 28.0),
        FieldId::Model,
        false,
        true,
        "Model ID (required)",
        u.model,
    );
    y += 38.0;
    pen.s.text(
        Rect::new(x, y, w, 16.0),
        "Password / API key",
        CALLOUT_SEMI,
        o.ink2,
        Align::Leading,
    );
    y += 18.0;
    key_row(pen, u, x, y, w)
}

pub(super) fn key_row(pen: &mut Pen, u: &Setup, x: f32, y: f32, w: f32) -> f32 {
    let o = pen.o;
    let chosen = u.chosen();
    let Some(account) = chosen.key_account else {
        return y;
    };
    let is_custom = chosen.vendor == "openai-compatible";
    let mut y = y;
    let has_key = (u.key_saved)(account);
    if has_key && !u.draft.replacing {
        let text = if u.check == Phase::Done(Verdict::NotVerified) {
            "Key saved, not verified"
        } else {
            "Key saved in Credential Manager"
        };
        let tag = pen.status_tag(x, y + 15.0, true, text);
        let rep = pen.text_button(tag.right() + 6.0, y + 15.0, "Replace", true, Hit::ReplaceKey, true);
        if is_custom {
            pen.text_button(rep.right() + 8.0, y + 15.0, "Remove", false, Hit::RemoveKey, true);
        }
    } else {
        let checking = u.check == Phase::Checking;
        let title = if checking { "Checking" } else { "Save key" };
        let bw = pen.width(title, BODY_SEMI) + 32.0;
        let field = Rect::new(x, y + 1.0, w - bw - 10.0, 28.0);
        let placeholder = if is_custom {
            "Paste API key or password (optional)".to_string()
        } else {
            format!("Paste your {} key", chosen.name)
        };
        pen.field(field, FieldId::Key, true, false, &placeholder, &u.draft.value);
        pen.secondary(
            field.right() + 10.0,
            y + 15.0,
            title,
            None,
            Hit::CheckKey,
            u.draft.can_save() && !checking,
        );
    }
    y += 32.0;
    if let Phase::Done(v) = u.check {
        y += 6.0;
        let can_skip_check = matches!(v, Verdict::Unreachable | Verdict::Refused) && u.draft.can_save();
        let lw = if can_skip_check {
            pen.width("Save without checking", BODY_MEDIUM) + 18.0
        } else {
            0.0
        };
        if v.saves() {
            pen.check_circle(x + 6.5, y + 8.0, true, o.ok);
        } else {
            pen.s.glyph(Glyph::Warning, x + 6.5, y + 8.0, 12.0, o.ink);
        }
        let bottom = pen.para(
            x + 20.0,
            y,
            w - 20.0 - lw,
            v.message(),
            CALLOUT,
            if v.saves() { o.ok } else { o.ink },
        );
        if can_skip_check {
            pen.text_button(
                x + w - lw + 6.0,
                y + 8.0,
                "Save without checking",
                true,
                Hit::SaveUnchecked,
                true,
            );
        }
        y = bottom;
    }
    if u.draft.save_failed {
        y += 6.0;
        pen.s.glyph(Glyph::Warning, x + 6.5, y + 8.0, 12.0, o.ink);
        y = pen.para(
            x + 20.0,
            y,
            w - 20.0,
            "Could not save to Credential Manager. Try again.",
            CALLOUT,
            o.ink,
        );
    }
    y += 6.0;
    let hint = if is_custom {
        "Optional for keyless servers. Kept as CUSTOM_OPENAPI_KEY in Windows Credential Manager.".to_string()
    } else {
        format!(
            "Get one at {}. Kept as {account} in Windows Credential Manager.",
            chosen.key_hint
        )
    };
    pen.para(x, y, w, &hint, CALLOUT, o.ink2)
}

// ---- 2. What is sent (Screenshot 3) ----

pub(super) fn share_page(pen: &mut Pen, u: &Setup, x: f32, y: f32, w: f32) -> f32 {
    let o = pen.o;
    let th = pen.text_h(u.disclosure, TITLE3, w - 32.0);
    let card = Rect::new(x, y, w, th + 32.0);
    pen.s.fill(card, 14.0, o.card);
    pen.s
        .fill(Rect::new(card.x, card.y + 14.0, 4.0, card.h - 28.0), 2.0, o.action);
    pen.s
        .wrapped(Rect::new(x + 16.0, y + 16.0, w - 32.0, th), u.disclosure, TITLE3, o.ink);
    let mut y = card.bottom() + 14.0;
    if let Some(new) = u.disclosure_new {
        pen.s.circle(x + 7.0, y + 9.0, 7.0, Some(o.ink), None);
        pen.s.glyph(Glyph::Exclaim, x + 7.0, y + 9.0, 8.0, o.surface);
        y = pen.para(x + 22.0, y, w - 22.0, new, BODY_SEMI, o.ink) + 14.0;
    }
    let sw = pen.width("Share", CALLOUT_SEMI);
    pen.s.text(
        Rect::new(x, y, sw + 4.0, 30.0),
        "Share",
        CALLOUT_SEMI,
        o.ink2,
        Align::Leading,
    );
    pen.segments(
        x + sw + 12.0,
        y,
        &[
            (
                "Whole screen",
                u.capture_mode == CaptureMode::Screen,
                Hit::CaptureScope(false),
            ),
            (
                "Private mode: one app",
                u.capture_mode == CaptureMode::App,
                Hit::CaptureScope(true),
            ),
        ],
    );
    y += 30.0 + 12.0;
    if u.capture_mode == CaptureMode::App {
        y = private_app_row(pen, u.private_app, x, y) + 10.0;
        let line = if u.private_app.trim().is_empty() {
            "Private mode: pick an app to share.".to_string()
        } else {
            format!("{}.", u.sending_text.trim_end_matches('.'))
        };
        pen.para(x, y, w, &line, CALLOUT, o.ink2)
    } else {
        pen.para(
            x,
            y,
            w,
            &format!(
                "{} Turn it on here or later in Settings > Privacy.",
                disclosure::PRIVATE_MODE_HINT
            ),
            CALLOUT,
            o.ink2,
        )
    }
}

pub(super) fn private_app_row(pen: &mut Pen, private_app: &str, x: f32, y: f32) -> f32 {
    let lw = pen.width("App to share", CALLOUT_SEMI);
    pen.s.text(
        Rect::new(x, y, lw + 4.0, 28.0),
        "App to share",
        CALLOUT_SEMI,
        pen.o.ink2,
        Align::Leading,
    );
    let empty = private_app.trim().is_empty();
    let label = if empty { "Pick an app" } else { private_app };
    pen.popup_button(
        Rect::new(x + lw + 12.0, y, 220.0, 28.0),
        label,
        empty,
        Hit::PickPrivateApp,
    );
    y + 28.0
}

// ---- 3. Permissions (Screenshot 4) ----

pub(super) fn permissions_page(pen: &mut Pen, u: &Setup, x: f32, y: f32, w: f32) -> f32 {
    let o = pen.o;
    let mut y = y;
    for (i, p) in PERMISSIONS.iter().enumerate() {
        let granted = u.grants[i];
        let button = "Open Settings";
        let show_btn = !granted && p.settings.is_some();
        let bw = if show_btn {
            pen.width(button, BODY_SEMI) + 32.0
        } else {
            0.0
        };
        let tag_text = if granted { "Allowed" } else { "Not yet" };
        let tw = pen.width(tag_text, CALLOUT_SEMI) + 38.0;
        let text_w = (w - 28.0 - 54.0 - tw - bw - if show_btn { 22.0 } else { 12.0 }).max(140.0);
        let wh = pen.text_h(p.why, CALLOUT, text_w);
        let h = (14.0 + 20.0 + 3.0 + wh + 14.0).max(74.0);
        let r = Rect::new(x, y, w, h);
        pen.s.fill(r, 14.0, o.card);
        pen.s.stroke(
            r.inset(0.5, 0.5),
            13.5,
            if granted { o.ok } else { o.line },
            if granted { 1.5 } else { 1.0 },
        );
        let icon = Rect::new(x + 14.0, r.mid_y() - 20.0, 40.0, 40.0);
        pen.s.fill(icon, 10.0, o.surface);
        pen.s.glyph(p.glyph, icon.mid_x(), icon.mid_y(), 17.0, o.ink);
        let tx = icon.right() + 14.0;
        pen.s.text(
            Rect::new(tx, y + 14.0, text_w, 20.0),
            p.name,
            TITLE3_SEMI,
            o.ink,
            Align::Leading,
        );
        pen.s
            .wrapped(Rect::new(tx, y + 37.0, text_w, wh), p.why, CALLOUT, o.ink2);
        let bx = r.right() - 14.0 - bw;
        if show_btn {
            pen.secondary(bx, r.mid_y(), button, None, Hit::OpenPermission(i), true);
        }
        let tag_x = if show_btn {
            bx - 10.0 - tw
        } else {
            r.right() - 14.0 - tw
        };
        pen.status_tag(tag_x, r.mid_y(), granted, tag_text);
        y = r.bottom() + 10.0;
    }
    pen.para(
        x,
        y + 4.0,
        w,
        "Not now? Continue, and turn them on later in Settings > Privacy.",
        CALLOUT,
        o.ink2,
    )
}

// ---- 4. Voice (Screenshots 5 & 6) ----

pub(super) fn voice_page(pen: &mut Pen, u: &Setup, x: f32, y: f32, w: f32) -> f32 {
    let o = pen.o;
    let mut y = y;
    // Hold [Ctrl] + [Space] to talk, in any app.
    let row_h = 40.0;
    let cy = y + row_h / 2.0;
    let mut kx = x;
    let hold_w = pen.width("Hold", TITLE3_SEMI);
    pen.s.text(
        Rect::new(kx, y, hold_w + 2.0, row_h),
        "Hold",
        TITLE3_SEMI,
        o.ink,
        Align::Leading,
    );
    kx += hold_w + 10.0;
    let parts: Vec<&str> = u.talk_hotkey.split('+').collect();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            let pw = pen.width("+", TITLE3);
            pen.s
                .text(Rect::new(kx, y, pw + 2.0, row_h), "+", TITLE3, o.ink2, Align::Center);
            kx += pw + 8.0;
        }
        kx += pen.keycap(kx, cy, part.trim(), false) + 8.0;
    }
    pen.s.text(
        Rect::new(kx + 2.0, y, (x + w - kx - 2.0).max(60.0), row_h),
        "to talk, in any app.",
        TITLE3_SEMI,
        o.ink,
        Align::Leading,
    );
    y += row_h + 18.0;

    // Speech to text: [On this PC] [Cloud]
    let lw = 130.0;
    pen.s.text(
        Rect::new(x, y, lw, 30.0),
        "Speech to text",
        BODY_SEMI,
        o.ink,
        Align::Leading,
    );
    pen.segments(
        x + lw + 12.0,
        y,
        &[
            ("On this PC", u.voice_local, Hit::VoiceLocal(true)),
            ("Cloud", !u.voice_local, Hit::VoiceLocal(false)),
        ],
    );
    y += 30.0 + 8.0;
    let stt_note = if u.voice_local {
        "Speech turns into text on this PC (local Whisper or on-device model). Live stays off."
    } else {
        "Your voice is sent with your request, to the companies on the previous screen."
    };
    y = pen.para(x, y, w, stt_note, CALLOUT, o.ink2) + 18.0;

    // Also speak replies
    y = pen.switch(
        x,
        y,
        w,
        "Also speak replies",
        Some("Off by default. Answers are always written on screen; this reads them out loud too."),
        u.voice_on,
        Setting::VoiceOn,
    );
    if u.voice_on {
        y += 12.0;
        let (seg_end_x, _) = pen.segments_xy(
            x,
            y,
            &[
                (
                    "On this PC",
                    u.voice_engine == VoiceEngine::System,
                    Hit::VoiceEngine(false),
                ),
                ("OpenAI", u.voice_engine == VoiceEngine::OpenAI, Hit::VoiceEngine(true)),
            ],
        );
        pen.secondary(
            seg_end_x + 10.0,
            y + 15.0,
            "Play a test reply",
            Some(Glyph::Speaker),
            Hit::TestVoice,
            true,
        );
        y += 36.0 + 8.0;
        let vnote = if u.voice_engine == VoiceEngine::System {
            "Spoken on this PC. Nothing leaves it."
        } else if (u.key_saved)("OPENAI_API_KEY") {
            "Each reply's text goes to OpenAI."
        } else {
            "Needs an OpenAI key. Until then it speaks on this PC."
        };
        y = pen.para(x, y, w, vnote, CALLOUT, o.ink2);
    }
    y
}

// ---- 5. Modes ----

pub(super) fn modes_page(pen: &mut Pen, u: &Setup, x: f32, y: f32, w: f32) -> f32 {
    let o = pen.o;
    let gap = 12.0;
    let cw = (w - gap) / 2.0;
    let ch = pen
        .choice_card_height(
            cw,
            "Acts in your apps while you keep working. Your pointer stays put.",
            Some("Default"),
        )
        .max(pen.choice_card_height(
            cw,
            "Explains, points and draws. You do the clicking.",
            Some("Never acts"),
        ));
    pen.choice_card(
        Rect::new(x, y, cw, ch),
        Glyph::Sparkle,
        "Background",
        "Acts in your apps while you keep working. Your pointer stays put.",
        Some("Default"),
        u.mode == Mode::Background,
        true,
        Hit::Mode(Mode::Background),
    );
    pen.choice_card(
        Rect::new(x + cw + gap, y, cw, ch),
        Glyph::Hand,
        "Guide",
        "Explains, points and draws. You do the clicking.",
        Some("Never acts"),
        u.mode == Mode::Guide,
        true,
        Hit::Mode(Mode::Guide),
    );
    let mut y = y + ch + 14.0;

    // Private mode card.
    let card_top = y;
    let first = pen.s.ops.len();
    let mut sy = pen.switch(
        x + 14.0,
        card_top + 14.0,
        w - 28.0,
        "Private mode",
        Some("Shares one app you pick. Everything else is blacked out."),
        u.capture_mode == CaptureMode::App,
        Setting::PrivateMode,
    );
    if u.capture_mode == CaptureMode::App {
        sy = private_app_row(pen, u.private_app, x + 14.0, sy + 10.0);
    }
    let card = Rect::new(x, card_top, w, sy + 14.0 - card_top);
    pen.s.ops.insert(
        first,
        Op::RoundRect {
            rect: card,
            radius: 14.0,
            fill: Some(Paint::Solid(o.card)),
            stroke: None,
        },
    );
    y = card.bottom() + 14.0;

    // Safety rows.
    let lead = 108.0;
    let k1 = pen.keycap(x, y + 20.0, "esc", false);
    pen.keycap(x + k1 + 6.0, y + 20.0, "esc", false);
    pen.s.text(
        Rect::new(x + lead + 14.0, y, w - lead - 14.0, 40.0),
        "Press Esc twice to stop everything, any time.",
        BODY_SEMI,
        o.ink,
        Align::Leading,
    );
    y += 40.0 + 10.0;
    pen.s.glyph(Glyph::Hand, x + lead / 2.0, y + 12.0, 20.0, o.ink);
    let safety_line = if u.confirm_risky {
        "It asks first only before sends, deletes, purchases, payments and passwords."
    } else {
        "Asking first is off. Turn it on in Settings > Safety."
    };
    pen.para(x + lead + 14.0, y + 2.0, w - lead - 14.0, safety_line, BODY_SEMI, o.ink)
        .max(y + 24.0)
}

// ---- 6. First try (Screenshot 7) ----

pub(super) fn first_try_page(pen: &mut Pen, u: &Setup, x: f32, y: f32, w: f32) -> f32 {
    let o = pen.o;
    let mut y = y;
    let title = if u.guide == Guide::Idle { "Show me" } else { "Run again" };
    let b = pen.secondary(x, y + 18.0, title, Some(Glyph::Play), Hit::ShowMe, !u.guide.running());
    pen.s.text(
        Rect::new(b.right() + 12.0, y, w - b.w - 12.0, 36.0),
        u.guide.caption(),
        BODY_MEDIUM,
        o.ink2,
        Align::Leading,
    );
    y += 36.0 + 14.0;

    let label = if u.real_demo() {
        "Or try a dry run on your own screen".to_string()
    } else {
        format!("Or try \u{201C}{INSTANT_DEMO}\u{201D} on your screen")
    };
    let enabled = u.flow.may_send(u.consent) && *u.demo != Demo::Running;
    let r = pen.text_button(x - 4.0, y + 13.0, &label, true, Hit::TryDryRun, enabled);
    if let Some(line) = u.demo_line() {
        pen.s.text(
            Rect::new(r.right() + 10.0, y, (w - r.w - 10.0).max(80.0), 26.0),
            line,
            CALLOUT,
            o.ink2,
            Align::Leading,
        );
    }
    y += 26.0 + 14.0;

    // Switches on a card (Screenshot 7: Open at sign-in + Remember my recent tasks).
    let top = y;
    let first = pen.s.ops.len();
    let mut sy = pen.switch(
        x + 14.0,
        top + 14.0,
        w - 28.0,
        "Open Freefall at sign-in",
        Some("Starts Freefall automatically when you sign in to Windows."),
        u.open_at_sign_in,
        Setting::OpenAtSignIn,
    );
    sy = pen.switch(
        x + 14.0,
        sy + 12.0,
        w - 28.0,
        "Remember my recent tasks",
        Some("Kept on this PC. A short summary goes with each request."),
        u.memory_enabled,
        Setting::Memory,
    );
    let card = Rect::new(x, top, w, sy + 14.0 - top);
    pen.s.ops.insert(
        first,
        Op::RoundRect {
            rect: card,
            radius: 14.0,
            fill: Some(Paint::Solid(o.card)),
            stroke: None,
        },
    );
    y = card.bottom() + 14.0;

    // Shortcut keycap row.
    let kw = pen.keycap(x, y + 20.0, u.hotkey, false);
    let text = "opens Freefall from any app, even when its taskbar icon is hidden.";
    let bottom = pen.para(x + kw + 10.0, y + 11.0, w - kw - 10.0, text, BODY_SEMI, o.ink);
    y = bottom.max(y + 40.0);
    if let Some(note) = u.hotkey_note {
        y += 6.0;
        pen.s.glyph(Glyph::Warning, x + 6.5, y + 8.0, 12.0, o.ink);
        y = pen.para(x + 20.0, y, w - 20.0, note, CALLOUT, o.ink);
    }
    y += 12.0;
    pen.s.glyph(Glyph::Gear, x + 7.0, y + 8.0, 12.0, o.ink2);
    pen.s.text(
        Rect::new(x + 20.0, y, w - 20.0, 16.0),
        "You can change all of this in Settings.",
        CALLOUT,
        o.ink2,
        Align::Leading,
    );
    y + 18.0
}
