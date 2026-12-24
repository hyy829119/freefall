//! The Windows app: a tray icon, the command popover above it and the
//! companion beside the pointer, all on one UI thread. Each asked task runs
//! on a worker thread with the real Windows backends and reports back
//! through a channel (`WM_APP_EVENT` wakes this thread).

mod brain_proc;
mod fields;
mod keys_cfg;
mod models;
mod onboarding_win;
mod pages;
mod popover_win;
mod session;
mod settings_actions;
mod tick;
mod tray;
mod voice;
mod wndproc;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use freefall_client_core::protocol::Mode;
use freefall_client_core::session::ClientConfig;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::ID2D1HwndRenderTarget;
use windows::Win32::Graphics::Gdi::{HBRUSH, HFONT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{NIM_ADD, NIM_DELETE, RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use super::audio::{MicCapture, VoicePlayer};
use super::draw_overlay::DrawOverlay;
use super::render::{Renderer, wide};
use super::speech::Speaker;
use super::surface::Surface;
use super::system;
use super::win32;
use crate::ui::app_notes;
use crate::ui::brain::ChatGptSignIn;
use crate::ui::draw::{Hit, Scene};
use crate::ui::draw_board::DrawBoard;
use crate::ui::grounding_models::GroundingInstall;
use crate::ui::i18n::{self, tr};
use crate::ui::memory::MemoryStore;
use crate::ui::model::{Model, SessionEvent};
use crate::ui::onboarding;
use crate::ui::speech_models::SpeechInstall;
use crate::ui::store::{CaptureMode, Settings, Store};
use crate::ui::theme::{BuddyState, Palette};
use crate::ui::vocab::{self, MicTestState};
use crate::ui::worker::{self, WorkerCmd};
use crate::ui::{history, settings};
use crate::win;
use brain_proc::{Field, KeyChecked, SetupState};
use session::BgMsg;
use wndproc::{edit_proc, foreground_changed, overlay_proc, page_proc, popover_proc, top_bar_proc};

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
    repaint_ms: Arc<AtomicU64>,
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
    last_update_check: Option<Instant>,
    update_check_gen: u64,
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
        win32::set_display_affinity(popover, WDA_EXCLUDEFROMCAPTURE);
        win32::set_display_affinity(companion, WDA_EXCLUDEFROMCAPTURE);
        win32::set_display_affinity(top_bar_hwnd, WDA_EXCLUDEFROMCAPTURE);
        win32::set_dwm_round_corners(popover);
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
            settings.drawing_on && settings.drawings_visible && settings.capture_mode != CaptureMode::App,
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
        let repaint_ms = Arc::new(AtomicU64::new(
            crate::ui::worker::repaint_for_speed(settings.speed).as_millis() as u64,
        ));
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
            repaint_ms,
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
            last_update_check: None,
            update_check_gen: 0,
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
        win32::is_visible(self.popover)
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
        win32::set_dwm_dark_mode(self.popover, p.appearance == crate::ui::theme::Appearance::Dark);
        win32::set_dwm_chrome_colors(self.popover, p.hairline_strong.over(p.surface).colorref(), None, None);
        if !self.edit_brush.is_invalid() {
            win32::delete_gdi_object(self.edit_brush.into());
        }
        self.edit_brush = win32::create_solid_brush(p.surface_sunken.colorref());
        self.tray_state = None;
        self.top_bar.dirty = true;
        self.refresh_tray();
        self.relayout_pages();
        for i in 0..self.pages.len() {
            self.style_page(i);
            // Repaint native EDIT children after sync_fields so their background,
            // text, and placeholder colours switch immediately with the Direct2D surface.
            for f in &self.pages[i].fields {
                win32::invalidate(f.hwnd, true);
            }
        }
        self.invalidate();
    }

    fn invalidate(&self) {
        win32::invalidate(self.popover, false);
        win32::invalidate(self.edit, true);
    }

    pub(super) fn stop_everything(&mut self) {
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
        win32::kill_timer(self.popover, TIMER_FRAME);
        win32::hide_window(self.popover);
        win32::hide_window(self.top_bar.hwnd);
        win32::hide_window(self.companion.hwnd);
        for pg in &self.pages {
            win32::hide_window(pg.hwnd);
        }
        // SAFETY: removing our own tray icon.
        unsafe {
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
                win32::destroy_icon(icon);
            }
            if let Some(icon) = self.app_icon_big.take() {
                win32::destroy_icon(icon);
            }
            if let Some(icon) = self.app_icon_small.take() {
                win32::destroy_icon(icon);
            }
            if !self.edit_brush.is_invalid() {
                win32::delete_gdi_object(self.edit_brush.into());
            }
            if !self.edit_font.is_invalid() {
                win32::delete_gdi_object(self.edit_font.into());
            }
            for pg in &self.pages {
                win32::destroy_window(pg.hwnd);
            }
            win32::destroy_window(self.companion.hwnd);
            win32::destroy_window(self.top_bar.hwnd);
            win32::destroy_window(self.popover);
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
    // Always prompt the user in the GUI when the brain sends `confirm.request`:
    // turning off `confirm_risky` forwards `confirmations = Some(false)` to the brain
    // to skip routine confirmations, while the brain's mandatory safety floor for
    // payments, transfers, signatures and credentials still requires explicit approval.
    cfg.confirm = freefall_client_core::safety::ConfirmPolicy::Ask;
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
