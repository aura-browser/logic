//! In-process bridge to the real TypeLua compiler.
//!
//! Aura does not re-implement TypeLua. The Go compiler from
//! `github.com/types-lua/TypeLua` is compiled into a static archive
//! (`vendor/tlua/libtlua.a`, see `scripts/build-tlua-bridge.sh`; the Go
//! bridge lives in the TypeLua repository at `cmd/aura-tlua-bridge`) and linked
//! into the browser. Every page script is type-erased to Lua 5.4 by that
//! compiler before it is handed to the sandboxed Lua VM.
//!
//! Untrusted input discipline:
//! - source containing NUL bytes is rejected (C string boundary),
//! - malformed bridge output becomes a diagnostic, never a panic,
//! - Go panics are caught on the Go side and reported as `TL9000`.
//!
//! SPDX-License-Identifier: MIT

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int};
use std::sync::{Mutex, OnceLock};

extern "C" {
    fn aura_tlua_compile(
        src: *const c_char,
        name: *const c_char,
        target: *const c_char,
        check: c_int,
    ) -> *mut c_char;
    fn aura_tlua_free(p: *mut c_char);
}

/// One TypeLua compiler diagnostic (stable TLxxxx codes).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Diag {
    pub file: String,
    pub line: u32,
    pub column: u32,
    pub end_line: u32,
    pub end_column: u32,
    pub severity: String,
    pub code: String,
    pub category: String,
    pub message: String,
}

impl Diag {
    pub fn is_error(&self) -> bool {
        self.severity == "error"
    }
}

/// Result of compiling one script.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompileOutcome {
    pub ok: bool,
    pub lua: String,
    pub diags: Vec<Diag>,
}

impl CompileOutcome {
    fn failed(code: &str, message: impl Into<String>) -> Self {
        CompileOutcome {
            ok: false,
            lua: String::new(),
            diags: vec![Diag {
                file: "page.tl".into(),
                line: 1,
                column: 1,
                end_line: 1,
                end_column: 1,
                severity: "error".into(),
                code: code.into(),
                category: "internal".into(),
                message: message.into(),
            }],
        }
    }
}

#[derive(Deserialize)]
struct BridgeOutcome {
    ok: bool,
    #[serde(default)]
    code: String,
    #[serde(default)]
    diags: Vec<Diag>,
}

fn compile_uncached(source: &str, name: &str, check: bool) -> CompileOutcome {
    let Ok(c_src) = CString::new(source) else {
        return CompileOutcome::failed("TL9001", "script contains a NUL byte");
    };
    let Ok(c_name) = CString::new(name) else {
        return CompileOutcome::failed("TL9001", "script name contains a NUL byte");
    };
    let c_target = CString::new("5.4").unwrap_or_default();
    // SAFETY: all pointers are valid NUL-terminated strings for the duration
    // of the call. The returned pointer is owned by Go and released exactly
    // once with aura_tlua_free.
    let raw = unsafe {
        aura_tlua_compile(
            c_src.as_ptr(),
            c_name.as_ptr(),
            c_target.as_ptr(),
            if check { 1 } else { 0 },
        )
    };
    if raw.is_null() {
        return CompileOutcome::failed("TL9001", "TypeLua bridge returned a null result");
    }
    let text = unsafe { CStr::from_ptr(raw) }
        .to_string_lossy()
        .into_owned();
    unsafe { aura_tlua_free(raw) };
    match serde_json::from_str::<BridgeOutcome>(&text) {
        Ok(out) => CompileOutcome {
            ok: out.ok && !out.diags.iter().any(|d| d.is_error()),
            lua: out.code,
            diags: out.diags,
        },
        Err(err) => CompileOutcome::failed(
            "TL9001",
            format!("invalid response from TypeLua bridge: {err}"),
        ),
    }
}

fn cache() -> &'static Mutex<HashMap<u64, CompileOutcome>> {
    static CACHE: OnceLock<Mutex<HashMap<u64, CompileOutcome>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn hash64(bytes: &[u8]) -> u64 {
    // FNV-1a: cache key only, never used for security decisions.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Type-erase a TypeLua source file to Lua 5.4, with type checking enabled.
/// Results are memoized by content (bounded cache). Safe to call from any
/// thread; the Go compiler is re-entrant across calls.
pub fn compile(source: &str, name: &str) -> CompileOutcome {
    let mut key_bytes = Vec::with_capacity(source.len() + name.len() + 8);
    key_bytes.extend_from_slice(name.as_bytes());
    key_bytes.push(0);
    key_bytes.extend_from_slice(source.as_bytes());
    let key = hash64(&key_bytes) ^ (source.len() as u64).rotate_left(17);
    if let Ok(map) = cache().lock() {
        if let Some(hit) = map.get(&key) {
            // A cache hit is content-addressed (FNV-1a over name + source).
            // Keep the cheap `ok` fast path; a collision would be a
            // 2^-64 event and can only cost a stale compile, never memory
            // safety, because the Lua VM re-validates everything it runs.
            return hit.clone();
        }
    }
    let out = compile_uncached(source, name, true);
    if let Ok(mut map) = cache().lock() {
        if map.len() >= 96 {
            map.clear();
        }
        map.insert(key, out.clone());
    }
    out
}

/// Compile without the cache (used by tests that exercise the raw bridge).
pub fn compile_fresh(source: &str, name: &str) -> CompileOutcome {
    compile_uncached(source, name, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn erases_types_and_emits_lua() {
        let out = compile(
            "local n: integer = 41\nlocal function add(a: integer, b: integer): integer\n  return a + b\nend\nprint(add(n, 1))\n",
            "test.tl",
        );
        assert!(out.ok, "diags: {:?}", out.diags);
        assert!(out.lua.contains("print(add(n, 1))"), "{}", out.lua);
        assert!(!out.lua.contains("integer"));
    }

    #[test]
    fn reports_type_errors_with_codes() {
        let out = compile("local x: number = \"nope\"\nprint(x)\n", "bad.tl");
        assert!(!out.ok);
        assert!(out.diags.iter().any(|d| d.code.starts_with("TL3")));
        assert!(out.lua.is_empty());
    }

    #[test]
    fn classes_and_enums_emit_runtime_code() {
        let out = compile(
            "enum Mood { Calm = \"calm\" }\nclass Leaf {\n  kind: string,\n  constructor(k: string) self.kind = k end,\n  label(): string return self.kind end,\n}\nprint(Leaf.new(\"oak\"):label(), Mood.Calm)\n",
            "class.tl",
        );
        assert!(out.ok, "{:?}", out.diags);
        assert!(out.lua.contains("Leaf = ") || out.lua.contains("local Leaf"));
    }

    #[test]
    fn rejects_nul_bytes() {
        let out = compile("local a = 1\0\n", "nul.tl");
        assert!(!out.ok);
        assert_eq!(out.diags[0].code, "TL9001");
    }

    #[test]
    fn cached_compile_matches_fresh() {
        let src = "local function sq(x: number): number return x * x end\nprint(sq(7))\n";
        let a = compile(src, "cache.tl");
        let b = compile(src, "cache.tl");
        let c = compile_fresh(src, "cache.tl");
        assert!(a.ok);
        assert_eq!(a.lua, b.lua);
        assert_eq!(a.lua, c.lua);
    }
}
