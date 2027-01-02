#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use cpui::Options;
use floatsuite_app::{FloatSuiteApp, ThemeMode, build_keymap, build_theme};

fn main() -> Result<(), cpui::Error> {
    if let Some(code) = floatsuite_app::cli::try_run_cli_from_args(std::env::args()) {
        std::process::exit(code);
    }

    let options = Options::new("FloatSuite")
        .app_id("com.floatsuite.ide")
        .size(1280, 800)
        .min_size(860, 540)
        .themes(build_theme(ThemeMode::Light), build_theme(ThemeMode::Dark))
        .keymap(build_keymap());

    let options = match cpui::Bitmap::from_png(include_bytes!("../../../assets/icons/png/128.png")) {
        Ok(icon) => options.icon(icon),
        Err(_) => options,
    };

    #[cfg(target_os = "macos")]
    let options = options.integrated_title_bar(true);
    #[cfg(not(target_os = "macos"))]
    let options = options.decorations(false);

    cpui::run(options, FloatSuiteApp::new())
}
