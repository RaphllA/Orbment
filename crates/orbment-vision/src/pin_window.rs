mod edit_bar;
mod mark_preview;
mod scaled;
mod viewport;
use scaled::View;

use crate::{
    CapturedImage, PinHistoryEntry, Point, PrivacyApply, PrivacyNotice, PrivacySession, Rect,
    arrow_comment::{ArrowComment, ArrowCommentEditor, EditResult, FontStyle, Orientation},
    canvas_mark::{Mark, MarkKind, MarkStyle, MosaicMode, MosaicSettings, Scene},
    capture_overlay::{
        CaptureSource, CaptureStream, Dib, FRAME_MESSAGE, PresentTarget, ToolbarIcon, UiCanvas,
        composite_image, ui_rect, wide,
    },
    pin_text_select::{PinTextSelection, PointerAction},
    save_template::{self, SaveTemplateContext},
};
use anyhow::{Context, Result, ensure};
use orbment_core::{
    config::{VisionConfig, VisionMarkConfig, VisionTextConfig},
    i18n::tr,
    ocr::OcrResult,
};
use orbment_ui::D2dContext;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::{Com::CoCreateGuid, LibraryLoader::GetModuleHandleW},
        UI::{
            Controls::WM_MOUSELEAVE,
            HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI},
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PinInfo {
    pub id: String,
    pub kind: String,
    pub group: String,
    pub title: String,
    pub bounds: Rect,
    pub scale_pct: f64,
    pub opacity_pct: f64,
    pub topmost: bool,
    pub locked: bool,
    pub penetrate: bool,
    pub thumbnail: bool,
    pub visible: bool,
}
#[derive(Clone, Debug)]
pub enum PinEvent {
    Closed(String),
    Action { id: String, action: String },
    Error(String),
}
enum Pending {
    Dirty(String),
    DirtyMeta(String),
    Close(String),
    HideOthers(String),
    Action(String, String),
    Error(String),
}

fn coalesce_dirty(events: Vec<Pending>) -> (Vec<Pending>, HashMap<String, bool>) {
    let mut pending = Vec::new();
    let mut dirty = HashMap::new();
    for event in events {
        match event {
            Pending::Dirty(id) => {
                dirty.insert(id, true);
            }
            Pending::DirtyMeta(id) => {
                dirty.entry(id).or_insert(false);
            }
            event => pending.push(event),
        }
    }
    (pending, dirty)
}
static SEQUENCE_COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static IMAGE_REVISION_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_image_revision() -> u64 {
    IMAGE_REVISION_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

const THEME_PANEL: u32 = 0xfffdfcf9;
const THEME_SIDEBAR: u32 = 0xfff5f3ec;
const THEME_SURFACE: u32 = 0xffeeebe2;
const THEME_TEXT: u32 = 0xff1d2421;
const THEME_TEXT_MUTED: u32 = 0xff64706b;
const THEME_ACCENT: u32 = 0xff186a5b;
const THEME_SELECTED: u32 = 0xffe6ede6;
const THEME_BORDER: u32 = 0xffe3e4dd;
const THEME_DANGER: u32 = 0xffb94035;
const THEME_DANGER_BG: u32 = 0xfff8ebe8;
const THEME_RADIUS: f64 = 8.0;

const COLLAPSED_BAR_WIDTH: f64 = 228.0;
const COLLAPSED_BAR_HEIGHT: f64 = 36.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PinToolbarAction {
    Annotate,
    Copy,
    Save,
    Ocr,
    Privacy,
    QuickAsk,
    Topmost,
    Collapse,
    Hide,
    Close,
}

const PIN_ACTIONS: [PinToolbarAction; 10] = [
    PinToolbarAction::Annotate,
    PinToolbarAction::Copy,
    PinToolbarAction::Save,
    PinToolbarAction::Ocr,
    PinToolbarAction::Privacy,
    PinToolbarAction::QuickAsk,
    PinToolbarAction::Topmost,
    PinToolbarAction::Collapse,
    PinToolbarAction::Hide,
    PinToolbarAction::Close,
];
const PIN_TOOLBAR_WIDTH: i32 = 380;
const PIN_TOOLBAR_HEIGHT: i32 = 104;

const PIN_KEYS: [u16; 18] = [
    VK_ESCAPE.0,
    VK_DELETE.0,
    VK_BACK.0,
    VK_LEFT.0,
    VK_UP.0,
    VK_RIGHT.0,
    VK_DOWN.0,
    b'R' as u16,
    b'L' as u16,
    b'H' as u16,
    b'V' as u16,
    b'G' as u16,
    b'I' as u16,
    b'0' as u16,
    b'C' as u16,
    b'S' as u16,
    b'Z' as u16,
    b'Y' as u16,
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum PinKeyAction {
    Close,
    DeleteSelected,
    Transform(TransformAction),
    Move(Point),
    Event(&'static str),
    Undo,
    Redo,
}

fn pin_key_action(
    key: u16,
    control: bool,
    shift: bool,
    alt: bool,
    locked: bool,
    text_input: bool,
) -> Option<PinKeyAction> {
    if text_input || alt {
        return None;
    }
    if control {
        return match key {
            k if k == u16::from(b'C') => Some(PinKeyAction::Event("vision.copy_image")),
            k if k == u16::from(b'S') => Some(PinKeyAction::Event("vision.save_image")),
            k if k == u16::from(b'V') => Some(PinKeyAction::Event("vision.replace_pin")),
            k if k == u16::from(b'Z') => Some(PinKeyAction::Undo),
            k if k == u16::from(b'Y') => Some(PinKeyAction::Redo),
            _ => None,
        };
    }
    let step = if shift { 10. } else { 1. };
    match key {
        k if k == VK_ESCAPE.0 => Some(PinKeyAction::Close),
        k if k == VK_DELETE.0 || k == VK_BACK.0 => Some(PinKeyAction::DeleteSelected),
        k if k == VK_LEFT.0 && !locked => Some(PinKeyAction::Move(Point { x: -step, y: 0. })),
        k if k == VK_RIGHT.0 && !locked => Some(PinKeyAction::Move(Point { x: step, y: 0. })),
        k if k == VK_UP.0 && !locked => Some(PinKeyAction::Move(Point { x: 0., y: -step })),
        k if k == VK_DOWN.0 && !locked => Some(PinKeyAction::Move(Point { x: 0., y: step })),
        k if k == u16::from(b'R') => Some(PinKeyAction::Transform(TransformAction::RotateRight)),
        k if k == u16::from(b'L') => Some(PinKeyAction::Transform(TransformAction::RotateLeft)),
        k if k == u16::from(b'H') => Some(PinKeyAction::Transform(TransformAction::FlipHorizontal)),
        k if k == u16::from(b'V') => Some(PinKeyAction::Transform(TransformAction::FlipVertical)),
        k if k == u16::from(b'G') => Some(PinKeyAction::Transform(TransformAction::Grayscale)),
        k if k == u16::from(b'I') => Some(PinKeyAction::Transform(TransformAction::Invert)),
        k if k == u16::from(b'0') => Some(PinKeyAction::Transform(TransformAction::Reset)),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct PinTransform {
    quarter_turns: u8,
    flip_horizontal: bool,
    flip_vertical: bool,
    grayscale: bool,
    invert: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransformAction {
    RotateRight,
    RotateLeft,
    FlipHorizontal,
    FlipVertical,
    Grayscale,
    Invert,
    Reset,
}

impl PinTransform {
    fn change(&mut self, action: TransformAction) {
        match action {
            TransformAction::RotateRight => self.quarter_turns = (self.quarter_turns % 4 + 1) % 4,
            TransformAction::RotateLeft => self.quarter_turns = (self.quarter_turns % 4 + 3) % 4,
            TransformAction::FlipHorizontal if self.quarter_turns.is_multiple_of(2) => {
                self.flip_horizontal = !self.flip_horizontal;
            }
            TransformAction::FlipVertical if !self.quarter_turns.is_multiple_of(2) => {
                self.flip_horizontal = !self.flip_horizontal;
            }
            TransformAction::FlipHorizontal | TransformAction::FlipVertical => {
                self.flip_vertical = !self.flip_vertical;
            }
            TransformAction::Grayscale => self.grayscale = !self.grayscale,
            TransformAction::Invert => self.invert = !self.invert,
            TransformAction::Reset => *self = Self::default(),
        }
    }

    fn dimensions(self, width: u32, height: u32) -> (u32, u32) {
        if self.quarter_turns.is_multiple_of(2) {
            (width, height)
        } else {
            (height, width)
        }
    }

    fn map_point(self, mut point: Point, width: f64, height: f64) -> Point {
        if self.flip_horizontal {
            point.x = width - point.x;
        }
        if self.flip_vertical {
            point.y = height - point.y;
        }
        match self.quarter_turns % 4 {
            1 => Point {
                x: height - point.y,
                y: point.x,
            },
            2 => Point {
                x: width - point.x,
                y: height - point.y,
            },
            3 => Point {
                x: point.y,
                y: width - point.x,
            },
            _ => point,
        }
    }

    fn unmap_point(self, point: Point, width: f64, height: f64) -> Point {
        let mut point = match self.quarter_turns % 4 {
            1 => Point {
                x: point.y,
                y: height - point.x,
            },
            2 => Point {
                x: width - point.x,
                y: height - point.y,
            },
            3 => Point {
                x: width - point.y,
                y: point.x,
            },
            _ => point,
        };
        if self.flip_horizontal {
            point.x = width - point.x;
        }
        if self.flip_vertical {
            point.y = height - point.y;
        }
        point
    }

    fn is_identity(self) -> bool {
        self.quarter_turns.is_multiple_of(4)
            && !self.flip_horizontal
            && !self.flip_vertical
            && !self.grayscale
            && !self.invert
    }

    fn apply(self, image: CapturedImage) -> Result<CapturedImage> {
        if self.is_identity() {
            image.validate().context("Pin image dimensions invalid")?;
            return Ok(image);
        }
        self.apply_ref(&image)
    }

    fn apply_ref(self, image: &CapturedImage) -> Result<CapturedImage> {
        image.validate().context("Pin image dimensions invalid")?;
        if self.is_identity() {
            return Ok(image.clone());
        }
        let (width, height) = self.dimensions(image.width, image.height);
        let mut dst = vec![0u8; image.pixels.len()];
        write_transformed_bgra::<false>(self, image, &mut dst);
        Ok(CapturedImage {
            width,
            height,
            pixels: dst,
        })
    }
}

const TRANSPOSE_TILE: usize = 32;
const PARALLEL_TRANSFORM_MIN_PIXELS: usize = 1_000_000;
const MAX_TRANSFORM_THREADS: usize = 4;

fn transform_thread_count(pixel_count: usize, dst_rows: usize) -> usize {
    if pixel_count < PARALLEL_TRANSFORM_MIN_PIXELS || dst_rows < TRANSPOSE_TILE * 2 {
        return 1;
    }
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(MAX_TRANSFORM_THREADS)
        .min(dst_rows / TRANSPOSE_TILE)
        .max(1)
}

#[inline(always)]
fn transform_pixel<const GRAY: bool, const INVERT: bool>(mut pixel: [u8; 4]) -> [u8; 4] {
    if GRAY {
        let luma = ((u32::from(pixel[0]) * 114
            + u32::from(pixel[1]) * 587
            + u32::from(pixel[2]) * 299
            + 500)
            / 1000) as u8;
        let value = if INVERT { 255 - luma } else { luma };
        pixel[0] = value;
        pixel[1] = value;
        pixel[2] = value;
    } else if INVERT {
        pixel[0] = 255 - pixel[0];
        pixel[1] = 255 - pixel[1];
        pixel[2] = 255 - pixel[2];
    }
    pixel
}

#[inline(always)]
fn map_transform_pixel<const GRAY: bool, const INVERT: bool, const PREMUL: bool>(
    pixel: [u8; 4],
) -> [u8; 4] {
    let pixel = transform_pixel::<GRAY, INVERT>(pixel);
    if PREMUL {
        premultiply_bgra(pixel)
    } else {
        pixel
    }
}

fn write_transformed_bgra_even_band<const GRAY: bool, const INVERT: bool, const PREMUL: bool>(
    src_pixels: &[[u8; 4]],
    dst_band: &mut [[u8; 4]],
    w: usize,
    h: usize,
    dst_y_start: usize,
    eff_fh: bool,
    eff_fv: bool,
) {
    for (local_dy, dst_row) in dst_band.chunks_exact_mut(w).enumerate() {
        let dy = dst_y_start + local_dy;
        let sy = if eff_fv { h - 1 - dy } else { dy };
        let src_row = &src_pixels[sy * w..(sy + 1) * w];
        if !eff_fh {
            if !GRAY && !INVERT && !PREMUL {
                dst_row.copy_from_slice(src_row);
            } else {
                for (dst_px, &src_px) in dst_row.iter_mut().zip(src_row) {
                    *dst_px = map_transform_pixel::<GRAY, INVERT, PREMUL>(src_px);
                }
            }
        } else {
            for (dst_px, &src_px) in dst_row.iter_mut().zip(src_row.iter().rev()) {
                *dst_px = map_transform_pixel::<GRAY, INVERT, PREMUL>(src_px);
            }
        }
    }
}

fn write_transformed_bgra_odd_band<const GRAY: bool, const INVERT: bool, const PREMUL: bool>(
    src_pixels: &[[u8; 4]],
    dst_band: &mut [[u8; 4]],
    w: usize,
    h: usize,
    dst_y_start: usize,
    rev_x: bool,
    rev_y: bool,
) {
    let dst_w = h;
    let band_h = dst_band.len() / dst_w;
    let dst_y_end = dst_y_start + band_h;
    let (src_x_start, src_x_end) = if rev_y {
        (w - dst_y_end, w - dst_y_start)
    } else {
        (dst_y_start, dst_y_end)
    };
    let mut tile = [[[0u8; 4]; TRANSPOSE_TILE]; TRANSPOSE_TILE];
    for bx in (src_x_start..src_x_end).step_by(TRANSPOSE_TILE) {
        let bw = (src_x_end - bx).min(TRANSPOSE_TILE);
        let local_dst_y0 = if rev_y {
            src_x_end - bx - bw
        } else {
            bx - src_x_start
        };
        for by in (0..h).step_by(TRANSPOSE_TILE) {
            let bh = (h - by).min(TRANSPOSE_TILE);
            let dst_x0 = if rev_x { h - by - bh } else { by };
            for ly in 0..bh {
                let src_start = (by + ly) * w + bx;
                let src_row = &src_pixels[src_start..src_start + bw];
                let tx = if rev_x { bh - 1 - ly } else { ly };
                assert!(tx < TRANSPOSE_TILE);
                if rev_y {
                    for (tile_row, &src_px) in tile[..bw].iter_mut().rev().zip(src_row) {
                        tile_row[tx] = map_transform_pixel::<GRAY, INVERT, PREMUL>(src_px);
                    }
                } else {
                    for (tile_row, &src_px) in tile[..bw].iter_mut().zip(src_row) {
                        tile_row[tx] = map_transform_pixel::<GRAY, INVERT, PREMUL>(src_px);
                    }
                }
            }
            for (ty, tile_row) in tile[..bw].iter().enumerate() {
                let dst_start = (local_dst_y0 + ty) * dst_w + dst_x0;
                dst_band[dst_start..dst_start + bh].copy_from_slice(&tile_row[..bh]);
            }
        }
    }
}

fn write_transformed_bgra_impl<const GRAY: bool, const INVERT: bool, const PREMUL: bool>(
    transform: PinTransform,
    image: &CapturedImage,
    dst: &mut [u8],
) {
    let w = image.width as usize;
    let h = image.height as usize;
    if w == 0 || h == 0 {
        return;
    }
    let src_pixels = image.pixels.as_chunks::<4>().0;
    let dst_pixels = dst.as_chunks_mut::<4>().0;
    let qt = transform.quarter_turns % 4;
    if qt.is_multiple_of(2) {
        let eff_fh = transform.flip_horizontal ^ (qt == 2);
        let eff_fv = transform.flip_vertical ^ (qt == 2);
        let threads = transform_thread_count(w.saturating_mul(h), h);
        if threads <= 1 {
            write_transformed_bgra_even_band::<GRAY, INVERT, PREMUL>(
                src_pixels, dst_pixels, w, h, 0, eff_fh, eff_fv,
            );
            return;
        }
        let band_rows = h.div_ceil(threads);
        std::thread::scope(|scope| {
            for (band_index, dst_band) in dst_pixels.chunks_mut(band_rows * w).enumerate() {
                let dst_y_start = band_index * band_rows;
                scope.spawn(move || {
                    write_transformed_bgra_even_band::<GRAY, INVERT, PREMUL>(
                        src_pixels,
                        dst_band,
                        w,
                        h,
                        dst_y_start,
                        eff_fh,
                        eff_fv,
                    );
                });
            }
        });
        return;
    }

    let dst_w = h;
    let dst_h = w;
    let rev_x = (qt == 1) ^ transform.flip_vertical;
    let rev_y = (qt == 3) ^ transform.flip_horizontal;
    let threads = transform_thread_count(w.saturating_mul(h), dst_h);
    if threads <= 1 {
        write_transformed_bgra_odd_band::<GRAY, INVERT, PREMUL>(
            src_pixels, dst_pixels, w, h, 0, rev_x, rev_y,
        );
        return;
    }
    let band_rows = dst_h.div_ceil(threads).div_ceil(TRANSPOSE_TILE) * TRANSPOSE_TILE;
    std::thread::scope(|scope| {
        for (band_index, dst_band) in dst_pixels.chunks_mut(band_rows * dst_w).enumerate() {
            let dst_y_start = band_index * band_rows;
            scope.spawn(move || {
                write_transformed_bgra_odd_band::<GRAY, INVERT, PREMUL>(
                    src_pixels,
                    dst_band,
                    w,
                    h,
                    dst_y_start,
                    rev_x,
                    rev_y,
                );
            });
        }
    });
}

fn write_transformed_bgra<const PREMUL: bool>(
    transform: PinTransform,
    image: &CapturedImage,
    dst: &mut [u8],
) {
    match (transform.grayscale, transform.invert) {
        (false, false) => {
            write_transformed_bgra_impl::<false, false, PREMUL>(transform, image, dst)
        }
        (true, false) => write_transformed_bgra_impl::<true, false, PREMUL>(transform, image, dst),
        (false, true) => write_transformed_bgra_impl::<false, true, PREMUL>(transform, image, dst),
        (true, true) => write_transformed_bgra_impl::<true, true, PREMUL>(transform, image, dst),
    }
}

#[derive(Default, Serialize, Deserialize)]
struct PinDocument {
    #[serde(flatten)]
    scene: Scene,
    #[serde(default)]
    transform: PinTransform,
}

#[derive(Default)]
struct TemporaryVisibility {
    depth: Cell<usize>,
    visible: Cell<[bool; 2]>,
    alive: Cell<bool>,
    needs_present: Cell<bool>,
}

/// Temporarily hides a pin without borrowing its manager or changing saved visibility.
#[must_use]
pub struct PinVisibilityGuard {
    windows: [HWND; 2],
    visibility: Rc<TemporaryVisibility>,
}

impl PinVisibilityGuard {
    fn hide(windows: [HWND; 2], visibility: Rc<TemporaryVisibility>) -> Self {
        if visibility.depth.get() == 0 {
            visibility.visible.set(windows.map(|hwnd| unsafe {
                IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool()
            }));
        }
        visibility.depth.set(visibility.depth.get() + 1);
        unsafe {
            let _ = KillTimer(Some(windows[0]), 2);
            for hwnd in windows.into_iter().rev() {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
        Self {
            windows,
            visibility,
        }
    }
}

impl Drop for PinVisibilityGuard {
    fn drop(&mut self) {
        let remaining = self.visibility.depth.get() - 1;
        self.visibility.depth.set(remaining);
        if remaining != 0 || !self.visibility.alive.get() {
            return;
        }
        if self.visibility.visible.get()[0] {
            self.visibility.needs_present.set(true);
        }
        for (hwnd, visible) in self.windows.into_iter().zip(self.visibility.visible.get()) {
            if visible && unsafe { IsWindow(Some(hwnd)).as_bool() } {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
            }
        }
        if self.visibility.visible.get()[1]
            && self
                .windows
                .iter()
                .all(|hwnd| unsafe { IsWindow(Some(*hwnd)).as_bool() })
        {
            unsafe {
                SetTimer(Some(self.windows[0]), 2, 75, None);
            }
        }
    }
}

const REFINE_TIMER_ID: usize = 3;
const REFINE_DELAY_MS: u32 = 120;
const REFINE_READY_MESSAGE: u32 = WM_APP + 163;
const PRIVACY_NOTICE_TIMER_ID: usize = 4;
const PRIVACY_READY_MESSAGE: u32 = WM_APP + 165;
const META_FLUSH_TIMER_ID: usize = 5;
const META_FLUSH_DELAY_MS: u32 = 120;
const MENU_PRIVACY_MASK: usize = 51;
const MENU_PRECISE_OCR: usize = 52;
const MENU_ADD_TO_COLLAGE: usize = 53;
const ASYNC_REFINE_MIN_PIXELS: u64 = 250_000;
// Large previews use nearest sampling only while the wheel is active.
// Both paths converge to the same triangle-filtered image on settle.
const BILINEAR_PREVIEW_MAX_PIXELS: u64 = 1_920_000;
const PAN_MARGIN: i32 = 192;

#[derive(Clone, PartialEq)]
struct PinContentKey {
    image_revision: u64,
    scene_revision: u64,
    selected: Option<u64>,
    highlight_range: Option<std::ops::Range<usize>>,
    editor: Option<(u64, ArrowComment)>,
    pending_tool: String,
    pending_points: usize,
}

#[derive(Clone, PartialEq, Eq)]
struct PinRenderKey {
    view: Option<View>,
    scene_revision: u64,
    selected: Option<u64>,
    highlight_range: Option<std::ops::Range<usize>>,
    width: u32,
    height: u32,
    penetrate: bool,
    transform: PinTransform,
}

struct PinBaseCache {
    content: PinContentKey,
    image: Arc<CapturedImage>,
}

struct PinComposedCache {
    content: PinContentKey,
    transform: PinTransform,
    image: Arc<CapturedImage>,
}

struct PinPreviewCache {
    content: PinContentKey,
    key: PinRenderKey,
    dib: Dib,
    needs_refine: bool,
}

struct PinRenderCache {
    editor: Option<(u64, ArrowComment)>,
    pending_tool: String,
    pending_points: usize,
    key: PinRenderKey,
    image: Arc<CapturedImage>,
    dib: Option<Dib>,
}

enum RefineSource {
    Composed(Arc<CapturedImage>),
    Base {
        image: Arc<CapturedImage>,
        transform: PinTransform,
    },
}

struct RefineJob {
    generation: u64,
    content: PinContentKey,
    key: PinRenderKey,
    source: RefineSource,
}

struct RefineResult {
    generation: u64,
    content: PinContentKey,
    key: PinRenderKey,
    composed: Option<Arc<CapturedImage>>,
    image: Arc<CapturedImage>,
}

#[derive(Default)]
struct RefineShared {
    active: bool,
    worker_id: u64,
    cancelled: bool,
    min_generation: u64,
    pending: Option<RefineJob>,
    ready: Option<RefineResult>,
}

#[derive(Clone, Default)]
struct RefineWorker {
    shared: Arc<Mutex<RefineShared>>,
}

impl RefineWorker {
    fn clear_stale(&self, min_generation: u64) {
        let mut guard = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.min_generation = guard.min_generation.max(min_generation);
        guard.pending = None;
        guard.ready = None;
    }

    fn enqueue(&self, hwnd: HWND, job: RefineJob) {
        let mut guard = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.cancelled || job.generation < guard.min_generation {
            return;
        }
        guard.pending = Some(job);
        guard.ready = None;
        if guard.active {
            return;
        }
        guard.worker_id = guard.worker_id.wrapping_add(1);
        let worker_id = guard.worker_id;
        guard.active = true;
        drop(guard);
        let shared = Arc::clone(&self.shared);
        let hwnd_raw = hwnd.0 as isize;
        std::thread::spawn(move || refine_worker_loop(shared, worker_id, hwnd_raw));
    }

    fn take_ready(&self) -> Option<RefineResult> {
        let mut guard = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.ready.take()
    }

    fn shutdown(&self) {
        let mut guard = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.cancelled = true;
        guard.pending = None;
        guard.ready = None;
    }
}

struct RefineActiveGuard {
    shared: Arc<Mutex<RefineShared>>,
    worker_id: u64,
    armed: bool,
}

impl Drop for RefineActiveGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut guard = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.worker_id == self.worker_id {
            guard.active = false;
        }
    }
}

fn refine_worker_loop(shared: Arc<Mutex<RefineShared>>, worker_id: u64, hwnd_raw: isize) {
    let mut active_guard = RefineActiveGuard {
        shared: Arc::clone(&shared),
        worker_id,
        armed: true,
    };
    loop {
        let job = {
            let mut guard = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.cancelled {
                guard.pending = None;
                guard.ready = None;
                if guard.worker_id == worker_id {
                    guard.active = false;
                }
                active_guard.armed = false;
                return;
            }
            match guard.pending.take() {
                Some(job) if job.generation >= guard.min_generation => job,
                Some(_) => continue,
                None => {
                    if guard.worker_id == worker_id {
                        guard.active = false;
                    }
                    active_guard.armed = false;
                    return;
                }
            }
        };
        let (composed, image) = match &job.source {
            RefineSource::Composed(source) => {
                let Ok(image) = job.key.refine(source) else {
                    continue;
                };
                (None, image)
            }
            RefineSource::Base { image, transform } => {
                let Ok(composed) = transform.apply_ref(image) else {
                    continue;
                };
                let stale = {
                    let guard = shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.cancelled
                        || guard.pending.is_some()
                        || job.generation < guard.min_generation
                };
                if stale {
                    continue;
                }
                let composed = Arc::new(composed);
                let Ok(image) = job.key.refine(&composed) else {
                    continue;
                };
                (Some(composed), image)
            }
        };
        let notify = {
            let mut guard = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.cancelled {
                guard.pending = None;
                guard.ready = None;
                if guard.worker_id == worker_id {
                    guard.active = false;
                }
                active_guard.armed = false;
                return;
            }
            if guard.pending.is_some() || job.generation < guard.min_generation {
                continue;
            }
            guard.ready = Some(RefineResult {
                generation: job.generation,
                content: job.content,
                key: job.key,
                composed,
                image,
            });
            true
        };
        if notify && hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd_raw as *mut _)),
                    REFINE_READY_MESSAGE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

struct MarkEditDrag {
    origin: Point,
    handle: Option<usize>,
    active_handle: Option<usize>,
    original: Mark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PinPrivacySnapshot {
    image_revision: u64,
    scene_revision: u64,
    width: u32,
    height: u32,
}

fn is_redaction_mark(mark: &Mark) -> bool {
    match &mark.kind {
        MarkKind::Mosaic { .. } => true,
        MarkKind::AutoMosaic { regions, .. } => !regions.is_empty(),
        _ => false,
    }
}

fn scene_has_redaction(scene: &Scene) -> bool {
    scene.marks().iter().any(is_redaction_mark)
}

fn collect_redaction_marks(scene: &Scene) -> Vec<Mark> {
    let Some(first) = scene.marks().iter().position(is_redaction_mark) else {
        return Vec::new();
    };
    scene.marks()[first..]
        .iter()
        .filter(|mark| is_redaction_mark(mark) || matches!(mark.kind, MarkKind::Eraser { .. }))
        .cloned()
        .collect()
}

struct PinState {
    viewport: Option<View>,
    info: PinInfo,
    image: Arc<CapturedImage>,
    transform: PinTransform,
    image_revision: u64,
    text: Option<String>,
    scene: Scene,
    redaction_marks: Vec<Mark>,
    ocr: Option<PinTextSelection>,
    native_words: Option<(u64, Arc<OcrResult>)>,
    editor: Option<ArrowCommentEditor>,
    target: Option<PresentTarget>,
    base_cache: Option<PinBaseCache>,
    composed_cache: Option<PinComposedCache>,
    preview_cache: Option<PinPreviewCache>,
    render_cache: Option<PinRenderCache>,
    mark_preview: Option<mark_preview::PinMarkPreview>,
    refine: RefineWorker,
    refine_generation: u64,
    refine_timer_deferred: bool,
    meta_dirty_pending: Cell<bool>,
    privacy: PrivacySession<PinPrivacySnapshot>,
    capture_excluded: bool,
    stream: Option<CaptureStream>,
    events: Rc<RefCell<Vec<Pending>>>,
    owner: HWND,
    show_taskbar: bool,
    text_selectable: bool,
    double_click_select: bool,
    text_popup: bool,
    comments: bool,
    drag: Option<(Point, Point)>,
    last_drag_x: f64,
    last_direction: f64,
    reversals: u8,
    shake_start: Instant,
    tool: String,
    mark_points: Vec<Point>,
    edit_drag: Option<MarkEditDrag>,
    wake: Option<isize>,
    mark_config: VisionMarkConfig,
    mosaic_settings: MosaicSettings,
    pending_auto_mosaics: Vec<Rect>,
    host: HWND,
    toolbar: HWND,
    toolbar_hover: Option<usize>,
    toolbar_pressed: Option<usize>,
    toolbar_above: bool,
    toolbar_rect: Rect,
    edit_bar: edit_bar::EditBarState,
    collapsed: bool,
    last_dpi: u32,
    menu_open: bool,
    keys_down: [bool; PIN_KEYS.len()],
    temporary_visibility: Rc<TemporaryVisibility>,
    closing: bool,
}
struct PinWindow {
    hwnd: HWND,
    toolbar: HWND,
    state: Box<RefCell<PinState>>,
}
impl PinWindow {
    fn show(&self, visible: bool) {
        let needs_draw = {
            let mut state = self.state.borrow_mut();
            state.info.visible = visible;
            if !visible {
                state.scene.restore_privacy_preview();
                state.toolbar_hover = None;
                state.toolbar_pressed = None;
                state.edit_bar.close();
                state.drag = None;
                state.clear_mark_preview();
                state.cancel_refine();
                state.flush_dirty_meta();
                state.temporary_visibility.needs_present.set(true);
            }
            if state.temporary_visibility.depth.get() != 0 {
                state.temporary_visibility.visible.set(if visible {
                    [true, false]
                } else {
                    [false; 2]
                });
                return;
            }
            visible
                && (state.scene.has_privacy_masks()
                    || state.mark_preview.is_some()
                    || state
                        .preview_cache
                        .as_ref()
                        .is_some_and(|preview| preview.needs_refine))
        };
        let host = self.hwnd;
        let toolbar = self.toolbar;
        if needs_draw {
            let _ = self.state.borrow_mut().draw(host);
        }
        unsafe {
            if !visible {
                let capture = GetCapture();
                if capture == host || capture == toolbar {
                    let _ = ReleaseCapture();
                }
                let _ = KillTimer(Some(host), 2);
            }
            let _ = ShowWindow(toolbar, SW_HIDE);
            let _ = ShowWindow(host, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
    }
}
impl Drop for PinWindow {
    fn drop(&mut self) {
        {
            let mut state = self.state.borrow_mut();
            state.temporary_visibility.alive.set(false);
            state.refine.shutdown();
            state.privacy.cancel();
        }
        unsafe {
            if !self.hwnd.is_invalid() {
                let _ = KillTimer(Some(self.hwnd), REFINE_TIMER_ID);
                let _ = KillTimer(Some(self.hwnd), PRIVACY_NOTICE_TIMER_ID);
                let _ = KillTimer(Some(self.hwnd), META_FLUSH_TIMER_ID);
            }
            for hwnd in [self.toolbar, self.hwnd] {
                if !hwnd.is_invalid() {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
    }
}

pub struct PinManager {
    pins: HashMap<String, PinWindow>,
    db: Connection,
    data: PathBuf,
    graphics: Rc<D2dContext>,
    owner: HWND,
    events: Rc<RefCell<Vec<Pending>>>,
    config: VisionConfig,
    pub(crate) privacy_ocr: crate::PrivacyReader,
    counter: u64,
    wake: Option<isize>,
}
impl PinManager {
    pub fn new(data: &Path, graphics: Rc<D2dContext>) -> Result<Self> {
        std::fs::create_dir_all(data.join("media/pins"))?;
        let db = orbment_core::db::open(data)?;
        Ok(Self {
            pins: HashMap::new(),
            db,
            data: data.into(),
            graphics,
            owner: HWND::default(),
            events: Rc::new(RefCell::new(Vec::new())),
            config: VisionConfig::default(),
            privacy_ocr: crate::PrivacyReader::default(),
            counter: 0,
            wake: None,
        })
    }
    pub(crate) fn set_privacy_ocr(&mut self, engine: crate::PrivacyReader) {
        self.privacy_ocr = engine;
        for pin in self.pins.values() {
            pin.state
                .borrow_mut()
                .privacy
                .reader
                .clone_from(&self.privacy_ocr);
        }
    }
    pub fn configure(&mut self, config: &VisionConfig) -> Result<()> {
        self.config = config.clone();
        for pin in self.pins.values() {
            let mut state = pin.state.borrow_mut();
            state.text_selectable = config.pin.text_selectable_default;
            state.double_click_select = config.pin.double_click_text_select;
            state.text_popup = config.pin.show_text_popup_menu;
            state.comments = config.mark.arrow.double_click_comment;
            state.mark_config = config.mark.clone();
            state.mosaic_settings.apply_config(&config.mark.mosaic);
            if !state.mark_points.is_empty() {
                state.invalidate_render_caches();
            }
            state.show_taskbar = config.pin.show_taskbar_icon_when_unpinned;
            state.styles(pin.hwnd)?;
            state.position_toolbar()?;
            unsafe {
                let _ = InvalidateRect(Some(pin.toolbar), None, false);
            }
        }
        Ok(())
    }
    pub(crate) fn any_visible(&self, visible: bool) -> bool {
        self.pins
            .values()
            .any(|pin| pin.state.borrow().info.visible == visible)
    }

    pub fn list(&self) -> Vec<PinInfo> {
        let mut pins = self
            .pins
            .values()
            .map(|p| p.state.borrow().info.clone())
            .collect::<Vec<_>>();
        pins.sort_by(|a, b| a.id.cmp(&b.id));
        pins
    }
    pub fn handles(&self) -> Vec<isize> {
        self.pins
            .values()
            .flat_map(|p| [p.hwnd.0 as isize, p.toolbar.0 as isize])
            .chain((!self.owner.is_invalid()).then_some(self.owner.0 as isize))
            .collect()
    }
    pub fn window_handle(&self, id: &str) -> Result<isize> {
        Ok(self.pins.get(id).context("Pin not found")?.hwnd.0 as isize)
    }
    pub fn image_revision(&self, id: &str) -> Result<u64> {
        Ok(self
            .pins
            .get(id)
            .context("Pin not found")?
            .state
            .borrow()
            .image_revision)
    }

    pub fn ocr_image(&self, id: &str) -> Result<CapturedImage> {
        let pin = self.pins.get(id).context("Pin not found")?;
        pin.state.borrow().ocr_image()
    }

    pub fn hide_for_save(&self, id: &str) -> Result<PinVisibilityGuard> {
        let pin = self.pins.get(id).context("Pin not found")?;
        let visibility = pin.state.borrow().temporary_visibility.clone();
        Ok(PinVisibilityGuard::hide(
            [pin.hwnd, pin.toolbar],
            visibility,
        ))
    }

    pub fn replace_image(&mut self, id: &str, image: CapturedImage) -> Result<()> {
        image.validate()?;
        let pin = self.pins.get(id).context("Pin not found")?;
        {
            let mut state = pin.state.borrow_mut();
            state.replace_image(image);
            unsafe {
                if GetCapture() == pin.hwnd {
                    let _ = ReleaseCapture();
                }
            }
            state.draw(pin.hwnd)?;
            if state.text_selectable {
                state.queue_ocr_refresh();
                if let Some(wake) = state.wake {
                    orbment_ui::wake(HWND(wake as *mut _));
                }
            }
        }
        self.persist(id)
    }

    pub fn image(&self, id: &str) -> Result<CapturedImage> {
        if let Some(pin) = self.pins.get(id) {
            return pin.state.borrow().full_resolution_image();
        }
        let (path, scene): (String, Option<String>) = self.db.query_row(
            "SELECT image_rel_path,annotations_json FROM pin_records WHERE id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let image = CapturedImage::load(&self.safe_image_path(&path)?)?;
        let document: PinDocument = scene
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or_default();
        document.transform.apply(document.scene.render(&image)?)
    }
    pub fn history_revision(&self) -> u64 {
        self.db.total_changes()
    }
    pub fn history(&self) -> Result<Vec<PinHistoryEntry>> {
        let mut statement = self.db.prepare(
            "SELECT id,pin_kind,title,image_rel_path,pos_x,pos_y,width,height,created_at,closed_at
             FROM pin_records ORDER BY created_at DESC,id DESC",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    row.get::<_, Option<String>>(3)?,
                    Rect {
                        x: row.get::<_, f64>(4)?,
                        y: row.get::<_, f64>(5)?,
                        width: row.get::<_, f64>(6)?,
                        height: row.get::<_, f64>(7)?,
                    },
                    row.get::<_, String>(8)?,
                    row.get::<_, Option<String>>(9)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(id, kind, title, path, bounds, created_at, closed_at)| {
                let active = self
                    .pins
                    .get(&id)
                    .map(|pin| pin.state.borrow().info.clone());
                Ok(PinHistoryEntry {
                    image_path: path.map(|path| self.safe_image_path(&path)).transpose()?,
                    bounds: active.as_ref().map_or(bounds, |pin| pin.bounds),
                    is_active: active.is_some(),
                    id,
                    kind,
                    title,
                    created_at,
                    closed_at,
                })
            })
            .collect()
    }
    pub fn restore_by_id(&mut self, id: &str) -> Result<String> {
        if let Some(pin) = self.pins.get(id) {
            pin.show(true);
            unsafe {
                SetWindowPos(
                    pin.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                )?;
            }
            pin.state.borrow_mut().info.topmost = true;
            pin.state.borrow().styles(pin.hwnd)?;
            self.persist_meta(id)?;
        } else {
            self.restore_id(id)?;
        }
        Ok(id.into())
    }
    pub fn delete_history(&mut self, id: &str) -> Result<()> {
        let path: Option<String> = self.db.query_row(
            "SELECT image_rel_path FROM pin_records WHERE id=?1",
            [id],
            |row| row.get(0),
        )?;
        self.pins.remove(id);
        self.release_owner_if_empty();
        if let Some(path) = path {
            match std::fs::remove_file(self.safe_image_path(&path)?) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        self.db
            .execute("DELETE FROM pin_records WHERE id=?1", [id])?;
        Ok(())
    }
    pub fn close_all(&mut self) -> Result<()> {
        for id in self.pins.keys().cloned().collect::<Vec<_>>() {
            self.close(&id)?;
        }
        Ok(())
    }
    fn cascade(&self, bounds: Rect) -> Result<Rect> {
        let monitors = crate::capture_overlay::monitors()?;
        let monitor = monitors
            .iter()
            .max_by(|a, b| {
                let area = |m: &crate::capture_overlay::Monitor| {
                    bounds
                        .intersection(m.bounds)
                        .map_or(0., |r| r.width * r.height)
                };
                area(a).total_cmp(&area(b))
            })
            .context("No desktop monitor")?;
        let occupied = self
            .pins
            .values()
            .filter_map(|pin| {
                let state = pin.state.borrow();
                state.info.visible.then_some(Point {
                    x: state.info.bounds.x,
                    y: state.info.bounds.y,
                })
            })
            .collect::<Vec<_>>();
        Ok(cascade_bounds(bounds, monitor.bounds, &occupied))
    }
    pub fn bounds(&self, id: &str) -> Result<Rect> {
        Ok(self
            .pins
            .get(id)
            .context("Pin not found")?
            .state
            .borrow()
            .info
            .bounds)
    }
    pub fn set_group(&mut self, id: &str, group: &str) -> Result<()> {
        let pin = self.pins.get(id).context("Pin not found")?;
        pin.state.borrow_mut().info.group = group.into();
        self.persist_meta(id)
    }
    pub fn visible_scene_revision(&self, id: &str) -> Result<Option<u64>> {
        let pin = self.pins.get(id).context("Pin not found")?;
        Ok(pin
            .state
            .borrow()
            .current_privacy_snapshot()
            .map(|s| s.scene_revision))
    }
    pub fn set_ocr(&mut self, id: &str, result: OcrResult) -> Result<()> {
        self.set_ocr_for_scene(id, result, None)
    }
    pub fn set_ocr_for_scene(
        &mut self,
        id: &str,
        result: OcrResult,
        original_scene: Option<u64>,
    ) -> Result<()> {
        let pin = self.pins.get(id).context("Pin not found")?;
        {
            let mut state = pin.state.borrow_mut();
            let pending = std::mem::take(&mut state.pending_auto_mosaics);
            // Only Windows OCR of the exact committed scene can be used for local privacy detection.
            state.native_words = original_scene
                .filter(|revision| *revision == state.scene.revision())
                .map(|revision| (revision, Arc::new(result.clone())));
            state.ocr = Some(PinTextSelection::new(result));
            state.invalidate_render_caches();
            let mut added_auto_mosaic = false;
            for region in pending {
                if state.add_auto_mosaic_raw(region) {
                    added_auto_mosaic = true;
                }
            }
            if added_auto_mosaic {
                state.sync_redaction_state();
            }
            state.draw(pin.hwnd)?;
            if !state.events.borrow().is_empty()
                && let Some(wake) = state.wake
            {
                orbment_ui::wake(HWND(wake as *mut _));
            }
        }
        self.persist(id)
    }
    pub fn set_scene(&mut self, id: &str, scene: Scene) -> Result<()> {
        let pin = self.pins.get(id).context("Pin not found")?;
        {
            let mut state = pin.state.borrow_mut();
            state.cancel_privacy(pin.hwnd);
            state.scene = scene;
            state.sync_redaction_state();
            state.invalidate_render_caches();
            state.draw(pin.hwnd)?;
            if !state.events.borrow().is_empty()
                && let Some(wake) = state.wake
            {
                orbment_ui::wake(HWND(wake as *mut _));
            }
        }
        self.persist(id)
    }
    pub fn begin_annotation(&mut self, id: &str) -> Result<()> {
        let pin = self.pins.get(id).context("Pin not found")?;
        let mut state = pin.state.borrow_mut();
        if state.tool.is_empty() {
            state.tool = "rectangle".into();
        }
        state.enter_edit_bar(pin.hwnd)
    }
    pub fn set_wake_hwnd(&mut self, hwnd: isize) {
        self.wake = Some(hwnd);
        for pin in self.pins.values() {
            pin.state.borrow_mut().wake = Some(hwnd);
        }
    }
    pub fn set_capture_excluded(&self, excluded: bool) -> Result<()> {
        for pin in self.pins.values() {
            let mut state = pin.state.borrow_mut();
            unsafe {
                SetWindowDisplayAffinity(
                    pin.hwnd,
                    if excluded {
                        WDA_EXCLUDEFROMCAPTURE
                    } else {
                        WDA_NONE
                    },
                )?;
                state.capture_excluded = excluded;
                state.styles(pin.hwnd)?;
                if excluded {
                    let _ = ShowWindow(pin.toolbar, SW_HIDE);
                    let _ = KillTimer(Some(pin.hwnd), 2);
                    if GetCapture() == pin.hwnd {
                        let _ = ReleaseCapture();
                    }
                } else if state.edit_bar.is_open()
                    && !state.input_suspended()
                    && !state.info.penetrate
                    && !state.collapsed
                {
                    state.show_toolbar_window()?;
                }
            }
        }
        Ok(())
    }
    pub fn image_pin(&mut self, image: CapturedImage, position: Point) -> Result<String> {
        self.create(image, position, "image", None, None)
    }
    pub fn text_pin(&mut self, text: String, html: bool, position: Point) -> Result<String> {
        let plain = if html {
            html2text::from_read(text.as_bytes(), 90)?
        } else {
            text.clone()
        };
        let image = text_card(&plain, None, card_scale(position)?)?;
        self.create(image, position, "text", Some(text), None)
    }
    pub fn color_pin(&mut self, rgb: [u8; 3], position: Point) -> Result<String> {
        let title = crate::capture_overlay::format_color(rgb, "%HEX\n%RGB\n%HSL");
        let image = text_card(&title, Some(rgb), card_scale(position)?)?;
        self.create(
            image,
            position,
            "color",
            Some(format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])),
            None,
        )
    }
    pub fn window_pin(
        &mut self,
        hwnd: isize,
        roi: Option<Rect>,
        position: Point,
    ) -> Result<String> {
        ensure!(
            unsafe { IsWindow(Some(HWND(hwnd as *mut _))).as_bool() },
            "Source window no longer exists"
        );
        let source = CaptureSource::Window { hwnd, roi };
        let image = crate::capture_overlay::capture_source(source.clone())?;
        let stream = CaptureStream::start(source)?;
        self.create(image, position, "window_roi", None, Some(stream))
    }
    fn create(
        &mut self,
        image: CapturedImage,
        position: Point,
        kind: &str,
        text: Option<String>,
        stream: Option<CaptureStream>,
    ) -> Result<String> {
        image.validate()?;
        Rect {
            x: position.x,
            y: position.y,
            width: image.width as f64,
            height: image.height as f64,
        }
        .validate()?;
        let id = format!("{:?}", unsafe { CoCreateGuid()? });
        let mut info = PinInfo {
            id: id.clone(),
            kind: kind.into(),
            group: "default".into(),
            title: text
                .as_deref()
                .unwrap_or("Orbment")
                .chars()
                .take(80)
                .collect(),
            bounds: Rect {
                x: position.x,
                y: position.y,
                width: image.width as f64,
                height: image.height as f64,
            },
            scale_pct: 100.0,
            opacity_pct: self.config.pin.default_opacity_pct as f64,
            topmost: self.config.pin.stays_on_top,
            locked: false,
            penetrate: false,
            thumbnail: false,
            visible: true,
        };
        info.bounds = self.cascade(info.bounds)?;
        self.spawn(info, image, text, PinDocument::default(), stream)?;
        if let Err(error) = self.persist(&id) {
            self.pins.remove(&id);
            self.release_owner_if_empty();
            return Err(error);
        }
        Ok(id)
    }
    fn spawn(
        &mut self,
        info: PinInfo,
        image: CapturedImage,
        text: Option<String>,
        document: PinDocument,
        stream: Option<CaptureStream>,
    ) -> Result<()> {
        if self.owner.is_invalid() {
            self.owner = unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    w!("STATIC"),
                    w!("OrbmentPinOwner"),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(GetModuleHandleW(None)?.into()),
                    None,
                )?
            };
        }
        let result = self.spawn_native(info, image, text, document, stream);
        if result.is_err() {
            self.release_owner_if_empty();
        }
        result
    }
    fn release_owner_if_empty(&mut self) {
        if self.pins.is_empty() && !self.owner.is_invalid() {
            let owner = std::mem::take(&mut self.owner);
            unsafe {
                let _ = DestroyWindow(owner);
            }
        }
    }
    fn spawn_native(
        &mut self,
        info: PinInfo,
        image: CapturedImage,
        text: Option<String>,
        document: PinDocument,
        stream: Option<CaptureStream>,
    ) -> Result<()> {
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = WNDCLASSW {
                style: CS_DBLCLKS | CS_DROPSHADOW,
                lpfnWndProc: Some(pin_proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: w!("OrbmentPinWindow"),
                ..Default::default()
            };
            RegisterClassW(&class);
            let live = stream.is_some();
            let ex = WS_EX_TOOLWINDOW | WS_EX_LAYERED;
            let bounds = info.bounds;
            let title = wide(&info.title);
            let hwnd = CreateWindowExW(
                ex,
                w!("OrbmentPinWindow"),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                bounds.x as i32,
                bounds.y as i32,
                bounds.width as i32,
                bounds.height as i32,
                Some(self.owner),
                None,
                Some(instance.into()),
                None,
            )?;
            let target = if live {
                match PresentTarget::new(self.graphics.clone(), hwnd, image.width, image.height) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        let _ = DestroyWindow(hwnd);
                        return Err(e);
                    }
                }
            } else {
                None
            };
            let redaction_marks = collect_redaction_marks(&document.scene);
            let state = Box::new(RefCell::new(PinState {
                viewport: None,
                info,
                image: Arc::new(image),
                transform: document.transform,
                image_revision: next_image_revision(),
                text,
                scene: document.scene,
                redaction_marks,
                ocr: None,
                native_words: None,
                editor: None,
                target,
                base_cache: None,
                composed_cache: None,
                preview_cache: None,
                render_cache: None,
                mark_preview: None,
                refine: RefineWorker::default(),
                refine_generation: 0,
                refine_timer_deferred: false,
                meta_dirty_pending: Cell::new(false),
                privacy: PrivacySession::with_engine(self.privacy_ocr.clone()),
                capture_excluded: false,
                stream,
                events: self.events.clone(),
                owner: self.owner,
                show_taskbar: self.config.pin.show_taskbar_icon_when_unpinned,
                text_selectable: self.config.pin.text_selectable_default,
                double_click_select: self.config.pin.double_click_text_select,
                text_popup: self.config.pin.show_text_popup_menu,
                comments: self.config.mark.arrow.double_click_comment,
                drag: None,
                last_drag_x: 0.0,
                last_direction: 0.0,
                reversals: 0,
                shake_start: Instant::now(),
                tool: String::new(),
                mark_points: Vec::new(),
                edit_drag: None,
                wake: self.wake,
                mark_config: self.config.mark.clone(),
                mosaic_settings: MosaicSettings::from_config(&self.config.mark.mosaic),
                pending_auto_mosaics: Vec::new(),
                host: hwnd,
                toolbar: HWND::default(),
                toolbar_hover: None,
                toolbar_pressed: None,
                toolbar_above: false,
                toolbar_rect: ui_rect(0., 0., 0., 0.),
                edit_bar: edit_bar::EditBarState::default(),
                collapsed: false,
                last_dpi: GetDpiForWindow(hwnd).max(96),
                menu_open: false,
                keys_down: [false; PIN_KEYS.len()],
                temporary_visibility: Rc::new(TemporaryVisibility {
                    alive: Cell::new(true),
                    needs_present: Cell::new(true),
                    ..Default::default()
                }),
                closing: false,
            }));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, &*state as *const _ as isize);
            let mut pin = PinWindow {
                hwnd,
                toolbar: HWND::default(),
                state,
            };
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(pin_toolbar_proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_HAND)?,
                lpszClassName: w!("OrbmentPinActions"),
                ..Default::default()
            });
            pin.toolbar = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("OrbmentPinActions"),
                w!("Orbment"),
                WS_POPUP,
                0,
                0,
                PIN_TOOLBAR_WIDTH,
                PIN_TOOLBAR_HEIGHT,
                Some(hwnd),
                None,
                Some(instance.into()),
                None,
            )?;
            SetWindowLongPtrW(pin.toolbar, GWLP_USERDATA, &*pin.state as *const _ as isize);
            pin.state.borrow_mut().toolbar = pin.toolbar;
            SetWindowDisplayAffinity(pin.toolbar, WDA_EXCLUDEFROMCAPTURE)?;
            {
                let mut state = pin.state.borrow_mut();
                state.styles(hwnd)?;
                if let Some(stream) = &state.stream {
                    stream.set_wake_window(hwnd);
                }
                state.draw(hwnd)?;
            }
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let enabled = DWMNCRP_ENABLED;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_NCRENDERING_POLICY,
                &enabled as *const _ as *const _,
                4,
            );
            let id = pin.state.borrow().info.id.clone();
            if pin.state.borrow().text_selectable
                && matches!(pin.state.borrow().info.kind.as_str(), "image" | "long_shot")
            {
                pin.state.borrow().queue_ocr_refresh();
                if let Some(wake) = self.wake {
                    orbment_ui::wake(HWND(wake as *mut _));
                }
            }
            self.pins.insert(id, pin);
        }
        Ok(())
    }
    fn persist(&self, id: &str) -> Result<()> {
        let pin = self.pins.get(id).context("Pin not found")?;
        let state = pin.state.borrow();
        let relative = format!("media/pins/{id}.png");
        let temporary = self.data.join(format!("media/pins/{id}.tmp"));
        state.image.save_png(&temporary)?;
        std::fs::rename(&temporary, self.data.join(&relative))?;
        drop(state);
        self.persist_meta(id)
    }
    fn persist_meta(&self, id: &str) -> Result<()> {
        let relative = format!("media/pins/{id}.png");
        if !self.data.join(&relative).try_exists()? {
            return self.persist(id);
        }
        let pin = self.pins.get(id).context("Pin not found")?;
        let state = pin.state.borrow();
        let info = &state.info;
        let monitor = crate::capture_overlay::monitors()?.into_iter().find(|m| {
            m.bounds.contains(Point {
                x: info.bounds.x,
                y: info.bounds.y,
            })
        });
        let document = PinDocument {
            scene: state.scene.clone(),
            transform: state.transform,
        };
        self.db.execute("INSERT INTO pin_records(id,pin_kind,group_name,title,image_rel_path,text_content,annotations_json,monitor_name,monitor_dpi,pos_x,pos_y,width,height,scale_pct,opacity_pct,is_topmost,is_locked,is_penetrate,is_thumbnail,is_active_pin,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,1,strftime('%Y-%m-%dT%H:%M:%fZ','now')) ON CONFLICT(id) DO UPDATE SET pin_kind=excluded.pin_kind,group_name=excluded.group_name,title=excluded.title,image_rel_path=excluded.image_rel_path,text_content=excluded.text_content,annotations_json=excluded.annotations_json,monitor_name=excluded.monitor_name,monitor_dpi=excluded.monitor_dpi,pos_x=excluded.pos_x,pos_y=excluded.pos_y,width=excluded.width,height=excluded.height,scale_pct=excluded.scale_pct,opacity_pct=excluded.opacity_pct,is_topmost=excluded.is_topmost,is_locked=excluded.is_locked,is_penetrate=excluded.is_penetrate,is_thumbnail=excluded.is_thumbnail,is_active_pin=1,closed_at=NULL",
            params![id,info.kind,info.group,info.title,relative,state.text,serde_json::to_string(&document)?,monitor.as_ref().map(|m|m.name.as_str()),monitor.as_ref().map_or(96,|m|m.dpi),info.bounds.x as i32,info.bounds.y as i32,info.bounds.width as u32,info.bounds.height as u32,info.scale_pct,info.opacity_pct,info.topmost,info.locked,info.penetrate,info.thumbnail])?;
        state.clear_dirty_meta_pending();
        Ok(())
    }
    pub fn save(&mut self, id: &str, directory: &Path) -> Result<PathBuf> {
        std::fs::create_dir_all(directory)?;
        self.counter += 1;
        let pin = self.pins.get(id).context("Pin not found")?;
        let state = pin.state.borrow();
        let filename = save_template::expand(
            &self.config.save.manual_save_pattern,
            &SaveTemplateContext::now(&state.info.title, self.counter),
        );
        let path = directory.join(filename);
        state.full_resolution_image()?.save_png_unique(&path)
    }
    pub fn close(&mut self, id: &str) -> Result<()> {
        let pin = self.pins.get(id).context("Pin not found")?;
        let finished = pin.state.borrow_mut().finish_editor(pin.hwnd);
        let persistence = finished.and_then(|_| self.persist(id))
            .and_then(|_| {
                self.db.execute("UPDATE pin_records SET is_active_pin=0,closed_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1",[id])?;
                Ok(())
            });
        if let Err(error) = persistence {
            {
                let mut state = pin.state.borrow_mut();
                state.closing = false;
                state.temporary_visibility.visible.set([true, false]);
            }
            pin.show(true);
            return Err(error);
        }
        self.pins.remove(id);
        self.release_owner_if_empty();
        let history = self.config.pin.max_history_pins;
        let mut statement=self.db.prepare("SELECT id,image_rel_path FROM pin_records WHERE is_active_pin=0 ORDER BY closed_at DESC LIMIT -1 OFFSET ?1")?;
        let old = statement
            .query_map([history], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        for (id, path) in old {
            if let Some(path) = path {
                let path = self.safe_image_path(&path)?;
                if path.exists() {
                    std::fs::remove_file(path)?;
                }
            }
            self.db
                .execute("DELETE FROM pin_records WHERE id=?1", [id])?;
        }
        Ok(())
    }
    fn safe_image_path(&self, path: &str) -> Result<PathBuf> {
        let relative = Path::new(path);
        ensure!(
            !relative.is_absolute()
                && relative
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
            "Pin image path escapes data directory"
        );
        Ok(self.data.join(relative))
    }
    fn restore_id(&mut self, id: &str) -> Result<()> {
        let (mut info,path,text,scene,dpi)=self.db.query_row("SELECT pin_kind,group_name,title,pos_x,pos_y,width,height,scale_pct,opacity_pct,is_topmost,is_locked,is_penetrate,is_thumbnail,image_rel_path,text_content,annotations_json,monitor_dpi FROM pin_records WHERE id=?1",[id],|row|Ok((PinInfo{id:id.into(),kind:row.get(0)?,group:row.get(1)?,title:row.get::<_,Option<String>>(2)?.unwrap_or_default(),bounds:Rect{x:row.get::<_,i32>(3)? as f64,y:row.get::<_,i32>(4)? as f64,width:row.get::<_,u32>(5)? as f64,height:row.get::<_,u32>(6)? as f64},scale_pct:row.get(7)?,opacity_pct:row.get(8)?,topmost:row.get(9)?,locked:row.get(10)?,penetrate:row.get(11)?,thumbnail:row.get(12)?,visible:true},row.get::<_,Option<String>>(13)?,row.get::<_,Option<String>>(14)?,row.get::<_,Option<String>>(15)?,row.get::<_,u32>(16)?)))?;
        let image = CapturedImage::load(
            &self.safe_image_path(&path.context("Pin has no persisted image")?)?,
        )?;
        let document = scene
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or_default();
        let monitors = crate::capture_overlay::monitors()?;
        let monitor = monitors
            .iter()
            .find(|m| m.bounds.intersection(info.bounds).is_some())
            .unwrap_or(&monitors[0]);
        let factor = monitor.dpi as f64 / dpi.max(1) as f64;
        info.scale_pct = (info.scale_pct * factor).clamp(10.0, 800.0);
        info.bounds.width = (info.bounds.width * factor).min(monitor.bounds.width);
        info.bounds.height = (info.bounds.height * factor).min(monitor.bounds.height);
        info.bounds.x = info.bounds.x.clamp(
            monitor.bounds.x,
            monitor.bounds.x + monitor.bounds.width - info.bounds.width,
        );
        info.bounds.y = info.bounds.y.clamp(
            monitor.bounds.y,
            monitor.bounds.y + monitor.bounds.height - info.bounds.height,
        );
        info.bounds = self.cascade(info.bounds)?;
        // HWND values are session-local. A restored live pin is its last persisted frame.
        if info.kind == "window_roi" {
            info.kind = "image".into();
        }
        self.spawn(info, image, text, document, None)?;
        if let Err(error) = self.persist_meta(id) {
            self.pins.remove(id);
            self.release_owner_if_empty();
            return Err(error);
        }
        Ok(())
    }
    pub fn restore(&mut self) -> Result<usize> {
        let ids = self
            .db
            .prepare("SELECT id FROM pin_records WHERE is_active_pin=1 ORDER BY created_at")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut restored = 0;
        for id in ids {
            if !self.pins.contains_key(&id) {
                self.restore_id(&id)?;
                restored += 1;
            }
        }
        Ok(restored)
    }
    pub fn restore_last(&mut self) -> Result<Option<String>> {
        let id = self
            .db
            .query_row(
                "SELECT id FROM pin_records WHERE is_active_pin=0 ORDER BY closed_at DESC LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(id) = &id {
            self.restore_id(id)?;
        }
        Ok(id)
    }
    pub fn show_group(&mut self, group: Option<&str>, visible: bool) -> Result<()> {
        for (id, pin) in &self.pins {
            if group.is_none_or(|group| pin.state.borrow().info.group == group) {
                if !visible && pin.state.borrow().meta_dirty_pending.get() {
                    self.persist_meta(id)?;
                }
                pin.show(visible);
            }
        }
        Ok(())
    }
    pub fn set_visible(&mut self, id: &str, visible: bool) -> Result<()> {
        let pin = self.pins.get(id).context("Pin not found")?;
        ensure!(!pin.state.borrow().closing, "Pin is closing");
        if visible {
            pin.state.borrow().styles(pin.hwnd)?;
        } else if pin.state.borrow().meta_dirty_pending.get() {
            self.persist_meta(id)?;
        }
        pin.show(visible);
        Ok(())
    }
    pub fn set_controls(
        &mut self,
        id: &str,
        topmost: bool,
        locked: bool,
        penetrate: bool,
        thumbnail: bool,
        opacity: f64,
    ) -> Result<()> {
        ensure!(
            opacity.is_finite() && (5.0..=100.0).contains(&opacity),
            "Pin opacity must be 5–100 percent"
        );
        let pin = self.pins.get(id).context("Pin not found")?;
        {
            let mut state = pin.state.borrow_mut();
            state.info.topmost = topmost;
            state.info.locked = locked;
            state.info.penetrate = penetrate;
            state.info.thumbnail = thumbnail;
            state.info.opacity_pct = opacity;
            if penetrate {
                state.edit_bar.close();
                unsafe {
                    let _ = ShowWindow(pin.toolbar, SW_HIDE);
                    let _ = KillTimer(Some(pin.hwnd), 2);
                }
            }
            state.styles(pin.hwnd)?;
            state.draw(pin.hwnd)?;
        }
        self.persist_meta(id)
    }
    pub fn rebuild_graphics(&mut self, graphics: Rc<D2dContext>) -> Result<()> {
        self.graphics = graphics;
        for pin in self.pins.values() {
            let mut state = pin.state.borrow_mut();
            if state.stream.is_some() {
                state.target = None;
                state.target = Some(PresentTarget::new(
                    self.graphics.clone(),
                    pin.hwnd,
                    state.image.width,
                    state.image.height,
                )?);
                state.draw(pin.hwnd)?;
            }
        }
        Ok(())
    }
    pub fn poll(&mut self) -> Vec<PinEvent> {
        let (pending, dirty) = coalesce_dirty(std::mem::take(&mut *self.events.borrow_mut()));
        let mut events = Vec::new();
        for event in pending {
            match event {
                Pending::Dirty(_) | Pending::DirtyMeta(_) => unreachable!(),
                Pending::Close(id) => {
                    if self.pins.contains_key(&id) {
                        match self.close(&id) {
                            Ok(()) => events.push(PinEvent::Closed(id)),
                            Err(error) => {
                                events.push(PinEvent::Error(error.to_string()));
                                if !self.pins.contains_key(&id) {
                                    events.push(PinEvent::Closed(id));
                                }
                            }
                        }
                    }
                }
                Pending::HideOthers(id) => {
                    let others_visible = self
                        .pins
                        .iter()
                        .any(|(other, pin)| other != &id && pin.state.borrow().info.visible);
                    for (other, pin) in &self.pins {
                        if other != &id {
                            if others_visible
                                && pin.state.borrow().meta_dirty_pending.get()
                                && let Err(error) = self.persist_meta(other)
                            {
                                events.push(PinEvent::Error(error.to_string()));
                            }
                            pin.show(!others_visible);
                        }
                    }
                }
                Pending::Action(id, action) => events.push(PinEvent::Action { id, action }),
                Pending::Error(error) => events.push(PinEvent::Error(error)),
            }
        }
        for (id, image_changed) in dirty {
            if self.pins.contains_key(&id) {
                let result = if image_changed {
                    self.persist(&id)
                } else {
                    self.persist_meta(&id)
                };
                if let Err(error) = result {
                    events.push(PinEvent::Error(error.to_string()));
                }
            }
        }
        events
    }
    pub fn shutdown(&mut self) -> Result<()> {
        for id in self.pins.keys().cloned().collect::<Vec<_>>() {
            let pin = &self.pins[&id];
            pin.state.borrow_mut().finish_editor(pin.hwnd)?;
            self.persist(&id)?;
        }
        self.pins.clear();
        self.release_owner_if_empty();
        orbment_core::db::checkpoint(&self.db)
    }
}
impl Drop for PinManager {
    fn drop(&mut self) {
        for (id, pin) in &self.pins {
            if pin.state.borrow().meta_dirty_pending.get() {
                let _ = self.persist_meta(id);
            }
        }
        self.pins.clear();
        self.release_owner_if_empty();
    }
}

fn cascade_bounds(mut bounds: Rect, monitor: Rect, occupied: &[Point]) -> Rect {
    let max_x = (monitor.x + monitor.width - bounds.width).max(monitor.x);
    let max_y = (monitor.y + monitor.height - bounds.height).max(monitor.y);
    bounds.x = bounds.x.clamp(monitor.x, max_x);
    bounds.y = bounds.y.clamp(monitor.y, max_y);
    let clear = |x: f64, y: f64| occupied.iter().all(|p| (p.x - x).hypot(p.y - y) >= 16.);
    for _ in 0..=occupied.len() {
        if clear(bounds.x, bounds.y) {
            return bounds;
        }
        bounds.x = if bounds.x + 28. <= max_x {
            bounds.x + 28.
        } else {
            monitor.x
        };
        bounds.y = if bounds.y + 28. <= max_y {
            bounds.y + 28.
        } else {
            monitor.y
        };
    }
    // At an edge the diagonal can cycle; scan distinct in-bounds slots instead.
    let columns = ((max_x - monitor.x) / 28.).floor() as usize + 1;
    let rows = ((max_y - monitor.y) / 28.).floor() as usize + 1;
    for index in 0..columns.saturating_mul(rows).min(occupied.len() + 1) {
        let x = monitor.x + (index % columns) as f64 * 28.;
        let y = monitor.y + (index / columns) as f64 * 28.;
        if clear(x, y) {
            bounds.x = x;
            bounds.y = y;
            break;
        }
    }
    bounds
}

fn card_scale(position: Point) -> Result<f64> {
    ensure!(
        position.x.is_finite() && position.y.is_finite(),
        "Invalid card position"
    );
    unsafe {
        let monitor = MonitorFromPoint(
            POINT {
                x: position.x.round() as i32,
                y: position.y.round() as i32,
            },
            MONITOR_DEFAULTTONEAREST,
        );
        let (mut x, mut y) = (0, 0);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y)?;
        Ok((f64::from(x) / 96.).max(1.))
    }
}

fn text_card(text: &str, color: Option<[u8; 3]>, scale: f64) -> Result<CapturedImage> {
    ensure!(
        scale.is_finite() && (1.0..=8.0).contains(&scale),
        "Invalid card DPI scale"
    );
    let width = (480. * scale).round() as u32;
    let padding = (16. * scale).round() as i32;
    let swatch = if color.is_some() {
        (120. * scale).round() as i32
    } else {
        0
    };
    let measure = Dib::new(1, 1)?;
    unsafe {
        let font = CreateFontW(
            -(22. * scale).round() as i32,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH.0 as u32,
            w!("Microsoft YaHei UI"),
        );
        ensure!(!font.is_invalid(), "Cannot create card font");
        let result = (|| -> Result<CapturedImage> {
            let mut value = wide(text);
            value.pop();
            let mut calc_rect = RECT {
                right: width as i32 - 2 * padding,
                ..Default::default()
            };
            let old = SelectObject(measure.dc, HGDIOBJ(font.0));
            let measured = DrawTextW(
                measure.dc,
                &mut value,
                &mut calc_rect,
                DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX | DT_EDITCONTROL,
            );
            SelectObject(measure.dc, old);
            ensure!(value.is_empty() || measured > 0, "Cannot measure card text");
            let height = (calc_rect.bottom - calc_rect.top + 2 * padding)
                .max((120. * scale).round() as i32)
                .checked_add(swatch)
                .context("Card text height overflow")? as u32;
            // Reject oversized input rather than silently discarding wrapped lines.
            ensure!(
                height <= 32_768 && u64::from(width) * u64::from(height) <= 64 * 1024 * 1024,
                "Card text exceeds the bitmap size limit"
            );
            let dib = Dib::new(width, height)?;
            let pixels =
                std::slice::from_raw_parts_mut(dib.bits, width as usize * height as usize * 4);
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel.copy_from_slice(&[245, 248, 255, 255]);
            }
            if let Some([r, g, b]) = color {
                for pixel in pixels[..swatch as usize * width as usize * 4]
                    .as_chunks_mut::<4>()
                    .0
                {
                    pixel.copy_from_slice(&[b, g, r, 255]);
                }
            }
            let old = SelectObject(dib.dc, HGDIOBJ(font.0));
            SetBkMode(dib.dc, TRANSPARENT);
            SetTextColor(dib.dc, COLORREF(0x202020));
            let mut rect = RECT {
                left: padding,
                top: swatch + padding,
                right: width as i32 - padding,
                bottom: height as i32 - padding,
            };
            DrawTextW(
                dib.dc,
                &mut value,
                &mut rect,
                DT_WORDBREAK | DT_NOPREFIX | DT_EDITCONTROL,
            );
            SelectObject(dib.dc, old);
            let mut image = dib.image();
            for pixel in image.pixels.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
            Ok(image)
        })();
        let _ = DeleteObject(HGDIOBJ(font.0));
        result
    }
}

fn draw_penetration_border(image: &mut CapturedImage) {
    draw_penetration_border_pixels(&mut image.pixels, image.width, image.height);
}

fn draw_penetration_border_pixels(pixels: &mut [u8], width: u32, height: u32) {
    let width = width as usize;
    let height = height as usize;
    if width == 0 || height == 0 {
        return;
    }
    for (y, row) in pixels
        .as_chunks_mut::<4>()
        .0
        .chunks_exact_mut(width)
        .enumerate()
    {
        const COLOR: [u8; 4] = [0, 130, 255, 255];
        if width <= 6 || y < 3 || y >= height.saturating_sub(3) {
            row.fill(COLOR);
        } else {
            row[..3].fill(COLOR);
            row[width - 3..].fill(COLOR);
        }
    }
}

fn collapsed_bar_title(info: &PinInfo, image_width: u32, image_height: u32) -> String {
    // Never derive collapsed titles from raw text, OCR, or user content to avoid leaking secrets.
    match info.kind.as_str() {
        "text" => "文本贴图".into(),
        "color" => "色卡贴图".into(),
        "window_roi" => format!("窗口贴图 · {image_width}×{image_height}"),
        "long_shot" => format!("长图贴图 · {image_width}×{image_height}"),
        "image" => format!("图片贴图 · {image_width}×{image_height}"),
        _ => "桌面贴图".into(),
    }
}

fn elide_ui_text(
    text: &str,
    size_px: f64,
    argb: u32,
    max_width: u32,
) -> Result<(String, tiny_skia::Pixmap)> {
    let full = crate::canvas_mark::render_ui_text(text, size_px, false, argb)?;
    if full.width() <= max_width || max_width == 0 {
        return Ok((text.to_string(), full));
    }
    let chars: Vec<char> = text.chars().collect();
    let mut low = 0usize;
    let mut high = chars.len();
    let mut best: Option<(String, tiny_skia::Pixmap)> = None;
    while low < high {
        let mid = (low + high).div_ceil(2);
        let mut candidate: String = chars[..mid].iter().collect();
        candidate.push('…');
        let pixmap = crate::canvas_mark::render_ui_text(&candidate, size_px, false, argb)?;
        if pixmap.width() <= max_width {
            best = Some((candidate, pixmap));
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    if let Some(result) = best {
        return Ok(result);
    }
    let ellipsis = crate::canvas_mark::render_ui_text("…", size_px, false, argb)?;
    Ok(("…".into(), ellipsis))
}

#[inline(always)]
fn premultiply_bgra(mut pixel: [u8; 4]) -> [u8; 4] {
    if pixel[3] == 255 {
        return pixel;
    }
    let alpha = u16::from(pixel[3]);
    pixel[0] = (u16::from(pixel[0]) * alpha / 255) as u8;
    pixel[1] = (u16::from(pixel[1]) * alpha / 255) as u8;
    pixel[2] = (u16::from(pixel[2]) * alpha / 255) as u8;
    pixel
}

fn fill_transformed_premultiplied_bgra(
    source: &CapturedImage,
    transform: PinTransform,
    penetrate: bool,
    dst: &mut [u8],
) {
    let (width, height) = transform.dimensions(source.width, source.height);
    write_transformed_bgra::<true>(transform, source, dst);
    if penetrate {
        draw_penetration_border_pixels(dst, width, height);
    }
}

fn transformed_premultiplied_dib(
    source: &CapturedImage,
    transform: PinTransform,
    penetrate: bool,
    reusable: Option<Dib>,
) -> Result<Dib> {
    source.validate().context("Pin image dimensions invalid")?;
    let (width, height) = transform.dimensions(source.width, source.height);
    let dib = match reusable {
        Some(dib) if dib.width == width && dib.height == height => dib,
        _ => Dib::new(width, height)?,
    };
    let byte_len = width as usize * height as usize * 4;
    let dst = unsafe { std::slice::from_raw_parts_mut(dib.bits, byte_len) };
    fill_transformed_premultiplied_bgra(source, transform, penetrate, dst);
    Ok(dib)
}

fn premultiplied_dib_into(image: &CapturedImage, reusable: Option<Dib>) -> Result<Dib> {
    transformed_premultiplied_dib(image, PinTransform::default(), false, reusable)
}

fn premultiplied_dib(image: &CapturedImage) -> Result<Dib> {
    premultiplied_dib_into(image, None)
}

fn resize_triangle_bgra(source: &CapturedImage, width: u32, height: u32) -> Result<CapturedImage> {
    // Triangle filtering is channel-independent across all four 8-bit lanes,
    // so BGRA bytes can be resampled directly without cloning or channel swaps.
    let view = image::ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(
        source.width,
        source.height,
        source.pixels.as_slice(),
    )
    .context("Pin image dimensions invalid")?;
    let scaled =
        image::imageops::resize(&view, width, height, image::imageops::FilterType::Triangle);
    Ok(CapturedImage {
        width,
        height,
        pixels: scaled.into_raw(),
    })
}

fn build_refined_image(
    source: &Arc<CapturedImage>,
    width: u32,
    height: u32,
    penetrate: bool,
) -> Result<Arc<CapturedImage>> {
    let mut image = if width != source.width || height != source.height {
        resize_triangle_bgra(source, width, height)?
    } else if penetrate {
        source.as_ref().clone()
    } else {
        return Ok(Arc::clone(source));
    };
    if penetrate {
        draw_penetration_border(&mut image);
    }
    Ok(Arc::new(image))
}

#[inline(always)]
fn unpack_bgra_u64(pixel: [u8; 4]) -> u64 {
    u64::from(pixel[0])
        | (u64::from(pixel[1]) << 16)
        | (u64::from(pixel[2]) << 32)
        | (u64::from(pixel[3]) << 48)
}

fn bilinear_sample_coord(dst_index: usize, src_len: usize, dst_len: usize) -> (usize, usize, u32) {
    if src_len <= 1 {
        return (0, 0, 0);
    }
    let max_coord = (src_len - 1) as f64;
    let pos =
        ((dst_index as f64 + 0.5) * src_len as f64 / dst_len as f64 - 0.5).clamp(0.0, max_coord);
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(src_len - 1);
    let weight = ((pos - lo as f64) * 256.0).round() as u32;
    (lo, hi, weight.min(256))
}

// Independent horizontal stripes. Keep one on the calling thread and bound
// the rest by the same worker limit as rotations. No idle pool per pin.
fn preview_bands(
    width: u32,
    height: u32,
    dst: &mut [u8],
    render: impl Fn(usize, &mut [u8]) + Sync,
) {
    let count = transform_thread_count(width as usize * height as usize, height as usize);
    if count == 1 {
        return render(0, dst);
    }
    let rows = (height as usize).div_ceil(count);
    let bytes = rows * width as usize * 4;
    let (first, rest) = dst.split_at_mut(bytes);
    std::thread::scope(|scope| {
        let render = &render;
        for (i, band) in rest.chunks_mut(bytes).enumerate() {
            scope.spawn(move || render((i + 1) * rows, band));
        }
        render(0, first);
    });
}

fn fill_fast_preview_premultiplied_bgra(
    source: &CapturedImage,
    width: u32,
    height: u32,
    penetrate: bool,
    dst: &mut [u8],
) {
    let src_w = source.width as usize;
    let src_h = source.height as usize;
    let dst_w = width as usize;
    let dst_h = height as usize;
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    let src_pixels = source.pixels.as_chunks::<4>().0;
    let dst_pixels = dst.as_chunks_mut::<4>().0;
    if dst_w == src_w && dst_h == src_h {
        for (dst_px, &src_px) in dst_pixels.iter_mut().zip(src_pixels) {
            *dst_px = premultiply_bgra(src_px);
        }
    } else if u64::from(width) * u64::from(height) > BILINEAR_PREVIEW_MAX_PIXELS
        || (src_w == 1 && src_h == 1)
    {
        scaled::preview(
            source,
            (width, height),
            View {
                x: 0,
                y: 0,
                width,
                height,
            },
            penetrate,
            dst,
        );
        return;
    } else {
        const MASK_LOW8_PER_16: u64 = 0x00ff_00ff_00ff_00ff;
        const ROUND_HALF_8: u64 = 0x0080_0080_0080_0080;
        let x_samples: Vec<(usize, usize, u32)> = (0..dst_w)
            .map(|dx| bilinear_sample_coord(dx, src_w, dst_w))
            .collect();
        preview_bands(width, height, dst, |start, band| {
            for (dy, dst_row) in band
                .as_chunks_mut::<4>()
                .0
                .chunks_exact_mut(dst_w)
                .enumerate()
            {
                let (y0, y1, wy) = bilinear_sample_coord(start + dy, src_h, dst_h);
                let wy_inv = u64::from(256 - wy);
                let wy = u64::from(wy);
                let row0 = &src_pixels[y0 * src_w..(y0 + 1) * src_w];
                let row1 = &src_pixels[y1 * src_w..(y1 + 1) * src_w];
                for (dst_px, &(x0, x1, wx)) in dst_row.iter_mut().zip(&x_samples) {
                    let wx_inv = u64::from(256 - wx);
                    let wx = u64::from(wx);
                    let top = unpack_bgra_u64(row0[x0]) * wx_inv + unpack_bgra_u64(row0[x1]) * wx;
                    let bot = unpack_bgra_u64(row1[x0]) * wx_inv + unpack_bgra_u64(row1[x1]) * wx;
                    let top_r = ((top + ROUND_HALF_8) >> 8) & MASK_LOW8_PER_16;
                    let bot_r = ((bot + ROUND_HALF_8) >> 8) & MASK_LOW8_PER_16;
                    let blended =
                        ((top_r * wy_inv + bot_r * wy + ROUND_HALF_8) >> 8) & MASK_LOW8_PER_16;
                    *dst_px = premultiply_bgra([
                        blended as u8,
                        (blended >> 16) as u8,
                        (blended >> 32) as u8,
                        (blended >> 48) as u8,
                    ]);
                }
            }
        });
    }
    if penetrate {
        draw_penetration_border_pixels(dst, width, height);
    }
}

fn fill_fast_transformed_preview_impl<const GRAY: bool, const INVERT: bool>(
    source: &CapturedImage,
    transform: PinTransform,
    width: u32,
    height: u32,
    dst: &mut [u8],
) {
    let src_w = source.width as usize;
    let src_h = source.height as usize;
    let dst_w = width as usize;
    let dst_h = height as usize;
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    let src_pixels = source.pixels.as_chunks::<4>().0;
    let dst_pixels = dst.as_chunks_mut::<4>().0;
    let qt = transform.quarter_turns % 4;
    let use_nearest = u64::from(width) * u64::from(height) > BILINEAR_PREVIEW_MAX_PIXELS
        || (src_w == 1 && src_h == 1);

    if qt.is_multiple_of(2) {
        let eff_fh = transform.flip_horizontal ^ (qt == 2);
        let eff_fv = transform.flip_vertical ^ (qt == 2);
        if use_nearest {
            let x_map: Vec<usize> = (0..dst_w)
                .map(|dx| {
                    let tx = ((dx as u64 * 2 + 1) * src_w as u64 / (dst_w as u64 * 2))
                        .min(src_w as u64 - 1) as usize;
                    if eff_fh { src_w - 1 - tx } else { tx }
                })
                .collect();
            for (dy, dst_row) in dst_pixels.chunks_exact_mut(dst_w).enumerate() {
                let ty = ((dy as u64 * 2 + 1) * src_h as u64 / (dst_h as u64 * 2))
                    .min(src_h as u64 - 1) as usize;
                let sy = if eff_fv { src_h - 1 - ty } else { ty };
                let src_row = &src_pixels[sy * src_w..(sy + 1) * src_w];
                for (dst_px, &sx) in dst_row.iter_mut().zip(&x_map) {
                    *dst_px = map_transform_pixel::<GRAY, INVERT, true>(src_row[sx]);
                }
            }
        } else {
            const MASK_LOW8_PER_16: u64 = 0x00ff_00ff_00ff_00ff;
            const ROUND_HALF_8: u64 = 0x0080_0080_0080_0080;
            let x_samples: Vec<(usize, usize, u32)> = (0..dst_w)
                .map(|dx| {
                    let (tx0, tx1, wx) = bilinear_sample_coord(dx, src_w, dst_w);
                    if eff_fh {
                        (src_w - 1 - tx0, src_w - 1 - tx1, wx)
                    } else {
                        (tx0, tx1, wx)
                    }
                })
                .collect();
            for (dy, dst_row) in dst_pixels.chunks_exact_mut(dst_w).enumerate() {
                let (ty0, ty1, wy) = bilinear_sample_coord(dy, src_h, dst_h);
                let (y0, y1) = if eff_fv {
                    (src_h - 1 - ty0, src_h - 1 - ty1)
                } else {
                    (ty0, ty1)
                };
                let wy_inv = u64::from(256 - wy);
                let wy = u64::from(wy);
                let row0 = &src_pixels[y0 * src_w..(y0 + 1) * src_w];
                let row1 = &src_pixels[y1 * src_w..(y1 + 1) * src_w];
                for (dst_px, &(x0, x1, wx)) in dst_row.iter_mut().zip(&x_samples) {
                    let wx_inv = u64::from(256 - wx);
                    let wx = u64::from(wx);
                    let top = unpack_bgra_u64(transform_pixel::<GRAY, INVERT>(row0[x0])) * wx_inv
                        + unpack_bgra_u64(transform_pixel::<GRAY, INVERT>(row0[x1])) * wx;
                    let bot = unpack_bgra_u64(transform_pixel::<GRAY, INVERT>(row1[x0])) * wx_inv
                        + unpack_bgra_u64(transform_pixel::<GRAY, INVERT>(row1[x1])) * wx;
                    let top_r = ((top + ROUND_HALF_8) >> 8) & MASK_LOW8_PER_16;
                    let bot_r = ((bot + ROUND_HALF_8) >> 8) & MASK_LOW8_PER_16;
                    let blended =
                        ((top_r * wy_inv + bot_r * wy + ROUND_HALF_8) >> 8) & MASK_LOW8_PER_16;
                    *dst_px = premultiply_bgra([
                        blended as u8,
                        (blended >> 16) as u8,
                        (blended >> 32) as u8,
                        (blended >> 48) as u8,
                    ]);
                }
            }
        }
        return;
    }

    let rev_x = (qt == 1) ^ transform.flip_vertical;
    let rev_y = (qt == 3) ^ transform.flip_horizontal;
    if use_nearest {
        let sy_map: Vec<usize> = (0..dst_w)
            .map(|dx| {
                let tx = ((dx as u64 * 2 + 1) * src_h as u64 / (dst_w as u64 * 2))
                    .min(src_h as u64 - 1) as usize;
                if rev_x { src_h - 1 - tx } else { tx }
            })
            .collect();
        let sx_map: Vec<usize> = (0..dst_h)
            .map(|dy| {
                let ty = ((dy as u64 * 2 + 1) * src_w as u64 / (dst_h as u64 * 2))
                    .min(src_w as u64 - 1) as usize;
                if rev_y { src_w - 1 - ty } else { ty }
            })
            .collect();
        let mut tile = [[[0u8; 4]; TRANSPOSE_TILE]; TRANSPOSE_TILE];
        for by in (0..dst_h).step_by(TRANSPOSE_TILE) {
            let bh = (dst_h - by).min(TRANSPOSE_TILE);
            let sx_slice = &sx_map[by..by + bh];
            for bx in (0..dst_w).step_by(TRANSPOSE_TILE) {
                let bw = (dst_w - bx).min(TRANSPOSE_TILE);
                for (lx, &sy) in sy_map[bx..bx + bw].iter().enumerate() {
                    let src_row = &src_pixels[sy * src_w..(sy + 1) * src_w];
                    for (tile_row, &sx) in tile[..bh].iter_mut().zip(sx_slice) {
                        tile_row[lx] = map_transform_pixel::<GRAY, INVERT, true>(src_row[sx]);
                    }
                }
                for (ly, tile_row) in tile[..bh].iter().enumerate() {
                    let dst_start = (by + ly) * dst_w + bx;
                    dst_pixels[dst_start..dst_start + bw].copy_from_slice(&tile_row[..bw]);
                }
            }
        }
    } else {
        const MASK_LOW8_PER_16: u64 = 0x00ff_00ff_00ff_00ff;
        const ROUND_HALF_8: u64 = 0x0080_0080_0080_0080;
        let sy_samples: Vec<(usize, usize, u32)> = (0..dst_w)
            .map(|dx| {
                let (tx0, tx1, wx) = bilinear_sample_coord(dx, src_h, dst_w);
                if rev_x {
                    (src_h - 1 - tx0, src_h - 1 - tx1, wx)
                } else {
                    (tx0, tx1, wx)
                }
            })
            .collect();
        let sx_samples: Vec<(usize, usize, u32)> = (0..dst_h)
            .map(|dy| {
                let (ty0, ty1, wy) = bilinear_sample_coord(dy, src_w, dst_h);
                if rev_y {
                    (src_w - 1 - ty0, src_w - 1 - ty1, wy)
                } else {
                    (ty0, ty1, wy)
                }
            })
            .collect();
        let mut tile = [[[0u8; 4]; TRANSPOSE_TILE]; TRANSPOSE_TILE];
        for by in (0..dst_h).step_by(TRANSPOSE_TILE) {
            let bh = (dst_h - by).min(TRANSPOSE_TILE);
            let sx_slice = &sx_samples[by..by + bh];
            for bx in (0..dst_w).step_by(TRANSPOSE_TILE) {
                let bw = (dst_w - bx).min(TRANSPOSE_TILE);
                for (lx, &(sy0, sy1, wx)) in sy_samples[bx..bx + bw].iter().enumerate() {
                    let wx_inv = u64::from(256 - wx);
                    let wx = u64::from(wx);
                    let row0 = &src_pixels[sy0 * src_w..(sy0 + 1) * src_w];
                    let row1 = &src_pixels[sy1 * src_w..(sy1 + 1) * src_w];
                    for (tile_row, &(sx0, sx1, wy)) in tile[..bh].iter_mut().zip(sx_slice) {
                        let wy_inv = u64::from(256 - wy);
                        let wy = u64::from(wy);
                        let top = unpack_bgra_u64(transform_pixel::<GRAY, INVERT>(row0[sx0]))
                            * wx_inv
                            + unpack_bgra_u64(transform_pixel::<GRAY, INVERT>(row1[sx0])) * wx;
                        let bot = unpack_bgra_u64(transform_pixel::<GRAY, INVERT>(row0[sx1]))
                            * wx_inv
                            + unpack_bgra_u64(transform_pixel::<GRAY, INVERT>(row1[sx1])) * wx;
                        let top_r = ((top + ROUND_HALF_8) >> 8) & MASK_LOW8_PER_16;
                        let bot_r = ((bot + ROUND_HALF_8) >> 8) & MASK_LOW8_PER_16;
                        let blended =
                            ((top_r * wy_inv + bot_r * wy + ROUND_HALF_8) >> 8) & MASK_LOW8_PER_16;
                        tile_row[lx] = premultiply_bgra([
                            blended as u8,
                            (blended >> 16) as u8,
                            (blended >> 32) as u8,
                            (blended >> 48) as u8,
                        ]);
                    }
                }
                for (ly, tile_row) in tile[..bh].iter().enumerate() {
                    let dst_start = (by + ly) * dst_w + bx;
                    dst_pixels[dst_start..dst_start + bw].copy_from_slice(&tile_row[..bw]);
                }
            }
        }
    }
}

fn fill_fast_transformed_preview_premultiplied_bgra(
    source: &CapturedImage,
    transform: PinTransform,
    width: u32,
    height: u32,
    penetrate: bool,
    dst: &mut [u8],
) {
    if transform.is_identity() {
        fill_fast_preview_premultiplied_bgra(source, width, height, penetrate, dst);
        return;
    }
    let (trans_w, trans_h) = transform.dimensions(source.width, source.height);
    if width == trans_w && height == trans_h {
        fill_transformed_premultiplied_bgra(source, transform, penetrate, dst);
        return;
    }
    match (transform.grayscale, transform.invert) {
        (false, false) => fill_fast_transformed_preview_impl::<false, false>(
            source, transform, width, height, dst,
        ),
        (true, false) => {
            fill_fast_transformed_preview_impl::<true, false>(source, transform, width, height, dst)
        }
        (false, true) => {
            fill_fast_transformed_preview_impl::<false, true>(source, transform, width, height, dst)
        }
        (true, true) => {
            fill_fast_transformed_preview_impl::<true, true>(source, transform, width, height, dst)
        }
    }
    if penetrate {
        draw_penetration_border_pixels(dst, width, height);
    }
}

fn fast_scale_premultiplied_dib(
    source: &CapturedImage,
    key: &PinRenderKey,
    reusable: Option<Dib>,
) -> Result<Dib> {
    let (width, height) = key.buffer_size();
    let dib = match reusable {
        Some(dib) if dib.width == width && dib.height == height => dib,
        _ => Dib::new(width, height)?,
    };
    // SAFETY: take_reusable_dib checks both dimensions. Until presentation,
    // the pin exclusively owns the entire 32-bit top-down DIB.
    let len = width as usize * height as usize * 4;
    let pixels = unsafe { std::slice::from_raw_parts_mut(dib.bits, len) };
    if key.view.is_none() && u64::from(width) * u64::from(height) <= BILINEAR_PREVIEW_MAX_PIXELS {
        fill_fast_preview_premultiplied_bgra(source, width, height, key.penetrate, pixels);
    } else {
        let view = key.view.unwrap_or(View {
            x: 0,
            y: 0,
            width,
            height,
        });
        preview_bands(width, height, pixels, |start, band| {
            let stripe = View {
                y: view.y + start as u32,
                height: (band.len() / (width as usize * 4)) as u32,
                ..view
            };
            scaled::preview(source, (key.width, key.height), stripe, key.penetrate, band);
        });
    }
    Ok(dib)
}

fn fast_transform_scale_premultiplied_dib(
    source: &CapturedImage,
    transform: PinTransform,
    width: u32,
    height: u32,
    penetrate: bool,
    reusable: Option<Dib>,
) -> Result<Dib> {
    let dib = match reusable {
        Some(dib) if dib.width == width && dib.height == height => dib,
        _ => Dib::new(width, height)?,
    };
    let byte_len = width as usize * height as usize * 4;
    let dst = unsafe { std::slice::from_raw_parts_mut(dib.bits, byte_len) };
    fill_fast_transformed_preview_premultiplied_bgra(
        source, transform, width, height, penetrate, dst,
    );
    Ok(dib)
}

fn cursor_in_toolbar_bridge(
    cursor: Point,
    host: Rect,
    toolbar_panel: Rect,
    toolbar_above: bool,
) -> bool {
    let left = host.x.min(toolbar_panel.x);
    let right = (host.x + host.width).max(toolbar_panel.x + toolbar_panel.width);
    let (top, bottom) = if toolbar_above {
        (toolbar_panel.y + toolbar_panel.height - 2.0, host.y + 2.0)
    } else {
        (host.y + host.height - 2.0, toolbar_panel.y + 2.0)
    };
    bottom > top && cursor.x >= left && cursor.x <= right && cursor.y >= top && cursor.y <= bottom
}

fn draw_warm_panel(ui: &mut UiCanvas, rect: Rect, radius: f64, scale: f64) {
    for (spread, alpha) in [(3.0, 6), (2.0, 10), (1.0, 14)] {
        let spread = spread * scale;
        ui.rounded(
            ui_rect(
                rect.x - spread,
                rect.y + 1.5 * scale - spread,
                rect.width + spread * 2.,
                rect.height + spread * 2.,
            ),
            radius + 1.5 * scale,
            (alpha << 24) | 0x1d2421,
            None,
        );
    }
    ui.rounded(rect, radius, THEME_PANEL, None);
    ui.rounded(rect, radius, THEME_BORDER, Some(scale as f32));
}

fn draw_warm_tooltip(
    ui: &mut UiCanvas,
    text: &str,
    anchor: Point,
    scale: f64,
    viewport: Rect,
) -> Result<()> {
    let label = crate::canvas_mark::render_ui_text(text, 13.5 * scale, false, THEME_TEXT)?;
    let width = f64::from(label.width()) + 20. * scale;
    let height = (f64::from(label.height()) + 12. * scale).max(30. * scale);
    let x = (anchor.x - width / 2.).clamp(
        viewport.x + 4. * scale,
        (viewport.x + viewport.width - width - 4. * scale).max(viewport.x + 4. * scale),
    );
    let y = (anchor.y - height - 4. * scale).clamp(
        viewport.y + 4. * scale,
        (viewport.y + viewport.height - height - 4. * scale).max(viewport.y + 4. * scale),
    );
    let rect = ui_rect(x, y, width, height);
    ui.rounded(
        ui_rect(rect.x, rect.y + 1.5 * scale, rect.width, rect.height),
        THEME_RADIUS * scale,
        0x181d2421,
        None,
    );
    ui.rounded(rect, THEME_RADIUS * scale, THEME_PANEL, None);
    ui.rounded(rect, THEME_RADIUS * scale, THEME_BORDER, Some(scale as f32));
    ui.centered(&label, rect);
    Ok(())
}

fn draw_pin_action_icon(
    ui: &mut UiCanvas,
    action: PinToolbarAction,
    collapsed: bool,
    x: f64,
    y: f64,
    scale: f64,
    color: u32,
) {
    match action {
        PinToolbarAction::Annotate => ui.icon_scaled(ToolbarIcon::Pen, x, y, scale, color),
        PinToolbarAction::Copy => ui.icon_scaled(ToolbarIcon::Copy, x, y, scale, color),
        PinToolbarAction::Save => ui.icon_scaled(ToolbarIcon::Save, x, y, scale, color),
        PinToolbarAction::Privacy => ui.icon_scaled(ToolbarIcon::Privacy, x, y, scale, color),
        PinToolbarAction::Ocr => ui.icon_scaled(ToolbarIcon::Ocr, x, y, scale, color),
        PinToolbarAction::QuickAsk => ui.icon_scaled(ToolbarIcon::QuickAsk, x, y, scale, color),
        PinToolbarAction::Topmost => ui.icon_scaled(ToolbarIcon::Pin, x, y, scale, color),
        PinToolbarAction::Close => ui.icon_scaled(ToolbarIcon::Cancel, x, y, scale, color),
        PinToolbarAction::Collapse => {
            let stroke = (2.0 * scale) as f32;
            ui.line(
                &[
                    (x + 4. * scale, y + 6. * scale),
                    (x + 20. * scale, y + 6. * scale),
                ],
                color,
                stroke,
            );
            if collapsed {
                ui.line(
                    &[
                        (x + 6. * scale, y + 12. * scale),
                        (x + 12. * scale, y + 18. * scale),
                        (x + 18. * scale, y + 12. * scale),
                    ],
                    color,
                    stroke,
                );
            } else {
                ui.line(
                    &[
                        (x + 6. * scale, y + 17. * scale),
                        (x + 12. * scale, y + 11. * scale),
                        (x + 18. * scale, y + 17. * scale),
                    ],
                    color,
                    stroke,
                );
            }
        }
        PinToolbarAction::Hide => {
            let stroke = (1.9 * scale) as f32;
            ui.line(
                &[
                    (x + 3. * scale, y + 12. * scale),
                    (x + 7. * scale, y + 7.5 * scale),
                    (x + 12. * scale, y + 6.5 * scale),
                    (x + 17. * scale, y + 7.5 * scale),
                    (x + 21. * scale, y + 12. * scale),
                ],
                color,
                stroke,
            );
            ui.line(
                &[
                    (x + 3. * scale, y + 12. * scale),
                    (x + 7. * scale, y + 16.5 * scale),
                    (x + 12. * scale, y + 17.5 * scale),
                    (x + 17. * scale, y + 16.5 * scale),
                    (x + 21. * scale, y + 12. * scale),
                ],
                color,
                stroke,
            );
            ui.circle(
                x + 12. * scale,
                y + 12. * scale,
                2.5 * scale,
                color,
                Some(stroke),
            );
            ui.line(
                &[
                    (x + 4. * scale, y + 20. * scale),
                    (x + 20. * scale, y + 4. * scale),
                ],
                color,
                (2.0 * scale) as f32,
            );
        }
    }
}

impl PinState {
    fn full_resolution_image(&self) -> Result<CapturedImage> {
        self.transform.apply(
            self.scene
                .render_preview(&self.image, self.editor.as_ref())?,
        )
    }

    fn image_dimensions(&self) -> (u32, u32) {
        self.transform
            .dimensions(self.image.width, self.image.height)
    }

    fn display_scale(&self) -> f64 {
        if self.info.thumbnail {
            (160. / self.image.width.max(self.image.height) as f64).min(1.)
        } else {
            self.info.scale_pct / 100.
        }
    }

    fn expanded_display_size(&self) -> (u32, u32) {
        let scale = self.display_scale();
        let (width, height) = self.image_dimensions();
        (
            (f64::from(width) * scale).max(1.) as u32,
            (f64::from(height) * scale).max(1.) as u32,
        )
    }

    fn bar_scale(&self) -> f64 {
        let dpi = unsafe { GetDpiForWindow(self.host) };
        let dpi = if dpi > 0 { dpi } else { self.last_dpi.max(96) };
        (f64::from(dpi) / 96.).max(1.0)
    }

    fn collapsed_bar_size(&self) -> (u32, u32) {
        let scale = self.bar_scale();
        (
            (COLLAPSED_BAR_WIDTH * scale).round().max(1.) as u32,
            (COLLAPSED_BAR_HEIGHT * scale).round().max(1.) as u32,
        )
    }

    fn active_window_rect(&self) -> Rect {
        let (width, height) = if self.collapsed {
            self.collapsed_bar_size()
        } else {
            self.expanded_display_size()
        };
        ui_rect(
            self.info.bounds.x,
            self.info.bounds.y,
            f64::from(width),
            f64::from(height),
        )
    }

    fn double_click_has_annotation_conflict(&self, point: Point) -> bool {
        self.editor.is_some()
            || !self.tool.is_empty()
            || !self.mark_points.is_empty()
            || self.edit_drag.is_some()
            || self.scene.hit_test_or_selected(point, 8.0).is_some()
            || self
                .scene
                .selected_mark()
                .and_then(|mark| mark.handle_at(point, 8.0))
                .is_some()
    }

    fn render_collapsed_bar(&self) -> Result<CapturedImage> {
        let (width, height) = self.collapsed_bar_size();
        let scale = self.bar_scale();
        let mut ui = UiCanvas::new(width, height)?;
        let w = f64::from(width);
        let h = f64::from(height);
        if self.target.is_some() {
            ui.rounded(ui_rect(0., 0., w, h), 0., THEME_PANEL, None);
            ui.rounded(
                ui_rect(0.5 * scale, 0.5 * scale, w - scale, h - scale),
                0.,
                THEME_BORDER,
                Some(scale as f32),
            );
        } else {
            ui.rounded(
                ui_rect(0.5 * scale, 0.5 * scale, w - scale, h - scale),
                THEME_RADIUS * scale,
                THEME_PANEL,
                None,
            );
            ui.rounded(
                ui_rect(0.5 * scale, 0.5 * scale, w - scale, h - scale),
                THEME_RADIUS * scale,
                THEME_BORDER,
                Some(scale as f32),
            );
        }

        let badge = 22. * scale;
        let badge_y = (h - badge) / 2.;
        ui.rounded(
            ui_rect(8. * scale, badge_y, badge, badge),
            6. * scale,
            if self.info.topmost {
                THEME_SELECTED
            } else {
                THEME_SIDEBAR
            },
            None,
        );
        let icon = match self.info.kind.as_str() {
            "text" => ToolbarIcon::Text,
            "color" => ToolbarIcon::Fill,
            "window_roi" => ToolbarIcon::Record,
            _ => ToolbarIcon::Pin,
        };
        let icon_scale = 0.62 * scale;
        let icon_offset = (badge - 24. * icon_scale) / 2.;
        ui.icon_scaled(
            icon,
            8. * scale + icon_offset,
            badge_y + icon_offset,
            icon_scale,
            if self.info.topmost {
                THEME_ACCENT
            } else {
                THEME_TEXT_MUTED
            },
        );

        let indicator_x = w - 8. * scale - badge;
        ui.rounded(
            ui_rect(indicator_x, badge_y, badge, badge),
            6. * scale,
            THEME_SELECTED,
            None,
        );
        let cx = indicator_x + badge / 2.;
        let cy = h / 2.;
        ui.line(
            &[
                (cx - 4. * scale, cy - 1.5 * scale),
                (cx, cy + 2.5 * scale),
                (cx + 4. * scale, cy - 1.5 * scale),
            ],
            THEME_ACCENT,
            (1.8 * scale) as f32,
        );

        let text_x = 38. * scale;
        let max_text_width = (indicator_x - text_x - 8. * scale).max(24. * scale) as u32;
        let title = collapsed_bar_title(&self.info, self.image.width, self.image.height);
        let (_, label) = elide_ui_text(&title, 13. * scale, THEME_TEXT, max_text_width)?;
        ui.pixmap(&label, text_x, (h - f64::from(label.height())) / 2.);

        let mut image = ui.image();
        if self.info.penetrate {
            draw_penetration_border(&mut image);
        }
        Ok(image)
    }

    fn set_collapsed(&mut self, hwnd: HWND, collapsed: bool) -> Result<()> {
        if self.collapsed == collapsed {
            return Ok(());
        }
        let was_edit_open = self.edit_bar.is_open();
        if collapsed {
            self.scene.restore_privacy_preview();
            self.finish_editor(hwnd)?;
            self.finish_mark_edit();
            self.mark_points.clear();
            self.exit_touchup();
            self.tool.clear();
            self.edit_bar.close();
            self.drag = None;
            self.cancel_refine();
            self.preview_cache = None;
            unsafe {
                if GetCapture() == hwnd {
                    let _ = ReleaseCapture();
                }
            }
        }
        self.collapsed = collapsed;
        self.draw(hwnd)?;
        if collapsed && was_edit_open {
            self.hide_toolbar_outside();
        }
        Ok(())
    }

    fn hide_self(&mut self) -> Result<()> {
        self.scene.restore_privacy_preview();
        self.finish_editor(self.host)?;
        self.finish_mark_edit();
        self.mark_points.clear();
        self.exit_touchup();
        self.tool.clear();
        self.drag = None;
        self.toolbar_hover = None;
        self.toolbar_pressed = None;
        self.edit_bar.close();
        self.clear_mark_preview();
        self.cancel_refine();
        self.flush_dirty_meta();
        self.info.visible = false;
        self.temporary_visibility.visible.set([false; 2]);
        self.temporary_visibility.needs_present.set(true);
        unsafe {
            let capture = GetCapture();
            if capture == self.host || capture == self.toolbar {
                let _ = ReleaseCapture();
            }
            let _ = KillTimer(Some(self.host), 2);
            let _ = ShowWindow(self.toolbar, SW_HIDE);
            let _ = ShowWindow(self.host, SW_HIDE);
        }
        Ok(())
    }

    fn cancel_refine(&mut self) {
        self.refine_timer_deferred = false;
        self.refine_generation = self.refine_generation.wrapping_add(1);
        self.refine.clear_stale(self.refine_generation);
        if !self.host.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.host), REFINE_TIMER_ID);
            }
        }
    }

    fn clear_mark_preview(&mut self) {
        self.mark_preview = None;
    }

    fn invalidate_render_caches(&mut self) {
        self.clear_mark_preview();
        self.cancel_refine();
        self.base_cache = None;
        self.composed_cache = None;
        self.preview_cache = None;
        self.render_cache = None;
    }

    fn ocr_image(&self) -> Result<CapturedImage> {
        if self.edit_drag.is_some() {
            let mut committed = self.scene.clone();
            committed.cancel_edit();
            return committed.render_preview(&self.image, self.editor.as_ref());
        }
        self.scene.render_preview(&self.image, self.editor.as_ref())
    }

    fn queue_ocr_refresh(&self) {
        let mut events = self.events.borrow_mut();
        let already_queued = events.iter().any(|event| {
            matches!(
                event,
                Pending::Action(id, action)
                    if id == &self.info.id && action == "vision.pin_select_text"
            )
        });
        if !already_queued {
            events.push(Pending::Action(
                self.info.id.clone(),
                "vision.pin_select_text".into(),
            ));
        }
    }

    fn invalidate_ocr_for_redaction(&mut self) {
        let had_ocr = self.ocr.is_some();
        self.ocr = None;
        self.native_words = None;
        self.pending_auto_mosaics.clear();
        self.image_revision = next_image_revision();
        self.invalidate_render_caches();
        if !self.closing
            && self.text_selectable
            && (had_ocr || matches!(self.info.kind.as_str(), "image" | "long_shot"))
        {
            self.queue_ocr_refresh();
        }
    }

    fn sync_redaction_state(&mut self) {
        if self.redaction_marks.is_empty() && !scene_has_redaction(&self.scene) {
            return;
        }
        let current = collect_redaction_marks(&self.scene);
        if current == self.redaction_marks {
            return;
        }
        self.redaction_marks = current;
        self.invalidate_ocr_for_redaction();
    }

    fn clear_image_geometry(&mut self) {
        self.exit_touchup();
        self.scene = Scene::default();
        self.redaction_marks.clear();
        self.ocr = None;
        self.native_words = None;
        self.editor = None;
        self.mark_points.clear();
        self.edit_drag = None;
        self.pending_auto_mosaics.clear();
        self.invalidate_render_caches();
    }

    fn replace_image(&mut self, image: CapturedImage) {
        self.cancel_privacy(self.host);
        self.stream = None;
        if self.target.take().is_some() {
            // UpdateLayeredWindow requires clearing the attribute-based live presentation mode.
            unsafe {
                let style = GetWindowLongPtrW(self.host, GWL_EXSTYLE);
                SetWindowLongPtrW(self.host, GWL_EXSTYLE, style & !(WS_EX_LAYERED.0 as isize));
                SetWindowLongPtrW(self.host, GWL_EXSTYLE, style);
            }
        }
        self.clear_image_geometry();
        self.image = Arc::new(image);
        self.image_revision = next_image_revision();
        self.transform = PinTransform::default();
        self.text = None;
        self.info.kind = "image".into();
        self.tool.clear();
        self.edit_bar.close();
        self.drag = None;
        self.collapsed = false;
    }

    fn update_frame(&mut self, frame: CapturedImage) -> bool {
        let dimensions_changed =
            frame.width != self.image.width || frame.height != self.image.height;
        if !dimensions_changed && frame.pixels == self.image.pixels {
            return false;
        }
        self.cancel_privacy(self.host);
        if dimensions_changed {
            self.clear_image_geometry();
        }
        self.ocr = None;
        self.native_words = None;
        self.image_revision = next_image_revision();
        self.image = Arc::new(frame);
        self.invalidate_render_caches();
        true
    }

    fn change_transform(&mut self, action: TransformAction) -> Result<()> {
        self.finish_editor(self.host)?;
        self.finish_mark_edit();
        self.mark_points.clear();
        self.drag = None;
        unsafe {
            if GetCapture() == self.host {
                let _ = ReleaseCapture();
            }
        }
        let previous = self.transform;
        self.transform.change(action);
        self.cancel_refine();
        if self.transform != previous {
            self.composed_cache = None;
            if self.collapsed {
                self.preview_cache = None;
                self.render_cache = None;
            }
        }
        self.draw_interactive(self.host)?;
        self.queue_dirty_meta();
        Ok(())
    }

    fn input_suspended(&self) -> bool {
        self.closing
            || !self.info.visible
            || self.capture_excluded
            || self.temporary_visibility.depth.get() != 0
    }

    fn text_selection(&self) -> Option<&PinTextSelection> {
        if !self.text_selectable || self.collapsed || self.editor.is_some() {
            return None;
        }
        self.ocr
            .as_ref()
            .filter(|ocr| ocr.selected_range().is_some())
    }

    fn select_ocr_word(&mut self, point: Point, alt: bool) -> bool {
        self.text_selectable
            && self.double_click_select
            && !alt
            && self
                .ocr
                .as_mut()
                .is_some_and(|ocr| ocr.select_word(point, false) == PointerAction::SelectionMenu)
    }

    fn handle_key(&mut self, action: PinKeyAction) -> Result<()> {
        match action {
            PinKeyAction::Event("vision.copy_image") if self.text_selection().is_some() => {
                if let Some(ocr) = self.text_selection() {
                    ocr.copy_selected(self.host.0 as isize)?;
                }
            }
            PinKeyAction::Close if self.scene.preview_unmasked() => {
                self.toggle_privacy(self.host)?;
            }
            PinKeyAction::Close if self.tool == "privacy" => {
                self.exit_touchup();
                self.draw_edit_feedback(self.host)?;
            }
            PinKeyAction::Close if self.edit_drag.is_some() || !self.mark_points.is_empty() => {
                if self.edit_drag.take().is_some() {
                    self.scene.cancel_edit();
                }
                self.mark_points.clear();
                unsafe {
                    if GetCapture() == self.host {
                        let _ = ReleaseCapture();
                    }
                }
                self.draw_edit_feedback(self.host)?;
            }
            PinKeyAction::Close if self.edit_bar.is_open() => {
                self.finish_edit_bar(self.host)?;
            }
            PinKeyAction::Close if !self.tool.is_empty() || self.scene.selected().is_some() => {
                self.tool.clear();
                self.scene.clear_selection();
                self.draw_edit_feedback(self.host)?;
            }
            PinKeyAction::Close if self.text_selection().is_some() => {
                if let Some(ocr) = self.ocr.as_mut() {
                    ocr.clear();
                }
                self.draw_edit_feedback(self.host)?;
            }
            PinKeyAction::Close => self.queue_close(),
            PinKeyAction::DeleteSelected => {
                if !self.collapsed && self.scene.selected().is_some() {
                    self.finish_mark_edit();
                    self.scene.delete_selected();
                    self.sync_redaction_state();
                    unsafe {
                        if GetCapture() == self.host {
                            let _ = ReleaseCapture();
                        }
                    }
                    self.draw_edit_feedback(self.host)?;
                    self.queue_dirty();
                }
            }
            PinKeyAction::Transform(action) => {
                if !self.collapsed {
                    self.change_transform(action)?;
                }
            }
            PinKeyAction::Move(delta) => {
                self.info.bounds.x += delta.x;
                self.info.bounds.y += delta.y;
                self.move_host(self.host)?;
                self.queue_dirty_meta();
            }
            PinKeyAction::Event(action) => self
                .events
                .borrow_mut()
                .push(Pending::Action(self.info.id.clone(), action.into())),
            PinKeyAction::Undo | PinKeyAction::Redo => {
                if !self.collapsed {
                    self.finish_mark_edit();
                    if action == PinKeyAction::Undo {
                        self.scene.undo();
                    } else {
                        self.scene.redo();
                    }
                    self.sync_redaction_state();
                    self.draw_edit_feedback(self.host)?;
                    self.queue_dirty();
                }
            }
        }
        Ok(())
    }

    fn hover_keyboard_allowed(&self) -> bool {
        if self.input_suspended() || self.editor.is_some() || !self.pointer_over_pin() {
            return false;
        }
        unsafe {
            let mut info = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            if GetGUIThreadInfo(0, &mut info).is_err() || info.flags.0 & 0x1c != 0 {
                return false;
            }
            // Focused pins receive WM_KEYDOWN; polling must not dispatch a second action.
            if info.hwndFocus == self.host
                || info.hwndFocus == self.toolbar
                || !info.hwndCaret.is_invalid()
            {
                return false;
            }
            let mut class = [0u16; 128];
            let length = GetClassNameW(info.hwndFocus, &mut class).max(0) as usize;
            let class = String::from_utf16_lossy(&class[..length]).to_ascii_lowercase();
            if class.contains("edit") || class == "orbmentpinwindow" || class == "orbmentpinactions"
            {
                return false;
            }
            if info.hwndFocus.is_invalid() {
                return true;
            }
            // Keep keyboard handling out of other controls on our UI thread.
            GetWindowThreadProcessId(info.hwndFocus, None)
                != GetWindowThreadProcessId(self.host, None)
        }
    }

    fn poll_hover_keys(&mut self) -> Result<()> {
        let pressed = PIN_KEYS.map(|key| unsafe { GetAsyncKeyState(i32::from(key)) < 0 });
        let prior = std::mem::replace(&mut self.keys_down, pressed);
        if pressed
            .iter()
            .zip(prior)
            .all(|(down, before)| !*down || before)
            || !self.hover_keyboard_allowed()
        {
            return Ok(());
        }
        let control = unsafe { GetAsyncKeyState(i32::from(VK_CONTROL.0)) < 0 };
        let shift = unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0 };
        let alt = unsafe { GetAsyncKeyState(i32::from(VK_MENU.0)) < 0 };
        for (index, key) in PIN_KEYS.iter().enumerate() {
            if pressed[index]
                && !prior[index]
                && let Some(action) = pin_key_action(
                    *key,
                    control,
                    shift,
                    alt,
                    self.info.locked,
                    self.editor.is_some(),
                )
            {
                self.handle_key(action)?;
                if self.closing {
                    break;
                }
            }
        }
        Ok(())
    }

    fn queue_dirty(&self) {
        self.clear_dirty_meta_timer();
        self.events
            .borrow_mut()
            .push(Pending::Dirty(self.info.id.clone()));
    }
    fn queue_dirty_meta(&self) {
        self.clear_dirty_meta_timer();
        self.events
            .borrow_mut()
            .push(Pending::DirtyMeta(self.info.id.clone()));
    }
    fn schedule_dirty_meta(&self, hwnd: HWND) {
        self.meta_dirty_pending.set(true);
        if !hwnd.is_invalid() {
            unsafe {
                SetTimer(Some(hwnd), META_FLUSH_TIMER_ID, META_FLUSH_DELAY_MS, None);
            }
        }
    }
    fn clear_dirty_meta_timer(&self) {
        if !self.host.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(self.host), META_FLUSH_TIMER_ID);
            }
        }
    }
    fn clear_dirty_meta_pending(&self) {
        self.meta_dirty_pending.set(false);
        self.clear_dirty_meta_timer();
    }
    fn flush_dirty_meta(&self) {
        self.clear_dirty_meta_timer();
        if self.meta_dirty_pending.get() {
            self.events
                .borrow_mut()
                .push(Pending::DirtyMeta(self.info.id.clone()));
        }
    }
    fn styles(&self, hwnd: HWND) -> Result<()> {
        unsafe {
            let mut ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            ex &= !WS_EX_NOACTIVATE.0;
            ex |= WS_EX_LAYERED.0;
            if self.info.penetrate || self.capture_excluded {
                ex |= WS_EX_TRANSPARENT.0;
            } else {
                ex &= !WS_EX_TRANSPARENT.0;
            }
            let taskbar = self.show_taskbar && !self.info.topmost;
            if taskbar {
                ex = (ex & !WS_EX_TOOLWINDOW.0) | WS_EX_APPWINDOW.0;
            } else {
                ex = (ex & !WS_EX_APPWINDOW.0) | WS_EX_TOOLWINDOW.0;
            }
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex as isize);
            SetWindowLongPtrW(
                hwnd,
                GWLP_HWNDPARENT,
                if taskbar { 0 } else { self.owner.0 as isize },
            );
            SetWindowPos(
                hwnd,
                Some(if self.info.topmost {
                    HWND_TOPMOST
                } else {
                    HWND_NOTOPMOST
                }),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            )?;
            if !self.toolbar.is_invalid() {
                let toolbar_topmost =
                    GetWindowLongPtrW(self.toolbar, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
                if toolbar_topmost != self.info.topmost {
                    SetWindowPos(
                        self.toolbar,
                        Some(if self.info.topmost {
                            HWND_TOPMOST
                        } else {
                            HWND_NOTOPMOST
                        }),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    )?;
                }
            }
            Ok(())
        }
    }
    fn effective_opacity(&self) -> f64 {
        (if self.info.penetrate {
            self.info.opacity_pct.min(45.0)
        } else {
            self.info.opacity_pct
        }) / 100.0
    }

    fn current_render_key(&self) -> PinRenderKey {
        let (width, height) = self.expanded_display_size();
        PinRenderKey {
            view: self.viewport,
            scene_revision: self.scene.revision(),
            selected: self.scene.selected(),
            highlight_range: self.ocr.as_ref().and_then(PinTextSelection::selected_range),
            width,
            height,
            penetrate: self.info.penetrate,
            transform: self.transform,
        }
    }

    fn current_content_key(&self) -> PinContentKey {
        PinContentKey {
            image_revision: self.image_revision,
            scene_revision: self.scene.revision(),
            selected: self.scene.selected(),
            highlight_range: self.ocr.as_ref().and_then(PinTextSelection::selected_range),
            editor: self
                .editor
                .as_ref()
                .map(|editor| (editor.mark_id, editor.preview())),
            pending_tool: if self.mark_points.is_empty() {
                String::new()
            } else {
                self.tool.clone()
            },
            pending_points: self.mark_points.len(),
        }
    }

    fn content_matches(&self, key: &PinContentKey) -> bool {
        // Points only append within one gesture. A new gesture invalidates the cache.
        // Sequence counters and templates can change independently of mouse input.
        key.image_revision == self.image_revision
            && key.scene_revision == self.scene.revision()
            && key.selected == self.scene.selected()
            && key.highlight_range == self.ocr.as_ref().and_then(PinTextSelection::selected_range)
            && key.pending_points == self.mark_points.len()
            && (self.mark_points.is_empty()
                || (key.pending_tool == self.tool
                    && !matches!(self.tool.as_str(), "sequence" | "watermark")))
            && match (&self.editor, &key.editor) {
                (None, None) => true,
                (Some(editor), Some((id, preview))) => {
                    editor.mark_id == *id && editor.matches_preview(preview)
                }
                _ => false,
            }
    }

    fn render_cache_matches(&self, key: &PinRenderKey) -> bool {
        let Some(cache) = &self.render_cache else {
            return false;
        };
        cache.key == *key
            && cache.pending_points == self.mark_points.len()
            && (self.mark_points.is_empty()
                || (cache.pending_tool == self.tool
                    && !matches!(self.tool.as_str(), "sequence" | "watermark")))
            && match (&self.editor, &cache.editor) {
                (None, None) => true,
                (Some(editor), Some((id, preview))) => {
                    editor.mark_id == *id && editor.matches_preview(preview)
                }
                _ => false,
            }
    }

    fn prepare_base_image(&mut self) -> Result<(PinContentKey, Arc<CapturedImage>)> {
        if let Some(base) = &self.base_cache
            && self.content_matches(&base.content)
        {
            return Ok((base.content.clone(), Arc::clone(&base.image)));
        }
        let content = self.current_content_key();
        let pending = self
            .pending_mark()
            .map(|kind| self.scene.pending_mark(kind, self.mark_style()));
        let selected = if pending.is_some() {
            None
        } else {
            content.selected
        };
        let highlight_rects: Vec<Rect> = self
            .ocr
            .iter()
            .flat_map(PinTextSelection::highlight_rects)
            .collect();
        let image = if self.scene.marks().is_empty()
            && pending.is_none()
            && selected.is_none()
            && highlight_rects.is_empty()
        {
            Arc::clone(&self.image)
        } else {
            let mut image = self.scene.render_editor(
                &self.image,
                self.editor.as_ref(),
                pending.as_ref(),
                selected,
            )?;
            for rect in highlight_rects {
                if let Some(rect) =
                    rect.intersection(ui_rect(0., 0., image.width as f64, image.height as f64))
                {
                    for y in rect.y as usize..(rect.y + rect.height) as usize {
                        for x in rect.x as usize..(rect.x + rect.width) as usize {
                            let pixel =
                                &mut image.pixels[(y * image.width as usize + x) * 4..][..4];
                            pixel[0] /= 2;
                            pixel[1] = (pixel[1] as u16 / 2 + 110).min(255) as u8;
                            pixel[2] = (pixel[2] as u16 / 2 + 110).min(255) as u8;
                        }
                    }
                }
            }
            Arc::new(image)
        };
        self.base_cache = Some(PinBaseCache {
            content: content.clone(),
            image: Arc::clone(&image),
        });
        Ok((content, image))
    }

    fn prepare_composed_image(&mut self) -> Result<(PinContentKey, Arc<CapturedImage>)> {
        if let Some(composed) = &self.composed_cache
            && composed.transform == self.transform
            && self.content_matches(&composed.content)
        {
            return Ok((composed.content.clone(), Arc::clone(&composed.image)));
        }
        let (content, base) = self.prepare_base_image()?;
        let image = if self.transform.is_identity() {
            Arc::clone(&base)
        } else {
            Arc::new(self.transform.apply_ref(&base)?)
        };
        self.composed_cache = Some(PinComposedCache {
            content: content.clone(),
            transform: self.transform,
            image: Arc::clone(&image),
        });
        Ok((content, image))
    }

    fn take_reusable_dib(&mut self, width: u32, height: u32) -> Option<Dib> {
        let mut reusable = None;
        if let Some(preview) = self.preview_cache.take()
            && preview.dib.width == width
            && preview.dib.height == height
        {
            reusable = Some(preview.dib);
        }
        if let Some(render) = self.render_cache.take()
            && reusable.is_none()
            && let Some(dib) = render.dib
            && dib.width == width
            && dib.height == height
        {
            reusable = Some(dib);
        }
        reusable
    }

    fn prepare_render_cache(&mut self) -> Result<()> {
        let key = self.current_render_key();
        self.cancel_refine();
        if self.render_cache_matches(&key) {
            self.preview_cache = None;
            return Ok(());
        }
        let reusable_dib = if self.target.is_none() {
            let (w, h) = key.buffer_size();
            self.take_reusable_dib(w, h)
        } else {
            self.preview_cache = None;
            self.render_cache = None;
            None
        };
        let (content, composed) = self.prepare_composed_image()?;
        let image = key.refine(&composed)?;
        let dib = if self.target.is_none() {
            Some(self.decorate_dib(premultiplied_dib_into(&image, reusable_dib)?))
        } else {
            None
        };
        self.render_cache = Some(PinRenderCache {
            key,
            image,
            dib,
            editor: content.editor,
            pending_tool: content.pending_tool,
            pending_points: content.pending_points,
        });
        Ok(())
    }

    fn reposition_editor(&self, hwnd: HWND) {
        if let Some(editor) = &self.editor
            && let Some(mark) = self.scene.mark(editor.mark_id)
        {
            let anchor = Point {
                x: mark.bounds().x,
                y: mark.bounds().y + mark.style.font.size / 2.0,
            };
            let points = mark
                .points()
                .unwrap_or(std::slice::from_ref(&anchor))
                .iter()
                .map(|point| {
                    self.transform.map_point(
                        *point,
                        self.image.width as f64,
                        self.image.height as f64,
                    )
                })
                .collect::<Vec<_>>();
            let (x, y) = self.view_offset();
            let scale = self.display_scale();
            editor.reposition(
                hwnd,
                &points,
                Point {
                    x: x as f64 / scale,
                    y: y as f64 / scale,
                },
                scale,
            );
        }
    }

    fn present_static_dib(&self, hwnd: HWND, dib: &Dib, opacity: f64) -> Result<()> {
        unsafe {
            // UpdateLayeredWindow moves and sizes atomically. A preceding
            // SetWindowPos would invalidate the client and expose a stale frame.
            let (x, y) = self.view_offset();
            let pos = POINT {
                x: self.info.bounds.x as i32 + x,
                y: self.info.bounds.y as i32 + y,
            };
            let size = SIZE {
                cx: dib.width as i32,
                cy: dib.height as i32,
            };
            let origin = POINT::default();
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: (opacity * 255.0) as u8,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                hwnd,
                None,
                Some(&pos),
                Some(&size),
                Some(dib.dc),
                Some(&origin),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )?;
            self.temporary_visibility.needs_present.set(false);
        }
        Ok(())
    }

    fn can_skip_static_paint(&self) -> bool {
        if self.target.is_some() || self.collapsed || self.temporary_visibility.needs_present.get()
        {
            return false;
        }
        if self.mark_preview.is_some() {
            return true;
        }
        if self.privacy.is_in_flight() || self.privacy_notice().is_some() {
            return false;
        }
        let key = self.current_render_key();
        self.preview_cache
            .as_ref()
            .is_some_and(|preview| preview.key == key && self.content_matches(&preview.content))
            || (self.render_cache_matches(&key)
                && self
                    .render_cache
                    .as_ref()
                    .is_some_and(|cache| cache.dib.is_some()))
    }

    fn current_privacy_snapshot(&self) -> Option<PinPrivacySnapshot> {
        if self.closing
            || self.edit_drag.is_some()
            || !self.mark_points.is_empty()
            || self.editor.is_some()
        {
            return None;
        }
        Some(PinPrivacySnapshot {
            image_revision: self.image_revision,
            scene_revision: self.scene.revision(),
            width: self.image.width,
            height: self.image.height,
        })
    }

    fn arm_privacy_notice_timer(&self, hwnd: HWND) {
        if !hwnd.is_invalid() {
            unsafe {
                SetTimer(
                    Some(hwnd),
                    PRIVACY_NOTICE_TIMER_ID,
                    crate::PRIVACY_NOTICE_DURATION_MS,
                    None,
                );
            }
        }
    }

    fn kill_privacy_notice_timer(&self, hwnd: HWND) {
        if !hwnd.is_invalid() {
            unsafe {
                let _ = KillTimer(Some(hwnd), PRIVACY_NOTICE_TIMER_ID);
            }
        }
    }

    fn cancel_privacy(&mut self, hwnd: HWND) {
        self.kill_privacy_notice_timer(hwnd);
        self.privacy.cancel();
    }

    fn invalidate_stale_privacy(&mut self) {
        if self.privacy.is_in_flight()
            && !self
                .current_privacy_snapshot()
                .is_some_and(|snapshot| self.privacy.is_active_for(&snapshot))
        {
            self.privacy.cancel();
        }
    }

    fn privacy_notice(&self) -> Option<PrivacyNotice> {
        if self.closing || self.collapsed {
            return None;
        }
        if self.scene.preview_unmasked() {
            return Some(PrivacyNotice::Preview);
        }
        self.privacy
            .notice_for(self.current_privacy_snapshot().as_ref())
    }

    fn exit_touchup(&mut self) {
        if self.tool == "privacy" {
            self.mark_points.clear();
            self.tool.clear();
            self.privacy.end_touchup();
            self.kill_privacy_notice_timer(self.host);
        }
    }
    fn privacy_label(&self) -> &'static str {
        if self.privacy.is_in_flight() {
            "取消识别"
        } else if self.tool == "privacy" && !self.scene.has_privacy_masks() {
            "退出补遮"
        } else {
            self.scene.privacy_label()
        }
    }

    fn toggle_privacy(&mut self, hwnd: HWND) -> Result<()> {
        self.finish_editor(hwnd)?;
        self.finish_mark_edit();
        self.mark_points.clear();
        if self.privacy.is_in_flight() {
            self.cancel_privacy(hwnd);
        } else if self.scene.toggle_privacy_preview() {
            self.collapsed = false;
            self.privacy.clear_transient_notice();
            if self.scene.preview_unmasked() || self.privacy.touch.size.0 == 0 {
                self.tool.clear();
            } else {
                self.tool = "privacy".into();
            }
            self.invalidate_render_caches();
        } else if self.tool == "privacy" {
            self.exit_touchup();
        } else {
            return self.request_privacy(hwnd);
        }
        self.draw(hwnd)
    }

    fn request_privacy(&mut self, hwnd: HWND) -> Result<()> {
        if self.closing {
            return Ok(());
        }
        self.finish_editor(hwnd)?;
        self.finish_mark_edit();
        self.mark_points.clear();
        let was_collapsed = self.collapsed;
        self.collapsed = false;
        let Some(snapshot) = self.current_privacy_snapshot() else {
            return Ok(());
        };
        if self.privacy.is_active_for(&snapshot) {
            if was_collapsed {
                self.styles(hwnd)?;
                self.draw(hwnd)?;
            }
            return Ok(());
        }
        let Ok(source) = self.scene.render(&self.image) else {
            self.privacy.cancel();
            self.privacy.set_notice(Some(PrivacyNotice::Failed));
            self.arm_privacy_notice_timer(hwnd);
            self.styles(hwnd)?;
            self.draw(hwnd)?;
            return Ok(());
        };
        self.kill_privacy_notice_timer(hwnd);
        self.privacy.styles = self.mark_config.privacy_masks.clone();
        let cached = self
            .native_words
            .as_ref()
            .filter(|(revision, _)| *revision == snapshot.scene_revision)
            .map(|(_, words)| words.clone());
        if self
            .privacy
            .begin_with_words(
                snapshot,
                source,
                cached,
                Point::default(),
                hwnd.0 as isize,
                PRIVACY_READY_MESSAGE,
            )
            .is_err()
        {
            self.arm_privacy_notice_timer(hwnd);
        }
        self.styles(hwnd)?;
        self.draw(hwnd)
    }

    fn handle_privacy_ready(&mut self, hwnd: HWND) -> Result<()> {
        if self.closing {
            return Ok(());
        }
        let mut redraw = false;
        for result in self.privacy.drain() {
            let current = self.current_privacy_snapshot();
            match self
                .privacy
                .accept(result, current.as_ref(), &mut self.scene)
            {
                PrivacyApply::Ignored => {}
                PrivacyApply::Stale => {
                    self.kill_privacy_notice_timer(hwnd);
                    redraw = true;
                }
                PrivacyApply::Applied(_) => {
                    // Clear OCR text cache and bump image revision so masked text cannot leak
                    // through text selection or a stale in-flight PinOcr callback.
                    self.sync_redaction_state();
                    self.tool = "privacy".into();
                    self.privacy.set_notice(Some(PrivacyNotice::TouchUp));
                    self.arm_privacy_notice_timer(hwnd);
                    self.queue_dirty();
                    redraw = true;
                }
                PrivacyApply::Empty | PrivacyApply::Failed => {
                    self.tool = "privacy".into();
                    self.scene.clear_selection();
                    self.arm_privacy_notice_timer(hwnd);
                    redraw = true;
                }
            }
        }
        if redraw {
            self.draw(hwnd)?;
        }
        Ok(())
    }

    fn handle_privacy_notice_timer(&mut self, hwnd: HWND) -> Result<()> {
        self.kill_privacy_notice_timer(hwnd);
        if self.privacy.clear_transient_notice() {
            self.draw(hwnd)?;
        }
        Ok(())
    }

    fn build_privacy_notice_badge(
        &self,
        notice: PrivacyNotice,
        width: u32,
        height: u32,
    ) -> Result<Option<(CapturedImage, i32, i32)>> {
        let w = f64::from(width);
        let h = f64::from(height);
        if w < 28.0 || h < 20.0 {
            return Ok(None);
        }
        let scale = self.bar_scale();
        let (dot_color, border_color) = match notice {
            PrivacyNotice::Detecting => (THEME_ACCENT, THEME_ACCENT),
            PrivacyNotice::Empty | PrivacyNotice::TouchUp | PrivacyNotice::Miss => {
                (THEME_TEXT_MUTED, THEME_BORDER)
            }
            PrivacyNotice::Failed | PrivacyNotice::Preview => (THEME_DANGER, THEME_DANGER),
        };
        let pad_x = (10.0 * scale).min(w * 0.12);
        let dot_area = 12.0 * scale;
        let max_badge_w = (w - 8.0 * scale).max(24.0).min(w);
        let max_text_w = (max_badge_w - pad_x * 2.0 - dot_area).floor().max(8.0) as u32;
        let (_, text) = elide_ui_text(notice.label(), 13.0 * scale, THEME_TEXT, max_text_w)?;
        let badge_w = (pad_x * 2.0 + dot_area + f64::from(text.width()))
            .min(max_badge_w)
            .max(1.0);
        let badge_h = (f64::from(text.height()) + 12.0 * scale)
            .max(28.0 * scale)
            .min((h - 4.0).max(1.0));
        let canvas_w = badge_w.ceil().max(1.0) as u32;
        let canvas_h = badge_h.ceil().max(1.0) as u32;
        let mut ui = UiCanvas::new(canvas_w, canvas_h)?;
        let inset = 0.5 * scale;
        let rect = ui_rect(
            inset,
            inset,
            (f64::from(canvas_w) - inset * 2.0).max(0.0),
            (f64::from(canvas_h) - inset * 2.0).max(0.0),
        );
        let radius = (THEME_RADIUS * scale).min(rect.height / 2.0);
        ui.rounded(rect, radius, THEME_PANEL, None);
        ui.rounded(rect, radius, border_color, Some(scale as f32));
        ui.circle(
            pad_x + 3.0 * scale,
            f64::from(canvas_h) / 2.0,
            3.0 * scale,
            dot_color,
            None,
        );
        ui.pixmap(
            &text,
            pad_x + dot_area,
            (f64::from(canvas_h) - f64::from(text.height())) / 2.0,
        );
        let x = ((w - f64::from(canvas_w)) / 2.0)
            .clamp(0.0, (w - f64::from(canvas_w)).max(0.0))
            .round() as i32;
        let y = (10.0 * scale)
            .min((h - f64::from(canvas_h)).max(0.0))
            .round() as i32;
        Ok(Some((ui.image(), x, y)))
    }

    fn paint_privacy_notice(&self, image: &mut CapturedImage, notice: PrivacyNotice) -> Result<()> {
        if let Some((badge, x, y)) =
            self.build_privacy_notice_badge(notice, image.width, image.height)?
        {
            composite_image(image, &badge, x, y);
        }
        Ok(())
    }

    fn draw_opacity(&mut self, hwnd: HWND) -> Result<()> {
        if !self.collapsed
            && self.target.is_none()
            && let Some(preview) = &self.mark_preview
        {
            let opacity = self.effective_opacity();
            return self.present_static_dib(hwnd, preview.dib(), opacity);
        }
        if self.privacy_notice().is_some() {
            return self.draw(hwnd);
        }
        if !self.collapsed && self.target.is_none() {
            let key = self.current_render_key();
            if let Some(preview) = &self.preview_cache
                && preview.key == key
                && self.content_matches(&preview.content)
            {
                let opacity = self.effective_opacity();
                return self.present_static_dib(hwnd, &preview.dib, opacity);
            }
        }
        self.draw(hwnd)
    }

    // A zoomed pin must not resize the full image synchronously at press,
    // release or on every style change. The final pass uses the same high
    // quality resampler and cancellation rules as wheel zoom.
    fn draw_edit_feedback(&mut self, hwnd: HWND) -> Result<()> {
        self.invalidate_stale_privacy();
        if self.expanded_display_size() == self.image_dimensions()
            || self.collapsed
            || self.target.is_some()
            || self.privacy_notice().is_some()
        {
            return self.draw(hwnd);
        }
        self.draw_interactive(hwnd)?;
        self.draw_toolbar()
    }

    fn draw_interactive(&mut self, hwnd: HWND) -> Result<()> {
        self.clear_mark_preview();
        if self.collapsed || self.target.is_some() || self.privacy_notice().is_some() {
            return self.draw(hwnd);
        }
        self.viewport = self.visible_view(PAN_MARGIN);
        let (expanded_width, expanded_height) = self.expanded_display_size();
        self.info.bounds.width = f64::from(expanded_width);
        self.info.bounds.height = f64::from(expanded_height);
        self.reposition_editor(hwnd);
        let key = self.current_render_key();
        if self.render_cache_matches(&key) {
            return self.draw(hwnd);
        }
        if let Some(preview) = &self.preview_cache
            && preview.key == key
            && self.content_matches(&preview.content)
        {
            let needs_refine = preview.needs_refine;
            let opacity = self.effective_opacity();
            self.present_static_dib(hwnd, &preview.dib, opacity)?;
            self.position_toolbar()?;
            if needs_refine {
                self.refine_timer_deferred = false;
                unsafe {
                    SetTimer(Some(hwnd), REFINE_TIMER_ID, REFINE_DELAY_MS, None);
                }
            }
            return Ok(());
        }
        let (content, base) = self.prepare_base_image()?;
        let (transformed_w, transformed_h) = self.transform.dimensions(base.width, base.height);
        let max_pixels = (u64::from(transformed_w) * u64::from(transformed_h))
            .max(u64::from(key.width) * u64::from(key.height));
        if max_pixels < ASYNC_REFINE_MIN_PIXELS {
            return self.draw(hwnd);
        }
        if key.view.is_none() && key.width == transformed_w && key.height == transformed_h {
            self.cancel_refine();
            let reusable_dib = self.take_reusable_dib(key.width, key.height);
            let dib = self.decorate_dib(transformed_premultiplied_dib(
                &base,
                self.transform,
                key.penetrate,
                reusable_dib,
            )?);
            let opacity = self.effective_opacity();
            self.present_static_dib(hwnd, &dib, opacity)?;
            self.preview_cache = Some(PinPreviewCache {
                content,
                key,
                dib,
                needs_refine: false,
            });
            self.position_toolbar()?;
            return Ok(());
        }
        let composed = if key.view.is_some() || self.transform.is_identity() {
            Some(self.prepare_composed_image()?.1)
        } else {
            self.composed_cache
                .as_ref()
                .filter(|composed| {
                    composed.transform == self.transform && self.content_matches(&composed.content)
                })
                .map(|composed| Arc::clone(&composed.image))
        };
        self.refine_timer_deferred = false;
        self.refine_generation = self.refine_generation.wrapping_add(1);
        self.refine.clear_stale(self.refine_generation);
        // Release the previous scaled exact cache so interactive zoom does not hold duplicate DIBs.
        let (w, h) = key.buffer_size();
        let reusable_dib = self.take_reusable_dib(w, h);
        let dib = if let Some(composed) = composed {
            fast_scale_premultiplied_dib(&composed, &key, reusable_dib)?
        } else {
            fast_transform_scale_premultiplied_dib(
                &base,
                self.transform,
                key.width,
                key.height,
                key.penetrate,
                reusable_dib,
            )?
        };
        let dib = self.decorate_dib(dib);
        self.info.bounds.width = f64::from(key.width);
        self.info.bounds.height = f64::from(key.height);
        let opacity = self.effective_opacity();
        self.present_static_dib(hwnd, &dib, opacity)?;
        self.preview_cache = Some(PinPreviewCache {
            content,
            key,
            dib,
            needs_refine: true,
        });
        self.position_toolbar()?;
        unsafe {
            SetTimer(Some(hwnd), REFINE_TIMER_ID, REFINE_DELAY_MS, None);
        }
        Ok(())
    }

    fn start_background_refine(&mut self, hwnd: HWND) -> Result<()> {
        if self.closing
            || self.collapsed
            || self.target.is_some()
            || self.mark_preview.is_some()
            || !self.mark_points.is_empty()
            || self.edit_drag.is_some()
            || (!self.info.visible && self.temporary_visibility.depth.get() == 0)
        {
            return Ok(());
        }
        let Some(preview) = &self.preview_cache else {
            return Ok(());
        };
        if !preview.needs_refine {
            return Ok(());
        }
        if self.drag.is_some() {
            self.refine_timer_deferred = true;
            return Ok(());
        }
        self.refine_timer_deferred = false;
        let key = self.current_render_key();
        if preview.key != key || !self.content_matches(&preview.content) {
            return self.draw(hwnd);
        }
        let (content, source) = if let Some(composed) = &self.composed_cache
            && composed.transform == self.transform
            && self.content_matches(&composed.content)
        {
            (
                composed.content.clone(),
                RefineSource::Composed(Arc::clone(&composed.image)),
            )
        } else {
            let (content, base) = self.prepare_base_image()?;
            if self.transform.is_identity() {
                self.composed_cache = Some(PinComposedCache {
                    content: content.clone(),
                    transform: self.transform,
                    image: Arc::clone(&base),
                });
                (content, RefineSource::Composed(base))
            } else {
                (
                    content,
                    RefineSource::Base {
                        image: base,
                        transform: self.transform,
                    },
                )
            }
        };
        let job = RefineJob {
            generation: self.refine_generation,
            content,
            key,
            source,
        };
        self.refine.enqueue(hwnd, job);
        Ok(())
    }

    fn apply_ready_refine(&mut self, hwnd: HWND) -> Result<()> {
        if self.drag.is_some()
            || self.mark_preview.is_some()
            || !self.mark_points.is_empty()
            || self.edit_drag.is_some()
        {
            return Ok(());
        }
        let Some(result) = self.refine.take_ready() else {
            return Ok(());
        };
        if self.closing || self.collapsed || self.target.is_some() {
            return Ok(());
        }
        let key = self.current_render_key();
        if result.generation != self.refine_generation
            || result.key != key
            || !self.content_matches(&result.content)
        {
            return Ok(());
        }
        let reusable_dib = self.take_reusable_dib(result.image.width, result.image.height);
        let dib = self.decorate_dib(premultiplied_dib_into(&result.image, reusable_dib)?);
        let opacity = self.effective_opacity();
        self.info.bounds.width = f64::from(key.width);
        self.info.bounds.height = f64::from(key.height);
        self.present_static_dib(hwnd, &dib, opacity)?;
        if let Some(composed) = result.composed {
            self.composed_cache = Some(PinComposedCache {
                content: result.content.clone(),
                transform: result.key.transform,
                image: composed,
            });
        }
        self.render_cache = Some(PinRenderCache {
            editor: result.content.editor,
            pending_tool: result.content.pending_tool,
            pending_points: result.content.pending_points,
            key: result.key,
            image: result.image,
            dib: Some(dib),
        });
        if self.privacy_notice().is_some() {
            return self.draw(hwnd);
        }
        Ok(())
    }

    fn resume_deferred_refine(&mut self, hwnd: HWND) -> Result<()> {
        if self.closing || self.collapsed || self.target.is_some() || self.drag.is_some() {
            return Ok(());
        }
        self.apply_ready_refine(hwnd)?;
        if self.refine_timer_deferred {
            self.refine_timer_deferred = false;
            self.start_background_refine(hwnd)?;
        }
        Ok(())
    }

    fn draw(&mut self, hwnd: HWND) -> Result<()> {
        self.clear_mark_preview();
        self.invalidate_stale_privacy();
        let notice = self.privacy_notice();
        self.viewport = self.visible_view(PAN_MARGIN);
        let (expanded_width, expanded_height) = self.expanded_display_size();
        self.info.bounds.width = f64::from(expanded_width);
        self.info.bounds.height = f64::from(expanded_height);
        let opacity = self.effective_opacity();
        if self.collapsed {
            let bar = self.render_collapsed_bar()?;
            let (width, height) = (bar.width, bar.height);
            if let Some(target) = &mut self.target {
                unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        self.info.bounds.x as i32,
                        self.info.bounds.y as i32,
                        width as i32,
                        height as i32,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )?;
                    SetLayeredWindowAttributes(
                        hwnd,
                        COLORREF(0),
                        (opacity * 255.0) as u8,
                        LWA_ALPHA,
                    )?;
                }
                target.draw(&bar)?;
            } else {
                let dib = premultiplied_dib(&bar)?;
                self.present_static_dib(hwnd, &dib, opacity)?;
            }
            self.position_toolbar()?;
            self.draw_toolbar()?;
            return Ok(());
        }
        self.reposition_editor(hwnd);
        if self.target.is_none() && notice.is_none() {
            let key = self.current_render_key();
            if let Some(preview) = &self.preview_cache
                && !preview.needs_refine
                && preview.key == key
                && self.content_matches(&preview.content)
            {
                self.present_static_dib(hwnd, &preview.dib, opacity)?;
                self.cancel_refine();
                self.position_toolbar()?;
                if !self.toolbar.is_invalid() && unsafe { IsWindowVisible(self.toolbar).as_bool() }
                {
                    self.draw_toolbar()?;
                }
                return Ok(());
            }
        }
        self.prepare_render_cache()?;
        let (width, height) = {
            let cache = self
                .render_cache
                .as_ref()
                .expect("prepared pin render cache");
            (cache.image.width, cache.image.height)
        };
        let badge = self.target.is_some().then(|| self.mask_close()).flatten();
        let overlaid = if notice.is_some() || badge.is_some() {
            let mut frame = self
                .render_cache
                .as_ref()
                .expect("prepared pin render cache")
                .image
                .as_ref()
                .clone();
            if let Some(notice) = notice {
                self.paint_privacy_notice(&mut frame, notice)?;
            }
            if let Some(button) = badge {
                button.paint(&mut frame.pixels, frame.width, frame.height);
            }
            Some(frame)
        } else {
            None
        };
        if let Some(target) = &mut self.target {
            unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    self.info.bounds.x as i32,
                    self.info.bounds.y as i32,
                    width as i32,
                    height as i32,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )?;
                SetLayeredWindowAttributes(hwnd, COLORREF(0), (opacity * 255.0) as u8, LWA_ALPHA)?;
            }
            if let Some(frame) = &overlaid {
                target.draw(frame)?;
            } else {
                let image = Arc::clone(
                    &self
                        .render_cache
                        .as_ref()
                        .expect("prepared pin render cache")
                        .image,
                );
                target.draw(&image)?;
            }
        } else if let Some(frame) = &overlaid {
            let dib = self.decorate_dib(premultiplied_dib(frame)?);
            self.present_static_dib(hwnd, &dib, opacity)?;
        } else {
            let dib = self
                .render_cache
                .as_ref()
                .expect("prepared pin render cache")
                .dib
                .as_ref()
                .expect("static pin bitmap");
            self.present_static_dib(hwnd, dib, opacity)?;
        }
        self.position_toolbar()?;
        self.draw_toolbar()?;
        Ok(())
    }
    fn finish_editor(&mut self, hwnd: HWND) -> Result<()> {
        if let Some(mut editor) = self.editor.take() {
            if let EditResult::Commit(comment) =
                editor.handle_message(hwnd, WM_KILLFOCUS, WPARAM(0), LPARAM(0))
            {
                self.scene.apply_comment(editor.mark_id, comment);
            }
            self.scene.commit_edit();
            self.styles(hwnd)?;
            self.queue_dirty();
        }
        Ok(())
    }
    fn position_toolbar(&mut self) -> Result<()> {
        if self.toolbar.is_invalid() {
            return Ok(());
        }
        if self.edit_bar.is_open() {
            return self.position_edit_bar();
        }
        let scale = self.toolbar_scale();
        let width = (f64::from(PIN_TOOLBAR_WIDTH) * scale).ceil() as i32;
        let height = (f64::from(PIN_TOOLBAR_HEIGHT) * scale).ceil() as i32;
        let host_rect = self.active_window_rect();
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
            let gap = (4. * scale).round() as i32;
            let x = (host_rect.x as i32).clamp(
                info.rcWork.left,
                (info.rcWork.right - width).max(info.rcWork.left),
            );
            let below = (host_rect.y + host_rect.height) as i32 + gap;
            let (y, above) = if below + height <= info.rcWork.bottom {
                (below, false)
            } else {
                (
                    (host_rect.y as i32 - height - gap).max(info.rcWork.top),
                    true,
                )
            };
            let orientation_changed = self.toolbar_above != above;
            self.toolbar_above = above;
            if !orientation_changed
                && self.toolbar_rect.x == f64::from(x)
                && self.toolbar_rect.y == f64::from(y)
                && self.toolbar_rect.width == f64::from(width)
                && self.toolbar_rect.height == f64::from(height)
            {
                return Ok(());
            }
            self.toolbar_rect = ui_rect(
                f64::from(x),
                f64::from(y),
                f64::from(width),
                f64::from(height),
            );
            SetWindowPos(
                self.toolbar,
                None,
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )?;
            if orientation_changed && IsWindowVisible(self.toolbar).as_bool() {
                self.draw_toolbar()?;
            }
        }
        Ok(())
    }
    fn show_toolbar_window(&mut self) -> Result<()> {
        unsafe {
            if self.toolbar.is_invalid() || self.input_suspended() || self.info.penetrate {
                return Ok(());
            }
            if !IsWindowVisible(self.toolbar).as_bool() {
                self.position_toolbar()?;
                self.draw_toolbar()?;
                self.keys_down = PIN_KEYS.map(|key| GetAsyncKeyState(i32::from(key)) < 0);
                let above = GetWindow(self.host, GW_HWNDPREV).unwrap_or(if self.info.topmost {
                    HWND_TOPMOST
                } else {
                    HWND_TOP
                });
                // Show in the owner's existing stack without raising the owner.
                let flags =
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW;
                if above == self.toolbar {
                    SetWindowPos(self.toolbar, None, 0, 0, 0, 0, flags | SWP_NOZORDER)?;
                } else {
                    let insert = if !self.info.topmost
                        && !above.is_invalid()
                        && GetWindowLongPtrW(above, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0
                    {
                        HWND_TOP
                    } else {
                        above
                    };
                    SetWindowPos(self.toolbar, Some(insert), 0, 0, 0, 0, flags)?;
                }
                SetTimer(Some(self.host), 2, 75, None);
            }
        }
        Ok(())
    }
    fn track_toolbar(&mut self, hwnd: HWND) -> Result<()> {
        unsafe {
            if self.input_suspended() || self.info.penetrate {
                return Ok(());
            }
            self.show_toolbar_window()?;
            let mut track = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            let _ = TrackMouseEvent(&mut track);
        }
        Ok(())
    }
    fn pointer_over_pin(&self) -> bool {
        unsafe {
            let mut point = POINT::default();
            if GetCursorPos(&mut point).is_err() {
                return false;
            }
            let under = WindowFromPoint(point);
            under == self.host || under == self.toolbar
        }
    }
    fn toolbar_panel_screen_rect(&self) -> Rect {
        let scale = self.toolbar_scale();
        let panel_y = if self.toolbar_above { 52. } else { 4. };
        ui_rect(
            self.toolbar_rect.x + 4. * scale,
            self.toolbar_rect.y + panel_y * scale,
            372. * scale,
            48. * scale,
        )
    }
    fn pointer_keeps_toolbar(&self) -> bool {
        unsafe {
            let mut point = POINT::default();
            if GetCursorPos(&mut point).is_err() {
                return false;
            }
            let under = WindowFromPoint(point);
            if under == self.host || under == self.toolbar {
                return true;
            }
            if !IsWindowVisible(self.toolbar).as_bool() {
                return false;
            }
            cursor_in_toolbar_bridge(
                Point {
                    x: f64::from(point.x),
                    y: f64::from(point.y),
                },
                self.active_window_rect(),
                self.toolbar_panel_screen_rect(),
                self.toolbar_above,
            )
        }
    }
    fn hide_toolbar_outside(&mut self) {
        if self.edit_bar.is_open() || self.toolbar_pressed.is_some() || self.pointer_keeps_toolbar()
        {
            return;
        }
        unsafe {
            let _ = ShowWindow(self.toolbar, SW_HIDE);
            let _ = KillTimer(Some(self.host), 2);
        }
        self.toolbar_hover = None;
    }
    fn queue_close(&mut self) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.info.visible = false;
        self.toolbar_hover = None;
        self.toolbar_pressed = None;
        self.edit_bar.close();
        self.temporary_visibility.visible.set([false; 2]);
        self.clear_mark_preview();
        self.cancel_refine();
        self.clear_dirty_meta_timer();
        self.cancel_privacy(self.host);
        unsafe {
            let _ = KillTimer(Some(self.host), 2);
            let _ = ShowWindow(self.toolbar, SW_HIDE);
            let _ = ShowWindow(self.host, SW_HIDE);
        }
        self.events
            .borrow_mut()
            .push(Pending::Close(self.info.id.clone()));
    }
    fn toolbar_scale(&self) -> f64 {
        (f64::from(unsafe { GetDpiForWindow(self.host) }) / 96.).max(1.25)
    }
    fn toolbar_cell(&self, index: usize) -> Rect {
        let scale = self.toolbar_scale();
        let panel_y = if self.toolbar_above { 52. } else { 4. };
        ui_rect(
            (10. + index as f64 * 36.) * scale,
            (panel_y + 6.) * scale,
            36. * scale,
            36. * scale,
        )
    }
    fn toolbar_hit(&self, point: Point) -> Option<usize> {
        (0..PIN_ACTIONS.len()).find(|i| self.toolbar_cell(*i).contains(point))
    }
    fn draw_toolbar(&self) -> Result<()> {
        if self.toolbar.is_invalid() {
            return Ok(());
        }
        if self.edit_bar.is_open() {
            return self.draw_edit_bar();
        }
        let scale = self.toolbar_scale();
        let width = (f64::from(PIN_TOOLBAR_WIDTH) * scale).ceil() as u32;
        let height = (f64::from(PIN_TOOLBAR_HEIGHT) * scale).ceil() as u32;
        let mut ui = UiCanvas::new(width, height)?;
        let panel_y = if self.toolbar_above { 52. } else { 4. };
        draw_warm_panel(
            &mut ui,
            ui_rect(4. * scale, panel_y * scale, 372. * scale, 48. * scale),
            THEME_RADIUS * scale,
            scale,
        );
        for (index, action) in PIN_ACTIONS.iter().enumerate() {
            let rect = self.toolbar_cell(index);
            let selected = (*action == PinToolbarAction::Topmost && self.info.topmost)
                || (*action == PinToolbarAction::Privacy
                    && self.scene.has_privacy_masks()
                    && !self.scene.preview_unmasked())
                || (*action == PinToolbarAction::Annotate
                    && (!self.tool.is_empty() || self.scene.selected().is_some()))
                || (*action == PinToolbarAction::Collapse && self.collapsed);
            let pressed = self.toolbar_pressed == Some(index);
            let hovered = self.toolbar_hover == Some(index);
            if selected {
                ui.rounded(rect, THEME_RADIUS * scale, THEME_SELECTED, None);
                ui.rounded(rect, THEME_RADIUS * scale, 0x55186a5b, Some(scale as f32));
            } else if pressed {
                ui.rounded(
                    rect,
                    THEME_RADIUS * scale,
                    if *action == PinToolbarAction::Close {
                        THEME_DANGER_BG
                    } else {
                        THEME_SELECTED
                    },
                    None,
                );
            } else if hovered {
                ui.rounded(
                    rect,
                    THEME_RADIUS * scale,
                    if *action == PinToolbarAction::Close {
                        THEME_DANGER_BG
                    } else {
                        THEME_SURFACE
                    },
                    None,
                );
            }
            let icon_color = if selected || (pressed && *action != PinToolbarAction::Close) {
                THEME_ACCENT
            } else if *action == PinToolbarAction::Close {
                if hovered || pressed {
                    THEME_DANGER
                } else {
                    THEME_TEXT_MUTED
                }
            } else {
                THEME_TEXT
            };
            draw_pin_action_icon(
                &mut ui,
                *action,
                self.collapsed,
                rect.x + 6. * scale,
                rect.y + 6. * scale,
                scale,
                icon_color,
            );
        }
        if let Some(index) = self.toolbar_hover {
            let title = match PIN_ACTIONS[index] {
                PinToolbarAction::Annotate => "标注与编辑",
                PinToolbarAction::Copy => "复制图片 (Ctrl+C)",
                PinToolbarAction::Save => "保存图片 (Ctrl+S)",
                PinToolbarAction::Ocr => "文字识别",
                PinToolbarAction::Privacy => self.privacy_label(),
                PinToolbarAction::QuickAsk => "AI 提问",
                PinToolbarAction::Topmost => {
                    if self.info.topmost {
                        "取消置顶"
                    } else {
                        "置顶贴图"
                    }
                }
                PinToolbarAction::Collapse => {
                    if self.collapsed {
                        "展开贴图 (双击)"
                    } else {
                        "折叠为标题条 (双击)"
                    }
                }
                PinToolbarAction::Hide => "隐藏此贴图",
                PinToolbarAction::Close => "关闭贴图 (Esc)",
            };
            let rect = self.toolbar_cell(index);
            let anchor_y = if self.toolbar_above {
                46. * scale
            } else {
                98. * scale
            };
            draw_warm_tooltip(
                &mut ui,
                title,
                Point {
                    x: rect.x + rect.width / 2.,
                    y: anchor_y,
                },
                scale,
                ui_rect(0., 0., f64::from(width), f64::from(height)),
            )?;
        }
        ui.present_layered(self.toolbar)
    }
    fn screen_mark_point(&self, source: Point) -> Point {
        let p = self
            .transform
            .map_point(source, self.image.width as f64, self.image.height as f64);
        let scale = self.display_scale();
        Point {
            x: p.x * scale,
            y: p.y * scale,
        }
    }

    fn mask_close(&self) -> Option<crate::canvas_mark::MaskClose> {
        if self.collapsed
            || self.edit_drag.is_some()
            || !self.mark_points.is_empty()
            || self.tool == "eraser"
        {
            return None;
        }
        let b = self.scene.selected_mark()?.mosaic_box()?;
        let visible = Rect::from_points(
            self.screen_mark_point(Point { x: b.x, y: b.y }),
            self.screen_mark_point(Point {
                x: b.x + b.width,
                y: b.y + b.height,
            }),
        );
        let (width, height) = self.expanded_display_size();
        crate::canvas_mark::MaskClose::place(visible, f64::from(width), f64::from(height))
    }

    fn mask_close_hit(&self, point: Point) -> bool {
        self.mask_close()
            .is_some_and(|button| button.contains(self.screen_mark_point(point)))
    }

    // Decorate just the display DIB once, never the source, export or refinement input.
    fn decorate_dib(&self, dib: Dib) -> Dib {
        if let Some(mut button) = self.mask_close() {
            let (x, y) = self.view_offset();
            button.0.x -= f64::from(x);
            button.0.y -= f64::from(y);
            // SAFETY: a newly rendered, exclusively owned top-down 32-bit DIB.
            let pixels = unsafe {
                std::slice::from_raw_parts_mut(
                    dib.bits,
                    dib.width as usize * dib.height as usize * 4,
                )
            };
            button.paint(pixels, dib.width, dib.height);
        }
        dib
    }

    fn begin_mark_edit(&mut self, point: Point) -> bool {
        if self.tool == "eraser" {
            return false;
        }
        let selected_handle = self
            .scene
            .selected_mark()
            .and_then(|mark| mark.handle_at(point, 8.));
        if selected_handle.is_none() && self.scene.select(point, 8.).is_none() {
            return false;
        }
        let mark = self.scene.selected_mark().expect("selected mark").clone();
        let handle = selected_handle.or_else(|| mark.handle_at(point, 8.));
        if self.tool != "privacy" {
            self.sync_mark_style(&mark);
        }
        self.scene.begin_edit();
        self.edit_drag = Some(MarkEditDrag {
            origin: point,
            handle,
            active_handle: handle,
            original: mark,
        });
        true
    }

    fn drag_mark(&mut self, point: Point) -> bool {
        let Some(drag) = &mut self.edit_drag else {
            return false;
        };
        let mut active_handle = drag.handle;
        self.scene.edit_selected(|mark| {
            // Resize from the press snapshot so crossing a handle's opposite edge stays stable.
            *mark = drag.original.clone();
            if point == drag.origin {
                return;
            }
            if let Some(handle) = drag.handle {
                let target = drag
                    .original
                    .control_points()
                    .get(handle)
                    .map_or(point, |anchor| Point {
                        x: anchor.x + point.x - drag.origin.x,
                        y: anchor.y + point.y - drag.origin.y,
                    });
                active_handle = Some(mark.resize_by_handle_tracking(handle, target));
            } else {
                mark.translate(point.x - drag.origin.x, point.y - drag.origin.y);
            }
        });
        drag.active_handle = active_handle;
        true
    }

    fn finish_mark_edit(&mut self) -> bool {
        self.clear_mark_preview();
        if self.edit_drag.take().is_none() {
            return false;
        }
        self.scene.commit_edit();
        self.sync_redaction_state();
        if self.tool != "privacy"
            && let Some(mark) = self.scene.selected_mark().cloned()
        {
            self.sync_mark_style(&mark);
        }
        true
    }

    fn sync_mark_style(&mut self, mark: &Mark) {
        if !self.mark_points.is_empty() {
            self.invalidate_render_caches();
        }
        let tool = edit_bar::mark_tool_name(mark);
        let font = &mark.style.font;
        let text = VisionTextConfig {
            font: font.family.clone(),
            size: font.size as f32,
            bold: font.bold,
            italic: font.italic,
            outline: font.outline > 0.,
            outline_width: font.outline as f32,
            outline_color_argb: format!("{:08x}", font.outline_argb),
            background: font.background_argb.is_some(),
            background_color_argb: format!("{:08x}", font.background_argb.unwrap_or(0xffffffff)),
        };
        self.mark_config.common_color_argb = format!("{:08x}", mark.style.argb);
        let stroke = match tool {
            "rectangle" | "rounded" | "ellipse" => &mut self.mark_config.geometry,
            "arrow" => &mut self.mark_config.arrow,
            "polyline" => &mut self.mark_config.broken_line,
            "highlighter" => &mut self.mark_config.marker,
            _ => &mut self.mark_config.pencil,
        };
        stroke.width = mark.style.width as f32;
        stroke.filling = mark.style.fill;
        stroke.text = text.clone();
        match tool {
            "text" => self.mark_config.text = text,
            "watermark" => {
                self.mark_config.watermark.style = text;
                self.mark_config.watermark.opacity_pct = (mark.style.argb >> 24) * 100 / 255;
            }
            "sequence" => self.mark_config.serial.text = text,
            "spotlight" => self.mark_config.high_light.border_width = mark.style.width as f32,
            "mosaic" => {
                if let MarkKind::Mosaic { mode, strength, .. } = mark.kind {
                    self.mosaic_settings.mode = mode;
                    self.mosaic_settings.set_strength_for(mode, strength);
                    self.mark_config.mosaic.mode = mode.config_key().into();
                    self.mark_config.mosaic.strength = strength as f32;
                }
            }
            "auto_mosaic" => {
                if let MarkKind::AutoMosaic { mode, strength, .. } = mark.kind {
                    self.mark_config.auto_mosaic.mode = mode.config_key().into();
                    self.mark_config.auto_mosaic.strength = strength as f32;
                }
            }
            _ => {}
        }
        self.tool = tool.into();
    }

    fn mark_handle_cursor(&self, mark: &Mark, handle: usize) -> PCWSTR {
        let direction = match &mark.kind {
            MarkKind::Arrow { .. } | MarkKind::Polyline { .. } => return IDC_SIZEALL,
            MarkKind::Magnifier { .. } | MarkKind::Sequence { .. } => Point { x: 1., y: 0. },
            _ => match handle {
                0 | 4 => Point { x: 1., y: 1. },
                2 | 6 => Point { x: 1., y: -1. },
                1 | 5 => Point { x: 0., y: 1. },
                _ => Point { x: 1., y: 0. },
            },
        };
        let map = |point| {
            self.transform
                .map_point(point, self.image.width as f64, self.image.height as f64)
        };
        let origin = map(Point::default());
        let direction = map(direction);
        let (dx, dy) = (direction.x - origin.x, direction.y - origin.y);
        if dx == 0. {
            IDC_SIZENS
        } else if dy == 0. {
            IDC_SIZEWE
        } else if dx * dy > 0. {
            IDC_SIZENWSE
        } else {
            IDC_SIZENESW
        }
    }

    fn pointer_cursor(&self, point: Point, alt: bool) -> PCWSTR {
        if let Some(drag) = &self.edit_drag {
            return drag.active_handle.map_or(IDC_SIZEALL, |handle| {
                self.mark_handle_cursor(&drag.original, handle)
            });
        }
        if !alt && self.mask_close_hit(point) {
            return IDC_HAND;
        }
        if !alt && self.tool != "eraser" && self.mark_points.is_empty() {
            if let Some(mark) = self.scene.selected_mark()
                && let Some(handle) = mark.handle_at(point, 8.)
            {
                return self.mark_handle_cursor(mark, handle);
            }
            if self.scene.hit_test_or_selected(point, 8.).is_some() {
                return IDC_SIZEALL;
            }
        }
        if self.text_selectable
            && self.tool.is_empty()
            && self
                .ocr
                .as_ref()
                .is_some_and(|ocr| ocr.text_cursor(point, alt))
        {
            IDC_IBEAM
        } else if !alt && !self.tool.is_empty() {
            IDC_CROSS
        } else {
            IDC_ARROW
        }
    }

    fn point(&self, lparam: LPARAM) -> Point {
        self.source_point(Point {
            x: (lparam.0 as u16 as i16) as f64,
            y: ((lparam.0 >> 16) as u16 as i16) as f64,
        })
    }

    fn source_point(&self, point: Point) -> Point {
        let scale = self.display_scale();
        let (x, y) = self.view_offset();
        self.transform.unmap_point(
            Point {
                x: (point.x + f64::from(x)) / scale,
                y: (point.y + f64::from(y)) / scale,
            },
            self.image.width as f64,
            self.image.height as f64,
        )
    }
    fn populate_menu(&self, menu: HMENU, text_selection: bool) -> Result<()> {
        // Attach each child immediately. DestroyMenu on the root then owns the full
        // tree, including a partially populated child if a later append fails.
        fn group(parent: HMENU, title: &str) -> Result<HMENU> {
            let title = wide(title);
            unsafe {
                let child = CreatePopupMenu()?;
                if let Err(err) =
                    AppendMenuW(parent, MF_POPUP, child.0 as usize, PCWSTR(title.as_ptr()))
                {
                    let _ = DestroyMenu(child);
                    return Err(err.into());
                }
                Ok(child)
            }
        }
        fn separator(parent: HMENU) -> Result<()> {
            unsafe {
                AppendMenuW(parent, MF_SEPARATOR, 0, PCWSTR::null())?;
            }
            Ok(())
        }
        let selected = self.text_selection().is_some();
        let add = |parent: HMENU, id: usize, key: &str| -> Result<()> {
            let title = match id {
                10 => "关闭贴图".into(),
                16 => if self.collapsed {
                    "展开贴图 (双击)"
                } else {
                    "折叠为标题条 (双击)"
                }
                .into(),
                17 => "隐藏此贴图".into(),
                24 => "复制整张图片".into(),
                25 => "另存为…".into(),
                MENU_ADD_TO_COLLAGE => {
                    let text = tr(key);
                    if text == key {
                        "加入拼图".into()
                    } else {
                        text
                    }
                }
                MENU_PRIVACY_MASK => self.privacy_label().into(),
                MENU_PRECISE_OCR => "高精度重新识别".into(),
                _ => tr(key),
            };
            let shortcut = match id {
                1 => "Ctrl+C",
                10 if !selected => "Esc",
                24 if !selected => "Ctrl+C",
                25 => "Ctrl+S",
                27 => "Ctrl+V",
                34 => "Ctrl+Z",
                35 => "Ctrl+Y",
                60 => "R",
                61 => "L",
                62 => "H",
                63 => "V",
                64 => "G",
                65 => "I",
                66 => "0",
                _ => "",
            };
            let label = wide(&if shortcut.is_empty() {
                title
            } else {
                let suffix = format!(" ({shortcut})");
                let title = title.strip_suffix(&suffix).unwrap_or(&title);
                format!("{title}\t{shortcut}")
            });
            let checked = (id == 11 && self.info.topmost)
                || (id == 12 && self.info.locked)
                || (id == 13 && self.info.penetrate)
                || (id == 14 && self.info.thumbnail)
                || (id == 64 && self.transform.grayscale)
                || (id == 65 && self.transform.invert);
            let flags = if checked {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING
            };
            unsafe {
                AppendMenuW(parent, flags, id, PCWSTR(label.as_ptr()))?;
            }
            Ok(())
        };
        // Optional compact pop-up after selecting text is independent of right-click.
        if text_selection {
            add(menu, 1, "vision.copy_selected")?;
            add(menu, 2, "vision.copy_all")?;
            return add(menu, 3, "vision.highlight_selection");
        }
        if selected {
            add(menu, 1, "vision.copy_selected")?;
        } else {
            add(menu, 24, "vision.copy_full_resolution")?;
        }
        add(menu, 25, "")?;
        add(menu, MENU_ADD_TO_COLLAGE, "vision.add_to_collage")?;
        add(menu, MENU_PRIVACY_MASK, "")?;
        separator(menu)?;

        let marks = group(menu, "标注工具")?;
        add(marks, 33, "vision.mark_select")?;
        add(marks, 34, "vision.mark_undo")?;
        add(marks, 35, "vision.mark_redo")?;
        separator(marks)?;
        let mut tools = [
            (30, "vision.mark_rectangle", "geometry"),
            (40, "vision.mark_ellipse", "geometry"),
            (41, "vision.mark_spotlight", "highLight"),
            (31, "vision.mark_arrow", "arrow"),
            (42, "vision.mark_polyline", "brokenLine"),
            (32, "vision.mark_pen", "pencil"),
            (43, "vision.mark_highlighter", "marker"),
            (44, "vision.mark_magnifier", "magnifier"),
            (45, "vision.mark_text", "text"),
            (46, "vision.mark_watermark", "watermark"),
            (47, "vision.mark_sequence", "serial"),
            (48, "vision.mark_mosaic", "mosaic"),
            (49, "vision.mark_auto_mosaic", "autoMosaic"),
            (50, "vision.mark_eraser", "eraser"),
        ];
        let order = self
            .mark_config
            .edit_item_order
            .iter()
            .flatten()
            .collect::<Vec<_>>();
        tools.sort_by_key(|(_, _, group)| {
            order
                .iter()
                .position(|item| item.as_str() == *group)
                .unwrap_or(usize::MAX)
        });
        for (id, key, _) in tools {
            if id == 48 {
                let submenu = group(marks, &tr(key))?;
                unsafe {
                    for (index, mode) in MosaicMode::ALL.into_iter().enumerate() {
                        let label = wide(&tr(&format!("settings.option.{}", mode.config_key())));
                        let flags = if self.mosaic_settings.mode == mode {
                            MF_STRING | MF_CHECKED
                        } else {
                            MF_STRING
                        };
                        AppendMenuW(submenu, flags, 70 + index, PCWSTR(label.as_ptr()))?;
                    }
                    AppendMenuW(submenu, MF_SEPARATOR, 0, PCWSTR::null())?;
                    for (cmd, delta, symbol) in [(77usize, 1, "+"), (78usize, -1, "−")] {
                        let label = wide(&format!("{} ({symbol})", tr("settings.field.strength")));
                        let flags = if self.mosaic_settings.can_step(delta) {
                            MF_STRING
                        } else {
                            MF_STRING | MF_GRAYED
                        };
                        AppendMenuW(submenu, flags, cmd, PCWSTR(label.as_ptr()))?;
                    }
                }
            } else {
                add(marks, id, key)?;
            }
        }

        let image = group(menu, "图片调整")?;
        add(image, 60, "vision.pin_rotate_right")?;
        add(image, 61, "vision.pin_rotate_left")?;
        add(image, 62, "vision.pin_flip_horizontal")?;
        add(image, 63, "vision.pin_flip_vertical")?;
        separator(image)?;
        add(image, 64, "vision.pin_grayscale")?;
        add(image, 65, "vision.pin_invert")?;
        add(image, 66, "vision.pin_reset_transforms")?;

        let pins = group(menu, "贴图管理")?;
        add(pins, 16, "")?;
        add(pins, 11, "vision.pin_topmost")?;
        add(pins, 12, "vision.pin_lock")?;
        add(pins, 13, "vision.pin_click_through")?;
        add(pins, 14, "vision.pin_thumbnail")?;
        add(pins, 15, "vision.pin_hide_others")?;
        separator(pins)?;
        add(pins, 26, "vision.create_pin")?;
        add(pins, 27, "vision.replace_pin")?;

        let more = group(menu, "更多工具")?;
        if selected {
            add(more, 24, "vision.copy_full_resolution")?;
            add(more, 2, "vision.copy_all")?;
            add(more, 3, "vision.highlight_selection")?;
            separator(more)?;
        }
        add(more, 20, "vision.ocr")?;
        add(more, MENU_PRECISE_OCR, "")?;
        add(more, 21, "vision.quick_ask")?;
        add(more, 23, "vision.long_capture")?;
        add(more, 22, "vision.record")?;

        separator(menu)?;
        add(menu, 17, "")?;
        add(menu, 10, "")
    }

    fn build_menu(&mut self, hwnd: HWND, text_selection: bool) -> Result<Option<(HMENU, POINT)>> {
        if self.menu_open {
            return Ok(None);
        }
        self.finish_editor(hwnd)?;
        self.finish_mark_edit();
        unsafe {
            let menu = CreatePopupMenu()?;
            if let Err(error) = self.populate_menu(menu, text_selection) {
                let _ = DestroyMenu(menu);
                return Err(error);
            }
            // Anchor at the input message, even if the pointer moved while building the menu.
            let pos = GetMessagePos();
            let cursor = POINT {
                x: pos as i16 as i32,
                y: (pos >> 16) as i16 as i32,
            };
            self.menu_open = true;
            Ok(Some((menu, cursor)))
        }
    }
    fn apply_mosaic_menu_command(&mut self, command: usize) -> bool {
        match command {
            70..=76 => {
                let mode = MosaicMode::ALL[command - 70];
                self.collapsed = false;
                self.tool = "mosaic".into();
                self.mosaic_settings.mode = mode;
                self.mark_config.mosaic.mode = mode.config_key().into();
                self.mark_config.mosaic.strength = self.mosaic_settings.strength() as f32;
            }
            77 | 78 => {
                let delta = if command == 77 { 1 } else { -1 };
                if !self.mosaic_settings.step(delta) {
                    return false;
                }
                self.mark_config.mosaic.strength = self.mosaic_settings.strength() as f32;
            }
            _ => return false,
        }
        let is_selected_mosaic = self.scene.selected_mark().is_some_and(|mark| {
            matches!(
                mark.kind,
                MarkKind::Mosaic { .. } | MarkKind::AutoMosaic { .. }
            )
        });
        if !is_selected_mosaic {
            return false;
        }
        let mode = self.mosaic_settings.mode;
        let strength = self.mosaic_settings.strength();
        self.scene.begin_edit();
        self.scene.edit_selected(|mark| match &mut mark.kind {
            MarkKind::Mosaic {
                mode: current_mode,
                strength: current_strength,
                ..
            }
            | MarkKind::AutoMosaic {
                mode: current_mode,
                strength: current_strength,
                ..
            } => {
                if (70..=76).contains(&command) {
                    *current_mode = mode;
                }
                *current_strength = strength;
            }
            _ => {}
        });
        self.scene.commit_edit();
        self.sync_redaction_state();
        true
    }
    fn apply_menu_command(&mut self, hwnd: HWND, command: usize) -> Result<()> {
        if matches!(command,30..=33|36|40..=50|70..=78) {
            self.exit_touchup();
            self.cancel_privacy(hwnd);
        }
        let mut updated_scene = false;
        match command {
            1 => {
                if let Some(ocr) = &self.ocr {
                    ocr.copy_selected(hwnd.0 as isize)?;
                }
            }
            2 => {
                if let Some(ocr) = &self.ocr {
                    ocr.copy_all(hwnd.0 as isize)?;
                }
            }
            3 => {
                if let Some(ocr) = &self.ocr {
                    self.scene.highlight(&ocr.highlight_rects(), 0x80ffff00);
                }
            }
            10 => {
                self.queue_close();
                return Ok(());
            }
            11 => self.info.topmost = !self.info.topmost,
            12 => self.info.locked = !self.info.locked,
            13 => {
                self.info.penetrate = !self.info.penetrate;
                if self.info.penetrate {
                    self.edit_bar.close();
                    unsafe {
                        let _ = ShowWindow(self.toolbar, SW_HIDE);
                        let _ = KillTimer(Some(self.host), 2);
                    }
                }
            }
            14 => self.info.thumbnail = !self.info.thumbnail,
            15 => self
                .events
                .borrow_mut()
                .push(Pending::HideOthers(self.info.id.clone())),
            16 => return self.set_collapsed(hwnd, !self.collapsed),
            17 => return self.hide_self(),
            MENU_PRECISE_OCR => self.events.borrow_mut().push(Pending::Action(
                self.info.id.clone(),
                "vision.pin_precise_ocr".into(),
            )),
            MENU_ADD_TO_COLLAGE => {
                self.events.borrow_mut().push(Pending::Action(
                    self.info.id.clone(),
                    crate::PIN_ACTION_ADD_TO_COLLAGE.into(),
                ));
                return Ok(());
            }
            20..=27 => {
                let action = match command {
                    20 => "vision.pin_select_text",
                    21 => "quick_ask.capture",
                    22 => "vision.record_start",
                    23 => "vision.longshot",
                    24 => "vision.copy_image",
                    25 => "vision.save_image",
                    27 => "vision.replace_pin",
                    _ => "vision.pin_last",
                };
                self.events
                    .borrow_mut()
                    .push(Pending::Action(self.info.id.clone(), action.into()));
            }
            30 | 36 => {
                self.collapsed = false;
                self.tool = if command == 36 {
                    "rounded"
                } else {
                    "rectangle"
                }
                .into();
            }
            31 => {
                self.collapsed = false;
                self.tool = "arrow".into();
            }
            32 => {
                self.collapsed = false;
                self.tool = "pen".into();
            }
            33 => self.tool.clear(),
            34 => {
                self.scene.undo();
                self.sync_redaction_state();
            }
            35 => {
                self.scene.redo();
                self.sync_redaction_state();
            }
            40 => {
                self.collapsed = false;
                self.tool = "ellipse".into();
            }
            41 => {
                self.collapsed = false;
                self.tool = "spotlight".into();
            }
            42 => {
                self.collapsed = false;
                self.tool = "polyline".into();
            }
            43 => {
                self.collapsed = false;
                self.tool = "highlighter".into();
            }
            44 => {
                self.collapsed = false;
                self.tool = "magnifier".into();
            }
            45 => {
                self.collapsed = false;
                self.tool = "text".into();
            }
            46 => {
                self.collapsed = false;
                self.tool = "watermark".into();
            }
            47 => {
                self.collapsed = false;
                self.tool = "sequence".into();
            }
            48 => {
                self.collapsed = false;
                self.tool = "mosaic".into();
            }
            49 => {
                self.collapsed = false;
                self.tool = "auto_mosaic".into();
            }
            50 => {
                self.collapsed = false;
                self.tool = "eraser".into();
            }
            MENU_PRIVACY_MASK => return self.toggle_privacy(hwnd),
            60..=66 => {
                let action = match command {
                    60 => TransformAction::RotateRight,
                    61 => TransformAction::RotateLeft,
                    62 => TransformAction::FlipHorizontal,
                    63 => TransformAction::FlipVertical,
                    64 => TransformAction::Grayscale,
                    65 => TransformAction::Invert,
                    _ => TransformAction::Reset,
                };
                return self.change_transform(action);
            }
            70..=78 => {
                updated_scene = self.apply_mosaic_menu_command(command);
            }
            _ => {}
        }
        self.styles(hwnd)?;
        self.draw_edit_feedback(hwnd)?;
        if matches!(command, 3 | 34 | 35) || updated_scene {
            self.queue_dirty();
        } else if matches!(command, 11..=14) {
            self.queue_dirty_meta();
        }
        Ok(())
    }
    fn pending_mark(&self) -> Option<MarkKind> {
        let first = *self.mark_points.first()?;
        let last = *self.mark_points.last()?;
        let bounds = Rect::from_points(first, last);
        if self.tool == "privacy" {
            return self.privacy.touchup_mark(first, last).map(|(kind, _)| kind);
        }
        if self.mark_points.len() < 2
            && !matches!(
                self.tool.as_str(),
                "text" | "watermark" | "sequence" | "magnifier"
            )
        {
            return None;
        }
        Some(match self.tool.as_str() {
            "rectangle" => MarkKind::Rectangle { bounds },
            "rounded" => MarkKind::RoundedRectangle {
                bounds,
                radius: 12f64.min(bounds.width / 2.).min(bounds.height / 2.),
            },
            "ellipse" => MarkKind::Ellipse { bounds },
            "spotlight" => MarkKind::Spotlight {
                bounds,
                outside_argb: u32::from_str_radix(&self.mark_config.high_light.mask_color_argb, 16)
                    .expect("validated spotlight color"),
            },
            "arrow" => MarkKind::Arrow {
                points: vec![first, last],
                comment: Some(ArrowComment::from(&self.mark_config.arrow)),
            },
            "polyline" => MarkKind::Polyline {
                points: self.mark_points.clone(),
                comment: Some(ArrowComment::from(&self.mark_config.broken_line)),
            },
            "pen" => MarkKind::Brush {
                points: self.mark_points.clone(),
            },
            "highlighter" => MarkKind::Highlighter {
                points: self.mark_points.clone(),
            },
            "eraser" => MarkKind::Eraser {
                points: self.mark_points.clone(),
            },
            "magnifier" => MarkKind::Magnifier {
                center: last,
                radius: self.mark_config.magnifier.radius as f64,
                zoom: self.mark_config.magnifier.scale as f64,
                source: first,
            },
            "text" => MarkKind::Text {
                position: first,
                text: String::new(),
                angle: 0.0,
            },
            "watermark" => {
                let text = self.mark_config.watermark.text.clone();
                let angle = (self.mark_config.watermark.angle as f64).to_radians();
                if self.mark_config.watermark.tiled {
                    MarkKind::Watermark {
                        bounds: if bounds.width < 1.0 || bounds.height < 1.0 {
                            Rect {
                                x: 0.0,
                                y: 0.0,
                                width: self.image.width as f64,
                                height: self.image.height as f64,
                            }
                        } else {
                            bounds
                        },
                        text,
                        angle,
                        spacing: self.mark_config.watermark.spacing as f64,
                    }
                } else {
                    MarkKind::Text {
                        position: first,
                        text: save_template::expand_text(
                            &text,
                            &SaveTemplateContext::now(&self.info.title, 0),
                        ),
                        angle,
                    }
                }
            }
            "sequence" => {
                let prior = if self.mark_config.serial.global_count {
                    SEQUENCE_COUNTER.load(std::sync::atomic::Ordering::Relaxed)
                } else {
                    self.scene
                        .marks()
                        .iter()
                        .filter_map(|mark| match mark.kind {
                            MarkKind::Sequence { number, .. } => Some(number),
                            _ => None,
                        })
                        .max()
                        .unwrap_or(0)
                };
                MarkKind::Sequence {
                    center: first,
                    number: prior.saturating_add(1).max(self.mark_config.serial.start),
                    radius: self.mark_config.serial.text.size as f64,
                }
            }
            "mosaic" => MarkKind::Mosaic {
                bounds,
                mode: self.mosaic_settings.mode,
                strength: self.mosaic_settings.strength(),
            },
            "auto_mosaic" => MarkKind::AutoMosaic {
                regions: self.auto_mosaic_regions(bounds),
                mode: mosaic_mode(&self.mark_config.auto_mosaic.mode),
                strength: self.mark_config.auto_mosaic.strength as f64,
            },
            _ => return None,
        })
    }
    fn commit_mark(&mut self, hwnd: HWND) -> Result<()> {
        if self.tool == "privacy" {
            self.privacy.clear_transient_notice();
            if let (Some(&first), Some(&last)) = (self.mark_points.first(), self.mark_points.last())
            {
                if let Some((kind, style)) = self.privacy.touchup_mark(first, last).or_else(|| {
                    self.privacy
                        .tap_pixels(first, last, &self.image, Point::default())
                }) {
                    self.scene.add_privacy(kind, style);
                    self.scene.clear_selection();
                    self.sync_redaction_state();
                } else {
                    self.privacy.set_notice(Some(PrivacyNotice::Miss));
                    self.arm_privacy_notice_timer(hwnd);
                }
            }
        } else if self.tool == "auto_mosaic" && self.ocr.is_none() {
            if let (Some(first), Some(last)) = (self.mark_points.first(), self.mark_points.last()) {
                self.pending_auto_mosaics
                    .push(Rect::from_points(*first, *last));
            }
            self.queue_ocr_refresh();
        } else if let Some(kind) = self.pending_mark() {
            if let MarkKind::Sequence { number, .. } = &kind
                && self.mark_config.serial.global_count
            {
                SEQUENCE_COUNTER.store(*number, std::sync::atomic::Ordering::Relaxed);
            }
            let inline = matches!(self.tool.as_str(), "text" | "watermark");
            if inline {
                self.scene.begin_edit();
            }
            let style = self.mark_style();
            let font = style.font.clone();
            let text = match &kind {
                MarkKind::Text { text, .. } | MarkKind::Watermark { text, .. } => text.clone(),
                _ => String::new(),
            };
            let id = self.scene.add(kind, style);
            self.sync_redaction_state();
            if inline {
                self.editor = Some(ArrowCommentEditor::new(
                    id,
                    ArrowComment {
                        text,
                        font,
                        orientation: Orientation::Flat,
                    },
                ));
                self.tool.clear();
                self.styles(hwnd)?;
                unsafe {
                    let _ = SetForegroundWindow(hwnd);
                    let _ = SetFocus(Some(hwnd));
                }
            }
        }
        self.mark_points.clear();
        Ok(())
    }
    fn mark_style(&self) -> MarkStyle {
        if self.tool == "privacy"
            && let (Some(&a), Some(&b)) = (self.mark_points.first(), self.mark_points.last())
            && let Some((_, style)) = self.privacy.touchup_mark(a, b)
        {
            return style;
        }
        let stroke = match self.tool.as_str() {
            "rectangle" | "rounded" | "ellipse" => &self.mark_config.geometry,
            "arrow" => &self.mark_config.arrow,
            "polyline" => &self.mark_config.broken_line,
            "highlighter" => &self.mark_config.marker,
            _ => &self.mark_config.pencil,
        };
        let mut style = MarkStyle {
            argb: u32::from_str_radix(&self.mark_config.common_color_argb, 16)
                .expect("validated annotation color"),
            width: stroke.width as f64,
            fill: stroke.filling,
            font: FontStyle::from(&stroke.text),
        };
        match self.tool.as_str() {
            "text" => style.font = FontStyle::from(&self.mark_config.text),
            "watermark" => {
                style.font = FontStyle::from(&self.mark_config.watermark.style);
                style.argb = (style.argb & 0xffffff)
                    | ((self.mark_config.watermark.opacity_pct * 255 / 100) << 24);
            }
            "sequence" => style.font = FontStyle::from(&self.mark_config.serial.text),
            "spotlight" => style.width = self.mark_config.high_light.border_width as f64,
            _ => {}
        }
        style
    }
    fn auto_mosaic_regions(&self, bounds: Rect) -> Vec<Rect> {
        self.ocr
            .as_ref()
            .map(|ocr| {
                ocr.lines
                    .iter()
                    .filter_map(|line| {
                        let r = line.bounds;
                        Rect {
                            x: r.x - 2.0,
                            y: r.y - 2.0,
                            width: r.width + 4.0,
                            height: r.height + 4.0,
                        }
                        .intersection(bounds)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    fn add_auto_mosaic_raw(&mut self, bounds: Rect) -> bool {
        let regions = self.auto_mosaic_regions(bounds);
        if regions.is_empty() {
            return false;
        }
        self.scene.add(
            MarkKind::AutoMosaic {
                regions,
                mode: mosaic_mode(&self.mark_config.auto_mosaic.mode),
                strength: self.mark_config.auto_mosaic.strength as f64,
            },
            self.mark_style(),
        );
        true
    }
    #[cfg(test)]
    fn add_auto_mosaic(&mut self, bounds: Rect) {
        if self.add_auto_mosaic_raw(bounds) {
            self.sync_redaction_state();
        }
    }
}

unsafe fn run_deferred_menu(host: HWND, menu: HMENU, cursor: POINT) {
    unsafe {
        let _ = SetForegroundWindow(host);
        let command = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            cursor.x,
            cursor.y,
            Some(0),
            host,
            None,
        )
        .0 as usize;
        let _ = DestroyMenu(menu);
        let _ = PostMessageW(Some(host), WM_NULL, WPARAM(0), LPARAM(0));
        if !IsWindow(Some(host)).as_bool() {
            return;
        }
        let ptr = GetWindowLongPtrW(host, GWLP_USERDATA) as *const RefCell<PinState>;
        if ptr.is_null() {
            return;
        }
        let Ok(mut state) = (*ptr).try_borrow_mut() else {
            return;
        };
        state.menu_open = false;
        if state.closing || command == 0 {
            return;
        }
        if let Err(error) = state.apply_menu_command(host, command) {
            state
                .events
                .borrow_mut()
                .push(Pending::Error(error.to_string()));
        }
        if !state.events.borrow().is_empty()
            && let Some(wake) = state.wake
        {
            orbment_ui::wake(HWND(wake as *mut _));
        }
    }
}

unsafe extern "system" fn pin_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PinState>;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        let Ok(mut state) = (*ptr).try_borrow_mut() else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        let mut deferred_menu: Option<(HMENU, POINT)> = None;
        let result = (|| -> Result<Option<LRESULT>> {
            if state.input_suspended()
                && matches!(
                    message,
                    WM_KEYDOWN
                        | WM_SYSKEYDOWN
                        | WM_CHAR
                        | WM_IME_COMPOSITION
                        | WM_LBUTTONDOWN
                        | WM_LBUTTONDBLCLK
                        | WM_LBUTTONUP
                        | WM_RBUTTONUP
                        | WM_MOUSEWHEEL
                        | WM_MOUSEMOVE
                        | WM_MOUSELEAVE
                )
            {
                return Ok(Some(LRESULT(0)));
            }
            if let Some(editor) = &mut state.editor {
                let id = editor.mark_id;
                match editor.handle_message(hwnd, message, wparam, lparam) {
                    EditResult::Changed => {
                        state.draw_edit_feedback(hwnd)?;
                        return Ok(Some(LRESULT(0)));
                    }
                    EditResult::Commit(comment) => {
                        state.scene.apply_comment(id, comment);
                        state.scene.commit_edit();
                        state.editor = None;
                        state.styles(hwnd)?;
                        state.draw_edit_feedback(hwnd)?;
                        state.queue_dirty();
                        return Ok(Some(LRESULT(0)));
                    }
                    EditResult::Cancel => {
                        state.scene.cancel_edit();
                        state.editor = None;
                        state.styles(hwnd)?;
                        state.draw_edit_feedback(hwnd)?;
                        return Ok(Some(LRESULT(0)));
                    }
                    EditResult::Unhandled => {}
                }
            }
            match message {
                WM_MOUSEACTIVATE => return Ok(Some(LRESULT(MA_ACTIVATE as isize))),
                WM_ERASEBKGND => return Ok(Some(LRESULT(1))),
                WM_PAINT => {
                    let mut ps = PAINTSTRUCT::default();
                    BeginPaint(hwnd, &mut ps);
                    let result = if state.can_skip_static_paint() {
                        Ok(())
                    } else {
                        state.draw(hwnd)
                    };
                    let _ = EndPaint(hwnd, &ps);
                    result?;
                }
                FRAME_MESSAGE => {
                    if let Some(stream) = &state.stream {
                        let frame = stream.latest();
                        let error = stream.take_error();
                        if let Some(error) = error {
                            state.events.borrow_mut().push(Pending::Error(error));
                        }
                        if let Some(frame) = frame
                            && state.update_frame(frame)
                        {
                            if state.collapsed {
                                let (width, height) = state.expanded_display_size();
                                state.info.bounds.width = f64::from(width);
                                state.info.bounds.height = f64::from(height);
                            } else {
                                state.draw(hwnd)?;
                            }
                        }
                    }
                }
                WM_CLOSE => state.queue_close(),
                WM_DESTROY => {
                    state.flush_dirty_meta();
                    return Ok(None);
                }
                WM_KEYDOWN => {
                    if state.editor.is_some() {
                        return Ok(None);
                    }
                    if GetFocus() != state.host && !state.hover_keyboard_allowed() {
                        return Ok(None);
                    }
                    let key = wparam.0 as u16;
                    if let Some(index) = PIN_KEYS.iter().position(|candidate| *candidate == key) {
                        state.keys_down[index] = true;
                    }
                    let Some(action) = pin_key_action(
                        key,
                        GetKeyState(VK_CONTROL.0 as i32) < 0,
                        GetKeyState(VK_SHIFT.0 as i32) < 0,
                        GetKeyState(VK_MENU.0 as i32) < 0,
                        state.info.locked,
                        state.editor.is_some(),
                    ) else {
                        return Ok(None);
                    };
                    state.handle_key(action)?;
                }
                WM_KEYUP => {
                    if let Some(index) = PIN_KEYS
                        .iter()
                        .position(|key| usize::from(*key) == wparam.0)
                    {
                        state.keys_down[index] = false;
                    }
                }
                WM_TIMER if wparam.0 == 2 => {
                    if state.input_suspended() {
                        let _ = KillTimer(Some(hwnd), 2);
                    } else {
                        state.poll_hover_keys()?;
                        state.hide_toolbar_outside();
                    }
                }
                WM_TIMER if wparam.0 == REFINE_TIMER_ID => {
                    let _ = KillTimer(Some(hwnd), REFINE_TIMER_ID);
                    if !state.closing {
                        state.start_background_refine(hwnd)?;
                    }
                }
                WM_TIMER if wparam.0 == PRIVACY_NOTICE_TIMER_ID => {
                    state.handle_privacy_notice_timer(hwnd)?;
                }
                WM_TIMER if wparam.0 == META_FLUSH_TIMER_ID => {
                    state.flush_dirty_meta();
                }
                REFINE_READY_MESSAGE => {
                    state.apply_ready_refine(hwnd)?;
                }
                PRIVACY_READY_MESSAGE => {
                    state.handle_privacy_ready(hwnd)?;
                }
                WM_RBUTTONUP => {
                    if state.edit_drag.take().is_some() {
                        state.clear_mark_preview();
                        state.scene.cancel_edit();
                        if GetCapture() == hwnd {
                            let _ = ReleaseCapture();
                        }
                        state.draw(hwnd)?;
                    } else {
                        deferred_menu = state.build_menu(hwnd, false)?;
                    }
                }
                WM_LBUTTONDBLCLK => {
                    if state.collapsed {
                        state.set_collapsed(hwnd, false)?;
                    } else {
                        let point = state.point(lparam);
                        let comments = state.comments;
                        let editor = state
                            .scene
                            .double_click_text(point, 8.0)
                            .or_else(|| state.scene.double_click_comment(point, 8.0, comments));
                        if let Some(editor) = editor {
                            state.scene.begin_edit();
                            state.editor = Some(editor);
                            state.styles(hwnd)?;
                            let _ = SetForegroundWindow(hwnd);
                            let _ = SetFocus(Some(hwnd));
                            state.draw(hwnd)?;
                        } else if !state.double_click_has_annotation_conflict(point) {
                            if state.select_ocr_word(point, GetKeyState(VK_MENU.0 as i32) < 0) {
                                let _ = SetForegroundWindow(hwnd);
                                let _ = SetFocus(Some(hwnd));
                                state.draw(hwnd)?;
                            } else {
                                state.set_collapsed(hwnd, true)?;
                            }
                        }
                    }
                }
                WM_LBUTTONDOWN => {
                    if state.collapsed {
                        if !state.info.locked {
                            let mut cursor = POINT::default();
                            GetCursorPos(&mut cursor)?;
                            state.drag = Some((
                                Point {
                                    x: cursor.x as f64,
                                    y: cursor.y as f64,
                                },
                                Point {
                                    x: state.info.bounds.x,
                                    y: state.info.bounds.y,
                                },
                            ));
                            state.shake_start = Instant::now();
                            state.reversals = 0;
                            state.last_drag_x = cursor.x as f64;
                            SetCapture(hwnd);
                        }
                        return Ok(Some(LRESULT(0)));
                    }
                    let point = state.point(lparam);
                    let alt = GetKeyState(VK_MENU.0 as i32) < 0;
                    if !alt && state.mask_close_hit(point) {
                        state.handle_key(PinKeyAction::DeleteSelected)?;
                        return Ok(Some(LRESULT(0)));
                    }
                    let selected_before = state.scene.selected();
                    if !alt && state.begin_mark_edit(point) {
                        SetCapture(hwnd);
                        state.draw_mark_preview(hwnd)?;
                        state.position_toolbar()?;
                        state.draw_toolbar()?;
                        return Ok(Some(LRESULT(0)));
                    }
                    let mut needs_draw = state.scene.selected() != selected_before;
                    let (selection, highlight_changed) =
                        if state.text_selectable && state.tool.is_empty() {
                            state
                                .ocr
                                .as_mut()
                                .map(|ocr| {
                                    let before = ocr.selected_range();
                                    let action = ocr.pointer_down(point, alt);
                                    (Some(action), before != ocr.selected_range())
                                })
                                .unwrap_or((None, false))
                        } else {
                            (None, false)
                        };
                    needs_draw |= highlight_changed;
                    if matches!(selection, Some(PointerAction::SelectText)) {
                        let _ = SetForegroundWindow(hwnd);
                        let _ = SetFocus(Some(hwnd));
                        SetCapture(hwnd);
                    } else if !alt && !state.tool.is_empty() {
                        state.scene.clear_selection();
                        state.clear_mark_preview();
                        state.mark_points = vec![point];
                        SetCapture(hwnd);
                        if state.pending_mark().is_some()
                            || selected_before.is_some()
                            || highlight_changed
                        {
                            state.invalidate_render_caches();
                            needs_draw = true;
                        } else {
                            state.cancel_refine();
                        }
                    } else if !state.info.locked {
                        let mut cursor = POINT::default();
                        GetCursorPos(&mut cursor)?;
                        state.drag = Some((
                            Point {
                                x: cursor.x as f64,
                                y: cursor.y as f64,
                            },
                            Point {
                                x: state.info.bounds.x,
                                y: state.info.bounds.y,
                            },
                        ));
                        state.shake_start = Instant::now();
                        state.reversals = 0;
                        state.last_drag_x = cursor.x as f64;
                        SetCapture(hwnd);
                    }
                    if needs_draw {
                        state.draw_edit_feedback(hwnd)?;
                    }
                }
                WM_MOUSEMOVE => {
                    state.track_toolbar(hwnd)?;
                    if state.collapsed {
                        if let Some((start, origin)) = state.drag {
                            let mut cursor = POINT::default();
                            GetCursorPos(&mut cursor)?;
                            state.info.bounds.x = origin.x + cursor.x as f64 - start.x;
                            state.info.bounds.y = origin.y + cursor.y as f64 - start.y;
                            state.move_host(hwnd)?;
                            let delta = cursor.x as f64 - state.last_drag_x;
                            if delta.abs() > 12.0 {
                                if delta.signum() != state.last_direction {
                                    state.reversals += 1;
                                }
                                state.last_direction = delta.signum();
                                state.last_drag_x = cursor.x as f64;
                            }
                            if state.reversals >= 4 && state.shake_start.elapsed().as_millis() < 900
                            {
                                state
                                    .events
                                    .borrow_mut()
                                    .push(Pending::HideOthers(state.info.id.clone()));
                                state.reversals = 0;
                            }
                        }
                        let cursor = if state.drag.is_some() {
                            IDC_SIZEALL
                        } else {
                            IDC_ARROW
                        };
                        SetCursor(Some(LoadCursorW(None, cursor)?));
                        return Ok(Some(LRESULT(0)));
                    }
                    let point = state.point(lparam);
                    let alt = GetKeyState(VK_MENU.0 as i32) < 0;
                    if !state.mark_points.is_empty() {
                        state.mark_points.push(point);
                        state.draw_mark_preview(hwnd)?;
                    } else if state.drag_mark(point) {
                        state.draw_mark_preview(hwnd)?;
                    } else if let Some((start, origin)) = state.drag {
                        let mut cursor = POINT::default();
                        GetCursorPos(&mut cursor)?;
                        state.info.bounds.x = origin.x + cursor.x as f64 - start.x;
                        state.info.bounds.y = origin.y + cursor.y as f64 - start.y;
                        state.move_host(hwnd)?;
                        let delta = cursor.x as f64 - state.last_drag_x;
                        if delta.abs() > 12.0 {
                            if delta.signum() != state.last_direction {
                                state.reversals += 1;
                            }
                            state.last_direction = delta.signum();
                            state.last_drag_x = cursor.x as f64;
                        }
                        if state.reversals >= 4 && state.shake_start.elapsed().as_millis() < 900 {
                            state
                                .events
                                .borrow_mut()
                                .push(Pending::HideOthers(state.info.id.clone()));
                            state.reversals = 0;
                        }
                    } else if state.text_selectable
                        && let Some(ocr) = &mut state.ocr
                    {
                        let previous = ocr.selected_range();
                        ocr.pointer_move(point, alt);
                        let changed = previous != ocr.selected_range();
                        if changed {
                            state.draw(hwnd)?;
                        }
                    }
                    SetCursor(Some(LoadCursorW(None, state.pointer_cursor(point, alt))?));
                }
                WM_SETCURSOR
                    if !state.input_suspended()
                        && state.editor.is_none()
                        && lparam.0 as u16 as u32 == HTCLIENT =>
                {
                    if state.collapsed {
                        let cursor = if state.drag.is_some() {
                            IDC_SIZEALL
                        } else {
                            IDC_ARROW
                        };
                        SetCursor(Some(LoadCursorW(None, cursor)?));
                        return Ok(Some(LRESULT(1)));
                    }
                    let mut point = POINT::default();
                    GetCursorPos(&mut point)?;
                    ensure!(
                        ScreenToClient(hwnd, &mut point).as_bool(),
                        "Pin cursor position unavailable"
                    );
                    let point = state.source_point(Point {
                        x: f64::from(point.x),
                        y: f64::from(point.y),
                    });
                    let alt = GetKeyState(VK_MENU.0 as i32) < 0;
                    SetCursor(Some(LoadCursorW(None, state.pointer_cursor(point, alt))?));
                    return Ok(Some(LRESULT(1)));
                }
                WM_CANCELMODE | WM_CAPTURECHANGED => {
                    let editing = state.edit_drag.take().is_some();
                    if editing {
                        state.scene.cancel_edit();
                    }
                    let drawing = !state.mark_points.is_empty();
                    state.mark_points.clear();
                    let had_preview = state.mark_preview.take().is_some();
                    let ended_drag = state.drag.take().is_some();
                    if ended_drag {
                        state.queue_dirty_meta();
                    }
                    if message == WM_CANCELMODE && GetCapture() == hwnd {
                        let _ = ReleaseCapture();
                    }
                    if editing || drawing || had_preview {
                        state.draw_edit_feedback(hwnd)?;
                    } else if ended_drag {
                        state.resume_deferred_refine(hwnd)?;
                    }
                }
                WM_MOUSELEAVE => {
                    if state.pointer_keeps_toolbar() {
                        SetTimer(Some(hwnd), 2, 75, None);
                    } else {
                        state.hide_toolbar_outside();
                    }
                }
                WM_LBUTTONUP => {
                    let _ = ReleaseCapture();
                    if state.collapsed {
                        if state.drag.take().is_some() {
                            state.queue_dirty_meta();
                        }
                        return Ok(Some(LRESULT(0)));
                    }
                    let point = state.point(lparam);
                    if state.drag_mark(point) && state.finish_mark_edit() {
                        state.draw_edit_feedback(hwnd)?;
                        state.queue_dirty();
                    }
                    if !state.mark_points.is_empty() {
                        if state.tool == "privacy" {
                            state.mark_points.push(point);
                        }
                        state.clear_mark_preview();
                        state.commit_mark(hwnd)?;
                        state.draw_edit_feedback(hwnd)?;
                        state.queue_dirty();
                    }
                    if state.drag.take().is_some() {
                        state.queue_dirty_meta();
                        state.resume_deferred_refine(hwnd)?;
                    } else {
                        let (action, highlight_changed) = state
                            .ocr
                            .as_mut()
                            .map(|ocr| {
                                let before = ocr.selected_range();
                                let action = ocr.pointer_up();
                                (Some(action), before != ocr.selected_range())
                            })
                            .unwrap_or((None, false));
                        if highlight_changed {
                            state.draw_edit_feedback(hwnd)?;
                        }
                        if matches!(action, Some(PointerAction::SelectionMenu)) && state.text_popup
                        {
                            deferred_menu = state.build_menu(hwnd, true)?;
                        }
                    }
                }
                WM_MOUSEWHEEL => {
                    let delta = ((wparam.0 >> 16) as u16 as i16) as f64 / 120.0;
                    if GetKeyState(VK_CONTROL.0 as i32) < 0 {
                        state.info.opacity_pct =
                            (state.info.opacity_pct + delta * 5.0).clamp(5.0, 100.0);
                        state.draw_opacity(hwnd)?;
                        state.schedule_dirty_meta(hwnd);
                    } else if !state.collapsed {
                        let scale = (state.info.scale_pct * 1.1f64.powf(delta)).clamp(10.0, 800.0);
                        if scale == state.info.scale_pct && !state.info.thumbnail {
                            return Ok(Some(LRESULT(0)));
                        }
                        state.info.scale_pct = scale;
                        state.info.thumbnail = false;
                        state.draw_interactive(hwnd)?;
                        state.schedule_dirty_meta(hwnd);
                    }
                }
                WM_DISPLAYCHANGE if !state.collapsed && state.target.is_none() => {
                    if state.viewport != state.visible_view(PAN_MARGIN) {
                        state.draw_interactive(hwnd)?;
                    }
                }
                WM_DPICHANGED => {
                    let rect = *(lparam.0 as *const RECT);
                    let new_dpi = ((wparam.0 & 0xffff) as u32).max(96);
                    let old_dpi = state.last_dpi.max(96);
                    state.last_dpi = new_dpi;
                    let (vx, vy) = state.view_offset();
                    let ratio = f64::from(new_dpi) / f64::from(old_dpi);
                    state.info.bounds.x = rect.left as f64 - (f64::from(vx) * ratio).round();
                    state.info.bounds.y = rect.top as f64 - (f64::from(vy) * ratio).round();
                    if state.collapsed || state.viewport.is_some() {
                        state.info.scale_pct = (state.info.scale_pct * ratio).clamp(10.0, 800.0);
                    } else {
                        state.info.scale_pct = (rect.right - rect.left) as f64
                            / state.image_dimensions().0 as f64
                            * 100.0;
                    }
                    state.draw(hwnd)?;
                    state.queue_dirty_meta();
                }
                _ => return Ok(None),
            }
            Ok(Some(LRESULT(0)))
        })();
        if let Some(wake) = state.wake
            && !state.events.borrow().is_empty()
        {
            orbment_ui::wake(HWND(wake as *mut _));
        }
        match result {
            Ok(Some(value)) => {
                drop(state);
                if let Some((menu, cursor)) = deferred_menu {
                    run_deferred_menu(hwnd, menu, cursor);
                }
                value
            }
            Ok(None) => {
                drop(state);
                DefWindowProcW(
                    hwnd,
                    message,
                    wparam,
                    if message == WM_IME_SETCONTEXT {
                        orbment_ui::ime::Imm32::context_flags(lparam)
                    } else {
                        lparam
                    },
                )
            }
            Err(error) => {
                state
                    .events
                    .borrow_mut()
                    .push(Pending::Error(error.to_string()));
                if let Some(wake) = state.wake {
                    orbment_ui::wake(HWND(wake as *mut _));
                }
                LRESULT(0)
            }
        }
    }
}

fn mosaic_mode(value: &str) -> MosaicMode {
    MosaicMode::from_config_key(value).unwrap_or(MosaicMode::Pixel)
}

unsafe extern "system" fn pin_toolbar_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if message == WM_MOUSEACTIVATE {
            return LRESULT(MA_NOACTIVATE as isize);
        }
        if message == WM_ERASEBKGND {
            return LRESULT(1);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PinState>;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        let Ok(mut state) = (*ptr).try_borrow_mut() else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        let result = (|| -> Result<bool> {
            match message {
                WM_MOUSEMOVE | WM_MOUSELEAVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONUP
                    if state.input_suspended() =>
                {
                    return Ok(true);
                }
                WM_PAINT => {
                    let mut paint = PAINTSTRUCT::default();
                    BeginPaint(hwnd, &mut paint);
                    let result = state.draw_toolbar();
                    let _ = EndPaint(hwnd, &paint);
                    result?;
                }
                WM_MOUSEMOVE => {
                    state.track_toolbar(hwnd)?;
                    let point = Point {
                        x: (lparam.0 as u16 as i16) as f64,
                        y: ((lparam.0 >> 16) as u16 as i16) as f64,
                    };
                    if state.edit_bar.is_open() {
                        let hover = state.edit_bar.hit_test(point);
                        if hover != state.edit_bar.hover {
                            state.edit_bar.hover = hover;
                            state.draw_toolbar()?;
                        }
                    } else {
                        let hover = state.toolbar_hit(point);
                        if hover != state.toolbar_hover {
                            state.toolbar_hover = hover;
                            state.draw_toolbar()?;
                        }
                    }
                }
                WM_MOUSELEAVE => {
                    if state.edit_bar.is_open() {
                        if state.edit_bar.hover.take().is_some() {
                            state.draw_toolbar()?;
                        }
                    } else {
                        state.toolbar_hover = None;
                        if state.toolbar_pressed.is_some() || state.pointer_keeps_toolbar() {
                            state.draw_toolbar()?;
                            SetTimer(Some(state.host), 2, 75, None);
                        } else {
                            state.hide_toolbar_outside();
                        }
                    }
                }
                WM_LBUTTONDOWN => {
                    let point = Point {
                        x: (lparam.0 as u16 as i16) as f64,
                        y: ((lparam.0 >> 16) as u16 as i16) as f64,
                    };
                    if state.edit_bar.is_open() {
                        if let Some(hit) = state.edit_bar.hit_test(point) {
                            state.edit_bar.pressed = Some(hit);
                            state.edit_bar.hover = Some(hit);
                            SetCapture(hwnd);
                            state.draw_toolbar()?;
                        }
                    } else if let Some(index) = state.toolbar_hit(point) {
                        state.toolbar_pressed = Some(index);
                        state.toolbar_hover = Some(index);
                        SetCapture(hwnd);
                        state.draw_toolbar()?;
                    }
                }
                WM_CANCELMODE | WM_CAPTURECHANGED => {
                    let had_compact = state.toolbar_pressed.take().is_some();
                    let had_edit = state.edit_bar.pressed.take().is_some();
                    if message == WM_CANCELMODE && GetCapture() == hwnd {
                        let _ = ReleaseCapture();
                    }
                    if (had_compact || had_edit) && IsWindowVisible(hwnd).as_bool() {
                        state.draw_toolbar()?;
                    }
                }
                WM_LBUTTONUP => {
                    if GetCapture() == hwnd {
                        let _ = ReleaseCapture();
                    }
                    let host = state.host;
                    let point = Point {
                        x: (lparam.0 as u16 as i16) as f64,
                        y: ((lparam.0 >> 16) as u16 as i16) as f64,
                    };
                    if state.edit_bar.is_open() {
                        let pressed = state.edit_bar.pressed.take();
                        let hit = state.edit_bar.hit_test(point);
                        if let Some(target) = hit
                            && pressed == Some(target)
                        {
                            state.handle_edit_bar_click(host, target)?;
                        } else if pressed.is_some() && IsWindowVisible(hwnd).as_bool() {
                            state.draw_toolbar()?;
                        }
                        return Ok(true);
                    }
                    let pressed = state.toolbar_pressed.take();
                    let hit = state.toolbar_hit(point);
                    if let Some(index) = hit
                        && pressed == Some(index)
                    {
                        match PIN_ACTIONS[index] {
                            PinToolbarAction::Annotate => {
                                state.enter_edit_bar(host)?;
                            }
                            PinToolbarAction::Privacy => {
                                state.apply_menu_command(host, MENU_PRIVACY_MASK)?;
                                state.draw_toolbar()?;
                            }
                            PinToolbarAction::Topmost => {
                                state.finish_editor(host)?;
                                state.info.topmost = !state.info.topmost;
                                state.styles(host)?;
                                state.draw_toolbar()?;
                                state.queue_dirty_meta();
                            }
                            PinToolbarAction::Collapse => {
                                let collapse = !state.collapsed;
                                state.set_collapsed(host, collapse)?;
                            }
                            PinToolbarAction::Hide => {
                                state.hide_self()?;
                            }
                            PinToolbarAction::Close => {
                                state.queue_close();
                            }
                            action => {
                                state.finish_editor(host)?;
                                let event = match action {
                                    PinToolbarAction::Copy => "vision.copy_image",
                                    PinToolbarAction::Save => "vision.save_image",
                                    PinToolbarAction::Ocr => "vision.pin_select_text",
                                    PinToolbarAction::QuickAsk => "quick_ask.capture",
                                    _ => unreachable!(),
                                };
                                state
                                    .events
                                    .borrow_mut()
                                    .push(Pending::Action(state.info.id.clone(), event.into()));
                                if IsWindowVisible(hwnd).as_bool() {
                                    state.draw_toolbar()?;
                                }
                            }
                        }
                    } else if pressed.is_some() && IsWindowVisible(hwnd).as_bool() {
                        state.draw_toolbar()?;
                    }
                }
                WM_CLOSE => state.queue_close(),
                _ => return Ok(false),
            }
            Ok(true)
        })();
        let handled = match result {
            Ok(value) => value,
            Err(error) => {
                state
                    .events
                    .borrow_mut()
                    .push(Pending::Error(error.to_string()));
                true
            }
        };
        if !state.events.borrow().is_empty()
            && let Some(wake) = state.wake
        {
            orbment_ui::wake(HWND(wake as *mut _));
        }
        drop(state);
        if handled {
            LRESULT(0)
        } else {
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
    }
}

// Native window tests share the desktop foreground window and mouse capture.
#[cfg(test)]
pub(crate) static NATIVE_WINDOW_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    #[test]
    fn penetration_border_matches_pixel_reference() {
        for (width, height) in [(1, 1), (3, 9), (9, 3), (6, 6), (7, 7), (1024, 768)] {
            let mut image = CapturedImage {
                width,
                height,
                pixels: vec![17; (width * height * 4) as usize],
            };
            draw_penetration_border(&mut image);
            for (i, pixel) in image.pixels.as_chunks::<4>().0.iter().enumerate() {
                let (x, y) = (i as u32 % width, i as u32 / width);
                let edge = x < 3 || y < 3 || x + 3 >= width || y + 3 >= height;
                assert_eq!(*pixel, if edge { [0, 130, 255, 255] } else { [17; 4] });
            }
        }
    }
    use super::*;

    #[test]
    fn cascading_pins_avoids_overlap_and_wraps_inside_negative_coordinate_monitor() {
        let monitor = ui_rect(-1920., -100., 1920., 1080.);
        let bounds = ui_rect(-400., 200., 200., 100.);
        let next = cascade_bounds(
            bounds,
            monitor,
            &[Point {
                x: bounds.x,
                y: bounds.y,
            }],
        );
        assert_eq!((next.x, next.y), (-372., 228.));
        let edge = ui_rect(-200., 880., 200., 100.);
        let occupied = [
            Point { x: -200., y: 880. },
            Point {
                x: -1920.,
                y: -100.,
            },
        ];
        let wrapped = cascade_bounds(edge, monitor, &occupied);
        assert!(
            occupied
                .iter()
                .all(|p| (wrapped.x - p.x).hypot(wrapped.y - p.y) >= 16.)
        );
        assert!(wrapped.x >= monitor.x && wrapped.y >= monitor.y);
        assert!(wrapped.x + wrapped.width <= 0. && wrapped.y + wrapped.height <= 980.);
    }

    #[test]
    fn history_roundtrip_preserves_annotations_and_independent_active_pins() -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("orbment-pin-history-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let image = CapturedImage {
            width: 20,
            height: 20,
            pixels: vec![255; 20 * 20 * 4],
        };
        let first = manager.image_pin(image.clone(), Point { x: 30., y: 30. })?;
        let mut scene = Scene::default();
        scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(3., 3., 10., 10.),
            },
            MarkStyle {
                argb: 0xfff5222d,
                fill: true,
                ..Default::default()
            },
        );
        manager.set_scene(&first, scene)?;
        let annotated = manager.image(&first)?;
        assert_ne!(annotated.pixels, image.pixels);
        manager.close(&first)?;
        let history = manager.history()?;
        assert_eq!(history.len(), 1);
        assert!(!history[0].is_active);
        assert!(history[0].closed_at.is_some());
        let persisted = history[0].image_path.clone().unwrap();
        assert!(persisted.exists());
        assert_eq!(manager.image(&first)?.pixels, annotated.pixels);
        assert_eq!(manager.restore_by_id(&first)?, first);
        manager.restore_by_id(&first)?;
        assert_eq!(manager.list().len(), 1);
        let bounds = manager.bounds(&first)?;
        let second = manager.image_pin(
            image,
            Point {
                x: bounds.x,
                y: bounds.y,
            },
        )?;
        let other = manager.bounds(&second)?;
        assert!((other.x - bounds.x).hypot(other.y - bounds.y) >= 16.);
        assert!(manager.history()?.iter().all(|entry| entry.is_active));
        manager.close_all()?;
        assert!(manager.list().is_empty());
        assert!(manager.history()?.iter().all(|entry| !entry.is_active));
        manager.delete_history(&first)?;
        assert!(!persisted.exists());
        assert_eq!(manager.history()?.len(), 1);
        manager.restore_by_id(&second)?;
        manager.delete_history(&second)?;
        assert!(manager.list().is_empty());
        assert!(manager.history()?.is_empty());
        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn pin_toolbar_starts_hidden_double_click_collapses_and_close_destroys_both_windows()
    -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("orbment-pin-close-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let id = manager.image_pin(
            CapturedImage {
                width: 2,
                height: 2,
                pixels: vec![255; 16],
            },
            Point { x: 20., y: 20. },
        )?;
        // Creation may queue OCR. Keep its events separate from the following gestures.
        let initial = manager.poll();
        assert!(initial.iter().all(|event| matches!(event,
            PinEvent::Action { id: target, action } if action == "vision.pin_select_text" && [&id].contains(&target)
        )), "unexpected creation events: {initial:?}");
        let (hwnd, toolbar) = {
            let pin = &manager.pins[&id];
            (pin.hwnd, pin.toolbar)
        };
        assert!(!unsafe { IsWindowVisible(toolbar).as_bool() });
        manager.set_controls(&id, false, false, false, false, 100.)?;
        assert_eq!(
            unsafe { GetWindowLongPtrW(toolbar, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST.0,
            0
        );
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONDBLCLK, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        assert!(unsafe { IsWindow(Some(hwnd)).as_bool() });
        assert!(unsafe { IsWindowVisible(hwnd).as_bool() });
        assert!(manager.pins[&id].state.borrow().collapsed);
        assert_eq!(manager.bounds(&id)?.width, 2.);
        assert_eq!(manager.bounds(&id)?.height, 2.);
        let mut rect = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut rect)? };
        let bar_size = manager.pins[&id].state.borrow().collapsed_bar_size();
        assert_eq!(
            (
                (rect.right - rect.left) as u32,
                (rect.bottom - rect.top) as u32
            ),
            bar_size
        );
        let events = manager.poll();
        assert!(events.is_empty(), "unexpected pin events: {events:?}");
        assert_eq!(manager.list().len(), 1);
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONDBLCLK, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        assert!(!manager.pins[&id].state.borrow().collapsed);
        unsafe { GetWindowRect(hwnd, &mut rect)? };
        assert_eq!((rect.right - rect.left, rect.bottom - rect.top), (2, 2));
        unsafe {
            SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        assert!(!unsafe { IsWindowVisible(hwnd).as_bool() });
        let events = manager.poll();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, PinEvent::Closed(closed) if closed == &id))
        );
        assert!(manager.list().is_empty());
        assert!(!unsafe { IsWindow(Some(hwnd)).as_bool() });
        assert!(!unsafe { IsWindow(Some(toolbar)).as_bool() });
        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn collapsed_title_is_desensitized_elided_and_toolbar_bridge_prevents_gap_flicker() -> Result<()>
    {
        let secret_info = PinInfo {
            id: "pin-secret".into(),
            kind: "text".into(),
            group: "default".into(),
            title: "sk-secret-token-9999 密码123456".into(),
            bounds: ui_rect(0., 0., 200., 120.),
            scale_pct: 100.,
            opacity_pct: 100.,
            topmost: true,
            locked: false,
            penetrate: false,
            thumbnail: false,
            visible: true,
        };
        let title = collapsed_bar_title(&secret_info, 480, 140);
        assert_eq!(title, "文本贴图");
        assert!(!title.contains("sk-secret"));
        assert!(!title.contains("123456"));
        assert!(!title.contains("密码"));

        let (elided, pixmap) =
            elide_ui_text("图片贴图 · 3840×2160 超长标题测试", 14.0, THEME_TEXT, 72)?;
        assert!(elided.ends_with('…'));
        assert!(pixmap.width() <= 72);

        let host = ui_rect(100., 100., 200., 150.);
        let panel_below = ui_rect(104., 258., 372., 48.);
        assert!(cursor_in_toolbar_bridge(
            Point { x: 180., y: 254. },
            host,
            panel_below,
            false
        ));
        assert!(!cursor_in_toolbar_bridge(
            Point { x: 180., y: 312. },
            host,
            panel_below,
            false
        ));
        let panel_above = ui_rect(104., 44., 372., 48.);
        assert!(cursor_in_toolbar_bridge(
            Point { x: 200., y: 96. },
            host,
            panel_above,
            true
        ));
        assert!(!cursor_in_toolbar_bridge(
            Point { x: 200., y: 30. },
            host,
            panel_above,
            true
        ));
        Ok(())
    }

    #[test]
    fn collapse_expand_follows_drag_preserves_state_and_respects_annotation_conflicts() -> Result<()>
    {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("orbment-pin-collapse-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let id = manager.image_pin(
            CapturedImage {
                width: 240,
                height: 160,
                pixels: vec![220; 240 * 160 * 4],
            },
            Point { x: 80., y: 90. },
        )?;
        let hwnd = manager.pins[&id].hwnd;
        let toolbar = manager.pins[&id].toolbar;
        let mut scene = Scene::default();
        scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(80., 50., 80., 60.),
            },
            MarkStyle {
                argb: 0xff186a5b,
                fill: true,
                ..Default::default()
            },
        );
        manager.set_scene(&id, scene)?;
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.info.scale_pct = 75.;
            state.info.opacity_pct = 68.;
            state.draw(hwnd)?;
        }
        let expected_image = manager.image(&id)?;
        let expected_bounds = manager.bounds(&id)?;
        assert_eq!(
            (expected_bounds.width, expected_bounds.height),
            (180., 120.)
        );

        // Active annotation tool prevents accidental collapse on double-click.
        manager.begin_annotation(&id)?;
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONDBLCLK, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        assert!(!manager.pins[&id].state.borrow().collapsed);

        // Clicking directly on an existing mark also counts as an annotation conflict.
        manager.pins[&id].state.borrow_mut().tool.clear();
        let on_mark = u32::from(90i16 as u16) | (u32::from(60i16 as u16) << 16);
        unsafe {
            SendMessageW(
                hwnd,
                WM_LBUTTONDBLCLK,
                Some(WPARAM(0)),
                Some(LPARAM(on_mark as isize)),
            );
        }
        assert!(!manager.pins[&id].state.borrow().collapsed);

        // Double-clicking an empty spot collapses without polluting real bounds.
        let empty = u32::from(4i16 as u16) | (u32::from(4i16 as u16) << 16);
        unsafe {
            SendMessageW(
                hwnd,
                WM_LBUTTONDBLCLK,
                Some(WPARAM(0)),
                Some(LPARAM(empty as isize)),
            );
        }
        assert!(manager.pins[&id].state.borrow().collapsed);
        assert_eq!(manager.bounds(&id)?, expected_bounds);

        // Moving while collapsed updates position and keeps expanded geometry intact.
        manager.pins[&id]
            .state
            .borrow_mut()
            .handle_key(PinKeyAction::Move(Point { x: 42., y: 28. }))?;
        let moved_bounds = manager.bounds(&id)?;
        assert_eq!(moved_bounds.x, expected_bounds.x + 42.);
        assert_eq!(moved_bounds.y, expected_bounds.y + 28.);
        assert_eq!((moved_bounds.width, moved_bounds.height), (180., 120.));

        // Double-clicking collapsed bar restores expanded size at the moved position.
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONDBLCLK, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        let mut rect = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut rect)? };
        assert_eq!(
            (
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
            ),
            (moved_bounds.x as i32, moved_bounds.y as i32, 180, 120)
        );
        {
            let state = manager.pins[&id].state.borrow();
            assert!(!state.collapsed);
            assert_eq!(state.info.scale_pct, 75.);
            assert_eq!(state.info.opacity_pct, 68.);
            assert_eq!(state.scene.marks().len(), 1);
        }
        assert_eq!(manager.image(&id)?.pixels, expected_image.pixels);

        // Thumbnail mode survives collapse/expand via toolbar button press+release.
        manager.set_controls(&id, true, false, false, true, 68.)?;
        let thumb_bounds = manager.bounds(&id)?;
        let collapse_index = PIN_ACTIONS
            .iter()
            .position(|a| *a == PinToolbarAction::Collapse)
            .unwrap();
        let click_point = |manager: &PinManager| {
            let cell = manager.pins[&id]
                .state
                .borrow()
                .toolbar_cell(collapse_index);
            u32::from((cell.x + cell.width / 2.) as i16 as u16)
                | (u32::from((cell.y + cell.height / 2.) as i16 as u16) << 16)
        };
        let packed = click_point(&manager);
        // Unmatched LBUTTONUP without press must not toggle.
        unsafe {
            let _ = ShowWindow(toolbar, SW_SHOWNOACTIVATE);
            SendMessageW(
                toolbar,
                WM_LBUTTONUP,
                Some(WPARAM(0)),
                Some(LPARAM(packed as isize)),
            );
        }
        assert!(!manager.pins[&id].state.borrow().collapsed);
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
        assert!(manager.pins[&id].state.borrow().collapsed);
        assert!(manager.pins[&id].state.borrow().info.thumbnail);
        assert_eq!(manager.bounds(&id)?, thumb_bounds);
        let packed = click_point(&manager);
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
        assert!(!manager.pins[&id].state.borrow().collapsed);
        assert!(manager.pins[&id].state.borrow().info.thumbnail);
        unsafe { GetWindowRect(hwnd, &mut rect)? };
        assert_eq!(
            (rect.right - rect.left, rect.bottom - rect.top),
            (thumb_bounds.width as i32, thumb_bounds.height as i32)
        );
        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn hide_and_set_visible_restore_single_pin_preserving_topmost_without_affecting_others()
    -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory =
            std::env::temp_dir().join(format!("orbment-pin-hide-{:?}", unsafe { CoCreateGuid()? }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let image = CapturedImage {
            width: 80,
            height: 60,
            pixels: vec![240; 80 * 60 * 4],
        };
        let first = manager.image_pin(image.clone(), Point { x: 40., y: 40. })?;
        let second = manager.image_pin(image, Point { x: 160., y: 40. })?;
        // Creation may queue OCR. Keep its events separate from the following gestures.
        let initial = manager.poll();
        assert!(initial.iter().all(|event| matches!(event,
            PinEvent::Action { id: target, action } if action == "vision.pin_select_text" && [&first, &second].contains(&target)
        )), "unexpected creation events: {initial:?}");
        manager.set_controls(&first, false, false, false, false, 100.)?;
        manager.set_controls(&second, true, false, false, false, 100.)?;
        let (first_hwnd, first_toolbar) = (manager.pins[&first].hwnd, manager.pins[&first].toolbar);
        let (second_hwnd, second_toolbar) =
            (manager.pins[&second].hwnd, manager.pins[&second].toolbar);
        let visible = |hwnd| unsafe { IsWindowVisible(hwnd).as_bool() };
        let is_topmost =
            |hwnd| unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 };

        // Hide first pin via hover toolbar Hide button without closing or affecting second pin.
        let hide_index = PIN_ACTIONS
            .iter()
            .position(|a| *a == PinToolbarAction::Hide)
            .unwrap();
        let cell = manager.pins[&first].state.borrow().toolbar_cell(hide_index);
        let packed = u32::from((cell.x + cell.width / 2.) as i16 as u16)
            | (u32::from((cell.y + cell.height / 2.) as i16 as u16) << 16);
        unsafe {
            let _ = ShowWindow(first_toolbar, SW_SHOWNOACTIVATE);
            assert_eq!(
                SendMessageW(
                    first_toolbar,
                    WM_MOUSEACTIVATE,
                    Some(WPARAM(0)),
                    Some(LPARAM(0))
                ),
                LRESULT(MA_NOACTIVATE as isize)
            );
            SendMessageW(
                first_toolbar,
                WM_LBUTTONDOWN,
                Some(WPARAM(0)),
                Some(LPARAM(packed as isize)),
            );
            SendMessageW(
                first_toolbar,
                WM_LBUTTONUP,
                Some(WPARAM(0)),
                Some(LPARAM(packed as isize)),
            );
        }
        assert!(!manager.pins[&first].state.borrow().info.visible);
        assert!(!visible(first_hwnd) && !visible(first_toolbar));
        assert!(unsafe { IsWindow(Some(first_hwnd)).as_bool() });
        assert!(unsafe { IsWindow(Some(first_toolbar)).as_bool() });
        assert!(manager.pins[&second].state.borrow().info.visible && visible(second_hwnd));
        let events = manager.poll();
        assert!(events.is_empty(), "unexpected pin events: {events:?}");
        assert_eq!(manager.list().len(), 2);

        // Hide second pin via set_visible too, then restore only first pin.
        manager.set_visible(&second, false)?;
        assert!(!manager.pins[&second].state.borrow().info.visible);
        assert!(!visible(second_hwnd) && !visible(second_toolbar));

        manager.set_visible(&first, true)?;
        assert!(manager.pins[&first].state.borrow().info.visible);
        assert!(visible(first_hwnd) && !visible(first_toolbar));
        assert!(!manager.pins[&first].state.borrow().info.topmost);
        assert!(!is_topmost(first_hwnd));
        assert!(!manager.pins[&second].state.borrow().info.visible && !visible(second_hwnd));

        // Restore second pin and verify its topmost=true is preserved.
        manager.set_visible(&second, true)?;
        assert!(manager.pins[&second].state.borrow().info.visible);
        assert!(visible(second_hwnd) && !visible(second_toolbar));
        assert!(manager.pins[&second].state.borrow().info.topmost);
        assert!(is_topmost(second_hwnd));
        assert!(manager.set_visible("missing-pin", true).is_err());

        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn pin_mosaic_modes_map_all_config_strings_and_keep_independent_strengths() {
        for (key, expected) in [
            ("Pixel", MosaicMode::Pixel),
            ("Blur", MosaicMode::Gaussian),
            ("Solid", MosaicMode::Solid),
            ("Stripe", MosaicMode::Stripe),
            ("Dot", MosaicMode::Dot),
            ("Grid", MosaicMode::Grid),
            ("Sticker", MosaicMode::Sticker),
            ("LegacyUnknown", MosaicMode::Pixel),
        ] {
            assert_eq!(mosaic_mode(key), expected);
        }

        let mut cfg = orbment_core::config::VisionMosaicConfig {
            mode: "Blur".into(),
            strength: 15.7,
        };
        let mut settings = MosaicSettings::from_config(&cfg);
        assert_eq!(settings.mode, MosaicMode::Gaussian);
        assert!((settings.strength() - 15.7).abs() < 1e-4);
        assert!(settings.step(1));
        let blur_after = settings.strength();
        settings.mode = MosaicMode::Pixel;
        assert_eq!(settings.strength(), 16.0);
        assert!(settings.step(-1));
        assert_eq!(settings.strength(), 12.0);
        settings.mode = MosaicMode::Gaussian;
        assert_eq!(settings.strength(), blur_after);
        cfg.mode = "Sticker".into();
        cfg.strength = 22.0;
        settings.apply_config(&cfg);
        assert_eq!(settings.mode, MosaicMode::Sticker);
        assert_eq!(settings.strength(), 22.0);
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use orbment_core::ocr::{OcrBoundingBox, OcrLine, OcrWord};

    fn annotation_pin() -> Result<(PathBuf, PinManager, String)> {
        let directory =
            std::env::temp_dir().join(format!("orbment-pin-edit-{:?}", unsafe { CoCreateGuid()? }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let id = manager.image_pin(
            CapturedImage {
                width: 256,
                height: 192,
                pixels: vec![255; 256 * 192 * 4],
            },
            Point { x: 40., y: 40. },
        )?;
        manager.pins[&id].state.borrow_mut().info.scale_pct = 100.;
        Ok((directory, manager, id))
    }

    fn assert_pin_menu(menu: HMENU, selected: bool) {
        fn commands(menu: HMENU, leaves: &mut Vec<u32>) -> Vec<u32> {
            let mut level = Vec::new();
            unsafe {
                let count = GetMenuItemCount(Some(menu));
                assert!(count > 0);
                for index in 0..count {
                    let id = GetMenuItemID(menu, index);
                    let child = GetSubMenu(menu, index);
                    if child.is_invalid() {
                        // For submenus the high byte is a count, not separator flags.
                        if GetMenuState(menu, index as u32, MF_BYPOSITION) & MF_SEPARATOR.0 != 0 {
                            continue;
                        }
                        leaves.push(id);
                    } else {
                        commands(child, leaves);
                    }
                    level.push(id);
                }
            }
            level
        }
        let mut leaves = Vec::new();
        let top = commands(menu, &mut leaves);
        let sub = u32::MAX;
        assert_eq!(
            top,
            [
                if selected { 1 } else { 24 },
                25,
                MENU_ADD_TO_COLLAGE as u32,
                MENU_PRIVACY_MASK as u32,
                sub,
                sub,
                sub,
                sub,
                17,
                10
            ]
        );
        let mut expected = Vec::new();
        if selected {
            expected.extend(1..=3);
        }
        for ids in [
            10..=17,
            20..=27,
            30..=35,
            40..=47,
            49..=53,
            60..=66,
            70..=78,
        ] {
            expected.extend(ids);
        }
        leaves.sort_unstable();
        assert_eq!(
            leaves, expected,
            "every action, including mosaic choices, should be reachable once"
        );
    }

    #[test]
    fn pin_mask_button_and_resize_survive_zoom_rotation_and_undo() -> Result<()> {
        let _lock = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let (dir, manager, id) = annotation_pin()?;
        let pin = &manager.pins[&id];
        let hwnd = pin.hwnd;
        let bounds = ui_rect(40., 50., 80., 40.);
        {
            let mut s = pin.state.borrow_mut();
            let snap = s.current_privacy_snapshot().unwrap();
            let job = s
                .privacy
                .begin_synthetic(snap, (256, 192), Point::default())
                .unwrap();
            s.privacy.push_synthetic_result(
                job,
                Ok(vec![
                    crate::PrivacyMaskRegion {
                        bounds,
                        avatar: false,
                    },
                    crate::PrivacyMaskRegion {
                        bounds: ui_rect(190., 30., 40., 40.),
                        avatar: true,
                    },
                ]),
            );
            s.handle_privacy_ready(hwnd)?;
            s.privacy.clear_transient_notice();
        }
        let press = |p| mark_pointer(hwnd, WM_LBUTTONDOWN, p);
        let release = |p| mark_pointer(hwnd, WM_LBUTTONUP, p);
        let center = Point { x: 80., y: 70. };
        press(center);
        release(center);
        let east = Point { x: 120., y: 70. };
        press(east);
        release(Point { x: 145., y: 77. });
        assert_eq!(
            pin.state.borrow().scene.marks()[0].bounds(),
            ui_rect(40., 50., 105., 40.)
        );
        press(Point { x: 92., y: 90. });
        release(Point { x: 104., y: 125. });
        let close = {
            let mut s = pin.state.borrow_mut();
            assert_eq!(s.scene.marks()[0].bounds(), ui_rect(40., 50., 105., 75.));
            assert_eq!(s.tool, "privacy");
            s.info.scale_pct = 150.;
            s.transform.change(TransformAction::RotateRight);
            s.draw(hwnd)?;
            let badge = s.mask_close().unwrap();
            assert!(s.mask_close_hit(s.source_point(badge.0)));
            let clean = s.full_resolution_image()?;
            let xy = Point {
                x: badge.0.x / 1.5,
                y: badge.0.y / 1.5,
            };
            let index = 4 * (xy.y as usize * clean.width as usize + xy.x as usize);
            assert_eq!(&clean.pixels[index..index + 4], &[255; 4]);
            badge.0
        };
        press(close);
        release(close);
        {
            let mut s = pin.state.borrow_mut();
            assert_eq!(s.scene.marks().len(), 1);
            assert_eq!(s.scene.marks()[0].bounds(), ui_rect(190., 30., 40., 40.));
            assert!(s.mask_close().is_none());
            assert_eq!(s.tool, "privacy");
            assert!(s.scene.undo());
            assert_eq!(s.scene.marks().len(), 2);
            assert_eq!(s.scene.marks()[0].bounds(), ui_rect(40., 50., 105., 75.));
        }
        drop(manager);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn pin_touchup_click_drag_escape_and_undo() -> Result<()> {
        let _lock = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let (dir, manager, id) = annotation_pin()?;
        let hwnd = manager.pins[&id].hwnd;
        {
            let mut s = manager.pins[&id].state.borrow_mut();
            let snap = s.current_privacy_snapshot().unwrap();
            let job = s
                .privacy
                .begin_synthetic(snap, (256, 192), Point::default())
                .unwrap();
            s.privacy.push_synthetic_result(job, Ok(vec![]));
            s.handle_privacy_ready(hwnd)?;
            assert_eq!(s.tool, "privacy");
            s.privacy.touch.targets = vec![
                crate::PrivacyMaskRegion {
                    bounds: ui_rect(15., 25., 24., 24.),
                    avatar: true,
                },
                crate::PrivacyMaskRegion {
                    bounds: ui_rect(46., 25., 84., 24.),
                    avatar: false,
                },
            ];
            s.mark_points = vec![Point { x: 21., y: 32. }];
            s.commit_mark(hwnd)?;
            assert_eq!(s.scene.marks().len(), 1);
            assert_eq!(s.scene.marks()[0].bounds(), ui_rect(15., 25., 24., 24.));
            s.mark_points = vec![Point { x: 165., y: 88. }, Point { x: 120., y: 56. }];
            s.commit_mark(hwnd)?;
            assert_eq!(s.scene.marks().len(), 2);
            let exported = s.full_resolution_image()?;
            let revision = s.image_revision;
            s.apply_menu_command(hwnd, MENU_PRIVACY_MASK)?;
            assert!(s.scene.preview_unmasked());
            assert_eq!(s.privacy_notice(), Some(PrivacyNotice::Preview));
            let (_, base) = s.prepare_base_image()?;
            assert_eq!(base.pixels, s.image.pixels);
            assert_ne!(base.pixels, exported.pixels);
            assert_eq!(s.full_resolution_image()?.pixels, exported.pixels);
            assert_eq!(s.ocr_image()?.pixels, exported.pixels);
            s.apply_menu_command(hwnd, MENU_PRIVACY_MASK)?;
            assert!(!s.scene.preview_unmasked());
            assert_eq!(s.image_revision, revision);
            assert_eq!(s.scene.marks().len(), 2);
            s.toggle_privacy(hwnd)?;
            s.handle_key(PinKeyAction::Close)?;
            assert!(!s.scene.preview_unmasked() && !s.closing);
            assert!(s.scene.undo());
            assert_eq!(s.scene.marks().len(), 1);
            s.handle_key(PinKeyAction::Close)?;
            assert!(!s.closing && s.tool.is_empty() && s.privacy.touch.targets.is_empty());
        }
        drop(manager);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn pin_word_double_click_and_drag_select_without_a_modal_menu() -> Result<()> {
        let _guard = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let (dir, mut manager, id) = annotation_pin()?;
        let hwnd = manager.pins[&id].hwnd;
        let bounds = OcrBoundingBox {
            x: 60.,
            y: 24.,
            width: 80.,
            height: 20.,
        };
        let seed = OcrResult {
            text: "Synthetic".into(),
            lines: vec![OcrLine {
                text: "Synthetic".into(),
                bounding_box: bounds,
                words: vec![OcrWord {
                    text: "Synthetic".into(),
                    bounding_box: bounds,
                }],
            }],
        };
        let rev = manager.visible_scene_revision(&id)?;
        manager.set_ocr_for_scene(&id, seed, rev)?;
        let send = |message, x: usize, y: usize| unsafe {
            SendMessageW(
                hwnd,
                message,
                Some(WPARAM(0)),
                Some(LPARAM((x | (y << 16)) as isize)),
            )
        };
        assert!(!manager.pins[&id].state.borrow().text_popup);
        send(WM_LBUTTONDOWN, 65, 36);
        send(WM_LBUTTONUP, 65, 36);
        send(WM_LBUTTONDBLCLK, 65, 36);
        send(WM_LBUTTONUP, 65, 36);
        {
            let mut s = manager.pins[&id].state.borrow_mut();
            assert!(!s.collapsed && !s.menu_open);
            assert_eq!(
                s.text_selection().map(PinTextSelection::selected_text),
                Some("Synthetic")
            );
            assert_eq!(s.native_words.as_ref().map(|(revision, _)| *revision), rev);
            let (menu, _) = s.build_menu(hwnd, false)?.expect("right-click menu");
            unsafe {
                assert_pin_menu(menu, true);
                DestroyMenu(menu)?;
            }
            s.menu_open = false;
            s.handle_key(PinKeyAction::Close)?;
            assert!(s.text_selection().is_none() && !s.closing);
        }
        send(WM_LBUTTONDOWN, 65, 36);
        send(WM_MOUSEMOVE, 95, 36);
        send(WM_LBUTTONUP, 95, 36);
        {
            let s = manager.pins[&id].state.borrow();
            assert!(!s.menu_open);
            let selected = s.text_selection().unwrap().selected_text();
            assert!(!selected.is_empty() && selected.len() < 9);
        }
        send(WM_LBUTTONDOWN, 180, 100);
        send(WM_LBUTTONUP, 180, 100);
        send(WM_LBUTTONDBLCLK, 180, 100);
        assert!(manager.pins[&id].state.borrow().collapsed);
        drop(manager);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn pin_privacy_mask_preserves_original_coords_transforms_single_undo_and_clears_ocr_cache()
    -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let (directory, mut manager, id) = annotation_pin()?;
        let hwnd = manager.pins[&id].hwnd;

        // Context menu exposes 隐私遮挡 while keeping manual auto_mosaic intact.
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            let (menu, _) = state.build_menu(hwnd, false)?.unwrap();
            let mut label = [0u16; 64];
            let len = unsafe {
                GetMenuStringW(
                    menu,
                    MENU_PRIVACY_MASK as u32,
                    Some(&mut label),
                    MF_BYCOMMAND,
                )
            };
            assert!(len > 0);
            assert_eq!(String::from_utf16_lossy(&label[..len as usize]), "隐私遮挡");
            assert_pin_menu(menu, false);
            let mut auto_label = [0u16; 64];
            let auto_len = unsafe {
                // The first submenu contains annotation tools. Top-level commands
                // and separators can move its absolute index.
                let marks = (0..GetMenuItemCount(Some(menu)))
                    .map(|index| GetSubMenu(menu, index))
                    .find(|submenu| !submenu.is_invalid())
                    .expect("annotation submenu");
                GetMenuStringW(marks, 49, Some(&mut auto_label), MF_BYCOMMAND)
            };
            assert!(auto_len > 0);
            unsafe {
                let _ = DestroyMenu(menu);
            }
            state.menu_open = false;
        }

        // Apply rotation, flip, grayscale, and a cached OCR text selection with sensitive text.
        let initial_revision = manager.image_revision(&id)?;
        let ocr_seed = OcrResult {
            text: "Alice".into(),
            lines: vec![OcrLine {
                text: "Alice".into(),
                bounding_box: OcrBoundingBox {
                    x: 60.0,
                    y: 24.0,
                    width: 80.0,
                    height: 20.0,
                },
                words: vec![OcrWord {
                    text: "Alice".into(),
                    bounding_box: OcrBoundingBox {
                        x: 60.0,
                        y: 24.0,
                        width: 80.0,
                        height: 20.0,
                    },
                }],
            }],
        };
        manager.set_ocr(&id, ocr_seed.clone())?;
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.change_transform(TransformAction::RotateRight)?;
            state.change_transform(TransformAction::FlipHorizontal)?;
            state.change_transform(TransformAction::Grayscale)?;
            let snapshot = state.current_privacy_snapshot().unwrap();
            let size = (state.image.width, state.image.height);
            let job_id = state
                .privacy
                .begin_synthetic(snapshot, size, Point::default())
                .unwrap();
            // Duplicate trigger for unchanged state is ignored.
            assert!(
                state
                    .privacy
                    .begin_synthetic(snapshot, size, Point::default())
                    .is_none()
            );
            assert_eq!(state.privacy_notice(), Some(PrivacyNotice::Detecting));
            state.draw(hwnd)?;
            let mut display_frame = state.full_resolution_image()?;
            state.paint_privacy_notice(&mut display_frame, PrivacyNotice::Detecting)?;
            assert!(display_frame.pixels.iter().any(|&channel| channel != 255));
            // Notice overlays only the presented frame, never the exported or OCR image.
            let exported = state.full_resolution_image()?;
            assert!(exported.pixels.iter().all(|&channel| channel == 255));
            let ocr_img = state
                .scene
                .render_preview(&state.image, state.editor.as_ref())?;
            assert!(ocr_img.pixels.iter().all(|&channel| channel == 255));
            state.privacy.push_synthetic_result(
                job_id,
                Ok(vec![
                    crate::PrivacyMaskRegion {
                        bounds: ui_rect(12., 16., 36., 36.),
                        avatar: true,
                    },
                    crate::PrivacyMaskRegion {
                        bounds: ui_rect(60., 24., 80., 20.),
                        avatar: false,
                    },
                ]),
            );
        }
        unsafe {
            SendMessageW(
                hwnd,
                PRIVACY_READY_MESSAGE,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
        }

        // Verify original-coordinate marks, cleared OCR cache, bumped revision, transform hit-test,
        // independent editing, and single-step batch undo.
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            assert_eq!(state.privacy_notice(), Some(PrivacyNotice::TouchUp));
            assert!(state.ocr.is_none());
            assert_ne!(state.image_revision, initial_revision);
            assert_eq!(state.scene.marks().len(), 2);
            assert!(matches!(
                state.scene.marks()[0].kind,
                MarkKind::Mosaic {
                    bounds,
                    mode: MosaicMode::Sticker,
                    ..
                } if bounds == ui_rect(12., 16., 36., 36.)
            ));
            assert!(matches!(
                state.scene.marks()[1].kind,
                MarkKind::Mosaic {
                    bounds,
                    mode: MosaicMode::Stripe,
                    ..
                } if bounds == ui_rect(60., 24., 80., 20.)
            ));
            // Display coordinates map back to original image coordinates under active transform.
            let display_avatar = state.transform.map_point(
                Point { x: 30., y: 34. },
                state.image.width as f64,
                state.image.height as f64,
            );
            let mapped = state.source_point(display_avatar);
            assert_eq!(
                state.scene.select(mapped, 4.0),
                Some(state.scene.marks()[0].id)
            );
            state.scene.delete_selected();
            assert_eq!(state.scene.marks().len(), 1);
            assert!(state.scene.undo());
            assert_eq!(state.scene.marks().len(), 2);
            // Single undo removes the whole privacy batch.
            assert!(state.scene.undo());
            assert!(state.scene.marks().is_empty());
        }

        // Empty result preserves existing OCR cache, shows Empty notice, and clears on timer.
        manager.set_ocr(&id, ocr_seed)?;
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            let snapshot = state.current_privacy_snapshot().unwrap();
            let size = (state.image.width, state.image.height);
            let empty_id = state
                .privacy
                .begin_synthetic(snapshot, size, Point::default())
                .unwrap();
            state
                .privacy
                .push_synthetic_result(empty_id, Ok(Vec::new()));
        }
        unsafe {
            SendMessageW(
                hwnd,
                PRIVACY_READY_MESSAGE,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
        }
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.ocr.is_some());
            assert_eq!(state.privacy_notice(), Some(PrivacyNotice::Empty));
        }
        unsafe {
            SendMessageW(
                hwnd,
                WM_TIMER,
                Some(WPARAM(PRIVACY_NOTICE_TIMER_ID)),
                Some(LPARAM(0)),
            );
        }
        assert_eq!(manager.pins[&id].state.borrow().privacy_notice(), None);

        // Existing manual auto_mosaic keeps working, and image replacement rejects stale privacy.
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.add_auto_mosaic(ui_rect(0., 0., 256., 192.));
            assert_eq!(state.scene.marks().len(), 1);
            assert!(matches!(
                state.scene.marks()[0].kind,
                MarkKind::AutoMosaic { .. }
            ));

            let snapshot = state.current_privacy_snapshot().unwrap();
            let size = (state.image.width, state.image.height);
            let stale_id = state
                .privacy
                .begin_synthetic(snapshot, size, Point::default())
                .unwrap();
            state.replace_image(CapturedImage {
                width: 128,
                height: 96,
                pixels: vec![128; 128 * 96 * 4],
            });
            state.privacy.push_synthetic_result(
                stale_id,
                Ok(vec![crate::PrivacyMaskRegion {
                    bounds: ui_rect(10., 10., 40., 40.),
                    avatar: true,
                }]),
            );
        }
        unsafe {
            SendMessageW(
                hwnd,
                PRIVACY_READY_MESSAGE,
                Some(WPARAM(0)),
                Some(LPARAM(0)),
            );
        }
        assert!(manager.pins[&id].state.borrow().scene.marks().is_empty());

        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn failed_close_keeps_annotations_and_windows_available_for_retry() -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        for fail_image_write in [true, false] {
            let (directory, mut manager, id) = annotation_pin()?;
            let (hwnd, toolbar, mark) = {
                let pin = &manager.pins[&id];
                let mut state = pin.state.borrow_mut();
                let mark = state.scene.add(
                    MarkKind::Rectangle {
                        bounds: ui_rect(20., 20., 60., 40.),
                    },
                    MarkStyle {
                        fill: true,
                        ..Default::default()
                    },
                );
                (
                    pin.hwnd,
                    pin.toolbar,
                    state.scene.mark(mark).unwrap().clone(),
                )
            };
            let annotated = manager.image(&id)?.pixels;
            let temporary = directory.join(format!("media/pins/{id}.tmp"));
            if fail_image_write {
                std::fs::create_dir(&temporary)?;
            } else {
                manager.db.execute_batch(
                    "CREATE TRIGGER reject_pin_close BEFORE UPDATE OF is_active_pin ON pin_records
                     WHEN NEW.is_active_pin=0
                     BEGIN SELECT RAISE(ABORT, 'history write failed'); END;",
                )?;
            }
            unsafe {
                SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0)));
            }
            assert!(!unsafe { IsWindowVisible(hwnd).as_bool() });
            let events = manager.poll();
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, PinEvent::Error(_)))
            );
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, PinEvent::Closed(_)))
            );
            let pin = &manager.pins[&id];
            assert_eq!(pin.hwnd, hwnd);
            assert!(unsafe { IsWindow(Some(hwnd)).as_bool() });
            assert!(unsafe { IsWindow(Some(toolbar)).as_bool() });
            assert!(unsafe { IsWindowVisible(hwnd).as_bool() });
            {
                let state = pin.state.borrow();
                assert!(!state.closing);
                assert!(state.info.visible);
                assert_eq!(state.scene.marks(), std::slice::from_ref(&mark));
            }
            assert_eq!(manager.image(&id)?.pixels, annotated);
            assert!(manager.history()?.iter().all(|entry| entry.is_active));
            if fail_image_write {
                std::fs::remove_dir(&temporary)?;
            } else {
                manager.db.execute_batch("DROP TRIGGER reject_pin_close")?;
            }
            unsafe {
                SendMessageW(hwnd, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0)));
            }
            let events = manager.poll();
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, PinEvent::Error(_)))
            );
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, PinEvent::Closed(closed) if closed == &id))
            );
            assert!(manager.list().is_empty());
            assert!(!unsafe { IsWindow(Some(hwnd)).as_bool() });
            assert!(!unsafe { IsWindow(Some(toolbar)).as_bool() });
            assert!(manager.history()?.iter().all(|entry| !entry.is_active));
            assert_eq!(manager.image(&id)?.pixels, annotated);
            manager.restore_by_id(&id)?;
            assert_eq!(
                manager.pins[&id].state.borrow().scene.marks(),
                std::slice::from_ref(&mark)
            );
            drop(manager);
            std::fs::remove_dir_all(directory)?;
        }
        Ok(())
    }

    fn mark_pointer(hwnd: HWND, message: u32, point: Point) {
        let packed = u32::from(point.x as i16 as u16) | (u32::from(point.y as i16 as u16) << 16);
        unsafe {
            // Synthetic pointer messages must not inherit modifiers from the live desktop.
            let mut keyboard = [0; 256];
            GetKeyboardState(&mut keyboard).unwrap();
            SetKeyboardState(&[0; 256]).unwrap();
            SendMessageW(
                hwnd,
                message,
                Some(WPARAM(0)),
                Some(LPARAM(packed as isize)),
            );
            SetKeyboardState(&keyboard).unwrap();
            let state = &*(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<PinState>);
            let state = state.borrow();
            let events = state.events.borrow();
            let errors: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    Pending::Error(error) => Some(error),
                    _ => None,
                })
                .collect();
            assert!(
                errors.is_empty(),
                "pointer message {message:#x}: {errors:?}"
            );
        }
    }

    #[test]
    fn selected_handles_preempt_drawing_and_overlap_with_one_resize_undo() -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let (directory, manager, id) = annotation_pin()?;
        let pin = &manager.pins[&id];
        let (mark_id, original) = {
            let mut state = pin.state.borrow_mut();
            let mark_id = state.scene.add(
                MarkKind::Rectangle {
                    bounds: ui_rect(40., 40., 80., 60.),
                },
                MarkStyle {
                    argb: 0xffcc2244,
                    width: 5.,
                    ..Default::default()
                },
            );
            state.scene.add(
                MarkKind::Rectangle {
                    bounds: ui_rect(30., 30., 20., 20.),
                },
                MarkStyle {
                    fill: true,
                    ..Default::default()
                },
            );
            assert_eq!(
                state.scene.select(Point { x: 120., y: 70. }, 8.),
                Some(mark_id)
            );
            state.tool = "pen".into();
            (mark_id, state.scene.mark(mark_id).unwrap().clone())
        };
        let press = Point { x: 36., y: 40. };
        mark_pointer(pin.hwnd, WM_LBUTTONDOWN, press);
        mark_pointer(pin.hwnd, WM_LBUTTONUP, press);
        {
            let state = pin.state.borrow();
            assert_eq!(state.scene.selected(), Some(mark_id));
            assert_eq!(state.scene.mark(mark_id), Some(&original));
            assert!(state.mark_points.is_empty() && state.edit_drag.is_none());
            assert_eq!(state.mark_style(), original.style);
        }
        mark_pointer(pin.hwnd, WM_LBUTTONDOWN, press);
        mark_pointer(pin.hwnd, WM_MOUSEMOVE, Point { x: 140., y: 130. });
        mark_pointer(pin.hwnd, WM_MOUSEMOVE, Point { x: 30., y: 30. });
        mark_pointer(pin.hwnd, WM_LBUTTONUP, Point { x: 20., y: 20. });
        {
            let mut state = pin.state.borrow_mut();
            assert_eq!(state.scene.marks().len(), 2);
            assert_eq!(
                state.scene.mark(mark_id).unwrap().bounds(),
                ui_rect(24., 20., 96., 80.)
            );
            assert!(state.scene.undo());
            assert_eq!(state.scene.mark(mark_id), Some(&original));
            assert!(state.scene.undo());
            assert_eq!(state.scene.marks(), &[original]);
            state.tool = "pen".into();
        }
        let edge = Point { x: 40., y: 70. };
        mark_pointer(pin.hwnd, WM_LBUTTONDOWN, edge);
        mark_pointer(pin.hwnd, WM_LBUTTONUP, edge);
        {
            let state = pin.state.borrow();
            assert_eq!(state.scene.selected(), Some(mark_id));
            assert_eq!(state.scene.marks().len(), 1);
            assert!(state.mark_points.is_empty());
        }
        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn mark_translation_cancellation_deletion_and_eraser_keep_distinct_gestures() -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let (directory, manager, id) = annotation_pin()?;
        let pin = &manager.pins[&id];
        let original = {
            let mut state = pin.state.borrow_mut();
            state.scene.add(
                MarkKind::Rectangle {
                    bounds: ui_rect(40., 40., 80., 60.),
                },
                MarkStyle::default(),
            );
            state.info.locked = true;
            state.tool = "arrow".into();
            state.scene.selected_mark().unwrap().clone()
        };
        let center = Point { x: 80., y: 70. };
        mark_pointer(pin.hwnd, WM_LBUTTONDOWN, center);
        mark_pointer(pin.hwnd, WM_MOUSEMOVE, Point { x: 90., y: 80. });
        mark_pointer(pin.hwnd, WM_LBUTTONUP, Point { x: 95., y: 90. });
        {
            let mut state = pin.state.borrow_mut();
            assert_eq!(state.scene.marks().len(), 1);
            assert_eq!(state.scene.marks()[0].bounds(), ui_rect(55., 60., 80., 60.));
            assert!(state.scene.undo());
            assert_eq!(state.scene.marks(), std::slice::from_ref(&original));
            state.scene.select(Point { x: 40., y: 70. }, 8.);
        }
        mark_pointer(pin.hwnd, WM_LBUTTONDOWN, center);
        mark_pointer(pin.hwnd, WM_MOUSEMOVE, Point { x: 100., y: 90. });
        mark_pointer(pin.hwnd, WM_CANCELMODE, Point::default());
        {
            let mut state = pin.state.borrow_mut();
            assert!(state.edit_drag.is_none());
            assert_eq!(state.scene.marks(), std::slice::from_ref(&original));
            for key in [VK_DELETE.0, VK_BACK.0] {
                state.scene.select(Point { x: 40., y: 70. }, 8.);
                let action = pin_key_action(key, false, false, false, true, false).unwrap();
                state.handle_key(action)?;
                assert!(state.scene.marks().is_empty());
                assert!(!state.closing);
                assert!(state.scene.undo());
                assert_eq!(state.scene.marks(), std::slice::from_ref(&original));
                state.handle_key(action)?;
                assert_eq!(state.scene.marks().len(), 1);
                assert!(!state.closing);
            }
            state.scene.select(Point { x: 40., y: 70. }, 8.);
            state.tool = "eraser".into();
        }
        mark_pointer(pin.hwnd, WM_LBUTTONDOWN, center);
        mark_pointer(pin.hwnd, WM_MOUSEMOVE, Point { x: 90., y: 70. });
        mark_pointer(pin.hwnd, WM_LBUTTONUP, Point { x: 90., y: 70. });
        {
            let state = pin.state.borrow();
            assert_eq!(state.scene.marks().len(), 2);
            assert_eq!(state.scene.marks()[0], original);
            assert!(matches!(
                state.scene.marks()[1].kind,
                MarkKind::Eraser { .. }
            ));
            assert!(state.edit_drag.is_none());
        }
        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn selection_decorations_invalidate_display_only_and_cursors_follow_transforms() -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let (directory, manager, id) = annotation_pin()?;
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.scene.add(
                MarkKind::Rectangle {
                    bounds: ui_rect(40., 40., 80., 60.),
                },
                MarkStyle::default(),
            );
            let corner = Point { x: 40., y: 40. };
            let top = Point { x: 80., y: 40. };
            let center = Point { x: 80., y: 70. };
            assert_eq!(state.pointer_cursor(corner, false), IDC_SIZENWSE);
            assert_eq!(state.pointer_cursor(top, false), IDC_SIZENS);
            assert_eq!(state.pointer_cursor(center, false), IDC_SIZEALL);
            assert_eq!(state.pointer_cursor(corner, true), IDC_ARROW);
            state.prepare_render_cache()?;
            let clean = state.full_resolution_image()?;
            assert_ne!(
                state.render_cache.as_ref().unwrap().image.pixels,
                clean.pixels
            );
            state.scene.clear_selection();
            state.prepare_render_cache()?;
            assert_eq!(
                state.render_cache.as_ref().unwrap().image.pixels,
                clean.pixels
            );
            assert_eq!(state.full_resolution_image()?.pixels, clean.pixels);
            state.scene.select(corner, 8.);
            state.transform.quarter_turns = 1;
            assert_eq!(state.pointer_cursor(top, false), IDC_SIZEWE);
            assert_eq!(state.pointer_cursor(corner, false), IDC_SIZENESW);
            state.transform.flip_horizontal = true;
            assert_eq!(state.pointer_cursor(corner, false), IDC_SIZENWSE);
            state.prepare_render_cache()?;
            assert_ne!(
                state.render_cache.as_ref().unwrap().image.pixels,
                state.full_resolution_image()?.pixels
            );
        }
        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn pin_mark_handles_flip_across_axes_with_transformed_cursors_one_undo_and_cancel() -> Result<()>
    {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let (directory, manager, id) = annotation_pin()?;
        let pin = &manager.pins[&id];
        let initial = ui_rect(40., 40., 80., 60.); // x: [40, 120], y: [40, 100]

        for kind in [
            MarkKind::Rectangle { bounds: initial },
            MarkKind::RoundedRectangle {
                bounds: initial,
                radius: 10.,
            },
            MarkKind::Ellipse { bounds: initial },
            MarkKind::Mosaic {
                bounds: initial,
                mode: MosaicMode::Pixel,
                strength: 8.,
            },
        ] {
            let mark_id = {
                let mut state = pin.state.borrow_mut();
                state.scene = Scene::default();
                state.transform = PinTransform::default();
                state.scene.add(kind, MarkStyle::default())
            };
            // Pull bottom-left handle (6) across right and top edges, checking cursors and anchor (120, 40).
            let sw = Point { x: 40., y: 100. };
            {
                let mut state = pin.state.borrow_mut();
                assert_eq!(state.pointer_cursor(sw, false), IDC_SIZENESW);
                assert!(state.begin_mark_edit(sw));
                state.drag_mark(Point { x: 160., y: 90. });
                assert_eq!(
                    state.scene.mark(mark_id).unwrap().bounds(),
                    ui_rect(120., 40., 40., 50.)
                );
                assert_eq!(
                    state.pointer_cursor(Point { x: 160., y: 90. }, false),
                    IDC_SIZENWSE
                );
                // Rotated 90° clockwise swaps NWSE <-> NESW for the active flipped handle.
                state.transform.quarter_turns = 1;
                assert_eq!(
                    state.pointer_cursor(Point { x: 160., y: 90. }, false),
                    IDC_SIZENESW
                );
                state.transform.quarter_turns = 0;

                state.drag_mark(Point { x: 160., y: 10. });
                assert_eq!(
                    state.scene.mark(mark_id).unwrap().bounds(),
                    ui_rect(120., 10., 40., 30.)
                );
                assert_eq!(
                    state.pointer_cursor(Point { x: 160., y: 10. }, false),
                    IDC_SIZENESW
                );

                // Oscillate around the minimum size without moving anchor (120, 40).
                state.drag_mark(Point { x: 120.5, y: 40.5 });
                assert_eq!(
                    state.scene.mark(mark_id).unwrap().bounds(),
                    ui_rect(120., 40., 2., 2.)
                );
                state.drag_mark(Point { x: 119.5, y: 39.5 });
                assert_eq!(
                    state.scene.mark(mark_id).unwrap().bounds(),
                    ui_rect(118., 38., 2., 2.)
                );
                state.drag_mark(Point { x: 150., y: 20. });
                assert!(state.finish_mark_edit());
                assert_eq!(
                    state.scene.mark(mark_id).unwrap().bounds(),
                    ui_rect(120., 20., 30., 20.)
                );
                assert_eq!(
                    state
                        .scene
                        .mark(mark_id)
                        .unwrap()
                        .handle_at(Point { x: 150., y: 20. }, 8.),
                    Some(2)
                );
                assert_eq!(
                    state
                        .scene
                        .hit_test_or_selected(Point { x: 135., y: 30. }, 8.),
                    Some(mark_id)
                );
                assert!(state.scene.undo());
                assert_eq!(state.scene.mark(mark_id).unwrap().bounds(), initial);
            }

            // Edge handles only change one axis and WM_CANCELMODE / WM_RBUTTONUP restore original bounds.
            let right_mid = Point { x: 120., y: 70. };
            for cancel_msg in [WM_CANCELMODE, WM_RBUTTONUP] {
                mark_pointer(pin.hwnd, WM_LBUTTONDOWN, right_mid);
                mark_pointer(pin.hwnd, WM_MOUSEMOVE, Point { x: 10., y: 150. });
                {
                    let state = pin.state.borrow();
                    assert_eq!(
                        state.scene.mark(mark_id).unwrap().bounds(),
                        ui_rect(10., 40., 30., 60.)
                    );
                    assert_eq!(
                        state.pointer_cursor(Point { x: 10., y: 150. }, false),
                        IDC_SIZEWE
                    );
                }
                mark_pointer(pin.hwnd, cancel_msg, Point::default());
                {
                    let state = pin.state.borrow();
                    assert!(state.edit_drag.is_none());
                    assert_eq!(state.scene.mark(mark_id).unwrap().bounds(), initial);
                }
            }
        }
        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn dirty_events_merge_with_image_changes_taking_precedence() {
        let (pending, dirty) = coalesce_dirty(vec![
            Pending::DirtyMeta("a".into()),
            Pending::Dirty("a".into()),
            Pending::DirtyMeta("a".into()),
            Pending::DirtyMeta("b".into()),
            Pending::DirtyMeta("b".into()),
            Pending::Action("a".into(), "copy".into()),
        ]);
        assert_eq!(dirty.len(), 2);
        assert!(dirty["a"]);
        assert!(!dirty["b"]);
        assert!(
            matches!(pending.as_slice(), [Pending::Action(id, action)] if id == "a" && action == "copy")
        );
    }

    #[test]
    fn text_cards_measure_wrapped_lines_and_scale_swatch_and_padding() -> Result<()> {
        let text = "自动换行长文本".repeat(180);
        let image = text_card(&text, None, 1.)?;
        assert_eq!(image.width, 480);
        assert!(image.height > 900);
        let ink_rows = image
            .pixels
            .chunks_exact(image.width as usize * 4)
            .enumerate()
            .filter_map(|(y, row)| {
                row.as_chunks::<4>()
                    .0
                    .iter()
                    .any(|p| *p != [245, 248, 255, 255])
                    .then_some(y)
            })
            .collect::<Vec<_>>();
        assert!(ink_rows.last().copied().unwrap() > 900);
        assert!(ink_rows.last().copied().unwrap() < image.height as usize - 16);
        for scale in [1., 2., 4.] {
            let card = text_card("#123456\nRGB(18, 52, 86)", Some([18, 52, 86]), scale)?;
            assert_eq!(card.width, (480. * scale) as u32);
            let swatch = (120. * scale) as usize;
            let stride = card.width as usize * 4;
            assert_eq!(
                &card.pixels[(swatch - 1) * stride..][..4],
                &[86, 52, 18, 255]
            );
            assert_eq!(&card.pixels[swatch * stride..][..4], &[245, 248, 255, 255]);
        }
        assert!(text_card(&"line\n".repeat(2000), None, 1.).is_err());
        Ok(())
    }

    #[test]
    fn metadata_changes_preserve_png_and_cached_render_while_content_invalidates_it() -> Result<()>
    {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("orbment-pin-cache-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let id = manager.image_pin(
            CapturedImage {
                width: 64,
                height: 64,
                pixels: vec![255; 64 * 64 * 4],
            },
            Point { x: 40., y: 40. },
        )?;
        let path = directory.join(format!("media/pins/{id}.png"));
        let mut original = std::fs::read(&path)?;
        original.extend_from_slice(b"metadata-must-preserve-original");
        std::fs::write(&path, &original)?;
        {
            let pin = &manager.pins[&id];
            let mut state = pin.state.borrow_mut();
            state.info.scale_pct = 50.;
            state.prepare_render_cache()?;
            let cache = state.render_cache.as_ref().unwrap();
            let pixels = cache.image.pixels.as_ptr();
            let bitmap = cache.dib.as_ref().unwrap().bits;
            state.info.bounds.x += 20.;
            state.info.opacity_pct = 65.;
            state.info.group = "moved".into();
            state.draw(pin.hwnd)?;
            assert_eq!(
                state.render_cache.as_ref().unwrap().image.pixels.as_ptr(),
                pixels
            );
            assert_eq!(
                state
                    .render_cache
                    .as_ref()
                    .unwrap()
                    .dib
                    .as_ref()
                    .unwrap()
                    .bits,
                bitmap
            );
            state.queue_dirty_meta();
            state.queue_dirty_meta();
        }
        assert!(
            !manager
                .poll()
                .iter()
                .any(|event| matches!(event, PinEvent::Error(_)))
        );
        assert_eq!(std::fs::read(&path)?, original);
        let stored: (String, f64, f64) = manager.db.query_row(
            "SELECT group_name,scale_pct,opacity_pct FROM pin_records WHERE id=?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(stored, ("moved".into(), 50., 65.));
        {
            let pin = &manager.pins[&id];
            let mut state = pin.state.borrow_mut();
            let before = state.render_cache.as_ref().unwrap().image.pixels.clone();
            state.scene.add(
                MarkKind::Rectangle {
                    bounds: ui_rect(8., 8., 40., 40.),
                },
                MarkStyle {
                    argb: 0xff0000ff,
                    fill: true,
                    ..Default::default()
                },
            );
            state.prepare_render_cache()?;
            assert_ne!(state.render_cache.as_ref().unwrap().image.pixels, before);
            let bounds = OcrBoundingBox {
                x: 4.,
                y: 4.,
                width: 48.,
                height: 12.,
            };
            state.ocr = Some(PinTextSelection::new(OcrResult {
                text: "text".into(),
                lines: vec![OcrLine {
                    text: "text".into(),
                    bounding_box: bounds,
                    words: vec![OcrWord {
                        text: "text".into(),
                        bounding_box: bounds,
                    }],
                }],
            }));
            state.prepare_render_cache()?;
            let unselected = state.render_cache.as_ref().unwrap().image.pixels.clone();
            let pixels = state.render_cache.as_ref().unwrap().image.pixels.as_ptr();
            state
                .ocr
                .as_mut()
                .unwrap()
                .pointer_move(Point { x: 10., y: 8. }, false);
            state.prepare_render_cache()?;
            assert_eq!(
                state.render_cache.as_ref().unwrap().image.pixels.as_ptr(),
                pixels
            );
            let ocr = state.ocr.as_mut().unwrap();
            ocr.pointer_down(Point { x: 6., y: 8. }, false);
            ocr.pointer_move(Point { x: 45., y: 8. }, false);
            state.prepare_render_cache()?;
            assert_ne!(
                state.render_cache.as_ref().unwrap().image.pixels,
                unselected
            );
            state.info.scale_pct = 100.;
            state.prepare_render_cache()?;
            assert_eq!(state.render_cache.as_ref().unwrap().image.width, 64);
            state.info.penetrate = true;
            state.prepare_render_cache()?;
            assert_eq!(
                &state.render_cache.as_ref().unwrap().image.pixels[..4],
                &[0, 130, 255, 255]
            );
            state.queue_dirty();
            state.queue_dirty_meta();
        }
        assert!(
            !manager
                .poll()
                .iter()
                .any(|event| matches!(event, PinEvent::Error(_)))
        );
        assert_ne!(std::fs::read(&path)?, original);
        let hwnd = manager.pins[&id].hwnd;
        for penetrate in [false, true] {
            manager.pins[&id].state.borrow_mut().info.penetrate = penetrate;
            manager.set_capture_excluded(true)?;
            let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
            assert_eq!(
                ex & (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0),
                WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0
            );
            manager.set_capture_excluded(false)?;
            assert_eq!(
                unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TRANSPARENT.0 != 0,
                penetrate
            );
        }
        std::fs::remove_file(&path)?;
        manager.persist_meta(&id)?;
        assert!(CapturedImage::load(&path).is_ok());
        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn redaction_fingerprint_ignores_regular_marks_and_tracks_masks_and_trailing_erasers() {
        let mut scene = Scene::default();
        scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(10., 10., 40., 20.),
            },
            MarkStyle {
                fill: true,
                ..Default::default()
            },
        );
        scene.add(
            MarkKind::Brush {
                points: vec![Point { x: 2., y: 2. }, Point { x: 18., y: 12. }],
            },
            MarkStyle::default(),
        );
        scene.add(
            MarkKind::Eraser {
                points: vec![Point { x: 5., y: 5. }, Point { x: 15., y: 15. }],
            },
            MarkStyle::default(),
        );
        scene.add(
            MarkKind::AutoMosaic {
                regions: Vec::new(),
                mode: MosaicMode::Solid,
                strength: 12.,
            },
            MarkStyle::default(),
        );
        assert!(!scene_has_redaction(&scene));
        assert!(collect_redaction_marks(&scene).is_empty());

        scene.add(
            MarkKind::Mosaic {
                bounds: ui_rect(20., 20., 60., 24.),
                mode: MosaicMode::Solid,
                strength: 12.,
            },
            MarkStyle::default(),
        );
        assert!(scene_has_redaction(&scene));
        let after_mosaic = collect_redaction_marks(&scene);
        assert_eq!(after_mosaic.len(), 1);

        // Regular strokes after a redaction do not alter the redaction fingerprint.
        scene.add(
            MarkKind::Brush {
                points: vec![Point { x: 30., y: 30. }, Point { x: 50., y: 30. }],
            },
            MarkStyle::default(),
        );
        assert_eq!(collect_redaction_marks(&scene), after_mosaic);

        // An eraser painted after a redaction can expose masked pixels and must be tracked.
        scene.add(
            MarkKind::Eraser {
                points: vec![Point { x: 25., y: 25. }, Point { x: 40., y: 25. }],
            },
            MarkStyle::default(),
        );
        let after_eraser = collect_redaction_marks(&scene);
        assert_eq!(after_eraser.len(), 2);
        assert_ne!(after_eraser, after_mosaic);
    }

    #[test]
    fn manual_redaction_invalidates_ocr_across_edit_delete_undo_redo_restore_and_replace()
    -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let (directory, mut manager, id) = annotation_pin()?;
        let hwnd = manager.pins[&id].hwnd;
        manager.config.pin.text_selectable_default = true;
        manager.pins[&id].state.borrow_mut().text_selectable = true;
        let ocr_refresh_count = |events: Vec<PinEvent>| {
            events
                .into_iter()
                .filter(|event| {
                    matches!(
                        event,
                        PinEvent::Action { id: target, action }
                            if target == &id && action == "vision.pin_select_text"
                    )
                })
                .count()
        };
        let _ = manager.poll();

        let make_ocr = |lines: &[(&str, OcrBoundingBox)]| OcrResult {
            text: lines
                .iter()
                .map(|(text, _)| *text)
                .collect::<Vec<_>>()
                .join("\n"),
            lines: lines
                .iter()
                .map(|(text, bounds)| OcrLine {
                    text: (*text).into(),
                    bounding_box: *bounds,
                    words: vec![OcrWord {
                        text: (*text).into(),
                        bounding_box: *bounds,
                    }],
                })
                .collect(),
        };
        let secret_box = OcrBoundingBox {
            x: 20.,
            y: 20.,
            width: 80.,
            height: 20.,
        };
        let public_box = OcrBoundingBox {
            x: 20.,
            y: 120.,
            width: 80.,
            height: 20.,
        };
        let full_ocr = make_ocr(&[("SECRET", secret_box), ("PUBLIC", public_box)]);
        let public_ocr = make_ocr(&[("PUBLIC", public_box)]);

        // Select text first, then draw an opaque manual redaction over it.
        manager.set_ocr(&id, full_ocr.clone())?;
        let stale_rev = manager.image_revision(&id)?;
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            let ocr = state.ocr.as_mut().unwrap();
            ocr.pointer_down(Point { x: 24., y: 30. }, false);
            ocr.pointer_move(Point { x: 96., y: 30. }, false);
            assert_eq!(ocr.selected_text(), "SECRET");
            state.tool = "mosaic".into();
            state.mosaic_settings.mode = MosaicMode::Solid;
            state.mark_config.common_color_argb = "ff101010".into();
            state.mark_config.auto_mosaic.mode = "Solid".into();
        }
        // Start outside the text box and drag across it; mouse moves must not trigger OCR.
        mark_pointer(hwnd, WM_LBUTTONDOWN, Point { x: 10., y: 10. });
        mark_pointer(hwnd, WM_MOUSEMOVE, Point { x: 60., y: 30. });
        mark_pointer(hwnd, WM_MOUSEMOVE, Point { x: 110., y: 50. });
        assert_eq!(ocr_refresh_count(manager.poll()), 0);
        mark_pointer(hwnd, WM_LBUTTONUP, Point { x: 110., y: 50. });

        let after_add_rev = manager.image_revision(&id)?;
        assert_ne!(after_add_rev, stale_rev);
        assert_eq!(ocr_refresh_count(manager.poll()), 1);
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.ocr.is_none());
            assert_eq!(state.redaction_marks.len(), 1);
            assert_ne!(
                state.pointer_cursor(Point { x: 40., y: 30. }, false),
                IDC_IBEAM
            );
        }
        // Re-OCR input is the composited image where the redacted region no longer has raw pixels.
        let composited = manager.ocr_image(&id)?;
        let covered_offset = (30 * composited.width as usize + 40) * 4;
        assert_ne!(
            &composited.pixels[covered_offset..covered_offset + 4],
            &[255; 4]
        );

        // Regular strokes keep OCR and revision intact without queueing extra OCR work.
        manager.set_ocr(&id, public_ocr.clone())?;
        let regular_rev = manager.image_revision(&id)?;
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.tool = "pen".into();
        }
        mark_pointer(hwnd, WM_LBUTTONDOWN, Point { x: 150., y: 150. });
        mark_pointer(hwnd, WM_MOUSEMOVE, Point { x: 180., y: 160. });
        mark_pointer(hwnd, WM_LBUTTONUP, Point { x: 180., y: 160. });
        assert_eq!(manager.image_revision(&id)?, regular_rev);
        assert!(manager.pins[&id].state.borrow().ocr.is_some());
        assert_eq!(ocr_refresh_count(manager.poll()), 0);
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.handle_key(PinKeyAction::Undo)?;
            state.handle_key(PinKeyAction::Redo)?;
            assert!(state.scene.select(Point { x: 165., y: 155. }, 8.).is_some());
            state.handle_key(PinKeyAction::DeleteSelected)?;
            assert_eq!(state.scene.marks().len(), 1);
        }
        assert_eq!(manager.image_revision(&id)?, regular_rev);
        assert!(manager.pins[&id].state.borrow().ocr.is_some());
        assert_eq!(ocr_refresh_count(manager.poll()), 0);

        // Moving an existing redaction keeps ocr_image on the committed state mid-drag, avoids
        // OCR on mouse move, and invalidates selection + OCR once committed.
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            let ocr = state.ocr.as_mut().unwrap();
            ocr.pointer_down(Point { x: 24., y: 130. }, false);
            ocr.pointer_move(Point { x: 96., y: 130. }, false);
            assert_eq!(ocr.selected_text(), "PUBLIC");
        }
        mark_pointer(hwnd, WM_LBUTTONDOWN, Point { x: 60., y: 30. });
        mark_pointer(hwnd, WM_MOUSEMOVE, Point { x: 60., y: 130. });
        assert_eq!(ocr_refresh_count(manager.poll()), 0);
        let mid_drag_ocr = manager.ocr_image(&id)?;
        assert_ne!(
            &mid_drag_ocr.pixels[covered_offset..covered_offset + 4],
            &[255; 4]
        );
        mark_pointer(hwnd, WM_LBUTTONUP, Point { x: 60., y: 130. });
        let after_move_rev = manager.image_revision(&id)?;
        assert_ne!(after_move_rev, regular_rev);
        assert!(manager.pins[&id].state.borrow().ocr.is_none());
        assert_eq!(ocr_refresh_count(manager.poll()), 1);

        // Changing redaction mode via menu invalidates OCR and bumps revision.
        manager.set_ocr(&id, public_ocr.clone())?;
        let before_mode_rev = manager.image_revision(&id)?;
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            assert!(state.apply_mosaic_menu_command(75));
        }
        let after_mode_rev = manager.image_revision(&id)?;
        assert_ne!(after_mode_rev, before_mode_rev);
        assert!(manager.pins[&id].state.borrow().ocr.is_none());
        assert_eq!(ocr_refresh_count(manager.poll()), 1);

        // Pending auto_mosaic applied inside set_ocr must not retain the unmasked OCR cache.
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.tool = "auto_mosaic".into();
            state.mark_points = vec![Point { x: 10., y: 10. }, Point { x: 110., y: 50. }];
            state.commit_mark(hwnd)?;
            assert_eq!(state.pending_auto_mosaics.len(), 1);
        }
        let _ = manager.poll();
        let before_auto_rev = manager.image_revision(&id)?;
        manager.set_ocr(&id, full_ocr.clone())?;
        assert_ne!(manager.image_revision(&id)?, before_auto_rev);
        assert!(manager.pins[&id].state.borrow().ocr.is_none());
        assert_eq!(ocr_refresh_count(manager.poll()), 1);

        // Deleting, undoing, and redoing redactions via keyboard or menu all clear stale OCR.
        manager.set_ocr(&id, public_ocr.clone())?;
        let before_delete_rev = manager.image_revision(&id)?;
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.handle_key(PinKeyAction::DeleteSelected)?;
        }
        let after_delete_rev = manager.image_revision(&id)?;
        assert_ne!(after_delete_rev, before_delete_rev);
        assert!(manager.pins[&id].state.borrow().ocr.is_none());
        assert_eq!(ocr_refresh_count(manager.poll()), 1);

        manager.set_ocr(&id, full_ocr.clone())?;
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            let ocr = state.ocr.as_mut().unwrap();
            ocr.pointer_down(Point { x: 24., y: 30. }, false);
            ocr.pointer_move(Point { x: 96., y: 30. }, false);
            assert_eq!(ocr.selected_text(), "SECRET");
            state.handle_key(PinKeyAction::Undo)?;
        }
        let after_undo_rev = manager.image_revision(&id)?;
        assert_ne!(after_undo_rev, after_delete_rev);
        assert!(manager.pins[&id].state.borrow().ocr.is_none());
        assert_eq!(ocr_refresh_count(manager.poll()), 1);

        manager.set_ocr(&id, public_ocr.clone())?;
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.apply_menu_command(hwnd, 35)?;
        }
        let after_menu_redo_rev = manager.image_revision(&id)?;
        assert_ne!(after_menu_redo_rev, after_undo_rev);
        assert!(manager.pins[&id].state.borrow().ocr.is_none());
        assert_eq!(ocr_refresh_count(manager.poll()), 1);

        manager.set_ocr(&id, full_ocr)?;
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.apply_menu_command(hwnd, 34)?;
        }
        let after_menu_undo_rev = manager.image_revision(&id)?;
        assert_ne!(after_menu_undo_rev, after_menu_redo_rev);
        assert!(manager.pins[&id].state.borrow().ocr.is_none());
        assert_eq!(ocr_refresh_count(manager.poll()), 1);

        // Close and restore: restored pin starts without old OCR, bumps revision, uses the
        // composited redacted image for OCR, and still tracks later redaction deletions.
        manager.close(&id)?;
        manager.restore_by_id(&id)?;
        let restored_rev = manager.image_revision(&id)?;
        assert_ne!(restored_rev, after_menu_undo_rev);
        assert_eq!(ocr_refresh_count(manager.poll()), 1);
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.ocr.is_none());
            assert_eq!(state.redaction_marks.len(), 2);
        }
        let restored_ocr_img = manager.ocr_image(&id)?;
        assert_ne!(
            &restored_ocr_img.pixels[covered_offset..covered_offset + 4],
            &[255; 4]
        );
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            assert!(state.scene.select(Point { x: 40., y: 30. }, 8.).is_some());
            state.handle_key(PinKeyAction::DeleteSelected)?;
        }
        assert_ne!(manager.image_revision(&id)?, restored_rev);
        assert_eq!(ocr_refresh_count(manager.poll()), 1);

        // set_scene with a redaction invalidates OCR and bumps revision.
        manager.set_ocr(&id, public_ocr.clone())?;
        let before_scene_rev = manager.image_revision(&id)?;
        let mut scene = Scene::default();
        scene.add(
            MarkKind::Mosaic {
                bounds: ui_rect(10., 10., 100., 40.),
                mode: MosaicMode::Solid,
                strength: 12.,
            },
            MarkStyle::default(),
        );
        manager.set_scene(&id, scene)?;
        assert_ne!(manager.image_revision(&id)?, before_scene_rev);
        assert!(manager.pins[&id].state.borrow().ocr.is_none());
        assert_eq!(ocr_refresh_count(manager.poll()), 1);

        // Replacing the base image clears all redactions, OCR, and advances revision.
        manager.set_ocr(&id, public_ocr)?;
        let before_replace_rev = manager.image_revision(&id)?;
        manager.replace_image(
            &id,
            CapturedImage {
                width: 120,
                height: 80,
                pixels: vec![200; 120 * 80 * 4],
            },
        )?;
        assert_ne!(manager.image_revision(&id)?, before_replace_rev);
        assert_eq!(ocr_refresh_count(manager.poll()), 1);
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.ocr.is_none());
            assert!(state.scene.marks().is_empty());
            assert!(state.redaction_marks.is_empty());
        }

        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }
}

#[cfg(test)]
mod transform_tests {
    use super::*;

    fn patterned_image(width: u32, height: u32) -> CapturedImage {
        CapturedImage {
            width,
            height,
            pixels: (0..width * height)
                .flat_map(|index| {
                    let value = (index % 251) as u8;
                    [value, value.wrapping_add(17), value.wrapping_add(43), 255]
                })
                .collect(),
        }
    }

    #[test]
    fn transforms_map_pixels_and_annotation_points_in_display_space() -> Result<()> {
        let original = patterned_image(3, 2);
        for (action, expected, dimensions) in [
            (TransformAction::RotateRight, vec![3, 0, 4, 1, 5, 2], (2, 3)),
            (TransformAction::RotateLeft, vec![2, 5, 1, 4, 0, 3], (2, 3)),
            (
                TransformAction::FlipHorizontal,
                vec![2, 1, 0, 5, 4, 3],
                (3, 2),
            ),
            (
                TransformAction::FlipVertical,
                vec![3, 4, 5, 0, 1, 2],
                (3, 2),
            ),
        ] {
            let mut transform = PinTransform::default();
            transform.change(action);
            let output = transform.apply(original.clone())?;
            assert_eq!((output.width, output.height), dimensions);
            assert_eq!(
                output
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|p| p[0])
                    .collect::<Vec<_>>(),
                expected
            );
        }
        for quarter_turns in 0..4 {
            for flip_horizontal in [false, true] {
                for flip_vertical in [false, true] {
                    let transform = PinTransform {
                        quarter_turns,
                        flip_horizontal,
                        flip_vertical,
                        ..Default::default()
                    };
                    let output = transform.apply(original.clone())?;
                    for y in 0..original.height {
                        for x in 0..original.width {
                            let point = Point {
                                x: f64::from(x) + 0.5,
                                y: f64::from(y) + 0.5,
                            };
                            let mapped = transform.map_point(point, 3., 2.);
                            assert_eq!(transform.unmap_point(mapped, 3., 2.), point);
                            let offset =
                                (mapped.y as usize * output.width as usize + mapped.x as usize) * 4;
                            let source = (y as usize * original.width as usize + x as usize) * 4;
                            assert_eq!(
                                &output.pixels[offset..offset + 4],
                                &original.pixels[source..source + 4]
                            );
                        }
                    }
                    for action in [
                        TransformAction::FlipHorizontal,
                        TransformAction::FlipVertical,
                    ] {
                        let mut flipped = transform;
                        flipped.change(action);
                        let expected = PinTransform {
                            flip_horizontal: action == TransformAction::FlipHorizontal,
                            flip_vertical: action == TransformAction::FlipVertical,
                            ..Default::default()
                        }
                        .apply(output.clone())?;
                        assert_eq!(flipped.apply(original.clone())?.pixels, expected.pixels);
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn color_modes_preserve_alpha_and_reset_restores_the_source() -> Result<()> {
        let image = CapturedImage {
            width: 2,
            height: 1,
            pixels: vec![20, 70, 200, 64, 5, 15, 25, 0],
        };
        let mut transform = PinTransform::default();
        transform.change(TransformAction::Grayscale);
        let gray = transform.apply(image.clone())?;
        assert_eq!(&gray.pixels[..4], &[103, 103, 103, 64]);
        assert_eq!(gray.pixels[7], 0);
        transform.change(TransformAction::Invert);
        let inverted = transform.apply(image.clone())?;
        assert_eq!(&inverted.pixels[..4], &[152, 152, 152, 64]);
        assert_eq!(inverted.pixels[7], 0);
        transform.change(TransformAction::Grayscale);
        assert_eq!(
            &transform.apply(image.clone())?.pixels[..4],
            &[235, 185, 55, 64]
        );
        transform.change(TransformAction::RotateRight);
        transform.change(TransformAction::FlipHorizontal);
        transform.change(TransformAction::Reset);
        let reset = transform.apply(image.clone())?;
        assert_eq!((reset.width, reset.height), (2, 1));
        assert_eq!(reset.pixels, image.pixels);
        Ok(())
    }

    #[test]
    fn legacy_annotation_records_default_to_an_untransformed_view() -> Result<()> {
        let mut scene = Scene::default();
        scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(1., 2., 3., 4.),
            },
            MarkStyle::default(),
        );
        let document: PinDocument = serde_json::from_str(&serde_json::to_string(&scene)?)?;
        assert_eq!(document.transform, PinTransform::default());
        assert_eq!(document.scene.marks(), scene.marks());
        Ok(())
    }

    #[test]
    fn scaled_thumbnail_export_history_and_reset_share_full_resolution_transforms() -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("orbment-pin-transform-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let id = manager.image_pin(patterned_image(320, 180), Point { x: 60., y: 60. })?;
        let revision = manager.image_revision(&id)?;
        let mut scene = Scene::default();
        scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(12., 24., 60., 40.),
            },
            MarkStyle {
                argb: 0xffe03050,
                fill: true,
                ..Default::default()
            },
        );
        manager.set_scene(&id, scene)?;
        let baseline = manager.image(&id)?;
        let expected_transform = PinTransform {
            quarter_turns: 1,
            flip_vertical: true,
            grayscale: true,
            invert: true,
            ..Default::default()
        };
        let expected = expected_transform.apply(baseline.clone())?;
        {
            let pin = &manager.pins[&id];
            let mut state = pin.state.borrow_mut();
            state.info.scale_pct = 25.;
            for action in [
                TransformAction::RotateRight,
                TransformAction::FlipHorizontal,
                TransformAction::Grayscale,
                TransformAction::Invert,
            ] {
                state.change_transform(action)?;
            }
            assert_eq!(state.transform, expected_transform);
            assert_eq!(
                (state.info.bounds.width, state.info.bounds.height),
                (45., 80.)
            );
            assert_eq!(state.full_resolution_image()?.pixels, expected.pixels);
            state.info.thumbnail = true;
            state.draw(pin.hwnd)?;
            assert_eq!(
                (state.info.bounds.width, state.info.bounds.height),
                (90., 160.)
            );
            assert_eq!(state.full_resolution_image()?.pixels, expected.pixels);
        }
        assert_eq!(manager.image_revision(&id)?, revision);
        assert_eq!(manager.ocr_image(&id)?.pixels, baseline.pixels);
        let full = manager.image(&id)?;
        assert_eq!((full.width, full.height), (180, 320));
        assert_eq!(full.pixels, expected.pixels);
        let saved = manager.save(&id, &directory.join("exports"))?;
        let saved = CapturedImage::load(&saved)?;
        assert_eq!((saved.width, saved.height), (180, 320));
        assert_eq!(saved.pixels, expected.pixels);
        manager.close(&id)?;
        assert_eq!(manager.image(&id)?.pixels, expected.pixels);
        manager.restore_by_id(&id)?;
        assert_ne!(manager.image_revision(&id)?, revision);
        assert_eq!(manager.image(&id)?.pixels, expected.pixels);
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.change_transform(TransformAction::Reset)?;
            assert_eq!(state.scene.marks().len(), 1);
        }
        let reset = manager.image(&id)?;
        assert_eq!((reset.width, reset.height), (320, 180));
        assert_eq!(reset.pixels, baseline.pixels);
        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn identical_live_frames_preserve_revision_ocr_and_cache_until_content_changes() -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("orbment-pin-frame-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let original = patterned_image(80, 60);
        let id = manager.image_pin(original.clone(), Point { x: 60., y: 60. })?;
        {
            let pin = &manager.pins[&id];
            let mut state = pin.state.borrow_mut();
            state.scene.add(
                MarkKind::Rectangle {
                    bounds: ui_rect(2., 2., 30., 20.),
                },
                MarkStyle {
                    fill: true,
                    ..Default::default()
                },
            );
            state.change_transform(TransformAction::RotateRight)?;
            state.ocr = Some(PinTextSelection::new(OcrResult::default()));
            state.prepare_render_cache()?;
            let revision = state.image_revision;
            let source_pixels = state.image.pixels.as_ptr();
            let rendered_pixels = state.render_cache.as_ref().unwrap().image.pixels.as_ptr();
            assert!(!state.update_frame(original.clone()));
            assert_eq!(state.image_revision, revision);
            assert_eq!(state.image.pixels.as_ptr(), source_pixels);
            assert_eq!(
                state.render_cache.as_ref().unwrap().image.pixels.as_ptr(),
                rendered_pixels,
            );
            assert!(state.ocr.is_some());
            assert_eq!(state.scene.marks().len(), 1);

            let mut changed = original.clone();
            changed.pixels[0] ^= 0xff;
            assert!(state.update_frame(changed.clone()));
            assert_ne!(state.image_revision, revision);
            assert!(state.ocr.is_none() && state.render_cache.is_none());
            assert_eq!(state.scene.marks().len(), 1);
            assert_eq!(state.transform.quarter_turns, 1);
            let revision = state.image_revision;
            assert!(!state.update_frame(changed.clone()));
            assert_eq!(state.image_revision, revision);

            changed.width = 60;
            changed.height = 80;
            assert!(state.update_frame(changed));
            assert_ne!(state.image_revision, revision);
            assert!(state.scene.marks().is_empty());
            assert_eq!(state.image_dimensions(), (80, 60));
        }
        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn replacement_resets_image_geometry_and_advances_the_source_revision() -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("orbment-pin-replace-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let id = manager.image_pin(patterned_image(80, 60), Point { x: 60., y: 60. })?;
        let revision = manager.image_revision(&id)?;
        {
            let pin = &manager.pins[&id];
            let mut state = pin.state.borrow_mut();
            state.scene.add(
                MarkKind::Rectangle {
                    bounds: ui_rect(2., 2., 30., 20.),
                },
                MarkStyle {
                    fill: true,
                    ..Default::default()
                },
            );
            state.change_transform(TransformAction::RotateRight)?;
            state.info.thumbnail = true;
            state.info.scale_pct = 50.;
            state.ocr = Some(PinTextSelection::new(OcrResult::default()));
            state.editor = Some(ArrowCommentEditor::new(1, ArrowComment::default()));
            state.pending_auto_mosaics.push(ui_rect(0., 0., 80., 60.));
            state.mark_points.push(Point { x: 12., y: 18. });
            state.info.kind = "text".into();
            state.text = Some("previous text".into());
        }
        let replacement = patterned_image(24, 40);
        manager.replace_image(&id, replacement.clone())?;
        assert_ne!(manager.image_revision(&id)?, revision);
        let output = manager.image(&id)?;
        assert_eq!((output.width, output.height), (24, 40));
        assert_eq!(output.pixels, replacement.pixels);
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.scene.marks().is_empty());
            assert!(state.ocr.is_none() && state.editor.is_none());
            assert!(state.mark_points.is_empty() && state.pending_auto_mosaics.is_empty());
            assert!(state.text.is_none() && state.stream.is_none());
            assert_eq!(state.info.kind, "image");
            assert_eq!(state.transform, PinTransform::default());
            let cache = state.render_cache.as_ref().unwrap();
            assert_eq!((cache.image.width, cache.image.height), (24, 40));
        }
        assert_eq!(
            manager.db.query_row(
                "SELECT pin_kind FROM pin_records WHERE id=?1",
                [&id],
                |row| row.get::<_, String>(0),
            )?,
            "image"
        );
        let revision = manager.image_revision(&id)?;
        assert!(
            manager
                .replace_image(
                    &id,
                    CapturedImage {
                        width: 1,
                        height: 1,
                        pixels: vec![]
                    }
                )
                .is_err()
        );
        assert_eq!(manager.image_revision(&id)?, revision);
        assert_eq!(manager.image(&id)?.pixels, replacement.pixels);
        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn keyboard_actions_respect_text_input_lock_modifiers_and_movement_steps() {
        for key in PIN_KEYS {
            for control in [false, true] {
                assert_eq!(
                    pin_key_action(key, control, false, false, false, true),
                    None
                );
                assert_eq!(
                    pin_key_action(key, control, false, true, false, false),
                    None
                );
            }
        }
        for (key, delta) in [
            (VK_LEFT.0, Point { x: -1., y: 0. }),
            (VK_RIGHT.0, Point { x: 1., y: 0. }),
            (VK_UP.0, Point { x: 0., y: -1. }),
            (VK_DOWN.0, Point { x: 0., y: 1. }),
        ] {
            assert_eq!(
                pin_key_action(key, false, false, false, false, false),
                Some(PinKeyAction::Move(delta))
            );
            assert_eq!(
                pin_key_action(key, false, true, false, false, false),
                Some(PinKeyAction::Move(Point {
                    x: delta.x * 10.,
                    y: delta.y * 10.
                },))
            );
            assert_eq!(pin_key_action(key, false, false, false, true, false), None);
            assert_eq!(pin_key_action(key, true, false, false, false, false), None);
        }
        assert_eq!(
            pin_key_action(u16::from(b'R'), false, false, false, true, false),
            Some(PinKeyAction::Transform(TransformAction::RotateRight))
        );
        assert_eq!(
            pin_key_action(u16::from(b'V'), true, false, false, false, false),
            Some(PinKeyAction::Event("vision.replace_pin"))
        );
        assert_eq!(
            pin_key_action(u16::from(b'C'), true, false, false, false, false),
            Some(PinKeyAction::Event("vision.copy_image"))
        );
    }

    #[test]
    fn keyboard_movement_queues_metadata_and_inline_text_does_not_transform() -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("orbment-pin-keyboard-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let id = manager.image_pin(patterned_image(80, 60), Point { x: 100., y: 100. })?;
        manager.events.borrow_mut().clear();
        let hwnd = manager.pins[&id].hwnd;
        let original = manager.bounds(&id)?;
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.handle_key(
                pin_key_action(VK_RIGHT.0, false, false, false, false, false).unwrap(),
            )?;
            state.handle_key(pin_key_action(VK_UP.0, false, true, false, false, false).unwrap())?;
            assert_eq!(
                (state.info.bounds.x, state.info.bounds.y),
                (original.x + 1., original.y - 10.)
            );
            assert!(
                state
                    .events
                    .borrow()
                    .iter()
                    .all(|event| matches!(event, Pending::DirtyMeta(pin) if pin == &id))
            );
            state.editor = Some(ArrowCommentEditor::new(0, ArrowComment::default()));
        }
        unsafe {
            for key in *b"RLHVGI0" {
                SendMessageW(
                    hwnd,
                    WM_KEYDOWN,
                    Some(WPARAM(usize::from(key))),
                    Some(LPARAM(0)),
                );
            }
            SendMessageW(
                hwnd,
                WM_KEYDOWN,
                Some(WPARAM(usize::from(VK_UP.0))),
                Some(LPARAM(0)),
            );
        }
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            assert_eq!(state.transform, PinTransform::default());
            assert_eq!(
                (state.info.bounds.x, state.info.bounds.y),
                (original.x + 1., original.y - 10.)
            );
            state.editor = None;
        }
        assert!(
            !manager
                .poll()
                .iter()
                .any(|event| matches!(event, PinEvent::Error(_)))
        );
        let stored = manager.db.query_row(
            "SELECT pos_x,pos_y FROM pin_records WHERE id=?1",
            [&id],
            |row| Ok((row.get::<_, i32>(0)?, row.get::<_, i32>(1)?)),
        )?;
        assert_eq!(
            stored,
            ((original.x + 1.) as i32, (original.y - 10.) as i32)
        );
        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn save_visibility_restores_only_prior_windows_after_nested_cancel_error_and_close()
    -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("orbment-pin-visibility-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let id = manager.image_pin(patterned_image(80, 60), Point { x: 60., y: 60. })?;
        let (hwnd, toolbar) = {
            let pin = &manager.pins[&id];
            (pin.hwnd, pin.toolbar)
        };
        let visible = |hwnd| unsafe { IsWindowVisible(hwnd).as_bool() };
        assert!(visible(hwnd) && !visible(toolbar));
        {
            let _guard = manager.hide_for_save(&id)?;
            assert!(!visible(hwnd) && !visible(toolbar));
            assert!(manager.pins[&id].state.borrow().info.visible);
            manager.pins[&id].state.borrow_mut().track_toolbar(hwnd)?;
            unsafe {
                SendMessageW(hwnd, WM_TIMER, Some(WPARAM(2)), Some(LPARAM(0)));
                SendMessageW(toolbar, WM_MOUSEMOVE, Some(WPARAM(0)), Some(LPARAM(0)));
            }
            assert!(!visible(hwnd) && !visible(toolbar));
        }
        assert!(visible(hwnd) && !visible(toolbar));
        unsafe {
            let _ = ShowWindow(toolbar, SW_SHOWNOACTIVATE);
        }
        assert!(visible(toolbar));
        let outer = manager.hide_for_save(&id)?;
        let inner = manager.hide_for_save(&id)?;
        drop(outer);
        assert!(!visible(hwnd) && !visible(toolbar));
        drop(inner);
        assert!(visible(hwnd) && visible(toolbar));
        let failure: Result<()> = (|| {
            let _guard = manager.hide_for_save(&id)?;
            ensure!(visible(hwnd), "simulated save failure");
            Ok(())
        })();
        assert!(failure.is_err());
        assert!(visible(hwnd) && visible(toolbar));
        manager.show_group(None, false)?;
        {
            let _guard = manager.hide_for_save(&id)?;
        }
        assert!(!visible(hwnd) && !visible(toolbar));
        manager.show_group(None, true)?;
        let guard = manager.hide_for_save(&id)?;
        manager.close(&id)?;
        drop(guard);
        assert!(!unsafe { IsWindow(Some(hwnd)).as_bool() });
        assert!(!unsafe { IsWindow(Some(toolbar)).as_bool() });
        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn add_to_collage_menu_keeps_pin_open_and_exports_rendered_masked_image() -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("orbment-pin-collage-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let raw = patterned_image(80, 60);
        let id = manager.image_pin(raw.clone(), Point { x: 60., y: 60. })?;
        let hwnd = manager.pins[&id].hwnd;
        let expected_masked = {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.scene.add_privacy(
                MarkKind::Mosaic {
                    bounds: ui_rect(8., 8., 40., 28.),
                    mode: MosaicMode::Solid,
                    strength: 12.,
                },
                MarkStyle {
                    argb: 0xff26594f,
                    ..Default::default()
                },
            );
            state.change_transform(TransformAction::RotateRight)?;
            let masked = state.full_resolution_image()?;
            assert!(state.scene.toggle_privacy_preview());
            assert!(state.scene.preview_unmasked());
            let menu = unsafe { CreatePopupMenu()? };
            let populated = state.populate_menu(menu, false);
            unsafe {
                let _ = DestroyMenu(menu);
            }
            populated?;
            state.apply_menu_command(hwnd, MENU_ADD_TO_COLLAGE)?;
            masked
        };

        assert!(manager.pins.contains_key(&id));
        assert!(unsafe { IsWindow(Some(hwnd)).as_bool() });
        assert!(manager.poll().into_iter().any(|event| matches!(
            event,
            PinEvent::Action {
                id: target,
                action,
            } if target == id && action == crate::PIN_ACTION_ADD_TO_COLLAGE
        )));

        let exported = manager.image(&id)?;
        assert_eq!((exported.width, exported.height), (60, 80));
        assert_eq!(exported.pixels, expected_masked.pixels);
        assert_ne!(
            exported.pixels,
            PinTransform {
                quarter_turns: 1,
                ..Default::default()
            }
            .apply(raw)?
            .pixels
        );
        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }
}

#[cfg(test)]
mod interactive_scale_tests {
    use super::*;
    use std::time::Duration;

    fn synthetic_alpha_image(width: u32, height: u32) -> CapturedImage {
        CapturedImage {
            width,
            height,
            pixels: (0..width * height)
                .flat_map(|index| {
                    let x = index % width;
                    let y = index / width;
                    let b = ((x * 7 + y * 3) % 251) as u8;
                    let g = ((x * 5 + y * 11 + 19) % 251) as u8;
                    let r = ((x * 13 + y * 2 + 41) % 251) as u8;
                    let a = match (x + y) % 5 {
                        0 => 0,
                        1 => 64,
                        2 => 128,
                        3 => 200,
                        _ => 255,
                    };
                    [b, g, r, a]
                })
                .collect(),
        }
    }

    fn reference_transform(transform: PinTransform, image: &CapturedImage) -> CapturedImage {
        let mut pixels =
            image::RgbaImage::from_raw(image.width, image.height, image.pixels.clone()).unwrap();
        if transform.flip_horizontal {
            image::imageops::flip_horizontal_in_place(&mut pixels);
        }
        if transform.flip_vertical {
            image::imageops::flip_vertical_in_place(&mut pixels);
        }
        pixels = match transform.quarter_turns % 4 {
            1 => image::imageops::rotate90(&pixels),
            2 => image::imageops::rotate180(&pixels),
            3 => image::imageops::rotate270(&pixels),
            _ => pixels,
        };
        if transform.grayscale || transform.invert {
            for pixel in pixels.pixels_mut() {
                if transform.grayscale {
                    let luma = ((u32::from(pixel[0]) * 114
                        + u32::from(pixel[1]) * 587
                        + u32::from(pixel[2]) * 299
                        + 500)
                        / 1000) as u8;
                    pixel.0[..3].fill(luma);
                }
                if transform.invert {
                    for channel in &mut pixel.0[..3] {
                        *channel = 255 - *channel;
                    }
                }
            }
        }
        CapturedImage {
            width: pixels.width(),
            height: pixels.height(),
            pixels: pixels.into_raw(),
        }
    }

    fn reference_triangle_resize(
        image: &CapturedImage,
        width: u32,
        height: u32,
    ) -> Result<CapturedImage> {
        let rgba = image::RgbaImage::from_raw(image.width, image.height, image.rgba())
            .context("Pin image dimensions invalid")?;
        let scaled =
            image::imageops::resize(&rgba, width, height, image::imageops::FilterType::Triangle);
        CapturedImage::from_rgba(width, height, scaled.into_raw())
    }

    fn send_wheel(hwnd: HWND, delta: i16, control: bool) {
        unsafe {
            let mut keyboard = [0u8; 256];
            GetKeyboardState(&mut keyboard).unwrap();
            let mut synthetic = [0u8; 256];
            if control {
                synthetic[usize::from(VK_CONTROL.0)] = 0x80;
            }
            SetKeyboardState(&synthetic).unwrap();
            SendMessageW(
                hwnd,
                WM_MOUSEWHEEL,
                Some(WPARAM(usize::from(delta as u16) << 16)),
                Some(LPARAM(0)),
            );
            SetKeyboardState(&keyboard).unwrap();
        }
    }

    fn wait_for_refine_ready(worker: &RefineWorker, timeout: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            let ready = worker
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ready
                .is_some();
            if ready {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    fn wait_for_worker_idle(worker: &RefineWorker, timeout: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            let active = worker
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .active;
            if !active {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    fn drain_posted_refine_messages(hwnd: HWND) {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(
                &mut msg,
                Some(hwnd),
                REFINE_READY_MESSAGE,
                REFINE_READY_MESSAGE,
                PM_REMOVE,
            )
            .as_bool()
            {
                let _ = DispatchMessageW(&msg);
            }
        }
    }

    #[test]
    fn optimized_transform_and_bgra_triangle_resize_match_reference_byte_for_byte() -> Result<()> {
        let source = synthetic_alpha_image(73, 59);
        for quarter_turns in 0..4 {
            for flip_horizontal in [false, true] {
                for flip_vertical in [false, true] {
                    for grayscale in [false, true] {
                        for invert in [false, true] {
                            let transform = PinTransform {
                                quarter_turns,
                                flip_horizontal,
                                flip_vertical,
                                grayscale,
                                invert,
                            };
                            let expected = reference_transform(transform, &source);
                            let actual_ref = transform.apply_ref(&source)?;
                            let actual_owned = transform.apply(source.clone())?;
                            assert_eq!(
                                (actual_ref.width, actual_ref.height),
                                (expected.width, expected.height)
                            );
                            assert_eq!(actual_ref.pixels, expected.pixels);
                            assert_eq!(actual_owned.pixels, expected.pixels);
                        }
                    }
                }
            }
        }

        let resize_src = synthetic_alpha_image(97, 61);
        for (width, height) in [(49, 31), (151, 95), (33, 88), (1, 1), (97, 61)] {
            let expected = reference_triangle_resize(&resize_src, width, height)?;
            let actual = resize_triangle_bgra(&resize_src, width, height)?;
            assert_eq!((actual.width, actual.height), (width, height));
            assert_eq!(actual.pixels, expected.pixels);
        }

        let solid = CapturedImage {
            width: 32,
            height: 24,
            pixels: [100, 150, 200, 128].repeat(32 * 24),
        };
        let mut preview = vec![0u8; 20 * 15 * 4];
        fill_fast_preview_premultiplied_bgra(&solid, 20, 15, true, &mut preview);
        for (index, pixel) in preview.as_chunks::<4>().0.iter().enumerate() {
            let (x, y) = (index % 20, index / 20);
            let edge = x < 3 || y < 3 || x + 3 >= 20 || y + 3 >= 15;
            assert_eq!(
                *pixel,
                if edge {
                    [0, 130, 255, 255]
                } else {
                    [50, 75, 100, 128]
                }
            );
        }

        let transparent = CapturedImage {
            width: 16,
            height: 16,
            pixels: [200, 100, 50, 0].repeat(16 * 16),
        };
        let mut transparent_out = vec![255u8; 10 * 10 * 4];
        fill_fast_preview_premultiplied_bgra(&transparent, 10, 10, false, &mut transparent_out);
        assert!(transparent_out.iter().all(|&byte| byte == 0));
        Ok(())
    }

    #[test]
    fn wheel_zoom_uses_preview_reuses_composed_cache_and_refines_to_exact_triangle() -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory =
            std::env::temp_dir().join(format!("orbment-pin-zoom-{:?}", unsafe { CoCreateGuid()? }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let image = synthetic_alpha_image(640, 480);
        let id = manager.image_pin(image, Point { x: 40., y: 40. })?;
        let mut scene = Scene::default();
        scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(40., 40., 220., 160.),
            },
            MarkStyle {
                argb: 0xff22aa66,
                fill: true,
                ..Default::default()
            },
        );
        manager.set_scene(&id, scene)?;
        let expected_full = manager.image(&id)?;
        let expected_ocr = manager.ocr_image(&id)?;
        let hwnd = manager.pins[&id].hwnd;

        send_wheel(hwnd, -120, false);
        let (composed_ptr, gen1, first_size) = {
            let state = manager.pins[&id].state.borrow();
            assert!(state.preview_cache.is_some());
            assert!(state.render_cache.is_none());
            let composed = state.composed_cache.as_ref().unwrap();
            (
                composed.image.pixels.as_ptr(),
                state.refine_generation,
                state.expanded_display_size(),
            )
        };
        let mut rect = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut rect)? };
        assert_eq!(
            (
                (rect.right - rect.left) as u32,
                (rect.bottom - rect.top) as u32
            ),
            first_size
        );
        assert_eq!(manager.image(&id)?.pixels, expected_full.pixels);
        assert_eq!(manager.ocr_image(&id)?.pixels, expected_ocr.pixels);

        send_wheel(hwnd, -120, false);
        let (gen2, second_size) = {
            let state = manager.pins[&id].state.borrow();
            assert!(state.preview_cache.is_some());
            assert_eq!(
                state.composed_cache.as_ref().unwrap().image.pixels.as_ptr(),
                composed_ptr
            );
            assert!(state.refine_generation > gen1);
            (state.refine_generation, state.expanded_display_size())
        };
        assert_ne!(second_size, first_size);

        manager.pins[&id].state.borrow_mut().info.opacity_pct = 80.;
        send_wheel(hwnd, -120, true);
        {
            let state = manager.pins[&id].state.borrow();
            assert_eq!(state.info.opacity_pct, 75.);
            assert!(state.preview_cache.is_some());
            assert_eq!(state.refine_generation, gen2);
        }

        let worker = manager.pins[&id].state.borrow().refine.clone();
        unsafe {
            SendMessageW(
                hwnd,
                WM_TIMER,
                Some(WPARAM(REFINE_TIMER_ID)),
                Some(LPARAM(0)),
            );
        }
        assert!(wait_for_refine_ready(&worker, Duration::from_secs(5)));
        drain_posted_refine_messages(hwnd);
        unsafe {
            SendMessageW(hwnd, REFINE_READY_MESSAGE, Some(WPARAM(0)), Some(LPARAM(0)));
        }

        let expected_refined = {
            let state = manager.pins[&id].state.borrow();
            let composed = state.composed_cache.as_ref().unwrap().image.as_ref();
            reference_triangle_resize(composed, second_size.0, second_size.1)?
        };
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.preview_cache.is_none());
            let cache = state.render_cache.as_ref().unwrap();
            assert_eq!((cache.image.width, cache.image.height), second_size);
            assert_eq!(cache.image.pixels, expected_refined.pixels);
        }
        assert!(wait_for_worker_idle(&worker, Duration::from_secs(5)));
        assert_eq!(manager.image(&id)?.pixels, expected_full.pixels);

        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn stale_refinement_does_not_overwrite_newer_transform_and_lifecycle_never_sticks_blurry()
    -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("orbment-pin-stale-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let id = manager.image_pin(synthetic_alpha_image(640, 480), Point { x: 50., y: 50. })?;
        let hwnd = manager.pins[&id].hwnd;

        send_wheel(hwnd, -120, false);
        let (stale_gen, stale_content, stale_key) = {
            let state = manager.pins[&id].state.borrow();
            let preview = state.preview_cache.as_ref().unwrap();
            (
                state.refine_generation,
                preview.content.clone(),
                preview.key.clone(),
            )
        };

        manager.pins[&id]
            .state
            .borrow_mut()
            .change_transform(TransformAction::RotateRight)?;
        let rotated_size = {
            let state = manager.pins[&id].state.borrow();
            assert!(state.preview_cache.is_some());
            assert!(state.refine_generation > stale_gen);
            let size = state.expanded_display_size();
            assert!(size.1 > size.0);
            size
        };

        let worker = manager.pins[&id].state.borrow().refine.clone();
        {
            let mut guard = worker
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.ready = Some(RefineResult {
                generation: stale_gen,
                content: stale_content,
                key: stale_key,
                composed: None,
                image: Arc::new(CapturedImage {
                    width: 4,
                    height: 4,
                    pixels: vec![0; 4 * 4 * 4],
                }),
            });
        }
        unsafe {
            SendMessageW(hwnd, REFINE_READY_MESSAGE, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.render_cache.is_none());
            assert!(state.preview_cache.is_some());
            assert_eq!(state.expanded_display_size(), rotated_size);
        }

        unsafe {
            SendMessageW(
                hwnd,
                WM_TIMER,
                Some(WPARAM(REFINE_TIMER_ID)),
                Some(LPARAM(0)),
            );
        }
        assert!(wait_for_refine_ready(&worker, Duration::from_secs(5)));
        drain_posted_refine_messages(hwnd);
        unsafe {
            SendMessageW(hwnd, REFINE_READY_MESSAGE, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        let expected_rotated = {
            let state = manager.pins[&id].state.borrow();
            let composed = state.composed_cache.as_ref().unwrap().image.as_ref();
            reference_triangle_resize(composed, rotated_size.0, rotated_size.1)?
        };
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.preview_cache.is_none());
            let cache = state.render_cache.as_ref().unwrap();
            assert_eq!((cache.image.width, cache.image.height), rotated_size);
            assert_eq!(cache.image.pixels, expected_rotated.pixels);
        }

        // Collapsing and expanding from preview state must restore a crisp render.
        send_wheel(hwnd, -120, false);
        assert!(manager.pins[&id].state.borrow().preview_cache.is_some());
        manager.pins[&id]
            .state
            .borrow_mut()
            .set_collapsed(hwnd, true)?;
        assert!(manager.pins[&id].state.borrow().preview_cache.is_none());
        manager.pins[&id]
            .state
            .borrow_mut()
            .set_collapsed(hwnd, false)?;
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.preview_cache.is_none());
            assert!(state.render_cache.is_some());
        }

        // Hiding and showing again from preview state must not leave a blurry preview behind.
        send_wheel(hwnd, -120, false);
        assert!(manager.pins[&id].state.borrow().preview_cache.is_some());
        manager.pins[&id].state.borrow_mut().hide_self()?;
        manager.set_visible(&id, true)?;
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.preview_cache.is_none());
            assert!(state.render_cache.is_some());
        }

        // Closing immediately while a background refinement is running must tear down cleanly.
        send_wheel(hwnd, -120, false);
        unsafe {
            SendMessageW(
                hwnd,
                WM_TIMER,
                Some(WPARAM(REFINE_TIMER_ID)),
                Some(LPARAM(0)),
            );
        }
        manager.close(&id)?;
        assert!(!unsafe { IsWindow(Some(hwnd)).as_bool() });
        assert!(
            worker
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .cancelled
        );
        assert!(wait_for_worker_idle(&worker, Duration::from_secs(5)));

        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn direct_transformed_dib_and_scaled_preview_match_reference_byte_for_byte() -> Result<()> {
        for (src_w, src_h) in [(73, 59), (1, 5), (5, 1), (32, 32), (33, 65)] {
            let source = synthetic_alpha_image(src_w, src_h);
            for quarter_turns in 0..4 {
                for flip_horizontal in [false, true] {
                    for flip_vertical in [false, true] {
                        for grayscale in [false, true] {
                            for invert in [false, true] {
                                let transform = PinTransform {
                                    quarter_turns,
                                    flip_horizontal,
                                    flip_vertical,
                                    grayscale,
                                    invert,
                                };
                                let reference = reference_transform(transform, &source);
                                let (w, h) = (reference.width, reference.height);
                                for penetrate in [false, true] {
                                    let mut expected_img = reference.clone();
                                    if penetrate {
                                        draw_penetration_border(&mut expected_img);
                                    }
                                    let expected: Vec<u8> = expected_img
                                        .pixels
                                        .as_chunks::<4>()
                                        .0
                                        .iter()
                                        .flat_map(|&px| premultiply_bgra(px))
                                        .collect();
                                    let mut actual = vec![0u8; expected.len()];
                                    fill_transformed_premultiplied_bgra(
                                        &source,
                                        transform,
                                        penetrate,
                                        &mut actual,
                                    );
                                    assert_eq!(actual, expected);

                                    // Verify scaled transformed preview matches composing first.
                                    if src_w == 73 && src_h == 59 {
                                        let (dst_w, dst_h) =
                                            if w > h { (41, 29) } else { (29, 41) };
                                        let mut expected_scaled =
                                            vec![0u8; dst_w as usize * dst_h as usize * 4];
                                        fill_fast_preview_premultiplied_bgra(
                                            &reference,
                                            dst_w,
                                            dst_h,
                                            penetrate,
                                            &mut expected_scaled,
                                        );
                                        let mut actual_scaled = vec![0u8; expected_scaled.len()];
                                        fill_fast_transformed_preview_premultiplied_bgra(
                                            &source,
                                            transform,
                                            dst_w,
                                            dst_h,
                                            penetrate,
                                            &mut actual_scaled,
                                        );
                                        assert_eq!(actual_scaled, expected_scaled);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Exercise the multi-threaded band splitter on a non-square, non-tile-aligned >1MP image.
        let large = synthetic_alpha_image(1201, 853);
        let src_px = large.pixels.as_chunks::<4>().0;
        for transform in [
            PinTransform {
                quarter_turns: 1,
                ..Default::default()
            },
            PinTransform {
                quarter_turns: 3,
                flip_horizontal: true,
                ..Default::default()
            },
            PinTransform {
                quarter_turns: 1,
                flip_vertical: true,
                grayscale: true,
                invert: true,
                ..Default::default()
            },
            PinTransform {
                quarter_turns: 2,
                flip_horizontal: true,
                ..Default::default()
            },
        ] {
            let (out_w, out_h) = transform.dimensions(large.width, large.height);
            let mut parallel_out = vec![0u8; large.pixels.len()];
            fill_transformed_premultiplied_bgra(&large, transform, true, &mut parallel_out);

            let mut single_out = vec![0u8; large.pixels.len()];
            let single_px = single_out.as_chunks_mut::<4>().0;
            let qt = transform.quarter_turns % 4;
            if qt.is_multiple_of(2) {
                let eff_fh = transform.flip_horizontal ^ (qt == 2);
                let eff_fv = transform.flip_vertical ^ (qt == 2);
                write_transformed_bgra_even_band::<false, false, true>(
                    src_px,
                    single_px,
                    large.width as usize,
                    large.height as usize,
                    0,
                    eff_fh,
                    eff_fv,
                );
            } else {
                let rev_x = (qt == 1) ^ transform.flip_vertical;
                let rev_y = (qt == 3) ^ transform.flip_horizontal;
                if transform.grayscale && transform.invert {
                    write_transformed_bgra_odd_band::<true, true, true>(
                        src_px,
                        single_px,
                        large.width as usize,
                        large.height as usize,
                        0,
                        rev_x,
                        rev_y,
                    );
                } else {
                    write_transformed_bgra_odd_band::<false, false, true>(
                        src_px,
                        single_px,
                        large.width as usize,
                        large.height as usize,
                        0,
                        rev_x,
                        rev_y,
                    );
                }
            }
            draw_penetration_border_pixels(&mut single_out, out_w, out_h);
            assert_eq!(parallel_out, single_out);
        }
        Ok(())
    }

    #[test]
    fn repeated_100pct_rotations_skip_composed_cache_keep_exact_dib_and_cancel_stale_refine()
    -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("orbment-pin-rot100-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let id = manager.image_pin(synthetic_alpha_image(640, 480), Point { x: 40., y: 40. })?;
        let mut scene = Scene::default();
        scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(30., 20., 160., 90.),
            },
            MarkStyle {
                argb: 0xff2080d0,
                fill: true,
                ..Default::default()
            },
        );
        manager.set_scene(&id, scene)?;
        let baseline_full = manager.image(&id)?;
        let baseline_ocr = manager.ocr_image(&id)?;
        let initial_bounds = manager.bounds(&id)?;
        let hwnd = manager.pins[&id].hwnd;

        // Rotate 4 times at 100% (including penetrate border on the 2nd turn) and verify exact DIB.
        for (step, penetrate) in [(1usize, false), (2, true), (3, true), (4, false)] {
            {
                let mut state = manager.pins[&id].state.borrow_mut();
                state.info.penetrate = penetrate;
                state.change_transform(TransformAction::RotateRight)?;
                assert!(state.composed_cache.is_none());
                assert!(state.render_cache.is_none());
                let preview = state.preview_cache.as_ref().unwrap();
                assert!(!preview.needs_refine);
                let expected_dims = if !step.is_multiple_of(2) {
                    (480, 640)
                } else {
                    (640, 480)
                };
                assert_eq!((preview.dib.width, preview.dib.height), expected_dims);

                let (_, base) = state.prepare_base_image()?;
                let mut expected_img = reference_transform(state.transform, &base);
                if penetrate {
                    draw_penetration_border(&mut expected_img);
                }
                let expected_bytes: Vec<u8> = expected_img
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|&px| premultiply_bgra(px))
                    .collect();
                let preview = state.preview_cache.as_ref().unwrap();
                let actual_bytes =
                    unsafe { std::slice::from_raw_parts(preview.dib.bits, expected_bytes.len()) };
                assert_eq!(actual_bytes, expected_bytes.as_slice());

                let sample = Point { x: 123.5, y: 77.25 };
                let display = state.transform.map_point(sample, 640., 480.);
                assert_eq!(state.source_point(display), sample);
            }
            let mut rect = RECT::default();
            unsafe { GetWindowRect(hwnd, &mut rect)? };
            let expected_size = if !step.is_multiple_of(2) {
                (480, 640)
            } else {
                (640, 480)
            };
            assert_eq!(
                (rect.right - rect.left, rect.bottom - rect.top),
                expected_size
            );
        }

        // Full 360-degree cycle has no drift in bounds, export, or OCR.
        assert_eq!(manager.bounds(&id)?, initial_bounds);
        assert_eq!(
            manager.pins[&id].state.borrow().transform,
            PinTransform::default()
        );
        assert_eq!(manager.image(&id)?.pixels, baseline_full.pixels);
        assert_eq!(manager.ocr_image(&id)?.pixels, baseline_ocr.pixels);

        // Same-dimension transforms (flip / grayscale / invert) reuse the existing DIB in place.
        let dib_bits_before = {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.change_transform(TransformAction::RotateRight)?;
            state.preview_cache.as_ref().unwrap().dib.bits
        };
        for action in [
            TransformAction::FlipHorizontal,
            TransformAction::Grayscale,
            TransformAction::Invert,
        ] {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.change_transform(action)?;
            let preview = state.preview_cache.as_ref().unwrap();
            assert!(!preview.needs_refine);
            assert_eq!(preview.dib.bits, dib_bits_before);
        }

        // Opacity changes reuse the 100% exact DIB without regenerating.
        send_wheel(hwnd, -120, true);
        assert_eq!(
            manager.pins[&id]
                .state
                .borrow()
                .preview_cache
                .as_ref()
                .unwrap()
                .dib
                .bits,
            dib_bits_before
        );

        // Stale refinement from a scaled zoom cannot overwrite a newer 100% rotation.
        send_wheel(hwnd, -120, false);
        let (stale_gen, stale_content, stale_key) = {
            let state = manager.pins[&id].state.borrow();
            let preview = state.preview_cache.as_ref().unwrap();
            assert!(preview.needs_refine);
            (
                state.refine_generation,
                preview.content.clone(),
                preview.key.clone(),
            )
        };
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.info.scale_pct = 100.;
            state.change_transform(TransformAction::RotateLeft)?;
            let preview = state.preview_cache.as_ref().unwrap();
            assert!(!preview.needs_refine);
            assert_eq!((preview.dib.width, preview.dib.height), (640, 480));
        }
        let worker = manager.pins[&id].state.borrow().refine.clone();
        {
            let mut guard = worker
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.ready = Some(RefineResult {
                generation: stale_gen,
                content: stale_content,
                key: stale_key,
                composed: None,
                image: Arc::new(CapturedImage {
                    width: 4,
                    height: 4,
                    pixels: vec![0; 4 * 4 * 4],
                }),
            });
        }
        unsafe {
            SendMessageW(hwnd, REFINE_READY_MESSAGE, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.render_cache.is_none());
            let preview = state.preview_cache.as_ref().unwrap();
            assert!(!preview.needs_refine);
            assert_eq!((preview.dib.width, preview.dib.height), (640, 480));
        }

        // Scaled rotation skips sync composed_cache on UI thread, then refines asynchronously.
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.info.scale_pct = 75.;
            state.change_transform(TransformAction::RotateRight)?;
            assert!(state.composed_cache.is_none());
            let preview = state.preview_cache.as_ref().unwrap();
            assert!(preview.needs_refine);
            assert_eq!((preview.dib.width, preview.dib.height), (360, 480));
        }
        unsafe {
            SendMessageW(
                hwnd,
                WM_TIMER,
                Some(WPARAM(REFINE_TIMER_ID)),
                Some(LPARAM(0)),
            );
        }
        assert!(wait_for_refine_ready(&worker, Duration::from_secs(5)));
        drain_posted_refine_messages(hwnd);
        unsafe {
            SendMessageW(hwnd, REFINE_READY_MESSAGE, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.preview_cache.is_none());
            assert!(state.composed_cache.is_some());
            let cache = state.render_cache.as_ref().unwrap();
            assert_eq!((cache.image.width, cache.image.height), (360, 480));
        }
        assert!(wait_for_worker_idle(&worker, Duration::from_secs(5)));

        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    fn send_pointer_no_mods(hwnd: HWND, message: u32, x: i16, y: i16) {
        let packed = u32::from(x as u16) | (u32::from(y as u16) << 16);
        unsafe {
            let mut keyboard = [0u8; 256];
            GetKeyboardState(&mut keyboard).unwrap();
            SetKeyboardState(&[0u8; 256]).unwrap();
            SendMessageW(
                hwnd,
                message,
                Some(WPARAM(0)),
                Some(LPARAM(packed as isize)),
            );
            SetKeyboardState(&keyboard).unwrap();
        }
    }

    #[test]
    fn wheel_drag_and_paint_keep_preview_defer_refine_and_finish_crisp() -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("orbment-pin-drag-zoom-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
        let id = manager.image_pin(synthetic_alpha_image(640, 480), Point { x: 40., y: 40. })?;
        let _ = manager.poll();
        let hwnd = manager.pins[&id].hwnd;

        send_wheel(hwnd, -120, false);
        let (preview_bits, target_size, worker) = {
            let state = manager.pins[&id].state.borrow();
            let preview = state.preview_cache.as_ref().unwrap();
            assert!(preview.needs_refine);
            assert!(state.render_cache.is_none());
            (
                preview.dib.bits,
                state.expanded_display_size(),
                state.refine.clone(),
            )
        };

        // Immediate button down and WM_PAINT must keep the preview and avoid sync refine.
        send_pointer_no_mods(hwnd, WM_LBUTTONDOWN, 20, 20);
        unsafe {
            SendMessageW(hwnd, WM_PAINT, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.drag.is_some());
            assert!(state.render_cache.is_none());
            let preview = state.preview_cache.as_ref().unwrap();
            assert!(preview.needs_refine);
            assert_eq!(preview.dib.bits, preview_bits);
        }

        // Refine timer firing mid-drag defers background work until release.
        unsafe {
            SendMessageW(
                hwnd,
                WM_TIMER,
                Some(WPARAM(REFINE_TIMER_ID)),
                Some(LPARAM(0)),
            );
        }
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.refine_timer_deferred);
            assert!(state.render_cache.is_none());
            let guard = worker
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(!guard.active && guard.pending.is_none());
        }

        // Releasing drag starts background refine.
        send_pointer_no_mods(hwnd, WM_LBUTTONUP, 20, 20);
        assert!(wait_for_refine_ready(&worker, Duration::from_secs(5)));

        // A ready refine result arriving mid-drag is deferred, then applied on release.
        send_pointer_no_mods(hwnd, WM_LBUTTONDOWN, 20, 20);
        unsafe {
            SendMessageW(hwnd, REFINE_READY_MESSAGE, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.drag.is_some());
            assert!(state.render_cache.is_none());
            assert!(state.preview_cache.is_some());
            let guard = worker
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(guard.ready.is_some());
        }
        send_pointer_no_mods(hwnd, WM_LBUTTONUP, 20, 20);
        drain_posted_refine_messages(hwnd);

        let expected = {
            let state = manager.pins[&id].state.borrow();
            let composed = state.composed_cache.as_ref().unwrap().image.as_ref();
            reference_triangle_resize(composed, target_size.0, target_size.1)?
        };
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.drag.is_none());
            assert!(state.preview_cache.is_none());
            let cache = state.render_cache.as_ref().unwrap();
            assert_eq!((cache.image.width, cache.image.height), target_size);
            assert_eq!(cache.image.pixels, expected.pixels);
        }
        assert!(wait_for_worker_idle(&worker, Duration::from_secs(5)));

        // Hide/show marks the static surface for re-presentation on the next WM_PAINT.
        manager.set_visible(&id, false)?;
        manager.set_visible(&id, true)?;
        assert!(
            manager.pins[&id]
                .state
                .borrow()
                .temporary_visibility
                .needs_present
                .get()
        );
        unsafe {
            SendMessageW(hwnd, WM_PAINT, Some(WPARAM(0)), Some(LPARAM(0)));
        }
        assert!(
            !manager.pins[&id]
                .state
                .borrow()
                .temporary_visibility
                .needs_present
                .get()
        );

        // Clicking blank space still clears mark selection and OCR highlight.
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.info.scale_pct = 100.;
            state.scene.add(
                MarkKind::Rectangle {
                    bounds: ui_rect(200., 200., 80., 60.),
                },
                MarkStyle::default(),
            );
            let bounds = orbment_core::ocr::OcrBoundingBox {
                x: 320.,
                y: 40.,
                width: 80.,
                height: 20.,
            };
            state.text_selectable = true;
            let mut selection = PinTextSelection::new(OcrResult {
                text: "Demo".into(),
                lines: vec![orbment_core::ocr::OcrLine {
                    text: "Demo".into(),
                    bounding_box: bounds,
                    words: vec![orbment_core::ocr::OcrWord {
                        text: "Demo".into(),
                        bounding_box: bounds,
                    }],
                }],
            });
            selection.select_word(Point { x: 340., y: 50. }, false);
            state.ocr = Some(selection);
            state.draw(hwnd)?;
            assert!(state.scene.selected().is_some());
            assert!(state.ocr.as_ref().unwrap().selected_range().is_some());
        }
        send_pointer_no_mods(hwnd, WM_LBUTTONDOWN, 10, 10);
        send_pointer_no_mods(hwnd, WM_LBUTTONUP, 10, 10);
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.scene.selected().is_none());
            assert!(state.ocr.as_ref().unwrap().selected_range().is_none());
            let cache = state.render_cache.as_ref().unwrap();
            assert!(cache.key.selected.is_none());
            assert!(cache.key.highlight_range.is_none());
        }

        drop(manager);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn wheel_metadata_coalesces_until_timer_and_flushes_on_hide_and_drop() -> Result<()> {
        let _desktop = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let directory =
            std::env::temp_dir().join(format!("orbment-pin-meta-{:?}", unsafe { CoCreateGuid()? }));
        let (id, final_scale) = {
            let mut manager = PinManager::new(&directory, Rc::new(D2dContext::new()?))?;
            let id =
                manager.image_pin(synthetic_alpha_image(320, 240), Point { x: 40., y: 40. })?;
            let _ = manager.poll();
            let hwnd = manager.pins[&id].hwnd;
            let stored_scale = |manager: &PinManager| -> Result<f64> {
                Ok(manager.db.query_row(
                    "SELECT scale_pct FROM pin_records WHERE id=?1",
                    [&id],
                    |row| row.get(0),
                )?)
            };

            send_wheel(hwnd, -120, false);
            send_wheel(hwnd, -120, false);
            let zoomed = manager.pins[&id].state.borrow().info.scale_pct;
            assert!(manager.pins[&id].state.borrow().meta_dirty_pending.get());
            assert!(manager.poll().is_empty());
            assert_eq!(stored_scale(&manager)?, 100.0);

            unsafe {
                SendMessageW(
                    hwnd,
                    WM_TIMER,
                    Some(WPARAM(META_FLUSH_TIMER_ID)),
                    Some(LPARAM(0)),
                );
            }
            assert!(manager.poll().is_empty());
            assert!(!manager.pins[&id].state.borrow().meta_dirty_pending.get());
            assert_eq!(stored_scale(&manager)?, zoomed);

            // Hiding flushes pending wheel metadata immediately.
            send_wheel(hwnd, 120, false);
            let hidden_scale = manager.pins[&id].state.borrow().info.scale_pct;
            manager.set_visible(&id, false)?;
            assert!(!manager.pins[&id].state.borrow().meta_dirty_pending.get());
            assert_eq!(stored_scale(&manager)?, hidden_scale);

            // Dropping the manager without polling still persists pending wheel metadata.
            manager.set_visible(&id, true)?;
            send_wheel(hwnd, 120, false);
            let final_scale = manager.pins[&id].state.borrow().info.scale_pct;
            assert!(manager.pins[&id].state.borrow().meta_dirty_pending.get());
            drop(manager);
            (id, final_scale)
        };

        let db = orbment_core::db::open(&directory)?;
        let persisted: f64 = db.query_row(
            "SELECT scale_pct FROM pin_records WHERE id=?1",
            [&id],
            |row| row.get(0),
        )?;
        assert_eq!(persisted, final_scale);
        drop(db);
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }
}
