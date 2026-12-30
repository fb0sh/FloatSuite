//! Built-in out-of-the-box `.plugin/` bundles embedded at compile time and seeded into the
//! global plugin library (`~/.floatsuite/plugins/`).
//!
//! Seeding invariants:
//! - On first launch, each built-in bundle is unpacked into `~/.floatsuite/plugins/<bundle>/`
//!   unless a user bundle with the same directory name already exists.
//! - A lightweight manifest (`~/.floatsuite/builtin-plugins.json`) tracks the seeded version and
//!   content fingerprint for each built-in bundle:
//!   - If the user deletes a built-in bundle, subsequent launches **never resurrect** it (users can
//!     restore on demand via [`restore_builtin_plugins`]).
//!   - If FloatSuite ships a newer built-in version and the on-disk bundle still matches the
//!     previous seeded fingerprint (unmodified by the user), it upgrades cleanly in place.
//!   - If the user modified any file inside the bundle (e.g. customized `rules.json` or JS),
//!     automatic seeding **never overwrites** user edits.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};

use crate::workspace::WorkspaceError;

const ARCHIVE_MAGIC: &[u8; 8] = b"FSPLG001";
const BUILTIN_STATE_FILENAME: &str = "builtin-plugins.json";
const PLUGINS_DIR: &str = "plugins";

static EMBEDDED_ARCHIVE_GZ: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/builtin_plugins.bin.gz"));
static BUILTIN_PLUGINS: OnceLock<Vec<BuiltinPluginSpec>> = OnceLock::new();

/// Single file inside a compile-time embedded built-in `.plugin/` bundle.
#[derive(Debug, Clone)]
pub struct BuiltinPluginFile {
    /// Relative POSIX path inside the `.plugin/` directory (e.g. `"package.json"`, `"lib/codec.js"`).
    pub rel_path: String,
    /// Raw UTF-8 / binary contents.
    pub bytes: Vec<u8>,
}

/// Metadata and complete file set of an embedded built-in `.plugin/` bundle.
#[derive(Debug, Clone)]
pub struct BuiltinPluginSpec {
    /// Canonical plugin id (`package.json` `floatsuite.id` or `name`).
    pub id: String,
    /// Directory bundle name (e.g. `"codec.plugin"`).
    pub bundle_name: String,
    /// Human-readable display title (`package.json` `floatsuite.displayName` or `name`).
    pub display_name: String,
    /// Semantic version from `package.json`.
    pub version: String,
    /// Description from `package.json`.
    pub description: String,
    /// Deterministic 128-bit FNV-1a hex fingerprint across all bundle files.
    pub content_hash: String,
    /// All files inside this `.plugin/` directory (sorted by `rel_path`).
    pub files: Vec<BuiltinPluginFile>,
}

/// Installation state of a built-in plugin inside `~/.floatsuite/plugins/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuiltinPluginStatus {
    /// Present on disk and matches the current shipped version/hash.
    UpToDate,
    /// Deleted by user or not present on disk.
    Missing,
    /// Present and unmodified from an older shipped version; can be updated cleanly.
    UpdateAvailable {
        installed_version: String,
        builtin_version: String,
    },
    /// Present on disk but customized by the user.
    Modified {
        installed_version: String,
        builtin_version: String,
    },
}

/// Summary returned by [`seed_builtin_plugins`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeedReport {
    pub installed: Vec<String>,
    pub upgraded: Vec<String>,
    pub skipped_deleted: Vec<String>,
    pub skipped_modified: Vec<String>,
}

/// Summary returned by [`restore_builtin_plugins`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    pub restored: Vec<String>,
    pub upgraded: Vec<String>,
    pub skipped_modified: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct BuiltinPluginsState {
    #[serde(default)]
    seeded: BTreeMap<String, SeededPluginRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SeededPluginRecord {
    version: String,
    hash: String,
}

/// Returns all compile-time embedded built-in `.plugin/` bundles (parsed once and cached).
pub fn builtin_plugins() -> &'static [BuiltinPluginSpec] {
    BUILTIN_PLUGINS
        .get_or_init(decode_embedded_archive)
        .as_slice()
}

fn read_u32_le(slice: &[u8], cursor: &mut usize) -> Option<u32> {
    let end = cursor.checked_add(4)?;
    let bytes: [u8; 4] = slice.get(*cursor..end)?.try_into().ok()?;
    *cursor = end;
    Some(u32::from_le_bytes(bytes))
}

fn decode_embedded_archive() -> Vec<BuiltinPluginSpec> {
    let mut decoder = GzDecoder::new(EMBEDDED_ARCHIVE_GZ);
    let mut raw = Vec::new();
    if decoder.read_to_end(&mut raw).is_err() {
        return Vec::new();
    }
    if raw.len() < 12 || &raw[..8] != ARCHIVE_MAGIC {
        return Vec::new();
    }
    let mut cursor = 8usize;
    let Some(file_count) = read_u32_le(&raw, &mut cursor) else {
        return Vec::new();
    };

    let mut grouped: BTreeMap<String, Vec<BuiltinPluginFile>> = BTreeMap::new();
    for _ in 0..file_count {
        let Some(rel_len) = read_u32_le(&raw, &mut cursor) else {
            break;
        };
        let rel_end = cursor.saturating_add(rel_len as usize);
        let Some(rel_slice) = raw.get(cursor..rel_end) else {
            break;
        };
        cursor = rel_end;
        let Ok(full_rel) = std::str::from_utf8(rel_slice) else {
            break;
        };
        let Some(data_len) = read_u32_le(&raw, &mut cursor) else {
            break;
        };
        let data_end = cursor.saturating_add(data_len as usize);
        let Some(data_slice) = raw.get(cursor..data_end) else {
            break;
        };
        cursor = data_end;

        let Some((bundle_name, inner_rel)) = full_rel.split_once('/') else {
            continue;
        };
        if !bundle_name.ends_with(".plugin") || inner_rel.is_empty() || !is_safe_rel_path(inner_rel)
        {
            continue;
        }
        grouped
            .entry(bundle_name.to_owned())
            .or_default()
            .push(BuiltinPluginFile {
                rel_path: inner_rel.to_owned(),
                bytes: data_slice.to_vec(),
            });
    }

    let mut specs = Vec::with_capacity(grouped.len());
    for (bundle_name, mut files) in grouped {
        files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        let content_hash = hash_plugin_files(&files);
        let stem = bundle_name
            .strip_suffix(".plugin")
            .unwrap_or(&bundle_name)
            .to_owned();
        let pkg = files
            .iter()
            .find(|f| f.rel_path == "package.json")
            .and_then(|f| serde_json::from_slice::<serde_json::Value>(&f.bytes).ok());

        let fs_meta = pkg.as_ref().and_then(|v| v.get("floatsuite"));
        let id = fs_meta
            .and_then(|v| v.get("id"))
            .and_then(|v| v.as_str())
            .or_else(|| {
                pkg.as_ref()
                    .and_then(|v| v.get("name"))
                    .and_then(|v| v.as_str())
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&stem)
            .to_owned();
        let display_name = fs_meta
            .and_then(|v| v.get("displayName").or_else(|| v.get("name")))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_owned();
        let version = pkg
            .as_ref()
            .and_then(|v| v.get("version"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("0.1.0")
            .to_owned();
        let description = fs_meta
            .and_then(|v| v.get("description"))
            .and_then(|v| v.as_str())
            .or_else(|| {
                pkg.as_ref()
                    .and_then(|v| v.get("description"))
                    .and_then(|v| v.as_str())
            })
            .map(str::trim)
            .unwrap_or("")
            .to_owned();

        specs.push(BuiltinPluginSpec {
            id,
            bundle_name,
            display_name,
            version,
            description,
            content_hash,
            files,
        });
    }
    specs
}

fn is_safe_rel_path(rel: &str) -> bool {
    !rel.starts_with('/')
        && !rel.contains('\\')
        && rel
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Deterministic 128-bit FNV-1a hash over sorted `(rel_path, bytes)` entries.
fn hash_plugin_files(files: &[BuiltinPluginFile]) -> String {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h = OFFSET_BASIS;
    let feed = |h: &mut u128, bytes: &[u8]| {
        for &b in bytes {
            *h ^= u128::from(b);
            *h = h.wrapping_mul(PRIME);
        }
    };
    for file in files {
        feed(&mut h, file.rel_path.as_bytes());
        feed(&mut h, &[0u8]);
        feed(&mut h, &(file.bytes.len() as u64).to_le_bytes());
        feed(&mut h, &file.bytes);
        feed(&mut h, &[0xffu8]);
    }
    format!("{h:032x}")
}

/// Computes the deterministic content fingerprint of an on-disk `.plugin/` directory, ignoring
/// dotfiles and `node_modules/`. Returns `None` if `dir` does not exist or cannot be read.
pub fn compute_dir_hash(dir: &Path) -> Option<String> {
    if !dir.is_dir() {
        return None;
    }
    let mut files = Vec::new();
    collect_disk_files(dir, dir, &mut files).ok()?;
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Some(hash_plugin_files(&files))
}

fn collect_disk_files(
    root: &Path,
    dir: &Path,
    out: &mut Vec<BuiltinPluginFile>,
) -> std::io::Result<()> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') || name_str == "node_modules" {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_disk_files(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            let bytes = fs::read(&path)?;
            out.push(BuiltinPluginFile {
                rel_path: rel,
                bytes,
            });
        }
    }
    Ok(())
}

/// Extracts a built-in `.plugin/` bundle into `dest_dir`, removing any obsolete files that are no
/// longer part of the bundle (while preserving any user `node_modules/`).
///
/// When `override_id` is `Some(new_id)` (e.g. duplicating a template as `codec-2.plugin` inside a
/// workspace), rewrites `name` / `floatsuite.id` inside `package.json` so the duplicate loads with
/// a distinct plugin ID.
pub fn extract_builtin_plugin(
    spec: &BuiltinPluginSpec,
    dest_dir: &Path,
    override_id: Option<&str>,
) -> Result<PathBuf, WorkspaceError> {
    fs::create_dir_all(dest_dir)?;

    let expected_paths: BTreeSet<&str> = spec.files.iter().map(|f| f.rel_path.as_str()).collect();

    // Remove obsolete files from previous shipped versions if upgrading in place.
    if let Ok(mut existing) = (|| -> std::io::Result<Vec<BuiltinPluginFile>> {
        let mut list = Vec::new();
        collect_disk_files(dest_dir, dest_dir, &mut list)?;
        Ok(list)
    })() {
        existing.sort_by_key(|b| std::cmp::Reverse(b.rel_path.len()));
        for old in existing {
            if !expected_paths.contains(old.rel_path.as_str()) {
                let p = dest_dir.join(&old.rel_path);
                let _ = fs::remove_file(&p);
            }
        }
    }

    for file in &spec.files {
        if !is_safe_rel_path(&file.rel_path) {
            continue;
        }
        let target = dest_dir.join(&file.rel_path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        if file.rel_path == "package.json"
            && let Some(new_id) = override_id
            && new_id != spec.id
            && let Ok(mut val) = serde_json::from_slice::<serde_json::Value>(&file.bytes)
        {
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "name".to_owned(),
                    serde_json::Value::String(new_id.to_owned()),
                );
                if let Some(fs_obj) = obj.get_mut("floatsuite").and_then(|v| v.as_object_mut())
                    && fs_obj.contains_key("id")
                {
                    fs_obj.insert(
                        "id".to_owned(),
                        serde_json::Value::String(new_id.to_owned()),
                    );
                }
            }
            if let Ok(pretty) = serde_json::to_vec_pretty(&val) {
                fs::write(&target, pretty)?;
                continue;
            }
        }
        fs::write(&target, &file.bytes)?;
    }

    Ok(dest_dir.join("index.js"))
}

fn state_file_path(global_root: &Path) -> PathBuf {
    global_root.join(BUILTIN_STATE_FILENAME)
}

fn load_state(global_root: &Path) -> BuiltinPluginsState {
    let path = state_file_path(global_root);
    fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<BuiltinPluginsState>(&raw).ok())
        .unwrap_or_default()
}

fn save_state(global_root: &Path, state: &BuiltinPluginsState) -> Result<(), WorkspaceError> {
    let path = state_file_path(global_root);
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| WorkspaceError::Io(std::io::Error::other(e.to_string())))?;
    let tmp = global_root.join(format!(".{BUILTIN_STATE_FILENAME}.tmp"));
    fs::write(&tmp, json.as_bytes())?;
    if fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&path);
        fs::rename(&tmp, &path)?;
    }
    Ok(())
}

/// Seeds built-in plugins into `<global_root>/plugins/` on first launch and silently upgrades
/// unmodified bundles when a newer FloatSuite version ships updated built-in plugins.
///
/// Never resurrects user-deleted built-in bundles and never overwrites user-modified bundles.
pub fn seed_builtin_plugins(global_root: &Path) -> Result<SeedReport, WorkspaceError> {
    let plugins_dir = global_root.join(PLUGINS_DIR);
    fs::create_dir_all(&plugins_dir)?;

    let mut state = load_state(global_root);
    let mut dirty = false;
    let mut report = SeedReport::default();

    for spec in builtin_plugins() {
        let dest = plugins_dir.join(&spec.bundle_name);
        match state.seeded.get(&spec.bundle_name).cloned() {
            None => {
                // First time seeing this built-in bundle in this global dir.
                if !dest.exists() {
                    extract_builtin_plugin(spec, &dest, None)?;
                    report.installed.push(spec.bundle_name.clone());
                } else {
                    // User already installed a bundle with the same folder name; never overwrite.
                    report.skipped_modified.push(spec.bundle_name.clone());
                }
                state.seeded.insert(
                    spec.bundle_name.clone(),
                    SeededPluginRecord {
                        version: spec.version.clone(),
                        hash: spec.content_hash.clone(),
                    },
                );
                dirty = true;
            }
            Some(prev) => {
                if !dest.exists() {
                    // Respect user deletion.
                    report.skipped_deleted.push(spec.bundle_name.clone());
                    continue;
                }
                if prev.version != spec.version || prev.hash != spec.content_hash {
                    let disk_hash = compute_dir_hash(&dest);
                    if disk_hash.as_deref() == Some(prev.hash.as_str()) {
                        extract_builtin_plugin(spec, &dest, None)?;
                        state.seeded.insert(
                            spec.bundle_name.clone(),
                            SeededPluginRecord {
                                version: spec.version.clone(),
                                hash: spec.content_hash.clone(),
                            },
                        );
                        dirty = true;
                        report.upgraded.push(spec.bundle_name.clone());
                    } else {
                        report.skipped_modified.push(spec.bundle_name.clone());
                    }
                }
            }
        }
    }

    if dirty {
        save_state(global_root, &state)?;
    }

    Ok(report)
}

/// Restores missing built-in plugins (and upgrades outdated ones) inside `<global_root>/plugins/`.
///
/// When `overwrite_modified` is `false`, user-modified bundles are preserved and listed in
/// `RestoreReport::skipped_modified`. When `true`, all built-in bundles are reset to factory state.
pub fn restore_builtin_plugins(
    global_root: &Path,
    overwrite_modified: bool,
) -> Result<RestoreReport, WorkspaceError> {
    let plugins_dir = global_root.join(PLUGINS_DIR);
    fs::create_dir_all(&plugins_dir)?;

    let mut state = load_state(global_root);
    let mut dirty = false;
    let mut report = RestoreReport::default();

    for spec in builtin_plugins() {
        let dest = plugins_dir.join(&spec.bundle_name);
        if !dest.exists() {
            extract_builtin_plugin(spec, &dest, None)?;
            state.seeded.insert(
                spec.bundle_name.clone(),
                SeededPluginRecord {
                    version: spec.version.clone(),
                    hash: spec.content_hash.clone(),
                },
            );
            dirty = true;
            report.restored.push(spec.bundle_name.clone());
            continue;
        }

        let disk_hash = compute_dir_hash(&dest);
        if disk_hash.as_deref() == Some(spec.content_hash.as_str()) {
            // Already exact match with current built-in bundle.
            if state
                .seeded
                .get(&spec.bundle_name)
                .is_none_or(|r| r.hash != spec.content_hash || r.version != spec.version)
            {
                state.seeded.insert(
                    spec.bundle_name.clone(),
                    SeededPluginRecord {
                        version: spec.version.clone(),
                        hash: spec.content_hash.clone(),
                    },
                );
                dirty = true;
            }
            continue;
        }

        let matches_prev_seeded = state
            .seeded
            .get(&spec.bundle_name)
            .is_some_and(|r| disk_hash.as_deref() == Some(r.hash.as_str()));

        if overwrite_modified || matches_prev_seeded {
            extract_builtin_plugin(spec, &dest, None)?;
            state.seeded.insert(
                spec.bundle_name.clone(),
                SeededPluginRecord {
                    version: spec.version.clone(),
                    hash: spec.content_hash.clone(),
                },
            );
            dirty = true;
            report.upgraded.push(spec.bundle_name.clone());
        } else {
            report.skipped_modified.push(spec.bundle_name.clone());
        }
    }

    if dirty {
        save_state(global_root, &state)?;
    }

    Ok(report)
}

/// Reports live installation status for every built-in plugin inside `<global_root>/plugins/`.
pub fn builtin_plugin_statuses(global_root: &Path) -> Vec<(&'static BuiltinPluginSpec, BuiltinPluginStatus)> {
    let plugins_dir = global_root.join(PLUGINS_DIR);
    let state = load_state(global_root);
    let mut out = Vec::new();
    for spec in builtin_plugins() {
        let dest = plugins_dir.join(&spec.bundle_name);
        let status = if !dest.exists() {
            BuiltinPluginStatus::Missing
        } else {
            let disk_hash = compute_dir_hash(&dest);
            if disk_hash.as_deref() == Some(spec.content_hash.as_str()) {
                BuiltinPluginStatus::UpToDate
            } else if let Some(prev) = state.seeded.get(&spec.bundle_name)
                && disk_hash.as_deref() == Some(prev.hash.as_str())
            {
                BuiltinPluginStatus::UpdateAvailable {
                    installed_version: prev.version.clone(),
                    builtin_version: spec.version.clone(),
                }
            } else {
                let installed_version = fs::read_to_string(dest.join("package.json"))
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .and_then(|v| v.get("version").and_then(|x| x.as_str()).map(ToOwned::to_owned))
                    .unwrap_or_else(|| "custom".to_owned());
                BuiltinPluginStatus::Modified {
                    installed_version,
                    builtin_version: spec.version.clone(),
                }
            }
        };
        out.push((spec, status));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_builtin_plugins_contain_all_four_flagship_bundles() {
        let specs = builtin_plugins();
        assert_eq!(specs.len(), 4, "expected 4 built-in plugins");
        let codec = specs
            .iter()
            .find(|s| s.id == "codec")
            .expect("codec built-in plugin");
        assert_eq!(codec.bundle_name, "codec.plugin");
        assert!(codec.files.iter().any(|f| f.rel_path == "package.json"));
        assert!(codec.files.iter().any(|f| f.rel_path == "index.js"));
        assert!(codec.files.iter().any(|f| f.rel_path == "lib/codec.js"));

        let fp = specs
            .iter()
            .find(|s| s.id == "framework-fingerprint")
            .expect("framework-fingerprint built-in plugin");
        assert_eq!(fp.bundle_name, "framework-fingerprint.plugin");
        assert!(fp.files.iter().any(|f| f.rel_path == "rules.json"));
        assert!(
            fp.files
                .iter()
                .any(|f| f.rel_path == "finger-important.json")
        );
        assert!(fp.files.iter().any(|f| f.rel_path == "lib/engine.js"));

        let mapper = specs
            .iter()
            .find(|s| s.id == "js-backend-mapper")
            .expect("js-backend-mapper built-in plugin");
        assert_eq!(mapper.bundle_name, "js-backend-mapper.plugin");
        assert!(mapper.files.iter().any(|f| f.rel_path == "index.js"));
        assert!(mapper.files.iter().any(|f| f.rel_path == "lib/ui.js"));
        assert!(mapper.files.iter().any(|f| f.rel_path == "lib/agent.js"));

        let vuln = specs
            .iter()
            .find(|s| s.id == "vuln-scan")
            .expect("vuln-scan built-in plugin");
        assert_eq!(vuln.bundle_name, "vuln-scan.plugin");
        assert!(vuln.files.iter().any(|f| f.rel_path == "index.js"));
        assert!(vuln.files.iter().any(|f| f.rel_path == "lib/store.js"));
        assert!(vuln.files.iter().any(|f| f.rel_path == "detectors/index.js"));
    }

    #[test]
    fn seed_respects_user_deletion_preserves_edits_upgrades_unmodified_and_restores() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join(".floatsuite");

        // 1) First launch seeds all 4 built-in bundles cleanly.
        let r1 = seed_builtin_plugins(&root).expect("first seed");
        assert_eq!(
            r1.installed,
            vec![
                "codec.plugin",
                "framework-fingerprint.plugin",
                "js-backend-mapper.plugin",
                "vuln-scan.plugin",
            ]
        );
        assert!(root.join("plugins/codec.plugin/lib/codec.js").is_file());
        assert!(
            root.join("plugins/framework-fingerprint.plugin/finger-important.json")
                .is_file()
        );
        assert!(
            root.join("plugins/js-backend-mapper.plugin/lib/ui.js")
                .is_file()
        );
        assert!(
            root.join("plugins/vuln-scan.plugin/detectors/index.js")
                .is_file()
        );

        // 2) User deletes codec.plugin -> next seed MUST NOT resurrect it!
        fs::remove_dir_all(root.join("plugins/codec.plugin")).expect("delete codec");
        let r2 = seed_builtin_plugins(&root).expect("second seed");
        assert!(r2.installed.is_empty());
        assert_eq!(r2.skipped_deleted, vec!["codec.plugin"]);
        assert!(!root.join("plugins/codec.plugin").exists());

        // 3) User edits framework-fingerprint rules.json, and simulate an older seeded version ->
        //    next seed MUST NOT overwrite user's customized rules.json!
        let rules_path = root.join("plugins/framework-fingerprint.plugin/rules.json");
        fs::write(&rules_path, r#"{"custom":true}"#).expect("customize rules");
        let mut st = load_state(&root);
        st.seeded
            .get_mut("framework-fingerprint.plugin")
            .unwrap()
            .version = "0.0.1".to_owned();
        st.seeded
            .get_mut("framework-fingerprint.plugin")
            .unwrap()
            .hash = "00000000000000000000000000000000".to_owned();
        save_state(&root, &st).expect("save simulated old state");

        let r3 = seed_builtin_plugins(&root).expect("third seed");
        assert_eq!(r3.skipped_modified, vec!["framework-fingerprint.plugin"]);
        assert_eq!(fs::read_to_string(&rules_path).unwrap(), r#"{"custom":true}"#);

        // 4) Non-destructive restore restores deleted codec.plugin while keeping modified fp plugin.
        let res = restore_builtin_plugins(&root, false).expect("restore missing");
        assert_eq!(res.restored, vec!["codec.plugin"]);
        assert_eq!(res.skipped_modified, vec!["framework-fingerprint.plugin"]);
        assert!(root.join("plugins/codec.plugin/index.js").is_file());
        assert_eq!(fs::read_to_string(&rules_path).unwrap(), r#"{"custom":true}"#);

        // 5) Simulate unmodified older codec.plugin -> seed upgrades silently!
        let old_file = root.join("plugins/codec.plugin/obsolete.js");
        fs::write(&old_file, "// old").expect("write obsolete");
        let old_hash = compute_dir_hash(&root.join("plugins/codec.plugin")).expect("hash");
        let mut st = load_state(&root);
        st.seeded.get_mut("codec.plugin").unwrap().version = "0.0.1".to_owned();
        st.seeded.get_mut("codec.plugin").unwrap().hash = old_hash;
        save_state(&root, &st).expect("save old codec hash");

        let r4 = seed_builtin_plugins(&root).expect("upgrade seed");
        assert_eq!(r4.upgraded, vec!["codec.plugin"]);
        assert!(!old_file.exists(), "obsolete file must be cleaned on upgrade");
    }
}
