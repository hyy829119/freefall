//! Win32 window procedures and Direct2D paint helper for Freefall's GUI windows.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_SIZE_U, D2D1_ALPHA_MODE_UNKNOWN, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_FEATURE_LEVEL_DEFAULT, D2D1_HWND_RENDER_TARGET_PROPERTIES, D2D1_PRESENT_OPTIONS_NONE,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
    ID2D1HwndRenderTarget,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DrawTextW, EndPaint, GetDC, HDC,
    PAINTSTRUCT, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::Accessibility::HWINEVENTHOOK;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_ESCAPE, VK_RETURN};
use windows::Win32::UI::Shell::{DefSubclassProc, NIM_ADD};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::{
    APP, EM_SETSEL, HOTKEY_OPEN_ID, HOTKEY_STOP_ID, HOTKEY_TALK_ID, LAST_FOREGROUND, RESTORING_FOCUS, TASKBAR_CREATED,
    TIMER_FRAME, WM_APP_EVENT, WM_APP_HIDE, WM_APP_OPEN, WM_APP_SUBMIT, WM_APP_TRAY, with_app,
};
use crate::ui::draw::{Hit, Scene};
use crate::ui::i18n::tr;
use crate::ui::theme::{Palette, Rgba};
use crate::ui::top_bar;
use crate::win::gui::render::Renderer;
use crate::win::gui::{system, win32};

pub(super) unsafe extern "system" fn foreground_changed(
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

pub(super) unsafe extern "system" fn popover_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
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
                win32::invalidate(edit, true);
                win32::update_window(edit);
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
            let id = if a.scene.hit(x, y) == Some(Hit::Field) {
                IDC_IBEAM
            } else if hover.is_some() {
                IDC_HAND
            } else {
                IDC_ARROW
            };
            win32::set_cursor_id(id);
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
            win32::set_dc_colors(hdc, a.palette.ink.colorref(), a.palette.surface_sunken.colorref());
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
pub(super) fn paint_window(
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

pub(super) unsafe extern "system" fn page_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match with_app(|a| a.page_message(hwnd, msg, wparam, lparam)).flatten() {
        Some(r) => r,
        // SAFETY: default handling.
        None => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub(super) fn dip(lparam: LPARAM, scale: f32) -> (f32, f32) {
    let x = (lparam.0 & 0xFFFF) as i16 as f32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
    (x / scale, y / scale)
}

pub(super) unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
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

pub(super) unsafe extern "system" fn top_bar_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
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
                win32::set_cursor_id(if hit.is_some() { IDC_HAND } else { IDC_ARROW });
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
pub(super) unsafe extern "system" fn edit_proc(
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
                win32::invalidate(hwnd, true);
                return r;
            }
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }
}
