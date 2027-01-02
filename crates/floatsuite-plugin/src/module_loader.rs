//! Sandboxed ESM, JSON, and CommonJS module resolver & loader for `.plugin/` directory bundles.
//!
//! Enables plugins to split code into submodules (`./lib/probe.js`, `./rules.json`), customize
//! their entry point via `package.json` (`"module"` / `"main"`), and import pure-JS third-party
//! packages from `<name>.plugin/node_modules/` (supporting `package.json` `exports`, `module`,
//! `main`, scoped `@org/pkg` names, subpath imports, JSON modules, and CommonJS `require()`).
//!
//! Security & resource invariants:
//! - Every resolved module is canonicalized and strictly jailed inside the plugin's canonical
//!   `.plugin/` bundle root (no `..` traversal or external symlink escapes).
//! - Importing Node.js built-ins (`node:fs`, `node:net`, etc.) produces a clear error directing
//!   authors to `floatsuite.*` native APIs.
//! - Each module file is capped at 4 MiB and each context load is capped at 512 modules.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::{Ctx, Error, Function, Module, Object, Result, Value};

use crate::types::bundle_dir_for_path;

/// Maximum size of a single imported JS/JSON/CJS module file (4 MiB).
const MAX_MODULE_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum number of modules loaded into one QuickJS context before aborting.
const MAX_MODULES_PER_CONTEXT: usize = 512;

const NODE_BUILTIN_NAMES: &[&str] = &[
    "assert",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "domain",
    "events",
    "fs",
    "http",
    "http2",
    "https",
    "inspector",
    "module",
    "net",
    "os",
    "path",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "repl",
    "stream",
    "string_decoder",
    "sys",
    "timers",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
    "zlib",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolutionMode {
    EsmImport,
    CjsRequire,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModuleKind {
    Esm,
    Json,
    Cjs,
}

/// Shared mutable state connecting a QuickJS `Runtime`'s module loader with the active plugin
/// bundle being compiled or executed.
#[derive(Debug, Clone, Default)]
pub(crate) struct BundleModuleState {
    /// Canonical root of the `.plugin/` bundle currently being compiled/evaluated.
    active_bundle_root: Arc<Mutex<Option<PathBuf>>>,
    /// Optional virtual `"floatsuite:plugin"` entry target (only used in `run_plugin_script` sandbox).
    plugin_entry_alias: Arc<Mutex<Option<PathBuf>>>,
    /// Optional external test-script directory root (only used in `run_plugin_script` sandbox).
    script_root: Arc<Mutex<Option<PathBuf>>>,
    /// Number of modules loaded in the current `Context` (reset on `sync_generation`).
    loaded_count: Arc<AtomicUsize>,
}

impl BundleModuleState {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Sets the canonical `.plugin/` root while compiling/evaluating a plugin entry script.
    pub(crate) fn set_active_bundle(&self, bundle_dir: Option<&Path>) {
        let canon = bundle_dir.and_then(|d| fs::canonicalize(d).ok());
        *self
            .active_bundle_root
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = canon;
    }

    pub(crate) fn clear_active_bundle(&self) {
        *self
            .active_bundle_root
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(crate) fn set_plugin_entry_alias(&self, entry: Option<&Path>) {
        let canon = entry.and_then(|p| fs::canonicalize(p).ok());
        *self
            .plugin_entry_alias
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = canon;
    }

    pub(crate) fn set_script_root(&self, dir: Option<&Path>) {
        let canon = dir.and_then(|d| fs::canonicalize(d).ok());
        *self
            .script_root
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = canon;
    }

    pub(crate) fn plugin_entry_alias(&self) -> Option<PathBuf> {
        self.plugin_entry_alias
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn reset_loaded_count(&self) {
        self.loaded_count.store(0, Ordering::Relaxed);
    }

    fn bundle_root_for_base(&self, base: &str) -> Option<PathBuf> {
        let active = self
            .active_bundle_root
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let script_root = self
            .script_root
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if !base.is_empty() {
            let base_path = Path::new(base);
            if let Some(ref root) = active
                && base_path.starts_with(root)
            {
                return Some(root.clone());
            }
            if let Some(ref sroot) = script_root
                && (base_path.starts_with(sroot) || base == "@floatsuite-script")
            {
                return Some(sroot.clone());
            }
            if let Some(dir) = bundle_dir_for_path(base_path)
                && let Ok(canon) = fs::canonicalize(&dir)
            {
                return Some(canon);
            }
        }
        active.or(script_root)
    }

    fn count_module_load(&self, target: &Path) -> std::result::Result<(), String> {
        let prev = self.loaded_count.fetch_add(1, Ordering::Relaxed);
        if prev >= MAX_MODULES_PER_CONTEXT {
            return Err(format!(
                "module load limit exceeded (max {MAX_MODULES_PER_CONTEXT} modules per VM context) while loading '{}'",
                target.display()
            ));
        }
        Ok(())
    }
}

/// Computes the module name passed to `Module::declare` for a plugin entry script so relative
/// imports inside the entry resolve cleanly against the bundle directory on disk.
pub(crate) fn entry_module_name(
    entry_path: &Path,
    bundle_dir: Option<&Path>,
    fallback_id: &str,
) -> String {
    if let Ok(canon) = fs::canonicalize(entry_path) {
        return canon.to_string_lossy().into_owned();
    }
    if let Some(dir) = bundle_dir
        && let Ok(canon_dir) = fs::canonicalize(dir)
        && let Some(fname) = entry_path.file_name()
    {
        return canon_dir.join(fname).to_string_lossy().into_owned();
    }
    fallback_id.to_owned()
}

/// Custom `rquickjs` ESM module resolver strictly jailed to the enclosing `.plugin/` bundle.
pub(crate) struct BundleModuleResolver {
    state: BundleModuleState,
}

impl BundleModuleResolver {
    pub(crate) fn new(state: BundleModuleState) -> Self {
        Self { state }
    }
}

const VIRTUAL_SHIM_PREFIX: &str = "@floatsuite-shim/";

fn virtual_shim_id(spec: &str) -> Option<&'static str> {
    let bare = spec.trim().strip_prefix("node:").unwrap_or(spec.trim());
    match bare {
        "buffer" => Some("@floatsuite-shim/buffer"),
        "path" | "path/posix" => Some("@floatsuite-shim/path"),
        "url" => Some("@floatsuite-shim/url"),
        _ => None,
    }
}

fn virtual_shim_esm_source(id: &str) -> Option<&'static str> {
    match id {
        "@floatsuite-shim/buffer" => Some(
            r#"
export const Buffer = globalThis.Buffer;
export const kMaxLength = 0x7fffffff;
export const constants = { MAX_LENGTH: kMaxLength, MAX_STRING_LENGTH: 0x1fffffe8 };
export default { Buffer, kMaxLength, constants };
"#,
        ),
        "@floatsuite-shim/path" => Some(
            r#"
function normalizeArray(parts, allowAboveRoot) {
  const res = [];
  for (let i = 0; i < parts.length; i++) {
    const p = parts[i];
    if (!p || p === ".") continue;
    if (p === "..") {
      if (res.length && res[res.length - 1] !== "..") res.pop();
      else if (allowAboveRoot) res.push("..");
    } else {
      res.push(p);
    }
  }
  return res;
}
export const sep = "/";
export const delimiter = ":";
export function isAbsolute(p) { return typeof p === "string" && p.startsWith("/"); }
export function normalize(p) {
  if (!p) return ".";
  const s = String(p).replace(/\\/g, "/");
  const isAbs = s.startsWith("/");
  const trailing = s.endsWith("/") && s.length > 1;
  let out = normalizeArray(s.split("/"), !isAbs).join("/");
  if (!out && !isAbs) out = ".";
  if (out && trailing) out += "/";
  return (isAbs ? "/" : "") + out;
}
export function join(...segments) {
  const filtered = segments.filter((s) => typeof s === "string" && s.length > 0);
  if (!filtered.length) return ".";
  return normalize(filtered.join("/"));
}
export function resolve(...segments) {
  let resolved = "";
  let resolvedAbs = false;
  for (let i = segments.length - 1; i >= 0 && !resolvedAbs; i--) {
    const p = segments[i];
    if (typeof p !== "string" || !p) continue;
    resolved = p.replace(/\\/g, "/") + (resolved ? "/" + resolved : "");
    resolvedAbs = resolved.startsWith("/");
  }
  const out = normalizeArray(resolved.split("/"), !resolvedAbs).join("/");
  return (resolvedAbs ? "/" : "") + out || (resolvedAbs ? "/" : ".");
}
export function dirname(p) {
  const s = String(p || "").replace(/\\/g, "/");
  if (!s) return ".";
  let end = s.length;
  while (end > 1 && s[end - 1] === "/") end--;
  const idx = s.lastIndexOf("/", end - 1);
  if (idx < 0) return ".";
  if (idx === 0) return "/";
  return s.slice(0, idx);
}
export function basename(p, ext) {
  const s = String(p || "").replace(/\\/g, "/");
  let end = s.length;
  while (end > 1 && s[end - 1] === "/") end--;
  const idx = s.lastIndexOf("/", end - 1);
  let base = s.slice(idx + 1, end);
  if (ext && base.endsWith(ext)) base = base.slice(0, base.length - ext.length);
  return base;
}
export function extname(p) {
  const b = basename(p);
  if (b === "." || b === "..") return "";
  const idx = b.lastIndexOf(".");
  if (idx <= 0) return "";
  return b.slice(idx);
}
export function parse(p) {
  const s = String(p || "").replace(/\\/g, "/");
  const root = s.startsWith("/") ? "/" : "";
  const dir = dirname(s);
  const base = basename(s);
  const ext = extname(base);
  const name = ext ? base.slice(0, base.length - ext.length) : base;
  return { root, dir: dir === "." && !s.includes("/") ? "" : dir, base, ext, name };
}
export function format(obj) {
  if (!obj || typeof obj !== "object") return "";
  const dir = obj.dir || obj.root || "";
  const base = obj.base || ((obj.name || "") + (obj.ext || ""));
  if (!dir) return base;
  return dir === obj.root ? dir + base : dir + "/" + base;
}
export function relative(from, to) {
  const a = resolve(from).split("/").filter(Boolean);
  const b = resolve(to).split("/").filter(Boolean);
  let i = 0;
  while (i < a.length && i < b.length && a[i] === b[i]) i++;
  const up = Array(a.length - i).fill("..");
  return up.concat(b.slice(i)).join("/");
}
export const posix = { sep, delimiter, isAbsolute, normalize, join, resolve, dirname, basename, extname, parse, format, relative };
export default { sep, delimiter, isAbsolute, normalize, join, resolve, dirname, basename, extname, parse, format, relative, posix };
"#,
        ),
        "@floatsuite-shim/url" => Some(
            r#"
export const URL = globalThis.URL;
export const URLSearchParams = globalThis.URLSearchParams;
export function parse(raw) {
  const u = new URL(String(raw));
  return { href: u.href, origin: u.origin, protocol: u.protocol, host: u.host, hostname: u.hostname, port: u.port, pathname: u.pathname, search: u.search, hash: u.hash };
}
export function format(u) {
  return typeof u === "string" ? u : (u && u.href ? String(u.href) : "");
}
export default { URL, URLSearchParams, parse, format };
"#,
        ),
        _ => None,
    }
}

fn virtual_shim_cjs_source(id: &str) -> Option<&'static str> {
    match id {
        "@floatsuite-shim/buffer" => Some(
            r#"module.exports = { Buffer: globalThis.Buffer, kMaxLength: 0x7fffffff, constants: { MAX_LENGTH: 0x7fffffff, MAX_STRING_LENGTH: 0x1fffffe8 } };"#,
        ),
        "@floatsuite-shim/path" => Some(
            r#"
function normalizeArray(parts, allowAboveRoot) {
  const res = [];
  for (let i = 0; i < parts.length; i++) {
    const p = parts[i];
    if (!p || p === ".") continue;
    if (p === "..") {
      if (res.length && res[res.length - 1] !== "..") res.pop();
      else if (allowAboveRoot) res.push("..");
    } else res.push(p);
  }
  return res;
}
function isAbsolute(p) { return typeof p === "string" && p.startsWith("/"); }
function normalize(p) {
  if (!p) return ".";
  const s = String(p).replace(/\\/g, "/");
  const isAbs = s.startsWith("/");
  const trailing = s.endsWith("/") && s.length > 1;
  let out = normalizeArray(s.split("/"), !isAbs).join("/");
  if (!out && !isAbs) out = ".";
  if (out && trailing) out += "/";
  return (isAbs ? "/" : "") + out;
}
function join() {
  const segs = [];
  for (let i = 0; i < arguments.length; i++) if (typeof arguments[i] === "string" && arguments[i]) segs.push(arguments[i]);
  return segs.length ? normalize(segs.join("/")) : ".";
}
function resolve() {
  let resolved = "", resolvedAbs = false;
  for (let i = arguments.length - 1; i >= 0 && !resolvedAbs; i--) {
    const p = arguments[i];
    if (typeof p !== "string" || !p) continue;
    resolved = p.replace(/\\/g, "/") + (resolved ? "/" + resolved : "");
    resolvedAbs = resolved.startsWith("/");
  }
  const out = normalizeArray(resolved.split("/"), !resolvedAbs).join("/");
  return (resolvedAbs ? "/" : "") + out || (resolvedAbs ? "/" : ".");
}
function dirname(p) {
  const s = String(p || "").replace(/\\/g, "/");
  if (!s) return ".";
  let end = s.length;
  while (end > 1 && s[end - 1] === "/") end--;
  const idx = s.lastIndexOf("/", end - 1);
  if (idx < 0) return ".";
  return idx === 0 ? "/" : s.slice(0, idx);
}
function basename(p, ext) {
  const s = String(p || "").replace(/\\/g, "/");
  let end = s.length;
  while (end > 1 && s[end - 1] === "/") end--;
  const idx = s.lastIndexOf("/", end - 1);
  let base = s.slice(idx + 1, end);
  if (ext && base.endsWith(ext)) base = base.slice(0, base.length - ext.length);
  return base;
}
function extname(p) {
  const b = basename(p);
  if (b === "." || b === "..") return "";
  const idx = b.lastIndexOf(".");
  return idx <= 0 ? "" : b.slice(idx);
}
function parse(p) {
  const s = String(p || "").replace(/\\/g, "/");
  const root = s.startsWith("/") ? "/" : "";
  const dir = dirname(s);
  const base = basename(s);
  const ext = extname(base);
  return { root, dir: dir === "." && !s.includes("/") ? "" : dir, base, ext, name: ext ? base.slice(0, base.length - ext.length) : base };
}
function format(obj) {
  if (!obj || typeof obj !== "object") return "";
  const dir = obj.dir || obj.root || "";
  const base = obj.base || ((obj.name || "") + (obj.ext || ""));
  if (!dir) return base;
  return dir === obj.root ? dir + base : dir + "/" + base;
}
function relative(from, to) {
  const a = resolve(from).split("/").filter(Boolean);
  const b = resolve(to).split("/").filter(Boolean);
  let i = 0;
  while (i < a.length && i < b.length && a[i] === b[i]) i++;
  return Array(a.length - i).fill("..").concat(b.slice(i)).join("/");
}
const api = { sep: "/", delimiter: ":", isAbsolute, normalize, join, resolve, dirname, basename, extname, parse, format, relative };
api.posix = api;
module.exports = api;
"#,
        ),
        "@floatsuite-shim/url" => Some(
            r#"module.exports = { URL: globalThis.URL, URLSearchParams: globalThis.URLSearchParams, parse(raw){ const u = new URL(String(raw)); return { href: u.href, origin: u.origin, protocol: u.protocol, host: u.host, hostname: u.hostname, port: u.port, pathname: u.pathname, search: u.search, hash: u.hash }; }, format(u){ return typeof u === "string" ? u : (u && u.href ? String(u.href) : ""); } };"#,
        ),
        _ => None,
    }
}

impl Resolver for BundleModuleResolver {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> Result<String> {
        if let Some(shim) = virtual_shim_id(name) {
            return Ok(shim.to_owned());
        }
        if name == "floatsuite:plugin" {
            return match self.state.plugin_entry_alias() {
                Some(entry) => Ok(entry.to_string_lossy().into_owned()),
                None => Err(throw_module_error(
                    ctx,
                    "cannot import 'floatsuite:plugin': no --plugin directory was attached to this script run".to_owned(),
                )),
            };
        }
        let Some(bundle_root) = self.state.bundle_root_for_base(base) else {
            return Err(throw_module_error(
                ctx,
                format!(
                    "cannot import '{name}': plugin has no .plugin/ directory bundle on disk"
                ),
            ));
        };
        let resolved = resolve_specifier(
            Path::new(base),
            name,
            &bundle_root,
            ResolutionMode::EsmImport,
        )
        .map_err(|msg| throw_module_error(ctx, msg))?;
        Ok(resolved.to_string_lossy().into_owned())
    }
}

/// Custom `rquickjs` module loader supporting ESM (`.js`/`.mjs`), JSON (`.json`), and
/// CommonJS (`.cjs` / CJS `node_modules` packages via `__floatsuiteCjsLoad`).
pub(crate) struct BundleModuleLoader {
    state: BundleModuleState,
}

impl BundleModuleLoader {
    pub(crate) fn new(state: BundleModuleState) -> Self {
        Self { state }
    }
}

impl Loader for BundleModuleLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        attributes: Option<ImportAttributes<'js>>,
    ) -> Result<Module<'js, Declared>> {
        if name.starts_with(VIRTUAL_SHIM_PREFIX)
            && let Some(src) = virtual_shim_esm_source(name)
        {
            return Module::declare(ctx.clone(), name, src);
        }
        let path = Path::new(name);
        let Some(bundle_root) = self.state.bundle_root_for_base(name) else {
            return Err(throw_module_error(
                ctx,
                format!("cannot load module '{name}': outside any .plugin/ bundle"),
            ));
        };
        let canon = canonicalize_inside_bundle(path, &bundle_root)
            .map_err(|msg| throw_module_error(ctx, msg))?;
        self.state
            .count_module_load(&canon)
            .map_err(|msg| throw_module_error(ctx, msg))?;

        let raw_source = read_module_text(&canon).map_err(|msg| throw_module_error(ctx, msg))?;
        let attr_type = attributes.and_then(|a| a.get_type().ok().flatten());
        let kind = detect_module_kind(&canon, &bundle_root, &raw_source, attr_type.as_deref());

        match kind {
            ModuleKind::Json => {
                let parsed: serde_json::Value = serde_json::from_str(&raw_source).map_err(|e| {
                    throw_module_error(
                        ctx,
                        format!("invalid JSON module '{}': {e}", display_rel(&canon, &bundle_root)),
                    )
                })?;
                let json_literal = serde_json::to_string(&parsed)
                    .map_err(|e| throw_module_error(ctx, e.to_string()))?;
                let wrapper = format!("export default ({json_literal});\n");
                Module::declare(ctx.clone(), name, wrapper)
            }
            ModuleKind::Esm => Module::declare(ctx.clone(), name, raw_source),
            ModuleKind::Cjs => {
                let named_exports = extract_cjs_named_exports(&raw_source);
                let escaped_path = serde_json::to_string(&canon.to_string_lossy().into_owned())
                    .map_err(|e| throw_module_error(ctx, e.to_string()))?;
                let mut bridge = format!(
                    "const __cjs = globalThis.__floatsuiteCjsLoad({escaped_path});\nexport default __cjs;\n"
                );
                for ident in named_exports {
                    bridge.push_str(&format!(
                        "export const {ident} = (__cjs !== null && (typeof __cjs === \"object\" || typeof __cjs === \"function\")) ? __cjs.{ident} : undefined;\n"
                    ));
                }
                Module::declare(ctx.clone(), name, bridge)
            }
        }
    }
}

/// Installs the per-context CommonJS bridge (`__floatsuiteCjsLoad` / `__floatsuiteRequire`) on a
/// freshly created QuickJS `Context` so CJS packages in `node_modules/` and `.cjs` submodules can
/// use synchronous `require()` and share a per-context module cache that resets cleanly on reload.
pub(crate) fn install_cjs_bridge<'js>(ctx: &Ctx<'js>, state: BundleModuleState) -> Result<()> {
    let globals = ctx.globals();
    let cache = Object::new(ctx.clone())?;
    globals.set("__floatsuiteCjsCache", cache)?;

    let st_resolve = state.clone();
    globals.set(
        "__floatsuiteResolveCjs",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, from_path: String, spec: String| -> Result<String> {
                if let Some(shim) = virtual_shim_id(&spec) {
                    return Ok(shim.to_owned());
                }
                let Some(bundle_root) = st_resolve.bundle_root_for_base(&from_path) else {
                    return Err(throw_module_error(
                        &ctx,
                        format!("require('{spec}'): outside any .plugin/ bundle"),
                    ));
                };
                let resolved = resolve_specifier(
                    Path::new(&from_path),
                    &spec,
                    &bundle_root,
                    ResolutionMode::CjsRequire,
                )
                .map_err(|msg| throw_module_error(&ctx, msg))?;
                Ok(resolved.to_string_lossy().into_owned())
            },
        )?,
    )?;

    let st_load = state;
    globals.set(
        "__floatsuiteReadCjs",
        Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, target_path: String| -> Result<Object<'js>> {
                if target_path.starts_with(VIRTUAL_SHIM_PREFIX)
                    && let Some(src) = virtual_shim_cjs_source(&target_path)
                {
                    let out = Object::new(ctx.clone())?;
                    out.set("path", target_path.as_str())?;
                    out.set("dir", "")?;
                    out.set("kind", "cjs")?;
                    out.set("source", src)?;
                    return Ok(out);
                }
                let path = Path::new(&target_path);
                let Some(bundle_root) = st_load.bundle_root_for_base(&target_path) else {
                    return Err(throw_module_error(
                        &ctx,
                        format!("require('{target_path}'): outside any .plugin/ bundle"),
                    ));
                };
                let canon = canonicalize_inside_bundle(path, &bundle_root)
                    .map_err(|msg| throw_module_error(&ctx, msg))?;
                st_load
                    .count_module_load(&canon)
                    .map_err(|msg| throw_module_error(&ctx, msg))?;
                let source =
                    read_module_text(&canon).map_err(|msg| throw_module_error(&ctx, msg))?;
                let kind = detect_module_kind(&canon, &bundle_root, &source, None);
                let dir = canon
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let out = Object::new(ctx.clone())?;
                out.set("path", canon.to_string_lossy().into_owned())?;
                out.set("dir", dir)?;
                out.set(
                    "kind",
                    match kind {
                        ModuleKind::Json => "json",
                        ModuleKind::Esm => "esm",
                        ModuleKind::Cjs => "cjs",
                    },
                )?;
                out.set("source", source)?;
                Ok(out)
            },
        )?,
    )?;

    ctx.eval::<(), _>(
        r#"
(function () {
  function cjsLoad(targetPath) {
    const cache = globalThis.__floatsuiteCjsCache;
    if (Object.prototype.hasOwnProperty.call(cache, targetPath)) {
      return cache[targetPath].exports;
    }
    const meta = globalThis.__floatsuiteReadCjs(targetPath);
    if (meta.kind === "json") {
      const parsed = JSON.parse(meta.source);
      cache[meta.path] = { id: meta.path, filename: meta.path, loaded: true, exports: parsed };
      return parsed;
    }
    if (meta.kind === "esm") {
      throw new Error(
        "Cannot require() ES module '" + meta.path + "'. Use static ESM `import` instead."
      );
    }
    const mod = { id: meta.path, filename: meta.path, loaded: false, exports: {} };
    cache[meta.path] = mod;
    const localRequire = function require(spec) {
      const nextPath = globalThis.__floatsuiteResolveCjs(meta.path, String(spec));
      return cjsLoad(nextPath);
    };
    localRequire.resolve = function resolve(spec) {
      return globalThis.__floatsuiteResolveCjs(meta.path, String(spec));
    };
    localRequire.cache = cache;
    try {
      const fn = new Function(
        "exports",
        "require",
        "module",
        "__filename",
        "__dirname",
        meta.source + "\n//# sourceURL=" + meta.path
      );
      fn.call(mod.exports, mod.exports, localRequire, mod, meta.path, meta.dir);
      mod.loaded = true;
      return mod.exports;
    } catch (err) {
      delete cache[meta.path];
      throw err;
    }
  }
  Object.defineProperty(globalThis, "__floatsuiteCjsLoad", {
    value: cjsLoad,
    writable: false,
    configurable: false,
    enumerable: false,
  });
})();
"#,
    )?;

    Ok(())
}

/// Convenience helper for configuring a QuickJS `Runtime` with the sandboxed bundle loader.
pub(crate) fn attach_bundle_loader(
    runtime: &rquickjs::Runtime,
    state: BundleModuleState,
) {
    runtime.set_loader(
        BundleModuleResolver::new(state.clone()),
        BundleModuleLoader::new(state),
    );
}

/// Evaluates an ESM module on `context` cleanly when testing/debugging `module_loader` standalone.
#[cfg(test)]
fn eval_entry_on_context(
    context: &rquickjs::Context,
    entry_path: &Path,
    source: &str,
) -> std::result::Result<String, String> {
    use rquickjs::CatchResultExt;
    context.with(|ctx| {
        let name = entry_module_name(entry_path, bundle_dir_for_path(entry_path).as_deref(), "test");
        let declared = Module::declare(ctx.clone(), name, source.to_owned())
            .catch(&ctx)
            .map_err(|e| format!("{e:?}"))?;
        let (evaluated, promise) = declared.eval().catch(&ctx).map_err(|e| format!("{e:?}"))?;
        let (): () = promise.finish().catch(&ctx).map_err(|e| format!("{e:?}"))?;
        let ns = evaluated
            .namespace()
            .catch(&ctx)
            .map_err(|e| format!("{e:?}"))?;
        let val: Value = ns.get("result").catch(&ctx).map_err(|e| format!("{e:?}"))?;
        let s: String = val.get().catch(&ctx).map_err(|e| format!("{e:?}"))?;
        Ok(s)
    })
}

fn throw_module_error<'js>(ctx: &Ctx<'js>, message: String) -> Error {
    if let Ok(val) = rquickjs::String::from_str(ctx.clone(), &message) {
        if let Ok(err_ctor) = ctx.globals().get::<_, Function<'js>>("Error")
            && let Ok(err_obj) = err_ctor.call::<_, Value<'js>>((val.clone(),))
        {
            return ctx.throw(err_obj);
        }
        return ctx.throw(val.into_value());
    }
    Error::new_resolving("", message)
}

fn is_node_builtin_name(spec: &str) -> bool {
    let bare = spec.strip_prefix("node:").unwrap_or(spec);
    let root = bare.split('/').next().unwrap_or(bare);
    NODE_BUILTIN_NAMES.contains(&root)
}

fn node_builtin_error(spec: &str) -> String {
    format!(
        "Node.js built-in module '{spec}' is not available in FloatSuite's QuickJS-NG sandbox. \
Use pure-JS packages or FloatSuite native APIs instead: floatsuite.http, floatsuite.net, floatsuite.dns, floatsuite.data, floatsuite.file, floatsuite.exec, floatsuite.crypto, floatsuite.encoding, floatsuite.compress."
    )
}

fn resolve_specifier(
    base_file: &Path,
    spec_raw: &str,
    bundle_root: &Path,
    mode: ResolutionMode,
) -> std::result::Result<PathBuf, String> {
    let spec = spec_raw.trim();
    if spec.is_empty() || spec.contains('\0') {
        return Err(format!("invalid empty module specifier '{spec_raw}'"));
    }
    if spec.starts_with("node:") {
        return Err(node_builtin_error(spec));
    }
    if spec.starts_with("http://")
        || spec.starts_with("https://")
        || spec.starts_with("file://")
        || spec.starts_with("data:")
    {
        return Err(format!(
            "remote/URL module imports ('{spec}') are not supported; install packages into this plugin's node_modules/ or place submodules inside the .plugin/ folder"
        ));
    }
    if Path::new(spec).is_absolute() || spec.starts_with('/') || spec.starts_with('\\') {
        return Err(format!(
            "absolute module import '{spec}' is blocked; imports must stay inside the .plugin/ bundle"
        ));
    }

    let base_dir = base_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .and_then(|p| fs::canonicalize(p).ok())
        .filter(|p| p.starts_with(bundle_root))
        .unwrap_or_else(|| bundle_root.to_path_buf());

    // 1) Relative import: `./...`, `../...`, `.`, `..`
    if spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../") {
        let joined = join_normalized(&base_dir, spec);
        if let Some(found) = probe_file_or_dir(&joined, bundle_root, mode)? {
            return Ok(found);
        }
        return Err(format!(
            "cannot resolve relative module '{spec}' from '{}'",
            display_rel(base_file, bundle_root)
        ));
    }

    // 2) Subpath `#...` package imports (from nearest package.json `"imports"`)
    if spec.starts_with('#') {
        if let Some(found) = resolve_package_hash_import(&base_dir, spec, bundle_root, mode)? {
            return Ok(found);
        }
        return Err(format!(
            "cannot resolve package internal import '{spec}' from '{}'",
            display_rel(base_file, bundle_root)
        ));
    }

    // 3) Bare package specifier: `<pkg>` or `@scope/<pkg>` with optional `/subpath`
    let (pkg_name, subpath) = split_bare_specifier(spec);
    let mut cur = base_dir.as_path();
    loop {
        let pkg_dir = cur.join("node_modules").join(pkg_name);
        if pkg_dir.is_dir() {
            let pkg_canon = canonicalize_inside_bundle(&pkg_dir, bundle_root)?;
            if let Some(found) = resolve_inside_package(&pkg_canon, subpath, bundle_root, mode)? {
                return Ok(found);
            }
        }
        if cur == bundle_root {
            break;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        if !parent.starts_with(bundle_root) {
            break;
        }
        cur = parent;
    }

    if is_node_builtin_name(spec) {
        return Err(node_builtin_error(spec));
    }

    Err(format!(
        "cannot find module '{spec}' inside '{}'. If it is a third-party package, run `npm install {pkg_name}` inside this .plugin/ directory.",
        bundle_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(".plugin")
    ))
}

fn split_bare_specifier(spec: &str) -> (&str, Option<&str>) {
    if spec.starts_with('@') {
        let mut parts = spec.splitn(3, '/');
        let a = parts.next().unwrap_or("");
        let b = parts.next();
        let rest = parts.next();
        if let Some(b) = b {
            let pkg_len = a.len() + 1 + b.len();
            return (&spec[..pkg_len], rest.filter(|r| !r.is_empty()));
        }
        (spec, None)
    } else if let Some((pkg, rest)) = spec.split_once('/') {
        (pkg, (!rest.is_empty()).then_some(rest))
    } else {
        (spec, None)
    }
}

fn join_normalized(base_dir: &Path, rel: &str) -> PathBuf {
    let mut out = base_dir.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => out.push(seg),
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    out
}

fn canonicalize_inside_bundle(
    candidate: &Path,
    bundle_root: &Path,
) -> std::result::Result<PathBuf, String> {
    let canon = fs::canonicalize(candidate).map_err(|e| {
        format!(
            "cannot access module '{}': {e}",
            display_rel(candidate, bundle_root)
        )
    })?;
    if !canon.starts_with(bundle_root) {
        return Err(format!(
            "module '{}' resolves outside the .plugin/ bundle sandbox and is blocked",
            candidate.display()
        ));
    }
    Ok(canon)
}

fn probe_file_or_dir(
    target: &Path,
    bundle_root: &Path,
    mode: ResolutionMode,
) -> std::result::Result<Option<PathBuf>, String> {
    if !target.starts_with(bundle_root) {
        return Err(format!(
            "module path '{}' escapes the .plugin/ bundle sandbox",
            target.display()
        ));
    }

    // 1) Exact file
    if target.is_file() {
        return Ok(Some(canonicalize_inside_bundle(target, bundle_root)?));
    }

    // 2) Extension probing (only when exact file didn't exist)
    let exts: &[&str] = match mode {
        ResolutionMode::EsmImport => &[".js", ".mjs", ".cjs", ".json"],
        ResolutionMode::CjsRequire => &[".js", ".cjs", ".json", ".mjs"],
    };
    if let Some(fname) = target.file_name().and_then(|s| s.to_str()) {
        for ext in exts {
            let cand = target.with_file_name(format!("{fname}{ext}"));
            if cand.is_file() {
                return Ok(Some(canonicalize_inside_bundle(&cand, bundle_root)?));
            }
        }
    }

    // 3) Directory with package.json or index.*
    if target.is_dir() {
        let dir_canon = canonicalize_inside_bundle(target, bundle_root)?;
        let pkg_json = dir_canon.join("package.json");
        if pkg_json.is_file()
            && let Some(found) = resolve_inside_package(&dir_canon, None, bundle_root, mode)?
        {
            return Ok(Some(found));
        }
        let indexes: &[&str] = match mode {
            ResolutionMode::EsmImport => &["index.js", "index.mjs", "index.cjs", "index.json"],
            ResolutionMode::CjsRequire => &["index.js", "index.cjs", "index.json", "index.mjs"],
        };
        for idx in indexes {
            let cand = dir_canon.join(idx);
            if cand.is_file() {
                return Ok(Some(canonicalize_inside_bundle(&cand, bundle_root)?));
            }
        }
    }

    Ok(None)
}

fn resolve_inside_package(
    pkg_dir: &Path,
    subpath: Option<&str>,
    bundle_root: &Path,
    mode: ResolutionMode,
) -> std::result::Result<Option<PathBuf>, String> {
    let pkg_json_path = pkg_dir.join("package.json");
    let pkg_json: Option<serde_json::Value> = fs::read_to_string(&pkg_json_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());

    let export_key = match subpath {
        None => ".".to_owned(),
        Some(sub) => format!("./{}", sub.trim_start_matches("./")),
    };

    if let Some(pkg) = pkg_json.as_ref().and_then(|v| v.as_object()) {
        // 1) `exports` field (Node ESM standard)
        if let Some(exports) = pkg.get("exports") {
            if let Some(rel_target) = resolve_exports_field(exports, &export_key, mode) {
                let target_path = join_normalized(pkg_dir, &rel_target);
                if let Some(found) = probe_file_or_dir(&target_path, bundle_root, mode)? {
                    return Ok(Some(found));
                }
            }
            // If `exports` explicitly exists and has subpath keys, still allow direct fallback
            // only if the subpath is literally `package.json`.
            if subpath == Some("package.json") && pkg_json_path.is_file() {
                return Ok(Some(canonicalize_inside_bundle(&pkg_json_path, bundle_root)?));
            }
        }

        // 2) Root entry: `module` (preferred for ESM) / `main`
        if subpath.is_none() {
            let fields: &[&str] = match mode {
                ResolutionMode::EsmImport => &["module", "main"],
                ResolutionMode::CjsRequire => &["main", "module"],
            };
            for field in fields {
                if let Some(rel) = pkg.get(*field).and_then(|v| v.as_str()) {
                    let target_path = join_normalized(pkg_dir, rel);
                    if let Some(found) = probe_file_or_dir(&target_path, bundle_root, mode)? {
                        return Ok(Some(found));
                    }
                }
            }
        }
    }

    // 3) Direct subpath or index fallback
    let target = match subpath {
        Some(sub) => join_normalized(pkg_dir, sub),
        None => pkg_dir.to_path_buf(),
    };
    if subpath.is_some() {
        return probe_file_or_dir(&target, bundle_root, mode);
    }
    for idx in ["index.js", "index.mjs", "index.cjs", "index.json"] {
        let cand = pkg_dir.join(idx);
        if cand.is_file() {
            return Ok(Some(canonicalize_inside_bundle(&cand, bundle_root)?));
        }
    }
    Ok(None)
}

fn resolve_package_hash_import(
    base_dir: &Path,
    spec: &str,
    bundle_root: &Path,
    mode: ResolutionMode,
) -> std::result::Result<Option<PathBuf>, String> {
    let mut cur = base_dir;
    loop {
        let pkg_path = cur.join("package.json");
        if pkg_path.is_file()
            && let Ok(raw) = fs::read_to_string(&pkg_path)
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(imports) = json.get("imports")
            && let Some(rel_target) = resolve_exports_field(imports, spec, mode)
        {
            let target = join_normalized(cur, &rel_target);
            if let Some(found) = probe_file_or_dir(&target, bundle_root, mode)? {
                return Ok(Some(found));
            }
        }
        if cur == bundle_root {
            break;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        if !parent.starts_with(bundle_root) {
            break;
        }
        cur = parent;
    }
    Ok(None)
}

fn resolve_exports_field(
    exports: &serde_json::Value,
    subpath_key: &str,
    mode: ResolutionMode,
) -> Option<String> {
    match exports {
        serde_json::Value::String(s) => (subpath_key == ".").then(|| s.clone()),
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Some(hit) = resolve_exports_field(item, subpath_key, mode) {
                    return Some(hit);
                }
            }
            None
        }
        serde_json::Value::Object(map) => {
            let is_subpath_map = map.keys().any(|k| k.starts_with('.') || k.starts_with('#'));
            if is_subpath_map {
                // Exact subpath match first
                if let Some(entry) = map.get(subpath_key) {
                    return resolve_export_conditions(entry, mode);
                }
                // Wildcard pattern match (e.g. `"./*" -> "./dist/*.js"`), preferring the most
                // specific pattern (longest prefix, then longest suffix) per Node.js spec.
                let mut best: Option<(usize, usize, String)> = None;
                for (pattern, entry) in map {
                    if let Some((prefix, suffix)) = pattern.split_once('*')
                        && subpath_key.starts_with(prefix)
                        && subpath_key.ends_with(suffix)
                        && subpath_key.len() >= prefix.len() + suffix.len()
                    {
                        let matched =
                            &subpath_key[prefix.len()..subpath_key.len() - suffix.len()];
                        if let Some(template) = resolve_export_conditions(entry, mode) {
                            let is_better = best.as_ref().is_none_or(|(bp, bs, _)| {
                                prefix.len() > *bp || (prefix.len() == *bp && suffix.len() > *bs)
                            });
                            if is_better {
                                best = Some((
                                    prefix.len(),
                                    suffix.len(),
                                    template.replace('*', matched),
                                ));
                            }
                        }
                    }
                }
                best.map(|(_, _, resolved)| resolved)
            } else if subpath_key == "." {
                resolve_export_conditions(exports, mode)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn resolve_export_conditions(
    val: &serde_json::Value,
    mode: ResolutionMode,
) -> Option<String> {
    match val {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Some(hit) = resolve_export_conditions(item, mode) {
                    return Some(hit);
                }
            }
            None
        }
        serde_json::Value::Object(map) => {
            let priority: &[&str] = match mode {
                ResolutionMode::EsmImport => &[
                    "import",
                    "module",
                    "browser",
                    "default",
                    "require",
                    "node",
                ],
                ResolutionMode::CjsRequire => &[
                    "require",
                    "default",
                    "node",
                    "browser",
                    "import",
                    "module",
                ],
            };
            for cond in priority {
                if let Some(sub) = map.get(*cond)
                    && let Some(hit) = resolve_export_conditions(sub, mode)
                {
                    return Some(hit);
                }
            }
            None
        }
        _ => None,
    }
}

fn read_module_text(canon_path: &Path) -> std::result::Result<String, String> {
    let meta = fs::metadata(canon_path)
        .map_err(|e| format!("failed to stat '{}': {e}", canon_path.display()))?;
    if meta.len() > MAX_MODULE_FILE_BYTES {
        return Err(format!(
            "module '{}' exceeds maximum size of {} MiB",
            canon_path.display(),
            MAX_MODULE_FILE_BYTES / (1024 * 1024)
        ));
    }
    let raw = fs::read_to_string(canon_path)
        .map_err(|e| format!("failed to read '{}': {e}", canon_path.display()))?;
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let without_shebang = if stripped.starts_with("#!") {
        stripped
            .find('\n')
            .map(|idx| &stripped[idx + 1..])
            .unwrap_or("")
    } else {
        stripped
    };
    Ok(without_shebang.to_owned())
}

fn detect_module_kind(
    canon_path: &Path,
    bundle_root: &Path,
    source: &str,
    attr_type: Option<&str>,
) -> ModuleKind {
    if attr_type.is_some_and(|t| t.eq_ignore_ascii_case("json")) {
        return ModuleKind::Json;
    }
    match canon_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("json") => return ModuleKind::Json,
        Some("mjs") => return ModuleKind::Esm,
        Some("cjs") => return ModuleKind::Cjs,
        _ => {}
    }

    // Explicit top-level ESM syntax always wins (covers dual-format `.js` pointed to by `"module"`).
    if looks_like_esm(source) {
        return ModuleKind::Esm;
    }

    // Check nearest package.json `"type"` field.
    if let Some(pkg_type) = nearest_package_type(canon_path, bundle_root) {
        if pkg_type == "module" {
            return ModuleKind::Esm;
        }
        if pkg_type == "commonjs" {
            return ModuleKind::Cjs;
        }
    }

    // Otherwise detect classic CommonJS markers.
    if looks_like_cjs(source) {
        ModuleKind::Cjs
    } else {
        ModuleKind::Esm
    }
}

fn nearest_package_type(file_path: &Path, bundle_root: &Path) -> Option<String> {
    let mut cur = file_path.parent()?;
    loop {
        let pkg = cur.join("package.json");
        if pkg.is_file() {
            // Per Node.js package-scope resolution, stop at the NEAREST `package.json` boundary:
            // a package.json without `"type"` defines a CommonJS scope and must NOT inherit
            // `"type": "module"` from an ancestor plugin's `package.json`.
            let pkg_type = fs::read_to_string(&pkg)
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .and_then(|val| val.get("type").and_then(|v| v.as_str()).map(|s| s.to_ascii_lowercase()))
                .unwrap_or_else(|| "commonjs".to_owned());
            return Some(pkg_type);
        }
        if cur == bundle_root {
            break;
        }
        cur = cur.parent()?;
        if !cur.starts_with(bundle_root) {
            break;
        }
    }
    None
}

fn looks_like_esm(source: &str) -> bool {
    let mut in_block_comment = false;
    for raw_line in source.lines() {
        let mut line = raw_line.trim();
        if in_block_comment {
            if let Some((_, after)) = line.split_once("*/") {
                in_block_comment = false;
                line = after.trim();
            } else {
                continue;
            }
        }
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if line.starts_with("/*") {
            if let Some((_, after)) = line[2..].split_once("*/") {
                line = after.trim();
            } else {
                in_block_comment = true;
                continue;
            }
        }
        if let Some(rest) = line.strip_prefix("export")
            && (rest.is_empty()
                || rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '{' || c == '*'))
        {
            return true;
        }
        if let Some(rest) = line.strip_prefix("import")
            && rest.starts_with(|c: char| {
                c.is_ascii_whitespace() || c == '{' || c == '*' || c == '"' || c == '\''
            })
            && !rest.trim_start().starts_with('(')
        {
            return true;
        }
    }
    false
}

fn looks_like_cjs(source: &str) -> bool {
    source.contains("module.exports")
        || source.contains("exports.")
        || source.contains("exports[")
        || source.contains("Object.defineProperty(exports")
        || source.contains("require(")
}

/// Best-effort static extractor for CommonJS named exports so ESM callers can use both
/// `import pkg from "cjs-pkg"` and `import { foo, bar } from "cjs-pkg"`.
fn extract_cjs_named_exports(source: &str) -> Vec<String> {
    let mut names = BTreeSet::new();

    // 1) `exports.foo = ...` / `module.exports.foo = ...`
    for pattern in ["module.exports.", "exports."] {
        let mut rest = source;
        while let Some(idx) = rest.find(pattern) {
            let prev_char = idx.checked_sub(1).and_then(|i| rest.as_bytes().get(i)).copied();
            let valid_boundary = prev_char
                .is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_' && b != b'$' && b != b'.');
            let after = &rest[idx + pattern.len()..];
            if valid_boundary {
                let ident_len = after
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$')
                    .count();
                if ident_len > 0 {
                    let ident = &after[..ident_len];
                    let tail = after[ident_len..].trim_start();
                    if tail.starts_with('=') && !tail.starts_with("==") {
                        insert_valid_export_ident(&mut names, ident);
                    }
                }
            }
            rest = after;
        }
    }

    // 2) `Object.defineProperty(exports, "foo", ...)`
    for pattern in [
        "Object.defineProperty(exports,",
        "Object.defineProperty(module.exports,",
    ] {
        let mut rest = source;
        while let Some(idx) = rest.find(pattern) {
            let after = rest[idx + pattern.len()..].trim_start();
            if let Some(quote) = after.bytes().next().filter(|&b| b == b'"' || b == b'\'')
                && let Some(end) = after[1..].find(quote as char)
            {
                let ident = &after[1..1 + end];
                insert_valid_export_ident(&mut names, ident);
            }
            rest = after;
        }
    }

    // 3) `module.exports = { foo, bar: baz, ... }` (shallow top-level brace scan)
    let mut rest = source;
    while let Some(idx) = rest.find("module.exports") {
        let after = rest[idx + "module.exports".len()..].trim_start();
        if let Some(after_eq) = after.strip_prefix('=')
            && !after_eq.starts_with('=')
        {
            let rhs = after_eq.trim_start();
            if let Some(inner) = rhs.strip_prefix('{') {
                extract_shallow_object_keys(inner, &mut names);
            }
        }
        rest = after;
    }

    names.into_iter().collect()
}

fn extract_shallow_object_keys(body: &str, out: &mut BTreeSet<String>) {
    let mut depth = 1usize;
    let mut cur = String::new();
    let mut in_str: Option<u8> = None;
    let mut escaped = false;
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() && depth > 0 {
        let b = bytes[i];
        if let Some(q) = in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                in_str = None;
            }
            if depth == 1 {
                cur.push(b as char);
            }
            i += 1;
            continue;
        }
        match b {
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                // Skip single-line comment `// ...` so quotes/braces inside comments cannot desync.
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                // Skip block comment `/* ... */`.
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
            b'"' | b'\'' | b'`' => {
                in_str = Some(b);
                if depth == 1 {
                    cur.push(b as char);
                }
            }
            b'{' | b'(' | b'[' => {
                depth += 1;
            }
            b'}' | b')' | b']' => {
                depth -= 1;
                if depth == 0 {
                    record_object_prop_token(&cur, out);
                    break;
                }
            }
            b',' if depth == 1 => {
                record_object_prop_token(&cur, out);
                cur.clear();
            }
            _ => {
                if depth == 1 {
                    cur.push(b as char);
                }
            }
        }
        i += 1;
    }
}

fn record_object_prop_token(token: &str, out: &mut BTreeSet<String>) {
    let trimmed = token.trim();
    if trimmed.is_empty() || trimmed.starts_with("...") || trimmed.starts_with("//") {
        return;
    }
    let key_part = trimmed.split(':').next().unwrap_or(trimmed).trim();
    let key_part = key_part
        .strip_prefix("async ")
        .unwrap_or(key_part)
        .trim();
    let key_part = key_part.split('(').next().unwrap_or(key_part).trim();
    let key_part = key_part.trim_matches(|c| c == '"' || c == '\'');
    insert_valid_export_ident(out, key_part);
}

fn insert_valid_export_ident(out: &mut BTreeSet<String>, ident: &str) {
    if ident.is_empty() || ident == "default" || ident == "__esModule" {
        return;
    }
    if is_reserved_js_keyword(ident) {
        return;
    }
    let mut chars = ident.chars();
    let Some(first) = chars.next() else {
        return;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '$') {
        return;
    }
    if chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$') {
        out.insert(ident.to_owned());
    }
}

fn is_reserved_js_keyword(word: &str) -> bool {
    matches!(
        word,
        "await"
            | "break"
            | "case"
            | "catch"
            | "class"
            | "const"
            | "continue"
            | "debugger"
            | "default"
            | "delete"
            | "do"
            | "else"
            | "enum"
            | "export"
            | "extends"
            | "false"
            | "finally"
            | "for"
            | "function"
            | "if"
            | "import"
            | "in"
            | "instanceof"
            | "let"
            | "new"
            | "null"
            | "return"
            | "static"
            | "super"
            | "switch"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typeof"
            | "var"
            | "void"
            | "while"
            | "with"
            | "yield"
    )
}

fn display_rel(path: &Path, bundle_root: &Path) -> String {
    path.strip_prefix(bundle_root)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rquickjs::Runtime;

    fn make_vm_for_bundle(bundle_dir: &Path) -> (Runtime, rquickjs::Context, BundleModuleState) {
        let rt = Runtime::new().expect("rt");
        let state = BundleModuleState::new();
        state.set_active_bundle(Some(bundle_dir));
        attach_bundle_loader(&rt, state.clone());
        let ctx = rquickjs::Context::full(&rt).expect("ctx");
        ctx.with(|c| install_cjs_bridge(&c, state.clone()))
            .expect("install cjs bridge");
        (rt, ctx, state)
    }

    #[test]
    fn resolves_relative_esm_submodules_json_and_directory_indexes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bundle = tmp.path().join("demo.plugin");
        fs::create_dir_all(bundle.join("lib/sub")).expect("mkdir");
        fs::write(
            bundle.join("lib/sub/index.js"),
            r#"export const suffix = "V2";"#,
        )
        .expect("write sub/index.js");
        fs::write(
            bundle.join("lib/format.mjs"),
            r#"import { suffix } from "./sub"; export function fmt(s) { return s + "-" + suffix; }"#,
        )
        .expect("write format.mjs");
        fs::write(
            bundle.join("rules.json"),
            r#"{ "tag": "shiro", "version": 3 }"#,
        )
        .expect("write rules.json");

        let entry = bundle.join("index.js");
        let entry_src = r#"
import { fmt } from "./lib/format";
import rules from "./rules.json";
export const result = fmt(rules.tag) + ":" + rules.version;
"#;
        fs::write(&entry, entry_src).expect("write index.js");

        let (_rt, ctx, _st) = make_vm_for_bundle(&bundle);
        let got = eval_entry_on_context(&ctx, &entry, entry_src).expect("eval");
        assert_eq!(got, "shiro-V2:3");
    }

    #[test]
    fn resolves_node_modules_esm_exports_scoped_packages_and_cjs_require() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bundle = tmp.path().join("deps.plugin");

        // 1) Scoped ESM package with conditional `exports` + wildcard subpath
        let scoped = bundle.join("node_modules/@acme/kit");
        fs::create_dir_all(scoped.join("dist")).expect("mkdir scoped");
        fs::write(
            scoped.join("package.json"),
            r#"{
  "name": "@acme/kit",
  "type": "module",
  "exports": {
    ".": { "import": "./dist/esm.js", "require": "./dist/cjs.cjs" },
    "./*": "./dist/*.js"
  }
}"#,
        )
        .expect("pkg scoped");
        fs::write(
            scoped.join("dist/esm.js"),
            r#"export function greet(x) { return "hi:" + x; }"#,
        )
        .expect("esm.js");
        fs::write(
            scoped.join("dist/extra.js"),
            r#"export const MAGIC = 42;"#,
        )
        .expect("extra.js");

        // 2) CommonJS package with nested `require("./helper")` and `require("./data.json")`
        let cjs_pkg = bundle.join("node_modules/legacy-calc");
        fs::create_dir_all(&cjs_pkg).expect("mkdir cjs");
        fs::write(
            cjs_pkg.join("package.json"),
            r#"{ "name": "legacy-calc", "main": "./index.js" }"#,
        )
        .expect("pkg cjs");
        fs::write(
            cjs_pkg.join("helper.js"),
            r#"exports.double = function(n) { return n * 2; };"#,
        )
        .expect("helper.js");
        fs::write(cjs_pkg.join("data.json"), r#"{ "offset": 7 }"#).expect("data.json");
        fs::write(
            cjs_pkg.join("index.js"),
            r#"
const { double } = require("./helper");
const cfg = require("./data.json");
exports.compute = function(n) { return double(n) + cfg.offset; };
"#,
        )
        .expect("cjs index.js");

        let entry = bundle.join("index.js");
        let entry_src = r#"
import { greet } from "@acme/kit";
import { MAGIC } from "@acme/kit/extra";
import calcDefault, { compute } from "legacy-calc";
export const result = greet(String(compute(MAGIC))) + "|" + String(calcDefault.compute(1));
"#;
        fs::write(&entry, entry_src).expect("write index.js");

        let (_rt, ctx, _st) = make_vm_for_bundle(&bundle);
        let got = eval_entry_on_context(&ctx, &entry, entry_src).expect("eval");
        assert_eq!(got, "hi:91|9");
    }

    #[test]
    fn blocks_sandbox_escapes_symlinks_and_reports_node_builtins_clearly() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join("secret.js"), "export const x = 1;").expect("secret");
        let bundle = tmp.path().join("sec.plugin");
        fs::create_dir_all(&bundle).expect("mkdir bundle");
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.path().join("secret.js"), bundle.join("leak.js"))
            .expect("symlink");

        let entry = bundle.join("index.js");
        let (_rt, ctx, _st) = make_vm_for_bundle(&bundle);

        let escape_err =
            eval_entry_on_context(&ctx, &entry, r#"import { x } from "../secret.js"; export const result = String(x);"#)
                .expect_err("parent traversal must fail");
        assert!(
            escape_err.contains("sandbox") || escape_err.contains("escapes"),
            "unexpected error: {escape_err}"
        );

        #[cfg(unix)]
        {
            let sym_err = eval_entry_on_context(
                &ctx,
                &entry,
                r#"import { x } from "./leak.js"; export const result = String(x);"#,
            )
            .expect_err("symlink escape must fail");
            assert!(
                sym_err.contains("outside") || sym_err.contains("sandbox"),
                "unexpected symlink error: {sym_err}"
            );
        }

        let node_err = eval_entry_on_context(
            &ctx,
            &entry,
            r#"import fs from "node:fs"; export const result = String(fs);"#,
        )
        .expect_err("node:fs must fail");
        assert!(
            node_err.contains("floatsuite.http") && node_err.contains("node:fs"),
            "node builtin error should guide user to floatsuite.*: {node_err}"
        );
    }

    #[test]
    fn path_shim_edge_cases_cjs_comments_and_exports_wildcard_specificity() {
        // 1) CJS export extractor must ignore comments containing quotes or braces.
        let cjs_src = r#"
module.exports = {
  // don't break on single quote or { brace
  alpha: 1,
  /* block { comment 'with' quotes */
  beta: 2,
};
"#;
        let names = extract_cjs_named_exports(cjs_src);
        assert_eq!(names, vec!["alpha".to_owned(), "beta".to_owned()]);

        // 2) `exports` wildcard resolution must prefer longest matching prefix over generic `./*`.
        let exports_val: serde_json::Value = serde_json::json!({
            "./*": "./generic/*.js",
            "./sub/*": "./specific/*.mjs"
        });
        let resolved =
            resolve_exports_field(&exports_val, "./sub/item", ResolutionMode::EsmImport);
        assert_eq!(resolved.as_deref(), Some("./specific/item.mjs"));

        // 3) ESM & CJS `node:path` shims handle `extname("..") === ""` and `relative(a, a) === ""`.
        let tmp = tempfile::tempdir().expect("tempdir");
        let bundle = tmp.path().join("path-edge.plugin");
        fs::create_dir_all(&bundle).unwrap();
        fs::write(
            bundle.join("check.cjs"),
            r#"
const p = require("node:path");
exports.ok = p.extname("..") === "" && p.extname(".") === "" && p.relative("/a/b", "/a/b") === "" && p.relative("/a/b", "/a/c") === "../c";
"#,
        )
        .unwrap();
        let entry = bundle.join("index.js");
        let src = r#"
import path from "node:path";
import { ok as cjsOk } from "./check.cjs";
const esmOk = path.extname("..") === "" && path.extname(".") === "" && path.relative("/a/b", "/a/b") === "" && path.relative("/a/b", "/a/c") === "../c";
export const result = (esmOk && cjsOk) ? "ok" : "fail";
"#;
        fs::write(&entry, src).unwrap();
        let (_rt, ctx, _st) = make_vm_for_bundle(&bundle);
        assert_eq!(eval_entry_on_context(&ctx, &entry, src).unwrap(), "ok");
    }
}
