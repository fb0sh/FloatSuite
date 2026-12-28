//! Built-in out-of-the-box `.plugin/` bundles (`codec.plugin`, `framework-fingerprint.plugin`),
//! re-exported from [`floatsuite_core::builtin_plugins`] for both global preinstallation and
//! workspace template creation.

pub use floatsuite_core::builtin_plugins::{
    BuiltinPluginFile, BuiltinPluginSpec as PluginTemplate, BuiltinPluginStatus, RestoreReport,
    SeedReport, builtin_plugins as builtin_templates, extract_builtin_plugin,
};
