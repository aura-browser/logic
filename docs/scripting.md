# TypeLua 脚本与浏览器 API

每个页面的 `script { ... }` 块都是一份完整的 TypeLua 程序。Aura 使用**真正的 TypeLua 编译器**（`github.com/types-lua/TypeLua`，Go 实现）在进程内做类型检查并把类型擦除为 Lua 5.4；随后代码在沙箱化的 Lua 5.4 VM（`mlua`，vendored）中执行。Aura 不运行 JavaScript，也不对脚本做“近似 Lua”的裁剪。

## 1. 执行模型

页面 VM 的生命周期：

1. **创建 VM**：加载安全标准库，设置 48 MiB 内存上限，安装主线程 deadline hook、协程 hook 包装器与预算护栏、`__aui_node`、`json`、`theme`、`browser`、隐藏的渲染辅助。
2. **执行编译结果**（用户 `script` 顶层代码 + 生成的 `__aui_render` 函数）：预算 250 ms。顶层代码只在页面加载时运行一次。
3. **调用 `onLoad()`**（如果定义）：预算 250 ms。页面的初始数据加载、`browser.fetch` 调用、订阅定时器等适合放在这里。
4. **渲染**：调用 `__aui_render()`（由视图块自动生成），预算 120 ms，校验并转换返回的 Widget 树；成功后将树交给壳层布局/绘制。
5. **交互**：点击/输入/开关等触发 `onTap`/`onChange`/`onSubmit`，单次回调预算 100 ms。回调后可重新渲染（不受上述 120 ms 的重复次数限制，但由引擎的队列与轮次上限兜底）。
6. **异步事件**：
   - `browser.fetch` 完成后投递回调，预算 100 ms；
   - `browser.after` 定时器到期后回调，预算 80 ms；
   - 每次入口结束后都会排空新产生的浏览器动作、按需重新渲染。
7. **卸载**：离开页面或关闭标签页时 VM 被销毁，所有定时器、待处理 fetch 回调与注册表引用一并释放；迟到的网络结果通过 tab generation 检查被丢弃。

页面可以通过在 `script` 顶层声明函数/局部变量保存状态：它们在整个页面会话中持续存在，重新渲染不会重置它们。

### 1.1 沙箱与资源上限

| 项目 | 限制 |
| --- | --- |
| 内存 | 48 MiB（Lua 自定义分配器强制） |
| 时间 | 每次进入 Lua 的墙钟预算：加载/`onLoad` 250 ms，渲染 120 ms，事件/fetch 100 ms，定时器 80 ms |
| 定时器 | 最多 64 个待触发；延迟夹取到 16 ms – 1 小时；回调内可再次调度 |
| 存储 | 每 origin 最多 128 键；单值 ≤ 64 KiB；总量 ≤ 256 KiB；最多 100 个 origin |
| fetch | 请求体 ≤ 1 MB；请求头 ≤ 32 个（每个名 ≤ 64 字节、值 ≤ 2 KB）；响应体 ≤ 2 MiB；重定向 ≤ 5 |
| Widget 树 | 节点 ≤ 5000；深度 ≤ 48；总文本 ≤ 700 KB；单节点子项 ≤ 2000 |
| JSON | 输入/输出 ≤ 2 MiB；嵌套深度 32/96 |
| 字符串/URL | fetch URL ≤ 4096 字节；禁止空白/控制字符 |

**被移除/替换的全局**：`load`、`loadfile`、`dofile`、`require`、`collectgarbage`、`module`、`warn`、`string.dump` 被删除；`print` 被替换为静默空函数；未加载 `io`、`os`、`debug`、`package`、`ffi`。

**不可吞掉的预算错误**：

- Lua 不会把 hook 继承到新协程，因此 Aura 包装了 `coroutine.create`（在 Rust 中为每个新线程安装同样的指令 hook），并用基于它的实现替换了 `coroutine.wrap`。
- `pcall`、`xpcall`、`coroutine.resume` 被包装：捕获到预算错误（带内部标记的 Lua userdata 错误对象）时立即重抛；并且每次返回后都会再次检查墙钟截止时间，即使页面用 `__close` 元方法把错误替换成普通错误也无法逃逸。
- TypeLua 的 `async/await`/`spawn`/channel 调度器同样运行在这些被挂钩的协程之上。

> 因为预算错误不可吞掉，如果你确实需要在脚本里对**普通错误**使用 `pcall`/`xpcall`，它们的行为保持标准（返回值、错误处理器都正常，见 `crates/aura-logic/src/vm.rs` 的测试）。

### 1.2 编译与诊断

- 类型错误、语法错误会导致页面显示编译错误页（不会执行任何脚本），其中列出 `line:col message [TLxxxx]`，行号是 `.aui` 源码行号。
- TypeLua 的 `strict: true`、`strictNilChecks: false`、`noImplicitAny: false` 是 Aura 使用的编译选项（保留严格可赋值性检查，但不过度苛求 nil 检查与隐式 any）。
- TypeLua 的 `import` / 模块系统在单文件页面中不可用（编译器报 `TL4002`）。所有代码需写在同一个 `script` 块中。
- 环境声明（只用于类型检查，不产生运行时代码）已注入：

```lua
declare function __aui_node(tag: string, props: any, children: any): any
declare class theme { static bg: string, static surface: string, /* ... 所有令牌 ... */ }
declare class json {
  static encode: (value: any) -> string,
  static decode: (text: string) -> any,
}
declare class browser {
  static url: () -> string,
  static origin: () -> string,
  static query: (key?: string) -> any,
  static navigate: (url: string) -> void,
  static open: (url: string, newTab?: boolean) -> void,
  static back: () -> void,
  static setTitle: (title: string) -> void,
  static fetch: (url: string, options?: any, callback?: ((res: any) -> void) | nil) -> void,
  static after: (ms: number, callback: () -> void) -> void,
  static time: () -> number,
  static now: () -> any,
  static encode: (text: string) -> string,
  static toast: (text: string) -> void,
  static storage: any,
  static internal: any,
}
```

因此 `browser.setTitle(42)`、`browser.nope()` 等会在编译期就报错；`browser.storage`、`browser.internal` 是 `any`（内部细节较多且部分 API 仅对内置页面存在）。注意 `callback` 参数在显式传 `nil` 时是允许的（联合了 `nil`），第三个参数不传也可以。

### 1.3 TypeLua 使用提示

- 页面脚本中所有值都可以不写类型（推导为 `any`），但推荐给状态变量与函数签名加类型（见内置页与演示站点源码）。
- 字符串拼接用 `..`；数字需要 `tostring(...)`（Lua 规则）。
- Lua 表/数组字面量：`{ a = 1 }`、`{ 1, 2, 3 }`；类型：`{ x: number, y: number }`、`string[]`。
- 注意 TypeLua 的**字面量收窄**：例如 `if s == "" then s = "non-empty" end` 会因为 `s` 在该分支被收窄为字面量 `""` 而报错；请改用 `if #s == 0 then ... end` 或用 `string.match(...)` 重新赋值。
- `pcall(json.decode, text)` 的第二个返回值在 TypeLua 中可能被推断为 `nil`，访问字段会报错；常见写法是 `local ok, data: any = pcall(json.decode, text)`，或用返回 `any` 的辅助函数（内置搜索页即如此）。
- `string`、`table`、`math`、`utf8`、`coroutine` 在类型系统中是 `any`，可自由调用。
- 并发（`async function`、`await`、`spawn`、`chan<T>`、`select`、`makeChan`、`WaitGroup`、`Mutex`、`sleep`、`timeout`）可用，但只在本页 VM 内调度，仍受内存/时间限制。

## 2. 页面生命周期钩子

| 函数 | 何时调用 |
| --- | --- |
| 顶层代码 | 页面脚本加载时执行一次（在 `onLoad` 之前） |
| `onLoad()` | 顶层代码执行后调用一次 |
| 事件回调 | 用户交互（点击、输入等）触发 |
| fetch 回调 | `browser.fetch` 的响应返回后 |
| `browser.after` 回调 | 定时到期后 |
| `onUnload()` | **未实现**（VM 直接销毁；如需离开前保存请在各事件回调中即时保存） |

顶层代码或 `onLoad` 中抛出的错误 → 页面进入错误状态（显示“This page's script stopped while loading”类错误页）；渲染/事件/异步回调中的错误 → 保留上一棵正常树并显示 toast（`Script error: ...`），页面仍可继续使用。

## 3. 浏览器 API

所有 API 都在全局 `browser` 表上；URL 相关的参数在远程页面中相对于**当前页面的最终 URL** 解析（`browser.navigate("/notes")`、`browser.fetch("/api/plants.json")`）。内置 `aura://` 页面同样以当前 Aura URL 为基准。

### 3.1 页面信息与导航

```lua
browser.url()              -- 当前页面的完整 URL（最终 URL，含查询串）
browser.origin()           -- 序列化 origin，如 "https://example.com"；内置页为 "aura://internal"
browser.query()            -- 当前 URL 查询参数表（同名键后者覆盖前者）
browser.query("q")         -- 单个参数值；不存在返回 nil
```

```lua
browser.navigate(url)      -- 当前标签页导航（压入历史）
browser.open(url, newTab?) -- newTab=false（默认）：当前标签页导航；true：在新标签页打开
browser.back()             -- 后退
browser.setTitle(text)     -- 设置标签页标题（覆盖视图的 Page.title；空字符串清除覆盖）
```

规则与安全限制：

- 远程页面：`navigate` / `open` 只允许 `http` / `https`（相对地址解析到当前源/其他 http(s) 源均可）；`aura://` 被拒绝（toast：`Blocked: web pages cannot open browser pages.`）。
- 内置页面：还可导航到合法的 `aura://` 页面。
- 远程页面调用 `browser.open(url, true)` 要求当前正在执行的回调源自**用户手势**（例如点击）；`onLoad`、定时器、fetch 回调中的 `newTab=true` 会被阻止并提示 `Popup blocked: links can only open tabs from a click.`。`newTab=false` 不受手势限制。
- 新标签页最多 100 个；每个 Space 始终至少保留一个标签页。
- `setTitle` 的文本会被清理控制字符并截断到 300 字符。

### 3.2 `browser.fetch(url, options?, callback?)`

只允许 `http` / `https`。`options` 是表：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `method` | 字符串 | `GET`（默认）、`POST`、`PUT`、`PATCH`、`DELETE`、`HEAD`；其他值报错 |
| `headers` | 表 | 字符串→字符串；名称仅允许字母数字、`-`、`_`（≤64 字节），值 ≤2048 字节且不能包含 CR/LF/NUL；最多 32 个；禁止 `host`、`cookie`、`content-length`、`connection`、`upgrade`、`proxy-*`、`te`、`trailer`、`keep-alive`、`expect`、`origin`、`referer`、`set-cookie`、`transfer-encoding` |
| `body` | 字符串 | ≤ 1,000,000 字节；`GET`/`HEAD` 不允许携带 body |

- 也支持省略 `options` 的调用形式 `browser.fetch(url, callback)` 与仅 `browser.fetch(url)`。
- 回调签名 `function(res)`，`res` 表字段：
  - `ok: boolean` — HTTP 状态码在 200–299 时为 `true`（传输/策略失败时为 `false`）
  - `status: integer` — HTTP 状态码；策略/网络失败时为 `0`
  - `body: string` — 响应体（按 UTF-8 有损解码；≤ 2 MiB）
  - `url: string` — 跟随重定向后的最终 URL（失败时为空）
  - `headers: table` — 小写响应头名→首个值；不含 `set-cookie`；跨源响应只暴露 CORS 安全列表头 + `Access-Control-Expose-Headers` 列出的头
  - `error: string | nil` — 传输/策略错误的人类可读描述；HTTP 非 2xx 不算 `error`
- 相对 URL 基于当前页面 URL 解析；URL 解析失败 / 非 http(s) 也会异步回调失败结果（`status = 0`）。

**同源与 CORS 规则**（由 `aura-net` 强制，不依赖页面 VM）：

- **内置页（internal）**：可请求任意 `http(s)` URL；不带 Cookie；不需要 CORS；私有网段策略不拦截（内置页受信任）。
- **同源请求**（scheme+host+port 相同）：直接允许；自动附带该 origin 的会话 Cookie 并接受响应的 `Set-Cookie`。
- **跨源请求**：不附带 Cookie、不接受 `Set-Cookie`（无凭据模式）；自动添加 `Origin` 头；
  - 简单请求（`GET`/`HEAD`/`POST` 且所有请求头都属于 CORS 安全列表：`accept`、`accept-language`、`content-language`、`content-type` 为 `application/x-www-form-urlencoded` / `multipart/form-data` / `text/plain`）直接发送；否则先发送 `OPTIONS` 预检（`Access-Control-Request-Method` / `Access-Control-Request-Headers`），要求预检 2xx、`Access-Control-Allow-Origin` 匹配（`*` 或精确 `Origin`）、非简单方法被 `Access-Control-Allow-Methods` 允许、每个非安全请求头被 `Access-Control-Allow-Headers` 允许（`*` 不覆盖 `Authorization`）。
  - 实际响应必须包含允许当前 `Origin` 的 `Access-Control-Allow-Origin`（`*` 或精确匹配），否则回调得到 `ok=false, status=0, error="blocked by CORS policy: ..."`，响应体/头不会暴露。
  - 重定向逐跳重新评估：每个跨源响应都必须通过 ACAO 检查；非简单跨源请求遇到重定向会被拒绝；跨源跳转会移除 `Authorization` 并且不携带 Cookie。
  - 重定向规则：303 → GET（HEAD 保持）；301/302 的 POST → GET；307/308 保持方法与 body；最多 5 次重定向。
- **私有网段隔离**：当页面来源是“公网来源”（既不是 `aura://`，也不是 localhost / `*.localhost` / `*.local` / 私有 IP 字面量）且目标是**跨源**时，网络层解析目标主机；若任一解析结果是私有/回环/链路本地/CGNAT/多播/文档/保留地址，请求在发出前被阻断（`blocked by private-network policy`）。直接字面量 `127.0.0.1`、`::1`、`10.x`、`192.168.x` 等同样被拦截。本地来源页面（例如 `http://127.0.0.1:8787` 的演示站点）可以访问本地/私有目标，便于开发。DNS 解析结果会固定到连接（防 rebinding）。
- 传输安全：仅 `http`/`https`；拒绝 URL 中的用户名/密码；每跳都校验；超时 15 秒（连接超时 8 秒）；手动重定向；响应体硬上限在解压后计算；不使用系统代理。

示例：

```lua
script {
  local phase: string = "loading"
  local plant: any = nil
  local errorText: string = ""

  function onLoad(): void
    browser.fetch("/api/plants.json", function(res)
      if res.ok then
        local ok, data = pcall(json.decode, res.body)
        if ok then plant = data; phase = "done" else phase = "error"; errorText = "Bad JSON" end
      else
        phase = "error"
        errorText = tostring(res.error or ("HTTP " .. tostring(res.status)))
      end
    end)
  end

  function saveNote(text: string): void
    browser.fetch("/api/echo", {
      method = "POST",
      headers = { ["Content-Type"] = "application/json" },
      body = json.encode({ note = text }),
    }, function(res)
      if not res.ok then browser.setTitle("Save failed: " .. tostring(res.status)) end
    end)
  end
}
```

### 3.3 `browser.storage`

按 origin 隔离的同步键值存储（字符串→字符串），适合页面偏好与小型数据。值与键受配额限制；写入通过引擎排队持久化到配置目录（`--private` 时仅内存）。`localStorage`-like 的同步语义：`set` 成功后立即 `get` 可读到新值；底层磁盘写入由引擎防抖完成。

```lua
browser.storage.get(key)          -- 返回 string 或 nil
browser.storage.set(key, value)   -- 成功返回 nil；超配额/非法键值会抛出 Lua 错误
browser.storage.remove(key)       -- 删除键（不存在也无妨）
browser.storage.keys()            -- 排序后的键数组
browser.storage.clear()           -- 清空当前 origin 的全部键
```

限制：键 1–128 字节；值 ≤ 65536 字节；每 origin ≤ 128 键且总量 ≤ 256 KiB；最多 100 个 origin。超出限制的 `set` 会报错且不修改状态。

### 3.4 定时器

```lua
browser.after(ms, function()
  -- 回调运行时页面会重新渲染
end)
```

- `ms` 夹取到 `[16, 3_600_000]`；非有限数字报错。
- 最多 64 个待触发定时器（达到上限时 `browser.after` 抛出错误；触发后会释放名额）。
- 回调按到期顺序执行；引擎在下一帧或到期时唤醒 UI 进行轮询。回调出错会产生 toast，其他定时器继续运行。
- 页面切换/关闭时定时器随 VM 销毁。

### 3.5 时间、日期与编码

```lua
browser.time()       -- Unix 秒（number，含小数）
browser.now()        -- 本地时间表：{ timestamp, year, month, day, hour, minute, second, weekday, date }
browser.encode(s)    -- 百分号编码（RFC 3986 unreserved 之外的字节都编码）
```

`weekday` 是本地化的英文星期名（`"Monday"` 等），`date` 为 `"YYYY-MM-DD"`。这是沙箱中唯一的时间来源（`os` 库不存在）。

### 3.6 `json`

```lua
json.encode(value)  -- 返回 JSON 字符串（≤ 2 MiB）
json.decode(text)   -- 解析 JSON 字符串；失败时抛出 Lua 错误
```

- 类型映射：Lua `nil`↔`null`、布尔、数字（整数优先为整数）、字符串、表。
- `encode`：纯数组（连续 1..n 整数键）编码为 JSON 数组；空表编码为 `[]`；其他表编码为对象（键必须是字符串，否则报错）；函数/userdata/线程/Nan/Infinity 会报错；嵌套深度 ≤ 32（循环引用也会在此被拦截）。
- `decode`：对象→字符串键表；数组→1..n 数组；嵌套深度 ≤ 96；输入 ≤ 2 MiB。
- 建议用 `pcall(json.decode, text)` 或带 `any` 类型的辅助函数处理不可信 JSON（见内置搜索页/演示站点）。

### 3.7 内置页面专属 API

以下 API **仅**在 `aura://` 内置页面中存在（远程页面的 `browser.internal` 与 `browser.toast` 为 `nil`）。它们由引擎以只读快照 + 动作队列方式提供：

```lua
browser.toast(text)     -- 底部居中短提示（≤220 字符）

browser.internal.tabs()                         -- [{ id, title, url, active, spaceId }]
browser.internal.spaces()                       -- [{ id, name, active, tabCount }]
browser.internal.history(query?)                -- [{ title, url, visitedAt }]；按标题/URL 大小写不敏感子串过滤
browser.internal.bookmarks()                    -- [{ id, title, url, createdAt }]
browser.internal.settings()                     -- { theme, style, region, ambient, weather, managed, policySummary, locks = { theme, style, region, ambient, weather } }
browser.internal.stats()                        -- { historyCount, bookmarkCount, tabCount, storageBytes, cookieCount }
browser.internal.open(url, newTab?)             -- 打开 http(s) 或 aura:// 页面
browser.internal.closeTab(id)
browser.internal.activateTab(id)
browser.internal.switchSpace(id)
browser.internal.addBookmark(title, url)
browser.internal.removeBookmark(id)
browser.internal.clearHistory()
browser.internal.clearCookies()
browser.internal.clearStorage()
browser.internal.setTheme("light" | "dark")
browser.internal.setUiStyle("vintage" | "material" | "glass") -- Vintage 1999 档案风格（默认）/ Material 3 / Liquid Glass 视觉语言
browser.internal.setRegion("classic" | "chinese" | "japanese" | "british") -- 地域审美
browser.internal.setAmbient(true | false)               -- 本地时间/天气氛围（默认开启）
browser.internal.setWeather("auto" | "clear" | "rain" | "snow" | "cloudy" | "mist") -- 天气氛围
browser.internal.removeHistory(url, visitedAt)  -- 删除匹配 URL 与访问时间的一条历史记录
```

- 这些函数立即读取**最近一次由引擎刷新的快照**（不是实时浏览器状态）；触发的变更进入动作队列，在本次 Lua 调用返回后由引擎应用。应用后如果快照发生变化，所有内置页面会被标记重新渲染（所以页面上直接写 `ForEach(items: @(browser.internal.history(query)))` 即可自动显示最新数据，不需要手动刷新缓存）。
- `setTheme` / `setUiStyle` / `setRegion` 同值调用是无操作，不会造成重渲染循环；切换任意一项都会更新所有页面 VM 的 `theme` 调色板并重新渲染它们（内建页面的设置面板因此会同步刷新）。`setUiStyle("vintage")` 是默认的 Vintage 1999 档案风格；`setUiStyle` 仅接受 `"vintage"`、`"material"`、`"glass"`，其他取值（包括拼写错误）会被拒绝并报错。
- `setAmbient` / `setWeather` 只更新设置与内置页面快照（不重写页面主题），错误或未知取值会被拒绝；氛围效果完全在本地绘制，仅读取设备时钟，不发起网络请求、不访问位置。
- `settings()` 还包含 `managed`、`policySummary` 与 `locks` 表：当企业策略文件生效时，被 `force_*` 锁定的项目在引擎层拒绝修改（`setTheme`/`setUiStyle`/`setRegion`/`setAmbient`/`setWeather` 均成为无操作），内置 Settings 页面据此展示「Managed by your organization」并禁用对应控件。
- 修改类动作（清历史/清 Cookie/清站点数据/加书签/删书签/切主题/切换设计语言或地域审美/氛围偏好）保持安静或由引擎按需提示；设计语言、地域与氛围切换不弹出干扰性 toast。

## 4. 事件回调与手势

```aui
Button("Add", onTap: add)
Checkbox(checked: @(done), label: "Done", onChange: @(function(v) setDone(v) end))
TextField(value: @(draft), onChange: setDraft, onSubmit: submitDraft)
```

- `onTap()`、`onChange(newValue)`（`Checkbox`/`Switch` 传 `boolean`，`TextField` 传 `string`）、`onSubmit(value)`。
- UI 始终对**最新渲染树**按 `widget id + 属性名` 查找回调（`invoke_callback_by_id`），因此在同一帧里先发生 `onChange` 触发重渲染、随后按 Enter 触发 `onSubmit` 也不会出现“过期回调”；被移除的组件回调会被安全忽略。
- `Link` 的点击不走页面回调，而是由引擎根据 `href`/`target` 直接导航（同样应用远程页面不能打开 `aura://` 等限制）。`Link` 点击视为用户手势。
- 用户手势标志：`onTap`/`onChange`/`onSubmit` 回调以 gesture=true 执行，`onLoad`/定时器/fetch 回调为 false。仅远程页面的 `browser.open(url, true)` 检查此标志。
- 回调内抛出的错误不会崩溃：转为 `Script error: ...` toast，页面保留上一份正常渲染树（并在之后按需重新渲染）。

## 5. 常见模式

### 5.1 表单与本地状态

```lua
local draft: string = ""
local items: string[] = {}

function setDraft(v: string): void draft = v end
function addItem(): void
  local t: string = string.match(draft, "^%s*(.-)%s*$") or ""
  if t == "" then return end
  table.insert(items, 1, t)
  draft = ""
end
```

`TextField(value: @(draft), onChange: setDraft, onSubmit: @(function(_v) addItem() end))`。`onSubmit` 在按 Enter 后触发，字段会保持焦点；`addItem` 清空 `draft` 后重新渲染，输入框随之清空。

### 5.2 异步加载、错误与重试

维护 `phase`（`"loading" | "done" | "error"`）、`errorText` 和数据表；在 `onLoad` 里调用统一的 `load()` 函数；重试按钮 `onTap: load`。渲染时用 `If(when: @(phase == "loading"))` / `If(when: @(phase == "error"))` / `If(when: @(phase == "done"))` 三个分支。

### 5.3 持久化列表

用 `json.encode(list)` 写入 `browser.storage`；`onLoad` 时 `json.decode` 读取并用 `for i = 1, #arr do ... table.insert(list, { ... }) end` 逐项重建（校验字段并补默认值，避免坏数据直接进入视图）。完整示例见 `site/notes.aui`。

---

更完整的组件属性/布局规则见 [aui-language.md](../../aui/docs/aui-language.md)，安全模型细节见 umbrella 仓库的 `docs/security.md`。
