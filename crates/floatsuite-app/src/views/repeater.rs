//! Repeater view stub (full interactive implementation completed in Task 8).

use cpui::Ui;

use crate::state::FloatSuiteApp;

/// Renders the Repeater tab placeholder view.
pub fn show_repeater_view(app: &mut FloatSuiteApp, rep_id: u64, title: &str, ui: &mut Ui<'_>) {
    ui.column().fill().p(16).gap(10).children(|ui| {
        ui.heading(format_args!("Repeater: {title}"));
        if let Some(rep) = app.repeaters.get(&rep_id) {
            ui.text(format_args!("{}://{}:{}", rep.scheme, rep.host, rep.port))
                .text_sm()
                .mono()
                .muted();
        }
    });
}
