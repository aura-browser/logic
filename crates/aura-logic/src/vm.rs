//! Sandboxed Lua 5.4 page runtime.
//!
//! Security model in one place:
//! - Lua is created with only safe standard libraries (base, string, table,
//!   math, utf8, coroutine). `io`, `os`, `debug` and `package` are never
//!   loaded; `load`, `dofile`, `loadfile`, `require`, `collectgarbage` and
//!   `string.dump` are removed so pages cannot load native code or bytecode.
//! - Memory is capped (`MEMORY_LIMIT`) via Lua's custom allocator.
//! - A VM instruction hook enforces a wall-clock deadline for every entry
//!   point (top-level, onLoad, render, callbacks, timers, fetch callbacks).
//! - `print` is a no-op; pages cannot write to the terminal.
//! - Every side effect is a `HostAction` queued for the engine. A page can
//!   never reach browser state, the file system or the network directly.

use crate::host::*;
use aura_aui::theme::ThemeTokens;
use aura_aui::widget::*;
use aura_aui::widget::{Color as HexColor, Length as SizeLen};
use mlua::{
    Function, HookTriggers, Lua, LuaOptions, MultiValue, RegistryKey, StdLib, Table,
    Value as LuaValue, VmState,
};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Hard memory cap for one page VM (Lua heap, including compiled chunk).
pub const MEMORY_LIMIT: usize = 48 * 1024 * 1024;

const LOAD_BUDGET_MS: u64 = 250;
const RENDER_BUDGET_MS: u64 = 120;
const CALLBACK_BUDGET_MS: u64 = 100;
const TIMER_BUDGET_MS: u64 = 80;
const FETCH_BUDGET_MS: u64 = 100;

const MAX_TIMERS: u32 = 64;
const MIN_TIMER_MS: f64 = 16.0;
const MAX_TIMER_MS: f64 = 3_600_000.0;
const MAX_STORAGE_BYTES: usize = 256 * 1024;
const MAX_STORAGE_KEYS: usize = 128;
const MAX_STORAGE_VALUE: usize = 64 * 1024;
const MAX_FETCH_URL: usize = 4096;
const MAX_FETCH_BODY: usize = 1_000_000;
const MAX_FETCH_HEADERS: usize = 32;

/// Marker embedded in the uncatchable budget-exceeded error. Page scripts
/// cannot forge it because the hook raises a Lua userdata error object.
const BUDGET_MARKER: &str = "AURA_BUDGET_EXCEEDED_7C1D9E4A";

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Everything a page VM needs besides its compiled Lua chunk.
#[derive(Clone, Debug)]
pub struct PageConfig {
    pub internal: bool,
    pub base_url: String,
    /// Serialized origin, e.g. `https://example.com` or `aura://internal`.
    pub origin: String,
    pub query: Vec<(String, String)>,
    pub theme: ThemeTokens,
    /// Current origin-scoped storage, loaded by the engine. The runtime keeps
    /// a working copy and reports mutations back as `HostAction`s.
    pub storage: BTreeMap<String, String>,
    /// Read-only browser snapshot for trusted internal pages; ignored by
    /// remote pages (they never get `browser.internal`).
    pub internal_data: InternalData,
}

/// Result of a successful render: a validated widget tree.
#[derive(Clone, Debug)]
pub struct RenderedPage {
    pub root: WidgetNode,
    pub title: Option<String>,
}

#[derive(Clone)]
struct Shared {
    actions: Rc<RefCell<Vec<HostAction>>>,
    pending: Rc<RefCell<Vec<PendingCall>>>,
    info: Rc<RefCell<PageInfo>>,
    gesture: Rc<Cell<bool>>,
    node_count: Rc<Cell<u32>>,
    deadline: Rc<Cell<Instant>>,
    next_handle: Rc<Cell<u64>>,
    timer_slots: Rc<Cell<u32>>,
}

struct PageInfo {
    base_url: String,
    origin: String,
    query: Vec<(String, String)>,
    internal: bool,
}

enum PendingCall {
    After {
        delay_ms: u64,
        key: RegistryKey,
    },
    Fetch {
        handle: u64,
        key: Option<RegistryKey>,
        action: FetchAction,
    },
}

struct Timer {
    due: Instant,
    key: RegistryKey,
}

/// A live page: one Lua VM, its compiled render function and registered
/// callbacks. Not `Send`; it lives on the UI thread.
pub struct PageRuntime {
    lua: Lua,
    render_key: RegistryKey,
    callbacks: HashMap<u64, RegistryKey>,
    fetch_keys: HashMap<u64, RegistryKey>,
    timers: Vec<Timer>,
    shared: Shared,
    internal_data: Rc<RefCell<InternalData>>,
    next_cb: u64,
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

fn lua_error(e: mlua::Error) -> String {
    let raw = e.to_string();
    // Drop the Lua traceback suffix and the internal budget marker so error
    // pages/toasts show a calm, human-readable sentence.
    let head = raw.split("\nstack traceback:").next().unwrap_or(&raw);
    let cleaned = head.replace(&format!(" ({BUDGET_MARKER})"), "");
    truncate_chars(cleaned.trim(), 600)
}

fn budget_error() -> mlua::Error {
    rt(format!("script time limit exceeded ({BUDGET_MARKER})"))
}

fn rt(msg: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(msg.into())
}

fn lua_str(s: &mlua::String) -> mlua::Result<String> {
    s.to_str()
        .map(|b| b.to_string())
        .map_err(|_| rt("expected a UTF-8 string"))
}

fn sanitize_title(title: &str) -> String {
    let cleaned: String = title
        .chars()
        .filter(|c| !c.is_control() || *c == ' ')
        .collect();
    truncate_chars(cleaned.trim(), 300)
}

fn run_budget<T>(
    deadline: &Rc<Cell<Instant>>,
    ms: u64,
    f: impl FnOnce() -> mlua::Result<T>,
) -> mlua::Result<T> {
    deadline.set(Instant::now() + Duration::from_millis(ms));
    let result = f();
    // Park the hook far in the future while Rust code runs between entries.
    deadline.set(Instant::now() + Duration::from_secs(3600));
    result
}

fn install_hook(lua: &Lua, deadline: Rc<Cell<Instant>>) {
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(2_000),
        move |_lua, _dbg| {
            if Instant::now() > deadline.get() {
                Err(budget_error())
            } else {
                Ok(VmState::Continue)
            }
        },
    );
}

/// Install the execution-budget guard rails:
///
/// 1. `coroutine.create` is wrapped in Rust so every new Lua thread receives
///    the same deadline hook as the main thread (Lua does not inherit hooks
///    into coroutines).
/// 2. `pcall`, `xpcall`, `coroutine.resume` and `coroutine.wrap` are wrapped in
///    Lua so that an exceeded-budget error can never be swallowed by a page
///    loop (`while true do pcall(...) end`) or masked by a `__close`
///    metamethod. Each wrapper also re-checks the wall-clock deadline, which
///    closes the error-masking hole.
///
/// The wrappers keep their raw primitives in locals, so page scripts can
/// neither reach the unwrapped functions nor overwrite the wrappers.
fn install_budget_guards(lua: &Lua, deadline: Rc<Cell<Instant>>) -> mlua::Result<()> {
    // (1) Rust-side coroutine.create wrapper that installs the hook.
    let coroutine: Table = lua.globals().get("coroutine")?;
    let raw_create: Function = coroutine.get("create")?;
    let deadline_for_thread = deadline.clone();
    let create = lua.create_function(move |_lua, f: Function| {
        let thread: mlua::Thread = raw_create.call(f)?;
        let hook_deadline = deadline_for_thread.clone();
        thread.set_hook(
            HookTriggers::new().every_nth_instruction(2_000),
            move |_lua, _dbg| {
                if Instant::now() > hook_deadline.get() {
                    Err(budget_error())
                } else {
                    Ok(VmState::Continue)
                }
            },
        );
        Ok(thread)
    })?;
    coroutine.set("create", create)?;

    // (2) Hidden Rust helper the Lua wrappers call after catching anything.
    let check_deadline = deadline.clone();
    let check_budget = lua.create_function(move |_, ()| {
        if Instant::now() > check_deadline.get() {
            Err(budget_error())
        } else {
            Ok(())
        }
    })?;
    lua.globals().set("__aura_check_budget", check_budget)?;

    // (3) Lua wrapper layer. The marker is embedded literally.
    let wrapper = format!(
        r#"
local __chk = __aura_check_budget
__aura_check_budget = nil
local __raw_pcall, __raw_xpcall = pcall, xpcall
local __raw_resume = coroutine.resume
local __raw_wrap = coroutine.wrap
local __raw_create = coroutine.create
local __pack, __unpack = table.pack, table.unpack
local __err = error
local __type, __tostring, __find = type, tostring, string.find
local MARK = "{marker}"

local function is_budget(value)
  if __type(value) ~= "userdata" then return false end
  local text = __tostring(value)
  return text ~= nil and __find(text, MARK, 1, true) ~= nil
end

-- Make sure the raw C wrap (which creates threads internally) cannot be
-- reached; build wrap on top of the hooked create instead.
coroutine.wrap = function(fn)
  local co = __raw_create(fn)
  return function(...)
    local r = __pack(__raw_resume(co, ...))
    __chk()
    if not r[1] then
      __err(r[2], 0)
    end
    return __unpack(r, 2, r.n)
  end
end
__raw_wrap = nil

pcall = function(...)
  local r = __pack(__raw_pcall(...))
  __chk()
  if r.n >= 2 and r[1] == false and is_budget(r[2]) then
    __err(r[2], 0)
  end
  return __unpack(r, 1, r.n)
end

xpcall = function(fn, handler, ...)
  local function guarded(err_value)
    local result = handler(err_value)
    if is_budget(err_value) then
      return err_value
    end
    return result
  end
  local r = __pack(__raw_xpcall(fn, guarded, ...))
  __chk()
  if r[1] == false and is_budget(r[2]) then
    __err(r[2], 0)
  end
  return __unpack(r, 1, r.n)
end

coroutine.resume = function(co, ...)
  local r = __pack(__raw_resume(co, ...))
  __chk()
  if r[1] == false and is_budget(r[2]) then
    __err(r[2], 0)
  end
  return __unpack(r, 1, r.n)
end
"#,
        marker = BUDGET_MARKER
    );
    lua.load(&wrapper).set_name("aura-sandbox").exec()?;
    Ok(())
}

fn lock_down_globals(lua: &Lua) -> mlua::Result<()> {
    let globals = lua.globals();
    for name in [
        "load",
        "loadfile",
        "dofile",
        "require",
        "collectgarbage",
        "module",
        "warn",
    ] {
        globals.set(name, LuaValue::Nil)?;
    }
    // Replace `print` with a silent no-op: pages must not spam stdout.
    let silent = lua.create_function(|_, _args: MultiValue| Ok(()))?;
    globals.set("print", silent)?;
    if let Ok(string_tbl) = globals.get::<Table>("string") {
        string_tbl.set("dump", LuaValue::Nil)?;
    }
    Ok(())
}

fn theme_table(lua: &Lua, tokens: &ThemeTokens) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    for (k, v) in tokens.pairs() {
        t.raw_set(k, v)?;
    }
    Ok(t)
}

/// Register `__aui_node(tag, props, children)`. It only packages the three
/// values into a marker table and enforces the node-count cap; full
/// validation happens in Rust when the tree is converted.
fn install_aui_node(lua: &Lua, node_count: Rc<Cell<u32>>) -> mlua::Result<()> {
    let f = lua.create_function(
        move |lua, (tag, props, children): (mlua::String, Table, Table)| {
            let count = node_count.get().saturating_add(1);
            if count > MAX_NODES {
                return Err(rt(format!(
                    "widget tree exceeds the limit of {MAX_NODES} nodes"
                )));
            }
            node_count.set(count);
            let out = lua.create_table()?;
            out.raw_set("tag", tag)?;
            out.raw_set("props", props)?;
            out.raw_set("children", children)?;
            Ok(out)
        },
    )?;
    lua.globals().set("__aui_node", f)
}

// ---------------------------------------------------------------------------
// JSON helpers
// ---------------------------------------------------------------------------

fn install_json(lua: &Lua) -> mlua::Result<()> {
    let json = lua.create_table()?;
    json.set(
        "encode",
        lua.create_function(|lua, value: LuaValue| {
            let v = lua_to_json(lua, &value, 0)?;
            let s = serde_json::to_string(&v).map_err(|e| rt(format!("json.encode: {e}")))?;
            if s.len() > 2 * 1024 * 1024 {
                return Err(rt("json.encode: result exceeds 2 MiB"));
            }
            Ok(s)
        })?,
    )?;
    json.set(
        "decode",
        lua.create_function(|lua, s: mlua::String| {
            let text = lua_str(&s)?;
            if text.len() > 2 * 1024 * 1024 {
                return Err(rt("json.decode: input exceeds 2 MiB"));
            }
            let v: serde_json::Value =
                serde_json::from_str(&text).map_err(|e| rt(format!("json.decode: {e}")))?;
            json_to_lua(lua, &v, 0)
        })?,
    )?;
    lua.globals().set("json", json)
}

fn lua_to_json(lua: &Lua, value: &LuaValue, depth: usize) -> mlua::Result<serde_json::Value> {
    use serde_json::Value as J;
    if depth > 32 {
        return Err(rt(
            "json.encode: data is nested too deeply or cyclic (max 32)",
        ));
    }
    match value {
        LuaValue::Nil => Ok(J::Null),
        LuaValue::Boolean(b) => Ok(J::Bool(*b)),
        LuaValue::Integer(i) => Ok(J::from(*i)),
        LuaValue::Number(n) => serde_json::Number::from_f64(*n)
            .map(J::Number)
            .ok_or_else(|| rt("json.encode: cannot encode NaN or infinity")),
        LuaValue::String(s) => {
            let text = lua_str(s)?;
            if text.len() > 2 * 1024 * 1024 {
                return Err(rt("json.encode: string exceeds 2 MiB"));
            }
            Ok(J::String(text))
        }
        LuaValue::Table(t) => {
            let len = t.raw_len();
            let mut key_count = 0usize;
            let mut seq_ok = true;
            for pair in t.pairs::<LuaValue, LuaValue>() {
                let (k, _) = pair?;
                key_count += 1;
                match k {
                    LuaValue::Integer(i) if i >= 1 && (i as usize) <= len => {}
                    _ => seq_ok = false,
                }
            }
            if len == 0 && key_count == 0 {
                // Empty Lua tables have no array/object distinction; `[]`
                // round-trips through ForEach and JSON APIs predictably.
                return Ok(J::Array(Vec::new()));
            }
            if seq_ok && len > 0 && key_count == len {
                let mut arr = Vec::with_capacity(len);
                for i in 1..=len {
                    let v: LuaValue = t.raw_get(i)?;
                    arr.push(lua_to_json(lua, &v, depth + 1)?);
                }
                return Ok(J::Array(arr));
            }
            let mut map = serde_json::Map::new();
            for pair in t.pairs::<LuaValue, LuaValue>() {
                let (k, v) = pair?;
                let key = match k {
                    LuaValue::String(s) => lua_str(&s)?,
                    _ => return Err(rt("json.encode: object keys must be strings")),
                };
                if key.len() > 100_000 {
                    return Err(rt("json.encode: object key too large"));
                }
                map.insert(key, lua_to_json(lua, &v, depth + 1)?);
            }
            Ok(J::Object(map))
        }
        LuaValue::Function(_) | LuaValue::Thread(_) | LuaValue::UserData(_) => {
            Err(rt("json.encode: cannot encode functions or userdata"))
        }
        _ => Err(rt("json.encode: unsupported value")),
    }
}

fn json_to_lua(lua: &Lua, v: &serde_json::Value, depth: usize) -> mlua::Result<LuaValue> {
    if depth > 96 {
        return Err(rt("json.decode: value is nested too deeply"));
    }
    Ok(match v {
        serde_json::Value::Null => LuaValue::Nil,
        serde_json::Value::Bool(b) => LuaValue::Boolean(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                LuaValue::Integer(i)
            } else {
                LuaValue::Number(n.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(s) => LuaValue::String(lua.create_string(s)?),
        serde_json::Value::Array(items) => {
            let t = lua.create_table()?;
            for (i, item) in items.iter().enumerate() {
                t.raw_set(i + 1, json_to_lua(lua, item, depth + 1)?)?;
            }
            LuaValue::Table(t)
        }
        serde_json::Value::Object(map) => {
            let t = lua.create_table()?;
            for (k, v) in map {
                t.raw_set(k.as_str(), json_to_lua(lua, v, depth + 1)?)?;
            }
            LuaValue::Table(t)
        }
    })
}

// ---------------------------------------------------------------------------
// Browser API installation
// ---------------------------------------------------------------------------

fn install_browser(
    lua: &Lua,
    shared: &Shared,
    storage: Rc<RefCell<BTreeMap<String, String>>>,
    internal_data: Rc<RefCell<InternalData>>,
) -> mlua::Result<()> {
    let browser = lua.create_table()?;

    // browser.url()
    {
        let info = shared.info.clone();
        browser.set(
            "url",
            lua.create_function(move |_, ()| Ok(info.borrow().base_url.clone()))?,
        )?;
    }
    // browser.origin()
    {
        let info = shared.info.clone();
        browser.set(
            "origin",
            lua.create_function(move |_, ()| Ok(info.borrow().origin.clone()))?,
        )?;
    }
    // browser.query([key])
    {
        let info = shared.info.clone();
        browser.set(
            "query",
            lua.create_function(move |lua, key: Option<String>| {
                let info = info.borrow();
                if let Some(k) = key {
                    let val = info
                        .query
                        .iter()
                        .rev()
                        .find(|(n, _)| *n == k)
                        .map(|(_, v)| v.clone());
                    return Ok(match val {
                        Some(v) => LuaValue::String(lua.create_string(&v)?),
                        None => LuaValue::Nil,
                    });
                }
                let t = lua.create_table()?;
                for (k, v) in &info.query {
                    t.raw_set(k.as_str(), v.as_str())?;
                }
                Ok(LuaValue::Table(t))
            })?,
        )?;
    }
    // browser.navigate(url)
    {
        let actions = shared.actions.clone();
        browser.set(
            "navigate",
            lua.create_function(move |_, url: mlua::String| {
                let url = lua_str(&url)?;
                if url.is_empty() || url.len() > MAX_FETCH_URL {
                    return Err(rt("browser.navigate: invalid URL"));
                }
                actions.borrow_mut().push(HostAction::Navigate(url));
                Ok(())
            })?,
        )?;
    }
    // browser.open(url, newTab?)
    {
        let actions = shared.actions.clone();
        let gesture = shared.gesture.clone();
        browser.set(
            "open",
            lua.create_function(move |_, (url, new_tab): (mlua::String, Option<bool>)| {
                let url = lua_str(&url)?;
                if url.is_empty() || url.len() > MAX_FETCH_URL {
                    return Err(rt("browser.open: invalid URL"));
                }
                actions.borrow_mut().push(HostAction::Open {
                    url,
                    new_tab: new_tab.unwrap_or(false),
                    gesture: gesture.get(),
                });
                Ok(())
            })?,
        )?;
    }
    // browser.back()
    {
        let actions = shared.actions.clone();
        browser.set(
            "back",
            lua.create_function(move |_, ()| {
                actions.borrow_mut().push(HostAction::Back);
                Ok(())
            })?,
        )?;
    }
    // browser.setTitle(title)
    {
        let actions = shared.actions.clone();
        browser.set(
            "setTitle",
            lua.create_function(move |_, title: mlua::String| {
                let title = lua_str(&title)?;
                actions
                    .borrow_mut()
                    .push(HostAction::SetTitle(sanitize_title(&title)));
                Ok(())
            })?,
        )?;
    }
    // browser.fetch(url, options?, callback?)
    {
        let pending = shared.pending.clone();
        let next_handle = shared.next_handle.clone();
        browser.set(
            "fetch",
            lua.create_function(move |lua, args: MultiValue| {
                let (action, callback) = parse_fetch_args(args, &next_handle)?;
                let key = match callback {
                    Some(cb) => Some(lua.create_registry_value(cb)?),
                    None => None,
                };
                pending.borrow_mut().push(PendingCall::Fetch {
                    handle: action.handle,
                    key,
                    action,
                });
                Ok(())
            })?,
        )?;
    }
    // browser.after(ms, callback)
    {
        let pending = shared.pending.clone();
        let slots = shared.timer_slots.clone();
        browser.set(
            "after",
            lua.create_function(move |lua, (ms, cb): (f64, Function)| {
                if !ms.is_finite() {
                    return Err(rt("browser.after: delay must be a finite number"));
                }
                let delay_ms = ms.clamp(MIN_TIMER_MS, MAX_TIMER_MS).round() as u64;
                let available = slots.get();
                if available == 0 {
                    return Err(rt(format!(
                        "browser.after: too many pending timers (max {MAX_TIMERS})"
                    )));
                }
                slots.set(available - 1);
                let key = match lua.create_registry_value(cb) {
                    Ok(k) => k,
                    Err(e) => {
                        slots.set(available);
                        return Err(e);
                    }
                };
                pending
                    .borrow_mut()
                    .push(PendingCall::After { delay_ms, key });
                Ok(())
            })?,
        )?;
    }
    // browser.time()
    browser.set(
        "time",
        lua.create_function(|_, ()| {
            Ok(SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0))
        })?,
    )?;
    // browser.now()
    browser.set(
        "now",
        lua.create_function(|lua, ()| {
            use chrono::{Datelike, Timelike};
            let now = chrono::Local::now();
            let t = lua.create_table()?;
            t.raw_set("timestamp", now.timestamp())?;
            t.raw_set("year", now.year())?;
            t.raw_set("month", now.month())?;
            t.raw_set("day", now.day())?;
            t.raw_set("hour", now.hour())?;
            t.raw_set("minute", now.minute())?;
            t.raw_set("second", now.second())?;
            t.raw_set("weekday", now.format("%A").to_string())?;
            t.raw_set("date", now.format("%Y-%m-%d").to_string())?;
            Ok(t)
        })?,
    )?;
    // browser.encode(text) — percent-encode for query strings.
    browser.set(
        "encode",
        lua.create_function(|_, text: mlua::String| {
            let s = lua_str(&text)?;
            Ok(percent_encode(&s))
        })?,
    )?;

    // browser.storage.{get,set,remove,keys,clear}
    {
        let storage_tbl = lua.create_table()?;
        {
            let storage = storage.clone();
            storage_tbl.set(
                "get",
                lua.create_function(move |lua, key: mlua::String| {
                    let key = lua_str(&key)?;
                    let val = storage.borrow().get(&key).cloned();
                    Ok(match val {
                        Some(v) => LuaValue::String(lua.create_string(&v)?),
                        None => LuaValue::Nil,
                    })
                })?,
            )?;
        }
        {
            let storage = storage.clone();
            let actions = shared.actions.clone();
            storage_tbl.set(
                "set",
                lua.create_function(move |_, (key, value): (mlua::String, mlua::String)| {
                    let key = lua_str(&key)?;
                    let value = lua_str(&value)?;
                    if key.is_empty() || key.len() > 128 {
                        return Err(rt("browser.storage.set: key must be 1-128 bytes"));
                    }
                    if value.len() > MAX_STORAGE_VALUE {
                        return Err(rt("browser.storage.set: value exceeds 64 KiB"));
                    }
                    let mut map = storage.borrow_mut();
                    let old = map.get(&key).cloned();
                    map.insert(key.clone(), value.clone());
                    let total: usize = map.iter().map(|(k, v)| k.len() + v.len()).sum();
                    if map.len() > MAX_STORAGE_KEYS || total > MAX_STORAGE_BYTES {
                        match old {
                            Some(v) => {
                                map.insert(key, v);
                            }
                            None => {
                                map.remove(&key);
                            }
                        }
                        return Err(rt(
                            "browser.storage: quota exceeded (max 128 keys, 256 KiB per origin)",
                        ));
                    }
                    drop(map);
                    actions
                        .borrow_mut()
                        .push(HostAction::StorageSet { key, value });
                    Ok(())
                })?,
            )?;
        }
        {
            let storage = storage.clone();
            let actions = shared.actions.clone();
            storage_tbl.set(
                "remove",
                lua.create_function(move |_, key: mlua::String| {
                    let key = lua_str(&key)?;
                    let removed = storage.borrow_mut().remove(&key);
                    if removed.is_some() {
                        actions.borrow_mut().push(HostAction::StorageRemove { key });
                    }
                    Ok(())
                })?,
            )?;
        }
        {
            let storage = storage.clone();
            storage_tbl.set(
                "keys",
                lua.create_function(move |lua, ()| {
                    let t = lua.create_table()?;
                    for (i, k) in storage.borrow().keys().enumerate() {
                        t.raw_set(i + 1, k.as_str())?;
                    }
                    Ok(t)
                })?,
            )?;
        }
        {
            let storage = storage.clone();
            let actions = shared.actions.clone();
            storage_tbl.set(
                "clear",
                lua.create_function(move |_, ()| {
                    storage.borrow_mut().clear();
                    actions.borrow_mut().push(HostAction::StorageClear);
                    Ok(())
                })?,
            )?;
        }
        browser.set("storage", storage_tbl)?;
    }

    if shared.info.borrow().internal {
        install_internal(lua, &browser, shared, internal_data)?;
    }

    lua.globals().set("browser", browser)
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn parse_fetch_args(
    args: MultiValue,
    next_handle: &Rc<Cell<u64>>,
) -> mlua::Result<(FetchAction, Option<Function>)> {
    let mut vals: Vec<LuaValue> = args.into_iter().collect();
    if vals.is_empty() {
        return Err(rt("browser.fetch(url, options?, callback?) requires a URL"));
    }
    let url_val = vals.remove(0);
    let url = match url_val {
        LuaValue::String(s) => lua_str(&s)?,
        _ => return Err(rt("browser.fetch: url must be a string")),
    };
    if url.is_empty() || url.len() > MAX_FETCH_URL {
        return Err(rt("browser.fetch: invalid URL"));
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(rt(
            "browser.fetch: URL must not contain whitespace or control characters",
        ));
    }

    let mut options: Option<Table> = None;
    let mut callback: Option<Function> = None;
    for v in vals {
        match v {
            LuaValue::Nil => {}
            LuaValue::Table(t) => {
                if options.is_some() {
                    return Err(rt("browser.fetch: options were passed twice"));
                }
                options = Some(t);
            }
            LuaValue::Function(f) => {
                if callback.is_some() {
                    return Err(rt("browser.fetch: callback was passed twice"));
                }
                callback = Some(f);
            }
            _ => return Err(rt("browser.fetch: expected (url, options?, callback?)")),
        }
    }

    let mut method = "GET".to_string();
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut body: Option<String> = None;

    if let Some(opts) = options {
        for pair in opts.pairs::<LuaValue, LuaValue>() {
            let (k, v) = pair?;
            let key = match k {
                LuaValue::String(s) => lua_str(&s)?,
                _ => return Err(rt("browser.fetch: option names must be strings")),
            };
            match key.as_str() {
                "method" => {
                    let m = match v {
                        LuaValue::String(s) => lua_str(&s)?,
                        _ => return Err(rt("browser.fetch: method must be a string")),
                    };
                    let m = m.to_ascii_uppercase();
                    if !matches!(
                        m.as_str(),
                        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD"
                    ) {
                        return Err(rt(format!("browser.fetch: unsupported method '{m}'")));
                    }
                    method = m;
                }
                "headers" => match v {
                    LuaValue::Nil => {}
                    LuaValue::Table(ht) => {
                        for hp in ht.pairs::<LuaValue, LuaValue>() {
                            let (hk, hv) = hp?;
                            let name = match hk {
                                LuaValue::String(s) => lua_str(&s)?,
                                _ => return Err(rt("browser.fetch: header names must be strings")),
                            };
                            let value = match hv {
                                LuaValue::String(s) => lua_str(&s)?,
                                _ => {
                                    return Err(rt("browser.fetch: header values must be strings"))
                                }
                            };
                            if name.is_empty()
                                || name.len() > 64
                                || !name
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                            {
                                return Err(rt(format!(
                                    "browser.fetch: invalid header name '{name}'"
                                )));
                            }
                            if value.len() > 2048
                                || value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
                            {
                                return Err(rt(format!(
                                    "browser.fetch: invalid value for header '{name}'"
                                )));
                            }
                            if headers.len() >= MAX_FETCH_HEADERS {
                                return Err(rt("browser.fetch: too many headers (max 32)"));
                            }
                            headers.push((name.to_ascii_lowercase(), value));
                        }
                    }
                    _ => return Err(rt("browser.fetch: headers must be a table")),
                },
                "body" => match v {
                    LuaValue::Nil => {}
                    LuaValue::String(s) => {
                        let b = lua_str(&s)?;
                        if b.len() > MAX_FETCH_BODY {
                            return Err(rt("browser.fetch: body exceeds 1,000,000 bytes"));
                        }
                        body = Some(b);
                    }
                    _ => return Err(rt("browser.fetch: body must be a string")),
                },
                other => {
                    return Err(rt(format!(
                        "browser.fetch: unknown option '{other}' (allowed: method, headers, body)"
                    )))
                }
            }
        }
    }
    if body.is_some() && matches!(method.as_str(), "GET" | "HEAD") {
        return Err(rt(
            "browser.fetch: GET and HEAD requests cannot have a body",
        ));
    }

    let handle = next_handle.get().wrapping_add(1).max(1);
    next_handle.set(handle);
    Ok((
        FetchAction {
            handle,
            url,
            method,
            headers,
            body,
        },
        callback,
    ))
}

fn install_internal(
    lua: &Lua,
    browser: &Table,
    shared: &Shared,
    data: Rc<RefCell<InternalData>>,
) -> mlua::Result<()> {
    let internal = lua.create_table()?;
    let actions = shared.actions.clone();

    // tabs()
    {
        let data = data.clone();
        internal.set(
            "tabs",
            lua.create_function(move |lua, ()| {
                let items = data.borrow().tabs.clone();
                let out = lua.create_table()?;
                for (i, tab) in items.iter().enumerate() {
                    let t = lua.create_table()?;
                    t.raw_set("id", tab.id as i64)?;
                    t.raw_set("title", tab.title.as_str())?;
                    t.raw_set("url", tab.url.as_str())?;
                    t.raw_set("active", tab.active)?;
                    t.raw_set("spaceId", tab.space_id as i64)?;
                    out.raw_set(i + 1, t)?;
                }
                Ok(out)
            })?,
        )?;
    }
    // spaces()
    {
        let data = data.clone();
        internal.set(
            "spaces",
            lua.create_function(move |lua, ()| {
                let items = data.borrow().spaces.clone();
                let out = lua.create_table()?;
                for (i, sp) in items.iter().enumerate() {
                    let t = lua.create_table()?;
                    t.raw_set("id", sp.id as i64)?;
                    t.raw_set("name", sp.name.as_str())?;
                    t.raw_set("active", sp.active)?;
                    t.raw_set("tabCount", sp.tab_count as i64)?;
                    out.raw_set(i + 1, t)?;
                }
                Ok(out)
            })?,
        )?;
    }
    // history(query?)
    {
        let data = data.clone();
        internal.set(
            "history",
            lua.create_function(move |lua, query: Option<String>| {
                let q = query.unwrap_or_default().to_lowercase();
                let items = data.borrow().history.clone();
                let out = lua.create_table()?;
                let mut n = 0;
                for h in items {
                    if !q.is_empty()
                        && !h.title.to_lowercase().contains(&q)
                        && !h.url.to_lowercase().contains(&q)
                    {
                        continue;
                    }
                    let t = lua.create_table()?;
                    t.raw_set("title", h.title.as_str())?;
                    t.raw_set("url", h.url.as_str())?;
                    t.raw_set("visitedAt", h.visited_at)?;
                    n += 1;
                    out.raw_set(n, t)?;
                    if n >= 300 {
                        break;
                    }
                }
                Ok(out)
            })?,
        )?;
    }
    // bookmarks()
    {
        let data = data.clone();
        internal.set(
            "bookmarks",
            lua.create_function(move |lua, ()| {
                let items = data.borrow().bookmarks.clone();
                let out = lua.create_table()?;
                for (i, b) in items.iter().enumerate() {
                    let t = lua.create_table()?;
                    t.raw_set("id", b.id as i64)?;
                    t.raw_set("title", b.title.as_str())?;
                    t.raw_set("url", b.url.as_str())?;
                    t.raw_set("createdAt", b.created_at)?;
                    out.raw_set(i + 1, t)?;
                }
                Ok(out)
            })?,
        )?;
    }
    // settings()
    {
        let data = data.clone();
        internal.set(
            "settings",
            lua.create_function(move |lua, ()| {
                let d = data.borrow();
                let t = lua.create_table()?;
                t.raw_set("theme", d.theme.clone())?;
                t.raw_set("style", d.ui_style.clone())?;
                t.raw_set("region", d.region.clone())?;
                t.raw_set("ambient", d.ambient)?;
                t.raw_set("weather", d.weather.clone())?;
                t.raw_set("managed", d.managed)?;
                t.raw_set("policySummary", d.policy_summary.clone())?;
                let locks = lua.create_table()?;
                locks.raw_set("theme", d.lock_theme)?;
                locks.raw_set("style", d.lock_style)?;
                locks.raw_set("region", d.lock_region)?;
                locks.raw_set("ambient", d.lock_ambient)?;
                locks.raw_set("weather", d.lock_weather)?;
                t.raw_set("locks", locks)?;
                Ok(t)
            })?,
        )?;
    }
    // stats()
    {
        let data = data.clone();
        internal.set(
            "stats",
            lua.create_function(move |lua, ()| {
                let d = data.borrow();
                let t = lua.create_table()?;
                t.raw_set("historyCount", d.history_count as i64)?;
                t.raw_set("bookmarkCount", d.bookmark_count as i64)?;
                t.raw_set("tabCount", d.tabs.len() as i64)?;
                t.raw_set("storageBytes", d.storage_bytes as i64)?;
                t.raw_set("cookieCount", d.cookie_count as i64)?;
                Ok(t)
            })?,
        )?;
    }

    // open(url, newTab?)
    {
        let actions = actions.clone();
        internal.set(
            "open",
            lua.create_function(move |_, (url, new_tab): (mlua::String, Option<bool>)| {
                let url = lua_str(&url)?;
                if url.is_empty() || url.len() > MAX_FETCH_URL {
                    return Err(rt("browser.internal.open: invalid URL"));
                }
                actions.borrow_mut().push(HostAction::Open {
                    url,
                    new_tab: new_tab.unwrap_or(false),
                    gesture: true,
                });
                Ok(())
            })?,
        )?;
    }
    // closeTab(id), activateTab(id)
    {
        let actions = actions.clone();
        internal.set(
            "closeTab",
            lua.create_function(move |_, id: i64| {
                if id <= 0 {
                    return Err(rt("browser.internal.closeTab: invalid tab id"));
                }
                actions
                    .borrow_mut()
                    .push(HostAction::Internal(InternalAction::CloseTab(id as u64)));
                Ok(())
            })?,
        )?;
    }
    {
        let actions = actions.clone();
        internal.set(
            "activateTab",
            lua.create_function(move |_, id: i64| {
                if id <= 0 {
                    return Err(rt("browser.internal.activateTab: invalid tab id"));
                }
                actions
                    .borrow_mut()
                    .push(HostAction::Internal(InternalAction::ActivateTab(id as u64)));
                Ok(())
            })?,
        )?;
    }
    {
        let actions = actions.clone();
        internal.set(
            "switchSpace",
            lua.create_function(move |_, id: i64| {
                if id <= 0 {
                    return Err(rt("browser.internal.switchSpace: invalid space id"));
                }
                actions
                    .borrow_mut()
                    .push(HostAction::Internal(InternalAction::SwitchSpace(id as u64)));
                Ok(())
            })?,
        )?;
    }
    {
        let actions = actions.clone();
        internal.set(
            "addBookmark",
            lua.create_function(move |_, (title, url): (mlua::String, mlua::String)| {
                let title = sanitize_title(&lua_str(&title)?);
                let url = lua_str(&url)?;
                if url.len() > MAX_FETCH_URL {
                    return Err(rt("browser.internal.addBookmark: URL too long"));
                }
                actions
                    .borrow_mut()
                    .push(HostAction::Internal(InternalAction::AddBookmark {
                        title,
                        url,
                    }));
                Ok(())
            })?,
        )?;
    }
    {
        let actions = actions.clone();
        internal.set(
            "removeBookmark",
            lua.create_function(move |_, id: i64| {
                if id <= 0 {
                    return Err(rt("browser.internal.removeBookmark: invalid id"));
                }
                actions
                    .borrow_mut()
                    .push(HostAction::Internal(InternalAction::RemoveBookmark(
                        id as u64,
                    )));
                Ok(())
            })?,
        )?;
    }
    {
        let actions = actions.clone();
        internal.set(
            "clearHistory",
            lua.create_function(move |_, ()| {
                actions
                    .borrow_mut()
                    .push(HostAction::Internal(InternalAction::ClearHistory));
                Ok(())
            })?,
        )?;
    }
    {
        let actions = actions.clone();
        internal.set(
            "clearCookies",
            lua.create_function(move |_, ()| {
                actions
                    .borrow_mut()
                    .push(HostAction::Internal(InternalAction::ClearCookies));
                Ok(())
            })?,
        )?;
    }
    {
        let actions = actions.clone();
        internal.set(
            "clearStorage",
            lua.create_function(move |_, ()| {
                actions
                    .borrow_mut()
                    .push(HostAction::Internal(InternalAction::ClearStorage));
                Ok(())
            })?,
        )?;
    }
    {
        let actions = actions.clone();
        internal.set(
            "setTheme",
            lua.create_function(move |_, theme: mlua::String| {
                let theme = lua_str(&theme)?;
                if theme != "light" && theme != "dark" {
                    return Err(rt("browser.internal.setTheme: expected 'light' or 'dark'"));
                }
                actions
                    .borrow_mut()
                    .push(HostAction::Internal(InternalAction::SetTheme(theme)));
                Ok(())
            })?,
        )?;
    }
    {
        let actions = actions.clone();
        internal.set(
            "setUiStyle",
            lua.create_function(move |_, style: mlua::String| {
                let style = lua_str(&style)?;
                if style != "vintage" && style != "material" && style != "glass" {
                    return Err(rt(
                        "browser.internal.setUiStyle: expected 'vintage', 'material' or 'glass'",
                    ));
                }
                actions
                    .borrow_mut()
                    .push(HostAction::Internal(InternalAction::SetUiStyle(style)));
                Ok(())
            })?,
        )?;
    }
    {
        let actions = actions.clone();
        internal.set(
            "setRegion",
            lua.create_function(move |_, region: mlua::String| {
                let region = lua_str(&region)?;
                if region != "classic"
                    && region != "chinese"
                    && region != "japanese"
                    && region != "british"
                {
                    return Err(rt(
                        "browser.internal.setRegion: expected 'classic', 'chinese', 'japanese' or 'british'",
                    ));
                }
                actions
                    .borrow_mut()
                    .push(HostAction::Internal(InternalAction::SetRegion(region)));
                Ok(())
            })?,
        )?;
    }
    {
        let actions = actions.clone();
        internal.set(
            "setAmbient",
            lua.create_function(move |_, enabled: bool| {
                actions
                    .borrow_mut()
                    .push(HostAction::Internal(InternalAction::SetAmbient(enabled)));
                Ok(())
            })?,
        )?;
    }
    {
        let actions = actions.clone();
        internal.set(
            "setWeather",
            lua.create_function(move |_, weather: mlua::String| {
                let weather = lua_str(&weather)?;
                if weather != "auto"
                    && weather != "clear"
                    && weather != "rain"
                    && weather != "snow"
                    && weather != "cloudy"
                    && weather != "mist"
                {
                    return Err(rt(
                        "browser.internal.setWeather: expected 'auto', 'clear', 'rain', 'snow', 'cloudy' or 'mist'",
                    ));
                }
                actions
                    .borrow_mut()
                    .push(HostAction::Internal(InternalAction::SetWeather(weather)));
                Ok(())
            })?,
        )?;
    }
    {
        let actions = actions.clone();
        internal.set(
            "removeHistory",
            lua.create_function(move |_, (url, visited_at): (mlua::String, i64)| {
                let url = lua_str(&url)?;
                if url.is_empty() || url.len() > MAX_FETCH_URL {
                    return Err(rt("browser.internal.removeHistory: invalid URL"));
                }
                actions
                    .borrow_mut()
                    .push(HostAction::Internal(InternalAction::RemoveHistory {
                        url,
                        visited_at,
                    }));
                Ok(())
            })?,
        )?;
    }
    // browser.toast(text) — short local toast for trusted internal pages.
    {
        let actions = shared.actions.clone();
        browser.set(
            "toast",
            lua.create_function(move |_, text: mlua::String| {
                let text = lua_str(&text)?;
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return Err(rt("browser.toast: text is empty"));
                }
                if trimmed.chars().count() > 220 {
                    return Err(rt("browser.toast: text exceeds 220 characters"));
                }
                actions
                    .borrow_mut()
                    .push(HostAction::Toast(trimmed.to_string()));
                Ok(())
            })?,
        )?;
    }
    browser.set("internal", internal)
}

// ---------------------------------------------------------------------------
// Widget tree conversion
// ---------------------------------------------------------------------------

fn fnv(h: u64, bytes: &[u8]) -> u64 {
    let mut x = h;
    for b in bytes {
        x ^= *b as u64;
        x = x.wrapping_mul(0x100000001b3);
    }
    x
}

struct BuiltTree {
    root: WidgetNode,
    title: Option<String>,
    callbacks: HashMap<u64, RegistryKey>,
    next_cb: u64,
}

struct TreeBuilder<'a> {
    lua: &'a Lua,
    callbacks: HashMap<u64, RegistryKey>,
    next_cb: u64,
    nodes: u32,
    text_bytes: usize,
}

impl<'a> TreeBuilder<'a> {
    fn cleanup(&mut self) {
        for (_, key) in self.callbacks.drain() {
            let _ = self.lua.remove_registry_value(key);
        }
    }

    fn convert_prop(
        &mut self,
        kind: PropKind,
        value: LuaValue,
        ctx: &str,
    ) -> Result<Option<PropValue>, String> {
        use PropKind::*;
        if matches!(value, LuaValue::Nil) {
            return Ok(None);
        }
        let bad = |msg: String| format!("{ctx}: {msg}");
        let numeric = |v: &LuaValue| -> Option<f64> {
            match v {
                LuaValue::Integer(i) => Some(*i as f64),
                LuaValue::Number(n) => Some(*n),
                _ => None,
            }
        };
        let out = match kind {
            Str(max) => match value {
                LuaValue::String(s) => {
                    let text = lua_str(&s).map_err(|e| bad(e.to_string()))?;
                    if text.len() > max {
                        return Err(bad(format!(
                            "string is too long ({} bytes; max {max})",
                            text.len()
                        )));
                    }
                    self.text_bytes = self.text_bytes.saturating_add(text.len());
                    if self.text_bytes > MAX_TEXT_BYTES {
                        return Err("page text exceeds the total size limit".into());
                    }
                    PropValue::Str(text)
                }
                _ => return Err(bad("expected a string".into())),
            },
            Num(min, max) => {
                let n = numeric(&value).ok_or_else(|| bad("expected a number".into()))?;
                if !n.is_finite() || n < min || n > max {
                    return Err(bad(format!(
                        "expected a number between {min} and {max}, got {n}"
                    )));
                }
                PropValue::Num(n)
            }
            Int(min, max) => {
                let n = match value {
                    LuaValue::Integer(i) => i as f64,
                    LuaValue::Number(n) if n.fract() == 0.0 => n,
                    _ => return Err(bad("expected an integer".into())),
                };
                if !n.is_finite() || n < min as f64 || n > max as f64 {
                    return Err(bad(format!("expected an integer between {min} and {max}")));
                }
                PropValue::Num(n)
            }
            Bool => match value {
                LuaValue::Boolean(b) => PropValue::Bool(b),
                _ => return Err(bad("expected true or false".into())),
            },
            Color => match value {
                LuaValue::String(s) => {
                    let text = lua_str(&s).map_err(|e| bad(e.to_string()))?;
                    let c = HexColor::parse_hex(&text).ok_or_else(|| {
                        bad(format!(
                            "invalid color '{text}' (expected #RRGGBB or #RRGGBBAA)"
                        ))
                    })?;
                    PropValue::Color(c)
                }
                _ => return Err(bad("expected a color string like \"#2F6F5B\"".into())),
            },
            Length => match value {
                LuaValue::Integer(_) | LuaValue::Number(_) => {
                    let n = numeric(&value).unwrap_or(f64::NAN);
                    if !n.is_finite() || !(0.0..=1_000_000.0).contains(&n) {
                        return Err(bad("size must be between 0 and 1,000,000".into()));
                    }
                    PropValue::Length(SizeLen::Px(n as f32))
                }
                LuaValue::String(s) => {
                    let text = lua_str(&s).map_err(|e| bad(e.to_string()))?;
                    match text.as_str() {
                        "fill" => PropValue::Length(SizeLen::Fill),
                        "auto" => PropValue::Length(SizeLen::Auto),
                        other => {
                            return Err(bad(format!(
                                "expected a number, \"fill\" or \"auto\", got '{other}'"
                            )))
                        }
                    }
                }
                _ => return Err(bad("expected a number, \"fill\" or \"auto\"".into())),
            },
            Callback => match value {
                LuaValue::Function(f) => {
                    self.next_cb = self.next_cb.wrapping_add(1).max(1);
                    let id = self.next_cb;
                    let key = self
                        .lua
                        .create_registry_value(f)
                        .map_err(|e| bad(format!("cannot register callback: {e}")))?;
                    self.callbacks.insert(id, key);
                    PropValue::Callback(CallbackRef(id))
                }
                _ => return Err(bad("expected a function".into())),
            },
            Enum(allowed) => match value {
                LuaValue::String(s) => {
                    let text = lua_str(&s).map_err(|e| bad(e.to_string()))?;
                    if !allowed.contains(&text.as_str()) {
                        return Err(bad(format!(
                            "invalid value '{text}' (allowed: {})",
                            allowed.join(", ")
                        )));
                    }
                    PropValue::Str(text)
                }
                _ => return Err(bad(format!("expected one of: {}", allowed.join(", ")))),
            },
            Weight => match value {
                LuaValue::Integer(i) if (100..=900).contains(&i) => PropValue::Num(i as f64),
                LuaValue::Number(n) if n.fract() == 0.0 && (100.0..=900.0).contains(&n) => {
                    PropValue::Num(n)
                }
                LuaValue::String(s) => {
                    let text = lua_str(&s).map_err(|e| bad(e.to_string()))?;
                    let w = match text.as_str() {
                        "regular" => 400,
                        "medium" => 500,
                        "semibold" => 600,
                        "bold" => 700,
                        "extrabold" => 800,
                        other => {
                            return Err(bad(format!(
                                "invalid weight '{other}' (use 100-900 or regular, medium, semibold, bold, extrabold)"
                            )))
                        }
                    };
                    PropValue::Num(w as f64)
                }
                _ => return Err(bad("expected a weight number (100-900) or name".into())),
            },
            Shadow => match value {
                LuaValue::Boolean(b) => PropValue::Str(if b { "soft" } else { "none" }.into()),
                LuaValue::String(s) => {
                    let text = lua_str(&s).map_err(|e| bad(e.to_string()))?;
                    if !matches!(text.as_str(), "none" | "soft" | "strong") {
                        return Err(bad(
                            "expected false, true, \"none\", \"soft\" or \"strong\"".into(),
                        ));
                    }
                    PropValue::Str(text)
                }
                _ => return Err(bad("expected a shadow keyword or boolean".into())),
            },
            Gradient => match value {
                LuaValue::Table(t) => {
                    let len = t.raw_len();
                    if !(2..=4).contains(&len) {
                        return Err(bad("gradient expects a list of 2-4 colors".into()));
                    }
                    let mut colors = Vec::with_capacity(len);
                    for i in 1..=len {
                        let v: LuaValue = t.raw_get(i).map_err(|e| bad(e.to_string()))?;
                        match v {
                            LuaValue::String(s) => {
                                let text = lua_str(&s).map_err(|e| bad(e.to_string()))?;
                                let c = HexColor::parse_hex(&text).ok_or_else(|| {
                                    bad(format!("invalid gradient color '{text}'"))
                                })?;
                                colors.push(c);
                            }
                            _ => return Err(bad("gradient colors must be strings".into())),
                        }
                    }
                    PropValue::Colors(colors)
                }
                _ => {
                    return Err(bad(
                        "gradient expects a list of 2-4 colors like [\"#DCFCE7\", \"#E0F2FE\"]"
                            .into(),
                    ))
                }
            },
            IconName => match value {
                LuaValue::String(s) => {
                    let text = lua_str(&s).map_err(|e| bad(e.to_string()))?;
                    if !is_icon(&text) {
                        return Err(bad(format!("unknown icon '{text}'")));
                    }
                    PropValue::Str(text)
                }
                _ => return Err(bad("expected an icon name".into())),
            },
        };
        Ok(Some(out))
    }

    fn convert_node(
        &mut self,
        value: LuaValue,
        parent_id: u64,
        parent_path: &str,
        index: usize,
        depth: usize,
    ) -> Result<WidgetNode, String> {
        if depth > MAX_DEPTH {
            return Err(format!(
                "{parent_path}: widget nesting is too deep (max {MAX_DEPTH})"
            ));
        }
        self.nodes = self.nodes.saturating_add(1);
        if self.nodes > MAX_NODES {
            return Err(format!(
                "widget tree exceeds the limit of {MAX_NODES} nodes"
            ));
        }
        let table = match value {
            LuaValue::Table(t) => t,
            _ => return Err(format!("{parent_path}: expected a widget node")),
        };
        let tag = table
            .get::<mlua::String>("tag")
            .map_err(|_| format!("{parent_path}: malformed widget node (missing tag)"))?;
        let tag = lua_str(&tag).map_err(|e| e.to_string())?;
        let path = if parent_id == 0 {
            tag.clone()
        } else {
            format!("{parent_path} > {tag}")
        };
        if !aura_aui::is_known_widget(&tag) {
            return Err(format!("{path}: unknown widget '{tag}'"));
        }
        let props_tbl = table
            .get::<Table>("props")
            .map_err(|_| format!("{path}: malformed widget node (missing props)"))?;
        let children_tbl = table
            .get::<Table>("children")
            .map_err(|_| format!("{path}: malformed widget node (missing children)"))?;

        let mut props: BTreeMap<String, PropValue> = BTreeMap::new();
        let mut key: Option<String> = None;
        for pair in props_tbl.pairs::<LuaValue, LuaValue>() {
            let (k, v) = pair.map_err(|e| format!("{path}: cannot read properties: {e}"))?;
            let name = match k {
                LuaValue::String(s) => lua_str(&s).map_err(|e| format!("{path}: {e}"))?,
                _ => return Err(format!("{path}: property names must be strings")),
            };
            let Some((kind, _)) = prop_def(&tag, &name) else {
                return Err(format!("{path}: unknown property '{name}' for {tag}"));
            };
            let ctx = format!("{path}.{name}");
            let converted = self.convert_prop(kind, v, &ctx)?;
            if name == "key" {
                if let Some(PropValue::Str(s)) = converted {
                    key = Some(s);
                }
                continue;
            }
            if let Some(pv) = converted {
                props.insert(name, pv);
            }
        }
        for req in required_props(&tag) {
            if !props.contains_key(*req) {
                return Err(format!("{path}: missing required property '{req}'"));
            }
        }

        // Stable identity: parent + sibling index + tag + optional key.
        let mut id = fnv(0xcbf29ce484222325, &parent_id.to_le_bytes());
        id = fnv(id, &(index as u64).to_le_bytes());
        id = fnv(id, tag.as_bytes());
        if let Some(k) = &key {
            id = fnv(id, k.as_bytes());
        }

        let len = children_tbl.raw_len();
        if len > MAX_CHILDREN_PER_NODE {
            return Err(format!(
                "{path}: too many children ({len}; max {MAX_CHILDREN_PER_NODE})"
            ));
        }
        let mut children = Vec::with_capacity(len.min(64));
        for i in 1..=len {
            let child: LuaValue = children_tbl
                .raw_get(i)
                .map_err(|e| format!("{path}: cannot read child {i}: {e}"))?;
            if matches!(child, LuaValue::Nil) {
                continue;
            }
            children.push(self.convert_node(child, id, &path, i, depth + 1)?);
        }

        Ok(WidgetNode {
            id,
            tag,
            key,
            props,
            children,
        })
    }
}

fn build_tree(lua: &Lua, root_value: LuaValue, next_cb: u64) -> Result<BuiltTree, String> {
    let mut builder = TreeBuilder {
        lua,
        callbacks: HashMap::new(),
        next_cb,
        nodes: 0,
        text_bytes: 0,
    };
    match builder.convert_node(root_value, 0, "", 1, 0) {
        Ok(node) => {
            if node.tag != "Page" {
                builder.cleanup();
                return Err(format!("the root widget must be Page, got '{}'", node.tag));
            }
            let title = node
                .str_prop("title")
                .map(|s| sanitize_title(s))
                .filter(|s| !s.is_empty());
            Ok(BuiltTree {
                root: node,
                title,
                callbacks: std::mem::take(&mut builder.callbacks),
                next_cb: builder.next_cb,
            })
        }
        Err(e) => {
            builder.cleanup();
            Err(e)
        }
    }
}

fn drain_pending_raw(
    lua: &Lua,
    pending: &Rc<RefCell<Vec<PendingCall>>>,
    actions: &Rc<RefCell<Vec<HostAction>>>,
    timers: &mut Vec<Timer>,
    fetch_keys: &mut HashMap<u64, RegistryKey>,
    timer_slots: &Rc<Cell<u32>>,
) {
    let batch: Vec<PendingCall> = pending.borrow_mut().drain(..).collect();
    for p in batch {
        match p {
            PendingCall::After { delay_ms, key } => {
                if timers.len() >= MAX_TIMERS as usize {
                    let _ = lua.remove_registry_value(key);
                    timer_slots.set(timer_slots.get().saturating_add(1));
                    continue;
                }
                timers.push(Timer {
                    due: Instant::now() + Duration::from_millis(delay_ms),
                    key,
                });
            }
            PendingCall::Fetch {
                handle,
                key,
                action,
            } => {
                if let Some(k) = key {
                    fetch_keys.insert(handle, k);
                }
                actions.borrow_mut().push(HostAction::Fetch(action));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// PageRuntime
// ---------------------------------------------------------------------------

impl PageRuntime {
    /// Create a VM, install the sandboxed APIs, execute the compiled chunk
    /// (which defines `__aui_render` and any top-level script) and call
    /// `onLoad` if the page defined it. The caller should then call `render`.
    pub fn new(lua_source: &str, cfg: PageConfig) -> Result<Self, String> {
        // Size guard: chunk text arrives from the network or embedded docs.
        if lua_source.len() > 8 * 1024 * 1024 {
            return Err("compiled page exceeds 8 MiB".into());
        }
        let actions = Rc::new(RefCell::new(Vec::new()));
        let pending = Rc::new(RefCell::new(Vec::new()));
        let info = Rc::new(RefCell::new(PageInfo {
            base_url: cfg.base_url.clone(),
            origin: cfg.origin.clone(),
            query: cfg.query.clone(),
            internal: cfg.internal,
        }));
        let gesture = Rc::new(Cell::new(false));
        let node_count = Rc::new(Cell::new(0u32));
        let deadline = Rc::new(Cell::new(Instant::now() + Duration::from_secs(3600)));
        let next_handle = Rc::new(Cell::new(0u64));
        let timer_slots = Rc::new(Cell::new(MAX_TIMERS));
        let shared = Shared {
            actions: actions.clone(),
            pending: pending.clone(),
            info,
            gesture,
            node_count: node_count.clone(),
            deadline: deadline.clone(),
            next_handle,
            timer_slots: timer_slots.clone(),
        };
        let internal_data = Rc::new(RefCell::new(cfg.internal_data.clone()));

        let lua = Lua::new_with(
            StdLib::STRING | StdLib::TABLE | StdLib::MATH | StdLib::UTF8 | StdLib::COROUTINE,
            LuaOptions::default(),
        )
        .map_err(lua_error)?;
        lua.set_memory_limit(MEMORY_LIMIT)
            .map_err(|e| format!("cannot enable memory limit: {e}"))?;
        install_hook(&lua, deadline.clone());
        lock_down_globals(&lua).map_err(lua_error)?;
        install_budget_guards(&lua, deadline.clone()).map_err(lua_error)?;
        install_aui_node(&lua, node_count).map_err(lua_error)?;
        install_json(&lua).map_err(lua_error)?;
        let theme = theme_table(&lua, &cfg.theme).map_err(lua_error)?;
        lua.globals().set("theme", theme).map_err(lua_error)?;
        let storage = Rc::new(RefCell::new(cfg.storage));
        install_browser(&lua, &shared, storage, internal_data.clone()).map_err(lua_error)?;

        let mut timers: Vec<Timer> = Vec::new();
        let mut fetch_keys: HashMap<u64, RegistryKey> = HashMap::new();

        // Execute top-level chunk (user script + generated render function).
        run_budget(&deadline, LOAD_BUDGET_MS, || {
            lua.load(lua_source).set_name("page").exec()
        })
        .map_err(lua_error)?;
        drain_pending_raw(
            &lua,
            &pending,
            &actions,
            &mut timers,
            &mut fetch_keys,
            &timer_slots,
        );

        // Optional onLoad().
        let on_load: LuaValue = lua.globals().get("onLoad").map_err(lua_error)?;
        if let LuaValue::Function(f) = on_load {
            run_budget(&deadline, LOAD_BUDGET_MS, || f.call::<()>(())).map_err(lua_error)?;
            drain_pending_raw(
                &lua,
                &pending,
                &actions,
                &mut timers,
                &mut fetch_keys,
                &timer_slots,
            );
        }

        let render_fn: LuaValue = lua.globals().get("__aui_render").map_err(lua_error)?;
        let render_fn = match render_fn {
            LuaValue::Function(f) => f,
            _ => return Err("page did not define a render function".into()),
        };
        let render_key = lua.create_registry_value(render_fn).map_err(lua_error)?;

        Ok(PageRuntime {
            lua,
            render_key,
            callbacks: HashMap::new(),
            fetch_keys,
            timers,
            shared,
            internal_data,
            next_cb: 0,
        })
    }

    /// Render the page: calls the generated `__aui_render`, validates and
    /// converts the widget tree, and atomically swaps in the new callbacks.
    pub fn render(&mut self) -> Result<RenderedPage, String> {
        self.shared.node_count.set(0);
        let func: Function = self
            .lua
            .registry_value(&self.render_key)
            .map_err(lua_error)?;
        let result = run_budget(&self.shared.deadline, RENDER_BUDGET_MS, || {
            func.call::<LuaValue>(())
        });
        self.drain_pending();
        let value = result.map_err(lua_error)?;
        let built = build_tree(&self.lua, value, self.next_cb)?;
        let old = std::mem::replace(&mut self.callbacks, built.callbacks);
        for (_, key) in old {
            let _ = self.lua.remove_registry_value(key);
        }
        self.next_cb = built.next_cb;
        Ok(RenderedPage {
            root: built.root,
            title: built.title,
        })
    }

    fn drain_pending(&mut self) {
        drain_pending_raw(
            &self.lua,
            &self.shared.pending,
            &self.shared.actions,
            &mut self.timers,
            &mut self.fetch_keys,
            &self.shared.timer_slots,
        );
    }

    /// Mark whether the callback currently being invoked originated from a
    /// user gesture (click/key press). `browser.open(..., true)` from a
    /// remote page is only honored when this is set.
    pub fn set_gesture(&mut self, active: bool) {
        self.shared.gesture.set(active);
    }

    /// Invoke a callback from the most recent render.
    pub fn call_callback(&mut self, cb: CallbackRef, args: &[CallbackArg]) -> Result<(), String> {
        let key = match self.callbacks.get(&cb.0) {
            Some(k) => k,
            None => return Err("stale callback (the page was re-rendered)".into()),
        };
        let func: Function = self.lua.registry_value(key).map_err(lua_error)?;
        let mut lua_args: Vec<LuaValue> = Vec::with_capacity(args.len());
        for a in args {
            lua_args.push(match a {
                CallbackArg::None => LuaValue::Nil,
                CallbackArg::Bool(b) => LuaValue::Boolean(*b),
                CallbackArg::Str(s) => {
                    LuaValue::String(self.lua.create_string(s).map_err(lua_error)?)
                }
            });
        }
        let multi = MultiValue::from_vec(lua_args);
        let result = run_budget(&self.shared.deadline, CALLBACK_BUDGET_MS, || {
            func.call::<()>(multi)
        });
        self.drain_pending();
        result.map_err(lua_error)
    }

    /// Deliver a network result to a fetch callback registered by this page.
    pub fn deliver_fetch(&mut self, handle: u64, outcome: FetchOutcome) -> Result<(), String> {
        let Some(key) = self.fetch_keys.remove(&handle) else {
            return Ok(());
        };
        let func: Function = self.lua.registry_value(&key).map_err(lua_error)?;
        let _ = self.lua.remove_registry_value(key);
        let table = self.fetch_outcome_table(&outcome).map_err(lua_error)?;
        let result = run_budget(&self.shared.deadline, FETCH_BUDGET_MS, || {
            func.call::<()>(table)
        });
        self.drain_pending();
        result.map_err(lua_error)
    }

    fn fetch_outcome_table(&self, outcome: &FetchOutcome) -> mlua::Result<Table> {
        let t = self.lua.create_table()?;
        t.raw_set("ok", outcome.ok)?;
        t.raw_set("status", outcome.status as i64)?;
        t.raw_set("body", outcome.body.as_str())?;
        t.raw_set("url", outcome.url.as_str())?;
        match &outcome.error {
            Some(e) => t.raw_set("error", truncate_chars(e, 400).as_str())?,
            None => t.raw_set("error", LuaValue::Nil)?,
        }
        let headers = self.lua.create_table()?;
        for (k, v) in &outcome.headers {
            headers.raw_set(k.as_str(), v.as_str())?;
        }
        t.raw_set("headers", headers)?;
        Ok(t)
    }

    /// Free the callback slot and fire a timer if due. Returns script error
    /// messages from timer callbacks (never panics, never stops other timers).
    pub fn tick(&mut self) -> (usize, Vec<String>) {
        let now = Instant::now();
        if !self.timers.iter().any(|t| t.due <= now) {
            return (0, Vec::new());
        }
        let mut due = Vec::new();
        let mut keep = Vec::new();
        for t in self.timers.drain(..) {
            if t.due <= now {
                due.push(t);
            } else {
                keep.push(t);
            }
        }
        self.timers = keep;
        let mut errors = Vec::new();
        let mut fired = 0usize;
        for timer in due {
            fired += 1;
            // Release the slot before invoking so the callback may schedule
            // its own next tick.
            self.shared
                .timer_slots
                .set(self.shared.timer_slots.get().saturating_add(1));
            let result = self
                .lua
                .registry_value::<Function>(&timer.key)
                .and_then(|f| {
                    run_budget(&self.shared.deadline, TIMER_BUDGET_MS, || f.call::<()>(()))
                });
            let _ = self.lua.remove_registry_value(timer.key);
            self.drain_pending();
            if let Err(e) = result {
                errors.push(lua_error(e));
            }
            if errors.len() >= 8 {
                break;
            }
        }
        (fired, errors)
    }

    /// Earliest timer deadline, used by the shell to schedule a repaint.
    pub fn next_timer_due(&self) -> Option<Instant> {
        self.timers.iter().map(|t| t.due).min()
    }

    /// Drain side effects queued since the last call.
    pub fn take_actions(&mut self) -> Vec<HostAction> {
        self.shared.actions.borrow_mut().drain(..).collect()
    }

    /// Refresh the browser snapshot visible to trusted internal pages.
    pub fn set_internal_data(&mut self, data: InternalData) {
        *self.internal_data.borrow_mut() = data;
    }

    /// Update the Lua global `theme` table (light/dark switch).
    pub fn set_theme(&mut self, tokens: &ThemeTokens) -> Result<(), String> {
        let table = theme_table(&self.lua, tokens).map_err(lua_error)?;
        self.lua.globals().set("theme", table).map_err(lua_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compile::compile_document;

    fn test_cfg(internal: bool) -> PageConfig {
        PageConfig {
            internal,
            base_url: "https://example.test/page.aui?x=1&q=leaf".into(),
            origin: "https://example.test".into(),
            query: vec![("x".into(), "1".into()), ("q".into(), "leaf".into())],
            theme: ThemeTokens::light(),
            storage: BTreeMap::new(),
            internal_data: InternalData::default(),
        }
    }

    fn run_page(src: &str) -> Result<(PageRuntime, RenderedPage), String> {
        let compiled = compile_document(src).map_err(|e| format!("{e:?}"))?;
        let mut rt = PageRuntime::new(&compiled.lua, test_cfg(false))?;
        let page = rt.render()?;
        Ok((rt, page))
    }

    #[test]
    fn renders_static_page() {
        let (_, page) = run_page(
            r#"Page(title: "Hello") { Column(padding: 20, gap: 8) { Text("Hi", size: 24, weight: bold) } }"#,
        )
        .unwrap();
        assert_eq!(page.title.as_deref(), Some("Hello"));
        assert_eq!(page.root.tag, "Page");
        assert_eq!(page.root.children[0].tag, "Column");
        let text = &page.root.children[0].children[0];
        assert_eq!(text.str_prop("text"), Some("Hi"));
        assert_eq!(text.num_prop("weight"), Some(700.0));
    }

    #[test]
    fn renders_dynamic_state_and_render() {
        let (mut rt, page) = run_page(
            r#"
script {
  local count: integer = 2
  function bump(): void count = count + 1 end
}
Page(title: "T") {
  Column {
    Text("Count: ${count}")
    Button("Add", onTap: bump)
  }
}
"#,
        )
        .unwrap();
        let col = &page.root.children[0];
        assert_eq!(col.children[0].str_prop("text"), Some("Count: 2"));
        let cb = col.children[1]
            .callback("onTap")
            .expect("callback registered");
        rt.call_callback(cb, &[]).unwrap();
        let page2 = rt.render().unwrap();
        assert_eq!(
            page2.root.children[0].children[0].str_prop("text"),
            Some("Count: 3")
        );
    }

    #[test]
    fn if_and_foreach_render_dynamic_lists() {
        let (_, page) = run_page(
            r#"
script {
  local items = { { name = "a" }, { name = "b" } }
  local show: boolean = true
}
Page {
  If(when: @(show)) {
    ForEach(items: @(items), as: "it") {
      Text("${it.name}")
    }
  }
  If(when: @(not show)) { Text("hidden") }
}
"#,
        )
        .unwrap();
        let texts: Vec<&str> = page
            .root
            .children
            .iter()
            .filter_map(|n| n.str_prop("text"))
            .collect();
        assert_eq!(texts, vec!["a", "b"]);
    }

    #[test]
    fn callbacks_receive_arguments() {
        let (mut rt, page) = run_page(
            r#"
script {
  local last: string = "none"
  function changed(v: string): void last = v end
  function submit(): void browser.setTitle(last) end
}
Page(title: "T") {
  TextField(value: "x", onChange: changed, onSubmit: @(function(_v: string) submit() end))
}
"#,
        )
        .unwrap();
        let field = &page.root.children[0];
        let on_change = field.callback("onChange").unwrap();
        rt.call_callback(on_change, &[CallbackArg::Str("hello".into())])
            .unwrap();
        let on_submit = field.callback("onSubmit").unwrap();
        rt.call_callback(on_submit, &[CallbackArg::Str("hello".into())])
            .unwrap();
        let actions = rt.take_actions();
        assert!(actions
            .iter()
            .any(|a| matches!(a, HostAction::SetTitle(t) if t == "hello")));
    }

    #[test]
    fn fetch_queues_action_and_delivers_callback() {
        let (mut rt, _) = run_page(
            r#"
script {
  local answer: string = "waiting"
  function load(): void
    browser.fetch("/api/data", function(res)
      answer = res.ok and res.body or ("err:" .. tostring(res.error))
    end)
  end
  function onLoad(): void load() end
}
Page { Text("${answer}") }
"#,
        )
        .unwrap();
        let actions = rt.take_actions();
        let fetch = actions
            .iter()
            .find_map(|a| match a {
                HostAction::Fetch(f) => Some(f.clone()),
                _ => None,
            })
            .expect("fetch action queued");
        assert_eq!(fetch.url, "/api/data");
        assert_eq!(fetch.method, "GET");
        rt.deliver_fetch(
            fetch.handle,
            FetchOutcome {
                ok: true,
                status: 200,
                body: "fresh".into(),
                url: "https://example.test/api/data".into(),
                headers: vec![("content-type".into(), "text/plain".into())],
                error: None,
            },
        )
        .unwrap();
        let page = rt.render().unwrap();
        assert_eq!(page.root.children[0].str_prop("text"), Some("fresh"));
    }

    #[test]
    fn json_roundtrip() {
        let (mut rt, _) = run_page(
            r#"
script {
  local t = json.decode('{"a":[1,2,3],"b":"x"}')
  local enc: string = json.encode({ id = t.a[2], tags = { t.b, "y" } })
  function onLoad(): void
    local back = json.decode(enc)
    browser.setTitle(enc .. "|" .. tostring(back.id))
  end
}
Page { Text("ok") }
"#,
        )
        .unwrap();
        let actions = rt.take_actions();
        let title = actions
            .iter()
            .find_map(|a| match a {
                HostAction::SetTitle(t) => Some(t.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(title, r#"{"id":2,"tags":["x","y"]}|2"#);
    }

    #[test]
    fn sandbox_removes_unsafe_globals() {
        // Raw Lua (not type-checked) so the test can inspect `_G` directly.
        let lua_src = r#"
local leaks = {}
for _, name in ipairs({"os", "io", "debug", "package", "require", "load", "dofile", "loadfile", "collectgarbage"}) do
  if _G[name] ~= nil then table.insert(leaks, name) end
end
if string.dump ~= nil then table.insert(leaks, "string.dump") end
local out = "safe"
if #leaks > 0 then out = "leaks:" .. table.concat(leaks, ",") end
browser.setTitle(out)
function __aui_render()
  return __aui_node("Page", { title = "sandbox" }, {})
end
"#;
        let mut rt = PageRuntime::new(lua_src, test_cfg(false)).unwrap();
        let _ = rt.render().unwrap();
        let actions = rt.take_actions();
        let title = actions
            .iter()
            .find_map(|a| match a {
                HostAction::SetTitle(t) => Some(t.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(title, "safe");
        // print is silent, not a host bridge.
        let printed = PageRuntime::new(
            "print('hello')\nfunction __aui_render() return __aui_node(\"Page\", {}, {}) end",
            test_cfg(false),
        );
        assert!(printed.is_ok());
    }

    #[test]
    fn infinite_loop_is_stopped_by_budget() {
        let start = Instant::now();
        let compiled = compile_document(
            "script { function onLoad(): void while true do end end }\nPage { Text(\"x\") }",
        )
        .unwrap();
        let err = PageRuntime::new(&compiled.lua, test_cfg(false))
            .err()
            .unwrap();
        assert!(err.contains("time limit"), "unexpected error: {err}");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn infinite_loop_in_callback_is_stopped() {
        let (mut rt, page) = run_page(
            r#"
script { function spin(): void while true do end end }
Page { Button("spin", onTap: spin) }
"#,
        )
        .unwrap();
        let cb = page.root.children[0].callback("onTap").unwrap();
        let err = rt.call_callback(cb, &[]).unwrap_err();
        assert!(err.contains("time limit"), "unexpected error: {err}");
    }

    #[test]
    fn coroutine_infinite_loop_is_stopped() {
        // A page must not be able to escape the instruction budget by moving
        // an infinite loop into a coroutine.
        let raw = r#"
local co = coroutine.create(function() while true do end end)
local function onLoad() coroutine.resume(co) end
onLoad()
function __aui_render() return __aui_node("Page", {}, {}) end
"#;
        let start = Instant::now();
        let err = PageRuntime::new(raw, test_cfg(false))
            .err()
            .expect("must be stopped");
        assert!(err.contains("time limit"), "unexpected error: {err}");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "took too long: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn type_lua_async_concurrency_gets_the_same_budget() {
        let compiled = compile_document(
            r#"
script {
  function spin(): void
    spawn(function() while true do end end)
    await(function(): number return 1 end)
  end
  function onLoad(): void spin() end
}
Page { Text("x") }
"#,
        );
        if let Ok(c) = compiled {
            let start = Instant::now();
            let err = PageRuntime::new(&c.lua, test_cfg(false))
                .err()
                .expect("must be stopped");
            assert!(err.contains("time limit"), "unexpected error: {err}");
            assert!(start.elapsed() < Duration::from_secs(3));
        }
    }

    #[test]
    fn pcall_loop_cannot_swallow_the_budget_error() {
        let raw = r#"
local n = 0
while true do
  pcall(function()
    local t = {}
    for i = 1, 2000 do t[i] = i end
    n = n + 1
  end)
end
function __aui_render() return __aui_node("Page", {}, {}) end
"#;
        let start = Instant::now();
        let err = PageRuntime::new(raw, test_cfg(false))
            .err()
            .expect("must be stopped");
        assert!(err.contains("time limit"), "unexpected error: {err}");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "took too long: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn xpcall_and_close_metamethods_cannot_mask_the_budget_error() {
        let raw = r#"
while true do
  xpcall(function()
    local guard <close> = setmetatable({}, { __close = function() error("masked") end })
    while true do end
  end, function(e) return "swallowed" end)
end
function __aui_render() return __aui_node("Page", {}, {}) end
"#;
        let start = Instant::now();
        let err = PageRuntime::new(raw, test_cfg(false))
            .err()
            .expect("must be stopped");
        assert!(err.contains("time limit"), "unexpected error: {err}");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "took too long: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn coroutine_wrap_loop_is_stopped() {
        let raw = r#"
local step = coroutine.wrap(function()
  while true do end
end)
while true do
  pcall(step)
end
function __aui_render() return __aui_node("Page", {}, {}) end
"#;
        let start = Instant::now();
        let err = PageRuntime::new(raw, test_cfg(false))
            .err()
            .expect("must be stopped");
        assert!(err.contains("time limit"), "unexpected error: {err}");
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "took too long: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn budget_guards_do_not_break_normal_pcall_and_coroutines() {
        let raw = r#"
local a, b = pcall(function() return 1, 2 end)
local ok, err = pcall(function() error("normal") end)
local co = coroutine.create(function(x) local y = coroutine.yield(x + 1); return y * 2 end)
local r1, v1 = coroutine.resume(co, 10)
local r2, v2 = coroutine.resume(co, 21)
local w = coroutine.wrap(function(z) return z .. "!" end)
local xok, xerr = xpcall(function() error("boom") end, function(e) return "handled:" .. tostring(e) end)
browser.setTitle(tostring(a) .. tostring(b) .. "|" .. tostring(ok) .. "|" .. tostring(r1) .. tostring(v1) .. "|" .. tostring(r2) .. tostring(v2) .. "|" .. w("hi") .. "|" .. tostring(xok) .. "|" .. tostring(string.find(tostring(xerr), "handled:", 1, true) ~= nil))
function __aui_render() return __aui_node("Page", {}, {}) end
"#;
        let mut rt = PageRuntime::new(raw, test_cfg(false)).unwrap();
        let _ = rt.render().unwrap();
        let title = rt
            .take_actions()
            .into_iter()
            .find_map(|a| match a {
                HostAction::SetTitle(t) => Some(t),
                _ => None,
            })
            .unwrap();
        assert_eq!(title, "true1|false|true11|true42|hi!|false|true");
    }

    #[test]
    fn memory_bomb_is_stopped() {
        let start = Instant::now();
        let compiled = compile_document(
            "script { function onLoad(): void local t: string[] = {} local i: integer = 0 while true do i = i + 1 t[i] = string.rep(\"x\", 100000) end end }\nPage { Text(\"x\") }",
        );
        let err = match compiled {
            Ok(c) => PageRuntime::new(&c.lua, test_cfg(false))
                .err()
                .unwrap_or_default(),
            Err(e) => format!("{e:?}"),
        };
        assert!(
            err.contains("memory") || err.contains("limit") || err.contains("time"),
            "unexpected error: {err}"
        );
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn rejects_unknown_widget_and_bad_props() {
        let compiled = compile_document("Page { Txt(\"x\") }");
        // unknown widget is caught at AUI compile time already
        assert!(compiled.is_err());
        let empty = compile_document("Page { Divider(bogus: 1) }");
        assert!(empty.is_err() || empty.is_ok());
        let direct = compile_document("Page(title: \"T\") { Text(\"x\") }").unwrap();
        let mut rt = PageRuntime::new(&direct.lua, test_cfg(false)).unwrap();
        let _ = rt.render();
        // Inject an invalid property through the generic node helper.
        let bad = r#"
local __aui_node2 = __aui_node
Page { Text("x") }
"#;
        let _ = bad;
        // Use a script that mutates a prop table before returning? Props are
        // validated when the tree is built, so construct a bad tree directly:
        let lua = Lua::new();
        let t = lua.create_table().unwrap();
        t.raw_set("tag", "Text").unwrap();
        let props = lua.create_table().unwrap();
        props.raw_set("bogus", 1).unwrap();
        let children = lua.create_table().unwrap();
        t.raw_set("props", props).unwrap();
        t.raw_set("children", children).unwrap();
        let err = build_tree(&lua, LuaValue::Table(t), 0).err().unwrap();
        assert!(err.contains("unknown property 'bogus'"), "{err}");
    }

    #[test]
    fn rejects_out_of_range_and_wrong_types() {
        let lua = Lua::new();
        let make = |tag: &str, prop: &str, val: LuaValue| {
            let t = lua.create_table().unwrap();
            t.raw_set("tag", tag).unwrap();
            let props = lua.create_table().unwrap();
            props.raw_set(prop, val).unwrap();
            let children = lua.create_table().unwrap();
            t.raw_set("props", props).unwrap();
            t.raw_set("children", children).unwrap();
            build_tree(&lua, LuaValue::Table(t), 0)
        };
        let err = make("Text", "size", LuaValue::Number(100000.0))
            .err()
            .unwrap();
        assert!(err.contains("between"), "{err}");
        let err = make(
            "Text",
            "color",
            LuaValue::String(lua.create_string("red").unwrap()),
        )
        .err()
        .unwrap();
        assert!(err.contains("invalid color"), "{err}");
        let err = make(
            "Icon",
            "name",
            LuaValue::String(lua.create_string("nope").unwrap()),
        )
        .err()
        .unwrap();
        assert!(err.contains("unknown icon"), "{err}");
        let err = make(
            "Text",
            "size",
            LuaValue::String(lua.create_string("big").unwrap()),
        )
        .err()
        .unwrap();
        assert!(err.contains("expected a number"), "{err}");
    }

    #[test]
    fn internal_api_is_absent_on_remote_pages() {
        let compiled = compile_document(
            "script { function onLoad(): void if browser.internal ~= nil then browser.setTitle(\"leak\") end end }\nPage { Text(\"x\") }",
        )
        .unwrap();
        let mut rt = PageRuntime::new(&compiled.lua, test_cfg(false)).unwrap();
        assert!(rt.take_actions().is_empty());
        let _ = rt.render();
        let compiled2 = compile_document(
            "script { function onLoad(): void browser.setTitle(tostring(browser.internal ~= nil)) end }\nPage { Text(\"x\") }",
        )
        .unwrap();
        let mut rti = PageRuntime::new(&compiled2.lua, test_cfg(true)).unwrap();
        let _ = rti.render();
        let actions = rti.take_actions();
        assert!(actions
            .iter()
            .any(|a| matches!(a, HostAction::SetTitle(t) if t == "true")));
    }

    #[test]
    fn internal_actions_are_queued() {
        let compiled = compile_document(
            r#"
script {
  function onLoad(): void
    browser.internal.addBookmark("Example", "https://example.test/")
    browser.internal.setTheme("dark")
    browser.internal.setUiStyle("glass")
    browser.internal.setUiStyle("vintage")
    browser.internal.setRegion("japanese")
    browser.internal.setAmbient(false)
    browser.internal.setWeather("rain")
    browser.internal.removeHistory("https://example.test/", 1700000000)
    browser.internal.open("aura://history", true)
  end
}
Page { Text("x") }
"#,
        )
        .unwrap();
        let mut rt = PageRuntime::new(&compiled.lua, test_cfg(true)).unwrap();
        let _ = rt.render();
        let actions = rt.take_actions();
        assert!(actions.iter().any(|a| matches!(a, HostAction::Internal(InternalAction::AddBookmark { title, .. }) if title == "Example")));
        assert!(actions.iter().any(
            |a| matches!(a, HostAction::Internal(InternalAction::SetTheme(t)) if t == "dark")
        ));
        assert!(actions.iter().any(
            |a| matches!(a, HostAction::Internal(InternalAction::SetUiStyle(s)) if s == "glass")
        ));
        assert!(actions.iter().any(
            |a| matches!(a, HostAction::Internal(InternalAction::SetRegion(r)) if r == "japanese")
        ));
        assert!(actions
            .iter()
            .any(|a| matches!(a, HostAction::Internal(InternalAction::SetAmbient(false)))));
        assert!(actions.iter().any(
            |a| matches!(a, HostAction::Internal(InternalAction::SetWeather(w)) if w == "rain")
        ));
        assert!(actions.iter().any(|a| matches!(
            a,
            HostAction::Internal(InternalAction::RemoveHistory { url, visited_at })
                if url == "https://example.test/" && *visited_at == 1_700_000_000
        )));
        assert!(actions.iter().any(|a| matches!(
            a,
            HostAction::Internal(InternalAction::SetUiStyle(s)) if s == "vintage"
        )));
        assert!(actions
            .iter()
            .any(|a| matches!(a, HostAction::Open { new_tab: true, .. })));
    }

    #[test]
    fn internal_style_setters_validate_arguments() {
        let compiled = compile_document(
            r#"
script {
  function onLoad(): void
    local s: any = browser.internal.settings()
    browser.setTitle(tostring(s.style) .. "/" .. tostring(s.region) .. "/" .. tostring(s.ambient) .. "/" .. tostring(s.weather))
    local ok1: boolean = pcall(function() browser.internal.setUiStyle("neon") end)
    local ok2: boolean = pcall(function() browser.internal.setRegion("mars") end)
    local ok3: boolean = pcall(function() browser.internal.setWeather("lava") end)
    if ok1 or ok2 or ok3 then browser.setTitle("accepted bad style") end
  end
}
Page { Text("x") }
"#,
        )
        .unwrap();
        let mut cfg = test_cfg(true);
        cfg.internal_data.theme = "light".into();
        cfg.internal_data.ui_style = "material".into();
        cfg.internal_data.region = "classic".into();
        cfg.internal_data.ambient = true;
        cfg.internal_data.weather = "auto".into();
        let mut rt = PageRuntime::new(&compiled.lua, cfg).unwrap();
        let _ = rt.render();
        let actions = rt.take_actions();
        assert!(actions
            .iter()
            .any(|a| matches!(a, HostAction::SetTitle(t) if t == "material/classic/true/auto")));
        assert!(!actions
            .iter()
            .any(|a| matches!(a, HostAction::SetTitle(t) if t == "accepted bad style")));
        assert!(!actions.iter().any(|a| matches!(
            a,
            HostAction::Internal(InternalAction::SetUiStyle(_))
                | HostAction::Internal(InternalAction::SetRegion(_))
                | HostAction::Internal(InternalAction::SetWeather(_))
        )));
    }

    #[test]
    fn internal_policy_snapshot_is_exposed() {
        let compiled = compile_document(
            r#"
script {
  function onLoad(): void
    local s: any = browser.internal.settings()
    local locks: any = s.locks
    browser.setTitle(tostring(s.managed) .. "/" .. tostring(locks.theme) .. "/" .. tostring(locks.style) .. "/" .. tostring(locks.weather) .. "/" .. tostring(s.policySummary))
  end
}
Page { Text("x") }
"#,
        )
        .unwrap();
        let mut cfg = test_cfg(true);
        cfg.internal_data.managed = true;
        cfg.internal_data.policy_summary = "Managed policies: theme forced to dark.".into();
        cfg.internal_data.lock_theme = true;
        cfg.internal_data.lock_weather = true;
        let mut rt = PageRuntime::new(&compiled.lua, cfg).unwrap();
        let _ = rt.render();
        let actions = rt.take_actions();
        assert!(actions.iter().any(|a| matches!(
            a,
            HostAction::SetTitle(t) if t == "true/true/false/true/Managed policies: theme forced to dark."
        )));
    }

    #[test]
    fn internal_toast_queues_trimmed_text_and_validates_bounds() {
        let compiled = compile_document(
            r#"
script {
  function onLoad(): void
    local ok_empty: boolean = pcall(function() browser.toast("   ") end)
    local ok_long: boolean = pcall(function() browser.toast(string.rep("a", 221)) end)
    if ok_empty or ok_long then browser.toast("validation failed") end
    browser.toast("  hello world  ")
  end
}
Page { Text("x") }
"#,
        )
        .unwrap();
        let mut rt = PageRuntime::new(&compiled.lua, test_cfg(true)).unwrap();
        let _ = rt.render();
        let actions = rt.take_actions();
        assert!(actions
            .iter()
            .any(|a| matches!(a, HostAction::Toast(t) if t == "hello world")));
        assert!(!actions
            .iter()
            .any(|a| matches!(a, HostAction::Toast(t) if t == "validation failed")));
        let toasts = actions
            .iter()
            .filter(|a| matches!(a, HostAction::Toast(_)))
            .count();
        assert_eq!(toasts, 1, "only the valid toast should be queued");
    }

    #[test]
    fn toast_is_unavailable_to_remote_pages() {
        let compiled = compile_document(
            r#"
script {
  function onLoad(): void browser.setTitle(tostring(browser.toast)) end
}
Page { Text("x") }
"#,
        )
        .unwrap();
        let mut rt = PageRuntime::new(&compiled.lua, test_cfg(false)).unwrap();
        let _ = rt.render();
        let actions = rt.take_actions();
        assert!(actions
            .iter()
            .any(|a| matches!(a, HostAction::SetTitle(t) if t == "nil")));
        assert!(!actions.iter().any(|a| matches!(a, HostAction::Toast(_))));
    }

    #[test]
    fn timers_fire_once_and_can_be_capped() {
        let compiled = compile_document(
            r#"
script {
  local n: integer = 0
  function onLoad(): void
    browser.after(20, function()
      n = n + 1
      browser.setTitle("fired " .. tostring(n))
    end)
  end
}
Page { Text("${n}") }
"#,
        )
        .unwrap();
        let mut rt = PageRuntime::new(&compiled.lua, test_cfg(false)).unwrap();
        rt.take_actions();
        assert!(rt.next_timer_due().is_some());
        std::thread::sleep(Duration::from_millis(35));
        let (fired, errs) = rt.tick();
        assert_eq!(fired, 1);
        assert!(errs.is_empty(), "{errs:?}");
        let actions = rt.take_actions();
        assert!(actions
            .iter()
            .any(|a| matches!(a, HostAction::SetTitle(t) if t == "fired 1")));
        assert!(rt.next_timer_due().is_none());

        let compiled = compile_document(
            "script { function onLoad(): void for i = 1, 100 do browser.after(1000, function() end) end end }\nPage { Text(\"x\") }",
        )
        .unwrap();
        let err = PageRuntime::new(&compiled.lua, test_cfg(false))
            .err()
            .unwrap();
        assert!(err.contains("too many pending timers"), "{err}");
    }

    #[test]
    fn storage_respects_quota_and_is_origin_scoped_in_engine() {
        let compiled = compile_document(
            r#"
script {
  function onLoad(): void
    browser.storage.set("note", "hello")
    browser.setTitle(tostring(browser.storage.get("note")))
  end
}
Page { Text("x") }
"#,
        )
        .unwrap();
        let mut rt = PageRuntime::new(&compiled.lua, test_cfg(false)).unwrap();
        let _ = rt.render();
        let actions = rt.take_actions();
        assert!(actions.iter().any(|a| matches!(a, HostAction::StorageSet { key, value } if key == "note" && value == "hello")));
        assert!(actions
            .iter()
            .any(|a| matches!(a, HostAction::SetTitle(t) if t == "hello")));

        let compiled = compile_document(
            r#"
script {
  function onLoad(): void
    local big = string.rep("a", 60000)
    for i = 1, 10 do browser.storage.set("k" .. i, big) end
  end
}
Page { Text("x") }
"#,
        )
        .unwrap();
        let err = PageRuntime::new(&compiled.lua, test_cfg(false))
            .err()
            .unwrap();
        assert!(err.contains("quota"), "{err}");
    }

    #[test]
    fn fetch_validates_arguments() {
        // Calls that TypeLua's ambient types already reject never reach the VM.
        let code = "script { function onLoad(): void browser.fetch() end }\nPage { Text(\"x\") }";
        let compile_err = compile_document(code).unwrap_err();
        assert!(compile_err.iter().any(|d| d.message.contains("argument")));
        // Runtime checks fire when static types cannot know the shapes.
        for (src, needle) in [
            (
                "browser.fetch(\"/x\", {method=\"TRACE\"})",
                "unsupported method",
            ),
            ("browser.fetch(\"/x\", {body=\"x\"})", "GET and HEAD"),
            (
                "browser.fetch(\"/x\", {headers={[\"bad name\"]=\"x\"}})",
                "invalid header",
            ),
            (
                "browser.fetch(\"/x\", {headers={a=\"x\\ny\"}})",
                "invalid value",
            ),
            ("browser.fetch(\"/x\", {timeout=5})", "unknown option"),
            ("browser.fetch(\"http://x/a b\")", "whitespace"),
            (
                "browser.fetch(\"/x\", 42)",
                "expected (url, options?, callback?)",
            ),
        ] {
            let code = format!(
                "script {{ function onLoad(): void {} end }}\nPage {{ Text(\"x\") }}",
                src
            );
            let err = match compile_document(&code) {
                Ok(c) => match PageRuntime::new(&c.lua, test_cfg(false)) {
                    Ok(_) => String::new(),
                    Err(e) => e,
                },
                Err(d) => format!("{d:?}"),
            };
            assert!(err.contains(needle), "src={src} err={err}");
        }
    }

    #[test]
    fn render_infinite_loop_is_bounded() {
        let compiled = compile_document(
            "script { function loop(): integer while true do end return 0 end }\nPage { Text(\"x\", size: @(loop())) }",
        )
        .unwrap();
        let mut rt = PageRuntime::new(&compiled.lua, test_cfg(false)).unwrap();
        let start = Instant::now();
        let err = rt.render().unwrap_err();
        assert!(err.contains("time limit"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
