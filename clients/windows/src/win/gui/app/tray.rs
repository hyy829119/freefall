//! System tray icon, tooltip, context menu, and on-demand admin relaunch.

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Shell::{NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::PCWSTR;

use super::{
    App, MENU_CLEAR_DRAWINGS, MENU_COMPANION, MENU_HISTORY, MENU_ONBOARDING, MENU_OPEN, MENU_QUIT, MENU_RESTART_ADMIN,
    MENU_SETTINGS, MENU_TOP_BAR, MENU_UPDATE, PageKind, TRAY_ID, WM_APP_EVENT, WM_APP_TRAY,
};
use crate::ui::draw::Scene;
use crate::ui::i18n::tr;
use crate::ui::theme::BuddyState;
use crate::win::gui::render::wide;
use crate::win::gui::surface::Surface;
use crate::win::gui::{system, win32};

impl App {
    // ---- tray ----

    pub(super) fn tray_data(&self) -> NOTIFYICONDATAW {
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

    pub(super) fn add_tray(&mut self, how: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE) {
        self.tray_state = None;
        self.top_bar.dirty = true;
        self.refresh_tray();
        // SAFETY: the data points at our window and icon.
        unsafe {
            let _ = Shell_NotifyIconW(how, &self.tray_data());
        }
    }

    /// The tray icon is the Drop, in its state's colour (as the Mac menu-bar icon).
    pub(super) fn refresh_tray(&mut self) {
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
                }
                win32::destroy_icon(old);
            }
            self.tray_state = Some(state);
        }
        // SAFETY: as above.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &self.tray_data());
        }
    }

    pub(super) fn tray_menu(&mut self) {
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
            win32::post_msg(self.popover, WM_APP_EVENT);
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

    pub(super) fn restart_as_admin(&mut self) {
        if self.model.running_as_admin {
            return;
        }
        match system::relaunch_as_admin(self.popover) {
            system::RelaunchOutcome::Launched => {
                self.model.uipi_note = None;
                win32::post_quit(0);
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
}
