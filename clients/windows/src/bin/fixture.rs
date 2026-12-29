//! FixtureApp for Windows: the end-to-end test's target. A borderless window
//! (no title bar, so its accessibility tree holds only these controls) with
//! a Name field, a Password field holding a known secret, and a button.
//! It prints `ready pid=N` once shown, `pressed name=TEXT` on every press of
//! the button, and exits by itself after two minutes.

//! The line `hang` on its
//! input makes it stop responding for 15 seconds; it prints `hanging` first.
//!
//! `--fields` shows five multi-line text fields instead, for typing by
//! element number: a classic Edit, a RichEdit, an Edit that ignores typed
//! characters and holds "kept", one that shows them 400 ms late, and one that
//! clears itself on Return, as a chat box does when it sends.

#[cfg(not(windows))]
fn main() {
    eprintln!("freefall-fixture is a Win32 app; it runs on Windows only");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    let fields = std::env::args().nth(1).as_deref() == Some("--fields");
    if let Err(e) = app::run(fields) {
        eprintln!("fixture: {e}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod app {
    use std::io::{BufRead, Write};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicIsize, Ordering};

    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, HBRUSH};
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
    use windows::Win32::UI::WindowsAndMessaging::{
        BN_CLICKED, BS_PUSHBUTTON, CallWindowProcW, CreateWindowExW, DefWindowProcW, DispatchMessageW, ES_AUTOHSCROLL,
        ES_AUTOVSCROLL, ES_MULTILINE, ES_PASSWORD, GWLP_WNDPROC, GetDlgCtrlID, GetDlgItem, GetMessageW,
        GetWindowLongPtrW, GetWindowTextW, HMENU, IDC_ARROW, KillTimer, LoadCursorW, MSG, PostMessageW,
        PostQuitMessage, RegisterClassW, SW_SHOW, SetTimer, SetWindowLongPtrW, SetWindowTextW, ShowWindow,
        TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CHAR, WM_COMMAND, WM_DESTROY, WM_KEYDOWN,
        WM_MOUSEWHEEL, WM_TIMER, WNDCLASSW, WNDPROC, WS_BORDER, WS_CHILD, WS_POPUP, WS_TABSTOP, WS_VISIBLE,
    };
    use windows::core::{PCWSTR, w};

    pub const NAME_ID: i32 = 1;
    pub const PASSWORD_ID: i32 = 2;
    pub const BUTTON_ID: i32 = 3;
    /// The fixture's secret: the test checks it never leaves the client.
    pub const SECRET: &str = "fixture-secret-7f3a";
    const LIFETIME_MS: u32 = 120_000;

    fn text(hwnd: HWND, id: i32) -> String {
        // SAFETY: a child of our own window; the buffer outlives the call.
        unsafe {
            let Ok(child) = GetDlgItem(Some(hwnd), id) else {
                return String::new();
            };
            let mut buf = [0u16; 512];
            let n = GetWindowTextW(child, &mut buf);
            String::from_utf16_lossy(&buf[..n.max(0) as usize])
        }
    }

    extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            WM_COMMAND
                if (wparam.0 & 0xFFFF) as i32 == BUTTON_ID && ((wparam.0 >> 16) & 0xFFFF) as u32 == BN_CLICKED =>
            {
                println!("pressed name={}", text(hwnd, NAME_ID));
                let _ = std::io::stdout().flush();
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) as u16) as i16;
                println!("wheel delta={delta}");
                let _ = std::io::stdout().flush();
                LRESULT(0)
            }
            WM_APP => {
                println!("hanging");
                let _ = std::io::stdout().flush();
                std::thread::sleep(std::time::Duration::from_secs(15));
                LRESULT(0)
            }
            WM_TIMER => {
                // SAFETY: our own window and timer.
                unsafe {
                    let _ = KillTimer(Some(hwnd), 1);
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                // SAFETY: ends this thread's message loop.
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            // SAFETY: default handling for everything else.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn child(
        parent: HWND,
        class: PCWSTR,
        title: PCWSTR,
        style: u32,
        id: i32,
        rect: [i32; 4],
    ) -> windows::core::Result<HWND> {
        // SAFETY: a child window of our own top-level window.
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                title,
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                rect[0],
                rect[1],
                rect[2],
                rect[3],
                Some(parent),
                Some(HMENU(id as isize as *mut _)),
                None,
                None,
            )
        }
    }

    /// `--fields`: the control ids of the fields that are not plain ones.
    const DEAF_ID: i32 = 3;
    const LATE_ID: i32 = 4;
    const SUBMITS_ID: i32 = 5;

    /// The Edit class's own window procedure.
    static EDIT_PROC: AtomicIsize = AtomicIsize::new(0);
    /// Characters the late field has yet to show.
    static LATE: Mutex<Vec<usize>> = Mutex::new(Vec::new());

    extern "system" fn field_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        const RETURN: usize = 0x0D;
        // SAFETY: our own fields on their own thread; EDIT_PROC was stored
        // before this procedure was set.
        unsafe {
            let edit = |msg, wparam, lparam| {
                let class_proc = std::mem::transmute::<isize, WNDPROC>(EDIT_PROC.load(Ordering::SeqCst));
                CallWindowProcW(class_proc, hwnd, msg, wparam, lparam)
            };
            match (GetDlgCtrlID(hwnd), msg) {
                (DEAF_ID, WM_CHAR) => LRESULT(0),
                (LATE_ID, WM_CHAR) => {
                    LATE.lock().unwrap().push(wparam.0);
                    SetTimer(Some(hwnd), 1, 400, None);
                    LRESULT(0)
                }
                (LATE_ID, WM_TIMER) => {
                    let _ = KillTimer(Some(hwnd), 1);
                    for unit in LATE.lock().unwrap().drain(..) {
                        edit(WM_CHAR, WPARAM(unit), LPARAM(1));
                    }
                    LRESULT(0)
                }
                (SUBMITS_ID, WM_KEYDOWN) if wparam.0 == RETURN => {
                    let _ = SetWindowTextW(hwnd, w!(""));
                    LRESULT(0)
                }
                (SUBMITS_ID, WM_CHAR) if wparam.0 == RETURN => LRESULT(0),
                _ => edit(msg, wparam, lparam),
            }
        }
    }

    fn add_fields(parent: HWND) -> windows::core::Result<()> {
        // SAFETY: loads the RichEdit class; the fields are ours.
        unsafe {
            LoadLibraryW(w!("Msftedit.dll"))?;
            for id in 1..=SUBMITS_ID {
                let class = if id == 2 { w!("RICHEDIT50W") } else { w!("EDIT") };
                let style = (WS_BORDER | WS_TABSTOP).0 | (ES_MULTILINE | ES_AUTOVSCROLL) as u32;
                let text = if id == DEAF_ID { w!("kept") } else { w!("") };
                let field = child(parent, class, text, style, id, [12, 78 * id - 66, 414, 66])?;
                if id >= DEAF_ID {
                    EDIT_PROC.store(GetWindowLongPtrW(field, GWLP_WNDPROC), Ordering::SeqCst);
                    SetWindowLongPtrW(field, GWLP_WNDPROC, field_proc as *const () as isize);
                }
            }
        }
        Ok(())
    }

    pub fn run(fields: bool) -> windows::core::Result<()> {
        // SAFETY: a plain Win32 window on this thread with its message loop.
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = w!("FreefallFixture");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: class,
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as isize as *mut _),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("Freefall Fixture"),
                WS_POPUP | WS_BORDER | WS_VISIBLE,
                120,
                120,
                440,
                if fields { 410 } else { 200 },
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            if fields {
                add_fields(hwnd)?;
            } else {
                child(hwnd, w!("STATIC"), w!("Name"), 0, 100, [12, 16, 80, 20])?;
                child(
                    hwnd,
                    w!("EDIT"),
                    w!(""),
                    (WS_BORDER | WS_TABSTOP).0 | ES_AUTOHSCROLL as u32,
                    NAME_ID,
                    [100, 12, 300, 26],
                )?;
                child(hwnd, w!("STATIC"), w!("Password"), 0, 101, [12, 56, 80, 20])?;
                let secret: Vec<u16> = SECRET.encode_utf16().chain(Some(0)).collect();
                child(
                    hwnd,
                    w!("EDIT"),
                    PCWSTR(secret.as_ptr()),
                    (WS_BORDER | WS_TABSTOP).0 | (ES_PASSWORD | ES_AUTOHSCROLL) as u32,
                    PASSWORD_ID,
                    [100, 52, 300, 26],
                )?;
                child(
                    hwnd,
                    w!("BUTTON"),
                    w!("Press me"),
                    WS_TABSTOP.0 | BS_PUSHBUTTON as u32,
                    BUTTON_ID,
                    [100, 110, 140, 34],
                )?;
            }
            let _ = ShowWindow(hwnd, SW_SHOW);
            SetTimer(Some(hwnd), 1, LIFETIME_MS, None);
            let window = hwnd.0 as isize;
            std::thread::spawn(move || {
                for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                    if line.trim() == "hang" {
                        // A message to our own window.
                        let _ = PostMessageW(Some(HWND(window as *mut _)), WM_APP, WPARAM(0), LPARAM(0));
                    }
                }
            });
            println!("ready pid={}", std::process::id());
            let _ = std::io::stdout().flush();
            let mut msg = MSG::default();
            // 0 is WM_QUIT and -1 an error: both end the loop (never spin on -1).
            while freefall_windows::hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0)
                == freefall_windows::hooks::Pumped::Message
            {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        Ok(())
    }
}
