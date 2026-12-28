//! Packs `assets/builtin-plugins/` into a deterministic gzip-compressed binary archive embedded
//! inside `floatsuite-core` (~110 KiB compressed, zero extra archive-crate dependencies).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::GzEncoder;

const ARCHIVE_MAGIC: &[u8; 8] = b"FSPLG001";

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
        .filter_map(Result::ok)
        .collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') || name_str == "node_modules" {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_files(root, &path, out);
        } else if path.is_file() {
            println!("cargo:rerun-if-changed={}", path.display());
            let rel = path
                .strip_prefix(root)
                .expect("strip_prefix builtin plugins root")
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel, path));
        }
    }
}

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let builtin_root = manifest_dir.join("../../assets/builtin-plugins");
    println!("cargo:rerun-if-changed={}", builtin_root.display());

    let mut files = Vec::new();
    if builtin_root.is_dir() {
        collect_files(&builtin_root, &builtin_root, &mut files);
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let out_path = out_dir.join("builtin_plugins.bin.gz");
    let out_file = fs::File::create(&out_path)
        .unwrap_or_else(|e| panic!("failed to create {}: {e}", out_path.display()));
    let mut enc = GzEncoder::new(out_file, Compression::best());

    enc.write_all(ARCHIVE_MAGIC).expect("write magic");
    let count = u32::try_from(files.len()).expect("too many builtin plugin files");
    enc.write_all(&count.to_le_bytes()).expect("write count");

    for (rel, path) in files {
        let bytes = fs::read(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let rel_bytes = rel.as_bytes();
        let rel_len = u32::try_from(rel_bytes.len()).expect("path too long");
        let data_len = u32::try_from(bytes.len()).expect("file too large");
        enc.write_all(&rel_len.to_le_bytes()).expect("write rel_len");
        enc.write_all(rel_bytes).expect("write rel");
        enc.write_all(&data_len.to_le_bytes()).expect("write data_len");
        enc.write_all(&bytes).expect("write data");
    }

    enc.finish().expect("finish gzip archive");
}
