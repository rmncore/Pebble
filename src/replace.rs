//! Our own versions of everything WebView2 would otherwise draw: the right-click menu, script
//! and permission dialogs, downloads and error pages.

use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
    core::{w, Interface, BOOL, HSTRING, PCWSTR, PWSTR},
    Win32::{
        Foundation::POINT,
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::*},
    },
};

use crate::{address, app, defer, Cmd};

/// Context menu entries worth keeping. Everything else is Edge branding or opens Edge panels.
const MENU: &[&str] = &[
    "back", "forward", "reload", "saveAs", "print", "undo", "redo", "cut", "copy", "paste",
    "pasteAndMatchStyle", "selectAll", "emoji", "openLinkInNewWindow", "copyLinkLocation", "saveLinkAs",
    "copyImage", "copyImageLocation", "saveImageAs", "saveMediaAs",
];

/// Spelling suggestions and "Add to dictionary" come with names of their own.
fn kept(name: &str) -> bool {
    MENU.contains(&name) || name.starts_with("spell") || name == "addToDictionary"
}
const PEEK: usize = 900_001;
const BESIDE: usize = 900_002;

pub struct Download {
    op: ICoreWebView2DownloadOperation,
    pub path: String,
    pub received: i64,
    pub total: i64,
    /// "running", "done" or "failed".
    pub state: &'static str,
}

fn read(get: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>) -> String {
    let mut value = PWSTR::null();
    match get(&mut value) {
        Ok(()) => take_pwstr(value),
        Err(_) => String::new(),
    }
}

fn ask(text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let hwnd = app(|a| a.hwnd);
    let answer = unsafe { MessageBoxW(Some(hwnd), &HSTRING::from(text), w!("Pebble"), style) };
    refocus_page();
    answer
}

/// A message box takes keyboard focus from the page, and the page then ignores typing even
/// after a click because it still thinks it has focus. Moving focus to the sidebar and back
/// resets that, the same as clicking the address bar and then the page.
pub fn refocus_page() {
    crate::focus_ui();
    defer(crate::focus_tab);
}

/// How the page is named in dialogs; the start page, error page and local files have no host.
fn site(uri: &str) -> String {
    let host = address::host(uri);
    if host.is_empty() {
        "This page".into()
    } else {
        host
    }
}

thread_local! {
    /// Sites whose dialogs the user turned off, until Pebble restarts.
    static QUIET: std::cell::RefCell<std::collections::HashSet<String>> = Default::default();
    /// The site behind the last dialog, how many it opened in a row and when the last one closed.
    static RECENT: std::cell::RefCell<(String, u32, Option<std::time::Instant>)> = Default::default();
}

/// Counts dialogs a site opens in quick succession and, from the third, offers to stop them.
/// Returns true when the dialog should be skipped.
fn too_many(from: &str) -> bool {
    if QUIET.with(|q| q.borrow().contains(from)) {
        return true;
    }
    let count = RECENT.with(|r| {
        let mut r = r.borrow_mut();
        let quick = r.2.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(3));
        if r.0 == from && quick {
            r.1 += 1;
        } else {
            *r = (from.to_string(), 1, None);
        }
        r.1
    });
    if count < 3 {
        return false;
    }
    let stop = ask(&format!("{from} keeps opening dialogs.

Stop dialogs from this site until Pebble restarts?"), MB_YESNO);
    if stop == IDYES {
        QUIET.with(|q| q.borrow_mut().insert(from.to_string()));
        return true;
    }
    RECENT.with(|r| r.borrow_mut().1 = 0);
    false
}

fn dialog_closed() {
    RECENT.with(|r| r.borrow_mut().2 = Some(std::time::Instant::now()));
}

pub fn attach(view: &ICoreWebView2) -> windows::core::Result<()> {
    let mut token = 0i64;
    unsafe {
        let settings = view.Settings()?;
        settings.SetIsStatusBarEnabled(false)?;
        settings.SetAreDevToolsEnabled(false)?;
        settings.SetAreDefaultScriptDialogsEnabled(false)?;
        settings.SetIsBuiltInErrorPageEnabled(false)?;
        settings.cast::<ICoreWebView2Settings3>()?.SetAreBrowserAcceleratorKeysEnabled(false)?;
        if let Ok(settings) = settings.cast::<ICoreWebView2Settings4>() {
            settings.SetIsPasswordAutosaveEnabled(false)?;
            settings.SetIsGeneralAutofillEnabled(false)?;
        }

        // The handlers only take a deferral: menus and dialogs run from the message loop.
        view.cast::<ICoreWebView2_11>()?.add_ContextMenuRequested(
            &ContextMenuRequestedEventHandler::create(Box::new(|view, args| {
                let (Some(view), Some(args)) = (view, args) else { return Ok(()) };
                args.SetHandled(true)?;
                let deferral = args.GetDeferral()?;
                defer(move || {
                    let _ = menu(&view, &args);
                    let _ = deferral.Complete();
                });
                Ok(())
            })),
            &mut token,
        )?;

        view.add_ScriptDialogOpening(
            &ScriptDialogOpeningEventHandler::create(Box::new(|_, args| {
                let Some(args) = args else { return Ok(()) };
                let deferral = args.GetDeferral()?;
                defer(move || {
                    let mut kind = COREWEBVIEW2_SCRIPT_DIALOG_KIND::default();
                    let _ = args.Kind(&mut kind);
                    let from = site(&read(|v| args.Uri(v)));
                    let message = read(|v| args.Message(v));
                    // A leave-page check is always shown: skipping it would lose the user's work.
                    if kind != COREWEBVIEW2_SCRIPT_DIALOG_KIND_BEFOREUNLOAD && too_many(&from) {
                        let _ = deferral.Complete();
                        return;
                    }
                    let accept = match kind {
                        COREWEBVIEW2_SCRIPT_DIALOG_KIND_ALERT => {
                            ask(&format!("{from} says:

{message}"), MB_OK);
                            true
                        }
                        COREWEBVIEW2_SCRIPT_DIALOG_KIND_CONFIRM => {
                            ask(&format!("{from} asks:

{message}"), MB_OKCANCEL) == IDOK
                        }
                        COREWEBVIEW2_SCRIPT_DIALOG_KIND_BEFOREUNLOAD => {
                            ask("Leave this page? Changes may be lost.", MB_OKCANCEL) == IDOK
                        }
                        _ => {
                            let default = read(|v| args.DefaultText(v));
                            let owner = app(|a| a.hwnd);
                            let answer = crate::prompt::ask(owner, &format!("{from} asks:

{message}"), &default);
                            refocus_page();
                            match answer {
                                Some(text) => {
                                    let _ = args.SetResultText(&HSTRING::from(text));
                                    true
                                }
                                None => false,
                            }
                        }
                    };
                    dialog_closed();
                    if accept {
                        let _ = args.Accept();
                    }
                    let _ = deferral.Complete();
                });
                Ok(())
            })),
            &mut token,
        )?;

        view.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(|_, args| {
                let Some(args) = args else { return Ok(()) };
                // WebView2 would otherwise keep the answer in the profile for good, and Pebble
                // has no setting to undo it. Ask again on the next visit instead.
                if let Ok(args) = args.cast::<ICoreWebView2PermissionRequestedEventArgs3>() {
                    let _ = args.SetSavesInProfile(false);
                }
                let deferral = args.GetDeferral()?;
                defer(move || {
                    let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                    let _ = args.PermissionKind(&mut kind);
                    let what = match kind {
                        COREWEBVIEW2_PERMISSION_KIND_MICROPHONE => "use your microphone",
                        COREWEBVIEW2_PERMISSION_KIND_CAMERA => "use your camera",
                        COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION => "see your location",
                        COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS => "send notifications",
                        COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ => "read your clipboard",
                        _ => "use an extra permission",
                    };
                    let from = site(&read(|v| args.Uri(v))).replace("This page", "this page");
                    let yes = ask(&format!("Allow {from} to {what}?"), MB_YESNO | MB_DEFBUTTON2) == IDYES;
                    let _ = args.SetState(if yes {
                        COREWEBVIEW2_PERMISSION_STATE_ALLOW
                    } else {
                        COREWEBVIEW2_PERMISSION_STATE_DENY
                    });
                    let _ = deferral.Complete();
                });
                Ok(())
            })),
            &mut token,
        )?;

        view.cast::<ICoreWebView2_4>()?.add_DownloadStarting(
            &DownloadStartingEventHandler::create(Box::new(|_, args| {
                let Some(args) = args else { return Ok(()) };
                args.SetHandled(true)?;
                track(args.DownloadOperation()?, read(|v| args.ResultFilePath(v)))
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// Where the page asked for the menu, on screen. A menu opened from the keyboard (the Menu key
/// or Shift+F10) appears at the text cursor or focused element rather than at the mouse.
fn place(view: &ICoreWebView2, args: &ICoreWebView2ContextMenuRequestedEventArgs, hwnd: windows::Win32::Foundation::HWND) -> Option<POINT> {
    unsafe {
        let mut at = POINT::default();
        args.Location(&mut at).ok()?;
        let controller = app(|a| a.tabs.iter().find_map(|t| t.view.as_ref().filter(|v| &v.1 == view).map(|v| v.0.clone())))?;
        let mut bounds = windows::Win32::Foundation::RECT::default();
        controller.Bounds(&mut bounds).ok()?;
        let mut point = POINT { x: bounds.left + at.x, y: bounds.top + at.y };
        windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut point).ok().ok()?;
        Some(point)
    }
}

fn menu(view: &ICoreWebView2, args: &ICoreWebView2ContextMenuRequestedEventArgs) -> windows::core::Result<()> {
    unsafe {
        let popup = CreatePopupMenu()?;
        let target = args.ContextMenuTarget()?;
        let mut has_link = BOOL::default();
        target.HasLinkUri(&mut has_link)?;
        let link = if has_link.as_bool() { read(|v| target.LinkUri(v)) } else { String::new() };
        if link.starts_with("http") {
            AppendMenuW(popup, MF_STRING, PEEK, w!("Peek at link"))?;
            AppendMenuW(popup, MF_STRING, BESIDE, w!("Open link beside this tab"))?;
        }

        let items = args.MenuItems()?;
        let mut count = 0u32;
        items.Count(&mut count)?;
        let (mut added, mut gap) = (has_link.as_bool(), false);
        for i in 0..count {
            let item = items.GetValueAtIndex(i)?;
            let mut kind = COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND::default();
            item.Kind(&mut kind)?;
            if kind == COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_SEPARATOR {
                gap = added;
                continue;
            }
            let name = read(|v| item.Name(v));
            if !kept(&name) {
                continue;
            }
            // Pebble opens these in a tab, not a window.
            let label = match name.as_str() {
                "openLinkInNewWindow" => "Open link in new tab".to_string(),
                _ => read(|v| item.Label(v)),
            };
            // WebView2 hands spelling suggestions over unlabelled and fills them in later,
            // which a native menu can't follow: leave them out rather than show blank rows.
            if label.is_empty() {
                continue;
            }
            if std::mem::take(&mut gap) {
                AppendMenuW(popup, MF_SEPARATOR, 0, PCWSTR::null())?;
            }
            let mut id = 0i32;
            item.CommandId(&mut id)?;
            let mut enabled = BOOL::default();
            item.IsEnabled(&mut enabled)?;
            let flags = if enabled.as_bool() { MF_STRING } else { MF_STRING | MF_GRAYED };
            AppendMenuW(popup, flags, id as usize, &HSTRING::from(label))?;
            added = true;
        }

        let hwnd = app(|a| a.hwnd);
        let at = place(view, args, hwnd).unwrap_or_else(|| {
            let mut at = POINT::default();
            let _ = GetCursorPos(&mut at);
            at
        });
        let chosen = TrackPopupMenu(popup, TPM_RETURNCMD | TPM_RIGHTBUTTON, at.x, at.y, None, hwnd, None).0;
        let _ = DestroyMenu(popup);
        match chosen as usize {
            0 => {}
            PEEK => crate::send(Cmd::Peek { url: link }),
            BESIDE => crate::send(Cmd::Beside { url: link }),
            _ => args.SetSelectedCommandId(chosen)?,
        }
    }
    Ok(())
}

fn track(op: ICoreWebView2DownloadOperation, path: String) -> windows::core::Result<()> {
    let index = app(|a| {
        a.downloads.push(Download { op: op.clone(), path, received: 0, total: 0, state: "running" });
        a.dirty = true;
        a.downloads.len() - 1
    });
    let update = move |op: Option<ICoreWebView2DownloadOperation>| {
        let Some(op) = op else { return };
        let (mut received, mut total) = (0i64, 0i64);
        let mut state = COREWEBVIEW2_DOWNLOAD_STATE::default();
        unsafe {
            let _ = op.BytesReceived(&mut received);
            let _ = op.TotalBytesToReceive(&mut total);
            let _ = op.State(&mut state);
        }
        app(|a| {
            if let Some(d) = a.downloads.get_mut(index) {
                d.received = received;
                d.total = total;
                d.state = match state {
                    COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED => "done",
                    COREWEBVIEW2_DOWNLOAD_STATE_INTERRUPTED => "failed",
                    _ => "running",
                };
                a.dirty = true;
            }
        });
    };
    let mut token = 0i64;
    unsafe {
        op.add_BytesReceivedChanged(
            &BytesReceivedChangedEventHandler::create(Box::new(move |op, _| {
                update(op);
                Ok(())
            })),
            &mut token,
        )?;
        op.add_StateChanged(
            &StateChangedEventHandler::create(Box::new(move |op, _| {
                update(op);
                Ok(())
            })),
            &mut token,
        )?;
    }
    crate::toast("Download started (Ctrl+J)".into());
    Ok(())
}

/// Opens a finished download, shows it in Explorer, or cancels a running one.
pub fn download_action(n: usize, action: &str) {
    let Some((op, path, state)) =
        app(|a| a.downloads.get(n).map(|d| (d.op.clone(), d.path.clone(), d.state)))
    else {
        return;
    };
    unsafe {
        match (action, state) {
            ("cancel", "running") => {
                let _ = op.Cancel();
            }
            ("open", "done") => {
                ShellExecuteW(None, w!("open"), &HSTRING::from(path), None, None, SW_SHOWNORMAL);
            }
            ("show", _) => {
                let select = HSTRING::from(format!("/select,\"{path}\""));
                ShellExecuteW(None, w!("open"), w!("explorer.exe"), &select, None, SW_SHOWNORMAL);
            }
            _ => {}
        }
    }
}

pub fn error_page(url: &str) -> String {
    let host = address::host(url).replace('&', "&amp;").replace('<', "&lt;");
    format!(
        "<!doctype html><meta charset=utf-8><title>{host}</title><style>:root{{color-scheme:light dark}}\
         body{{margin:0;height:100vh;display:flex;flex-direction:column;align-items:center;\
         justify-content:center;font:15px 'Segoe UI',sans-serif}}p{{color:GrayText}}</style>\
         <h2>Can't reach {host}</h2><p>Check the address and your connection, then press Ctrl+R.</p>"
    )
}
