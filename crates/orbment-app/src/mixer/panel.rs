//! Warm-white per-app volume and output routing panel rendered in a `PopupPanel` or inline settings.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use egui::{
    Align, Area, CentralPanel, Color32, Context, CornerRadius, CursorIcon, Event, FontId, Frame,
    Id, Key, Layout, Margin, Modifiers, MouseWheelUnit, Order, Painter, PointerButton, Pos2, Rect,
    Response, RichText, ScrollArea, Sense, Shadow, Shape, StrokeKind, TopBottomPanel, Ui, Vec2,
    pos2,
    text::{LayoutJob, TextWrapping},
    vec2,
};
use orbment_audio::mixer::{AppRow, MixerAction, MixerSnapshot, Output, Route};
use orbment_ui::theme::{self, IconKind};

const ACTIVE_PEAK_THRESHOLD: f32 = 0.005;
const WHEEL_STEP: i32 = 2;
const KEY_STEP: i32 = 2;
const OUTER_PAD_X: i8 = 14;
const AVATAR_SIZE: f32 = 34.0;
const MUTE_BTN_SIZE: f32 = 26.0;
const VOLUME_NUM_WIDTH: f32 = 28.0;
const WAVE_WIDTH: f32 = 18.0;
const SLIDER_HEIGHT: f32 = 24.0;
const FOOTER_HEIGHT: f32 = 38.0;
const WIDE_ROW_WIDTH: f32 = 540.0;

const LIVE_GREEN: Color32 = Color32::from_rgb(0x1f, 0x9d, 0x7a);
const MUTE_FG: Color32 = Color32::from_rgb(0xad, 0x55, 0x2b);
const MUTE_BG: Color32 = Color32::from_rgb(0xfc, 0xea, 0xdd);
const SLIDER_TRACK: Color32 = Color32::from_rgb(0xe0, 0xe2, 0xda);
const SLIDER_MUTED: Color32 = Color32::from_rgb(0x98, 0xa1, 0x9d);
const SYSTEM_BG: Color32 = Color32::from_rgb(0xe7, 0xec, 0xef);
const SYSTEM_FG: Color32 = Color32::from_rgb(0x48, 0x65, 0x78);

const AVATAR_PALETTE: [(Color32, Color32); 7] = [
    (
        Color32::from_rgb(0xd8, 0xee, 0xe8),
        Color32::from_rgb(0x14, 0x78, 0x63),
    ),
    (
        Color32::from_rgb(0xe7, 0xe6, 0xfc),
        Color32::from_rgb(0x59, 0x52, 0xae),
    ),
    (
        Color32::from_rgb(0xfb, 0xe9, 0xd4),
        Color32::from_rgb(0xac, 0x63, 0x1b),
    ),
    (
        Color32::from_rgb(0xf9, 0xe3, 0xea),
        Color32::from_rgb(0xa1, 0x4c, 0x6a),
    ),
    (
        Color32::from_rgb(0xe2, 0xf2, 0xe8),
        Color32::from_rgb(0x16, 0x65, 0x34),
    ),
    (
        Color32::from_rgb(0xe4, 0xed, 0xf5),
        Color32::from_rgb(0x2f, 0x5d, 0x84),
    ),
    (
        Color32::from_rgb(0xef, 0xe6, 0xfa),
        Color32::from_rgb(0x6b, 0x3f, 0xa0),
    ),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Filter {
    #[default]
    All,
    ActiveOnly,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DragTarget {
    Device(String),
    App(String),
}

#[derive(Clone, Debug)]
struct ActiveDrag {
    target: DragTarget,
    level: u8,
    start_level: u8,
    last_sent: Option<(u8, Instant)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum OpenMenu {
    DefaultDevice,
    AppRoute(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MuteTarget {
    Device(String),
    App(String),
}

#[derive(Clone, Debug)]
struct MuteUndo {
    target: MuteTarget,
    name: String,
    seen_muted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RouteVisual {
    Follow,
    Fixed,
    Mismatch,
    Unknown,
    Unavailable,
}

#[derive(Clone, Debug)]
struct RoutePresentation {
    visual: RouteVisual,
    pill_text: String,
    tooltip: String,
    mismatch_note: Option<String>,
    interactive: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenderMode {
    Popup,
    Inline,
}

struct FrameIo<'a> {
    mode: RenderMode,
    scope_id: Id,
    actions: &'a mut Vec<MixerAction>,
    slider_rects: Vec<Rect>,
    just_opened_menu: bool,
    menu_toggle_rect: Option<Rect>,
    menu_anchor_visible: bool,
}

struct VolumeControlSpec<'a> {
    mute_id: Id,
    slider_id: Id,
    target: DragTarget,
    mute_target: MuteTarget,
    name: &'a str,
    snapshot_level: u8,
    muted: bool,
}

#[derive(Default)]
pub(super) struct PanelState {
    filter: Filter,
    retained_active: HashMap<String, Instant>,
    pending_volume: Option<(DragTarget, u8, Instant)>,
    drag: Option<ActiveDrag>,
    open_menu: Option<OpenMenu>,
    menu_anchor: Option<Rect>,
    last_mute: Option<MuteUndo>,
    slider_rects: Vec<Rect>,
}

impl PanelState {
    pub(super) fn draw(
        &mut self,
        ctx: &Context,
        snapshot: &MixerSnapshot,
        notice: Option<&str>,
        actions: &mut Vec<MixerAction>,
    ) -> bool {
        self.prepare_frame(ctx, snapshot);

        let mut close_requested = self.handle_escape(ctx, RenderMode::Popup);
        let mut io = FrameIo {
            mode: RenderMode::Popup,
            scope_id: Id::new("orbment-mixer-popup"),
            actions,
            slider_rects: Vec::new(),
            just_opened_menu: false,
            menu_toggle_rect: None,
            menu_anchor_visible: false,
        };

        let pointer_over_slider = self.open_menu.is_none()
            && ctx.input(|input| {
                input
                    .pointer
                    .hover_pos()
                    .or_else(|| input.pointer.latest_pos())
                    .is_some_and(|pos| self.slider_rects.iter().any(|rect| rect.contains(pos)))
            });

        let audible_count = count_audible_apps(snapshot);

        TopBottomPanel::bottom("orbment-mixer-footer")
            .exact_height(FOOTER_HEIGHT)
            .frame(Frame::new().fill(theme::BG).inner_margin(Margin {
                left: OUTER_PAD_X,
                right: OUTER_PAD_X,
                top: 6,
                bottom: 8,
            }))
            .show_separator_line(true)
            .show(ctx, |ui| {
                self.draw_footer(ui, io.actions);
            });

        CentralPanel::default()
            .frame(Frame::new().fill(theme::BG).inner_margin(Margin {
                left: OUTER_PAD_X,
                right: OUTER_PAD_X,
                top: 12,
                bottom: 4,
            }))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                if draw_header(ui, audible_count) {
                    close_requested = true;
                }

                if let Some(text) = notice.map(str::trim).filter(|text| !text.is_empty()) {
                    draw_notice(ui, text);
                }

                self.draw_master_card(ui, snapshot, &mut io);
                self.draw_section_bar(ui, snapshot, RenderMode::Popup, audible_count);
                let allow_scroll =
                    self.open_menu.is_none() && self.drag.is_none() && !pointer_over_slider;
                ScrollArea::vertical()
                    .id_salt("orbment-mixer-apps-scroll")
                    .auto_shrink([false, false])
                    .drag_to_scroll(false)
                    .enable_scrolling(allow_scroll)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        self.draw_app_list(ui, snapshot, &mut io);
                    });
            });

        self.slider_rects = std::mem::take(&mut io.slider_rects);
        self.finish_open_menu(ctx, snapshot, &mut io);

        close_requested
    }

    pub(super) fn draw_inline(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &MixerSnapshot,
        notice: Option<&str>,
        actions: &mut Vec<MixerAction>,
    ) {
        let ctx = ui.ctx().clone();
        self.prepare_frame(&ctx, snapshot);
        let _ = self.handle_escape(&ctx, RenderMode::Inline);

        let audible_count = count_audible_apps(snapshot);
        let scope_id = ui.id().with("orbment-mixer-inline");
        let mut io = FrameIo {
            mode: RenderMode::Inline,
            scope_id,
            actions,
            slider_rects: Vec::new(),
            just_opened_menu: false,
            menu_toggle_rect: None,
            menu_anchor_visible: false,
        };

        ui.push_id("orbment-mixer-inline", |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 10.0;

            if let Some(text) = notice.map(str::trim).filter(|text| !text.is_empty()) {
                draw_notice(ui, text);
            }

            self.draw_master_card(ui, snapshot, &mut io);

            if self.last_mute.is_some() {
                Frame::new()
                    .fill(theme::ACCENT_SOFT)
                    .stroke(theme::stroke(1.0, theme::ACCENT_BORDER))
                    .corner_radius(CornerRadius::same(theme::CONTROL_RADIUS))
                    .inner_margin(Margin::symmetric(12, 6))
                    .show(ui, |ui| {
                        let width = ui.available_width();
                        ui.allocate_ui_with_layout(
                            vec2(width, 24.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                self.draw_mute_undo_row(ui, io.actions);
                            },
                        );
                    });
            }

            Frame::new()
                .fill(theme::CARD)
                .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::symmetric(14, 12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 8.0;
                    self.draw_section_bar(ui, snapshot, RenderMode::Inline, audible_count);
                    let sep = ui.available_rect_before_wrap();
                    ui.painter().hline(
                        sep.left()..=sep.right(),
                        sep.top(),
                        theme::stroke(1.0, theme::ROW_DIVIDER),
                    );
                    ui.add_space(2.0);
                    self.draw_app_list(ui, snapshot, &mut io);
                });
        });

        self.slider_rects = std::mem::take(&mut io.slider_rects);
        if self.drag.is_some() {
            ctx.input_mut(|input| {
                input.smooth_scroll_delta = Vec2::ZERO;
                input.raw_scroll_delta = Vec2::ZERO;
            });
        }
        self.finish_open_menu(&ctx, snapshot, &mut io);
    }

    fn prepare_frame(&mut self, ctx: &Context, snapshot: &MixerSnapshot) {
        self.sync_with_snapshot(snapshot);
        if self
            .pending_volume
            .as_ref()
            .is_some_and(|(_, _, until)| Instant::now() >= *until)
        {
            self.pending_volume = None;
        }
        if self.filter == Filter::ActiveOnly {
            // Expire quiet rows even if the meter stops producing fresh frames.
            let now = Instant::now();
            if let Some(delay) = self
                .retained_active
                .values()
                .filter_map(|until| until.checked_duration_since(now))
                .min()
            {
                ctx.request_repaint_after(delay);
            }
        }
    }

    fn handle_escape(&mut self, ctx: &Context, mode: RenderMode) -> bool {
        if self.open_menu.is_some()
            && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.close_menu();
            return false;
        }
        mode == RenderMode::Popup
            && self.open_menu.is_none()
            && ctx.input(|input| input.key_pressed(Key::Escape))
    }

    fn finish_open_menu(&mut self, ctx: &Context, snapshot: &MixerSnapshot, io: &mut FrameIo<'_>) {
        if self.open_menu.is_some() {
            if !io.just_opened_menu && !io.menu_anchor_visible {
                self.close_menu();
            } else {
                self.draw_open_menu(ctx, snapshot, io);
            }
        }
    }

    fn close_menu(&mut self) {
        self.open_menu = None;
        self.menu_anchor = None;
    }

    fn sync_with_snapshot(&mut self, snapshot: &MixerSnapshot) {
        if let Some(drag) = &self.drag {
            let valid = match &drag.target {
                DragTarget::Device(id) => {
                    snapshot.default_id.as_deref() == Some(id.as_str())
                        && snapshot.outputs.iter().any(|out| out.id == *id)
                }
                DragTarget::App(key) => snapshot.apps.iter().any(|app| app.key == *key),
            };
            if !valid {
                self.drag = None;
            }
        }

        if let Some(menu) = &self.open_menu {
            let valid = match menu {
                OpenMenu::DefaultDevice => !snapshot.outputs.is_empty(),
                OpenMenu::AppRoute(key) => {
                    !snapshot.outputs.is_empty()
                        && snapshot
                            .apps
                            .iter()
                            .find(|app| app.key == *key)
                            .is_some_and(|app| !matches!(app.route, Route::Unavailable))
                }
            };
            if !valid {
                self.close_menu();
            }
        }

        if let Some(undo) = &mut self.last_mute {
            let current_muted = match &undo.target {
                MuteTarget::Device(id) => snapshot
                    .outputs
                    .iter()
                    .find(|out| out.id == *id)
                    .map(|out| out.muted),
                MuteTarget::App(key) => snapshot
                    .apps
                    .iter()
                    .find(|app| app.key == *key)
                    .map(|app| app.muted),
            };
            match current_muted {
                None => self.last_mute = None,
                Some(true) => undo.seen_muted = true,
                Some(false) if undo.seen_muted => self.last_mute = None,
                Some(false) => {}
            }
        }

        if self.filter == Filter::ActiveOnly {
            let now = Instant::now();
            for app in &snapshot.apps {
                if is_app_audible(snapshot, app) {
                    self.retained_active
                        .insert(app.key.clone(), now + Duration::from_secs(2));
                }
            }
            self.retained_active.retain(|key,until| *until>now
               || matches!(&self.drag,Some(d) if matches!(&d.target,DragTarget::App(k) if k==key))
               || matches!(&self.open_menu,Some(OpenMenu::AppRoute(k)) if k==key));
        }
    }

    fn set_filter(&mut self, filter: Filter, snapshot: &MixerSnapshot) {
        self.filter = filter;
        self.retained_active.clear();
        self.sync_with_snapshot(snapshot);
    }

    fn record_mute_toggle(
        &mut self,
        target: MuteTarget,
        name: &str,
        currently_muted: bool,
        actions: &mut Vec<MixerAction>,
    ) {
        match &target {
            MuteTarget::Device(id) => actions.push(MixerAction::DeviceMute { id: id.clone() }),
            MuteTarget::App(key) => actions.push(MixerAction::AppMute { key: key.clone() }),
        }
        if !currently_muted {
            self.last_mute = Some(MuteUndo {
                target,
                name: display_name(name, "音频项").to_owned(),
                seen_muted: false,
            });
        } else if self
            .last_mute
            .as_ref()
            .is_some_and(|undo| undo.target == target)
        {
            self.last_mute = None;
        }
    }

    fn draw_master_card(&mut self, ui: &mut Ui, snapshot: &MixerSnapshot, io: &mut FrameIo<'_>) {
        let default_output = default_output(snapshot);
        let pad_x = match io.mode {
            RenderMode::Popup => 12,
            RenderMode::Inline => 14,
        };
        Frame::new()
            .fill(theme::CARD)
            .stroke(theme::stroke(1.0, theme::CARD_BORDER))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::symmetric(pad_x, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 8.0;

                if snapshot.outputs.is_empty() {
                    ui.horizontal(|ui| {
                        theme::icon(ui, IconKind::Speaker, theme::TEXT_FAINT);
                        ui.add(
                            egui::Label::new(
                                RichText::new("未检测到音频输出设备")
                                    .size(13.5)
                                    .color(theme::TEXT_MUTED),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    });
                    return;
                }

                let device_title = default_output.map_or("未选择默认输出", |out| {
                    display_name(&out.name, "未命名设备")
                });
                let menu_open = matches!(self.open_menu, Some(OpenMenu::DefaultDevice));
                let full_width = ui.available_width();

                if io.mode == RenderMode::Inline && full_width >= WIDE_ROW_WIDTH {
                    let gap = 16.0;
                    let vol_col_w = (full_width * 0.44).clamp(220.0, 420.0);
                    let left_w = (full_width - vol_col_w - gap).max(160.0);
                    ui.allocate_ui_with_layout(
                        vec2(full_width, 44.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            ui.allocate_ui_with_layout(
                                vec2(left_w, 44.0),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_width(left_w);
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new("系统默认输出")
                                                .size(11.5)
                                                .color(theme::TEXT_MUTED),
                                        )
                                        .truncate()
                                        .selectable(false),
                                    );
                                    self.draw_master_device_selector(
                                        ui,
                                        device_title,
                                        left_w,
                                        menu_open,
                                        io,
                                    );
                                },
                            );
                            ui.allocate_ui_with_layout(
                                vec2(vol_col_w, MUTE_BTN_SIZE),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_width(vol_col_w);
                                    self.draw_master_volume(ui, default_output, io);
                                },
                            );
                        },
                    );
                    return;
                }

                let tag_galley = ui.painter().layout_no_wrap(
                    "系统默认输出".to_owned(),
                    FontId::proportional(11.5),
                    theme::TEXT_MUTED,
                );
                let tag_w = tag_galley.size().x;
                let btn_max_w = (full_width - tag_w - 10.0).max(80.0);

                ui.allocate_ui_with_layout(
                    vec2(full_width, 26.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        self.draw_master_device_selector(
                            ui,
                            device_title,
                            btn_max_w,
                            menu_open,
                            io,
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let (tag_rect, _) = ui.allocate_exact_size(
                                vec2(tag_w, tag_galley.size().y),
                                Sense::hover(),
                            );
                            ui.painter()
                                .galley(tag_rect.left_top(), tag_galley, theme::TEXT_MUTED);
                        });
                    },
                );

                self.draw_master_volume(ui, default_output, io);
            });
    }

    fn draw_master_device_selector(
        &mut self,
        ui: &mut Ui,
        device_title: &str,
        max_width: f32,
        menu_open: bool,
        io: &mut FrameIo<'_>,
    ) {
        let btn = draw_device_selector(
            ui,
            io.scope_id.with("mixer-default-device"),
            device_title,
            max_width,
            menu_open,
        );
        if menu_open {
            self.menu_anchor = Some(btn.rect);
            io.menu_toggle_rect = Some(btn.rect);
            io.menu_anchor_visible = ui.clip_rect().intersects(btn.rect);
        }
        if btn.clicked() {
            if menu_open {
                self.close_menu();
            } else {
                self.drag = None;
                self.open_menu = Some(OpenMenu::DefaultDevice);
                self.menu_anchor = Some(btn.rect);
                io.just_opened_menu = true;
                io.menu_toggle_rect = Some(btn.rect);
                io.menu_anchor_visible = true;
            }
        }
    }

    fn draw_master_volume(
        &mut self,
        ui: &mut Ui,
        default_output: Option<&Output>,
        io: &mut FrameIo<'_>,
    ) {
        if let Some(output) = default_output {
            let mute_id = io.scope_id.with(("mixer-dev-mute", &output.id));
            let slider_id = io.scope_id.with(("mixer-dev-slider", &output.id));
            self.draw_volume_controls(
                ui,
                VolumeControlSpec {
                    mute_id,
                    slider_id,
                    target: DragTarget::Device(output.id.clone()),
                    mute_target: MuteTarget::Device(output.id.clone()),
                    name: display_name(&output.name, "默认输出"),
                    snapshot_level: output.level.min(100),
                    muted: output.muted,
                },
                io,
            );
        } else {
            ui.add(
                egui::Label::new(
                    RichText::new("点击设备名以指定系统默认输出")
                        .size(12.0)
                        .color(theme::TEXT_MUTED),
                )
                .truncate()
                .selectable(false),
            );
        }
    }

    fn draw_section_bar(
        &mut self,
        ui: &mut Ui,
        snapshot: &MixerSnapshot,
        mode: RenderMode,
        audible_count: usize,
    ) {
        let width = ui.available_width();
        let tab_well_fill = match mode {
            RenderMode::Popup => theme::CARD,
            RenderMode::Inline => theme::SURFACE_MID,
        };
        ui.allocate_ui_with_layout(
            vec2(width, 28.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                match mode {
                    RenderMode::Popup => {
                        ui.add(
                            egui::Label::new(
                                RichText::new("应用与系统声音")
                                    .size(12.0)
                                    .color(theme::TEXT_MUTED),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    }
                    RenderMode::Inline => {
                        ui.add(
                            egui::Label::new(theme::strong(ui, "应用与系统声音", 13.5))
                                .truncate()
                                .selectable(false),
                        );
                        draw_audible_badge(ui, audible_count);
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    Frame::new()
                        .fill(tab_well_fill)
                        .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(2))
                        .show(ui, |ui| {
                            // Keep the filter at its content width in the right-to-left header.
                            ui.spacing_mut().item_spacing.x = 2.0;
                            for (filter, label) in
                                [(Filter::ActiveOnly, "正在出声"), (Filter::All, "全部")]
                            {
                                if draw_filter_tab(ui, label, self.filter == filter).clicked() {
                                    self.set_filter(filter, snapshot);
                                }
                            }
                        });
                });
            },
        );
    }

    fn draw_app_list(&mut self, ui: &mut Ui, snapshot: &MixerSnapshot, io: &mut FrameIo<'_>) {
        let visible_indices: Vec<usize> = snapshot
            .apps
            .iter()
            .enumerate()
            .filter(|(_, app)| match self.filter {
                Filter::All => true,
                Filter::ActiveOnly => {
                    self.retained_active.contains_key(&app.key) || is_app_audible(snapshot, app)
                }
            })
            .map(|(idx, _)| idx)
            .collect();

        if visible_indices.is_empty() {
            let pad = match io.mode {
                RenderMode::Popup => 28.0,
                RenderMode::Inline => 16.0,
            };
            ui.add_space(pad);
            ui.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                let msg = if snapshot.apps.is_empty() {
                    "暂无可调节的应用音频会话"
                } else {
                    "当前没有应用正在出声"
                };
                ui.add(
                    egui::Label::new(RichText::new(msg).size(13.0).color(theme::TEXT_MUTED))
                        .selectable(false),
                );
                if self.filter == Filter::ActiveOnly && !snapshot.apps.is_empty() {
                    let show_all = ui
                        .add(theme::small_button("查看全部应用"))
                        .on_hover_cursor(CursorIcon::PointingHand);
                    if show_all.clicked() {
                        self.set_filter(Filter::All, snapshot);
                    }
                }
            });
            if io.mode == RenderMode::Inline {
                ui.add_space(pad);
            }
            return;
        }

        ui.spacing_mut().item_spacing.y = 0.0;
        let mut key_counts: HashMap<&str, usize> = HashMap::new();
        for (visible_pos, app_idx) in visible_indices.into_iter().enumerate() {
            if visible_pos > 0 {
                let rect = ui.available_rect_before_wrap();
                ui.painter().hline(
                    rect.left()..=rect.right(),
                    rect.top(),
                    theme::stroke(1.0, theme::ROW_DIVIDER),
                );
            }
            let app = &snapshot.apps[app_idx];
            let occurrence = {
                let count = key_counts.entry(app.key.as_str()).or_insert(0);
                let current = *count;
                *count += 1;
                current
            };
            self.draw_app_row(ui, occurrence, app, snapshot, io);
        }
    }

    fn draw_app_row(
        &mut self,
        ui: &mut Ui,
        occurrence: usize,
        app: &AppRow,
        snapshot: &MixerSnapshot,
        io: &mut FrameIo<'_>,
    ) {
        let route_info = describe_route(app, snapshot);
        let audible = is_app_audible(snapshot, app);
        let sanitized_peak = sanitize_peak(app.peak);
        let name = display_name(&app.name, display_name(&app.key, "未知应用"));
        let mute_id = io.scope_id.with(("mixer-app-mute", &app.key, occurrence));
        let slider_id = io.scope_id.with(("mixer-app-slider", &app.key, occurrence));
        let volume_spec = VolumeControlSpec {
            mute_id,
            slider_id,
            target: DragTarget::App(app.key.clone()),
            mute_target: MuteTarget::App(app.key.clone()),
            name,
            snapshot_level: app.level.min(100),
            muted: app.muted,
        };

        Frame::new()
            .inner_margin(Margin::symmetric(2, 9))
            .show(ui, |ui| {
                let row_w = ui.available_width();
                ui.set_width(row_w);

                if io.mode == RenderMode::Inline && row_w >= WIDE_ROW_WIDTH {
                    let col_gap = 12.0;
                    let route_col_w = (row_w * 0.24).clamp(118.0, 210.0);
                    let vol_col_w = (row_w * 0.36).clamp(188.0, 340.0);
                    let identity_col_w =
                        (row_w - route_col_w - vol_col_w - col_gap * 2.0).max(150.0);
                    let pill_w = measure_route_pill_width(ui, &route_info, route_col_w);
                    let row_min_h = if route_info.mismatch_note.is_some() {
                        42.0
                    } else {
                        AVATAR_SIZE
                    };

                    ui.allocate_ui_with_layout(
                        vec2(row_w, row_min_h),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = col_gap;

                            ui.allocate_ui_with_layout(
                                vec2(identity_col_w, row_min_h),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 10.0;
                                    draw_app_avatar(ui, app, name);
                                    let text_col_w =
                                        (identity_col_w - AVATAR_SIZE - 10.0).max(40.0);
                                    ui.allocate_ui_with_layout(
                                        vec2(text_col_w, row_min_h),
                                        Layout::top_down(Align::Min),
                                        |ui| {
                                            ui.set_width(text_col_w);
                                            ui.spacing_mut().item_spacing.y = 2.0;
                                            if route_info.mismatch_note.is_none() {
                                                ui.add_space(((row_min_h - 22.0) * 0.5).max(0.0));
                                            }
                                            let name_max_w =
                                                (text_col_w - WAVE_WIDTH - 6.0).max(16.0);
                                            ui.allocate_ui_with_layout(
                                                vec2(text_col_w, 22.0),
                                                Layout::left_to_right(Align::Center),
                                                |ui| {
                                                    draw_app_title_and_meter(
                                                        ui,
                                                        name,
                                                        audible,
                                                        sanitized_peak,
                                                        name_max_w,
                                                    );
                                                },
                                            );
                                            if let Some(note) = &route_info.mismatch_note {
                                                draw_mismatch_note(ui, note, text_col_w);
                                            }
                                        },
                                    );
                                },
                            );

                            ui.allocate_ui_with_layout(
                                vec2(vol_col_w, MUTE_BTN_SIZE),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_width(vol_col_w);
                                    self.draw_volume_controls(ui, volume_spec, io);
                                },
                            );

                            ui.allocate_ui_with_layout(
                                vec2(route_col_w, 22.0),
                                Layout::right_to_left(Align::Center),
                                |ui| {
                                    self.draw_app_route_control(
                                        ui,
                                        &app.key,
                                        occurrence,
                                        &route_info,
                                        pill_w,
                                        io,
                                    );
                                },
                            );
                        },
                    );
                    return;
                }

                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;

                    ui.vertical(|ui| {
                        ui.add_space(4.0);
                        draw_app_avatar(ui, app, name);
                    });

                    let right_w = (row_w - AVATAR_SIZE - 10.0).max(120.0);
                    ui.allocate_ui_with_layout(
                        vec2(right_w, 0.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(right_w);
                            ui.spacing_mut().item_spacing.y = 4.0;

                            let pill_cap = (right_w - 64.0).clamp(40.0, 172.0);
                            let max_pill_w = (right_w * 0.46).clamp(40.0, pill_cap);
                            let pill_w = measure_route_pill_width(ui, &route_info, max_pill_w);
                            let name_area_w = (right_w - pill_w - 8.0).max(40.0);
                            let name_max_w = (name_area_w - WAVE_WIDTH - 6.0).max(16.0);

                            ui.allocate_ui_with_layout(
                                vec2(right_w, 22.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    draw_app_title_and_meter(
                                        ui,
                                        name,
                                        audible,
                                        sanitized_peak,
                                        name_max_w,
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        self.draw_app_route_control(
                                            ui,
                                            &app.key,
                                            occurrence,
                                            &route_info,
                                            pill_w,
                                            io,
                                        );
                                    });
                                },
                            );

                            if let Some(note) = &route_info.mismatch_note {
                                draw_mismatch_note(ui, note, right_w);
                            }

                            self.draw_volume_controls(ui, volume_spec, io);
                        },
                    );
                });
            });
    }

    fn draw_app_route_control(
        &mut self,
        ui: &mut Ui,
        app_key: &str,
        occurrence: usize,
        route_info: &RoutePresentation,
        pill_w: f32,
        io: &mut FrameIo<'_>,
    ) {
        let menu_open = matches!(&self.open_menu, Some(OpenMenu::AppRoute(k)) if k == app_key);
        let pill_resp = draw_route_pill(
            ui,
            io.scope_id.with(("mixer-app-route", app_key, occurrence)),
            route_info,
            pill_w,
            menu_open,
        );
        if menu_open {
            self.menu_anchor = Some(pill_resp.rect);
            io.menu_toggle_rect = Some(pill_resp.rect);
            io.menu_anchor_visible = ui.clip_rect().intersects(pill_resp.rect);
        }
        if route_info.interactive && pill_resp.clicked() {
            if menu_open {
                self.close_menu();
            } else {
                self.drag = None;
                self.open_menu = Some(OpenMenu::AppRoute(app_key.to_owned()));
                self.menu_anchor = Some(pill_resp.rect);
                io.just_opened_menu = true;
                io.menu_toggle_rect = Some(pill_resp.rect);
                io.menu_anchor_visible = true;
            }
        }
    }

    fn draw_volume_controls(
        &mut self,
        ui: &mut Ui,
        spec: VolumeControlSpec<'_>,
        io: &mut FrameIo<'_>,
    ) {
        let is_dragging_this = self
            .drag
            .as_ref()
            .is_some_and(|drag| drag.target == spec.target);
        // Keep successive wheel notches cumulative while the MTA is still acknowledging
        // a previous change. Expire optimistic values if the endpoint rejected them.
        let mut local_level = spec.snapshot_level;
        if let Some((target, level, _)) = &self.pending_volume
            && target == &spec.target
        {
            if *level == spec.snapshot_level {
                self.pending_volume = None;
            } else {
                local_level = *level;
            }
        }
        let displayed_level = if is_dragging_this {
            self.drag.as_ref().map_or(spec.snapshot_level, |d| d.level)
        } else {
            local_level
        };

        let row_w = ui.available_width();
        let slider_w = (row_w - MUTE_BTN_SIZE - VOLUME_NUM_WIDTH - 16.0).max(44.0);

        ui.allocate_ui_with_layout(
            vec2(row_w, MUTE_BTN_SIZE),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;

                let mute_tip = if spec.muted {
                    format!("{} · 取消静音", spec.name)
                } else {
                    format!("{} · 静音", spec.name)
                };
                let mute_resp = draw_mute_button(ui, spec.mute_id, spec.muted)
                    .on_hover_text(mute_tip)
                    .on_hover_cursor(CursorIcon::PointingHand);
                if mute_resp.clicked() {
                    self.record_mute_toggle(spec.mute_target, spec.name, spec.muted, io.actions);
                }

                let (slider_rect, _) =
                    ui.allocate_exact_size(vec2(slider_w, SLIDER_HEIGHT), Sense::hover());
                let slider_resp = ui.interact(slider_rect, spec.slider_id, Sense::click_and_drag());
                let thumb_r = 6.5;
                let track_h = 5.0;
                let track_rect = Rect::from_min_max(
                    pos2(
                        slider_rect.left() + thumb_r,
                        slider_rect.center().y - track_h * 0.5,
                    ),
                    pos2(
                        (slider_rect.right() - thumb_r).max(slider_rect.left() + thumb_r + 1.0),
                        slider_rect.center().y + track_h * 0.5,
                    ),
                );
                io.slider_rects.push(slider_rect);

                let allow_slider_input = self.open_menu.is_none();
                let mut committed_level: Option<u8> = None;

                if allow_slider_input {
                    let pointer_level = |pos: Pos2| pos_to_level(pos.x, track_rect);

                    let pressed_on = slider_resp.drag_started_by(PointerButton::Primary)
                        || (slider_resp.is_pointer_button_down_on() && !is_dragging_this);
                    if pressed_on {
                        slider_resp.request_focus();
                        let next = slider_resp
                            .interact_pointer_pos()
                            .map_or(displayed_level, pointer_level);
                        self.drag = Some(ActiveDrag {
                            target: spec.target.clone(),
                            level: next,
                            start_level: spec.snapshot_level,
                            last_sent: None,
                        });
                    } else if is_dragging_this
                        && (slider_resp.dragged() || slider_resp.is_pointer_button_down_on())
                        && let Some(pos) = slider_resp.interact_pointer_pos()
                        && let Some(drag) = &mut self.drag
                    {
                        drag.level = pointer_level(pos);
                    }

                    let released = slider_resp.drag_stopped() || slider_resp.clicked();
                    if released {
                        slider_resp.request_focus();
                        let previous_drag = self
                            .drag
                            .as_ref()
                            .is_some_and(|drag| drag.target == spec.target)
                            .then(|| self.drag.take())
                            .flatten();
                        let final_level = slider_resp
                            .interact_pointer_pos()
                            .map(pointer_level)
                            .or_else(|| previous_drag.as_ref().map(|d| d.level))
                            .unwrap_or(spec.snapshot_level);
                        let changed = match previous_drag {
                            Some(drag) => {
                                final_level != spec.snapshot_level
                                    || final_level != drag.start_level
                            }
                            None => final_level != spec.snapshot_level,
                        };
                        if changed {
                            committed_level = Some(final_level);
                        }
                    } else if is_dragging_this
                        && !slider_resp.dragged()
                        && !slider_resp.is_pointer_button_down_on()
                        && !ui.ctx().input(|input| input.pointer.primary_down())
                        && let Some(drag) = self.drag.take()
                        && (drag.level != spec.snapshot_level || drag.level != drag.start_level)
                    {
                        committed_level = Some(drag.level);
                    }

                    let still_dragging = self
                        .drag
                        .as_ref()
                        .is_some_and(|drag| drag.target == spec.target);
                    if still_dragging && let Some(drag) = &mut self.drag {
                        let now = Instant::now();
                        if drag.last_sent.map_or(drag.start_level, |s| s.0) != drag.level {
                            let remaining = drag
                                .last_sent
                                .map(|(_, t)| {
                                    Duration::from_millis(16).saturating_sub(now.duration_since(t))
                                })
                                .unwrap_or_default();
                            if remaining.is_zero() {
                                committed_level = Some(drag.level);
                                drag.last_sent = Some((drag.level, now));
                            } else {
                                ui.ctx().request_repaint_after(remaining);
                            }
                        }
                    }
                    let accept_wheel = match io.mode {
                        RenderMode::Popup => slider_resp.hovered(),
                        RenderMode::Inline => slider_resp.hovered() && slider_resp.has_focus(),
                    };
                    if !still_dragging && accept_wheel {
                        let notches = ui.ctx().input(|input| wheel_steps(&input.events));
                        if notches != 0 {
                            let next = step_volume(local_level, notches);
                            if next != local_level {
                                committed_level = Some(next);
                            }
                        }
                        if notches != 0
                            || ui.ctx().input(|input| {
                                input.smooth_scroll_delta != Vec2::ZERO
                                    || input.raw_scroll_delta != Vec2::ZERO
                            })
                        {
                            ui.ctx().input_mut(|input| {
                                input.smooth_scroll_delta = Vec2::ZERO;
                                input.raw_scroll_delta = Vec2::ZERO;
                            });
                        }
                    }

                    if !still_dragging && slider_resp.has_focus() {
                        let key_next = ui.ctx().input_mut(|input| {
                            if input.consume_key(Modifiers::NONE, Key::ArrowRight)
                                || input.consume_key(Modifiers::NONE, Key::ArrowUp)
                            {
                                Some(step_volume_by(local_level, KEY_STEP))
                            } else if input.consume_key(Modifiers::NONE, Key::ArrowLeft)
                                || input.consume_key(Modifiers::NONE, Key::ArrowDown)
                            {
                                Some(step_volume_by(local_level, -KEY_STEP))
                            } else if input.consume_key(Modifiers::NONE, Key::Home) {
                                Some(0)
                            } else if input.consume_key(Modifiers::NONE, Key::End) {
                                Some(100)
                            } else {
                                None
                            }
                        });
                        if let Some(next) = key_next
                            && next != local_level
                        {
                            committed_level = Some(next);
                        }
                    }
                }

                if let Some(level) = committed_level {
                    let grace = Duration::from_millis(220);
                    self.pending_volume =
                        Some((spec.target.clone(), level, Instant::now() + grace));
                    ui.ctx().request_repaint_after(grace);
                    match &spec.target {
                        DragTarget::Device(id) => io.actions.push(MixerAction::DeviceVolume {
                            id: id.clone(),
                            level,
                        }),
                        DragTarget::App(key) => io.actions.push(MixerAction::AppVolume {
                            key: key.clone(),
                            level,
                        }),
                    }
                }

                let dragging_now = self
                    .drag
                    .as_ref()
                    .is_some_and(|drag| drag.target == spec.target);
                let shown_level = self
                    .drag
                    .as_ref()
                    .filter(|drag| drag.target == spec.target)
                    .map_or(committed_level.unwrap_or(displayed_level), |drag| {
                        drag.level
                    });

                let slider_resp = slider_resp.on_hover_cursor(if dragging_now {
                    CursorIcon::Grabbing
                } else {
                    CursorIcon::PointingHand
                });
                paint_volume_slider(
                    ui,
                    slider_rect,
                    track_rect,
                    thumb_r,
                    shown_level,
                    spec.muted,
                    dragging_now,
                    &slider_resp,
                );

                let num_color = if spec.muted {
                    theme::TEXT_MUTED
                } else {
                    theme::TEXT
                };
                let num_galley = ui.painter().layout_no_wrap(
                    format!("{shown_level}"),
                    theme::bold(ui.ctx(), 13.5),
                    num_color,
                );
                let (num_rect, _) =
                    ui.allocate_exact_size(vec2(VOLUME_NUM_WIDTH, MUTE_BTN_SIZE), Sense::hover());
                ui.painter().galley(
                    pos2(
                        num_rect.right() - num_galley.size().x,
                        num_rect.center().y - num_galley.size().y * 0.5,
                    ),
                    num_galley,
                    num_color,
                );
            },
        );
    }

    fn draw_mute_undo_row(&mut self, ui: &mut Ui, actions: &mut Vec<MixerAction>) -> bool {
        let Some(undo) = self.last_mute.clone() else {
            return false;
        };
        let width = ui.available_width();
        let msg = format!("已静音「{}」", undo.name);
        let undo_w = 48.0;
        let text_w = (width - undo_w - 8.0).max(40.0);
        let galley = truncate_galley(
            ui,
            &msg,
            FontId::proportional(12.0),
            theme::TEXT_MUTED,
            text_w,
        );
        let (rect, resp) = ui.allocate_exact_size(vec2(text_w, 22.0), Sense::hover());
        ui.painter().galley(
            pos2(rect.left(), rect.center().y - galley.size().y * 0.5),
            galley,
            theme::TEXT_MUTED,
        );
        resp.on_hover_text(msg);

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let btn = draw_text_action(ui, "撤回");
            if btn.clicked() {
                match undo.target {
                    MuteTarget::Device(id) => {
                        actions.push(MixerAction::DeviceMute { id });
                    }
                    MuteTarget::App(key) => {
                        actions.push(MixerAction::AppMute { key });
                    }
                }
                self.last_mute = None;
            }
        });
        true
    }

    fn draw_footer(&mut self, ui: &mut Ui, actions: &mut Vec<MixerAction>) {
        let width = ui.available_width();
        ui.allocate_ui_with_layout(
            vec2(width, 24.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                if !self.draw_mute_undo_row(ui, actions) {
                    let hint = "绿条表示音频活动，图钉表示已固定输出";
                    let galley = truncate_galley(
                        ui,
                        hint,
                        FontId::proportional(12.0),
                        theme::TEXT_MUTED,
                        width,
                    );
                    let (rect, _) = ui.allocate_exact_size(vec2(width, 22.0), Sense::hover());
                    ui.painter().galley(
                        pos2(rect.left(), rect.center().y - galley.size().y * 0.5),
                        galley,
                        theme::TEXT_MUTED,
                    );
                }
            },
        );
    }

    fn draw_open_menu(&mut self, ctx: &Context, snapshot: &MixerSnapshot, io: &mut FrameIo<'_>) {
        let Some(menu) = self.open_menu.clone() else {
            return;
        };
        let mode = io.mode;
        let scope_id = io.scope_id;
        let just_opened = io.just_opened_menu;
        let toggle_rect = io.menu_toggle_rect;
        let screen = ctx.screen_rect();
        let max_menu_w = match mode {
            RenderMode::Popup => 260.0,
            RenderMode::Inline => 300.0,
        };
        let menu_w = (screen.width() - 16.0).clamp(160.0, max_menu_w);
        let anchor = self.menu_anchor.unwrap_or_else(|| {
            Rect::from_min_size(pos2(screen.left() + 16.0, screen.top() + 80.0), Vec2::ZERO)
        });

        let item_count = match &menu {
            OpenMenu::DefaultDevice => snapshot.outputs.len(),
            OpenMenu::AppRoute(_) => snapshot.outputs.len() + 1,
        };
        let extra_h = match &menu {
            OpenMenu::DefaultDevice => 0.0,
            OpenMenu::AppRoute(key) => {
                snapshot
                    .apps
                    .iter()
                    .find(|a| a.key == *key)
                    .map_or(0.0, |app| {
                        let info = describe_route(app, snapshot);
                        if info.mismatch_note.is_some() || matches!(app.route, Route::Unknown) {
                            40.0
                        } else {
                            0.0
                        }
                    })
            }
        };
        let est_h =
            (68.0 + extra_h + item_count as f32 * 32.0).min((screen.height() - 16.0).max(120.0));
        let preferred_x = match &menu {
            OpenMenu::DefaultDevice => anchor.left(),
            OpenMenu::AppRoute(_) => anchor.right() - menu_w,
        };
        let max_x = (screen.right() - 8.0 - menu_w).max(screen.left() + 8.0);
        let x = preferred_x.clamp(screen.left() + 8.0, max_x);

        let below_y = (anchor.bottom() + 4.0).max(screen.top() + 8.0);
        let max_y = (screen.bottom() - 8.0 - est_h).max(screen.top() + 8.0);
        let y = if below_y + est_h <= screen.bottom() - 8.0 {
            below_y
        } else {
            (anchor.top() - est_h - 4.0).clamp(screen.top() + 8.0, max_y)
        };

        let mut close_after = false;
        let area_resp = Area::new(scope_id.with("mixer-popup-menu"))
            .order(Order::Foreground)
            .fixed_pos(pos2(x, y))
            .movable(false)
            .constrain(true)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(theme::BG)
                    .stroke(theme::stroke(1.0, theme::CARD_HOVER_BORDER))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(8))
                    .shadow(Shadow {
                        offset: [0, 6],
                        blur: 20,
                        spread: 0,
                        color: Color32::from_black_alpha(32),
                    })
                    .show(ui, |ui| {
                        let inner_w = (menu_w - 16.0).max(120.0);
                        ui.set_width(inner_w);
                        ui.spacing_mut().item_spacing.y = 3.0;

                        match &menu {
                            OpenMenu::DefaultDevice => {
                                draw_menu_title(ui, "更换系统默认输出", inner_w);
                                let list_max_h = (screen.height() - 120.0).max(80.0);
                                ScrollArea::vertical()
                                    .id_salt(scope_id.with("dev-menu-scroll"))
                                    .max_height(list_max_h)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        ui.set_width(inner_w);
                                        for output in &snapshot.outputs {
                                            let chosen = snapshot.default_id.as_deref()
                                                == Some(output.id.as_str());
                                            let label = display_name(&output.name, "未命名设备");
                                            if draw_menu_item(
                                                ui,
                                                IconKind::Speaker,
                                                label,
                                                chosen,
                                                inner_w,
                                            )
                                            .clicked()
                                            {
                                                if !chosen {
                                                    io.actions.push(MixerAction::DefaultDevice(
                                                        output.id.clone(),
                                                    ));
                                                }
                                                close_after = true;
                                            }
                                        }
                                    });
                                draw_menu_footer(ui, "跟随系统的应用会一起切换。", inner_w);
                            }
                            OpenMenu::AppRoute(key) => {
                                let Some(app) = snapshot.apps.iter().find(|a| a.key == *key) else {
                                    close_after = true;
                                    return;
                                };
                                let app_name =
                                    display_name(&app.name, display_name(&app.key, "此应用"));
                                draw_menu_title(ui, &format!("{app_name} 的输出"), inner_w);

                                let info = describe_route(app, snapshot);
                                if let Some(note) = &info.mismatch_note {
                                    draw_menu_banner(
                                        ui,
                                        note,
                                        theme::WARNING,
                                        theme::WARNING_BG,
                                        inner_w,
                                    );
                                } else if matches!(app.route, Route::Unknown) {
                                    draw_menu_banner(
                                        ui,
                                        "当前路由偏好未知，未按跟随系统处理。",
                                        theme::TEXT_MUTED,
                                        theme::CARD,
                                        inner_w,
                                    );
                                }

                                let follow_chosen = matches!(app.route, Route::Follow);
                                let follow_label = match default_output(snapshot) {
                                    Some(def) => format!(
                                        "跟随系统（{}）",
                                        display_name(&def.name, "默认")
                                    ),
                                    None => "跟随系统".to_owned(),
                                };
                                let list_max_h = (screen.height() - 150.0).max(80.0);
                                ScrollArea::vertical()
                                    .id_salt(scope_id.with("route-menu-scroll"))
                                    .max_height(list_max_h)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        ui.set_width(inner_w);
                                        if draw_menu_item(
                                            ui,
                                            IconKind::Refresh,
                                            &follow_label,
                                            follow_chosen,
                                            inner_w,
                                        )
                                        .clicked()
                                        {
                                            let already_synced = follow_chosen
                                                && info.mismatch_note.is_none();
                                            if !already_synced {
                                                io.actions.push(MixerAction::Route {
                                                    key: app.key.clone(),
                                                    target: None,
                                                });
                                            }
                                            close_after = true;
                                        }

                                        for output in &snapshot.outputs {
                                            let chosen = matches!(
                                                &app.route,
                                                Route::Fixed(id) if id == &output.id
                                            );
                                            let is_def = snapshot.default_id.as_deref()
                                                == Some(output.id.as_str());
                                            let base = display_name(&output.name, "未命名设备");
                                            let label = if is_def {
                                                format!("{base} · 默认")
                                            } else {
                                                base.to_owned()
                                            };
                                            if draw_menu_item(
                                                ui,
                                                IconKind::Speaker,
                                                &label,
                                                chosen,
                                                inner_w,
                                            )
                                            .clicked()
                                            {
                                                let already_synced =
                                                    chosen && app.output_id == output.id;
                                                if !already_synced {
                                                    io.actions.push(MixerAction::Route {
                                                        key: app.key.clone(),
                                                        target: Some(output.id.clone()),
                                                    });
                                                }
                                                close_after = true;
                                            }
                                        }

                                        if let Route::Fixed(fixed_id) = &app.route
                                            && !snapshot
                                                .outputs
                                                .iter()
                                                .any(|out| out.id == *fixed_id)
                                        {
                                            draw_menu_banner(
                                                ui,
                                                "当前期望固定设备已离线，可改选在线设备或恢复跟随。",
                                                theme::WARNING,
                                                theme::WARNING_BG,
                                                inner_w,
                                            );
                                        }
                                    });

                                draw_menu_footer(ui, "指定设备后，该应用会记住输出选择。", inner_w);
                            }
                        }
                    });
            });

        if close_after {
            self.close_menu();
            return;
        }

        if !just_opened {
            let menu_rect = area_resp.response.rect;
            let clicked_outside = ctx.input(|input| {
                input.pointer.any_pressed()
                    && input
                        .pointer
                        .press_origin()
                        .or_else(|| input.pointer.interact_pos())
                        .is_some_and(|pos| {
                            !menu_rect.contains(pos)
                                && toggle_rect.is_none_or(|btn| !btn.contains(pos))
                        })
            });
            if clicked_outside {
                self.close_menu();
            }
        }
    }
}

fn default_output(snapshot: &MixerSnapshot) -> Option<&Output> {
    let id = snapshot.default_id.as_deref()?;
    snapshot.outputs.iter().find(|out| out.id == id)
}

fn find_output<'a>(snapshot: &'a MixerSnapshot, id: &str) -> Option<&'a Output> {
    snapshot.outputs.iter().find(|out| out.id == id)
}

fn output_label<'a>(snapshot: &'a MixerSnapshot, id: &str) -> &'a str {
    if id.is_empty() {
        return "未知设备";
    }
    find_output(snapshot, id).map_or("离线设备", |out| display_name(&out.name, "未命名设备"))
}

fn display_name<'a>(raw: &'a str, fallback: &'a str) -> &'a str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        fallback
    } else {
        trimmed
    }
}

fn sanitize_peak(peak: f32) -> f32 {
    if peak.is_finite() {
        peak.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn count_audible_apps(snapshot: &MixerSnapshot) -> usize {
    snapshot
        .apps
        .iter()
        .filter(|app| is_app_audible(snapshot, app))
        .count()
}

fn is_app_audible(snapshot: &MixerSnapshot, app: &AppRow) -> bool {
    if app.muted || app.level == 0 || sanitize_peak(app.peak) <= ACTIVE_PEAK_THRESHOLD {
        return false;
    }
    if let Some(output) = find_output(snapshot, &app.output_id) {
        return !output.muted && output.level > 0;
    }
    true
}

fn is_system_sound(app: &AppRow) -> bool {
    app.key.eq_ignore_ascii_case("system")
        || app.key.eq_ignore_ascii_case("system_sounds")
        || app.name.trim() == "系统声音"
        || app.name.trim().eq_ignore_ascii_case("system sounds")
}

fn describe_route(app: &AppRow, snapshot: &MixerSnapshot) -> RoutePresentation {
    let actual_name = output_label(snapshot, &app.output_id);
    let has_outputs = !snapshot.outputs.is_empty();
    match &app.route {
        Route::Unavailable => {
            let shown = if app.output_id.is_empty() {
                "系统默认"
            } else {
                actual_name
            };
            RoutePresentation {
                visual: RouteVisual::Unavailable,
                pill_text: shown.to_owned(),
                tooltip: format!("实际输出：{shown}\n此条目不支持单独指定输出设备"),
                mismatch_note: None,
                interactive: false,
            }
        }
        Route::Follow => {
            let expected_id = snapshot.default_id.as_deref();
            let mismatch = expected_id
                .is_some_and(|def_id| !app.output_id.is_empty() && app.output_id != def_id);
            if mismatch {
                let def_name = expected_id.map_or("系统默认", |id| output_label(snapshot, id));
                let note = format!("实际：{actual_name} · 偏好：跟随系统（{def_name}）");
                RoutePresentation {
                    visual: RouteVisual::Mismatch,
                    pill_text: format!("实际 · {actual_name}"),
                    tooltip: format!(
                        "实际输出与偏好不一致\n当前实际输出：{actual_name}\n输出偏好：跟随系统（{def_name}）\n点击重新指定或恢复跟随"
                    ),
                    mismatch_note: Some(note),
                    interactive: has_outputs,
                }
            } else {
                let shown = if app.output_id.is_empty() {
                    expected_id.map_or("系统默认", |id| output_label(snapshot, id))
                } else {
                    actual_name
                };
                RoutePresentation {
                    visual: RouteVisual::Follow,
                    pill_text: format!("跟随 · {shown}"),
                    tooltip: format!("输出偏好：跟随系统\n当前实际输出：{shown}\n点击切换输出设备"),
                    mismatch_note: None,
                    interactive: has_outputs,
                }
            }
        }
        Route::Fixed(target_id) => {
            let target_name = output_label(snapshot, target_id);
            let mismatch = !app.output_id.is_empty() && app.output_id != *target_id;
            if mismatch {
                let note = format!("实际：{actual_name} · 期望固定：{target_name}");
                RoutePresentation {
                    visual: RouteVisual::Mismatch,
                    pill_text: format!("实际 · {actual_name}"),
                    tooltip: format!(
                        "实际输出与期望不一致\n当前实际输出：{actual_name}\n期望固定输出：{target_name}\n点击切换设备或恢复跟随系统"
                    ),
                    mismatch_note: Some(note),
                    interactive: has_outputs,
                }
            } else {
                RoutePresentation {
                    visual: RouteVisual::Fixed,
                    pill_text: target_name.to_owned(),
                    tooltip: format!(
                        "已固定输出：{target_name}\n当前实际输出：{actual_name}\n点击切换设备或恢复跟随系统"
                    ),
                    mismatch_note: None,
                    interactive: has_outputs,
                }
            }
        }
        Route::Unknown => RoutePresentation {
            visual: RouteVisual::Unknown,
            pill_text: format!("{actual_name} · 未知"),
            tooltip: format!(
                "当前实际输出：{actual_name}\n输出偏好：未知（未视为跟随系统）\n点击指定输出设备或设为跟随系统"
            ),
            mismatch_note: None,
            interactive: has_outputs,
        },
    }
}

fn wheel_steps(events: &[Event]) -> i32 {
    let mut total_notches = 0.0_f32;
    for event in events {
        if let Event::MouseWheel { unit, delta, .. } = event {
            let y = delta.y;
            if !y.is_finite() || y == 0.0 {
                continue;
            }
            let notches = match unit {
                MouseWheelUnit::Line => {
                    let count = (y.abs() / 3.0).round().max(1.0);
                    y.signum() * count
                }
                MouseWheelUnit::Point => {
                    let count = (y.abs() / 60.0).round().max(1.0);
                    y.signum() * count
                }
                MouseWheelUnit::Page => y.signum() * y.abs().round().max(1.0),
            };
            total_notches += notches;
        }
    }
    total_notches.round() as i32
}

fn step_volume(level: u8, notches: i32) -> u8 {
    step_volume_by(level, notches.saturating_mul(WHEEL_STEP))
}

fn step_volume_by(level: u8, delta: i32) -> u8 {
    let current = i32::from(level.min(100));
    (current + delta).clamp(0, 100) as u8
}

fn pos_to_level(x: f32, track: Rect) -> u8 {
    let span = track.width().max(1.0);
    let t = ((x - track.left()) / span).clamp(0.0, 1.0);
    (t * 100.0).round() as u8
}

fn avatar_colors(seed: &str) -> (Color32, Color32) {
    let mut hash: u32 = 2_166_136_261;
    for byte in seed.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    AVATAR_PALETTE[(hash as usize) % AVATAR_PALETTE.len()]
}

fn avatar_initial(name: &str) -> String {
    let ch = name.chars().find(|ch| !ch.is_whitespace()).unwrap_or('音');
    if ch.is_ascii_alphabetic() {
        ch.to_ascii_uppercase().to_string()
    } else {
        ch.to_string()
    }
}

fn truncate_galley(
    ui: &Ui,
    text: &str,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = TextWrapping::truncate_at_width(max_width.max(1.0));
    ui.fonts(|fonts| fonts.layout_job(job))
}

fn draw_audible_badge(ui: &mut Ui, audible_count: usize) {
    let tag_color = if audible_count > 0 {
        theme::ACCENT
    } else {
        theme::TEXT_MUTED
    };
    let dot_color = if audible_count > 0 {
        LIVE_GREEN
    } else {
        theme::CONTROL_HOVER_BORDER
    };
    let tag_text = format!("{audible_count} 个正在出声");
    let galley = ui
        .painter()
        .layout_no_wrap(tag_text, theme::bold(ui.ctx(), 12.0), tag_color);
    let tag_size = vec2(6.0 + 6.0 + galley.size().x, galley.size().y.max(16.0));
    let (tag_rect, _) = ui.allocate_exact_size(tag_size, Sense::hover());
    ui.painter().circle_filled(
        pos2(tag_rect.left() + 3.0, tag_rect.center().y),
        3.0,
        dot_color,
    );
    ui.painter().galley(
        pos2(
            tag_rect.left() + 12.0,
            tag_rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        tag_color,
    );
}

fn draw_app_title_and_meter(
    ui: &mut Ui,
    name: &str,
    audible: bool,
    sanitized_peak: f32,
    name_max_w: f32,
) {
    ui.spacing_mut().item_spacing.x = 0.0;
    let name_galley = truncate_galley(
        ui,
        name,
        theme::bold(ui.ctx(), 13.5),
        theme::TEXT,
        name_max_w,
    );
    let name_w = name_galley.size().x;
    let (name_rect, name_resp) = ui.allocate_exact_size(vec2(name_w, 22.0), Sense::hover());
    ui.painter().galley(
        pos2(
            name_rect.left(),
            name_rect.center().y - name_galley.size().y * 0.5,
        ),
        name_galley,
        theme::TEXT,
    );
    name_resp.on_hover_text(name);

    ui.add_space(6.0);
    draw_activity_meter(ui, audible, sanitized_peak);
}

fn draw_mismatch_note(ui: &mut Ui, note: &str, width: f32) {
    let galley = truncate_galley(ui, note, FontId::proportional(11.5), theme::WARNING, width);
    let (rect, resp) =
        ui.allocate_exact_size(vec2(width, galley.size().y.max(14.0)), Sense::hover());
    ui.painter().galley(rect.left_top(), galley, theme::WARNING);
    resp.on_hover_text(note);
}

fn draw_header(ui: &mut Ui, audible_count: usize) -> bool {
    let mut close_clicked = false;
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        vec2(width, 28.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
            theme::draw_icon(ui.painter(), icon_rect, IconKind::Sliders, theme::ACCENT);
            ui.add(egui::Label::new(theme::strong(ui, "应用混音", 17.5)).selectable(false));

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;

                let close_btn = draw_close_button(ui)
                    .on_hover_text("关闭")
                    .on_hover_cursor(CursorIcon::PointingHand);
                if close_btn.clicked() {
                    close_clicked = true;
                }

                draw_audible_badge(ui, audible_count);
            });
        },
    );
    close_clicked
}

fn draw_notice(ui: &mut Ui, text: &str) {
    Frame::new()
        .fill(theme::WARNING_BG)
        .stroke(theme::stroke(1.0, Color32::from_rgb(0xeb, 0xd0, 0x92)))
        .corner_radius(CornerRadius::same(theme::CONTROL_RADIUS))
        .inner_margin(Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                theme::icon(ui, IconKind::Warning, theme::WARNING);
                ui.add(
                    egui::Label::new(RichText::new(text).size(12.0).color(theme::WARNING))
                        .wrap()
                        .selectable(false),
                );
            });
        });
}

fn draw_device_selector(ui: &mut Ui, id: Id, name: &str, max_width: f32, open: bool) -> Response {
    let icon_w = 15.0;
    let chevron_w = 12.0;
    let pad_x = 6.0;
    let inner_gaps = 12.0;
    let text_max_w = (max_width - pad_x * 2.0 - icon_w - chevron_w - inner_gaps).max(24.0);
    let color = if open { theme::ACCENT } else { theme::TEXT };
    let galley = truncate_galley(ui, name, theme::bold(ui.ctx(), 14.0), color, text_max_w);
    let width = (pad_x * 2.0 + icon_w + chevron_w + inner_gaps + galley.size().x).min(max_width);
    let (rect, _) = ui.allocate_exact_size(vec2(width, 26.0), Sense::hover());
    let resp = ui
        .interact(rect, id, Sense::click())
        .on_hover_text(name)
        .on_hover_cursor(CursorIcon::PointingHand);
    let hot = resp.hovered();

    if ui.is_rect_visible(rect) {
        let fill = if open || hot {
            theme::ACCENT_SOFT
        } else {
            Color32::TRANSPARENT
        };
        let fg = if open || hot {
            theme::ACCENT
        } else {
            theme::TEXT
        };
        ui.painter().rect_filled(rect, CornerRadius::same(7), fill);
        let speaker_rect = Rect::from_center_size(
            pos2(rect.left() + pad_x + icon_w * 0.5, rect.center().y),
            Vec2::splat(icon_w),
        );
        theme::draw_icon(ui.painter(), speaker_rect, IconKind::Speaker, fg);
        let text_x = rect.left() + pad_x + icon_w + 6.0;
        let galley = if fg == color {
            galley
        } else {
            truncate_galley(ui, name, theme::bold(ui.ctx(), 14.0), fg, text_max_w)
        };
        ui.painter().galley(
            pos2(text_x, rect.center().y - galley.size().y * 0.5),
            galley,
            fg,
        );
        let chevron_rect = Rect::from_center_size(
            pos2(rect.right() - pad_x - chevron_w * 0.5, rect.center().y),
            Vec2::splat(chevron_w),
        );
        theme::draw_icon(ui.painter(), chevron_rect, IconKind::ChevronDown, fg);
    }
    resp
}

fn draw_filter_tab(ui: &mut Ui, label: &str, selected: bool) -> Response {
    let font = if selected {
        theme::bold(ui.ctx(), 12.0)
    } else {
        FontId::proportional(12.0)
    };
    let fg = if selected {
        theme::ACCENT
    } else {
        theme::TEXT_MUTED
    };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, fg);
    let size = vec2(galley.size().x + 18.0, 22.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        let (fill, border) = if selected {
            (theme::BG, theme::CARD_BORDER)
        } else if resp.hovered() {
            (theme::SURFACE_MID, Color32::TRANSPARENT)
        } else {
            (Color32::TRANSPARENT, Color32::TRANSPARENT)
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(6),
            fill,
            theme::stroke(1.0, border),
            StrokeKind::Inside,
        );
        ui.painter().galley(
            pos2(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            fg,
        );
    }
    resp
}

fn draw_app_avatar(ui: &mut Ui, app: &AppRow, name: &str) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(AVATAR_SIZE), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    if is_system_sound(app) {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(9), SYSTEM_BG);
        draw_bell_icon(ui.painter(), rect.shrink(8.0), SYSTEM_FG);
    } else {
        let (bg, fg) = avatar_colors(if app.key.is_empty() { name } else { &app.key });
        ui.painter().rect_filled(rect, CornerRadius::same(9), bg);
        let initial = avatar_initial(name);
        let galley = ui
            .painter()
            .layout_no_wrap(initial, theme::bold(ui.ctx(), 15.0), fg);
        ui.painter().galley(
            pos2(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            fg,
        );
    }
}

fn draw_activity_meter(ui: &mut Ui, audible: bool, peak: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(WAVE_WIDTH, 14.0), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    const WEIGHTS: [f32; 5] = [0.45, 0.92, 0.68, 1.0, 0.56];
    let bar_w = 2.0;
    let gap = 2.0;
    let color = if audible {
        LIVE_GREEN
    } else {
        Color32::from_rgba_unmultiplied(
            theme::TEXT_FAINT.r(),
            theme::TEXT_FAINT.g(),
            theme::TEXT_FAINT.b(),
            68,
        )
    };
    let boosted = peak.sqrt();
    for (i, weight) in WEIGHTS.iter().enumerate() {
        let h = if audible {
            (3.0 + 11.0 * boosted * weight).clamp(3.0, 14.0)
        } else {
            3.0
        };
        let x = rect.left() + i as f32 * (bar_w + gap);
        let bar = Rect::from_min_size(pos2(x, rect.center().y - h * 0.5), vec2(bar_w, h));
        ui.painter().rect_filled(bar, CornerRadius::same(1), color);
    }
}

fn measure_route_pill_width(ui: &Ui, info: &RoutePresentation, max_width: f32) -> f32 {
    let font = if matches!(info.visual, RouteVisual::Fixed | RouteVisual::Mismatch) {
        theme::bold(ui.ctx(), 11.5)
    } else {
        FontId::proportional(11.5)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(info.pill_text.clone(), font, theme::TEXT_MUTED);
    let leading = match info.visual {
        RouteVisual::Fixed | RouteVisual::Mismatch => 14.0,
        RouteVisual::Follow | RouteVisual::Unknown | RouteVisual::Unavailable => 0.0,
    };
    let trailing = if info.interactive { 13.0 } else { 0.0 };
    (12.0 + leading + galley.size().x + trailing).min(max_width)
}

fn draw_route_pill(
    ui: &mut Ui,
    id: Id,
    info: &RoutePresentation,
    width: f32,
    open: bool,
) -> Response {
    let sense = if info.interactive {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, _) = ui.allocate_exact_size(vec2(width, 22.0), Sense::hover());
    let mut resp = ui.interact(rect, id, sense).on_hover_text(&info.tooltip);
    if info.interactive {
        resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    }

    if ui.is_rect_visible(rect) {
        let hot = info.interactive && resp.hovered();
        let (fill, border, fg) = match info.visual {
            RouteVisual::Fixed => (
                if hot || open {
                    theme::lerp_color(theme::ACCENT_SOFT, theme::ACCENT, 0.08)
                } else {
                    theme::ACCENT_SOFT
                },
                if open {
                    theme::ACCENT_BORDER
                } else {
                    Color32::TRANSPARENT
                },
                theme::ACCENT,
            ),
            RouteVisual::Mismatch => (
                theme::WARNING_BG,
                Color32::from_rgb(0xeb, 0xd0, 0x92),
                theme::WARNING,
            ),
            RouteVisual::Follow => (
                if open || hot {
                    theme::ACCENT_SOFT
                } else {
                    Color32::TRANSPARENT
                },
                Color32::TRANSPARENT,
                if open || hot {
                    theme::ACCENT
                } else {
                    theme::TEXT_MUTED
                },
            ),
            RouteVisual::Unknown => (
                if open || hot {
                    theme::SURFACE_MID
                } else {
                    theme::CARD
                },
                theme::CARD_BORDER,
                theme::TEXT_MUTED,
            ),
            RouteVisual::Unavailable => (
                Color32::TRANSPARENT,
                Color32::TRANSPARENT,
                theme::TEXT_FAINT,
            ),
        };

        ui.painter().rect(
            rect,
            CornerRadius::same(6),
            fill,
            theme::stroke(1.0, border),
            StrokeKind::Inside,
        );

        let mut left = rect.left() + 6.0;
        let right_pad = if info.interactive { 18.0 } else { 6.0 };
        match info.visual {
            RouteVisual::Fixed => {
                let pin_rect =
                    Rect::from_center_size(pos2(left + 5.5, rect.center().y), Vec2::splat(11.0));
                theme::draw_icon(ui.painter(), pin_rect, IconKind::Pin, fg);
                left += 14.0;
            }
            RouteVisual::Mismatch => {
                let warn_rect =
                    Rect::from_center_size(pos2(left + 5.5, rect.center().y), Vec2::splat(11.0));
                theme::draw_icon(ui.painter(), warn_rect, IconKind::Warning, fg);
                left += 14.0;
            }
            RouteVisual::Follow | RouteVisual::Unknown | RouteVisual::Unavailable => {}
        }

        let text_w = (rect.right() - right_pad - left).max(10.0);
        let font = if matches!(info.visual, RouteVisual::Fixed | RouteVisual::Mismatch) {
            theme::bold(ui.ctx(), 11.5)
        } else {
            FontId::proportional(11.5)
        };
        let galley = truncate_galley(ui, &info.pill_text, font, fg, text_w);
        ui.painter().galley(
            pos2(left, rect.center().y - galley.size().y * 0.5),
            galley,
            fg,
        );

        if info.interactive {
            let chev_rect = Rect::from_center_size(
                pos2(rect.right() - 10.0, rect.center().y),
                Vec2::splat(10.5),
            );
            theme::draw_icon(ui.painter(), chev_rect, IconKind::ChevronDown, fg);
        }
    }

    resp
}

fn draw_mute_button(ui: &mut Ui, id: Id, muted: bool) -> Response {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(MUTE_BTN_SIZE), Sense::hover());
    let resp = ui.interact(rect, id, Sense::click());
    if ui.is_rect_visible(rect) {
        let (fill, fg) = if muted {
            (
                if resp.hovered() {
                    theme::lerp_color(MUTE_BG, MUTE_FG, 0.08)
                } else {
                    MUTE_BG
                },
                MUTE_FG,
            )
        } else if resp.hovered() {
            (theme::ACCENT_SOFT, theme::ACCENT)
        } else {
            (Color32::TRANSPARENT, theme::TEXT_MUTED)
        };
        ui.painter().rect_filled(rect, CornerRadius::same(7), fill);
        let icon_rect = rect.shrink(5.5);
        if muted {
            draw_muted_speaker_icon(ui.painter(), icon_rect, fg);
        } else {
            theme::draw_icon(ui.painter(), icon_rect, IconKind::Speaker, fg);
        }
    }
    resp
}

#[allow(clippy::too_many_arguments)]
fn paint_volume_slider(
    ui: &Ui,
    rect: Rect,
    track_rect: Rect,
    thumb_r: f32,
    level: u8,
    muted: bool,
    dragging: bool,
    resp: &Response,
) {
    if !ui.is_rect_visible(rect) {
        return;
    }
    let t = f32::from(level.min(100)) / 100.0;
    let thumb_x = egui::lerp(track_rect.left()..=track_rect.right(), t);
    let active_color = if muted {
        SLIDER_MUTED
    } else if dragging || resp.hovered() {
        theme::ACCENT_HOVER
    } else {
        theme::ACCENT
    };

    let track_radius = CornerRadius::same(3);
    ui.painter()
        .rect_filled(track_rect, track_radius, SLIDER_TRACK);

    let filled_rect = Rect::from_min_max(
        track_rect.min,
        pos2(thumb_x.max(track_rect.left()), track_rect.max.y),
    );
    if filled_rect.width() > 0.5 {
        ui.painter()
            .rect_filled(filled_rect, track_radius, active_color);
    }

    let thumb_center = pos2(thumb_x, track_rect.center().y);
    ui.painter().circle_filled(
        thumb_center + vec2(0.0, 1.0),
        thumb_r,
        Color32::from_black_alpha(26),
    );
    ui.painter().circle_filled(thumb_center, thumb_r, theme::BG);
    ui.painter().circle_stroke(
        thumb_center,
        thumb_r - 1.25,
        theme::stroke(2.5, active_color),
    );

    if resp.has_focus() {
        ui.painter().circle_stroke(
            thumb_center,
            thumb_r + 2.5,
            theme::stroke(1.5, theme::ACCENT_BORDER),
        );
    }
}

fn draw_text_action(ui: &mut Ui, label: &str) -> Response {
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), theme::bold(ui.ctx(), 12.0), theme::ACCENT);
    let size = vec2(galley.size().x + 14.0, 22.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(6), theme::ACCENT_SOFT);
        }
        ui.painter().galley(
            pos2(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            theme::ACCENT,
        );
    }
    resp
}

fn draw_menu_title(ui: &mut Ui, title: &str, width: f32) {
    let galley = truncate_galley(
        ui,
        title,
        theme::bold(ui.ctx(), 12.5),
        theme::TEXT,
        width - 12.0,
    );
    let (rect, _) = ui.allocate_exact_size(vec2(width, 24.0), Sense::hover());
    ui.painter().galley(
        pos2(rect.left() + 6.0, rect.center().y - galley.size().y * 0.5),
        galley,
        theme::TEXT,
    );
}

fn draw_menu_banner(ui: &mut Ui, text: &str, fg: Color32, bg: Color32, width: f32) {
    Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.set_width((width - 16.0).max(60.0));
            ui.add(
                egui::Label::new(RichText::new(text).size(11.5).color(fg))
                    .wrap()
                    .selectable(false),
            );
        });
}

fn draw_menu_item(
    ui: &mut Ui,
    leading: IconKind,
    label: &str,
    chosen: bool,
    width: f32,
) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 30.0), Sense::click());
    let resp = resp
        .on_hover_text(label)
        .on_hover_cursor(CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        let (fill, fg) = if chosen {
            (theme::ACCENT_SOFT, theme::ACCENT)
        } else if resp.hovered() {
            (theme::SURFACE_MID, theme::TEXT)
        } else {
            (Color32::TRANSPARENT, theme::TEXT)
        };
        ui.painter().rect_filled(rect, CornerRadius::same(7), fill);
        let icon_rect =
            Rect::from_center_size(pos2(rect.left() + 15.0, rect.center().y), Vec2::splat(13.5));
        theme::draw_icon(
            ui.painter(),
            icon_rect,
            leading,
            if chosen {
                theme::ACCENT
            } else {
                theme::TEXT_MUTED
            },
        );
        let right_reserve = if chosen { 26.0 } else { 10.0 };
        let text_max_w = (rect.width() - 30.0 - right_reserve).max(20.0);
        let font = if chosen {
            theme::bold(ui.ctx(), 12.5)
        } else {
            FontId::proportional(12.5)
        };
        let galley = truncate_galley(ui, label, font, fg, text_max_w);
        ui.painter().galley(
            pos2(rect.left() + 28.0, rect.center().y - galley.size().y * 0.5),
            galley,
            fg,
        );
        if chosen {
            let check_rect = Rect::from_center_size(
                pos2(rect.right() - 14.0, rect.center().y),
                Vec2::splat(12.5),
            );
            theme::draw_icon(ui.painter(), check_rect, IconKind::Check, theme::ACCENT);
        }
    }
    resp
}

fn draw_menu_footer(ui: &mut Ui, text: &str, width: f32) {
    ui.add_space(2.0);
    let rect = ui.available_rect_before_wrap();
    ui.painter().hline(
        rect.left()..=rect.left() + width,
        rect.top(),
        theme::stroke(1.0, theme::ROW_DIVIDER),
    );
    ui.add_space(5.0);
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        ui.set_max_width((width - 12.0).max(60.0));
        ui.add(
            egui::Label::new(RichText::new(text).size(11.5).color(theme::TEXT_MUTED))
                .wrap()
                .selectable(false),
        );
    });
}

fn draw_close_button(ui: &mut Ui) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let (fill, fg) = if resp.hovered() {
            (theme::CONTROL_HOVER, theme::TEXT)
        } else {
            (Color32::TRANSPARENT, theme::TEXT_MUTED)
        };
        ui.painter().rect_filled(rect, CornerRadius::same(7), fill);
        let r = rect.shrink(8.5);
        let st = theme::stroke(1.5, fg);
        ui.painter()
            .line_segment([r.left_top(), r.right_bottom()], st);
        ui.painter()
            .line_segment([r.right_top(), r.left_bottom()], st);
    }
    resp
}

fn draw_muted_speaker_icon(painter: &Painter, rect: Rect, color: Color32) {
    let side = rect.width().min(rect.height());
    let scale = side / 14.0;
    let origin = rect.center() - Vec2::splat(side * 0.5);
    let p = |x: f32, y: f32| pos2(origin.x + x * scale, origin.y + y * scale);
    let st = theme::stroke(1.5, color);
    let body = vec![
        p(1.2, 5.0),
        p(4.0, 5.0),
        p(7.4, 2.0),
        p(7.4, 12.0),
        p(4.0, 9.0),
        p(1.2, 9.0),
    ];
    painter.add(Shape::closed_line(body, st));
    painter.line_segment([p(9.6, 5.0), p(13.0, 9.0)], st);
    painter.line_segment([p(13.0, 5.0), p(9.6, 9.0)], st);
}

fn draw_bell_icon(painter: &Painter, rect: Rect, color: Color32) {
    let side = rect.width().min(rect.height());
    let scale = side / 14.0;
    let origin = rect.center() - Vec2::splat(side * 0.5);
    let p = |x: f32, y: f32| pos2(origin.x + x * scale, origin.y + y * scale);
    let st = theme::stroke(1.5, color);
    let outline = vec![
        p(2.2, 10.2),
        p(3.4, 8.6),
        p(3.6, 5.4),
        p(4.8, 3.0),
        p(7.0, 2.2),
        p(9.2, 3.0),
        p(10.4, 5.4),
        p(10.6, 8.6),
        p(11.8, 10.2),
    ];
    painter.add(Shape::closed_line(outline, st));
    painter.add(Shape::line(
        vec![p(5.4, 11.4), p(7.0, 12.5), p(8.6, 11.4)],
        st,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_outputs() -> Vec<Output> {
        vec![
            Output {
                id: "spk".into(),
                name: "桌面音箱".into(),
                level: 40,
                muted: false,
            },
            Output {
                id: "hp".into(),
                name: "蓝牙降噪头戴式耳机".into(),
                level: 60,
                muted: false,
            },
        ]
    }

    fn sample_app(key: &str, name: &str, output_id: &str, route: Route) -> AppRow {
        AppRow {
            key: key.into(),
            name: name.into(),
            output_id: output_id.into(),
            route,
            level: 50,
            muted: false,
            peak: 0.4,
        }
    }

    fn frame_input(size: Vec2, events: Vec<Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            events,
            ..Default::default()
        }
    }

    #[test]
    fn empty_and_notice_frames_render_without_spurious_actions() {
        let ctx = Context::default();
        let mut state = PanelState::default();
        let snapshot = MixerSnapshot::default();
        let mut actions = Vec::new();
        let mut closed = false;

        let output = ctx.run(frame_input(vec2(448.0, 590.0), Vec::new()), |ctx| {
            closed = state.draw(ctx, &snapshot, Some("音频服务未就绪"), &mut actions);
        });

        assert!(!closed);
        assert!(actions.is_empty());
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|t| t.contains("应用混音")));
        assert!(
            texts.iter().any(|t| t.contains("音频服务未就绪")),
            "{texts:?}"
        );
        assert!(texts.iter().any(|t| t.contains("未检测到音频输出设备")));

        // Narrow screen with long Chinese names should also lay out cleanly.
        let mut narrow_snap = MixerSnapshot {
            outputs: vec![Output {
                id: "dev".into(),
                name: "超长中文蓝牙扬声器设备名称测试一二三四五六七八九十".into(),
                level: 75,
                muted: false,
            }],
            default_id: Some("dev".into()),
            apps: vec![sample_app("system", "系统声音", "dev", Route::Unavailable)],
        };
        narrow_snap.apps[0].peak = 0.0;
        let _ = ctx.run(frame_input(vec2(320.0, 260.0), Vec::new()), |ctx| {
            closed = state.draw(ctx, &narrow_snap, None, &mut actions);
        });
        assert!(!closed);
        assert!(actions.is_empty());
    }

    #[test]
    fn route_presentation_distinguishes_actual_expected_unknown_and_unavailable() {
        let snapshot = MixerSnapshot {
            outputs: sample_outputs(),
            default_id: Some("spk".into()),
            apps: Vec::new(),
        };

        let follow_ok = describe_route(&sample_app("a", "浏览器", "spk", Route::Follow), &snapshot);
        assert_eq!(follow_ok.visual, RouteVisual::Follow);
        assert!(follow_ok.interactive);
        assert!(follow_ok.mismatch_note.is_none());
        assert!(follow_ok.pill_text.contains("跟随"));

        let follow_mismatch =
            describe_route(&sample_app("b", "浏览器", "hp", Route::Follow), &snapshot);
        assert_eq!(follow_mismatch.visual, RouteVisual::Mismatch);
        assert!(follow_mismatch.interactive);
        let note = follow_mismatch
            .mismatch_note
            .as_deref()
            .expect("follow mismatch must explain actual and expected");
        assert!(note.contains("蓝牙降噪头戴式耳机"));
        assert!(note.contains("桌面音箱"));

        let fixed_mismatch = describe_route(
            &sample_app("c", "语音", "spk", Route::Fixed("offline-id".into())),
            &snapshot,
        );
        assert_eq!(fixed_mismatch.visual, RouteVisual::Mismatch);
        let note = fixed_mismatch
            .mismatch_note
            .as_deref()
            .expect("fixed mismatch must explain actual and expected");
        assert!(note.contains("桌面音箱"));
        assert!(note.contains("离线设备"));

        let unknown = describe_route(&sample_app("d", "播放器", "hp", Route::Unknown), &snapshot);
        assert_eq!(unknown.visual, RouteVisual::Unknown);
        assert!(unknown.interactive);
        assert!(!unknown.pill_text.contains("跟随"));

        let unavailable = describe_route(
            &sample_app("system", "系统声音", "spk", Route::Unavailable),
            &snapshot,
        );
        assert_eq!(unavailable.visual, RouteVisual::Unavailable);
        assert!(!unavailable.interactive);
    }

    #[test]
    fn active_filter_retains_visible_rows_when_audio_drops_or_mutes() {
        let mut state = PanelState::default();
        let mut snapshot = MixerSnapshot {
            outputs: sample_outputs(),
            default_id: Some("spk".into()),
            apps: vec![
                sample_app("playing", "浏览器", "spk", Route::Follow),
                AppRow {
                    peak: 0.0,
                    ..sample_app("silent", "音乐", "spk", Route::Follow)
                },
            ],
        };

        state.set_filter(Filter::ActiveOnly, &snapshot);
        assert!(state.retained_active.contains_key("playing"));
        assert!(!state.retained_active.contains_key("silent"));

        // Audio stops and app is muted: row must stay retained to prevent jumping/misclicks.
        snapshot.apps[0].peak = 0.0;
        snapshot.apps[0].muted = true;
        state.sync_with_snapshot(&snapshot);
        assert!(state.retained_active.contains_key("playing"));
        assert!(!state.retained_active.contains_key("silent"));

        // Quiet rows disappear after a short grace period and don't pile up.
        *state.retained_active.get_mut("playing").unwrap() =
            Instant::now() - Duration::from_secs(1);
        state.sync_with_snapshot(&snapshot);
        assert!(state.retained_active.is_empty());
        // Re-entering ActiveOnly refreshes to currently audible rows.
        state.set_filter(Filter::ActiveOnly, &snapshot);
        assert!(state.retained_active.is_empty());
    }

    #[test]
    fn wheel_steps_adjust_by_two_without_scrolling_or_unmuting() {
        let up_one = [Event::MouseWheel {
            unit: MouseWheelUnit::Line,
            delta: vec2(0.0, 3.0),
            modifiers: Modifiers::NONE,
        }];
        let down_two = [Event::MouseWheel {
            unit: MouseWheelUnit::Line,
            delta: vec2(0.0, -6.0),
            modifiers: Modifiers::NONE,
        }];
        assert_eq!(wheel_steps(&up_one), 1);
        assert_eq!(wheel_steps(&down_two), -2);
        assert_eq!(step_volume(50, 1), 52);
        assert_eq!(step_volume(99, 1), 100);
        assert_eq!(step_volume(1, -1), 0);

        let ctx = Context::default();
        let mut state = PanelState::default();
        let mut apps: Vec<AppRow> = (0..10)
            .map(|i| {
                sample_app(
                    &format!("app-{i}"),
                    &format!("应用 {i}"),
                    "spk",
                    Route::Follow,
                )
            })
            .collect();
        apps[0].level = 50;
        apps[0].muted = true;
        let snapshot = MixerSnapshot {
            outputs: sample_outputs(),
            default_id: Some("spk".into()),
            apps,
        };

        // Frame 1: measure slider geometry in a scrollable short viewport.
        let mut actions = Vec::new();
        let _ = ctx.run(frame_input(vec2(448.0, 320.0), Vec::new()), |ctx| {
            state.draw(ctx, &snapshot, None, &mut actions);
        });
        assert!(actions.is_empty());
        let app_slider = state.slider_rects[1];
        let initial_top = app_slider.top();

        // Frame 2: wheel down over the first app's slider; adjusts by -2 without scrolling list or unmuting.
        let events = vec![
            Event::PointerMoved(app_slider.center()),
            Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                delta: vec2(0.0, -3.0),
                modifiers: Modifiers::NONE,
            },
        ];
        let _ = ctx.run(frame_input(vec2(448.0, 320.0), events), |ctx| {
            state.draw(ctx, &snapshot, None, &mut actions);
        });

        assert_eq!(actions.len(), 1);
        assert!(matches!(
            &actions[0],
            MixerAction::AppVolume { key, level } if key == "app-0" && *level == 48
        ));
        assert!((state.slider_rects[1].top() - initial_top).abs() < 0.5);
    }

    #[test]
    fn slider_drag_locks_value_against_snapshot_and_commits_on_release() {
        let ctx = Context::default();
        let mut state = PanelState::default();
        let mut snapshot = MixerSnapshot {
            outputs: sample_outputs(),
            default_id: Some("spk".into()),
            apps: vec![AppRow {
                muted: true,
                level: 40,
                ..sample_app("game", "游戏", "spk", Route::Follow)
            }],
        };

        let mut actions = Vec::new();
        let _ = ctx.run(frame_input(vec2(448.0, 590.0), Vec::new()), |ctx| {
            state.draw(ctx, &snapshot, None, &mut actions);
        });
        let app_slider = state.slider_rects[1];
        let drag_pos = pos2(app_slider.right() - 10.0, app_slider.center().y);

        // Drag changes the actual volume immediately, while the thumb stays locked.
        let _ = ctx.run(
            frame_input(
                vec2(448.0, 590.0),
                vec![
                    Event::PointerMoved(drag_pos),
                    Event::PointerButton {
                        pos: drag_pos,
                        button: PointerButton::Primary,
                        pressed: true,
                        modifiers: Modifiers::NONE,
                    },
                ],
            ),
            |ctx| {
                state.draw(ctx, &snapshot, None, &mut actions);
            },
        );
        let locked = state.drag.as_ref().expect("drag should be active").level;
        assert!(
            matches!(actions.as_slice(), [MixerAction::AppVolume {key,level}] if key=="game" && *level==locked)
        );
        actions.clear();
        assert!(locked >= 90);

        // Incoming snapshot reports an older value: drag stays locked without snapback.
        snapshot.apps[0].level = 20;
        let _ = ctx.run(
            frame_input(vec2(448.0, 590.0), vec![Event::PointerMoved(drag_pos)]),
            |ctx| {
                state.draw(ctx, &snapshot, None, &mut actions);
            },
        );
        assert!(actions.is_empty());
        assert_eq!(
            state.drag.as_ref().expect("drag still active").level,
            locked
        );

        // Release commits final dragged level and does not unmute.
        let _ = ctx.run(
            frame_input(
                vec2(448.0, 590.0),
                vec![Event::PointerButton {
                    pos: drag_pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                }],
            ),
            |ctx| {
                state.draw(ctx, &snapshot, None, &mut actions);
            },
        );
        assert!(state.drag.is_none());
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            &actions[0],
            MixerAction::AppVolume { key, level } if key == "game" && *level == locked
        ));
    }

    #[test]
    fn mute_records_undo_and_escape_requests_close() {
        let mut state = PanelState::default();
        let mut actions = Vec::new();
        state.record_mute_toggle(MuteTarget::App("chat".into()), "语音", false, &mut actions);
        assert_eq!(actions.len(), 1);
        assert!(matches!(&actions[0], MixerAction::AppMute { key } if key == "chat"));
        assert!(state.last_mute.is_some());

        let ctx = Context::default();
        let snapshot = MixerSnapshot::default();
        let mut closed = false;
        let _ = ctx.run(
            frame_input(
                vec2(448.0, 590.0),
                vec![Event::Key {
                    key: Key::Escape,
                    physical_key: Some(Key::Escape),
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
            ),
            |ctx| {
                closed = state.draw(ctx, &snapshot, None, &mut actions);
            },
        );
        assert!(closed);
    }

    fn run_inline_in_scroll(
        ctx: &Context,
        size: Vec2,
        events: Vec<Event>,
        state: &mut PanelState,
        snapshot: &MixerSnapshot,
        notice: Option<&str>,
        actions: &mut Vec<MixerAction>,
    ) -> (egui::FullOutput, bool) {
        let mut esc_remaining = false;
        let output = ctx.run(frame_input(size, events), |ctx| {
            CentralPanel::default().show(ctx, |ui| {
                ScrollArea::vertical()
                    .id_salt("settings-outer-scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        state.draw_inline(ui, snapshot, notice, actions);
                    });
            });
            esc_remaining = ctx.input(|input| input.key_pressed(Key::Escape));
        });
        (output, esc_remaining)
    }

    #[test]
    fn inline_omits_popup_chrome_and_renders_undo_bar_cleanly() {
        let ctx = Context::default();
        let mut state = PanelState::default();
        let snapshot = MixerSnapshot {
            outputs: sample_outputs(),
            default_id: Some("spk".into()),
            apps: vec![
                sample_app("browser", "浏览器", "spk", Route::Follow),
                sample_app("music", "音乐", "hp", Route::Fixed("hp".into())),
            ],
        };
        let mut actions = Vec::new();
        state.record_mute_toggle(
            MuteTarget::App("browser".into()),
            "浏览器",
            false,
            &mut actions,
        );
        actions.clear();

        let (output, _) = run_inline_in_scroll(
            &ctx,
            vec2(840.0, 620.0),
            Vec::new(),
            &mut state,
            &snapshot,
            Some("正在同步音频设备"),
            &mut actions,
        );
        assert!(actions.is_empty());

        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect();
        assert!(!texts.iter().any(|t| t == "应用混音"), "{texts:?}");
        assert!(
            !texts.iter().any(|t| t.contains("绿条表示音频活动")),
            "{texts:?}"
        );
        assert!(texts.iter().any(|t| t.contains("正在同步音频设备")));
        assert!(texts.iter().any(|t| t.contains("桌面音箱")));
        assert!(texts.iter().any(|t| t.contains("浏览器")));
        assert!(texts.iter().any(|t| t.contains("已静音「浏览器」")));
        assert!(texts.iter().any(|t| t == "撤回"));
    }

    #[test]
    fn inline_wheel_scrolls_outer_until_slider_focused_then_adjusts_volume() {
        let ctx = Context::default();
        let mut state = PanelState::default();
        let apps: Vec<AppRow> = (0..12)
            .map(|i| {
                sample_app(
                    &format!("app-{i}"),
                    &format!("应用 {i}"),
                    "spk",
                    Route::Follow,
                )
            })
            .collect();
        let snapshot = MixerSnapshot {
            outputs: sample_outputs(),
            default_id: Some("spk".into()),
            apps,
        };
        let mut actions = Vec::new();
        let size = vec2(780.0, 340.0);

        // Frame 1: measure initial slider positions inside the outer ScrollArea.
        let _ = run_inline_in_scroll(
            &ctx,
            size,
            Vec::new(),
            &mut state,
            &snapshot,
            None,
            &mut actions,
        );
        let initial_top = state.slider_rects[2].top();

        // Frame 2: wheel over an unfocused slider scrolls the outer ScrollArea without mutating volume.
        let _ = run_inline_in_scroll(
            &ctx,
            size,
            vec![
                Event::PointerMoved(state.slider_rects[2].center()),
                Event::MouseWheel {
                    unit: MouseWheelUnit::Line,
                    delta: vec2(0.0, -3.0),
                    modifiers: Modifiers::NONE,
                },
            ],
            &mut state,
            &snapshot,
            None,
            &mut actions,
        );
        assert!(actions.is_empty());

        // Frame 3: outer scroll offset takes effect.
        let _ = run_inline_in_scroll(
            &ctx,
            size,
            Vec::new(),
            &mut state,
            &snapshot,
            None,
            &mut actions,
        );
        let scrolled_slider = state.slider_rects[2];
        assert!(
            scrolled_slider.top() < initial_top - 5.0,
            "unfocused wheel should scroll outer area: initial={initial_top}, now={}",
            scrolled_slider.top()
        );

        // Frame 4-5: click slider center (50%) to focus it.
        let center = scrolled_slider.center();
        let _ = run_inline_in_scroll(
            &ctx,
            size,
            vec![
                Event::PointerMoved(center),
                Event::PointerButton {
                    pos: center,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            &mut state,
            &snapshot,
            None,
            &mut actions,
        );
        let _ = run_inline_in_scroll(
            &ctx,
            size,
            vec![Event::PointerButton {
                pos: center,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
            &mut state,
            &snapshot,
            None,
            &mut actions,
        );
        actions.clear();
        let focused_top = state.slider_rects[2].top();

        // Frame 6: wheel over the focused slider adjusts volume and suppresses outer scroll.
        let _ = run_inline_in_scroll(
            &ctx,
            size,
            vec![
                Event::PointerMoved(state.slider_rects[2].center()),
                Event::MouseWheel {
                    unit: MouseWheelUnit::Line,
                    delta: vec2(0.0, 3.0),
                    modifiers: Modifiers::NONE,
                },
            ],
            &mut state,
            &snapshot,
            None,
            &mut actions,
        );
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            &actions[0],
            MixerAction::AppVolume { key, level } if key == "app-1" && *level == 52
        ));

        // Frame 7: outer scroll position stayed put.
        let _ = run_inline_in_scroll(
            &ctx,
            size,
            Vec::new(),
            &mut state,
            &snapshot,
            None,
            &mut actions,
        );
        assert!((state.slider_rects[2].top() - focused_top).abs() < 0.5);
    }

    #[test]
    fn inline_escape_only_closes_open_menu_and_anchor_tracks_layout() {
        let ctx = Context::default();
        let mut state = PanelState::default();
        let snapshot = MixerSnapshot {
            outputs: sample_outputs(),
            default_id: Some("spk".into()),
            apps: vec![sample_app("chat", "语音", "spk", Route::Follow)],
        };
        let mut actions = Vec::new();
        let size = vec2(720.0, 480.0);
        let esc = Event::Key {
            key: Key::Escape,
            physical_key: Some(Key::Escape),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };

        // Open menu: inline pass refreshes anchor from the rendered selector rect.
        state.open_menu = Some(OpenMenu::DefaultDevice);
        let _ = run_inline_in_scroll(
            &ctx,
            size,
            Vec::new(),
            &mut state,
            &snapshot,
            None,
            &mut actions,
        );
        assert!(state.open_menu.is_some());
        assert!(state.menu_anchor.is_some());

        // Escape consumes the key to close only the popup menu, not the outer settings window.
        let (_, esc_remaining) = run_inline_in_scroll(
            &ctx,
            size,
            vec![esc.clone()],
            &mut state,
            &snapshot,
            None,
            &mut actions,
        );
        assert!(state.open_menu.is_none());
        assert!(!esc_remaining);

        // With no menu open, Escape is left untouched for the host.
        let (_, esc_remaining) = run_inline_in_scroll(
            &ctx,
            size,
            vec![esc],
            &mut state,
            &snapshot,
            None,
            &mut actions,
        );
        assert!(esc_remaining);
    }

    #[test]
    fn inline_slider_focus_stays_bound_to_app_key_after_reorder() {
        let ctx = Context::default();
        let mut state = PanelState::default();
        let mut snapshot = MixerSnapshot {
            outputs: sample_outputs(),
            default_id: Some("spk".into()),
            apps: vec![
                sample_app("a", "应用 A", "spk", Route::Follow),
                sample_app("b", "应用 B", "spk", Route::Follow),
            ],
        };
        let mut actions = Vec::new();
        let size = vec2(760.0, 480.0);

        let _ = run_inline_in_scroll(
            &ctx,
            size,
            Vec::new(),
            &mut state,
            &snapshot,
            None,
            &mut actions,
        );
        let target_center = state.slider_rects[2].center();
        let _ = run_inline_in_scroll(
            &ctx,
            size,
            vec![
                Event::PointerMoved(target_center),
                Event::PointerButton {
                    pos: target_center,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
            &mut state,
            &snapshot,
            None,
            &mut actions,
        );
        let _ = run_inline_in_scroll(
            &ctx,
            size,
            vec![Event::PointerButton {
                pos: target_center,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            }],
            &mut state,
            &snapshot,
            None,
            &mut actions,
        );
        actions.clear();

        // Insert a new app ahead of "b"; keyboard adjustment must still target "b".
        snapshot
            .apps
            .insert(0, sample_app("new", "新应用", "spk", Route::Follow));
        let _ = run_inline_in_scroll(
            &ctx,
            size,
            vec![Event::Key {
                key: Key::ArrowRight,
                physical_key: Some(Key::ArrowRight),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            &mut state,
            &snapshot,
            None,
            &mut actions,
        );
        assert_eq!(actions.len(), 1);
        assert!(matches!(
            &actions[0],
            MixerAction::AppVolume { key, level } if key == "b" && *level == 52
        ));
    }
}
