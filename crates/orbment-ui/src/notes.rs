//! Borderless sticky-note editor surface and serialisable block model.

use crate::theme::{self, IconKind};
use egui::{
    Align, Align2, Area, Color32, Context, CornerRadius, CursorIcon, Event, FontId, Frame, Id,
    ImeEvent, Key, Layout, Margin, Modifiers, Order, PointerButton, Pos2, Rect, Response, RichText,
    ScrollArea, Sense, Shadow, Shape, StrokeKind, TextEdit, TextureHandle, TextureOptions, Ui,
    Vec2, pos2,
    text::{CCursor, CCursorRange},
    vec2,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::File,
    io::BufReader,
    path::{Component, Path, PathBuf},
};

const MAX_IMAGE_EDGE: u32 = 2048;
const MAX_IMAGE_DECODE_BYTES: u64 = 64 * 1024 * 1024;
const CONTENT_MARGIN_X: i8 = 14;
const CONTENT_MARGIN_Y: i8 = 12;
const COLLAPSED_MARGIN_X: i8 = 12;
const COLLAPSED_MARGIN_Y: i8 = 6;
const RESIZE_HANDLE_SIZE: f32 = 14.0;
const BLANK_TAIL_MIN_HEIGHT: f32 = 48.0;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum NoteBlock {
    Text(String),
    Image(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoteResponse {
    pub changed: bool,
    pub fold: bool,
    pub hide: bool,
    pub delete: bool,
    pub drag: bool,
    pub resize: bool,
}

enum CachedImage {
    Loaded(TextureHandle),
    Failed,
}

#[derive(Clone, Copy)]
enum NoteIcon {
    Grip,
    ChevronUp,
    Close,
    More,
}

pub struct NoteEditor {
    blocks: Vec<NoteBlock>,
    dir: PathBuf,
    textures: HashMap<String, CachedImage>,
    focus_block: Option<usize>,
    focus_cursor_end: bool,
    scroll_to_bottom: bool,
    more_menu_open: bool,
    confirm_delete: bool,
    composing: bool,
}

impl NoteEditor {
    pub fn new(mut blocks: Vec<NoteBlock>, dir: PathBuf) -> Self {
        let is_blank = blocks.is_empty()
            || blocks
                .iter()
                .all(|block| matches!(block, NoteBlock::Text(text) if text.is_empty()));
        ensure_editable_blocks(&mut blocks);
        Self {
            blocks,
            dir,
            textures: HashMap::new(),
            focus_block: is_blank.then_some(0),
            focus_cursor_end: is_blank,
            scroll_to_bottom: false,
            more_menu_open: false,
            confirm_delete: false,
            composing: false,
        }
    }

    /// Renderer texture IDs cannot be reused when the hidden window is recreated.
    pub fn unload(&mut self) {
        self.textures.clear();
        self.confirm_delete = false;
        self.more_menu_open = false;
        self.composing = false;
    }

    pub fn blocks(&self) -> &[NoteBlock] {
        &self.blocks
    }

    pub fn append(&mut self, block: NoteBlock) {
        match block {
            NoteBlock::Text(text) => {
                if let Some(NoteBlock::Text(last)) = self.blocks.last_mut() {
                    if last.is_empty() {
                        *last = text;
                    } else if !text.is_empty() {
                        if !last.ends_with('\n') {
                            last.push('\n');
                        }
                        last.push_str(&text);
                    }
                } else {
                    self.blocks.push(NoteBlock::Text(text));
                }
                self.scroll_to_bottom = true;
            }
            NoteBlock::Image(name) => {
                if matches!(self.textures.get(&name), Some(CachedImage::Failed)) {
                    self.textures.remove(&name);
                }
                if matches!(self.blocks.last(), Some(NoteBlock::Text(last)) if last.is_empty()) {
                    self.blocks.pop();
                }
                self.blocks.push(NoteBlock::Image(name));
                self.blocks.push(NoteBlock::Text(String::new()));
                self.focus_block = Some(self.blocks.len() - 1);
                self.focus_cursor_end = true;
                self.scroll_to_bottom = true;
            }
        }
    }

    pub fn ui(&mut self, ctx: &Context, collapsed: bool) -> NoteResponse {
        let mut out = NoteResponse::default();
        self.track_ime(ctx);
        if collapsed {
            self.more_menu_open = false;
            self.confirm_delete = false;
            self.ui_collapsed(ctx, &mut out);
        } else {
            self.ui_expanded(ctx, &mut out);
        }
        out
    }

    fn track_ime(&mut self, ctx: &Context) {
        ctx.input(|input| {
            for event in &input.events {
                if let Event::Ime(ime) = event {
                    match ime {
                        ImeEvent::Enabled | ImeEvent::Preedit(_) => self.composing = true,
                        ImeEvent::Commit(_) | ImeEvent::Disabled => self.composing = false,
                    }
                }
            }
        });
    }

    fn remove_image(&mut self, index: usize) {
        if index >= self.blocks.len() {
            return;
        }
        let removed = self.blocks.remove(index);
        if let NoteBlock::Image(name) = removed {
            let still_used = self
                .blocks
                .iter()
                .any(|block| matches!(block, NoteBlock::Image(other) if other == &name));
            if !still_used {
                self.textures.remove(&name);
            }
        }
        if index > 0
            && index < self.blocks.len()
            && matches!(self.blocks[index - 1], NoteBlock::Text(_))
            && matches!(self.blocks[index], NoteBlock::Text(_))
            && let NoteBlock::Text(right) = self.blocks.remove(index)
            && let NoteBlock::Text(left) = &mut self.blocks[index - 1]
        {
            if left.is_empty() {
                *left = right;
            } else if !right.is_empty() {
                if !left.ends_with('\n') {
                    left.push('\n');
                }
                left.push_str(&right);
            }
        }
        ensure_editable_blocks(&mut self.blocks);
        let focus = index.min(self.blocks.len() - 1);
        if matches!(self.blocks[focus], NoteBlock::Text(_)) {
            self.focus_block = Some(focus);
            self.focus_cursor_end = true;
        } else if focus > 0 && matches!(self.blocks[focus - 1], NoteBlock::Text(_)) {
            self.focus_block = Some(focus - 1);
            self.focus_cursor_end = true;
        }
    }

    fn ui_collapsed(&mut self, ctx: &Context, out: &mut NoteResponse) {
        let screen = ctx.screen_rect();
        let window_hovered = ctx.input(|input| {
            input
                .pointer
                .hover_pos()
                .is_some_and(|pos| screen.contains(pos))
        });

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(theme::BG)
                    .inner_margin(Margin::symmetric(COLLAPSED_MARGIN_X, COLLAPSED_MARGIN_Y)),
            )
            .show(ctx, |ui| {
                let bar_rect = ui.max_rect();
                let bg_resp = ui.interact(
                    bar_rect,
                    ui.id().with("orbment-note-collapsed-bg"),
                    Sense::click(),
                );
                let mut button_rects = Vec::new();
                ui.allocate_ui_with_layout(
                    bar_rect.size(),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let expand = icon_action_button(
                            ui,
                            Some(IconKind::ChevronDown),
                            None,
                            theme::TEXT_MUTED,
                            Sense::click(),
                        )
                        .on_hover_text("展开")
                        .on_hover_cursor(CursorIcon::PointingHand);
                        button_rects.push(expand.rect);
                        if expand.clicked() {
                            out.fold = true;
                        }

                        if window_hovered {
                            let drag = icon_action_button(
                                ui,
                                None,
                                Some(NoteIcon::Grip),
                                theme::TEXT_FAINT,
                                Sense::drag(),
                            )
                            .on_hover_text("拖动")
                            .on_hover_cursor(CursorIcon::Grab);
                            button_rects.push(drag.rect);
                            if drag.drag_started_by(PointerButton::Primary) {
                                out.drag = true;
                            }
                        }

                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let (title, is_placeholder) = collapsed_title(&self.blocks);
                            let color = if is_placeholder {
                                theme::TEXT_FAINT
                            } else {
                                theme::TEXT
                            };
                            ui.add(
                                egui::Label::new(RichText::new(title).size(13.5).color(color))
                                    .truncate()
                                    .selectable(false),
                            );
                        });
                    },
                );

                let pointer_on_button = ctx.input(|input| {
                    input
                        .pointer
                        .interact_pos()
                        .is_some_and(|pos| button_rects.iter().any(|rect| rect.contains(pos)))
                });
                if !self.composing && !pointer_on_button && bg_resp.double_clicked() {
                    out.fold = true;
                }
            });
    }

    fn ui_expanded(&mut self, ctx: &Context, out: &mut NoteResponse) {
        let screen = ctx.screen_rect();
        let window_hovered = ctx.input(|input| {
            input
                .pointer
                .hover_pos()
                .is_some_and(|pos| screen.contains(pos))
        });
        let show_tools = window_hovered || self.more_menu_open || self.confirm_delete;

        let mut content_rects = Vec::new();
        let mut blank_double_clicked = false;
        let mut focus_tail_on_click = false;
        let mut remove_index = None;
        let pending_focus = self.focus_block;
        let pending_cursor_end = self.focus_cursor_end;
        let mut consumed_focus = false;

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(theme::BG)
                    .inner_margin(Margin::symmetric(CONTENT_MARGIN_X, CONTENT_MARGIN_Y)),
            )
            .show(ctx, |ui| {
                let bg_resp = ui.interact(screen, ui.id().with("orbment-note-bg"), Sense::click());

                let note_is_empty = matches!(
                    self.blocks.as_slice(),
                    [NoteBlock::Text(text)] if text.is_empty()
                );
                let block_count = self.blocks.len();

                ScrollArea::vertical()
                    .id_salt("orbment-note-scroll")
                    .auto_shrink([false, false])
                    .drag_to_scroll(false)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 8.0;

                        let mut last_block_rect = None;
                        for index in 0..block_count {
                            match &mut self.blocks[index] {
                                NoteBlock::Text(text) => {
                                    let edit_id = Id::new(("orbment-note-text", index));
                                    let should_focus = pending_focus == Some(index);
                                    if should_focus {
                                        ui.memory_mut(|memory| memory.request_focus(edit_id));
                                        consumed_focus = true;
                                    }
                                    let mut edit = TextEdit::multiline(text)
                                        .id(edit_id)
                                        .frame(false)
                                        .desired_width(f32::INFINITY)
                                        .desired_rows(1)
                                        .font(FontId::proportional(14.0))
                                        .text_color(theme::TEXT)
                                        .margin(Margin::same(0));
                                    if note_is_empty && index == 0 {
                                        edit = edit.hint_text(
                                            RichText::new("记点什么…")
                                                .size(14.0)
                                                .color(theme::TEXT_FAINT),
                                        );
                                    }
                                    let output = edit.show(ui);
                                    if should_focus && pending_cursor_end {
                                        let mut state = output.state;
                                        let end = CCursor::new(text.chars().count());
                                        state.cursor.set_char_range(Some(CCursorRange::one(end)));
                                        state.store(ctx, edit_id);
                                    }
                                    if output.response.changed() {
                                        out.changed = true;
                                    }
                                    content_rects.push(output.response.rect);
                                    last_block_rect = Some(output.response.rect);
                                }
                                NoteBlock::Image(name) => {
                                    let texture = load_or_get_texture(
                                        ctx,
                                        &self.dir,
                                        &mut self.textures,
                                        name,
                                    );
                                    let (rect, remove_clicked) =
                                        draw_image_block(ui, index, texture.as_ref());
                                    if remove_clicked {
                                        remove_index = Some(index);
                                    }
                                    content_rects.push(rect);
                                    last_block_rect = Some(rect);
                                }
                            }
                        }

                        if self.scroll_to_bottom {
                            if let Some(rect) = last_block_rect {
                                ui.scroll_to_rect(rect, Some(Align::BOTTOM));
                            }
                            self.scroll_to_bottom = false;
                        }

                        let tail_height = ui.available_height().max(BLANK_TAIL_MIN_HEIGHT);
                        let tail = ui.allocate_response(
                            vec2(ui.available_width().max(1.0), tail_height),
                            Sense::click(),
                        );
                        if tail.double_clicked() {
                            blank_double_clicked = true;
                        } else if tail.clicked() {
                            focus_tail_on_click = true;
                        }
                    });

                if bg_resp.double_clicked() {
                    blank_double_clicked = true;
                }
            });

        if consumed_focus {
            self.focus_block = None;
            self.focus_cursor_end = false;
        }

        let mut chrome_rects = Vec::new();
        if show_tools {
            let (toolbar_rect, menu_rect) = self.ui_hover_tools(ctx, out);
            if let Some(rect) = toolbar_rect {
                chrome_rects.push(rect);
            }
            if let Some(rect) = menu_rect {
                chrome_rects.push(rect);
            }
        }

        if let Some(rect) = self.ui_resize_handle(ctx, window_hovered, out) {
            chrome_rects.push(rect);
        }

        if let Some(index) = remove_index {
            self.remove_image(index);
            out.changed = true;
        }

        let pointer_on_protected = ctx.input(|input| {
            input.pointer.interact_pos().is_some_and(|pos| {
                content_rects.iter().any(|rect| rect.contains(pos))
                    || chrome_rects.iter().any(|rect| rect.contains(pos))
            })
        });

        if blank_double_clicked
            && !self.composing
            && !self.more_menu_open
            && !pointer_on_protected
            && !out.drag
            && !out.resize
        {
            out.fold = true;
        } else if focus_tail_on_click
            && !self.more_menu_open
            && !pointer_on_protected
            && let Some(last_text) = self
                .blocks
                .iter()
                .rposition(|block| matches!(block, NoteBlock::Text(_)))
        {
            self.focus_block = Some(last_text);
            self.focus_cursor_end = true;
        }
    }

    fn ui_hover_tools(
        &mut self,
        ctx: &Context,
        out: &mut NoteResponse,
    ) -> (Option<Rect>, Option<Rect>) {
        let mut more_btn_rect = None;
        let mut just_toggled_more = false;

        let toolbar_resp = Area::new(Id::new("orbment-note-tools"))
            .order(Order::Foreground)
            .anchor(Align2::RIGHT_TOP, vec2(-8.0, 6.0))
            .movable(false)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(
                        theme::CARD.r(),
                        theme::CARD.g(),
                        theme::CARD.b(),
                        242,
                    ))
                    .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                    .corner_radius(theme::INNER_RADIUS)
                    .inner_margin(Margin::symmetric(4, 3))
                    .shadow(Shadow {
                        offset: [0, 2],
                        blur: 8,
                        spread: 0,
                        color: Color32::from_black_alpha(16),
                    })
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 2.0;
                            let drag = icon_action_button(
                                ui,
                                None,
                                Some(NoteIcon::Grip),
                                theme::TEXT_MUTED,
                                Sense::drag(),
                            )
                            .on_hover_text("拖动")
                            .on_hover_cursor(CursorIcon::Grab);
                            if drag.drag_started_by(PointerButton::Primary) {
                                out.drag = true;
                            }

                            let fold = icon_action_button(
                                ui,
                                None,
                                Some(NoteIcon::ChevronUp),
                                theme::TEXT_MUTED,
                                Sense::click(),
                            )
                            .on_hover_text("折叠")
                            .on_hover_cursor(CursorIcon::PointingHand);
                            if fold.clicked() {
                                out.fold = true;
                            }

                            let hide = icon_action_button(
                                ui,
                                None,
                                Some(NoteIcon::Close),
                                theme::TEXT_MUTED,
                                Sense::click(),
                            )
                            .on_hover_text("隐藏")
                            .on_hover_cursor(CursorIcon::PointingHand);
                            if hide.clicked() {
                                out.hide = true;
                            }

                            let more = icon_action_button(
                                ui,
                                None,
                                Some(NoteIcon::More),
                                if self.more_menu_open {
                                    theme::ACCENT
                                } else {
                                    theme::TEXT_MUTED
                                },
                                Sense::click(),
                            )
                            .on_hover_text("更多")
                            .on_hover_cursor(CursorIcon::PointingHand);
                            more_btn_rect = Some(more.rect);
                            if more.clicked() {
                                self.more_menu_open = !self.more_menu_open;
                                self.confirm_delete = false;
                                just_toggled_more = true;
                            }
                        });
                    });
            });

        let toolbar_rect = Some(toolbar_resp.response.rect);
        let mut menu_rect = None;

        if self.more_menu_open {
            let menu_y = toolbar_resp.response.rect.bottom() + 4.0;
            let menu_resp = Area::new(Id::new("orbment-note-more-menu"))
                .order(Order::Foreground)
                .anchor(Align2::RIGHT_TOP, vec2(-8.0, menu_y))
                .movable(false)
                .show(ctx, |ui| {
                    Frame::new()
                        .fill(theme::BG)
                        .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                        .corner_radius(theme::CONTROL_RADIUS)
                        .inner_margin(Margin::same(8))
                        .shadow(Shadow {
                            offset: [0, 4],
                            blur: 14,
                            spread: 0,
                            color: Color32::from_black_alpha(24),
                        })
                        .show(ui, |ui| {
                            if !self.confirm_delete {
                                ui.set_min_width(112.0);
                                let delete_item = ui.add(
                                    theme::danger_button("删除便签")
                                        .icon(IconKind::Trash)
                                        .min_size(vec2(112.0, 28.0)),
                                );
                                if delete_item.clicked() {
                                    self.confirm_delete = true;
                                }
                            } else {
                                ui.set_max_width(184.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new("确认删除整张便签？")
                                            .size(12.5)
                                            .color(theme::TEXT),
                                    )
                                    .wrap()
                                    .selectable(false),
                                );
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    if ui
                                        .add(
                                            theme::danger_button("确认删除")
                                                .min_size(vec2(76.0, 26.0)),
                                        )
                                        .clicked()
                                    {
                                        out.delete = true;
                                        self.more_menu_open = false;
                                        self.confirm_delete = false;
                                    }
                                    if ui
                                        .add(
                                            theme::secondary_button("取消")
                                                .min_size(vec2(52.0, 26.0)),
                                        )
                                        .clicked()
                                    {
                                        self.more_menu_open = false;
                                        self.confirm_delete = false;
                                    }
                                });
                            }
                        });
                });
            let rect = menu_resp.response.rect;
            menu_rect = Some(rect);

            if !just_toggled_more {
                let escape_pressed = !self.composing
                    && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape));
                let clicked_outside = ctx.input(|input| {
                    input.pointer.any_pressed()
                        && input
                            .pointer
                            .press_origin()
                            .or_else(|| input.pointer.interact_pos())
                            .is_some_and(|pos| {
                                !rect.contains(pos)
                                    && more_btn_rect.is_none_or(|btn| !btn.contains(pos))
                            })
                });
                if escape_pressed || clicked_outside {
                    self.more_menu_open = false;
                    self.confirm_delete = false;
                }
            }
        }

        (toolbar_rect, menu_rect)
    }

    fn ui_resize_handle(
        &self,
        ctx: &Context,
        window_hovered: bool,
        out: &mut NoteResponse,
    ) -> Option<Rect> {
        let screen = ctx.screen_rect();
        if screen.width() < RESIZE_HANDLE_SIZE * 2.0 || screen.height() < RESIZE_HANDLE_SIZE * 2.0 {
            return None;
        }
        let area_resp = Area::new(Id::new("orbment-note-resize"))
            .order(Order::Foreground)
            .fixed_pos(screen.max - Vec2::splat(RESIZE_HANDLE_SIZE))
            .default_size(Vec2::splat(RESIZE_HANDLE_SIZE))
            .constrain(false)
            .movable(false)
            .show(ctx, |ui| {
                let (rect, response) =
                    ui.allocate_exact_size(Vec2::splat(RESIZE_HANDLE_SIZE), Sense::drag());
                let response = response.on_hover_cursor(CursorIcon::ResizeNwSe);
                if ctx.input(|i| {
                    i.pointer.primary_pressed()
                        && i.pointer.interact_pos().is_some_and(|p| rect.contains(p))
                }) {
                    out.resize = true;
                }
                if window_hovered || response.hovered() {
                    let color = if response.hovered() {
                        theme::TEXT_MUTED
                    } else {
                        theme::CONTROL_HOVER_BORDER
                    };
                    draw_resize_grip(ui.painter(), rect, color);
                }
            });
        Some(area_resp.response.rect)
    }
}

fn ensure_editable_blocks(blocks: &mut Vec<NoteBlock>) {
    if blocks.is_empty() || matches!(blocks.last(), Some(NoteBlock::Image(_))) {
        blocks.push(NoteBlock::Text(String::new()));
    }
}

fn safe_image_path(dir: &Path, name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains(['/', '\\', ':', '\0']) || matches!(name, "." | "..") {
        return None;
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Some(dir.join(name)),
        _ => None,
    }
}

fn load_or_get_texture(
    ctx: &Context,
    dir: &Path,
    cache: &mut HashMap<String, CachedImage>,
    name: &str,
) -> Option<TextureHandle> {
    if let Some(entry) = cache.get(name) {
        return match entry {
            CachedImage::Loaded(texture) => Some(texture.clone()),
            CachedImage::Failed => None,
        };
    }
    let loaded = load_png_texture(ctx, dir, name);
    let entry = match &loaded {
        Some(texture) => CachedImage::Loaded(texture.clone()),
        None => CachedImage::Failed,
    };
    cache.insert(name.to_owned(), entry);
    loaded
}

fn load_png_texture(ctx: &Context, dir: &Path, name: &str) -> Option<TextureHandle> {
    let path = safe_image_path(dir, name)?;
    let file = File::open(path).ok()?;
    let mut reader = image::ImageReader::with_format(BufReader::new(file), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_IMAGE_DECODE_BYTES);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    let rgba = if decoded.width() > MAX_IMAGE_EDGE || decoded.height() > MAX_IMAGE_EDGE {
        decoded.thumbnail(MAX_IMAGE_EDGE, MAX_IMAGE_EDGE).to_rgba8()
    } else {
        decoded.to_rgba8()
    };
    let color_image = egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    );
    Some(ctx.load_texture(
        format!("orbment-note-image:{name}"),
        color_image,
        TextureOptions::LINEAR,
    ))
}

fn fit_image_size(natural: Vec2, max_width: f32) -> Vec2 {
    if natural.x <= 0.0 || natural.y <= 0.0 || max_width <= 0.0 {
        return Vec2::ZERO;
    }
    let scale = (max_width / natural.x).min(1.0);
    natural * scale
}

fn draw_image_block(ui: &mut Ui, index: usize, texture: Option<&TextureHandle>) -> (Rect, bool) {
    let mut remove_clicked = false;
    let max_width = ui.available_width().max(1.0);
    if let Some(texture) = texture {
        let size = fit_image_size(texture.size_vec2(), max_width);
        let response = ui.add(
            egui::Image::new((texture.id(), size))
                .corner_radius(theme::INNER_RADIUS)
                .sense(Sense::click()),
        );
        let rect = response.rect;
        if ui.is_rect_visible(rect) {
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(theme::INNER_RADIUS),
                theme::stroke(1.0, theme::CARD_BORDER),
                StrokeKind::Inside,
            );
        }
        if ui.rect_contains_pointer(rect) {
            let btn_size = 20.0;
            let btn_rect = Rect::from_min_size(
                pos2(
                    (rect.right() - btn_size - 4.0).max(rect.left() + 2.0),
                    rect.top() + 4.0,
                ),
                Vec2::splat(btn_size),
            );
            let btn = ui
                .interact(
                    btn_rect,
                    ui.id().with(("orbment-note-img-remove", index)),
                    Sense::click(),
                )
                .on_hover_text("移除图片")
                .on_hover_cursor(CursorIcon::PointingHand);
            let (fill, border, fg) = if btn.hovered() {
                (theme::DANGER_BG, theme::DANGER, theme::DANGER)
            } else {
                (
                    Color32::from_rgba_unmultiplied(
                        theme::BG.r(),
                        theme::BG.g(),
                        theme::BG.b(),
                        230,
                    ),
                    theme::CARD_BORDER,
                    theme::TEXT_MUTED,
                )
            };
            ui.painter().rect(
                btn_rect,
                CornerRadius::same(5),
                fill,
                theme::stroke(1.0, border),
                StrokeKind::Inside,
            );
            draw_note_icon(ui.painter(), btn_rect.shrink(4.0), NoteIcon::Close, fg);
            if btn.clicked() {
                remove_clicked = true;
            }
        }
        response.context_menu(|ui| {
            if ui.button("移除图片").clicked() {
                remove_clicked = true;
                ui.close_menu();
            }
        });
        (rect, remove_clicked)
    } else {
        let frame_resp = Frame::new()
            .fill(theme::CARD)
            .stroke(theme::stroke(1.0, theme::CARD_BORDER))
            .corner_radius(theme::INNER_RADIUS)
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width((max_width - 20.0).max(1.0));
                ui.horizontal(|ui| {
                    theme::icon(ui, IconKind::Image, theme::TEXT_FAINT);
                    ui.add(egui::Label::new(theme::muted("图片无法加载")).selectable(false));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(theme::small_button("移除")).clicked() {
                            remove_clicked = true;
                        }
                    });
                });
            });
        (frame_resp.response.rect, remove_clicked)
    }
}

fn collapsed_title(blocks: &[NoteBlock]) -> (&str, bool) {
    let mut has_image = false;
    for block in blocks {
        match block {
            NoteBlock::Text(text) => {
                if let Some(line) = text.lines().map(str::trim).find(|line| !line.is_empty()) {
                    return (line, false);
                }
            }
            NoteBlock::Image(_) => has_image = true,
        }
    }
    if has_image {
        ("图片便签", true)
    } else {
        ("空白便签", true)
    }
}

fn icon_action_button(
    ui: &mut Ui,
    theme_icon: Option<IconKind>,
    note_icon: Option<NoteIcon>,
    color: Color32,
    sense: Sense,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(22.0, 22.0), sense);
    if ui.is_rect_visible(rect) {
        let fill = if response.hovered() {
            theme::CONTROL_HOVER
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().rect_filled(rect, CornerRadius::same(5), fill);
        let icon_rect = rect.shrink(4.5);
        if let Some(icon) = theme_icon {
            theme::draw_icon(ui.painter(), icon_rect, icon, color);
        } else if let Some(icon) = note_icon {
            draw_note_icon(ui.painter(), icon_rect, icon, color);
        }
    }
    response
}

fn draw_note_icon(painter: &egui::Painter, rect: Rect, icon: NoteIcon, color: Color32) {
    let side = rect.width().min(rect.height());
    let scale = side / 14.0;
    let origin = rect.center() - Vec2::splat(side * 0.5);
    let p = |x: f32, y: f32| -> Pos2 { origin + vec2(x, y) * scale };
    let stroke = theme::stroke(1.5, color);
    match icon {
        NoteIcon::Grip => {
            for x in [4.8, 9.2] {
                for y in [3.2, 7.0, 10.8] {
                    painter.circle_filled(p(x, y), 1.05 * scale, color);
                }
            }
        }
        NoteIcon::ChevronUp => {
            painter.add(Shape::line(
                vec![p(3.5, 8.8), p(7.0, 5.2), p(10.5, 8.8)],
                stroke,
            ));
        }
        NoteIcon::Close => {
            painter.line_segment([p(3.5, 3.5), p(10.5, 10.5)], stroke);
            painter.line_segment([p(10.5, 3.5), p(3.5, 10.5)], stroke);
        }
        NoteIcon::More => {
            for x in [3.0, 7.0, 11.0] {
                painter.circle_filled(p(x, 7.0), 1.15 * scale, color);
            }
        }
    }
}

fn draw_resize_grip(painter: &egui::Painter, rect: Rect, color: Color32) {
    let stroke = theme::stroke(1.25, color);
    painter.line_segment(
        [
            pos2(rect.right() - 10.0, rect.bottom() - 2.0),
            pos2(rect.right() - 2.0, rect.bottom() - 10.0),
        ],
        stroke,
    );
    painter.line_segment(
        [
            pos2(rect.right() - 6.0, rect.bottom() - 2.0),
            pos2(rect.right() - 2.0, rect.bottom() - 6.0),
        ],
        stroke,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "orbment-notes-{tag}-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run_frame(
        ctx: &Context,
        editor: &mut NoteEditor,
        collapsed: bool,
        size: Vec2,
        time: f64,
        events: Vec<Event>,
    ) -> NoteResponse {
        let mut response = NoteResponse::default();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ctx| {
                response = editor.ui(ctx, collapsed);
            },
        );
        response
    }

    fn double_click(
        ctx: &Context,
        editor: &mut NoteEditor,
        collapsed: bool,
        size: Vec2,
        pos: Pos2,
        base_time: f64,
    ) -> NoteResponse {
        let btn = |pressed: bool| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let _ = run_frame(
            ctx,
            editor,
            collapsed,
            size,
            base_time,
            vec![Event::PointerMoved(pos), btn(true)],
        );
        let _ = run_frame(
            ctx,
            editor,
            collapsed,
            size,
            base_time + 0.02,
            vec![btn(false)],
        );
        let _ = run_frame(
            ctx,
            editor,
            collapsed,
            size,
            base_time + 0.08,
            vec![btn(true)],
        );
        run_frame(
            ctx,
            editor,
            collapsed,
            size,
            base_time + 0.10,
            vec![btn(false)],
        )
    }

    #[test]
    fn note_block_serde_roundtrip() {
        let blocks = vec![
            NoteBlock::Text("第一行\n第二行".into()),
            NoteBlock::Image("shot_01.png".into()),
            NoteBlock::Text(String::new()),
        ];
        let json = serde_json::to_string(&blocks).expect("serialize blocks");
        let parsed: Vec<NoteBlock> = serde_json::from_str(&json).expect("deserialize blocks");
        assert_eq!(parsed, blocks);
    }

    #[test]
    fn blank_note_focuses_first_frame_and_supports_ime_and_paste() {
        let temp = TempDir::new("ime");
        let ctx = Context::default();
        let mut editor = NoteEditor::new(Vec::new(), temp.0.clone());
        let size = vec2(320.0, 280.0);

        let first = run_frame(&ctx, &mut editor, false, size, 0.1, Vec::new());
        assert!(!first.changed);
        assert!(ctx.wants_keyboard_input());
        assert_eq!(editor.blocks(), &[NoteBlock::Text(String::new())]);

        let preedit = run_frame(
            &ctx,
            &mut editor,
            false,
            size,
            0.2,
            vec![Event::Ime(ImeEvent::Preedit("ni".into()))],
        );
        assert!(editor.composing);
        assert!(!preedit.fold);

        let commit = run_frame(
            &ctx,
            &mut editor,
            false,
            size,
            0.3,
            vec![Event::Ime(ImeEvent::Commit("你好".into()))],
        );
        assert!(!editor.composing);
        assert!(commit.changed);
        assert_eq!(editor.blocks(), &[NoteBlock::Text("你好".into())]);

        let pasted = run_frame(
            &ctx,
            &mut editor,
            false,
            size,
            0.4,
            vec![Event::Paste("\n世界".into())],
        );
        assert!(pasted.changed);
        assert_eq!(editor.blocks(), &[NoteBlock::Text("你好\n世界".into())]);
    }

    #[test]
    fn append_image_keeps_trailing_input_and_remove_merges_text() {
        let temp = TempDir::new("append");
        let ctx = Context::default();
        let mut editor = NoteEditor::new(vec![NoteBlock::Text("标题".into())], temp.0.clone());
        let size = vec2(320.0, 280.0);

        editor.append(NoteBlock::Image("img.png".into()));
        assert_eq!(
            editor.blocks(),
            &[
                NoteBlock::Text("标题".into()),
                NoteBlock::Image("img.png".into()),
                NoteBlock::Text(String::new()),
            ]
        );

        let typed = run_frame(
            &ctx,
            &mut editor,
            false,
            size,
            0.1,
            vec![Event::Text("图注".into())],
        );
        assert!(typed.changed);
        assert_eq!(
            editor.blocks(),
            &[
                NoteBlock::Text("标题".into()),
                NoteBlock::Image("img.png".into()),
                NoteBlock::Text("图注".into()),
            ]
        );

        editor.remove_image(1);
        assert_eq!(editor.blocks(), &[NoteBlock::Text("标题\n图注".into())]);
    }

    #[test]
    fn safe_png_lazy_loads_once_and_rejects_traversal() {
        let temp = TempDir::new("png");
        let png_path = temp.0.join("ok.png");
        image::RgbaImage::from_pixel(4, 2, image::Rgba([24, 106, 91, 255]))
            .save_with_format(&png_path, image::ImageFormat::Png)
            .expect("write png");

        assert_eq!(safe_image_path(&temp.0, "ok.png"), Some(png_path.clone()));
        for unsafe_name in [
            "",
            ".",
            "..",
            "../ok.png",
            "sub/ok.png",
            r"sub\ok.png",
            r"C:\ok.png",
            "ok.png:ads",
        ] {
            assert!(safe_image_path(&temp.0, unsafe_name).is_none());
        }

        let ctx = Context::default();
        let mut editor = NoteEditor::new(
            vec![
                NoteBlock::Image("ok.png".into()),
                NoteBlock::Image("../escape.png".into()),
            ],
            temp.0.clone(),
        );
        assert!(editor.textures.is_empty());

        let _ = run_frame(&ctx, &mut editor, true, vec2(300.0, 36.0), 0.1, Vec::new());
        assert!(editor.textures.is_empty());

        let _ = run_frame(
            &ctx,
            &mut editor,
            false,
            vec2(300.0, 260.0),
            0.2,
            Vec::new(),
        );
        assert!(matches!(
            editor.textures.get("ok.png"),
            Some(CachedImage::Loaded(_))
        ));
        assert!(matches!(
            editor.textures.get("../escape.png"),
            Some(CachedImage::Failed)
        ));

        std::fs::remove_file(&png_path).expect("remove png");
        let _ = run_frame(
            &ctx,
            &mut editor,
            false,
            vec2(300.0, 260.0),
            0.3,
            Vec::new(),
        );
        assert!(matches!(
            editor.textures.get("ok.png"),
            Some(CachedImage::Loaded(_))
        ));

        let scaled = fit_image_size(vec2(400.0, 200.0), 200.0);
        assert!((scaled.x - 200.0).abs() < 1e-3 && (scaled.y - 100.0).abs() < 1e-3);
        let unscaled = fit_image_size(vec2(80.0, 40.0), 200.0);
        assert!((unscaled.x - 80.0).abs() < 1e-3 && (unscaled.y - 40.0).abs() < 1e-3);
    }

    #[test]
    fn double_click_blank_folds_while_text_double_click_edits() {
        let temp = TempDir::new("fold");
        let ctx = Context::default();
        let mut editor = NoteEditor::new(vec![NoteBlock::Text("第一行".into())], temp.0.clone());
        let size = vec2(300.0, 280.0);

        let _ = run_frame(&ctx, &mut editor, false, size, 0.1, Vec::new());

        let on_text = double_click(&ctx, &mut editor, false, size, pos2(28.0, 18.0), 1.0);
        assert!(!on_text.fold);

        let on_blank = double_click(&ctx, &mut editor, false, size, pos2(150.0, 220.0), 2.0);
        assert!(on_blank.fold);

        let collapsed_size = vec2(300.0, 36.0);
        let _ = run_frame(&ctx, &mut editor, true, collapsed_size, 3.0, Vec::new());
        let on_collapsed = double_click(
            &ctx,
            &mut editor,
            true,
            collapsed_size,
            pos2(80.0, 18.0),
            4.0,
        );
        assert!(on_collapsed.fold);
    }

    #[test]
    fn resize_handle_fires_once_and_collapsed_title_extracts_first_line() {
        let temp = TempDir::new("resize");
        let ctx = Context::default();
        let mut editor = NoteEditor::new(
            vec![NoteBlock::Text("\n  待办事项  \n详情".into())],
            temp.0.clone(),
        );
        assert_eq!(collapsed_title(editor.blocks()), ("待办事项", false));
        assert_eq!(
            collapsed_title(&[NoteBlock::Image("a.png".into())]),
            ("图片便签", true)
        );
        assert_eq!(
            collapsed_title(&[NoteBlock::Text(String::new())]),
            ("空白便签", true)
        );

        let size = vec2(300.0, 260.0);
        let corner = pos2(294.0, 254.0);
        let _ = run_frame(
            &ctx,
            &mut editor,
            false,
            size,
            0.1,
            vec![Event::PointerMoved(corner)],
        );
        let start = run_frame(
            &ctx,
            &mut editor,
            false,
            size,
            0.2,
            vec![Event::PointerButton {
                pos: corner,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            }],
        );
        assert!(start.resize);
        let held = run_frame(
            &ctx,
            &mut editor,
            false,
            size,
            0.3,
            vec![Event::PointerMoved(pos2(296.0, 256.0))],
        );
        assert!(!held.resize);
    }

    #[test]
    fn more_menu_requires_two_step_delete_and_escape_cancels() {
        let temp = TempDir::new("delete");
        let ctx = Context::default();
        let mut editor = NoteEditor::new(vec![NoteBlock::Text("内容".into())], temp.0.clone());
        let size = vec2(300.0, 260.0);

        let collect_texts = |ctx: &Context,
                             editor: &mut NoteEditor,
                             collapsed: bool,
                             time: f64,
                             events: Vec<Event>| {
            let mut resp = NoteResponse::default();
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    resp = editor.ui(ctx, collapsed);
                },
            );
            let texts: Vec<String> = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect();
            (resp, texts)
        };

        editor.more_menu_open = true;
        // Anchored egui Areas measure themselves invisibly on their first frame.
        let _ = collect_texts(&ctx, &mut editor, false, 0.05, Vec::new());
        let (step1, texts1) = collect_texts(&ctx, &mut editor, false, 0.1, Vec::new());
        assert!(!step1.delete);
        assert!(texts1.iter().any(|text| text == "删除便签"));
        assert!(!texts1.iter().any(|text| text == "确认删除"));

        editor.confirm_delete = true;
        let (step2, texts2) = collect_texts(&ctx, &mut editor, false, 0.2, Vec::new());
        assert!(!step2.delete);
        assert!(texts2.iter().any(|text| text == "确认删除"));
        assert!(texts2.iter().any(|text| text == "取消"));

        let (escaped, _) = collect_texts(
            &ctx,
            &mut editor,
            false,
            0.3,
            vec![Event::Key {
                key: Key::Escape,
                physical_key: Some(Key::Escape),
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
        );
        assert!(!escaped.delete);
        assert!(!editor.more_menu_open);
        assert!(!editor.confirm_delete);
    }
}
