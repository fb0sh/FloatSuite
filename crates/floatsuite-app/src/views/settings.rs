//! Unified Winc Settings host (`TabKind::Settings`) and standalone `.floatsuite/config/*.toml`
//! host wrapper — both 100% driven by the exact same `toml_editor` engine (`[meta]` + `[layout]`).
//!
//! No form sections, presets, or controls are hardcoded outside the `.toml` files:
//! - Opening `.floatsuite/config` lists every `.toml` file inside `.floatsuite/config/` in the
//!   left rail and embeds `toml_editor::show_toml_visual_canvas` on the right.
//! - Opening any individual `.floatsuite/config/*.toml` tab renders `toml_editor::show_toml_editor_with_host`
//!   with the exact same `TomlHostBridge` slots & actions — guaranteed 100% WYSIWYG visual parity!

use std::hash::{Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cpui::{Color, FileDialog, IconName, Ui};
use floatsuite_core::workspace::{
    AiModelProfile, AiReasoningTierMapping, format_token_count_short, parse_token_count_input,
};

use crate::actions::{Cmd, build_keymap_for, cmd_shortcut_label};
use crate::file_dialog::DialogPurpose;
use crate::state::{
    AiConnectionTestStatus, CaExportFormat, FloatSuiteApp, ProxyState, SettingsSection, ThemeMode,
    TomlEditMode, build_theme,
};
use crate::views::ai_sidebar::format_token_count;
use crate::views::proxy::{
    ProxySettingsAction, apply_proxy_settings_action, show_proxy_downstreams_slot,
    show_proxy_host_overrides_slot, show_proxy_intercept_rules_slot,
    show_proxy_match_replace_slot, show_proxy_tls_passthrough_slot, show_proxy_upstream_slot,
};
use crate::views::toml_editor::{
    CachedTomlDoc, TomlEditorOutcome, TomlHostBridge, get_or_parse_toml_cached,
    show_toml_editor_with_host, show_toml_visual_canvas_cached,
};
use crate::views::{active_tab_bg, sidebar_bg, with_chrome_icons};

fn hash_path(p: &Path) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    p.hash(&mut h);
    h.finish()
}

/// Read-only host snapshot captured before borrowing `&mut FileTabState` for `TomlHostBridge`.
/// Borrows directly from disjoint fields of `FloatSuiteApp` (`updater`, `global_dir`, `ai`,
/// `browser`, `plugins`, `ca_cert_display`) so steady Settings frames do zero deep clones.
struct HostSlotSnapshot<'a> {
    doc_path_hash: u64,
    is_standalone: bool,
    is_dark: bool,
    ca_cert_path: &'a str,
    ca_cert_sha256: Option<&'a str>,
    theme_mode: ThemeMode,
    ai_test_status: &'a AiConnectionTestStatus,
    ai_active_model: String,
    ai_has_custom_profile: bool,
    ai_has_explicit_limits: bool,
    ai_model_profiles: &'a [AiModelProfile],
    ai_model_info: Option<Arc<crate::backend::AiModelInfo>>,
    ai_model_info_loading: bool,
    ai_model_info_not_found: bool,
    ai_model_info_error: Option<&'a str>,
    ai_models: Arc<Vec<String>>,
    ai_models_loading: bool,
    ai_save_notice: Option<&'a str>,
    doc_dirty: bool,
    doc_is_ai: bool,
    has_workspace: bool,
    workspace_trusted: bool,
    plugins: &'a [floatsuite_plugin::PluginInfo],
    global_catalog_count: usize,
    detected_browsers: &'a [floatsuite_core::browser::DetectedBrowser],
    browser_scanning: bool,
    preferred_browser: &'a str,
    custom_browser_path: &'a str,
    moli_path: &'a str,
    moli_release_base_url: &'a str,
    moli_downloading: bool,
    moli_download_bytes: u64,
    moli_download_total: Option<u64>,
    moli_download_stage: &'a str,
    browser_status_notice: Option<&'a str>,
    browser_last_error: Option<&'a str>,
    update_status: &'a crate::state::AppUpdateStatus,
    update_delivery: &'a floatsuite_core::updater::UpdateDelivery,
    update_percent: Option<u8>,
}

#[derive(Default)]
struct CachedUpdateNotesPreview {
    key: Option<(usize, usize, u64)>,
    preview: Arc<str>,
    truncated: bool,
}

enum UpdatesSettingsAction {
    CheckNow,
    Download { bypass_mirror: bool },
    CancelDownload,
    RestartNow,
    OpenReleasePage(String),
    OpenReleaseNotes,
    CopyVersionInfo,
    CopyContactEmail,
    CopyCaFingerprint(String),
}

enum BrowserSettingsAction {
    SetPreferred(String),
    SavePaths {
        custom_browser_path: String,
        moli_path: String,
        release_base_url: String,
    },
    Rescan,
    LaunchGui(Option<String>),
    DownloadMoli,
    CancelMoliDownload,
    UninstallMoli,
}

/// Interactive host slot events emitted during `render_slot` and applied after rendering.
#[derive(Default)]
struct HostSlotEvents {
    export_ca: bool,
    new_theme: Option<ThemeMode>,
    toggle_plugin: Option<String>,
    trust_workspace: bool,
    proxy_action: Option<ProxySettingsAction>,
    browser_action: Option<BrowserSettingsAction>,
    updates_action: Option<UpdatesSettingsAction>,
    refresh_ai_info: bool,
    apply_ai_recognized_params: bool,
    reset_ai_params_auto: bool,
    seed_current_model_profile: bool,
    ai_profiles_updated: Option<Vec<AiModelProfile>>,
    save_doc: bool,
    revert_doc: bool,
}

#[derive(Default)]
struct BrowserPathDraftState {
    initialized: bool,
    custom_path: String,
    synced_custom_path: String,
    moli_path: String,
    synced_moli_path: String,
    release_url: String,
    synced_release_url: String,
}

#[derive(Default)]
struct CachedMergedAiModels {
    key: Option<(usize, usize, u64)>,
    models: Arc<Vec<String>>,
}

fn cached_merged_ai_models(
    ui: &mut Ui<'_>,
    doc_path_hash: u64,
    discovered: &[String],
    profiles: &[AiModelProfile],
) -> Arc<Vec<String>> {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    discovered.len().hash(&mut h);
    for m in discovered {
        m.hash(&mut h);
    }
    profiles.len().hash(&mut h);
    for p in profiles {
        p.id.trim().hash(&mut h);
    }
    let key = (discovered.len(), profiles.len(), h.finish());
    ui.local_mut(
        ("settings_merged_ai_models", doc_path_hash),
        CachedMergedAiModels::default,
        |slot| {
            if slot.key != Some(key) {
                let mut seen: std::collections::HashSet<String> =
                    std::collections::HashSet::with_capacity(discovered.len() + profiles.len());
                for m in discovered {
                    seen.insert(m.to_ascii_lowercase());
                }
                let mut prepended: Vec<String> = Vec::new();
                for prof in profiles {
                    let id = prof.id.trim();
                    if !id.is_empty() && seen.insert(id.to_ascii_lowercase()) {
                        prepended.push(id.to_owned());
                    }
                }
                let mut merged = Vec::with_capacity(prepended.len() + discovered.len());
                // Match legacy `for prof { merged.insert(0, id) }` ordering in O(K + M).
                for id in prepended.into_iter().rev() {
                    merged.push(id);
                }
                merged.extend(discovered.iter().cloned());
                slot.models = Arc::new(merged);
                slot.key = Some(key);
            }
            Arc::clone(&slot.models)
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn capture_host_snapshot<'a>(
    ca_cert_path: &'a str,
    ca_cert_sha256: Option<&'a str>,
    theme_mode: ThemeMode,
    doc_section: Option<SettingsSection>,
    doc_path: &Path,
    is_standalone: bool,
    doc_dirty: bool,
    is_dark: bool,
    need_ai: bool,
    has_workspace: bool,
    workspace_trusted: bool,
    global_cfg: &'a floatsuite_core::workspace::WorkspaceConfig,
    ai: &'a crate::state::AiState,
    ai_model_info: Option<Arc<crate::backend::AiModelInfo>>,
    draft_ai_model: Option<&str>,
    draft_has_explicit_limits: bool,
    plugins: &'a crate::state::PluginsState,
    browser: &'a crate::state::BrowserState,
    updater: &'a crate::state::AppUpdaterState,
    ui: &mut Ui<'_>,
) -> HostSlotSnapshot<'a> {
    let doc_is_ai = doc_section == Some(SettingsSection::Ai);
    let include_ai = need_ai || doc_is_ai;
    let doc_path_hash = hash_path(doc_path);
    let ai_models = if include_ai {
        cached_merged_ai_models(ui, doc_path_hash, &ai.models, &global_cfg.ai_models)
    } else {
        Arc::new(Vec::new())
    };
    let active_model = draft_ai_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(global_cfg.ai_model.as_str())
        .to_owned();
    let ai_has_custom_profile = include_ai
        && !active_model.is_empty()
        && global_cfg.find_ai_model_profile(&active_model).is_some();
    HostSlotSnapshot {
        doc_path_hash,
        is_standalone,
        is_dark,
        ca_cert_path,
        ca_cert_sha256,
        theme_mode,
        ai_test_status: &ai.settings_draft.test_status,
        ai_active_model: active_model,
        ai_has_custom_profile,
        ai_has_explicit_limits: draft_has_explicit_limits,
        ai_model_profiles: global_cfg.ai_models.as_slice(),
        ai_model_info: if include_ai { ai_model_info } else { None },
        ai_model_info_loading: include_ai && ai.model_info_loading,
        ai_model_info_not_found: include_ai && ai.model_info_not_found,
        ai_model_info_error: if include_ai {
            ai.model_info_error.as_deref()
        } else {
            None
        },
        ai_models,
        ai_models_loading: include_ai && ai.models_loading,
        ai_save_notice: ai.settings_draft.save_notice.as_deref(),
        doc_dirty,
        doc_is_ai,
        has_workspace,
        workspace_trusted,
        plugins: plugins.list.as_slice(),
        global_catalog_count: plugins.global_catalog.len(),
        detected_browsers: browser.detected.as_slice(),
        browser_scanning: browser.scanning,
        preferred_browser: global_cfg.browser.preferred_browser.as_str(),
        custom_browser_path: global_cfg.browser.custom_browser_path.as_str(),
        moli_path: global_cfg.browser.moli_path.as_str(),
        moli_release_base_url: global_cfg.browser.moli_release_base_url.as_str(),
        moli_downloading: browser.downloading_moli,
        moli_download_bytes: browser.download_bytes,
        moli_download_total: browser.download_total,
        moli_download_stage: browser.download_stage.as_str(),
        browser_status_notice: browser.status_notice.as_deref(),
        browser_last_error: browser.last_error.as_deref(),
        update_status: &updater.status,
        update_delivery: &updater.delivery,
        update_percent: updater.download_percent(),
    }
}

fn render_host_slot(
    slot_id: &str,
    _label: Option<&str>,
    _description: Option<&str>,
    snap: &HostSlotSnapshot<'_>,
    proxy: &mut ProxyState,
    events: &mut HostSlotEvents,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    match slot_id {
        "ai.connection_status" => {
            ui.column().w_fill().gap(6).children(|ui| {
                if snap.doc_is_ai && snap.doc_dirty {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        if ui
                            .button("保存连接")
                            .small()
                            .outline()
                            .aria_label("保存 AI 连接配置")
                            .clicked()
                        {
                            events.save_doc = true;
                        }
                        if ui
                            .button("撤销修改")
                            .small()
                            .ghost()
                            .aria_label("撤销 AI 连接修改")
                            .clicked()
                        {
                            events.revert_doc = true;
                        }
                    });
                }
                match &snap.ai_test_status {
                    AiConnectionTestStatus::Idle => {
                        if !snap.doc_dirty
                            && let Some(notice) = snap.ai_save_notice
                        {
                            ui.text(format_args!("{notice}")).text_size(11.0).muted();
                        }
                    }
                    AiConnectionTestStatus::Testing => {
                        ui.text("正在测试连接并拉取 /models…")
                            .text_size(11.5)
                            .muted();
                    }
                    AiConnectionTestStatus::Ok {
                        model_count,
                        latency_ms,
                    } => {
                        ui.row().gap(6).items_center().children(|ui| {
                            ui.badge("连接成功").success();
                            ui.text(format_args!(
                                "已获取 {model_count} 个模型（{latency_ms} ms）"
                            ))
                            .text_size(11.5)
                            .muted();
                        });
                    }
                    AiConnectionTestStatus::Err(err) => {
                        ui.alert(format_args!("{err}"))
                            .title("连接测试失败")
                            .danger();
                    }
                }
            });
        }
        "ai.model_info" => {
            let active_model = snap.ai_active_model.trim();
            ui.column()
                .w_fill()
                .px(12)
                .py(10)
                .gap(8)
                .rounded(8)
                .bg(t.background)
                .border(1, t.border)
                .children(|ui| {
                    if let Some(info) = snap.ai_model_info.as_ref() {
                        let source_badge = if snap.ai_has_custom_profile {
                            "自定义配置"
                        } else if info.provider.contains("内置模型库") {
                            "内置模型库"
                        } else if info.provider == "自定义" {
                            "显式后缀"
                        } else {
                            "models.dev"
                        };
                        ui.row()
                            .w_fill()
                            .gap(6)
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                ui.row().gap(6).items_center().min_w(0).w_fill().children(|ui| {
                                    ui.icon(IconName::Check)
                                        .size(13)
                                        .text_color(t.accent);
                                    ui.text(format_args!("{} · {}", info.provider, info.name))
                                        .text_size(12.0)
                                        .font_medium()
                                        .truncate();
                                    ui.badge(source_badge);
                                });
                                with_chrome_icons(ui, |ui| {
                                    if ui
                                        .button("刷新参数")
                                        .icon(IconName::Refresh)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .loading(snap.ai_model_info_loading)
                                        .aria_label("刷新设置模型参数")
                                        .tooltip("强制重新查询 models.dev 参数")
                                        .clicked()
                                    {
                                        events.refresh_ai_info = true;
                                    }
                                });
                            });

                        // Structured capability badges (context, output, reasoning, vision, tools, price)
                        ui.flow().w_fill().gap(6).items_center().children(|ui| {
                            if let Some(ctx) = info.limit_context {
                                ui.badge(format!("上下文 {}", format_token_count(ctx)));
                            }
                            if let Some(out) = info.limit_output {
                                ui.badge(format!("最大输出 {}", format_token_count(out)));
                            }
                            if info.reasoning {
                                let label = if info.reasoning_options.is_empty() {
                                    "支持推理".to_owned()
                                } else {
                                    format!("推理: {}", info.reasoning_options.join("/"))
                                };
                                ui.badge(label);
                            }
                            if info.modalities_input.iter().any(|m| {
                                m.eq_ignore_ascii_case("image") || m.eq_ignore_ascii_case("vision")
                            }) {
                                ui.badge("支持图片");
                            }
                            if info.tool_call {
                                ui.badge("工具调用");
                            }
                            if let (Some(c_in), Some(c_out)) = (info.cost_input, info.cost_output) {
                                ui.badge(format!("${c_in:.2} / ${c_out:.2} / 1M"));
                            }
                        });

                        // Action row: one-click populate into form fields or reset to Auto (0)
                        ui.flow().w_fill().gap(8).items_center().children(|ui| {
                            if ui
                                .button("自动填入下方参数")
                                .icon(IconName::Zap)
                                .small()
                                .outline()
                                .aria_label("自动填入识别到的模型参数")
                                .tooltip("将识别到的上下文窗口、最大输出与推荐推理强度直接填入下方并保存")
                                .clicked()
                            {
                                events.apply_ai_recognized_params = true;
                            }
                            if snap.ai_has_explicit_limits
                                && ui
                                    .button("恢复自动 (0)")
                                    .small()
                                    .ghost()
                                    .aria_label("恢复模型参数为自动识别")
                                    .tooltip("将上下文窗口与最大输出重置为 0，切换模型时自动跟随目录")
                                    .clicked()
                            {
                                events.reset_ai_params_auto = true;
                            }
                            if !active_model.is_empty()
                                && !snap.ai_has_custom_profile
                                && ui
                                    .button("存为自定义配置")
                                    .icon(IconName::Plus)
                                    .small()
                                    .ghost()
                                    .aria_label("按识别结果创建自定义模型配置")
                                    .clicked()
                            {
                                events.seed_current_model_profile = true;
                            }
                        });
                    } else if snap.ai_model_info_loading {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.spinner();
                            ui.text(format_args!(
                                "正在识别模型「{}」的参数（models.dev + 内置模型库）…",
                                if active_model.is_empty() {
                                    "当前模型"
                                } else {
                                    active_model
                                }
                            ))
                            .text_size(11.5)
                            .muted();
                        });
                    } else {
                        ui.row()
                            .w_fill()
                            .gap(6)
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                ui.row().gap(6).items_center().min_w(0).w_fill().children(|ui| {
                                    ui.icon(IconName::Info)
                                        .size(13)
                                        .text_color(if snap.ai_model_info_error.is_some() {
                                            t.warning
                                        } else {
                                            t.muted_foreground
                                        });
                                    let status_msg = if let Some(err) = snap.ai_model_info_error {
                                        format!("models.dev 查询失败：{err}")
                                    } else if snap.ai_model_info_not_found && !active_model.is_empty() {
                                        format!("未在目录中匹配到「{active_model}」，请点击下方手动配置参数或重试")
                                    } else {
                                        "输入或选择模型 ID 后将自动识别上下文窗口、最大输出与推理档位".to_owned()
                                    };
                                    ui.text(status_msg).text_size(11.5).muted().w_fill();
                                });
                            });
                        ui.flow().w_fill().gap(8).items_center().children(|ui| {
                            if !active_model.is_empty()
                                && ui
                                    .button("重新识别")
                                    .icon(IconName::Refresh)
                                    .small()
                                    .outline()
                                    .aria_label("重新识别模型参数")
                                    .clicked()
                            {
                                events.refresh_ai_info = true;
                            }
                            if !active_model.is_empty()
                                && !snap.ai_has_custom_profile
                                && ui
                                    .button(format_args!("配置当前模型 ({active_model})"))
                                    .icon(IconName::Plus)
                                    .small()
                                    .ghost()
                                    .aria_label("为未识别模型创建自定义配置")
                                    .clicked()
                            {
                                events.seed_current_model_profile = true;
                            }
                        });
                    }
                });
        }
        "ai.model_profiles" => {
            show_ai_model_profiles_slot(snap, events, ui);
        }
        "proxy.intercept_rules" => {
            show_proxy_intercept_rules_slot(proxy, ui, &mut events.proxy_action);
        }
        "proxy.upstream_proxies" => {
            show_proxy_upstream_slot(proxy, ui, &mut events.proxy_action);
        }
        "proxy.downstreams" => {
            show_proxy_downstreams_slot(proxy, ui, &mut events.proxy_action);
        }
        "proxy.match_replace" => {
            show_proxy_match_replace_slot(proxy, ui, &mut events.proxy_action);
        }
        "proxy.tls_passthrough" => {
            show_proxy_tls_passthrough_slot(proxy, ui, &mut events.proxy_action);
        }
        "proxy.host_overrides" => {
            show_proxy_host_overrides_slot(proxy, ui, &mut events.proxy_action);
        }
        "proxy.ca_export" => {
            ui.row()
                .w_fill()
                .min_w(0)
                .items_center()
                .justify_between()
                .gap(12)
                .children(|ui| {
                    ui.column().gap(2).w_fill().min_w(0).children(|ui| {
                        ui.text("Root CA 证书").text_sm();
                        ui.text(format_args!("{}", snap.ca_cert_path))
                            .text_size(11.0)
                            .mono()
                            .muted()
                            .truncate();
                    });
                    if ui
                        .button("导出 CA 证书 (PEM)")
                        .icon(IconName::Shield)
                        .small()
                        .outline()
                        .aria_label("设置页导出 CA 证书")
                        .clicked()
                    {
                        events.export_ca = true;
                    }
                });
        }
        "workbench.appearance" => {
            ui.row()
                .w_fill()
                .min_w(0)
                .items_center()
                .justify_between()
                .gap(12)
                .children(|ui| {
                    ui.column().gap(2).w_fill().min_w(0).children(|ui| {
                        ui.text("界面外观").text_sm();
                        ui.text("在 Winc 浅色与深色浮岛主题之间切换（即时生效）")
                            .text_size(11.5)
                            .muted();
                    });
                    let mut mode = snap.theme_mode;
                    if ui
                        .segmented(&mut mode)
                        .small()
                        .aria_label("界面外观")
                        .children(|s| {
                            s.item(ThemeMode::Light, "浅色");
                            s.item(ThemeMode::Dark, "深色");
                        })
                    {
                        events.new_theme = Some(mode);
                    }
                });
        }
        "browser.engines" | "workbench.browser" => {
            let gui_browsers: Vec<&floatsuite_core::browser::DetectedBrowser> = snap
                .detected_browsers
                .iter()
                .filter(|b| b.supports_gui)
                .collect();
            let moli_bin = snap
                .detected_browsers
                .iter()
                .find(|b| b.kind == floatsuite_core::browser::BrowserKind::Moli);

            let browser_draft_key = ("wb_browser_paths", snap.doc_path_hash, snap.is_standalone);
            let (mut custom_path_buf, mut moli_path_buf, mut release_url_buf) = ui.local_mut(
                browser_draft_key,
                BrowserPathDraftState::default,
                |d| {
                    if !d.initialized {
                        d.initialized = true;
                        d.custom_path = snap.custom_browser_path.to_owned();
                        d.synced_custom_path = snap.custom_browser_path.to_owned();
                        d.moli_path = snap.moli_path.to_owned();
                        d.synced_moli_path = snap.moli_path.to_owned();
                        d.release_url = snap.moli_release_base_url.to_owned();
                        d.synced_release_url = snap.moli_release_base_url.to_owned();
                    } else {
                        if d.synced_custom_path != snap.custom_browser_path {
                            d.synced_custom_path = snap.custom_browser_path.to_owned();
                            d.custom_path = snap.custom_browser_path.to_owned();
                        }
                        if d.synced_moli_path != snap.moli_path {
                            d.synced_moli_path = snap.moli_path.to_owned();
                            d.moli_path = snap.moli_path.to_owned();
                        }
                        if d.synced_release_url != snap.moli_release_base_url {
                            d.synced_release_url = snap.moli_release_base_url.to_owned();
                            d.release_url = snap.moli_release_base_url.to_owned();
                        }
                    }
                    (
                        d.custom_path.clone(),
                        d.moli_path.clone(),
                        d.release_url.clone(),
                    )
                },
            );

            ui.column().w_fill().gap(14).children(|ui| {
                // 1) System GUI browsers (reuse installed Chrome / Edge / Brave / Chromium)
                ui.column().w_fill().min_w(0).gap(8).children(|ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .items_center()
                        .justify_between()
                        .gap(8)
                        .children(|ui| {
                            ui.column().gap(2).w_fill().min_w(0).children(|ui| {
                                ui.text("有界面代理浏览器（复用本机）").text_sm();
                                ui.text("以独立临时配置启动本机浏览器，自动挂载 FloatSuite 代理并忽略证书错误")
                                    .text_size(11.5)
                                    .muted();
                            });
                            ui.row().gap(6).items_center().children(|ui| {
                                if ui
                                    .button(if snap.browser_scanning { "扫描中..." } else { "重新扫描" })
                                    .icon(IconName::Refresh)
                                    .small()
                                    .ghost()
                                    .disabled(snap.browser_scanning)
                                    .aria_label("重新扫描本机浏览器")
                                    .clicked()
                                {
                                    events.browser_action = Some(BrowserSettingsAction::Rescan);
                                }
                                if ui
                                    .button("打开测试")
                                    .icon(IconName::Globe)
                                    .small()
                                    .outline()
                                    .disabled(gui_browsers.is_empty())
                                    .aria_label("立即打开默认代理浏览器")
                                    .clicked()
                                {
                                    events.browser_action =
                                        Some(BrowserSettingsAction::LaunchGui(None));
                                }
                            });
                        });

                    if gui_browsers.is_empty() {
                        ui.text("暂未自动检测到 Chrome / Edge / Brave / Chromium，可在下方手动填写浏览器可执行文件路径。")
                            .text_size(11.5)
                            .muted();
                    } else {
                        ui.flow().w_fill().gap_x(6).gap_y(6).children(|ui| {
                            let auto_sel = snap.preferred_browser.trim().is_empty();
                            if ui
                                .button(if auto_sel { "自动选择 ✓" } else { "自动选择" })
                                .small()
                                .when(auto_sel, |b| b.primary())
                                .when(!auto_sel, |b| b.outline())
                                .aria_label("默认浏览器 自动选择")
                                .clicked()
                            {
                                events.browser_action =
                                    Some(BrowserSettingsAction::SetPreferred(String::new()));
                            }
                            for b in &gui_browsers {
                                let is_sel = snap
                                    .preferred_browser
                                    .trim()
                                    .eq_ignore_ascii_case(&b.id);
                                let lbl = if is_sel {
                                    format!("{} ✓", b.name)
                                } else {
                                    b.name.clone()
                                };
                                if ui
                                    .button(lbl)
                                    .icon(IconName::Globe)
                                    .small()
                                    .when(is_sel, |btn| btn.primary())
                                    .when(!is_sel, |btn| btn.outline())
                                    .tooltip(b.path.display().to_string())
                                    .aria_label(format_args!("设 {} 为默认浏览器", b.name))
                                    .clicked()
                                {
                                    events.browser_action =
                                        Some(BrowserSettingsAction::SetPreferred(b.id.clone()));
                                }
                            }
                        });
                    }
                });

                ui.separator();

                // 2) Moli headless engine (on-demand download, NOT bundled by default)
                ui.column().w_fill().min_w(0).gap(8).children(|ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .items_center()
                        .justify_between()
                        .gap(8)
                        .children(|ui| {
                            ui.column().gap(2).w_fill().min_w(0).children(|ui| {
                                ui.row().gap(6).items_center().children(|ui| {
                                    ui.text("Moli 无头浏览器引擎（按需下载）").text_sm();
                                    if let Some(moli) = moli_bin {
                                        let ver = moli
                                            .version
                                            .as_deref()
                                            .unwrap_or("已安装");
                                        ui.badge(ver).tone(cpui::Tone::Success);
                                    } else {
                                        ui.badge("未安装").tone(cpui::Tone::Neutral);
                                    }
                                });
                                ui.text("默认不包含在安装包中；安装后可为插件 SDK (floatsuite.browser.*) 与 AI 助手提供低内存 SPA 动态渲染与网络追踪")
                                    .text_size(11.5)
                                    .muted();
                            });

                            ui.row().gap(6).items_center().children(|ui| {
                                if snap.moli_downloading {
                                    if ui
                                        .button("取消下载")
                                        .icon(IconName::Close)
                                        .small()
                                        .outline()
                                        .aria_label("取消下载 Moli")
                                        .clicked()
                                    {
                                        events.browser_action =
                                            Some(BrowserSettingsAction::CancelMoliDownload);
                                    }
                                } else {
                                    let dl_lbl = if moli_bin.is_some() {
                                        "更新 Moli"
                                    } else {
                                        "下载 Moli"
                                    };
                                    let btn = ui
                                        .button(dl_lbl)
                                        .icon(IconName::Download)
                                        .small()
                                        .aria_label("下载 Moli 无头引擎");
                                    let clicked = if moli_bin.is_some() {
                                        btn.outline().clicked()
                                    } else {
                                        btn.primary().clicked()
                                    };
                                    if clicked {
                                        events.browser_action =
                                            Some(BrowserSettingsAction::DownloadMoli);
                                    }
                                    if moli_bin.is_some_and(|m| m.managed)
                                        && ui
                                            .button("卸载")
                                            .icon(IconName::Trash)
                                            .small()
                                            .ghost()
                                            .aria_label("卸载托管的 Moli 引擎")
                                            .clicked()
                                    {
                                        events.browser_action =
                                            Some(BrowserSettingsAction::UninstallMoli);
                                    }
                                }
                            });
                        });

                    if let Some(moli) = moli_bin {
                        ui.text(format_args!(
                            "当前路径：{}{}",
                            moli.path.display(),
                            if moli.managed { "（FloatSuite 托管）" } else { "（外部）" }
                        ))
                        .text_size(11.0)
                        .mono()
                        .muted();
                    }

                    if snap.moli_downloading {
                        let mb_done = snap.moli_download_bytes as f64 / (1024.0 * 1024.0);
                        let progress_txt = match snap.moli_download_total {
                            Some(tot) if tot > 0 => {
                                let mb_tot = tot as f64 / (1024.0 * 1024.0);
                                let pct = ((snap.moli_download_bytes as f64 / tot as f64) * 100.0)
                                    .clamp(0.0, 100.0);
                                format!(
                                    "{} · {mb_done:.1} / {mb_tot:.1} MB ({pct:.0}%)",
                                    snap.moli_download_stage
                                )
                            }
                            _ => format!("{} · {mb_done:.1} MB", snap.moli_download_stage),
                        };
                        ui.text(progress_txt)
                            .text_size(11.5)
                            .text_color(t.accent);
                    }
                });

                ui.separator();

                // 3) Custom executable paths & mirror URL
                ui.column().w_fill().gap(8).children(|ui| {
                    ui.text("自定义路径与下载源（可选）").text_sm();
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text("本机浏览器").text_size(11.5).muted().w(84);
                        ui.text_input(&mut custom_path_buf)
                            .placeholder("可选：自定义 Chrome / Edge / Brave 可执行文件路径")
                            .mono()
                            .small()
                            .w_fill()
                            .aria_label("自定义图形浏览器路径");
                    });
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text("Moli 路径").text_size(11.5).muted().w(84);
                        ui.text_input(&mut moli_path_buf)
                            .placeholder("留空自动探测 ~/.floatsuite/bin/moli 或 PATH")
                            .mono()
                            .small()
                            .w_fill()
                            .aria_label("自定义 Moli 路径");
                    });
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text("Moli 下载源").text_size(11.5).muted().w(84);
                        ui.text_input(&mut release_url_buf)
                            .placeholder(floatsuite_core::browser::DEFAULT_MOLI_RELEASE_BASE_URL)
                            .mono()
                            .small()
                            .w_fill()
                            .aria_label("Moli Release 下载源");
                    });
                    ui.row().w_fill().justify_end().children(|ui| {
                        if ui
                            .button("保存浏览器路径")
                            .icon(IconName::Save)
                            .small()
                            .outline()
                            .aria_label("保存浏览器与 Moli 路径设置")
                            .clicked()
                        {
                            events.browser_action = Some(BrowserSettingsAction::SavePaths {
                                custom_browser_path: custom_path_buf.trim().to_owned(),
                                moli_path: moli_path_buf.trim().to_owned(),
                                release_base_url: release_url_buf.trim().to_owned(),
                            });
                        }
                    });
                });

                if let Some(err) = snap.browser_last_error {
                    ui.alert(err).danger();
                } else if let Some(notice) = snap.browser_status_notice {
                    ui.alert(notice);
                }
            });

            ui.local_mut(browser_draft_key, BrowserPathDraftState::default, |d| {
                d.custom_path = custom_path_buf;
                d.moli_path = moli_path_buf;
                d.release_url = release_url_buf;
            });
        }
        "workbench.shortcuts" => {
            let sheet_bg = if snap.is_dark {
                Color::hex(0x1b2029)
            } else {
                Color::hex(0xf8f9fb)
            };
            let bindings: [(&str, Cmd); 15] = [
                ("快速打开 (Quick Open)", Cmd::QuickOpen),
                ("全局搜索 (工作区)", Cmd::FindInFiles),
                ("文件内查找", Cmd::FindInFile),
                ("文件内替换", Cmd::ReplaceInFile),
                ("跳转到行", Cmd::GoToLine),
                ("切换 Proxy 拦截", Cmd::ToggleIntercept),
                ("新建 Request", Cmd::NewRepeater),
                ("发送 Request 请求", Cmd::SendRepeater),
                ("打开设置", Cmd::OpenSettings),
                ("切换 AI 助手面板", Cmd::ToggleAiPanel),
                ("折叠/展开侧栏", Cmd::ToggleSidebar),
                ("切换底部终端", Cmd::ToggleBottomTerminal),
                ("新建终端标签", Cmd::NewTerminal),
                ("保存当前标签页", Cmd::SaveActiveTab),
                ("关闭当前标签页", Cmd::CloseActiveTab),
            ];
            ui.column()
                .w_fill()
                .p(10)
                .gap(6)
                .rounded(8)
                .bg(sheet_bg)
                .children(|ui| {
                    for (label, cmd) in bindings {
                        let key_text = cmd_shortcut_label(ui, cmd);
                        ui.key(("shortcut_row", label), |ui| {
                            ui.row()
                                .w_fill()
                                .items_center()
                                .justify_between()
                                .children(|ui| {
                                    ui.text(label).text_size(12.0).muted();
                                    if !key_text.is_empty() {
                                        ui.kbd(format_args!("{key_text}"));
                                    }
                                });
                        });
                    }
                });
        }
        "plugins.list" => {
            if snap.has_workspace && !snap.workspace_trusted {
                ui.column().w_fill().gap(8).children(|ui| {
                    ui.text("当前工作区处于受限模式，插件均未加载。信任此工作区后可运行 .floatsuite/plugins/ 中的插件。")
                        .text_size(12.0)
                        .muted();
                    if ui
                        .button("信任此工作区")
                        .icon(IconName::Shield)
                        .small()
                        .primary()
                        .clicked()
                    {
                        events.trust_workspace = true;
                    }
                });
            } else if snap.plugins.is_empty() {
                let hint = if snap.global_catalog_count > 0 {
                    format!(
                        "当前工作区暂无已启用插件（全局插件库中有 {} 个可用插件，可在 Plugins 页或侧栏右键一键软链启用）",
                        snap.global_catalog_count
                    )
                } else {
                    "当前工作区暂无已启用的 .plugin/ 插件包（全局插件默认不自动继承）".to_owned()
                };
                ui.text(format_args!("{hint}")).text_size(12.0).muted();
            } else {
                ui.column().w_fill().gap(10).children(|ui| {
                    for (idx, p) in snap.plugins.iter().enumerate() {
                        let id = p.manifest.id.as_str();
                        let name = p.manifest.name.as_str();
                        let desc = p.manifest.description.as_str();
                        ui.key(("settings_plugin", id), |ui| {
                            if idx > 0 {
                                ui.separator();
                            }
                            let mut cur_enabled = p.enabled;
                            ui.row()
                                .w_fill()
                                .items_center()
                                .justify_between()
                                .gap(12)
                                .children(|ui| {
                                    ui.column().gap(2).w_fill().children(|ui| {
                                        ui.row().gap(6).items_center().children(|ui| {
                                            ui.text(name).text_sm();
                                            ui.text(format_args!("({id})"))
                                                .mono()
                                                .text_size(11.0)
                                                .muted();
                                        });
                                        if !desc.is_empty() {
                                            ui.text(desc).text_size(11.5).muted();
                                        }
                                    });
                                    if ui
                                        .switch(&mut cur_enabled, "")
                                        .aria_label(format_args!("启用插件 {id}"))
                                        .changed()
                                    {
                                        events.toggle_plugin = Some(id.to_owned());
                                    }
                                });
                        });
                    }
                });
            }
        }
        "updates.about_and_status" => {
            show_updates_about_slot(snap, events, ui);
        }
        _ => {}
    }
}

fn show_updates_about_slot(
    snap: &HostSlotSnapshot<'_>,
    events: &mut HostSlotEvents,
    ui: &mut Ui<'_>,
) {
    use crate::state::AppUpdateStatus;

    let t = ui.theme();
    let is_dark = snap.is_dark;
    let cur_ver = env!("CARGO_PKG_VERSION");
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let border_col = t.border.alpha(if is_dark { 0.55 } else { 0.7 });

    ui.column().w_fill().gap(12).children(|ui| {
        // 1) Winc-style flat About identity row (directly on t.background, no gray header bar)
        ui.row()
            .w_fill()
            .gap(10)
            .items_center()
            .flex_wrap()
            .children(|ui| {
                ui.column().w_fill().min_w(200).gap(2).children(|ui| {
                    ui.row().gap(8).items_center().flex_wrap().children(|ui| {
                        ui.text("FloatSuite")
                            .text_size(15)
                            .font_semibold()
                            .text_color(t.foreground);
                        ui.badge(format_args!("v{cur_ver}"));
                        ui.badge("GPL-3.0 + Commercial");
                    });
                    match snap.update_delivery {
                        floatsuite_core::updater::UpdateDelivery::SelfReplace(target) => {
                            ui.text(format_args!(
                                "{os}/{arch} · 支持应用内原子更新（{}）",
                                target.path().display()
                            ))
                            .text_size(11.5)
                            .muted()
                            .truncate();
                        }
                        floatsuite_core::updater::UpdateDelivery::DownloadOnly { reason } => {
                            ui.text(format_args!("{os}/{arch} · {reason}"))
                                .text_size(11.5)
                                .muted()
                                .truncate();
                        }
                    }
                });
                ui.row().gap(6).items_center().children(|ui| {
                    if ui
                        .button("复制版本信息")
                        .icon(IconName::Copy)
                        .small()
                        .ghost()
                        .aria_label("复制版本信息")
                        .clicked()
                    {
                        events.updates_action = Some(UpdatesSettingsAction::CopyVersionInfo);
                    }
                    if ui
                        .button("查看更新日志")
                        .icon(IconName::FileText)
                        .small()
                        .outline()
                        .aria_label("打开更新日志")
                        .clicked()
                    {
                        events.updates_action = Some(UpdatesSettingsAction::OpenReleaseNotes);
                    }
                });
            });

        // Subtle hairline separator
        ui.row().w_fill().h(1).bg(border_col);

        // 2) Software update live status & action row (shared state machine with status bar)
        let can_self_replace = snap.update_delivery.can_self_replace();
        ui.row()
            .w_fill()
            .gap(10)
            .items_center()
            .flex_wrap()
            .children(|ui| {
                ui.column().w_fill().min_w(220).gap(4).children(|ui| {
                    match snap.update_status {
                        AppUpdateStatus::Idle => {
                            ui.text("软件更新")
                                .text_size(13)
                                .font_medium()
                                .text_color(t.foreground);
                            ui.text("来源：GitHub Releases（fb0sh/FloatSuite）· 严格校验 SHA256SUMS.txt")
                                .text_size(11.5)
                                .muted();
                        }
                        AppUpdateStatus::Checking { .. } => {
                            ui.text("正在检查更新...")
                                .text_size(13)
                                .font_medium()
                                .text_color(t.accent);
                            ui.text("正在查询 GitHub Releases（若遇 API 限流将自动回退直连重定向）")
                                .text_size(11.5)
                                .muted();
                        }
                        AppUpdateStatus::UpToDate => {
                            ui.text(format_args!("当前已是最新版本（v{cur_ver}）"))
                                .text_size(13)
                                .font_medium()
                                .text_color(t.success);
                            ui.text("无需更新；可随时手动重新检查或切换预发布通道")
                                .text_size(11.5)
                                .muted();
                        }
                        AppUpdateStatus::CheckFailed(err) => {
                            ui.text("检查更新失败")
                                .text_size(13)
                                .font_medium()
                                .text_color(t.danger);
                            ui.text(err.as_str()).text_size(11.5).muted();
                        }
                        AppUpdateStatus::Available(rel) => {
                            let tag_kind = if rel.prerelease { "（预发布）" } else { "" };
                            ui.text(format_args!("发现新版本 v{}{tag_kind}", rel.version))
                                .text_size(13)
                                .font_semibold()
                                .text_color(t.accent);
                            if can_self_replace {
                                ui.text(format_args!(
                                    "更新包：{} · 支持断点续传与 SHA-256 校验",
                                    rel.asset_name
                                ))
                                .text_size(11.5)
                                .muted();
                            } else {
                                ui.text(format_args!(
                                    "点击右侧按钮在浏览器中打开发布页下载 v{}",
                                    rel.version
                                ))
                                .text_size(11.5)
                                .muted();
                            }
                        }
                        AppUpdateStatus::Downloading {
                            release,
                            downloaded,
                            total,
                            stage,
                        } => {
                            if let Some(p) = snap.update_percent {
                                ui.text(format_args!("正在更新至 v{} {p}%", release.version))
                                    .text_size(13)
                                    .font_semibold()
                                    .text_color(t.accent)
                                    .tabular_nums(true);
                            } else {
                                ui.text(format_args!("正在更新至 v{}", release.version))
                                    .text_size(13)
                                    .font_semibold()
                                    .text_color(t.accent);
                            }
                            let mb_done = *downloaded as f64 / (1024.0 * 1024.0);
                            match total {
                                Some(tot) if *tot > 0 => {
                                    ui.text(format_args!(
                                        "{stage}（{mb_done:.1} MB / {:.1} MB）",
                                        *tot as f64 / (1024.0 * 1024.0)
                                    ))
                                    .text_size(11.5)
                                    .muted()
                                    .tabular_nums(true);
                                }
                                _ => {
                                    ui.text(format_args!("{stage}（已下载 {mb_done:.1} MB）"))
                                        .text_size(11.5)
                                        .muted()
                                        .tabular_nums(true);
                                }
                            }
                            let ratio: Option<f64> = total
                                .filter(|&tot| tot > 0)
                                .map(|tot| (*downloaded as f64 / tot as f64).clamp(0.0, 1.0));
                            ui.progress(ratio).w_fill();
                        }
                        AppUpdateStatus::ReadyToRestart { release, .. } => {
                            ui.text(format_args!("v{} 已下载并校验就绪", release.version))
                                .text_size(13)
                                .font_semibold()
                                .text_color(t.success);
                            ui.text("点击「重启以更新」将原子替换程序并自动重新启动 FloatSuite")
                                .text_size(11.5)
                                .muted();
                        }
                        AppUpdateStatus::Failed {
                            release,
                            error,
                            used_mirror,
                        } => {
                            ui.text(format_args!("更新至 v{} 失败", release.version))
                                .text_size(13)
                                .font_semibold()
                                .text_color(t.danger);
                            if let Some(m) = used_mirror {
                                ui.text(format_args!(
                                    "{error}（当前经镜像 {m}，可尝试直连 GitHub）"
                                ))
                                .text_size(11.5)
                                .muted();
                            } else {
                                ui.text(error.as_str()).text_size(11.5).muted();
                            }
                        }
                    }
                });

                ui.row().gap(6).items_center().children(|ui| {
                    match snap.update_status {
                        AppUpdateStatus::Idle
                        | AppUpdateStatus::UpToDate
                        | AppUpdateStatus::CheckFailed(_) => {
                            if ui
                                .button("检查更新")
                                .icon(IconName::Refresh)
                                .small()
                                .primary()
                                .aria_label("立即检查更新")
                                .clicked()
                            {
                                events.updates_action = Some(UpdatesSettingsAction::CheckNow);
                            }
                        }
                        AppUpdateStatus::Checking { .. } => {
                            ui.button("检查中...")
                                .icon(IconName::Refresh)
                                .small()
                                .outline()
                                .disabled(true)
                                .aria_label("正在检查更新");
                        }
                        AppUpdateStatus::Available(rel) => {
                            if can_self_replace {
                                if ui
                                    .button(format_args!("更新到 v{}", rel.version))
                                    .icon(IconName::Download)
                                    .small()
                                    .primary()
                                    .aria_label("立即更新")
                                    .clicked()
                                {
                                    events.updates_action = Some(UpdatesSettingsAction::Download {
                                        bypass_mirror: false,
                                    });
                                }
                                if ui
                                    .button("发布页")
                                    .icon(IconName::ExternalLink)
                                    .small()
                                    .ghost()
                                    .aria_label("打开更新发布页")
                                    .clicked()
                                {
                                    events.updates_action = Some(
                                        UpdatesSettingsAction::OpenReleasePage(
                                            rel.html_url.clone(),
                                        ),
                                    );
                                }
                            } else if ui
                                .button("打开下载页")
                                .icon(IconName::ExternalLink)
                                .small()
                                .primary()
                                .aria_label("打开下载页")
                                .clicked()
                            {
                                events.updates_action = Some(
                                    UpdatesSettingsAction::OpenReleasePage(rel.html_url.clone()),
                                );
                            }
                            if ui
                                .button("重新检查")
                                .icon(IconName::Refresh)
                                .small()
                                .ghost()
                                .aria_label("立即检查更新")
                                .clicked()
                            {
                                events.updates_action = Some(UpdatesSettingsAction::CheckNow);
                            }
                        }
                        AppUpdateStatus::Downloading { .. } => {
                            if ui
                                .button("取消下载")
                                .icon(IconName::Close)
                                .small()
                                .outline()
                                .aria_label("取消更新下载")
                                .clicked()
                            {
                                events.updates_action = Some(UpdatesSettingsAction::CancelDownload);
                            }
                        }
                        AppUpdateStatus::ReadyToRestart { .. } => {
                            if ui
                                .button("重启以更新")
                                .icon(IconName::Refresh)
                                .small()
                                .primary()
                                .aria_label("重启以应用更新")
                                .clicked()
                            {
                                events.updates_action = Some(UpdatesSettingsAction::RestartNow);
                            }
                        }
                        AppUpdateStatus::Failed {
                            release,
                            used_mirror,
                            ..
                        } => {
                            if ui
                                .button("重试")
                                .icon(IconName::Refresh)
                                .small()
                                .primary()
                                .aria_label("重试更新下载")
                                .clicked()
                            {
                                events.updates_action = Some(UpdatesSettingsAction::Download {
                                    bypass_mirror: false,
                                });
                            }
                            if used_mirror.is_some()
                                && ui
                                    .button("直连 GitHub")
                                    .icon(IconName::Globe)
                                    .small()
                                    .outline()
                                    .aria_label("直连 GitHub 重试")
                                    .clicked()
                            {
                                events.updates_action = Some(UpdatesSettingsAction::Download {
                                    bypass_mirror: true,
                                });
                            }
                            if ui
                                .button("发布页")
                                .icon(IconName::ExternalLink)
                                .small()
                                .ghost()
                                .aria_label("打开更新发布页")
                                .clicked()
                            {
                                events.updates_action = Some(
                                    UpdatesSettingsAction::OpenReleasePage(
                                        release.html_url.clone(),
                                    ),
                                );
                            }
                        }
                    }
                });
            });

        // 3) Compact cached release-notes excerpt when a newer remote release carries Markdown notes
        let remote_notes = match snap.update_status {
            AppUpdateStatus::Available(r)
            | AppUpdateStatus::Downloading { release: r, .. }
            | AppUpdateStatus::ReadyToRestart { release: r, .. }
            | AppUpdateStatus::Failed { release: r, .. }
                if !r.notes.trim().is_empty() =>
            {
                Some((r.version.as_str(), r.notes.as_str()))
            }
            _ => None,
        };
        if let Some((ver, notes)) = remote_notes {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            ver.hash(&mut h);
            notes.len().hash(&mut h);
            let sample = &notes.as_bytes()[..notes.len().min(64)];
            sample.hash(&mut h);
            let cache_key = (notes.as_ptr() as usize, notes.len(), h.finish());
            let (preview, truncated): (Arc<str>, bool) = ui.local_mut(
                ("update_notes_preview", snap.doc_path_hash),
                CachedUpdateNotesPreview::default,
                |slot| {
                    if slot.key != Some(cache_key) {
                        let mut lines = notes.lines();
                        let mut buf = String::new();
                        for (count, line) in lines.by_ref().take(12).enumerate() {
                            if count > 0 {
                                buf.push('\n');
                            }
                            buf.push_str(line);
                        }
                        slot.truncated = lines.next().is_some();
                        slot.preview = Arc::from(buf);
                        slot.key = Some(cache_key);
                    }
                    (Arc::clone(&slot.preview), slot.truncated)
                },
            );
            ui.column()
                .w_fill()
                .p(10)
                .gap(4)
                .rounded(8)
                .border(1.0, border_col)
                .children(|ui| {
                    ui.text(format_args!("v{ver} 更新说明"))
                        .text_size(12)
                        .font_semibold()
                        .text_color(t.foreground);
                    ui.text(preview.as_ref()).text_size(11.5).muted();
                    if truncated {
                        ui.text("…（点击「发布页」查看完整更新说明）")
                            .text_size(11.0)
                            .muted();
                    }
                });
        }

        // Subtle hairline separator
        ui.row().w_fill().h(1).bg(border_col);

        // 4) License & Commercial Authorization card (flat Winc layout, zero gray bars)
        ui.row()
            .w_fill()
            .gap(10)
            .items_start()
            .flex_wrap()
            .children(|ui| {
                ui.column().w_fill().min_w(220).gap(4).children(|ui| {
                    ui.row().gap(6).items_center().flex_wrap().children(|ui| {
                        ui.text("许可协议与商业授权")
                            .text_size(13)
                            .font_medium()
                            .text_color(t.foreground);
                        ui.badge("GPL-3.0-only");
                        ui.badge("Commercial License");
                    });
                    ui.text("Copyright © 2026-present fb0sh · GitHub: fb0sh/FloatSuite")
                        .text_size(11.5)
                        .muted();
                    ui.text("个人、安全研究及遵循 GNU GPL v3.0 的开源衍生可免费使用；闭源集成、OEM/白标发行或企业商业用途须另行获取书面商业授权（fb0sh@outlook.com）。")
                        .text_size(11.5)
                        .muted();
                });
                ui.row().gap(6).items_center().flex_wrap().children(|ui| {
                    if ui
                        .button("GitHub 仓库")
                        .icon(IconName::ExternalLink)
                        .small()
                        .ghost()
                        .aria_label("打开 GitHub 仓库")
                        .clicked()
                    {
                        events.updates_action = Some(UpdatesSettingsAction::OpenReleasePage(
                            "https://github.com/fb0sh/FloatSuite".to_owned(),
                        ));
                    }
                    if ui
                        .button("GPL-3.0")
                        .icon(IconName::FileText)
                        .small()
                        .ghost()
                        .aria_label("查看 GPL-3.0 协议")
                        .clicked()
                    {
                        events.updates_action = Some(UpdatesSettingsAction::OpenReleasePage(
                            "https://github.com/fb0sh/FloatSuite/blob/main/LICENSE".to_owned(),
                        ));
                    }
                    if ui
                        .button("商业授权")
                        .icon(IconName::Shield)
                        .small()
                        .outline()
                        .aria_label("查看商业授权说明")
                        .clicked()
                    {
                        events.updates_action = Some(UpdatesSettingsAction::OpenReleasePage(
                            "https://github.com/fb0sh/FloatSuite/blob/main/LICENSE-COMMERCIAL.md"
                                .to_owned(),
                        ));
                    }
                    if ui
                        .button("复制邮箱")
                        .icon(IconName::Copy)
                        .small()
                        .ghost()
                        .aria_label("复制商业授权联系邮箱")
                        .clicked()
                    {
                        events.updates_action = Some(UpdatesSettingsAction::CopyContactEmail);
                    }
                });
            });

        // Subtle hairline separator
        ui.row().w_fill().h(1).bg(border_col);

        // 5) Local HTTPS MITM Root CA certificate info (cached in memory, zero disk IO in ui)
        ui.row()
            .w_fill()
            .gap(10)
            .items_start()
            .flex_wrap()
            .children(|ui| {
                ui.column().w_fill().min_w(220).gap(4).children(|ui| {
                    ui.row().gap(6).items_center().flex_wrap().children(|ui| {
                        ui.text("本地 HTTPS Root CA 证书")
                            .text_size(13)
                            .font_medium()
                            .text_color(t.foreground);
                        if snap.ca_cert_sha256.is_some() {
                            ui.badge("已生成");
                        } else {
                            ui.badge("未生成");
                        }
                    });
                    ui.text("主体：CN=FloatSuite Local Root CA · O=FloatSuite（ECDSA P-256）")
                        .text_size(11.5)
                        .muted();
                    ui.text(format_args!("路径：{}", snap.ca_cert_path))
                        .text_size(11.0)
                        .mono()
                        .muted()
                        .truncate();
                    if let Some(fp) = snap.ca_cert_sha256 {
                        ui.text(format_args!("SHA-256：{fp}"))
                            .text_size(10.5)
                            .mono()
                            .muted()
                            .truncate();
                    } else {
                        ui.text("首次启动代理或点击右侧「导出 CA 证书」时将在本地自动生成。")
                            .text_size(11.5)
                            .muted();
                    }
                });
                ui.row().gap(6).items_center().flex_wrap().children(|ui| {
                    if let Some(fp) = snap.ca_cert_sha256
                        && ui
                            .button("复制指纹")
                            .icon(IconName::Copy)
                            .small()
                            .ghost()
                            .aria_label("复制 Root CA 指纹")
                            .clicked()
                    {
                        events.updates_action =
                            Some(UpdatesSettingsAction::CopyCaFingerprint(fp.to_owned()));
                    }
                    if ui
                        .button("导出 CA 证书")
                        .icon(IconName::Download)
                        .small()
                        .outline()
                        .aria_label("从关于页导出 CA 证书")
                        .clicked()
                    {
                        events.export_ca = true;
                    }
                });
            });
    });
}

fn apply_host_outcomes(
    app: &mut FloatSuiteApp,
    doc_path: &Path,
    outcome: &TomlEditorOutcome,
    slot_events: HostSlotEvents,
    ui: &mut Ui<'_>,
) {
    let prev_preset = app.keymap_preset;

    if outcome.revert_clicked || slot_events.revert_doc {
        app.revert_config_doc_path(doc_path);
    }

    if outcome.canvas.save_clicked || outcome.auto_save_now || slot_events.save_doc {
        let is_load_failed = app
            .files
            .values()
            .find(|f| f.path == doc_path)
            .or_else(|| app.config_docs.get(doc_path))
            .is_some_and(|f| f.load_failed);
        if is_load_failed {
            app.status_message = Some("配置文件读取失败，已阻止保存以避免覆盖原文件".to_owned());
        } else if let Err(err) = app.save_config_doc_path(doc_path) {
            app.status_message = Some(err);
        } else if app.keymap_preset != prev_preset {
            ui.set_keymap(build_keymap_for(app.keymap_preset));
        }
    }

    if let Some(action_id) = outcome.action_clicked.as_deref() {
        match action_id {
            "ai.test_connection" => {
                let raw = app
                    .files
                    .values()
                    .find(|f| f.path == doc_path)
                    .or_else(|| app.config_docs.get(doc_path))
                    .map(|f| f.content.clone())
                    .unwrap_or_default();
                app.test_ai_connection_from_toml(doc_path, &raw);
            }
            "plugins.reload" => {
                app.reload_plugins();
            }
            "proxy.export_ca" => {
                app.pending_ca_export_format = Some(CaExportFormat::Pem);
                app.show_file_dialog(
                    ui,
                    DialogPurpose::ExportCa,
                    FileDialog::save_file()
                        .title("导出 Root CA 证书 (PEM)")
                        .file_name("floatsuite-ca.crt")
                        .filter("PEM Certificate", &["crt", "pem"]),
                );
            }
            _ => {}
        }
    }

    if outcome.refresh_ai_models {
        app.refresh_ai_models();
    }
    if slot_events.apply_ai_recognized_params {
        app.apply_recognized_model_params_to_doc(doc_path);
    }
    if slot_events.reset_ai_params_auto {
        app.reset_ai_generation_params_to_auto(doc_path);
    }
    if app.settings_section_for_path(doc_path) == Some(SettingsSection::Ai) {
        let raw = app
            .files
            .values()
            .find(|f| f.path == doc_path)
            .or_else(|| app.config_docs.get(doc_path))
            .map(|f| f.content.clone())
            .unwrap_or_default();
        if let Ok(tbl) = toml::from_str::<toml::Table>(&raw) {
            let eff = app.effective_config_ref();
            let draft_base = tbl
                .get("base_url")
                .and_then(toml::Value::as_str)
                .unwrap_or(eff.ai_base_url.as_str())
                .to_owned();
            let draft_model = tbl
                .get("model")
                .and_then(toml::Value::as_str)
                .unwrap_or(eff.ai_model.as_str())
                .to_owned();
            let draft_mdu = tbl
                .get("models_dev_url")
                .and_then(toml::Value::as_str)
                .unwrap_or(eff.ai_models_dev_url.as_str())
                .to_owned();
            if slot_events.seed_current_model_profile {
                let model_trim = draft_model.trim();
                if !model_trim.is_empty()
                    && app.global_dir.config.find_ai_model_profile(model_trim).is_none()
                {
                    let seed_info = app
                        .ai
                        .model_info
                        .clone()
                        .or_else(|| app.effective_ai_model_info());
                    let new_prof = build_seeded_model_profile(model_trim, seed_info.as_ref());
                    app.global_dir.config.ai_models.push(new_prof);
                    if let Err(err) = app.persist_ai_config() {
                        app.status_message = Some(err);
                    } else {
                        let ai_cfg_path = app.global_dir.ai_config_path();
                        app.sync_open_config_file_tab(&ai_cfg_path);
                    }
                }
            }
            app.lookup_ai_model_info_for(
                draft_mdu,
                draft_base,
                draft_model,
                slot_events.refresh_ai_info,
            );
        } else if slot_events.refresh_ai_info {
            let (mdu, base, model) = {
                let eff = app.effective_config_ref();
                (
                    eff.ai_models_dev_url.clone(),
                    eff.ai_base_url.clone(),
                    eff.ai_model.clone(),
                )
            };
            app.lookup_ai_model_info_for(mdu, base, model, true);
        }
    } else if slot_events.refresh_ai_info {
        let (mdu, base, model) = {
            let eff = app.effective_config_ref();
            (
                eff.ai_models_dev_url.clone(),
                eff.ai_base_url.clone(),
                eff.ai_model.clone(),
            )
        };
        app.lookup_ai_model_info_for(mdu, base, model, true);
    }
    if slot_events.export_ca {
        app.pending_ca_export_format = Some(CaExportFormat::Pem);
        app.show_file_dialog(
            ui,
            DialogPurpose::ExportCa,
            FileDialog::save_file()
                .title("导出 Root CA 证书 (PEM)")
                .file_name("floatsuite-ca.crt")
                .filter("PEM Certificate", &["crt", "pem"]),
        );
    }
    if let Some(mode) = slot_events.new_theme {
        apply_theme_mode(app, mode, ui);
    }
    if let Some(plugin_id) = slot_events.toggle_plugin {
        app.toggle_plugin_enabled(&plugin_id);
        let global_plugins_cfg = app.global_dir.plugins_config_path();
        app.sync_open_config_file_tab(&global_plugins_cfg);
    }
    if slot_events.trust_workspace {
        app.trust_current_workspace();
    }
    if let Some(proxy_act) = slot_events.proxy_action {
        apply_proxy_settings_action(app, proxy_act);
    }
    if let Some(browser_act) = slot_events.browser_action {
        match browser_act {
            BrowserSettingsAction::SetPreferred(id) => {
                app.global_dir.config.browser.preferred_browser = id;
                if let Err(err) = app.persist_browser_config() {
                    app.browser.last_error = Some(err);
                }
            }
            BrowserSettingsAction::SavePaths {
                custom_browser_path,
                moli_path,
                release_base_url,
            } => {
                app.global_dir.config.browser.custom_browser_path = custom_browser_path.clone();
                app.global_dir.config.browser.moli_path = moli_path.clone();
                app.global_dir.config.browser.moli_release_base_url = if release_base_url.is_empty()
                {
                    floatsuite_core::browser::DEFAULT_MOLI_RELEASE_BASE_URL.to_owned()
                } else {
                    release_base_url
                };
                app.browser.custom_browser_input = custom_browser_path;
                app.browser.moli_path_input = moli_path;
                if let Err(err) = app.persist_browser_config() {
                    app.browser.last_error = Some(err);
                } else {
                    app.browser.status_notice = Some("浏览器设置已保存并重新扫描".to_owned());
                    app.browser.last_error = None;
                }
            }
            BrowserSettingsAction::Rescan => app.refresh_detected_browsers(),
            BrowserSettingsAction::LaunchGui(id) => {
                let _ = app.launch_gui_browser_with_proxy(id.as_deref(), None, true);
            }
            BrowserSettingsAction::DownloadMoli => app.start_moli_download(),
            BrowserSettingsAction::CancelMoliDownload => app.cancel_moli_download(),
            BrowserSettingsAction::UninstallMoli => app.uninstall_managed_moli(),
        }
    }
    if let Some(up_act) = slot_events.updates_action {
        match up_act {
            UpdatesSettingsAction::CheckNow => app.start_update_check(true),
            UpdatesSettingsAction::Download { bypass_mirror } => {
                app.start_update_download(bypass_mirror);
            }
            UpdatesSettingsAction::CancelDownload => app.cancel_update_download(),
            UpdatesSettingsAction::RestartNow => app.restart_to_apply_update(),
            UpdatesSettingsAction::OpenReleasePage(url) => app.open_external_url(&url),
            UpdatesSettingsAction::OpenReleaseNotes => app.open_release_notes_tab(),
            UpdatesSettingsAction::CopyVersionInfo => app.copy_version_diagnostics(ui),
            UpdatesSettingsAction::CopyContactEmail => {
                app.copy_about_text(ui, "商业授权联系邮箱", "fb0sh@outlook.com");
            }
            UpdatesSettingsAction::CopyCaFingerprint(fp) => {
                app.copy_about_text(ui, "Root CA SHA-256 指纹", &fp);
            }
        }
    }
    if let Some(updated_profiles) = slot_events.ai_profiles_updated {
        app.global_dir.config.ai_models = updated_profiles;
        if let Err(err) = app.persist_ai_config() {
            app.status_message = Some(err);
        } else {
            let ai_cfg_path = app.global_dir.ai_config_path();
            app.sync_open_config_file_tab(&ai_cfg_path);
        }
    }
}

const REASONING_TIER_OPTIONS: [(&str, &str); 6] = [
    ("minimal", "minimal"),
    ("low", "low"),
    ("medium", "medium"),
    ("high", "high"),
    ("xhigh", "xhigh"),
    ("max", "max"),
];

#[derive(Default)]
struct ModelProfileCardDraft {
    expanded: bool,
    synced_ctx: u64,
    ctx_text: String,
    synced_out: u64,
    out_text: String,
    initialized: bool,
}

fn build_seeded_model_profile(
    model_id: &str,
    info: Option<&crate::backend::AiModelInfo>,
) -> AiModelProfile {
    let seed_ctx = info.and_then(|i| i.limit_context).unwrap_or(0);
    let seed_out = info.and_then(|i| i.limit_output).unwrap_or(0);
    let input_image = info
        .filter(|i| !i.modalities_input.is_empty())
        .is_none_or(|i| {
            i.modalities_input
                .iter()
                .any(|m| m.eq_ignore_ascii_case("image") || m.eq_ignore_ascii_case("vision"))
        });
    let reasoning_enabled = info.map(|i| i.reasoning).unwrap_or(true);
    let reasoning_levels = if let Some(opts) =
        info.filter(|i| i.reasoning && !i.reasoning_options.is_empty())
    {
        opts.reasoning_options
            .iter()
            .map(|lvl| AiReasoningTierMapping {
                level: lvl.clone(),
                api_value: lvl.clone(),
            })
            .collect()
    } else if reasoning_enabled {
        AiModelProfile::default_reasoning_levels()
    } else {
        Vec::new()
    };
    AiModelProfile {
        id: model_id.to_owned(),
        name: info
            .map(|i| i.name.trim())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| model_id.rsplit('/').next().unwrap_or(model_id))
            .to_owned(),
        context_window: seed_ctx,
        max_output_tokens: seed_out,
        input_text: true,
        input_image,
        reasoning_enabled,
        reasoning_levels,
    }
}

fn show_ai_model_profiles_slot(
    snap: &HostSlotSnapshot<'_>,
    events: &mut HostSlotEvents,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let mut profiles = snap.ai_model_profiles.to_vec();
    let mut changed = false;
    let active_id = snap.ai_active_model.trim();
    let active_already_added = !active_id.is_empty()
        && profiles
            .iter()
            .any(|p| p.id.trim().eq_ignore_ascii_case(active_id));

    ui.column().w_fill().gap(10).children(|ui| {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            if !active_id.is_empty()
                && !active_already_added
                && ui
                    .button(format_args!("配置当前模型 ({active_id})"))
                    .icon(IconName::Plus)
                    .small()
                    .outline()
                    .aria_label("配置当前模型")
                    .clicked()
            {
                profiles.push(build_seeded_model_profile(
                    active_id,
                    snap.ai_model_info.as_deref(),
                ));
                changed = true;
            }
            if ui
                .button("添加模型")
                .icon(IconName::Plus)
                .small()
                .ghost()
                .aria_label("添加自定义模型")
                .clicked()
            {
                profiles.push(AiModelProfile {
                    id: String::new(),
                    name: String::new(),
                    context_window: 0,
                    max_output_tokens: 0,
                    input_text: true,
                    input_image: true,
                    reasoning_enabled: true,
                    reasoning_levels: AiModelProfile::default_reasoning_levels(),
                });
                changed = true;
            }
        });

        if profiles.is_empty() {
            ui.text("暂无自定义模型配置；当网关聚合模型或新模型未被 models.dev 收录时，可在此配置上下文窗口（如 1M）、最大输出（如 384K）、图片输入与推理档位映射。")
                .text_size(11.5)
                .muted();
        } else {
            let mut remove_idx: Option<usize> = None;
            for (idx, prof) in profiles.iter_mut().enumerate() {
                ui.key(("ai_model_profile_card", idx), |ui| {
                    let mut expanded = true;
                    let mut ctx_text = String::new();
                    let mut out_text = String::new();
                    ui.local_mut(
                        ("ai_model_profile_draft", idx),
                        ModelProfileCardDraft::default,
                        |d| {
                            if !d.initialized {
                                d.initialized = true;
                                d.expanded = true;
                                d.synced_ctx = prof.context_window;
                                d.ctx_text = format_token_count_short(prof.context_window);
                                d.synced_out = prof.max_output_tokens;
                                d.out_text = format_token_count_short(prof.max_output_tokens);
                            } else {
                                if d.synced_ctx != prof.context_window {
                                    d.synced_ctx = prof.context_window;
                                    d.ctx_text = format_token_count_short(prof.context_window);
                                }
                                if d.synced_out != prof.max_output_tokens {
                                    d.synced_out = prof.max_output_tokens;
                                    d.out_text = format_token_count_short(prof.max_output_tokens);
                                }
                            }
                            expanded = d.expanded;
                            ctx_text = d.ctx_text.clone();
                            out_text = d.out_text.clone();
                        },
                    );

                    ui.column()
                        .w_fill()
                        .p(12)
                        .gap(10)
                        .rounded(10)
                        .border(1, t.border)
                        .bg(t.background)
                        .children(|ui| {
                            // Top row: Model ID + Display Name + Expand/Collapse + Delete
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                if ui
                                    .text_input(&mut prof.id)
                                    .mono()
                                    .placeholder("模型 ID（如 auto/deepseek-v4.1-flash）")
                                    .w_fill()
                                    .aria_label(format_args!("模型 ID {idx}"))
                                    .changed()
                                {
                                    changed = true;
                                }
                                if ui
                                    .text_input(&mut prof.name)
                                    .placeholder("显示名称（可选）")
                                    .w_fill()
                                    .aria_label(format_args!("模型显示名 {idx}"))
                                    .changed()
                                {
                                    changed = true;
                                }
                                with_chrome_icons(ui, |ui| {
                                    if ui
                                        .button("展开/收起")
                                        .icon(if expanded {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label(format_args!("切换展开模型 {idx}"))
                                        .tooltip(if expanded { "收起详情" } else { "展开详情" })
                                        .clicked()
                                    {
                                        expanded = !expanded;
                                    }
                                    if ui
                                        .button("删除模型")
                                        .icon(IconName::Trash)
                                        .icon_only()
                                        .small()
                                        .ghost()
                                        .aria_label(format_args!("删除模型配置 {idx}"))
                                        .tooltip("删除此模型配置")
                                        .clicked()
                                    {
                                        remove_idx = Some(idx);
                                    }
                                });
                            });

                            if expanded {
                                // Row 1: Context Window + Max Output Tokens (supports 1M / 384K)
                                ui.row().w_fill().gap(10).children(|ui| {
                                    ui.column().w_fill().gap(4).children(|ui| {
                                        ui.text("上下文窗口").text_size(11.5).muted();
                                        let ctx_resp = ui
                                            .text_input(&mut ctx_text)
                                            .mono()
                                            .placeholder("如 1M / 200K / 128000")
                                            .w_fill()
                                            .aria_label(format_args!("上下文窗口 {idx}"));
                                        if ctx_resp.changed()
                                            && let Some(parsed) = parse_token_count_input(&ctx_text)
                                            && parsed != prof.context_window
                                        {
                                            prof.context_window = parsed;
                                            changed = true;
                                        }
                                        if !ctx_text.trim().is_empty()
                                            && parse_token_count_input(&ctx_text).is_none()
                                        {
                                            ui.text("格式无效，支持 1M / 384K / 纯数字")
                                                .text_size(10.5)
                                                .text_color(t.danger);
                                        }
                                    });
                                    ui.column().w_fill().gap(4).children(|ui| {
                                        ui.text("最大输出 token 数").text_size(11.5).muted();
                                        let out_resp = ui
                                            .text_input(&mut out_text)
                                            .mono()
                                            .placeholder("如 384K / 64K / 32768")
                                            .w_fill()
                                            .aria_label(format_args!("最大输出 token {idx}"));
                                        if out_resp.changed()
                                            && let Some(parsed) = parse_token_count_input(&out_text)
                                            && parsed != prof.max_output_tokens
                                        {
                                            prof.max_output_tokens = parsed;
                                            changed = true;
                                        }
                                        if !out_text.trim().is_empty()
                                            && parse_token_count_input(&out_text).is_none()
                                        {
                                            ui.text("格式无效，支持 384K / 64K / 纯数字")
                                                .text_size(10.5)
                                                .text_color(t.danger);
                                        }
                                    });
                                });

                                // Row 2: Input modalities (Text + Image)
                                ui.column().w_fill().gap(5).children(|ui| {
                                    ui.text("输入类型").text_size(11.5).muted();
                                    ui.row().gap(16).items_center().children(|ui| {
                                        if ui
                                            .checkbox(&mut prof.input_text, "文本")
                                            .aria_label(format_args!("模型文本输入 {idx}"))
                                            .changed()
                                        {
                                            changed = true;
                                        }
                                        if ui
                                            .checkbox(&mut prof.input_image, "图片")
                                            .aria_label(format_args!("模型图片输入 {idx}"))
                                            .changed()
                                        {
                                            changed = true;
                                        }
                                    });
                                });

                                // Row 3: Reasoning levels toggle + `tier -> API value` mapping rows
                                ui.column().w_fill().gap(6).children(|ui| {
                                    ui.row()
                                        .w_fill()
                                        .items_center()
                                        .justify_between()
                                        .children(|ui| {
                                            ui.row().gap(6).items_center().children(|ui| {
                                                ui.text("推理等级").text_size(11.5).muted();
                                                ui.text("按档位映射实际发送的 reasoning_effort 值")
                                                    .text_size(10.5)
                                                    .muted();
                                            });
                                            if ui
                                                .switch(&mut prof.reasoning_enabled, "")
                                                .aria_label(format_args!("启用推理等级 {idx}"))
                                                .changed()
                                            {
                                                if prof.reasoning_enabled
                                                    && prof.reasoning_levels.is_empty()
                                                {
                                                    prof.reasoning_levels =
                                                        AiModelProfile::default_reasoning_levels();
                                                }
                                                changed = true;
                                            }
                                        });

                                    if prof.reasoning_enabled {
                                        ui.row().w_fill().gap(8).children(|ui| {
                                            ui.row().w_fill().children(|ui| {
                                                ui.text("档位").text_size(11.0).muted();
                                            });
                                            ui.row().w_fill().children(|ui| {
                                                ui.text("API 参数值").text_size(11.0).muted();
                                            });
                                            ui.row().w(26).children(|_| {});
                                        });
                                        let mut remove_tier: Option<usize> = None;
                                        for (t_idx, tier) in
                                            prof.reasoning_levels.iter_mut().enumerate()
                                        {
                                            ui.key(("ai_model_tier", idx, t_idx), |ui| {
                                                let prev_level = tier.level.clone();
                                                let mut cur_level = prev_level.as_str();
                                                ui.row()
                                                    .w_fill()
                                                    .gap(8)
                                                    .items_center()
                                                    .children(|ui| {
                                                        ui.row().w_fill().children(|ui| {
                                                            if ui
                                                                .select(
                                                                    &mut cur_level,
                                                                    &REASONING_TIER_OPTIONS,
                                                                )
                                                                .w_fill()
                                                                .aria_label(format_args!(
                                                                    "推理档位 {idx}-{t_idx}"
                                                                ))
                                                                .changed()
                                                            {
                                                                let was_same =
                                                                    tier.api_value.trim()
                                                                        == prev_level.trim();
                                                                tier.level = cur_level.to_owned();
                                                                if was_same
                                                                    || tier
                                                                        .api_value
                                                                        .trim()
                                                                        .is_empty()
                                                                {
                                                                    tier.api_value =
                                                                        cur_level.to_owned();
                                                                }
                                                                changed = true;
                                                            }
                                                        });
                                                        ui.row().w_fill().children(|ui| {
                                                            if ui
                                                                .text_input(&mut tier.api_value)
                                                                .mono()
                                                                .placeholder("API 参数值")
                                                                .w_fill()
                                                                .aria_label(format_args!(
                                                                    "推理 API 参数值 {idx}-{t_idx}"
                                                                ))
                                                                .changed()
                                                            {
                                                                changed = true;
                                                            }
                                                        });
                                                        with_chrome_icons(ui, |ui| {
                                                            if ui
                                                                .button("删除档位")
                                                                .icon(IconName::Trash)
                                                                .icon_only()
                                                                .small()
                                                                .ghost()
                                                                .aria_label(format_args!(
                                                                    "删除推理档位 {idx}-{t_idx}"
                                                                ))
                                                                .tooltip("删除此推理档位")
                                                                .clicked()
                                                            {
                                                                remove_tier = Some(t_idx);
                                                            }
                                                        });
                                                    });
                                            });
                                        }
                                        if let Some(ti) = remove_tier
                                            && ti < prof.reasoning_levels.len()
                                        {
                                            prof.reasoning_levels.remove(ti);
                                            changed = true;
                                        }
                                        if ui
                                            .button("添加档位")
                                            .icon(IconName::Plus)
                                            .small()
                                            .ghost()
                                            .aria_label(format_args!("添加推理档位 {idx}"))
                                            .clicked()
                                        {
                                            let next = ["low", "medium", "high", "max", "xhigh", "minimal"]
                                                .into_iter()
                                                .find(|cand| {
                                                    !prof
                                                        .reasoning_levels
                                                        .iter()
                                                        .any(|t| t.level.eq_ignore_ascii_case(cand))
                                                })
                                                .unwrap_or("high");
                                            prof.reasoning_levels.push(AiReasoningTierMapping {
                                                level: next.to_owned(),
                                                api_value: next.to_owned(),
                                            });
                                            changed = true;
                                        }
                                    }
                                });
                            }
                        });

                    ui.local_mut(
                        ("ai_model_profile_draft", idx),
                        ModelProfileCardDraft::default,
                        |d| {
                            d.expanded = expanded;
                            d.ctx_text = ctx_text;
                            d.out_text = out_text;
                            d.synced_ctx = prof.context_window;
                            d.synced_out = prof.max_output_tokens;
                        },
                    );
                });
            }
            if let Some(rm) = remove_idx
                && rm < profiles.len()
            {
                profiles.remove(rm);
                changed = true;
            }
        }
    });

    if changed {
        events.ai_profiles_updated = Some(profiles);
    }
}

struct SettingsNavItem {
    path: PathBuf,
    path_hash: u64,
    icon: IconName,
    label: String,
    section: Option<SettingsSection>,
    cached: Option<Arc<CachedTomlDoc>>,
}

/// Renders the unified Winc two-column Settings tab (`TabKind::Settings`) backed by global
/// `~/.floatsuite/config/*.toml`.
///
/// The left rail dynamically lists every `.toml` file inside `~/.floatsuite/config/` and the
/// right pane embeds the exact same `toml_editor` renderer used when opening any
/// `config/*.toml` file standalone.
pub fn show_settings_tab(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let is_dark = t.is_dark();
    let rail_bg = sidebar_bg(is_dark);
    let open_settings_key = cmd_shortcut_label(ui, Cmd::OpenSettings);

    // Build left-rail navigation entries from `~/.floatsuite/config/*.toml` (built-in + custom)
    // using O(1) cached TOML parse results (zero per-frame `toml::from_str` and zero disk IO).
    let mut nav_items: Vec<SettingsNavItem> = Vec::with_capacity(app.config_nav_paths.len());
    for path in &app.config_nav_paths {
        let sec = app.settings_section_for_path(path);
        let p_hash = hash_path(path);
        let cached = app
            .files
            .values()
            .find(|f| &f.path == path)
            .or_else(|| app.config_docs.get(path))
            .filter(|d| !d.load_failed)
            .map(|d| get_or_parse_toml_cached(ui, p_hash, &d.content));
        let default_icon = match sec {
            Some(SettingsSection::Ai) => IconName::MessageSquare,
            Some(SettingsSection::Proxy) => IconName::Shield,
            Some(SettingsSection::Browser) => IconName::Globe,
            Some(SettingsSection::Workbench) => IconName::Settings,
            Some(SettingsSection::Plugins) => IconName::Plug,
            Some(SettingsSection::Updates) => IconName::Refresh,
            None => IconName::FileConfig,
        };
        let meta = cached.as_ref().map(|c| c.meta.as_ref()).filter(|m| m.present);
        let icon = meta.and_then(|m| m.icon).unwrap_or(default_icon);
        let fallback_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml")
            .to_owned();
        let label = meta
            .and_then(|m| m.title.clone())
            .unwrap_or(fallback_name);
        nav_items.push(SettingsNavItem {
            path: path.clone(),
            path_hash: p_hash,
            icon,
            label,
            section: sec,
            cached,
        });
    }

    let active_idx: Option<usize> = app
        .selected_config_path
        .as_ref()
        .and_then(|sel| nav_items.iter().position(|item| &item.path == sel))
        .or_else(|| {
            app.config_path_for_section(app.settings_section)
                .and_then(|p| nav_items.iter().position(|item| item.path == p))
        })
        .or_else(|| (!nav_items.is_empty()).then_some(0));

    let active_path: Option<PathBuf> = active_idx.map(|i| nav_items[i].path.clone());
    let active_hash: u64 = active_idx.map(|i| nav_items[i].path_hash).unwrap_or(0);
    let active_cached: Option<Arc<CachedTomlDoc>> =
        active_idx.and_then(|i| nav_items[i].cached.clone());

    let active_cfg_name = active_path
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml")
        .to_owned();

    let dirty_tab_id = active_path
        .as_deref()
        .and_then(|p| app.find_dirty_file_tab(p));

    let mut next_path: Option<(PathBuf, Option<SettingsSection>)> = None;
    let mut open_source_toml: Option<PathBuf> = None;
    let mut open_release_notes = false;
    let mut open_reset_confirm = false;
    let mut reload_config_meta = false;
    let mut jump_dirty_tab: Option<u64> = None;
    let mut save_dirty_config: Option<PathBuf> = None;
    let mut discard_dirty_config: Option<PathBuf> = None;
    let mut embedded_outcome: Option<(PathBuf, TomlEditorOutcome, HostSlotEvents)> = None;

    ui.row().fill().bg(t.background).children(|ui| {
        // Left navigation rail (responsive width so narrow middle pane stays spacious)
        let rail_w = if ui.available_width() < 740.0 { 168 } else { 196 };
        // Suppress inner ghost button hover so the outer row supplies ONE clean full-width hover box.
        let mut rail_btn_theme = t;
        rail_btn_theme.muted = Color::hex(0x000000).alpha(0.0);

        ui.column()
            .w(rail_w)
            .h_fill()
            .p(12)
            .gap(4)
            .bg(rail_bg)
            .children(|ui| {
                ui.text("设置").text_size(14.5).mx(6).mt(4);
                ui.text("~/.floatsuite/config")
                    .text_size(11.0)
                    .mono()
                    .muted()
                    .mx(6)
                    .mb(4);

                ui.scroll().w_fill().h_fill().children(|ui| {
                    ui.column().w_fill().gap(2).pt(2).children(|ui| {
                        for item in &nav_items {
                            let is_active = active_path.as_ref() == Some(&item.path);
                            ui.key(("settings_nav", &item.path), |ui| {
                                let mut row_clicked = false;
                                ui.stack()
                                    .w_fill()
                                    .min_w(0)
                                    .overflow_hidden()
                                    .h(30)
                                    .rounded(7)
                                    .when(is_active, |r| r.bg(active_tab_bg(is_dark)))
                                    .when(!is_active, |r| r.hover(|s| s.bg(t.muted)))
                                    .children(|ui| {
                                        ui.row()
                                            .w_fill()
                                            .h_fill()
                                            .min_w(0)
                                            .overflow_hidden()
                                            .px(8)
                                            .gap(6)
                                            .items_center()
                                            .children(|ui| {
                                                ui.icon(item.icon).size(13).text_color(
                                                    if is_active {
                                                        t.accent
                                                    } else {
                                                        t.muted_foreground
                                                    },
                                                );
                                                ui.text(item.label.as_str())
                                                    .text_size(12.0)
                                                    .when(is_active, |txt| txt.text_color(t.accent))
                                                    .w_fill()
                                                    .truncate();
                                            });
                                        let hit = ui
                                            .canvas(cpui::Sizing::FILL, cpui::Sizing::FILL)
                                            .aria_role(cpui::accesskit::Role::Button)
                                            .aria_label(item.label.as_str())
                                            .paint(|_| {});
                                        if hit.clicked() {
                                            row_clicked = true;
                                        }
                                    });
                                if row_clicked {
                                    next_path = Some((item.path.clone(), item.section));
                                }
                            });
                        }
                    });
                });

                ui.separator();

                if let Some(cfg_path) = active_path.clone() {
                    let mut reset_clicked = false;
                    let reset_row = ui
                        .row()
                        .w_fill()
                        .h(28)
                        .px(2)
                        .items_center()
                        .rounded(7)
                        .hover(|s| s.bg(t.muted))
                        .children_with_response(|ui| {
                            ui.with_theme(rail_btn_theme, |ui| {
                                if ui
                                    .button("恢复默认配置")
                                    .icon(IconName::Refresh)
                                    .small()
                                    .ghost()
                                    .aria_label("恢复当前配置默认值")
                                    .clicked()
                                {
                                    reset_clicked = true;
                                }
                            });
                        })
                        .1;
                    if reset_clicked || reset_row.clicked() {
                        open_reset_confirm = true;
                    }

                    let mut src_clicked = false;
                    ui.stack()
                        .w_fill()
                        .min_w(0)
                        .overflow_hidden()
                        .h(28)
                        .rounded(7)
                        .hover(|s| s.bg(t.muted))
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .h_fill()
                                .min_w(0)
                                .overflow_hidden()
                                .px(8)
                                .gap(6)
                                .items_center()
                                .children(|ui| {
                                    ui.icon(IconName::FileCode)
                                        .size(13)
                                        .text_color(t.muted_foreground);
                                    ui.text(format_args!("查看 {active_cfg_name} 源码"))
                                        .text_size(12.0)
                                        .w_fill()
                                        .truncate();
                                });
                            let hit = ui
                                .canvas(cpui::Sizing::FILL, cpui::Sizing::FILL)
                                .aria_role(cpui::accesskit::Role::Button)
                                .aria_label("查看当前配置文件源码")
                                .paint(|_| {});
                            ui.tooltip(&hit, format_args!("查看 {active_cfg_name} 源码"));
                            if hit.clicked() {
                                src_clicked = true;
                            }
                        });
                    if src_clicked {
                        open_source_toml = Some(cfg_path);
                    }
                }

                let mut notes_clicked = false;
                let notes_row = ui
                    .row()
                    .w_fill()
                    .h(28)
                    .px(2)
                    .items_center()
                    .rounded(7)
                    .hover(|s| s.bg(t.muted))
                    .children_with_response(|ui| {
                        ui.with_theme(rail_btn_theme, |ui| {
                            if ui
                                .button(format_args!("更新日志 v{}", env!("CARGO_PKG_VERSION")))
                                .icon(IconName::FileText)
                                .small()
                                .ghost()
                                .aria_label("查看更新日志")
                                .clicked()
                            {
                                notes_clicked = true;
                            }
                        });
                    })
                    .1;
                if notes_clicked || notes_row.clicked() {
                    open_release_notes = true;
                }

                ui.text(format_args!("{open_settings_key} · 实时热重载"))
                    .text_size(10.5)
                    .muted()
                    .mx(6)
                    .my(2);
            });

        // Crisp hairline vertical divider
        ui.column().w(1).h_fill().bg(t.border).children(|_| {});

        // Right pane: 100% unified TOML visual renderer (identical to opening the `.toml` standalone!)
        ui.column().fill().min_w(0).children(|ui| {
            if let Some(tab_id) = dirty_tab_id {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .px(28)
                    .pt(14)
                    .children(|ui| {
                        ui.flow()
                            .w_fill()
                            .min_w(0)
                            .max_w(680)
                            .px(12)
                            .py(8)
                            .gap_x(8)
                            .gap_y(6)
                            .rounded(8)
                            .bg(t.warning.alpha(if is_dark { 0.16 } else { 0.10 }))
                            .items_center()
                            .children(|ui| {
                                ui.text(format_args!(
                                    "{active_cfg_name} 在独立标签页存在未保存修改，已锁定设置编辑以防覆盖"
                                ))
                                .text_size(11.5);
                                if ui
                                    .button("跳转查看")
                                    .small()
                                    .outline()
                                    .aria_label("跳转到未保存配置标签")
                                    .clicked()
                                {
                                    jump_dirty_tab = Some(tab_id);
                                }
                                if ui
                                    .button("保存并继续")
                                    .small()
                                    .primary()
                                    .aria_label("保存未保存配置标签并继续")
                                    .clicked()
                                    && let Some(p) = active_path.clone()
                                {
                                    save_dirty_config = Some(p);
                                }
                                if ui
                                    .button("放弃修改")
                                    .small()
                                    .ghost()
                                    .aria_label("放弃未保存配置标签修改")
                                    .clicked()
                                    && let Some(p) = active_path.clone()
                                {
                                    discard_dirty_config = Some(p);
                                }
                            });
                    });
            }

            if let Some(path) = active_path.as_ref() {
                let open_fid = app
                    .files
                    .iter()
                    .find(|(_, f)| &f.path == path)
                    .map(|(&id, _)| id);
                let (doc_dirty, load_failed, load_err) = {
                    let doc_ref = open_fid
                        .and_then(|fid| app.files.get(&fid))
                        .or_else(|| app.config_docs.get(path));
                    doc_ref
                        .map(|f| (f.dirty, f.load_failed, f.error.clone()))
                        .unwrap_or((false, false, None))
                };

                if load_failed {
                    let msg = load_err
                        .as_deref()
                        .unwrap_or("配置文件读取失败，已阻止编辑与保存以避免覆盖原文件");
                    ui.column().fill().bg(t.background).p(24).children(|ui| {
                        ui.alert(format_args!("{msg}"))
                            .title("无法读取文件")
                            .danger();
                    });
                } else {
                    let need_ai = active_cached.as_ref().is_some_and(|c| c.uses_ai_models);
                    let doc_section = app.settings_section_for_path(path);
                    let (draft_ai_model, draft_has_explicit_limits) = if doc_section == Some(SettingsSection::Ai) {
                        active_cached
                            .as_ref()
                            .and_then(|c| c.parsed.as_ref().ok())
                            .map(|tbl| {
                                let m = tbl
                                    .get("model")
                                    .and_then(toml::Value::as_str)
                                    .map(str::to_owned);
                                let cw = tbl
                                    .get("context_window")
                                    .and_then(toml::Value::as_integer)
                                    .unwrap_or(0);
                                let mt = tbl
                                    .get("max_tokens")
                                    .and_then(toml::Value::as_integer)
                                    .unwrap_or(0);
                                (m, cw > 0 || mt > 0)
                            })
                            .unwrap_or((None, false))
                    } else {
                        (None, false)
                    };
                    let ai_model_info = if need_ai || doc_section == Some(SettingsSection::Ai) {
                        app.effective_ai_model_info_arc()
                    } else {
                        None
                    };
                    let has_workspace = app.workspace.is_some();
                    let snap = capture_host_snapshot(
                        app.ca_cert_display.as_str(),
                        app.backend.ca_cert_sha256(),
                        app.theme_mode,
                        doc_section,
                        path,
                        false,
                        doc_dirty,
                        is_dark,
                        need_ai,
                        has_workspace,
                        app.workspace_trusted,
                        &app.global_dir.config,
                        &app.ai,
                        ai_model_info,
                        draft_ai_model.as_deref(),
                        draft_has_explicit_limits,
                        &app.plugins,
                        &app.browser,
                        &app.updater,
                        ui,
                    );
                    let mut slot_events = HostSlotEvents::default();
                    let force_readonly = dirty_tab_id.is_some();

                    let doc_mut = if let Some(fid) = open_fid {
                        app.files.get_mut(&fid)
                    } else {
                        app.config_docs.get_mut(path)
                    };

                    if let Some(doc) = doc_mut {
                        let cached = active_cached
                            .clone()
                            .unwrap_or_else(|| get_or_parse_toml_cached(ui, active_hash, &doc.content));
                        let ai_models = snap.ai_models.as_slice();
                        let ai_models_loading = snap.ai_models_loading;
                        let proxy_mut = &mut app.proxy;
                        let mut render_slot = |slot_id: &str,
                                               lbl: Option<&str>,
                                               desc: Option<&str>,
                                               ui: &mut Ui<'_>| {
                            if force_readonly {
                                ui.text("请先保存或放弃独立源码标签页中的未保存修改后再调整此项")
                                    .text_size(11.5)
                                    .muted();
                                return;
                            }
                            render_host_slot(
                                slot_id,
                                lbl,
                                desc,
                                &snap,
                                proxy_mut,
                                &mut slot_events,
                                ui,
                            );
                        };
                        let host = TomlHostBridge {
                            ai_models,
                            ai_models_loading,
                            render_slot: &mut render_slot,
                        };
                        let out = show_toml_visual_canvas_cached(
                            doc,
                            &cached,
                            active_hash,
                            Some(host),
                            true,
                            force_readonly,
                            ui,
                        );
                        if !force_readonly
                            && let Some(fid) = open_fid
                            && let Some(dirty) = out.canvas.dirty_changed
                            && let Some(tab) = app
                                .tabs
                                .iter_mut()
                                .find(|tb| tb.kind == crate::state::TabKind::File(fid))
                        {
                            tab.dirty = dirty;
                        }
                        if !force_readonly {
                            embedded_outcome = Some((path.clone(), out, slot_events));
                        }
                    } else {
                        ui.column().fill().center().gap(8).children(|ui| {
                            ui.text("配置文件尚未加载").text_sm().muted();
                            if ui
                                .button("重新加载")
                                .icon(IconName::Refresh)
                                .small()
                                .outline()
                                .clicked()
                            {
                                reload_config_meta = true;
                            }
                        });
                    }
                }
            }
        });
    });

    if reload_config_meta {
        app.refresh_config_meta();
    }

    if let Some(path) = save_dirty_config
        && let Err(err) = app.save_config_doc_path(&path)
    {
        app.status_message = Some(err);
    }
    if let Some(path) = discard_dirty_config {
        app.revert_config_doc_path(&path);
    }

    if let Some((path, out, slot_events)) = embedded_outcome {
        apply_host_outcomes(app, &path, &out, slot_events, ui);
    }

    if open_reset_confirm {
        ui.open_dialog("reset_settings_section_confirm");
    }
    if ui
        .alert_dialog("reset_settings_section_confirm", "恢复默认配置？")
        .description(format_args!(
            "确定要将 {active_cfg_name} 恢复为默认值吗？当前分组中的自定义配置将被覆盖并立即生效。"
        ))
        .cancel("取消")
        .confirm("恢复默认")
        .danger()
        .confirmed()
        && let Some(path) = active_path.as_deref()
        && let Err(err) = app.reset_config_path_to_defaults(path)
    {
        app.status_message = Some(err);
    }

    if let Some((path, sec)) = next_path {
        app.selected_config_path = Some(path);
        if let Some(s) = sec {
            app.settings_section = s;
            if s == SettingsSection::Ai {
                app.on_ai_panel_opened();
            } else if s == SettingsSection::Plugins {
                app.plugins.list = app.backend.plugin_manager().list_plugins();
            }
        }
    }
    if let Some(path) = open_source_toml {
        app.open_file_tab(path);
        if let Some(tid) = app.active_tab_id
            && let Some(tab) = app.tabs.iter().find(|tb| tb.id == tid)
            && let crate::state::TabKind::File(fid) = tab.kind
            && let Some(file) = app.files.get_mut(&fid)
        {
            file.toml_mode = TomlEditMode::Source;
        }
    }
    if open_release_notes {
        app.open_release_notes_tab();
    }
    if let Some(tid) = jump_dirty_tab {
        app.active_tab_id = Some(tid);
    }
}

/// Renders a standalone `.floatsuite/config/*.toml` tab using the exact same `toml_editor` engine
/// and `TomlHostBridge` as the unified Settings tab (`TabKind::Settings`).
pub fn show_standalone_config_toml_tab(
    app: &mut FloatSuiteApp,
    tab_id: u64,
    file_id: u64,
    title: &str,
    ui: &mut Ui<'_>,
) {
    let t = ui.theme();
    let is_dark = t.is_dark();

    let (doc_path, doc_dirty, load_failed, load_err) = {
        let Some(file) = app.files.get(&file_id) else {
            return;
        };
        (
            file.path.clone(),
            file.dirty,
            file.load_failed,
            file.error.clone(),
        )
    };

    if load_failed {
        let msg = load_err
            .as_deref()
            .unwrap_or("文件读取失败，已阻止编辑与保存以避免覆盖原文件");
        ui.column().fill().bg(t.background).p(16).children(|ui| {
            ui.alert(format_args!("{msg}"))
                .title("无法读取文件")
                .danger();
        });
        return;
    }

    let editor_plugin_actions =
        app.plugin_actions_for_target(floatsuite_plugin::ActionTarget::Editor);
    let cached_preview = app
        .files
        .get(&file_id)
        .map(|f| get_or_parse_toml_cached(ui, hash_path(&doc_path), &f.content));
    let need_ai = cached_preview.as_ref().is_some_and(|c| c.uses_ai_models);
    let doc_section = app.settings_section_for_path(&doc_path);
    let (draft_ai_model, draft_has_explicit_limits) = if doc_section == Some(SettingsSection::Ai) {
        cached_preview
            .as_ref()
            .and_then(|c| c.parsed.as_ref().ok())
            .map(|tbl| {
                let m = tbl
                    .get("model")
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned);
                let cw = tbl
                    .get("context_window")
                    .and_then(toml::Value::as_integer)
                    .unwrap_or(0);
                let mt = tbl
                    .get("max_tokens")
                    .and_then(toml::Value::as_integer)
                    .unwrap_or(0);
                (m, cw > 0 || mt > 0)
            })
            .unwrap_or((None, false))
    } else {
        (None, false)
    };
    let ai_model_info = if need_ai || doc_section == Some(SettingsSection::Ai) {
        app.effective_ai_model_info_arc()
    } else {
        None
    };
    let has_workspace = app.workspace.is_some();
    let snap = capture_host_snapshot(
        app.ca_cert_display.as_str(),
        app.backend.ca_cert_sha256(),
        app.theme_mode,
        doc_section,
        &doc_path,
        true,
        doc_dirty,
        is_dark,
        need_ai,
        has_workspace,
        app.workspace_trusted,
        &app.global_dir.config,
        &app.ai,
        ai_model_info,
        draft_ai_model.as_deref(),
        draft_has_explicit_limits,
        &app.plugins,
        &app.browser,
        &app.updater,
        ui,
    );
    let mut slot_events = HostSlotEvents::default();

    let outcome = if let Some(file) = app.files.get_mut(&file_id) {
        let ai_models = snap.ai_models.as_slice();
        let ai_models_loading = snap.ai_models_loading;
        let proxy_mut = &mut app.proxy;
        let mut render_slot =
            |slot_id: &str, lbl: Option<&str>, desc: Option<&str>, ui: &mut Ui<'_>| {
                render_host_slot(slot_id, lbl, desc, &snap, proxy_mut, &mut slot_events, ui);
            };
        let host = TomlHostBridge {
            ai_models,
            ai_models_loading,
            render_slot: &mut render_slot,
        };
        show_toml_editor_with_host(
            file,
            title,
            &app.clipboard,
            &editor_plugin_actions,
            Some(host),
            true,
            ui,
        )
    } else {
        TomlEditorOutcome::default()
    };

    if let Some(dirty) = outcome.canvas.dirty_changed {
        app.set_tab_dirty(tab_id, dirty);
    }

    let dialog_id = format!("reset_standalone_config_{file_id}");
    if outcome.reset_defaults_clicked {
        ui.open_dialog(dialog_id.as_str());
    }
    if ui
        .alert_dialog(dialog_id.as_str(), "恢复默认配置？")
        .description(format_args!(
            "确定要将 {title} 恢复为默认值吗？当前自定义配置将被覆盖并立即生效。"
        ))
        .cancel("取消")
        .confirm("恢复默认")
        .danger()
        .confirmed()
        && let Err(err) = app.reset_config_path_to_defaults(&doc_path)
    {
        app.status_message = Some(err);
    }

    apply_host_outcomes(app, &doc_path, &outcome, slot_events, ui);

    if let Some(ai_act) = outcome.canvas.ai_action {
        app.trigger_editor_ai_action(file_id, ai_act);
    }
    if let Some((inv, selection)) = outcome.canvas.plugin_action {
        app.trigger_editor_plugin_action(
            tab_id,
            file_id,
            selection,
            outcome.canvas.plugin_selection_range,
            inv.plugin_id,
            inv.plugin_name,
            inv.action_id,
            inv.action_title,
        );
    }
}

pub fn apply_theme_mode(app: &mut FloatSuiteApp, mode: ThemeMode, ui: &mut Ui<'_>) {
    if app.theme_mode != mode {
        app.theme_mode = mode;
        ui.set_theme(build_theme(mode));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui_test::{Harness, Role, Setup};

    #[test]
    fn settings_rows_keep_right_controls_within_800px_viewport() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app = FloatSuiteApp::new_headless_for_test(Some(dir.path().to_path_buf()));
        let mut h = Harness::with(Setup::new().size(800, 720), app);

        // 1) Workbench / Appearance
        h.app.open_settings_tab(SettingsSection::Workbench);
        h.frame();
        h.frame();
        let dark_rect = h
            .find(Role::RadioButton, "深色")
            .or_else(|| h.find(Role::Button, "深色"))
            .expect("appearance dark toggle should render")
            .rect();
        assert!(
            dark_rect.x + dark_rect.w <= 800.5,
            "workbench.appearance toggle overflowed 800px viewport: {dark_rect:?}"
        );

        // 2) Browser engines
        h.app.open_settings_tab(SettingsSection::Browser);
        h.frame();
        h.frame();
        let rescan_rect = h
            .find(Role::Button, "重新扫描本机浏览器")
            .expect("rescan button should render")
            .rect();
        let launch_rect = h
            .find(Role::Button, "立即打开默认代理浏览器")
            .expect("launch button should render")
            .rect();
        assert!(
            rescan_rect.x + rescan_rect.w <= 800.5,
            "browser.engines rescan button overflowed 800px viewport: {rescan_rect:?}"
        );
        assert!(
            launch_rect.x + launch_rect.w <= 800.5,
            "browser.engines launch button overflowed 800px viewport: {launch_rect:?}"
        );

        // 3) Proxy CA export
        h.app.open_settings_tab(SettingsSection::Proxy);
        h.frame();
        h.frame();
        let ca_rect = h
            .find(Role::Button, "设置页导出 CA 证书")
            .expect("CA export button should render")
            .rect();
        assert!(
            ca_rect.x + ca_rect.w <= 800.5,
            "proxy.ca_export button overflowed 800px viewport: {ca_rect:?}"
        );
    }
}
