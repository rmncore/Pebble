//! Pebble: a small Windows browser. A plain Win32 window hosting one WebView2 for the sidebar
//! and one per awake tab.
//!
//! Threading: everything runs on the UI thread. The app state sits in a thread-local `RefCell`,
//! and the rule is to never call into WebView2 while it is borrowed, because those calls can
//! re-enter our window procedure and event handlers.

#![windows_subsystem = "windows"]

mod address;
mod blocker;
mod extras;
mod prompt;
mod replace;
mod scriptlets;
mod store;
mod tab;
mod window;

use std::{cell::{Cell, RefCell}, collections::VecDeque, time::Instant};

use serde::Deserialize;
use serde_json::json;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use windows::{
    core::HSTRING,
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        UI::WindowsAndMessaging::{PostMessageW, SetWindowTextW},
    },
};

use store::{SavedTab, Space, Store, Visit};
use tab::Tab;

pub const SIDEBAR: i32 = 248;
pub const SIDEBAR_FOLDED: i32 = 52;
pub const TOPBAR: i32 = 88;
pub const TOPBAR_OPEN: i32 = 460;
const SLEEP_AFTER_SECS: u64 = 30 * 60;

/// Everything the sidebar or a keyboard shortcut can ask for.
#[derive(Deserialize, Debug)]
#[serde(tag = "cmd", rename_all = "camelCase")]
pub enum Cmd {
    Ready,
    New,
    Close { id: Option<u32> },
    Reopen,
    Select { id: u32 },
    Cycle { step: i32 },
    Index { n: usize },
    Pin { id: u32 },
    Go { text: String },
    Suggest { text: String },
    Back,
    Forward,
    Reload,
    Fold,
    Focus,
    Shield,
    Fullscreen,
    Open { id: u32, text: String },
    Private,
    Split { id: Option<u32> },
    Space { n: usize },
    NewSpace,
    Colour { name: String },
    Move { id: u32 },
    Mute { id: u32 },
    Awake { id: u32 },
    Bookmark,
    Library { q: String },
    Forget,
    Import,
    Download { n: usize, action: String },
    Capture,
    Float,
    Set { key: String, value: String },
    Style { css: String },
    Overlay {
        open: bool,
        /// How tall the top bar needs to be while open.
        height: Option<i32>,
    },
    Panel { name: String },
    Peek { url: String },
    PeekKeep,
    PeekClose,
    Beside { url: String },
    Reader,
    Print,
    Zoom { step: i32 },
    Find { text: String, back: bool },
    Folder { id: u32, name: String },
    Collapse { name: String },
    RenameSpace { n: usize, name: String },
    DeleteSpace { n: usize },
    /// Work posted from a WebView2 callback to the message loop.
    #[serde(skip)]
    Run(Job),
}

pub struct Job(Box<dyn FnOnce()>);

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Job")
    }
}

pub fn defer(job: impl FnOnce() + 'static) {
    send(Cmd::Run(Job(Box::new(job))));
}

#[derive(Default)]
pub struct App {
    pub hwnd: HWND,
    pub env: Option<ICoreWebView2Environment>,
    pub ui: Option<(ICoreWebView2Controller, ICoreWebView2)>,
    pub tabs: Vec<Tab>,
    pub active: u32,
    pub next_id: u32,
    pub closed: Vec<SavedTab>,
    pub store: Store,
    pub queue: VecDeque<Cmd>,
    /// The sidebar needs a fresh snapshot.
    pub dirty: bool,
    /// The state file needs writing.
    pub unsaved: bool,
    /// F11 fullscreen, and fullscreen requested by the page (video players).
    pub window_full: bool,
    pub page_full: bool,
    /// Two tabs shown side by side whenever one of them is selected.
    pub split: Option<[u32; 2]>,
    /// The sidebar has a menu or panel open and needs room.
    pub overlay: bool,
    pub overlay_height: Option<i32>,
    /// A temporary tab floating over the current one.
    pub peek: Option<u32>,
    pub downloads: Vec<replace::Download>,
    /// The page whose video floated because the user left for another program.
    pub auto_float: Option<ICoreWebView2>,
    /// When another program came to the front. A video floats only if that lasts.
    pub left_at: Option<Instant>,
    /// When to start a new WebView2 runtime after the old one died, if it has not said it is gone.
    pub restart_at: Option<Instant>,
    /// Failed attempts at starting the runtime again.
    pub restart_tries: u8,
}

thread_local! {
    static APP: RefCell<App> = RefCell::new(App::default());
}

/// Borrows the app state. Do not call WebView2 or window functions from inside `f`.
pub fn app<R>(f: impl FnOnce(&mut App) -> R) -> R {
    APP.with(|a| f(&mut a.borrow_mut()))
}

impl App {
    pub fn tab(&mut self, id: u32) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    /// The tabs on screen, left to right.
    pub fn shown(&self) -> Vec<u32> {
        match self.split {
            Some(pair) if pair.contains(&self.active) => pair.to_vec(),
            _ => vec![self.active],
        }
    }

    fn space_ids(&self) -> Vec<u32> {
        let space = self.store.space;
        let peek = self.peek;
        let here = |t: &&Tab| t.saved.space == space && peek != Some(t.id);
        self.tabs.iter().filter(here).map(|t| t.id).collect()
    }

    pub fn add_tab(&mut self, saved: SavedTab) -> u32 {
        self.next_id += 1;
        let tab = Tab::new(self.next_id, saved);
        // Pinned tabs stay grouped at the top.
        let at = if tab.saved.pinned {
            self.tabs.iter().take_while(|t| t.saved.pinned).count()
        } else {
            self.tabs.len()
        };
        self.tabs.insert(at, tab);
        self.unsaved = true;
        self.dirty = true;
        self.next_id
    }

    pub fn snapshot_to_store(&mut self) {
        let peek = self.peek;
        let kept: Vec<&Tab> = self.tabs.iter().filter(|t| !t.private && peek != Some(t.id)).collect();
        self.store.active = kept.iter().position(|t| t.id == self.active).unwrap_or(0);
        self.store.tabs = kept.iter().map(|t| t.saved.clone()).collect();
    }

    fn ui_state(&self) -> serde_json::Value {
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .filter(|t| t.saved.space == self.store.space && self.peek != Some(t.id))
            .map(|t| {
                json!({
                    "private": t.private,
                    "audio": t.audio,
                    "muted": t.muted,
                    "awake": self.store.awake.contains(&address::host(&t.saved.url)),
                    "id": t.id,
                    "url": t.saved.url,
                    "title": t.saved.title,
                    "icon": t.saved.icon,
                    "pinned": t.saved.pinned,
                    "folder": t.saved.folder,
                    "loading": t.loading,
                    "asleep": t.view.is_none() && !t.creating,
                })
            })
            .collect();
        let current = self.tabs.iter().find(|t| t.id == self.active);
        let host = current.map(|t| address::host(&t.saved.url)).unwrap_or_default();
        json!({
            "type": "state",
            "tabs": tabs,
            "active": self.active,
            "folded": self.store.folded,
            "engine": self.store.engine,
            "canBack": current.is_some_and(|t| t.can_back),
            "canForward": current.is_some_and(|t| t.can_forward),
            "blocked": current.map_or(0, |t| t.blocked),
            "total": self.store.total_blocked,
            "shield": !self.store.allowed.contains(&host),
            "host": host,
            "spaces": self.store.spaces,
            "space": self.store.space,
            "top": self.store.top,
            "letters": self.store.letters,
            "darkPages": self.store.dark_pages,
            "closeHours": self.store.close_hours,
            "collapsed": self.store.collapsed,
            "peek": self.peek.is_some(),
            "downloads": self.downloads.iter().map(|d| json!({
                "name": d.path.rsplit('\\').next(),
                "received": d.received,
                "total": d.total,
                "state": d.state,
            })).collect::<Vec<_>>(),
            "split": self.split,
            "css": self.store.styles.get(&host),
            "bookmarked": current.is_some_and(|t| self.store.bookmarks.iter().any(|b| b.url == t.saved.url)),
        })
    }
}

/// Queues a command and handles it from the message loop, outside any WebView2 callback.
pub fn send(cmd: Cmd) {
    let hwnd = app(|a| {
        a.queue.push_back(cmd);
        a.hwnd
    });
    unsafe {
        let _ = PostMessageW(Some(hwnd), window::WM_COMMANDS, WPARAM(0), LPARAM(0));
    }
}

pub fn drain_commands() {
    while let Some(cmd) = app(|a| a.queue.pop_front()) {
        run(cmd);
    }
    push_state();
}

pub fn push_ui(message: &serde_json::Value) {
    if let Some(ui) = app(|a| a.ui.as_ref().map(|u| u.1.clone())) {
        unsafe {
            let _ = ui.PostWebMessageAsJson(&HSTRING::from(message.to_string()));
        }
    }
}

pub fn push_state() {
    let Some((state, hwnd, title)) = app(|a| {
        if !std::mem::take(&mut a.dirty) {
            return None;
        }
        let title = a
            .tabs
            .iter()
            .find(|t| t.id == a.active && !t.saved.title.is_empty())
            .map_or("Pebble".to_string(), |t| format!("{} - Pebble", t.saved.title));
        Some((a.ui_state(), a.hwnd, title))
    }) else {
        return;
    };
    unsafe {
        let _ = SetWindowTextW(hwnd, &HSTRING::from(title));
    }
    push_ui(&state);
}

fn active_view() -> Option<(ICoreWebView2Controller, ICoreWebView2)> {
    app(|a| {
        let id = a.active;
        a.tab(id).and_then(|t| t.view.clone())
    })
}

/// The page the user is looking at: the peek when one is open, otherwise the active tab.
fn shown_view() -> Option<(ICoreWebView2Controller, ICoreWebView2)> {
    app(|a| {
        let id = a.peek.unwrap_or(a.active);
        a.tab(id).and_then(|t| t.view.clone())
    })
}

pub fn focus_ui() {
    if let Some(ui) = app(|a| a.ui.as_ref().map(|u| u.0.clone())) {
        unsafe {
            let _ = ui.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
    }
}

fn focus_address() {
    let unfolded = app(|a| {
        a.dirty = true;
        std::mem::replace(&mut a.store.folded, false)
    });
    if unfolded {
        window::layout();
    }
    push_state();
    focus_ui();
    push_ui(&json!({ "type": "focus" }));
}

pub fn focus_tab() {
    if let Some((controller, _)) = active_view() {
        unsafe {
            let _ = controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
    }
}

/// Shows a tab, waking whatever is now on screen. A playing video follows the user around.
pub fn select(id: u32) {
    // Going anywhere else dismisses a peek.
    if let Some(peek) = app(|a| a.peek.filter(|&p| p != id)) {
        close_tab(peek);
    }
    let Some((left, back)) = app(|a| {
        let space = a.tab(id)?.saved.space;
        let previous = std::mem::replace(&mut a.active, id);
        a.store.space = space;
        if let Some(t) = a.tab(previous) {
            t.last_active = Instant::now();
        }
        a.dirty = true;
        a.unsaved = true;
        a.page_full = false;
        let shown = a.shown();
        let left = a
            .tab(previous)
            .filter(|t| t.audio && !shown.contains(&previous))
            .and_then(|t| t.view.clone());
        let back = (previous != id).then(|| a.tab(id).and_then(|t| t.view.clone())).flatten();
        Some((left, back))
    }) else {
        return;
    };
    if let Some((_, view)) = left {
        extras::float_video(&view, true);
    }
    for id in app(|a| a.shown()) {
        tab::wake(id);
    }
    window::layout();
    if let Some((_, view)) = back {
        extras::float_video(&view, false);
    }
    focus_tab();
}

/// A playing video floats while another program is in front, and returns with the user.
pub fn app_switched(active: bool) {
    if active {
        app(|a| a.left_at = None);
        if let Some(view) = app(|a| a.auto_float.take()) {
            extras::float_video(&view, false);
        }
        return;
    }
    // Waits a moment: a notification or a quick Alt+Tab should not float the video.
    app(|a| a.left_at = Some(Instant::now()));
}

/// Floats the playing video once the user has really been in another program for a while.
fn float_if_away() {
    let away = app(|a| a.left_at.is_some_and(|t| t.elapsed() >= std::time::Duration::from_millis(1500)));
    if !away {
        return;
    }
    let hwnd = app(|a| {
        a.left_at = None;
        a.hwnd
    });
    // Windows Pebble itself opened, such as the print dialog, do not count as leaving.
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GetForegroundWindow, GetWindow, GA_ROOTOWNER, GW_OWNER};
        let front = GetForegroundWindow();
        if front == hwnd || GetAncestor(front, GA_ROOTOWNER) == hwnd || GetWindow(front, GW_OWNER).is_ok_and(|o| o == hwnd) {
            return;
        }
    }
    let Some(view) = app(|a| {
        // A fullscreen video may be playing on a second monitor.
        if a.page_full {
            return None;
        }
        let shown = a.shown();
        let playing = a.tabs.iter().find(|t| t.audio && shown.contains(&t.id))?;
        Some(playing.view.as_ref()?.1.clone())
    }) else {
        return;
    };
    // A video the user floated themselves stays as it is.
    if extras::float_window(&view).is_none() {
        extras::float_video(&view, true);
        app(|a| a.auto_float = Some(view));
    }
}

fn new_tab(url: &str, private: bool) -> u32 {
    let id = app(|a| {
        let space = a.store.space;
        let id = a.add_tab(SavedTab { url: url.into(), space, ..Default::default() });
        if let Some(t) = a.tab(id) {
            t.private = private;
        }
        id
    });
    select(id);
    id
}

/// Closes a tab the way the user asked for it: a page with unsaved work first gets to ask
/// "Leave this page?". WebView2 skips that question on `Close()`, so the tab first leaves for a
/// blank page, which runs the page's own check, and closes once that navigation finishes.
pub fn request_close(id: u32) {
    let view = app(|a| {
        let peeked = a.peek == Some(id);
        let t = a.tab(id)?;
        let page = t.saved.url.starts_with("http") || t.saved.url.starts_with("file:");
        if peeked || t.failed || !page {
            return None;
        }
        let view = t.view.clone()?;
        t.closing = true;
        Some(view)
    });
    match view {
        Some((_, view)) => unsafe {
            if view.Navigate(&HSTRING::from(tab::CLOSING_URL)).is_err() {
                close_tab(id);
            }
        },
        None => close_tab(id),
    }
}

pub fn close_tab(id: u32) {
    let Some((view, next)) = app(|a| {
        let at = a.tabs.iter().position(|t| t.id == id)?;
        let tab = a.tabs.remove(at);
        let peeked = a.peek == Some(id);
        if peeked {
            a.peek = None;
        }
        if !tab.saved.url.is_empty() && !tab.private && !peeked {
            a.closed.push(tab.saved.clone());
        }
        if a.split.is_some_and(|pair| pair.contains(&id)) {
            a.split = None;
        }
        a.dirty = true;
        a.unsaved = true;
        let next = (a.active == id).then(|| {
            let space = tab.saved.space;
            let same = |t: &&Tab| t.saved.space == space;
            a.tabs[at..]
                .iter()
                .find(same)
                .or_else(|| a.tabs[..at].iter().rev().find(same))
                .map(|t| t.id)
        });
        Some((tab.view, next))
    }) else {
        return;
    };
    if let Some((controller, _)) = view {
        unsafe {
            let _ = controller.Close();
        }
    }
    match next {
        Some(Some(next)) => select(next),
        // The window stays open when its last tab closes.
        Some(None) => {
            new_tab("", false);
        }
        None => window::layout(),
    }
}

fn go(id: u32, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    let Some((url, view)) = app(|a| {
        let url = address::resolve(text, &a.store.engine);
        let t = a.tab(id)?;
        t.saved.url = url.clone();
        t.saved.icon.clear();
        let view = t.view.clone();
        a.dirty = true;
        Some((url, view))
    }) else {
        return;
    };
    match view {
        Some((controller, view)) => unsafe {
            let _ = view.Navigate(&HSTRING::from(url));
            let _ = controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        },
        // A tab still being created picks the new address up when it is ready.
        None => tab::wake(id),
    }
}

fn reload_active() {
    let failed = app(|a| {
        let id = a.active;
        a.tab(id).filter(|t| t.failed).map(|t| t.saved.url.clone())
    });
    if let Some((_, view)) = active_view() {
        unsafe {
            let _ = match failed {
                Some(url) => view.Navigate(&HSTRING::from(url)),
                None => view.Reload(),
            };
        }
    }
}

/// Redraws open new tab pages after the theme changes.
fn repaint_start_pages() {
    let pages: Vec<_> = app(|a| {
        let blank = a.tabs.iter().filter(|t| t.saved.url.is_empty());
        blank
            .filter_map(|t| {
                let view = t.view.clone()?.1;
                Some((view, extras::start_page(&a.store, t.saved.space, t.private)))
            })
            .collect()
    });
    for (view, page) in pages {
        unsafe {
            let _ = view.NavigateToString(&HSTRING::from(page));
        }
    }
}

fn open_peek(url: String) {
    if let Some(old) = app(|a| a.peek) {
        close_tab(old);
    }
    let id = app(|a| {
        let (active, space) = (a.active, a.store.space);
        let private = a.tab(active).is_some_and(|t| t.private);
        let id = a.add_tab(SavedTab { url, space, ..Default::default() });
        if let Some(t) = a.tab(id) {
            t.private = private;
        }
        a.peek = Some(id);
        id
    });
    tab::wake(id);
}

fn switch_space(n: usize) {
    let Some(last) = app(|a| {
        if n >= a.store.spaces.len() {
            return None;
        }
        a.store.space = n;
        a.dirty = true;
        a.unsaved = true;
        Some(a.tabs.iter().filter(|t| t.saved.space == n).max_by_key(|t| t.last_active).map(|t| t.id))
    }) else {
        return;
    };
    match last {
        Some(id) => select(id),
        None => {
            new_tab("", false);
        }
    }
}

fn changed(a: &mut App) {
    a.dirty = true;
    a.unsaved = true;
}

fn library(q: &str) {
    let message = app(|a| {
        let needle = q.to_lowercase();
        let matches = |v: &&Visit| {
            v.url.to_lowercase().contains(&needle) || v.title.to_lowercase().contains(&needle)
        };
        let marks: Vec<_> = a.store.bookmarks.iter().filter(matches).take(100).collect();
        let history: Vec<_> = a.store.history.iter().rev().filter(matches).take(100).collect();
        json!({ "type": "library", "bookmarks": marks, "history": history })
    });
    push_ui(&message);
}

pub fn toast(text: String) {
    push_ui(&json!({ "type": "toast", "text": text }));
}

fn run(cmd: Cmd) {
    match cmd {
        Cmd::Ready => {
            app(|a| a.dirty = true);
            focus_tab();
        }
        Cmd::New => {
            new_tab("", false);
        }
        Cmd::Private => {
            new_tab("", true);
        }
        Cmd::Close { id } => request_close(id.unwrap_or_else(|| app(|a| a.peek.unwrap_or(a.active)))),
        Cmd::Reopen => {
            let id = app(|a| {
                let mut saved = a.closed.pop()?;
                saved.space = saved.space.min(a.store.spaces.len() - 1);
                Some(a.add_tab(saved))
            });
            if let Some(id) = id {
                select(id);
            }
        }
        Cmd::Select { id } => select(id),
        Cmd::Cycle { step } => {
            let id = app(|a| {
                let ids = a.space_ids();
                let at = ids.iter().position(|&i| i == a.active)? as i32;
                Some(ids[(at + step).rem_euclid(ids.len() as i32) as usize])
            });
            if let Some(id) = id {
                select(id);
            }
        }
        Cmd::Index { n } => {
            // Ctrl+9 always means the last tab.
            let id = app(|a| {
                let ids = a.space_ids();
                let tab = if n == 9 { ids.last() } else { ids.get(n.saturating_sub(1)) };
                tab.copied()
            });
            if let Some(id) = id {
                select(id);
            }
        }
        Cmd::Pin { id } => app(|a| {
            if let Some(at) = a.tabs.iter().position(|t| t.id == id) {
                let mut tab = a.tabs.remove(at);
                tab.saved.pinned = !tab.saved.pinned;
                let to = a.tabs.iter().take_while(|t| t.saved.pinned).count();
                a.tabs.insert(to, tab);
                a.dirty = true;
                a.unsaved = true;
            }
        }),
        Cmd::Go { text } => go(app(|a| a.active), &text),
        Cmd::Open { id, text } => go(id, &text),
        Cmd::Suggest { text } => {
            let items = app(|a| a.store.suggest(&text));
            push_ui(&json!({ "type": "suggest", "for": text, "items": items }));
        }
        Cmd::Back => {
            if let Some((_, view)) = active_view() {
                unsafe {
                    let _ = view.GoBack();
                }
            }
        }
        Cmd::Forward => {
            if let Some((_, view)) = active_view() {
                unsafe {
                    let _ = view.GoForward();
                }
            }
        }
        Cmd::Reload => {
            if let Some((_, view)) = active_view() {
                let loading = app(|a| {
                    let id = a.active;
                    a.tab(id).is_some_and(|t| t.loading)
                });
                unsafe {
                    if loading {
                        let _ = view.Stop();
                    }
                }
                if !loading {
                    reload_active();
                }
            }
        }
        Cmd::Fold => {
            app(|a| {
                a.store.folded = !a.store.folded;
                a.dirty = true;
                a.unsaved = true;
            });
            window::layout();
        }
        Cmd::Focus => focus_address(),
        Cmd::Shield => {
            let changed = app(|a| {
                let id = a.active;
                let host = address::host(&a.tab(id)?.saved.url);
                if host.is_empty() {
                    return None;
                }
                if !a.store.allowed.remove(&host) {
                    a.store.allowed.insert(host);
                }
                a.dirty = true;
                a.unsaved = true;
                Some(())
            });
            if changed.is_some() {
                if let Some((_, view)) = active_view() {
                    unsafe {
                        let _ = view.Reload();
                    }
                }
            }
        }
        Cmd::Split { id } => {
            let (active, split) = app(|a| (a.active, a.split));
            let showing = split.is_some_and(|p| p.contains(&active));
            match id {
                Some(other) if other != active => app(|a| a.split = Some([active, other])),
                // The same shortcut closes the split again.
                None if showing => app(|a| a.split = None),
                _ => {
                    let other = new_tab("", false);
                    app(|a| a.split = Some([active, other]));
                }
            }
            app(changed);
            let focus = app(|a| a.active);
            select(focus);
        }
        Cmd::Space { n } => switch_space(n),
        Cmd::NewSpace => {
            if app(|a| a.store.spaces.len() >= store::MAX_SPACES) {
                return;
            }
            let n = app(|a| {
                let n = a.store.spaces.len();
                let colour = ["blue", "pink", "green", "yellow", "purple", "grey"][(n - 1) % 6];
                a.store.spaces.push(Space { name: format!("Space {}", n + 1), colour: colour.into() });
                n
            });
            switch_space(n);
        }
        Cmd::Colour { name } => {
            app(|a| {
                let space = a.store.space;
                a.store.spaces[space].colour = name;
                changed(a);
            });
            repaint_start_pages();
        }
        Cmd::RenameSpace { n, name } => app(|a| {
            let name: String = name.trim().chars().take(24).collect();
            if let Some(space) = a.store.spaces.get_mut(n).filter(|_| !name.is_empty()) {
                space.name = name;
                changed(a);
            }
        }),
        // Its tabs move to the neighbouring space rather than being lost.
        Cmd::DeleteSpace { n: gone } => {
            let next = app(|a| {
                if a.store.spaces.len() < 2 || gone >= a.store.spaces.len() {
                    return None;
                }
                let current = a.store.space;
                a.store.spaces.remove(gone);
                let to = gone.saturating_sub(1);
                for saved in a.tabs.iter_mut().map(|t| &mut t.saved).chain(a.closed.iter_mut()) {
                    if saved.space == gone {
                        saved.space = to;
                    } else if saved.space > gone {
                        saved.space -= 1;
                    }
                }
                changed(a);
                // Stay where the user is unless that space is the one going away.
                Some(match current {
                    c if c == gone => to,
                    c if c > gone => c - 1,
                    c => c,
                })
            });
            if let Some(to) = next {
                switch_space(to);
                repaint_start_pages();
            }
        }
        // Sends a tab to the next space.
        Cmd::Move { id } => {
            let next = app(|a| {
                let count = a.store.spaces.len();
                let t = a.tab(id)?;
                t.saved.space = (t.saved.space + 1) % count;
                if a.split.is_some_and(|p| p.contains(&id)) {
                    a.split = None;
                }
                changed(a);
                (a.active == id).then(|| a.space_ids().first().copied())
            });
            match next {
                Some(Some(other)) => select(other),
                Some(None) => {
                    new_tab("", false);
                }
                None => window::layout(),
            }
        }
        Cmd::Mute { id } => {
            let found = app(|a| {
                let t = a.tab(id)?;
                t.muted = !t.muted;
                let found = t.view.clone().map(|v| (v.1, t.muted));
                a.dirty = true;
                found
            });
            if let Some((view, muted)) = found {
                tab::set_muted(&view, muted);
            }
        }
        Cmd::Awake { id } => app(|a| {
            let Some(host) = a.tab(id).map(|t| address::host(&t.saved.url)) else { return };
            if !host.is_empty() && !a.store.awake.remove(&host) {
                a.store.awake.insert(host);
            }
            changed(a);
        }),
        Cmd::Bookmark => app(|a| {
            let id = a.active;
            let Some(saved) = a.tab(id).map(|t| t.saved.clone()) else { return };
            if saved.url.is_empty() {
                return;
            }
            let before = a.store.bookmarks.len();
            a.store.bookmarks.retain(|b| b.url != saved.url);
            if before == a.store.bookmarks.len() {
                a.store.bookmarks.push(Visit { url: saved.url, title: saved.title });
            }
            changed(a);
        }),
        Cmd::Library { q } => library(&q),
        Cmd::Forget => {
            app(|a| {
                a.store.history.clear();
                changed(a);
            });
            library("");
        }
        Cmd::Import => {
            let added = app(|a| {
                changed(a);
                extras::import_bookmarks(&mut a.store)
            });
            toast(format!("Imported {added} bookmarks"));
        }
        Cmd::Download { n, action } => replace::download_action(n, &action),
        Cmd::Peek { url } => open_peek(url),
        Cmd::PeekKeep => {
            if let Some(id) = app(|a| a.peek.take()) {
                app(changed);
                select(id);
            }
        }
        Cmd::PeekClose => {
            if let Some(id) = app(|a| a.peek) {
                close_tab(id);
                focus_tab();
            }
        }
        Cmd::Beside { url } => {
            let (active, other) = app(|a| {
                let (active, space) = (a.active, a.store.space);
                let private = a.tab(active).is_some_and(|t| t.private);
                let other = a.add_tab(SavedTab { url, space, ..Default::default() });
                if let Some(t) = a.tab(other) {
                    t.private = private;
                }
                a.split = Some([active, other]);
                (active, other)
            });
            tab::wake(other);
            select(active);
        }
        Cmd::Reader => {
            if let Some((_, view)) = shown_view() {
                tab::run_script(&view, extras::READER);
            }
        }
        Cmd::Print => {
            if let Some((_, view)) = shown_view() {
                tab::print(&view);
            }
        }
        Cmd::Zoom { step } => {
            if let Some((controller, _)) = shown_view() {
                unsafe {
                    let mut factor = 1.0;
                    let _ = controller.ZoomFactor(&mut factor);
                    // The same steps Ctrl+mouse wheel uses, so mixing the two stays on round values.
                    const LEVELS: [f64; 14] = [0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0];
                    let next = match step {
                        0 => 1.0,
                        s if s > 0 => LEVELS.iter().copied().find(|&l| l > factor + 0.005).unwrap_or(3.0),
                        _ => LEVELS.iter().rev().copied().find(|&l| l < factor - 0.005).unwrap_or(0.33),
                    };
                    let _ = controller.SetZoomFactor(next);
                    // WebView2 doesn't report zoom set from here, so it is remembered here.
                    app(|a| {
                        let id = a.peek.unwrap_or(a.active);
                        tab::remember_zoom(a, id, next)
                    });
                    toast(format!("Zoom {}%", (next * 100.0).round()));
                }
            }
        }
        Cmd::Find { text, back } => {
            if let (Some((_, view)), Ok(text)) = (shown_view(), serde_json::to_string(&text)) {
                // Reports whether anything matched and how often, so the find box can say so.
                // A failed search also clears the last match so it no longer looks found.
                let script = format!(
                    "(() => {{ const t = {text}; const found = window.find(t, false, {back}, true);                      if (!found) getSelection().removeAllRanges();                      const body = (document.body ? document.body.innerText : '').toLowerCase();                      const q = t.toLowerCase(); let count = 0, at = 0;                      while (q && (at = body.indexOf(q, at)) !== -1) {{ count++; at += q.length; }}                      return {{ found, count }}; }})()"
                );
                let done = webview2_com::ExecuteScriptCompletedHandler::create(Box::new(|_, json: String| {
                    let result: serde_json::Value = serde_json::from_str(&json).unwrap_or_default();
                    let (found, count) = (result["found"].as_bool().unwrap_or(false), result["count"].as_u64().unwrap_or(0));
                    defer(move || push_ui(&json!({ "type": "found", "found": found, "count": count })));
                    Ok(())
                }));
                unsafe {
                    let _ = view.ExecuteScript(&HSTRING::from(script), &done);
                }
            }
        }
        Cmd::Folder { id, name } => app(|a| {
            if let Some(t) = a.tab(id) {
                t.saved.folder = name.trim().into();
                changed(a);
            }
        }),
        Cmd::Collapse { name } => app(|a| {
            if !a.store.collapsed.remove(&name) {
                a.store.collapsed.insert(name);
            }
            changed(a);
        }),
        Cmd::Run(job) => (job.0)(),
        Cmd::Capture => {
            if let Some((_, view)) = active_view() {
                extras::capture(&view, toast);
            }
        }
        Cmd::Float => {
            if let Some((_, view)) = active_view() {
                extras::toggle_float(&view);
            }
        }
        Cmd::Set { key, value } => {
            app(|a| {
                let on = value == "true";
                match key.as_str() {
                    "engine" => a.store.engine = value,
                    "top" => a.store.top = on,
                    "letters" => a.store.letters = on,
                    "darkPages" => a.store.dark_pages = on,
                    "closeHours" => a.store.close_hours = value.parse().unwrap_or(0),
                    _ => return,
                }
                changed(a);
            });
            window::layout();
            if key == "darkPages" {
                reload_active();
            }
        }
        Cmd::Style { css } => {
            app(|a| {
                let id = a.active;
                let Some(host) = a.tab(id).map(|t| address::host(&t.saved.url)) else { return };
                if host.is_empty() {
                    return;
                }
                if css.trim().is_empty() {
                    a.store.styles.remove(&host);
                } else {
                    a.store.styles.insert(host, css);
                }
                changed(a);
            });
            reload_active();
        }
        Cmd::Overlay { open, height } => {
            app(|a| {
                a.overlay = open;
                a.overlay_height = height;
                a.dirty = true;
            });
            window::layout();
        }
        Cmd::Panel { name } => {
            focus_ui();
            push_ui(&json!({ "type": "panel", "name": name }));
        }
        Cmd::Fullscreen => window::toggle_fullscreen(),
    }
}

/// Hides ads that pages on screen insert after loading. Runs about every two seconds.
fn hide_late_ads() {
    thread_local!(static TICKS: Cell<u8> = const { Cell::new(0) });
    let count = TICKS.get().wrapping_add(1) % 7;
    TICKS.set(count);
    if count != 0 {
        return;
    }
    let views: Vec<_> = app(|a| {
        let shown = a.shown();
        let on_screen = a.tabs.iter().filter(|t| shown.contains(&t.id) || a.peek == Some(t.id));
        on_screen.filter_map(|t| Some((t.id, t.view.as_ref()?.1.clone()))).collect()
    });
    for (id, view) in views {
        tab::hide_generic(id, &view);
    }
}

/// Runs a few times a second: refreshes the sidebar, saves state, and puts idle tabs to sleep
/// or closes them.
pub fn tick() {
    push_state();
    float_if_away();
    hide_late_ads();
    let ui = app(|a| a.ui.as_ref().map(|u| u.1.clone()));
    if let Some(window) = ui.and_then(|view| extras::float_window(&view)) {
        extras::hide_from_taskbar(window);
    }
    let (asleep, expired, save) = app(|a| {
        let shown = a.shown();
        let close_after = a.store.close_hours * 3600;
        let mut asleep = Vec::new();
        let mut expired = Vec::new();
        let peek = a.peek;
        for t in &mut a.tabs {
            if peek == Some(t.id) {
                continue;
            }
            let idle = t.last_active.elapsed().as_secs();
            if shown.contains(&t.id) || t.audio || a.store.awake.contains(&address::host(&t.saved.url)) {
                continue;
            }
            if close_after > 0 && idle > close_after && !t.saved.pinned {
                expired.push(t.id);
            } else if idle > SLEEP_AFTER_SECS && !t.private {
                // Private tabs stay awake, since closing them would lose their cookies.
                if let Some(view) = t.view.take() {
                    asleep.push(view);
                    t.loading = false;
                    a.dirty = true;
                }
            }
        }
        (asleep, expired, std::mem::take(&mut a.unsaved))
    });
    for (controller, _) in asleep {
        unsafe {
            let _ = controller.Close();
        }
    }
    expired.into_iter().for_each(close_tab);
    if app(|a| a.restart_at.is_some_and(|at| Instant::now() >= at)) {
        tab::restart();
    }
    if save {
        save_now();
    }
}

pub fn save_now() {
    app(|a| {
        a.snapshot_to_store();
        a.store.save();
    });
}

/// A release build aborts on panic without a word, so the reason goes to crash.log first.
fn log_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;
        let dir = store::data_dir();
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("crash.log")) {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let _ = writeln!(file, "[{secs}] pebble {}: {info}", env!("CARGO_PKG_VERSION"));
        }
        default(info);
    }));
}

fn main() -> windows::core::Result<()> {
    if window::focus_existing_instance() {
        return Ok(());
    }
    log_panics();
    blocker::warm_up();

    let store = Store::load();
    app(|a| {
        for saved in store.tabs.clone() {
            a.add_tab(saved);
        }
        a.active = a.tabs.get(store.active).map_or(0, |t| t.id);
        a.store = store;
        // A URL on the command line opens in its own tab.
        if let Some(arg) = std::env::args().nth(1) {
            let url = address::resolve(&arg, &a.store.engine);
            let space = a.store.space;
            a.active = a.add_tab(SavedTab { url, space, ..Default::default() });
        }
        if a.tabs.is_empty() {
            a.active = a.add_tab(SavedTab::default());
        } else if a.active == 0 {
            a.active = a.tabs[0].id;
        }
        let id = a.active;
        a.store.space = a.tab(id).map_or(0, |t| t.saved.space);
    });

    window::run()
}
