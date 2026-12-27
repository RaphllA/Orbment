use super::{ClipboardRow, ClipboardView};
use crate::theme::{self, IconKind};
use egui::Context;
use orbment_core::i18n::tr;
use std::{collections::BTreeMap, rc::Rc};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImageTagTarget {
    pub domain: String,
    pub model: String,
    pub channel_name: String,
    pub configured: bool,
}

#[derive(Clone, Debug)]
pub(super) struct TagConfirmDialog {
    pub row: Rc<ClipboardRow>,
    pub action: &'static str,
}

impl ClipboardView {
    pub(crate) fn set_tag_status(&mut self, id: String, status: String) {
        if status.trim().is_empty() {
            self.tag_statuses.remove(&id);
        } else {
            if self.tag_statuses.len() >= 64 && !self.tag_statuses.contains_key(&id) {
                self.tag_statuses.pop_first();
            }
            self.tag_statuses.insert(id, status);
        }
    }

    pub(crate) fn sync_tag_statuses(&mut self, statuses: &BTreeMap<String, String>) {
        self.tag_statuses = statuses.clone();
    }

    pub(crate) fn set_tag_target(&mut self, target: ImageTagTarget) {
        self.tag_target = target;
    }

    pub(super) fn request_image_tag(&mut self, row: &Rc<ClipboardRow>, retag: bool) {
        if row.kind != "image"
            || row.is_sensitive
            || row.image_path.is_none()
            || self.config.image_tags.mode == "off"
        {
            return;
        }
        self.tag_confirm = Some(TagConfirmDialog {
            row: row.clone(),
            action: if retag { "retagImage" } else { "tagImage" },
        });
    }

    pub(super) fn confirm_image_tag(&mut self) {
        let Some(dialog) = self.tag_confirm.take() else {
            return;
        };
        if !self.tag_target.configured
            || dialog.row.is_sensitive
            || dialog.row.image_path.is_none()
            || self.config.image_tags.mode == "off"
        {
            return;
        }
        self.emit_action(&dialog.row.id, dialog.action, None, true);
    }

    pub(super) fn open_tag_editor(&mut self, row: &ClipboardRow) {
        if row.kind != "image" || row.is_sensitive {
            return;
        }
        self.tag_editor = Some((row.id.clone(), row.image_tags.clone().unwrap_or_default()));
    }

    pub(super) fn clear_image_tags(&mut self, row_id: &str) {
        self.emit_action(row_id, "saveImageTags", Some(String::new()), false);
    }

    pub(super) fn cancel_image_tags(&mut self, row_id: &str) {
        self.emit_action(row_id, "cancelImageTags", None, false);
    }

    pub(super) fn draw_preview_image_tags(&mut self, ui: &mut egui::Ui, row: &Rc<ClipboardRow>) {
        if row.kind != "image" || row.is_sensitive {
            return;
        }
        let tags = row
            .image_tags
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let has_tags = tags.is_some();
        let status = self.tag_statuses.get(&row.id).cloned();
        let has_status = status.is_some();
        let enabled = self.config.image_tags.mode != "off" && row.image_path.is_some();

        ui.add_space(10.0);
        egui::Frame::new()
            .fill(theme::CARD)
            .stroke(theme::stroke(1.0, theme::CARD_BORDER))
            .corner_radius(8)
            .inner_margin(egui::Margin::same(8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(theme::faint("图片标签"));
                ui.add_space(4.0);
                if let Some(tags) = tags {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(tags)
                                .size(12.5)
                                .color(theme::TEXT_MUTED),
                        )
                        .wrap()
                        .selectable(true),
                    );
                } else if !has_status {
                    ui.label(theme::faint("暂无标签，可手动生成或自行编辑"));
                }
                if let Some(status) = &status {
                    ui.add_space(4.0);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(status).size(12.0).color(theme::WARNING),
                        )
                        .wrap(),
                    );
                }
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
                    let action_caption = if has_tags {
                        "重新生成"
                    } else {
                        "生成标签"
                    };
                    let button = ui
                        .add_enabled(
                            enabled,
                            theme::small_button(action_caption).icon(IconKind::Bulb),
                        )
                        .on_disabled_hover_text(if self.config.image_tags.mode == "off" {
                            "图片打标已关闭，请在剪贴板设置中开启"
                        } else {
                            "图片文件不可用"
                        });
                    if button.clicked() {
                        self.request_image_tag(row, has_tags);
                    }
                    if has_status && ui.add(theme::small_button("取消")).clicked() {
                        self.cancel_image_tags(&row.id);
                    }
                    if ui.add(theme::small_button("编辑")).clicked() {
                        self.open_tag_editor(row);
                    }
                    if has_tags && ui.add(theme::small_button("清空")).clicked() {
                        self.clear_image_tags(&row.id);
                    }
                });
            });
    }

    pub(super) fn draw_image_tag_context_menu(
        &mut self,
        ui: &mut egui::Ui,
        row: &Rc<ClipboardRow>,
    ) {
        if row.kind != "image" || row.is_sensitive {
            return;
        }
        let has_tags = row
            .image_tags
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty());
        let has_status = self.tag_statuses.contains_key(&row.id);
        let can_generate = self.config.image_tags.mode != "off" && row.image_path.is_some();

        ui.separator();
        if can_generate {
            let label = if has_tags {
                "重新生成图片标签…"
            } else {
                "生成图片标签…"
            };
            if ui.button(label).clicked() {
                self.request_image_tag(row, has_tags);
                ui.close_menu();
            }
        }
        if has_status && ui.button("取消图片打标").clicked() {
            self.cancel_image_tags(&row.id);
            ui.close_menu();
        }
        if ui.button("编辑图片标签").clicked() {
            self.open_tag_editor(row);
            ui.close_menu();
        }
        if has_tags && ui.button("清空图片标签").clicked() {
            self.clear_image_tags(&row.id);
            ui.close_menu();
        }
    }

    pub(super) fn draw_image_tag_dialogs(&mut self, context: &Context) {
        if let Some(dialog) = self.tag_confirm.clone() {
            let title = if dialog.action == "retagImage" {
                "确认重新生成图片标签"
            } else {
                "确认生成图片标签"
            };
            let mut confirmed = false;
            let mut cancelled = false;
            egui::Window::new(title)
                .collapsible(false)
                .resizable(false)
                .max_width(340.0)
                .show(context, |ui| {
                    ui.set_max_width(320.0);
                    egui::Frame::new()
                        .fill(theme::CARD)
                        .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::same(8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            self.image(ui, &dialog.row, false, 132.0, false);
                        });
                    ui.add_space(6.0);
                    let domain = if self.tag_target.domain.is_empty() {
                        "未配置接口地址"
                    } else {
                        self.tag_target.domain.as_str()
                    };
                    let model = if self.tag_target.model.is_empty() {
                        "未配置模型"
                    } else {
                        self.tag_target.model.as_str()
                    };
                    ui.label(theme::muted(format!("目标域名：{domain}")));
                    ui.label(theme::muted(format!("使用模型：{model}")));
                    if !self.tag_target.channel_name.is_empty() {
                        ui.label(theme::faint(format!(
                            "复用渠道：{}",
                            self.tag_target.channel_name
                        )));
                    }
                    ui.add_space(6.0);
                    theme::callout(
                        ui,
                        theme::Tone::Warning,
                        "将把上方图片外发至上述域名与模型以生成标签和描述，请确认不含隐私或敏感信息。",
                    );
                    if !self.tag_target.configured {
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new("请先在「AI 快速提问」中完成渠道与模型配置。")
                                .size(12.0)
                                .color(theme::DANGER),
                        );
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let can_send = self.tag_target.configured && dialog.row.image_path.is_some();
                        if ui
                            .add_enabled(can_send, theme::primary_button("同意并发送"))
                            .clicked()
                        {
                            confirmed = true;
                        }
                        if ui
                            .add(theme::secondary_button(tr("clipboard.cancel")))
                            .clicked()
                        {
                            cancelled = true;
                        }
                    });
                });
            if confirmed {
                self.confirm_image_tag();
            } else if cancelled {
                self.tag_confirm = None;
            }
        }

        if let Some((id, mut text)) = self.tag_editor.clone() {
            let mut close = false;
            egui::Window::new("编辑图片标签")
                .collapsible(false)
                .show(context, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut text)
                            .desired_rows(4)
                            .desired_width(280.0)
                            .hint_text("输入标签或描述纯文本，留空保存将清空"),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(theme::primary_button(tr("clipboard.save")))
                            .clicked()
                        {
                            self.emit_action(
                                &id,
                                "saveImageTags",
                                Some(text.trim().to_owned()),
                                false,
                            );
                            close = true;
                        }
                        if !text.trim().is_empty()
                            && ui.add(theme::secondary_button("清空")).clicked()
                        {
                            self.clear_image_tags(&id);
                            close = true;
                        }
                        if ui
                            .add(theme::secondary_button(tr("clipboard.cancel")))
                            .clicked()
                        {
                            close = true;
                        }
                    });
                });
            self.tag_editor = if close { None } else { Some((id, text)) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_popup::{ClipboardPopupEvent, PopupCommand};
    use orbment_core::config::ClipboardConfig;
    use std::path::PathBuf;

    fn image_row(id: &str, tags: Option<&str>) -> ClipboardRow {
        ClipboardRow {
            id: id.into(),
            kind: "image".into(),
            content: "media/clipboard_images/sample.png".into(),
            summary: None,
            note: None,
            image_tags: tags.map(str::to_owned),
            is_sensitive: false,
            is_favorite: false,
            is_pinned: false,
            group_ids: Vec::new(),
            image_path: Some(PathBuf::from("sample.png")),
            source: None,
            size: Some(128),
            created_at: None,
        }
    }

    #[test]
    fn image_tag_actions_require_explicit_consent_and_configured_target() {
        let mut view = ClipboardView::with_rows(
            ClipboardConfig::default(),
            vec![image_row("7", None)],
            vec![],
            0,
        );
        let row = view.rows[&0].clone();

        view.request_image_tag(&row, false);
        assert!(view.tag_confirm.is_some());
        assert!(view.commands.is_empty());

        view.confirm_image_tag();
        assert!(view.tag_confirm.is_none());
        assert!(view.commands.is_empty());

        view.set_tag_target(ImageTagTarget {
            domain: "api.example.test".into(),
            model: "vision-fast".into(),
            channel_name: "Test".into(),
            configured: true,
        });
        view.request_image_tag(&row, false);
        view.confirm_image_tag();
        assert!(matches!(
            view.commands.pop(),
            Some(PopupCommand::Event(ClipboardPopupEvent::Action {
                id,
                action,
                value: None,
                confirmed: true,
            })) if id == "7" && action == "tagImage"
        ));

        view.request_image_tag(&row, true);
        view.confirm_image_tag();
        assert!(matches!(
            view.commands.pop(),
            Some(PopupCommand::Event(ClipboardPopupEvent::Action {
                id,
                action,
                value: None,
                confirmed: true,
            })) if id == "7" && action == "retagImage"
        ));
    }

    #[test]
    fn sensitive_rows_and_off_mode_block_image_tagging_and_status_lifecycle_works() {
        let mut config = ClipboardConfig::default();
        config.image_tags.mode = "off".into();
        let mut sensitive = image_row("8", Some("secret tag"));
        sensitive.is_sensitive = true;
        let mut view = ClipboardView::with_rows(
            config,
            vec![image_row("7", Some("猫 窗台")), sensitive],
            vec![],
            0,
        );
        view.set_tag_target(ImageTagTarget {
            domain: "api.example.test".into(),
            model: "vision-fast".into(),
            channel_name: "Test".into(),
            configured: true,
        });

        let normal = view.rows[&0].clone();
        view.request_image_tag(&normal, true);
        assert!(view.tag_confirm.is_none());

        view.config.image_tags.mode = "manual".into();
        let blocked = view.rows[&1].clone();
        view.request_image_tag(&blocked, false);
        assert!(view.tag_confirm.is_none());
        view.open_tag_editor(&blocked);
        assert!(view.tag_editor.is_none());

        view.set_tag_status("7".into(), "正在生成标签…".into());
        assert_eq!(
            view.tag_statuses.get("7").map(String::as_str),
            Some("正在生成标签…")
        );
        view.cancel_image_tags("7");
        assert!(matches!(
            view.commands.pop(),
            Some(PopupCommand::Event(ClipboardPopupEvent::Action {
                id,
                action,
                value: None,
                confirmed: false,
            })) if id == "7" && action == "cancelImageTags"
        ));
        view.set_tag_status("7".into(), String::new());
        assert!(!view.tag_statuses.contains_key("7"));

        view.clear_image_tags("7");
        assert!(matches!(
            view.commands.pop(),
            Some(PopupCommand::Event(ClipboardPopupEvent::Action {
                id,
                action,
                value: Some(value),
                confirmed: false,
            })) if id == "7" && action == "saveImageTags" && value.is_empty()
        ));
    }
}
