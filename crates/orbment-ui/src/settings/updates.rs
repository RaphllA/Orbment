use super::{IconKind, SettingsEvent, Tone, Ui, theme};
#[derive(Clone, Default)]
pub enum UpdateView {
    #[default]
    Idle,
    Checking,
    Current,
    Available {
        tag: String,
        notes: String,
        size: u64,
        message: String,
    },
    Downloading {
        received: u64,
        size: u64,
    },
    Ready(String),
    Error(String),
}
pub(super) fn action(name: &str) -> SettingsEvent {
    SettingsEvent::Action {
        action: format!("update.{name}"),
        params: serde_json::Value::Null,
    }
}
pub(super) fn draw(ui: &mut Ui, events: &mut Vec<SettingsEvent>, status: &UpdateView) {
    theme::section_card(ui, Some("版本更新"), |ui| {
        let mut send = |name: &str| events.push(action(name));
        match status {
            UpdateView::Idle | UpdateView::Current | UpdateView::Error(_) => {
                let help = match status {
                    UpdateView::Current => "暂无更高版本的正式版。",
                    UpdateView::Error(message) => message.as_str(),
                    _ => "仅在点击时连接 GitHub，检查正式版本。",
                };
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add(theme::primary_button("检查更新").icon(IconKind::Refresh))
                        .clicked()
                    {
                        send("check");
                    }
                    ui.label(theme::muted(help));
                });
            }
            UpdateView::Checking => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("正在检查 GitHub 正式版…");
                    if ui.add(theme::secondary_button("取消")).clicked() {
                        send("cancel");
                    }
                });
            }
            UpdateView::Downloading { received, size } => {
                let ratio = *received as f32 / (*size).max(1) as f32;
                ui.horizontal(|ui| {
                    if ui.add(theme::secondary_button("取消")).clicked() {
                        send("cancel");
                    }
                    let desc = if received == size {
                        "正在校验和解压…".to_owned()
                    } else {
                        format!(
                            "{:.1} / {:.1} MiB",
                            *received as f32 / 1048576.,
                            *size as f32 / 1048576.
                        )
                    };
                    ui.add(egui::ProgressBar::new(ratio).text(desc));
                });
            }
            UpdateView::Available {
                tag,
                notes,
                size,
                message,
            } => {
                ui.horizontal_wrapped(|ui| {
                    ui.label(theme::strong(ui, format!("发现新版本 {tag}"), 16.0));
                    ui.label(theme::muted(format!(
                        "Windows x64  ·  {:.1} MiB",
                        *size as f32 / 1048576.
                    )));
                });
                if !notes.is_empty() {
                    ui.add(egui::Label::new(notes.as_str()).wrap());
                }
                if !message.is_empty() {
                    theme::callout(ui, Tone::Warning, message.as_str());
                }
                ui.label(theme::muted(
                    "安装前会备份程序、配置和数据库。安装完成后自动重启。",
                ));
                ui.horizontal(|ui| {
                    if ui.add(theme::primary_button("下载并安装")).clicked() {
                        send("download");
                    }
                    if ui.add(theme::secondary_button("重新检查")).clicked() {
                        send("check");
                    }
                });
            }
            UpdateView::Ready(message) => {
                ui.label(message.as_str());
                ui.horizontal(|ui| {
                    if ui.add(theme::primary_button("安装并重启")).clicked() {
                        send("install");
                    }
                    if ui.add(theme::secondary_button("取消")).clicked() {
                        send("cancel");
                    }
                });
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Context, Event, PointerButton, Pos2, RawInput, Rect, vec2};
    #[test]
    fn about_waits_for_explicit_click() {
        let context = Context::default();
        let mut commands = Vec::new();
        let mut frame = |input: Vec<Event>| {
            context.run(
                RawInput {
                    events: input,
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(740., 440.))),
                    ..Default::default()
                },
                |context| {
                    egui::CentralPanel::default()
                        .show(context, |ui| draw(ui, &mut commands, &UpdateView::Idle));
                },
            )
        };
        let _ = frame(vec![]);
        let out = frame(vec![]);
        let pos = out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == "检查更新" => {
                    Some(t.pos + t.galley.size() / 2.0)
                }
                _ => None,
            })
            .expect("check button drawn");
        for pressed in [true, false] {
            let _ = frame(vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                },
            ]);
        }
        assert!(
            matches!(commands.as_slice(),[SettingsEvent::Action{action,..}]if action=="update.check")
        );
    }
}
