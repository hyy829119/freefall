//! End to end on a real Windows desktop (the windows-latest runner): the real
//! backends against the Win32 fixture app and the real brain with a scripted
//! fake model. Private mode, background mode: the client reads the fixture's
//! UI Automation tree, the scripted planner types into the Name field and
//! presses the button by element number, and the fixture reports the press.
//! Also: a full-screen frame, and the hooks seeing Esc twice.
//!
//! These inject input and capture the screen, so they only run when
//! FREEFALL_WINDOWS_E2E=1 (CI sets it) and FREEFALL_PYTHON points at a Python
//! with the brain installed. Elsewhere they return at once.
#![cfg(windows)]

use std::cell::RefCell;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Accessibility, AxAction, Capture, Frame};
use freefall_client_core::privacy::{self, AxNode, CapturePlan, CaptureScope, TargetBinding, WindowInfo};
use freefall_client_core::protocol::{AxElement, BrainEvent, DisplayInfo, Mode};
use freefall_client_core::safety::{Decision, InputArbiter};
use freefall_client_core::transport::WsTransport;
use freefall_client_core::{Client, ClientConfig};
use freefall_windows::{CLIENT_NAME, win};

const SECRET: &str = "fixture-secret-7f3a";

fn enabled() -> bool {
    if std::env::var("FREEFALL_WINDOWS_E2E").as_deref() != Ok("1") {
        eprintln!("skipped: set FREEFALL_WINDOWS_E2E=1 on a Windows desktop you can give to the test");
        return false;
    }
    true
}

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn lines(child: &mut Child) -> Receiver<String> {
    let (tx, rx) = channel();
    let out = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

/// The real brain with the scripted fake model, reading its replies from `script`.
fn brain(script: &PathBuf) -> Option<(Proc, String)> {
    let Ok(python) = std::env::var("FREEFALL_PYTHON") else {
        eprintln!("skipped: set FREEFALL_PYTHON to a Python with the brain installed");
        return None;
    };
    let root = repo();
    let data = root.join(".scratch").join("fake-brain-windows");
    std::fs::create_dir_all(&data).unwrap();
    let mut child = Command::new(python)
        .arg(root.join("clients").join("scripts").join("fake_brain.py"))
        .args(["--provider", "fake:scripted", "--data-dir"])
        .arg(&data)
        .current_dir(&root)
        .env("FREEFALL_FAKE_SCRIPT_FILE", script)
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("start the fake brain");
    let rx = lines(&mut child);
    let line = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("fake brain printed no port");
    let port = line
        .trim()
        .strip_prefix("PORT ")
        .unwrap_or_else(|| panic!("fake brain said {line:?}"))
        .to_string();
    Some((Proc(child), format!("ws://127.0.0.1:{port}/v1/session")))
}

struct Fixture {
    _proc: Proc,
    pid: u32,
    out: Receiver<String>,
}

fn fixture() -> Fixture {
    fixture_with(&[])
}

fn fixture_with(args: &[&str]) -> Fixture {
    let mut child = Command::new(env!("CARGO_BIN_EXE_freefall-fixture"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start the fixture");
    let out = lines(&mut child);
    let ready = out.recv_timeout(Duration::from_secs(10)).expect("fixture not ready");
    let pid = ready
        .strip_prefix("ready pid=")
        .and_then(|p| p.parse().ok())
        .unwrap_or_else(|| panic!("{ready:?}"));
    Fixture {
        _proc: Proc(child),
        pid,
        out,
    }
}

/// Records every tree the real backend returns.
struct RecordingAx {
    inner: Box<dyn Accessibility>,
    trees: Rc<RefCell<Vec<Vec<AxNode>>>>,
    reads: Rc<RefCell<Vec<TargetBinding>>>,
}

impl Accessibility for RecordingAx {
    fn watch(&mut self, takeover: bool) {
        self.inner.watch(takeover);
    }
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String> {
        self.reads.borrow_mut().push(target);
        let t = self.inner.tree(target, region, frame)?;
        self.trees.borrow_mut().push(t.clone());
        Ok(t)
    }
    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String> {
        self.inner.act(target, element, action)
    }
    fn focus(&mut self, target: TargetBinding) -> Option<freefall_client_core::backend::Focus> {
        self.inner.focus(target)
    }
    fn secure_fields(&mut self, target: Option<TargetBinding>) -> Result<Vec<[f64; 4]>, String> {
        self.inner.secure_fields(target)
    }
}

/// Owner, width and height of one captured frame.
type FrameRecord = (Option<TargetBinding>, u32, u32);

/// Records the owner and size of every frame.
struct RecordingCapture {
    inner: Box<dyn Capture>,
    frames: Rc<RefCell<Vec<FrameRecord>>>,
}

impl Capture for RecordingCapture {
    fn displays(&self) -> Vec<DisplayInfo> {
        self.inner.displays()
    }
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        self.inner.display_bounds(display)
    }
    fn windows(&self) -> Vec<WindowInfo> {
        self.inner.windows()
    }
    fn refresh(&mut self) {
        self.inner.refresh();
    }
    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let f = self.inner.grab(display, plan)?;
        assert_eq!(&f.jpeg[..2], &[0xFF, 0xD8], "a JPEG");
        self.frames.borrow_mut().push((f.owner, f.width, f.height));
        Ok(f)
    }
}

fn values(nodes: &[AxNode], out: &mut Vec<String>) {
    for n in nodes {
        out.extend(n.value.clone());
        out.extend(n.title.clone());
        out.extend(n.label.clone());
        values(&n.children, out);
    }
}

#[test]
fn private_background_session_types_and_presses_through_ui_automation() {
    if !enabled() {
        return;
    }
    let script = repo().join(".scratch").join("windows-e2e-script.txt");
    std::fs::create_dir_all(script.parent().unwrap()).unwrap();
    std::fs::write(&script, "done \"nothing yet\"\n").unwrap();
    let Some((_brain, url)) = brain(&script) else { return };
    win::init().unwrap();
    let fx = fixture();

    let deadline = Instant::now() + Duration::from_secs(10);
    let target = loop {
        match win::find_target("freefall-fixture") {
            Ok(t) => break t,
            Err(e) if Instant::now() > deadline => panic!("{e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    assert_eq!(target.pid, fx.pid);
    // The same instance by pid: two instances of one app, or an executable
    // the name does not match.
    assert_eq!(win::find_target(&format!("pid:{}", fx.pid)).unwrap(), target);

    // A Background session: focus-stealing UIA actions are refused (#747);
    // typing (SetValue) and pressing (Invoke) still run.
    let mut b = win::backends(Some(target), true).unwrap();
    let trees = Rc::new(RefCell::new(Vec::new()));
    let reads = Rc::new(RefCell::new(Vec::new()));
    let frames = Rc::new(RefCell::new(Vec::new()));
    b.ax = Box::new(RecordingAx {
        inner: b.ax,
        trees: trees.clone(),
        reads: reads.clone(),
    });
    b.capture = Box::new(RecordingCapture {
        inner: b.capture,
        frames: frames.clone(),
    });

    let mut cfg = ClientConfig::new(CLIENT_NAME);
    cfg.mode = Mode::Background;
    cfg.scope = CaptureScope::Private {
        display: 1,
        binding: target,
        name: "freefall-fixture".into(),
    };
    assert_eq!(cfg.platform.as_deref(), Some("windows"));
    let t = WsTransport::connect(&url, Duration::from_secs(5)).unwrap();
    let mut c = Client::new(cfg, t, b);
    c.start(Duration::from_secs(10)).unwrap();
    assert!(c.capture_once().unwrap(), "first Private-mode frame: {:?}", c.log);

    // Number the elements exactly as the client did, then script the planner.
    let (owner, w, h) = *frames.borrow().last().unwrap();
    assert_eq!(owner, Some(target), "Private-mode frames come from the target only");
    let tree = trees.borrow().last().unwrap().clone();
    let (table, _) = privacy::element_table(&tree, target, [w, h]);
    let field = table
        .iter()
        .find(|e| e.role == "field")
        .unwrap_or_else(|| panic!("no field in {table:?}"));
    let button = table
        .iter()
        .find(|e| e.title.as_deref() == Some("Press me"))
        .unwrap_or_else(|| panic!("no button in {table:?}"));
    assert_eq!(
        table.iter().filter(|e| e.role == "field").count(),
        1,
        "the password field is never listed: {table:?}"
    );
    std::fs::write(
        &script,
        format!(
            "type #{} \"hello from freefall\"\npress #{}\ndone \"typed and pressed\"\n",
            field.n.unwrap(),
            button.n.unwrap()
        ),
    )
    .unwrap();

    c.send_text("fill in the name and press the button").unwrap();
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut last = Instant::now();
    loop {
        assert!(
            Instant::now() < deadline,
            "task did not finish: {:?} {:?}",
            c.results,
            c.log
        );
        if let Some(BrainEvent::TaskUpdated(t)) = c.pump(Duration::from_millis(100)).unwrap()
            && t.state == "done"
        {
            break;
        }
        if last.elapsed() > Duration::from_millis(500) {
            c.capture_once().unwrap();
            last = Instant::now();
        }
    }
    let via: Vec<String> = c
        .results
        .iter()
        .map(|r| r.observed.as_ref().map(|o| o["via"].to_string()).unwrap_or_default())
        .collect();
    assert!(c.results.iter().all(|r| r.ok), "{:?}", c.results);
    // The Name field is a classic Edit: in Background mode its text goes in
    // as messages to the field's own window (ax-insert), not SetValue (#1668).
    assert!(via.iter().any(|v| v.contains("ax-insert")), "{via:?}");
    assert!(via.iter().any(|v| v.contains("ax-press")), "{via:?}");
    let pressed = fx
        .out
        .recv_timeout(Duration::from_secs(5))
        .expect("the fixture saw no press");
    assert_eq!(pressed, "pressed name=hello from freefall");

    // Privacy: the secret never left the client, nothing else was read.
    let mut seen = Vec::new();
    for t in trees.borrow().iter() {
        values(t, &mut seen);
    }
    assert!(
        !seen.iter().any(|v| v.contains(SECRET)),
        "the password field was read: {seen:?}"
    );
    assert!(reads.borrow().iter().all(|r| *r == target));
    assert!(frames.borrow().iter().all(|(o, _, _)| *o == Some(target)));
}

fn fixture_target(fx: &Fixture) -> TargetBinding {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match win::find_target(&format!("pid:{}", fx.pid)) {
            Ok(t) => return t,
            Err(e) if Instant::now() > deadline => panic!("{e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn fixture_window(target: TargetBinding) -> (isize, [f64; 4]) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let raws = win::probe::raw_windows();
        if let Some(w) = raws
            .iter()
            .find(|w| w.visible && !w.cloaked && w.pid == target.pid && w.bounds[2] > w.bounds[0])
        {
            return (
                w.hwnd,
                [
                    w.bounds[0] as f64,
                    w.bounds[1] as f64,
                    (w.bounds[2] - w.bounds[0]) as f64,
                    (w.bounds[3] - w.bounds[1]) as f64,
                ],
            );
        }
        assert!(Instant::now() < deadline, "no visible window for pid {}", target.pid);
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn in_front() -> isize {
    // SAFETY: a plain query.
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }.0 as isize
}

/// Brings a window of our own fixture to the front.
fn bring_to_front(hwnd: isize) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VK_MENU,
    };
    // Windows lets the process that sent the last input set the foreground.
    let alt = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_MENU,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: freefall_windows::keys::EXTRA_INFO,
            },
        },
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while in_front() != hwnd {
        assert!(Instant::now() < deadline, "the second window never came to the front");
        // SAFETY: two initialized keyboard records; a window of our own fixture.
        unsafe {
            SendInput(
                &[alt(KEYBD_EVENT_FLAGS(0)), alt(KEYEVENTF_KEYUP)],
                size_of::<INPUT>() as i32,
            );
            let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(win::probe::hwnd(hwnd));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The app may come to the front a moment after it was typed into: watch for a while.
fn stays_in_front(hwnd: isize, via: &str) {
    let watch = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < watch {
        assert_eq!(
            in_front(),
            hwnd,
            "typing into the background app ({via}) took the foreground"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The bug in #747 for a text field: another window is in front while the agent
/// types into the fixture's Name field (a classic Edit) by element number in
/// Background mode. The text must arrive, and the window in front must stay in
/// front. ValuePattern.SetValue brings the fixture to the front.
#[test]
fn typing_by_element_in_background_leaves_the_front_window_in_front() {
    if !enabled() {
        return;
    }
    win::init().unwrap();
    let fx = fixture();
    let target = fixture_target(&fx);
    // A second fixture stands in for the app the user works in.
    let other = fixture();
    let front = TargetBinding {
        pid: other.pid,
        start_time: win::probe::start_time(other.pid).unwrap(),
    };
    let (front_hwnd, _) = fixture_window(front);
    bring_to_front(front_hwnd);

    let mut b = win::backends(Some(target), true).unwrap();
    let region = b.capture.display_bounds(1).unwrap();
    let frame = [region[2] as u32, region[3] as u32];
    // Twice: the second text goes in after the first, as SetValue would do.
    for text in ["hello ", "from freefall"] {
        let tree = b.ax.tree(target, region, frame).unwrap();
        let (table, _) = privacy::element_table(&tree, target, frame);
        let field = table.iter().find(|e| e.role == "field").expect("the Name field");
        let via = b.ax.act(target, field, &AxAction::Insert(text.into())).unwrap();
        // The app may come to the front a moment later: watch for a while.
        stays_in_front(front_hwnd, via);
    }
    let mut seen = Vec::new();
    values(&b.ax.tree(target, region, frame).unwrap(), &mut seen);
    assert!(seen.iter().any(|v| v == "hello from freefall"), "{seen:?}");
}

/// The fields of `freefall-fixture --fields`, top to bottom (bin/fixture.rs).
#[derive(Clone, Copy)]
enum Field {
    Edit,
    RichEdit,
    Deaf,
    Late,
    Submits,
}

/// `type #N` in Background mode into the fields of one fixture, while another
/// is in front.
struct Typist {
    _front: Fixture,
    front: isize,
    _fx: Fixture,
    fields: Vec<windows::Win32::Foundation::HWND>,
    target: TargetBinding,
    b: freefall_client_core::backend::Backends,
}

impl Typist {
    fn new() -> Typist {
        use windows::Win32::UI::WindowsAndMessaging::GetDlgItem;
        win::init().unwrap();
        let bind = |fx: &Fixture| TargetBinding {
            pid: fx.pid,
            start_time: win::probe::start_time(fx.pid).unwrap(),
        };
        let fx = fixture_with(&["--fields"]);
        let target = bind(&fx);
        let (window, _) = fixture_window(target);
        let other = fixture();
        let (front, _) = fixture_window(bind(&other));
        bring_to_front(front);
        Typist {
            _front: other,
            front,
            _fx: fx,
            // SAFETY: looks up the fixture's fields (control ids from 1).
            fields: (1..=5)
                .map(|id| unsafe { GetDlgItem(Some(win::probe::hwnd(window)), id) }.unwrap())
                .collect(),
            target,
            b: win::backends(Some(target), true).unwrap(),
        }
    }

    /// What the control itself holds, line ends as "\n".
    fn read(&self, field: Field) -> String {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_GETTEXT};
        let mut buf = [0u16; 512];
        // SAFETY: Windows carries WM_GETTEXT's buffer between processes; its
        // size is passed.
        let n = unsafe {
            SendMessageW(
                self.fields[field as usize],
                WM_GETTEXT,
                Some(WPARAM(buf.len())),
                Some(LPARAM(buf.as_mut_ptr() as isize)),
            )
        };
        freefall_windows::background::normalize_newlines(&String::from_utf16_lossy(&buf[..n.0 as usize]))
    }

    /// Types by element number, and checks that the window in front stays there.
    fn type_text(&mut self, field: Field, text: &str) -> Result<&'static str, String> {
        let mut r = windows::Win32::Foundation::RECT::default();
        // SAFETY: a plain rect read on the fixture's field.
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(self.fields[field as usize], &mut r) }.unwrap();
        let region = self.b.capture.display_bounds(1).unwrap();
        let frame = [region[2] as u32, region[3] as u32];
        let tree = self.b.ax.tree(self.target, region, frame).unwrap();
        let (table, _) = privacy::element_table(&tree, self.target, frame);
        let element = table
            .iter()
            .find(|e| matches!(e.role.as_str(), "field" | "document") && e.x == r.left as i64 && e.y == r.top as i64)
            .unwrap_or_else(|| panic!("no field at {},{} in {table:?}", r.left, r.top));
        let typed = self.b.ax.act(self.target, element, &AxAction::Insert(text.into()));
        stays_in_front(self.front, typed.as_deref().unwrap_or("failed"));
        typed
    }
}

/// Review of #1668: a sent WM_KEYDOWN makes no character, so a classic Edit
/// dropped the line break and the tab, and RichEdit the tab.
#[test]
fn two_lines_and_a_tab_typed_by_element_are_both_read_back() {
    if !enabled() {
        return;
    }
    let mut t = Typist::new();
    for (field, name) in [(Field::Edit, "Edit"), (Field::RichEdit, "RichEdit")] {
        assert_eq!(
            t.type_text(field, "first line\nsecond\tline"),
            Ok("ax-insert"),
            "{name}"
        );
        assert_eq!(t.read(field), "first line\nsecond\tline", "{name}");
        // Again: after what is there, a CRLF is one line break.
        assert_eq!(t.type_text(field, "\r\nthird"), Ok("ax-insert"), "{name}");
        assert_eq!(t.read(field), "first line\nsecond\tline\nthird", "{name}");
    }
}

/// Review of #1668: a control that ignores WM_CHAR must not report success,
/// and only such a control may fail.
#[test]
fn typing_by_element_fails_only_when_the_field_did_not_change() {
    if !enabled() {
        return;
    }
    let mut t = Typist::new();
    // Also when it already holds the very text that was typed.
    for text in ["never\nnor this", "kept"] {
        let err = t.type_text(Field::Deaf, text).unwrap_err();
        assert!(err.starts_with("type_not_delivered: "), "{err}");
        assert!(
            !err.contains("never") && !err.contains("kept"),
            "error must not leak text: {err}"
        );
        assert_eq!(t.read(Field::Deaf), "kept");
    }
    // Nothing to type is not a failure.
    assert_eq!(t.type_text(Field::Deaf, ""), Ok("ax-insert"));

    // Text that shows up late did arrive.
    assert_eq!(t.type_text(Field::Late, "late"), Ok("ax-insert"));
    assert_eq!(t.read(Field::Late), "late");

    // A field that sends and clears itself on Return is empty again
    // afterwards; a failure would invite the model to send it twice.
    assert_eq!(t.type_text(Field::Submits, "sent once\n"), Ok("ax-insert"));
    assert_eq!(t.read(Field::Submits), "");
}

/// RAII teardown for Win32 UI threads spawned by same-process layer E2E tests,
/// so a modal dialog or popup menu from one test never lingers into the next.
struct UiThreadGuard {
    hwnd: std::sync::Arc<std::sync::atomic::AtomicIsize>,
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    dismiss: fn(windows::Win32::Foundation::HWND),
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for UiThreadGuard {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        self.done.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.thread.as_ref().is_none_or(|t| t.is_finished()) && Instant::now() < deadline {
            let raw = self.hwnd.load(Ordering::Acquire);
            if raw != 0 {
                (self.dismiss)(win::probe::hwnd(raw));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if self.thread.as_ref().is_some_and(|t| t.is_finished())
            && let Some(t) = self.thread.take()
        {
            let _ = t.join();
        }
    }
}

#[test]
fn an_open_modal_dialog_is_listed_first_and_marked() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GetLastActivePopup, IDNO, MB_YESNO, MessageBoxW, PostMessageW, WINDOW_EX_STYLE,
        WM_COMMAND, WS_BORDER, WS_CHILD, WS_POPUP, WS_VISIBLE,
    };
    use windows::core::w;
    if !enabled() {
        return;
    }
    win::init().unwrap();
    // A window of this process with a "Yes" button, and a modal message box
    // it owns over it, whose own button is "Yes" too: on a UI thread of
    // their own, which MessageBoxW keeps pumping while the box is open.
    let hwnd = Arc::new(AtomicIsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let hwnd_t = hwnd.clone();
    let done_t = done.clone();
    let thread = std::thread::spawn(move || {
        // SAFETY: plain Win32 windows of this thread; MessageBoxW runs their message loop.
        unsafe {
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("Freefall modal e2e"),
                WS_POPUP | WS_BORDER | WS_VISIBLE,
                140,
                140,
                640,
                420,
                None,
                None,
                None,
                None,
            )
            .expect("window");
            hwnd_t.store(window.0 as isize, Ordering::Release);
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Yes"),
                WS_CHILD | WS_VISIBLE,
                20,
                20,
                120,
                32,
                Some(window),
                None,
                None,
                None,
            )
            .expect("button");
            if !done_t.load(Ordering::Acquire) {
                MessageBoxW(Some(window), w!("Save changes?"), w!("Freefall modal e2e"), MB_YESNO);
            }
            let _ = DestroyWindow(window);
        }
    });
    let _guard = UiThreadGuard {
        hwnd,
        done,
        dismiss: |owner: HWND| {
            // MB_YESNO has no Cancel button so WM_CLOSE is ignored; send IDNO to the active modal popup.
            // SAFETY: posting WM_COMMAND(IDNO) to this test's own owned MessageBoxW popup.
            unsafe {
                let popup = GetLastActivePopup(owner);
                if !popup.is_invalid() && popup != owner {
                    let _ = PostMessageW(Some(popup), WM_COMMAND, WPARAM(IDNO.0 as usize), LPARAM(0));
                }
            }
        },
        thread: Some(thread),
    };
    let pid = std::process::id();
    let target = TargetBinding {
        pid,
        start_time: win::probe::start_time(pid).unwrap(),
    };
    let mut b = win::backends(Some(target), true).unwrap();
    let scope = CaptureScope::Private {
        display: 1,
        binding: target,
        name: "e2e_windows".into(),
    };
    // Read as the client does each frame, until both the modal box and the
    // covered parent button are present (locale-agnostic: MessageBoxW localizes
    // its Yes/No captions on non-English Windows, while its message text and
    // standard IDYES="6" control id do not change).
    let deadline = Instant::now() + Duration::from_secs(15);
    let (table, roots) = loop {
        b.capture.refresh();
        let bounds = b.capture.display_bounds(1).unwrap();
        if let Ok(plan) = privacy::plan_capture(&scope, bounds, &b.capture.windows()) {
            let frame = [plan.region[2].round() as u32, plan.region[3].round() as u32];
            let tree = b.ax.tree(target, plan.region, frame).unwrap();
            let (table, _) = privacy::element_table(&tree, target, frame);
            let has_box = table
                .iter()
                .any(|e| e.title.as_deref() == Some("Save changes?") && e.layer.as_deref() == Some("dialog"));
            let has_behind = table
                .iter()
                .any(|e| e.role == "button" && e.title.as_deref() == Some("Yes") && e.layer.is_none());
            if (has_box && has_behind) || Instant::now() > deadline {
                break (table, tree.len());
            }
        }
        assert!(Instant::now() < deadline, "no window of this process to read");
        std::thread::sleep(Duration::from_millis(200));
    };
    let rows: Vec<_> = table
        .iter()
        .map(|e| {
            (
                e.role.as_str(),
                e.title.as_deref(),
                e.id.as_deref(),
                e.enabled,
                e.layer.as_deref(),
            )
        })
        .collect();
    // Evidence for the log: how many top-level windows UI Automation gave,
    // and what each row says (is the covered button reported enabled?).
    eprintln!("modal e2e: {roots} top-level windows read; table {rows:?}");
    let first_plain = table.iter().position(|e| e.layer.is_none()).unwrap_or(table.len());
    assert!(first_plain > 0, "nothing marked as in the open dialog: {rows:?}");
    assert!(
        table[..first_plain]
            .iter()
            .all(|e| e.layer.as_deref() == Some("dialog")),
        "{rows:?}"
    );
    let dialog_yes =
        |e: &&AxElement| e.role == "button" && (e.id.as_deref() == Some("6") || e.title.as_deref() == Some("Yes"));
    assert_eq!(
        table[..first_plain].iter().filter(dialog_yes).count(),
        1,
        "the box's own Yes (IDYES=6) appears once, first: {rows:?}"
    );
    assert_eq!(
        table[..first_plain]
            .iter()
            .filter(|e| e.title.as_deref() == Some("Save changes?"))
            .count(),
        1,
        "the dialog controls are not duplicated through the owner window: {rows:?}"
    );
    assert!(
        table[first_plain..]
            .iter()
            .any(|e| e.role == "button" && e.title.as_deref() == Some("Yes")),
        "the covered Yes behind it is still listed, after it: {rows:?}"
    );
}

#[test]
fn an_open_popup_menu_is_listed_first_and_marked() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateMenu, CreatePopupMenu, CreateWindowExW, DestroyMenu, DestroyWindow, MF_POPUP, MF_STRING,
        PostMessageW, SetForegroundWindow, SetMenu, TPM_RETURNCMD, TrackPopupMenu, WINDOW_EX_STYLE, WM_CANCELMODE,
        WM_NULL, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows::core::w;
    if !enabled() {
        return;
    }
    win::init().unwrap();
    // A window of this process with a "Copy" button and a menu bar (its
    // "Edit" menu closed), and a context menu with "Copy" and "Paste" open
    // over it: on a UI thread of their own, which TrackPopupMenu keeps
    // pumping while the menu is open.
    let hwnd = Arc::new(AtomicIsize::new(0));
    let done = Arc::new(AtomicBool::new(false));
    let hwnd_t = hwnd.clone();
    let done_t = done.clone();
    let thread = std::thread::spawn(move || {
        // SAFETY: plain Win32 windows and menus of this thread; TrackPopupMenu runs their message loop.
        unsafe {
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("Freefall menu e2e"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                140,
                140,
                640,
                420,
                None,
                None,
                None,
                None,
            )
            .expect("window");
            hwnd_t.store(window.0 as isize, Ordering::Release);
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Copy"),
                WS_CHILD | WS_VISIBLE,
                20,
                20,
                120,
                32,
                Some(window),
                None,
                None,
                None,
            )
            .expect("button");
            let edit = CreatePopupMenu().expect("edit menu");
            AppendMenuW(edit, MF_STRING, 1, w!("Copy")).expect("edit item");
            let bar = CreateMenu().expect("menu bar");
            AppendMenuW(bar, MF_POPUP, edit.0 as usize, w!("Edit")).expect("bar item");
            SetMenu(window, Some(bar)).expect("menu bar set");
            let context = CreatePopupMenu().expect("context menu");
            AppendMenuW(context, MF_STRING, 2, w!("Copy")).expect("context item");
            AppendMenuW(context, MF_STRING, 3, w!("Paste")).expect("context item");
            if !done_t.load(Ordering::Acquire) {
                let _ = SetForegroundWindow(window);
                let _ = TrackPopupMenu(context, TPM_RETURNCMD, 400, 300, None, window, None);
            }
            let _ = DestroyMenu(context);
            let _ = DestroyWindow(window);
        }
    });
    let _guard = UiThreadGuard {
        hwnd,
        done,
        dismiss: |owner: HWND| {
            // SAFETY: posting WM_CANCELMODE + WM_NULL exits TrackPopupMenu cleanly on the UI thread.
            unsafe {
                let _ = PostMessageW(Some(owner), WM_CANCELMODE, WPARAM(0), LPARAM(0));
                let _ = PostMessageW(Some(owner), WM_NULL, WPARAM(0), LPARAM(0));
            }
        },
        thread: Some(thread),
    };
    let pid = std::process::id();
    let target = TargetBinding {
        pid,
        start_time: win::probe::start_time(pid).unwrap(),
    };
    let mut b = win::backends(Some(target), true).unwrap();
    let scope = CaptureScope::Private {
        display: 1,
        binding: target,
        name: "e2e_windows".into(),
    };
    // Read as the client does each frame, until the menu is up.
    let deadline = Instant::now() + Duration::from_secs(15);
    let (table, roots) = loop {
        b.capture.refresh();
        let bounds = b.capture.display_bounds(1).unwrap();
        if let Ok(plan) = privacy::plan_capture(&scope, bounds, &b.capture.windows()) {
            let frame = [plan.region[2].round() as u32, plan.region[3].round() as u32];
            let tree = b.ax.tree(target, plan.region, frame).unwrap();
            let (table, _) = privacy::element_table(&tree, target, frame);
            let open = table.iter().any(|e| e.title.as_deref() == Some("Paste"));
            if open || Instant::now() > deadline {
                break (table, tree.len());
            }
        }
        assert!(Instant::now() < deadline, "no window of this process to read");
        std::thread::sleep(Duration::from_millis(200));
    };
    let rows: Vec<_> = table
        .iter()
        .map(|e| (e.role.as_str(), e.title.as_deref(), e.layer.as_deref()))
        .collect();
    eprintln!("menu e2e: {roots} top-level windows read; table {rows:?}");
    let first_plain = table.iter().position(|e| e.layer.is_none()).unwrap_or(table.len());
    let open = &rows[..first_plain];
    assert!(
        open.iter().all(|(_, _, l)| *l == Some("menu")),
        "only the open menu is marked: {rows:?}"
    );
    for name in ["Copy", "Paste"] {
        assert!(
            open.contains(&("menuitem", Some(name), Some("menu"))),
            "the open menu's {name}, first: {rows:?}"
        );
    }
    let behind = &rows[first_plain..];
    assert!(
        behind.contains(&("button", Some("Copy"), None)),
        "the covered Copy is still listed, after it: {rows:?}"
    );
    assert!(
        behind.contains(&("menuitem", Some("Edit"), None)),
        "the menu bar is not an open menu: {rows:?}"
    );
}

#[test]
fn full_screen_capture_sends_the_primary_display() {
    if !enabled() {
        return;
    }
    // Each step is logged first, so a crash in native code names its call.
    eprintln!("capture e2e: backends");
    win::init().unwrap();
    let mut b = win::backends(None, false).unwrap();
    let bounds = b.capture.display_bounds(1).unwrap();
    eprintln!("capture e2e: display 1 is {bounds:?}, grabbing");
    let plan = privacy::plan_capture(&CaptureScope::FullScreen { display: 1 }, bounds, &[]).unwrap();
    let f = b.capture.grab(1, &plan).unwrap();
    eprintln!("capture e2e: frame {}x{}", f.width, f.height);
    assert_eq!(&f.jpeg[..2], &[0xFF, 0xD8]);
    assert_eq!(f.owner, None);
    assert!(f.width as f64 <= bounds[2] && f.width <= 1920 && f.height > 0);
}

/// Opening and closing capture across multiple threads must not fault: each
/// thread activates WinRT statics fresh (bypassing windows-rs's `FactoryCache`)
/// and `GraphicsCapture.dll` stays pinned so its worker thread never jumps into
/// an unloaded module (PR #1512 regression on Windows 11 26200+).
#[test]
fn capture_opens_on_a_second_thread() {
    if !enabled() {
        return;
    }
    let open_and_grab = || {
        std::thread::spawn(|| {
            win::init().unwrap();
            let mut b = win::backends(None, false).unwrap();
            let bounds = b.capture.display_bounds(1).unwrap();
            let plan = privacy::plan_capture(&CaptureScope::FullScreen { display: 1 }, bounds, &[]).unwrap();
            let f = b.capture.grab(1, &plan).unwrap();
            assert_eq!(&f.jpeg[..2], &[0xFF, 0xD8]);
        })
    };
    open_and_grab().join().unwrap();
    open_and_grab().join().unwrap();
}

#[test]
fn the_hooks_see_the_users_escape_twice_and_ignore_the_agents() {
    if !enabled() {
        return;
    }
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VK_ESCAPE,
    };
    let monitor = win::monitor::Monitor::start().unwrap();
    let esc = |extra: usize| {
        let key = |flags| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_ESCAPE,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: extra,
                },
            },
        };
        let inputs = [key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)];
        // SAFETY: two initialized keyboard records.
        unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        std::thread::sleep(Duration::from_millis(50));
    };
    // The agent's own Esc (tagged) twice: ignored.
    esc(freefall_windows::keys::EXTRA_INFO);
    esc(freefall_windows::keys::EXTRA_INFO);
    std::thread::sleep(Duration::from_millis(200));
    let mut a = InputArbiter::new();
    let decisions: Vec<Decision> = monitor.drain().into_iter().map(|e| a.observe(e, true)).collect();
    assert!(!decisions.is_empty(), "the hooks saw nothing");
    assert!(decisions.iter().all(|d| *d == Decision::Ignore), "{decisions:?}");
    // The same keys untagged (as if the user pressed them): Esc twice stops everything.
    esc(0);
    esc(0);
    std::thread::sleep(Duration::from_millis(200));
    let decisions: Vec<Decision> = monitor.drain().into_iter().map(|e| a.observe(e, true)).collect();
    assert!(decisions.contains(&Decision::KillAll), "{decisions:?}");
}

/// Drive mode is not reachable from the binary yet (runner.rs refuses it);
/// this drives the real input backend directly on the runner's desktop.
#[test]
fn drive_holds_are_tracked_released_and_kept_on_the_target() {
    if !enabled() {
        return;
    }
    use freefall_client_core::plan::PlannedEvent;
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    win::init().unwrap();
    let fx = fixture();
    let deadline = Instant::now() + Duration::from_secs(10);
    let target = loop {
        match win::find_target("freefall-fixture") {
            Ok(t) => break t,
            Err(e) if Instant::now() > deadline => panic!("{e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    assert_eq!(target.pid, fx.pid);
    let mut b = win::backends(Some(target), false).unwrap();
    // SAFETY: reads key state only.
    let lshift_down = || unsafe { GetAsyncKeyState(0xA0) } < 0;

    // Full screen drive: hold shift, then a second post is not blocked by
    // the agent's own shift (the modifier guard leaves it out).
    let hold = [PlannedEvent::KeyDown { key: "shift".into() }];
    assert_eq!(b.input.post(&hold, Mode::Drive, None).unwrap(), "hid-events");
    assert!(lshift_down());
    assert_eq!(b.input.held(), ["shift"]);
    assert!(
        b.input
            .post(&[PlannedEvent::Sleep { ms: 1 }], Mode::Drive, None)
            .is_ok(),
        "own hold is not the user's"
    );
    // Esc twice, takeover and exit all go through release_all.
    assert_eq!(b.input.release_all().unwrap(), ["shift"]);
    assert!(!lshift_down(), "shift is up again");
    assert!(b.input.held().is_empty());

    // Private mode drive: a point far outside the fixture's window is refused
    // before anything is sent (the fixture sits at 120,120, 440x200).
    let away = [
        PlannedEvent::MouseMove { x: 5.0, y: 5.0 },
        PlannedEvent::MouseDown {
            button: freefall_client_core::lines::Button::Left,
        },
    ];
    assert!(
        b.input
            .post(&away, Mode::Drive, Some(target))
            .unwrap_err()
            .contains("off_target_window")
    );
    assert!(b.input.held().is_empty(), "nothing went down");
}

/// Password fields are found for masking on a real desktop: the fixture's
/// Password field is reported by its bounds, inside the fixture's window.
#[test]
fn the_targets_password_field_is_found_for_masking() {
    if !enabled() {
        return;
    }
    win::init().unwrap();
    let fx = fixture();
    let target = TargetBinding {
        pid: fx.pid,
        start_time: win::probe::start_time(fx.pid).expect("fixture start time"),
    };
    let mut b = win::backends(Some(target), true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let rects = loop {
        match b.ax.secure_fields(Some(target)) {
            Ok(r) if !r.is_empty() => break r,
            other => assert!(Instant::now() < deadline, "no password field found: {other:?}"),
        }
        std::thread::sleep(Duration::from_millis(1100)); // past the scan's reuse time
    };
    eprintln!("mask e2e: {rects:?}");
    let windows: Vec<[f64; 4]> = b
        .capture
        .windows()
        .into_iter()
        .filter(|w| w.owner == target)
        .map(|w| w.rect)
        .collect();
    for r in &rects {
        assert!(
            windows
                .iter()
                .any(|w| r[0] >= w[0] && r[1] >= w[1] && r[0] + r[2] <= w[0] + w[2] && r[1] + r[3] <= w[1] + w[3]),
            "{r:?} is outside the fixture's windows {windows:?}"
        );
    }
    // The frame with that mask still captures.
    let bounds = b.capture.display_bounds(1).unwrap();
    let scope = CaptureScope::Private {
        display: 1,
        binding: target,
        name: "fixture".into(),
    };
    let mut plan = privacy::plan_capture(&scope, bounds, &b.capture.windows()).unwrap();
    plan.mask = rects;
    let frame = b.capture.grab(1, &plan).unwrap();
    assert!(frame.width > 0 && !frame.jpeg.is_empty());
}

#[test]
fn rows_scrolled_out_of_view_are_not_read() {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DispatchMessageW, GetMessageW, LB_ADDSTRING, LB_GETTOPINDEX, LB_SETTOPINDEX, MSG,
        SendMessageW, WINDOW_EX_STYLE, WINDOW_STYLE, WS_BORDER, WS_CHILD, WS_POPUP, WS_VISIBLE, WS_VSCROLL,
    };
    use windows::core::{HSTRING, PCWSTR, w};
    if !enabled() {
        return;
    }
    win::init().unwrap();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        // SAFETY: plain Win32 windows of this thread, and its message loop.
        unsafe {
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("Freefall offscreen e2e"),
                WS_POPUP | WS_BORDER | WS_VISIBLE,
                140,
                140,
                640,
                420,
                None,
                None,
                None,
                None,
            )
            .expect("window");
            let child = |class: PCWSTR, text: PCWSTR, x, y, style: WINDOW_STYLE| {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    class,
                    text,
                    WS_CHILD | WS_VISIBLE | style,
                    x,
                    y,
                    200,
                    if style.contains(WS_VSCROLL) { 120 } else { 32 },
                    Some(window),
                    None,
                    None,
                    None,
                )
                .expect("child")
            };
            child(w!("BUTTON"), w!("Above"), 20, 20, WINDOW_STYLE(0));
            let short = child(w!("LISTBOX"), w!("Short"), 20, 160, WS_VSCROLL | WS_BORDER);
            let long = child(w!("LISTBOX"), w!("Long"), 260, 160, WS_VSCROLL | WS_BORDER);
            child(w!("BUTTON"), w!("After"), 20, 330, WINDOW_STYLE(0));
            let fill = |list, name: &str, rows: usize| {
                for i in 0..rows {
                    let text = HSTRING::from(format!("{name} {i}"));
                    SendMessageW(list, LB_ADDSTRING, None, Some(LPARAM(text.as_ptr() as isize)));
                }
                SendMessageW(list, LB_SETTOPINDEX, Some(WPARAM(rows - 1)), None);
                SendMessageW(list, LB_GETTOPINDEX, None, None).0 as usize
            };
            let tops = (fill(short, "Short", 40), fill(long, "Long", 4000));
            tx.send(tops).unwrap();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                DispatchMessageW(&msg);
            }
        }
    });
    let (short_top, long_top) = rx.recv_timeout(Duration::from_secs(30)).expect("the window is up");
    let pid = std::process::id();
    let target = TargetBinding {
        pid,
        start_time: win::probe::start_time(pid).unwrap(),
    };
    let mut b = win::backends(Some(target), true).unwrap();
    let scope = CaptureScope::Private {
        display: 1,
        binding: target,
        name: "e2e_windows".into(),
    };
    fn count(n: &AxNode) -> usize {
        1 + n.children.iter().map(count).sum::<usize>()
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    let (table, nodes) = loop {
        let bounds = b.capture.display_bounds(1).unwrap();
        if let Ok(plan) = privacy::plan_capture(&scope, bounds, &b.capture.windows()) {
            let frame = [plan.region[2].round() as u32, plan.region[3].round() as u32];
            let tree = b.ax.tree(target, plan.region, frame).unwrap();
            let (table, _) = privacy::element_table(&tree, target, frame);
            let after = table.iter().any(|e| e.title.as_deref() == Some("After"));
            if after || Instant::now() > deadline {
                break (table, tree.iter().map(count).sum::<usize>());
            }
        }
        assert!(Instant::now() < deadline, "no window of this process to read");
        std::thread::sleep(Duration::from_millis(200));
    };
    let titles: Vec<_> = table.iter().filter_map(|e| e.title.as_deref()).collect();
    eprintln!("offscreen e2e: tops Short {short_top} Long {long_top}; {nodes} nodes read; table {titles:?}");
    assert!(
        short_top > 0 && long_top > 3000,
        "both lists scrolled: {short_top} {long_top}"
    );
    let row = |name: &str, t: &str| t.strip_prefix(name).and_then(|i| i.trim().parse::<usize>().ok());
    for title in ["Above", "After", "Short 39", "Long 3999"] {
        assert!(titles.contains(&title), "{title} is on screen and listed: {titles:?}");
    }
    let hidden: Vec<_> = titles
        .iter()
        .filter(|t| row("Short", t).is_some_and(|i| i < short_top) || row("Long", t).is_some_and(|i| i < long_top))
        .collect();
    assert!(
        hidden.is_empty(),
        "rows scrolled out above their list are not listed: {hidden:?}"
    );
    assert!(
        nodes < 3000,
        "the scrolled-out rows used none of the read: {nodes} nodes"
    );
}

/// The fixture as a Private-mode target, once its window is there.
fn bound(fx: &Fixture) -> TargetBinding {
    let deadline = Instant::now() + Duration::from_secs(10);
    let target = loop {
        match win::find_target("freefall-fixture") {
            Ok(t) => break t,
            Err(e) if Instant::now() > deadline => panic!("{e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    assert_eq!(target.pid, fx.pid);
    target
}

/// Esc down and up, marked as the agent's own with `EXTRA_INFO`, as the user's with 0.
fn send_esc(extra: usize) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VK_ESCAPE,
    };
    let key = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VK_ESCAPE,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: extra,
            },
        },
    };
    let inputs = [key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)];
    // SAFETY: two initialized keyboard records.
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    std::thread::sleep(Duration::from_millis(50));
}

/// `client.state` `ax_focus` on a real desktop: the focused element of the
/// fixture is reported by role and name, and nothing is reported for an app
/// that does not have the focus (#1295).
#[test]
fn the_focused_element_of_the_target_is_reported_and_no_other_apps() {
    if !enabled() {
        return;
    }
    win::init().unwrap();
    let fx = fixture();
    let target = bound(&fx);
    let mut b = win::backends(Some(target), false).unwrap();
    let bounds = b.capture.display_bounds(1).unwrap();
    let frame = [bounds[2] as u32, bounds[3] as u32];
    let deadline = Instant::now() + Duration::from_secs(10);
    let field = loop {
        let tree = b.ax.tree(target, bounds, frame).unwrap();
        let (table, _) = privacy::element_table(&tree, target, frame);
        if let Some(f) = table.into_iter().find(|e| e.role == "field") {
            break f;
        }
        assert!(Instant::now() < deadline, "the fixture's text field never showed");
        std::thread::sleep(Duration::from_millis(100));
    };
    b.ax.act(target, &field, &AxAction::Focus).unwrap();
    let focus = loop {
        if let Some(f) = b.ax.focus(target).filter(|f| f.role == "field") {
            break f;
        }
        assert!(
            Instant::now() < deadline,
            "focus never reached the field: {:?}",
            b.ax.focus(target)
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    eprintln!("focus e2e: {focus:?}");
    assert_eq!(Some(focus.title.clone()), field.title.or(field.label));
    assert_eq!(focus.context, "");
    assert!(!focus.title.contains(SECRET) && !focus.context.contains(SECRET));
    assert!(b.input.pointer().is_some());
    assert_eq!(b.probe.frontmost(), Some(target));
    let me = std::process::id();
    let this = TargetBinding {
        pid: me,
        start_time: win::probe::start_time(me).unwrap(),
    };
    assert_eq!(b.ax.focus(this), None);
}

/// A program that really stops responding while its controls are read: Esc
/// twice ends the wait at once, not when UI Automation gives up (#1782).
#[test]
fn escape_twice_ends_the_wait_for_an_app_that_hangs() {
    if !enabled() {
        return;
    }
    use freefall_client_core::offthread::INTERRUPTED;
    win::init().unwrap();
    let mut fx = fixture();
    let target = bound(&fx);
    let mut b = win::backends(Some(target), false).unwrap();
    let _monitor = win::monitor::Monitor::start().unwrap();
    let mut read = || b.ax.tree(target, [120.0, 120.0, 440.0, 200.0], [440, 200]);
    assert!(!read().unwrap().is_empty(), "it answers at first");

    writeln!(fx._proc.0.stdin.as_mut().unwrap(), "hang").unwrap();
    assert_eq!(fx.out.recv_timeout(Duration::from_secs(5)).unwrap(), "hanging");
    let hung = Instant::now();
    let user = std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(1));
        send_esc(0);
        send_esc(0);
        Instant::now()
    });
    while read() != Err(INTERRUPTED.into()) {
        assert!(hung.elapsed() < Duration::from_secs(10), "no stop");
    }
    let stopped = Instant::now();
    let late = stopped.saturating_duration_since(user.join().unwrap());
    eprintln!("stopped {late:?} after Esc twice");
    assert!(late < Duration::from_secs(1), "{late:?}");
}

#[test]
fn drive_typing_readback_verifies_arrived_text_and_skips_passwords() {
    if !enabled() {
        return;
    }
    use freefall_client_core::plan::PlannedEvent;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, HBRUSH};
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
    use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, ES_AUTOVSCROLL, ES_MULTILINE,
        ES_PASSWORD, ES_READONLY, GetForegroundWindow, GetMessageW, GetWindowTextW, MSG, PostMessageW, PostQuitMessage,
        RegisterClassW, SW_SHOW, SendMessageW, SetForegroundWindow, ShowWindow, TranslateMessage, WINDOW_EX_STYLE,
        WINDOW_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WNDCLASSW, WS_BORDER, WS_CHILD, WS_POPUP, WS_VISIBLE,
    };
    use windows::core::{PCWSTR, w};

    const WM_FOCUS_CHILD: u32 = WM_APP + 1;
    const EM_SETSEL: u32 = 0x00B1;
    const EM_LIMITTEXT: u32 = 0x00C5;
    const WM_SETTEXT: u32 = 0x000C;

    extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_FOCUS_CHILD => {
                // SAFETY: owned window and child handle sent from this test.
                unsafe {
                    let _ = SetForegroundWindow(hwnd);
                    let _ = SetFocus(Some(HWND(wparam.0 as *mut _)));
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                // SAFETY: our own window.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                // SAFETY: ends this UI thread's message loop.
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            // SAFETY: default window procedure.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn text_of(h: HWND) -> String {
        let mut buf = [0u16; 256];
        // SAFETY: valid child HWND and buffer.
        let n = unsafe { GetWindowTextW(h, &mut buf) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    win::init().unwrap();
    // SAFETY: plain read so the user's window can be restored when the test finishes.
    let prev_fg = unsafe { GetForegroundWindow() }.0 as isize;
    let (tx, rx) = channel::<[isize; 6]>();
    let ui = std::thread::spawn(move || {
        // SAFETY: dedicated UI thread for a temporary Win32 window with EDIT and RichEdit controls.
        unsafe {
            let _ = LoadLibraryW(w!("msftedit.dll")).expect("msftedit.dll");
            let inst = GetModuleHandleW(None).unwrap();
            let class = w!("FreefallReadbackE2E");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: inst.into(),
                lpszClassName: class,
                hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut _),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let main = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("Freefall Readback E2E"),
                WS_POPUP | WS_BORDER | WS_VISIBLE,
                140,
                140,
                420,
                220,
                None,
                None,
                Some(inst.into()),
                None,
            )
            .unwrap();
            let child = |cls: PCWSTR, title: PCWSTR, style: u32, y: i32| {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    cls,
                    title,
                    WS_CHILD | WS_VISIBLE | WS_BORDER | WINDOW_STYLE(style),
                    12,
                    y,
                    380,
                    28,
                    Some(main),
                    None,
                    Some(inst.into()),
                    None,
                )
                .unwrap()
            };
            let edit_rw = child(w!("EDIT"), w!(""), ES_AUTOHSCROLL as u32, 12);
            let edit_ro = child(w!("EDIT"), w!("fixed"), (ES_AUTOHSCROLL | ES_READONLY) as u32, 48);
            let secret: Vec<u16> = SECRET.encode_utf16().chain(Some(0)).collect();
            let edit_pw = child(
                w!("EDIT"),
                PCWSTR(secret.as_ptr()),
                (ES_AUTOHSCROLL | ES_PASSWORD | ES_READONLY) as u32,
                84,
            );
            let rich_rw = child(w!("RICHEDIT50W"), w!(""), (ES_MULTILINE | ES_AUTOVSCROLL) as u32, 120);
            let rich_ro = child(
                w!("RICHEDIT50W"),
                w!("locked"),
                (ES_MULTILINE | ES_READONLY) as u32,
                156,
            );
            let _ = ShowWindow(main, SW_SHOW);
            let _ = SetForegroundWindow(main);
            tx.send([main, edit_rw, edit_ro, edit_pw, rich_rw, rich_ro].map(|h| h.0 as isize))
                .unwrap();
            let mut msg = MSG::default();
            while freefall_windows::hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0)
                == freefall_windows::hooks::Pumped::Message
            {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    });

    let handles = rx.recv_timeout(Duration::from_secs(5)).expect("ui window");
    let [main, edit_rw, edit_ro, edit_pw, rich_rw, rich_ro] = handles.map(|h| HWND(h as *mut _));

    struct Cleanup(isize, isize, Option<std::thread::JoinHandle<()>>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            // SAFETY: close the test window and restore the previous foreground window.
            unsafe {
                let _ = PostMessageW(Some(HWND(self.0 as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            if let Some(h) = self.2.take() {
                let _ = h.join();
            }
            if self.1 != 0 {
                // SAFETY: best-effort restore of the previous foreground window.
                unsafe {
                    let _ = SetForegroundWindow(HWND(self.1 as *mut _));
                }
            }
        }
    }
    let _cleanup = Cleanup(handles[0], prev_fg, Some(ui));

    let focus = |child: HWND| {
        // SAFETY: our own UI thread handles WM_FOCUS_CHILD synchronously.
        unsafe { SendMessageW(main, WM_FOCUS_CHILD, Some(WPARAM(child.0 as usize)), Some(LPARAM(0))) };
        let deadline = Instant::now() + Duration::from_millis(500);
        // SAFETY: plain read of the foreground window handle.
        while unsafe { GetForegroundWindow() } != main && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let me = std::process::id();
    let target = TargetBinding {
        pid: me,
        start_time: win::probe::start_time(me).unwrap(),
    };
    let mut b = win::backends(Some(target), false).unwrap();
    let type_text = |text: &str| [PlannedEvent::Unicode { text: text.into() }];

    // 1. Editable Win32 EDIT (ValuePattern): exact arrival succeeds.
    focus(edit_rw);
    assert_eq!(
        b.input
            .post(&type_text("hello 1234"), Mode::Drive, Some(target))
            .unwrap(),
        "hid-events"
    );
    assert_eq!(text_of(edit_rw), "hello 1234");

    // 2. Partial drop (EDIT capped at 5 chars receives "12345" of "123456789"):
    // SendInput accepts every record, and UIA readback catches the missing tail.
    let empty_u16 = [0u16];
    // SAFETY: valid child HWND and NUL-terminated UTF-16 string.
    unsafe {
        SendMessageW(
            edit_rw,
            WM_SETTEXT,
            Some(WPARAM(0)),
            Some(LPARAM(empty_u16.as_ptr() as isize)),
        );
        SendMessageW(edit_rw, EM_LIMITTEXT, Some(WPARAM(5)), Some(LPARAM(0)));
    }
    focus(edit_rw);
    let err = b
        .input
        .post(&type_text("123456789"), Mode::Drive, Some(target))
        .unwrap_err();
    assert!(err.contains("did not arrive"), "{err}");
    assert!(!err.contains("123456789"), "error must not leak typed text: {err}");
    assert_eq!(text_of(edit_rw), "12345");

    // 3. Read-only Win32 EDIT (ValuePattern): total drop is caught.
    focus(edit_ro);
    let err = b
        .input
        .post(&type_text("dropme"), Mode::Drive, Some(target))
        .unwrap_err();
    assert!(err.contains("did not arrive"), "{err}");
    assert!(!err.contains("dropme") && !err.contains("fixed"), "{err}");

    // 4. Read-only password field: SendInput drops the keys, yet readback
    // skips password fields entirely so it never reads the secret and succeeds.
    focus(edit_pw);
    assert_eq!(
        b.input.post(&type_text("ab"), Mode::Drive, Some(target)).unwrap(),
        "hid-events"
    );

    // 5. RichEdit (TextPattern): replacing a selected range succeeds.
    let seed: Vec<u16> = "abcdef".encode_utf16().chain(Some(0)).collect();
    // SAFETY: valid child HWND and NUL-terminated UTF-16 string.
    unsafe {
        SendMessageW(
            rich_rw,
            WM_SETTEXT,
            Some(WPARAM(0)),
            Some(LPARAM(seed.as_ptr() as isize)),
        );
        SendMessageW(rich_rw, EM_SETSEL, Some(WPARAM(2)), Some(LPARAM(4)));
    }
    focus(rich_rw);
    assert_eq!(
        b.input.post(&type_text("XY"), Mode::Drive, Some(target)).unwrap(),
        "hid-events"
    );
    assert_eq!(text_of(rich_rw), "abXYef");

    // 6. Read-only RichEdit (TextPattern): total drop is caught.
    focus(rich_ro);
    let err = b.input.post(&type_text("nope"), Mode::Drive, Some(target)).unwrap_err();
    assert!(err.contains("did not arrive"), "{err}");
    assert!(!err.contains("nope") && !err.contains("locked"), "{err}");
}
