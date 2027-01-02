<p align="center">
  <img src="./assets/branding/floatsuite.svg" alt="FloatSuite" width="128" />
</p>

<h1 align="center">FloatSuite</h1>

<p align="center">
  A lighter, faster, browser-native HTTP/HTTPS debugging &amp; security IDE.
</p>

<p align="center">
  <a href="./README.md">简体中文</a> | English
</p>

<p align="center">
  <a href="https://github.com/fb0sh/FloatSuite/releases"><img alt="Release" src="https://img.shields.io/github/v/release/fb0sh/FloatSuite?include_prereleases&amp;label=Release&amp;color=blue" /></a>
  <a href="https://github.com/DEEIX-AI/cpui"><img alt="Built with CPUI" src="https://img.shields.io/badge/Built%20with-CPUI-6e40c9" /></a>
  <img alt="Rust" src="https://img.shields.io/badge/Rust-2024-b7410e" />
  <img alt="Platforms" src="https://img.shields.io/badge/Platforms-macOS%20%7C%20Linux%20%7C%20Windows-555" />
  <a href="#license"><img alt="License" src="https://img.shields.io/badge/License-GPL--3.0%20%7C%20Commercial-2ea44f" /></a>
</p>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./assets/screenshots/hero-dark.png" />
    <source media="(prefers-color-scheme: light)" srcset="./assets/screenshots/hero-light.png" />
    <img src="./assets/screenshots/hero-light.png" alt="FloatSuite Workbench — History, Request/Response Inspector & AI Agent" width="100%" />
  </picture>
</p>

## Overview

FloatSuite is a desktop HTTP/HTTPS interception, replay, and browser-assisted debugging IDE written in Rust with [CPUI](https://github.com/DEEIX-AI/cpui) (`0.4.3`), inspired by the clean, distraction-free workbench of [Winc](https://github.com/DEEIX-AI/winc).

Open any local folder as a project workspace. Traffic captures, interception queues, `.http` requests, browser console hooks, QuickJS plugins, SQLite datasets, AI sessions, and site assets all live cleanly under `<workspace>/.floatsuite/` (with global configs, docs, and shared plugins under `~/.floatsuite/`), managed as first-class tabs in a single native window.

| Path | Role |
| --- | --- |
| `.floatsuite/stream.proxy` | Real-time MITM proxy listener and request/response interception queue |
| `.floatsuite/history.flow` | SQLite WAL traffic capture history with full-text search |
| `.floatsuite/console.browser` | Out-of-band CDP Browser Console, pre-sign hooks, and Browser Tunnel config |
| `.floatsuite/requests/*.http` | Plain-text Repeater & Fuzzer requests (live SSE streaming; lossless Base64 for binary bodies) |
| `.floatsuite/requests/*.ws` | Plain-text WebSocket replay files (handshake headers, saved frames, live bidirectional client) |
| `.floatsuite/site/` | Auto-populated Site Map organized by host and path |
| `.floatsuite/plugins/*.plugin/` | Workspace QuickJS-NG plugin packages |
| `.floatsuite/data/<plugin-id>/` | Per-plugin isolated data directory and SQLite databases |
| `.floatsuite/chat/*.chat` | Local persistent AI Agent conversation sessions (JSONL) |

## Features

| Area | Capabilities |
| --- | --- |
| Proxy | Local HTTP/HTTPS MITM with auto-generated Root CA (one-click PEM/DER export) and LRU-cached dynamic leaf certificates; bidirectional HTTP & **frame-level WebSocket intercept** (modify/forward/drop), **zero-buffer SSE live passthrough**, Match & Replace, HTTP/SOCKS5 upstream & downstream proxies, TLS pass-through, custom host overrides, streaming passthrough for payloads over `10 MiB`, and transparent `101` upgrade tunnels |
| History | SQLite WAL capture store, virtualized high-throughput table, async indexed filtering, full-text search across decompressed payloads, **SSE event inspector** and **WebSocket frame history** (filter by direction/opcode/keyword), Site Map tree, multi-select actions, and one-click send to Repeater, WS Repeater, Diff, AI, or plugins |
| Repeater & Fuzzer | Plain-text `.http` editing with Raw / Pretty / Hex and on-demand **live SSE event stream / AI aggregated views** plus response history stepping; switch per-request between native HTTP, Browser Fetch, and Browser XHR; companion `.ws` **interactive WebSocket Repeater**; multi-threaded Fuzzer (`Sniper`, `Battering Ram`, `Pitchfork`, `Cluster Bomb`) supporting native concurrency, browser `Fetch`/`XHR`, and CDP DOM-XSS probing |
| Browser Console | Out-of-band Chrome DevTools Protocol (CDP) control over local Chrome / Edge / Brave or on-demand headless Moli — zero page injection, zero in-page WebSocket, zero CSP rewriting; Console mode (DevTools-style live V8 completion, collapsible object tree, history) and Split mode (Winc JS editor + Output/History + workspace pre-sign hooks) |
| Browser Tunnel | Dedicated local proxy (`127.0.0.1:8081`) or main-proxy header trigger (`X-FloatSuite-Browser: fetch\|xhr`) that relays external `curl`, Python, or CLI HTTP/HTTPS traffic directly through the real browser's `window.fetch` / `XMLHttpRequest` with live cookies, TLS fingerprint, and optional pre-sign hooks |
| AI Agent | OpenAI / Anthropic / DeepSeek compatible assistant (auto-matching the user's language) with `models.dev` + offline fallback model recognition & parameter autofill, streaming reasoning strip, calibrated `tok/s` and prompt-cache hit-rate stats, **Pi-aligned auto context compaction** (inline muted tool-step animation & iterative summary), and **`/btw` floating modal side-questions** (zero history pollution); 22 built-in tools (workspace read/edit/write, cross-platform `run_shell` with `$FLOATSUITE_BIN`, traffic search, Repeater/Fuzzer/Proxy/Browser Console control, `check_plugin` with `test_script`), Skills, `AGENTS.md`, and stdio / Streamable HTTP MCP servers |
| Plugins | Embedded QuickJS-NG runtime (zero Node.js dependency) with `onRequest`, `onResponse`, `onWsMessage`, `onAction`, background tasks & lifecycle hooks, declarative native UI (`ui.table`, `ui.drawer`, `ui.dialog`, `ui.split`, forms), workspace-isolated `floatsuite.data` & cross-workspace persistent `floatsuite.home` (both with native SQLite), `crypto` (AES/RSA/SM2·3·4/TOTP) / `http` (with SSE) / `ws` / `archive` / `dialog` / `diff` / `browser` / `ai` / `Buffer` shims, plus intentionally open (use-with-caution, toggleable in Settings) `floatsuite.exec` / `shell` APIs; ships with 4 built-in plugins (`codec`, `framework-fingerprint`, `vuln-scan`, `js-backend-mapper`) |
| Editor & Preview | Borderless Winc code editor (multi-language syntax highlighting, find/replace, undo/redo), bidirectional visual/source `.toml` configuration editor, read-only SQLite browser (`TabKind::Database`), and rich previews (images, CSV, Markdown, binary hex) |
| Terminal | Integrated `portable-pty` + `vt100` terminal available both as a collapsible bottom dock and as first-class main tabs, with multi-tab support, maximize/promote, and keybinding arbitration |
| Self-Update & UI | Winc-inspired light and dark themes, flat tab bar with drag-reordering and pinning, collapsible `6px` invisible splitters, dual keymap presets (VS Code & IntelliJ IDEA); built-in **cross-platform in-app self-updater** (automatic & manual GitHub Releases check, 302 rate-limit fallback, `Range` resumable download, optional mirror & proxy, strict `SHA256SUMS.txt` verification, atomic in-place swap) and About & Updates page |

### Browser Console & Browser Tunnel

Modern web targets frequently guard APIs with dynamic front-end signatures, complex session cookies, TLS/browser fingerprints, or wrapped `fetch` / `XMLHttpRequest` interceptors. Injecting scripts into the page, opening an in-page WebSocket RPC, or stripping CSP headers breaks page integrity and is easily detected.

FloatSuite operates **strictly out-of-band over CDP**: it attaches to a real Chrome/Edge/Brave instance (or an on-demand headless Moli engine) without modifying HTML, JS, or response headers. Repeater, Fuzzer, Proxy, plugins, AI tools, and external CLI tools can all execute in the target tab's real page context, routed automatically by `Origin`.

<p align="center">
  <img src="./assets/screenshots/browser-console-stream.png" alt="Browser Console — Chrome DevTools Stream, Multi-Source Execution & Live V8 Autocomplete" width="100%" />
</p>

| Browser Tunnel Popover & Pre-Sign Hook | Split Mode: Winc JS Editor + DevTools Tree |
| --- | --- |
| ![Browser Tunnel Popover & Workspace Pre-Sign Hook](./assets/screenshots/browser-tunnel.png) | ![Browser Console Split Mode — JS Editor & DevTools Tree](./assets/screenshots/browser-console.png) |

```text
  curl / Python / external tools
        │  HTTP/HTTPS Proxy (127.0.0.1:8081)
        │  or main proxy :8080 + X-FloatSuite-Browser: fetch|xhr
        ▼
  FloatSuite Browser Tunnel (local MITM, strips trigger header, no direct upstream TCP)
        │  Out-of-Band CDP Runtime.evaluate (zero page injection / zero CSP changes)
        │  Auto-matches logged-in same-origin tab + optional workspace pre-sign JS hook
        ▼
  Real Browser Page Context (window.fetch / XMLHttpRequest + real cookies & TLS fingerprint)
        │  Routes out via main proxy 127.0.0.1:8080 (recorded in history.flow / interceptable)
        ▼
  Target Web Service ──▶ decompressed real response returned to caller
```

To use Browser Tunnel:

1. Open `console.browser` in the sidebar, click **Launch Browser** (or attach to an existing CDP port), and sign in to your target site normally.
2. Open **Tunnel ▾** in the toolbar and click **Start Tunnel** (defaults to `127.0.0.1:8081`; switch between `Fetch` and `XHR` or toggle the workspace pre-sign hook at any time).
3. Send requests from any external tool through the tunnel:

```bash
# Option A: dedicated tunnel port (zero code changes, supports HTTP & HTTPS)
curl -k -x http://127.0.0.1:8081 https://target.example.com/api/user/profile

# Option B: main proxy :8080 with per-request trigger header (fetch | xhr)
curl -k -x http://127.0.0.1:8080 \
  -H "X-FloatSuite-Browser: xhr" \
  https://target.example.com/api/user/profile
```

Every relayed request is logged live inside `console.browser` with one-click detail inspection, reproducible JS export, and jump-to-`history.flow`.

### Requests: Repeater & Concurrent Fuzzer (`.http`)

All replay and fuzzing requests are stored as readable, version-controllable plain-text `.http` files under `.floatsuite/requests/` (binary bodies are preserved losslessly via `# @body-encoding base64`):

- **Three Transports on Demand**: Switch per request between **Native Rust HTTP**, **Browser Fetch**, and **Browser XHR** with automatic same-origin browser tab matching and optional workspace pre-sign JS hooks.
- **Integrated Multi-Threaded Fuzzer**: Flip any `.http` tab directly into `Fuzzer` mode with `§payload§` auto-markers, `Sniper` / `Battering Ram` / `Pitchfork` / `Cluster Bomb` attack modes, **AI payload generation**, status & Grep anomaly filtering, and Browser `Fetch`/`XHR` + CDP DOM-XSS probing.

<p align="center">
  <img src="./assets/screenshots/repeater-transport.png" alt="Repeater — Native / Browser Fetch / Browser XHR Transport & Same-Origin Tab Switcher" width="100%" />
</p>

| Fuzzer Template Markers (`§payload§`) & Payloads | Fuzzer Results, Grep & Anomaly Filtering |
| --- | --- |
| ![Fuzzer Config — Payload Markers, Attack Modes & AI Wordlist](./assets/screenshots/fuzzer-config.png) | ![Fuzzer Results — Concurrent Browser XHR Fuzzing & Anomaly Filtering](./assets/screenshots/fuzzer.png) |

### Native SSE Streaming & Burp-Style WebSocket Suite

Built for streaming LLM/SSE endpoints (`text/event-stream`) and real-time WebSocket workflows, FloatSuite brings **proxy interception, SQLite frame history, and interactive replay** into the same file-first workspace:

- **Native SSE Streaming**: Proxy forwards SSE chunks immediately with zero buffering even while capturing or intercepting; Repeater reveals an on-demand `SSE` tab only when a response streams SSE, offering per-event timelines, filters, and an **aggregated view** that reconstructs streamed LLM content and reasoning.
- **Burp-Style WebSocket Suite**: Intercept, edit, forward, or drop live `ws://` / `wss://` frames in Proxy, query persisted `WS Frame History` in SQLite (by direction, opcode, session, or keyword), and interact directly with live sockets via plain-text `.floatsuite/requests/*.ws` files.

<p align="center">
  <img src="./assets/screenshots/sse-live-streaming.png" alt="SSE Live Streaming — Real-Time Event Stream & Token Arrival in Repeater" width="100%" />
</p>

| SSE Per-Event Timeline & Filters | SSE Aggregated Stream Output |
| --- | --- |
| ![SSE Repeater Events — Per-Event Stream & Filters](./assets/screenshots/sse-repeater-events.png) | ![SSE Aggregated View — Reconstructed Stream Output](./assets/screenshots/sse-repeater-aggregated.png) |
| **Proxy WebSocket Frame Intercept (Modify / Forward / Drop)** | **WebSocket Frame History (Direction / Opcode / Search)** |
| ![Proxy WebSocket Intercept — Frame-Level Modify & Drop](./assets/screenshots/proxy-ws-intercept.png) | ![WebSocket Frame History — Indexed Search & Inspection](./assets/screenshots/ws-history.png) |

<p align="center">
  <img src="./assets/screenshots/ws-repeater.png" alt="WebSocket Repeater (.ws) — Interactive Bidirectional Frame Client" width="100%" />
</p>

### Built-in Plugins

Four flagship QuickJS-NG plugins are bundled out of the box (extracted automatically to `~/.floatsuite/plugins/`):

- **`js-backend-mapper`**: AI-assisted JavaScript asset crawler and backend API endpoint mapper with live trace, auth classification, and Markdown report export.
- **`framework-fingerprint`**: Passive and active web framework / middleware fingerprinting with SQLite persistence, evidence drawers, and AI review.
- **`vuln-scan`**: Configurable passive & active security scanner with isolated finding storage, severity filters, and detail drawers.
- **`codec`**: Multi-stage encoding/decoding workbench (URL, Base64, Hex, Unicode, HTML, JWT, Hash, Gzip) with pipeline chaining and auto-detect.

<p align="center">
  <img src="./assets/screenshots/plugin-js-mapper.png" alt="JS Backend Mapper — AI-Assisted JavaScript Asset & API Endpoint Mapping" width="100%" />
</p>

| Framework Fingerprint (Evidence Drawer & AI Review) | Codec Workbench (QuickJS-NG Native UI) |
| --- | --- |
| ![Framework Fingerprint — Active/Passive Detection & Detail Drawer](./assets/screenshots/plugin-fingerprint.png) | ![Codec Workbench — QuickJS-NG Declarative Native UI](./assets/screenshots/plugins-ui.png) |

### Plugin Development & Registry Store (QuickJS-NG SDK v2.8)

FloatSuite embeds QuickJS-NG with **zero Node.js or bundler dependency**. Every plugin is a self-contained ESM directory (`package.json` + `index.js` + optional `lib/`). You can also use FloatSuite's built-in AI Agent (preloaded with `plugin-dev` & `plugin-ui-design` skills and `check_plugin`) to scaffold, iterate, and self-verify plugins directly inside the IDE.

**Minimal plugin layout:**

```text
my-plugin/
├── package.json       # Metadata (name, version, main, floatsuite manifest config)
├── index.js           # ESM entry exporting manifest, hooks, and declarative render(ctx)
└── lib/               # Optional relative ESM modules and JSON assets
```

**Minimal runnable example (`index.js`):**

```js
export const manifest = {
  id: "jwt-inspector",
  name: "JWT Inspector",
  version: "1.0.0",
  scopes: ["*"],
};

export function onResponse(req, res) {
  if (res.headers["set-cookie"]?.includes("eyJ")) {
    return { tags: ["jwt"], note: "Set-Cookie contains a JWT token" };
  }
  return null;
}

export function render(ctx) {
  const ui = floatsuite.ui;
  return ui.page("JWT Inspector", [
    ui.text("Passively flags JWT tokens in responses and inspects claims natively."),
  ]);
}
```

- **Native Host APIs**: Export `onRequest`, `onResponse`, `onWsMessage`, `onAction` (context menu), `onTask` (background workers), `onEvent`, `render(ctx)` (native declarative Winc UI), and lifecycle hooks (`onWorkspaceOpen`, `onProxyState`, `onTick`) with Rust-accelerated `floatsuite.data` (workspace-scoped files & SQLite), `floatsuite.home` (cross-workspace persistent plugin home dir `~/.floatsuite/plugin-home/<id>/`), `floatsuite.http` (including SSE `stream`), `floatsuite.ws`, `floatsuite.browser` (CDP), `floatsuite.ai`, `floatsuite.crypto` (AES/RSA/SM2·SM3·SM4/DES·3DES/TOTP), `floatsuite.archive`, `floatsuite.dialog`, `floatsuite.diff`, `floatsuite.workspace`, built-in `globalThis.Buffer` + `node:buffer`/`node:path`/`node:url` shims, and intentionally open (marked *use with caution*, toggleable via `runtime.allow_exec`, flagged in Plugin Store) `floatsuite.exec` / `floatsuite.shell`. Full SDK & UI guides sync automatically to `~/.floatsuite/docs/PLUGIN_SDK.md` and `PLUGIN_UI_DESIGN.md`.
- **Plugin Store (1 Repo = 1 Plugin · [`registry`](https://github.com/fb0sh/FloatSuite/tree/registry) branch)**:
  - Open `Plugins` → **Plugin Store** in FloatSuite to browse, search, install, update, or uninstall verified community plugins — or click **Install from GitHub** with any `owner/repo[@ref]` URL.
  - Both PR CI and the desktop installer share the same **5-layer verifier** (pinned 40-char commit SHA, archive security limits, manifest parity, deterministic content `sha256`, and live QuickJS-NG sandbox compilation + `render(ctx)` check).
  - Developers and external AI agents can run **zero-window plugin CLI** commands directly from the `floatsuite` binary for sandbox verification, external JS test scripts, and headless UI screenshots (auto-discovered via `$FLOATSUITE_BIN`, `PATH`, or `~/.floatsuite/runtime.json`):

```bash
# 1. Verify a plugin directory (.plugin/ or plain Git repo) in an isolated QuickJS-NG sandbox
floatsuite plugin check /path/to/your-plugin --json

# 2. Run external ESM test JS with full floatsuite.* SDK, "floatsuite:plugin", and assert.*
floatsuite plugin run ./test/smoke.js --plugin /path/to/your-plugin --scenario ./test/scenario.json --json

# 3. Render a real headless CPU PNG screenshot of the plugin UI (no display server required)
floatsuite plugin screenshot /path/to/your-plugin --out ./preview.png --theme light --json
```

  - Before opening a `plugins/<id>.json` PR against the [`registry`](https://github.com/fb0sh/FloatSuite/tree/registry) branch, you can also run the 5-layer store verifier:

```bash
cargo run -p floatsuite-plugin --bin floatsuite-plugin-verify -- verify-dir /path/to/your-plugin
```

### More Screenshots

| Proxy Intercept Queue (`stream.proxy`) | Code Editor & Floating Terminal |
| --- | --- |
| ![Proxy Intercept Queue](./assets/screenshots/proxy-intercept.png) | ![Code Editor & Floating Terminal](./assets/screenshots/terminal-editor.png) |
| **Unified Visual `.toml` Settings** | **Read-Only SQLite Viewer (`mapper.db`)** |
| ![Unified Visual Settings](./assets/screenshots/settings.png) | ![Read-Only SQLite Viewer](./assets/screenshots/sqlite-viewer.png) |

### Keyboard Shortcuts

FloatSuite supports both **VS Code** (default) and **IntelliJ IDEA (Winc)** keymap presets in Settings (`~/.floatsuite/config/workbench.toml`). Defaults (`Mod` = `⌘` on macOS, `Ctrl` on Linux/Windows):

| Shortcut | Action |
| --- | --- |
| `Mod + O` | Open workspace folder |
| `Mod + B` | Toggle left sidebar |
| `Mod + R` | Toggle right AI Agent panel |
| ``Ctrl + ` `` / `Mod + J` | Toggle bottom terminal dock |
| `Mod + N` | New Repeater (`.http`) request |
| `Mod + Shift + T` | New terminal tab |
| `Mod + Shift + I` | Toggle Proxy Intercept |
| `Mod + Enter` | Send active Repeater request / run Browser Console script |
| `Mod + F` / `Mod + H` | Find / replace in editor or console |
| `Mod + S` | Save current file (configs hot-reload automatically) |
| `Mod + W` | Close active unpinned tab |

## Platforms

| Platform | Requirements | Package |
| --- | --- | --- |
| macOS | macOS 13 or later, Apple silicon (`aarch64`) or Intel (`x86_64`) | `tar.gz` (`FloatSuite.app` + `floatsuite` CLI) |
| Linux | `x86_64`, X11 or Wayland | `tar.gz` (`floatsuite` + `.desktop` & hicolor icons) |
| Windows | Windows 10 or later, `x86_64` | Portable `zip` (`floatsuite.exe`) |

Prebuilt releases are published on [GitHub Releases](https://github.com/fb0sh/FloatSuite/releases).

- **macOS**: Move `FloatSuite.app` to `/Applications`. The `floatsuite` binary at the archive root stays usable from the command line.
- **Windows**: Extract and run `floatsuite.exe` directly.
- **Linux**: Run `./floatsuite` directly, or install the desktop entry and icons (ensure `~/.local/bin` is on your `PATH`):

```bash
install -Dm755 floatsuite ~/.local/bin/floatsuite
mkdir -p ~/.local/share
cp -R share/. ~/.local/share/
```

- **In-App Self-Updater**: Official builds automatically check, download, verify against canonical `SHA256SUMS.txt` in the background, and prompt **Restart to Update** in the status bar when ready (manual checks and notify-only mode are also available in **Settings → About & Updates**). Downloads support `Range` resume, automatic OS/env proxy fallback, optional HTTPS mirrors and dedicated update proxies, and atomic in-place replacement + relaunch on macOS, Linux, and Windows.

### Proxy & HTTPS Setup

1. Open a workspace folder and start the proxy in `stream.proxy` (default `127.0.0.1:8080`).
2. To inspect HTTPS traffic, click **CA 证书** in the bottom status bar to export and trust the local Root CA, or test immediately with `curl`:

```bash
export HTTP_PROXY=http://127.0.0.1:8080
export HTTPS_PROXY=http://127.0.0.1:8080
curl -k https://example.com
```

## Building from Source

Requires Rust `>= 1.89` (Rust 2024 edition; `.mise.toml` pins the local toolchain).

On Debian/Ubuntu Linux, install desktop development libraries first:

```bash
sudo apt-get install -y pkg-config libfontconfig1-dev libx11-dev \
  libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev libwayland-dev
```

Build and run:

```bash
cargo run -p floatsuite-app
cargo build --release -p floatsuite-app
```

## Development

```bash
cargo check --all-targets
cargo clippy --all-targets -- -D warnings
cargo test
```

All core HTTP/1.1, MITM proxy, Browser Tunnel, QuickJS-NG plugin, SQLite, PTY terminal, and `cpui-test::Harness` UI behavioral tests run completely headless without a display server.

The interface is written in Rust and rendered on the CPU by [CPUI](https://github.com/DEEIX-AI/cpui). The workspace is organized into five crates by responsibility:

| Crate | Responsibility |
| --- | --- |
| `floatsuite-core` | HTTP/1.1 codec, `.http` format, Fuzzer engine, CDP client, workspace & config store, SQLite, Root CA, and bundled plugin archive |
| `floatsuite-plugin` | Embedded QuickJS-NG engine, declarative UI schema, worker pools, and native host APIs (`fs.*`) |
| `floatsuite-proxy` | Async Tokio HTTP/HTTPS MITM proxy, bidirectional intercept queue, upstream/downstream routing, and Browser Tunnel relay |
| `floatsuite-terminal` | `portable-pty` session lifecycle and `vt100` terminal grid state |
| `floatsuite-app` | `cpui` desktop workbench, views, AI Agent & MCP toolchain, and `cpui-test::Harness` integration tests |

## Documentation & Links

- [Project Guidelines & Context Map (`AGENTS.md`)](AGENTS.md)
- [Architecture & Module Boundaries](.agents/ARCHITECTURE.md)
- [Brand Assets & Guidelines](assets/branding/BRAND.md)
- [CPUI Agent Handbook](docs/guides/cpui-agent-handbook.md)
- [CPUI Evaluation & Platform Notes](docs/research/cpui-evaluation.md)
- [CPUI](https://github.com/DEEIX-AI/cpui) · [Winc](https://github.com/DEEIX-AI/winc) · [Rust](https://www.rust-lang.org)

## License

FloatSuite is dual-licensed under **GPL-3.0 + Commercial License**:

- **Open Source License**: Licensed under the [GNU General Public License v3.0 (`GPL-3.0-only`)](./LICENSE), free for personal, security research, and open-source use/modification/redistribution under GPL-3.0 terms.
- **Commercial License**: For closed-source integration, OEM / white-label distribution, or any commercial use case that cannot comply with GPL-3.0 copyleft requirements, see [LICENSE-COMMERCIAL.md](./LICENSE-COMMERCIAL.md) and contact `fb0sh@outlook.com`.
