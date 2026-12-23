//! Per-display transparent Direct2D overlay for on-screen drawings (`docs/draw.md`).
//! Click-through everywhere except over a drawing outline, label, card, or close/copy button.
//! Respects `drawings_visible` via `SetWindowDisplayAffinity` (`WDA_NONE` vs `WDA_EXCLUDEFROMCAPTURE`).

use std::cell::RefCell;

use freefall_client_core::protocol::DrawEvent;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR, w};

use super::render::Renderer;
use super::surface::Surface;
use crate::ui::draw::Rect;
use crate::ui::draw_board::{BoardHit, DrawBoard};
use crate::ui::theme::Palette;

const DRAW_CLASS: PCWSTR = w!("FreefallDrawOverlay");

thread_local! {
    static PENDING_CLICKS: RefCell<Vec<(HWND, f32, f32)>> = const { RefCell::new(Vec::new()) };
}

pub enum OverlayAction {
    Dismissed(DrawEvent),
    Copy(String),
}

struct Panel {
    hwnd: HWND,
    bounds: Rect,
    surface: Option<Surface>,
    click_through: bool,
    visible: bool,
    painted_rev: u64,
    painted_hover: Option<u64>,
    painted_dark: bool,
}

pub struct DrawOverlay {
    instance: HINSTANCE,
    panels: Vec<Panel>,
    visible_to_capture: bool,
    effective_capture_visible: bool,
}

impl DrawOverlay {
    pub fn new(instance: HINSTANCE, visible_to_capture: bool) -> Result<Self, String> {
        let e = |err: windows::core::Error| err.to_string();
        // SAFETY: register the overlay window class once on the UI thread.
        unsafe {
            let cursor = LoadCursorW(None, IDC_ARROW).map_err(e)?;
            let class = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(draw_proc),
                hInstance: instance,
                hCursor: cursor,
                lpszClassName: DRAW_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassExW(&class);
        }
        let mut this = Self {
            instance,
            panels: Vec::new(),
            visible_to_capture,
            effective_capture_visible: visible_to_capture,
        };
        this.rebuild()?;
        Ok(this)
    }

    pub fn rebuild(&mut self) -> Result<(), String> {
        self.destroy_panels();
        let monitors = monitor_rects();
        for bounds in monitors {
            let ex = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
            // SAFETY: create one hidden layered popup per display.
            let hwnd = unsafe {
                CreateWindowExW(
                    ex,
                    DRAW_CLASS,
                    w!(""),
                    WS_POPUP,
                    bounds.x as i32,
                    bounds.y as i32,
                    bounds.w as i32,
                    bounds.h as i32,
                    None,
                    None,
                    Some(self.instance),
                    None,
                )
            }
            .map_err(|e| format!("draw overlay: {e}"))?;
            let affinity = if self.visible_to_capture {
                WDA_NONE
            } else {
                WDA_EXCLUDEFROMCAPTURE
            };
            // SAFETY: valid hwnd created above.
            let _ = unsafe { SetWindowDisplayAffinity(hwnd, affinity) };
            self.panels.push(Panel {
                hwnd,
                bounds,
                surface: None,
                click_through: true,
                visible: false,
                painted_rev: u64::MAX,
                painted_hover: None,
                painted_dark: false,
            });
        }
        Ok(())
    }

    /// Rebuild overlay panels if displays were plugged, unplugged, or resized.
    pub fn sync_monitors(&mut self) {
        let now = monitor_rects();
        let same = now.len() == self.panels.len()
            && now.iter().zip(self.panels.iter()).all(|(a, p)| {
                (a.x - p.bounds.x).abs() < 0.5
                    && (a.y - p.bounds.y).abs() < 0.5
                    && (a.w - p.bounds.w).abs() < 0.5
                    && (a.h - p.bounds.h).abs() < 0.5
            });
        if !same {
            let _ = self.rebuild();
        }
    }

    pub fn set_visible_to_capture(&mut self, visible: bool) {
        self.visible_to_capture = visible;
        self.apply_capture_affinity(visible);
    }

    fn apply_capture_affinity(&mut self, visible: bool) {
        self.effective_capture_visible = visible;
        let affinity = if visible { WDA_NONE } else { WDA_EXCLUDEFROMCAPTURE };
        for p in &self.panels {
            // SAFETY: valid owned hwnd.
            let _ = unsafe { SetWindowDisplayAffinity(p.hwnd, affinity) };
        }
    }

    pub fn primary_bounds(&self) -> [f64; 4] {
        self.panels
            .first()
            .map(|p| {
                [
                    p.bounds.x as f64,
                    p.bounds.y as f64,
                    p.bounds.w as f64,
                    p.bounds.h as f64,
                ]
            })
            .unwrap_or([0.0, 0.0, 1920.0, 1080.0])
    }

    /// Advance drawings, toggle click-through around hovered shapes, repaint,
    /// and drain any clicks routed to the overlay windows.
    pub fn step(
        &mut self,
        board: &mut DrawBoard,
        now: f64,
        pointer_px: (f32, f32),
        renderer: &Renderer,
        palette: &Palette,
    ) -> Vec<OverlayAction> {
        let mut actions = Vec::new();
        let clicks: Vec<(HWND, f32, f32)> = PENDING_CLICKS.with(|c| c.borrow_mut().drain(..).collect());
        for (hwnd, lx, ly) in clicks {
            if let Some(panel) = self.panels.iter().find(|p| p.hwnd == hwnd) {
                let gx = panel.bounds.x + lx;
                let gy = panel.bounds.y + ly;
                if let Some(hit) = board.hit_test(gx, gy, panel.bounds, now, renderer) {
                    match hit {
                        BoardHit::Copy(id) => {
                            if let Some(text) = board.text_of(id) {
                                actions.push(OverlayAction::Copy(text.to_string()));
                            }
                        }
                        BoardHit::Close(id) | BoardHit::Shape(id) | BoardHit::Card(id) => {
                            if let Some(ev) = board.dismiss(id) {
                                actions.push(OverlayAction::Dismissed(ev));
                            }
                        }
                    }
                }
            }
        }

        board.tick(now);
        // Never allow transient click-ripple / drag-trail pulses to contaminate screenshots:
        // exclude overlay panels from capture whenever only pulses are displayed.
        let want_capture_visible = self.visible_to_capture && !board.has_only_pulses();
        if want_capture_visible != self.effective_capture_visible {
            self.apply_capture_affinity(want_capture_visible);
        }
        if board.is_empty() {
            for panel in &mut self.panels {
                if panel.visible {
                    // SAFETY: valid owned hwnd.
                    let _ = unsafe { ShowWindow(panel.hwnd, SW_HIDE) };
                    panel.visible = false;
                }
                set_click_through(panel, true);
            }
            return actions;
        }

        let mut hovered = None;
        for panel in &mut self.panels {
            let hit = if panel.bounds.contains(pointer_px.0, pointer_px.1) {
                board.hit_test(pointer_px.0, pointer_px.1, panel.bounds, now, renderer)
            } else {
                None
            };
            if let Some(h) = hit {
                hovered = Some(h.id());
            }
            set_click_through(panel, hit.is_none());
        }
        board.hover = hovered;
        let rev = board.revision();
        let animating = board.animating(now);
        let dark = palette.appearance == crate::ui::theme::Appearance::Dark;

        for panel in &mut self.panels {
            if !animating && panel.painted_rev == rev && panel.painted_hover == hovered && panel.painted_dark == dark {
                continue;
            }
            let scene = board.scene(panel.bounds, now, palette, renderer);
            if scene.ops.is_empty() {
                if panel.visible {
                    // SAFETY: valid owned hwnd.
                    let _ = unsafe { ShowWindow(panel.hwnd, SW_HIDE) };
                    panel.visible = false;
                }
                set_click_through(panel, true);
                panel.painted_rev = rev;
                panel.painted_hover = hovered;
                panel.painted_dark = dark;
                continue;
            }
            if !panel.visible {
                // SAFETY: valid owned hwnd; never takes focus.
                let _ = unsafe { ShowWindow(panel.hwnd, SW_SHOWNOACTIVATE) };
                panel.visible = true;
            }
            if panel.surface.is_none() {
                panel.surface = Surface::new(renderer, panel.bounds.w, panel.bounds.h, 1.0).ok();
            }
            if let Some(surf) = panel.surface.as_ref()
                && surf.paint(renderer, &scene, palette).is_ok()
            {
                let _ = surf.present(panel.hwnd, panel.bounds.x as i32, panel.bounds.y as i32);
                panel.painted_rev = rev;
                panel.painted_hover = hovered;
                panel.painted_dark = dark;
            }
        }

        actions
    }

    fn destroy_panels(&mut self) {
        for p in self.panels.drain(..) {
            // SAFETY: valid owned hwnd.
            let _ = unsafe { DestroyWindow(p.hwnd) };
        }
    }
}

impl Drop for DrawOverlay {
    fn drop(&mut self) {
        self.destroy_panels();
    }
}

fn set_click_through(panel: &mut Panel, on: bool) {
    if panel.click_through == on {
        return;
    }
    panel.click_through = on;
    // SAFETY: toggle WS_EX_TRANSPARENT on owned layered window.
    unsafe {
        let ex = GetWindowLongW(panel.hwnd, GWL_EXSTYLE);
        let next = if on {
            ex | WS_EX_TRANSPARENT.0 as i32
        } else {
            ex & !(WS_EX_TRANSPARENT.0 as i32)
        };
        let _ = SetWindowLongW(panel.hwnd, GWL_EXSTYLE, next);
    }
}

/// Monitors ordered primary-first, then by `(left, top)`, matching `win::capture::monitors`.
fn monitor_rects() -> Vec<Rect> {
    let mut found: Vec<(bool, RECT)> = Vec::new();
    // SAFETY: callback receives `&mut found` for the duration of EnumDisplayMonitors.
    unsafe extern "system" fn cb(hm: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let out = unsafe { &mut *(data.0 as *mut Vec<(bool, RECT)>) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(hm, &mut info).as_bool() } {
            out.push((info.dwFlags & MONITORINFOF_PRIMARY != 0, info.rcMonitor));
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(cb), LPARAM(&mut found as *mut _ as isize));
    }
    found.sort_by_key(|(primary, r)| (!primary, r.left, r.top));
    found
        .into_iter()
        .map(|(_, r)| {
            Rect::new(
                r.left as f32,
                r.top as f32,
                (r.right - r.left).max(1) as f32,
                (r.bottom - r.top).max(1) as f32,
            )
        })
        .collect()
}

unsafe extern "system" fn draw_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONUP => {
            let x = (lp.0 as i16) as f32;
            let y = ((lp.0 >> 16) as i16) as f32;
            PENDING_CLICKS.with(|c| c.borrow_mut().push((hwnd, x, y)));
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}
