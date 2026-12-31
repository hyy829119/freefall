//! Freefall client for Windows.
//!
//! The session, protocol, safety and privacy rules come from
//! `freefall-client-core`. This crate adds the Windows backends:
//!
//! - capture: Windows.Graphics.Capture. Full screen (the default): one
//!   monitor item. Private mode (opt-in): one item per top-level window of
//!   the bound process (pid plus creation time), composited on black; no
//!   window, no frame ([`frame`], [`winlist`], `win::capture`).
//! - accessibility: UI Automation, one cache request on the target's own
//!   windows; password fields are never read ([`uia`], `win::ax`).
//! - input: UIA patterns (Invoke, Toggle, Select, Value, SetFocus) for
//!   element lines and posted window messages for raw lines in background
//!   mode, never moving the pointer ([`background`]); SendInput tagged with
//!   EVENT_TAG only in drive mode, refused while a modifier is held ([`keys`]).
//! - user monitor: low-level keyboard and mouse hooks; Esc twice stops
//!   everything, user input takes over ([`hooks`], `win::monitor`).
//!
//! Everything that decides something is OS-neutral and tested on any OS.
//! The `win` module only calls the Windows APIs and is compiled on Windows
//! (checked from a Mac with `make check-windows`).

pub mod background;
pub mod brain;
#[cfg(any(windows, test))]
mod display;
pub mod frame;
pub mod hooks;
pub mod keys;
pub mod launch;
pub mod layout;
pub mod open_target;
pub mod reuse;
pub mod staging;
pub mod ui;
pub mod uia;
pub mod winlist;

#[cfg(windows)]
pub mod win;

use freefall_client_core::fakes;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::runner::{self, Args, FAKE_TARGET, RunHooks};

use crate::frame::CaptureMode;

pub const CLIENT_NAME: &str = "freefall-windows/0.1";

/// Parse Windows-specific flags (`--capture=wgc|fallback|dxgi|gdi` or
/// `--capture VALUE`, falling back to `FREEFALL_CAPTURE`), then pass the rest
/// to the shared runner parser.
pub fn parse_windows_args(args: &[String], env_capture: Option<&str>) -> Result<(Args, CaptureMode), String> {
    let (parsed, mode, display) = parse_windows_args_with_display(args, env_capture)?;
    if display.is_some() {
        return Err("--display requires parse_windows_args_with_display".into());
    }
    Ok((parsed, mode))
}

/// Same as [`parse_windows_args`], also allowing full-screen `--display N` (#1308).
pub fn parse_windows_args_with_display(
    args: &[String],
    env_capture: Option<&str>,
) -> Result<(Args, CaptureMode, Option<u32>), String> {
    let mut cli_mode: Option<CaptureMode> = None;
    let mut forwarded = Vec::with_capacity(args.len());
    let mut it = args.iter();
    let mut end_of_opts = false;
    while let Some(arg) = it.next() {
        if end_of_opts {
            forwarded.push(arg.clone());
            continue;
        }
        if arg == "--" {
            end_of_opts = true;
            forwarded.push(arg.clone());
        } else if runner::takes_value(arg) {
            // Preserve literal values (such as `--text "--capture=gdi"`) while
            // rejecting bare Windows-only flags so a missing value never
            // swallows `--capture`, `--version`, or standalone query flags (#1264).
            forwarded.push(arg.clone());
            if let Some(val) = it.next() {
                if matches!(
                    val.as_str(),
                    "--capture" | "--version" | "--list-displays" | "--list-apps" | "--check-capture" | "--doctor"
                ) {
                    return Err(format!("{arg} needs a value"));
                }
                forwarded.push(val.clone());
            }
        } else if let Some(val) = arg.strip_prefix("--capture=") {
            if val.trim().is_empty() {
                return Err("invalid --capture value '' (expected wgc, fallback, dxgi, or gdi)".into());
            }
            cli_mode =
                Some(CaptureMode::parse(val).ok_or_else(|| {
                    format!("invalid --capture value '{val}' (expected wgc, fallback, dxgi, or gdi)")
                })?);
        } else if arg == "--capture" {
            let val = it
                .next()
                .ok_or_else(|| "--capture needs a value (wgc, fallback, dxgi, or gdi)".to_string())?;
            if val.trim().is_empty() {
                return Err("invalid --capture value '' (expected wgc, fallback, dxgi, or gdi)".into());
            }
            cli_mode =
                Some(CaptureMode::parse(val).ok_or_else(|| {
                    format!("invalid --capture value '{val}' (expected wgc, fallback, dxgi, or gdi)")
                })?);
        } else {
            forwarded.push(arg.clone());
        }
    }
    let mode = match cli_mode {
        Some(m) => m,
        None => match env_capture {
            Some(raw) if !raw.trim().is_empty() => CaptureMode::parse(raw).ok_or_else(|| {
                format!("invalid FREEFALL_CAPTURE value '{raw}' (expected wgc, fallback, dxgi, or gdi)")
            })?,
            _ => CaptureMode::Wgc,
        },
    };
    let usage = format!("{} [--capture wgc|fallback|dxgi|gdi]", runner::USAGE);
    let (parsed, display) =
        runner::parse_args_with_display(&forwarded).map_err(|e| e.replace(runner::USAGE, &usage))?;
    Ok((parsed, mode, display))
}

/// Shown before the first frame: what is shared, with whom, and how to stop.
pub fn disclosure(a: &Args) -> String {
    disclosure_for(a, CaptureMode::Wgc)
}

/// Same as [`disclosure`], noting when fallback capture may omit Windows'
/// yellow capture border.
pub fn disclosure_for(a: &Args, mode: CaptureMode) -> String {
    disclosure_on(a, mode, None)
}

fn disclosure_on(a: &Args, mode: CaptureMode, display: Option<u32>) -> String {
    let what = match &a.private {
        Some(name) => format!("only the windows of {name} (Private mode)"),
        None => format!("your full screen (display {})", display.unwrap_or(1)),
    };
    let border = if mode.may_omit_yellow_border() && a.private.is_none() {
        "Fallback capture is enabled: Windows may not draw its yellow capture border around what is shared."
    } else {
        "Windows draws a yellow border around what is shared."
    };
    format!(
        "Freefall is sharing {what} with the brain at {} until this run ends. \
         {border} Press Esc twice to stop everything. \
         Esc twice may not reach Freefall while a window running as administrator has focus; \
         click another window first, or close this terminal to stop.",
        a.brain
    )
}

/// Keep the original selector for local binding and disclosure. The brain
/// needs the app name, never the folder in which the user installed it (#1671).
fn session_args(a: &Args) -> Args {
    let mut session = a.clone();
    if let Some(name) = &mut session.private {
        *name = winlist::app_name(name).to_owned();
    }
    session
}

/// Said before the first frame when the Private-mode app runs as
/// administrator and this client does not, or its own token cannot be read
/// (then worded as a possibility). Windows then shows Freefall the
/// app's windows but blocks reading its controls and sending it input, and
/// Esc twice may not reach Freefall while it has focus (#893).
pub fn elevation_note(name: &str, target_elevated: Option<bool>, client_elevated: Option<bool>) -> Option<String> {
    (target_elevated == Some(true) && client_elevated != Some(true)).then(|| {
        // An unreadable own token is not claimed either way.
        let (freefall, then) = match client_elevated {
            Some(false) => ("Freefall does not", "so"),
            _ => ("Freefall may not", "if so"),
        };
        format!(
            "{name} runs as administrator and {freefall}; {then} Windows lets Freefall see its windows \
             but not read its controls or act in it, and Esc twice may not reach Freefall while {name} has focus."
        )
    })
}

/// The binary: `--fake` runs the fake backends on any OS; otherwise the real
/// Windows backends (Windows only).
pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args == ["--version"] {
        println!("freefall-windows {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if args.iter().any(|arg| arg == "--list-displays") {
        if args.len() != 1 {
            eprintln!("use --list-displays on its own");
            return 2;
        }
        return runner::exit_code(list_displays());
    }
    // A local query only. Never start the brain, capture, or install hooks (#1296).
    if args.iter().any(|arg| arg == "--list-apps") {
        if args.len() != 1 {
            eprintln!("use --list-apps on its own");
            return 2;
        }
        return runner::exit_code(list_apps());
    }
    if args.iter().any(|arg| arg == "--check-capture") {
        if args.len() != 1 {
            eprintln!("use --check-capture on its own");
            return 2;
        }
        return runner::exit_code(check_capture());
    }
    if args.iter().any(|arg| arg == "--doctor") {
        let json = args.iter().any(|arg| arg == "--json");
        let valid_len = if json { 2 } else { 1 };
        if args.len() != valid_len {
            eprintln!("use --doctor [--json] on its own");
            return 2;
        }
        return runner::exit_code(run_doctor(json));
    }
    let env_capture = std::env::var("FREEFALL_CAPTURE").ok();
    let (a, mode, display) = match parse_windows_args_with_display(&args, env_capture.as_deref()) {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("{e}");
            if e.contains(runner::USAGE) {
                eprintln!("       --list-displays or --display N (full screen only)");
                eprintln!("       freefall-windows --list-apps        list local names for --private");
                eprintln!("       freefall-windows --check-capture    check support locally without taking a frame");
                eprintln!("       freefall-windows --doctor [--json]  run local diagnostics without taking a frame");
                eprintln!("       freefall-windows --version          print the installed client version");
            }
            return 2;
        }
    };
    let print = |line: String| println!("{line}");
    let result = if a.fake {
        // --fake never starts a brain: it is the Start menu entry's check
        // for one that already answers.
        if display.is_some_and(|id| id != 1) {
            eprintln!("--fake has only display 1");
            return 2;
        }
        let backends = fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0;
        runner::run_with_output(CLIENT_NAME, &session_args(&a), backends, RunHooks::fake(), print).map_err(explain)
    } else {
        run_real(&a, mode, display, print)
    };
    runner::exit_code(result)
}

#[cfg(windows)]
fn list_displays() -> Result<(), String> {
    win::init()?;
    win::capture::list_displays()
}

#[cfg(not(windows))]
fn list_displays() -> Result<(), String> {
    Err("--list-displays requires Windows".into())
}

#[cfg(windows)]
fn list_apps() -> Result<(), String> {
    use std::io::Write;

    win::init()?;
    let names = winlist::private_app_names(&win::probe::windows(), &win::probe::image_path);
    if names.is_empty() {
        eprintln!("No apps found for --private. Open or restore an app window and try again.");
    }
    let mut out = std::io::stdout().lock();
    for name in names {
        writeln!(out, "{name}").map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn list_apps() -> Result<(), String> {
    Err("--list-apps requires Windows".into())
}

#[cfg(windows)]
fn check_capture() -> Result<(), String> {
    win::init()?;
    win::capture::check_support()?;
    println!("Windows.Graphics.Capture reports support in this session. No frame was captured.");
    Ok(())
}

#[cfg(not(windows))]
fn check_capture() -> Result<(), String> {
    Err("--check-capture requires Windows".into())
}

#[cfg(windows)]
fn run_doctor(as_json: bool) -> Result<(), String> {
    let init_res = win::init();
    let capture_check = match init_res {
        Ok(()) => win::capture::check_support()
            .map(|()| "Windows.Graphics.Capture supported (no frame captured).".to_string()),
        Err(e) => Err(e),
    };
    let displays = win::capture::display_labels();
    let elevated = win::probe::elevated(std::process::id());
    let microphones = win::gui::audio::list_microphones();
    let loopback_available = win::gui::audio::wasapi_loopback_available();
    let data_dir = win::gui::system::data_dir();
    let settings = ui::store::Store::new(&data_dir).settings();
    let local_actions_count =
        ui::local_actions::LocalActionStore::load(&ui::local_actions::LocalActionStore::file_path(&data_dir))
            .actions
            .len();
    let exe = std::env::current_exe().unwrap_or_default();
    let brain_python_found = win::gui::system::brain_command(&exe).is_some();
    let qwen_venv = std::env::var_os("USERPROFILE")
        .map(std::path::PathBuf::from)
        .map(|h| {
            h.join(".freefall")
                .join("qwen-asr-venv")
                .join("Scripts")
                .join("python.exe")
                .is_file()
        })
        .unwrap_or(false);
    let report = ui::doctor::evaluate(&ui::doctor::DoctorFacts {
        version: env!("CARGO_PKG_VERSION").to_string(),
        capture_check,
        displays,
        elevated,
        microphones,
        selected_mic: settings.microphone.clone(),
        loopback_available,
        shortcut_note: None,
        brain_url: settings.brain.clone(),
        brain_running: false,
        brain_python_found,
        qwen_asr_venv_ready: qwen_venv,
        nvidia_gpu_hint: None,
        local_actions_count,
    });
    if as_json {
        println!("{}", report.to_json_pretty()?);
    } else {
        print!("{}", report.format_text());
    }
    if report.has_failures() {
        Err(report.summary_line())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn run_doctor(_as_json: bool) -> Result<(), String> {
    Err("--doctor requires Windows".into())
}

/// A real run, with the bundled brain started first when none listens
/// (public #1213), before anything is shared.
fn run_real(a: &Args, mode: CaptureMode, display: Option<u32>, print: impl FnMut(String)) -> Result<(), String> {
    // A --private app that is not there, or is refused, is said before a
    // brain starts or the disclosure says it is shared. Same for an
    // unavailable --display number (#1308).
    let target = private_target(a)?;
    #[cfg(windows)]
    let selected = if let Some(number) = display {
        Some((number, win::capture::select_display(number)?))
    } else {
        None
    };
    #[cfg(not(windows))]
    let selected = display;
    let exe = std::env::current_exe().unwrap_or_default();
    let mut ensured = brain::ensure(&a.brain, &exe, brain::START_WAIT)?;
    if let Some(b) = &ensured.started {
        for note in b.notes() {
            eprintln!("brain: {note}");
        }
    }
    let mut run_args = a.clone();
    run_args.brain = ensured.url;
    eprintln!("{}", disclosure_on(&run_args, mode, display));
    let result = real(&run_args, target, mode, selected, ensured.owner_token, print);
    match &mut ensured.started {
        // The brain this run started: if it died, its own output says why.
        Some(b) => result.map_err(|e| match b.exited() {
            Some(why) => format!("{e}\n{why}"),
            None => e,
        }),
        None => result.map_err(explain),
    }
}

/// "cannot reach the brain" alone does not say what to do: add how to start
/// one. Only for a brain this run did not start.
pub fn explain(error: String) -> String {
    if error.starts_with("cannot reach the brain:") {
        format!("{error}\n{}", brain::START_HINT)
    } else {
        error
    }
}

#[cfg(windows)]
fn private_target(a: &Args) -> Result<Option<TargetBinding>, String> {
    win::init()?;
    let windows_dir = launch::windows_dir(std::env::var_os("SystemRoot"));
    match a.private.as_deref() {
        Some(name) => Some(launch::find_or_open(
            name,
            a.mode,
            &windows_dir,
            &mut win::find_target,
            &mut win::find_folder_target,
            &mut |l: &launch::Launch| launch::start(l, &windows_dir, win::spawn_alone),
            launch::OPEN_WAIT,
            launch::OPEN_POLL,
            &mut |note| eprintln!("{note}"),
        ))
        .transpose(),
        None => Ok(None),
    }
}

#[cfg(not(windows))]
fn private_target(_: &Args) -> Result<Option<TargetBinding>, String> {
    Ok(None)
}

#[cfg(windows)]
fn real(
    a: &Args,
    target: Option<TargetBinding>,
    mode: CaptureMode,
    selected: Option<(u32, win::capture::DisplayHandle)>,
    owner_token: Option<String>,
    output: impl FnMut(String),
) -> Result<(), String> {
    if let (Some(name), Some(t)) = (&a.private, target)
        && let Some(note) = elevation_note(
            name,
            win::probe::elevated(t.pid),
            win::probe::elevated(std::process::id()),
        )
    {
        eprintln!("{note}");
    }
    let handle = selected.map(|(_, h)| h);
    let backends = win::backends_with_capture_on_display(
        target,
        a.mode == freefall_client_core::protocol::Mode::Background,
        mode,
        handle,
    )?;
    let monitor = win::monitor::Monitor::start()?;
    let hooks = RunHooks {
        // Unused without --private (full screen binds nothing).
        target: target.unwrap_or(FAKE_TARGET),
        // The session owns the monitor; the hooks come off when it ends.
        user_events: Box::new(move || monitor.drain()),
        owner_token,
    };
    runner::run_with_output(CLIENT_NAME, &session_args(a), backends, hooks, output)
}

#[cfg(not(windows))]
fn real(
    _: &Args,
    _: Option<TargetBinding>,
    _: CaptureMode,
    _: Option<u32>,
    owner_token: Option<String>,
    _: impl FnMut(String),
) -> Result<(), String> {
    let _ = RunHooks {
        target: FAKE_TARGET,
        user_events: Box::new(Vec::new),
        owner_token,
    };
    Err("the real Windows backends run on Windows only; use --fake here".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_disclosure_names_what_is_shared() {
        let full = runner::parse_args(&["--fake".to_string()]).unwrap();
        assert!(disclosure_on(&full, CaptureMode::Wgc, Some(2)).contains("full screen (display 2)"));
        assert!(disclosure(&full).contains("full screen"));
        assert!(disclosure(&full).contains("Esc twice"));
        assert!(disclosure(&full).contains("Windows draws a yellow border"));
        assert!(
            disclosure(&full).contains("running as administrator has focus"),
            "the hooks' known gap is said"
        );
        let fallback_line = disclosure_for(&full, CaptureMode::Fallback);
        assert!(
            fallback_line.contains("may not draw its yellow capture border"),
            "{fallback_line}"
        );
        let private = runner::parse_args(&["--private".to_string(), "notepad".to_string()]).unwrap();
        assert!(disclosure(&private).contains("only the windows of notepad"));
        let pid = runner::parse_args(&["--private".to_string(), "pid:4242".to_string()]).unwrap();
        assert!(disclosure(&pid).contains("only the windows of pid:4242"));
        assert!(disclosure_for(&private, CaptureMode::Fallback).contains("Windows draws a yellow border"));
    }

    #[test]
    fn the_install_folder_stays_local() {
        let path = r"D:\工具 新版\Editor.exe";
        let a = runner::parse_args(&["--private".into(), path.into()]).unwrap();
        assert_eq!(session_args(&a).private.as_deref(), Some("Editor.exe"));
        assert!(disclosure(&a).contains(path));
        for args in [
            vec![],
            vec!["--private".into(), "notepad".into()],
            vec!["--private".into(), "pid:4242".into()],
        ] {
            let a = runner::parse_args(&args).unwrap();
            assert_eq!(session_args(&a), a);
        }
    }

    #[test]
    fn an_app_running_as_administrator_is_named_before_the_first_frame() {
        let note = elevation_note("Taskmgr", Some(true), Some(false)).unwrap();
        assert!(note.contains("Taskmgr runs as administrator"), "{note}");
        assert!(note.contains("Esc twice"), "{note}");
        let unknown = elevation_note("Taskmgr", Some(true), None).unwrap();
        assert!(
            unknown.contains("and Freefall may not; if so Windows"),
            "an unreadable own token is not claimed: {unknown}"
        );
        assert_eq!(
            elevation_note("Taskmgr", Some(true), Some(true)),
            None,
            "both elevated: nothing is blocked"
        );
        assert_eq!(elevation_note("mspaint", Some(false), Some(false)), None);
        assert_eq!(
            elevation_note("mspaint", None, Some(false)),
            None,
            "unknown is not claimed"
        );
    }

    #[test]
    fn parses_windows_capture_mode_flag_and_env() {
        let (_, m) = parse_windows_args(&["--fake".into()], None).unwrap();
        assert_eq!(m, CaptureMode::Wgc);
        let (_, m) = parse_windows_args(&["--fake".into()], Some("fallback")).unwrap();
        assert_eq!(m, CaptureMode::Fallback);
        let (_, m) = parse_windows_args(&["--capture=gdi".into(), "--fake".into()], Some("dxgi")).unwrap();
        assert_eq!(m, CaptureMode::Gdi);
        let (_, m) = parse_windows_args(&["--capture".into(), "dxgi".into(), "--fake".into()], None).unwrap();
        assert_eq!(m, CaptureMode::Dxgi);
        // Explicit CLI flag overrides an invalid FREEFALL_CAPTURE env var.
        let (_, m) = parse_windows_args(&["--capture=wgc".into(), "--fake".into()], Some("bogus")).unwrap();
        assert_eq!(m, CaptureMode::Wgc);
        assert!(parse_windows_args(&["--capture=bogus".into()], None).is_err());
        assert!(parse_windows_args(&["--capture=".into()], None).is_err());
        assert!(parse_windows_args(&["--capture".into(), " ".into()], None).is_err());
        assert!(parse_windows_args(&["--capture".into()], None).is_err());
        assert!(parse_windows_args(&[], Some("bogus")).is_err());
        // Values belonging to runner options (like `--text`) are never hijacked as `--capture`.
        let (parsed_text, m) =
            parse_windows_args(&["--text".into(), "--capture=gdi".into(), "--fake".into()], None).unwrap();
        assert_eq!(parsed_text.text.as_deref(), Some("--capture=gdi"));
        assert!(parsed_text.fake);
        assert_eq!(m, CaptureMode::Wgc);
        // Missing values never swallow `--fake` or Windows-only bare flags (#1264).
        let err_fake_display = parse_windows_args_with_display(
            &["--text".into(), "--fake".into(), "--display".into(), "1".into()],
            None,
        )
        .unwrap_err();
        assert_eq!(err_fake_display, "--text needs a value");
        let options = ["--brain", "--text", "--mode", "--private", "--display", "--seconds"];
        let flags = [
            "--brain",
            "--text",
            "--mode",
            "--private",
            "--display",
            "--seconds",
            "--fake",
            "--help",
            "-h",
            "--capture",
            "--version",
            "--list-displays",
            "--list-apps",
            "--check-capture",
        ];
        for option in options {
            for flag in flags {
                assert_eq!(
                    parse_windows_args_with_display(&[option.into(), flag.into()], None),
                    Err(format!("{option} needs a value")),
                    "option={option} flag={flag}"
                );
            }
        }
        assert_eq!(
            parse_windows_args_with_display(
                &["--text".into(), "--capture".into(), "gdi".into(), "--fake".into()],
                None,
            ),
            Err("--text needs a value".into())
        );
        // `--` stops option parsing so subsequent tokens are never consumed as `--capture`.
        let err_after_sep = parse_windows_args(&["--".into(), "--capture=gdi".into()], None).unwrap_err();
        assert!(err_after_sep.contains("--capture"), "{err_after_sep}");
        assert!(
            parse_windows_args(&["--help".into()], None)
                .unwrap_err()
                .contains("--capture")
        );
        assert!(
            parse_windows_args(&["--nope".into()], None)
                .unwrap_err()
                .contains("--capture")
        );
    }

    #[test]
    fn a_refused_brain_says_how_to_start_one() {
        let refused = "cannot reach the brain: connection refused (os error 10061)".to_string();
        let explained = explain(refused.clone());
        assert!(explained.starts_with(&refused));
        assert!(explained.contains("freefall-brain.cmd"), "{explained}");
        assert!(explained.contains("--port"), "{explained}");
        let other = "handshake failed: bad response".to_string();
        assert_eq!(explain(other.clone()), other);
    }

    #[test]
    fn real_backends_say_where_they_run() {
        #[cfg(not(windows))]
        assert!(
            real(
                &runner::parse_args(&[]).unwrap(),
                None,
                CaptureMode::Wgc,
                None,
                None,
                |_| {}
            )
            .unwrap_err()
            .contains("Windows only")
        );
    }
}
