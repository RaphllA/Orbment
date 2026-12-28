use super::*;
use crate::{
    canvas_mark::render_ui_text,
    capture_overlay::{
        CAPTURE_ACCENT, CAPTURE_ACCENT_HOVER, CAPTURE_ACCENT_PRESSED, CAPTURE_BORDER,
        CAPTURE_CONTROL_RADIUS, CAPTURE_MID_BG, CAPTURE_PANEL_BG, CAPTURE_PRESSED_BG,
        CAPTURE_SELECTED_BG, CAPTURE_SELECTED_HOVER, CAPTURE_SELECTED_PRESSED, CAPTURE_SIDEBAR_BG,
        CAPTURE_SWATCH_BORDER, CAPTURE_TEXT_PRIMARY, CAPTURE_TEXT_SECONDARY, COLORS,
        CaptureDivider, WIDTHS, capture_tooltip_bounds, layout_mosaic_style_items,
        mosaic_mode_short_label,
    },
};
use orbment_core::config::VisionStrokeConfig;

const TEXT_SIZES: [f64; 5] = [14.0, 18.0, 24.0, 32.0, 42.0];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EditTool {
    Select,
    Rectangle,
    Rounded,
    Ellipse,
    Arrow,
    Pen,
    Highlighter,
    Text,
    Sequence,
    Mosaic,
    Privacy,
    Eraser,
    Undo,
    Redo,
    Done,
}

impl EditTool {
    const GROUPS: [&'static [Self]; 3] = [
        &[
            Self::Select,
            Self::Rectangle,
            Self::Rounded,
            Self::Ellipse,
            Self::Arrow,
            Self::Pen,
            Self::Highlighter,
            Self::Text,
            Self::Sequence,
            Self::Mosaic,
            Self::Privacy,
            Self::Eraser,
        ],
        &[Self::Undo, Self::Redo],
        &[Self::Done],
    ];

    fn menu_command(self) -> Option<usize> {
        Some(match self {
            Self::Select => 33,
            Self::Rectangle => 30,
            Self::Rounded => 36,
            Self::Ellipse => 40,
            Self::Arrow => 31,
            Self::Pen => 32,
            Self::Highlighter => 43,
            Self::Text => 45,
            Self::Sequence => 47,
            Self::Mosaic => 48,
            Self::Privacy => MENU_PRIVACY_MASK,
            Self::Eraser => 50,
            Self::Undo => 34,
            Self::Redo => 35,
            Self::Done => return None,
        })
    }

    fn drawing_tool(self) -> Option<&'static str> {
        Some(match self {
            Self::Rectangle => "rectangle",
            Self::Rounded => "rounded",
            Self::Ellipse => "ellipse",
            Self::Arrow => "arrow",
            Self::Pen => "pen",
            Self::Highlighter => "highlighter",
            Self::Text => "text",
            Self::Sequence => "sequence",
            Self::Mosaic => "mosaic",
            Self::Eraser => "eraser",
            _ => return None,
        })
    }

    fn width(self, scale: f64) -> f64 {
        match self {
            Self::Done => 62.0 * scale,
            _ => 32.0 * scale,
        }
    }

    fn tooltip(self, privacy_label: &'static str) -> &'static str {
        match self {
            Self::Select => "指针选择",
            Self::Rectangle => "矩形标注",
            Self::Rounded => "圆角矩形",
            Self::Ellipse => "椭圆",
            Self::Arrow => "箭头",
            Self::Pen => "画笔",
            Self::Highlighter => "高亮",
            Self::Text => "文字",
            Self::Sequence => "序号",
            Self::Mosaic => "马赛克",
            Self::Privacy => privacy_label,
            Self::Eraser => "橡皮擦",
            Self::Undo => "撤销 (Ctrl+Z)",
            Self::Redo => "重做 (Ctrl+Y)",
            Self::Done => "完成标注 (Esc)",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EditHit {
    Tool(EditTool),
    Style(usize),
}

#[derive(Clone, Debug)]
pub(super) struct EditBarLayout {
    pub(super) scale: f64,
    pub(super) window_rect: Rect,
    pub(super) bar: Rect,
    pub(super) bar_items: Vec<(EditTool, Rect)>,
    pub(super) bar_dividers: Vec<CaptureDivider>,
    pub(super) properties: Option<Rect>,
    pub(super) style_items: Vec<(usize, Rect)>,
    pub(super) style_dividers: Vec<CaptureDivider>,
    pub(super) mosaic_controls: bool,
    pub(super) mosaic_strength_rect: Option<Rect>,
}

impl EditBarLayout {
    pub(super) fn compute(
        host_rect: Rect,
        work: Rect,
        dpi_scale: f64,
        styles_visible: bool,
        mosaic_controls: bool,
    ) -> Self {
        let work = ui_rect(work.x, work.y, work.width.max(120.0), work.height.max(80.0));
        let mut s = dpi_scale
            .clamp(0.5, 4.0)
            .min((work.width - 16.0).max(64.0) / 160.0)
            .max(0.5);

        struct StackLayout {
            bar_w: f64,
            bar_h: f64,
            bar_items: Vec<(EditTool, Rect)>,
            bar_dividers: Vec<CaptureDivider>,
            style_w: f64,
            style_h: f64,
            style_items: Vec<(usize, Rect)>,
            style_dividers: Vec<CaptureDivider>,
            mosaic_strength_rect: Option<Rect>,
            total_h: f64,
            max_stack_w: f64,
        }

        let measure_stack = |scale: f64, max_w: f64| {
            let (bar_w, bar_h, bar_items, bar_dividers) = layout_bar_items(scale, max_w);
            let (style_w, style_h, style_items, style_dividers, mosaic_strength_rect) =
                if !styles_visible {
                    (0.0, 0.0, Vec::new(), Vec::new(), None)
                } else if mosaic_controls {
                    let mosaic = layout_mosaic_style_items(scale, max_w);
                    (
                        mosaic.width,
                        mosaic.height,
                        mosaic.items,
                        mosaic.dividers,
                        Some(mosaic.strength_rect),
                    )
                } else {
                    let (w, h, items, dividers) = layout_style_items(scale, max_w);
                    (w, h, items, dividers, None)
                };
            let sub_gap = 6.0 * scale;
            let total_h = bar_h
                + if styles_visible {
                    sub_gap + style_h
                } else {
                    0.0
                };
            let max_stack_w = bar_w.max(style_w);
            StackLayout {
                bar_w,
                bar_h,
                bar_items,
                bar_dividers,
                style_w,
                style_h,
                style_items,
                style_dividers,
                mosaic_strength_rect,
                total_h,
                max_stack_w,
            }
        };

        let mut stack = {
            let mut attempt = 0;
            loop {
                let inset = 2.0 * (4.0 * s + (6.0 * s).ceil());
                let max_w = (work.width - inset).max(1.0);
                let stack = measure_stack(s, max_w);
                if stack.total_h + inset <= work.height || s <= 0.5 || attempt >= 4 {
                    break stack;
                }
                s = (s * 0.92 * (work.height - inset).max(1.0) / stack.total_h).max(0.5);
                attempt += 1;
            }
        };

        let shadow_pad = (6.0 * s).ceil();
        let margin = 4.0 * s;
        let edge_inset = margin + shadow_pad;
        let preferred_gap = 6.0 * s;
        let min_gap = 2.0 * s;
        let sub_gap = 6.0 * s;

        #[derive(Clone, Copy)]
        enum Placement {
            Below,
            Above,
            Right,
            Left,
            Inside,
        }

        let below_space = work.y + work.height - edge_inset - (host_rect.y + host_rect.height);
        let above_space = host_rect.y - (work.y + edge_inset);
        let right_space = work.x + work.width - edge_inset - (host_rect.x + host_rect.width);
        let left_space = host_rect.x - (work.x + edge_inset);

        let fit_side = |min_required_gap: f64, total_h: f64, max_stack_w: f64| {
            [
                (Placement::Below, below_space - total_h),
                (Placement::Above, above_space - total_h),
                (Placement::Right, right_space - max_stack_w),
                (Placement::Left, left_space - max_stack_w),
            ]
            .into_iter()
            .find_map(|(placement, available_gap)| {
                (available_gap >= min_required_gap)
                    .then_some((placement, available_gap.min(preferred_gap)))
            })
        };

        let (placement, gap) = fit_side(preferred_gap, stack.total_h, stack.max_stack_w)
            .or_else(|| fit_side(min_gap, stack.total_h, stack.max_stack_w))
            .or_else(|| {
                let (side, space) = if right_space >= left_space {
                    (Placement::Right, right_space)
                } else {
                    (Placement::Left, left_space)
                };
                if space <= 140.0 * s + min_gap {
                    return None;
                }
                let wrapped = measure_stack(s, space - min_gap);
                let gap = (space - wrapped.max_stack_w).min(preferred_gap);
                if gap < min_gap || wrapped.total_h + 2.0 * edge_inset > work.height {
                    return None;
                }
                stack = wrapped;
                Some((side, gap))
            })
            .unwrap_or((Placement::Inside, preferred_gap));

        let StackLayout {
            bar_w,
            bar_h,
            mut bar_items,
            mut bar_dividers,
            style_w,
            style_h,
            mut style_items,
            mut style_dividers,
            mut mosaic_strength_rect,
            total_h,
            ..
        } = stack;

        let clamp_x = |preferred: f64, width: f64| {
            let min_x = work.x + edge_inset;
            let max_x = (work.x + work.width - width - edge_inset).max(min_x);
            preferred.clamp(min_x, max_x)
        };
        let clamp_y = |preferred: f64, height: f64| {
            let min_y = work.y + edge_inset;
            let max_y = (work.y + work.height - height - edge_inset).max(min_y);
            preferred.clamp(min_y, max_y)
        };

        let (bar_x, bar_y, stack_downward) = match placement {
            Placement::Below => (
                clamp_x(host_rect.x, bar_w),
                clamp_y(host_rect.y + host_rect.height + gap, total_h),
                true,
            ),
            Placement::Above => {
                let stack_top = clamp_y(host_rect.y - gap - total_h, total_h);
                (
                    clamp_x(host_rect.x, bar_w),
                    stack_top + total_h - bar_h,
                    false,
                )
            }
            Placement::Right => (
                clamp_x(host_rect.x + host_rect.width + gap, bar_w),
                clamp_y(host_rect.y, total_h),
                true,
            ),
            Placement::Left => (
                clamp_x(host_rect.x - gap - bar_w, bar_w),
                clamp_y(host_rect.y, total_h),
                true,
            ),
            Placement::Inside => (
                clamp_x(host_rect.x + (host_rect.width - bar_w) / 2.0, bar_w),
                clamp_y(work.y + work.height - edge_inset - total_h, total_h),
                true,
            ),
        };

        let bar_screen = ui_rect(bar_x, bar_y, bar_w, bar_h);
        let properties_screen = styles_visible.then(|| {
            let style_x = match placement {
                Placement::Left => clamp_x(host_rect.x - gap - style_w, style_w),
                _ => clamp_x(bar_x, style_w),
            };
            let style_y = if stack_downward {
                bar_y + bar_h + sub_gap
            } else {
                bar_y - sub_gap - style_h
            };
            ui_rect(style_x, style_y, style_w, style_h)
        });

        let mut panels_left = bar_screen.x;
        let mut panels_top = bar_screen.y;
        let mut panels_right = bar_screen.x + bar_screen.width;
        let mut panels_bottom = bar_screen.y + bar_screen.height;
        if let Some(props) = properties_screen {
            panels_left = panels_left.min(props.x);
            panels_top = panels_top.min(props.y);
            panels_right = panels_right.max(props.x + props.width);
            panels_bottom = panels_bottom.max(props.y + props.height);
        }

        let tooltip_band = (36.0 * s).ceil();
        let extra_bottom = panels_bottom + shadow_pad + tooltip_band <= work.y + work.height;
        let extra_top = !extra_bottom && panels_top - shadow_pad - tooltip_band >= work.y;

        let win_left = (panels_left - shadow_pad).floor().max(work.x);
        let win_top = (panels_top - shadow_pad - if extra_top { tooltip_band } else { 0.0 })
            .floor()
            .max(work.y);
        let win_right = (panels_right + shadow_pad).ceil().min(work.x + work.width);
        let win_bottom =
            (panels_bottom + shadow_pad + if extra_bottom { tooltip_band } else { 0.0 })
                .ceil()
                .min(work.y + work.height);
        let window_rect = ui_rect(
            win_left,
            win_top,
            (win_right - win_left).max(1.0),
            (win_bottom - win_top).max(1.0),
        );

        let bar = ui_rect(
            bar_screen.x - window_rect.x,
            bar_screen.y - window_rect.y,
            bar_screen.width,
            bar_screen.height,
        );
        for (_, item_rect) in &mut bar_items {
            item_rect.x += bar.x;
            item_rect.y += bar.y;
        }
        for divider in &mut bar_dividers {
            divider.x += bar.x;
            divider.y0 += bar.y;
            divider.y1 += bar.y;
        }

        let properties = properties_screen.map(|props| {
            let local = ui_rect(
                props.x - window_rect.x,
                props.y - window_rect.y,
                props.width,
                props.height,
            );
            for (_, item_rect) in &mut style_items {
                item_rect.x += local.x;
                item_rect.y += local.y;
            }
            for divider in &mut style_dividers {
                divider.x += local.x;
                divider.y0 += local.y;
                divider.y1 += local.y;
            }
            if let Some(value_rect) = &mut mosaic_strength_rect {
                value_rect.x += local.x;
                value_rect.y += local.y;
            }
            local
        });

        Self {
            scale: s,
            window_rect,
            bar,
            bar_items,
            bar_dividers,
            properties,
            style_items,
            style_dividers,
            mosaic_controls,
            mosaic_strength_rect,
        }
    }

    pub(super) fn hit_test(&self, point: Point) -> Option<EditHit> {
        self.bar_items
            .iter()
            .find_map(|&(tool, rect)| rect.contains(point).then_some(EditHit::Tool(tool)))
            .or_else(|| {
                self.style_items.iter().find_map(|&(index, rect)| {
                    rect.contains(point).then_some(EditHit::Style(index))
                })
            })
    }

    fn hit_rect(&self, hit: EditHit) -> Option<Rect> {
        match hit {
            EditHit::Tool(target) => self
                .bar_items
                .iter()
                .find_map(|&(tool, rect)| (tool == target).then_some(rect)),
            EditHit::Style(target) => self
                .style_items
                .iter()
                .find_map(|&(index, rect)| (index == target).then_some(rect)),
        }
    }

    fn same_geometry(&self, other: &Self) -> bool {
        self.window_rect == other.window_rect
            && self.bar == other.bar
            && self.properties == other.properties
            && self.mosaic_controls == other.mosaic_controls
            && (self.scale - other.scale).abs() < 1e-6
    }

    #[cfg(test)]
    pub(super) fn tool_rect(&self, target: EditTool) -> Option<Rect> {
        self.hit_rect(EditHit::Tool(target))
    }

    #[cfg(test)]
    pub(super) fn style_rect(&self, target: usize) -> Option<Rect> {
        self.hit_rect(EditHit::Style(target))
    }
}

#[derive(Default)]
pub(super) struct EditBarState {
    open: bool,
    pub(super) hover: Option<EditHit>,
    pub(super) pressed: Option<EditHit>,
    layout: Option<EditBarLayout>,
}

impl EditBarState {
    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn open(&mut self) {
        self.open = true;
        self.hover = None;
        self.pressed = None;
    }

    pub(super) fn close(&mut self) {
        self.open = false;
        self.hover = None;
        self.pressed = None;
        self.layout = None;
    }

    pub(super) fn hit_test(&self, point: Point) -> Option<EditHit> {
        self.layout.as_ref()?.hit_test(point)
    }

    #[cfg(test)]
    pub(super) fn layout(&self) -> Option<&EditBarLayout> {
        self.layout.as_ref()
    }
}

struct BarSnapshot {
    tool: String,
    argb: u32,
    fill: bool,
    size_value: f64,
    is_text_size: bool,
    is_watermark: bool,
    mosaic: MosaicSettings,
    has_privacy_masks: bool,
    preview_unmasked: bool,
    privacy_label: &'static str,
}

impl BarSnapshot {
    fn from_state(state: &PinState) -> Self {
        let effective = state.effective_style_tool();
        let is_text_size = matches!(effective, "text" | "sequence" | "watermark");
        let is_watermark = effective == "watermark";
        let (argb, fill, size_value, mosaic) = if let Some(mark) = state.scene.selected_mark() {
            let size = match &mark.kind {
                MarkKind::Text { .. } | MarkKind::Watermark { .. } => mark.style.font.size,
                MarkKind::Sequence { radius, .. } => *radius,
                _ => mark.style.width,
            };
            let mut mosaic = state.mosaic_settings;
            if let MarkKind::Mosaic { mode, strength, .. }
            | MarkKind::AutoMosaic { mode, strength, .. } = mark.kind
            {
                mosaic.mode = mode;
                mosaic.set_strength_for(mode, strength);
            }
            (mark.style.argb, mark.style.fill, size, mosaic)
        } else {
            let argb =
                u32::from_str_radix(&state.mark_config.common_color_argb, 16).unwrap_or(COLORS[0]);
            let stroke = state.stroke_config(effective);
            let size = match effective {
                "text" => f64::from(state.mark_config.text.size),
                "sequence" => f64::from(state.mark_config.serial.text.size),
                "watermark" => f64::from(state.mark_config.watermark.style.size),
                "spotlight" => f64::from(state.mark_config.high_light.border_width),
                _ => f64::from(stroke.width),
            };
            let mosaic = if state.tool == "auto_mosaic" {
                MosaicSettings::from_config(&state.mark_config.auto_mosaic)
            } else {
                state.mosaic_settings
            };
            (argb, stroke.filling, size, mosaic)
        };
        Self {
            tool: state.tool.clone(),
            argb,
            fill,
            size_value,
            is_text_size,
            is_watermark,
            mosaic,
            has_privacy_masks: state.scene.has_privacy_masks(),
            preview_unmasked: state.scene.preview_unmasked(),
            privacy_label: state.privacy_label(),
        }
    }

    fn tool_selected(&self, tool: EditTool) -> bool {
        match tool {
            EditTool::Select => self.tool.is_empty(),
            EditTool::Mosaic if self.tool == "auto_mosaic" => true,
            EditTool::Privacy => {
                self.tool == "privacy" || (self.has_privacy_masks && !self.preview_unmasked)
            }
            _ => tool.drawing_tool() == Some(self.tool.as_str()),
        }
    }

    fn color_matches(&self, swatch: u32) -> bool {
        if self.is_watermark {
            (self.argb & 0x00ff_ffff) == (swatch & 0x00ff_ffff)
        } else {
            self.argb == swatch
        }
    }
}

fn layout_bar_items(
    scale: f64,
    max_width: f64,
) -> (f64, f64, Vec<(EditTool, Rect)>, Vec<CaptureDivider>) {
    let pad_x = 7.0 * scale;
    let pad_y = 6.0 * scale;
    let item_h = 32.0 * scale;
    let item_gap = 2.0 * scale;
    let row_gap = 6.0 * scale;
    let divider_span = 11.0 * scale;
    let mut items = Vec::with_capacity(14);
    let mut dividers = Vec::with_capacity(2);
    let mut row = 0usize;
    let mut cursor_x = pad_x;
    let mut row_has_items = false;
    let mut max_right = pad_x;

    for group in EditTool::GROUPS {
        let group_w: f64 = group.iter().map(|tool| tool.width(scale)).sum::<f64>()
            + item_gap * group.len().saturating_sub(1) as f64;
        if row_has_items {
            if cursor_x + divider_span + group_w + pad_x <= max_width {
                let row_y = pad_y + row as f64 * (item_h + row_gap);
                dividers.push(CaptureDivider {
                    x: cursor_x + divider_span / 2.0,
                    y0: row_y + 7.0 * scale,
                    y1: row_y + item_h - 7.0 * scale,
                });
                cursor_x += divider_span;
            } else {
                row += 1;
                cursor_x = pad_x;
                row_has_items = false;
            }
        }
        let mut first = true;
        for &tool in group {
            let width = tool.width(scale);
            let mut gap = if first { 0.0 } else { item_gap };
            if row_has_items && cursor_x + gap + width + pad_x > max_width {
                row += 1;
                cursor_x = pad_x;
                gap = 0.0;
            }
            let row_y = pad_y + row as f64 * (item_h + row_gap);
            items.push((tool, ui_rect(cursor_x + gap, row_y, width, item_h)));
            cursor_x += gap + width;
            max_right = max_right.max(cursor_x);
            row_has_items = true;
            first = false;
        }
    }
    let width = max_right + pad_x;
    let height = pad_y * 2.0 + (row + 1) as f64 * item_h + row as f64 * row_gap;
    (width, height, items, dividers)
}

fn layout_style_items(
    scale: f64,
    max_width: f64,
) -> (f64, f64, Vec<(usize, Rect)>, Vec<CaptureDivider>) {
    let groups: [&[usize]; 3] = [&[0], &[1, 2, 3, 4, 5], &[6, 7, 8, 9, 10, 11, 12]];
    let pad_x = 7.0 * scale;
    let pad_y = 6.0 * scale;
    let item_h = 28.0 * scale;
    let item_gap = 2.0 * scale;
    let row_gap = 6.0 * scale;
    let divider_span = 9.0 * scale;
    let item_width = |index: usize| {
        if index < 6 {
            28.0 * scale
        } else {
            26.0 * scale
        }
    };
    let mut items = Vec::with_capacity(13);
    let mut dividers = Vec::with_capacity(2);
    let mut row = 0usize;
    let mut cursor_x = pad_x;
    let mut row_has_items = false;
    let mut max_right = pad_x;

    for group in groups {
        let group_w: f64 = group.iter().map(|&idx| item_width(idx)).sum::<f64>()
            + item_gap * group.len().saturating_sub(1) as f64;
        if row_has_items {
            if cursor_x + divider_span + group_w + pad_x <= max_width {
                let row_y = pad_y + row as f64 * (item_h + row_gap);
                dividers.push(CaptureDivider {
                    x: cursor_x + divider_span / 2.0,
                    y0: row_y + 6.0 * scale,
                    y1: row_y + item_h - 6.0 * scale,
                });
                cursor_x += divider_span;
            } else {
                row += 1;
                cursor_x = pad_x;
                row_has_items = false;
            }
        }
        let mut first = true;
        for &index in group {
            let width = item_width(index);
            let mut gap = if first { 0.0 } else { item_gap };
            if row_has_items && cursor_x + gap + width + pad_x > max_width {
                row += 1;
                cursor_x = pad_x;
                gap = 0.0;
            }
            let row_y = pad_y + row as f64 * (item_h + row_gap);
            items.push((index, ui_rect(cursor_x + gap, row_y, width, item_h)));
            cursor_x += gap + width;
            max_right = max_right.max(cursor_x);
            row_has_items = true;
            first = false;
        }
    }
    let width = max_right + pad_x;
    let height = pad_y * 2.0 + (row + 1) as f64 * item_h + row as f64 * row_gap;
    (width, height, items, dividers)
}

fn button_bg(selected: bool, hovered: bool, pressed: bool) -> Option<u32> {
    if selected {
        Some(if pressed {
            CAPTURE_SELECTED_PRESSED
        } else if hovered {
            CAPTURE_SELECTED_HOVER
        } else {
            CAPTURE_SELECTED_BG
        })
    } else if pressed {
        Some(CAPTURE_PRESSED_BG)
    } else if hovered {
        Some(CAPTURE_MID_BG)
    } else {
        None
    }
}

fn draw_pointer_icon(ui: &mut UiCanvas, x: f64, y: f64, scale: f64, color: u32) {
    let pts: Vec<(f64, f64)> = [
        (6.5, 4.0),
        (6.5, 18.2),
        (10.4, 14.6),
        (13.5, 20.0),
        (15.7, 18.8),
        (12.6, 13.5),
        (17.8, 13.5),
        (6.5, 4.0),
    ]
    .into_iter()
    .map(|(px, py)| (x + px * scale, y + py * scale))
    .collect();
    ui.line(&pts, color, (2.0 * scale) as f32);
}

fn draw_highlighter_icon(ui: &mut UiCanvas, x: f64, y: f64, scale: f64, color: u32) {
    let map = |pts: &[(f64, f64)]| -> Vec<(f64, f64)> {
        pts.iter()
            .map(|&(px, py)| (x + px * scale, y + py * scale))
            .collect()
    };
    ui.line(
        &map(&[
            (7.5, 14.5),
            (15.0, 4.5),
            (19.5, 8.0),
            (12.0, 18.0),
            (7.5, 14.5),
        ]),
        color,
        (2.0 * scale) as f32,
    );
    ui.line(
        &map(&[(7.5, 14.5), (5.0, 18.5), (9.5, 19.5), (12.0, 18.0)]),
        color,
        (1.9 * scale) as f32,
    );
    ui.rounded(
        ui_rect(x + 4.0 * scale, y + 19.5 * scale, 16.0 * scale, 2.5 * scale),
        1.0 * scale,
        (color & 0x00ff_ffff) | 0x6600_0000,
        None,
    );
}

fn draw_redo_icon(ui: &mut UiCanvas, x: f64, y: f64, scale: f64, color: u32) {
    let mut curve = Vec::with_capacity(9);
    for step in 0..=8 {
        let t = f64::from(step) / 8.0;
        let u = 1.0 - t;
        // Horizontal mirror of ToolbarIcon::Undo cubic curve in 24x24 space.
        let bx = u * u * u * 19.0 + 3.0 * u * u * t * 4.0 - 3.0 * u * t * t + t * t * t * 14.0;
        let by =
            u * u * u * 9.0 + 3.0 * u * u * t * 2.0 + 3.0 * u * t * t * 22.0 + t * t * t * 20.0;
        curve.push((x + bx * scale, y + by * scale));
    }
    ui.line(&curve, color, (2.1 * scale) as f32);
    ui.line(
        &[
            (x + 19.0 * scale, y + 3.0 * scale),
            (x + 19.0 * scale, y + 9.0 * scale),
            (x + 13.0 * scale, y + 9.0 * scale),
        ],
        color,
        (2.1 * scale) as f32,
    );
}

fn draw_tool_icon(ui: &mut UiCanvas, tool: EditTool, x: f64, y: f64, scale: f64, color: u32) {
    match tool {
        EditTool::Select => draw_pointer_icon(ui, x, y, scale, color),
        EditTool::Rectangle => ui.icon_scaled(ToolbarIcon::Rectangle, x, y, scale, color),
        EditTool::Rounded => ui.icon_scaled(ToolbarIcon::Rounded, x, y, scale, color),
        EditTool::Ellipse => ui.icon_scaled(ToolbarIcon::Circle, x, y, scale, color),
        EditTool::Arrow => ui.icon_scaled(ToolbarIcon::Arrow, x, y, scale, color),
        EditTool::Pen => ui.icon_scaled(ToolbarIcon::Pen, x, y, scale, color),
        EditTool::Highlighter => draw_highlighter_icon(ui, x, y, scale, color),
        EditTool::Text => ui.icon_scaled(ToolbarIcon::Text, x, y, scale, color),
        EditTool::Sequence => ui.icon_scaled(ToolbarIcon::Serial, x, y, scale, color),
        EditTool::Mosaic => ui.icon_scaled(ToolbarIcon::Mosaic, x, y, scale, color),
        EditTool::Privacy => ui.icon_scaled(ToolbarIcon::Privacy, x, y, scale, color),
        EditTool::Eraser => ui.icon_scaled(ToolbarIcon::Eraser, x, y, scale, color),
        EditTool::Undo => ui.icon_scaled(ToolbarIcon::Undo, x, y, scale, color),
        EditTool::Redo => draw_redo_icon(ui, x, y, scale, color),
        EditTool::Done => {}
    }
}

fn draw_color_swatch(
    ui: &mut UiCanvas,
    cell: Rect,
    color: u32,
    active: bool,
    bg: Option<u32>,
    scale: f64,
) {
    if let Some(bg) = bg {
        ui.rounded(cell, CAPTURE_CONTROL_RADIUS * scale, bg, None);
    }
    let cx = cell.x + cell.width / 2.0;
    let cy = cell.y + cell.height / 2.0;
    ui.circle(cx, cy, 8.2 * scale, color, None);
    ui.circle(
        cx,
        cy,
        8.2 * scale,
        CAPTURE_SWATCH_BORDER,
        Some((0.9 * scale) as f32),
    );
    if active {
        ui.circle(
            cx,
            cy,
            11.0 * scale,
            CAPTURE_ACCENT,
            Some((1.8 * scale) as f32),
        );
    }
}

fn render_edit_bar(
    layout: &EditBarLayout,
    snapshot: &BarSnapshot,
    hover: Option<EditHit>,
    pressed: Option<EditHit>,
) -> Result<UiCanvas> {
    let width = layout.window_rect.width.ceil().max(1.0) as u32;
    let height = layout.window_rect.height.ceil().max(1.0) as u32;
    let scale = layout.scale;
    let btn_radius = CAPTURE_CONTROL_RADIUS * scale;
    let mut ui = UiCanvas::new(width, height)?;

    ui.capture_panel(layout.bar, scale);
    for &divider in &layout.bar_dividers {
        ui.capture_divider(divider, scale);
    }
    for &(tool, cell) in &layout.bar_items {
        let hit = EditHit::Tool(tool);
        let hovered = hover == Some(hit);
        let is_pressed = pressed == Some(hit) && hovered;
        if tool == EditTool::Done {
            let bg = if is_pressed {
                CAPTURE_ACCENT_PRESSED
            } else if hovered {
                CAPTURE_ACCENT_HOVER
            } else {
                CAPTURE_ACCENT
            };
            ui.rounded(cell, btn_radius, bg, None);
            let label = render_ui_text("完成", 12.5 * scale, true, CAPTURE_PANEL_BG)?;
            let check_w = 11.0 * scale;
            let gap = 4.0 * scale;
            let content_w = check_w + gap + f64::from(label.width());
            let start_x = cell.x + ((cell.width - content_w) / 2.0).max(4.0 * scale);
            let cy = cell.y + cell.height / 2.0;
            ui.line(
                &[
                    (start_x, cy + 0.5 * scale),
                    (start_x + 3.6 * scale, cy + 4.0 * scale),
                    (start_x + check_w, cy - 3.6 * scale),
                ],
                CAPTURE_PANEL_BG,
                (1.9 * scale) as f32,
            );
            ui.pixmap(
                &label,
                start_x + check_w + gap,
                cell.y + (cell.height - f64::from(label.height())) / 2.0,
            );
            continue;
        }
        let selected = snapshot.tool_selected(tool);
        if let Some(bg) = button_bg(selected, hovered, is_pressed) {
            ui.rounded(cell, btn_radius, bg, None);
        }
        let icon_scale = 0.78 * scale;
        let icon_size = 24.0 * icon_scale;
        draw_tool_icon(
            &mut ui,
            tool,
            cell.x + (cell.width - icon_size) / 2.0,
            cell.y + (cell.height - icon_size) / 2.0,
            icon_scale,
            if selected {
                CAPTURE_ACCENT
            } else {
                CAPTURE_TEXT_PRIMARY
            },
        );
    }

    if let Some(props) = layout.properties {
        ui.capture_panel(props, scale);
        for &divider in &layout.style_dividers {
            ui.capture_divider(divider, scale);
        }
        if layout.mosaic_controls {
            for &(index, cell) in &layout.style_items {
                let hit = EditHit::Style(index);
                let hovered = hover == Some(hit);
                let is_pressed = pressed == Some(hit) && hovered;
                if index < MosaicMode::ALL.len() {
                    let mode = MosaicMode::ALL[index];
                    let active = snapshot.mosaic.mode == mode;
                    if let Some(bg) = button_bg(active, hovered, is_pressed) {
                        ui.rounded(cell, btn_radius, bg, None);
                    }
                    ui.centered(
                        &render_ui_text(
                            mosaic_mode_short_label(mode),
                            12.0 * scale,
                            true,
                            if active {
                                CAPTURE_ACCENT
                            } else {
                                CAPTURE_TEXT_PRIMARY
                            },
                        )?,
                        cell,
                    );
                } else if index == 7 || index == 8 {
                    let delta = if index == 7 { -1 } else { 1 };
                    let enabled = snapshot.mosaic.can_step(delta);
                    if enabled {
                        if is_pressed {
                            ui.rounded(cell, btn_radius, CAPTURE_PRESSED_BG, None);
                        } else if hovered {
                            ui.rounded(cell, btn_radius, CAPTURE_MID_BG, None);
                        }
                    }
                    let fg = if enabled {
                        CAPTURE_TEXT_PRIMARY
                    } else {
                        CAPTURE_TEXT_SECONDARY
                    };
                    let cx = cell.x + cell.width / 2.0;
                    let cy = cell.y + cell.height / 2.0;
                    let half = 4.5 * scale;
                    let stroke_w = (1.8 * scale) as f32;
                    ui.line(&[(cx - half, cy), (cx + half, cy)], fg, stroke_w);
                    if index == 8 {
                        ui.line(&[(cx, cy - half), (cx, cy + half)], fg, stroke_w);
                    }
                } else if let Some(&color) = COLORS.get(index.saturating_sub(9)) {
                    draw_color_swatch(
                        &mut ui,
                        cell,
                        color,
                        snapshot.color_matches(color),
                        button_bg(false, hovered, is_pressed),
                        scale,
                    );
                }
            }
            if let Some(value_rect) = layout.mosaic_strength_rect {
                ui.rounded(value_rect, 6.0 * scale, CAPTURE_SIDEBAR_BG, None);
                ui.rounded(
                    value_rect,
                    6.0 * scale,
                    CAPTURE_BORDER,
                    Some((0.9 * scale) as f32),
                );
                let (label, fg) = if snapshot.mosaic.mode == MosaicMode::Solid {
                    ("—".to_string(), CAPTURE_TEXT_SECONDARY)
                } else {
                    (
                        format!("{}", snapshot.mosaic.strength().round() as u32),
                        CAPTURE_TEXT_PRIMARY,
                    )
                };
                ui.centered(&render_ui_text(&label, 12.5 * scale, true, fg)?, value_rect);
            }
        } else {
            let sizes = if snapshot.is_text_size {
                TEXT_SIZES
            } else {
                WIDTHS
            };
            for &(index, cell) in &layout.style_items {
                let hit = EditHit::Style(index);
                let hovered = hover == Some(hit);
                let is_pressed = pressed == Some(hit) && hovered;
                if index == 0 {
                    let active = snapshot.fill;
                    if let Some(bg) = button_bg(active, hovered, is_pressed) {
                        ui.rounded(cell, btn_radius, bg, None);
                    }
                    let icon_scale = 0.68 * scale;
                    let icon_size = 24.0 * icon_scale;
                    ui.icon_scaled(
                        ToolbarIcon::Fill,
                        cell.x + (cell.width - icon_size) / 2.0,
                        cell.y + (cell.height - icon_size) / 2.0,
                        icon_scale,
                        if active {
                            CAPTURE_ACCENT
                        } else {
                            CAPTURE_TEXT_PRIMARY
                        },
                    );
                } else if (1..=5).contains(&index) {
                    let value = sizes[index - 1];
                    let active = (value - snapshot.size_value).abs() < 0.6;
                    if let Some(bg) = button_bg(active, hovered, is_pressed) {
                        ui.rounded(cell, btn_radius, bg, None);
                    }
                    ui.centered(
                        &render_ui_text(
                            &format!("{}", value as u32),
                            13.0 * scale,
                            true,
                            if active {
                                CAPTURE_ACCENT
                            } else {
                                CAPTURE_TEXT_PRIMARY
                            },
                        )?,
                        cell,
                    );
                } else if let Some(&color) = COLORS.get(index.saturating_sub(6)) {
                    draw_color_swatch(
                        &mut ui,
                        cell,
                        color,
                        snapshot.color_matches(color),
                        button_bg(false, hovered, is_pressed),
                        scale,
                    );
                }
            }
        }
    }

    if let Some(hit) = hover
        && let Some(button_rect) = layout.hit_rect(hit)
    {
        let label = match hit {
            EditHit::Tool(tool) => Some(tool.tooltip(snapshot.privacy_label)),
            EditHit::Style(0) if !layout.mosaic_controls => Some("填充"),
            EditHit::Style(7) if layout.mosaic_controls => Some("减小马赛克强度"),
            EditHit::Style(8) if layout.mosaic_controls => Some("增大马赛克强度"),
            _ => None,
        };
        if let Some(label) = label {
            let mut stack_top = layout.bar.y;
            let mut stack_bottom = layout.bar.y + layout.bar.height;
            if let Some(props) = layout.properties {
                stack_top = stack_top.min(props.y);
                stack_bottom = stack_bottom.max(props.y + props.height);
            }
            let text = render_ui_text(label, 13.0 * scale, true, CAPTURE_TEXT_PRIMARY)?;
            let tooltip_rect = capture_tooltip_bounds(
                &text,
                button_rect,
                stack_top,
                stack_bottom,
                scale,
                ui_rect(0.0, 0.0, f64::from(width), f64::from(height)),
            );
            ui.capture_tooltip_box(&text, tooltip_rect, scale);
        }
    }

    Ok(ui)
}

pub(super) fn mark_tool_name(mark: &Mark) -> &'static str {
    match &mark.kind {
        MarkKind::Rectangle { .. } => "rectangle",
        MarkKind::RoundedRectangle { .. } => "rounded",
        MarkKind::Ellipse { .. } => "ellipse",
        MarkKind::Spotlight { .. } => "spotlight",
        MarkKind::Brush { .. } => "pen",
        MarkKind::Highlighter { .. } => "highlighter",
        MarkKind::Arrow { .. } => "arrow",
        MarkKind::Polyline { .. } => "polyline",
        MarkKind::Magnifier { .. } => "magnifier",
        MarkKind::Text { .. } => "text",
        MarkKind::Watermark { .. } => "watermark",
        MarkKind::Sequence { .. } => "sequence",
        MarkKind::Mosaic { .. } => "mosaic",
        MarkKind::AutoMosaic { .. } => "auto_mosaic",
        MarkKind::Eraser { .. } => "eraser",
    }
}

impl PinState {
    fn styles_visible(&self) -> bool {
        self.scene.selected_mark().is_some() || (!self.tool.is_empty() && self.tool != "privacy")
    }

    fn mosaic_controls_active(&self) -> bool {
        if let Some(mark) = self.scene.selected_mark() {
            matches!(
                mark.kind,
                MarkKind::Mosaic { .. } | MarkKind::AutoMosaic { .. }
            )
        } else {
            matches!(self.tool.as_str(), "mosaic" | "auto_mosaic")
        }
    }

    fn effective_style_tool(&self) -> &str {
        match self.scene.selected_mark() {
            Some(mark) => mark_tool_name(mark),
            None => &self.tool,
        }
    }

    fn stroke_config(&self, tool: &str) -> &VisionStrokeConfig {
        match tool {
            "rectangle" | "rounded" | "ellipse" => &self.mark_config.geometry,
            "arrow" => &self.mark_config.arrow,
            "polyline" => &self.mark_config.broken_line,
            "highlighter" => &self.mark_config.marker,
            _ => &self.mark_config.pencil,
        }
    }

    fn stroke_config_mut(&mut self, tool: &str) -> &mut VisionStrokeConfig {
        match tool {
            "rectangle" | "rounded" | "ellipse" => &mut self.mark_config.geometry,
            "arrow" => &mut self.mark_config.arrow,
            "polyline" => &mut self.mark_config.broken_line,
            "highlighter" => &mut self.mark_config.marker,
            _ => &mut self.mark_config.pencil,
        }
    }

    fn monitor_work_area(&self) -> Result<Rect> {
        unsafe {
            let monitor = MonitorFromWindow(self.host, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            ensure!(
                GetMonitorInfoW(monitor, &mut info).as_bool(),
                "Pin toolbar monitor unavailable"
            );
            Ok(ui_rect(
                f64::from(info.rcWork.left),
                f64::from(info.rcWork.top),
                f64::from(info.rcWork.right - info.rcWork.left),
                f64::from(info.rcWork.bottom - info.rcWork.top),
            ))
        }
    }

    pub(super) fn position_edit_bar(&mut self) -> Result<()> {
        if self.toolbar.is_invalid() {
            return Ok(());
        }
        let layout = EditBarLayout::compute(
            self.active_window_rect(),
            self.monitor_work_area()?,
            self.toolbar_scale(),
            self.styles_visible(),
            self.mosaic_controls_active(),
        );
        let unchanged = self
            .edit_bar
            .layout
            .as_ref()
            .is_some_and(|prev| prev.same_geometry(&layout));
        let rect_changed = self.toolbar_rect != layout.window_rect;
        self.toolbar_rect = layout.window_rect;
        self.edit_bar.layout = Some(layout);
        if unchanged && !rect_changed {
            return Ok(());
        }
        let rect = self.toolbar_rect;
        unsafe {
            SetWindowPos(
                self.toolbar,
                None,
                rect.x as i32,
                rect.y as i32,
                rect.width.ceil() as i32,
                rect.height.ceil() as i32,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )?;
            if IsWindowVisible(self.toolbar).as_bool() {
                self.draw_edit_bar()?;
            }
        }
        Ok(())
    }

    pub(super) fn draw_edit_bar(&self) -> Result<()> {
        if self.toolbar.is_invalid() {
            return Ok(());
        }
        let fallback;
        let layout = match &self.edit_bar.layout {
            Some(layout) => layout,
            None => {
                fallback = EditBarLayout::compute(
                    self.active_window_rect(),
                    self.monitor_work_area()?,
                    self.toolbar_scale(),
                    self.styles_visible(),
                    self.mosaic_controls_active(),
                );
                &fallback
            }
        };
        let snapshot = BarSnapshot::from_state(self);
        render_edit_bar(
            layout,
            &snapshot,
            self.edit_bar.hover,
            self.edit_bar.pressed,
        )?
        .present_layered(self.toolbar)
    }

    pub(super) fn enter_edit_bar(&mut self, hwnd: HWND) -> Result<()> {
        self.finish_editor(hwnd)?;
        self.finish_mark_edit();
        self.mark_points.clear();
        let was_collapsed = self.collapsed;
        self.collapsed = false;
        if self.tool.is_empty() && self.scene.selected().is_none() {
            self.tool = "rectangle".into();
        }
        self.toolbar_hover = None;
        self.toolbar_pressed = None;
        self.edit_bar.open();
        if was_collapsed {
            self.draw_edit_feedback(hwnd)?;
        } else {
            self.position_toolbar()?;
            self.draw_toolbar()?;
        }
        if !self.input_suspended() && !self.info.penetrate {
            self.show_toolbar_window()?;
            unsafe {
                SetTimer(Some(self.host), 2, 75, None);
            }
        }
        Ok(())
    }

    pub(super) fn finish_edit_bar(&mut self, hwnd: HWND) -> Result<()> {
        self.finish_editor(hwnd)?;
        self.finish_mark_edit();
        self.mark_points.clear();
        self.exit_touchup();
        self.scene.restore_privacy_preview();
        self.cancel_privacy(hwnd);
        self.tool.clear();
        self.scene.clear_selection();
        self.edit_bar.close();
        self.toolbar_hover = None;
        self.toolbar_pressed = None;
        self.draw_edit_feedback(hwnd)?;
        self.hide_toolbar_outside();
        Ok(())
    }

    pub(super) fn handle_edit_bar_click(&mut self, hwnd: HWND, hit: EditHit) -> Result<()> {
        self.finish_editor(hwnd)?;
        self.finish_mark_edit();
        self.mark_points.clear();
        match hit {
            EditHit::Tool(EditTool::Done) => self.finish_edit_bar(hwnd),
            EditHit::Tool(tool) => {
                if let Some(name) = tool.drawing_tool()
                    && let Some(mark) = self.scene.selected_mark()
                    && mark_tool_name(mark) != name
                {
                    self.scene.clear_selection();
                }
                if let Some(command) = tool.menu_command() {
                    self.apply_menu_command(hwnd, command)?;
                }
                Ok(())
            }
            EditHit::Style(index) => self.handle_edit_style_click(hwnd, index),
        }
    }

    fn handle_edit_style_click(&mut self, hwnd: HWND, index: usize) -> Result<()> {
        if self.mosaic_controls_active() {
            if let Some(mark) = self.scene.selected_mark()
                && let MarkKind::AutoMosaic { mode, strength, .. } = mark.kind
            {
                self.mosaic_settings.mode = mode;
                self.mosaic_settings.set_strength_for(mode, strength);
            }
            match index {
                0..=6 => self.apply_menu_command(hwnd, 70 + index),
                7 => self.apply_menu_command(hwnd, 78),
                8 => self.apply_menu_command(hwnd, 77),
                9..=15 => self.apply_edit_color(hwnd, COLORS[index - 9]),
                _ => Ok(()),
            }
        } else {
            match index {
                0 => self.apply_edit_fill(hwnd),
                1..=5 => {
                    let sizes = if matches!(
                        self.effective_style_tool(),
                        "text" | "sequence" | "watermark"
                    ) {
                        TEXT_SIZES
                    } else {
                        WIDTHS
                    };
                    self.apply_edit_width(hwnd, sizes[index - 1])
                }
                6..=12 => self.apply_edit_color(hwnd, COLORS[index - 6]),
                _ => Ok(()),
            }
        }
    }

    fn apply_edit_color(&mut self, hwnd: HWND, color: u32) -> Result<()> {
        self.mark_config.common_color_argb = format!("{color:08x}");
        if let Some(mark) = self.scene.selected_mark() {
            let target_argb = if matches!(mark.kind, MarkKind::Watermark { .. }) {
                (mark.style.argb & 0xff00_0000) | (color & 0x00ff_ffff)
            } else {
                color
            };
            if mark.style.argb != target_argb {
                self.scene.begin_edit();
                self.scene
                    .edit_selected(|mark| mark.style.argb = target_argb);
                self.scene.commit_edit();
                self.sync_redaction_state();
                self.draw_edit_feedback(hwnd)?;
                self.queue_dirty();
                return Ok(());
            }
        }
        self.draw_toolbar()
    }

    fn apply_edit_fill(&mut self, hwnd: HWND) -> Result<()> {
        let binding = self.effective_style_tool().to_owned();
        let effective = binding.as_str();
        let next_fill = !self.scene.selected_mark().map_or_else(
            || self.stroke_config(effective).filling,
            |mark| mark.style.fill,
        );
        self.stroke_config_mut(effective).filling = next_fill;
        if let Some(mark) = self.scene.selected_mark()
            && mark.style.fill != next_fill
        {
            self.scene.begin_edit();
            self.scene.edit_selected(|mark| mark.style.fill = next_fill);
            self.scene.commit_edit();
            self.draw_edit_feedback(hwnd)?;
            self.queue_dirty();
            return Ok(());
        }
        self.draw_toolbar()
    }

    fn apply_edit_width(&mut self, hwnd: HWND, value: f64) -> Result<()> {
        let binding = self.effective_style_tool().to_owned();
        let effective = binding.as_str();
        match effective {
            "text" => self.mark_config.text.size = value as f32,
            "sequence" => self.mark_config.serial.text.size = value as f32,
            "watermark" => self.mark_config.watermark.style.size = value as f32,
            "spotlight" => self.mark_config.high_light.border_width = value as f32,
            _ => self.stroke_config_mut(effective).width = value as f32,
        }
        if let Some(mark) = self.scene.selected_mark() {
            let changed = match &mark.kind {
                MarkKind::Text { .. } | MarkKind::Watermark { .. } => {
                    (mark.style.font.size - value).abs() > 1e-6
                }
                MarkKind::Sequence { radius, .. } => {
                    (mark.style.font.size - value).abs() > 1e-6 || (*radius - value).abs() > 1e-6
                }
                _ => (mark.style.width - value).abs() > 1e-6,
            };
            if changed {
                self.scene.begin_edit();
                self.scene.edit_selected(|mark| match &mut mark.kind {
                    MarkKind::Text { .. } | MarkKind::Watermark { .. } => {
                        mark.style.font.size = value;
                    }
                    MarkKind::Sequence { radius, .. } => {
                        mark.style.font.size = value;
                        *radius = value;
                    }
                    _ => mark.style.width = value,
                });
                self.scene.commit_edit();
                self.draw_edit_feedback(hwnd)?;
                self.queue_dirty();
                return Ok(());
            }
        }
        self.draw_toolbar()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send_toolbar_click(toolbar: HWND, rect: Rect) {
        let cx = (rect.x + rect.width / 2.0).round() as i16;
        let cy = (rect.y + rect.height / 2.0).round() as i16;
        let packed = u32::from(cx as u16) | (u32::from(cy as u16) << 16);
        unsafe {
            SendMessageW(
                toolbar,
                WM_LBUTTONDOWN,
                Some(WPARAM(0)),
                Some(LPARAM(packed as isize)),
            );
            SendMessageW(
                toolbar,
                WM_LBUTTONUP,
                Some(WPARAM(0)),
                Some(LPARAM(packed as isize)),
            );
        }
    }

    fn assert_layout_inside_work(layout: &EditBarLayout, work: Rect) {
        let win = layout.window_rect;
        assert!(win.x >= work.x - 1e-6, "win {win:?} left of work {work:?}");
        assert!(win.y >= work.y - 1e-6, "win {win:?} above work {work:?}");
        assert!(
            win.x + win.width <= work.x + work.width + 1e-6,
            "win {win:?} right of work {work:?}"
        );
        assert!(
            win.y + win.height <= work.y + work.height + 1e-6,
            "win {win:?} below work {work:?}"
        );
        for &(_, rect) in &layout.bar_items {
            assert!(rect.x >= 0.0 && rect.y >= 0.0);
            assert!(rect.x + rect.width <= win.width + 1e-6);
            assert!(rect.y + rect.height <= win.height + 1e-6);
        }
        for &(_, rect) in &layout.style_items {
            assert!(rect.x >= 0.0 && rect.y >= 0.0);
            assert!(rect.x + rect.width <= win.width + 1e-6);
            assert!(rect.y + rect.height <= win.height + 1e-6);
        }
    }

    #[test]
    fn edit_bar_layout_handles_corners_small_pins_narrow_work_areas_and_fullscreen() {
        let work = ui_rect(0.0, 0.0, 1920.0, 1040.0);
        // Tiny pins at all four screen corners remain inside the work area without covering the pin.
        for host in [
            ui_rect(0.0, 0.0, 28.0, 28.0),
            ui_rect(1892.0, 0.0, 28.0, 28.0),
            ui_rect(0.0, 1012.0, 28.0, 28.0),
            ui_rect(1892.0, 1012.0, 28.0, 28.0),
        ] {
            for mosaic in [false, true] {
                let layout = EditBarLayout::compute(host, work, 1.25, true, mosaic);
                assert_layout_inside_work(&layout, work);
                let panel_screen = ui_rect(
                    layout.window_rect.x + layout.bar.x,
                    layout.window_rect.y + layout.bar.y,
                    layout.bar.width,
                    layout.bar.height,
                );
                assert!(
                    panel_screen.intersection(host).is_none(),
                    "corner pin {host:?} should not be covered by {panel_screen:?}"
                );
            }
        }

        // Narrow work area wraps items instead of overflowing horizontally.
        let narrow = ui_rect(-1280.0, 0.0, 380.0, 480.0);
        let layout = EditBarLayout::compute(
            ui_rect(-1200.0, 40.0, 120.0, 80.0),
            narrow,
            1.25,
            true,
            true,
        );
        assert_layout_inside_work(&layout, narrow);
        assert!(layout.tool_rect(EditTool::Done).is_some());
        assert!(layout.style_rect(0).is_some());

        // Fullscreen pin falls back cleanly inside the work area.
        let fullscreen = EditBarLayout::compute(work, work, 1.25, true, false);
        assert_layout_inside_work(&fullscreen, work);
    }

    #[test]
    fn edit_bar_workflow_persists_on_hover_syncs_properties_undo_export_and_safe_escape()
    -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("orbment-pin-edit-bar-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let id = manager.image_pin(
            CapturedImage {
                width: 220,
                height: 160,
                pixels: vec![255; 220 * 160 * 4],
            },
            Point { x: 80.0, y: 80.0 },
        )?;
        let _ = manager.poll();
        let (hwnd, toolbar) = (manager.pins[&id].hwnd, manager.pins[&id].toolbar);

        // Click Annotate on the compact hover bar to expand into the persistent edit bar.
        let annotate_index = PIN_ACTIONS
            .iter()
            .position(|a| *a == PinToolbarAction::Annotate)
            .unwrap();
        let annotate_cell = manager.pins[&id]
            .state
            .borrow()
            .toolbar_cell(annotate_index);
        unsafe {
            let _ = ShowWindow(toolbar, SW_SHOWNOACTIVATE);
        }
        send_toolbar_click(toolbar, annotate_cell);
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.edit_bar.is_open());
            assert_eq!(state.tool, "rectangle");
            assert!(state.mark_points.is_empty());
            assert!(state.scene.marks().is_empty());
        }
        assert!(unsafe { IsWindowVisible(toolbar).as_bool() });

        // Moving away / outside timer does not hide the edit bar while open.
        manager.pins[&id].state.borrow_mut().hide_toolbar_outside();
        assert!(unsafe { IsWindowVisible(toolbar).as_bool() });

        // Add a rectangle mark, then modify its fill, width, and color via edit bar clicks.
        let rect_id = {
            let mut state = manager.pins[&id].state.borrow_mut();
            let rect_id = state.scene.add(
                MarkKind::Rectangle {
                    bounds: ui_rect(20.0, 20.0, 80.0, 50.0),
                },
                MarkStyle {
                    argb: COLORS[0],
                    width: 4.0,
                    fill: false,
                    ..Default::default()
                },
            );
            state.draw(hwnd)?;
            rect_id
        };
        let fill_rect = manager.pins[&id]
            .state
            .borrow()
            .edit_bar
            .layout()
            .unwrap()
            .style_rect(0)
            .unwrap();
        let width_12_rect = manager.pins[&id]
            .state
            .borrow()
            .edit_bar
            .layout()
            .unwrap()
            .style_rect(4)
            .unwrap();
        let red_rect = manager.pins[&id]
            .state
            .borrow()
            .edit_bar
            .layout()
            .unwrap()
            .style_rect(7)
            .unwrap();
        send_toolbar_click(toolbar, fill_rect);
        send_toolbar_click(toolbar, width_12_rect);
        send_toolbar_click(toolbar, red_rect);
        {
            let state = manager.pins[&id].state.borrow();
            let mark = state.scene.mark(rect_id).unwrap();
            assert!(mark.style.fill);
            assert_eq!(mark.style.width, 12.0);
            assert_eq!(mark.style.argb, COLORS[1]);
            assert!(state.mark_points.is_empty());
        }

        // Undo & Redo buttons on the edit bar revert and reapply the color change cleanly.
        let undo_rect = manager.pins[&id]
            .state
            .borrow()
            .edit_bar
            .layout()
            .unwrap()
            .tool_rect(EditTool::Undo)
            .unwrap();
        let redo_rect = manager.pins[&id]
            .state
            .borrow()
            .edit_bar
            .layout()
            .unwrap()
            .tool_rect(EditTool::Redo)
            .unwrap();
        send_toolbar_click(toolbar, undo_rect);
        assert_eq!(
            manager.pins[&id]
                .state
                .borrow()
                .scene
                .mark(rect_id)
                .unwrap()
                .style
                .argb,
            COLORS[0]
        );
        send_toolbar_click(toolbar, redo_rect);
        assert_eq!(
            manager.pins[&id]
                .state
                .borrow()
                .scene
                .mark(rect_id)
                .unwrap()
                .style
                .argb,
            COLORS[1]
        );

        // Switching to Mosaic shows mosaic controls and lets mode/strength update a mosaic mark.
        let mosaic_btn = manager.pins[&id]
            .state
            .borrow()
            .edit_bar
            .layout()
            .unwrap()
            .tool_rect(EditTool::Mosaic)
            .unwrap();
        send_toolbar_click(toolbar, mosaic_btn);
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            assert_eq!(state.tool, "mosaic");
            assert!(state.edit_bar.layout().unwrap().mosaic_controls);
            state.scene.add(
                MarkKind::Mosaic {
                    bounds: ui_rect(120.0, 20.0, 60.0, 40.0),
                    mode: MosaicMode::Pixel,
                    strength: 16.0,
                },
                MarkStyle::default(),
            );
            state.draw(hwnd)?;
        }
        let stripe_rect = manager.pins[&id]
            .state
            .borrow()
            .edit_bar
            .layout()
            .unwrap()
            .style_rect(3)
            .unwrap();
        let plus_rect = manager.pins[&id]
            .state
            .borrow()
            .edit_bar
            .layout()
            .unwrap()
            .style_rect(8)
            .unwrap();
        send_toolbar_click(toolbar, stripe_rect);
        send_toolbar_click(toolbar, plus_rect);
        {
            let state = manager.pins[&id].state.borrow();
            assert!(matches!(
                state.scene.marks()[1].kind,
                MarkKind::Mosaic {
                    mode: MosaicMode::Stripe,
                    strength,
                    ..
                } if (strength - 24.0).abs() < 1e-6
            ));
        }

        // ESC while edit bar is open exits edit mode back to pointer without closing the pin.
        manager.pins[&id]
            .state
            .borrow_mut()
            .handle_key(PinKeyAction::Close)?;
        {
            let state = manager.pins[&id].state.borrow();
            assert!(!state.closing);
            assert!(!state.edit_bar.is_open());
            assert!(state.tool.is_empty());
            assert!(state.scene.selected().is_none());
            assert_eq!(state.scene.marks().len(), 2);
        }

        // Re-enter edit bar and click Done: returns to pointer and preserves exported annotations.
        manager.pins[&id].state.borrow_mut().enter_edit_bar(hwnd)?;
        let select_rect = manager.pins[&id]
            .state
            .borrow()
            .edit_bar
            .layout()
            .unwrap()
            .tool_rect(EditTool::Select)
            .unwrap();
        send_toolbar_click(toolbar, select_rect);
        assert!(manager.pins[&id].state.borrow().edit_bar.is_open());
        assert!(manager.pins[&id].state.borrow().tool.is_empty());

        let done_rect = manager.pins[&id]
            .state
            .borrow()
            .edit_bar
            .layout()
            .unwrap()
            .tool_rect(EditTool::Done)
            .unwrap();
        send_toolbar_click(toolbar, done_rect);
        {
            let state = manager.pins[&id].state.borrow();
            assert!(!state.edit_bar.is_open());
            assert!(state.tool.is_empty());
            assert!(state.scene.selected().is_none());
            assert_eq!(state.scene.marks().len(), 2);
        }
        let exported = manager.image(&id)?;
        let red_pixel_offset = (40 * exported.width as usize + 40) * 4;
        assert_eq!(
            &exported.pixels[red_pixel_offset..red_pixel_offset + 4],
            &[
                COLORS[1] as u8,
                (COLORS[1] >> 8) as u8,
                (COLORS[1] >> 16) as u8,
                255
            ]
        );

        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }
}
