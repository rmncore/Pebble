//! Settings, session and history, kept as one JSON file under %LOCALAPPDATA%\Quiet.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

const HISTORY_LIMIT: usize = 2000;
/// More than this no longer fits the sidebar.
pub const MAX_SPACES: usize = 6;

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct SavedTab {
    pub url: String,
    pub title: String,
    pub icon: String,
    pub pinned: bool,
    pub space: usize,
    /// Empty for tabs outside any folder.
    pub folder: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Space {
    pub name: String,
    pub colour: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Visit {
    pub url: String,
    pub title: String,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Store {
    pub tabs: Vec<SavedTab>,
    pub active: usize,
    pub folded: bool,
    pub engine: String,
    /// Hosts where blocking is switched off.
    pub allowed: BTreeSet<String>,
    /// Newest last.
    pub history: Vec<Visit>,
    pub total_blocked: u64,
    pub spaces: Vec<Space>,
    pub space: usize,
    pub bookmarks: Vec<Visit>,
    /// The user's own CSS, by host.
    pub styles: BTreeMap<String, String>,
    /// Hosts whose tabs never sleep or close.
    pub awake: BTreeSet<String>,
    /// Tabs across the top instead of down the side.
    pub top: bool,
    /// Letters instead of favicons.
    pub letters: bool,
    pub dark_pages: bool,
    /// Zero keeps idle tabs forever.
    pub close_hours: u64,
    /// Folders shown closed.
    pub collapsed: BTreeSet<String>,
    /// Zoom factor, by host.
    pub zoom: BTreeMap<String, f64>,
}

pub fn data_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Quiet")
}

impl Store {
    pub fn load() -> Self {
        let mut store: Self = fs::read(data_dir().join("state.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        if store.spaces.is_empty() {
            store.spaces.push(Space { name: "Home".into(), colour: "grey".into() });
        }
        // Tabs from spaces over the limit move into the last one kept.
        store.spaces.truncate(MAX_SPACES);
        let last = store.spaces.len() - 1;
        store.space = store.space.min(last);
        store.tabs.iter_mut().for_each(|t| t.space = t.space.min(last));
        store
    }

    /// Writes to a temporary file first so a crash cannot leave a truncated state file.
    pub fn save(&self) {
        let dir = data_dir();
        let tmp = dir.join("state.tmp");
        let Ok(bytes) = serde_json::to_vec(self) else { return };
        if fs::create_dir_all(&dir).is_ok() && fs::write(&tmp, bytes).is_ok() {
            let _ = fs::rename(tmp, dir.join("state.json"));
        }
    }

    pub fn visit(&mut self, url: &str, title: &str) {
        if !url.starts_with("http") {
            return;
        }
        self.history.retain(|v| v.url != url);
        self.history.push(Visit { url: url.into(), title: title.into() });
        let extra = self.history.len().saturating_sub(HISTORY_LIMIT);
        self.history.drain(..extra);
    }

    /// Pages often set their title after loading has finished.
    pub fn retitle(&mut self, url: &str, title: &str) {
        if let Some(visit) = self.history.iter_mut().rev().find(|v| v.url == url) {
            visit.title = title.into();
        }
    }

    pub fn suggest(&self, text: &str) -> Vec<Visit> {
        let needle = text.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        self.history
            .iter()
            .rev()
            .filter(|v| {
                v.url.to_lowercase().contains(&needle) || v.title.to_lowercase().contains(&needle)
            })
            .take(6)
            .cloned()
            .collect()
    }
}
