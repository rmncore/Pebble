//! The Win32 window, its layout and the message loop.

use std::cell::Cell;

use windows::{
    core::{w, Result, HSTRING},
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE},
            Gdi::{
                ClientToScreen, CreateSolidBrush, GetMonitorInfoW, MonitorFromWindow, MONITORINFO,
                MONITOR_DEFAULTTONEAREST,
            },
        },
        System::{
            Com::{CoInitializeEx, COINIT_APARTMENTTHREADED},
            LibraryLoader::GetModuleHandleW,
            Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD},
            Threading::CreateMutexW,
        },
        UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
};
use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC;

use crate::{app, tab, SIDEBAR, SIDEBAR_FOLDED, TOPBAR, TOPBAR_OPEN};

pub const WM_COMMANDS: u32 = WM_APP + 1;
const CLASS: windows::core::PCWSTR = w!("PebbleBrowserWindow");

thread_local! {
    /// Window style and placement from before fullscreen.
    static RESTORE: Cell<Option<(i32, WINDOWPLACEMENT)>> = const { Cell::new(None) };
}

pub fn focus_existing_instance() -> bool {
    unsafe {
        // The handle is deliberately kept open for the life of the process.
        let _ = CreateMutexW(None, false, w!("Local\\PebbleBrowser"));
        if GetLastError() != ERROR_ALREADY_EXISTS {
            return false;
        }
        if let Ok(hwnd) = FindWindowW(CLASS, None) {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
        true
    }
}

fn dark_mode() -> bool {
    let mut light: u32 = 1;
    let mut size = 4u32;
    let found = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut light as *mut u32).cast()),
            Some(&mut size),
        )
    };
    found.is_ok() && light == 0
}

pub fn run() -> Result<()> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let instance = GetModuleHandleW(None)?;
        let dark = dark_mode();
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hIcon: LoadIconW(Some(instance.into()), windows::core::PCWSTR(1 as *const u16))?,
            hbrBackground: CreateSolidBrush(windows::Win32::Foundation::COLORREF(if dark {
                0x001c1c1c
            } else {
                0x00f4f4f4
            })),
            ..Default::default()
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            &HSTRING::from("Pebble"),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let dark = windows::core::BOOL::from(dark);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const windows::core::BOOL).cast(),
            4,
        );
        app(|a| a.hwnd = hwnd);
        let _ = ShowWindow(hwnd, SW_SHOWMAXIMIZED);
        tab::start(hwnd);
        SetTimer(Some(hwnd), 1, 300, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        Ok(())
    }
}

/// Brings the child window occupying `bounds` above its siblings. WebView2 does not say which
/// window belongs to which controller, and does not stack newer ones on top.
unsafe fn raise(parent: HWND, bounds: RECT) {
    let mut origin = POINT::default();
    let _ = ClientToScreen(parent, &mut origin);
    let mut next = GetWindow(parent, GW_CHILD);
    while let Ok(child) = next {
        let mut r = RECT::default();
        if GetWindowRect(child, &mut r).is_ok()
            && r.left - origin.x == bounds.left
            && r.top - origin.y == bounds.top
            && r.right - r.left == bounds.right - bounds.left
        {
            let _ = SetWindowPos(child, Some(HWND_TOP), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            return;
        }
        next = GetWindow(child, GW_HWNDNEXT);
    }
}

/// Places the sidebar and the tabs on screen. All sizes are physical pixels.
pub fn layout() {
    let (hwnd, ui, views, side, ui_side, top, full) = app(|a| {
        let shown = a.shown();
        let views: Vec<_> = a
            .tabs
            .iter()
            .filter_map(|t| {
                let view = t.view.clone()?;
                let slot = shown.iter().position(|&id| id == t.id);
                let peek = a.peek == Some(t.id);
                Some((view, slot.map(|s| (s as i32, shown.len() as i32)), t.audio, peek))
            })
            .collect();
        // A folded sidebar that opens a panel or menu grows over the page instead of pushing it
        // aside, so the page does not jump while you search it.
        let side = match a.store.top {
            true => 0,
            false if a.store.folded => SIDEBAR_FOLDED,
            false => SIDEBAR,
        };
        let ui_side = match a.store.top {
            false if a.overlay => SIDEBAR,
            _ => side,
        };
        let top = match a.store.top {
            false => 0,
            true if a.overlay => a.overlay_height.map_or(TOPBAR_OPEN, |h| h.clamp(TOPBAR, TOPBAR_OPEN)),
            true => TOPBAR,
        };
        let ui = a.ui.as_ref().map(|u| u.0.clone());
        (a.hwnd, ui, views, side, ui_side, top, a.window_full || a.page_full)
    });
    unsafe {
        if IsIconic(hwnd).as_bool() {
            return;
        }
        let mut area = RECT::default();
        if GetClientRect(hwnd, &mut area).is_err() {
            return;
        }
        let scale = |v: i32| v * GetDpiForWindow(hwnd) as i32 / 96;
        let (side, ui_side, top) = if full { (0, 0, 0) } else { (scale(side), scale(ui_side), scale(top)) };
        let mut over = None;
        if let Some(ui) = ui {
            let bounds = if top > 0 {
                RECT { bottom: top, ..area }
            } else {
                RECT { right: ui_side, ..area }
            };
            let _ = ui.SetBounds(bounds);
            let _ = ui.SetIsVisible(!full);
            if ui_side > side {
                over = Some(bounds);
            }
        }
        // The peek is added last, so it is last in this list.
        for ((controller, view), slot, audio, peek) in views {
            if peek {
                // Floats over the current page, which stays visible around it.
                let (x, y) = ((area.right - side) / 10, (area.bottom - top) / 14);
                let bounds = RECT {
                    left: side + x,
                    top: top + y,
                    right: area.right - x,
                    bottom: area.bottom - y,
                };
                let _ = controller.SetBounds(bounds);
                let _ = controller.SetIsVisible(true);
                raise(hwnd, bounds);
                tab::set_low_memory(&view, false);
                continue;
            }
            match slot {
                Some((at, count)) => {
                    let gap = if count > 1 { scale(3) } else { 0 };
                    let width = (area.right - side - gap * (count - 1)) / count;
                    let left = side + at * (width + gap);
                    let _ = controller.SetBounds(RECT { left, top, right: left + width, ..area });
                    let _ = controller.SetIsVisible(true);
                    tab::set_low_memory(&view, false);
                }
                None => {
                    let _ = controller.SetIsVisible(false);
                    tab::set_low_memory(&view, !audio);
                }
            }
        }
        if let Some(bounds) = over {
            raise(hwnd, bounds);
        }
    }
}

/// Makes the window cover its monitor while either F11 or a page asks for it.
pub fn apply_fullscreen() {
    let (hwnd, wanted) = app(|a| (a.hwnd, a.window_full || a.page_full));
    let saved = RESTORE.get();
    unsafe {
        if wanted && saved.is_none() {
            let style = GetWindowLongW(hwnd, GWL_STYLE);
            let mut placement = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            let mut monitor = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let found = GetMonitorInfoW(
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                &mut monitor,
            );
            if GetWindowPlacement(hwnd, &mut placement).is_ok() && found.as_bool() {
                RESTORE.set(Some((style, placement)));
                SetWindowLongW(hwnd, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW.0 as i32));
                let r = monitor.rcMonitor;
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOP),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                );
            }
        } else if let (false, Some((style, placement))) = (wanted, saved) {
            RESTORE.set(None);
            SetWindowLongW(hwnd, GWL_STYLE, style);
            let _ = SetWindowPlacement(hwnd, &placement);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
        }
    }
    layout();
}

pub fn toggle_fullscreen() {
    app(|a| a.window_full = !a.window_full);
    apply_fullscreen();
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // Messages can arrive during CreateWindowExW, before the app knows its window.
    let ready = app(|a| a.hwnd == hwnd);
    match msg {
        WM_SIZE if ready => {
            let visible = wparam.0 as u32 != SIZE_MINIMIZED;
            let controllers: Vec<_> = app(|a| {
                let tabs = a.tabs.iter().filter_map(|t| t.view.as_ref().map(|v| v.0.clone()));
                a.ui.iter().map(|u| u.0.clone()).chain(tabs).collect()
            });
            if visible {
                layout();
            } else {
                for c in controllers {
                    unsafe {
                        let _ = c.SetIsVisible(false);
                    }
                }
            }
        }
        WM_MOVE if ready => {
            let controllers: Vec<_> = app(|a| {
                let tabs = a.tabs.iter().filter_map(|t| t.view.as_ref().map(|v| v.0.clone()));
                a.ui.iter().map(|u| u.0.clone()).chain(tabs).collect()
            });
            for c in controllers {
                unsafe {
                    let _ = c.NotifyParentWindowPositionChanged();
                }
            }
        }
        WM_SETFOCUS if ready => {
            let view = app(|a| {
                let id = a.active;
                a.tab(id).and_then(|t| t.view.as_ref().map(|v| v.0.clone()))
            });
            if let Some(view) = view {
                unsafe {
                    let _ = view.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
                }
            }
        }
        WM_DPICHANGED if ready => unsafe {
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
        },
        WM_ACTIVATEAPP if ready => {
            let active = wparam.0 != 0;
            crate::defer(move || crate::app_switched(active));
        }
        WM_COMMANDS if ready => crate::drain_commands(),
        WM_TIMER if ready => crate::tick(),
        WM_CLOSE => {
            crate::save_now();
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
        // Windows is shutting down or signing out.
        WM_ENDSESSION if ready && wparam.0 != 0 => crate::save_now(),
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    LRESULT(0)
}
