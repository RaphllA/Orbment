use super::{SettingsEvent, SettingsView, commit_edit, label};
use crate::theme::{self, IconKind};
use egui::{Align, FontId, Frame, Layout, Margin, RichText, Sense, Ui, vec2};
use orbment_core::i18n::tr;
use serde_json::{Value, json};

const CARD_GAP: f32 = 10.0;
const SIDE_BY_SIDE_MIN_WIDTH: f32 = 520.0;

/// Common registered audio actions accepted by `audio.knob_remap.action` without extra parameters.
pub(super) const KNOB_AUDIO_ACTIONS: &[&str] = &[
    "audio.switch_playback",
    "audio.switch_recording",
    "audio.toggle_mic_mute",
    "audio.mixer",
    "audio.foreground_mute",
    "audio.foreground_volume_up",
    "audio.foreground_volume_down",
    "audio.quick_menu_playback",
    "audio.quick_menu_recording",
    "none",
];

#[derive(Default)]
pub(super) struct AudioUiState {
    /// Local collapse state for disconnected selected devices: `[playback, recording]`.
    /// Stored on `SettingsView` so device snapshots never reset user interaction.
    pub(super) offline_expanded: [bool; 2],
}

#[derive(Clone, Debug)]
struct AudioDeviceEntry {
    id: String,
    name: String,
}

struct DefaultDeviceCard {
    kind: &'static str,
    title_key: &'static str,
    menu_title_key: &'static str,
    action: &'static str,
    icon: IconKind,
    audio_enabled: bool,
    devices: Vec<AudioDeviceEntry>,
    default_id: Option<String>,
    muted: Option<bool>,
}

fn parse_device_entries(devices: &Value, kind: &str) -> Vec<AudioDeviceEntry> {
    devices
        .get(kind)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?;
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .unwrap_or(id);
            Some(AudioDeviceEntry {
                id: id.to_owned(),
                name: name.to_owned(),
            })
        })
        .collect()
}

fn is_preset_knob_action(action: &str) -> bool {
    KNOB_AUDIO_ACTIONS.contains(&action)
}

pub(super) fn edit_knob_action(ui: &mut Ui, path: &str, value: &mut Value) -> bool {
    let Value::String(text) = value else {
        return false;
    };
    let custom_mode_id = ui.make_persistent_id((path, "custom_mode"));
    let is_preset = is_preset_knob_action(text.as_str());
    let stored_custom = ui.data(|data| data.get_temp::<bool>(custom_mode_id).unwrap_or(false));
    let mut custom_mode = !is_preset || stored_custom;
    let selected_text = if custom_mode {
        tr("settings.audio_knob_custom")
    } else {
        tr(&format!("settings.option.{text}"))
    };
    let mut changed = false;

    theme::setting_row(ui, theme::row_label(label("action")), |ui| {
        egui::ComboBox::from_id_salt(path)
            .icon(theme::combo_icon)
            .width(220.0)
            .height(390.0)
            .truncate()
            .selected_text(selected_text)
            .show_ui(ui, |ui| {
                for &action in KNOB_AUDIO_ACTIONS {
                    let selected = !custom_mode && text.as_str() == action;
                    let caption = tr(&format!("settings.option.{action}"));
                    if ui
                        .selectable_label(selected, caption)
                        .on_hover_text(action)
                        .clicked()
                    {
                        if text.as_str() != action {
                            *text = action.to_owned();
                            changed = true;
                        }
                        custom_mode = false;
                    }
                }
                ui.separator();
                if ui
                    .selectable_label(custom_mode, tr("settings.audio_knob_custom"))
                    .clicked()
                {
                    custom_mode = true;
                }
            });
    });

    if custom_mode {
        theme::setting_row_sub(
            ui,
            tr("settings.audio_knob_custom_label"),
            tr("settings.audio_knob_custom_hint"),
            |ui| {
                let response = ui.add(
                    theme::text_input(text)
                        .id_salt((path, "custom_input"))
                        .desired_width(240.0)
                        .hint_text("audio.switch_playback"),
                );
                if commit_edit(ui, &response) {
                    changed = true;
                }
            },
        );
    }

    ui.data_mut(|data| data.insert_temp(custom_mode_id, custom_mode));
    changed
}

fn draw_default_device_card(
    ui: &mut Ui,
    card_width: f32,
    card: &DefaultDeviceCard,
    events: &mut Vec<SettingsEvent>,
) {
    let default_entry = card
        .default_id
        .as_deref()
        .and_then(|id| card.devices.iter().find(|device| device.id == id));
    let (display_name, hover_name, has_active_device) = if !card.audio_enabled {
        (tr("settings.audio_module_disabled"), String::new(), false)
    } else if let Some(entry) = default_entry {
        (entry.name.clone(), entry.name.clone(), true)
    } else if let Some(id) = card.default_id.as_deref().filter(|id| !id.is_empty()) {
        (id.to_owned(), id.to_owned(), true)
    } else {
        (tr("settings.audio_no_default_device"), String::new(), false)
    };

    let can_switch = card.audio_enabled
        && !card.devices.is_empty()
        && (card.devices.len() > 1
            || card.default_id.as_deref() != Some(card.devices[0].id.as_str()));

    let inner_width = (card_width - 26.0).max(80.0);
    ui.push_id(("audio-default-card", card.kind), |ui| {
        Frame::new()
            .fill(theme::CARD)
            .stroke(theme::stroke(1.0, theme::CARD_BORDER))
            .corner_radius(theme::CONTROL_RADIUS)
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_width(inner_width);

                ui.allocate_ui_with_layout(
                    vec2(inner_width, 18.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        theme::icon(
                            ui,
                            card.icon,
                            if card.audio_enabled {
                                theme::ACCENT
                            } else {
                                theme::TEXT_FAINT
                            },
                        );
                        ui.add(
                            egui::Label::new(theme::muted(tr(card.title_key))).selectable(false),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if card.audio_enabled {
                                if card.muted == Some(true) {
                                    theme::pill(
                                        ui,
                                        tr("settings.audio_muted_short"),
                                        theme::WARNING,
                                        theme::WARNING_BG,
                                    );
                                } else if !card.devices.is_empty() {
                                    ui.label(theme::faint(format!(
                                        "{} 台可用",
                                        card.devices.len()
                                    )));
                                }
                            }
                        });
                    },
                );

                ui.add_space(6.0);

                ui.allocate_ui_with_layout(
                    vec2(inner_width, 28.0),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let button_resp = ui
                            .add_enabled_ui(can_switch, |ui| {
                                ui.menu_button(tr("settings.audio_switch_device"), |ui| {
                                    ui.set_min_width(180.0);
                                    ui.set_max_width(300.0);
                                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                                    ui.add(
                                        egui::Label::new(theme::muted(tr(card.menu_title_key)))
                                            .selectable(false),
                                    );
                                    ui.separator();
                                    egui::ScrollArea::vertical()
                                        .id_salt(("audio-default-menu", card.kind))
                                        .max_height(240.0)
                                        .auto_shrink([false, true])
                                        .show(ui, |ui| {
                                            ui.with_layout(
                                                Layout::top_down_justified(Align::Min),
                                                |ui| {
                                                    for device in &card.devices {
                                                        let is_current = card.default_id.as_deref()
                                                            == Some(device.id.as_str());
                                                        let item_label = if is_current {
                                                            format!("✓ {}", device.name)
                                                        } else {
                                                            device.name.clone()
                                                        };
                                                        let item_resp = ui
                                                            .selectable_label(
                                                                is_current, item_label,
                                                            )
                                                            .on_hover_text(device.name.as_str());
                                                        if item_resp.clicked() {
                                                            if !is_current {
                                                                events.push(
                                                                    SettingsEvent::Action {
                                                                        action: card.action.into(),
                                                                        params: json!({
                                                                            "device_id": device.id
                                                                        }),
                                                                    },
                                                                );
                                                            }
                                                            ui.close_menu();
                                                        }
                                                    }
                                                },
                                            );
                                        });
                                })
                                .response
                            })
                            .inner;
                        if !can_switch {
                            let reason = if !card.audio_enabled {
                                tr("settings.audio_module_disabled")
                            } else if card.devices.is_empty() {
                                tr("settings.no_devices")
                            } else {
                                tr("settings.audio_switch_only_one")
                            };
                            button_resp.on_hover_text(reason);
                        }

                        let name_width = ui.available_width().max(16.0);
                        ui.allocate_ui_with_layout(
                            vec2(name_width, 28.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                let (font, color) = if has_active_device && card.audio_enabled {
                                    (theme::bold(ui.ctx(), 14.0), theme::TEXT)
                                } else {
                                    (FontId::proportional(13.5), theme::TEXT_MUTED)
                                };
                                let label_resp = ui.add(
                                    egui::Label::new(
                                        RichText::new(display_name.as_str())
                                            .font(font)
                                            .color(color),
                                    )
                                    .truncate()
                                    .selectable(false),
                                );
                                if !hover_name.is_empty() {
                                    label_resp.on_hover_text(hover_name.as_str());
                                }
                            },
                        );
                    },
                );
            });
    });
}

struct DeviceCycleRow<'a> {
    icon: IconKind,
    name: &'a str,
    id: &'a str,
    is_default: bool,
    offline: bool,
}

fn draw_device_cycle_row(ui: &mut Ui, row: &DeviceCycleRow<'_>, checked: &mut bool) -> bool {
    let mut toggled = false;
    Frame::new()
        .fill(theme::CARD)
        .stroke(theme::stroke(1.0, theme::CARD_BORDER))
        .corner_radius(theme::CONTROL_RADIUS)
        .inner_margin(Margin::symmetric(12, 0))
        .show(ui, |ui| {
            let width = ui.available_width();
            ui.allocate_ui_with_layout(
                vec2(width, theme::ROW_HEIGHT),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if theme::toggle_switch(ui, checked)
                        .on_hover_text(tr("settings.audio_cycle_role_hint"))
                        .changed()
                    {
                        toggled = true;
                    }
                    let state_text = if *checked {
                        theme::muted(tr("settings.audio_cycle_enabled"))
                    } else {
                        theme::faint(tr("settings.audio_cycle_disabled"))
                    };
                    ui.add(egui::Label::new(state_text).selectable(false));
                    if row.offline {
                        theme::pill(
                            ui,
                            tr("settings.device_offline"),
                            theme::TEXT_FAINT,
                            theme::CONTROL,
                        );
                    } else if row.is_default {
                        theme::icon_pill(
                            ui,
                            IconKind::Check,
                            tr("settings.device_default"),
                            theme::GREEN,
                            theme::GREEN_BG,
                        );
                    }

                    let name_width = ui.available_width().max(24.0);
                    ui.allocate_ui_with_layout(
                        vec2(name_width, theme::ROW_HEIGHT),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            theme::icon(
                                ui,
                                row.icon,
                                if row.offline {
                                    theme::TEXT_FAINT
                                } else {
                                    theme::TEXT_MUTED
                                },
                            );
                            let text_color = if row.offline {
                                theme::TEXT_MUTED
                            } else {
                                theme::TEXT
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(row.name).size(14.0).color(text_color),
                                )
                                .truncate()
                                .selectable(false),
                            )
                            .on_hover_text(format!("{}\n{}", row.name, row.id));
                        },
                    );
                },
            );
        });
    toggled
}

impl SettingsView {
    pub(super) fn draw_audio_default_cards(&self, ui: &mut Ui, events: &mut Vec<SettingsEvent>) {
        let audio_enabled = self.module_enabled("audio") != Some(false);
        let playback = DefaultDeviceCard {
            kind: "playback",
            title_key: "settings.audio_default_playback",
            menu_title_key: "settings.audio_choose_playback",
            action: "audio.switch_playback",
            icon: IconKind::Speaker,
            audio_enabled,
            devices: parse_device_entries(&self.audio_devices, "playback"),
            default_id: self
                .audio_devices
                .get("default_playback")
                .and_then(Value::as_str)
                .map(str::to_owned),
            muted: None,
        };
        let recording = DefaultDeviceCard {
            kind: "recording",
            title_key: "settings.audio_default_recording",
            menu_title_key: "settings.audio_choose_recording",
            action: "audio.switch_recording",
            icon: IconKind::Microphone,
            audio_enabled,
            devices: parse_device_entries(&self.audio_devices, "recording"),
            default_id: self
                .audio_devices
                .get("default_recording")
                .and_then(Value::as_str)
                .map(str::to_owned),
            muted: self
                .audio_devices
                .get("microphone_muted")
                .and_then(Value::as_bool),
        };

        let available = ui.available_width();
        if available >= SIDE_BY_SIDE_MIN_WIDTH {
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.x = CARD_GAP;
                ui.columns(2, |columns| {
                    for (column, card) in columns.iter_mut().zip([&playback, &recording]) {
                        draw_default_device_card(column, column.available_width(), card, events);
                    }
                });
            });
        } else {
            draw_default_device_card(ui, available, &playback, events);
            ui.add_space(8.0);
            draw_default_device_card(ui, available, &recording, events);
        }
        ui.add_space(10.0);
    }

    pub(super) fn draw_audio_devices(&mut self, ui: &mut Ui, events: &mut Vec<SettingsEvent>) {
        let cycle_all = self
            .config
            .pointer("/audio/cycle_mode")
            .and_then(Value::as_str)
            == Some("All");
        for (list_index, (kind, field, icon)) in [
            ("playback", "selected_playback_devices", IconKind::Speaker),
            (
                "recording",
                "selected_recording_devices",
                IconKind::Microphone,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let available = self
                .audio_devices
                .get(kind)
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice);
            let default_id = self
                .audio_devices
                .get(format!("default_{kind}"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let Some(selected) = self
                .config
                .get_mut("audio")
                .and_then(|audio| audio.get_mut(field))
                .and_then(Value::as_array_mut)
            else {
                continue;
            };
            let offline_devices: Vec<Value> = selected
                .iter()
                .filter(|item| !available.iter().any(|device| device["id"] == item["id"]))
                .cloned()
                .collect();
            let mut changed = false;
            let expanded = &mut self.audio_ui.offline_expanded[list_index];

            let checked_count = available
                .iter()
                .filter(|device| selected.iter().any(|item| item["id"] == device["id"]))
                .count();
            theme::section_card(ui, Some(&label(field)), |ui| {
                let hint = if cycle_all {
                    "当前轮换所有在线设备。切到「已选择的可用设备」后，以下选择生效。"
                } else if checked_count < 2 && available.len() >= 2 {
                    "选中的在线设备不足两台，快捷键会轮换所有在线设备。"
                } else {
                    "快捷键按勾选顺序轮换，跳过未连接设备。"
                };
                ui.label(theme::muted(hint))
                    .on_hover_text(tr("settings.devices_hint"));
                if self.only_modified {
                    ui.label(theme::faint(
                        "本机音频设备列表取决于当前硬件，不参与「只看已修改」筛选。",
                    ));
                }
                if available.is_empty() && offline_devices.is_empty() {
                    ui.label(theme::faint(tr("settings.no_devices")));
                }

                for device in available {
                    let id = device["id"].as_str().unwrap_or_default();
                    let name = device["name"]
                        .as_str()
                        .filter(|name| !name.is_empty())
                        .unwrap_or(id);
                    let mut checked = selected.iter().any(|item| item["id"].as_str() == Some(id));
                    ui.push_id(("online", id), |ui| {
                        let row = DeviceCycleRow {
                            icon,
                            name,
                            id,
                            is_default: default_id.as_deref() == Some(id),
                            offline: false,
                        };
                        if draw_device_cycle_row(ui, &row, &mut checked) {
                            selected.retain(|item| item["id"].as_str() != Some(id));
                            if checked {
                                selected.push(device.clone());
                            }
                            changed = true;
                        }
                    });
                }

                if !offline_devices.is_empty() {
                    let heading = format!(
                        "{}（{}）",
                        tr("settings.audio_offline_devices"),
                        offline_devices.len()
                    );
                    let hint = tr("settings.audio_offline_preserved_hint");
                    let toggle_label = tr(if *expanded {
                        "settings.collapse"
                    } else {
                        "settings.expand"
                    });
                    let chevron = if *expanded {
                        IconKind::ChevronDown
                    } else {
                        IconKind::ChevronRight
                    };

                    Frame::new()
                        .fill(theme::NAV_BG)
                        .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                        .corner_radius(theme::CONTROL_RADIUS)
                        .inner_margin(Margin::symmetric(12, 6))
                        .show(ui, |ui| {
                            let width = ui.available_width();
                            ui.allocate_ui_with_layout(
                                vec2(width, 28.0),
                                Layout::right_to_left(Align::Center),
                                |ui| {
                                    if ui
                                        .add(theme::small_button(toggle_label).icon(chevron))
                                        .clicked()
                                    {
                                        *expanded = !*expanded;
                                    }
                                    let left_width = ui.available_width().max(24.0);
                                    let header_rect = ui
                                        .allocate_ui_with_layout(
                                            vec2(left_width, 28.0),
                                            Layout::left_to_right(Align::Center),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(heading.as_str())
                                                            .size(13.0)
                                                            .color(theme::TEXT_MUTED),
                                                    )
                                                    .selectable(false),
                                                );
                                                ui.add(
                                                    egui::Label::new(theme::faint(hint.as_str()))
                                                        .truncate()
                                                        .selectable(false),
                                                )
                                                .on_hover_text(hint.as_str());
                                            },
                                        )
                                        .response
                                        .rect;
                                    if ui
                                        .interact(
                                            header_rect,
                                            ui.id().with(("audio-offline-toggle", kind)),
                                            Sense::click(),
                                        )
                                        .clicked()
                                    {
                                        *expanded = !*expanded;
                                    }
                                },
                            );
                        });

                    if *expanded {
                        ui.indent(("audio-offline-list", kind), |ui| {
                            for device in &offline_devices {
                                let id = device["id"].as_str().unwrap_or_default();
                                let name = device["name"]
                                    .as_str()
                                    .filter(|name| !name.is_empty())
                                    .unwrap_or(id);
                                let mut checked =
                                    selected.iter().any(|item| item["id"].as_str() == Some(id));
                                ui.push_id(("offline", id), |ui| {
                                    let row = DeviceCycleRow {
                                        icon,
                                        name,
                                        id,
                                        is_default: false,
                                        offline: true,
                                    };
                                    if draw_device_cycle_row(ui, &row, &mut checked) {
                                        selected.retain(|item| item["id"].as_str() != Some(id));
                                        if checked {
                                            selected.push(device.clone());
                                        }
                                        changed = true;
                                    }
                                });
                            }
                        });
                    }
                }
            });

            if changed {
                events.push(SettingsEvent::ConfigChanged {
                    path: format!("audio.{field}"),
                    value: Value::Array(selected.clone()),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{
        ModifiedState, edit_value, form_tabs, nav_label, page_description, search_settings,
    };
    use egui::Context;
    use orbment_core::config::OrbmentConfig;

    fn run_frame(
        context: &Context,
        view: &mut SettingsView,
        size: egui::Vec2,
        input: Vec<egui::Event>,
        events: &mut Vec<SettingsEvent>,
    ) -> egui::FullOutput {
        context.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events: input,
                ..Default::default()
            },
            |context| view.draw(context, events),
        )
    }

    fn all_visible_texts(output: &egui::FullOutput, text: &str) -> Vec<egui::Rect> {
        output
            .shapes
            .iter()
            .filter_map(|clipped| {
                let egui::Shape::Text(shape) = &clipped.shape else {
                    return None;
                };
                let rect = egui::Rect::from_min_size(shape.pos, shape.galley.size());
                (shape.galley.text() == text && clipped.clip_rect.intersects(rect)).then_some(rect)
            })
            .collect()
    }

    fn click_point(
        context: &Context,
        view: &mut SettingsView,
        size: egui::Vec2,
        pos: egui::Pos2,
        events: &mut Vec<SettingsEvent>,
    ) -> egui::FullOutput {
        let mut last = None;
        for pressed in [true, false] {
            last = Some(run_frame(
                context,
                view,
                size,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                events,
            ));
        }
        last.expect("click frame")
    }

    #[test]
    fn audio_page_title_description_and_tab_layout_match_architecture() {
        assert_eq!(nav_label("audio"), "音频与混音");
        assert!(page_description("audio").contains("混音"));

        let tabs = form_tabs("audio");
        let titles: Vec<&str> = tabs.iter().map(|(title, _)| *title).collect();
        assert_eq!(
            titles,
            vec![
                "设备与快捷键",
                "应用混音",
                "通知横幅与托盘",
                "场景配置与进程路由",
            ]
        );
        assert_eq!(tabs[1].1.len(), 1);
        assert_eq!(tabs[1].1[0].0, "应用混音快捷键");
        assert_eq!(
            tabs[1].1[0].1,
            &[
                "mixer_hotkey",
                "foreground_volume_up_hotkey",
                "foreground_volume_down_hotkey",
                "foreground_mute_hotkey",
            ]
        );
        let home_groups: Vec<&str> = tabs[0].1.iter().map(|(title, _)| *title).collect();
        assert_eq!(
            home_groups,
            vec!["切换快捷键", "设备切换规则", "可选：音量旋钮"]
        );
    }

    #[test]
    fn default_device_cards_switch_explicit_device_and_avoid_overflow() {
        let context = Context::default();
        let long_playback =
            "超长名称扬声器设备 (Realtek High Definition USB-C Audio DAC Pro Max Ultra Edition)";
        let second_playback = "耳机 (Sony WH-1000XM5)";
        let long_mic = "超长名称电容麦克风阵列 (USB Broadcast Studio Condenser Microphone 48kHz)";
        let second_mic = "USB 麦克风 (Blue Yeti)";

        let mut view = SettingsView::new(json!(OrbmentConfig::default()));
        view.selected = "audio".into();
        view.audio_devices = json!({
            "playback": [
                {"id": "pb-1", "name": long_playback},
                {"id": "pb-2", "name": second_playback}
            ],
            "recording": [
                {"id": "rec-1", "name": long_mic},
                {"id": "rec-2", "name": second_mic}
            ],
            "default_playback": "pb-1",
            "default_recording": "rec-1",
            "playback_volume": 0.65,
            "microphone_muted": true
        });

        let mut events = Vec::new();
        for size in [vec2(1180.0, 900.0), vec2(620.0, 900.0)] {
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
            let _ = run_frame(&context, &mut view, size, Vec::new(), &mut events);
            let output = run_frame(&context, &mut view, size, Vec::new(), &mut events);
            let buttons = all_visible_texts(&output, &tr("settings.audio_switch_device"));
            assert_eq!(
                buttons.len(),
                2,
                "two switch buttons must render at {size:?}"
            );
            for rect in &buttons {
                assert!(
                    screen.contains_rect(*rect),
                    "switch button must stay inside viewport at {size:?}: {rect:?}"
                );
            }
            if size.x >= 1000.0 {
                assert!(
                    (buttons[0].center().y - buttons[1].center().y).abs() < 4.0,
                    "cards should sit side-by-side on wide windows"
                );
            } else {
                assert!(
                    buttons[1].top() > buttons[0].bottom(),
                    "cards should stack vertically on narrow windows"
                );
            }
        }

        let wide = vec2(1180.0, 900.0);
        events.clear();
        let output = run_frame(&context, &mut view, wide, Vec::new(), &mut events);
        let buttons = all_visible_texts(&output, &tr("settings.audio_switch_device"));
        click_point(&context, &mut view, wide, buttons[0].center(), &mut events);
        let menu = run_frame(&context, &mut view, wide, Vec::new(), &mut events);
        let target = all_visible_texts(&menu, second_playback)
            .into_iter()
            .last()
            .expect("playback device option in popup menu");
        click_point(&context, &mut view, wide, target.center(), &mut events);
        assert!(events.iter().any(|event| matches!(
            event,
            SettingsEvent::Action { action, params }
                if action == "audio.switch_playback" && params["device_id"] == "pb-2"
        )));

        events.clear();
        let output = run_frame(&context, &mut view, wide, Vec::new(), &mut events);
        let buttons = all_visible_texts(&output, &tr("settings.audio_switch_device"));
        click_point(&context, &mut view, wide, buttons[1].center(), &mut events);
        let menu = run_frame(&context, &mut view, wide, Vec::new(), &mut events);
        let target = all_visible_texts(&menu, second_mic)
            .into_iter()
            .last()
            .expect("recording device option in popup menu");
        click_point(&context, &mut view, wide, target.center(), &mut events);
        assert!(events.iter().any(|event| matches!(
            event,
            SettingsEvent::Action { action, params }
                if action == "audio.switch_recording" && params["device_id"] == "rec-2"
        )));
    }

    #[test]
    fn offline_devices_default_collapsed_keep_selections_and_survive_refresh() {
        let context = Context::default();
        let mut config = json!(OrbmentConfig::default());
        config["audio"]["selected_playback_devices"] = json!([
            {"id": "pb-online-1", "name": "桌面扬声器"},
            {"id": "pb-offline-1", "name": "客厅电视 (HDMI)"},
            {"id": "pb-offline-2", "name": "蓝牙音箱 (离线)"}
        ]);
        let mut view = SettingsView::new(config);
        view.selected = "audio".into();
        view.audio_devices = json!({
            "playback": [
                {"id": "pb-online-1", "name": "桌面扬声器"},
                {"id": "pb-online-2", "name": "头戴耳机"}
            ],
            "recording": [],
            "default_playback": "pb-online-1",
            "default_recording": null
        });

        let size = vec2(1180.0, 1400.0);
        let mut events = Vec::new();
        let _ = run_frame(&context, &mut view, size, Vec::new(), &mut events);
        let output = run_frame(&context, &mut view, size, Vec::new(), &mut events);

        assert!(!view.audio_ui.offline_expanded[0]);
        assert!(
            !all_visible_texts(&output, "未连接设备（2）").is_empty(),
            "collapsed offline header should show count"
        );
        assert!(
            all_visible_texts(&output, "客厅电视 (HDMI)").is_empty(),
            "offline devices should be hidden while collapsed"
        );
        assert!(
            !all_visible_texts(&output, &tr("settings.device_default")).is_empty(),
            "system default badge should be shown"
        );

        // Toggle an online device while offline devices remain collapsed and verify offline items stay intact.
        let second_row_y = all_visible_texts(&output, "头戴耳机")
            .into_iter()
            .last()
            .expect("second online playback device row")
            .center()
            .y;
        let toggle_rect = output
            .shapes
            .iter()
            .filter_map(|clipped| {
                let egui::Shape::Rect(shape) = &clipped.shape else {
                    return None;
                };
                (shape.rect.size() == vec2(38.0, 21.0)
                    && (shape.rect.center().y - second_row_y).abs() < 16.0)
                    .then_some(shape.rect)
            })
            .next()
            .expect("second online playback device toggle");
        events.clear();
        click_point(&context, &mut view, size, toggle_rect.center(), &mut events);
        let updated = events
            .iter()
            .find_map(|event| match event {
                SettingsEvent::ConfigChanged { path, value }
                    if path == "audio.selected_playback_devices" =>
                {
                    value.as_array()
                }
                _ => None,
            })
            .expect("toggling online device should emit selected_playback_devices");
        let ids: Vec<&str> = updated
            .iter()
            .filter_map(|item| item["id"].as_str())
            .collect();
        assert!(ids.contains(&"pb-online-1"));
        assert!(ids.contains(&"pb-online-2"));
        assert!(ids.contains(&"pb-offline-1"));
        assert!(ids.contains(&"pb-offline-2"));

        // Expand offline list, refresh audio_devices snapshot, and verify collapse state persists.
        let expand_pos = all_visible_texts(&output, "未连接设备（2）")[0].center();
        click_point(&context, &mut view, size, expand_pos, &mut events);
        assert!(view.audio_ui.offline_expanded[0]);

        view.audio_devices = json!({
            "playback": [
                {"id": "pb-online-1", "name": "桌面扬声器"},
                {"id": "pb-online-2", "name": "头戴耳机"},
                {"id": "pb-online-3", "name": "显示器音频"}
            ],
            "recording": [],
            "default_playback": "pb-online-2",
            "default_recording": null
        });
        let after_refresh = run_frame(&context, &mut view, size, Vec::new(), &mut events);
        assert!(view.audio_ui.offline_expanded[0]);
        assert!(
            !all_visible_texts(&after_refresh, "客厅电视 (HDMI)").is_empty(),
            "expanded offline devices should remain visible after device refresh"
        );
    }

    #[test]
    fn knob_action_preserves_custom_string_and_supports_presets_and_search() {
        let mut cfg = OrbmentConfig::default();
        cfg.audio.knob_remap.action = "memory.clean".into();
        let view = SettingsView::new(json!(cfg));
        assert_eq!(
            view.field_modified_state("audio", "knob_remap.action"),
            ModifiedState::Modified
        );
        let hits = view.collect_search_matches("knob_remap.action");
        assert!(hits.iter().any(|item| {
            item.module == "audio" && item.field == "knob_remap.action" && item.tab_index == 0
        }));

        let bridge = search_settings(&json!(OrbmentConfig::default()), "knob_remap.action");
        let entry = bridge
            .iter()
            .find(|item| item["path"] == "audio.knob_remap.action")
            .expect("knob_remap.action in search_settings");
        assert!(
            entry["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item == "audio.mixer")
        );

        // Rendering a custom action must never overwrite it or emit changes on wheel/idle frames.
        let context = Context::default();
        let mut value = json!("my.custom_action");
        let mut changed = false;
        for _ in 0..3 {
            let _ = context.run(
                egui::RawInput {
                    events: vec![egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: vec2(0.0, -120.0),
                        modifiers: egui::Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                |context| {
                    egui::CentralPanel::default().show(context, |ui| {
                        changed |= edit_value(ui, "action", "audio.knob_remap.action", &mut value);
                    });
                },
            );
        }
        assert_eq!(value, json!("my.custom_action"));
        assert!(!changed);

        // Selecting a preset from the dropdown updates the value cleanly.
        let preset_ctx = Context::default();
        let mut preset_value = json!("audio.switch_playback");
        let size = vec2(800.0, 480.0);
        let draw_knob = |events: Vec<egui::Event>, val: &mut Value, dirty: &mut bool| {
            preset_ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    events,
                    ..Default::default()
                },
                |context| {
                    egui::CentralPanel::default().show(context, |ui| {
                        *dirty |= edit_value(ui, "action", "audio.knob_remap.action", val);
                    });
                },
            )
        };
        let mut preset_changed = false;
        let _ = draw_knob(Vec::new(), &mut preset_value, &mut preset_changed);
        let output = draw_knob(Vec::new(), &mut preset_value, &mut preset_changed);
        let combo_pos =
            all_visible_texts(&output, &tr("settings.option.audio.switch_playback"))[0].center();
        for pressed in [true, false] {
            let _ = draw_knob(
                vec![
                    egui::Event::PointerMoved(combo_pos),
                    egui::Event::PointerButton {
                        pos: combo_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut preset_value,
                &mut preset_changed,
            );
        }
        let popup = draw_knob(Vec::new(), &mut preset_value, &mut preset_changed);
        let mixer_pos = all_visible_texts(&popup, &tr("settings.option.audio.mixer"))
            .into_iter()
            .last()
            .expect("audio.mixer option in dropdown")
            .center();
        for pressed in [true, false] {
            let _ = draw_knob(
                vec![
                    egui::Event::PointerMoved(mixer_pos),
                    egui::Event::PointerButton {
                        pos: mixer_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut preset_value,
                &mut preset_changed,
            );
        }
        assert!(preset_changed);
        assert_eq!(preset_value, json!("audio.mixer"));

        // Switching to custom mode exposes the text field and commits manual edits on Enter.
        preset_changed = false;
        let output = draw_knob(Vec::new(), &mut preset_value, &mut preset_changed);
        let combo_pos = all_visible_texts(&output, &tr("settings.option.audio.mixer"))[0].center();
        for pressed in [true, false] {
            let _ = draw_knob(
                vec![
                    egui::Event::PointerMoved(combo_pos),
                    egui::Event::PointerButton {
                        pos: combo_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut preset_value,
                &mut preset_changed,
            );
        }
        let popup = draw_knob(Vec::new(), &mut preset_value, &mut preset_changed);
        let custom_opt = all_visible_texts(&popup, &tr("settings.audio_knob_custom"))
            .into_iter()
            .last()
            .expect("custom option in dropdown")
            .center();
        for pressed in [true, false] {
            let _ = draw_knob(
                vec![
                    egui::Event::PointerMoved(custom_opt),
                    egui::Event::PointerButton {
                        pos: custom_opt,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut preset_value,
                &mut preset_changed,
            );
        }
        assert!(!preset_changed);
        assert_eq!(preset_value, json!("audio.mixer"));

        let custom_view = draw_knob(Vec::new(), &mut preset_value, &mut preset_changed);
        let input_pos = all_visible_texts(&custom_view, "audio.mixer")
            .into_iter()
            .last()
            .expect("custom action text input showing current value")
            .center();
        for pressed in [true, false] {
            let _ = draw_knob(
                vec![
                    egui::Event::PointerMoved(input_pos),
                    egui::Event::PointerButton {
                        pos: input_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                &mut preset_value,
                &mut preset_changed,
            );
        }
        let _ = draw_knob(
            vec![
                egui::Event::Key {
                    key: egui::Key::End,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Text(".extra".into()),
                egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut preset_value,
            &mut preset_changed,
        );
        assert!(preset_changed);
        assert_eq!(preset_value, json!("audio.mixer.extra"));
    }
}
