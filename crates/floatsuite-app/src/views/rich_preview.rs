//! Winc-style rich read-only file previewers for non-text and structured workspace files:
//! - **Images** (PNG, JPEG, GIF, WebP, BMP, ICO) with zoom controls (`适应` / `50%` / `100%` / `200%`)
//! - **Archives** (`.zip`, `.jar`, `.war`, `.apk`, `.docx`, `.xlsx`, `.tar`, `.tar.gz`, `.tgz`) with searchable entry table
//! - **CSV / TSV Tables** with instant Winc table preview & `表格 | 源码` toggle
//! - **Binary / Security Inspector** (magic-byte file type, SHA-256 fingerprint, virtualized 16-byte Hex+ASCII dump, and searchable printable `strings`)

use std::collections::hash_map::DefaultHasher;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cpui::{Bitmap, IconName, Scrollbar, Ui};
use floatsuite_core::file_preview::{
    ArchiveEntry, CsvTableData, FilePreviewCategory, HexDumpRow, compute_sha256_hex,
    csv_delimiter_for_path, detect_file_type, extract_printable_strings, format_byte_size,
    format_hex_dump, list_tar_entries, list_zip_entries, parse_csv_table,
};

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
                    let total_uncompressed = entries.iter().map(|e| e.uncompressed_size).sum();
                    RichPreviewPayload::Archive {
                        format_label: type_label.to_owned(),
                        entries,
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
            entries,
            total_uncompressed,
        } => format!(
            "{format_label} · {} 项 · 解压后 {}（原文件 {size_text}）",
            entries.len(),
            format_byte_size(*total_uncompressed)
        ),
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

    ui.column().fill().bg(t.background).children(|ui| {
        // 1) Slim Winc action header directly on `t.background` (no grey background bar).
        ui.row()
            .w_fill()
            .h(40)
            .px(16)
            .gap(10)
            .items_center()
            .children(|ui| {
                ui.icon(header_icon).size(15).text_color(t.accent);
                ui.row().min_w(0).overflow_hidden().children(|ui| {
                    ui.text(&summary_meta).text_size(12.0).truncate();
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

                ui.spacer();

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
                                        .aria_label(format!("图片缩放 {lbl}"))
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
            RichPreviewSubView::Primary => match &preview.payload {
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
                    ui.scroll()
                        .fill()
                        .p(24)
                        .scrollbar(Scrollbar::Auto)
                        .children(|ui| {
                            ui.column()
                                .w_fill()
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
                RichPreviewPayload::Archive { entries, .. } => {
                    let query = preview.filter.trim().to_ascii_lowercase();
                    let filtered: Vec<&ArchiveEntry> = if query.is_empty() {
                        entries.iter().collect()
                    } else {
                        entries
                            .iter()
                            .filter(|e| e.path.to_ascii_lowercase().contains(&query))
                            .collect()
                    };
                    ui.column().fill().children(|ui| {
                        ui.row()
                            .w_fill()
                            .px(16)
                            .py(8)
                            .gap(10)
                            .items_center()
                            .children(|ui| {
                                ui.text_input(&mut preview.filter)
                                    .w(280)
                                    .placeholder("过滤归档内文件路径…")
                                    .aria_label("过滤归档内文件路径");
                                ui.text(format_args!(
                                    "显示 {} / {} 项",
                                    filtered.len(),
                                    entries.len()
                                ))
                                .text_size(11.5)
                                .muted();
                                ui.spacer();
                                if let Some(hash) = preview.sha256.as_deref() {
                                    let short = &hash[..16.min(hash.len())];
                                    ui.text(format_args!("SHA-256 {short}…"))
                                        .text_size(11.0)
                                        .mono()
                                        .muted();
                                }
                            });
                        ui.row().w_fill().h(1).bg(t.border);
                        // Table header
                        ui.row()
                            .w_fill()
                            .h(28)
                            .px(16)
                            .gap(8)
                            .items_center()
                            .children(|ui| {
                                ui.row().w_fill().min_w(0).children(|ui| {
                                    ui.text("路径").text_size(11.0).muted();
                                });
                                ui.row().w(90).justify_end().children(|ui| {
                                    ui.text("原始大小").text_size(11.0).muted();
                                });
                                ui.row().w(90).justify_end().children(|ui| {
                                    ui.text("压缩后").text_size(11.0).muted();
                                });
                                ui.row().w(72).justify_end().children(|ui| {
                                    ui.text("方式").text_size(11.0).muted();
                                });
                            });
                        ui.row().w_fill().h(1).bg(t.border);

                        let count = filtered.len();
                        if count == 0 {
                            ui.column().fill().center().children(|ui| {
                                ui.text("没有匹配的归档条目").text_sm().muted();
                            });
                        } else {
                            ui.list(count)
                                .fill()
                                .row_height(26.0)
                                .scrollbar(Scrollbar::Auto)
                                .show(|ui, idx| {
                                    let entry = filtered[idx];
                                    ui.row()
                                        .w_fill()
                                        .h(26)
                                        .px(16)
                                        .gap(8)
                                        .items_center()
                                        .hover(|s| s.bg(t.muted))
                                        .children(|ui| {
                                            ui.icon(if entry.is_dir {
                                                IconName::Folder
                                            } else {
                                                IconName::FileText
                                            })
                                            .size(13)
                                            .text_color(if entry.is_dir {
                                                t.accent
                                            } else {
                                                t.muted_foreground
                                            });
                                            ui.row()
                                                .w_fill()
                                                .min_w(0)
                                                .overflow_hidden()
                                                .children(|ui| {
                                                    ui.text(&entry.path)
                                                        .text_size(12.0)
                                                        .mono()
                                                        .truncate();
                                                });
                                            ui.row().w(90).justify_end().children(|ui| {
                                                ui.text(if entry.is_dir {
                                                    "-".to_owned()
                                                } else {
                                                    format_byte_size(entry.uncompressed_size)
                                                })
                                                .text_size(11.5)
                                                .mono()
                                                .muted();
                                            });
                                            ui.row().w(90).justify_end().children(|ui| {
                                                ui.text(if entry.is_dir {
                                                    "-".to_owned()
                                                } else {
                                                    format_byte_size(entry.compressed_size)
                                                })
                                                .text_size(11.5)
                                                .mono()
                                                .muted();
                                            });
                                            ui.row().w(72).justify_end().children(|ui| {
                                                ui.text(&entry.method)
                                                    .text_size(11.0)
                                                    .muted();
                                            });
                                        });
                                });
                        }
                    });
                }
                RichPreviewPayload::Binary { .. } => {
                    show_hex_dump_body(preview, ui);
                }
            },
            RichPreviewSubView::Hex => {
                show_hex_dump_body(preview, ui);
            }
            RichPreviewSubView::Strings => {
                show_strings_body(preview, &mut action, ui);
            }
        }
    });

    action
}

fn show_hex_dump_body(preview: &RichFilePreview, ui: &mut Ui<'_>) {
    let t = ui.theme();
    ui.column().fill().children(|ui| {
        ui.row()
            .w_fill()
            .px(16)
            .py(7)
            .gap(12)
            .items_center()
            .children(|ui| {
                if let Some(hash) = preview.sha256.as_deref() {
                    ui.text(format_args!("SHA-256: {hash}"))
                        .text_size(11.0)
                        .mono()
                        .muted()
                        .selectable();
                } else {
                    ui.text("大文件快速模式（跳过全量 SHA-256）")
                        .text_size(11.0)
                        .muted();
                }
                ui.spacer();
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
    });
}

fn show_strings_body(
    preview: &mut RichFilePreview,
    action: &mut Option<RichPreviewAction>,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let query = preview.filter.trim().to_ascii_lowercase();
    let filtered: Vec<&(usize, String)> = if query.is_empty() {
        preview.strings.iter().collect()
    } else {
        preview
            .strings
            .iter()
            .filter(|(_, s)| s.to_ascii_lowercase().contains(&query))
            .collect()
    };
    ui.column().fill().children(|ui| {
        ui.row()
            .w_fill()
            .px(16)
            .py(8)
            .gap(10)
            .items_center()
            .children(|ui| {
                ui.text_input(&mut preview.filter)
                    .w(280)
                    .placeholder("搜索可打印字符串（长度 ≥ 4）…")
                    .aria_label("搜索二进制字符串");
                ui.text(format_args!(
                    "匹配 {} / {} 条（前 64 KiB）",
                    filtered.len(),
                    preview.strings.len()
                ))
                .text_size(11.5)
                .muted();
            });
        ui.row().w_fill().h(1).bg(t.border);

        if filtered.is_empty() {
            ui.column().fill().center().children(|ui| {
                ui.text("未提取到匹配的可打印字符串").text_sm().muted();
            });
        } else {
            ui.list(filtered.len())
                .fill()
                .row_height(24.0)
                .scrollbar(Scrollbar::Auto)
                .show(|ui, idx| {
                    let (offset, text) = filtered[idx];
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
}

/// Renders a clean, searchable Winc data table for `.csv` / `.tsv` files (zero per-frame re-parse).
pub fn show_csv_table_view(file: &mut FileTabState, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let delimiter = csv_delimiter_for_path(&file.path).unwrap_or(b',');
    let mut hasher = DefaultHasher::new();
    file.path.hash(&mut hasher);
    let path_hash = hasher.finish();
    let rev = file.content_rev;

    let table: Arc<CsvTableData> = ui.local_mut(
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
            }
            Arc::clone(slot.data.as_ref().expect("csv cache populated"))
        },
    );

    let query = file.csv_filter.trim().to_ascii_lowercase();
    let filtered_rows: Vec<usize> = if query.is_empty() {
        (0..table.rows.len()).collect()
    } else {
        table
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.iter().any(|cell| cell.to_ascii_lowercase().contains(&query)))
            .map(|(i, _)| i)
            .collect()
    };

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
                let trunc_note = if table.truncated {
                    format!("（仅展示前 {MAX_CSV_PREVIEW_ROWS} 行）")
                } else {
                    String::new()
                };
                ui.text(format_args!(
                    "{} 列 · 显示 {} / {} 行{trunc_note}",
                    table.headers.len(),
                    filtered_rows.len(),
                    table.total_rows
                ))
                .text_size(11.5)
                .muted();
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

            ui.list(filtered_rows.len())
                .fill()
                .row_height(26.0)
                .scrollbar(Scrollbar::Auto)
                .show(|ui, vis_idx| {
                    let row_idx = filtered_rows[vis_idx];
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
