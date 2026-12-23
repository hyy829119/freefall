//! A display list: what a window shows, as plain data. The layouts
//! ([`super::popover`], [`super::companion`]) build it on any OS and the
//! tests read it; the Windows renderer (`win::gui::render`) draws it with
//! Direct2D and DirectWrite.

use super::theme::{BuddyState, Font, Rgba, ThemeMode};

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn mid_y(&self) -> f32 {
        self.y + self.h / 2.0
    }
    pub fn mid_x(&self) -> f32 {
        self.x + self.w / 2.0
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
    pub fn inset(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(
            self.x + dx,
            self.y + dy,
            (self.w - 2.0 * dx).max(0.0),
            (self.h - 2.0 * dy).max(0.0),
        )
    }
    pub fn offset(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Paint {
    Solid(Rgba),
    /// Top to bottom.
    Vertical(Rgba, Rgba),
    /// Top to bottom through four evenly spaced colours (the first-run sky).
    Stops([Rgba; 4]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Leading,
    Center,
    Trailing,
}

/// Small line icons, drawn as paths (the SF Symbols the Mac app uses).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyph {
    Gear,
    Mic,
    Check,
    Cross,
    Warning,
    /// A rounded square: stop.
    Square,
    Pause,
    Exclaim,
    Keyboard,
    /// A right-pointing triangle.
    Play,
    ChevronLeft,
    /// Up and down chevrons: a popup menu.
    Updown,
    /// A raised hand: asking first.
    Hand,
    /// A monitor: the screen.
    Screen,
    /// Speech bubbles: ChatGPT plan.
    Chat,
    /// API key icon.
    Key,
    /// 2x2 grid: Other providers.
    Grid,
    /// Company / building icon on Share chips.
    Building,
    /// Sparkles: Background mode.
    Sparkle,
    /// Speaker waves: spoken replies test.
    Speaker,
    /// Shield: Safety tab.
    Shield,
    /// Lock: Privacy tab.
    Lock,
    /// CPU chip: Models tab.
    Cpu,
    /// Download arrow: updates.
    ArrowDown,
    /// Dashed circle: ungranted permission badge.
    DashedCircle,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    RoundRect {
        rect: Rect,
        radius: f32,
        fill: Option<Paint>,
        stroke: Option<(Rgba, f32)>,
    },
    Ellipse {
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        fill: Option<Rgba>,
        stroke: Option<(Rgba, f32)>,
    },
    Line {
        from: (f32, f32),
        to: (f32, f32),
        color: Rgba,
        width: f32,
    },
    /// Single-line text is cut with an ellipsis; wrapped text breaks at words.
    Text {
        rect: Rect,
        text: String,
        font: Font,
        color: Rgba,
        align: Align,
        wrap: bool,
    },
    Glyph {
        glyph: Glyph,
        cx: f32,
        cy: f32,
        size: f32,
        color: Rgba,
    },
    /// The Drop, `size` wide with its box at (x, y): body gradient, white
    /// rim, highlight and the state's inner glyph.
    Drop {
        x: f32,
        y: f32,
        size: f32,
        state: BuddyState,
        /// 0..1: the thinking shimmer's position.
        shimmer: Option<f32>,
    },
    /// Soft ambient glow and geometry-matched contact shadow beneath the Drop.
    DropAura {
        x: f32,
        y: f32,
        size: f32,
        color: Rgba,
        blur: f32,
        dy: f32,
    },
    /// Clip what follows to a rectangle (Some) until the matching None.
    Clip(Option<Rect>),
    /// A soft shadow under a rounded rectangle.
    Shadow {
        rect: Rect,
        radius: f32,
        color: Rgba,
        blur: f32,
        dy: f32,
    },
}

/// Where a click goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    Settings,
    Retry,
    Allow,
    Mic,
    Mode(freefall_client_core::protocol::Mode),
    CopyAnswer,
    DismissAnswer,
    DismissNotice,
    Stop,
    History,
    Quit,
    /// The ask field (its native edit control sits on top).
    Field,
    // History window
    Select(usize),
    Replay,
    CopyLog,
    // Settings window
    Tab(usize),
    Toggle(Setting),
    OpenData,
    ClearHistory,
    // The model offer in the popover
    UseOffer,
    OtherModels,
    /// Popover & Companion additions
    InsertAnswer,
    LiveToggle,
    DownloadUpdate,
    DismissUpdate,
    RestartAsAdmin,
    DismissUipiNotice,
    ConfirmApprove,
    ConfirmCancel,
    ConfirmBody,
    /// Top-center floating control bar
    TopBarOpen,
    TopBarMic,
    TopBarSwitchDisplay,
    TopBarCycleMode,
    TopBarToggleCollapse,
    // Settings tabs & controls
    PickProvider,
    PickKeyAccount,
    SaveKey,
    ReplaceKey,
    CancelKeyReplace,
    RemoveKey,
    RunOnboarding,
    /// Settings > General: the interface language popup.
    PickLanguage,
    /// Settings > General: theme mode segment (Light / Dark / Follow system).
    ThemeMode(ThemeMode),
    /// Settings > General: local file search engine popup.
    PickFileSearch,
    /// Settings > General: full-screen target display selector.
    PickCaptureDisplay,
    /// Settings > General: open or seed allowlisted local actions (`@ff`).
    OpenLocalActions,
    AddStarterActions,
    Speed(u8),
    CursorSpeed(u8),
    PointerTolerance(u8),
    CountdownStep(i8),
    /// Settings > Voice
    PickMicrophone,
    MicTestToggle,
    MicTestUseVocab,
    AddVocab,
    RemoveVocab(usize),
    PickVoiceLanguage,
    PickLiveProvider,
    SaveLiveKey,
    ReplaceLiveKey,
    CancelLiveKeyReplace,
    RemoveLiveKey,
    ResetLiveCustom,
    PickVoiceSttProvider,
    SaveVoiceSttKey,
    ReplaceVoiceSttKey,
    CancelVoiceSttKeyReplace,
    RemoveVoiceSttKey,
    ResetVoiceStt,
    PickVoiceEngine,
    PickVoiceName,
    VoiceRate(u8),
    TestVoice,
    DownloadSpeechModel(usize),
    ImportSpeechModel(usize),
    UseSpeechModel(usize),
    UseCloudSpeech,
    CancelSpeechDownload,
    RemoveSpeechModel(usize),
    SetupQwenAsrRuntime,
    /// Settings > Models: reasoning effort popup & optional local grounding models.
    PickReasoningEffort,
    DisableGroundingModel,
    DownloadGroundingModel(usize),
    ImportGroundingModel(usize),
    UseGroundingModel(usize),
    CancelGroundingDownload,
    RemoveGroundingModel(usize),
    SetupLlamaRuntime,
    /// Settings > Shortcuts
    RecordShortcut(u8),
    ClearShortcut(u8),
    RestoreTalkShortcut,
    /// Settings > Privacy
    CaptureScope(bool),
    PickPrivateApp,
    ClearMemory,
    PickNoteApp,
    AddAppNote,
    RemoveAppNote(usize),
    /// Settings > About / Updates / Diagnostics
    CheckUpdates,
    RunDoctor,
    ExportDiagnostics,
    /// The first-run permissions page: open Windows Settings for row n.
    OpenPermission(usize),
    /// A text field's frame (its native edit control sits on top).
    Input(FieldId),
    // The first-run window
    ModelCard(usize),
    CheckChatGpt,
    Provider(usize),
    UseDemo,
    CheckKey,
    SaveUnchecked,
    VoiceLocal(bool),
    VoiceEngine(bool),
    Back,
    Skip,
    Primary,
    ShowMe,
    TryDryRun,
}

/// The text fields in Settings and the first-run window. Each is a native
/// edit control placed on its frame in the scene.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldId {
    BrainUrl,
    Model,
    Key,
    AppNote,
    HistorySearch,
    VoiceSttUrl,
    VoiceSttModel,
    VoiceSttKey,
    LiveUrl,
    LiveModel,
    LiveKey,
    CustomModelUrl,
    CustomModelAlias,
    VocabSpoken,
    VocabTarget,
}

/// Where a native text field goes, and what it starts with.
#[derive(Debug, Clone, PartialEq)]
pub struct Input {
    pub id: FieldId,
    /// The field's frame; the edit control sits inside it.
    pub rect: Rect,
    /// Shown as dots (an API key).
    pub secret: bool,
    pub mono: bool,
    pub placeholder: String,
    /// The text it holds when it is made, or when the app changed it.
    pub value: String,
}

/// A switch in Settings or Onboarding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    Companion,
    TopBar,
    FollowPointer,
    SmoothPointer,
    OpenAtSignIn,
    StartBrain,
    DriveConsent,
    InterruptOnInput,
    ConfirmRisky,
    DrawingOn,
    DrawingsVisible,
    ActionFeedback,
    LetModelSeeFreefall,
    Memory,
    PrivateMode,
    VoiceLocal,
    LocalLiveVoice,
    WakeWordEnabled,
    ShareSystemAudio,
    VoiceOn,
    UpdateDaily,
    AutoReconnectBrain,
    CustomAllowHttp,
    VoiceSttAllowHttp,
    LiveAllowHttp,
    EchoCancel,
    OcrAssist,
    AdaptiveReasoning,
    GroundingRefine,
}

/// Text sizes, from DirectWrite on Windows and an estimate in tests.
pub trait Measure {
    /// Width of `text` on one line.
    fn width(&self, text: &str, font: Font) -> f32;
    /// Height of `text` wrapped to `width`.
    fn height(&self, text: &str, font: Font, width: f32) -> f32;
}

/// For tests and headless layout: every character is 0.55 em wide and a
/// line is 1.3 em high.
pub struct Estimate;

impl Measure for Estimate {
    fn width(&self, text: &str, font: Font) -> f32 {
        text.chars().count() as f32 * font.size * 0.55
    }
    fn height(&self, text: &str, font: Font, width: f32) -> f32 {
        let per_line = (width / (font.size * 0.55)).floor().max(1.0) as usize;
        let mut lines = 0;
        for para in text.split('\n') {
            lines += para.chars().count().div_ceil(per_line).max(1);
        }
        lines as f32 * font.size * 1.3
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scene {
    pub ops: Vec<Op>,
    pub hits: Vec<(Rect, Hit)>,
    pub width: f32,
    pub height: f32,
    /// Total scrollable content height when taller than `height`.
    pub content_height: f32,
    /// Where the native ask field goes, if there is one.
    pub field: Option<Rect>,
    /// The other native text fields (Settings, the first-run window).
    pub inputs: Vec<Input>,
}

impl Scene {
    pub fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        self.hits.iter().rev().find(|(r, _)| r.contains(x, y)).map(|(_, h)| *h)
    }

    /// Every string drawn, in order (for tests and accessibility names).
    pub fn texts(&self) -> Vec<&str> {
        self.ops
            .iter()
            .filter_map(|o| match o {
                Op::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    pub fn push(&mut self, op: Op) {
        self.ops.push(op);
    }

    pub fn fill(&mut self, rect: Rect, radius: f32, color: Rgba) {
        self.push(Op::RoundRect {
            rect,
            radius,
            fill: Some(Paint::Solid(color)),
            stroke: None,
        });
    }

    pub fn stroke(&mut self, rect: Rect, radius: f32, color: Rgba, width: f32) {
        self.push(Op::RoundRect {
            rect,
            radius,
            fill: None,
            stroke: Some((color, width)),
        });
    }

    /// Circular arc drawn as smooth segments (angles in radians, 0 at +X, clockwise).
    #[allow(clippy::too_many_arguments)]
    pub fn arc(&mut self, cx: f32, cy: f32, r: f32, start: f32, sweep: f32, color: Rgba, width: f32) {
        let steps = ((sweep.abs() / (std::f32::consts::TAU / 36.0)).ceil() as usize).clamp(4, 48);
        if sweep.abs() < 1e-4 {
            return;
        }
        let mut prev = (cx + r * start.cos(), cy + r * start.sin());
        for i in 1..=steps {
            let a = start + sweep * (i as f32 / steps as f32);
            let next = (cx + r * a.cos(), cy + r * a.sin());
            self.push(Op::Line {
                from: prev,
                to: next,
                color,
                width,
            });
            prev = next;
        }
    }

    pub fn circle(&mut self, cx: f32, cy: f32, r: f32, fill: Option<Rgba>, stroke: Option<(Rgba, f32)>) {
        self.push(Op::Ellipse {
            cx,
            cy,
            rx: r,
            ry: r,
            fill,
            stroke,
        });
    }

    pub fn text(&mut self, rect: Rect, text: impl Into<String>, font: Font, color: Rgba, align: Align) {
        self.push(Op::Text {
            rect,
            text: text.into(),
            font,
            color,
            align,
            wrap: false,
        });
    }

    pub fn wrapped(&mut self, rect: Rect, text: impl Into<String>, font: Font, color: Rgba) {
        self.push(Op::Text {
            rect,
            text: text.into(),
            font,
            color,
            align: Align::Leading,
            wrap: true,
        });
    }

    pub fn glyph(&mut self, glyph: Glyph, cx: f32, cy: f32, size: f32, color: Rgba) {
        self.push(Op::Glyph {
            glyph,
            cx,
            cy,
            size,
            color,
        });
    }

    pub fn hline(&mut self, y: f32, x0: f32, x1: f32, color: Rgba) {
        self.push(Op::Line {
            from: (x0, y),
            to: (x1, y),
            color,
            width: 1.0,
        });
    }

    pub fn hit_area(&mut self, rect: Rect, hit: Hit) {
        self.hits.push((rect, hit));
    }
}

/// The Drop's outline in a 28-unit box: a circle (r 9, centre 16,16) with
/// a tangent point at (3, 3), the hotspot. Points for the renderer's path:
/// the tip, the tangent where the arc starts, the arc's centre and radius,
/// and the tangent where it ends.
pub struct DropOutline {
    pub tip: (f32, f32),
    pub arc_start: (f32, f32),
    pub center: (f32, f32),
    pub radius: f32,
    pub arc_end: (f32, f32),
}

/// Exact analytical tangent coordinates from tip `(3, 3)` to circle `(16, 16, r = 9)`:
/// solving `dx^2 + dy^2 = 81` and `(dx + 13) * dx + (dy + 13) * dy = 0` gives
/// `16 + (-81 ± 9 * sqrt(257)) / 26`, ensuring mathematically G1-continuous
/// line-to-arc joins at any DPI or hero scale.
const DROP_TANGENT_FAR: f32 = 18.433_884;
const DROP_TANGENT_NEAR: f32 = 7.335_347;

pub fn drop_outline(x: f32, y: f32, size: f32) -> DropOutline {
    let k = size / 28.0;
    let p = |px: f32, py: f32| (x + px * k, y + py * k);
    DropOutline {
        tip: p(3.0, 3.0),
        arc_start: p(DROP_TANGENT_FAR, DROP_TANGENT_NEAR),
        center: p(16.0, 16.0),
        radius: 9.0 * k,
        arc_end: p(DROP_TANGENT_NEAR, DROP_TANGENT_FAR),
    }
}

/// One layer of a multi-pass soft shadow: how much to expand the shape (`grow`,
/// in DIPs) and the exact per-pass opacity (`alpha`) to paint it with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShadowLayer {
    pub grow: f32,
    pub alpha: f32,
}

/// Compute outermost-to-innermost feathered shadow layers whose quadratic falloff
/// tapers imperceptibly to zero at the outer halo while compositing to exact
/// `base_alpha` at the core.
pub fn shadow_layers(blur: f32, base_alpha: f32) -> Vec<ShadowLayer> {
    let base_alpha = base_alpha.clamp(0.0, 0.999);
    if !blur.is_finite() || blur <= 0.0 || base_alpha <= 0.0 {
        return Vec::new();
    }
    let steps: usize = if blur >= 5.0 { 8 } else { 6 };
    let weights: Vec<f32> = (1..=steps)
        .map(|i| {
            let t = (i - 1) as f32 / steps as f32;
            (1.0 - t) * (1.0 - t)
        })
        .collect();
    let total: f32 = weights.iter().sum();
    let remain = 1.0 - base_alpha;
    (1..=steps)
        .rev()
        .map(|i| {
            let grow = blur * i as f32 / steps as f32;
            let w = weights[i - 1] / total;
            let alpha = 1.0 - remain.powf(w);
            ShadowLayer { grow, alpha }
        })
        .collect()
}

/// Linearly blend two colours (channel-wise, straight sRGB).
pub fn mix_rgba(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    let u = 1.0 - t;
    Rgba {
        r: a.r * u + b.r * t,
        g: a.g * u + b.g * t,
        b: a.b * u + b.b * t,
        a: a.a * u + b.a * t,
    }
}

/// Opaque, luminous three-stop body gradient for the Drop. Avoids translucent
/// alpha at the tip so Waiting/Paused/Error states stay bright and solid on dark
/// wallpapers as well as light ones.
pub fn drop_body_stops(state: BuddyState, p: &super::theme::Palette) -> [Rgba; 3] {
    match state {
        BuddyState::Waiting | BuddyState::Paused => [mix_rgba(p.hold, Rgba::WHITE, 0.30), p.hold, p.hold_deep],
        BuddyState::Error => [
            mix_rgba(p.cutaway, Rgba::WHITE, 0.28),
            p.cutaway,
            mix_rgba(p.cutaway, Rgba::BLACK, 0.22),
        ],
        _ => p.body(state),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_hit_area_wins() {
        let mut s = Scene::default();
        s.hit_area(Rect::new(0.0, 0.0, 100.0, 100.0), Hit::Field);
        s.hit_area(Rect::new(10.0, 10.0, 10.0, 10.0), Hit::Mic);
        assert_eq!(s.hit(15.0, 15.0), Some(Hit::Mic));
        assert_eq!(s.hit(50.0, 50.0), Some(Hit::Field));
        assert_eq!(s.hit(150.0, 50.0), None);
    }

    #[test]
    fn the_drop_tangents_sit_on_its_circle() {
        let d = drop_outline(0.0, 0.0, 28.0);
        for (x, y) in [d.arc_start, d.arc_end] {
            let r = ((x - d.center.0).powi(2) + (y - d.center.1).powi(2)).sqrt();
            assert!((r - d.radius).abs() < 1e-4, "{r}");
            // G1 tangency: vector (tip -> tangent) is perpendicular to radius (center -> tangent).
            let dot = (x - d.tip.0) * (x - d.center.0) + (y - d.tip.1) * (y - d.center.1);
            assert!(dot.abs() < 1e-3, "non-tangent join: dot={dot}");
        }
        assert_eq!(d.tip, (3.0, 3.0));
    }

    #[test]
    fn shadow_layers_feather_smoothly_and_composite_to_base_alpha() {
        let layers = shadow_layers(10.0, 0.35);
        assert_eq!(layers.len(), 8);
        // Outermost halo is painted first and is very faint (no hard ring).
        assert!(layers[0].grow > layers[layers.len() - 1].grow);
        assert!(layers[0].alpha < 0.01, "outermost halo too harsh: {}", layers[0].alpha);
        // Compositing all layers yields the requested core opacity.
        let composited = 1.0 - layers.iter().fold(1.0f32, |acc, l| acc * (1.0 - l.alpha));
        assert!((composited - 0.35).abs() < 1e-4, "composited={composited}");
        assert!(shadow_layers(0.0, 0.5).is_empty());
        assert!(shadow_layers(6.0, 0.0).is_empty());
    }

    #[test]
    fn drop_body_stops_are_opaque_across_all_states() {
        for palette in [
            super::super::theme::Palette::light(),
            super::super::theme::Palette::dark(),
        ] {
            for state in [
                BuddyState::Idle,
                BuddyState::Listening,
                BuddyState::Thinking,
                BuddyState::Working,
                BuddyState::Waiting,
                BuddyState::Paused,
                BuddyState::Error,
                BuddyState::Done,
            ] {
                for stop in drop_body_stops(state, &palette) {
                    assert!(
                        (stop.a - 1.0).abs() < 1e-5,
                        "non-opaque stop for {state:?}: alpha={}",
                        stop.a
                    );
                }
            }
        }
    }
}
