//! History view stub (full interactive implementation completed in Task 8).

use cpui::Ui;

use crate::state::FloatSuiteApp;

/// Renders the History tab placeholder view.
pub fn show_history_view(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    ui.column().fill().p(16).gap(10).children(|ui| {
        ui.heading("History");
        ui.text(format_args!("共 {} 条记录", app.history.total_count))
            .text_sm()
            .muted();
    });
}
