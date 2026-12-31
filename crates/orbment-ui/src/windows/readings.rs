use super::*;
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq)]
pub struct TaskbarCell {
    pub bit: u32,
    pub sample: Option<f32>,
    pub name: &'static str,
    pub detail: String,
    pub runs: [TextRun; 2],
}

const GROUPS: [[u32; 2]; 7] = [
    [4, 32],
    [16, 64],
    [2048, 8],
    [512, 128],
    [8192, 16384],
    [1024, 4096],
    [1, 2],
];
fn order(bit: u32) -> usize {
    GROUPS
        .iter()
        .flatten()
        .position(|v| *v == bit)
        .unwrap_or(14)
}

#[derive(Default)]
pub(super) struct Readings {
    pub cached: RefCell<Option<Rc<GridMetrics>>>,
    widths: RefCell<HashMap<String, (f32, f32)>>,
    recent: RefCell<HashMap<u32, (f32, Instant)>>,
    samples: HashMap<u32, VecDeque<(Instant, f32)>>,
    pub positions: RefCell<Vec<(f32, f32, usize)>>,
}

impl TaskbarGrid {
    pub(super) fn grouped(&self) -> bool {
        self.config.taskbar_layout != "Classic"
    }
    pub(super) fn trend(&self, bit: u32) -> bool {
        self.config.taskbar_layout == "Trends"
            || (self.config.show_netspeed_figure && matches!(bit, 1 | 2 | 1024))
            || (self.config.show_status_bar
                && !self.config.cm_graph_type
                && matches!(bit, 4 | 8 | 16 | 512))
    }

    pub(super) fn update_samples(&mut self, mut items: Vec<TaskbarCell>, now: Instant) -> bool {
        if self.grouped() {
            items.sort_by_key(|i| order(i.bit));
        }
        let mut repaint = false;
        for item in &items {
            let curve = self.trend(item.bit);
            if !curve && !self.config.show_tool_tip {
                continue;
            }
            let Some(value) = item.sample else {
                self.readings.samples.remove(&item.bit);
                continue;
            };
            let q = self.readings.samples.entry(item.bit).or_default();
            if q.back()
                .is_some_and(|(t, _)| now.duration_since(*t) < Duration::from_millis(950))
            {
                continue;
            }
            while q.len() >= 60
                || q.front()
                    .is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(60))
            {
                q.pop_front();
            }
            q.push_back((now, value));
            repaint |= curve && q.len() > 1;
        }
        if self.items != items {
            if self.items.len() != items.len()
                || self
                    .items
                    .iter()
                    .zip(&items)
                    .any(|(a, b)| a.bit != b.bit || a.runs != b.runs)
            {
                self.readings.cached.take();
                repaint = true;
            }
            self.items = items;
        }
        repaint
    }

    pub(super) fn measure(
        &self,
        context: &D2dContext,
        format: &IDWriteTextFormat,
    ) -> Result<Rc<GridMetrics>> {
        if let Some(metrics) = self.readings.cached.borrow().as_ref() {
            return Ok(metrics.clone());
        }
        let mut sizes = self.readings.widths.borrow_mut();
        if sizes.len() > 256 {
            sizes.clear();
        }
        let mut measure = |text: &str| -> Result<(f32, f32)> {
            if let Some(size) = sizes.get(text) {
                return Ok(*size);
            }
            let size = context.measure(text, format)?;
            sizes.insert(text.to_owned(), size);
            Ok(size)
        };
        let mut columns = Vec::<f32>::new();
        let mut runs = Vec::with_capacity(self.items.len());
        let mut slots = Vec::with_capacity(self.items.len());
        let mut row_height = 0.0_f32;
        let mut recent = self.readings.recent.borrow_mut();
        let now = Instant::now();
        let mut previous = None;
        for (index, item) in self.items.iter().enumerate() {
            let group = if self.grouped() {
                order(item.bit) / 2
            } else if self.config.horizontal_arrange {
                index
            } else {
                index / 2
            };
            let row = usize::from(previous == Some(group));
            if row == 0 {
                columns.push(0.0);
            }
            previous = Some(group);
            let col = columns.len() - 1;
            let sizes = [measure(&item.runs[0].text)?, measure(&item.runs[1].text)?];
            row_height = row_height.max(sizes[0].1.max(sizes[1].1));
            let mut width = sizes[1].0;
            if self.grouped() {
                let representative = match item.bit {
                    4 | 8 | 16 | 512 => "100 %",
                    32 | 64 | 128 => "100 °C",
                    2048 => "5.88 GHz",
                    _ => "888.8 MB/s",
                };
                width = width.max(measure(representative)?.0);
                let held = recent.entry(item.bit).or_insert((width, now));
                if width >= held.0 || now.duration_since(held.1) >= Duration::from_secs(60) {
                    *held = (width, now);
                }
                width = held.0;
            }
            columns[col] = columns[col].max(sizes[0].0 + width);
            runs.push(sizes);
            slots.push((col, row));
        }
        let rows = if slots.iter().any(|&(_, r)| r == 1) {
            2
        } else {
            1
        };
        let metrics = Rc::new(GridMetrics {
            runs,
            columns,
            slots,
            rows,
            row_height,
            row_step: (row_height + self.config.vertical_margin as f32).max(row_height / 2.0),
        });
        *self.readings.cached.borrow_mut() = Some(metrics.clone());
        Ok(metrics)
    }

    pub(super) fn palette(&self, item: &TaskbarCell, part: usize) -> (u32, f32) {
        let auto = self.config.taskbar_palette != "Original";
        let tone = if self.transparent() || self.config.auto_set_background_color {
            self.light_theme
        } else {
            let c = taskbar_color(self.config.back_color, 1.);
            c.r * 0.2126 + c.g * 0.7152 + c.b * 0.0722 > 0.5
        };
        let base = if tone { 0x00292019 } else { 0x00f6f7f5 };
        if !auto {
            return (
                if self.config.auto_adapt_light_theme && !self.config.specify_each_item_color {
                    base
                } else {
                    item.runs[part].color
                },
                1.0,
            );
        }
        if part == 1 {
            return (
                if matches!(item.bit, 32 | 64) && item.sample.is_some_and(|v| v >= 85.0) {
                    if tone { 0x00114dab } else { 0x0096d1ff }
                } else {
                    base
                },
                1.0,
            );
        }
        if self.config.taskbar_palette == "Device" {
            let colors = if tone {
                [
                    0x95622c, 0x775307, 0x864361, 0x334d81, 0x63511e, 0x5f6643, 0x526d0b,
                ]
            } else {
                [
                    0xffc59a, 0xd4e39e, 0xe6bedd, 0x9ec6ed, 0x9ec6ed, 0xd6dab0, 0xcceba2,
                ]
            };
            return (colors.get(order(item.bit) / 2).copied().unwrap_or(base), 1.);
        }
        (base, 0.75)
    }

    pub(super) fn curve(
        &self,
        bit: u32,
        rect: D2D_RECT_F,
        target: &ID2D1DCRenderTarget,
        brush: &windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush,
    ) {
        let Some(q) = self.readings.samples.get(&bit) else {
            return;
        };
        if q.len() < 2 {
            return;
        }
        let max = match bit {
            4 | 8 | 16 | 32 | 64 | 128 | 512 => 100.,
            2048 => 6000.,
            1 | 2 | 1024 if self.config.show_netspeed_figure => {
                (self.config.netspeed_figure_max_value.max(1) as f32)
                    * 1024.0_f32.powi(1 + self.config.netspeed_figure_max_value_unit.min(2) as i32)
            }
            _ => q.iter().map(|(_, v)| *v).fold(1.0_f32, f32::max),
        };
        let mut last = None;
        let now = q.back().unwrap().0;
        for &(tick, value) in q {
            let p = windows_numerics::Vector2 {
                X: rect.right
                    - (rect.right - rect.left) * now.duration_since(tick).as_secs_f32() / 60.,
                Y: rect.bottom - 1. - (rect.bottom - rect.top - 2.) * (value / max).clamp(0., 1.),
            };
            if let Some(prev) = last {
                unsafe {
                    target.DrawLine(prev, p, brush, 1., None);
                }
            }
            last = Some(p);
        }
    }

    pub(super) fn summary(&self, bit: u32) -> Option<String> {
        let q = self.readings.samples.get(&bit)?;
        if q.len() < 2 {
            return None;
        }
        let min = q.iter().map(|(_, v)| *v).fold(f32::INFINITY, f32::min);
        let max = q.iter().map(|(_, v)| *v).fold(0_f32, f32::max);
        let unit = match bit {
            32 | 64 | 128 => "°C",
            2048 => " MHz",
            _ => "%",
        };
        let seconds = q.back()?.0.duration_since(q.front()?.0).as_secs().max(1);
        if matches!(bit, 1 | 2 | 1024 | 8192 | 16384) {
            let bits = matches!(bit, 1 | 2 | 1024) && !self.config.unit_byte;
            let value = if bits { max * 8.0 } else { max };
            let (amount, prefix) = if value >= 1048576.0 {
                (value / 1048576.0, "M")
            } else if value >= 1024.0 {
                (value / 1024.0, "K")
            } else {
                (value, "")
            };
            let unit = if bits { "b/s" } else { "B/s" };
            return Some(format!("近 {seconds} 秒峰值    {amount:.1} {prefix}{unit}"));
        }
        Some(format!("近 {seconds} 秒    {min:.0} – {max:.0}{unit}"))
    }
}

impl GridMetrics {
    pub(super) fn fit(&self, available: f32, gap: f32, marker: f32) -> (usize, f32) {
        let mut used = 0.;
        let mut shown = 0;
        for (i, w) in self.columns.iter().enumerate() {
            let width = used + if i == 0 { 0. } else { gap } + w;
            if width > available {
                break;
            }
            used = width;
            shown += 1;
        }
        if shown < self.columns.len() {
            while shown > 0 && used + gap + marker > available {
                shown -= 1;
                used -= self.columns[shown] + if shown > 0 { gap } else { 0. };
            }
            used += marker + if shown > 0 { gap } else { 0. };
        }
        (shown, used)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(layout: &str) -> TaskbarGrid {
        TaskbarGrid {
            config: TaskbarConfig {
                taskbar_layout: layout.into(),
                taskbar_palette: "Device".into(),
                ..Default::default()
            },
            items: Vec::new(),
            readings: Default::default(),
            max_width: Cell::new(i32::MAX),
            avoid: None,
            hover: Default::default(),
            light_theme: false,
        }
    }
    fn scenario(t: u32) -> Vec<TaskbarCell> {
        let value = 12 + (t * 11 / 5 + t % 7 * 3) % 65;
        [
            (1, "↑", "2.3 MB/s".into(), value as f32 * 0.1),
            (2, "↓", "14 MB/s".into(), value as f32),
            (4, "CPU", format!("{value} %"), value as f32),
            (8, "内存", "62 %".into(), 62.),
            (32, "温度", "54 °C".into(), 54.),
            (16, "GPU", "25 %".into(), 25.),
            (64, "温度", "43 °C".into(), 43.),
            (2048, "频率", "4.51 GHz".into(), 4510.),
        ]
        .into_iter()
        .map(|(bit, name, value, sample)| {
            let run = |text| TextRun {
                text,
                color: 0xffffff,
                progress: None,
                progress_color: 0,
            };
            TaskbarCell {
                bit,
                sample: Some(sample),
                name,
                detail: value.clone(),
                runs: [run(format!("{name} ")), run(value)],
            }
        })
        .collect()
    }
    #[test]
    fn pairs_stay_together_and_history_is_bounded() {
        let mut g = grid("Trends");
        let now = Instant::now();
        for i in 0..75 {
            g.update_samples(scenario(i), now + Duration::from_secs(i.into()));
        }
        assert_eq!(g.readings.samples[&4].len(), 60);
        assert_eq!(
            g.items.iter().map(|c| c.bit).collect::<Vec<_>>(),
            [4, 32, 16, 64, 2048, 8, 1, 2]
        );
        let mut plain = grid("Classic");
        plain.config.show_tool_tip = false;
        plain.config.show_status_bar = false;
        plain.config.show_netspeed_figure = false;
        plain.update_samples(scenario(0), now);
        assert!(!plain.update_samples(scenario(0), now));
        assert_eq!(plain.items[0].bit, 1);
        assert!(plain.readings.samples.is_empty());
    }

    #[test]
    #[ignore = "Uses native DirectWrite and Direct2D off screen"]
    fn native_readouts() -> Result<()> {
        let ctx = D2dContext::new()?;
        let target = ctx.target()?;
        let now = Instant::now();
        for layout in ["Grouped", "Trends"] {
            let mut g = grid(layout);
            let format = ctx.text_format("Microsoft YaHei UI", 9.0, 0)?;
            let style = TextStyle {
                format: &format,
                decorations: 0,
                foreground: 0xffffff,
                background: 0,
                runs: &[],
            };
            g.update_samples(scenario(0), now);
            let first = g.measure(&ctx, &format)?;
            assert_eq!(
                first.slots,
                [
                    (0, 0),
                    (0, 1),
                    (1, 0),
                    (1, 1),
                    (2, 0),
                    (2, 1),
                    (3, 0),
                    (3, 1)
                ]
            );
            let (width, height) = first.dimensions(&g.config);
            let bitmap = Bitmap::new(
                ((width + 16.) * 2.).ceil() as i32,
                ((height + 4.) * 2.).ceil() as i32,
            )?;
            let mut elapsed = Vec::new();
            for i in 1..=101 {
                let start = Instant::now();
                g.update_samples(scenario(i), now + Duration::from_secs(i.into()));
                let metrics = g.measure(&ctx, &format)?;
                assert_eq!(metrics.dimensions(&g.config), (width, height));
                draw_taskbar(&ctx, &target, &bitmap, 192, &style, &g, &metrics)?;
                if i > 1 {
                    elapsed.push(start.elapsed().as_micros());
                }
            }
            elapsed.sort_unstable();
            println!(
                "{layout}: {}x{}, 100 frames, median={}us p95={}us",
                bitmap.width, bitmap.height, elapsed[49], elapsed[94]
            );
            let pixels = unsafe {
                std::slice::from_raw_parts(bitmap.pixels, (bitmap.width * bitmap.height) as usize)
            };
            assert!(pixels.iter().any(|p| p >> 24 > 200));
            assert!((1..=3).contains(&(pixels[0] >> 24)));
            if let Some(dir) = std::env::var_os("ORBMENT_TASKBAR_PREVIEW") {
                let rgb: Vec<_> = pixels
                    .iter()
                    .flat_map(|&p| {
                        let bg = (255 - (p >> 24)) * 32 / 255;
                        [16, 8, 0].map(|s| (((p >> s) & 255u32) + bg).min(255) as u8)
                    })
                    .collect();
                image::save_buffer(
                    std::path::PathBuf::from(dir).join(format!("{layout}.png")),
                    &rgb,
                    bitmap.width as u32,
                    bitmap.height as u32,
                    image::ColorType::Rgb8,
                )?;
            }
            let narrow = Bitmap::new((width * 0.9) as i32, bitmap.height)?;
            draw_taskbar(&ctx, &target, &narrow, 192, &style, &g, &first)?;
            assert!(g.readings.positions.borrow().len() < 4);
            g.config.show_tool_tip = false;
            draw_taskbar(&ctx, &target, &bitmap, 192, &style, &g, &first)?;
            assert_eq!(pixels[0] >> 24, 0);
        }
        Ok(())
    }
}
