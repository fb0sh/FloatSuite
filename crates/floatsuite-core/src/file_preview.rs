//! Pure file-preview parsers & security inspection helpers for non-text and structured files:
//! - Magic-byte + extension file-type identification
//! - PKZIP (`.zip`, `.jar`, `.war`, `.apk`, `.docx`, `.xlsx`, etc.) Central Directory parser
//! - USTAR/PAX `.tar` & `.tar.gz` / `.tgz` archive reader (with zip-bomb byte caps)
//! - RFC 4180 CSV / TSV table parser
//! - 16-byte-per-row Hex dump, printable strings extractor, and SHA-256 fingerprint

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

/// High-level preview category for a workspace/local file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilePreviewCategory {
    Image,
    Archive,
    Binary,
}

/// One entry inside a `.zip` / `.tar` / `.tar.gz` archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveEntry {
    pub path: String,
    pub uncompressed_size: u64,
    pub compressed_size: u64,
    pub is_dir: bool,
    pub method: String,
}

/// One hierarchical node inside an [`ArchiveTree`] (folders first, single-child folder chains
/// compacted like VS Code / IntelliJ JAR browsers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveTreeNode {
    pub name: String,
    pub full_path: String,
    pub is_dir: bool,
    pub uncompressed_size: u64,
    pub compressed_size: u64,
    pub file_count: usize,
    pub dir_count: usize,
    pub method: String,
    pub children: Vec<ArchiveTreeNode>,
}

/// One flattened visible row produced by [`ArchiveTree::visible_rows`] for virtualized rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveTreeRow {
    pub depth: usize,
    pub name: String,
    pub full_path: String,
    pub is_dir: bool,
    pub is_expanded: bool,
    pub has_children: bool,
    pub file_count: usize,
    pub uncompressed_size: u64,
    pub compressed_size: u64,
    pub method: String,
}

/// Pre-built hierarchical directory tree for `.zip` / `.jar` / `.tar` archives.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchiveTree {
    pub roots: Vec<ArchiveTreeNode>,
    pub total_files: usize,
    pub total_dirs: usize,
    pub total_uncompressed: u64,
    pub total_compressed: u64,
}

#[derive(Default)]
struct DirBuilder {
    dirs: HashMap<String, DirBuilder>,
    files: HashMap<String, ArchiveEntry>,
}

impl DirBuilder {
    fn insert(&mut self, entry: &ArchiveEntry) {
        let normalized = entry.path.replace('\\', "/");
        let parts: Vec<&str> = normalized
            .split('/')
            .filter(|seg| !seg.is_empty() && *seg != ".")
            .collect();
        if parts.is_empty() {
            return;
        }
        let mut cur = self;
        if entry.is_dir {
            for seg in parts {
                cur = cur.dirs.entry(seg.to_owned()).or_default();
            }
        } else {
            let (parents, leaf) = (&parts[..parts.len() - 1], parts[parts.len() - 1]);
            for seg in parents {
                cur = cur.dirs.entry((*seg).to_owned()).or_default();
            }
            cur.files.insert(
                leaf.to_owned(),
                ArchiveEntry {
                    path: parts.join("/"),
                    uncompressed_size: entry.uncompressed_size,
                    compressed_size: entry.compressed_size,
                    is_dir: false,
                    method: entry.method.clone(),
                },
            );
        }
    }

    fn into_nodes(self, parent_prefix: &str) -> Vec<ArchiveTreeNode> {
        let mut dir_nodes: Vec<ArchiveTreeNode> = self
            .dirs
            .into_iter()
            .map(|(seg, sub)| {
                let full_path = if parent_prefix.is_empty() {
                    format!("{seg}/")
                } else {
                    format!("{parent_prefix}{seg}/")
                };
                let children = sub.into_nodes(&full_path);
                let mut node = ArchiveTreeNode {
                    name: seg,
                    full_path,
                    is_dir: true,
                    uncompressed_size: 0,
                    compressed_size: 0,
                    file_count: 0,
                    dir_count: 0,
                    method: String::new(),
                    children,
                };
                // Compact single-child directory chains (e.g. `org` -> `yaml` -> `snakeyaml`
                // becomes `org/yaml/snakeyaml`), matching IDE / JAR viewer conventions.
                while node.children.len() == 1 && node.children[0].is_dir {
                    let only = node.children.remove(0);
                    node.name = format!("{}/{}", node.name, only.name);
                    node.full_path = only.full_path;
                    node.children = only.children;
                }
                for child in &node.children {
                    node.uncompressed_size = node
                        .uncompressed_size
                        .saturating_add(child.uncompressed_size);
                    node.compressed_size = node
                        .compressed_size
                        .saturating_add(child.compressed_size);
                    if child.is_dir {
                        node.file_count = node.file_count.saturating_add(child.file_count);
                        node.dir_count = node.dir_count.saturating_add(1 + child.dir_count);
                    } else {
                        node.file_count = node.file_count.saturating_add(1);
                    }
                }
                node
            })
            .collect();

        dir_nodes.sort_by(|a, b| {
            cmp_ascii_icase(&a.name, &b.name).then_with(|| a.name.cmp(&b.name))
        });

        let mut file_nodes: Vec<ArchiveTreeNode> = self
            .files
            .into_iter()
            .map(|(name, e)| ArchiveTreeNode {
                name,
                full_path: e.path,
                is_dir: false,
                uncompressed_size: e.uncompressed_size,
                compressed_size: e.compressed_size,
                file_count: 1,
                dir_count: 0,
                method: e.method,
                children: Vec::new(),
            })
            .collect();

        file_nodes.sort_by(|a, b| {
            cmp_ascii_icase(&a.name, &b.name).then_with(|| a.name.cmp(&b.name))
        });

        dir_nodes.extend(file_nodes);
        dir_nodes
    }
}

impl ArchiveTree {
    /// Builds a sorted, directory-compacted archive tree from raw [`ArchiveEntry`] records.
    pub fn from_entries(entries: &[ArchiveEntry]) -> Self {
        let mut root_builder = DirBuilder::default();
        for entry in entries {
            root_builder.insert(entry);
        }
        let roots = root_builder.into_nodes("");
        let mut total_files = 0usize;
        let mut total_dirs = 0usize;
        let mut total_uncompressed = 0u64;
        let mut total_compressed = 0u64;
        for node in &roots {
            total_uncompressed = total_uncompressed.saturating_add(node.uncompressed_size);
            total_compressed = total_compressed.saturating_add(node.compressed_size);
            if node.is_dir {
                total_files = total_files.saturating_add(node.file_count);
                total_dirs = total_dirs.saturating_add(1 + node.dir_count);
            } else {
                total_files = total_files.saturating_add(1);
            }
        }
        Self {
            roots,
            total_files,
            total_dirs,
            total_uncompressed,
            total_compressed,
        }
    }

    /// Smart initial expansion: if the archive has a single top-level directory wrapper
    /// (common in `.zip` / `.tar.gz` bundles), auto-expand it; otherwise start at the clean root.
    pub fn default_expanded(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        if self.roots.len() == 1 && self.roots[0].is_dir && !self.roots[0].children.is_empty() {
            out.insert(self.roots[0].full_path.clone());
        }
        out
    }

    /// Collects all non-empty directory paths for one-click "Expand All".
    pub fn all_dir_paths(&self) -> HashSet<String> {
        fn walk(nodes: &[ArchiveTreeNode], out: &mut HashSet<String>) {
            for n in nodes {
                if n.is_dir && !n.children.is_empty() {
                    out.insert(n.full_path.clone());
                    walk(&n.children, out);
                }
            }
        }
        let mut out = HashSet::new();
        walk(&self.roots, &mut out);
        out
    }

    /// Flattens currently visible rows respecting `expanded` directory paths.
    pub fn visible_rows(&self, expanded: &HashSet<String>) -> Vec<ArchiveTreeRow> {
        fn walk(
            nodes: &[ArchiveTreeNode],
            depth: usize,
            expanded: &HashSet<String>,
            out: &mut Vec<ArchiveTreeRow>,
        ) {
            for n in nodes {
                let is_expanded = n.is_dir && expanded.contains(&n.full_path);
                let has_children = n.is_dir && !n.children.is_empty();
                out.push(ArchiveTreeRow {
                    depth,
                    name: n.name.clone(),
                    full_path: n.full_path.clone(),
                    is_dir: n.is_dir,
                    is_expanded,
                    has_children,
                    file_count: n.file_count,
                    uncompressed_size: n.uncompressed_size,
                    compressed_size: n.compressed_size,
                    method: n.method.clone(),
                });
                if is_expanded {
                    walk(&n.children, depth + 1, expanded, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.roots, 0, expanded, &mut out);
        out
    }
}

/// One 16-byte row in a classic Hex + ASCII dump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HexDumpRow {
    pub offset: u64,
    pub hex_left: String,
    pub hex_right: String,
    pub ascii: String,
}

/// Parsed CSV / TSV table snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CsvTableData {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub total_rows: usize,
    pub truncated: bool,
}

/// Maximum decompressed bytes scanned when listing `.tar.gz` / `.tgz` headers (anti-zip-bomb cap).
const MAX_TAR_SCAN_BYTES: usize = 64 * 1024 * 1024;
/// Maximum archive entries collected for UI display.
const MAX_ARCHIVE_ENTRIES: usize = 5_000;

/// Detects a human-readable Chinese file type label and [`FilePreviewCategory`] from magic bytes
/// (preferred) and filename extension.
pub fn detect_file_type(path: &Path, header: &[u8]) -> (&'static str, FilePreviewCategory) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let name_lower = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    // 1) Magic bytes (high confidence)
    if header.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return ("PNG 图片", FilePreviewCategory::Image);
    }
    if header.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return ("JPEG 图片", FilePreviewCategory::Image);
    }
    if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        return ("GIF 动图", FilePreviewCategory::Image);
    }
    if header.len() >= 12 && &header[0..4] == b"RIFF" && &header[8..12] == b"WEBP" {
        return ("WebP 图片", FilePreviewCategory::Image);
    }
    if header.starts_with(b"BM") && ext == "bmp" {
        return ("BMP 位图", FilePreviewCategory::Image);
    }
    if header.starts_with(&[0x00, 0x00, 0x01, 0x00]) && ext == "ico" {
        return ("ICO 图标", FilePreviewCategory::Image);
    }
    if header.starts_with(b"PK\x03\x04") || header.starts_with(b"PK\x05\x06") {
        let label = match ext.as_str() {
            "jar" => "JAR 归档",
            "war" => "WAR 归档",
            "apk" => "APK 安装包",
            "ipa" => "IPA 安装包",
            "whl" => "Python Wheel 包",
            "docx" => "Word 文档 (DOCX)",
            "xlsx" => "Excel 表格 (XLSX)",
            "pptx" => "PowerPoint 演示 (PPTX)",
            _ => "ZIP 压缩包",
        };
        return (label, FilePreviewCategory::Archive);
    }
    if header.starts_with(&[0x1F, 0x8B]) {
        if name_lower.ends_with(".tar.gz") || ext == "tgz" {
            return ("TAR.GZ 压缩包", FilePreviewCategory::Archive);
        }
        return ("GZIP 压缩文件", FilePreviewCategory::Binary);
    }
    if header.len() > 262 && &header[257..262] == b"ustar" {
        return ("TAR 归档", FilePreviewCategory::Archive);
    }
    if header.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]) {
        return ("7-Zip 压缩包", FilePreviewCategory::Binary);
    }
    if header.starts_with(b"Rar!\x1A\x07") {
        return ("RAR 压缩包", FilePreviewCategory::Binary);
    }
    if header.starts_with(b"%PDF-") {
        return ("PDF 文档", FilePreviewCategory::Binary);
    }
    if header.starts_with(b"\x7fELF") {
        return ("ELF 可执行文件", FilePreviewCategory::Binary);
    }
    if header.starts_with(&[0xCF, 0xFA, 0xED, 0xFE])
        || header.starts_with(&[0xCE, 0xFA, 0xED, 0xFE])
        || header.starts_with(&[0xFE, 0xED, 0xFA, 0xCF])
        || header.starts_with(&[0xFE, 0xED, 0xFA, 0xCE])
    {
        return ("Mach-O 可执行文件", FilePreviewCategory::Binary);
    }
    if header.starts_with(&[0xCA, 0xFE, 0xBA, 0xBE]) {
        let label = if ext == "class" {
            "Java Class 字节码"
        } else {
            "Mach-O Universal / Java Class"
        };
        return (label, FilePreviewCategory::Binary);
    }
    if header.starts_with(b"\x00asm") {
        return ("WebAssembly 模块", FilePreviewCategory::Binary);
    }
    if header.starts_with(b"MZ") && matches!(ext.as_str(), "exe" | "dll" | "sys" | "ocx") {
        return ("PE / Windows 可执行文件", FilePreviewCategory::Binary);
    }
    if header.starts_with(b"SQLite format 3\0") {
        return ("SQLite 数据库", FilePreviewCategory::Binary);
    }
    if header.starts_with(&[0x00, 0x00, 0x00, 0x01, b'B', b'u', b'd', b'1'])
        || name_lower == ".ds_store"
    {
        return ("macOS .DS_Store 元数据", FilePreviewCategory::Binary);
    }

    // 2) Extension fallback
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" => {
            ("图片文件", FilePreviewCategory::Image)
        }
        "zip" | "jar" | "war" | "apk" | "tar" | "tgz" => {
            ("压缩归档", FilePreviewCategory::Archive)
        }
        "7z" => ("7-Zip 压缩包", FilePreviewCategory::Binary),
        "pdf" => ("PDF 文档", FilePreviewCategory::Binary),
        "swp" | "swo" => ("Vim 交换文件", FilePreviewCategory::Binary),
        "dmg" => ("macOS 磁盘镜像 (DMG)", FilePreviewCategory::Binary),
        "mp4" | "mov" | "mkv" | "webm" => ("视频文件", FilePreviewCategory::Binary),
        "mp3" | "wav" | "flac" | "ogg" | "m4a" => ("音频文件", FilePreviewCategory::Binary),
        _ => ("二进制文件", FilePreviewCategory::Binary),
    }
}

/// Returns `true` if `path` has a `.csv` or `.tsv` extension.
pub fn csv_delimiter_for_path(path: &Path) -> Option<u8> {
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("csv") {
        Some(b',')
    } else if ext.eq_ignore_ascii_case("tsv") {
        Some(b'\t')
    } else {
        None
    }
}

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

#[inline]
fn cmp_ascii_icase(a: &str, b: &str) -> std::cmp::Ordering {
    for (&ab, &bb) in a.as_bytes().iter().zip(b.as_bytes().iter()) {
        let ord = ab.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

/// Computes lowercase hex SHA-256 digest of `bytes`.
pub fn compute_sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX_LOWER[(b >> 4) as usize] as char);
        out.push(HEX_LOWER[(b & 0x0f) as usize] as char);
    }
    out
}

/// Formats human-readable byte size (e.g. `42.3 KB`, `1.8 MB`).
pub fn format_byte_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Builds 16-byte-per-row classic Hex + ASCII dump for up to `max_bytes`.
pub fn format_hex_dump(bytes: &[u8], max_bytes: usize) -> Vec<HexDumpRow> {
    let slice = &bytes[..bytes.len().min(max_bytes)];
    let mut rows = Vec::with_capacity(slice.len().div_ceil(16));
    for (row_idx, chunk) in slice.chunks(16).enumerate() {
        let mut left = String::with_capacity(24);
        let mut right = String::with_capacity(24);
        let mut ascii = String::with_capacity(16);
        for i in 0..16 {
            let target = if i < 8 { &mut left } else { &mut right };
            if i != 0 && i != 8 {
                target.push(' ');
            }
            if let Some(&b) = chunk.get(i) {
                target.push(HEX_LOWER[(b >> 4) as usize] as char);
                target.push(HEX_LOWER[(b & 0x0f) as usize] as char);
                ascii.push(if b.is_ascii_graphic() || b == b' ' {
                    b as char
                } else {
                    '.'
                });
            } else {
                target.push_str("  ");
            }
        }
        rows.push(HexDumpRow {
            offset: (row_idx * 16) as u64,
            hex_left: left,
            hex_right: right,
            ascii,
        });
    }
    rows
}

/// Extracts printable ASCII strings (`len >= min_len`) with their byte offsets.
pub fn extract_printable_strings(
    bytes: &[u8],
    min_len: usize,
    max_items: usize,
) -> Vec<(usize, String)> {
    let min_len = min_len.max(2);
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut buf = String::new();

    for (idx, &b) in bytes.iter().enumerate() {
        if (0x20..=0x7E).contains(&b) {
            if start.is_none() {
                start = Some(idx);
            }
            if buf.len() < 256 {
                buf.push(b as char);
            }
        } else if let Some(st) = start.take() {
            if buf.len() >= min_len {
                out.push((st, std::mem::take(&mut buf)));
                if out.len() >= max_items {
                    return out;
                }
            } else {
                buf.clear();
            }
        }
    }
    if let Some(st) = start
        && buf.len() >= min_len
        && out.len() < max_items
    {
        out.push((st, buf));
    }
    out
}

/// Parses a PKZIP file's Central Directory safely without external crate dependencies.
pub fn list_zip_entries(bytes: &[u8]) -> Option<Vec<ArchiveEntry>> {
    if bytes.len() < 22 {
        return None;
    }
    // Search backwards (up to 64 KiB + 22 bytes) for End of Central Directory signature `PK\x05\x06`.
    let search_start = bytes.len().saturating_sub(65_557);
    let mut eocd_pos = None;
    for i in (search_start..=bytes.len() - 22).rev() {
        if &bytes[i..i + 4] == b"PK\x05\x06" {
            let comment_len = u16::from_le_bytes([bytes[i + 20], bytes[i + 21]]) as usize;
            if i + 22 + comment_len == bytes.len() {
                eocd_pos = Some(i);
                break;
            }
        }
    }
    let eocd = eocd_pos?;
    let total_entries = u16::from_le_bytes([bytes[eocd + 10], bytes[eocd + 11]]) as usize;
    let cd_size = u32::from_le_bytes([
        bytes[eocd + 12],
        bytes[eocd + 13],
        bytes[eocd + 14],
        bytes[eocd + 15],
    ]) as usize;
    let cd_offset = u32::from_le_bytes([
        bytes[eocd + 16],
        bytes[eocd + 17],
        bytes[eocd + 18],
        bytes[eocd + 19],
    ]) as usize;

    if cd_offset.saturating_add(cd_size) > bytes.len() {
        return None;
    }

    let mut entries = Vec::with_capacity(total_entries.min(MAX_ARCHIVE_ENTRIES));
    let mut pos = cd_offset;
    let cd_end = cd_offset + cd_size;

    while pos + 46 <= cd_end && entries.len() < MAX_ARCHIVE_ENTRIES {
        if &bytes[pos..pos + 4] != b"PK\x01\x02" {
            break;
        }
        let method_id = u16::from_le_bytes([bytes[pos + 10], bytes[pos + 11]]);
        let comp_size = u32::from_le_bytes([
            bytes[pos + 20],
            bytes[pos + 21],
            bytes[pos + 22],
            bytes[pos + 23],
        ]) as u64;
        let uncomp_size = u32::from_le_bytes([
            bytes[pos + 24],
            bytes[pos + 25],
            bytes[pos + 26],
            bytes[pos + 27],
        ]) as u64;
        let name_len = u16::from_le_bytes([bytes[pos + 28], bytes[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[pos + 30], bytes[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([bytes[pos + 32], bytes[pos + 33]]) as usize;

        let name_start = pos + 46;
        let name_end = name_start.saturating_add(name_len);
        if name_end > cd_end {
            break;
        }
        let name = String::from_utf8_lossy(&bytes[name_start..name_end]).into_owned();
        let is_dir = name.ends_with('/');
        let method = match method_id {
            0 => "Stored",
            8 => "Deflate",
            14 => "LZMA",
            93 => "Zstd",
            _ => "Other",
        }
        .to_owned();
        entries.push(ArchiveEntry {
            path: name,
            uncompressed_size: uncomp_size,
            compressed_size: comp_size,
            is_dir,
            method,
        });
        pos = name_end
            .saturating_add(extra_len)
            .saturating_add(comment_len);
    }

    Some(entries)
}

/// Parses a `.tar` or `.tar.gz`/`.tgz` archive's entry table safely with a byte-budget cap.
pub fn list_tar_entries(bytes: &[u8], gzipped: bool) -> Option<Vec<ArchiveEntry>> {
    let mut reader: Box<dyn Read> = if gzipped {
        Box::new(GzDecoder::new(bytes).take(MAX_TAR_SCAN_BYTES as u64))
    } else {
        Box::new(std::io::Cursor::new(bytes).take(MAX_TAR_SCAN_BYTES as u64))
    };

    let mut entries = Vec::new();
    let mut header = [0u8; 512];
    let mut zero_blocks = 0u8;
    let mut long_name_override: Option<String> = None;

    while entries.len() < MAX_ARCHIVE_ENTRIES {
        if read_exact_or_eof(&mut *reader, &mut header).is_none() {
            break;
        }
        if header.iter().all(|&b| b == 0) {
            zero_blocks += 1;
            if zero_blocks >= 2 {
                break;
            }
            continue;
        }
        zero_blocks = 0;

        let size = parse_tar_octal(&header[124..136])?;
        let typeflag = header[156];
        let raw_name = cstr_utf8(&header[0..100]);
        let prefix = cstr_utf8(&header[345..500]);
        let full_name = if let Some(over) = long_name_override.take() {
            over
        } else if !prefix.is_empty() {
            format!("{prefix}/{raw_name}")
        } else {
            raw_name
        };

        let padded_size = size.div_ceil(512).saturating_mul(512);
        if typeflag == b'L' && size <= 16_384 {
            // GNU LongLink filename block
            let mut name_buf = vec![0u8; padded_size as usize];
            if read_exact_or_eof(&mut *reader, &mut name_buf).is_none() {
                break;
            }
            let len = (size as usize).min(name_buf.len());
            long_name_override = Some(cstr_utf8(&name_buf[..len]));
            continue;
        }

        // Skip entry payload bytes
        if padded_size > 0 && std::io::copy(&mut (&mut *reader).take(padded_size), &mut std::io::sink()).is_err() {
            break;
        }

        // Ignore PAX extended header meta entries (`x` / `g`)
        if matches!(typeflag, b'x' | b'g') || full_name.is_empty() {
            continue;
        }
        let is_dir = typeflag == b'5' || full_name.ends_with('/');
        entries.push(ArchiveEntry {
            path: full_name,
            uncompressed_size: size,
            compressed_size: size,
            is_dir,
            method: if gzipped { "tar.gz" } else { "tar" }.to_owned(),
        });
    }

    (!entries.is_empty()).then_some(entries)
}

fn read_exact_or_eof(r: &mut dyn Read, buf: &mut [u8]) -> Option<()> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => return None,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    Some(())
}

fn parse_tar_octal(slice: &[u8]) -> Option<u64> {
    if slice.first().is_some_and(|&b| b & 0x80 != 0) {
        // GNU base-256 binary size
        let mut val = 0u64;
        for &b in &slice[1..] {
            val = val.checked_shl(8)?.saturating_add(u64::from(b));
        }
        return Some(val);
    }
    let s = std::str::from_utf8(slice)
        .ok()?
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if s.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(s, 8).ok()
}

fn cstr_utf8(slice: &[u8]) -> String {
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..end]).into_owned()
}

/// Parses RFC 4180 CSV/TSV text into headers + bounded data rows.
pub fn parse_csv_table(text: &str, delimiter: u8, max_rows: usize) -> CsvTableData {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut all_rows: Vec<Vec<String>> = Vec::new();
    let mut cur_row: Vec<String> = Vec::new();
    let mut cur_field = String::new();
    let mut in_quotes = false;
    let bytes = clean.as_bytes();
    let mut i = 0usize;
    let mut total_data_rows = 0usize;
    let mut truncated = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_quotes {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    cur_field.push('"');
                    i += 2;
                } else {
                    in_quotes = false;
                    i += 1;
                }
            } else {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += 1;
                }
                cur_field.push_str(&clean[start..i]);
            }
        } else if b == b'"' && cur_field.is_empty() {
            in_quotes = true;
            i += 1;
        } else if b == delimiter {
            cur_row.push(std::mem::take(&mut cur_field));
            i += 1;
        } else if b == b'\r' || b == b'\n' {
            if b == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            cur_row.push(std::mem::take(&mut cur_field));
            if !(cur_row.len() == 1 && cur_row[0].is_empty()) {
                if all_rows.is_empty() {
                    all_rows.push(std::mem::take(&mut cur_row));
                } else {
                    total_data_rows += 1;
                    if all_rows.len() <= max_rows {
                        all_rows.push(std::mem::take(&mut cur_row));
                    } else {
                        truncated = true;
                        cur_row.clear();
                    }
                }
            } else {
                cur_row.clear();
            }
        } else {
            let start = i;
            i += 1;
            while i < bytes.len() {
                let next = bytes[i];
                if next == delimiter || next == b'\r' || next == b'\n' {
                    break;
                }
                i += 1;
            }
            cur_field.push_str(&clean[start..i]);
        }
    }
    if !cur_field.is_empty() || !cur_row.is_empty() {
        cur_row.push(cur_field);
        if all_rows.is_empty() {
            all_rows.push(cur_row);
        } else {
            total_data_rows += 1;
            if all_rows.len() <= max_rows {
                all_rows.push(cur_row);
            } else {
                truncated = true;
            }
        }
    }

    if all_rows.is_empty() {
        return CsvTableData::default();
    }
    let headers = all_rows.remove(0);
    CsvTableData {
        headers,
        rows: all_rows,
        total_rows: total_data_rows,
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_magic_bytes_for_images_archives_and_binaries() {
        assert_eq!(
            detect_file_type(Path::new("x.bin"), &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            ("PNG 图片", FilePreviewCategory::Image)
        );
        assert_eq!(
            detect_file_type(Path::new("doc.pdf"), b"%PDF-1.7\n"),
            ("PDF 文档", FilePreviewCategory::Binary)
        );
        assert_eq!(
            detect_file_type(Path::new("app.tar.gz"), &[0x1F, 0x8B, 0x08]),
            ("TAR.GZ 压缩包", FilePreviewCategory::Archive)
        );
        assert_eq!(
            detect_file_type(Path::new("plugins.zip"), b"PK\x03\x04\x14\x00"),
            ("ZIP 压缩包", FilePreviewCategory::Archive)
        );
    }

    #[test]
    fn parses_csv_with_quotes_and_extracts_hex_and_strings() {
        let csv = "\u{feff}Host,Port,Title\r\n10.0.0.1,443,\"Hello, \"\"World\"\"\"\r\n10.0.0.2,8080,Admin\n";
        let tbl = parse_csv_table(csv, b',', 100);
        assert_eq!(tbl.headers, vec!["Host", "Port", "Title"]);
        assert_eq!(tbl.rows.len(), 2);
        assert_eq!(tbl.rows[0][2], "Hello, \"World\"");
        assert_eq!(tbl.total_rows, 2);
        assert!(!tbl.truncated);

        let raw = b"\x00\x01HelloWorld\x00\xFFTest1234\x00";
        let hex = format_hex_dump(raw, 64);
        assert_eq!(hex.len(), 2);
        assert_eq!(hex[0].offset, 0);
        assert!(hex[0].ascii.contains("HelloWorld"));
        let strs = extract_printable_strings(raw, 4, 20);
        assert_eq!(strs, vec![(2, "HelloWorld".to_owned()), (14, "Test1234".to_owned())]);
        assert_eq!(compute_sha256_hex(b"").len(), 64);
    }

    #[test]
    fn parses_minimal_zip_and_tar_gz_archives() {
        // Minimal valid stored ZIP with 1 file "hello.txt" ("hi")
        let name = b"hello.txt";
        let data = b"hi";
        let mut zip = Vec::new();
        // Local file header (30 + name + data)
        zip.extend_from_slice(b"PK\x03\x04");
        zip.extend_from_slice(&20u16.to_le_bytes()); // version
        zip.extend_from_slice(&0u16.to_le_bytes()); // flags
        zip.extend_from_slice(&0u16.to_le_bytes()); // stored
        zip.extend_from_slice(&0u32.to_le_bytes()); // mod time/date
        zip.extend_from_slice(&0u32.to_le_bytes()); // crc
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(name);
        zip.extend_from_slice(data);
        let cd_offset = zip.len() as u32;
        // Central directory header
        zip.extend_from_slice(b"PK\x01\x02");
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(data.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(&0u32.to_le_bytes());
        zip.extend_from_slice(name);
        let cd_size = (zip.len() as u32) - cd_offset;
        // EOCD
        zip.extend_from_slice(b"PK\x05\x06");
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&1u16.to_le_bytes());
        zip.extend_from_slice(&cd_size.to_le_bytes());
        zip.extend_from_slice(&cd_offset.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());

        let entries = list_zip_entries(&zip).expect("parse zip");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "hello.txt");
        assert_eq!(entries[0].uncompressed_size, 2);
        assert_eq!(entries[0].method, "Stored");

        // Minimal USTAR .tar.gz with 1 file "demo/a.txt" (size 4)
        let mut tar_raw = vec![0u8; 2048];
        tar_raw[0..10].copy_from_slice(b"demo/a.txt");
        tar_raw[124..135].copy_from_slice(b"00000000004");
        tar_raw[156] = b'0';
        tar_raw[257..262].copy_from_slice(b"ustar");
        tar_raw[512..516].copy_from_slice(b"test");
        let mut gz_encoder =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gz_encoder, &tar_raw).expect("write tar");
        let gz_bytes = gz_encoder.finish().expect("finish gz");

        let tar_entries = list_tar_entries(&gz_bytes, true).expect("parse tar.gz");
        assert_eq!(tar_entries.len(), 1);
        assert_eq!(tar_entries[0].path, "demo/a.txt");
        assert_eq!(tar_entries[0].uncompressed_size, 4);
    }

    #[test]
    fn archive_tree_builds_hierarchy_compacts_single_child_dirs_and_aggregates_sizes() {
        let entries = vec![
            ArchiveEntry {
                path: "META-INF/MANIFEST.MF".to_owned(),
                uncompressed_size: 110,
                compressed_size: 107,
                is_dir: false,
                method: "Deflate".to_owned(),
            },
            ArchiveEntry {
                path: "META-INF/".to_owned(),
                uncompressed_size: 0,
                compressed_size: 0,
                is_dir: true,
                method: "Stored".to_owned(),
            },
            ArchiveEntry {
                path: "org/".to_owned(),
                uncompressed_size: 0,
                compressed_size: 0,
                is_dir: true,
                method: "Stored".to_owned(),
            },
            ArchiveEntry {
                path: "org/yaml/".to_owned(),
                uncompressed_size: 0,
                compressed_size: 0,
                is_dir: true,
                method: "Stored".to_owned(),
            },
            ArchiveEntry {
                path: "org/yaml/snakeyaml/Yaml.class".to_owned(),
                uncompressed_size: 4000,
                compressed_size: 1500,
                is_dir: false,
                method: "Deflate".to_owned(),
            },
            ArchiveEntry {
                path: "org/yaml/snakeyaml/Dumper.class".to_owned(),
                uncompressed_size: 2000,
                compressed_size: 800,
                is_dir: false,
                method: "Deflate".to_owned(),
            },
            ArchiveEntry {
                path: "README.md".to_owned(),
                uncompressed_size: 50,
                compressed_size: 40,
                is_dir: false,
                method: "Deflate".to_owned(),
            },
        ];

        let tree = ArchiveTree::from_entries(&entries);
        assert_eq!(tree.total_files, 4);
        assert_eq!(tree.total_uncompressed, 6160);
        // Folders sort before files: META-INF, org/yaml/snakeyaml, README.md
        assert_eq!(tree.roots.len(), 3);
        assert_eq!(tree.roots[0].name, "META-INF");
        assert!(tree.roots[0].is_dir);
        assert_eq!(tree.roots[0].file_count, 1);
        assert_eq!(tree.roots[0].uncompressed_size, 110);

        // Single-child chain org -> yaml -> snakeyaml is compacted into one clean node!
        assert_eq!(tree.roots[1].name, "org/yaml/snakeyaml");
        assert_eq!(tree.roots[1].full_path, "org/yaml/snakeyaml/");
        assert_eq!(tree.roots[1].file_count, 2);
        assert_eq!(tree.roots[1].uncompressed_size, 6000);
        assert_eq!(tree.roots[1].compressed_size, 2300);

        assert_eq!(tree.roots[2].name, "README.md");
        assert!(!tree.roots[2].is_dir);

        // Multiple root items -> starts collapsed for a clean overview
        let mut expanded = tree.default_expanded();
        assert!(expanded.is_empty());
        assert_eq!(tree.visible_rows(&expanded).len(), 3);

        // Expanding `org/yaml/snakeyaml/` reveals its 2 sorted children at depth 1
        expanded.insert("org/yaml/snakeyaml/".to_owned());
        let rows = tree.visible_rows(&expanded);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[2].name, "Dumper.class");
        assert_eq!(rows[2].depth, 1);
        assert_eq!(rows[3].name, "Yaml.class");
        assert_eq!(rows[3].depth, 1);

        // Single-root archive auto-expands top folder
        let single_root = ArchiveTree::from_entries(&[ArchiveEntry {
            path: "plugin/index.js".to_owned(),
            uncompressed_size: 18,
            compressed_size: 18,
            is_dir: false,
            method: "Stored".to_owned(),
        }]);
        let def_exp = single_root.default_expanded();
        assert!(def_exp.contains("plugin/"));
        let rows = single_root.visible_rows(&def_exp);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "plugin");
        assert_eq!(rows[1].name, "index.js");
        assert_eq!(rows[1].depth, 1);
    }
}
