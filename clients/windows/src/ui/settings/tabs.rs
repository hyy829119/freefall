//! Settings > Safety, Shortcuts, Privacy, and About tab layouts.

use super::{Ctl, Facts, Form, Trailing, View};
use crate::ui::draw::{Align, FieldId, Hit, Op, Rect, Setting};
use crate::ui::model::Model;
use crate::ui::store::{CaptureMode, PointerTolerance, Settings, ShortcutSpec};
use crate::ui::theme::{BuddyState, Font, Palette};

pub(super) fn layout_safety(f: &mut Form<'_>, settings: &Settings) {
    let cd = format!("{} s", settings.countdown);
    let tol_note = format!("{} Used in Drive and Dry-run.", settings.pointer_tolerance.note());
    section!(f, "Safety", {
        f.row(
            "Ask before sending, deleting, paying or entering a password",
            Some("Everything else runs without asking. Off: only payments, signatures and passwords still ask."),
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

pub(super) fn layout_shortcuts(f: &mut Form<'_>, settings: &Settings, model: &Model, facts: &Facts<'_>, v: &View) {
    let talk_spec = settings.talk_shortcut.unwrap_or(ShortcutSpec::DEFAULT_TALK);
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
        ShortcutSpec::DEFAULT_OPEN.display()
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
    section!(f, "Keys", {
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
        if talk_spec != ShortcutSpec::DEFAULT_TALK {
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

pub(super) fn layout_privacy(f: &mut Form<'_>, settings: &Settings, model: &Model, facts: &Facts<'_>, v: &View) {
    let private = settings.capture_mode == CaptureMode::App;
    let private_label = if settings.private_app.trim().is_empty() {
        "Pick an app"
    } else {
        settings.private_app.as_str()
    };
    let sending_summary = format!("{}.", model.sending_text());
    section!(f, "What leaves your PC", {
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
    section!(f, "What the model sees", {
        f.row(
            "Let the model see Freefall",
            Some("Off: the companion, pills and popover are hidden from screen capture."),
            Trailing::Switch(settings.let_model_see_freefall, Some(Setting::LetModelSeeFreefall)),
        );
    });
    section!(f, "Memory", {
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
    section!(f, "Notes for one app", {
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
    section!(f, "Permissions", {
        f.row(
            "Microphone",
            Some("Manage microphone access in Windows Privacy Settings."),
            Trailing::Button("Open Settings", Hit::OpenPermission(2)),
        );
    });
    section!(f, "On this PC", {
        f.row(
            facts.data_dir,
            Some("Settings and history."),
            Trailing::Button("Open folder", Hit::OpenData),
        );
        f.row("History", None, Trailing::Button("Clear history", Hit::ClearHistory));
    });
}

pub(super) fn layout_about(f: &mut Form<'_>, facts: &Facts<'_>, p: &Palette) {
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
    section!(f, "Diagnostics", {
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
    section!(f, "Updates", {
        f.row(
            "Check for Updates",
            facts.update_status,
            Trailing::Button("Check now", Hit::CheckUpdates),
        );
    });
    f.note("Freefall sees your screen and works in your apps when you ask. Open source, MIT licensed.");
}
