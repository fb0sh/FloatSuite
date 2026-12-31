# FloatSuite Plugin Registry & Store Design

Date: 2026-12-31
Status: Approved

## 1. Intent & Goals

Build a decentralized **1-repo = 1-plugin** ecosystem for FloatSuite backed by a clean orphan `registry` branch on `fb0sh/FloatSuite` and an integrated Winc-style **Plugin Store** tab inside the desktop app.

### Goals
- **One GitHub repo = one plugin**: authors develop and version plugins in their own GitHub repositories (with `package.json` + entry JS at repo root, or optional `subdir`), and register/update them via a single JSON manifest PR to the `registry` branch.
- **Strict, shared validity verification**: PR CI and the desktop installer execute the **same Rust verification core** in `floatsuite-plugin`, combining archive hygiene, manifest/version parity, deterministic content SHA-256, capability inspection, and a live headless QuickJS-NG sandbox dry-run (`check_plugin_source`).
- **Immutable pinning**: registry entries lock an exact 40-char Git commit SHA and verified content SHA-256 so plugins cannot be silently swapped after review.
- **Seamless desktop experience**: inside `TabKind::Plugins`, users switch between `已安装` and `插件商店` to search, filter, inspect capabilities, 1-click install / update / uninstall to `~/.floatsuite/plugins/<id>.plugin/`, or manually install any GitHub repo URL (`owner/repo[@ref]`) after mandatory local sandbox verification.
- **Zero external `git` dependency**: downloads pinned GitHub tarballs (`codeload.github.com/<owner>/<repo>/tar.gz/<ref>`) over FloatSuite's existing `tokio-rustls` HTTPS stack (honoring configured upstream proxies), streaming with strict size & entry caps.
- **Preserve Workspace Trust**: installed plugins land in `~/.floatsuite/plugins/` and follow FloatSuite's existing global-catalog & explicit opt-in symlink model; untrusted workspaces never auto-execute newly installed plugins.

### Non-Goals
- Hosting third-party plugin source code directly on `main` or inside `registry`.
- Splitting the 4 existing built-in plugins (`codec`, `framework-fingerprint`, `vuln-scan`, `js-backend-mapper`) out of the installer bundle in this phase.
- Running arbitrary npm install / build steps during plugin installation (plugins must ship pure QuickJS-NG ESM + optional vendored pure-JS deps ready to execute).

## 2. Architecture

### 2.1 Orphan `registry` Branch Layout
```text
registry (orphan branch)
├── README.md                              # Registry overview & submission quickstart
├── SCHEMA.md                              # Entry & index JSON schema + validation rules
├── index.json                             # Auto-generated aggregated catalog fetched by FloatSuite
├── plugins/
│   └── .gitkeep                           # One <id>.json per registered plugin
└── .github/
    ├── pull_request_template.md           # Contributor checklist
    └── workflows/
        └── verify-registry.yml            # PR verifier (downloads & runs floatsuite-plugin-verify) + index builder
```

#### Per-plugin registration entry (`plugins/<id>.json`)
```json
{
  "id": "example-scanner",
  "repo": "owner/floatsuite-example-scanner",
  "commit": "0123456789abcdef0123456789abcdef01234567",
  "version": "1.0.0",
  "displayName": "Example Scanner",
  "description": "Short summary of what the plugin does.",
  "author": "owner",
  "homepage": "https://github.com/owner/floatsuite-example-scanner",
  "license": "MIT",
  "categories": ["security", "recon"],
  "minSdkVersion": "2.8",
  "subdir": ""
}
```

#### Aggregated catalog (`index.json`)
```json
{
  "schemaVersion": 1,
  "generatedAt": "2026-12-31T00:00:00Z",
  "plugins": [
    {
      "id": "example-scanner",
      "repo": "owner/floatsuite-example-scanner",
      "commit": "0123456789abcdef0123456789abcdef01234567",
      "version": "1.0.0",
      "displayName": "Example Scanner",
      "description": "Short summary of what the plugin does.",
      "author": "owner",
      "homepage": "https://github.com/owner/floatsuite-example-scanner",
      "license": "MIT",
      "categories": ["security", "recon"],
      "minSdkVersion": "2.8",
      "subdir": "",
      "sha256": "<deterministic-dir-sha256>",
      "capabilities": ["ui", "http", "sqlite"],
      "verifiedAt": "2026-12-31T00:00:00Z"
    }
  ]
}
```

### 2.2 Shared Verification Core (`crates/floatsuite-plugin/src/registry.rs` + `bin/floatsuite-plugin-verify.rs`)

1. **Metadata & ID validation**: `id` matches `^[a-z0-9][a-z0-9_-]{1,63}$`, `repo` matches `^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$`, `commit` is 40 lowercase hex chars (for registry entries), `subdir` has no `..` or absolute prefix.
2. **Safe Tarball Extraction** (pure Rust gzip + USTAR/PAX tar reader, zero external binary):
   - Strips GitHub top-level archive folder (`<repo>-<ref>/`) and optional `subdir`.
   - Rejects symlinks, hardlinks, device/FIFO entries, absolute paths, `..` traversal.
   - Caps file count (`<= 256`), single file size (`<= 4 MiB`), and total unpacked bytes (`<= 10 MiB`).
   - Rejects disallowed native/shell executables (`.exe`, `.dll`, `.so`, `.dylib`, `.bat`, `.cmd`, `.ps1`, `.sh`, `.bin`, `.com`, `.msi`, `.app`).
3. **Package / Manifest Parity**:
   - Reads `package.json` (required for registry/repo plugins) and verifies entry file exists (`main` or `index.js`).
   - Verifies resolved plugin `id` and `version` match the registry submission (when verifying against a registry entry).
4. **Live QuickJS-NG Sandbox Verification**:
   - Calls `verify::check_plugin_source` against the extracted directory with empty render + page remount check (`test_page_mount = true`).
   - Fails if `compile_error.is_some()`, `render_error.is_some()`, `!render_ok`, or any fatal error log / invalid UI schema occurs.
5. **Deterministic Content Hash & Capabilities**:
   - Computes SHA-256 over sorted `(relative_unix_path, file_len, file_bytes)` (ignoring `.floatsuite-source.json` and `.git/`).
   - Extracts capability badges (`ui`, `proxy`, `actions`, `http`, `ai`, `browser`, `sqlite`, `workspace`) from manifest + AST/source scan.

### 2.3 Desktop Client Store (`floatsuite-core` / `floatsuite-app`)

- **Configuration (`~/.floatsuite/config/plugins.toml`)**:
  - New `registry_url` setting defaulting to `https://raw.githubusercontent.com/fb0sh/FloatSuite/registry/index.json` (editable in Settings / `plugins.toml` for mirrors or private enterprise registries).
  - Local cache at `~/.floatsuite/cache/registry-index.json` for instant display and offline resilience.
- **Provenance sidecar (`~/.floatsuite/plugins/<id>.plugin/.floatsuite-source.json`)**:
  - Records `source` (`registry` | `github`), `repo`, `commit`, `version`, `sha256`, `installed_at`, `subdir`, `homepage`.
  - Enables accurate `已安装` / `可更新` / `卸载` state detection without touching built-in plugins.
- **Atomic Install / Update / Uninstall**:
  - Download tarball via FloatSuite's HTTPS client (supports redirects `301/302/307/308` & configured upstream proxy).
  - Extract into a temp sibling dir under `~/.floatsuite/plugins/.staging-<id>-<ts>/`.
  - Verify `sha256` (if registry entry specifies one) + run `verify_extracted_plugin_dir` (QuickJS-NG sandbox).
  - Write `.floatsuite-source.json`.
  - Atomically swap into `~/.floatsuite/plugins/<id>.plugin/` (backing up previous version during update and rolling back on error).
  - Refresh global plugin catalog and live plugin runtime cleanly.
- **UI (`crates/floatsuite-app/src/views/plugins.rs`)**:
  - Segmented switcher in toolbar: `已安装` | `插件商店` (plus badge when updates are available).
  - Store view follows Winc no-gray-bar rules: search input, category pills, refresh button, `从 GitHub 安装` button (opens modal accepting `https://github.com/owner/repo` or `owner/repo@ref`), clean plugin cards with verified badge, version/author, capability pills, and `安装` / `更新` / `已安装` / `卸载` + `启用到工作区` actions.
  - Shows live verification/install progress and detailed failure diagnostics if a repo fails QuickJS-NG sandbox checks.
