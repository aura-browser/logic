//! Messages from a page runtime to the browser engine, and the read-only
//! snapshot the engine feeds back to trusted internal pages.

use serde::{Deserialize, Serialize};

/// A fetch request queued by `browser.fetch`. The engine resolves the URL,
/// applies same-origin/CORS/private-network policy and performs the request.
#[derive(Clone, Debug)]
pub struct FetchAction {
    /// Runtime-local callback handle; the engine passes it back verbatim.
    pub handle: u64,
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// Result handed to a page's fetch callback.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FetchOutcome {
    pub ok: bool,
    pub status: u16,
    pub body: String,
    /// Final URL after redirects (empty on transport/policy failure).
    pub url: String,
    /// Lower-cased response headers (first value per name).
    pub headers: Vec<(String, String)>,
    pub error: Option<String>,
}

impl FetchOutcome {
    pub fn failure(message: impl Into<String>) -> Self {
        FetchOutcome {
            ok: false,
            status: 0,
            body: String::new(),
            url: String::new(),
            headers: Vec::new(),
            error: Some(message.into()),
        }
    }
}

/// Privileged actions that only built-in `aura://` pages may request.
#[derive(Clone, Debug)]
pub enum InternalAction {
    CloseTab(u64),
    ActivateTab(u64),
    SwitchSpace(u64),
    AddBookmark {
        title: String,
        url: String,
    },
    RemoveBookmark(u64),
    ClearHistory,
    ClearCookies,
    ClearStorage,
    SetTheme(String),
    /// Switch the chrome/design language: `"vintage"`, `"material"` or `"glass"`.
    SetUiStyle(String),
    /// Switch the regional aesthetic: `"classic"`, `"chinese"`,
    /// `"japanese"` or `"british"`.
    SetRegion(String),
    /// Enable or disable the ambient local-time / weather backdrop.
    SetAmbient(bool),
    /// Select the weather mood: `"auto"`, `"clear"`, `"rain"`, `"snow"`,
    /// `"cloudy"` or `"mist"`.
    SetWeather(String),
    /// Remove one matching history entry (matching URL and visit time).
    RemoveHistory {
        url: String,
        visited_at: i64,
    },
}

/// Side effects requested by page scripts. The engine applies them on the
/// main thread after the running Lua call returns; scripts can never mutate
/// browser state re-entrantly.
#[derive(Clone, Debug)]
pub enum HostAction {
    Navigate(String),
    Open {
        url: String,
        new_tab: bool,
        gesture: bool,
    },
    Back,
    SetTitle(String),
    Fetch(FetchAction),
    Toast(String),
    StorageSet {
        key: String,
        value: String,
    },
    StorageRemove {
        key: String,
    },
    StorageClear,
    Internal(InternalAction),
}

/// Read-only browser snapshot exposed to trusted internal pages through
/// `browser.internal.*`. Refreshed by the engine before every internal
/// render/callback so the chrome always reflects current state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InternalData {
    pub tabs: Vec<InternalTab>,
    pub spaces: Vec<InternalSpace>,
    pub history: Vec<InternalHistory>,
    pub bookmarks: Vec<InternalBookmark>,
    pub theme: String,
    pub ui_style: String,
    pub region: String,
    pub ambient: bool,
    pub weather: String,
    /// True when an enterprise policy file is modifying browser behaviour.
    pub managed: bool,
    /// Human-readable summary of active policy restrictions.
    pub policy_summary: String,
    pub lock_theme: bool,
    pub lock_style: bool,
    pub lock_region: bool,
    pub lock_ambient: bool,
    pub lock_weather: bool,
    pub history_count: usize,
    pub bookmark_count: usize,
    pub storage_bytes: u64,
    pub cookie_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InternalTab {
    pub id: u64,
    pub title: String,
    pub url: String,
    pub active: bool,
    pub space_id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InternalSpace {
    pub id: u64,
    pub name: String,
    pub active: bool,
    pub tab_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InternalHistory {
    pub title: String,
    pub url: String,
    pub visited_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InternalBookmark {
    pub id: u64,
    pub title: String,
    pub url: String,
    pub created_at: i64,
}
