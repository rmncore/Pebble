//! A small text box for the page's `prompt()`, since Windows has no ready-made one.

use std::cell::{Cell, RefCell};

use windows::{
    core::{w, HSTRING, PCWSTR},
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::{GetStockObject, DEFAULT_GUI_FONT, HBRUSH, COLOR_WINDOW},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{EnableWindow, SetFocus},
            WindowsAndMessaging::*,
        },
    },
};

const CLASS: PCWSTR = w!("PebblePromptWindow");
const EDIT: i32 = 101;

thread_local! {
    static DONE: Cell<bool> = const { Cell::new(false) };
    static ANSWER: RefCell<Option<String>> = const { RefCell::new(None) };
    static FIELD: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
}

/// Asks for a line of text over `owner`. `None` when the user cancels.
pub fn ask(owner: HWND, message: &str, default: &str) -> Option<String> {
    unsafe {
        let Ok(instance) = GetModuleHandleW(None) else { return None };
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as _),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        // Fails harmlessly when the class is already registered.
        RegisterClassW(&class);

        let scale = |v: i32| v * GetDpiForWindow(owner).max(96) as i32 / 96;
        let (width, height) = (scale(420), scale(190));
        let mut area = RECT::default();
        let _ = GetWindowRect(owner, &mut area);
        let x = area.left + (area.right - area.left - width) / 2;
        let y = area.top + (area.bottom - area.top - height) / 3;

        DONE.set(false);
        ANSWER.set(None);
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            CLASS,
            w!("Pebble"),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            x,
            y,
            width,
            height,
            Some(owner),
            None,
            Some(instance.into()),
            None,
        ) else {
            return None;
        };
        let font = GetStockObject(DEFAULT_GUI_FONT);
        let child = |class: PCWSTR, text: &str, style: WINDOW_STYLE, ex: WINDOW_EX_STYLE, rect: (i32, i32, i32, i32), id: i32| {
            let made = CreateWindowExW(
                ex,
                class,
                &HSTRING::from(text),
                WS_CHILD | WS_VISIBLE | style,
                scale(rect.0),
                scale(rect.1),
                scale(rect.2),
                scale(rect.3),
                Some(hwnd),
                Some(HMENU(id as _)),
                Some(instance.into()),
                None,
            );
            if let Ok(made) = made {
                SendMessageW(made, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            }
            made
        };
        let _ = child(w!("STATIC"), message, WINDOW_STYLE(0), WINDOW_EX_STYLE(0), (14, 12, 380, 48), 0);
        let field = child(
            w!("EDIT"),
            default,
            WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            WS_EX_CLIENTEDGE,
            (14, 66, 380, 24),
            EDIT,
        );
        let _ = child(
            w!("BUTTON"),
            "OK",
            WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
            WINDOW_EX_STYLE(0),
            (220, 104, 84, 28),
            IDOK.0,
        );
        let _ = child(w!("BUTTON"), "Cancel", WS_TABSTOP, WINDOW_EX_STYLE(0), (310, 104, 84, 28), IDCANCEL.0);
        if let Ok(field) = field {
            FIELD.set(field);
            SendMessageW(field, 0x00B1 /* EM_SETSEL */, Some(WPARAM(0)), Some(LPARAM(-1)));
        }

        let _ = EnableWindow(owner, false);
        let _ = ShowWindow(hwnd, SW_SHOW);
        if let Ok(field) = field {
            let _ = SetFocus(Some(field));
        }
        let mut msg = MSG::default();
        while !DONE.get() && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !IsDialogMessageW(hwnd, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let _ = EnableWindow(owner, true);
        let _ = DestroyWindow(hwnd);
        let _ = SetForegroundWindow(owner);
        ANSWER.take()
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COMMAND => {
                let id = (wparam.0 & 0xffff) as i32;
                if id == IDOK.0 {
                    let field = FIELD.get();
                    let mut text = vec![0u16; GetWindowTextLengthW(field) as usize + 1];
                    let len = GetWindowTextW(field, &mut text);
                    ANSWER.set(Some(String::from_utf16_lossy(&text[..len as usize])));
                    DONE.set(true);
                } else if id == IDCANCEL.0 {
                    DONE.set(true);
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                DONE.set(true);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
