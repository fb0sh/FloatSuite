//! Proxy view stub (full interactive implementation completed in Task 8).

use cpui::Ui;

use crate::state::FloatSuiteApp;

/// Renders the Proxy tab placeholder view.
pub fn show_proxy_view(app: &mut FloatSuiteApp, ui: &mut Ui<'_>) {
    ui.column().fill().p(16).gap(10).children(|ui| {
        ui.heading("Proxy");
        ui.text(format_args!(
            "监听地址: {} | 拦截队列: {}",
            app.proxy.listen_addr_input,
            app.proxy.queue.len()
        ))
        .text_sm()
        .muted();
    });
}
