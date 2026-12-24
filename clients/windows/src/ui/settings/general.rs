//! Settings > General tab layout.

use super::{Ctl, Facts, Form, Trailing};
use crate::ui::draw::{Hit, Setting};
use crate::ui::model;
use crate::ui::store::{CursorSpeed, Settings};
use crate::ui::theme::ThemeMode;

pub(super) fn layout(f: &mut Form<'_>, settings: &Settings, facts: &Facts<'_>) {
    section!(f, "Appearance", {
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
    section!(f, "Behaviour", {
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
    section!(f, "Drawing on screen", {
        f.row(
            "Let Freefall draw on my screen",
            Some("Boxes, arrows, numbered steps, notes and written answers. Esc clears them; click one to dismiss it."),
            Trailing::Switch(settings.drawing_on, Some(Setting::DrawingOn)),
        );
        let drawings_visible_note = if !settings.drawing_on && settings.drawings_visible {
            "Paused while Let Freefall draw on my screen is off."
        } else {
            "On: the drawings are in the screenshots, so the model can check where it drew. Private mode never includes them."
        };
        f.row(
            "Let the model see its drawings",
            Some(drawings_visible_note),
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
    section!(f, "Local tools", {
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
    section!(f, "Startup", {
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
    section!(f, "Language", {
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
    section!(f, "Setup", {
        f.row(
            "Onboarding",
            Some("Opens the first-run setup from the start. Your settings and consent stay."),
            Trailing::Button("Run onboarding again", Hit::RunOnboarding),
        );
    });
}
