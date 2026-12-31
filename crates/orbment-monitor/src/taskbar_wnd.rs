use std::rc::Rc;

use anyhow::Result;
use orbment_core::config::{MonitorConfig, TaskbarConfig};
use orbment_ui::{D2dContext, TaskbarCell, TaskbarChildWindow, TextRun};

use crate::service::MonitorItem;

pub struct TaskbarMonitor {
    window: TaskbarChildWindow,
    config: TaskbarConfig,
}

impl TaskbarMonitor {
    pub fn new(context: Rc<D2dContext>, config: &MonitorConfig) -> Result<Self> {
        let taskbar = &config.taskbar;
        let mut window = TaskbarChildWindow::new(
            context,
            "",
            &taskbar.font_name,
            taskbar.size,
            taskbar.text_colors.first().copied().unwrap_or(0x00ff_ffff),
            taskbar.back_color,
        )?;
        window.set_options(
            taskbar.style,
            taskbar.transparent_color,
            taskbar.on_left,
            taskbar.snap,
        )?;
        window.set_grid_options(taskbar)?;
        Ok(Self {
            window,
            config: taskbar.clone(),
        })
    }

    pub fn set_items(&mut self, items: &[MonitorItem]) -> Result<()> {
        let mut items_runs = Vec::with_capacity(items.len());
        for item in items {
            // Taskbar metric slots contain 26 label/value colors indexed by the display bit.
            let palette_index = if self.config.specify_each_item_color {
                item.display_bit.trailing_zeros() as usize * 2
            } else {
                0
            };
            let colors = &self.config.text_colors;
            let label_color = colors
                .get(palette_index)
                .or_else(|| colors.first())
                .copied()
                .unwrap_or(0x00ff_ffff);
            let value_color = colors
                .get(palette_index + 1)
                .or_else(|| colors.get(1))
                .copied()
                .unwrap_or(label_color);
            let grouped = self.config.taskbar_layout != "Classic";
            let bit = item.display_bit;
            let (name, short) = match bit {
                4 => ("CPU 占用", "CPU"),
                32 => ("CPU 温度", "温度"),
                16 => ("GPU 占用", "GPU"),
                64 => ("GPU 温度", "温度"),
                2048 => ("CPU 频率", "频率"),
                8 => ("物理内存", "内存"),
                1 => ("上传", "↑"),
                2 => ("下载", "↓"),
                1024 => ("总网速", "合计"),
                4096 => ("今日流量", "今日"),
                512 => ("磁盘活动", "磁盘"),
                128 => ("磁盘温度", "温度"),
                8192 => ("磁盘读取", "读取"),
                16384 => ("磁盘写入", "写入"),
                _ => ("其他", "其他"),
            };
            let title = if matches!(bit, 32 | 64 | 128)
                && !items
                    .iter()
                    .any(|i| matches!((i.display_bit, bit), (4, 32) | (16, 64) | (512, 128)))
            {
                name
            } else {
                short
            };
            let missing = item.sample.is_none() && bit != 4096;
            let value = if grouped && missing {
                "—".into()
            } else if grouped && bit == 2048 && !self.config.hide_unit {
                format!("{:.2} GHz", item.sample.unwrap_or_default() / 1000.)
            } else {
                item.value.clone()
            };
            items_runs.push(TaskbarCell {
                bit,
                sample: item.sample,
                name,
                detail: if missing {
                    item.value.clone()
                } else {
                    value.clone()
                },
                runs: [
                    TextRun {
                        text: if grouped {
                            format!("{title} ")
                        } else {
                            item.label.clone()
                        },
                        color: label_color,
                        progress: None,
                        progress_color: self.config.status_bar_color,
                    },
                    TextRun {
                        text: value,
                        color: value_color,
                        progress: if self.config.show_status_bar
                            && self.config.cm_graph_type
                            && self.config.taskbar_layout != "Trends"
                        {
                            item.usage_fraction
                        } else {
                            None
                        },
                        progress_color: self.config.status_bar_color,
                    },
                ],
            });
        }
        self.window.set_grid_items(items_runs)
    }

    pub fn reattach(&mut self) -> Result<()> {
        self.window.reattach()
    }
}
