//! Embedded high-performance QuickJS-NG plugin engine for FloatSuite.
//!
//! Supports zero-runtime single-file `.js` (ESM) plugins with:
//! - Rust pre-compiled `scopes` / `methods` / `contentTypes` / `maxBodyBytes` fast-path filtering
//! - Lazy HTTP body getters (zero copy/decode when untouched)
//! - Multi-core QuickJS worker pool with memory/stack limits and timeout circuit breakers
//! - Rust-native `fs.crypto`, `fs.encoding`, `fs.compress`, and `fs.log` acceleration APIs

pub mod ai_api;
pub mod archive_api;
pub mod browser_api;
pub mod crypto_ext;
pub mod host_api;
pub mod manager;
pub(crate) mod module_loader;
pub mod net_api;
pub mod pool;
pub mod quickjs;
pub mod registry;
pub mod runtime;
pub mod scope;
pub(crate) mod sdk_v2_js;
pub mod sys_api;
pub mod tasks;
pub mod templates;
pub mod types;
pub mod util_api;
pub mod verify;
pub mod ws_sse_api;

pub use host_api::{
    ClipboardProvider, DialogProvider, DryRunAiMock, DryRunAiToolCall, DryRunBrowserMock,
    DryRunDialogMock, DryRunExecMock, DryRunHttpMock, DryRunWsMock, HostEventSink,
    MAX_PLUGIN_BUNDLE_FILE_BYTES, MemoryClipboardProvider, MemoryDialogProvider,
    PluginAiHostConfig, PluginBrowserHostConfig, PluginHostEvent, PluginHostMode, PluginStateStore,
    StateChangeSink, SystemClipboardProvider,
};
pub use manager::{PluginManager, apply_header_edit};
pub use pool::QuickJsWorkerPool;
pub use registry::{
    GitHubRepoSpec, InstalledPluginProvenance, MAX_PLUGIN_ARCHIVE_BYTES, MAX_PLUGIN_FILE_COUNT,
    MAX_PLUGIN_SINGLE_FILE_BYTES, MAX_PLUGIN_UNPACKED_BYTES, PROVENANCE_FILENAME,
    PluginVerificationReport, REGISTRY_SCHEMA_VERSION, RegistryIndex, RegistryIndexEntry,
    RegistryPluginEntry, compute_plugin_dir_sha256, detect_plugin_capabilities,
    download_and_verify_github_plugin, extract_plugin_tar_gz, fetch_registry_index,
    github_archive_url, install_verified_plugin_atomic, list_installed_provenance,
    parse_github_repo_spec, read_plugin_provenance, resolve_github_head_ref,
    uninstall_global_plugin, validate_commit_sha, validate_plugin_id, validate_registry_entry,
    validate_repo_slug, validate_subdir, verify_plugin_dir,
};
pub use runtime::{CompiledPlugin, LogSink, PluginError, PluginRuntime};
pub use scope::ScopeMatcher;
pub use templates::{
    BuiltinPluginFile, BuiltinPluginStatus, PluginTemplate, RestoreReport, SeedReport,
    builtin_templates, extract_builtin_plugin,
};
pub use verify::{
    ActionCheckSummary, EventCheckSummary, HookCheckSummary, PageMountCheckSummary,
    PluginCheckAction, PluginCheckAiMock, PluginCheckAiToolCall, PluginCheckBrowserMock,
    PluginCheckDialogMock, PluginCheckEvent, PluginCheckExecMock, PluginCheckHttpMock,
    PluginCheckHttpRequest, PluginCheckHttpResponse, PluginCheckLogEntry, PluginCheckOptions,
    PluginCheckReport, PluginCheckTask, PluginCheckWsMessage, PluginCheckWsMock,
    PluginHooksSummary, PluginManifestSummary, PluginScriptRunOptions, PluginScriptRunReport,
    RenderCheckSummary, SearchCheckSummary, TaskCheckSummary, check_plugin_dir_with_options,
    check_plugin_source, resolve_any_plugin_entry, run_plugin_script,
};
pub use types::{
    ActionContext, ActionEffects, ActionFileData, ActionFolderData, ActionHistoryData,
    ActionPlacement,
    ActionRequestData, ActionResponseData, ActionTarget, ActionTargetBinding,
    DEFAULT_ACTION_ORDER, DEFAULT_MAX_BODY_BYTES, DEFAULT_PRIORITY, GlobalPluginCatalogItem,
    HARD_MAX_BODY_BYTES,
    HeaderEdit, LifecycleProxyState, LifecycleTickInfo, LifecycleWorkspaceInfo,
    MAX_ACTION_GROUP_DEPTH, MAX_PLUGIN_TABLE_ROWS, MAX_PLUGIN_UI_DEPTH,
    MAX_PLUGIN_UI_MENU_DEPTH, MAX_PLUGIN_UI_NODES, NewRepeaterSpec, NewWsRepeaterSpec,
    OpenDatabaseSpec, OpenDiffSpec, OpenFileSpec, OpenHistorySpec, OpenPluginSpec,
    PLUGIN_BUNDLE_ENTRY_FILES, PluginActionSpec, PluginBadgeSpec, PluginDialogFilter,
    PluginDialogKind, PluginDialogRequest, PluginEventOutcome, PluginInfo, PluginLogEntry,
    PluginLogLevel, PluginManifest, PluginNoticeAction, PluginNoticePatch, PluginNoticeSpec,
    PluginNoticeTarget, PluginOrigin, PluginSearchHit, PluginSearchQuery, PluginStatus,
    PluginTaskStatus, PluginTaskSummary, PluginUiAccordionItem, PluginUiAlign,
    PluginUiBarChartItem, PluginUiBoxDirection, PluginUiBreadcrumbItem, PluginUiButtonVariant,
    PluginUiCellValue, PluginUiContext, PluginUiDrawerAttach, PluginUiHttpMode, PluginUiInset,
    PluginUiItemContext, PluginUiJustify, PluginUiKvItem, PluginUiMenuItem, PluginUiNode,
    PluginUiOption, PluginUiOverlaySide, PluginUiPage, PluginUiPageLayout, PluginUiPageMeta,
    PluginUiReorderItem, PluginUiRequestRef, PluginUiResponseRef, PluginUiRowAction,
    PluginUiSplitDirection, PluginUiStepItem, PluginUiTabItem, PluginUiTableColumn,
    PluginUiTableRow, PluginUiTableSelectionMode, PluginUiTagItem, PluginUiToggleOption,
    PluginUiTone, PluginUiTreeItem, RawPluginSearchHit, ReloadReport, RepeaterMutation,
    RequestHookInput, RequestHookMeta, RequestMutation, RequestPatch, ResolvedPluginMenuAction,
    ResponseHookInput, ResponseHookMeta, ResponsePatch, SaveFileSpec, SendToAiSpec,
    SendToTerminalSpec, WsMessageHookInput, WsMessagePatch, bundle_dir_for_entry,
    bundle_dir_for_path, combine_path_and_query, format_request_url, is_plugin_bundle_dir,
    resolve_plugin_bundle_entry, resolve_updated_target,
};
