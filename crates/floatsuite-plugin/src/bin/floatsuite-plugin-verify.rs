//! Standalone CLI verifier & index builder for the FloatSuite Plugin Registry (`registry` branch).
//!
//! Usage:
//!   floatsuite-plugin-verify verify-dir <plugin-dir> [--entry <plugins/id.json>] [--json]
//!   floatsuite-plugin-verify verify-entry <plugins/id.json> [--json]
//!   floatsuite-plugin-verify build-index <plugins-dir> <out-index.json> [--existing <index.json>]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

use floatsuite_core::proxy_rules::ProxyRuntimeRules;
use floatsuite_plugin::registry::{
    REGISTRY_SCHEMA_VERSION, RegistryIndex, RegistryIndexEntry, RegistryPluginEntry,
    download_and_verify_github_plugin, verify_plugin_dir,
};

fn usage() -> &'static str {
    "Usage:\n  floatsuite-plugin-verify verify-dir <plugin-dir> [--entry <plugins/id.json>] [--json]\n  floatsuite-plugin-verify verify-entry <plugins/id.json> [--json]\n  floatsuite-plugin-verify build-index <plugins-dir> <out-index.json> [--existing <index.json>]"
}

fn utc_iso8601_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // Use `time` crate? Keep zero extra deps: civil-from-days algorithm (Howard Hinnant).
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

fn read_entry(path: &Path) -> Result<RegistryPluginEntry, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("无法读取 '{}': {e}", path.display()))?;
    let entry: RegistryPluginEntry = serde_json::from_str(&raw)
        .map_err(|e| format!("解析 '{}' 失败: {e}", path.display()))?;
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        && stem != entry.id
    {
        return Err(format!(
            "文件名 '{}' 与条目 id '{}' 不一致",
            path.display(),
            entry.id
        ));
    }
    Ok(entry)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        eprintln!("{}", usage());
        return ExitCode::SUCCESS;
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    match args[0].as_str() {
        "verify-dir" => {
            if args.len() < 2 {
                eprintln!("{}", usage());
                return ExitCode::from(2);
            }
            let dir = PathBuf::from(&args[1]);
            let mut entry_path: Option<PathBuf> = None;
            let mut as_json = false;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--entry" if i + 1 < args.len() => {
                        entry_path = Some(PathBuf::from(&args[i + 1]));
                        i += 2;
                    }
                    "--json" => {
                        as_json = true;
                        i += 1;
                    }
                    other => {
                        eprintln!("Unknown argument: {other}\n{}", usage());
                        return ExitCode::from(2);
                    }
                }
            }
            let expected = match entry_path {
                Some(ref p) => match read_entry(p) {
                    Ok(e) => Some(e),
                    Err(err) => {
                        eprintln!("ERROR: {err}");
                        return ExitCode::FAILURE;
                    }
                },
                None => None,
            };
            let report = verify_plugin_dir(&dir, expected.as_ref(), None);
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                print_human_report(&report);
            }
            if report.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        "verify-entry" => {
            if args.len() < 2 {
                eprintln!("{}", usage());
                return ExitCode::from(2);
            }
            let entry_path = PathBuf::from(&args[1]);
            let as_json = args.iter().any(|a| a == "--json");
            let entry = match read_entry(&entry_path) {
                Ok(e) => e,
                Err(err) => {
                    eprintln!("ERROR: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let tmp = tempfile::tempdir().expect("tempdir");
            let staging = tmp.path().join("plugin");
            let rules = ProxyRuntimeRules::default();
            let cancel = Arc::new(AtomicBool::new(false));
            let res = rt.block_on(download_and_verify_github_plugin(
                &entry.repo,
                &entry.commit,
                &entry.subdir,
                Some(&entry),
                None,
                &staging,
                &rules,
                cancel,
                |msg| {
                    if !as_json {
                        eprintln!("[verify] {msg}");
                    }
                },
            ));
            match res {
                Ok(report) => {
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&report).unwrap());
                    } else {
                        print_human_report(&report);
                    }
                    if report.ok {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Err(err) => {
                    eprintln!("ERROR: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        "build-index" => {
            if args.len() < 3 {
                eprintln!("{}", usage());
                return ExitCode::from(2);
            }
            let plugins_dir = PathBuf::from(&args[1]);
            let out_path = PathBuf::from(&args[2]);
            let mut existing_path: Option<PathBuf> = None;
            let mut i = 3;
            while i < args.len() {
                if args[i] == "--existing" && i + 1 < args.len() {
                    existing_path = Some(PathBuf::from(&args[i + 1]));
                    i += 2;
                } else {
                    eprintln!("Unknown argument: {}\n{}", args[i], usage());
                    return ExitCode::from(2);
                }
            }

            let existing_map: BTreeMap<String, RegistryIndexEntry> = existing_path
                .and_then(|p| fs::read_to_string(p).ok())
                .and_then(|s| serde_json::from_str::<RegistryIndex>(&s).ok())
                .map(|idx| {
                    idx.plugins
                        .into_iter()
                        .map(|p| (p.entry.id.clone(), p))
                        .collect()
                })
                .unwrap_or_default();

            let mut entry_files: Vec<PathBuf> = Vec::new();
            if plugins_dir.is_dir() {
                match fs::read_dir(&plugins_dir) {
                    Ok(rd) => {
                        for item in rd.flatten() {
                            let p = item.path();
                            if p.is_file()
                                && p.extension().and_then(|e| e.to_str()) == Some("json")
                            {
                                entry_files.push(p);
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("ERROR: 读取 '{}' 失败: {e}", plugins_dir.display());
                        return ExitCode::FAILURE;
                    }
                }
            }
            entry_files.sort();

            let mut indexed = Vec::new();
            let rules = ProxyRuntimeRules::default();
            let now = utc_iso8601_now();

            for path in entry_files {
                let entry = match read_entry(&path) {
                    Ok(e) => e,
                    Err(err) => {
                        eprintln!("ERROR: {err}");
                        return ExitCode::FAILURE;
                    }
                };
                // Reuse already-verified metadata if repo + commit + subdir + version are unchanged.
                if let Some(prev) = existing_map.get(&entry.id)
                    && prev.entry.repo == entry.repo
                    && prev.entry.commit == entry.commit
                    && prev.entry.subdir == entry.subdir
                    && prev.entry.version == entry.version
                    && !prev.sha256.is_empty()
                {
                    indexed.push(RegistryIndexEntry {
                        entry,
                        sha256: prev.sha256.clone(),
                        capabilities: prev.capabilities.clone(),
                        verified_at: prev.verified_at.clone(),
                    });
                    continue;
                }

                let tmp = tempfile::tempdir().expect("tempdir");
                let staging = tmp.path().join("plugin");
                let cancel = Arc::new(AtomicBool::new(false));
                let report = match rt.block_on(download_and_verify_github_plugin(
                    &entry.repo,
                    &entry.commit,
                    &entry.subdir,
                    Some(&entry),
                    None,
                    &staging,
                    &rules,
                    cancel,
                    |msg| eprintln!("[{}] {msg}", entry.id),
                )) {
                    Ok(r) => r,
                    Err(err) => {
                        eprintln!("ERROR [{}]: {err}", entry.id);
                        return ExitCode::FAILURE;
                    }
                };
                if !report.ok {
                    eprintln!("FAILED [{}]:", entry.id);
                    print_human_report(&report);
                    return ExitCode::FAILURE;
                }
                indexed.push(RegistryIndexEntry {
                    entry,
                    sha256: report.sha256,
                    capabilities: report.capabilities,
                    verified_at: now.clone(),
                });
            }

            let out = RegistryIndex {
                schema_version: REGISTRY_SCHEMA_VERSION,
                generated_at: now,
                plugins: indexed,
            };
            let json = serde_json::to_string_pretty(&out).expect("serialize index.json");
            if let Err(e) = fs::write(&out_path, format!("{json}\n")) {
                eprintln!("ERROR: 写入 '{}' 失败: {e}", out_path.display());
                return ExitCode::FAILURE;
            }
            eprintln!(
                "Built {} ({} verified plugin(s))",
                out_path.display(),
                out.plugins.len()
            );
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("Unknown subcommand: {other}\n{}", usage());
            ExitCode::from(2)
        }
    }
}

fn print_human_report(report: &floatsuite_plugin::registry::PluginVerificationReport) {
    println!(
        "Plugin: {} ({}) v{} | files={} | bytes={} | sha256={}",
        report.display_name,
        report.id,
        report.version,
        report.file_count,
        report.total_bytes,
        report.sha256
    );
    if !report.capabilities.is_empty() {
        println!("Capabilities: {}", report.capabilities.join(", "));
    }
    for w in &report.warnings {
        println!("  WARN: {w}");
    }
    for e in &report.errors {
        println!("  ERROR: {e}");
    }
    println!("Status: {}", if report.ok { "OK" } else { "FAILED" });
}
