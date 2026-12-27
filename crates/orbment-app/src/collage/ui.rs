use super::model::{CollageItem, CropEdge, Document, History, LayoutMode, LayoutRect, SnapGuide};
use egui::{
    Align, Align2, Area, Color32, ColorImage, Context, CornerRadius, CursorIcon, Event, FontId,
    Frame, Id, Key, Layout, Margin, Modifiers, Order, PointerButton, Pos2, Rect, RichText,
    ScrollArea, Sense, Shadow, Shape, StrokeKind, TextureHandle, TextureId, TextureOptions, Ui,
    Vec2, pos2, vec2,
};
use image::{RgbaImage, imageops::FilterType};
use orbment_ui::theme::{self, ButtonKind, IconButton, IconKind};
use orbment_vision::CapturedImage;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

const MAX_DISPLAY_EDGE: u32 = 2048;
const CANVAS_BG: Color32 = Color32::from_rgb(0xf1, 0xf2, 0xec);
const CANVAS_GRID: Color32 = Color32::from_rgb(0xe4, 0xe6, 0xde);
const ACTIVE_OUTLINE: Color32 = Color32::from_rgb(0x13, 0x7d, 0x64);
const HANDLE_ACCENT: Color32 = Color32::from_rgb(0x18, 0x79, 0x5e);
const SNAP_GUIDE_COLOR: Color32 = Color32::from_rgb(0xe4, 0x79, 0x49);
const TOAST_BG: Color32 = Color32::from_rgb(0x22, 0x3c, 0x33);
const HEADER_HEIGHT: f32 = 48.0;
const FOOTER_HEIGHT: f32 = 30.0;
const SIDEBAR_WIDTH: f32 = 216.0;
const RESIZE_GRIP_SIZE: f32 = 14.0;
const DRAG_START_PX: f32 = 3.0;
const TOAST_DURATION: Duration = Duration::from_millis(2000);

#[derive(Clone, Debug)]
pub(super) enum Intent {
    PickImages,
    Paste,
    OpenProject(Option<PathBuf>),
    SaveProject { save_as: bool, then: AfterSave },
    CopyComposite,
    ExportPng,
    DragWindow,
    ResizeWindow,
    ToggleMaximize,
    RequestClose,
    ConfirmCloseDiscard,
}

#[derive(Clone, Debug)]
pub(super) enum AfterSave {
    None,
    Close,
    OpenProject(Option<PathBuf>),
}

#[derive(Clone, Debug)]
pub(super) enum PendingConfirm {
    Close,
    OpenProject(Option<PathBuf>),
}

#[derive(Clone)]
enum DragKind {
    Pan {
        start_pan: Vec2,
    },
    Move {
        id: u64,
        orig: CollageItem,
    },
    Scale {
        id: u64,
        orig: CollageItem,
    },
    Crop {
        id: u64,
        orig: CollageItem,
        edge: CropEdge,
        layout_scale: f32,
    },
    Order {
        id: u64,
    },
}

struct ActiveDrag {
    kind: DragKind,
    start_pos: Pos2,
    current_pos: Pos2,
    modified: bool,
}

pub(super) struct CollageState {
    pub doc: Document,
    pub assets: HashMap<u64, Arc<CapturedImage>>,
    pub history: History,
    textures: HashMap<u64, TextureHandle>,
    pub project_path: Option<PathBuf>,
    pub revision: u64,
    pub saved_revision: u64,
    pub maximized: bool,
    pub intent: Option<Intent>,
    pub confirm: Option<PendingConfirm>,
    pub crop_mode: bool,
    pub zoom: f32,
    pub pan: Vec2,
    pub pending_fit: bool,
    last_canvas_size: Vec2,
    drag: Option<ActiveDrag>,
    sidebar_drag_id: Option<u64>,
    snap_guides: Vec<SnapGuide>,
    toast: Option<(String, Instant)>,
}

impl Default for CollageState {
    fn default() -> Self {
        Self {
            doc: Document::default(),
            assets: HashMap::new(),
            history: History::default(),
            textures: HashMap::new(),
            project_path: None,
            revision: 0,
            saved_revision: 0,
            maximized: false,
            intent: None,
            confirm: None,
            crop_mode: false,
            zoom: 1.0,
            pan: Vec2::ZERO,
            pending_fit: true,
            last_canvas_size: vec2(800.0, 560.0),
            drag: None,
            sidebar_drag_id: None,
            snap_guides: Vec::new(),
            toast: None,
        }
    }
}

impl CollageState {
    pub(super) fn is_dirty(&self) -> bool {
        self.revision != self.saved_revision
            && (!self.doc.items.is_empty() || self.project_path.is_some())
    }

    pub(super) fn mark_dirty(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub(super) fn mark_saved(&mut self, path: PathBuf) {
        self.project_path = Some(path);
        self.saved_revision = self.revision;
    }

    pub(super) fn say(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), Instant::now() + TOAST_DURATION));
    }

    /// Releases all GPU textures (required when unloading the window).
    pub(super) fn unload_textures(&mut self) {
        self.textures.clear();
        self.drag = None;
        self.sidebar_drag_id = None;
        self.snap_guides.clear();
    }

    /// Resets the entire session and releases both textures and raw pixel buffers.
    pub(super) fn reset_and_release(&mut self) {
        self.unload_textures();
        self.doc = Document::default();
        self.assets.clear();
        self.history.clear();
        self.project_path = None;
        self.revision = 0;
        self.saved_revision = 0;
        self.confirm = None;
        self.crop_mode = false;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.pending_fit = true;
        self.toast = None;
    }

    pub(super) fn load_project(
        &mut self,
        doc: Document,
        assets: HashMap<u64, Arc<CapturedImage>>,
        path: PathBuf,
    ) {
        self.unload_textures();
        self.doc = doc;
        self.assets = assets;
        self.history.clear();
        self.project_path = Some(path);
        self.revision = 0;
        self.saved_revision = 0;
        self.confirm = None;
        self.crop_mode = false;
        self.pending_fit = true;
    }

    pub(super) fn prune_unused_assets(&mut self) {
        let live = self.history.live_item_ids(&self.doc);
        self.assets.retain(|id, _| live.contains(id));
        self.textures.retain(|id, _| live.contains(id));
    }

    pub(super) fn remember(&mut self) {
        self.history.push(self.doc.clone());
        self.prune_unused_assets();
    }

    /// Appends sanitized images to the canvas, placing them smoothly and requesting a viewport fit.
    pub(super) fn append_images(
        &mut self,
        mut incoming: Vec<(CapturedImage, Option<String>)>,
    ) -> usize {
        incoming.retain(|(img, _)| img.validate().is_ok());
        if incoming.is_empty() {
            return 0;
        }
        self.remember();
        let existing_bounds = Document::bounds(&self.doc.layout());
        let mut cursor_x = existing_bounds.map_or(0.0, |b| b.x + b.w + 36.0);
        let base_y = existing_bounds.map_or(0.0, |b| b.y);

        let mut added = 0usize;
        for (idx, (image, label)) in incoming.into_iter().enumerate() {
            let id = self.doc.alloc_id();
            let z = self.doc.max_z() + 1;
            let name = label
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("图片 {id}"));
            let w = image.width;
            let h = image.height;
            let x = cursor_x + idx as f32 * 36.0;
            let y = base_y + idx as f32 * 40.0;
            cursor_x = x + w as f32;
            self.assets.insert(id, Arc::new(image));
            self.doc.items.push(CollageItem {
                id,
                z,
                name,
                width: w,
                height: h,
                crop_l: 0,
                crop_r: 0,
                crop_t: 0,
                crop_b: 0,
                x,
                y,
                scale: 1.0,
            });
            self.doc.selected = Some(id);
            added += 1;
        }
        if added > 0 {
            if self.doc.should_auto_natural(self.doc.mode) && !self.doc.natural_sizing {
                self.doc.natural_sizing = true;
            }
            self.crop_mode = false;
            self.pending_fit = true;
            self.mark_dirty();
        }
        added
    }

    fn fit_viewport(&mut self, size: Vec2) {
        let rects = self.doc.layout();
        let Some(bounds) = Document::bounds(&rects) else {
            self.zoom = 1.0;
            self.pan = Vec2::ZERO;
            return;
        };
        let pad_x = if self.doc.mode == LayoutMode::Vertical {
            210.0
        } else {
            88.0
        };
        let pad_y = 136.0;
        let avail_w = (size.x - pad_x).max(120.0);
        let avail_h = (size.y - pad_y).max(120.0);
        self.zoom = (avail_w / bounds.w)
            .min(avail_h / bounds.h)
            .clamp(0.003, 1.5);
        self.pan = vec2(
            (size.x - bounds.w * self.zoom) * 0.5 - bounds.x * self.zoom,
            (size.y - bounds.h * self.zoom) * 0.5 - bounds.y * self.zoom + 6.0,
        );
    }

    fn zoom_by(&mut self, factor: f32, pivot_local: Vec2) {
        let next = (self.zoom * factor).clamp(0.003, 6.0);
        let k = next / self.zoom;
        self.pan = pivot_local + (self.pan - pivot_local) * k;
        self.zoom = next;
    }

    fn ensure_texture(&mut self, ctx: &Context, id: u64) -> Option<TextureId> {
        if let Some(handle) = self.textures.get(&id) {
            return Some(handle.id());
        }
        let image = self.assets.get(&id)?;
        let handle = build_display_texture(ctx, id, image)?;
        let tex_id = handle.id();
        self.textures.insert(id, handle);
        Some(tex_id)
    }

    fn switch_mode(&mut self, mode: LayoutMode) {
        if self.doc.mode == mode {
            return;
        }
        self.remember();
        self.doc.mode = mode;
        if self.doc.should_auto_natural(mode) && !self.doc.natural_sizing {
            self.doc.natural_sizing = true;
            self.say("尺寸相差较大，已切换为原大居中，可在右侧调整");
        }
        self.crop_mode = false;
        self.pending_fit = true;
        self.mark_dirty();
    }

    fn do_undo(&mut self) {
        if self.drag.is_some() {
            return;
        }
        if self.history.undo(&mut self.doc) {
            self.crop_mode = false;
            self.pending_fit = true;
            self.mark_dirty();
        }
    }

    fn do_redo(&mut self) {
        if self.drag.is_some() {
            return;
        }
        if self.history.redo(&mut self.doc) {
            self.crop_mode = false;
            self.pending_fit = true;
            self.mark_dirty();
        }
    }

    fn delete_selected(&mut self) {
        let Some(id) = self.doc.selected else {
            return;
        };
        self.remember();
        if self.doc.remove_item(id) {
            self.crop_mode = false;
            self.pending_fit = true;
            self.mark_dirty();
        }
    }

    fn restore_selected_crop(&mut self) {
        let Some(id) = self.doc.selected else {
            return;
        };
        if !self.doc.item(id).is_some_and(CollageItem::is_cropped) {
            return;
        }
        self.remember();
        if self.doc.restore_crop(id) {
            self.pending_fit = true;
            self.mark_dirty();
            self.say("已还原所选图片裁剪");
        }
    }

    fn flatten_to_free(&mut self) {
        if self.doc.mode == LayoutMode::Free || self.doc.items.is_empty() {
            return;
        }
        self.remember();
        if self.doc.flatten_to_free() {
            self.crop_mode = false;
            self.mark_dirty();
            self.say("已按当前排法转为自由画布，可单独挪动与缩放");
        }
    }

    pub(super) fn ui(&mut self, ctx: &Context) -> bool {
        let mut wake = false;
        self.handle_shortcuts(ctx, &mut wake);

        let show_sidebar = ctx.screen_rect().width() >= 680.0;
        self.ui_header(ctx, &mut wake);
        self.ui_footer(ctx, &mut wake);
        if show_sidebar {
            self.ui_sidebar(ctx, &mut wake);
        }
        self.ui_canvas(ctx, &mut wake);
        self.ui_confirm_modal(ctx, &mut wake);

        wake || self.intent.is_some()
    }

    fn handle_shortcuts(&mut self, ctx: &Context, wake: &mut bool) {
        // Always consume Escape so TransientPanelWindow never silently hides without unsaved checks.
        let esc = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        if esc {
            if self.confirm.is_some() {
                self.confirm = None;
            } else if self.crop_mode {
                self.crop_mode = false;
            } else {
                self.intent = Some(Intent::RequestClose);
                *wake = true;
            }
            return;
        }

        if self.confirm.is_some() || self.drag.is_some() {
            return;
        }

        let (undo, redo, save, save_as, open_proj, copy, del, enter) = ctx.input(|i| {
            let ctrl = i.modifiers.ctrl && !i.modifiers.alt;
            let undo = ctrl && !i.modifiers.shift && i.key_pressed(Key::Z);
            let redo =
                ctrl && (i.key_pressed(Key::Y) || (i.modifiers.shift && i.key_pressed(Key::Z)));
            let save = ctrl && !i.modifiers.shift && i.key_pressed(Key::S);
            let save_as = ctrl && i.modifiers.shift && i.key_pressed(Key::S);
            let open_proj = ctrl && !i.modifiers.shift && i.key_pressed(Key::O);
            let copy = i.events.iter().any(|e| matches!(e, Event::Copy));
            let del = i.key_pressed(Key::Delete) || i.key_pressed(Key::Backspace);
            let enter = i.key_pressed(Key::Enter);
            (undo, redo, save, save_as, open_proj, copy, del, enter)
        });

        if undo {
            self.do_undo();
        } else if redo {
            self.do_redo();
        } else if save || save_as {
            self.intent = Some(Intent::SaveProject {
                save_as,
                then: AfterSave::None,
            });
            *wake = true;
        } else if open_proj {
            self.request_open_project(None, wake);
        } else if copy && !self.doc.items.is_empty() {
            self.intent = Some(Intent::CopyComposite);
            *wake = true;
        } else if del {
            self.delete_selected();
        } else if enter && self.crop_mode {
            self.crop_mode = false;
        }
    }

    pub(super) fn request_open_project(&mut self, path: Option<PathBuf>, wake: &mut bool) {
        if self.is_dirty() {
            self.confirm = Some(PendingConfirm::OpenProject(path));
        } else {
            self.intent = Some(Intent::OpenProject(path));
            *wake = true;
        }
    }

    fn ui_header(&mut self, ctx: &Context, wake: &mut bool) {
        egui::TopBottomPanel::top("orbment-collage-header")
            .exact_height(HEADER_HEIGHT)
            .frame(
                Frame::new()
                    .fill(theme::BG)
                    .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                    .inner_margin(Margin::symmetric(12, 6)),
            )
            .show(ctx, |ui| {
                let header_rect = ui.max_rect();
                let drag_bg = ui.interact(
                    header_rect,
                    ui.id().with("header-drag"),
                    Sense::click_and_drag(),
                );
                let mut protected_rects = Vec::new();

                ui.allocate_ui_with_layout(
                    header_rect.size(),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        draw_brand_mark(ui);
                        ui.add(egui::Label::new(theme::strong(ui, "拼图", 16.0)).selectable(false));
                        if let Some(name) = self
                            .project_path
                            .as_ref()
                            .and_then(|p| p.file_stem())
                            .map(|s| s.to_string_lossy().into_owned())
                        {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(name).size(12.0).color(theme::TEXT_MUTED),
                                )
                                .truncate()
                                .selectable(false),
                            );
                        }
                        if self.is_dirty() {
                            ui.add(
                                egui::Label::new(
                                    RichText::new("● 未保存").size(11.5).color(theme::WARNING),
                                )
                                .selectable(false),
                            );
                        }

                        ui.add_space(10.0);

                        // Mode segmented strip.
                        let mode_frame = Frame::new()
                            .fill(theme::SURFACE_MID)
                            .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                            .corner_radius(theme::CONTROL_RADIUS)
                            .inner_margin(Margin::same(3))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 2.0;
                                    for mode in LayoutMode::ALL {
                                        let active = self.doc.mode == mode;
                                        let btn = ui
                                            .add(
                                                IconButton::new(
                                                    if active {
                                                        ButtonKind::TabSelected
                                                    } else {
                                                        ButtonKind::Tab
                                                    },
                                                    mode.label(),
                                                )
                                                .min_size(vec2(48.0, 26.0)),
                                            )
                                            .on_hover_cursor(CursorIcon::PointingHand);
                                        let btn = if mode == LayoutMode::Free {
                                            btn.on_hover_text("切回自由摆放（保留原自由位置）")
                                        } else {
                                            btn
                                        };
                                        if btn.clicked() {
                                            self.switch_mode(mode);
                                        }
                                    }
                                });
                            });
                        protected_rects.push(mode_frame.response.rect);

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;

                            // Window close & maximize buttons.
                            let close_btn = window_chrome_btn(ui, ChromeGlyph::Close, true)
                                .on_hover_text("关闭");
                            protected_rects.push(close_btn.rect);
                            if close_btn.clicked() {
                                self.intent = Some(Intent::RequestClose);
                                *wake = true;
                            }
                            let max_btn = window_chrome_btn(
                                ui,
                                if self.maximized {
                                    ChromeGlyph::Restore
                                } else {
                                    ChromeGlyph::Maximize
                                },
                                false,
                            )
                            .on_hover_text(if self.maximized {
                                "还原"
                            } else {
                                "最大化"
                            });
                            protected_rects.push(max_btn.rect);
                            if max_btn.clicked() {
                                self.intent = Some(Intent::ToggleMaximize);
                                *wake = true;
                            }

                            ui.add_space(4.0);

                            let has_items = !self.doc.items.is_empty();
                            let export_btn = ui
                                .add_enabled(
                                    has_items,
                                    theme::primary_button("导出 PNG").min_size(vec2(82.0, 28.0)),
                                )
                                .on_hover_cursor(CursorIcon::PointingHand);
                            protected_rects.push(export_btn.rect);
                            if export_btn.clicked() {
                                self.intent = Some(Intent::ExportPng);
                                *wake = true;
                            }
                            let copy_btn = ui
                                .add_enabled(
                                    has_items,
                                    theme::secondary_button("复制")
                                        .icon(IconKind::Copy)
                                        .min_size(vec2(64.0, 28.0)),
                                )
                                .on_hover_text("复制成图到剪贴板 (Ctrl+C)")
                                .on_hover_cursor(CursorIcon::PointingHand);
                            protected_rects.push(copy_btn.rect);
                            if copy_btn.clicked() {
                                self.intent = Some(Intent::CopyComposite);
                                *wake = true;
                            }
                            let save_btn = ui
                                .add_enabled(
                                    has_items || self.project_path.is_some(),
                                    theme::secondary_button("保存工程").min_size(vec2(72.0, 28.0)),
                                )
                                .on_hover_text("保存含图片与布局的可移植工程 (Ctrl+S)")
                                .on_hover_cursor(CursorIcon::PointingHand);
                            protected_rects.push(save_btn.rect);
                            if save_btn.clicked() {
                                self.intent = Some(Intent::SaveProject {
                                    save_as: false,
                                    then: AfterSave::None,
                                });
                                *wake = true;
                            }
                            let open_btn = ui
                                .add(
                                    theme::secondary_button("打开工程")
                                        .icon(IconKind::Folder)
                                        .min_size(vec2(80.0, 28.0)),
                                )
                                .on_hover_text("打开已保存的拼图工程 (Ctrl+O)")
                                .on_hover_cursor(CursorIcon::PointingHand);
                            protected_rects.push(open_btn.rect);
                            if open_btn.clicked() {
                                self.request_open_project(None, wake);
                            }
                            let paste_btn = ui
                                .add(theme::secondary_button("粘贴").min_size(vec2(52.0, 28.0)))
                                .on_hover_text("粘贴剪贴板图片或图片文件 (Ctrl+V)")
                                .on_hover_cursor(CursorIcon::PointingHand);
                            protected_rects.push(paste_btn.rect);
                            if paste_btn.clicked() {
                                self.intent = Some(Intent::Paste);
                                *wake = true;
                            }
                            let add_btn = ui
                                .add(
                                    theme::secondary_button("加图")
                                        .icon(IconKind::Plus)
                                        .min_size(vec2(64.0, 28.0)),
                                )
                                .on_hover_text("从文件选择图片")
                                .on_hover_cursor(CursorIcon::PointingHand);
                            protected_rects.push(add_btn.rect);
                            if add_btn.clicked() {
                                self.intent = Some(Intent::PickImages);
                                *wake = true;
                            }
                        });
                    },
                );

                let on_control = ctx.input(|i| {
                    i.pointer
                        .press_origin()
                        .or_else(|| i.pointer.interact_pos())
                        .is_some_and(|p| protected_rects.iter().any(|r| r.contains(p)))
                });
                if !on_control {
                    if drag_bg.double_clicked() {
                        self.intent = Some(Intent::ToggleMaximize);
                        *wake = true;
                    } else if drag_bg.drag_started_by(PointerButton::Primary) {
                        self.intent = Some(Intent::DragWindow);
                        *wake = true;
                    }
                }
            });
    }

    fn ui_footer(&mut self, ctx: &Context, wake: &mut bool) {
        let rects = self.doc.layout();
        let bounds = Document::bounds(&rects);
        let info = match bounds {
            Some(b) => format!(
                "成图  {} × {} px  ·  {} 张",
                b.w.ceil() as u32,
                b.h.ceil() as u32,
                self.doc.items.len()
            ),
            None => "未添加图片".to_owned(),
        };

        egui::TopBottomPanel::bottom("orbment-collage-footer")
            .exact_height(FOOTER_HEIGHT)
            .frame(
                Frame::new()
                    .fill(theme::BG)
                    .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                    .inner_margin(Margin {
                        left: 14,
                        right: 4,
                        top: 4,
                        bottom: 4,
                    }),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.add(egui::Label::new(theme::muted(info)).selectable(false));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        // Resize grip at bottom-right corner (reuses notes.rs SC_SIZE pattern).
                        let (grip_rect, grip_resp) =
                            ui.allocate_exact_size(Vec2::splat(RESIZE_GRIP_SIZE), Sense::drag());
                        let grip_resp = grip_resp.on_hover_cursor(CursorIcon::ResizeNwSe);
                        if ctx.input(|i| {
                            i.pointer.primary_pressed()
                                && i.pointer
                                    .interact_pos()
                                    .is_some_and(|p| grip_rect.contains(p))
                        }) {
                            self.intent = Some(Intent::ResizeWindow);
                            *wake = true;
                        }
                        draw_resize_grip(
                            ui.painter(),
                            grip_rect,
                            if grip_resp.hovered() {
                                theme::TEXT_MUTED
                            } else {
                                theme::CONTROL_BORDER
                            },
                        );

                        ui.add_space(6.0);
                        ui.add(
                            egui::Label::new(theme::faint(
                                "滚轮 缩放  ·  空格+拖动 平移  ·  Alt 暂停吸附  ·  双击 裁剪",
                            ))
                            .selectable(false),
                        );
                    });
                });
            });
    }

    fn ui_sidebar(&mut self, ctx: &Context, wake: &mut bool) {
        egui::SidePanel::right("orbment-collage-sidebar")
            .resizable(false)
            .exact_width(SIDEBAR_WIDTH)
            .frame(
                Frame::new()
                    .fill(theme::BG)
                    .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                    .inner_margin(Margin::symmetric(12, 12)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.add(egui::Label::new(theme::strong(ui, "图片顺序", 13.5)).selectable(false));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(theme::muted(format!("{} 张", self.doc.items.len())))
                                .selectable(false),
                        );
                    });
                });
                ui.add_space(8.0);

                let bottom_reserved = if self.doc.mode != LayoutMode::Free && !self.doc.items.is_empty()
                {
                    164.0
                } else {
                    104.0
                };
                let list_max_h = (ui.available_height() - bottom_reserved - 56.0).max(60.0);

                let mut clicked_id = None;
                let mut move_step: Option<(u64, isize)> = None;
                let mut reorder_pair: Option<(u64, u64)> = None;

                ScrollArea::vertical()
                    .id_salt("orbment-collage-list")
                    .max_height(list_max_h)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        let count = self.doc.items.len();
                        let pointer_pos = ctx.input(|i| i.pointer.hover_pos());
                        let pointer_released = ctx.input(|i| i.pointer.primary_released());

                        for idx in 0..count {
                            let item=&self.doc.items[idx];
                            let id=item.id;
                            let selected=self.doc.selected==Some(id);
                            let (w,h,cl,cr,ct,cb)=(item.width,item.height,item.crop_l,item.crop_r,item.crop_t,item.crop_b);
                            let (cw,ch)=(item.cropped_w(),item.cropped_h());
                            let row_w = ui.available_width();
                            let (row_rect, row_resp) =
                                ui.allocate_exact_size(vec2(row_w, 52.0), Sense::click_and_drag());
                            let hovered = row_resp.hovered();
                            let (fill, border) = if selected {
                                (theme::ACCENT_SOFT, theme::ACCENT_BORDER)
                            } else if hovered {
                                (theme::SURFACE_MID, theme::CARD_BORDER)
                            } else {
                                (Color32::TRANSPARENT, Color32::TRANSPARENT)
                            };
                            ui.painter().rect(
                                row_rect,
                                CornerRadius::same(theme::CONTROL_RADIUS),
                                fill,
                                theme::stroke(1.0, border),
                                StrokeKind::Inside,
                            );

                            // Drag-to-reorder highlight.
                            if let Some(drag_id) = self.sidebar_drag_id
                                && drag_id != id
                                && pointer_pos.is_some_and(|p| row_rect.contains(p))
                            {
                                ui.painter().hline(
                                    row_rect.left() + 4.0..=row_rect.right() - 4.0,
                                    row_rect.top() + 1.0,
                                    theme::stroke(2.0, theme::ACCENT),
                                );
                                if pointer_released {
                                    reorder_pair = Some((drag_id, id));
                                }
                            }

                            // Thumbnail box (50x38, aspect-fill cover crop).
                            let thumb_rect = Rect::from_min_size(
                                pos2(row_rect.left() + 6.0, row_rect.top() + 7.0),
                                vec2(50.0, 38.0),
                            );
                            ui.painter().rect_filled(
                                thumb_rect,
                                CornerRadius::same(4),
                                theme::SURFACE_MID,
                            );
                            if let Some(tex_id) = self.ensure_texture(ctx,id) {
                                let uv = cover_uv(w, h, cl, cr, ct, cb, thumb_rect.size());
                                ui.painter().image(tex_id, thumb_rect, uv, Color32::WHITE);
                            }
                            ui.painter().rect_stroke(
                                thumb_rect,
                                CornerRadius::same(4),
                                theme::stroke(1.0, theme::CARD_BORDER),
                                StrokeKind::Inside,
                            );

                            // Name & cropped dimensions.
                            let show_arrows = (hovered || selected) && count > 1;
                            let text_right = row_rect.right() - if show_arrows { 44.0 } else { 8.0 };
                            let text_left = thumb_rect.right() + 8.0;
                            let text_w = (text_right - text_left).max(20.0);
                            let name_galley = truncate_galley(
                                ui,
                                &self.doc.items[idx].name,
                                FontId::proportional(12.5),
                                theme::TEXT,
                                text_w,
                            );
                            ui.painter().galley(
                                pos2(text_left, row_rect.top() + 9.0),
                                name_galley,
                                theme::TEXT,
                            );
                            let sub = format!("{} / {} × {}", idx + 1, cw, ch);
                            let sub_galley = truncate_galley(
                                ui,
                                &sub,
                                FontId::proportional(11.0),
                                theme::TEXT_MUTED,
                                text_w,
                            );
                            ui.painter().galley(
                                pos2(text_left, row_rect.top() + 28.0),
                                sub_galley,
                                theme::TEXT_MUTED,
                            );

                            // Compact up/down reorder buttons on hover/selected.
                            let mut arrow_clicked = false;
                            if show_arrows {
                                let up_rect = Rect::from_min_size(
                                    pos2(row_rect.right() - 40.0, row_rect.center().y - 10.0),
                                    vec2(18.0, 20.0),
                                );
                                let dn_rect = Rect::from_min_size(
                                    pos2(row_rect.right() - 21.0, row_rect.center().y - 10.0),
                                    vec2(18.0, 20.0),
                                );
                                if idx > 0
                                    && mini_step_btn(ui, ("up", id), up_rect, "↑").clicked()
                                {
                                    move_step = Some((id, -1));
                                    arrow_clicked = true;
                                }
                                if idx + 1 < count
                                    && mini_step_btn(ui, ("dn", id), dn_rect, "↓").clicked()
                                {
                                    move_step = Some((id, 1));
                                    arrow_clicked = true;
                                }
                            }

                            if !arrow_clicked {
                                if row_resp.clicked() {
                                    clicked_id = Some(id);
                                }
                                if row_resp.drag_started_by(PointerButton::Primary) {
                                    self.sidebar_drag_id = Some(id);
                                }
                            }
                        }

                        if pointer_released {
                            self.sidebar_drag_id = None;
                        } else if self.sidebar_drag_id.is_some() {
                            ctx.set_cursor_icon(CursorIcon::Grabbing);
                        }
                    });

                if let Some(id) = clicked_id {
                    if self.doc.selected != Some(id) {
                        self.crop_mode = false;
                    }
                    self.doc.selected = Some(id);
                }
                if let Some((id, delta)) = move_step {
                    self.remember();
                    if self.doc.move_item_step(id, delta) {
                        self.pending_fit = true;
                        self.mark_dirty();
                    }
                }
                if let Some((from_id, to_id)) = reorder_pair {
                    self.remember();
                    if self.doc.reorder(from_id, to_id) {
                        self.pending_fit = true;
                        self.mark_dirty();
                    }
                }

                ui.add_space(6.0);

                // Dashed add-more dropzone button.
                let dz_w = ui.available_width();
                let (dz_rect, dz_resp) =
                    ui.allocate_exact_size(vec2(dz_w, 48.0), Sense::click());
                let dz_resp = dz_resp.on_hover_cursor(CursorIcon::PointingHand);
                let dz_fill = if dz_resp.hovered() {
                    theme::ACCENT_SOFT
                } else {
                    theme::CARD
                };
                ui.painter().rect(
                    dz_rect,
                    CornerRadius::same(theme::CONTROL_RADIUS),
                    dz_fill,
                    theme::stroke(1.0, theme::ACCENT_BORDER),
                    StrokeKind::Inside,
                );
                ui.painter().text(
                    pos2(dz_rect.center().x, dz_rect.top() + 16.0),
                    Align2::CENTER_CENTER,
                    "＋ 拖入或添加图片",
                    FontId::proportional(12.5),
                    theme::ACCENT,
                );
                ui.painter().text(
                    pos2(dz_rect.center().x, dz_rect.top() + 34.0),
                    Align2::CENTER_CENTER,
                    "支持 Ctrl + V 粘贴",
                    FontId::proportional(11.0),
                    theme::TEXT_MUTED,
                );
                if dz_resp.clicked() {
                    self.intent = Some(Intent::PickImages);
                    *wake = true;
                }

                // Bottom-anchored layout controls & contextual tips.
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;

                    ui.add(
                        egui::Label::new(theme::faint("仅在本地处理成品像素，不含原图来源路径"))
                            .wrap()
                            .selectable(false),
                    );

                    let tip = if self.crop_mode {
                        "拖动图片四边的绿色手柄调整裁剪。按 Enter 完成，双击图片也可切换裁剪。"
                    } else {
                        match self.doc.mode {
                            LayoutMode::Free => {
                                "拖动图片靠近另一张时自动对齐边缘和中心（按住 Alt 暂停）。拖右下角缩放。"
                            }
                            LayoutMode::Vertical => {
                                "拖动接缝旁手柄可分别裁掉上图底部或下图顶部。「自由」保留原位，「按此排法转自由」保留当前排法。"
                            }
                            LayoutMode::Horizontal => {
                                "拖动图片或右侧列表可交换顺序，接缝手柄可直接裁边。切回「自由」保留原位。"
                            }
                            LayoutMode::Grid => {
                                "直接拖动图片或右侧列表交换顺序。切回「自由」保留原来的自由排布。"
                            }
                        }
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(tip).size(11.5).color(theme::TEXT_MUTED),
                        )
                        .wrap()
                        .selectable(false),
                    );
                    ui.separator();

                    if matches!(self.doc.mode, LayoutMode::Vertical | LayoutMode::Horizontal) {
                        let sizing_label = if self.doc.natural_sizing {
                            "原大居中 ▾"
                        } else if self.doc.mode == LayoutMode::Vertical {
                            "统一宽度 ▾"
                        } else {
                            "统一高度 ▾"
                        };
                        if ui
                            .add(
                                theme::secondary_button(sizing_label)
                                    .min_size(vec2(ui.available_width(), 28.0)),
                            )
                            .on_hover_text("切换原大居中或统一尺寸")
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.remember();
                            self.doc.natural_sizing = !self.doc.natural_sizing;
                            self.pending_fit = true;
                            self.mark_dirty();
                        }
                    }

                    if self.doc.mode != LayoutMode::Free && !self.doc.items.is_empty() && ui
                            .add(
                                theme::secondary_button("按此排法转自由")
                                    .min_size(vec2(ui.available_width(), 28.0)),
                            )
                            .on_hover_text("保留当前排法并转为可单独移动、缩放的自由画布，可撤销")
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                        self.flatten_to_free();
                    }
                });
            });
    }

    fn ui_canvas(&mut self, ctx: &Context, wake: &mut bool) {
        let mut canvas_rect = Rect::NOTHING;

        egui::CentralPanel::default()
            .frame(Frame::new().fill(CANVAS_BG).inner_margin(Margin::same(0)))
            .show(ctx, |ui| {
                canvas_rect = ui.max_rect();
                if self.pending_fit {
                    self.fit_viewport(canvas_rect.size());
                    self.pending_fit = false;
                } else if (self.last_canvas_size - canvas_rect.size()).length() > 1.0
                    && !self.doc.items.is_empty()
                    && self.drag.is_none()
                {
                    let delta = (canvas_rect.size() - self.last_canvas_size) * 0.5;
                    self.pan += delta;
                }
                self.last_canvas_size = canvas_rect.size();

                let painter = ui.painter().with_clip_rect(canvas_rect);
                draw_canvas_grid(&painter, canvas_rect);

                let rects = self.doc.layout();
                let seam_handles = self.compute_seam_handles(canvas_rect, &rects);

                // Canvas pointer & wheel interaction (only when no modal is open).
                let canvas_resp = ui.interact(
                    canvas_rect,
                    ui.id().with("orbment-collage-canvas"),
                    Sense::click_and_drag(),
                );
                if self.confirm.is_none() {
                    self.handle_canvas_interaction(
                        ctx,
                        canvas_rect,
                        &canvas_resp,
                        &rects,
                        &seam_handles,
                    );
                }

                // Recompute layout after pointer updates for zero-frame-lag rendering.
                let rects = self.doc.layout();
                let seam_handles = self.compute_seam_handles(canvas_rect, &rects);

                if rects.is_empty() {
                    painter.text(
                        canvas_rect.center() - vec2(0.0, 12.0),
                        Align2::CENTER_CENTER,
                        "拖入图片、点击「加图」，或按 Ctrl + V 粘贴",
                        FontId::proportional(16.0),
                        theme::TEXT_MUTED,
                    );
                    painter.text(
                        canvas_rect.center() + vec2(0.0, 16.0),
                        Align2::CENTER_CENTER,
                        "支持自由排版、竖拼、横拼、网格与独立裁剪",
                        FontId::proportional(12.5),
                        theme::TEXT_FAINT,
                    );
                } else {
                    self.paint_items(ctx, &painter, canvas_rect, &rects);
                    self.paint_seam_handles(&painter, &seam_handles);
                    self.paint_snap_guides(&painter, canvas_rect);
                }
            });

        // Floating canvas overlays (rendered in Foreground so clicks never pass through to canvas).
        if canvas_rect.width() > 60.0 && canvas_rect.height() > 60.0 {
            self.ui_floating_props(ctx, canvas_rect);
            self.ui_floating_zoom(ctx, canvas_rect);
            self.ui_toast(ctx, canvas_rect);
        }
        let _ = wake;
    }

    fn world_to_screen(&self, canvas_rect: Rect, x: f32, y: f32) -> Pos2 {
        pos2(
            canvas_rect.min.x + x * self.zoom + self.pan.x,
            canvas_rect.min.y + y * self.zoom + self.pan.y,
        )
    }

    fn screen_to_world(&self, canvas_rect: Rect, pos: Pos2) -> Pos2 {
        pos2(
            (pos.x - canvas_rect.min.x - self.pan.x) / self.zoom,
            (pos.y - canvas_rect.min.y - self.pan.y) / self.zoom,
        )
    }

    fn item_screen_rect(&self, canvas_rect: Rect, rect: &LayoutRect) -> Rect {
        let min = self.world_to_screen(canvas_rect, rect.x, rect.y);
        Rect::from_min_size(min, vec2(rect.w * self.zoom, rect.h * self.zoom))
    }

    fn compute_seam_handles(&self, canvas_rect: Rect, rects: &[LayoutRect]) -> Vec<SeamHandle> {
        let mut out = Vec::new();
        if rects.len() < 2 {
            return out;
        }
        match self.doc.mode {
            LayoutMode::Vertical => {
                for j in 0..rects.len() - 1 {
                    let upper = &rects[j];
                    let lower = &rects[j + 1];
                    let sr = self.item_screen_rect(canvas_rect, upper);
                    let seam_y = sr.bottom();
                    if seam_y < canvas_rect.top() - 28.0 || seam_y > canvas_rect.bottom() + 28.0 {
                        continue;
                    }
                    let btn_w = 72.0;
                    let btn_h = 22.0;
                    let x = (sr.right() + 10.0)
                        .min(canvas_rect.right() - btn_w - 10.0)
                        .max(canvas_rect.left() + 10.0);
                    out.push(SeamHandle {
                        rect: Rect::from_min_size(
                            pos2(x, seam_y - btn_h - 2.0),
                            vec2(btn_w, btn_h),
                        ),
                        label: "↑ 裁上图",
                        item_id: upper.id,
                        edge: CropEdge::Bottom,
                        layout_scale: upper.scale,
                    });
                    out.push(SeamHandle {
                        rect: Rect::from_min_size(pos2(x, seam_y + 2.0), vec2(btn_w, btn_h)),
                        label: "↓ 裁下图",
                        item_id: lower.id,
                        edge: CropEdge::Top,
                        layout_scale: lower.scale,
                    });
                }
            }
            LayoutMode::Horizontal => {
                for j in 0..rects.len() - 1 {
                    let left = &rects[j];
                    let right = &rects[j + 1];
                    let sr = self.item_screen_rect(canvas_rect, left);
                    let seam_x = sr.right();
                    if seam_x < canvas_rect.left() - 60.0 || seam_x > canvas_rect.right() + 60.0 {
                        continue;
                    }
                    let btn_w = 68.0;
                    let btn_h = 22.0;
                    let y = (sr.bottom() + 10.0)
                        .min(canvas_rect.bottom() - btn_h - 54.0)
                        .max(canvas_rect.top() + 52.0);
                    out.push(SeamHandle {
                        rect: Rect::from_min_size(
                            pos2(seam_x - btn_w - 2.0, y),
                            vec2(btn_w, btn_h),
                        ),
                        label: "← 裁左图",
                        item_id: left.id,
                        edge: CropEdge::Right,
                        layout_scale: left.scale,
                    });
                    out.push(SeamHandle {
                        rect: Rect::from_min_size(pos2(seam_x + 2.0, y), vec2(btn_w, btn_h)),
                        label: "→ 裁右图",
                        item_id: right.id,
                        edge: CropEdge::Left,
                        layout_scale: right.scale,
                    });
                }
            }
            LayoutMode::Free | LayoutMode::Grid => {}
        }
        out
    }

    fn active_crop_handles(
        &self,
        canvas_rect: Rect,
        rects: &[LayoutRect],
    ) -> [(CropEdge, Rect); 4] {
        let Some(sel_id) = self.doc.selected else {
            return [
                (CropEdge::Left, Rect::NOTHING),
                (CropEdge::Right, Rect::NOTHING),
                (CropEdge::Top, Rect::NOTHING),
                (CropEdge::Bottom, Rect::NOTHING),
            ];
        };
        let Some(r) = rects.iter().find(|r| r.id == sel_id) else {
            return [
                (CropEdge::Left, Rect::NOTHING),
                (CropEdge::Right, Rect::NOTHING),
                (CropEdge::Top, Rect::NOTHING),
                (CropEdge::Bottom, Rect::NOTHING),
            ];
        };
        let sr = self.item_screen_rect(canvas_rect, r);
        [
            (
                CropEdge::Left,
                Rect::from_center_size(pos2(sr.left(), sr.center().y), vec2(12.0, 32.0)),
            ),
            (
                CropEdge::Right,
                Rect::from_center_size(pos2(sr.right(), sr.center().y), vec2(12.0, 32.0)),
            ),
            (
                CropEdge::Top,
                Rect::from_center_size(pos2(sr.center().x, sr.top()), vec2(32.0, 12.0)),
            ),
            (
                CropEdge::Bottom,
                Rect::from_center_size(pos2(sr.center().x, sr.bottom()), vec2(32.0, 12.0)),
            ),
        ]
    }

    fn active_scale_handle(&self, canvas_rect: Rect, rects: &[LayoutRect]) -> Option<(u64, Rect)> {
        if self.doc.mode != LayoutMode::Free || self.crop_mode {
            return None;
        }
        let sel_id = self.doc.selected?;
        let r = rects.iter().find(|r| r.id == sel_id)?;
        let sr = self.item_screen_rect(canvas_rect, r);
        Some((
            sel_id,
            Rect::from_center_size(sr.right_bottom(), vec2(16.0, 16.0)),
        ))
    }

    fn handle_canvas_interaction(
        &mut self,
        ctx: &Context,
        canvas_rect: Rect,
        canvas_resp: &egui::Response,
        rects: &[LayoutRect],
        seam_handles: &[SeamHandle],
    ) {
        let (hover_pos, space, alt, middle_down, primary_down, wheel_y) = ctx.input(|i| {
            let wheel_y: f32 = i
                .events
                .iter()
                .filter_map(|e| match e {
                    Event::MouseWheel { delta, .. } => Some(delta.y),
                    _ => None,
                })
                .sum();
            (
                i.pointer.hover_pos().or_else(|| i.pointer.latest_pos()),
                i.key_down(Key::Space),
                i.modifiers.alt,
                i.pointer.button_down(PointerButton::Middle),
                i.pointer.primary_down(),
                wheel_y,
            )
        });

        // Mouse wheel zooms toward cursor when hovering canvas.
        if wheel_y.abs() > 0.0
            && hover_pos.is_some_and(|p| canvas_rect.contains(p))
            && canvas_resp.hovered()
        {
            let pivot = hover_pos.unwrap() - canvas_rect.min;
            let factor = if wheel_y > 0.0 { 1.13 } else { 1.0 / 1.13 };
            self.zoom_by(factor, pivot);
        }

        // Double click on an item toggles crop mode (only if no drag occurred).
        if canvas_resp.double_clicked()
            && self.drag.as_ref().is_none_or(|d| !d.modified)
            && let Some(pos) = hover_pos
            && let Some(hit) = rects
                .iter()
                .rev()
                .find(|r| self.item_screen_rect(canvas_rect, r).contains(pos))
        {
            self.drag = None;
            self.doc.selected = Some(hit.id);
            self.crop_mode = !self.crop_mode;
            return;
        }

        // Start drag when primary or middle button is pressed on the canvas area.
        let started_primary = canvas_resp.drag_started_by(PointerButton::Primary)
            || (canvas_resp.is_pointer_button_down_on() && primary_down && self.drag.is_none());
        let started_middle = canvas_resp.drag_started_by(PointerButton::Middle)
            || (canvas_resp.hovered() && middle_down && self.drag.is_none());

        if (started_primary || started_middle)
            && self.drag.is_none()
            && let Some(pos) = ctx
                .input(|i| {
                    i.pointer
                        .press_origin()
                        .or_else(|| i.pointer.interact_pos())
                })
                .filter(|p| canvas_rect.contains(*p))
        {
            let kind = if started_middle || space {
                DragKind::Pan {
                    start_pan: self.pan,
                }
            } else if let Some(seam) = seam_handles.iter().find(|s| s.rect.contains(pos)) {
                if self.doc.selected != Some(seam.item_id) {
                    self.crop_mode = false;
                }
                self.doc.selected = Some(seam.item_id);
                let orig = self.doc.item(seam.item_id).cloned().unwrap();
                DragKind::Crop {
                    id: seam.item_id,
                    orig,
                    edge: seam.edge,
                    layout_scale: seam.layout_scale,
                }
            } else if self.crop_mode
                && let Some((edge, _)) = self
                    .active_crop_handles(canvas_rect, rects)
                    .into_iter()
                    .find(|(_, r)| r.expand(4.0).contains(pos))
                && let Some(sel_id) = self.doc.selected
                && let Some(layout_r) = rects.iter().find(|r| r.id == sel_id)
                && let Some(orig) = self.doc.item(sel_id).cloned()
            {
                DragKind::Crop {
                    id: sel_id,
                    orig,
                    edge,
                    layout_scale: layout_r.scale,
                }
            } else if let Some((sel_id, handle_rect)) = self.active_scale_handle(canvas_rect, rects)
                && handle_rect.expand(4.0).contains(pos)
                && let Some(orig) = self.doc.item(sel_id).cloned()
            {
                DragKind::Scale { id: sel_id, orig }
            } else if let Some(hit) = rects
                .iter()
                .rev()
                .find(|r| self.item_screen_rect(canvas_rect, r).contains(pos))
            {
                if self.doc.selected != Some(hit.id) {
                    self.crop_mode = false;
                }
                self.doc.selected = Some(hit.id);
                if self.doc.mode == LayoutMode::Free {
                    let orig = self.doc.item(hit.id).cloned().unwrap();
                    DragKind::Move { id: hit.id, orig }
                } else {
                    DragKind::Order { id: hit.id }
                }
            } else {
                DragKind::Pan {
                    start_pan: self.pan,
                }
            };

            self.drag = Some(ActiveDrag {
                kind,
                start_pos: pos,
                current_pos: pos,
                modified: false,
            });
        }

        // Continue or finish active drag.
        if let Some(mut drag) = self.drag.take() {
            let pos = hover_pos.unwrap_or(drag.current_pos);
            drag.current_pos = pos;
            let delta_screen = pos - drag.start_pos;
            let still_down = match drag.kind {
                DragKind::Pan { .. } => primary_down || middle_down,
                _ => primary_down,
            };

            self.snap_guides.clear();

            if still_down {
                match &drag.kind {
                    DragKind::Pan { start_pan } => {
                        self.pan = *start_pan + delta_screen;
                    }
                    DragKind::Move { id, orig } => {
                        if drag.modified || delta_screen.length() >= DRAG_START_PX {
                            if !drag.modified {
                                self.remember();
                                self.doc.bring_to_front(*id);
                                drag.modified = true;
                                self.mark_dirty();
                            }
                            let dx = delta_screen.x / self.zoom;
                            let dy = delta_screen.y / self.zoom;
                            self.snap_guides =
                                self.doc.apply_move_drag(*id, orig, dx, dy, self.zoom, alt);
                        }
                    }
                    DragKind::Scale { id, orig } => {
                        if drag.modified || delta_screen.length() >= DRAG_START_PX {
                            if !drag.modified {
                                self.remember();
                                self.doc.bring_to_front(*id);
                                drag.modified = true;
                                self.mark_dirty();
                            }
                            let dx = delta_screen.x / self.zoom;
                            let dy = delta_screen.y / self.zoom;
                            self.doc.apply_scale_drag(*id, orig, dx, dy);
                        }
                    }
                    DragKind::Crop {
                        id,
                        orig,
                        edge,
                        layout_scale,
                    } => {
                        if drag.modified || delta_screen.length() >= DRAG_START_PX {
                            if !drag.modified {
                                self.remember();
                                drag.modified = true;
                                self.mark_dirty();
                            }
                            let dx = delta_screen.x / self.zoom;
                            let dy = delta_screen.y / self.zoom;
                            self.doc
                                .apply_crop_drag(*id, orig, *edge, dx, dy, *layout_scale);
                        }
                    }
                    DragKind::Order { .. } => {
                        if delta_screen.length() >= DRAG_START_PX {
                            drag.modified = true;
                        }
                    }
                }
                let cursor = match &drag.kind {
                    DragKind::Pan { .. } | DragKind::Move { .. } | DragKind::Order { .. } => {
                        CursorIcon::Grabbing
                    }
                    DragKind::Scale { .. } => CursorIcon::ResizeNwSe,
                    DragKind::Crop { edge, .. } => match edge {
                        CropEdge::Left | CropEdge::Right => CursorIcon::ResizeHorizontal,
                        CropEdge::Top | CropEdge::Bottom => CursorIcon::ResizeVertical,
                    },
                };
                ctx.set_cursor_icon(cursor);
                self.drag = Some(drag);
            } else {
                // Pointer released: commit order swap if dragging in structured layout mode.
                if let DragKind::Order { id } = drag.kind
                    && drag.modified
                {
                    let world = self.screen_to_world(canvas_rect, pos);
                    if let Some(target) = rects.iter().find(|r| {
                        world.x >= r.x
                            && world.y >= r.y
                            && world.x < r.x + r.w
                            && world.y < r.y + r.h
                    }) && target.id != id
                    {
                        self.remember();
                        if self.doc.reorder(id, target.id) {
                            self.pending_fit = true;
                            self.mark_dirty();
                        }
                    }
                }
            }
            return;
        }

        // Hover cursor hints when idle.
        if canvas_resp.hovered()
            && let Some(pos) = hover_pos
            && canvas_rect.contains(pos)
        {
            if space {
                ctx.set_cursor_icon(CursorIcon::Grab);
            } else if let Some(seam) = seam_handles.iter().find(|s| s.rect.contains(pos)) {
                ctx.set_cursor_icon(match seam.edge {
                    CropEdge::Left | CropEdge::Right => CursorIcon::ResizeHorizontal,
                    CropEdge::Top | CropEdge::Bottom => CursorIcon::ResizeVertical,
                });
            } else if self.crop_mode
                && let Some((edge, _)) = self
                    .active_crop_handles(canvas_rect, rects)
                    .into_iter()
                    .find(|(_, r)| r.expand(4.0).contains(pos))
            {
                ctx.set_cursor_icon(match edge {
                    CropEdge::Left | CropEdge::Right => CursorIcon::ResizeHorizontal,
                    CropEdge::Top | CropEdge::Bottom => CursorIcon::ResizeVertical,
                });
            } else if let Some((_, handle_rect)) = self.active_scale_handle(canvas_rect, rects)
                && handle_rect.expand(4.0).contains(pos)
            {
                ctx.set_cursor_icon(CursorIcon::ResizeNwSe);
            } else if rects
                .iter()
                .any(|r| self.item_screen_rect(canvas_rect, r).contains(pos))
            {
                ctx.set_cursor_icon(CursorIcon::Grab);
            }
        }
    }

    fn paint_items(
        &mut self,
        ctx: &Context,
        painter: &egui::Painter,
        canvas_rect: Rect,
        rects: &[LayoutRect],
    ) {
        let order_drag = match &self.drag {
            Some(ActiveDrag {
                kind: DragKind::Order { id },
                start_pos,
                current_pos,
                modified: true,
            }) => Some((*id, *current_pos - *start_pos)),
            _ => None,
        };

        for rect in rects {
            let item = self.doc.items[rect.index].clone();
            let mut screen_rect = self.item_screen_rect(canvas_rect, rect);
            let is_order_dragging = order_drag.is_some_and(|(id, _)| id == item.id);
            if let Some((_, offset)) = order_drag.filter(|(id, _)| *id == item.id) {
                screen_rect = screen_rect.translate(offset);
            }
            if !screen_rect.intersects(canvas_rect.expand(40.0)) {
                continue;
            }

            // Soft elevation shadow.
            painter.rect_filled(
                screen_rect.translate(vec2(0.0, 3.0)),
                CornerRadius::same(2),
                Color32::from_black_alpha(18),
            );
            painter.rect_filled(screen_rect, CornerRadius::ZERO, Color32::WHITE);

            if let Some(tex_id) = self.ensure_texture(ctx, item.id) {
                let u0 = item.crop_l as f32 / item.width.max(1) as f32;
                let u1 = (item.width.saturating_sub(item.crop_r)) as f32 / item.width.max(1) as f32;
                let v0 = item.crop_t as f32 / item.height.max(1) as f32;
                let v1 =
                    (item.height.saturating_sub(item.crop_b)) as f32 / item.height.max(1) as f32;
                let uv = Rect::from_min_max(pos2(u0, v0), pos2(u1, v1));
                let tint = if is_order_dragging {
                    Color32::from_white_alpha(205)
                } else {
                    Color32::WHITE
                };
                painter.image(tex_id, screen_rect, uv, tint);
            }

            let active = self.doc.selected == Some(item.id);
            if active {
                // Show faint full-image outline while cropping so headroom is visible.
                if self.crop_mode && item.is_cropped() {
                    let s = rect.scale * self.zoom;
                    let full_min = pos2(
                        screen_rect.left() - item.crop_l as f32 * s,
                        screen_rect.top() - item.crop_t as f32 * s,
                    );
                    let full_rect = Rect::from_min_size(
                        full_min,
                        vec2(item.width as f32 * s, item.height as f32 * s),
                    );
                    painter.rect_stroke(
                        full_rect,
                        CornerRadius::ZERO,
                        theme::stroke(1.0, Color32::from_rgba_unmultiplied(0x13, 0x7d, 0x64, 110)),
                        StrokeKind::Outside,
                    );
                }

                painter.rect_stroke(
                    screen_rect,
                    CornerRadius::ZERO,
                    theme::stroke(2.0, ACTIVE_OUTLINE),
                    StrokeKind::Outside,
                );

                if self.crop_mode {
                    for (_, handle_rect) in self.active_crop_handles(canvas_rect, rects) {
                        painter.rect(
                            handle_rect,
                            CornerRadius::same(4),
                            HANDLE_ACCENT,
                            theme::stroke(2.0, Color32::WHITE),
                            StrokeKind::Outside,
                        );
                    }
                } else if self.doc.mode == LayoutMode::Free {
                    let knob = Rect::from_center_size(screen_rect.right_bottom(), vec2(13.0, 13.0));
                    painter.rect(
                        knob,
                        CornerRadius::same(4),
                        Color32::WHITE,
                        theme::stroke(2.0, HANDLE_ACCENT),
                        StrokeKind::Inside,
                    );
                }
            }
        }
    }

    fn paint_seam_handles(&self, painter: &egui::Painter, handles: &[SeamHandle]) {
        for handle in handles {
            painter.rect(
                handle.rect,
                CornerRadius::same(6),
                theme::BG,
                theme::stroke(1.0, theme::ACCENT_BORDER),
                StrokeKind::Inside,
            );
            painter.text(
                handle.rect.center(),
                Align2::CENTER_CENTER,
                handle.label,
                FontId::proportional(11.5),
                theme::ACCENT,
            );
        }
    }

    fn paint_snap_guides(&self, painter: &egui::Painter, canvas_rect: Rect) {
        let guide_stroke = theme::stroke(1.2, SNAP_GUIDE_COLOR);
        for guide in &self.snap_guides {
            match *guide {
                SnapGuide::Vertical(wx) => {
                    let sx = canvas_rect.min.x + wx * self.zoom + self.pan.x;
                    painter.vline(sx, canvas_rect.top()..=canvas_rect.bottom(), guide_stroke);
                }
                SnapGuide::Horizontal(wy) => {
                    let sy = canvas_rect.min.y + wy * self.zoom + self.pan.y;
                    painter.hline(canvas_rect.left()..=canvas_rect.right(), sy, guide_stroke);
                }
            }
        }
    }

    fn ui_floating_props(&mut self, ctx: &Context, canvas_rect: Rect) {
        let has_sel = self.doc.selected_item().is_some();
        let is_cropped = self
            .doc
            .selected_item()
            .is_some_and(CollageItem::is_cropped);
        Area::new(Id::new("orbment-collage-props"))
            .order(Order::Middle)
            .fixed_pos(canvas_rect.left_top() + vec2(12.0, 12.0))
            .movable(false)
            .show(ctx, |ui| {
                floating_pill_frame().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if ui
                            .add_enabled(
                                self.history.can_undo(),
                                theme::small_button("↶ 撤销").min_size(vec2(54.0, 26.0)),
                            )
                            .on_hover_text("撤销 (Ctrl+Z)")
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.do_undo();
                        }
                        if ui
                            .add_enabled(
                                self.history.can_redo(),
                                theme::small_button("↷ 重做").min_size(vec2(54.0, 26.0)),
                            )
                            .on_hover_text("重做 (Ctrl+Y)")
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.do_redo();
                        }
                        ui.separator();
                        let crop_kind = if self.crop_mode {
                            ButtonKind::ChipSelected
                        } else {
                            ButtonKind::Small
                        };
                        if ui
                            .add_enabled(
                                has_sel,
                                IconButton::new(
                                    crop_kind,
                                    if self.crop_mode {
                                        "完成裁剪"
                                    } else {
                                        "裁剪"
                                    },
                                )
                                .min_size(vec2(52.0, 26.0)),
                            )
                            .on_hover_text("切换四边裁剪手柄（也可双击图片）")
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.crop_mode = !self.crop_mode;
                        }
                        if ui
                            .add_enabled(
                                is_cropped,
                                theme::small_button("还原裁剪").min_size(vec2(64.0, 26.0)),
                            )
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.restore_selected_crop();
                        }
                        if ui
                            .add_enabled(
                                has_sel,
                                theme::danger_button("移除").min_size(vec2(48.0, 26.0)),
                            )
                            .on_hover_text("移出画布 (Delete)")
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.delete_selected();
                        }
                    });
                });
            });
    }

    fn ui_floating_zoom(&mut self, ctx: &Context, canvas_rect: Rect) {
        Area::new(Id::new("orbment-collage-zoom"))
            .order(Order::Middle)
            .pivot(Align2::RIGHT_BOTTOM)
            .fixed_pos(canvas_rect.right_bottom() - vec2(12.0, 12.0))
            .movable(false)
            .show(ctx, |ui| {
                floating_pill_frame().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let center = canvas_rect.size() * 0.5;
                        if ui
                            .add(theme::small_button("−").min_size(vec2(26.0, 24.0)))
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.zoom_by(0.8, center);
                        }
                        ui.add_sized(
                            vec2(44.0, 24.0),
                            egui::Label::new(theme::muted(format!(
                                "{}%",
                                (self.zoom * 100.0).round() as i32
                            )))
                            .selectable(false),
                        );
                        if ui
                            .add(theme::small_button("＋").min_size(vec2(26.0, 24.0)))
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.zoom_by(1.25, center);
                        }
                        if ui
                            .add(theme::small_button("适应画布").min_size(vec2(62.0, 24.0)))
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.fit_viewport(canvas_rect.size());
                        }
                    });
                });
            });
    }

    fn ui_toast(&mut self, ctx: &Context, canvas_rect: Rect) {
        let now = Instant::now();
        let Some((text, expires)) = self.toast.as_ref() else {
            return;
        };
        if now >= *expires {
            self.toast = None;
            return;
        }
        ctx.request_repaint_after(expires.saturating_duration_since(now));
        let text = text.clone();
        Area::new(Id::new("orbment-collage-toast"))
            .order(Order::Tooltip)
            .pivot(Align2::CENTER_BOTTOM)
            .fixed_pos(pos2(canvas_rect.center().x, canvas_rect.bottom() - 14.0))
            .interactable(false)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(TOAST_BG)
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::symmetric(16, 8))
                    .shadow(Shadow {
                        offset: [0, 4],
                        blur: 14,
                        spread: 0,
                        color: Color32::from_black_alpha(36),
                    })
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(text).size(13.0).color(Color32::WHITE))
                                .selectable(false),
                        );
                    });
            });
    }

    fn ui_confirm_modal(&mut self, ctx: &Context, wake: &mut bool) {
        let Some(confirm) = self.confirm.clone() else {
            return;
        };
        let screen = ctx.screen_rect();
        // Scrim blocks pointer events underneath (Tooltip sits below Foreground modal).
        Area::new(Id::new("orbment-collage-scrim"))
            .order(Order::Tooltip)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter()
                    .rect_filled(rect, CornerRadius::ZERO, Color32::from_black_alpha(64));
            });

        let (title, body, save_label, discard_label) = match &confirm {
            PendingConfirm::Close => (
                "拼图尚未保存",
                "关闭窗口将清空当前画布并释放纹理。是否先保存为拼图工程？",
                "保存工程并关闭",
                "不保存直接关闭",
            ),
            PendingConfirm::OpenProject(_) => (
                "当前拼图尚未保存",
                "打开其他工程会替换当前画布内容。是否先保存当前工程？",
                "保存当前工程",
                "放弃并打开",
            ),
        };

        Area::new(Id::new("orbment-collage-modal"))
            .order(Order::Foreground)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .movable(false)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(theme::BG)
                    .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(18))
                    .shadow(Shadow {
                        offset: [0, 8],
                        blur: 24,
                        spread: 0,
                        color: Color32::from_black_alpha(40),
                    })
                    .show(ui, |ui| {
                        ui.set_width(360.0);
                        ui.add(egui::Label::new(theme::strong(ui, title, 16.0)).selectable(false));
                        ui.add_space(6.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(body).size(13.0).color(theme::TEXT_MUTED),
                            )
                            .wrap()
                            .selectable(false),
                        );
                        ui.add_space(14.0);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if ui
                                .add(theme::primary_button(save_label).min_size(vec2(106.0, 30.0)))
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .clicked()
                            {
                                let then = match &confirm {
                                    PendingConfirm::Close => AfterSave::Close,
                                    PendingConfirm::OpenProject(path) => {
                                        AfterSave::OpenProject(path.clone())
                                    }
                                };
                                self.confirm = None;
                                self.intent = Some(Intent::SaveProject {
                                    save_as: false,
                                    then,
                                });
                                *wake = true;
                            }
                            if ui
                                .add(
                                    theme::danger_button(discard_label).min_size(vec2(100.0, 30.0)),
                                )
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.confirm = None;
                                match confirm {
                                    PendingConfirm::Close => {
                                        self.intent = Some(Intent::ConfirmCloseDiscard);
                                    }
                                    PendingConfirm::OpenProject(path) => {
                                        self.intent = Some(Intent::OpenProject(path));
                                    }
                                }
                                *wake = true;
                            }
                            if ui
                                .add(theme::secondary_button("取消").min_size(vec2(60.0, 30.0)))
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.confirm = None;
                            }
                        });
                    });
            });
    }
}

struct SeamHandle {
    rect: Rect,
    label: &'static str,
    item_id: u64,
    edge: CropEdge,
    layout_scale: f32,
}

#[derive(Clone, Copy)]
enum ChromeGlyph {
    Maximize,
    Restore,
    Close,
}

fn window_chrome_btn(ui: &mut Ui, glyph: ChromeGlyph, danger: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let fill = if resp.hovered() {
        if danger {
            theme::DANGER_BG
        } else {
            theme::CONTROL_HOVER
        }
    } else {
        Color32::TRANSPARENT
    };
    let fg = if resp.hovered() && danger {
        theme::DANGER
    } else {
        theme::TEXT_MUTED
    };
    ui.painter().rect_filled(rect, CornerRadius::same(6), fill);
    let c = rect.center();
    let s = theme::stroke(1.5, fg);
    match glyph {
        ChromeGlyph::Close => {
            ui.painter()
                .line_segment([c + vec2(-4.5, -4.5), c + vec2(4.5, 4.5)], s);
            ui.painter()
                .line_segment([c + vec2(4.5, -4.5), c + vec2(-4.5, 4.5)], s);
        }
        ChromeGlyph::Maximize => {
            ui.painter().rect_stroke(
                Rect::from_center_size(c, vec2(9.5, 9.5)),
                CornerRadius::same(1),
                s,
                StrokeKind::Middle,
            );
        }
        ChromeGlyph::Restore => {
            ui.painter().rect_stroke(
                Rect::from_center_size(c + vec2(-1.5, 1.5), vec2(7.5, 7.5)),
                CornerRadius::same(1),
                s,
                StrokeKind::Middle,
            );
            ui.painter().add(Shape::line(
                vec![
                    c + vec2(-1.5, -2.5),
                    c + vec2(-1.5, -5.0),
                    c + vec2(5.5, -5.0),
                    c + vec2(5.5, 2.0),
                    c + vec2(2.5, 2.0),
                ],
                s,
            ));
        }
    }
    resp
}

fn draw_brand_mark(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::hover());
    let p = |x: f32, y: f32| rect.min + vec2(x, y);
    let stroke = theme::stroke(1.5, theme::ACCENT);
    ui.painter().rect_stroke(
        Rect::from_min_max(p(2.0, 2.5), p(12.5, 15.0)),
        CornerRadius::same(3),
        stroke,
        StrokeKind::Middle,
    );
    ui.painter().rect(
        Rect::from_min_max(p(9.0, 9.0), p(21.5, 21.5)),
        CornerRadius::same(3),
        theme::ACCENT_SOFT,
        stroke,
        StrokeKind::Middle,
    );
}

fn draw_canvas_grid(painter: &egui::Painter, rect: Rect) {
    let step = 28.0;
    let grid_stroke = theme::stroke(1.0, CANVAS_GRID);
    let mut x = (rect.left() / step).ceil() * step;
    while x < rect.right() {
        painter.vline(x, rect.top()..=rect.bottom(), grid_stroke);
        x += step;
    }
    let mut y = (rect.top() / step).ceil() * step;
    while y < rect.bottom() {
        painter.hline(rect.left()..=rect.right(), y, grid_stroke);
        y += step;
    }
}

fn draw_resize_grip(painter: &egui::Painter, rect: Rect, color: Color32) {
    let s = theme::stroke(1.2, color);
    for inset in [3.0_f32, 7.0, 11.0] {
        painter.line_segment(
            [
                pos2(rect.right() - inset, rect.bottom() - 2.0),
                pos2(rect.right() - 2.0, rect.bottom() - inset),
            ],
            s,
        );
    }
}

fn floating_pill_frame() -> Frame {
    Frame::new()
        .fill(Color32::from_rgba_unmultiplied(
            theme::BG.r(),
            theme::BG.g(),
            theme::BG.b(),
            246,
        ))
        .stroke(theme::stroke(1.0, theme::CARD_BORDER))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(6, 4))
        .shadow(Shadow {
            offset: [0, 3],
            blur: 14,
            spread: 0,
            color: Color32::from_black_alpha(20),
        })
}

fn mini_step_btn(ui: &mut Ui, id_salt: (&str, u64), rect: Rect, label: &str) -> egui::Response {
    let resp = ui
        .interact(rect, ui.id().with(id_salt), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), theme::CONTROL_HOVER);
    }
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(11.5),
        if resp.hovered() {
            theme::ACCENT
        } else {
            theme::TEXT_MUTED
        },
    );
    resp
}

fn truncate_galley(
    ui: &Ui,
    text: &str,
    font: FontId,
    color: Color32,
    max_width: f32,
) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_width.max(1.0));
    ui.fonts(|fonts| fonts.layout_job(job))
}

fn cover_uv(w: u32, h: u32, cl: u32, cr: u32, ct: u32, cb: u32, target: Vec2) -> Rect {
    let fw = w.max(1) as f32;
    let fh = h.max(1) as f32;
    let u0 = cl as f32 / fw;
    let u1 = (w.saturating_sub(cr)).max(1) as f32 / fw;
    let v0 = ct as f32 / fh;
    let v1 = (h.saturating_sub(cb)).max(1) as f32 / fh;
    let cw = (w.saturating_sub(cl + cr)).max(1) as f32;
    let ch = (h.saturating_sub(ct + cb)).max(1) as f32;
    let src_aspect = cw / ch;
    let dst_aspect = (target.x / target.y.max(1.0)).max(0.01);
    if src_aspect > dst_aspect {
        let keep = dst_aspect / src_aspect;
        let pad = (u1 - u0) * (1.0 - keep) * 0.5;
        Rect::from_min_max(pos2(u0 + pad, v0), pos2(u1 - pad, v1))
    } else {
        let keep = src_aspect / dst_aspect;
        let pad = (v1 - v0) * (1.0 - keep) * 0.5;
        Rect::from_min_max(pos2(u0, v0 + pad), pos2(u1, v1 - pad))
    }
}

/// Converts a BGRA `CapturedImage` into an egui texture once (downsampling huge images on demand).
fn build_display_texture(ctx: &Context, id: u64, image: &CapturedImage) -> Option<TextureHandle> {
    image.validate().ok()?;
    let rgba = image.rgba();
    let color_image = if image.width > MAX_DISPLAY_EDGE || image.height > MAX_DISPLAY_EDGE {
        let src = RgbaImage::from_raw(image.width, image.height, rgba)?;
        let scale = (MAX_DISPLAY_EDGE as f32 / image.width as f32)
            .min(MAX_DISPLAY_EDGE as f32 / image.height as f32);
        let tw = ((image.width as f32 * scale).round() as u32).max(1);
        let th = ((image.height as f32 * scale).round() as u32).max(1);
        let thumb = image::imageops::resize(&src, tw, th, FilterType::Triangle);
        ColorImage::from_rgba_unmultiplied([tw as usize, th as usize], thumb.as_raw())
    } else {
        ColorImage::from_rgba_unmultiplied([image.width as usize, image.height as usize], &rgba)
    };
    Some(ctx.load_texture(
        format!("orbment-collage:{id}"),
        color_image,
        TextureOptions::LINEAR,
    ))
}
