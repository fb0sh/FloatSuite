use cpui::Options;
use floatsuite_app::{FloatSuiteApp, ThemeMode, build_keymap, build_theme};

fn main() -> Result<(), cpui::Error> {
    let options = Options::new("FloatSuite")
        .app_id("com.floatsuite.ide")
        .size(1280, 800)
        .min_size(860, 540)
        .integrated_title_bar(true)
        .themes(build_theme(ThemeMode::Light), build_theme(ThemeMode::Dark))
        .keymap(build_keymap());
    cpui::run(options, FloatSuiteApp::new())
}
