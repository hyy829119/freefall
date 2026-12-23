//! The Windows app: a tray icon, the command popover above it and the
//! companion beside the pointer, all on one UI thread. Each asked task runs
//! on a worker thread with the real Windows backends and reports back
//! through a channel (`WM_APP_EVENT` wakes this thread).

mod features;
mod setup;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use freefall_client_core::protocol::Mode;
use freefall_client_core::session::ClientConfig;
use freefall_client_core::transport::WsTransport;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_SIZE_U, D2D1_ALPHA_MODE_UNKNOWN, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_FEATURE_LEVEL_DEFAULT, D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_PRESENT_OPTIONS_NONE,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
    ID2D1HwndRenderTarget,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, EndPaint, GetDC, HBRUSH,
    HDC, HFONT, InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT, ReleaseDC, SelectObject, SetBkMode, SetTextColor,
    TRANSPARENT, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, IsWindowEnabled, SetFocus, VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::Shell::{
    DefSubclassProc, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    NOTIFYICONIDENTIFIER, RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconGetRect, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use super::audio::{MicCapture, VoicePlayer};
use super::draw_overlay::{DrawOverlay, OverlayAction};
use super::render::{Renderer, wide};
use super::speech::Speaker;
use super::surface::Surface;
use super::system;
use crate::ui::app_notes;
use crate::ui::brain::ChatGptSignIn;
use crate::ui::companion;
use crate::ui::draw::{Hit, Scene};
use crate::ui::draw_board::DrawBoard;
use crate::ui::grounding_models::GroundingInstall;
use crate::ui::i18n::{self, tr};
use crate::ui::memory::MemoryStore;
use crate::ui::model::{Model, SessionEvent, Status};
use crate::ui::onboarding;
use crate::ui::popover;
use crate::ui::speech_models::SpeechInstall;
use crate::ui::store::{CaptureDisplay, CaptureMode, Settings, Store};
use crate::ui::theme::{BuddyState, Palette, Rgba, ThemeMode};
use crate::ui::top_bar::{self, TopBarFacts};
use crate::ui::vocab::{self, MicTestState};
use crate::ui::worker::{self, WorkerCmd};
use crate::ui::{history, settings};
use crate::win;
use features::BgMsg;
use setup::{Field, KeyChecked, SetupState};

const WM_APP_EVENT: u32 = WM_APP + 1;
const WM_APP_TRAY: u32 = WM_APP + 2;
const WM_APP_SUBMIT: u32 = WM_APP + 3;
const WM_APP_HIDE: u32 = WM_APP + 4;
const WM_APP_OPEN: u32 = WM_APP + 5;
const TIMER_FRAME: usize = 1;
const HOTKEY_OPEN_ID: i32 = 1;
const HOTKEY_TALK_ID: i32 = 2;
const HOTKEY_STOP_ID: i32 = 3;
const TRAY_ID: u32 = 1;
const MENU_OPEN: usize = 1;
const MENU_COMPANION: usize = 2;
const MENU_QUIT: usize = 3;
const POPOVER_CLASS: PCWSTR = w!("FreefallPopover");
const OVERLAY_CLASS: PCWSTR = w!("FreefallCompanion");
const TOPBAR_CLASS: PCWSTR = w!("FreefallTopBar");
const PAGE_CLASS: PCWSTR = w!("FreefallWindow");
const MENU_SETTINGS: usize = 4;
const MENU_HISTORY: usize = 5;
const MENU_UPDATE: usize = 6;
const MENU_CLEAR_DRAWINGS: usize = 7;
const MENU_ONBOARDING: usize = 8;
const MENU_TOP_BAR: usize = 9;
const MENU_RESTART_ADMIN: usize = 10;
const EM_SETSEL: u32 = 0x00B1;

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    /// The last window in front that is not Freefall's or the taskbar's:
    /// where Background mode acts and what an answer would go into.
    static LAST_FOREGROUND: Cell<isize> = const { Cell::new(0) };
    static RESTORING_FOCUS: Cell<bool> = const { Cell::new(false) };
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn opt_str_hash(s: Option<&str>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

struct Companion {
    hwnd: HWND,
    surface: Option<Surface>,
    /// The Drop's tip, physical pixels.
    tip: (f64, f64),
    tip_ready: bool,
    velocity: (f64, f64),
    click_through: bool,
    hover: Option<Hit>,
    scene: Scene,
    origin: (i32, i32),
}

struct TopBar {
    hwnd: HWND,
    surface: Option<Surface>,
    scene: Scene,
    hover: Option<Hit>,
    /// Mouse-down hit on the top bar; `WM_LBUTTONUP` fires only if it matches `pressed`.
    pressed: Option<Hit>,
    origin: (i32, i32),
    scale: f32,
    work: RECT,
    monitor_count: usize,
    visible: bool,
    dirty: bool,
    last_sig: u64,
    /// App-clock deadline until which the display switcher pill shows a confirmation border.
    display_flash_until: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageKind {
    History,
    Settings,
    Onboarding,
}

impl PageKind {
    /// The window title, in English (shown through `tr`).
    fn title(self) -> &'static str {
        match self {
            PageKind::History => "Freefall History",
            PageKind::Settings => "Freefall Settings",
            PageKind::Onboarding => "Set up Freefall",
        }
    }
}

/// Origin tag on `App::events` so stale probes or retiring workers cannot corrupt a newer session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EventSource {
    Probe(u64),
    Worker(u64),
}

/// The History and Settings windows.
struct Page {
    kind: PageKind,
    hwnd: HWND,
    target: Option<ID2D1HwndRenderTarget>,
    scene: Scene,
    scale: f32,
    history: history::View,
    settings: settings::View,
    setup: SetupState,
    fields: Vec<Field>,
    max_scroll: f32,
}

struct App {
    pages: Vec<Page>,
    popover: HWND,
    edit: HWND,
    renderer: Renderer,
    target: Option<ID2D1HwndRenderTarget>,
    scene: Scene,
    palette: Palette,
    scale: f32,
    model: Model,
    store: Store,
    settings: Settings,
    events: Receiver<(EventSource, SessionEvent)>,
    sender: Sender<(EventSource, SessionEvent)>,
    probe_gen: u64,
    worker_gen: u64,
    stop: Arc<AtomicBool>,
    clock: Instant,
    brain: Option<Child>,
    brain_started: Option<Instant>,
    companion: Companion,
    top_bar: TopBar,
    edit_brush: HBRUSH,
    edit_font: HFONT,
    edit_font_scale: f32,
    /// True while `self.edit` holds text auto-synced from voice transcription.
    edit_voice_synced: bool,
    /// Guard against `EN_CHANGE` fired synchronously by our own `SetWindowTextW`.
    setting_edit_text: bool,
    tray_icon: Option<HICON>,
    app_icon_big: Option<HICON>,
    app_icon_small: Option<HICON>,
    tray_state: Option<BuddyState>,
    win_event_hook: HWINEVENTHOOK,
    /// Popover bottom edge when it opens above the taskbar (kept as it grows).
    anchor_bottom: Option<i32>,
    shown_at: Instant,
    /// Accounts with a key in Credential Manager.
    saved_keys: Vec<&'static str>,
    /// What the brain the app started runs with (model and keys), to see a change.
    brain_fingerprint: Option<u64>,
    brain_bundled: bool,
    brain_port: u16,
    /// Key values of that brain, kept out of anything shown.
    brain_secrets: Vec<String>,
    /// The owner token of the brain the app started (in its environment
    /// only): proved, never sent, in session.create (core/src/owner.rs).
    brain_token: Option<String>,
    /// The brain the app started stopped: not again until a retry or a change.
    brain_failed: bool,
    /// Why it stopped, in one sentence (kept over later connection checks).
    brain_why: Option<String>,
    checks_tx: Sender<KeyChecked>,
    checks: Receiver<KeyChecked>,
    chatgpt_sign_in: ChatGptSignIn,
    chatgpt_tx: Sender<ChatGptSignIn>,
    chatgpt_rx: Receiver<ChatGptSignIn>,
    bg_tx: Sender<BgMsg>,
    bg_rx: Receiver<BgMsg>,
    worker_tx: Option<Sender<WorkerCmd>>,
    worker_alive: Arc<AtomicBool>,
    worker_mode: Option<Mode>,
    draw_paused: Arc<AtomicBool>,
    smooth_pointer_flag: Arc<AtomicBool>,
    cursor_speed_bits: Arc<AtomicU64>,
    file_search_mode: Arc<AtomicU8>,
    barge_in_flag: Arc<AtomicBool>,
    mic_auto_stop_gen: Arc<AtomicU64>,
    mic_listen_gen: u64,
    mic_chunks_sent: Arc<AtomicU32>,
    mic_streamed_speech: Arc<AtomicBool>,
    mic_vad_snapshot: Arc<std::sync::Mutex<Option<crate::ui::aec::VadSnapshot>>>,
    draw_board: DrawBoard,
    draw_overlay: Option<DrawOverlay>,
    voice_player: VoicePlayer,
    speaker: Speaker,
    mic: Option<MicCapture>,
    mic_level_bits: Arc<AtomicU32>,
    mic_test: MicTestState,
    mic_test_pcm: Option<Arc<Mutex<Vec<u8>>>>,
    mic_test_started: Option<Instant>,
    mic_test_gen: u64,
    vocab_entries: Vec<(String, String)>,
    vocab_error: Option<String>,
    wants_live: bool,
    talk_held: bool,
    talk_vk: u16,
    talk_hotkey_display: String,
    speech_install: SpeechInstall,
    speech_child: Option<Child>,
    speech_picking: bool,
    speech_job_id: u64,
    speech_status_gen: u64,
    grounding_install: GroundingInstall,
    grounding_child: Option<Child>,
    grounding_picking: bool,
    grounding_job_id: u64,
    grounding_status_gen: u64,
    memory: MemoryStore,
    app_notes: app_notes::Answer,
    app_notes_error: Option<String>,
    update_status: Option<String>,
    update_url: Option<String>,
    esc_was_down: bool,
    last_esc_at: Option<f64>,
    enter_was_down: bool,
    last_tick: f64,
    field_brushes: HashMap<u32, HBRUSH>,
    demo: onboarding::Demo,
    demo_instant: bool,
    hotkey_note: Option<String>,
    audio_hotplug: crate::ui::aec::AudioHotplugTracker,
    watchdog: crate::ui::doctor::ReconnectWatchdog,
    local_actions: crate::ui::local_actions::LocalActionStore,
    doctor_report: Option<crate::ui::doctor::DoctorReport>,
    doctor_summary: Option<String>,
    diagnostics_note: Option<String>,
    frames: u32,
    frame_timer_ms: u32,
    last_brain_poll: f64,
    last_overlay_sync: f64,
    last_top_bar_sync: f64,
    last_perm_poll: f64,
    last_cursor_pos: (i32, i32),
    companion_settled: bool,
}

/// Run the app. Returns the process exit code.
pub fn run() -> i32 {
    if let Err(e) = win::init_sta() {
        eprintln!("{e}");
        return 1;
    }
    let replace_pid = crate::brain::parse_replace_pid(std::env::args().skip(1));
    let show_after_handoff = replace_pid.is_some();
    // SAFETY: Win32 setup on this thread; everything created here lives until exit.
    unsafe {
        if let Some(old_pid) = replace_pid
            && old_pid != std::process::id()
            && FindWindowW(POPOVER_CLASS, None).is_ok_and(|h| win::probe::pid_of(h) == old_pid)
        {
            // Handoff from a standard instance restarting as administrator: wait
            // until that outgoing Freefall process has fully exited (so its brain,
            // hotkeys, tray icon, and popover window are all released cleanly).
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
            if let Ok(proc_handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, old_pid) {
                let _ = WaitForSingleObject(proc_handle, 8_000);
                let _ = CloseHandle(proc_handle);
            }
            for _ in 0..20 {
                match FindWindowW(POPOVER_CLASS, None) {
                    Ok(h) if win::probe::pid_of(h) == old_pid => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    _ => break,
                }
            }
        }
        // One Freefall per session: a second launch opens the first one's popover.
        if let Ok(h) = FindWindowW(POPOVER_CLASS, None) {
            let _ = PostMessageW(Some(h), WM_APP_OPEN, WPARAM(0), LPARAM(0));
            return 0;
        }
        match setup(show_after_handoff) {
            Ok(()) => {}
            Err(e) => {
                let text = wide(&format!("{}: {e}", tr("Freefall could not start")));
                MessageBoxW(None, PCWSTR(text.as_ptr()), w!("Freefall"), MB_ICONERROR);
                return 1;
            }
        }
        let mut msg = MSG::default();
        while crate::hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0) == crate::hooks::Pumped::Message {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    APP.with(|a| {
        if let Some(mut app) = a.borrow_mut().take() {
            app.shutdown();
        }
    });
    0
}

unsafe fn setup(show_after_handoff: bool) -> Result<(), String> {
    let e = |e: windows::core::Error| e.to_string();
    // SAFETY: Win32 setup on the UI thread.
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None).map_err(e)?.into();
        let cursor = LoadCursorW(None, IDC_ARROW).map_err(e)?;
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DROPSHADOW | CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(popover_proc),
            hInstance: instance,
            hCursor: cursor,
            lpszClassName: POPOVER_CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return Err("cannot register the popover window".into());
        }
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(overlay_proc),
            hInstance: instance,
            hCursor: cursor,
            lpszClassName: OVERLAY_CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return Err("cannot register the companion window".into());
        }
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(top_bar_proc),
            hInstance: instance,
            hCursor: cursor,
            lpszClassName: TOPBAR_CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return Err("cannot register the top control bar window".into());
        }
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(page_proc),
            hInstance: instance,
            hCursor: cursor,
            lpszClassName: PAGE_CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return Err("cannot register the settings window".into());
        }
        TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        let popover = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            POPOVER_CLASS,
            w!("Freefall"),
            WS_POPUP | WS_CLIPCHILDREN,
            0,
            0,
            360,
            400,
            None,
            None,
            Some(instance),
            None,
        )
        .map_err(e)?;
        let edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(0x0080 /* ES_AUTOHSCROLL */),
            0,
            0,
            100,
            20,
            Some(popover),
            None,
            Some(instance),
            None,
        )
        .map_err(e)?;
        let _ = SetWindowSubclass(edit, Some(edit_proc), 1, 0);
        let companion = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            OVERLAY_CLASS,
            w!("Freefall companion"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(instance),
            None,
        )
        .map_err(e)?;
        let top_bar_hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            TOPBAR_CLASS,
            w!("Freefall control bar"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(instance),
            None,
        )
        .map_err(e)?;
        // Freefall's own windows never go to the brain in a frame.
        let _ = SetWindowDisplayAffinity(popover, WDA_EXCLUDEFROMCAPTURE);
        let _ = SetWindowDisplayAffinity(companion, WDA_EXCLUDEFROMCAPTURE);
        let _ = SetWindowDisplayAffinity(top_bar_hwnd, WDA_EXCLUDEFROMCAPTURE);
        let _ = DwmSetWindowAttribute(
            popover,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &DWMWCP_ROUND as *const _ as *const _,
            size_of::<i32>() as u32,
        );
        let win_event_hook = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(foreground_changed),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );

        let store = Store::new(system::data_dir());
        let settings = store.settings();
        i18n::set(settings.language);
        let (tx, rx) = channel();
        let renderer = Renderer::new().map_err(e)?;
        let palette = Palette::for_theme(settings.theme, system::appearance());
        let draw_overlay = DrawOverlay::new(
            instance,
            settings.drawings_visible && settings.capture_mode != CaptureMode::App,
        )
        .ok();
        let voice_player = VoicePlayer::new();
        let speaker = Speaker::new(voice_player.clone());
        let memory = MemoryStore::open(MemoryStore::default_dir());

        let mut model = Model::new("Ctrl+Space", false, store.history());
        model.running_as_admin = win::probe::elevated(std::process::id()) == Some(true);
        if model.running_as_admin {
            // Allow standard-integrity shortcut launches to wake an elevated popover via WM_APP_OPEN.
            let _ = ChangeWindowMessageFilterEx(popover, WM_APP_OPEN, MSGFLT_ALLOW, None);
        }
        model.mode = settings.mode;
        model.drive_consent = settings.drive_consent;
        model.capture_mode = settings.capture_mode;
        model.private_app = settings.private_app.clone();
        model.confirm_countdown_s = settings.countdown as f64;
        let (checks_tx, checks) = channel();
        let (chatgpt_tx, chatgpt_rx) = channel();
        let (bg_tx, bg_rx) = channel();
        let app_icon_big = make_drop_icon(&renderer, &palette, 48.0);
        let app_icon_small = make_drop_icon(&renderer, &palette, 16.0);
        let draw_paused = Arc::new(AtomicBool::new(!settings.drawing_on));
        let mut draw_board = DrawBoard::new();
        draw_board.paused = !settings.drawing_on;
        let smooth_pointer_flag = Arc::new(AtomicBool::new(settings.smooth_pointer));
        let cursor_speed_bits = Arc::new(AtomicU64::new(settings.cursor_speed.factor().to_bits()));
        let file_search_mode = Arc::new(AtomicU8::new(settings.file_search.as_u8()));
        let barge_in_flag = Arc::new(AtomicBool::new(false));
        let mic_auto_stop_gen = Arc::new(AtomicU64::new(0));
        let mic_chunks_sent = Arc::new(AtomicU32::new(0));
        let mic_streamed_speech = Arc::new(AtomicBool::new(false));
        let mic_vad_snapshot = Arc::new(std::sync::Mutex::new(None));
        let vocab_entries = vocab::load_entries(&vocab::brain_data_dir());

        let local_actions = crate::ui::local_actions::LocalActionStore::load(
            &crate::ui::local_actions::LocalActionStore::file_path(&system::data_dir()),
        );
        let app = App {
            pages: Vec::new(),
            popover,
            edit,
            renderer,
            target: None,
            scene: Scene::default(),
            palette,
            scale: GetDpiForWindow(popover).max(96) as f32 / 96.0,
            model,
            store,
            settings,
            events: rx,
            sender: tx,
            probe_gen: 0,
            worker_gen: 0,
            stop: Arc::new(AtomicBool::new(false)),
            clock: Instant::now(),
            brain: None,
            brain_started: None,
            companion: Companion {
                hwnd: companion,
                surface: None,
                tip: (0.0, 0.0),
                tip_ready: false,
                velocity: (0.0, 0.0),
                click_through: true,
                hover: None,
                scene: Scene::default(),
                origin: (0, 0),
            },
            top_bar: TopBar {
                hwnd: top_bar_hwnd,
                surface: None,
                scene: Scene::default(),
                hover: None,
                pressed: None,
                origin: (0, 0),
                scale: 1.0,
                work: RECT::default(),
                monitor_count: 1,
                visible: false,
                dirty: true,
                last_sig: 0,
                display_flash_until: 0.0,
            },
            edit_brush: HBRUSH::default(),
            edit_font: HFONT::default(),
            edit_font_scale: 0.0,
            edit_voice_synced: false,
            setting_edit_text: false,
            tray_icon: None,
            app_icon_big,
            app_icon_small,
            tray_state: None,
            win_event_hook,
            anchor_bottom: None,
            shown_at: Instant::now(),
            saved_keys: Vec::new(),
            brain_fingerprint: None,
            brain_bundled: false,
            brain_port: 8765,
            brain_secrets: Vec::new(),
            brain_token: None,
            brain_failed: false,
            brain_why: None,
            checks_tx,
            checks,
            chatgpt_sign_in: ChatGptSignIn::Unchecked,
            chatgpt_tx,
            chatgpt_rx,
            bg_tx,
            bg_rx,
            worker_tx: None,
            worker_alive: Arc::new(AtomicBool::new(false)),
            worker_mode: None,
            smooth_pointer_flag,
            cursor_speed_bits,
            file_search_mode,
            barge_in_flag,
            mic_auto_stop_gen,
            mic_listen_gen: 0,
            mic_chunks_sent,
            mic_streamed_speech,
            mic_vad_snapshot,
            draw_paused,
            draw_board,
            draw_overlay,
            voice_player,
            speaker,
            mic: None,
            mic_level_bits: Arc::new(AtomicU32::new(0)),
            mic_test: MicTestState::Idle,
            mic_test_pcm: None,
            mic_test_started: None,
            mic_test_gen: 0,
            vocab_entries,
            vocab_error: None,
            wants_live: false,
            talk_held: false,
            talk_vk: 0,
            talk_hotkey_display: "Ctrl+Space".into(),
            speech_install: SpeechInstall::new(),
            speech_child: None,
            speech_picking: false,
            speech_job_id: 0,
            speech_status_gen: 0,
            grounding_install: GroundingInstall::new(),
            grounding_child: None,
            grounding_picking: false,
            grounding_job_id: 0,
            grounding_status_gen: 0,
            memory,
            app_notes: app_notes::Answer::default(),
            app_notes_error: None,
            update_status: None,
            update_url: None,
            esc_was_down: false,
            last_esc_at: None,
            enter_was_down: false,
            last_tick: 0.0,
            field_brushes: HashMap::new(),
            demo: onboarding::Demo::Idle,
            demo_instant: false,
            hotkey_note: None,
            audio_hotplug: crate::ui::aec::AudioHotplugTracker::new(),
            watchdog: crate::ui::doctor::ReconnectWatchdog::default(),
            local_actions,
            doctor_report: None,
            doctor_summary: None,
            diagnostics_note: None,
            frames: 0,
            frame_timer_ms: 0,
            last_brain_poll: 0.0,
            last_overlay_sync: 0.0,
            last_top_bar_sync: 0.0,
            last_perm_poll: 0.0,
            last_cursor_pos: (i32::MIN, i32::MIN),
            companion_settled: false,
        };
        APP.with(|a| *a.borrow_mut() = Some(app));
        with_app(|app| {
            app.register_shortcuts();
            app.model.notice = app.hotkey_note.clone();
            app.apply_theme();
            app.sync_capture_affinity();
            app.sync_draw_overlay_capture();
            app.add_tray(NIM_ADD);
            app.refresh_keys();
            app.refresh_disclosure();
            if app.settings.update_daily {
                app.check_updates(false);
            }
            if app.settings.onboarded {
                app.check_brain();
                if show_after_handoff {
                    app.show_popover();
                }
            } else {
                // First run: nothing connects before the setup is done, as on macOS.
                app.open_onboarding(false);
            }
            app.relayout();
            app.sync_frame_timer();
        });
        Ok(())
    }
}

fn make_drop_icon(renderer: &Renderer, palette: &Palette, px: f32) -> Option<HICON> {
    let pad = (px * 0.08).max(1.5);
    let k = (px - 2.0 * pad) / 22.0;
    let mut scene = Scene::default();
    scene.push(crate::ui::draw::Op::Drop {
        x: pad - 3.0 * k,
        y: pad - 3.0 * k,
        size: 28.0 * k,
        state: BuddyState::Idle,
        shimmer: None,
    });
    let surface = Surface::new(renderer, px, px, 1.0).ok()?;
    surface.paint(renderer, &scene, palette).ok()?;
    surface.icon().ok()
}

/// Run `f` with the app unless it is already borrowed (a message sent
/// while a handler runs): those fall back to the default handling.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

impl App {
    fn now(&self) -> f64 {
        self.clock.elapsed().as_secs_f64()
    }

    fn visible(&self) -> bool {
        // SAFETY: plain query.
        unsafe { IsWindowVisible(self.popover).as_bool() }
    }

    fn apply_theme(&mut self) {
        let next = Palette::for_theme(self.settings.theme, system::appearance());
        let changed = next != self.palette || self.edit_brush.is_invalid();
        self.palette = next;
        if !changed {
            self.relayout_pages();
            return;
        }
        let p = self.palette;
        // SAFETY: window attributes and GDI objects owned by the app.
        unsafe {
            let dark: i32 = (p.appearance == crate::ui::theme::Appearance::Dark) as i32;
            let _ = DwmSetWindowAttribute(
                self.popover,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const _ as *const _,
                size_of::<i32>() as u32,
            );
            let border = COLORREF(p.hairline_strong.over(p.surface).colorref());
            let _ = DwmSetWindowAttribute(
                self.popover,
                DWMWA_BORDER_COLOR,
                &border as *const _ as *const _,
                size_of::<COLORREF>() as u32,
            );
            let _ = SetWindowPos(
                self.popover,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
            if !self.edit_brush.is_invalid() {
                let _ = DeleteObject(self.edit_brush.into());
            }
            self.edit_brush = CreateSolidBrush(COLORREF(p.surface_sunken.colorref()));
        }
        self.tray_state = None;
        self.top_bar.dirty = true;
        self.refresh_tray();
        self.relayout_pages();
        for i in 0..self.pages.len() {
            self.style_page(i);
            // Repaint native EDIT children after sync_fields so their background,
            // text, and placeholder colours switch immediately with the Direct2D surface.
            // SAFETY: our own child edit controls.
            unsafe {
                for f in &self.pages[i].fields {
                    let _ = InvalidateRect(Some(f.hwnd), None, true);
                }
            }
        }
        self.invalidate();
    }

    fn invalidate(&self) {
        // SAFETY: plain repaint requests.
        unsafe {
            let _ = InvalidateRect(Some(self.popover), None, false);
            let _ = InvalidateRect(Some(self.edit), None, true);
        }
    }

    // ---- tray ----

    fn tray_data(&self) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.popover,
            uID: TRAY_ID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_APP_TRAY,
            hIcon: self.tray_icon.unwrap_or_default(),
            ..Default::default()
        };
        let (word, _) = self.model.status_word();
        let tip: Vec<u16> = tr(&format!("Freefall: {word}")).encode_utf16().take(127).collect();
        nid.szTip[..tip.len()].copy_from_slice(&tip);
        nid
    }

    fn add_tray(&mut self, how: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE) {
        self.tray_state = None;
        self.top_bar.dirty = true;
        self.refresh_tray();
        // SAFETY: the data points at our window and icon.
        unsafe {
            let _ = Shell_NotifyIconW(how, &self.tray_data());
        }
    }

    /// The tray icon is the Drop, in its state's colour (as the Mac menu-bar icon).
    fn refresh_tray(&mut self) {
        let state = match self.model.buddy {
            BuddyState::Idle | BuddyState::Done => BuddyState::Idle,
            s => s,
        };
        if self.tray_state == Some(state) {
            return;
        }
        // SAFETY: plain metrics query.
        let px = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16) as f32;
        let pad = (px * 0.08).max(1.5);
        let k = (px - 2.0 * pad) / 22.0;
        let mut scene = Scene::default();
        scene.push(crate::ui::draw::Op::Drop {
            x: pad - 3.0 * k,
            y: pad - 3.0 * k,
            size: 28.0 * k,
            state,
            shimmer: None,
        });
        if let Ok(surface) = Surface::new(&self.renderer, px, px, 1.0)
            && surface.paint(&self.renderer, &scene, &self.palette).is_ok()
            && let Ok(icon) = surface.icon()
        {
            if let Some(old) = self.tray_icon.replace(icon) {
                // SAFETY: the old icon is no longer shown once replaced below.
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &self.tray_data());
                    let _ = DestroyIcon(old);
                }
            }
            self.tray_state = Some(state);
        }
        // SAFETY: as above.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &self.tray_data());
        }
    }

    fn tray_menu(&mut self) {
        // SAFETY: a menu shown and destroyed here.
        unsafe {
            let Ok(menu) = CreatePopupMenu() else { return };
            let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN, PCWSTR(wide(&tr("Open Freefall")).as_ptr()));
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                MENU_HISTORY,
                PCWSTR(wide(&tr("History\u{2026}")).as_ptr()),
            );
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                MENU_SETTINGS,
                PCWSTR(wide(&tr("Settings\u{2026}")).as_ptr()),
            );
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                MENU_ONBOARDING,
                PCWSTR(wide(&tr("Setup guide\u{2026}")).as_ptr()),
            );
            let check = if self.settings.show_companion {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
            let _ = AppendMenuW(
                menu,
                MF_STRING | check,
                MENU_COMPANION,
                PCWSTR(wide(&tr("Show the companion")).as_ptr()),
            );
            let bar_check = if self.settings.show_top_bar {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
            let _ = AppendMenuW(
                menu,
                MF_STRING | bar_check,
                MENU_TOP_BAR,
                PCWSTR(wide(&tr("Show top control bar")).as_ptr()),
            );
            if !self.draw_board.is_empty() {
                let _ = AppendMenuW(
                    menu,
                    MF_STRING,
                    MENU_CLEAR_DRAWINGS,
                    PCWSTR(wide(&tr("Clear drawings")).as_ptr()),
                );
            }
            let _ = AppendMenuW(
                menu,
                MF_STRING,
                MENU_UPDATE,
                PCWSTR(wide(&tr("Check for Updates\u{2026}")).as_ptr()),
            );
            if self.model.running_as_admin {
                let _ = AppendMenuW(
                    menu,
                    MF_STRING | MF_GRAYED,
                    0,
                    PCWSTR(wide(&tr("Running as administrator")).as_ptr()),
                );
            } else {
                let _ = AppendMenuW(
                    menu,
                    MF_STRING,
                    MENU_RESTART_ADMIN,
                    PCWSTR(wide(&tr("Restart as administrator")).as_ptr()),
                );
            }
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, PCWSTR(wide(&tr("Quit Freefall")).as_ptr()));
            let mut p = POINT::default();
            let _ = GetCursorPos(&mut p);
            let _ = SetForegroundWindow(self.popover);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
                p.x,
                p.y,
                None,
                self.popover,
                None,
            );
            let _ = DestroyMenu(menu);
            // Re-post event wakeup in case WM_APP_EVENT arrived while TrackPopupMenu held APP.
            let _ = PostMessageW(Some(self.popover), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            match cmd.0 as usize {
                MENU_OPEN => self.show_popover(),
                MENU_HISTORY => self.open_page(PageKind::History),
                MENU_SETTINGS => self.open_page(PageKind::Settings),
                MENU_ONBOARDING => self.open_onboarding(true),
                MENU_COMPANION => {
                    self.settings.show_companion = !self.settings.show_companion;
                    self.store.save_settings(&self.settings);
                    if !self.settings.show_companion {
                        let _ = ShowWindow(self.companion.hwnd, SW_HIDE);
                    }
                    self.relayout_pages();
                }
                MENU_TOP_BAR => {
                    self.settings.show_top_bar = !self.settings.show_top_bar;
                    self.store.save_settings(&self.settings);
                    self.top_bar.dirty = true;
                    if !self.settings.show_top_bar {
                        self.top_bar.visible = false;
                        let _ = ShowWindow(self.top_bar.hwnd, SW_HIDE);
                    }
                    self.relayout_pages();
                }
                MENU_CLEAR_DRAWINGS => self.clear_drawings_by_user(),
                MENU_UPDATE => {
                    self.check_updates(true);
                    self.open_page(PageKind::Settings);
                    if let Some(i) = self.pages.iter().position(|p| p.kind == PageKind::Settings) {
                        self.pages[i].settings.tab = 6;
                        self.layout_page(i);
                    }
                }
                MENU_RESTART_ADMIN => self.restart_as_admin(),
                MENU_QUIT => PostQuitMessage(0),
                _ => {}
            }
        }
    }

    fn restart_as_admin(&mut self) {
        if self.model.running_as_admin {
            return;
        }
        match system::relaunch_as_admin(self.popover) {
            system::RelaunchOutcome::Launched => {
                self.model.uipi_note = None;
                // SAFETY: exits this standard instance so the elevated instance takes over cleanly.
                unsafe { PostQuitMessage(0) };
            }
            system::RelaunchOutcome::Canceled => {
                self.model.notice = Some("Administrator restart was canceled.".into());
                self.relayout();
            }
            system::RelaunchOutcome::Failed => {
                self.model.notice = Some("Could not restart Freefall as administrator.".into());
                self.relayout();
            }
        }
    }

    // ---- popover ----

    fn show_popover(&mut self) {
        if self.model.status != Status::Connected && self.model.current.is_none() {
            self.check_brain();
        }
        self.refresh_target_app();
        // SAFETY: positioning and showing our own window.
        unsafe {
            let ident = NOTIFYICONIDENTIFIER {
                cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
                hWnd: self.popover,
                uID: TRAY_ID,
                ..Default::default()
            };
            let mut cursor = POINT::default();
            let _ = GetCursorPos(&mut cursor);
            let icon = Shell_NotifyIconGetRect(&ident).ok();
            let at = icon
                .map(|r| POINT {
                    x: (r.left + r.right) / 2,
                    y: (r.top + r.bottom) / 2,
                })
                .unwrap_or(cursor);
            let (work, _) = system::monitor_at(at);
            self.scale = system::scale_at(at);
            self.relayout_scene();
            let w = (popover::WIDTH * self.scale).ceil() as i32;
            let h = (self.scene.height * self.scale).ceil() as i32;
            let gap = (12.0 * self.scale) as i32;
            let x = (at.x - w / 2).clamp(work.left + gap, (work.right - w - gap).max(work.left));
            let (y, anchor) = if at.y >= work.bottom - gap {
                (work.bottom - h - gap, Some(work.bottom - gap))
            } else if at.y <= work.top + gap {
                (work.top + gap, None)
            } else {
                // No tray (opened from the shortcut): bottom right, above the taskbar.
                (work.bottom - h - gap, Some(work.bottom - gap))
            };
            let x = if icon.is_none() { work.right - w - gap } else { x };
            self.anchor_bottom = anchor;
            let _ = SetWindowPos(self.popover, Some(HWND_TOPMOST), x, y, w, h, SWP_SHOWWINDOW);
            self.shown_at = Instant::now();
            let _ = SetForegroundWindow(self.popover);
            let _ = SetFocus(Some(self.edit));
        }
        self.relayout();
        self.sync_frame_timer();
    }

    /// Open (or toggle closed) the command popover centered directly below the top-center bar.
    fn show_popover_below_top_bar(&mut self) {
        if self.visible() {
            self.hide_popover();
            return;
        }
        if self.model.status != Status::Connected && self.model.current.is_none() {
            self.check_brain();
        }
        self.refresh_target_app();
        // SAFETY: positioning and showing our own window.
        unsafe {
            let scale = if self.top_bar.scale > 0.0 {
                self.top_bar.scale
            } else {
                self.scale
            };
            let work = if self.top_bar.work.right > self.top_bar.work.left {
                self.top_bar.work
            } else {
                system::monitor_at(POINT {
                    x: self.top_bar.origin.0,
                    y: self.top_bar.origin.1,
                })
                .0
            };
            self.scale = scale;
            self.relayout_scene();
            let w = (popover::WIDTH * self.scale).ceil() as i32;
            let h = (self.scene.height * self.scale).ceil() as i32;
            let gap = (8.0 * self.scale).ceil() as i32;
            let bar_w = (self.top_bar.scene.width * scale).ceil() as i32;
            let bar_h = ((if self.settings.top_bar_collapsed { 26.0 } else { 46.0 }) * scale).ceil() as i32;
            let bar_cx = self.top_bar.origin.0 + bar_w / 2;
            let x = (bar_cx - w / 2).clamp(work.left + gap, (work.right - w - gap).max(work.left));
            let y = (self.top_bar.origin.1 + bar_h + gap).clamp(work.top + gap, (work.bottom - h - gap).max(work.top));
            self.anchor_bottom = None;
            let _ = SetWindowPos(self.popover, Some(HWND_TOPMOST), x, y, w, h, SWP_SHOWWINDOW);
            self.shown_at = Instant::now();
            let _ = SetForegroundWindow(self.popover);
            let _ = SetFocus(Some(self.edit));
        }
        self.relayout();
        self.sync_frame_timer();
    }

    fn hide_popover(&mut self) {
        // SAFETY: hiding our own window.
        unsafe {
            let _ = ShowWindow(self.popover, SW_HIDE);
        }
        self.model.hover = None;
        self.sync_frame_timer();
    }

    /// Background mode acts in the app that was in front.
    fn refresh_target_app(&mut self) {
        let h = LAST_FOREGROUND.get();
        self.model.target_app = (h != 0).then(|| app_name(h)).flatten();
    }

    fn relayout_scene(&mut self) {
        self.scene = popover::layout(&self.model, &self.palette, &self.renderer, self.now(), unix_now());
    }

    /// Lay out again, resize the window to fit, place the ask field, repaint.
    fn relayout(&mut self) {
        self.relayout_scene();
        self.sync_frame_timer();
        let scale = self.scale;
        // SAFETY: sizing our own windows.
        unsafe {
            if self.visible() {
                let mut r = RECT::default();
                let _ = GetWindowRect(self.popover, &mut r);
                let w = (popover::WIDTH * scale).ceil() as i32;
                let h = (self.scene.height * scale).ceil() as i32;
                if r.right - r.left != w || r.bottom - r.top != h {
                    let y = match self.anchor_bottom {
                        Some(b) => b - h,
                        None => {
                            let (work, _) = system::monitor_at(POINT { x: r.left, y: r.top });
                            let gap = (8.0 * scale).ceil() as i32;
                            r.top.clamp(work.top + gap, (work.bottom - h - gap).max(work.top + gap))
                        }
                    };
                    let _ = SetWindowPos(self.popover, None, r.left, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
                }
            }
            if let Some(f) = self.scene.field {
                if self.edit_font_scale != scale {
                    let family = wide(system::edit_font_family(false));
                    let font = CreateFontW(
                        -(13.0 * scale).round() as i32,
                        0,
                        0,
                        0,
                        400,
                        0,
                        0,
                        0,
                        DEFAULT_CHARSET,
                        OUT_DEFAULT_PRECIS,
                        CLIP_DEFAULT_PRECIS,
                        CLEARTYPE_QUALITY,
                        0,
                        PCWSTR(family.as_ptr()),
                    );
                    SendMessageW(self.edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
                    if !self.edit_font.is_invalid() {
                        let _ = DeleteObject(self.edit_font.into());
                    }
                    self.edit_font = font;
                    self.edit_font_scale = scale;
                }
                let line = (18.0 * scale).round() as i32;
                let _ = SetWindowPos(
                    self.edit,
                    None,
                    (f.x * scale).round() as i32,
                    ((f.mid_y()) * scale).round() as i32 - line / 2,
                    (f.w * scale).round() as i32,
                    line,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        self.invalidate();
    }

    fn paint(&mut self) {
        paint_window(
            &self.renderer,
            &mut self.target,
            self.popover,
            self.scale,
            &self.scene,
            &self.palette,
        );
    }

    fn click(&mut self, hit: Hit) {
        match hit {
            Hit::Settings => self.open_page(PageKind::Settings),
            Hit::Retry => {
                if crate::ui::brain::is_custom_provider(&self.settings.provider)
                    && let Some(idx) = self
                        .pages
                        .iter()
                        .position(|p| p.kind == PageKind::Settings && p.settings.tab == 2)
                {
                    let _ = self.flush_custom_model_fields(idx);
                }
                self.retry_brain();
            }
            Hit::UseOffer => match self.model.offer.as_ref().and_then(|o| o.provider) {
                Some(name) => self.choose_provider(name),
                None => self.open_models(),
            },
            Hit::OtherModels => self.open_models(),
            Hit::Allow => {
                self.accept_disclosure();
                // SAFETY: focus our own field.
                unsafe {
                    let _ = SetFocus(Some(self.edit));
                }
            }
            Hit::Mic => {
                if self.model.local_live {
                    // Clicking Mic while local Live continuous listening is active exits immediately.
                    self.set_live(false);
                } else if self.model.listening {
                    self.stop_listening();
                } else {
                    self.start_listening(false);
                }
            }
            Hit::LiveToggle => self.set_live(!self.model.live),
            Hit::InsertAnswer => self.insert_answer(),
            Hit::DownloadUpdate => self.open_update_url(),
            Hit::DismissUpdate => self.model.update_note = None,
            Hit::ConfirmApprove => self.reply_confirm(true),
            Hit::ConfirmCancel => self.reply_confirm(false),
            Hit::Mode(m) => {
                if m == Mode::Drive && !self.settings.drive_consent {
                    self.open_page(PageKind::Settings);
                    if let Some(i) = self.pages.iter().position(|p| p.kind == PageKind::Settings) {
                        self.pages[i].settings.tab = 3;
                        self.layout_page(i);
                    }
                    return;
                }
                if !self.model.busy() {
                    self.model.mode = m;
                    self.settings.mode = m;
                    self.store.save_settings(&self.settings);
                    self.reset_session();
                }
            }
            Hit::CopyAnswer => {
                if let Some(a) = self.model.answer.clone() {
                    self.model.answer_note = Some(
                        if system::copy(self.popover, &a) {
                            "Copied"
                        } else {
                            "Couldn't copy"
                        }
                        .into(),
                    );
                }
            }
            Hit::DismissAnswer => {
                self.model.answer = None;
                self.model.answer_note = None;
            }
            Hit::DismissNotice => {
                self.model.notice = None;
                if self.wants_live && !self.model.live {
                    self.wants_live = false;
                    self.refresh_disclosure();
                }
            }
            Hit::DismissUipiNotice => {
                self.model.uipi_note = None;
            }
            Hit::RestartAsAdmin => {
                self.restart_as_admin();
            }
            Hit::Stop => self.stop_everything(),
            Hit::History => self.open_page(PageKind::History),
            Hit::Quit => {
                // SAFETY: ends the message loop.
                unsafe { PostQuitMessage(0) }
            }
            Hit::Field => {
                // SAFETY: as above.
                unsafe {
                    let _ = SetFocus(Some(self.edit));
                }
            }
            _ => {}
        }
        self.relayout();
    }

    pub(super) fn clear_ask_edit(&mut self) {
        self.edit_voice_synced = false;
        self.setting_edit_text = true;
        // SAFETY: clears our own child edit control.
        unsafe {
            let _ = SetWindowTextW(self.edit, w!(""));
            let _ = InvalidateRect(Some(self.edit), None, true);
        }
        self.setting_edit_text = false;
    }

    pub(super) fn sync_ask_edit(&mut self) {
        let Some(text) = self.model.take_pending_ask_text() else {
            return;
        };
        // SAFETY: queries and updates our own child edit control.
        let len = unsafe { GetWindowTextLengthW(self.edit) };
        if len > 0 && !self.edit_voice_synced {
            return;
        }
        let wide_text = wide(&text);
        self.setting_edit_text = true;
        // SAFETY: updates our own child edit control.
        unsafe {
            let _ = SetWindowTextW(self.edit, PCWSTR(wide_text.as_ptr()));
            SendMessageW(self.edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(0)));
            let _ = InvalidateRect(Some(self.edit), None, true);
        }
        self.setting_edit_text = false;
        self.edit_voice_synced = true;
    }

    fn submit(&mut self) {
        let mut buf = [0u16; 2048];
        // SAFETY: reads our own field.
        let n = unsafe { GetWindowTextW(self.edit, &mut buf) }.max(0) as usize;
        let text = String::from_utf16_lossy(&buf[..n]).trim().to_string();
        if text.is_empty() || self.model.busy() {
            return;
        }
        if self.wants_live && !self.model.live {
            self.wants_live = false;
            self.refresh_disclosure();
        }
        if !self.model.consent {
            self.model.notice = Some("Read what is sent and to whom, then press I understand.".into());
            self.relayout();
            return;
        }
        self.clear_ask_edit();
        if self.try_run_local_action(&text) {
            return;
        }
        self.start_task(text);
    }

    fn start_task(&mut self, text: String) {
        self.start_task_in(text, None, false);
    }

    /// Return foreground focus to the app the user was editing when Freefall's
    /// own popover currently holds focus during a Drive task. Prevents `SendInput`
    /// typing and Enter from landing in Freefall's hidden Ask field instead of
    /// WPS/Word/Notepad, while preserving Private mode app isolation.
    pub(super) fn restore_drive_foreground(&self, effective_mode: Mode) {
        if effective_mode != Mode::Drive {
            return;
        }
        let target = LAST_FOREGROUND.get();
        if target == 0 {
            return;
        }
        let target_app = app_name(target);
        if !crate::ui::model::should_restore_drive_target(
            effective_mode,
            self.settings.capture_mode,
            &self.settings.private_app,
            target_app.as_deref(),
        ) {
            return;
        }
        let target_hwnd = HWND(target as *mut _);
        // SAFETY: querying foreground state, process id, and window flags before
        // restoring focus to a live enabled non-minimized non-Freefall window.
        unsafe {
            if GetForegroundWindow() != self.popover {
                return;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(target_hwnd, Some(&mut pid));
            if pid == 0 || pid == std::process::id() {
                return;
            }
            if IsWindow(Some(target_hwnd)).as_bool()
                && IsWindowVisible(target_hwnd).as_bool()
                && IsWindowEnabled(target_hwnd).as_bool()
                && !IsIconic(target_hwnd).as_bool()
            {
                struct Guard;
                impl Drop for Guard {
                    fn drop(&mut self) {
                        RESTORING_FOCUS.set(false);
                    }
                }
                RESTORING_FOCUS.set(true);
                let _guard = Guard;
                let _ = SetForegroundWindow(target_hwnd);
            }
        }
    }

    /// Run a task; `forced` overrides the mode (the practice dry run). The
    /// Demo model always runs as a dry run or Guide.
    pub(super) fn start_task_in(&mut self, text: String, forced: Option<Mode>, replay: bool) {
        self.stop_speech();
        if self.model.listening {
            self.abort_active_listening_for_task();
        }
        self.restore_drive_foreground(forced.unwrap_or(self.settings.mode));
        if forced.is_some() {
            // Forced mode (e.g. Dry-run demo or replay) gets a fresh session in that mode.
            self.reset_idle_worker();
        }
        self.ensure_session(forced);
        if !self.send_worker(WorkerCmd::Submit {
            text: text.clone(),
            replay,
        }) {
            self.reset_idle_worker();
            self.ensure_session(forced);
            let _ = self.send_worker(WorkerCmd::Submit { text, replay });
        }
    }

    /// Is the brain there? Start it if the app can and it is not.
    fn check_brain(&mut self) {
        if !crate::ui::brain::valid_brain_url(&self.settings.brain) {
            self.model.status = Status::Unreachable;
            self.model.brain_note = Some(crate::ui::brain::BRAIN_URL_RULE.into());
            self.relayout_pages();
            return;
        }
        let (brain, token) = match self.brain_connection(true) {
            Ok(c) => c,
            Err(why) => {
                self.model.status = Status::Unreachable;
                self.model.brain_note = Some(why);
                self.relayout_pages();
                self.relayout();
                return;
            }
        };
        self.model.apply(SessionEvent::Connecting, self.now(), unix_now());
        self.probe_gen = self.probe_gen.wrapping_add(1).max(1);
        let probe_gen = self.probe_gen;
        let tx = self.sender.clone();
        let hwnd = self.popover.0 as isize;
        std::thread::spawn(move || {
            let (backends, _) = freefall_client_core::fakes::backends(None);
            let mut cfg = ClientConfig::new(crate::CLIENT_NAME);
            cfg.owner_token = token;
            let e = worker::check(cfg, || WsTransport::connect(&brain, Duration::from_secs(3)), backends);
            let _ = tx.send((EventSource::Probe(probe_gen), e));
            // SAFETY: as in start_task.
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        });
    }

    fn on_events(&mut self) {
        let mut any = false;
        let mut ended = false;
        while let Ok(c) = self.checks.try_recv() {
            any = true;
            self.key_checked(c);
        }
        any |= self.drain_bg_messages();
        let now = self.now();
        let unix = unix_now();
        while let Ok((src, e)) = self.events.try_recv() {
            match src {
                EventSource::Worker(g) if g != self.worker_gen => continue,
                EventSource::Probe(g) => {
                    if g != self.probe_gen {
                        continue;
                    }
                    // Never let an older connectivity probe tear down an active worker session.
                    if self.worker_tx.is_some() && self.worker_alive.load(Ordering::Acquire) {
                        continue;
                    }
                }
                _ => {}
            }
            any = true;
            let was_local_live = self.model.local_live;
            let unreachable = matches!(e, SessionEvent::Unreachable { .. });
            let end = match &e {
                SessionEvent::Ended { error, stopped } => Some((error.clone(), *stopped)),
                _ => None,
            };
            match &e {
                SessionEvent::Connected { .. } => {
                    self.watchdog.note_healthy(now);
                }
                SessionEvent::PointerAction { x, y, click, .. } => {
                    if self.settings.action_feedback {
                        self.draw_board.add_click_ripple(*x, *y, !*click, now);
                    }
                }
                SessionEvent::Said { text } => self.speak_if_enabled(text),
                SessionEvent::TaskUpdated { title, state, origin } => {
                    if state == "active" {
                        self.restore_drive_foreground(self.settings.mode);
                    }
                    if state == "active" && origin.as_deref() == Some("user") && self.demo != onboarding::Demo::Running
                    {
                        self.record_memory_if_needed(title, true);
                    }
                }
                SessionEvent::Draw(action) => {
                    let _ = self.draw_board.add_action(action.clone(), now);
                }
                SessionEvent::InkDraw(ink) => {
                    let bounds = self
                        .draw_overlay
                        .as_ref()
                        .map(|o| o.primary_bounds())
                        .unwrap_or([0.0, 0.0, 1920.0, 1080.0]);
                    self.draw_board.add_ink(ink, bounds, now);
                }
                SessionEvent::LiveActivity {
                    user: true,
                    active: true,
                    ..
                }
                | SessionEvent::LiveActivity { interrupted: true, .. } => {
                    self.voice_player.flush();
                }
                SessionEvent::LiveState { on: false, error, .. } => {
                    self.wants_live = false;
                    let benign_local = self.model.local_live && error.as_deref().is_none_or(|e| e.trim().is_empty());
                    if !benign_local {
                        if !self.model.listening {
                            self.mic = None;
                            self.mic_level_bits.store(0, Ordering::Relaxed);
                        }
                        self.voice_player.flush();
                    }
                }
                SessionEvent::Unreachable { .. } => {
                    if matches!(src, EventSource::Worker(_)) {
                        self.worker_gen = self.worker_gen.wrapping_add(1);
                        self.worker_alive.store(false, Ordering::Release);
                        self.worker_tx = None;
                        self.worker_mode = None;
                    }
                    self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
                    self.mic_auto_stop_gen.store(0, Ordering::Release);
                    self.mic = None;
                    self.mic_streamed_speech.store(false, Ordering::Release);
                    self.talk_held = false;
                    self.mic_level_bits.store(0, Ordering::Relaxed);
                    self.wants_live = false;
                    self.voice_player.flush();
                }
                _ => {}
            }
            ended |= end.is_some();
            self.model.apply(e, now, unix);
            if was_local_live && !self.model.local_live {
                self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
                self.mic_auto_stop_gen.store(0, Ordering::Release);
                self.mic = None;
                self.mic_streamed_speech.store(false, Ordering::Release);
                self.mic_level_bits.store(0, Ordering::Relaxed);
                self.refresh_disclosure();
            }
            if let Some((error, stopped)) = end {
                if stopped {
                    self.worker_gen = self.worker_gen.wrapping_add(1);
                    self.worker_alive.store(false, Ordering::Release);
                    self.worker_tx = None;
                    self.worker_mode = None;
                    self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
                    self.mic_auto_stop_gen.store(0, Ordering::Release);
                    self.mic = None;
                    self.mic_streamed_speech.store(false, Ordering::Release);
                    self.talk_held = false;
                    self.mic_level_bits.store(0, Ordering::Relaxed);
                    self.wants_live = false;
                    self.model.live = false;
                    self.model.live_detail = None;
                    self.model.clear_voice_activity();
                    self.stop_speech();
                    self.voice_player.flush();
                    self.refresh_disclosure();
                }
                self.demo_ended(error);
            }
            if unreachable && self.brain_failed && self.brain_why.is_some() {
                self.model.brain_note = self.brain_why.clone();
            }
            if unreachable && self.model.current.is_none() && self.settings.start_brain {
                if self.start_brain() {
                    self.model.status = Status::Connecting;
                    self.model.brain_note = Some("Starting the Freefall brain on this PC\u{2026}".into());
                    self.recheck_later();
                } else if self
                    .brain_started
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(40))
                {
                    // Started by us and still loading: keep the note, look again.
                    self.model.status = Status::Connecting;
                    self.model.brain_note = Some("Starting the Freefall brain on this PC\u{2026}".into());
                    self.recheck_later();
                }
            }
        }
        if !any {
            self.sync_frame_timer();
            return;
        }
        if ended {
            self.store.save_history(&self.model.history);
        }
        self.sync_ask_edit();
        self.check_mic_auto_stop();
        self.relayout_pages();
        self.refresh_tray();
        self.relayout();
        self.sync_frame_timer();
    }

    fn recheck_later(&mut self) {
        self.probe_gen = self.probe_gen.wrapping_add(1).max(1);
        let probe_gen = self.probe_gen;
        let hwnd = self.popover.0 as isize;
        let tx = self.sender.clone();
        // Only while the brain the app started loads: always ours, with its token.
        let brain =
            crate::ui::brain::own_brain_url(&self.settings.brain).unwrap_or_else(|| self.settings.brain.clone());
        let token = self.brain_token.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            let (backends, _) = freefall_client_core::fakes::backends(None);
            let mut cfg = ClientConfig::new(crate::CLIENT_NAME);
            cfg.owner_token = token;
            let e = worker::check(cfg, || WsTransport::connect(&brain, Duration::from_secs(3)), backends);
            let _ = tx.send((EventSource::Probe(probe_gen), e));
            // SAFETY: as in start_task.
            unsafe {
                let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_APP_EVENT, WPARAM(0), LPARAM(0));
            }
        });
    }

    // ---- frame tick: the companion, the popover's live parts ----

    fn sync_frame_timer(&mut self) {
        let now = self.now();
        let top_bar_active = self.top_bar.visible
            && (now < self.top_bar.display_flash_until
                || self.top_bar.hover.is_some()
                || self.top_bar.pressed.is_some()
                || self.top_bar.dirty);
        let onboarding_animating = self.pages.iter().any(|p| {
            p.kind == PageKind::Onboarding
                && (p.setup.guide_start.is_some() || p.setup.flow.step == onboarding::Step::Welcome)
        });
        let animating_overlay = self.model.bubble.is_some()
            || self.model.flight_target.is_some()
            || self.model.click_ripple_at.is_some()
            || !self.draw_board.is_empty()
            || self.draw_overlay.is_some()
            || top_bar_active
            || onboarding_animating
            || self.model.buddy != BuddyState::Idle;
        let voice_active = self.model.live
            || self.model.local_live
            || self.model.listening
            || self.model.transcribing
            || self.mic_test.is_busy();
        let companion_following = self.settings.show_companion && self.settings.follow_pointer;
        let want_ms = crate::ui::model::frame_timer_interval_ms(crate::ui::model::TimerDemand {
            popover_visible: self.visible(),
            busy: self.model.busy() || self.model.status == Status::Connecting,
            confirm_open: self.model.confirm.is_some(),
            voice_active,
            speaking: self.speaker.is_speaking(),
            animating_overlay,
            companion_following,
            companion_settled: self.companion_settled,
        });
        if want_ms != self.frame_timer_ms {
            self.frame_timer_ms = want_ms;
            // SAFETY: updates the cadence of our own popover's frame timer.
            unsafe {
                let _ = SetTimer(Some(self.popover), TIMER_FRAME, want_ms, None);
            }
        }
    }

    fn tick(&mut self) {
        // Drain any background/session events whose WM_APP_EVENT wakeup was dropped
        // while a modal TrackPopupMenu held APP's RefCell borrow.
        self.on_events();
        let now = self.now();
        let dt = if self.last_tick > 0.0 {
            (now - self.last_tick).clamp(0.001, 0.1)
        } else {
            1.0 / 60.0
        };
        self.last_tick = now;
        let before = self.model.buddy;
        let before_transcribing = self.model.transcribing;
        let before_live = self.model.live;
        let before_listening = self.model.listening;
        let before_live_detail_sig = opt_str_hash(self.model.live_detail.as_deref());
        self.model.tick(now);
        if let Some(expired_id) = self.model.tick_confirm(dt) {
            let _ = self.send_worker(WorkerCmd::ConfirmReply {
                id: expired_id,
                approved: false,
            });
            self.model.set_buddy(BuddyState::Paused, "Timed out", now);
            self.relayout();
        }
        self.tick_voice();
        let speaking = self.speaker.is_speaking();
        let want_keys = self.model.live
            || self.model.local_live
            || self.model.listening
            || self.model.busy()
            || self.model.transcribing
            || self.mic_test.is_busy()
            || self.model.confirm.is_some()
            || !self.draw_board.is_empty()
            || speaking;
        if want_keys {
            // Global Esc cancels ConfirmPill / clears drawings. Enter approves ConfirmPill only
            // when pressed at least CONFIRM_ARM_S after it appeared, with Freefall's popover in
            // front and its ask field empty (model::enter_approves): never a key typed ahead,
            // never Enter meant for the ask field or for another application.
            // SAFETY: plain read of key state.
            let (esc_down, enter_down) = unsafe {
                (
                    GetAsyncKeyState(VK_ESCAPE.0 as i32) < 0,
                    GetAsyncKeyState(VK_RETURN.0 as i32) < 0,
                )
            };
            let esc_edge = esc_down && !self.esc_was_down;
            let enter_edge = enter_down && !self.enter_was_down;
            self.esc_was_down = esc_down;
            self.enter_was_down = enter_down;
            let double_esc = if esc_edge {
                let hit = self.last_esc_at.is_some_and(|prev| now - prev <= 0.65);
                self.last_esc_at = if hit { None } else { Some(now) };
                hit
            } else {
                false
            };
            if (double_esc
                && (self.model.live
                    || self.model.listening
                    || self.model.busy()
                    || self.model.transcribing
                    || self.mic_test.is_busy()))
                || (self.stop.load(Ordering::SeqCst)
                    && (self.model.live || self.model.listening || self.mic_test.is_busy()))
            {
                self.stop_everything();
            } else if let Some(conf) = self.model.confirm.as_ref() {
                // SAFETY: plain window queries.
                let (front, empty) = unsafe {
                    (
                        GetForegroundWindow() == self.popover,
                        GetWindowTextLengthW(self.edit) == 0 || self.edit_voice_synced,
                    )
                };
                if esc_edge {
                    self.reply_confirm(false);
                } else if enter_edge
                    && crate::ui::model::enter_approves(conf, self.now(), front && self.visible(), empty)
                {
                    self.reply_confirm(true);
                }
            } else if esc_edge {
                self.stop_speech();
                if !self.draw_board.is_empty() {
                    self.clear_drawings_by_user();
                }
            }
        } else {
            self.esc_was_down = false;
            self.enter_was_down = false;
            self.last_esc_at = None;
        }

        self.frames = self.frames.wrapping_add(1);
        if now - self.last_brain_poll >= 0.5 {
            self.last_brain_poll = now;
            self.poll_brain();
            if self.model.status == Status::Connected {
                self.watchdog.note_healthy(now);
            } else if self.settings.auto_reconnect_brain
                && self.settings.start_brain
                && self.brain.is_none()
                && self.watchdog.should_retry(now)
            {
                self.brain_failed = false;
                self.brain_why = None;
                self.check_brain();
            }
        }
        self.tick_guide();
        if before != self.model.buddy {
            self.refresh_tray();
        }
        if self.visible()
            && (self.model.busy()
                || self.model.confirm.is_some()
                || before != self.model.buddy
                || before_transcribing != self.model.transcribing
                || before_live != self.model.live
                || before_listening != self.model.listening
                || before_live_detail_sig != opt_str_hash(self.model.live_detail.as_deref()))
        {
            self.relayout();
        }
        self.tick_companion(now, dt);
        self.tick_top_bar(now);
        if let Some(ov) = self.draw_overlay.as_mut() {
            let mut cur = POINT::default();
            // SAFETY: plain cursor query only while a drawing overlay is active.
            unsafe {
                let _ = GetCursorPos(&mut cur);
            }
            if now - self.last_overlay_sync >= 2.0 {
                self.last_overlay_sync = now;
                ov.sync_monitors();
            }
            let actions = ov.step(
                &mut self.draw_board,
                now,
                (cur.x as f32, cur.y as f32),
                &self.renderer,
                &self.palette,
            );
            for act in actions {
                match act {
                    OverlayAction::Dismissed(ev) => self.send_draw_event(ev),
                    OverlayAction::Copy(txt) => {
                        let _ = system::copy(self.popover, &txt);
                    }
                }
            }
        }
        self.sync_frame_timer();
    }

    fn tick_companion(&mut self, now: f64, dt: f64) {
        let c = &mut self.companion;
        if !self.settings.show_companion && self.model.confirm.is_none() {
            self.companion_settled = true;
            return;
        }
        let mut p = POINT::default();
        // SAFETY: plain query.
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        let cursor_moved = (p.x, p.y) != self.last_cursor_pos;
        self.last_cursor_pos = (p.x, p.y);
        let pointer_scale = system::scale_at(p) as f64;
        let state = self.model.buddy;
        let target = if let Some(ft) = &self.model.flight_target {
            (ft.x, ft.y)
        } else {
            (
                p.x as f64 + crate::ui::theme::buddy::REST_OFFSET.0 as f64 * pointer_scale,
                p.y as f64 + crate::ui::theme::buddy::REST_OFFSET.1 as f64 * pointer_scale,
            )
        };
        if !c.tip_ready {
            c.tip = target;
            c.tip_ready = true;
        }
        let prev_scale = c.surface.as_ref().map_or(pointer_scale, |x| x.scale as f64);
        let local = (
            ((p.x - c.origin.0) as f64 / prev_scale) as f32,
            ((p.y - c.origin.1) as f64 / prev_scale) as f32,
        );
        let hit = c.scene.hit(local.0, local.1);
        let interactive = matches!(
            hit,
            Some(Hit::Stop | Hit::ConfirmApprove | Hit::ConfirmCancel | Hit::ConfirmBody)
        );
        if let Some(conf) = self.model.confirm.as_mut() {
            conf.hovering = matches!(hit, Some(Hit::ConfirmApprove | Hit::ConfirmCancel | Hit::ConfirmBody));
        }
        let follow = self.settings.follow_pointer || state != BuddyState::Idle || self.model.flight_target.is_some();
        let speed_mul = self.settings.cursor_speed.factor();
        if (companion::follows(state) || self.model.flight_target.is_some())
            && follow
            && !interactive
            && self.model.confirm.is_none()
        {
            let k = 120.0 * speed_mul * speed_mul;
            let damp = 2.0 * f64::sqrt(k) * 0.72;
            let ax = k * (target.0 - c.tip.0) - damp * c.velocity.0;
            let ay = k * (target.1 - c.tip.1) - damp * c.velocity.1;
            c.velocity = (c.velocity.0 + ax * dt, c.velocity.1 + ay * dt);
            c.tip = (c.tip.0 + c.velocity.0 * dt, c.tip.1 + c.velocity.1 * dt);
            // Snap cleanly once settled so the spring never micro-oscillates indefinitely.
            if (target.0 - c.tip.0).hypot(target.1 - c.tip.1) < 0.25 && c.velocity.0.hypot(c.velocity.1) < 4.0 {
                c.tip = target;
                c.velocity = (0.0, 0.0);
            }
        } else {
            c.velocity = (0.0, 0.0);
        }
        self.companion_settled =
            !cursor_moved && c.velocity == (0.0, 0.0) && (target.0 - c.tip.0).hypot(target.1 - c.tip.1) < 0.5;
        let scale = system::scale_at(POINT {
            x: c.tip.0.round() as i32,
            y: c.tip.1.round() as i32,
        }) as f64;
        let s = scale as f32;
        if c.surface.as_ref().is_none_or(|x| x.scale != s) {
            c.surface = Surface::new(&self.renderer, companion::WIDTH, companion::HEIGHT, s).ok();
        }
        let click_ripple_age = self
            .model
            .click_ripple_at
            .map(|at| now - at)
            .filter(|&age| (0.0..companion::CLICK_RIPPLE_S).contains(&age));
        c.hover = hit;
        c.scene = companion::layout_full(
            state,
            &self.model.buddy_text,
            self.model.confirm.as_ref(),
            self.model.bubble.as_ref(),
            self.model.mic_level,
            click_ripple_age,
            now - self.model.buddy_since,
            now,
            &self.palette,
            &self.renderer,
            hit,
        );
        let raw_ox = c.tip.0 - companion::TIP.0 as f64 * scale;
        let raw_oy = c.tip.1 - companion::TIP.1 as f64 * scale;
        let mut ox = raw_ox.round() as i32;
        let mut oy = raw_oy.round() as i32;
        if self.model.confirm.is_some() || self.model.bubble.is_some() {
            let (work, _) = system::monitor_at(POINT {
                x: c.tip.0.round() as i32,
                y: c.tip.1.round() as i32,
            });
            let sw = (companion::WIDTH * s).ceil() as i32;
            let sh = (companion::HEIGHT * s).ceil() as i32;
            ox = ox.clamp(work.left, (work.right - sw).max(work.left));
            oy = oy.clamp(work.top, (work.bottom - sh).max(work.top));
        } else if c.velocity.0.hypot(c.velocity.1) > 1.0 {
            let sub_x = ((raw_ox - ox as f64) / scale) as f32;
            let sub_y = ((raw_oy - oy as f64) / scale) as f32;
            companion::offset_drop(&mut c.scene, sub_x, sub_y);
        }
        c.origin = (ox, oy);
        if let Some(surface) = &c.surface
            && surface.paint(&self.renderer, &c.scene, &self.palette).is_ok()
        {
            let _ = surface.present(c.hwnd, c.origin.0, c.origin.1);
            // SAFETY: our own window's style and visibility.
            unsafe {
                if interactive == c.click_through {
                    c.click_through = !interactive;
                    let ex = GetWindowLongPtrW(c.hwnd, GWL_EXSTYLE);
                    let t = WS_EX_TRANSPARENT.0 as isize;
                    SetWindowLongPtrW(c.hwnd, GWL_EXSTYLE, if interactive { ex & !t } else { ex | t });
                }
                if !IsWindowVisible(c.hwnd).as_bool() {
                    let _ = ShowWindow(c.hwnd, SW_SHOWNOACTIVATE);
                }
            }
        }
    }

    /// Resolve the monitor work area and DPI scale where the top-center bar anchors.
    fn resolve_top_bar_monitor(&self) -> (RECT, f32, usize) {
        let rects = crate::win::capture::display_rects();
        let count = rects.len().max(1);
        let idx = match (self.settings.capture_mode, self.settings.capture_display) {
            (CaptureMode::Screen, CaptureDisplay::Display(n)) => (n.saturating_sub(1) as usize).min(count - 1),
            _ => 0,
        };
        let pt = rects
            .get(idx)
            .or_else(|| rects.first())
            .map(|r| POINT {
                x: (r[0] + r[2]) / 2,
                y: (r[1] + r[3]) / 2,
            })
            .unwrap_or(POINT { x: 0, y: 0 });
        let (work, _) = system::monitor_at(pt);
        let scale = system::scale_at(pt);
        (work, scale, count)
    }

    fn tick_top_bar(&mut self, now: f64) {
        let onboarding_active = !self.settings.onboarded || self.pages.iter().any(|p| p.kind == PageKind::Onboarding);
        if !self.settings.show_top_bar || onboarding_active {
            if self.top_bar.visible {
                self.top_bar.visible = false;
                self.top_bar.hover = None;
                self.top_bar.pressed = None;
                // SAFETY: hiding our own floating window.
                unsafe {
                    let _ = ShowWindow(self.top_bar.hwnd, SW_HIDE);
                }
            }
            return;
        }
        if self.top_bar.dirty || !self.top_bar.visible || now - self.last_top_bar_sync >= 2.0 {
            self.last_top_bar_sync = now;
            let (work, scale, count) = self.resolve_top_bar_monitor();
            self.top_bar.work = work;
            self.top_bar.scale = scale;
            self.top_bar.monitor_count = count;
        }
        // Clear hover (and stale press) cleanly as soon as the pointer moves outside the bar.
        if self.top_bar.hover.is_some() || self.top_bar.pressed.is_some() {
            let mut cur = POINT::default();
            // SAFETY: plain cursor query.
            unsafe {
                let _ = GetCursorPos(&mut cur);
            }
            let s = self.top_bar.scale.max(1.0);
            let lx = (cur.x - self.top_bar.origin.0) as f32 / s;
            let ly = (cur.y - self.top_bar.origin.1) as f32 / s;
            let cur_hit = self.top_bar.scene.hit(lx, ly);
            if cur_hit != self.top_bar.hover {
                self.top_bar.hover = cur_hit;
                if cur_hit.is_none() {
                    self.top_bar.pressed = None;
                }
                self.top_bar.dirty = true;
            }
        }

        let display_flash = now < self.top_bar.display_flash_until;
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (self.model.buddy as u8).hash(&mut h);
        (self.model.status as u8).hash(&mut h);
        (self.model.mode as u8).hash(&mut h);
        self.model.listening.hash(&mut h);
        self.model.transcribing.hash(&mut h);
        self.model.live.hash(&mut h);
        self.model.local_live.hash(&mut h);
        self.model.busy().hash(&mut h);
        self.model.confirm.is_some().hash(&mut h);
        (self.settings.capture_mode as u8).hash(&mut h);
        self.settings.capture_display.hash(&mut h);
        self.settings.private_app.hash(&mut h);
        self.settings.top_bar_collapsed.hash(&mut h);
        (self.settings.language as u8).hash(&mut h);
        (self.palette.appearance as u8).hash(&mut h);
        top_bar::hover_tag(self.top_bar.hover).hash(&mut h);
        display_flash.hash(&mut h);
        self.top_bar.scale.to_bits().hash(&mut h);
        self.top_bar.work.left.hash(&mut h);
        self.top_bar.work.top.hash(&mut h);
        self.top_bar.work.right.hash(&mut h);
        self.top_bar.monitor_count.hash(&mut h);
        let sig = h.finish();

        let animate =
            !self.settings.top_bar_collapsed && matches!(self.model.buddy, BuddyState::Thinking | BuddyState::Working);
        if !self.top_bar.dirty && self.top_bar.visible && sig == self.top_bar.last_sig && !animate {
            return;
        }
        self.top_bar.dirty = false;
        self.top_bar.last_sig = sig;

        let facts = TopBarFacts {
            capture_mode: self.settings.capture_mode,
            capture_display: self.settings.capture_display,
            private_app: &self.settings.private_app,
            monitor_count: self.top_bar.monitor_count,
            collapsed: self.settings.top_bar_collapsed,
            hover: self.top_bar.hover,
            display_flash,
        };
        let scene = top_bar::layout(&self.model, &facts, &self.palette, &self.renderer, now);
        let s = self.top_bar.scale.max(1.0);
        let need_w = (scene.width * s).ceil().max(1.0) as i32;
        let need_h = (scene.height * s).ceil().max(1.0) as i32;
        if self
            .top_bar
            .surface
            .as_ref()
            .is_none_or(|sf| sf.scale != s || sf.width != need_w || sf.height != need_h)
        {
            self.top_bar.surface = Surface::new(&self.renderer, scene.width, scene.height, s).ok();
        }
        let (ox, oy) = top_bar::origin_for_work_area(
            self.top_bar.work.left,
            self.top_bar.work.right,
            self.top_bar.work.top,
            scene.width,
            s,
            self.settings.top_bar_collapsed,
        );
        self.top_bar.origin = (ox, oy);
        self.top_bar.scene = scene;
        if let Some(surface) = &self.top_bar.surface
            && surface
                .paint(&self.renderer, &self.top_bar.scene, &self.palette)
                .is_ok()
        {
            let _ = surface.present(self.top_bar.hwnd, ox, oy);
            // SAFETY: always excluded from capture, shown without stealing focus.
            unsafe {
                let _ = SetWindowDisplayAffinity(self.top_bar.hwnd, WDA_EXCLUDEFROMCAPTURE);
                if !self.top_bar.visible || !IsWindowVisible(self.top_bar.hwnd).as_bool() {
                    let _ = ShowWindow(self.top_bar.hwnd, SW_SHOWNOACTIVATE);
                    self.top_bar.visible = true;
                }
            }
        }
    }

    fn top_bar_click(&mut self, hit: Hit) {
        match hit {
            Hit::TopBarOpen => self.show_popover_below_top_bar(),
            Hit::TopBarMic => {
                if self.model.listening {
                    self.stop_listening();
                } else if !self.model.consent {
                    self.model.notice = Some("Read what is sent and to whom, then press I understand.".into());
                    self.show_popover_below_top_bar();
                } else {
                    self.start_listening(false);
                }
            }
            Hit::LiveToggle => {
                if !self.model.live && !self.model.consent {
                    self.model.notice = Some("Read what is sent and to whom, then press I understand.".into());
                    self.show_popover_below_top_bar();
                } else {
                    self.set_live(!self.model.live);
                }
            }
            Hit::Stop => self.stop_everything(),
            Hit::TopBarSwitchDisplay => self.top_bar_display_menu(),
            Hit::TopBarCycleMode => self.top_bar_mode_menu(),
            Hit::Settings => self.open_page(PageKind::Settings),
            Hit::TopBarToggleCollapse => {
                self.settings.top_bar_collapsed = !self.settings.top_bar_collapsed;
                self.store.save_settings(&self.settings);
                self.top_bar.hover = None;
                self.top_bar.pressed = None;
                self.top_bar.dirty = true;
            }
            _ => {}
        }
        self.top_bar.dirty = true;
    }

    // ---- History and Settings windows ----

    fn open_page(&mut self, kind: PageKind) {
        self.hide_popover();
        if let Some(pg) = self.pages.iter().find(|p| p.kind == kind) {
            // SAFETY: bring our own window forward.
            unsafe {
                let _ = ShowWindow(pg.hwnd, SW_SHOWNORMAL);
                let _ = SetForegroundWindow(pg.hwnd);
            }
            return;
        }
        let (w, h, title) = match kind {
            PageKind::History => (history::WIDTH, history::HEIGHT, kind.title()),
            PageKind::Settings => (settings::WIDTH, settings::HEIGHT, kind.title()),
            PageKind::Onboarding => (onboarding::WIDTH, onboarding::HEIGHT, kind.title()),
        };
        let title = wide(&tr(title));
        let title = PCWSTR(title.as_ptr());
        // SAFETY: creating and placing our own window.
        unsafe {
            let mut cursor = POINT::default();
            let _ = GetCursorPos(&mut cursor);
            let scale = system::scale_at(cursor);
            let (work, _) = system::monitor_at(cursor);
            let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
            let mut r = RECT {
                left: 0,
                top: 0,
                right: (w * scale).ceil() as i32,
                bottom: (h * scale).ceil() as i32,
            };
            // A short screen gets a shorter first-run window; its middle scrolls.
            let room = (work.bottom - work.top) - (48.0 * scale) as i32;
            if kind == PageKind::Onboarding && r.bottom > room {
                r.bottom = room.max((420.0 * scale) as i32);
            }
            let _ = windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi(
                &mut r,
                style,
                false,
                WINDOW_EX_STYLE(0),
                (96.0 * scale) as u32,
            );
            let (ww, wh) = (r.right - r.left, r.bottom - r.top);
            let x = work.left + ((work.right - work.left) - ww) / 2;
            let y = work.top + ((work.bottom - work.top) - wh) / 2;
            let instance: Option<HINSTANCE> = GetModuleHandleW(None).ok().map(Into::into);
            let Ok(hwnd) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PAGE_CLASS,
                title,
                style,
                x,
                y,
                ww,
                wh,
                None,
                None,
                instance,
                None,
            ) else {
                return;
            };
            let aff = if self.settings.let_model_see_freefall && self.settings.capture_mode != CaptureMode::App {
                WDA_NONE
            } else {
                WDA_EXCLUDEFROMCAPTURE
            };
            let _ = SetWindowDisplayAffinity(hwnd, aff);
            if let Some(icon) = self.app_icon_small.or(self.tray_icon) {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_SMALL as usize)),
                    Some(LPARAM(icon.0 as isize)),
                );
            }
            if let Some(icon) = self.app_icon_big.or(self.tray_icon) {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_BIG as usize)),
                    Some(LPARAM(icon.0 as isize)),
                );
            }
            self.pages.push(Page {
                kind,
                hwnd,
                target: None,
                scene: Scene::default(),
                scale,
                history: history::View::default(),
                settings: settings::View::default(),
                setup: SetupState::default(),
                fields: Vec::new(),
                max_scroll: 0.0,
            });
            self.style_page(self.pages.len() - 1);
            self.on_page_opened(kind);
            self.layout_page(self.pages.len() - 1);
            let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(hwnd);
            self.sync_frame_timer();
        }
    }

    /// Title bar in the page's own colours, so window and content read as one.
    fn style_page(&self, i: usize) {
        let mut p = self.palette;
        let mut caption_color = p.surface;
        if self.pages[i].kind == PageKind::Onboarding {
            let o = onboarding::Ob::new(p.appearance);
            p.surface = o.surface;
            p.ink = o.ink;
            caption_color = o.sky[0];
        }
        let hwnd = self.pages[i].hwnd;
        // SAFETY: window attributes on our own window.
        unsafe {
            let dark: i32 = (p.appearance == crate::ui::theme::Appearance::Dark) as i32;
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
            let caption = COLORREF(caption_color.colorref());
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_CAPTION_COLOR, &caption as *const _ as *const _, 4);
            let text = COLORREF(p.ink.colorref());
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_TEXT_COLOR, &text as *const _ as *const _, 4);
            let border = COLORREF(p.hairline_strong.over(p.surface).colorref());
            let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &border as *const _ as *const _, 4);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    fn layout_page(&mut self, i: usize) {
        let data_dir = system::data_dir().display().to_string();
        let version = format!("Version {}", env!("CARGO_PKG_VERSION"));
        let note = self.brain_facts_note();
        let saved = self.saved_keys.clone();
        let key_saved = move |a: &str| saved.contains(&a);
        let facts = settings::Facts {
            open_at_sign_in: system::opens_at_sign_in(),
            data_dir: &data_dir,
            version: &version,
            brain_note: note.as_deref(),
            chatgpt: &self.chatgpt_sign_in,
            speech: &self.speech_install,
            grounding: &self.grounding_install,
            memory: &self.memory.contents,
            app_notes: &self.app_notes,
            app_notes_error: self.app_notes_error.as_deref(),
            update_status: self.update_status.as_deref(),
            shortcut_note: self.hotkey_note.as_deref(),
            mic_test: &self.mic_test,
            vocab_entries: &self.vocab_entries,
            vocab_error: self.vocab_error.as_deref(),
            doctor_summary: self.doctor_summary.as_deref(),
            diagnostics_note: self.diagnostics_note.as_deref(),
            local_actions_count: self.local_actions.actions.len(),
            key_saved: &key_saved,
        };
        let pg = &self.pages[i];
        let max_scroll;
        let scene = match pg.kind {
            PageKind::Onboarding => {
                let (s, m) = self.onboarding_scene(pg);
                max_scroll = m;
                s
            }
            PageKind::History => {
                let s = history::layout(
                    &self.model.history,
                    &pg.history,
                    &self.palette,
                    &self.renderer,
                    unix_now(),
                    system::utc_offset(),
                );
                max_scroll = (s.content_height - history::HEIGHT).max(0.0);
                s
            }
            PageKind::Settings => {
                let s = settings::layout(
                    &self.settings,
                    &self.model,
                    &facts,
                    &pg.settings,
                    &self.palette,
                    &self.renderer,
                );
                max_scroll = (s.content_height - settings::HEIGHT).max(0.0);
                s
            }
        };
        let pg = &mut self.pages[i];
        pg.scene = scene;
        pg.max_scroll = max_scroll;
        if pg.setup.scroll > max_scroll {
            pg.setup.scroll = max_scroll;
        }
        if pg.settings.scroll > max_scroll {
            pg.settings.scroll = max_scroll;
        }
        // SAFETY: repaint request for our own window.
        unsafe {
            let _ = InvalidateRect(Some(pg.hwnd), None, false);
        }
        self.sync_fields(i);
    }

    fn relayout_pages(&mut self) {
        for i in 0..self.pages.len() {
            self.layout_page(i);
        }
    }

    fn page_click(&mut self, i: usize, hit: Hit) {
        if self.pages[i].kind == PageKind::Onboarding && !matches!(hit, Hit::Toggle(_)) {
            self.onboarding_click(i, hit);
            self.relayout_pages();
            self.relayout();
            return;
        }
        match hit {
            Hit::Select(n) => {
                self.pages[i].history.selected = n;
                self.pages[i].history.detail_scroll = 0.0;
                self.pages[i].history.copied = false;
            }
            Hit::Replay => {
                let visible = history::filtered_indices(&self.model.history, &self.pages[i].history.query);
                let sel = self.pages[i].history.selected;
                let idx = if visible.contains(&sel) {
                    Some(sel)
                } else {
                    visible.first().copied()
                };
                if let Some(r) = idx.and_then(|k| self.model.history.get(k)).cloned()
                    && !self.model.busy()
                    && self.model.consent
                {
                    self.start_task_in(r.prompt().to_string(), Some(Mode::DryRun), true);
                    self.show_popover();
                }
            }
            Hit::CopyLog => {
                let visible = history::filtered_indices(&self.model.history, &self.pages[i].history.query);
                let sel = self.pages[i].history.selected;
                let idx = if visible.contains(&sel) {
                    Some(sel)
                } else {
                    visible.first().copied()
                };
                if let Some(r) = idx.and_then(|k| self.model.history.get(k)) {
                    self.pages[i].history.copied = system::copy(self.pages[i].hwnd, &history::log(r));
                }
            }
            Hit::Toggle(setting) => self.toggle(setting),
            Hit::RunOnboarding => {
                let hwnd = self.pages[i].hwnd;
                self.close_page(i);
                // SAFETY: our own window.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                self.open_onboarding(true);
                return;
            }
            Hit::PickLanguage => {
                let names: Vec<&str> = i18n::Lang::ALL.iter().map(|l| l.name()).collect();
                let current = i18n::Lang::ALL.iter().position(|l| *l == self.settings.language);
                if let Some(n) = self.popup(i, hit, &names, current)
                    && let Some(&lang) = i18n::Lang::ALL.get(n)
                {
                    self.set_language(lang);
                }
            }
            Hit::ThemeMode(mode) => {
                self.set_theme(mode);
                return;
            }
            Hit::PickProvider
            | Hit::PickKeyAccount
            | Hit::SaveKey
            | Hit::ReplaceKey
            | Hit::CancelKeyReplace
            | Hit::RemoveKey
            | Hit::Input(_) => self.models_click(i, hit),
            Hit::OpenData => system::open_folder(&system::data_dir()),
            Hit::ClearHistory => {
                self.model.history.clear();
                self.store.save_history(&self.model.history);
                for pg in self.pages.iter_mut() {
                    pg.history = history::View::default();
                }
            }
            Hit::Retry => {
                if self.pages[i].kind == PageKind::Settings
                    && self.pages[i].settings.tab == 2
                    && crate::ui::brain::is_custom_provider(&self.settings.provider)
                {
                    let _ = self.flush_custom_model_fields(i);
                }
                self.retry_brain();
            }
            other => {
                let _ = self.settings_click(i, other);
            }
        }
        self.relayout_pages();
        self.top_bar.dirty = true;
        self.relayout();
    }

    /// Settings, on its Models tab.
    fn open_models(&mut self) {
        self.open_page(PageKind::Settings);
        if let Some(i) = self.pages.iter().position(|p| p.kind == PageKind::Settings) {
            self.pages[i].settings.tab = 2;
            self.pages[i].settings.scroll = 0.0;
            if let Some(acc) = crate::ui::brain::provider(&self.settings.provider).key_account
                && let Some(idx) = crate::ui::brain::key_accounts().iter().position(|a| *a == acc)
            {
                self.pages[i].settings.key_account = idx;
                self.pages[i].settings.draft.clear();
            }
            self.refresh_grounding_models();
            self.layout_page(i);
        }
    }

    /// Switch the interface theme mode and repaint every window immediately.
    fn set_theme(&mut self, mode: ThemeMode) {
        if self.settings.theme == mode {
            return;
        }
        self.settings.theme = mode;
        self.store.save_settings(&self.settings);
        self.apply_theme();
        self.relayout();
    }

    /// Show every window in `lang` from now on.
    fn set_language(&mut self, lang: i18n::Lang) {
        if self.settings.language == lang {
            return;
        }
        self.settings.language = lang;
        self.store.save_settings(&self.settings);
        i18n::set(lang);
        for pg in &self.pages {
            let title = wide(&tr(pg.kind.title()));
            // SAFETY: our own windows and their edit controls.
            unsafe {
                let _ = SetWindowTextW(pg.hwnd, PCWSTR(title.as_ptr()));
                for f in &pg.fields {
                    let _ = InvalidateRect(Some(f.hwnd), None, true);
                }
            }
        }
        self.relayout_pages();
        self.top_bar.dirty = true;
        self.relayout();
        // Sync brain when UI language changes effective Qwen3-ASR default language (fingerprint-gated).
        self.brain_settings_changed();
        // SAFETY: our own tray icon and edit control.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &self.tray_data());
            let _ = InvalidateRect(Some(self.edit), None, true);
        }
    }

    /// Forget a page whose window is going away.
    fn close_page(&mut self, i: usize) {
        if self.pages[i].kind == PageKind::Settings && self.pages[i].settings.tab == 1 {
            self.stop_mic_test_if_recording();
        }
        let mut voice_changed = self.pages[i].kind == PageKind::Settings
            && self.pages[i].settings.tab == 1
            && !self.settings.voice_stays_local()
            && self.flush_voice_stt_fields(i);
        if self.pages[i].kind == PageKind::Settings
            && self.pages[i].settings.tab == 1
            && !self.settings.voice_stays_local()
            && self.settings.is_custom_live()
        {
            voice_changed |= self.flush_live_fields(i);
        }
        let custom_changed = ((self.pages[i].kind == PageKind::Settings && self.pages[i].settings.tab == 2)
            || self.pages[i].kind == PageKind::Onboarding)
            && crate::ui::brain::is_custom_provider(&self.settings.provider)
            && self.flush_custom_model_fields(i);
        self.pages[i].settings.voice_key_draft.clear();
        self.pages[i].settings.live_key_draft.clear();
        self.pages[i].settings.draft.clear();
        self.pages[i].setup.draft.clear();
        self.destroy_fields(i);
        self.pages.remove(i);
        if voice_changed || custom_changed {
            self.brain_settings_changed();
        }
    }

    fn page_message(&mut self, hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let i = self.pages.iter().position(|p| p.hwnd == hwnd)?;
        if let Some(r) = self.field_message(i, msg, wparam, lparam) {
            return Some(r);
        }
        match msg {
            WM_KEYDOWN if self.pages[i].kind == PageKind::Onboarding => {
                self.onboarding_key(i, wparam.0 as u16);
                Some(LRESULT(0))
            }
            WM_KEYDOWN | WM_SYSKEYDOWN if self.pages[i].kind == PageKind::Settings => {
                if self.record_shortcut_key(i, wparam.0 as u16) {
                    Some(LRESULT(0))
                } else {
                    None
                }
            }
            WM_PAINT => {
                let palette = self.palette;
                let pg = &mut self.pages[i];
                paint_window(&self.renderer, &mut pg.target, pg.hwnd, pg.scale, &pg.scene, &palette);
                Some(LRESULT(0))
            }
            WM_ERASEBKGND | WM_SETCURSOR => Some(LRESULT(1)),
            WM_MOUSEMOVE => {
                let pg = &mut self.pages[i];
                let (x, y) = dip(lparam, pg.scale);
                let hover = pg.scene.hit(x, y);
                let changed = match pg.kind {
                    PageKind::History => std::mem::replace(&mut pg.history.hover, hover) != hover,
                    PageKind::Settings => std::mem::replace(&mut pg.settings.hover, hover) != hover,
                    PageKind::Onboarding => std::mem::replace(&mut pg.setup.hover, hover) != hover,
                };
                let hover = hover.filter(|h| !matches!(h, Hit::Input(_)));
                // SAFETY: cursor shape.
                unsafe {
                    if let Ok(c) = LoadCursorW(None, if hover.is_some() { IDC_HAND } else { IDC_ARROW }) {
                        SetCursor(Some(c));
                    }
                }
                if changed {
                    self.layout_page(i);
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let pg = &self.pages[i];
                let (x, y) = dip(lparam, pg.scale);
                if let Some(h) = pg.scene.hit(x, y) {
                    self.page_click(i, h);
                }
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as f32 / 120.0 * 40.0;
                let mut pt = POINT {
                    x: (lparam.0 & 0xFFFF) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                // SAFETY: plain conversion.
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
                }
                let pg = &mut self.pages[i];
                if pg.kind == PageKind::Onboarding {
                    pg.setup.scroll = (pg.setup.scroll - delta).clamp(0.0, pg.max_scroll);
                    self.layout_page(i);
                } else if pg.kind == PageKind::Settings {
                    pg.settings.scroll = (pg.settings.scroll - delta).clamp(0.0, pg.max_scroll);
                    self.layout_page(i);
                } else if pg.kind == PageKind::History {
                    if (pt.x as f32 / pg.scale) < 240.0 {
                        let filtered = history::filtered_indices(&self.model.history, &pg.history.query).len() as f32;
                        let max = (filtered * 34.0 + 3.0 * 24.0 + 64.0 - history::HEIGHT).max(0.0);
                        pg.history.list_scroll = (pg.history.list_scroll - delta).clamp(0.0, max);
                    } else {
                        pg.history.detail_scroll = (pg.history.detail_scroll - delta).clamp(0.0, pg.max_scroll);
                    }
                    self.layout_page(i);
                }
                Some(LRESULT(0))
            }
            WM_DPICHANGED => {
                let pg = &mut self.pages[i];
                pg.scale = ((wparam.0 & 0xFFFF) as f32 / 96.0).max(1.0);
                // SAFETY: Windows suggests the new rect in lParam.
                unsafe {
                    let r = &*(lparam.0 as *const RECT);
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                self.layout_page(i);
                Some(LRESULT(0))
            }
            WM_ACTIVATE => {
                // Fresh facts (sign-in, brain status) when the window comes forward.
                self.layout_page(i);
                None
            }
            WM_CLOSE => {
                self.close_page(i);
                // SAFETY: our own window; WM_DESTROY goes to the default handler.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                Some(LRESULT(0))
            }
            _ => None,
        }
    }

    fn stop_everything(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.cancel_mic_test();
        self.stop_speech();
        self.voice_player.flush();
        self.mic_listen_gen = self.mic_listen_gen.wrapping_add(1).max(1);
        self.mic_auto_stop_gen.store(0, Ordering::Release);
        // Drop `self.mic` first so its WinMM flush completes before clearing shared atomics.
        self.mic = None;
        self.mic_streamed_speech.store(false, Ordering::Release);
        self.talk_held = false;
        self.mic_level_bits.store(0, Ordering::Relaxed);
        let had_wants_live = self.wants_live;
        self.wants_live = false;
        self.model.clear_voice_activity();
        self.model.confirm = None;
        if self.model.live {
            self.set_live(false);
        } else if had_wants_live {
            self.refresh_disclosure();
        }
        self.worker_gen = self.worker_gen.wrapping_add(1);
        self.worker_alive.store(false, Ordering::Release);
        self.worker_mode = None;
        if let Some(tx) = self.worker_tx.take() {
            let _ = tx.send(WorkerCmd::Stop);
        }
        self.refresh_tray();
        self.relayout();
    }

    fn shutdown(&mut self) {
        // 1. Hide every visible window and remove the tray icon FIRST (< 1 ms) so exit
        // feels instant and never leaves frozen UI frames on screen while children unwind.
        self.stop.store(true, Ordering::SeqCst);
        self.top_bar.visible = false;
        self.draw_overlay = None;
        // SAFETY: hiding our own windows, stopping our timer, and removing our tray icon.
        unsafe {
            let _ = KillTimer(Some(self.popover), TIMER_FRAME);
            let _ = ShowWindow(self.popover, SW_HIDE);
            let _ = ShowWindow(self.top_bar.hwnd, SW_HIDE);
            let _ = ShowWindow(self.companion.hwnd, SW_HIDE);
            for pg in &self.pages {
                let _ = ShowWindow(pg.hwnd, SW_HIDE);
            }
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.tray_data());
        }

        // 2. Kick off async/child shutdowns immediately so brain cleanup runs in parallel
        // with local audio, history, hook, and GDI teardown.
        let brain_pending = self.begin_stop_brain();
        self.stop_mic_test_if_recording();
        self.reset_session();
        self.mic = None;
        self.voice_player.shutdown();
        self.stop_speech_download();
        self.stop_grounding_download();
        self.store.save_history(&self.model.history);
        self.unregister_shortcuts();
        for i in 0..self.pages.len() {
            self.destroy_fields(i);
        }
        // SAFETY: clean up hooks, subclasses, icons, windows, and GDI objects owned by this app.
        unsafe {
            let _ = RemoveWindowSubclass(self.edit, Some(edit_proc), 1);
            if !self.win_event_hook.is_invalid() {
                let _ = UnhookWinEvent(self.win_event_hook);
            }
            if let Some(icon) = self.tray_icon.take() {
                let _ = DestroyIcon(icon);
            }
            if let Some(icon) = self.app_icon_big.take() {
                let _ = DestroyIcon(icon);
            }
            if let Some(icon) = self.app_icon_small.take() {
                let _ = DestroyIcon(icon);
            }
            if !self.edit_brush.is_invalid() {
                let _ = DeleteObject(self.edit_brush.into());
            }
            if !self.edit_font.is_invalid() {
                let _ = DeleteObject(self.edit_font.into());
            }
            for pg in &self.pages {
                let _ = DestroyWindow(pg.hwnd);
            }
            let _ = DestroyWindow(self.companion.hwnd);
            let _ = DestroyWindow(self.top_bar.hwnd);
            let _ = DestroyWindow(self.popover);
        }
        self.pages.clear();
        self.free_brushes();
        self.speaker.shutdown_fast();
        if let Some((child, closed_at)) = brain_pending {
            Self::finish_stop_brain(child, closed_at, Duration::from_millis(600));
        }
    }
}

/// On the session worker thread: full client config (Private mode, Drive consent,
/// interactive confirmations, drawing & voice capabilities), Windows backends,
/// and user monitor (Esc twice, takeover, Stop button).
#[allow(clippy::too_many_arguments)]
fn prepare_full(
    mode: Mode,
    target_hwnd: isize,
    private_app_name: Option<&str>,
    capture_display: crate::ui::store::CaptureDisplay,
    drive_consent: bool,
    interrupt_on_input: bool,
    confirmations: Option<bool>,
    drawing_on: bool,
    drawings_visible: bool,
    pointer_rule: freefall_client_core::safety::PointerRule,
    smooth_pointer: Arc<AtomicBool>,
    cursor_speed_bits: Arc<AtomicU64>,
    file_search: Arc<AtomicU8>,
    stop: Arc<AtomicBool>,
) -> Result<
    (
        ClientConfig,
        freefall_client_core::backend::Backends,
        freefall_client_core::session::UserMonitor,
    ),
    String,
> {
    win::init()?;
    let mut cfg = ClientConfig::new(crate::CLIENT_NAME);
    cfg.mode = mode;
    cfg.drive_consent = drive_consent;
    cfg.interrupt_on_input = interrupt_on_input;
    cfg.pointer_rule = pointer_rule;
    cfg.confirm = if confirmations == Some(false) {
        freefall_client_core::safety::ConfirmPolicy::Approve
    } else {
        freefall_client_core::safety::ConfirmPolicy::Ask
    };
    cfg.confirmations = confirmations;
    cfg.extra_capabilities.push("live".into());
    cfg.extra_capabilities.push("voice.out".into());
    if drawing_on {
        cfg.extra_capabilities.push("draw".into());
        if drawings_visible {
            cfg.extra_capabilities.push("draw.visible".into());
        }
    }

    let fg_pid = (target_hwnd != 0).then(|| win::probe::owner_of(win::probe::hwnd(target_hwnd)).0);
    let binding = crate::winlist::resolve_gui_target(
        private_app_name,
        mode == Mode::Background,
        fg_pid,
        &win::probe::windows,
        &win::probe::image_path,
        &win::probe::start_time,
    )?
    .map(|(b, spec)| {
        let name = spec.unwrap_or_else(|| app_name(target_hwnd).unwrap_or_else(|| "the app".into()));
        (b, name)
    });

    let controls = win::input::DriveControls {
        smooth_pointer,
        cursor_speed_bits,
        file_search,
        interrupt_on_input,
        stop: Some(stop.clone()),
    };
    let selected_display = if binding.is_none() {
        match capture_display {
            crate::ui::store::CaptureDisplay::AutoFollowCursor => win::capture::select_display_at_cursor(),
            crate::ui::store::CaptureDisplay::Primary => win::capture::select_display(1).ok(),
            crate::ui::store::CaptureDisplay::Display(n) => win::capture::select_display(n).ok(),
        }
    } else {
        None
    };
    let backends = win::backends_with_controls_on_display(
        binding.as_ref().map(|b| b.0),
        mode == Mode::Background,
        selected_display,
        controls,
    )?;
    if let Some((b, name)) = &binding {
        let displays = backends.capture.displays();
        let display = match displays.as_slice() {
            [] => return Err("no display".into()),
            [only] => only.id,
            many => freefall_client_core::privacy::private_display(*b, many, &backends.capture.windows())
                .ok_or_else(|| format!("no visible window of {name} on any display"))?,
        };
        cfg.scope = freefall_client_core::privacy::CaptureScope::Private {
            display,
            binding: *b,
            name: name.clone(),
        };
    }
    let monitor = win::monitor::Monitor::start_with_rule(pointer_rule.effective(mode))?;
    let user = worker::with_stop(Box::new(move || monitor.drain()), stop);
    Ok((cfg, backends, user))
}

/// Does something accept connections at host:port?
fn listening(host: &str, port: u16) -> bool {
    use std::net::ToSocketAddrs;
    (host, port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next())
        .is_some_and(|a| std::net::TcpStream::connect_timeout(&a, Duration::from_millis(400)).is_ok())
}

/// The app's name from its executable ("notepad" for Notepad).
fn app_name(hwnd: isize) -> Option<String> {
    let (pid, _) = win::probe::owner_of(win::probe::hwnd(hwnd));
    let path = win::probe::image_path(pid)?;
    std::path::Path::new(&path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
}

unsafe extern "system" fn foreground_changed(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if hwnd.is_invalid() {
        return;
    }
    let mut pid = 0u32;
    let mut class = [0u16; 64];
    // SAFETY: plain queries on the window that came forward.
    let (ours, n) = unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        (pid == std::process::id(), GetClassNameW(hwnd, &mut class))
    };
    let class = String::from_utf16_lossy(&class[..n.max(0) as usize]);
    let shell = matches!(
        class.as_str(),
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "Windows.UI.Core.CoreWindow"
            | "XamlExplorerHostIslandWindow"
    );
    if !ours && !shell {
        LAST_FOREGROUND.set(hwnd.0 as isize);
    }
}

unsafe extern "system" fn popover_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let handled: Option<LRESULT> = match msg {
        WM_PAINT => {
            let edit = with_app(|a| {
                a.paint();
                a.visible().then_some(a.edit)
            })
            .flatten();
            if let Some(edit) = edit {
                // `APP` borrow is dropped: repaint child EDIT synchronously on top of
                // Direct2D's `EndDraw()` so text and placeholder never blank out or lag.
                // SAFETY: our own child edit control.
                unsafe {
                    let _ = InvalidateRect(Some(edit), None, true);
                    let _ = UpdateWindow(edit);
                }
            }
            Some(LRESULT(0))
        }
        WM_ERASEBKGND => Some(LRESULT(1)),
        WM_TIMER if wparam.0 == TIMER_FRAME => with_app(|a| {
            a.tick();
            LRESULT(0)
        }),
        WM_APP_EVENT => with_app(|a| {
            a.on_events();
            LRESULT(0)
        }),
        WM_APP_SUBMIT => with_app(|a| {
            a.submit();
            LRESULT(0)
        }),
        WM_APP_HIDE => with_app(|a| {
            a.hide_popover();
            LRESULT(0)
        }),
        WM_APP_OPEN => with_app(|a| {
            a.show_popover();
            LRESULT(0)
        }),
        // WM_POWERBROADCAST (0x0218): Windows sleep/hibernate resume -> trigger prompt brain/overlay recovery.
        0x0218 => with_app(|a| {
            let ev = wparam.0 as u32;
            if ev == 0x0012 /* PBT_APMRESUMEAUTOMATIC */ || ev == 0x0007
            /* PBT_APMRESUMESUSPEND */
            {
                a.on_power_resume();
            }
            LRESULT(1)
        }),
        WM_HOTKEY => with_app(|a| {
            match wparam.0 as i32 {
                HOTKEY_OPEN_ID => {
                    if a.visible() {
                        a.hide_popover();
                    } else {
                        a.show_popover();
                    }
                }
                HOTKEY_TALK_ID => {
                    if !a.model.listening && !a.model.live {
                        a.start_listening(true);
                    }
                }
                HOTKEY_STOP_ID => a.stop_everything(),
                _ => {}
            }
            a.sync_frame_timer();
            LRESULT(0)
        }),
        WM_APP_TRAY => {
            let event = (lparam.0 as u32) & 0xFFFF;
            with_app(|a| {
                match event {
                    WM_LBUTTONUP => {
                        // A click on the icon while the popover is open closes it
                        // (the click itself already took the focus away).
                        if a.visible() || a.shown_at.elapsed() < Duration::from_millis(250) {
                            a.hide_popover();
                        } else {
                            a.show_popover();
                        }
                    }
                    WM_RBUTTONUP | WM_CONTEXTMENU => a.tray_menu(),
                    _ => {}
                }
                LRESULT(0)
            })
        }
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) as u32 == WA_INACTIVE && !RESTORING_FOCUS.get() {
                // Transient, like the Mac popover: clicking elsewhere closes it.
                with_app(|a| {
                    a.hide_popover();
                    a.shown_at = Instant::now();
                });
            }
            None
        }
        WM_MOUSEMOVE => with_app(|a| {
            let (x, y) = dip(lparam, a.scale);
            let hover = a.scene.hit(x, y).filter(|h| *h != Hit::Field);
            if hover != a.model.hover {
                a.model.hover = hover;
                a.relayout();
            }
            // SAFETY: cursor shape for what is under the pointer.
            unsafe {
                let id = if a.scene.hit(x, y) == Some(Hit::Field) {
                    IDC_IBEAM
                } else if hover.is_some() {
                    IDC_HAND
                } else {
                    IDC_ARROW
                };
                if let Ok(c) = LoadCursorW(None, id) {
                    SetCursor(Some(c));
                }
            }
            LRESULT(0)
        }),
        WM_SETCURSOR => Some(LRESULT(1)),
        WM_LBUTTONUP => with_app(|a| {
            let (x, y) = dip(lparam, a.scale);
            if let Some(h) = a.scene.hit(x, y) {
                a.click(h);
            }
            LRESULT(0)
        }),
        WM_COMMAND => {
            let code = (wparam.0 >> 16) as u32;
            let src = HWND(lparam.0 as *mut _);
            with_app(|a| {
                if src == a.edit {
                    if code == EN_SETFOCUS || code == EN_KILLFOCUS {
                        a.model.field_focused = code == EN_SETFOCUS;
                        a.relayout();
                    } else if code == EN_CHANGE && !a.setting_edit_text {
                        a.edit_voice_synced = false;
                    }
                }
                LRESULT(0)
            })
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => with_app(|a| {
            if HWND(lparam.0 as *mut _) != a.edit {
                return None;
            }
            let hdc = HDC(wparam.0 as *mut _);
            // SAFETY: colours for our field's DC.
            unsafe {
                SetTextColor(hdc, COLORREF(a.palette.ink.colorref()));
                windows::Win32::Graphics::Gdi::SetBkColor(hdc, COLORREF(a.palette.surface_sunken.colorref()));
            }
            Some(LRESULT(a.edit_brush.0 as isize))
        })
        .flatten(),
        WM_DPICHANGED => with_app(|a| {
            a.scale = ((wparam.0 & 0xFFFF) as f32 / 96.0).max(1.0);
            a.relayout();
            LRESULT(0)
        }),
        WM_DISPLAYCHANGE => with_app(|a| {
            a.top_bar.dirty = true;
            if let Some(ov) = a.draw_overlay.as_mut() {
                ov.sync_monitors();
            }
            let now = a.now();
            a.tick_top_bar(now);
            a.sync_frame_timer();
            LRESULT(0)
        }),
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SYSCOLORCHANGE => with_app(|a| {
            if Palette::for_theme(a.settings.theme, system::appearance()) != a.palette {
                a.apply_theme();
                a.relayout();
            }
            LRESULT(0)
        }),
        WM_CLOSE => with_app(|a| {
            a.hide_popover();
            LRESULT(0)
        }),
        _ if msg == TASKBAR_CREATED.get() && msg != 0 => with_app(|a| {
            // Explorer restarted: put the icon back.
            a.add_tray(NIM_ADD);
            LRESULT(0)
        }),
        _ => None,
    };
    match handled {
        Some(r) => r,
        // SAFETY: default handling for everything else.
        None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Draw `scene` into `hwnd` with its own render target (made on first use
/// and again after the device is lost).
fn paint_window(
    renderer: &Renderer,
    target: &mut Option<ID2D1HwndRenderTarget>,
    hwnd: HWND,
    scale: f32,
    scene: &Scene,
    palette: &Palette,
) {
    // SAFETY: painting our own window with a render target made for it.
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let size = D2D_SIZE_U {
            width: (rc.right - rc.left).max(1) as u32,
            height: (rc.bottom - rc.top).max(1) as u32,
        };
        if target.is_none() {
            *target = renderer
                .factory
                .CreateHwndRenderTarget(
                    &D2D1_RENDER_TARGET_PROPERTIES {
                        r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                        pixelFormat: D2D1_PIXEL_FORMAT {
                            format: DXGI_FORMAT_UNKNOWN,
                            alphaMode: D2D1_ALPHA_MODE_UNKNOWN,
                        },
                        dpiX: 0.0,
                        dpiY: 0.0,
                        usage: D2D1_RENDER_TARGET_USAGE_NONE,
                        minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
                    },
                    &D2D1_HWND_RENDER_TARGET_PROPERTIES {
                        hwnd,
                        pixelSize: size,
                        presentOptions: D2D1_PRESENT_OPTIONS_NONE,
                    },
                )
                .ok();
        }
        if let Some(t) = target.as_ref() {
            let _ = t.Resize(&size);
            t.SetDpi(96.0 * scale, 96.0 * scale);
            t.BeginDraw();
            let s = palette.surface;
            t.Clear(Some(&D2D1_COLOR_F {
                r: s.r,
                g: s.g,
                b: s.b,
                a: 1.0,
            }));
            let _ = renderer.draw(t, scene, palette);
            if t.EndDraw(None, None).is_err() {
                *target = None; // device lost: made again on the next paint
            }
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

unsafe extern "system" fn page_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match with_app(|a| a.page_message(hwnd, msg, wparam, lparam)).flatten() {
        Some(r) => r,
        // SAFETY: default handling.
        None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn dip(lparam: LPARAM, scale: f32) -> (f32, f32) {
    let x = (lparam.0 & 0xFFFF) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    (x / scale, y / scale)
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_LBUTTONUP
        && let Some(r) = with_app(|a| {
            let (x, y) = dip(lparam, a.companion.surface.as_ref().map_or(1.0, |s| s.scale));
            match a.companion.scene.hit(x, y) {
                Some(Hit::Stop) => a.stop_everything(),
                Some(Hit::ConfirmApprove) => a.reply_confirm(true),
                Some(Hit::ConfirmCancel) => a.reply_confirm(false),
                _ => {}
            }
            LRESULT(0)
        })
    {
        return r;
    }
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    // SAFETY: default handling.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

unsafe extern "system" fn top_bar_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => {
            if let Some(r) = with_app(|a| {
                // Return HTTRANSPARENT outside the visible pill so transparent shadow
                // padding never swallows clicks meant for browser tabs behind the bar.
                let sx = (lparam.0 & 0xFFFF) as i16 as i32;
                let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let s = a.top_bar.scale.max(1.0);
                let lx = (sx - a.top_bar.origin.0) as f32 / s;
                let ly = (sy - a.top_bar.origin.1) as f32 / s;
                let pill = top_bar::pill_rect(a.top_bar.scene.width, a.settings.top_bar_collapsed);
                if pill.contains(lx, ly) {
                    LRESULT(HTCLIENT as isize)
                } else {
                    LRESULT(HTTRANSPARENT as isize)
                }
            }) {
                return r;
            }
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_SETCURSOR => return LRESULT(1),
        WM_MOUSEMOVE => {
            if let Some(r) = with_app(|a| {
                let s = a.top_bar.scale.max(1.0);
                let (x, y) = dip(lparam, s);
                let hit = a.top_bar.scene.hit(x, y);
                if hit != a.top_bar.hover {
                    a.top_bar.hover = hit;
                    a.top_bar.dirty = true;
                    let now = a.now();
                    a.tick_top_bar(now);
                    a.sync_frame_timer();
                }
                // SAFETY: cursor shape for the interactive pill.
                unsafe {
                    let id = if hit.is_some() { IDC_HAND } else { IDC_ARROW };
                    if let Ok(c) = LoadCursorW(None, id) {
                        SetCursor(Some(c));
                    }
                }
                LRESULT(0)
            }) {
                return r;
            }
        }
        WM_LBUTTONDOWN => {
            if let Some(r) = with_app(|a| {
                let s = a.top_bar.scale.max(1.0);
                let (x, y) = dip(lparam, s);
                a.top_bar.pressed = a.top_bar.scene.hit(x, y);
                LRESULT(0)
            }) {
                return r;
            }
        }
        WM_LBUTTONUP => {
            if let Some(r) = with_app(|a| {
                let s = a.top_bar.scale.max(1.0);
                let (x, y) = dip(lparam, s);
                let released = a.top_bar.scene.hit(x, y);
                let pressed = a.top_bar.pressed.take();
                if let Some(hit) = released
                    && pressed == Some(hit)
                {
                    a.top_bar_click(hit);
                    let now = a.now();
                    a.tick_top_bar(now);
                    a.sync_frame_timer();
                }
                LRESULT(0)
            }) {
                return r;
            }
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            let _ = with_app(|a| {
                a.top_bar.pressed = None;
            });
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: default handling.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// The ask field: Enter asks, Esc closes, and an empty field shows its
/// placeholder in the Mac app's words.
unsafe extern "system" fn edit_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    // SAFETY: subclass procedure on our own edit control.
    unsafe {
        match msg {
            WM_KEYDOWN if wparam.0 == VK_RETURN.0 as usize => {
                let _ = PostMessageW(GetParent(hwnd).ok(), WM_APP_SUBMIT, WPARAM(0), LPARAM(0));
                return LRESULT(0);
            }
            WM_KEYDOWN if wparam.0 == VK_ESCAPE.0 as usize => {
                let _ = PostMessageW(GetParent(hwnd).ok(), WM_APP_HIDE, WPARAM(0), LPARAM(0));
                return LRESULT(0);
            }
            // Ctrl+A selects all (the plain edit control does not).
            WM_CHAR if wparam.0 == 1 => {
                SendMessageW(hwnd, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
                return LRESULT(0);
            }
            WM_CHAR if wparam.0 == 13 || wparam.0 == 27 => return LRESULT(0),
            WM_PAINT => {
                let r = DefSubclassProc(hwnd, msg, wparam, lparam);
                if GetWindowTextLengthW(hwnd) == 0 {
                    let mut rc = RECT::default();
                    if GetClientRect(hwnd, &mut rc).is_ok() {
                        rc.left += 2;
                        rc.right = (rc.right - 2).max(rc.left);
                        let (placeholder, color) = APP
                            .with(|a| {
                                a.try_borrow().ok().and_then(|g| {
                                    g.as_ref().map(|a| {
                                        let c = if a.model.listening || a.model.cloud_live() {
                                            a.palette.canopy
                                        } else if a.model.transcribing || a.model.local_live {
                                            a.palette.ink2
                                        } else {
                                            a.palette.ink3
                                        };
                                        (a.model.ask_placeholder(), c)
                                    })
                                })
                            })
                            .unwrap_or(("Ask Freefall to do something", Rgba::BLACK.opacity(0.5)));
                        let dc = GetDC(Some(hwnd));
                        let font = SendMessageW(hwnd, WM_GETFONT, None, None);
                        let old = SelectObject(dc, windows::Win32::Graphics::Gdi::HGDIOBJ(font.0 as *mut _));
                        SetBkMode(dc, TRANSPARENT);
                        SetTextColor(dc, COLORREF(color.colorref()));
                        let mut text: Vec<u16> = tr(placeholder).encode_utf16().collect();
                        let _ = DrawTextW(
                            dc,
                            &mut text,
                            &mut rc,
                            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                        );
                        SelectObject(dc, old);
                        ReleaseDC(Some(hwnd), dc);
                    }
                }
                return r;
            }
            WM_SETFOCUS | WM_KILLFOCUS | WM_CHAR | WM_KEYUP | WM_PASTE | WM_CUT => {
                let r = DefSubclassProc(hwnd, msg, wparam, lparam);
                let _ = InvalidateRect(Some(hwnd), None, true);
                return r;
            }
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }
}
