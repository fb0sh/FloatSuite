//! Plain-text workspace file editor tab view.

use cpui::{IconName, Ui};

use crate::state::FileTabState;

/// Renders a plain-text file editor, returning `(Option<new_dirty>, save_clicked)`.
pub fn show_file_editor(
    file: &mut FileTabState,
    title: &str,
    ui: &mut Ui<'_>,
) -> (Option<bool>, bool) {
    let t = ui.theme();
    let mut dirty_update: Option<bool> = None;
    let mut save_clicked = false;
    let dirty = !file.load_failed && file.dirty;

    ui.column().fill().bg(t.background).children(|ui| {
        ui.row()
            .w_fill()
            .h(34)
            .px(12)
            .gap(8)
            .items_center()
            .bg(t.background)
            .children(|ui| {
                ui.text(format_args!("{}", file.path.display()))
                    .text_sm()
                    .muted()
                    .truncate();
                ui.spacer();
                if dirty {
                    ui.badge("未保存").warning();
                }
                if ui
                    .button("保存")
                    .icon(IconName::Save)
                    .small()
                    .ghost()
                    .disabled(file.load_failed || !dirty)
                    .clicked()
                {
                    save_clicked = true;
                }
            });
        ui.separator();

        if file.load_failed {
            let msg = file
                .error
                .as_deref()
                .unwrap_or("文件读取失败，已阻止编辑与保存以避免覆盖原文件");
            ui.column().w_fill().h_fill().p(12).children(|ui| {
                ui.alert(format_args!("{msg}"))
                    .title("无法读取文件")
                    .danger();
            });
        } else {
            if let Some(err) = &file.error {
                ui.row().w_fill().px(12).py(6).children(|ui| {
                    ui.alert(format_args!("{err}")).danger();
                });
            }

            ui.column().w_fill().h_fill().p(8).children(|ui| {
                let resp = ui
                    .textarea(&mut file.content)
                    .mono()
                    .no_wrap()
                    .w_fill()
                    .h_fill()
                    .aria_label(format_args!("文件内容 {title}"));
                if resp.changed() {
                    let now_dirty = file.content != file.saved_content;
                    file.dirty = now_dirty;
                    dirty_update = Some(now_dirty);
                }
            });
        }
    });

    (dirty_update, save_clicked)
}
