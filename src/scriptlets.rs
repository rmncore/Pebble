//! Runs the `+js(...)` filter rules: small scripts that must be in place before a page's own.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use webview2_com::{Microsoft::Web::WebView2::Win32::*, *};
use windows::core::{HSTRING, PWSTR};

use crate::{address, app, blocker};

/// Host name to the id of its registered script, which is `None` until WebView2 reports it.
type Registered = Rc<RefCell<HashMap<String, Option<String>>>>;

/// WebView2 only offers scripts that run in every document, so each one checks its host.
fn guarded(host: &str, script: &str) -> Option<String> {
    let host = serde_json::to_string(host).ok()?;
    Some(format!(
        "(()=>{{if(location.hostname!=={host})return;const scriptletGlobals={{}};\n{script}}})()"
    ))
}

fn remove(view: &ICoreWebView2, script: &str) {
    unsafe {
        let _ = view.RemoveScriptToExecuteOnDocumentCreated(&HSTRING::from(script));
    }
}

/// Registers the script for an address, unless its host already has one.
fn register(view: &ICoreWebView2, registered: &Registered, url: &str) {
    let Ok(parsed) = url::Url::parse(url) else { return };
    let Some(host) = parsed.host_str().map(String::from) else { return };
    if registered.borrow().contains_key(&host) {
        return;
    }
    let script = blocker::page_script(url);
    if script.is_empty() {
        return;
    }
    let Some(script) = guarded(&host, &script) else { return };
    registered.borrow_mut().insert(host.clone(), None);
    let (target, map) = (view.clone(), registered.clone());
    let done = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(
        move |result, id: String| {
            if result.is_ok() {
                match map.borrow_mut().get_mut(&host) {
                    Some(slot) if slot.is_none() => *slot = Some(id),
                    // Blocking was switched off in the meantime.
                    _ => remove(&target, &id),
                }
            }
            Ok(())
        },
    ));
    unsafe {
        let _ = view.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(script), &done);
    }
}

fn allowed(page: &str) -> bool {
    app(|a| a.store.allowed.contains(&address::host(page)))
}

fn target(args: &ICoreWebView2NavigationStartingEventArgs) -> String {
    let mut value = PWSTR::null();
    match unsafe { args.Uri(&mut value) } {
        Ok(()) => take_pwstr(value),
        Err(_) => String::new(),
    }
}

/// Later registrations happen while a navigation waits for us, so they are in place in time.
pub fn attach(id: u32, view: &ICoreWebView2) -> windows::core::Result<()> {
    let registered = Registered::default();
    // A new view's first navigation starts too early to register anything, so do that one now.
    let first = app(|a| a.tab(id).map(|t| t.saved.url.clone())).unwrap_or_default();
    if first.starts_with("http") && !allowed(&first) {
        register(view, &registered, &first);
    }
    let mut token = 0i64;
    let map = registered.clone();
    unsafe {
        view.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |view, args| {
                let (Some(view), Some(args)) = (view, args) else { return Ok(()) };
                let url = target(&args);
                if !url.starts_with("http") {
                    return Ok(());
                }
                if allowed(&url) {
                    let old: Vec<_> = map.borrow_mut().drain().filter_map(|(_, id)| id).collect();
                    old.iter().for_each(|id| remove(&view, id));
                } else {
                    register(&view, &map, &url);
                }
                Ok(())
            })),
            &mut token,
        )?;
        view.add_FrameNavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |view, args| {
                let (Some(view), Some(args)) = (view, args) else { return Ok(()) };
                let url = target(&args);
                let page = app(|a| a.tab(id).map(|t| t.saved.url.clone())).unwrap_or_default();
                if url.starts_with("http") && !allowed(&page) {
                    register(&view, &registered, &url);
                }
                Ok(())
            })),
            &mut token,
        )?;
    }
    Ok(())
}
