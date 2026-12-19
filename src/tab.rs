//! Creating the WebViews and reacting to what happens inside them.

use std::time::{Duration, Instant};

use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
    core::{w, Interface, BOOL, HSTRING, PWSTR},
    Win32::{
        Foundation::HWND,
        UI::{
            Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_ESCAPE, VK_F11, VK_F5, VK_F6, VK_F9, VK_LEFT, VK_MENU, VK_RIGHT, VK_SHIFT, VK_TAB},
            WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK, PostQuitMessage},
        },
    },
};

use crate::{address, app, blocker, extras, replace, scriptlets, store::SavedTab, window, Cmd};

pub type View = (ICoreWebView2Controller, ICoreWebView2);

const YOUTUBE_SCRIPT: &str = include_str!("../ui/youtube.js");

/// Collects the class names and ids not seen on an earlier pass, for generic cosmetic rules.
const COLLECT_SCRIPT: &str = r#"
(() => {
  const seen = (window.__pebbleSeen ??= new Set());
  const classes = [], ids = [];
  const add = (list, key, name) => {
    if (!seen.has(key)) { seen.add(key); list.push(name); }
  };
  for (const el of document.querySelectorAll('[class],[id]')) {
    if (el.id) add(ids, '#' + el.id, el.id);
    for (const c of el.classList) add(classes, '.' + c, c);
    if (classes.length + ids.length > 8000) break;
  }
  return [classes, ids];
})()
"#;

pub struct Tab {
    pub id: u32,
    pub saved: SavedTab,
    /// `None` while the tab is asleep.
    pub view: Option<View>,
    pub creating: bool,
    pub loading: bool,
    pub can_back: bool,
    pub can_forward: bool,
    pub blocked: u32,
    pub private: bool,
    pub audio: bool,
    pub muted: bool,
    /// The last navigation never reached the site.
    pub failed: bool,
    pub last_active: Instant,
    /// Address of the top-level navigation in flight, which is never blocked.
    navigating: String,
    /// The user asked to close the tab and the page is being given its "Leave this page?" check.
    pub closing: bool,
}

/// Where a closing tab goes so the page's leave check runs before the tab closes.
pub const CLOSING_URL: &str = "about:blank";

impl Tab {
    pub fn new(id: u32, saved: SavedTab) -> Self {
        Tab {
            id,
            saved,
            view: None,
            creating: false,
            loading: false,
            can_back: false,
            can_forward: false,
            blocked: 0,
            private: false,
            audio: false,
            muted: false,
            failed: false,
            last_active: Instant::now(),
            closing: false,
            navigating: String::new(),
        }
    }
}

/// A popup waiting for its WebView, so that `window.opener` keeps working (sign-in flows).
struct Popup {
    args: ICoreWebView2NewWindowRequestedEventArgs,
    deferral: ICoreWebView2Deferral,
}

/// Reads a string that WebView2 allocated for us.
fn read(get: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>) -> String {
    let mut value = PWSTR::null();
    match get(&mut value) {
        Ok(()) => take_pwstr(value),
        Err(_) => String::new(),
    }
}

fn read_bool(get: impl FnOnce(*mut BOOL) -> windows::core::Result<()>) -> bool {
    let mut value = BOOL::default();
    get(&mut value).is_ok() && value.as_bool()
}

fn fatal(hwnd: HWND, error: &windows::core::Error) {
    let text = format!(
        "Pebble could not start the WebView2 runtime.\n\n{}\n\nInstall or repair the \
         Microsoft Edge WebView2 Runtime, then try again.",
        error.message()
    );
    unsafe {
        MessageBoxW(Some(hwnd), &HSTRING::from(text), w!("Pebble"), MB_OK | MB_ICONERROR);
        PostQuitMessage(1);
    }
}

/// Creates the WebView2 environment, then the sidebar, then the first tab.
pub fn start(hwnd: HWND) {
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |result, env| {
            match result.and_then(|()| env.ok_or_else(windows::core::Error::empty)) {
                Ok(env) => {
                    watch_browser(&env);
                    app(|a| {
                        a.env = Some(env);
                        a.restart_tries = 0;
                    });
                    create_sidebar(hwnd);
                }
                Err(e) => failed_start(hwnd, &e),
            }
            Ok(())
        },
    ));
    let profile = HSTRING::from(crate::store::data_dir().join("profile").as_os_str());
    let created = unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            windows::core::PCWSTR::null(),
            &profile,
            None,
            &handler,
        )
    };
    if let Err(e) = created {
        failed_start(hwnd, &e);
    }
}

/// Gives up at once on the first start, but keeps trying for a while after a runtime crash: the
/// old browser process can hold the profile for a moment after it dies.
fn failed_start(hwnd: HWND, error: &windows::core::Error) {
    let retry = app(|a| {
        let retry = (1..5).contains(&a.restart_tries);
        if retry {
            a.restart_at = Some(Instant::now() + Duration::from_secs(2));
        }
        retry
    });
    if !retry {
        fatal(hwnd, error);
    }
}

/// Starts a new runtime once the crashed one has gone, or once waiting for it took too long.
pub fn restart() {
    let Some(hwnd) = app(|a| {
        a.restart_at.take()?;
        a.restart_tries += 1;
        Some(a.hwnd)
    }) else {
        return;
    };
    start(hwnd);
}

fn watch_browser(env: &ICoreWebView2Environment) {
    let Ok(env) = env.cast::<ICoreWebView2Environment5>() else { return };
    let mut token = 0i64;
    unsafe {
        let _ = env.add_BrowserProcessExited(
            &BrowserProcessExitedEventHandler::create(Box::new(|_, _| {
                crate::defer(restart);
                Ok(())
            })),
            &mut token,
        );
    }
}

/// The runtime's browser process died and took every WebView with it. Everything is let go and
/// the tabs fall asleep, keeping their addresses; a new runtime brings back the ones on screen.
fn browser_lost() {
    let Some(controllers) = app(|a| {
        // Every WebView reports the same failure; only the first one counts.
        a.env.take()?;
        a.restart_at = Some(Instant::now() + Duration::from_secs(3));
        a.auto_float = None;
        a.overlay = false;
        a.dirty = true;
        for d in a.downloads.iter_mut().filter(|d| d.state == "running") {
            d.state = "failed";
        }
        let mut controllers: Vec<_> = a.ui.take().into_iter().map(|u| u.0).collect();
        for t in &mut a.tabs {
            t.creating = false;
            t.loading = false;
            controllers.extend(t.view.take().map(|v| v.0));
        }
        Some(controllers)
    }) else {
        return;
    };
    for controller in controllers {
        unsafe {
            let _ = controller.Close();
        }
    }
}

/// A page's renderer crashed or hung. The tab gets a fresh WebView if it is on screen, and
/// otherwise sleeps until it is selected.
fn renderer_lost(id: u32) {
    let Some((controller, shown)) = app(|a| {
        let shown = a.shown().contains(&id) || a.peek == Some(id);
        let t = a.tab(id)?;
        t.loading = false;
        let view = t.view.take()?;
        a.dirty = true;
        Some((view.0, shown))
    }) else {
        return;
    };
    unsafe {
        let _ = controller.Close();
    }
    if shown {
        wake(id);
    }
}

/// The sidebar's renderer crashed or hung: it is built again from scratch.
fn sidebar_lost() {
    let Some((hwnd, controller)) = app(|a| {
        a.env.as_ref()?;
        a.overlay = false;
        a.dirty = true;
        Some((a.hwnd, a.ui.take()?.0))
    }) else {
        return;
    };
    unsafe {
        let _ = controller.Close();
    }
    create_sidebar(hwnd);
}

/// Reports crashed runtime processes. `tab` is `None` for the sidebar.
fn watch_process(view: &ICoreWebView2, tab: Option<u32>) -> windows::core::Result<()> {
    let mut token = 0i64;
    unsafe {
        view.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                args.ProcessFailedKind(&mut kind)?;
                // The runtime brings back its own GPU and utility processes, and a crashed
                // frame only blanks that frame.
                match kind {
                    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => crate::defer(browser_lost),
                    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED
                    | COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE => match tab {
                        Some(id) => crate::defer(move || renderer_lost(id)),
                        None => crate::defer(sidebar_lost),
                    },
                    _ => {}
                }
                Ok(())
            })),
            &mut token,
        )
    }
}

fn new_controller(hwnd: HWND, private: bool, done: impl FnOnce(Option<View>) + 'static) {
    let Some(env) = app(|a| a.env.clone()) else { return done(None) };
    let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
        move |result, controller: Option<ICoreWebView2Controller>| {
            let view = result.ok().and(controller).and_then(|c| {
                let view = unsafe { c.CoreWebView2() }.ok()?;
                Some((c, view))
            });
            done(view);
            Ok(())
        },
    ));
    // On failure the handler is dropped without running.
    unsafe {
        if !private {
            let _ = env.CreateCoreWebView2Controller(hwnd, &handler);
            return;
        }
        // Never fall back to an ordinary WebView for a private tab.
        let Ok(env) = env.cast::<ICoreWebView2Environment10>() else { return };
        let Ok(options) = env.CreateCoreWebView2ControllerOptions() else { return };
        if options.SetIsInPrivateModeEnabled(true).is_ok() {
            let _ = env.CreateCoreWebView2ControllerWithOptions(hwnd, &options, &handler);
        }
    }
}

fn create_sidebar(hwnd: HWND) {
    new_controller(hwnd, false, move |view| {
        let Some((controller, view)) = view else {
            return fatal(hwnd, &windows::core::Error::from_thread());
        };
        let setup = setup_sidebar(&view)
            .and_then(|()| watch_keys(&controller))
            .and_then(|()| watch_process(&view, None));
        if let Err(e) = setup {
            return fatal(hwnd, &e);
        }
        app(|a| a.ui = Some((controller, view.clone())));
        window::layout();
        unsafe {
            let _ = view.NavigateToString(&HSTRING::from(include_str!("../ui/index.html")));
        }
        let active = app(|a| a.active);
        crate::select(active);
    });
}

fn setup_sidebar(view: &ICoreWebView2) -> windows::core::Result<()> {
    let mut token = 0i64;
    unsafe {
        let settings = view.Settings()?;
        settings.SetAreDevToolsEnabled(false)?;
        settings.SetAreDefaultContextMenusEnabled(false)?;
        settings.SetIsZoomControlEnabled(false)?;
        settings.SetIsStatusBarEnabled(false)?;
        settings
            .cast::<ICoreWebView2Settings3>()?
            .SetAreBrowserAcceleratorKeysEnabled(false)?;

        // Only this WebView may send commands, and it never leaves the bundled page.
        view.add_WebMessageReceived(
            &WebMessageReceivedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    let json = read(|v| args.WebMessageAsJson(v));
                    if let Ok(cmd) = serde_json::from_str::<Cmd>(&json) {
                        crate::send(cmd);
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    let uri = read(|v| args.Uri(v));
                    if !uri.starts_with("data:") && uri != "about:blank" {
                        args.SetCancel(true)?;
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetHandled(true)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// Gives a tab a WebView if it does not have one, and loads its address.
pub fn wake(id: u32) {
    create(id, None);
}

fn create(id: u32, popup: Option<Popup>) {
    let Some((hwnd, private)) = app(|a| {
        a.env.as_ref()?;
        let hwnd = a.hwnd;
        let t = a.tab(id)?;
        if t.creating || t.view.is_some() {
            return None;
        }
        t.creating = true;
        let private = t.private;
        a.dirty = true;
        Some((hwnd, private))
    }) else {
        return;
    };
    new_controller(hwnd, private, move |view| {
        let wanted = app(|a| {
            a.dirty = true;
            let t = a.tab(id)?;
            t.creating = false;
            t.view = view.clone();
            Some(())
        });
        let Some((controller, view)) = view else {
            if let Some(p) = popup {
                unsafe {
                    let _ = p.deferral.Complete();
                }
            }
            return;
        };
        if wanted.is_none() || attach(id, &controller, &view).is_err() {
            unsafe {
                let _ = controller.Close();
                if let Some(p) = popup {
                    let _ = p.deferral.Complete();
                }
            }
            return;
        }
        window::layout();
        // Navigate only once the document script is registered.
        let target = view.clone();
        let ready = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(
            move |_, _| {
                let found = app(|a| {
                    let (url, space, private) =
                        a.tab(id).map(|t| (t.saved.url.clone(), t.saved.space, t.private))?;
                    let page = url.is_empty().then(|| extras::start_page(&a.store, space, private));
                    Some((url, page.unwrap_or_default()))
                });
                let Some((url, page)) = found else { return Ok(()) };
                unsafe {
                    match &popup {
                        Some(p) => {
                            p.args.SetNewWindow(&target)?;
                            p.deferral.Complete()?;
                        }
                        None if url.is_empty() => {
                            target.NavigateToString(&HSTRING::from(page))?
                        }
                        None => target.Navigate(&HSTRING::from(url.as_str()))?,
                    }
                    if app(|a| a.peek.unwrap_or(a.active) == id) {
                        controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC)?;
                    }
                }
                Ok(())
            },
        ));
        unsafe {
            let _ = view.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(YOUTUBE_SCRIPT), &ready);
        }
    });
}

pub fn set_muted(view: &ICoreWebView2, muted: bool) {
    if let Ok(view) = view.cast::<ICoreWebView2_8>() {
        unsafe {
            let _ = view.SetIsMuted(muted);
        }
    }
}

/// The Windows print dialog, not the browser's preview.
pub fn print(view: &ICoreWebView2) {
    if let Ok(view) = view.cast::<ICoreWebView2_16>() {
        unsafe {
            let _ = view.ShowPrintUI(COREWEBVIEW2_PRINT_DIALOG_KIND_SYSTEM);
        }
    }
}

pub fn run_script(view: &ICoreWebView2, script: &str) {
    let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
    unsafe {
        let _ = view.ExecuteScript(&HSTRING::from(script), &done);
    }
}

pub fn set_low_memory(view: &ICoreWebView2, low: bool) {
    if let Ok(view) = view.cast::<ICoreWebView2_19>() {
        let level = if low {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
        } else {
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
        };
        unsafe {
            let _ = view.SetMemoryUsageTargetLevel(level);
        }
    }
}

/// The shortcut for a key press, if it is one of ours.
fn shortcut(key: u16) -> Option<Cmd> {
    let down = |k: u16| unsafe { GetKeyState(k.into()) } < 0;
    let (ctrl, shift, alt) = (down(VK_CONTROL.0), down(VK_SHIFT.0), down(VK_MENU.0));
    if key == VK_F11.0 {
        return Some(Cmd::Fullscreen);
    }
    if key == VK_F5.0 {
        return Some(Cmd::Reload);
    }
    if key == VK_F9.0 {
        return Some(Cmd::Reader);
    }
    if key == VK_ESCAPE.0 && app(|a| a.peek.is_some()) {
        return Some(Cmd::PeekClose);
    }
    if alt && !ctrl && key == VK_LEFT.0 {
        return Some(Cmd::Back);
    }
    if alt && !ctrl && key == VK_RIGHT.0 {
        return Some(Cmd::Forward);
    }
    if key == VK_F6.0 || (alt && !ctrl && key == b'D' as u16) {
        return Some(Cmd::Focus);
    }
    if !ctrl || alt {
        return None;
    }
    Some(match (key, shift) {
        (k, false) if k == b'T' as u16 => Cmd::New,
        (k, true) if k == b'T' as u16 => Cmd::Reopen,
        (k, false) if k == b'W' as u16 => Cmd::Close { id: None },
        (k, false) if k == b'L' as u16 => Cmd::Focus,
        (k, false) if k == b'S' as u16 => Cmd::Fold,
        (k, true) if k == b'B' as u16 => Cmd::Shield,
        (k, true) if k == b'N' as u16 => Cmd::Private,
        (k, true) if k == b'E' as u16 => Cmd::Split { id: None },
        (k, true) if k == b'P' as u16 => Cmd::Float,
        (k, true) if k == b'K' as u16 => Cmd::Capture,
        (k, false) if k == b'D' as u16 => Cmd::Bookmark,
        (k, false) if k == b'H' as u16 => Cmd::Panel { name: "library".into() },
        (k, false) if k == b'J' as u16 => Cmd::Panel { name: "downloads".into() },
        (k, false) if k == b'F' as u16 => Cmd::Panel { name: "find".into() },
        (k, false) if k == b'R' as u16 => Cmd::Reload,
        (k, false) if k == b'P' as u16 => Cmd::Print,
        // The plus, minus and zero keys, on the main row and the number pad.
        (0xBB | 0x6B, _) => Cmd::Zoom { step: 1 },
        (0xBD | 0x6D, _) => Cmd::Zoom { step: -1 },
        (0x30 | 0x60, _) => Cmd::Zoom { step: 0 },
        (k, _) if k == VK_TAB.0 => Cmd::Cycle { step: if shift { -1 } else { 1 } },
        (k @ 0x31..=0x39, false) => Cmd::Index { n: (k - 0x30) as usize },
        _ => return None,
    })
}

pub fn watch_keys(controller: &ICoreWebView2Controller) -> windows::core::Result<()> {
    let mut token = 0i64;
    unsafe {
        controller.add_AcceleratorKeyPressed(
            &AcceleratorKeyPressedEventHandler::create(Box::new(|_, args| {
                let Some(args) = args else { return Ok(()) };
                let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                args.KeyEventKind(&mut kind)?;
                if kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                    && kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN
                {
                    return Ok(());
                }
                let mut key = 0u32;
                args.VirtualKey(&mut key)?;
                if let Some(cmd) = shortcut(key as u16) {
                    args.SetHandled(true)?;
                    crate::send(cmd);
                }
                Ok(())
            })),
            &mut token,
        )
    }
}

fn resource_kind(context: COREWEBVIEW2_WEB_RESOURCE_CONTEXT) -> &'static str {
    match context {
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT => "subdocument",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET => "stylesheet",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE => "image",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA => "media",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT => "font",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT => "script",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST
        | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH => "xmlhttprequest",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET => "websocket",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING => "ping",
        _ => "other",
    }
}

/// The page address if blocking applies to it.
fn shielded_page(id: u32) -> Option<String> {
    app(|a| {
        let url = a.tab(id)?.saved.url.clone();
        let on = url.starts_with("http") && !a.store.allowed.contains(&address::host(&url));
        on.then_some(url)
    })
}

fn add_style(view: &ICoreWebView2, css: &str) {
    if css.is_empty() {
        return;
    }
    let Ok(text) = serde_json::to_string(css) else { return };
    let script = format!(
        "(()=>{{const s=document.createElement('style');s.textContent={text};\
         (document.head||document.documentElement)?.appendChild(s)}})()"
    );
    let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
    unsafe {
        let _ = view.ExecuteScript(&HSTRING::from(script), &done);
    }
}

/// A constructed style sheet, which a page's content security policy cannot refuse.
fn hide(view: &ICoreWebView2, css: &str) {
    if css.is_empty() {
        return;
    }
    let Ok(text) = serde_json::to_string(css) else { return };
    run_script(
        view,
        &format!(
            "(()=>{{const s=new CSSStyleSheet();s.replaceSync({text});             document.adoptedStyleSheets=[...document.adoptedStyleSheets,s]}})()"
        ),
    );
}

pub fn hide_generic(id: u32, view: &ICoreWebView2) {
    let Some(url) = shielded_page(id) else { return };
    let target = view.clone();
    let done = ExecuteScriptCompletedHandler::create(Box::new(move |_, json: String| {
        if let Ok((classes, ids)) = serde_json::from_str::<(Vec<String>, Vec<String>)>(&json) {
            hide(&target, &blocker::generic_css(&url, &classes, &ids));
        }
        Ok(())
    }));
    unsafe {
        let _ = view.ExecuteScript(&HSTRING::from(COLLECT_SCRIPT), &done);
    }
}

/// Registers every event handler for a tab's WebView.
fn attach(id: u32, controller: &ICoreWebView2Controller, view: &ICoreWebView2) -> windows::core::Result<()> {
    watch_keys(controller)?;
    watch_process(view, Some(id))?;
    let mut token = 0i64;
    unsafe {
        replace::attach(view)?;
        scriptlets::attach(id, view)?;
        // Zoom is remembered per site. This fires for Ctrl+mouse wheel; Pebble's own zoom keys
        // call `remember_zoom` themselves, since WebView2 doesn't raise it for SetZoomFactor.
        controller.add_ZoomFactorChanged(
            &ZoomFactorChangedEventHandler::create(Box::new(move |controller, _| {
                let Some(controller) = controller else { return Ok(()) };
                let mut factor = 1.0;
                controller.ZoomFactor(&mut factor)?;
                // While a page loads the site's zoom is put back instead of remembered.
                let restore = app(|a| {
                    let (loading, host) = a.tab(id).map(|t| (t.loading, address::host(&t.saved.url)))?;
                    if loading {
                        let saved = a.store.zoom.get(&host).copied().unwrap_or(1.0);
                        return ((factor - saved).abs() >= 0.01).then_some(saved);
                    }
                    if remember_zoom(a, id, factor) {
                        crate::defer(move || crate::toast(format!("Zoom {}%", (factor * 100.0).round())));
                    }
                    None
                });
                if let Some(saved) = restore {
                    controller.SetZoomFactor(saved)?;
                }
                Ok(())
            })),
            &mut token,
        )?;
        let zoomer = controller.clone();
        // Clicking into one half of a split makes it the selected tab.
        controller.add_GotFocus(
            &FocusChangedEventHandler::create(Box::new(move |_, _| {
                let moved = app(|a| {
                    let moved = a.active != id && a.shown().contains(&id);
                    if moved {
                        a.active = id;
                        a.dirty = true;
                    }
                    moved
                });
                if moved {
                    crate::send(Cmd::Overlay { open: false, height: None });
                }
                Ok(())
            })),
            &mut token,
        )?;
        if let Ok(v8) = view.cast::<ICoreWebView2_8>() {
            v8.add_IsDocumentPlayingAudioChanged(
                &IsDocumentPlayingAudioChangedEventHandler::create(Box::new(move |view, _| {
                    let Some(view) = view else { return Ok(()) };
                    let view: ICoreWebView2_8 = view.cast()?;
                    let playing = read_bool(|v| view.IsDocumentPlayingAudio(v));
                    app(|a| {
                        a.dirty = true;
                        if let Some(t) = a.tab(id) {
                            t.audio = playing;
                        }
                    });
                    Ok(())
                })),
                &mut token,
            )?;
        }

        // Ask for every request, including those made by frames and workers where supported.
        match view.cast::<ICoreWebView2_22>() {
            Ok(v) => v.AddWebResourceRequestedFilterWithRequestSourceKinds(
                w!("*"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
            )?,
            Err(_) => view.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?,
        }
        view.add_WebResourceRequested(
            &WebResourceRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let Some(page) = shielded_page(id) else { return Ok(()) };
                let request = args.Request()?;
                let uri = read(|v| request.Uri(v));
                if !uri.starts_with("http") && !uri.starts_with("ws") {
                    return Ok(());
                }
                let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
                args.ResourceContext(&mut context)?;
                let top = context == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT
                    && app(|a| a.tab(id).is_some_and(|t| t.navigating == uri));
                if top {
                    return Ok(());
                }
                let method = read(|v| request.Method(v)).to_ascii_lowercase();
                if blocker::should_block(&uri, &page, resource_kind(context), &method) {
                    if let Some(env) = app(|a| a.env.clone()) {
                        let response = env.CreateWebResourceResponse(None, 403, w!("Blocked"), w!(""))?;
                        args.SetResponse(&response)?;
                        app(|a| {
                            a.store.total_blocked += 1;
                            a.dirty = true;
                            if let Some(t) = a.tab(id) {
                                t.blocked += 1;
                            }
                        });
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;

        view.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                let uri = read(|v| args.Uri(v));
                if let Some(rest) = uri.strip_prefix(extras::SEARCH_URL) {
                    args.SetCancel(true)?;
                    // Only the start page may use this address.
                    if app(|a| a.tab(id).is_some_and(|t| t.saved.url.is_empty())) {
                        let query = url::form_urlencoded::parse(rest.trim_start_matches('?').as_bytes())
                            .find(|(k, _)| k == "q")
                            .map(|(_, v)| v.into_owned());
                        if let Some(text) = query {
                            crate::send(Cmd::Open { id, text });
                        }
                    }
                    return Ok(());
                }
                if uri == CLOSING_URL && app(|a| a.tab(id).is_some_and(|t| t.closing)) {
                    return Ok(());
                }
                app(|a| {
                    a.dirty = true;
                    if let Some(t) = a.tab(id) {
                        // Any other navigation means the user stayed on the page.
                        t.closing = false;
                        t.loading = true;
                        t.blocked = 0;
                        t.navigating = uri.clone();
                        if uri.starts_with("http") {
                            t.failed = false;
                        }
                        // The built-in start page reports a data: address; keep ours blank.
                        if uri.starts_with("http") || uri.starts_with("file:") {
                            t.saved.url = uri;
                        }
                    }
                });
                Ok(())
            })),
            &mut token,
        )?;

        view.add_SourceChanged(
            &SourceChangedEventHandler::create(Box::new(move |view, _| {
                let Some(view) = view else { return Ok(()) };
                let url = read(|v| view.Source(v));
                let zoom = app(|a| {
                    let t = a.tab(id)?;
                    if !(url.starts_with("http") || url.starts_with("file:")) {
                        return None;
                    }
                    t.saved.url = url.clone();
                    a.dirty = true;
                    a.unsaved = true;
                    Some(a.store.zoom.get(&address::host(&url)).copied().unwrap_or(1.0))
                });
                if let Some(zoom) = zoom {
                    zoomer.SetZoomFactor(zoom)?;
                }
                Ok(())
            })),
            &mut token,
        )?;

        view.add_ContentLoading(
            &ContentLoadingEventHandler::create(Box::new(move |view, _| {
                if let (Some(view), Some(url)) = (view, shielded_page(id)) {
                    hide(&view, &blocker::page_css(&url));
                }
                Ok(())
            })),
            &mut token,
        )?;

        let v2: ICoreWebView2_2 = view.cast()?;
        v2.add_DOMContentLoaded(
            &DOMContentLoadedEventHandler::create(Box::new(move |view, _| {
                if let Some(view) = view {
                    hide_generic(id, &view);
                    let (css, dark) = app(|a| {
                        let url = a.tab(id).map(|t| t.saved.url.clone()).unwrap_or_default();
                        let css = a.store.styles.get(&address::host(&url)).cloned();
                        (css, a.store.dark_pages && url.starts_with("http"))
                    });
                    if let Some(css) = css {
                        add_style(&view, &css);
                    }
                    if dark {
                        let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
                        view.ExecuteScript(&HSTRING::from(extras::DARKEN), &done)?;
                    }
                }
                Ok(())
            })),
            &mut token,
        )?;

        view.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(move |view, args| {
                // A closing tab reached the blank page: the page let it go.
                if app(|a| a.tab(id).is_some_and(|t| t.closing)) {
                    let left = view.as_ref().is_some_and(|v| read(|s| v.Source(s)) == CLOSING_URL);
                    if left {
                        crate::defer(move || crate::close_tab(id));
                        return Ok(());
                    }
                }
                // Only failures that never got an answer from the site need our error page.
                let mut failed = false;
                if let Some(args) = args {
                    if !read_bool(|v| args.IsSuccess(v)) {
                        let mut error = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                        args.WebErrorStatus(&mut error)?;
                        let mut code = 0;
                        if let Ok(args) = args.cast::<ICoreWebView2NavigationCompletedEventArgs2>() {
                            args.HttpStatusCode(&mut code)?;
                        }
                        failed = code == 0
                            && error != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED
                            && error != COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED;
                    }
                }
                let broken = app(|a| {
                    a.dirty = true;
                    a.unsaved = true;
                    let t = a.tab(id)?;
                    t.loading = false;
                    if failed {
                        t.failed = true;
                        return Some(t.saved.url.clone());
                    }
                    if !t.failed && !t.private {
                        let (url, title) = (t.saved.url.clone(), t.saved.title.clone());
                        a.store.visit(&url, &title);
                    }
                    None
                });
                if let (Some(view), Some(url)) = (&view, broken) {
                    view.NavigateToString(&HSTRING::from(replace::error_page(&url)))?;
                }
                // Catches ads inserted while the page was loading; `tick` catches later ones.
                if let Some(view) = view {
                    hide_generic(id, &view);
                }
                Ok(())
            })),
            &mut token,
        )?;

        view.add_HistoryChanged(
            &HistoryChangedEventHandler::create(Box::new(move |view, _| {
                let Some(view) = view else { return Ok(()) };
                let back = read_bool(|v| view.CanGoBack(v));
                let forward = read_bool(|v| view.CanGoForward(v));
                app(|a| {
                    a.dirty = true;
                    if let Some(t) = a.tab(id) {
                        t.can_back = back;
                        t.can_forward = forward;
                    }
                });
                Ok(())
            })),
            &mut token,
        )?;

        view.add_DocumentTitleChanged(
            &DocumentTitleChangedEventHandler::create(Box::new(move |view, _| {
                let Some(view) = view else { return Ok(()) };
                let title = read(|v| view.DocumentTitle(v));
                app(|a| {
                    if let Some(t) = a.tab(id) {
                        if !t.saved.url.is_empty() {
                            t.saved.title = title.clone();
                            if !t.private {
                                let url = t.saved.url.clone();
                                a.store.retitle(&url, &title);
                            }
                            a.dirty = true;
                            a.unsaved = true;
                        }
                    }
                });
                Ok(())
            })),
            &mut token,
        )?;

        if let Ok(v15) = view.cast::<ICoreWebView2_15>() {
            v15.add_FaviconChanged(
                &FaviconChangedEventHandler::create(Box::new(move |view, _| {
                    let Some(view) = view else { return Ok(()) };
                    let view: ICoreWebView2_15 = view.cast()?;
                    let icon = read(|v| view.FaviconUri(v));
                    app(|a| {
                        if let Some(t) = a.tab(id) {
                            t.saved.icon = icon;
                            a.dirty = true;
                            a.unsaved = true;
                        }
                    });
                    Ok(())
                })),
                &mut token,
            )?;
        }

        view.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else { return Ok(()) };
                // Popups nobody clicked for are almost always advertising.
                if !read_bool(|v| args.IsUserInitiated(v)) {
                    return args.SetHandled(true);
                }
                let url = read(|v| args.Uri(v));
                if let Some(page) = shielded_page(id) {
                    if blocker::should_block(&url, &page, "popup", "get") {
                        return args.SetHandled(true);
                    }
                }
                args.SetHandled(true)?;
                let popup = Popup { deferral: args.GetDeferral()?, args };
                // A popup stays in its opener's space and privacy.
                let new = app(|a| {
                    let (space, private) = a.tab(id).map_or((0, false), |t| (t.saved.space, t.private));
                    let new = a.add_tab(SavedTab { url, space, ..Default::default() });
                    if let Some(t) = a.tab(new) {
                        t.private = private;
                    }
                    new
                });
                create(new, Some(popup));
                crate::send(Cmd::Select { id: new });
                Ok(())
            })),
            &mut token,
        )?;

        view.add_WindowCloseRequested(
            &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                crate::send(Cmd::Close { id: Some(id) });
                Ok(())
            })),
            &mut token,
        )?;

        view.add_ContainsFullScreenElementChanged(
            &ContainsFullScreenElementChangedEventHandler::create(Box::new(move |view, _| {
                let Some(view) = view else { return Ok(()) };
                let full = read_bool(|v| view.ContainsFullScreenElement(v));
                let changed = app(|a| {
                    let active = a.active == id;
                    if active {
                        a.page_full = full;
                    }
                    active
                });
                if changed {
                    window::apply_fullscreen();
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}

/// Stores `factor` as the zoom for the site tab `id` shows. False when nothing changed.
pub fn remember_zoom(a: &mut crate::App, id: u32, factor: f64) -> bool {
    let Some(t) = a.tab(id) else { return false };
    let host = address::host(&t.saved.url);
    let saved = a.store.zoom.get(&host).copied().unwrap_or(1.0);
    if host.is_empty() || (factor - saved).abs() < 0.01 {
        return false;
    }
    if (factor - 1.0f64).abs() < 0.01 {
        a.store.zoom.remove(&host);
    } else {
        a.store.zoom.insert(host, factor);
    }
    a.unsaved = true;
    true
}
