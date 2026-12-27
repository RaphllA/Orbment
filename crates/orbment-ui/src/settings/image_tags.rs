use super::{SettingsEvent, SettingsView, combo, commit_edit};
use crate::theme::{self, IconKind, Tone};
use egui::{Align, Layout, Ui, vec2};
use orbment_core::config::{ClipboardImageTagsConfig, QuickAskConfig};
use serde_json::Value;

pub(super) const IMAGE_TAG_MODES: [(&str, &str); 4] = [
    ("off", "关闭"),
    ("manual", "手动（默认）"),
    ("favorite", "仅主动收藏"),
    ("auto", "自动（新图片自动外发）"),
];

pub(super) fn image_tag_mode_label(mode: &str) -> &'static str {
    IMAGE_TAG_MODES
        .iter()
        .find(|(key, _)| *key == mode)
        .map_or("手动（默认）", |(_, label)| *label)
}

impl SettingsView {
    pub(super) fn draw_clipboard_image_tags_group(
        &mut self,
        ui: &mut Ui,
        fields: &[&str],
        events: &mut Vec<SettingsEvent>,
    ) {
        let quick_ask = self
            .config
            .get("quick_ask")
            .and_then(|value| serde_json::from_value::<QuickAskConfig>(value.clone()).ok())
            .unwrap_or_default();
        let active_channel = quick_ask.active_channel_config();
        let channel_name = active_channel.name.clone();
        let qa_model = quick_ask.model.clone();
        let cached_models = active_channel.cached_models.clone();
        let domain = quick_ask
            .endpoint_domain()
            .unwrap_or_else(|| "未配置接口地址".into());

        let mut cfg = self
            .config
            .pointer("/clipboard/image_tags")
            .and_then(|value| {
                serde_json::from_value::<ClipboardImageTagsConfig>(value.clone()).ok()
            })
            .unwrap_or_default();

        let mut committed = false;
        let mut jump_to_quick_ask = false;
        let highlighted = self.highlighted_field.clone();

        theme::section_card(ui, Some("图片智能打标"), |ui| {
            theme::setting_block(ui, |ui| {
                ui.horizontal(|ui| {
                    let summary = format!(
                        "复用「AI 快速提问」当前渠道：{channel_name} · {domain} · 默认模型 {qa_model}"
                    );
                    ui.allocate_ui_with_layout(
                        vec2((ui.available_width() - 96.0).max(120.0), 22.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.add(egui::Label::new(theme::muted(&summary)).truncate())
                                .on_hover_text(&summary);
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(theme::small_button("配置渠道").icon(IconKind::ChevronRight))
                            .clicked()
                        {
                            jump_to_quick_ask = true;
                        }
                    });
                });
            });

            for &field in fields {
                let full_path = format!("clipboard.{field}");
                if highlighted.as_deref() == Some(full_path.as_str()) {
                    theme::highlight_next_row(ui);
                }
                match field {
                    "image_tags.mode" => {
                        let subtitle = match cfg.mode.as_str() {
                            "off" => "关闭打标；已保存的历史标签仍可搜索、编辑或清空",
                            "favorite" => "仅主动收藏图片时自动外发打标，也可在预览或右键手动触发",
                            "auto" => "新捕获的非敏感、非隐藏图片将自动外发打标",
                            _ => "仅在预览或右键确认缩略图、目标域名与模型后发送图片",
                        };
                        theme::setting_row_sub(ui, "打标模式", subtitle, |ui| {
                            committed |= combo(
                                ui,
                                "clipboard.image_tags.mode",
                                image_tag_mode_label(&cfg.mode).into(),
                                |ui| {
                                    let mut changed = false;
                                    for (value, caption) in IMAGE_TAG_MODES {
                                        changed |= ui
                                            .selectable_value(&mut cfg.mode, value.into(), caption)
                                            .changed();
                                    }
                                    changed
                                },
                            );
                        });
                        if cfg.mode == "auto" {
                            theme::callout(
                                ui,
                                Tone::Warning,
                                format!(
                                    "外发提示：自动模式会将新捕获的非敏感、非隐藏剪贴板图片自动发送至「{domain}」生成标签和描述，请确认渠道可信并留意每日额度与隐私风险。"
                                ),
                            );
                        }
                    }
                    "image_tags.daily_limit" => {
                        theme::setting_row_sub(
                            ui,
                            "每日请求上限",
                            "本地单日外发次数上限，设为 0 表示禁用打标请求",
                            |ui| {
                                let mut limit = cfg.daily_limit;
                                let response = ui.add_sized(
                                    [theme::NUMBER_WIDTH, 28.0],
                                    egui::DragValue::new(&mut limit).speed(1).range(0..=10_000),
                                );
                                if response.changed() {
                                    cfg.daily_limit = limit;
                                }
                                committed |= commit_edit(ui, &response);
                            },
                        );
                    }
                    "image_tags.model" => {
                        let hint = if cfg.model.trim().is_empty() {
                            format!("当前跟随快速提问模型：{qa_model}")
                        } else {
                            format!("留空可恢复跟随快速提问（{qa_model}）")
                        };
                        theme::setting_row_sub(ui, "独立模型", hint, |ui| {
                            if !cfg.model.is_empty()
                                && ui.add(theme::small_button("跟随快速提问")).clicked()
                            {
                                cfg.model.clear();
                                committed = true;
                            }
                            if !cached_models.is_empty() {
                                egui::ComboBox::from_id_salt("clipboard-image-tags-cached-models")
                                    .icon(theme::combo_icon)
                                    .width(140.0)
                                    .selected_text(format!("缓存模型（{}）", cached_models.len()))
                                    .show_ui(ui, |ui| {
                                        committed |= ui
                                            .selectable_value(
                                                &mut cfg.model,
                                                String::new(),
                                                "跟随快速提问（留空）",
                                            )
                                            .changed();
                                        for model in &cached_models {
                                            committed |= ui
                                                .selectable_value(
                                                    &mut cfg.model,
                                                    model.clone(),
                                                    model,
                                                )
                                                .changed();
                                        }
                                    });
                            }
                            let response = ui.add(
                                theme::text_input(&mut cfg.model)
                                    .id_salt("clipboard-image-tags-model")
                                    .hint_text(&qa_model)
                                    .desired_width(180.0),
                            );
                            committed |= commit_edit(ui, &response);
                        });
                    }
                    _ => {}
                }
            }
        });

        let updated = serde_json::to_value(&cfg).unwrap_or(Value::Null);
        if self.config["clipboard"]["image_tags"] != updated {
            self.config["clipboard"]["image_tags"] = updated.clone();
        }
        if committed {
            events.push(SettingsEvent::ConfigChanged {
                path: "clipboard.image_tags".into(),
                value: updated,
            });
        }
        if jump_to_quick_ask {
            self.flush_pending(events);
            self.selected = "quick_ask".into();
            self.subpages.insert("quick_ask".into(), 0);
            self.search.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Context, RawInput};
    use orbment_core::config::OrbmentConfig;
    use serde_json::json;

    #[test]
    fn clipboard_image_tags_settings_render_and_show_auto_warning() {
        let context = Context::default();
        let mut cfg = OrbmentConfig::default();
        cfg.clipboard.image_tags.mode = "auto".into();
        let mut view = SettingsView::new(json!(cfg));
        view.select_form_tab("clipboard", 1);

        let mut events = Vec::new();
        let run = |view: &mut SettingsView, events: &mut Vec<SettingsEvent>| {
            context.run(
                RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(1180.0, 900.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        view.draw_module_form(ui, events);
                    });
                },
            )
        };
        let _ = run(&mut view, &mut events);
        let output = run(&mut view, &mut events);
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|clipped| {
                let egui::Shape::Text(shape) = &clipped.shape else {
                    return None;
                };
                Some(shape.galley.text().to_owned())
            })
            .collect();
        assert!(texts.iter().any(|text| text.contains("图片智能打标")));
        assert!(texts.iter().any(|text| text.contains("外发提示")));
        assert!(texts.iter().any(|text| text.contains("api.openai.com")));
    }
}
