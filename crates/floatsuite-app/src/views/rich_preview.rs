//! Winc-style rich read-only file previewers for non-text and structured workspace files:
//! - **Images** (PNG, JPEG, GIF, WebP, BMP, ICO) with zoom controls (`适应` / `50%` / `100%` / `200%`)
//! - **Archives** (`.zip`, `.jar`, `.war`, `.apk`, `.docx`, `.xlsx`, `.tar`, `.tar.gz`, `.tgz`) with searchable entry table
//! - **CSV / TSV Tables** with instant Winc table preview & `表格 | 源码` toggle
//! - **Binary / Security Inspector** (magic-byte file type, SHA-256 fingerprint, virtualized 16-byte Hex+ASCII dump, and searchable printable `strings`)

use std::borrow::Cow;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cpui::{Bitmap, IconName, Scrollbar, Sizing, Ui, accesskit};
use floatsuite_core::file_preview::{
    ArchiveEntry, ArchiveTree, ArchiveTreeRow, CsvTableData, FilePreviewCategory, HexDumpRow,
    compute_sha256_hex, csv_delimiter_for_path, detect_file_type, extract_printable_strings,
    format_byte_size, format_hex_dump, list_tar_entries, list_zip_entries, parse_csv_table,
};

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if nb.len() > hb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

fn cmp_ignore_ascii_case(a: &str, b: &str) -> std::cmp::Ordering {
    a.bytes()
        .map(|x| x.to_ascii_lowercase())
        .cmp(b.bytes().map(|x| x.to_ascii_lowercase()))
        .then_with(|| a.cmp(b))
}

use crate::state::FileTabState;

/// Maximum bytes read fully into memory for image decoding, archive TOC, and SHA-256 hashing.
const MAX_FULL_INSPECT_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum bytes converted into Hex rows and printable strings (instant O(1) virtualized render).
const MAX_HEX_AND_STRINGS_BYTES: usize = 64 * 1024;
/// Maximum printable strings kept for UI display.
const MAX_STRINGS_ITEMS: usize = 600;
/// Maximum CSV/TSV rows rendered in table preview mode.
const MAX_CSV_PREVIEW_ROWS: usize = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RichPreviewSubView {
    #[default]
    Primary,
    Hex,
    Strings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageZoom {
    #[default]
    Fit,
    Percent(u16),
}

#[derive(Debug, Clone)]
pub enum RichPreviewPayload {
    Image {
        format_label: String,
        width: u32,
        height: u32,
        bitmap: Bitmap,
    },
    Archive {
        format_label: String,
        entries: Vec<ArchiveEntry>,
        tree: ArchiveTree,
        expanded_dirs: HashSet<String>,
        selected_path: Option<String>,
        total_uncompressed: u64,
    },
    Binary {
        type_label: String,
    },
}

#[derive(Debug, Clone)]
pub struct RichFilePreview {
    pub file_size: u64,
    pub sha256: Option<String>,
    pub hex_truncated: bool,
    pub hex_rows: Vec<HexDumpRow>,
    pub strings: Vec<(usize, String)>,
    pub payload: RichPreviewPayload,
    pub view_tab: RichPreviewSubView,
    pub image_zoom: ImageZoom,
    pub filter: String,
}

impl RichFilePreview {
    pub fn type_label(&self) -> &str {
        match &self.payload {
            RichPreviewPayload::Image { format_label, .. } => format_label,
            RichPreviewPayload::Archive { format_label, .. } => format_label,
            RichPreviewPayload::Binary { type_label } => type_label,
        }
    }

    pub fn has_primary_view(&self) -> bool {
        matches!(
            self.payload,
            RichPreviewPayload::Image { .. } | RichPreviewPayload::Archive { .. }
        )
    }
}

/// Actions emitted by the rich file previewer back to the workbench host.
#[derive(Debug, Clone)]
pub enum RichPreviewAction {
    OpenInDefaultApp(PathBuf),
    RevealInFileManager(PathBuf),
    CopyText { text: String, notice: String },
}

/// Returns `true` when `path`'s extension indicates an image or archive that should ALWAYS open
/// in the rich previewer rather than as a plain-text code file.
pub fn is_rich_preview_extension(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let name_low = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    name_low.ends_with(".tar.gz")
        || matches!(
            ext.as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "webp"
                | "bmp"
                | "ico"
                | "zip"
                | "jar"
                | "war"
                | "apk"
                | "ipa"
                | "whl"
                | "tar"
                | "tgz"
                | "7z"
                | "rar"
                | "pdf"
                | "docx"
                | "xlsx"
                | "pptx"
                | "dmg"
                | "exe"
                | "dll"
                | "wasm"
                | "class"
                | "mp4"
                | "mov"
                | "mp3"
                | "wav"
                | "flac"
        )
}

/// Decodes a local non-text / image / archive file into an in-memory [`RichFilePreview`].
/// Called exclusively during `open_file_tab` / file-change sync — never inside `App::ui`.
pub fn load_rich_file_preview(path: &Path) -> Result<RichFilePreview, String> {
    let meta = fs::metadata(path).map_err(|e| format!("读取文件失败: {e}"))?;
    let file_size = meta.len();

    let (bytes, read_full) = if file_size <= MAX_FULL_INSPECT_BYTES {
        let data = fs::read(path).map_err(|e| format!("读取文件失败: {e}"))?;
        (data, true)
    } else {
        let mut f = File::open(path).map_err(|e| format!("读取文件失败: {e}"))?;
        let mut buf = vec![0u8; MAX_HEX_AND_STRINGS_BYTES];
        let n = f.read(&mut buf).map_err(|e| format!("读取文件失败: {e}"))?;
        buf.truncate(n);
        (buf, false)
    };

    let (type_label, category) = detect_file_type(path, &bytes);
    let sha256 = read_full.then(|| compute_sha256_hex(&bytes));
    let hex_truncated = file_size as usize > MAX_HEX_AND_STRINGS_BYTES;
    let hex_slice = &bytes[..bytes.len().min(MAX_HEX_AND_STRINGS_BYTES)];
    let hex_rows = format_hex_dump(hex_slice, MAX_HEX_AND_STRINGS_BYTES);
    let strings = extract_printable_strings(hex_slice, 4, MAX_STRINGS_ITEMS);

    let payload = match category {
        FilePreviewCategory::Image if read_full => match decode_image_to_bitmap(&bytes) {
            Some((bitmap, width, height)) => RichPreviewPayload::Image {
                format_label: type_label.to_owned(),
                width,
                height,
                bitmap,
            },
            None => RichPreviewPayload::Binary {
                type_label: type_label.to_owned(),
            },
        },
        FilePreviewCategory::Archive if read_full => {
            let name_low = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            let parsed = if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
                list_zip_entries(&bytes)
            } else if bytes.starts_with(&[0x1F, 0x8B]) {
                list_tar_entries(&bytes, true)
            } else if name_low.ends_with(".tar")
                || (bytes.len() > 262 && &bytes[257..262] == b"ustar")
            {
                list_tar_entries(&bytes, false)
            } else {
                None
            };
            match parsed {
                Some(entries) => {
                    let tree = ArchiveTree::from_entries(&entries);
                    let expanded_dirs = tree.default_expanded();
                    let total_uncompressed = tree.total_uncompressed;
                    RichPreviewPayload::Archive {
                        format_label: type_label.to_owned(),
                        entries,
                        tree,
                        expanded_dirs,
                        selected_path: None,
                        total_uncompressed,
                    }
                }
                None => RichPreviewPayload::Binary {
                    type_label: type_label.to_owned(),
                },
            }
        }
        _ => RichPreviewPayload::Binary {
            type_label: type_label.to_owned(),
        },
    };

    let view_tab = match payload {
        RichPreviewPayload::Image { .. } | RichPreviewPayload::Archive { .. } => {
            RichPreviewSubView::Primary
        }
        RichPreviewPayload::Binary { .. } => RichPreviewSubView::Hex,
    };

    Ok(RichFilePreview {
        file_size,
        sha256,
        hex_truncated,
        hex_rows,
        strings,
        payload,
        view_tab,
        image_zoom: ImageZoom::Fit,
        filter: String::new(),
    })
}

fn decode_image_to_bitmap(bytes: &[u8]) -> Option<(Bitmap, u32, u32)> {
    // Fast path for PNG directly via cpui
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
        && let Ok(bmp) = Bitmap::from_png(bytes)
    {
        let (w, h) = bmp.size();
        return Some((bmp, w, h));
    }
    // General path for JPEG, GIF, WebP, BMP, ICO, or non-standard PNGs
    let dyn_img = image::load_from_memory(bytes).ok()?;
    let rgba = dyn_img.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 || w > 16_384 || h > 16_384 {
        return None;
    }
    let bmp = Bitmap::from_rgba(w, h, rgba.into_raw())?;
    Some((bmp, w, h))
}

/// Renders a Winc-style rich read-only preview surface directly on `t.background` (zero grey bars).
pub fn show_rich_file_preview(
    path: &Path,
    preview: &mut RichFilePreview,
    ui: &mut Ui<'_>,
) -> Option<RichPreviewAction> {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let mut action: Option<RichPreviewAction> = None;
    let mut path_hasher = DefaultHasher::new();
    path.hash(&mut path_hasher);
    let path_hash = path_hasher.finish();

    let reveal_label = if cfg!(target_os = "macos") {
        "在访达中显示"
    } else {
        "显示所在目录"
    };
    let size_text = format_byte_size(preview.file_size);
    let summary_meta = match &preview.payload {
        RichPreviewPayload::Image {
            format_label,
            width,
            height,
            ..
        } => format!("{format_label} · {width}×{height} · {size_text}"),
        RichPreviewPayload::Archive {
            format_label,
            tree,
            total_uncompressed,
            ..
        } => {
            if tree.total_dirs > 0 {
                format!(
                    "{format_label} · {} 文件 · {} 目录 · 解压后 {}（原文件 {size_text}）",
                    tree.total_files,
                    tree.total_dirs,
                    format_byte_size(*total_uncompressed)
                )
            } else {
                format!(
                    "{format_label} · {} 文件 · 解压后 {}（原文件 {size_text}）",
                    tree.total_files,
                    format_byte_size(*total_uncompressed)
                )
            }
        }
        RichPreviewPayload::Binary { type_label } => {
            format!("{type_label} · {size_text}")
        }
    };
    let header_icon = match &preview.payload {
        RichPreviewPayload::Image { .. } => IconName::FileImage,
        RichPreviewPayload::Archive { .. } => IconName::Folder,
        RichPreviewPayload::Binary { .. } => IconName::FileText,
    };
    let has_primary = preview.has_primary_view();
    let primary_tab_label = match &preview.payload {
        RichPreviewPayload::Image { .. } => "图片预览",
        RichPreviewPayload::Archive { .. } => "归档目录",
        RichPreviewPayload::Binary { .. } => "预览",
    };

    ui.column().fill().min_w(0).bg(t.background).children(|ui| {
        // 1) Slim Winc action header directly on `t.background` (no grey background bar).
        // Uses wrapping `ui.flow()` so zoom / SHA-256 / open buttons never slice off narrow panes.
        let top_avail_w = ui.available_width();
        let meta_max_w = (top_avail_w - 40.0).clamp(120.0, 320.0);
        ui.flow()
            .w_fill()
            .min_w(0)
            .min_h(40)
            .px(14)
            .py(6)
            .gap_x(8)
            .gap_y(5)
            .items_center()
            .children(|ui| {
                ui.row()
                    .min_w(0)
                    .max_w(meta_max_w)
                    .gap(6)
                    .items_center()
                    .overflow_hidden()
                    .children(|ui| {
                        ui.icon(header_icon).size(15).text_color(t.accent);
                        ui.row().min_w(0).overflow_hidden().children(|ui| {
                            ui.text(&summary_meta)
                                .text_size(12.0)
                                .truncate()
                                .tooltip(summary_meta.as_str());
                        });
                    });

                // Sub-view mode segmented switcher
                let seg_bg = t.accent.alpha(if is_dark { 0.22 } else { 0.12 });
                ui.row().gap(2).items_center().children(|ui| {
                    let modes: Vec<(RichPreviewSubView, &str)> = if has_primary {
                        vec![
                            (RichPreviewSubView::Primary, primary_tab_label),
                            (RichPreviewSubView::Hex, "Hex"),
                            (RichPreviewSubView::Strings, "字符串"),
                        ]
                    } else {
                        vec![
                            (RichPreviewSubView::Hex, "Hex"),
                            (RichPreviewSubView::Strings, "字符串"),
                        ]
                    };
                    for (sub, lbl) in modes {
                        let active = preview.view_tab == sub;
                        ui.row()
                            .rounded(6)
                            .when(active, |r| r.bg(seg_bg))
                            .children(|ui| {
                                let clicked = if active {
                                    let mut act_t = ui.theme();
                                    act_t.foreground = t.accent;
                                    ui.with_theme(act_t, |ui| {
                                        ui.button(lbl).small().ghost().aria_label(lbl).clicked()
                                    })
                                } else {
                                    ui.button(lbl).small().ghost().aria_label(lbl).clicked()
                                };
                                if clicked {
                                    preview.view_tab = sub;
                                }
                            });
                    }
                });

                let wide_single_row = if matches!(preview.payload, RichPreviewPayload::Image { .. })
                    && preview.view_tab == RichPreviewSubView::Primary
                {
                    top_avail_w >= 920.0
                } else {
                    top_avail_w >= 720.0
                };
                if wide_single_row {
                    ui.spacer();
                }

                // Image zoom buttons when viewing Image
                if matches!(preview.payload, RichPreviewPayload::Image { .. })
                    && preview.view_tab == RichPreviewSubView::Primary
                {
                    ui.row().gap(2).items_center().children(|ui| {
                        for (z, lbl) in [
                            (ImageZoom::Fit, "适应"),
                            (ImageZoom::Percent(50), "50%"),
                            (ImageZoom::Percent(100), "100%"),
                            (ImageZoom::Percent(200), "200%"),
                        ] {
                            let active = preview.image_zoom == z;
                            ui.row()
                                .rounded(6)
                                .when(active, |r| r.bg(seg_bg))
                                .children(|ui| {
                                    if ui
                                        .button(lbl)
                                        .small()
                                        .ghost()
                                        .aria_label(format_args!("图片缩放 {lbl}"))
                                        .clicked()
                                    {
                                        preview.image_zoom = z;
                                    }
                                });
                        }
                    });
                }

                if let Some(hash) = preview.sha256.as_ref()
                    && ui
                        .button("SHA-256")
                        .icon(IconName::Copy)
                        .small()
                        .ghost()
                        .aria_label("复制文件 SHA-256")
                        .tooltip(format_args!("复制 SHA-256: {hash}"))
                        .clicked()
                {
                    action = Some(RichPreviewAction::CopyText {
                        text: hash.clone(),
                        notice: "已复制文件 SHA-256".to_owned(),
                    });
                }
                if ui
                    .button(reveal_label)
                    .icon(IconName::FolderOpen)
                    .small()
                    .ghost()
                    .aria_label(reveal_label)
                    .clicked()
                {
                    action = Some(RichPreviewAction::RevealInFileManager(path.to_path_buf()));
                }
                if ui
                    .button("默认程序打开")
                    .icon(IconName::ExternalLink)
                    .small()
                    .outline()
                    .aria_label("使用系统默认程序打开")
                    .clicked()
                {
                    action = Some(RichPreviewAction::OpenInDefaultApp(path.to_path_buf()));
                }
            });
        ui.row().w_fill().h(1).bg(t.border);

        // 2) Body surface
        match preview.view_tab {
            RichPreviewSubView::Primary => match &mut preview.payload {
                RichPreviewPayload::Image {
                    width,
                    height,
                    bitmap,
                    ..
                } => {
                    let avail_w = (ui.available_width() - 64.0).max(160.0);
                    let avail_h = (avail_w * 0.72).clamp(260.0, 620.0);
                    let fw = (*width).max(1) as f32;
                    let fh = (*height).max(1) as f32;
                    let (dw, dh) = match preview.image_zoom {
                        ImageZoom::Fit => {
                            let scale = (avail_w / fw).min(avail_h / fh).min(1.0);
                            ((fw * scale).round().max(16.0), (fh * scale).round().max(16.0))
                        }
                        ImageZoom::Percent(pct) => {
                            let s = f32::from(pct) / 100.0;
                            ((fw * s).round().max(16.0), (fh * s).round().max(16.0))
                        }
                    };
                    let inner_min_w = (ui.available_width() - 48.0).max(160.0);
                    ui.scroll()
                        .fill()
                        .both_axes()
                        .p(24)
                        .scrollbar(Scrollbar::Auto)
                        .children(|ui| {
                            ui.column()
                                .min_w(inner_min_w)
                                .items_center()
                                .gap(12)
                                .children(|ui| {
                                    ui.column()
                                        .p(10)
                                        .rounded(10)
                                        .bg(t.background)
                                        .border(1.0, t.border)
                                        .children(|ui| {
                                            ui.image(bitmap)
                                                .size(dw, dh)
                                                .alt("图片预览");
                                        });
                                    if let Some(hash) = preview.sha256.as_deref() {
                                        ui.text(format_args!("SHA-256  {hash}"))
                                            .text_size(11.0)
                                            .mono()
                                            .muted()
                                            .selectable();
                                    }
                                });
                        });
                }
                RichPreviewPayload::Archive {
                    entries,
                    tree,
                    expanded_dirs,
                    selected_path,
                    ..
                } => {
                    show_archive_tree_body(
                        path_hash,
                        entries,
                        tree,
                        expanded_dirs,
                        selected_path,
                        &mut preview.filter,
                        &mut action,
                        ui,
                    );
                }
                RichPreviewPayload::Binary { .. } => {
                    show_hex_dump_body(preview, ui);
                }
            },
            RichPreviewSubView::Hex => {
                show_hex_dump_body(preview, ui);
            }
            RichPreviewSubView::Strings => {
                show_strings_body(path_hash, preview, &mut action, ui);
            }
        }
    });

    action
}

fn archive_file_icon(name: &str) -> IconName {
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "rs" | "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" | "py" | "java" | "class" | "kt"
        | "kts" | "go" | "c" | "h" | "cpp" | "cc" | "hpp" | "cs" | "php" | "rb" | "sh" | "bash"
        | "zsh" | "html" | "htm" | "css" | "scss" | "sql" | "swift" | "dart" | "vue" | "svelte" => {
            IconName::FileCode
        }
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg" => IconName::FileImage,
        "json" | "toml" | "yaml" | "yml" | "xml" | "ini" | "conf" | "cfg" | "properties"
        | "mf" | "plist" | "env" => IconName::FileConfig,
        _ => IconName::FileText,
    }
}

#[derive(Default)]
struct ArchiveViewCache {
    entries_ptr: usize,
    entries_len: usize,
    total_files: usize,
    total_dirs: usize,
    expanded_rev: u64,
    expanded_len: usize,
    visible_rows: Option<Arc<Vec<ArchiveTreeRow>>>,
    query: String,
    filtered_indices: Option<Arc<Vec<usize>>>,
}

#[allow(clippy::too_many_arguments)]
fn show_archive_tree_body(
    path_hash: u64,
    entries: &[ArchiveEntry],
    tree: &ArchiveTree,
    expanded_dirs: &mut HashSet<String>,
    selected_path: &mut Option<String>,
    filter: &mut String,
    action: &mut Option<RichPreviewAction>,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let query = filter.trim();
    let is_searching = !query.is_empty();
    let entries_ptr = entries.as_ptr() as usize;
    let entries_len = entries.len();
    let total_files = tree.total_files;
    let total_dirs = tree.total_dirs;
    let expanded_len = expanded_dirs.len();
    let cache_key = ("archive_tree_cache", path_hash);

    let (visible_tree_rows, filtered_indices) =
        ui.local_mut(cache_key, ArchiveViewCache::default, |cache| {
        let base_changed = cache.entries_ptr != entries_ptr
            || cache.entries_len != entries_len
            || cache.total_files != total_files
            || cache.total_dirs != total_dirs;
        if base_changed {
            cache.entries_ptr = entries_ptr;
            cache.entries_len = entries_len;
            cache.total_files = total_files;
            cache.total_dirs = total_dirs;
            cache.visible_rows = None;
            cache.filtered_indices = None;
        }
        if is_searching {
            if cache.filtered_indices.is_none() || cache.query != query {
                let mut hits: Vec<usize> = entries
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| !e.is_dir && contains_ignore_ascii_case(&e.path, query))
                    .map(|(i, _)| i)
                    .collect();
                if hits.is_empty() {
                    hits = entries
                        .iter()
                        .enumerate()
                        .filter(|(_, e)| contains_ignore_ascii_case(&e.path, query))
                        .map(|(i, _)| i)
                        .collect();
                }
                hits.sort_by(|&a, &b| cmp_ignore_ascii_case(&entries[a].path, &entries[b].path));
                cache.query.clear();
                cache.query.push_str(query);
                cache.filtered_indices = Some(Arc::new(hits));
            }
            (None, cache.filtered_indices.as_ref().map(Arc::clone))
        } else {
            if cache.visible_rows.is_none() || cache.expanded_len != expanded_len {
                cache.expanded_len = expanded_len;
                cache.visible_rows = Some(Arc::new(tree.visible_rows(expanded_dirs)));
            }
            (cache.visible_rows.as_ref().map(Arc::clone), None)
        }
    });

    let filtered_len = filtered_indices.as_ref().map_or(0, |v| v.len());

    let mut toggle_dir: Option<String> = None;
    let mut click_select: Option<String> = None;
    let mut expand_all = false;
    let mut collapse_all = false;

    ui.column().fill().min_w(0).children(|ui| {
        // Sub-toolbar directly on `t.background` (Winc zero grey bar rule)
        let archive_bar_w = ui.available_width();
        let filter_w = if archive_bar_w < 540.0 { 160 } else { 260 };
        ui.flow()
            .w_fill()
            .min_w(0)
            .px(14)
            .py(7)
            .gap_x(8)
            .gap_y(5)
            .items_center()
            .children(|ui| {
                ui.text_input(filter)
                    .w(filter_w)
                    .placeholder("过滤归档内文件路径…")
                    .aria_label("过滤归档内文件路径");
                if is_searching {
                    ui.text(format_args!(
                        "匹配 {} / {} 个文件",
                        filtered_len,
                        tree.total_files
                    ))
                    .text_size(11.5)
                    .muted();
                } else if tree.total_dirs > 0 {
                    ui.text(format_args!(
                        "{} 目录 · {} 文件",
                        tree.total_dirs, tree.total_files
                    ))
                    .text_size(11.5)
                    .muted();
                } else {
                    ui.text(format_args!("共 {} 文件", tree.total_files))
                        .text_size(11.5)
                        .muted();
                }

                if archive_bar_w >= 720.0 {
                    ui.spacer();
                }

                if let Some(sel) = selected_path.as_deref()
                    && ui
                        .button("复制路径")
                        .icon(IconName::Copy)
                        .small()
                        .ghost()
                        .aria_label("复制选中归档路径")
                        .tooltip(format_args!("复制路径: {sel}"))
                        .clicked()
                {
                    *action = Some(RichPreviewAction::CopyText {
                        text: sel.to_owned(),
                        notice: format!("已复制归档路径 {sel}"),
                    });
                }

                if !is_searching && tree.total_dirs > 0 {
                    let all_collapsed = expanded_dirs.is_empty();
                    if ui
                        .button("展开全部")
                        .small()
                        .ghost()
                        .aria_label("全部展开归档目录")
                        .clicked()
                    {
                        expand_all = true;
                    }
                    if ui
                        .button("折叠全部")
                        .small()
                        .ghost()
                        .disabled(all_collapsed)
                        .aria_label("全部折叠归档目录")
                        .clicked()
                    {
                        collapse_all = true;
                    }
                }
            });
        ui.row().w_fill().h(1).bg(t.border);

        // Column header directly on `t.background`
        ui.row()
            .w_fill()
            .h(28)
            .px(16)
            .gap(8)
            .items_center()
            .children(|ui| {
                ui.row().w_fill().min_w(0).children(|ui| {
                    ui.text(if is_searching { "文件路径" } else { "名称" })
                        .text_size(11.0)
                        .muted();
                });
                ui.row().w(92).justify_end().children(|ui| {
                    ui.text("原始大小").text_size(11.0).muted();
                });
                ui.row().w(92).justify_end().children(|ui| {
                    ui.text("压缩后").text_size(11.0).muted();
                });
                ui.row().w(76).justify_end().children(|ui| {
                    ui.text("方式").text_size(11.0).muted();
                });
            });
        ui.row().w_fill().h(1).bg(t.border);

        let sel_bg = t.accent.alpha(if is_dark { 0.18 } else { 0.09 });
        let guide_color = t.border.alpha(if is_dark { 0.45 } else { 0.65 });

        if is_searching {
            let filtered_ref = filtered_indices.as_deref().map(Vec::as_slice).unwrap_or(&[]);
            if filtered_ref.is_empty() {
                ui.column().fill().center().children(|ui| {
                    ui.text("没有匹配的归档条目").text_sm().muted();
                });
            } else {
                ui.list(filtered_ref.len())
                    .fill()
                    .row_height(28.0)
                    .scrollbar(Scrollbar::Auto)
                    .show(|ui, idx| {
                        let entry = &entries[filtered_ref[idx]];
                        let normalized: Cow<'_, str> = if entry.path.contains('\\') {
                            Cow::Owned(entry.path.replace('\\', "/"))
                        } else {
                            Cow::Borrowed(entry.path.as_str())
                        };
                        let trimmed = normalized.trim_end_matches('/');
                        let (dir_part, base_name) = match trimmed.rsplit_once('/') {
                            Some((d, b)) => (Some(d), b),
                            None => (None, trimmed),
                        };
                        let is_sel = selected_path.as_deref() == Some(entry.path.as_str());
                        let mut row_clicked = false;

                        ui.stack()
                            .w_fill()
                            .h(28)
                            .when(is_sel, |r| r.bg(sel_bg))
                            .when(!is_sel, |r| r.hover(|s| s.bg(t.muted)))
                            .children(|ui| {
                                ui.row()
                                    .w_fill()
                                    .h(28)
                                    .px(16)
                                    .gap(8)
                                    .items_center()
                                    .children(|ui| {
                                        ui.icon(if entry.is_dir {
                                            IconName::Folder
                                        } else {
                                            archive_file_icon(base_name)
                                        })
                                        .size(13.5)
                                        .text_color(if entry.is_dir {
                                            t.accent
                                        } else {
                                            t.muted_foreground
                                        });
                                        ui.row()
                                            .w_fill()
                                            .min_w(0)
                                            .gap(8)
                                            .items_center()
                                            .overflow_hidden()
                                            .children(|ui| {
                                                ui.text(base_name)
                                                    .text_size(12.0)
                                                    .mono()
                                                    .when(is_sel, |txt| txt.text_color(t.accent));
                                                if let Some(dir) = dir_part {
                                                    ui.text(format_args!("{dir}/"))
                                                        .text_size(11.0)
                                                        .mono()
                                                        .muted()
                                                        .w_fill()
                                                        .truncate();
                                                }
                                            });
                                        ui.row().w(92).justify_end().children(|ui| {
                                            ui.text(if entry.is_dir {
                                                "-".to_owned()
                                            } else {
                                                format_byte_size(entry.uncompressed_size)
                                            })
                                            .text_size(11.5)
                                            .mono()
                                            .muted();
                                        });
                                        ui.row().w(92).justify_end().children(|ui| {
                                            ui.text(if entry.is_dir {
                                                "-".to_owned()
                                            } else {
                                                format_byte_size(entry.compressed_size)
                                            })
                                            .text_size(11.5)
                                            .mono()
                                            .muted();
                                        });
                                        ui.row().w(76).justify_end().children(|ui| {
                                            ui.text(if entry.is_dir {
                                                "目录"
                                            } else {
                                                entry.method.as_str()
                                            })
                                            .text_size(11.0)
                                            .muted();
                                        });
                                    });
                                let hit = ui
                                    .canvas(Sizing::FILL, Sizing::FILL)
                                    .aria_role(accesskit::Role::Button)
                                    .aria_label(format_args!("归档条目 {}", entry.path))
                                    .paint(|_| {});
                                if hit.clicked() {
                                    row_clicked = true;
                                }
                            });

                        if row_clicked {
                            click_select = Some(entry.path.clone());
                        }
                    });
            }
        } else {
            let vis_rows = visible_tree_rows.as_deref().map(Vec::as_slice).unwrap_or(&[]);
            if vis_rows.is_empty() {
                ui.column().fill().center().children(|ui| {
                    ui.text("归档为空").text_sm().muted();
                });
            } else {
                ui.list(vis_rows.len())
                    .fill()
                    .row_height(28.0)
                    .scrollbar(Scrollbar::Auto)
                    .show(|ui, idx| {
                        let row = &vis_rows[idx];
                    let is_sel = selected_path.as_deref() == Some(row.full_path.as_str());
                    let mut row_clicked = false;

                    ui.stack()
                        .w_fill()
                        .h(28)
                        .when(is_sel, |r| r.bg(sel_bg))
                        .when(!is_sel, |r| r.hover(|s| s.bg(t.muted)))
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .h(28)
                                .px(16)
                                .gap(8)
                                .items_center()
                                .children(|ui| {
                                    // Tree name column with ancestor vertical indent guides
                                    ui.row()
                                        .w_fill()
                                        .h(28)
                                        .min_w(0)
                                        .items_center()
                                        .overflow_hidden()
                                        .children(|ui| {
                                            for _ in 0..row.depth {
                                                ui.row()
                                                    .w(18)
                                                    .h(28)
                                                    .pl(7)
                                                    .items_center()
                                                    .children(|ui| {
                                                        ui.row().w(1).h(28).bg(guide_color);
                                                    });
                                            }
                                            ui.row()
                                                .w(16)
                                                .h(28)
                                                .center()
                                                .children(|ui| {
                                                    if row.is_dir && row.has_children {
                                                        ui.icon(if row.is_expanded {
                                                            IconName::ChevronDown
                                                        } else {
                                                            IconName::ChevronRight
                                                        })
                                                        .size(12)
                                                        .text_color(t.muted_foreground);
                                                    }
                                                });
                                            ui.row().w(4);
                                            ui.icon(if row.is_dir {
                                                if row.is_expanded {
                                                    IconName::FolderOpen
                                                } else {
                                                    IconName::Folder
                                                }
                                            } else {
                                                archive_file_icon(&row.name)
                                            })
                                            .size(14)
                                            .text_color(if row.is_dir {
                                                t.accent
                                            } else {
                                                t.muted_foreground
                                            });
                                            ui.row().w(6);
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .gap(7)
                                                .items_center()
                                                .overflow_hidden()
                                                .children(|ui| {
                                                    if row.is_dir {
                                                        ui.text(row.name.as_str())
                                                            .text_size(12.5)
                                                            .when(is_sel, |txt| {
                                                                txt.text_color(t.accent)
                                                            })
                                                            .truncate();
                                                        if row.file_count > 0 {
                                                            ui.text(format_args!(
                                                                "{} 文件",
                                                                row.file_count
                                                            ))
                                                            .text_size(10.5)
                                                            .muted();
                                                        }
                                                    } else {
                                                        ui.text(row.name.as_str())
                                                            .text_size(12.0)
                                                            .mono()
                                                            .when(is_sel, |txt| {
                                                                txt.text_color(t.accent)
                                                            })
                                                            .truncate();
                                                    }
                                                });
                                        });

                                    ui.row().w(92).justify_end().children(|ui| {
                                        ui.text(if row.is_dir && row.file_count == 0 {
                                            "-".to_owned()
                                        } else {
                                            format_byte_size(row.uncompressed_size)
                                        })
                                        .text_size(11.5)
                                        .mono()
                                        .muted();
                                    });
                                    ui.row().w(92).justify_end().children(|ui| {
                                        ui.text(if row.is_dir && row.file_count == 0 {
                                            "-".to_owned()
                                        } else {
                                            format_byte_size(row.compressed_size)
                                        })
                                        .text_size(11.5)
                                        .mono()
                                        .muted();
                                    });
                                    ui.row().w(76).justify_end().children(|ui| {
                                        ui.text(if row.is_dir {
                                            "目录"
                                        } else {
                                            row.method.as_str()
                                        })
                                        .text_size(11.0)
                                        .muted();
                                    });
                                });

                            let hit = ui
                                .canvas(Sizing::FILL, Sizing::FILL)
                                .aria_role(accesskit::Role::Button)
                                .aria_label(format_args!(
                                    "{} {}",
                                    if row.is_dir {
                                        "归档目录"
                                    } else {
                                        "归档文件"
                                    },
                                    row.full_path
                                ))
                                .paint(|_| {});
                            if hit.clicked() {
                                row_clicked = true;
                            }
                        });

                        if row_clicked {
                            click_select = Some(row.full_path.clone());
                            if row.is_dir && row.has_children {
                                toggle_dir = Some(row.full_path.clone());
                            }
                        }
                    });
            }
        }
    });

    let mut expanded_changed = false;
    if expand_all {
        *expanded_dirs = tree.all_dir_paths();
        expanded_changed = true;
    } else if collapse_all {
        expanded_dirs.clear();
        expanded_changed = true;
    }
    if let Some(dir) = toggle_dir {
        if !expanded_dirs.remove(&dir) {
            expanded_dirs.insert(dir);
        }
        expanded_changed = true;
    }
    if expanded_changed {
        ui.local_mut(cache_key, ArchiveViewCache::default, |cache| {
            cache.expanded_rev = cache.expanded_rev.wrapping_add(1);
            cache.visible_rows = None;
        });
    }
    if let Some(sel) = click_select {
        *selected_path = Some(sel);
    }
}

fn show_hex_dump_body(preview: &RichFilePreview, ui: &mut Ui<'_>) {
    let t = ui.theme();
    ui.column().fill().min_w(0).children(|ui| {
        ui.row()
            .w_fill()
            .min_w(0)
            .px(14)
            .py(7)
            .gap(10)
            .items_center()
            .overflow_hidden()
            .children(|ui| {
                ui.row().w_fill().min_w(0).overflow_hidden().children(|ui| {
                    if let Some(hash) = preview.sha256.as_deref() {
                        ui.text(format_args!("SHA-256: {hash}"))
                            .text_size(11.0)
                            .mono()
                            .muted()
                            .truncate()
                            .tooltip(format_args!("SHA-256: {hash}"));
                    } else {
                        ui.text("大文件快速模式（跳过全量 SHA-256）")
                            .text_size(11.0)
                            .muted()
                            .truncate();
                    }
                });
                if preview.hex_truncated {
                    ui.text("仅展示前 64 KiB 十六进制数据")
                        .text_size(11.0)
                        .muted();
                }
            });
        ui.row().w_fill().h(1).bg(t.border);

        if preview.hex_rows.is_empty() {
            ui.column().fill().center().children(|ui| {
                ui.text("文件为空（0 B）").text_sm().muted();
            });
        } else {
            let row_count = preview.hex_rows.len();
            let hex_avail_w = ui.available_width();
            let hex_content_w = hex_avail_w.max(620.0);
            if hex_avail_w < 620.0 {
                ui.scroll()
                    .flex_row()
                    .fill()
                    .min_w(0)
                    .scrollbar(Scrollbar::Auto)
                    .children(|ui| {
                        ui.list(row_count)
                            .w(hex_content_w)
                            .h_fill()
                            .row_height(22.0)
                            .scrollbar(Scrollbar::Auto)
                            .show(|ui, idx| {
                                let row = &preview.hex_rows[idx];
                                ui.row()
                                    .w(hex_content_w)
                                    .h(22)
                                    .px(14)
                                    .gap(14)
                                    .items_center()
                                    .hover(|s| s.bg(t.muted))
                                    .children(|ui| {
                                        ui.text(format_args!("{:08x}", row.offset))
                                            .text_size(12.0)
                                            .mono()
                                            .text_color(t.accent);
                                        ui.text(&row.hex_left).text_size(12.0).mono();
                                        ui.text(&row.hex_right).text_size(12.0).mono();
                                        ui.text(&row.ascii).text_size(12.0).mono().muted();
                                    });
                            });
                    });
            } else {
                ui.list(row_count)
                    .fill()
                    .row_height(22.0)
                    .scrollbar(Scrollbar::Auto)
                    .show(|ui, idx| {
                        let row = &preview.hex_rows[idx];
                        ui.row()
                            .w_fill()
                            .h(22)
                            .px(16)
                            .gap(14)
                            .items_center()
                            .hover(|s| s.bg(t.muted))
                            .children(|ui| {
                                ui.text(format_args!("{:08x}", row.offset))
                                    .text_size(12.0)
                                    .mono()
                                    .text_color(t.accent);
                                ui.text(&row.hex_left).text_size(12.0).mono();
                                ui.text(&row.hex_right).text_size(12.0).mono();
                                ui.text(&row.ascii)
                                    .text_size(12.0)
                                    .mono()
                                    .muted();
                            });
                    });
            }
        }
    });
}

#[derive(Default)]
struct StringsFilterCache {
    strings_ptr: usize,
    strings_len: usize,
    query: String,
    indices: Option<Arc<Vec<usize>>>,
}

fn show_strings_body(
    path_hash: u64,
    preview: &mut RichFilePreview,
    action: &mut Option<RichPreviewAction>,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let query = preview.filter.trim();
    let filtered_indices: Option<Arc<Vec<usize>>> = if query.is_empty() {
        None
    } else {
        let ptr = preview.strings.as_ptr() as usize;
        let len = preview.strings.len();
        ui.local_mut(
            ("strings_filter_cache", path_hash),
            StringsFilterCache::default,
            |cache| {
                if cache.indices.is_none()
                    || cache.strings_ptr != ptr
                    || cache.strings_len != len
                    || cache.query != query
                {
                    let hits: Vec<usize> = preview
                        .strings
                        .iter()
                        .enumerate()
                        .filter(|(_, (_, s))| contains_ignore_ascii_case(s, query))
                        .map(|(i, _)| i)
                        .collect();
                    cache.strings_ptr = ptr;
                    cache.strings_len = len;
                    cache.query.clear();
                    cache.query.push_str(query);
                    cache.indices = Some(Arc::new(hits));
                }
                cache.indices.as_ref().map(Arc::clone)
            },
        )
    };
    let match_len = filtered_indices
        .as_ref()
        .map_or(preview.strings.len(), |v| v.len());

    ui.column().fill().min_w(0).children(|ui| {
        let str_bar_w = ui.available_width();
        ui.flow()
            .w_fill()
            .min_w(0)
            .px(14)
            .py(7)
            .gap_x(8)
            .gap_y(5)
            .items_center()
            .children(|ui| {
                ui.text_input(&mut preview.filter)
                    .w(if str_bar_w < 500.0 { 160 } else { 260 })
                    .placeholder("搜索可打印字符串（长度 ≥ 4）…")
                    .aria_label("搜索二进制字符串");
                ui.text(format_args!(
                    "匹配 {} / {} 条（前 64 KiB）",
                    match_len,
                    preview.strings.len()
                ))
                .text_size(11.5)
                .muted();
            });
        ui.row().w_fill().h(1).bg(t.border);

        if match_len == 0 {
            ui.column().fill().center().children(|ui| {
                ui.text("未提取到匹配的可打印字符串").text_sm().muted();
            });
        } else {
            ui.list(match_len)
                .fill()
                .row_height(24.0)
                .scrollbar(Scrollbar::Auto)
                .show(|ui, idx| {
                    let real_idx = filtered_indices.as_deref().map_or(idx, |v| v[idx]);
                    let (offset, text) = &preview.strings[real_idx];
                    ui.row()
                        .w_fill()
                        .h(24)
                        .px(16)
                        .gap(12)
                        .items_center()
                        .hover(|s| s.bg(t.muted))
                        .children(|ui| {
                            ui.text(format_args!("0x{offset:06x}"))
                                .text_size(11.5)
                                .mono()
                                .text_color(t.accent);
                            ui.row()
                                .w_fill()
                                .min_w(0)
                                .overflow_hidden()
                                .children(|ui| {
                                    ui.text(text.as_str())
                                        .text_size(12.0)
                                        .mono()
                                        .truncate();
                                });
                            if ui
                                .button("复制")
                                .icon(IconName::Copy)
                                .icon_only()
                                .small()
                                .ghost()
                                .aria_label("复制字符串")
                                .tooltip("复制此字符串")
                                .clicked()
                            {
                                *action = Some(RichPreviewAction::CopyText {
                                    text: text.clone(),
                                    notice: "已复制字符串".to_owned(),
                                });
                            }
                        });
                });
        }
    });
}

#[derive(Default)]
struct CachedCsvSlot {
    rev: u64,
    data: Option<Arc<CsvTableData>>,
    filter_query: String,
    filtered_rows: Option<Arc<Vec<usize>>>,
}

/// Renders a clean, searchable Winc data table for `.csv` / `.tsv` files (zero per-frame re-parse).
pub fn show_csv_table_view(file: &mut FileTabState, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let delimiter = csv_delimiter_for_path(&file.path).unwrap_or(b',');
    let mut hasher = DefaultHasher::new();
    file.path.hash(&mut hasher);
    let path_hash = hasher.finish();
    let rev = file.content_rev;
    let query = file.csv_filter.trim();

    let (table, filtered_rows): (Arc<CsvTableData>, Option<Arc<Vec<usize>>>) = ui.local_mut(
        ("csv_table_cache", path_hash),
        CachedCsvSlot::default,
        |slot| {
            if slot.data.is_none() || slot.rev != rev {
                slot.data = Some(Arc::new(parse_csv_table(
                    &file.content,
                    delimiter,
                    MAX_CSV_PREVIEW_ROWS,
                )));
                slot.rev = rev;
                slot.filtered_rows = None;
            }
            let tbl = Arc::clone(slot.data.as_ref().expect("csv cache populated"));
            let filtered = if query.is_empty() {
                None
            } else {
                if slot.filtered_rows.is_none() || slot.filter_query != query {
                    let hits: Vec<usize> = tbl
                        .rows
                        .iter()
                        .enumerate()
                        .filter(|(_, row)| {
                            row.iter()
                                .any(|cell| contains_ignore_ascii_case(cell, query))
                        })
                        .map(|(i, _)| i)
                        .collect();
                    slot.filter_query.clear();
                    slot.filter_query.push_str(query);
                    slot.filtered_rows = Some(Arc::new(hits));
                }
                slot.filtered_rows.as_ref().map(Arc::clone)
            };
            (tbl, filtered)
        },
    );
    let shown_rows = filtered_rows.as_ref().map_or(table.rows.len(), |v| v.len());

    let col_count = table.headers.len().max(1);
    let col_w = ((ui.available_width() - 72.0) / col_count as f32).clamp(110.0, 260.0);

    ui.column().fill().bg(t.background).children(|ui| {
        ui.row()
            .w_fill()
            .px(16)
            .py(8)
            .gap(10)
            .items_center()
            .children(|ui| {
                ui.text_input(&mut file.csv_filter)
                    .w(260)
                    .placeholder("筛选表格内容…")
                    .aria_label("筛选 CSV 表格内容");
                if table.truncated {
                    ui.text(format_args!(
                        "{} 列 · 显示 {} / {} 行（仅展示前 {MAX_CSV_PREVIEW_ROWS} 行）",
                        table.headers.len(),
                        shown_rows,
                        table.total_rows
                    ))
                    .text_size(11.5)
                    .muted();
                } else {
                    ui.text(format_args!(
                        "{} 列 · 显示 {} / {} 行",
                        table.headers.len(),
                        shown_rows,
                        table.total_rows
                    ))
                    .text_size(11.5)
                    .muted();
                }
            });
        ui.row().w_fill().h(1).bg(t.border);

        if table.headers.is_empty() {
            ui.column().fill().center().children(|ui| {
                ui.text("空白表格文件").text_sm().muted();
            });
        } else {
            // Header row
            ui.row()
                .w_fill()
                .h(30)
                .px(12)
                .gap(8)
                .items_center()
                .overflow_hidden()
                .children(|ui| {
                    ui.row().w(44).justify_end().children(|ui| {
                        ui.text("#").text_size(11.0).muted();
                    });
                    for hdr in &table.headers {
                        ui.row().w(col_w).overflow_hidden().children(|ui| {
                            ui.text(hdr.as_str()).text_size(11.5).truncate();
                        });
                    }
                });
            ui.row().w_fill().h(1).bg(t.border);

            ui.list(shown_rows)
                .fill()
                .row_height(26.0)
                .scrollbar(Scrollbar::Auto)
                .show(|ui, vis_idx| {
                    let row_idx = filtered_rows.as_deref().map_or(vis_idx, |v| v[vis_idx]);
                    let row = &table.rows[row_idx];
                    ui.row()
                        .w_fill()
                        .h(26)
                        .px(12)
                        .gap(8)
                        .items_center()
                        .overflow_hidden()
                        .hover(|s| s.bg(t.muted))
                        .children(|ui| {
                            ui.row().w(44).justify_end().children(|ui| {
                                ui.text(format_args!("{}", row_idx + 1))
                                    .text_size(11.0)
                                    .mono()
                                    .muted();
                            });
                            for ci in 0..table.headers.len() {
                                let cell = row.get(ci).map(String::as_str).unwrap_or("");
                                ui.row().w(col_w).overflow_hidden().children(|ui| {
                                    ui.text(cell).text_size(12.0).truncate();
                                });
                            }
                        });
                });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_alloc_ascii_helpers_match_lowercase_semantics() {
        let mut paths = vec![
            "META-INF/MANIFEST.MF",
            "com/Example/App.class",
            "com/example/app.class",
            "assets/图标.png",
            "Assets/Icon.png",
        ];
        let mut expected = paths.clone();
        paths.sort_by(|a, b| cmp_ignore_ascii_case(a, b));
        expected.sort_by(|a, b| {
            a.to_ascii_lowercase()
                .cmp(&b.to_ascii_lowercase())
                .then_with(|| a.cmp(b))
        });
        assert_eq!(paths, expected);

        assert!(contains_ignore_ascii_case("META-INF/MANIFEST.MF", "manifest"));
        assert!(contains_ignore_ascii_case("assets/图标.png", "图标"));
        assert!(!contains_ignore_ascii_case("abc", "abcd"));
    }
}
