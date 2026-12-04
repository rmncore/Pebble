//! Self-contained features: start page, picture in picture, page capture, dark pages,
//! bookmark import.

use std::{fs, path::PathBuf, time::SystemTime};

use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::{
    core::{w, HSTRING},
    Win32::{
        Foundation::HWND,
        System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER, STGM_CREATE, STGM_WRITE},
        UI::{
            Shell::{ITaskbarList, SHCreateStreamOnFileEx, TaskbarList},
            WindowsAndMessaging::{
                FindWindowExW, GetWindowLongW, GetWindowThreadProcessId, IsWindowVisible,
                GWL_EXSTYLE, WS_EX_TOPMOST,
            },
        },
    },
};

use crate::store::{Store, Visit};

/// The start page's form submits here. The navigation is intercepted and never leaves the app.
pub const SEARCH_URL: &str = "https://quiet.invalid/go";

/// The page background for a theme: a named colour, or `h<degrees>` for a picked hue.
fn background(theme: &str) -> String {
    if let Some(hue) = theme.strip_prefix('h').and_then(|h| h.parse::<u16>().ok()) {
        return format!("light-dark(hsl({hue} 45% 91%),hsl({hue} 22% 15%))");
    }
    match theme {
        "pink" => "light-dark(#f3d9df,#3a2229)",
        "blue" => "light-dark(#dbe7f5,#1d2937)",
        "green" => "light-dark(#d5ecdb,#1d3025)",
        "yellow" => "light-dark(#f0e6c8,#332d1b)",
        "purple" => "light-dark(#e4daf1,#2b2338)",
        _ => "Canvas",
    }
    .into()
}

/// A new tab: one search field in the middle of the window, in the colour of its space.
pub fn start_page(store: &Store, space: usize, private: bool) -> String {
    let background = if private {
        "#241f31;color-scheme:dark".into()
    } else {
        background(store.spaces.get(space).map_or("", |s| &s.colour))
    };
    let note = if private { "<p>Private tab: no history or cookies are kept.</p>" } else { "" };
    format!(
        "<!doctype html><meta charset=utf-8><title></title><style>:root{{color-scheme:light dark}}\
         body{{margin:0;height:100vh;display:flex;flex-direction:column;gap:12px;align-items:center;\
         justify-content:center;background:{background};font:15px 'Segoe UI',sans-serif}}\
         input{{width:min(580px,80vw);height:50px;padding:0 22px;border:1px solid #8885;border-radius:25px;\
         font:inherit;font-size:17px;box-shadow:0 6px 24px #0002;outline:0}}input:focus{{border-color:#888}}\
         p{{color:GrayText;margin:0}}</style>\
         <form action=\"{SEARCH_URL}\"><input name=q placeholder=\"Search or enter address\" \
         autofocus autocomplete=off spellcheck=false></form>{note}"
    )
}

fn evaluate(view: &ICoreWebView2, expression: &str) {
    // Picture in picture needs a user gesture, which only the DevTools protocol can supply.
    let params = serde_json::json!({ "expression": expression, "userGesture": true }).to_string();
    let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(|_, _| Ok(())));
    unsafe {
        let _ = view.CallDevToolsProtocolMethod(w!("Runtime.evaluate"), &HSTRING::from(params), &done);
    }
}

const FLOAT: &str = "[...document.querySelectorAll('video')].filter(v=>!v.paused&&v.readyState>1)\
    .sort((a,b)=>b.clientWidth*b.clientHeight-a.clientWidth*a.clientHeight)[0]?.requestPictureInPicture()";
const UNFLOAT: &str = "document.pictureInPictureElement&&document.exitPictureInPicture()";

pub fn float_video(view: &ICoreWebView2, float: bool) {
    evaluate(view, if float { FLOAT } else { UNFLOAT });
}

/// The window WebView2 opens for a floating video. It belongs to the runtime's browser process.
pub fn float_window(view: &ICoreWebView2) -> Option<HWND> {
    let mut browser = 0u32;
    unsafe { view.BrowserProcessId(&mut browser) }.ok()?;
    let mut previous = None;
    loop {
        let found = unsafe { FindWindowExW(None, previous, w!("Chrome_WidgetWin_1"), None) }.ok()?;
        let mut process = 0u32;
        unsafe { GetWindowThreadProcessId(found, Some(&mut process)) };
        let topmost = unsafe { GetWindowLongW(found, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST.0 != 0;
        if process == browser && topmost && unsafe { IsWindowVisible(found) }.as_bool() {
            return Some(found);
        }
        previous = Some(found);
    }
}

/// Takes the floating video off the taskbar, leaving Pebble's own button as the only one.
pub fn hide_from_taskbar(window: HWND) {
    unsafe {
        let list: windows::core::Result<ITaskbarList> =
            CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER);
        if let Ok(list) = list {
            if list.HrInit().is_ok() {
                let _ = list.DeleteTab(window);
            }
        }
    }
}

pub fn toggle_float(view: &ICoreWebView2) {
    evaluate(view, &format!("document.pictureInPictureElement?document.exitPictureInPicture():{FLOAT}"));
}

/// Replaces the page with just its article. Running it again reloads the original.
pub const READER: &str = r#"(()=>{
if(document.documentElement.dataset.reader)return location.reload();
const text=e=>[...e.querySelectorAll('p')].reduce((n,p)=>n+p.textContent.length,0);
const total=text(document);if(total<200)return;
let best=document.body;
for(const e of document.querySelectorAll('article,main,section,div'))
if(text(e)>=total*.8&&e.getElementsByTagName('*').length<best.getElementsByTagName('*').length)best=e;
const copy=best.cloneNode(true);
copy.querySelectorAll('script,style,nav,aside,form,iframe,button,input,svg').forEach(e=>e.remove());
copy.querySelectorAll('*').forEach(e=>{e.removeAttribute('style');e.removeAttribute('class');e.removeAttribute('id')});
const title=document.createElement('h1');title.textContent=document.querySelector('h1')?.textContent||document.title;
copy.querySelector('h1')?.remove();
document.querySelectorAll('style,link[rel=stylesheet]').forEach(e=>e.remove());
const style=document.createElement('style');
style.textContent=':root{color-scheme:light dark}body{max-width:680px;margin:48px auto;padding:0 24px;font:19px/1.65 Georgia,serif}img,video{max-width:100%;height:auto}pre{overflow:auto}';
document.head.appendChild(style);
for(const a of [...document.body.attributes])document.body.removeAttribute(a.name);
document.body.replaceChildren(title,copy);
document.documentElement.dataset.reader=1;scrollTo(0,0)})()"#;

/// Inverts pages whose background is light.
pub const DARKEN: &str = "(()=>{const c=[document.body,document.documentElement].map(e=>e&&getComputedStyle(e)\
    .backgroundColor.match(/[\\d.]+/g)).find(m=>m&&m[3]!=='0');\
    if(c&&(+c[0]*.299+ +c[1]*.587+ +c[2]*.114)<128)return;\
    const s=document.createElement('style');s.textContent='html{filter:invert(.92) hue-rotate(180deg)!important;\
    background:#fff}img,video,iframe,canvas{filter:invert(1) hue-rotate(180deg)!important}';\
    document.documentElement.appendChild(s)})()";

/// Saves a picture of the visible page under Pictures\Pebble.
pub fn capture(view: &ICoreWebView2, done: impl FnOnce(String) + 'static) {
    let dir = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join("Pictures")
        .join("Pebble");
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let path = dir.join(format!("capture-{stamp}.png"));
    let _ = fs::create_dir_all(&dir);
    let stream = unsafe {
        SHCreateStreamOnFileEx(
            &HSTRING::from(path.as_os_str()),
            (STGM_CREATE | STGM_WRITE).0,
            0,
            true,
            None,
        )
    };
    let Ok(stream) = stream else { return done("Could not save the capture".into()) };
    let handler = CapturePreviewCompletedHandler::create(Box::new(move |result| {
        done(match result {
            Ok(()) => format!("Saved to {}", path.display()),
            Err(_) => "Could not capture this page".into(),
        });
        Ok(())
    }));
    unsafe {
        let _ = view.CapturePreview(COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, &stream, &handler);
    }
}

/// Copies bookmarks from the default Chrome, Edge and Brave profiles. Returns how many were new.
pub fn import_bookmarks(store: &mut Store) -> usize {
    fn walk(node: &serde_json::Value, store: &mut Store, added: &mut usize) {
        if node["type"] == "url" {
            let url = node["url"].as_str().unwrap_or("");
            if url.starts_with("http") && !store.bookmarks.iter().any(|b| b.url == url) {
                let title = node["name"].as_str().unwrap_or("").into();
                store.bookmarks.push(Visit { url: url.into(), title });
                *added += 1;
            }
        } else if let Some(children) = node["children"].as_array() {
            children.iter().for_each(|c| walk(c, store, added));
        }
    }
    let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else { return 0 };
    let mut added = 0;
    for browser in ["Google\\Chrome", "Microsoft\\Edge", "BraveSoftware\\Brave-Browser"] {
        let file = local.join(browser).join("User Data\\Default\\Bookmarks");
        let Ok(bytes) = fs::read(file) else { continue };
        let Ok(json) = serde_json::from_slice::<serde_json::Value>(&bytes) else { continue };
        if let Some(roots) = json["roots"].as_object() {
            roots.values().for_each(|r| walk(r, store, &mut added));
        }
    }
    added
}
