# FloatSuite 高性能内嵌插件系统设计文档

- **日期**：2026-12-23
- **状态**：待确认（Draft for Approval）
- **关联规划**：[FloatSuite IDE MVP Design](2026-12-22-floatsuite-ide-mvp-design.md)

---

## 1. 意图与背景（Intent & Why）

FloatSuite 作为面向 Web/API 安全调试与抓包的轻量级本地 IDE，用户在实战中存在两类高频扩展需求：
1. **流经 Proxy 的自动化处理（Proxy Hooks）**：对经过代理的 HTTP/HTTPS 请求与响应自动加签（HMAC/Hash）、加解密（AES/Base64/Gzip）、改写 Header/Body、按规则丢弃，或对响应进行被动敏感信息检测并打标记录。
2. **右键按需触发处理（Context Actions）**：在 History 列表、Repeater 编辑器或左侧文件树右键调用插件，对当前请求/响应/文件做一次性转换（如一键解密并在 Repeater 打开、生成 Python/curl 脚本并复制、保存提取结果到工作区文件）。

用户对插件系统提出三条核心约束：
- **零外部运行时**：用户无需安装 Python、Node.js、Java 等任何外部解释器或依赖管理器，FloatSuite 主程序开箱即用。
- **极简分发**：单个 `.js` 文件即可完整表达一个插件，拖入或复制到插件目录即可跨平台（macOS / Linux / Windows）直接运行，且可在 FloatSuite 左侧目录树里直接编辑并秒级热重载。
- **极致性能**：代理热路径绝不被脚本拖慢；未命中插件规则的流量必须零开销直通，命中规则的流量通过预编译、惰性 Body 读取、多核并发 VM 池与 Rust 原生加解密加速保持微秒级延迟。

---

## 2. 目标、非目标与反目标

### Goals
- 新增独立 crate `crates/floatsuite-plugin`，封装统一 `PluginRuntime` 抽象与基于 `rquickjs`（QuickJS-NG）的高性能多核并发执行引擎。
- 支持 **单文件 `.js` 插件**，从两个目录自动发现：
  - 全局插件：`~/.floatsuite/plugins/*.js`
  - 项目插件：`<workspace>/.floatsuite/plugins/*.js`（贴合“所有工作区资产落在 `.floatsuite/`”理念，直接在左侧文件树可见可编辑）
- 在 `floatsuite-proxy` 接入 `onRequest` / `onResponse` 管线，具备：
  - 原子快路径开关 + Rust 预编译 Scope / Method / Content-Type / 体积上限过滤；
  - 惰性 Body 传递（脚本未访问 `body`/`bodyBytes` 时不拷贝大报文）；
  - 内存上限（单 VM 32 MiB）与超时中断（Proxy Hook 200ms，右键 Action 5s），插件异常/死循环绝不影响主程序与代理稳定性。
- 在 `floatsuite-core::storage` 增量支持 History 条目的 `tags` / `note` 字段（兼容旧版 `history.db` 自动无损迁移），用于承接 `onResponse` 被动检测打标。
- 在 `floatsuite-app` 的 History、Repeater、文件树右键菜单动态挂载插件动作，并新增 **Plugins 管理标签页**（启停开关、热重载、日志/错误查看、新建模板、导入 `.js`）。

### Non-Goals（本期不做）
- 不在本期引入 WASM（`wasmtime`）后端或子进程 Python/Node 插件运行器（但通过 `PluginRuntime` trait 预留平滑扩展点）。
- 不允许插件直接访问任意本地文件系统或执行任意系统命令（严格沙箱：文件写入仅能通过返回值 `saveFile` 经宿主校验后限定在当前工作区内）。
- 不在本期提供在线插件商店/远程仓库同步或插件间互相 `import` 第三方 npm 包（单文件自包含 + Rust 内置加速库）。
- 不在本期提供插件自定义复杂 UI 弹窗表单（右键动作输出通过结构化 `ActionEffects` 与状态栏/日志面板呈现）。

### Anti-Goals（绝对不能出现的问题）
- **禁止破坏代理吞吐**：无启用 Hook 或流量未命中 Scope 时，代理不得额外缓冲大流式响应（>10 MiB 仍保持零拷贝流式直通），也不得获取任何 VM 锁。
- **禁止阻塞 UI 线程**：右键动作执行与插件重载全部在后台线程异步运行，通过 `Waker` 通知 UI 刷新。
- **禁止污染项目根目录**：项目插件及配置统一留在 `<workspace>/.floatsuite/` 下。

---

## 3. 备选方案对比（Approaches）

| 方案 | 机制 | 优势 | 权衡 / 淘汰原因 |
|---|---|---|---|
| **方案 1：子进程 JSON-RPC（Python/Node/Shell）** | 长驻子进程走 stdio JSON | 可直接用生态库 | **违反零外部运行时约束**，用户需配 Python/Node 与第三方包，分发困难 |
| **方案 2：内置 Wasmtime（纯 WASM）** | `.wasm` 单文件 JIT | 纯计算 85–95% 原生速度 | 二进制增加 ~18MB；写 10 行改 Header/签名脚本也需配置编译链，**无法在左侧树直接改源码秒级热重载** |
| **方案 3：双引擎（QuickJS + Wasmtime）** | 同时内置两种引擎 | 轻重通吃 | 首版依赖重、构建慢、二进制增大 ~19MB；对常规加签/解密（Rust 原生加速）收益有限 |
| **方案 4（已选定）：极致优化版内置 QuickJS（`rquickjs`）+ 预留 `PluginRuntime` trait** | 预编译字节码 + 多核 VM 池 + Rust 预过滤 + Rust 原生加密/编码库 | 零外部运行时、+600KB 极小体积、单 `.js` 分发、侧栏保存即热重载、微秒级 Hook 延迟、未来可无痛接 WASM | 纯 JS 密集循环算力弱于 WASM，但通过把加解密/压缩/正则全部下沉到 Rust 原生宿主函数，实战场景几乎无感 |

用户已明确选择 **方案 4（QuickJS）**。

---

## 4. 插件格式与 JS API 契约

### 4.1 单文件插件结构

每个插件为一个独立的 UTF-8 **ES Module（`.js`）** 文件（v1 统一采用标准 ESM 导出，保证同 Worker 单 `Context` 下词法作用域完全隔离、支持 QuickJS 字节码预编译缓存、杜绝插件间全局符号冲突）：

```js
export const manifest = {
  id: "api-signer",                 // 必填：唯一标识（[a-z0-9-_]+），默认回退为文件名去扩展名
  name: "API 自动签名助手",          // 必填：UI 展示名
  version: "0.1.0",                 // 选填：版本字符串
  description: "自动为请求添加 HMAC", // 选填：简介
  priority: 100,                    // 选填：执行顺序，数值越小越先执行，默认 100
  scopes: ["*.example.com", "api.test.local:8443/v1/*"], // 选填：空数组或省略 = 不拦截 Proxy 流量（仅右键插件可省略）；["*"] = 匹配全部域名
  methods: ["POST", "PUT"],         // 选填：限定 HTTP 方法（大小写不敏感），省略表示全部
  contentTypes: ["application/json", "application/x-www-form-urlencoded"], // 选填：前缀匹配 Content-Type，省略表示全部
  maxBodyBytes: 1048576,            // 选填：超过此体积的报文跳过该插件（默认 1 MiB，硬上限 10 MiB）
  actions: [                        // 选填：注册右键菜单动作
    {
      id: "decode_to_repeater",
      title: "解密 Body 并打开到 Repeater",
      targets: ["history", "repeater"], // 支持 "history" | "repeater" | "file"
    },
  ],
};

// 可选：流经 Proxy 的请求 Hook（在手动 Intercept 之后、发往上游之前执行）
export function onRequest(req) {
  // 读取属性：
  //   req.scheme, req.host, req.port, req.method
  //   req.path (不含 query，如 "/v1/items"), req.query (不含前导 '?'，如 "page=1" 或 ""), req.target ("/v1/items?page=1"), req.url
  //   req.headers (保留原始大小写的对象，重名头为 string[]) + 便捷方法 req.getHeader(name) (大小写不敏感)
  //   惰性读取：req.body (UTF-8 string), req.bodyBytes (Uint8Array), req.bodyLen (number)
  // 返回值：
  //   null / undefined -> 原样放行
  //   { drop: true } -> 丢弃请求
  //   方式 A（直接改 req 并返回 req）：对 req.headers 的增改与 delete 均按完整映射回写
  //   方式 B（返回增量补丁对象）：{ method?, path?, query?, headers?, body?, bodyBytes?, autoContentLength? }
  //     - headers 为大小写不敏感增量合并补丁：未提及的原始头保持原序不变，值为 null 表示删除该头
  //     - path 不含 '?' 且未提供 query 时保留原始 query；path 含 '?' 时整体替换 target；显式提供 query（含 ""）时覆盖/清空 query
  //     - autoContentLength 默认 true
}

// 可选：流经 Proxy 的响应 Hook（上游响应返回客户端前执行）
export function onResponse(req, resp) {
  // resp 属性：resp.status (number), resp.reason (string), resp.headers + resp.getHeader(name)
  // 惰性读取：resp.body / resp.bodyBytes / resp.bodyLen
  // 返回值：
  //   null / undefined -> 原样放行
  //   方式 A（直接改 resp 并返回 resp）或方式 B（增量补丁）：
  //   { status?, reason?, headers?, body?, bodyBytes?, autoContentLength?, tags?, note? }
  //   注：headers 合并与 null 删除语义同 onRequest；仅返回 { tags, note } 时不修改响应报文，只附加到 History 元数据
}

// 可选：右键动作回调
export function onAction(actionId, ctx) {
  // ctx.target: "history" | "repeater" | "file"
  // ctx.request?: { scheme, host, port, method, path, query, target, url, headers, body, bodyBytes }
  // ctx.response?: { status, reason, headers, body, bodyBytes }
  // ctx.file?: { path, relativePath, name, content, bytes }
  // 返回值 ActionResult（支持组合多个效果）：
  // {
  //   notify?: string,
  //   copy?: string,
  //   replaceRepeater?: { scheme?, host?, port?, method?, path?, query?, headers?, body?, bodyBytes?, autoContentLength? },
  //   openRepeater?: { scheme, host, port, method, path, query?, headers, body?, bodyBytes?, name? },
  //   saveFile?: { relativePath: string, content?: string, bytes?: Uint8Array, overwrite?: boolean, open?: boolean },
  // }
}
```

### 4.2 宿主内置原生加速对象 `globalThis.fs`

全由 Rust 原生 crate 实现并注入 QuickJS 上下文（无任何外部 npm/系统依赖）：

- **`fs.crypto`**
  - 哈希：`md5(input)`、`sha1(input)`、`sha256(input)`、`sha512(input)`（`input` 支持 `string | Uint8Array`，返回小写 hex 字符串；另提供 `*Bytes` 版本返回 `Uint8Array`）
  - MAC：`hmacSha256(key, data)`、`hmacSha1(key, data)`、`hmacSha512(key, data)`
  - 对称加密：`aesCbcEncrypt(key, iv, plain)` / `aesCbcDecrypt(key, iv, cipher)`（支持 128/192/256 位 PKCS7 填充）、`aesGcmEncrypt(key, nonce, plain, aad?)` / `aesGcmDecrypt(key, nonce, cipher, aad?)`、`aesEcbEncrypt(key, plain)` / `aesEcbDecrypt(key, cipher)`（输入支持 `Uint8Array | string`，输出 `Uint8Array`）
  - 随机数：`randomBytes(len)` -> `Uint8Array`
- **`fs.encoding`**
  - `base64Encode(input)` / `base64Decode(str)`（及 `base64UrlEncode` / `base64UrlDecode`）
  - `hexEncode(bytes)` / `hexDecode(str)`
  - `urlEncode(str)` / `urlDecode(str)`
  - `utf8Encode(str)` -> `Uint8Array` / `utf8Decode(bytes)` -> `string`
- **`fs.compress`**
  - `gzipCompress(bytes)` / `gzipDecompress(bytes)`（复用工作区已有 `flate2`）
- **`fs.log`**
  - `info(msg)`、`warn(msg)`、`error(msg)` -> 写入有界环形日志缓冲（每插件保留最近 200 条），展示在 Plugins 管理 Tab 中。

> **作者默认决策（供审阅确认）**：
> - **ESM 单一模块规范**：v1 统一采用标准 ES Module（`export const manifest` / `export function onRequest`），保证同 Worker 单 `Context` 词法隔离与字节码缓存，避免经典脚本的全局符号污染。
> - **Scope 安全默认**：`scopes` 省略时默认**不触发 Proxy 流量 Hook**（必须显式写 `scopes: ["*"]` 才拦截全站），防止随手写的右键脚本误拦全机 HTTPS 流量。
> - **Hook 执行顺序**：`onRequest` 在**手动 Intercept 之后、发往上游之前**执行，确保“手动改包 -> 插件自动重算签名/加密”链路成立。
> - **Headers 双模式友好回写**：`req.headers` / `resp.headers` 保留原始大小写（另提供 `getHeader(name)` 大小写不敏感查询）；直接改输入对象并返回（`return req`）按完整映射生效（支持 `delete req.headers[...]`），返回新建补丁对象（`return { headers: { ... } }`）按大小写不敏感增量合并生效（`null` 表示删除该头），两种写法均无坑。
> - **`path` / `query` 精确语义**：`req.path` 不含 query，`req.query` 不含 `?`；回写时若 `path` 不含 `?` 且未提供 `query` 则保留原 `query`，提供 `query` 则覆盖（`""` 清空），`path` 含 `?` 则整段替换请求目标。

---

## 5. 架构与极致性能设计

### 5.1 Workspace 依赖与分层

新增第 5 个 workspace crate：`crates/floatsuite-plugin`。

```
floatsuite-core (http_wire, storage, workspace, repeater)
       ▲                         ▲
       │                         │
floatsuite-proxy ◄── trait ── floatsuite-plugin (rquickjs + Rust crypto/encoding + pool)
       ▲                         ▲
       └──────────┬──────────────┘
                  │
            floatsuite-app (cpui UI + BackendBridge)
```

- **解耦原则**：`floatsuite-proxy` **不直接依赖 `rquickjs`**，只依赖一个极简 trait（`ProxyPluginHook` 定义在 `floatsuite-proxy` 中，由 `floatsuite-app` 将 `Arc<PluginManager>` 适配注入 `start_proxy`）。这样既保证 proxy 单测零编译负担，也为未来替换/叠加 WASM 引擎保持零耦合。

### 5.2 热路径性能优化（4 层防线）

1. **L0 — 原子快路径标志（0 ns）**
   - `PluginManager` 维护快照版本号和 `has_request_hooks: AtomicBool` / `has_response_hooks: AtomicBool`。
   - 无启用 Hook 时，Proxy 直接跳过所有插件分支，不产生任何分配。
2. **L1 — 不可变快照 + Rust 预编译 Scope 匹配（< 100 ns）**
   - 加载/热重载插件时构建新的不可变 `Arc<CompiledRegistry>` 并原子切换（读路径无写锁竞争）。
   - 每个插件的 `scopes` 预编译为结构化匹配器（精确 host 集合 + 后缀通配 `*.example.com` + 可选端口与路径前缀/glob）；`methods` 转为位掩码或大写切片；`contentTypes` 转为小写前缀切片。
   - **关键优化**：在决定是否缓冲响应体之前，先基于响应头（host + path + method + status + `Content-Type` + `Content-Length`）执行 L1 匹配；**没有任何 `onResponse` 插件命中的响应继续走原有零拷贝流式转发路径**，大文件下载/视频流 0 内存膨胀、0 延迟增加。
3. **L2 — 惰性 Body 注入（按需拷贝）**
   - 传给 QuickJS 的 `req` / `resp` 对象中，`body` 与 `bodyBytes` 定义为 JS **getter**（通过 Rust 闭包捕获共享的 `Arc<[u8]>` 或延迟读取上下文）。
   - 若插件仅检查/修改 Header（例如注入 `X-Trace-Id` 或鉴权头）而未访问 `req.body`，Rust 永远不会将 Body 拷贝或 UTF-8 解码到 JS 堆中。
   - 对带 `Content-Encoding: gzip/deflate/br` 的响应，保留原始压缩字节，并在 `resp.body` / `resp.bodyBytes` 访问时按需解压（或提供 `resp.rawBodyBytes`）；若插件修改了响应体，则自动移除冲突的 `Content-Encoding` 并更新 `Content-Length`（默认开启 `autoContentLength`）。
4. **L3 — 预编译字节码 + 多核无锁 VM 池 + 严格熔断**
   - 插件加载时在独立编译上下文将 JS 源码编译为 QuickJS 字节码（`Vec<u8>`），同时提取并校验 `manifest`、探测是否导出 `onRequest` / `onResponse` / `onAction`。
   - 运行时维护固定大小的多核 Worker 池（`worker_count = available_parallelism().clamp(2, 8)`，通过 `crossbeam-channel` 分发）。每个 Worker 拥有独立的线程局部 `rquickjs::Runtime` + `Context`，按快照版本号懒加载并缓存各插件模块实例——**多条并发代理连接在多核并行执行插件，无全局互斥锁**。
   - 每个 `Runtime` 配置：
     - 内存硬上限：`32 MiB`（`rt.set_memory_limit(32 * 1024 * 1024)`）
     - 最大调用栈：`512 KiB`（`rt.set_max_stack_size(512 * 1024)`）
     - 中断熔断器：`rt.set_interrupt_handler(...)` 检查 `Instant::now() > deadline`（Proxy Hook 默认 `200ms`，右键 Action 默认 `5000ms`）。超时或抛异常时自动记录到插件日志并**按原报文安全放行（fail-open）**，绝不让单个坏插件阻断抓包或拖垮进程；若 Worker 触发 OOM 异常则自动重建该 Worker。

### 5.3 插件发现、优先级与热重载

- **发现路径**：
  1. 全局目录：`dirs::home_dir().join(".floatsuite/plugins")`（若不存在按需创建）
  2. 项目目录：`<workspace_root>/.floatsuite/plugins`（打开工作区时自动确保目录存在；支持左侧 `.floatsuite` 树直接展示）
- **冲突处理**：若全局与项目目录存在同名 `manifest.id`，**项目级插件覆盖全局插件**（并在 Plugins Tab 标注来源为 `工作区` / `全局`）。
- **启用状态持久化**：在 `<workspace>/.floatsuite/config.toml` 增加 `disabled_plugins: Vec<String>`（`#[serde(default)]` 向后兼容旧配置文件）。全局与项目插件默认启用，用户可在 Plugins Tab 单独关闭。
- **热重载触发（无需引入重型常驻 OS 文件监听线程）**：
  - 在 FloatSuite 内保存位于 `.floatsuite/plugins/` 或 `~/.floatsuite/plugins/` 下的 `.js` 文件时立即触发后台重载；
  - 通过 Plugins Tab 的「导入 `.js` 插件」文件选择框、拖入 Plugins Tab、或在左侧目录树拖放文件到 `.floatsuite/plugins/` 目录节点时自动导入并重载（拖放到普通工作区根目录仍保持作为普通项目文件拷贝，不影响 JS/TS 项目开发）；
  - 窗口重新获得焦点时自动做一次轻量 `mtime` 指纹比对（仅扫描两个 `plugins/` 目录顶层 `.js` 元数据），若检测到外部编辑器/Finder 新增或修改了插件即自动后台热重载；同时 Plugins Tab 提供「重新加载」按钮随时手动触发；
  - 重载完成后通过 `Waker` 通知 UI 更新插件列表与右键菜单，同时原子切换 Proxy 的 `CompiledRegistry` 快照（正在执行的旧请求平滑跑完，新请求立即使用新版本）。

---

## 6. 数据模型与 UI 集成

### 6.1 History 标签与备注扩展（`floatsuite-core::storage`）

- 在 `history` 表增量增加两列（启动时检查 `PRAGMA table_info(history)`，缺列则执行 `ALTER TABLE history ADD COLUMN tags TEXT NOT NULL DEFAULT ''` 与 `note TEXT NOT NULL DEFAULT ''`，100% 兼容现有 `history.db`）。
- `HistorySummary` 与 `NewHistoryEntry` 增加 `tags: Vec<String>`（库内以逗号/JSON 紧凑存储）与 `note: String`。
- History 表格中若有 `tags`，在 Path 列旁或摘要头部以紧凑彩色 Badge 展示；支持在现有搜索框中按标签/备注关键词检索。

### 6.2 右键菜单集成（`floatsuite-app`）

- **History 行右键菜单**（[views/history.rs](file:///home/fb0sh/Projects/FloatSuite/crates/floatsuite-app/src/views/history.rs)）：
  - 在原有「发送到 Repeater / 复制为 curl / 复制 URL / 删除」下方加分隔线，动态列出所有已启用且 `targets` 包含 `"history"` 的插件动作（动作 ≤ 4 个时直接平铺，> 4 个时收进「插件处理」子组/紧凑列表）。
  - 点击后异步加载该行完整 `HistoryDetail`（若尚未加载）并在插件 Worker 池执行 `onAction("...", ctx)`。
- **Repeater 右键 / 工具栏动作**（[views/repeater.rs](file:///home/fb0sh/Projects/FloatSuite/crates/floatsuite-app/src/views/repeater.rs)）：
  - 在 Repeater 工具栏新增紧凑的「插件」下拉菜单（同时支持在请求/响应区右键触发），列出 `targets` 包含 `"repeater"` 的已启用插件动作。
  - 执行后若返回 `replaceRepeater`，直接安全更新当前 Repeater 的 target/head/body 并标记 `dirty`（对非内联大二进制体沿用现有安全保护）。
- **左侧文件树右键菜单**（[views/sidebar.rs](file:///home/fb0sh/Projects/FloatSuite/crates/floatsuite-app/src/views/sidebar.rs)）：
  - 若存在 `targets` 包含 `"file"` 的已启用插件动作，在文件右键菜单追加对应项。

### 6.3 Plugins 管理标签页（`TabKind::Plugins`）

遵循 FloatSuite Winc 极简卡片风格（零厚重装饰）：
- **入口**：左侧 `Modules` 面板新增 `Plugins (N)` 按钮，顶部 `+` 新建标签页菜单新增「打开 Plugins」。
- **布局**：
  - 顶部工具栏：「新建插件（选择模板）」「导入 `.js` 插件」「重新加载」+ 汇总计数（已启用 / 总数 / 命中次数）。
  - 主体左右（或上下）分栏：
    - 列表区：每行展示插件名、`id`、来源徽章（`工作区` / `全局`）、Scope 摘要、Hooks（`Req`/`Resp`/`Act`）标记、命中次数/平均耗时（µs）、启停 Switch、快捷「编辑源码」按钮。
    - 详情与日志区：展示选中插件的 Manifest 详情、加载错误告警（若有语法错误则高亮显示行号与原因，不隐藏故障插件）以及最近 200 条 `fs.log` 实时日志和「清空日志」按钮。
- **开箱示例模板**（通过「新建插件」按需写入 `.floatsuite/plugins/`，不强制污染空白工作区）：
  1. **流量自动签名 / 加 Header 示例**（`onRequest`）
  2. **敏感信息被动检测与右键解码示例**（`onResponse` + `onAction`）

---

## 7. 安全与错误处理

- **沙箱边界**：QuickJS 上下文不暴露 `std::fs`、网络 socket、环境变量或子进程能力；仅暴露白名单 `fs.crypto / fs.encoding / fs.compress / fs.log`。
- **路径穿越与沙箱写入防护**：
  - 插件 `ActionResult.saveFile.relativePath` 必须通过严格工作区沙箱校验：拒绝绝对路径与 `..` 逃逸、对最近已存在父目录执行 `canonicalize()` 防止 symlink 逃逸，并**显式禁止写入 `.floatsuite/` 下的任何路径**（防止插件自我篡改 `.floatsuite/plugins/*.js`、修改 `config.toml` 或破坏 `history.db` / CA 私钥）。
  - 同名文件冲突默认 `overwrite: false`（自动按 `name-2.ext` 规则去重，避免误覆盖用户源码）；仅当插件显式传入 `overwrite: true` 时执行原子覆盖写入。
- **熔断与降级**：
  - 单个插件语法错误/加载失败 -> 标记为 `Error` 状态并展示在 Plugins Tab，其余插件正常工作。
  - Proxy Hook 超时（>200ms）或抛出异常 -> 记录错误日志，跳过该插件继续执行后续链或原样放行，绝不挂起客户端连接。
  - 链式修改保护：多个 `onRequest` / `onResponse` 插件按 `priority` 升序依次串联，前一个插件若返回 `drop: true` 则立即终止后续链并丢弃请求。

---

## 8. 留给实现者决定的细节（Left to the Builder）

- Rust 原生密码学依赖选型（优先纯 Rust、无 OpenSSL 系统依赖的轻量 crate，如 `md-5`、`sha1`、`sha2`、`hmac`、`aes`、`cbc`、`ecb`、`aes-gcm`、`hex`，与现有 `ring`/`base64`/`flate2` 协调避免重复引入）。
- `rquickjs` 版本锁定（当前 crates.io 最新 `0.15.x`，默认启用预生成绑定确保 Linux x86_64 与 macOS aarch64/x86_64 零 LLVM/clang 依赖编译）。
- 精确的线程间消息结构体与内部模块拆分（`crates/floatsuite-plugin/src/{lib,runtime,quickjs,host_api,scope,manager,pool}.rs`）。
- 覆盖以下核心路径的单元测试、集成测试与 `cpui-test::Harness` 行为测试：
  - QuickJS 引擎：预过滤命中/未命中、惰性 Body 未访问不触发解码、加解密/编解码正确性、死循环超时强杀与恢复、并发多线程压力测试；
  - Proxy 端到端：`onRequest` 改 Header/Body 与丢弃、`onResponse` 改响应体与写入 `tags`/`note`、未命中插件的 >10 MiB 流式响应零拷贝透传；
  - UI 交互：Plugins Tab 启停与热重载、History/Repeater 右键执行插件动作（复制、写回 Repeater、新建 Repeater 标签页、安全保存文件）。
