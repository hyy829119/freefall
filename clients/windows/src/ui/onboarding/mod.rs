//! The first-run window, matching the macOS 7-screen (Welcome + 6 steps)
//! onboarding 1:1: Welcome, 1 Model, 2 What is sent, 3 Permissions, 4 Voice,
//! 5 Modes, 6 First try. Each step has a full-bleed sky-to-peach hero band,
//! 6-segment progress indicator, big type, and WCAG AA colours.
//!
//! The order and gates are [`Flow`], a pure state machine: Skip never passes
//! the disclosure (`Share`) or `Permissions`, nothing may be sent before the
//! disclosure is accepted for every company that would receive data, and Done
//! needs both consent and the permissions page shown.

mod art;
mod pages;
mod pen;
#[cfg(test)]
mod tests;

use pen::Pen;

use freefall_client_core::protocol::Mode;

use super::brain::{self, ChatGptSignIn};
use super::disclosure;
use super::draw::{Align, Glyph, Hit, Measure, Op, Paint, Rect, Scene};
use super::keycheck::{Draft, Phase};
use super::store::{CaptureMode, VoiceEngine};
use super::theme::{Appearance, Font, Rgba, hex};

pub const WIDTH: f32 = 720.0;
pub const HEIGHT: f32 = 700.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Step {
    Welcome,
    Model,
    Share,
    Permissions,
    Voice,
    Modes,
    FirstTry,
}

impl Step {
    pub const ALL: [Step; 7] = [
        Step::Welcome,
        Step::Model,
        Step::Share,
        Step::Permissions,
        Step::Voice,
        Step::Modes,
        Step::FirstTry,
    ];

    /// Total numbered steps after Welcome (`1 of 6` .. `6 of 6`).
    pub const NUMBERED_COUNT: usize = 6;

    pub fn name(self) -> &'static str {
        match self {
            Step::Welcome => "Welcome",
            Step::Model => "Model",
            Step::Share => "What is sent",
            Step::Permissions => "Permissions",
            Step::Voice => "Voice",
            Step::Modes => "Modes",
            Step::FirstTry => "First try",
        }
    }

    /// 1..=6 for the numbered steps; None for Welcome.
    pub fn number(self) -> Option<usize> {
        let i = self as usize;
        (i > 0).then_some(i)
    }

    /// Saved between launches: stable words, not positions.
    pub fn key(self) -> &'static str {
        match self {
            Step::Welcome => "welcome",
            Step::Model => "model",
            Step::Share => "share",
            Step::Permissions => "permissions",
            Step::Voice => "voice",
            Step::Modes => "modes",
            Step::FirstTry => "firstTry",
        }
    }

    /// Parses current keys and legacy 3-step keys (`agent` -> `Model`, `practice` -> `FirstTry`).
    pub fn from_key(k: &str) -> Option<Step> {
        match k {
            "agent" => Some(Step::Model),
            "practice" => Some(Step::FirstTry),
            _ => Step::ALL.into_iter().find(|s| s.key() == k),
        }
    }

    /// Skip never moves past a gate.
    pub fn is_gate(self) -> bool {
        self == Step::Share || self == Step::Permissions
    }

    fn next(self) -> Option<Step> {
        Step::ALL.get(self as usize + 1).copied()
    }

    fn previous(self) -> Option<Step> {
        (self as usize).checked_sub(1).map(|i| Step::ALL[i])
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flow {
    pub step: Step,
    seen: Vec<Step>,
    pub finished: bool,
}

impl Default for Flow {
    fn default() -> Self {
        Flow {
            step: Step::Welcome,
            seen: vec![Step::Welcome],
            finished: false,
        }
    }
}

impl Flow {
    pub fn seen(&self, s: Step) -> bool {
        self.seen.contains(&s)
    }

    pub fn can_go_back(&self) -> bool {
        self.step != Step::Welcome && !self.finished
    }

    /// Skip is offered on every step except Welcome, gates (`Share`,
    /// `Permissions`), and `FirstTry` (Done already finishes).
    pub fn can_skip(&self) -> bool {
        !self.step.is_gate() && !matches!(self.step, Step::Welcome | Step::FirstTry) && !self.finished
    }

    /// `consent`: the accepted disclosure covers everyone who would receive data.
    pub fn can_continue(&self, consent: bool) -> bool {
        !self.finished
            && match self.step {
                Step::Share => consent,
                Step::FirstTry => self.can_finish(consent),
                _ => true,
            }
    }

    /// May anything be sent (a frame, audio, a request to the model)? Only
    /// after the disclosure was shown and accepted for everyone.
    pub fn may_send(&self, consent: bool) -> bool {
        consent && self.seen(Step::Share) && self.step > Step::Share
    }

    /// Done needs the consent and the permissions page shown.
    pub fn can_finish(&self, consent: bool) -> bool {
        consent && self.seen(Step::Share) && self.seen(Step::Permissions)
    }

    pub fn can_enter(&self, s: Step, consent: bool) -> bool {
        s <= Step::Share || (consent && self.seen(Step::Share))
    }

    fn go(&mut self, s: Step) {
        self.step = s;
        if !self.seen.contains(&s) {
            self.seen.push(s);
        }
    }

    /// Continue; on the last page it finishes. False when refused.
    pub fn next(&mut self, consent: bool) -> bool {
        if !self.can_continue(consent) {
            return false;
        }
        let Some(n) = self.step.next() else {
            self.finished = true;
            return true;
        };
        if !self.can_enter(n, consent) {
            return false;
        }
        self.go(n);
        true
    }

    pub fn back(&mut self) -> bool {
        match self.step.previous().filter(|_| self.can_go_back()) {
            Some(p) => {
                self.go(p);
                true
            }
            None => false,
        }
    }

    /// Where Skip goes: the next gate, else `FirstTry`. Never past a gate.
    pub fn skip_target(&self) -> Option<Step> {
        if !self.can_skip() {
            return None;
        }
        Step::ALL
            .into_iter()
            .find(|s| *s > self.step && s.is_gate())
            .or(Some(Step::FirstTry))
    }

    pub fn skip(&mut self, consent: bool) -> bool {
        match self.skip_target().filter(|t| self.can_enter(*t, consent)) {
            Some(t) => {
                self.go(t);
                true
            }
            None => false,
        }
    }

    /// Where a first run left off, reached through the same moves and gates
    /// as by hand: without the consent it stops at the disclosure.
    pub fn resume(saved: Option<&str>, consent: bool) -> Flow {
        let mut f = Flow::default();
        if let Some(target) = saved.and_then(Step::from_key) {
            while f.step < target && f.next(consent) {}
        }
        f
    }

    /// Walk straight to `step` with consent given (tests & previews).
    pub fn walked(to: Step) -> Flow {
        let mut f = Flow::default();
        while f.step < to && f.next(true) {}
        f
    }
}

/// The four top-level model categories on step 1 (matching Screenshot 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKind {
    ChatGpt,
    OpenAi,
    Other,
    Local,
    Demo,
}

/// Providers under the "Other providers" card.
pub const OTHER_PROVIDERS: [&str; 5] = ["OpenRouter", "Anthropic", "Gemini", "DeepSeek", brain::CUSTOM_PROVIDER];

pub fn model_kind(provider: &str) -> ModelKind {
    if provider.eq_ignore_ascii_case(brain::CHATGPT_PROVIDER) {
        ModelKind::ChatGpt
    } else if provider.eq_ignore_ascii_case("OpenAI") {
        ModelKind::OpenAi
    } else if provider.eq_ignore_ascii_case("Local") {
        ModelKind::Local
    } else if provider.eq_ignore_ascii_case("Demo") {
        ModelKind::Demo
    } else {
        ModelKind::Other
    }
}

/// The scripted first try: Background mode on a practice directory drawn
/// in the window. No model, no capture, no input is sent anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Guide {
    #[default]
    Idle,
    Asked,
    ClickField,
    Typing,
    PressSearch,
    Done,
}

impl Guide {
    pub const SCRIPT: [Guide; 5] = [
        Guide::Asked,
        Guide::ClickField,
        Guide::Typing,
        Guide::PressSearch,
        Guide::Done,
    ];

    pub fn running(self) -> bool {
        !matches!(self, Guide::Idle | Guide::Done)
    }

    pub fn caption(self) -> &'static str {
        match self {
            Guide::Idle => "Watch it search a practice app.",
            Guide::Asked => "You said: search the directory for Jev.",
            Guide::ClickField => "Clicking the search field",
            Guide::Typing => "Typing Jev",
            Guide::PressSearch => "Pressing Search",
            Guide::Done => "Done. Your pointer never moved.",
        }
    }

    /// The phase `t` seconds after Show me (1.1 s each, as on macOS).
    pub fn at(t: f64) -> Guide {
        if t < 0.0 {
            return Guide::Idle;
        }
        let i = (t / 1.1) as usize;
        Guide::SCRIPT[i.min(Guide::SCRIPT.len() - 1)]
    }
}

/// The practice dry run on your own screen.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Demo {
    #[default]
    Idle,
    Running,
    Done {
        planned: usize,
    },
    Failed(String),
}

pub const INSTANT_DEMO: &str = "scroll down";
pub const DRY_RUN_TEXT: &str =
    "Find the most obvious button on screen and say what it does. Dry run: do not change anything.";

/// The first-run colours (every text pair at least WCAG AA, matching macOS `OnboardingStyle.swift`).
#[derive(Debug, Clone, Copy)]
pub struct Ob {
    pub ink: Rgba,
    pub ink2: Rgba,
    pub surface: Rgba,
    pub card: Rgba,
    pub card_on: Rgba,
    pub action: Rgba,
    pub action_text: Rgba,
    pub accent_text: Rgba,
    pub ok: Rgba,
    pub line: Rgba,
    pub hero_ink: Rgba,
    pub sky: [Rgba; 4],
}

impl Ob {
    pub fn new(a: Appearance) -> Ob {
        let dark = a == Appearance::Dark;
        let c = |l: u32, d: u32| hex(if dark { d } else { l }, 1.0);
        Ob {
            ink: c(0x15171C, 0xF3F4F7),
            ink2: c(0x50555F, 0xB4B9C4),
            surface: c(0xFFFFFF, 0x17191F),
            card: c(0xF6F7F9, 0x22252D),
            card_on: c(0xFFF3EE, 0x3A2620),
            action: hex(0xC93C12, 1.0),
            action_text: Rgba::WHITE,
            accent_text: c(0xB33A10, 0xFF9A78),
            ok: c(0x137A50, 0x4FD39A),
            line: c(0xD5D8DE, 0x3A3E48),
            hero_ink: c(0x15171C, 0xFFFFFF),
            sky: if dark {
                [
                    hex(0x121A33, 1.0),
                    hex(0x1E2747, 1.0),
                    hex(0x3B2E4A, 1.0),
                    hex(0x5A3542, 1.0),
                ]
            } else {
                [
                    hex(0xA9C6F2, 1.0),
                    hex(0xD3DCEF, 1.0),
                    hex(0xF8D9C2, 1.0),
                    hex(0xF6BE9E, 1.0),
                ]
            },
        }
    }
}

/// Everything a page shows.
pub struct Setup<'a> {
    pub flow: &'a Flow,
    pub provider: &'a str,
    pub model: &'a str,
    pub custom_model_url: &'a str,
    pub custom_model_alias: &'a str,
    pub custom_allow_http: bool,
    pub custom_url_error: Option<&'a str>,
    pub key_saved: &'a dyn Fn(&str) -> bool,
    pub chatgpt_sign_in: ChatGptSignIn,
    pub local_base_url: Option<&'a str>,
    /// Who receives data with the selected model.
    pub recipients: &'a [String],
    pub disclosure: &'a str,
    pub disclosure_new: Option<&'a str>,
    pub consent: bool,
    pub capture_mode: CaptureMode,
    pub private_app: &'a str,
    pub sending_text: &'a str,
    pub draft: &'a Draft,
    /// Acting in apps, screen capture, microphone (`PERMISSIONS` order).
    pub grants: [bool; 3],
    pub check: Phase,
    pub mode: Mode,
    pub confirm_risky: bool,
    pub voice_local: bool,
    pub voice_on: bool,
    pub voice_engine: VoiceEngine,
    pub talk_hotkey: &'a str,
    pub open_at_sign_in: bool,
    pub memory_enabled: bool,
    pub hotkey: &'a str,
    pub hotkey_note: Option<&'a str>,
    pub guide: Guide,
    pub demo: &'a Demo,
    pub demo_note: Option<&'a str>,
    pub clock: f64,
    pub hover: Option<Hit>,
    pub scroll: f32,
    /// The window's height (shorter screens scroll the middle).
    pub height: f32,
}

impl Setup<'_> {
    fn chosen(&self) -> brain::Provider {
        brain::provider(self.provider)
    }

    fn has_key(&self) -> bool {
        let p = self.chosen();
        if p.vendor == "chatgpt" {
            return self.chatgpt_sign_in.usable();
        }
        if p.vendor == "openai-compatible" {
            return !self.custom_model_url.trim().is_empty() && !self.model.trim().is_empty();
        }
        p.key_account.is_none_or(|a| (self.key_saved)(a))
    }

    fn data_line(&self, provider: &str) -> String {
        let model = if provider.eq_ignore_ascii_case(self.provider) {
            self.model
        } else {
            brain::provider(provider).default_model
        };
        let (custom_url, custom_alias) = if brain::is_custom_provider(provider) {
            let valid_url = self.custom_url_error.is_none()
                && brain::validate_custom_model_url(self.custom_model_url, self.custom_allow_http)
                    .is_ok_and(|u| !u.is_empty());
            if !valid_url {
                return "Set an API URL to see where data goes".into();
            }
            (
                Some(self.custom_model_url),
                (!self.custom_model_alias.trim().is_empty()).then_some(self.custom_model_alias),
            )
        } else {
            (None, None)
        };
        let r = disclosure::recipients_with_custom(
            provider,
            model,
            None,
            (self.key_saved)("OPENAI_API_KEY"),
            self.local_base_url,
            custom_url,
            custom_alias,
            self.voice_local,
            None,
        );
        disclosure::data_line(&r)
    }

    pub fn primary_title(&self) -> &'static str {
        match self.flow.step {
            Step::Welcome => "Get started",
            Step::Share => "I understand",
            Step::FirstTry => "Done",
            _ => "Continue",
        }
    }

    pub fn primary_enabled(&self) -> bool {
        match self.flow.step {
            Step::Share => !(self.capture_mode == CaptureMode::App && self.private_app.trim().is_empty()),
            Step::FirstTry => self.flow.can_finish(self.consent),
            _ => true,
        }
    }

    pub fn demo_line(&self) -> Option<String> {
        match self.demo {
            Demo::Idle => None,
            Demo::Running => Some(self.demo_note.unwrap_or("Planning on your screen").to_string()),
            Demo::Done { planned } => Some(if self.demo_note == Some("instant") {
                "Ran instantly. Dry run, nothing moved.".into()
            } else {
                format!(
                    "Planned {planned} step{}. Nothing was clicked.",
                    if *planned == 1 { "" } else { "s" }
                )
            }),
            Demo::Failed(why) => Some(why.clone()),
        }
    }

    pub fn real_demo(&self) -> bool {
        self.has_key() && !self.chosen().scripted()
    }
}

/// One row of the permissions page.
pub struct Permission {
    pub glyph: Glyph,
    pub name: &'static str,
    pub why: &'static str,
    pub word: &'static str,
    /// The Windows Settings page that controls it (`ms-settings:`), if any.
    pub settings: Option<&'static str>,
}

pub const PERMISSIONS: [Permission; 3] = [
    Permission {
        glyph: Glyph::Hand,
        name: "Accessibility",
        why: "Press buttons and type for you. Stops the moment you touch the mouse.",
        word: "Act",
        settings: None,
    },
    Permission {
        glyph: Glyph::Screen,
        name: "Screen Recording",
        why: "See your screen, so it knows where to click.",
        word: "See",
        settings: Some("ms-settings:privacy-graphicscaptureprogrammatic"),
    },
    Permission {
        glyph: Glyph::Mic,
        name: "Microphone",
        why: "Hear you while you hold the talk keys.",
        word: "Hear",
        settings: Some("ms-settings:privacy-microphone"),
    },
];

fn copy(u: &Setup) -> (&'static str, &'static str) {
    match u.flow.step {
        Step::Welcome => ("Freefall", ""),
        Step::Model => (
            "Pick your model",
            "It plans every step. Each option says who gets your data.",
        ),
        Step::Share => ("What is sent, and to whom", "Nothing leaves your PC until you agree."),
        Step::Permissions => (
            "Let Freefall see, hear and act",
            "Each one opens the right page in Windows Settings.",
        ),
        Step::Voice => (
            "Talk to it",
            "Answers appear written on screen. Speaking them is up to you.",
        ),
        Step::Modes => (
            "How it works with you",
            "Background is the default. You can stop it any time.",
        ),
        Step::FirstTry => (
            "Try it safely",
            "A practice app, right here. Nothing on your PC is touched.",
        ),
    }
}

fn hero_height(step: Step) -> f32 {
    match step {
        Step::Welcome => 0.0,
        Step::Model => 124.0,
        _ => 168.0,
    }
}

const WELCOME_TITLE: Font = Font::ui(52.0, 700);
const WELCOME_SUB: Font = Font::ui(20.0, 500);
const TITLE: Font = Font::ui(30.0, 700);
const SUBTITLE: Font = Font::ui(15.0, 400);
const BODY_MEDIUM: Font = Font::ui(13.0, 500);
const BODY_SEMI: Font = Font::ui(13.0, 600);
const BODY_BOLD: Font = Font::ui(13.0, 700);
const CALLOUT: Font = Font::ui(12.0, 400);
const CALLOUT_SEMI: Font = Font::ui(12.0, 600);
const TITLE3: Font = Font::ui(15.0, 500);
const TITLE3_SEMI: Font = Font::ui(15.0, 600);
const MONO_SMALL: Font = Font {
    size: 12.0,
    weight: 400,
    mono: true,
};

/// Lay out the page `u.flow.step`. Returns the scene and max scroll distance.
pub fn layout(u: &Setup, o: Ob, ms: &dyn Measure) -> (Scene, f32) {
    let height = u.height.max(460.0);
    let mut pen = Pen {
        s: Scene {
            width: WIDTH,
            height,
            ..Scene::default()
        },
        o,
        ms,
        hover: u.hover,
    };
    if u.flow.step == Step::Welcome {
        pages::welcome_page(&mut pen, u, height);
        return (pen.s, 0.0);
    }
    pen.s.fill(Rect::new(0.0, 0.0, WIDTH, height), 0.0, o.surface);
    let hero_h = hero_height(u.flow.step);
    let band = Rect::new(0.0, 0.0, WIDTH, hero_h);
    pen.s.push(Op::RoundRect {
        rect: band,
        radius: 0.0,
        fill: Some(Paint::Stops(o.sky)),
        stroke: None,
    });
    pen.s.push(Op::Clip(Some(band)));
    match u.flow.step {
        Step::Model => art::model_art(&mut pen, band, u.provider, u.custom_model_alias),
        Step::Share => {
            let private = (u.capture_mode == CaptureMode::App).then(|| {
                if u.private_app.trim().is_empty() {
                    "One app"
                } else {
                    u.private_app.trim()
                }
            });
            art::share_art(&mut pen, band, u.recipients, private);
        }
        Step::Permissions => art::permissions_art(&mut pen, band, u.grants),
        Step::Voice => art::voice_art(&mut pen, band),
        Step::Modes => art::modes_art(&mut pen, band),
        Step::FirstTry => art::practice_stage(&mut pen, band, u.guide),
        Step::Welcome => {}
    }
    pen.s.push(Op::Clip(None));

    // 6-segment progress indicator right below the hero band.
    let prog_bottom = progress_bar(&mut pen, u.flow.step, hero_h + 16.0);

    let footer_h = 66.0;
    let view = Rect::new(0.0, prog_bottom + 4.0, WIDTH, height - footer_h - (prog_bottom + 4.0));
    let first_hit = pen.s.hits.len();
    let first_input = pen.s.inputs.len();
    pen.s.push(Op::Clip(Some(view)));
    let x = 40.0;
    let w = WIDTH - 80.0;
    let mut y = view.y + 8.0 - u.scroll;
    let (title, subtitle) = copy(u);
    y = pen.para(x, y, w, title, TITLE, o.ink) + 6.0;
    y = pen.para(x, y, w, subtitle, SUBTITLE, o.ink2) + 16.0;
    y = match u.flow.step {
        Step::Model => pages::model_page(&mut pen, u, x, y, w),
        Step::Share => pages::share_page(&mut pen, u, x, y, w),
        Step::Permissions => pages::permissions_page(&mut pen, u, x, y, w),
        Step::Voice => pages::voice_page(&mut pen, u, x, y, w),
        Step::Modes => pages::modes_page(&mut pen, u, x, y, w),
        Step::FirstTry => pages::first_try_page(&mut pen, u, x, y, w),
        Step::Welcome => y,
    } + 12.0;
    pen.s.push(Op::Clip(None));
    let content = y + u.scroll - view.y;
    let max_scroll = (content - view.h).max(0.0);
    // Nothing outside the visible scrollable middle can be clicked or typed into.
    let mut i = first_hit;
    while i < pen.s.hits.len() {
        let r = pen.s.hits[i].0;
        if r.bottom() <= view.y || r.y >= view.bottom() {
            pen.s.hits.remove(i);
        } else {
            i += 1;
        }
    }
    let mut i = first_input;
    while i < pen.s.inputs.len() {
        let r = pen.s.inputs[i].rect;
        if r.y < view.y || r.bottom() > view.bottom() {
            pen.s.inputs.remove(i);
        } else {
            i += 1;
        }
    }
    footer(&mut pen, u, height - footer_h);
    (pen.s, max_scroll)
}

// ---- Progress bar (6 segments + "N of 6  ·  Name") ----

fn progress_bar(pen: &mut Pen, step: Step, y: f32) -> f32 {
    let o = pen.o;
    let mut x = 40.0;
    let current = step.number().unwrap_or(1);
    for n in 1..=Step::NUMBERED_COUNT {
        let w = if n == current { 28.0 } else { 14.0 };
        let fill = if n <= current { o.action } else { o.line };
        pen.s.fill(Rect::new(x, y + 6.0, w, 5.0), 2.5, fill);
        x += w + 5.0;
    }
    let label = format!("{current} of {}  \u{b7}  {}", Step::NUMBERED_COUNT, step.name());
    pen.s.text(
        Rect::new(x + 7.0, y, WIDTH - x - 47.0, 17.0),
        label,
        CALLOUT_SEMI,
        o.ink2,
        Align::Leading,
    );
    y + 17.0
}

fn footer(pen: &mut Pen, u: &Setup, top: f32) {
    let o = pen.o;
    pen.s.hline(top, 0.0, WIDTH, o.line);
    let cy = top + 33.0;
    if u.flow.can_go_back() {
        let r = pen.text_button(40.0, cy, "   Back", false, Hit::Back, true);
        let c = if pen.hovered(Hit::Back) { o.ink } else { o.ink2 };
        pen.s.glyph(Glyph::ChevronLeft, r.x + 8.0, cy, 9.0, c);
    }
    let mut right = WIDTH - 40.0;
    let p = pen.primary(right, cy, u.primary_title(), u.primary_enabled());
    right = p.x - 14.0;
    if u.flow.can_skip() {
        let w = pen.width("Skip", BODY_MEDIUM) + 8.0;
        let r = pen.text_button(right - w, cy, "Skip", false, Hit::Skip, true);
        right = r.x - 14.0;
    }
    let note = match u.flow.step {
        Step::Permissions => Some(format!("{} of 3 allowed", u.grants.iter().filter(|g| **g).count())),
        Step::FirstTry if !u.flow.can_finish(u.consent) => Some("Agree to what is sent first".to_string()),
        _ => None,
    };
    if let Some(t) = note {
        let w = pen.width(&t, Font::ui(12.0, 500));
        pen.s.text(
            Rect::new(right - w, cy - 10.0, w, 20.0),
            t,
            Font::ui(12.0, 500),
            o.ink2,
            Align::Trailing,
        );
    }
}
