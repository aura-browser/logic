# Aura TypeLua Logic Engine

**Aura Logic** is the scripting and logic engine of the Aura browser. It
compiles AuraUI page scripts with the **real TypeLua compiler** (Go), erases
static types to Lua 5.4, runs the result inside a hardened Lua 5.4 sandbox,
and turns the page's output into a validated widget tree plus a queue of
browser side effects.

This is one of three component repositories composed by the umbrella
[`aura`](https://github.com/aura-browser/aura):
[`aui`](https://github.com/aura-browser/aui) (AUI rendering engine),
[`logic`](https://github.com/aura-browser/logic) (this repo) and
[`browser`](https://github.com/aura-browser/browser) (browser engine).
TypeLua itself is an existing upstream repository
([`types-lua/TypeLua`](https://github.com/types-lua/TypeLua)); Aura only adds one
bridge command to it (`cmd/aura-tlua-bridge`, mirrored in the
[`aura-browser/TypeLua`](https://github.com/aura-browser/TypeLua) fork).

## Crates

| Crate | Role |
| --- | --- |
| `crates/aura-tlua` (`aura-tlua`) | Safe Rust FFI to the in-process TypeLua compiler. `compile(source, name)` returns `{ ok, lua, diags }` with stable `TLxxxx` diagnostics; results are memoized in a bounded content-addressed cache. Strings are passed across a C ABI from a Go `c-archive` (`vendor/tlua/libtlua.a`). |
| `crates/aura-logic` (`aura-logic`) | `compile_document` (AuraUI frontend → TypeLua → Lua, diagnostics mapped back to `.aui` lines), `PageRuntime` (sandboxed Lua 5.4 VM with browser APIs, budgets, callbacks, timers, fetch delivery), `WidgetNode` tree validation and the `HostAction` / `InternalData` contracts. |

## Execution pipeline

```text
.aui source
   │  aura_aui::compile (frontend from the aui repo: parse + lower)
   ▼
TypeLua chunk + line map
   │  aura_tlua::compile → Go TypeLua compiler (types checked, erased)
   ▼
Lua 5.4 source
   │  PageRuntime::new(lua, PageConfig)
   ▼
Lua 5.4 VM (mlua vendored): safe stdlib subset, 48 MiB cap, deadline hook,
budget guards on coroutines / pcall / xpcall / coroutine.resume / wrap
   │  run chunk + onLoad + __aui_render()
   ▼
validated WidgetNode tree (aura_aui::widget)  +  Vec<HostAction>
   │  host (browser engine) applies actions, renders tree via aura-aui-render
   ▼
callbacks: host calls PageRuntime::call_callback / deliver_fetch / tick
```

### `compile_document(source)`

- Delegates view parsing/lowering to `aura_aui` (`aura_aui::compile`).
- Calls `aura_tlua::compile` on the resulting TypeLua chunk. The bridge
  injects ambient declarations for `browser`, `theme`, `json` and `__aui_node`
  so page scripts are type-checked (typos such as `browser.nope()` fail at
  compile time).
- Returns `CompiledPage { lua, tlua_source }` or `Vec<PageDiag>` whose
  `line:column` refer to the original `.aui` file.

### Sandbox guarantees

- Only the safe Lua standard libraries are loaded (`string`, `table`, `math`,
  `utf8`, `coroutine` + base). `io`, `os`, `debug`, `package` are never
  loaded; `load`, `loadfile`, `dofile`, `require`, `collectgarbage`, `warn`
  and `string.dump` are removed; `print` is a no-op.
- **Memory**: 48 MiB hard cap via Lua's custom allocator.
- **Time**: every entry point (top-level chunk, `onLoad`, render, event
  callback, timer, fetch callback) gets a wall-clock budget (250 / 120 / 100
  / 80 ms respectively). A VM instruction hook checks the deadline every
  2000 instructions.
- **Coroutines**: Lua does not inherit hooks into new threads, so
  `coroutine.create` is wrapped in Rust to install the same hook on every
  new thread, and `coroutine.wrap` is rebuilt on top of it.
- **Uncatchable budget errors**: `pcall`, `xpcall`, `coroutine.resume` and
  `coroutine.wrap` are wrapped so a page loop cannot swallow a timeout (the
  error is a marked Lua userdata object that wrappers rethrow), and each
  wrapper re-checks the wall-clock deadline after returning so `__close`
  metamethods cannot mask it either.
- **Bounded output**: widget nodes ≤ 5000, nesting ≤ 48, children per node
  ≤ 2000, total text ≤ 700 KB; every property is validated (name, type,
  numeric range, enum, icon whitelist, color syntax, required props) before a
  `WidgetNode` tree is accepted. Registered callbacks from failed renders are
  cleaned up.
- **Side effects are queued**: scripts cannot re-enter browser state. They
  push `HostAction`s (`Navigate`, `Open`, `Back`, `SetTitle`, `Fetch`,
  `Toast`, `Storage*`, `Internal`) that the host applies after the Lua call
  returns. Fetch results carry opaque callback handles; callbacks are stored
  in the runtime registry and removed on delivery/unload.
- **Built-in page controls**: `browser.internal.settings()` exposes `{ theme, style, region, ambient, weather, managed, policySummary, locks }`; `setUiStyle`, `setRegion`, `setAmbient`, `setWeather`, `removeHistory` and `browser.toast` queue validated actions for the engine (toast text trimmed to 1–220 chars, internal pages only). Enterprise policy locks are surfaced read-only so managed Settings pages can disable controls.
- **Storage quota**: keys 1–128 bytes, values ≤ 64 KiB, ≤ 128 keys and
  ≤ 256 KiB per origin (enforced here and again by the host).
- **Timers**: 64 pending max, 16 ms – 1 h delay; `browser.after`.
- **JSON**: `json.encode`/`decode` with 2 MiB and nesting limits.

Full API reference (browser.*, json, theme, internal pages API, fetch/CORS
semantics, TypeLua pitfalls) is in [`docs/scripting.md`](docs/scripting.md).

## Building the TypeLua bridge

The linker input `vendor/tlua/libtlua.a` (and `libtlua.h`/`tlua_bridge.h`) is
prebuilt for Linux aarch64. To rebuild it on any platform (Go ≥ 1.27):

```bash
TYPELUA_SRC=/path/to/TypeLua scripts/build-tlua-bridge.sh
```

The Go bridge source lives in the TypeLua repository at
`cmd/aura-tlua-bridge/main.go` (committed there, not modified on the fly).
It wraps TypeLua's `internal/compiler.Program` (`LoadSources` → `Check` →
`EmitToString`), injects the Aura ambient declarations, recovers panics into
`TL9000` diagnostics and never executes page code. `crates/aura-tlua/build.rs`
links the archive statically and adds `-lpthread -ldl -lm` on Linux.

## Repo layout & sibling dependencies

`aura-logic` depends on the `aui` repo's `aura-aui` crate. Path dependencies
use the sibling layout:

```text
<umbrella>/repos/aui
<umbrella>/repos/logic      ← this repo
<umbrella>/repos/browser
<umbrella>/repos/TypeLua    ← upstream TypeLua + cmd/aura-tlua-bridge
```

For a standalone checkout, place the `aui` repo next to this one
(`../aui/crates/aura-aui`). TypeLua sources are only needed to rebuild the
bridge; normal builds use `vendor/tlua/`.

## Tests

```bash
cargo test      # 5 tests in aura-tlua + 32 tests in aura-logic = 37 tests total
```

Highlights: TypeLua type-erasure and diagnostics, line mapping back to
`.aui`, stateful re-rendering, `If`/`ForEach`, callbacks/fetch/timers/storage,
sandbox library removal, memory bombs, infinite loops (load/render/callback),
coroutine escape, `pcall` loops, `__close` masking, TypeLua `async`/`spawn`
budget enforcement, widget/property validation and clean-budget normal
`pcall`/coroutine behaviour.

## License

MIT (see `LICENSE`). TypeLua itself is MIT-licensed and lives in its own
repository.
