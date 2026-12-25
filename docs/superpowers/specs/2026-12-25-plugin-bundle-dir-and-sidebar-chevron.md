# `.plugin/` Directory Bundles, `fs.bundle` Resource API & Package-Dir Sidebar Behavior

## Intent & Problem
Single-file `.plugin` scripts cannot cleanly bundle auxiliary resources (dictionaries like `keys.txt`, payload JSONs, templates, subdirectories) alongside plugin code. At the same time, in the sidebar file tree, clicking a `.plugin/` bundle directory should select and open the plugin page instead of expanding it—only clicking its leading disclosure chevron should expand/collapse the bundle, while ordinary directories keep their existing behavior.

## Design Summary
1. **`.plugin/` Directory Bundle Format (Backward-Compatible)**:
   - A directory ending in `.plugin` inside `.floatsuite/plugins/` (or `~/.floatsuite/plugins/`) is loaded as a plugin bundle with entry script `index.js` (fallback `plugin.js`).
   - Legacy single-file `.plugin` and `.js` plugins continue to load seamlessly (override priority: `.js` < single-file `.plugin` < `.plugin/` bundle; workspace > global).
   - New plugins created via templates or AI `保存插件` default to `<slug>.plugin/index.js` directory bundles.
   - `PluginManager` fingerprints both the entry script and all files inside the `.plugin/` bundle so resource edits trigger hot-reload.
2. **Sandboxed `fs.bundle` Resource API**:
   - Exposed on `globalThis.fs.bundle`: `readText(rel)`, `readBytes(rel)`, `readJson(rel)`, `exists(rel)`, `list(subDir?)`, `writeText(rel, text)`, `writeBytes(rel, bytes)`.
   - Strictly jailed inside the active plugin's `.plugin/` bundle root (blocks `..`, absolute paths, symlink escapes, 2 MiB write cap, and refuses overwriting entry `index.js` / `plugin.js`).
   - Available during top-level module evaluation as well as hooks/render/events; in `check_plugin` isolated sandbox, writes go to an in-memory overlay with zero side effects on disk.
3. **Scoped Sidebar Package-Directory Interaction**:
   - Designated package directories (`is_package_dir`, currently `*.plugin` directories) display `IconName::Plug`; clicking the row selects & opens the plugin's `渲染 | 源码` tab (tab title = `<name>.plugin`, source = `index.js`) without expanding; **only clicking the leading chevron arrow `▸/▾` (or Left/Right keys)** expands/collapses it.
   - All ordinary directories preserve existing single-click expand/collapse behavior unchanged.
