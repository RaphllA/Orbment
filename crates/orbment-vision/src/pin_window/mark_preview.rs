//! Gesture-scoped incremental annotation preview for static layered pins.
//! Caches a premultiplied BGRA underlay and working frame in source image coordinates,
//! updates only old/new dirty regions per pointer move, and projects only the affected
//! rectangles into the visible viewport DIB.
use super::*;
use crate::{
    canvas_mark::{
        MaskClose, draw_mark_preview_with_overlays_bgra, draw_overlay_marks_bgra, mark_label_bgra,
    },
    capture_overlay::{PreviewGeometry, overlay_bounds},
};

const PENETRATE_BORDER: [u8; 4] = [0, 130, 255, 255];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PixelBox {
    pub(super) left: u32,
    pub(super) top: u32,
    pub(super) right: u32,
    pub(super) bottom: u32,
}

impl PixelBox {
    fn width(self) -> u32 {
        self.right - self.left
    }

    fn height(self) -> u32 {
        self.bottom - self.top
    }

    fn contains_box(self, other: Self) -> bool {
        self.left <= other.left
            && self.top <= other.top
            && self.right >= other.right
            && self.bottom >= other.bottom
    }

    fn clip(area: Rect, width: u32, height: u32) -> Option<Self> {
        let left = area.x.floor().clamp(0.0, f64::from(width)) as u32;
        let top = area.y.floor().clamp(0.0, f64::from(height)) as u32;
        let right = (area.x + area.width).ceil().clamp(0.0, f64::from(width)) as u32;
        let bottom = (area.y + area.height).ceil().clamp(0.0, f64::from(height)) as u32;
        (right > left && bottom > top).then_some(Self {
            left,
            top,
            right,
            bottom,
        })
    }

    fn transform(self, transform: PinTransform, src_w: u32, src_h: u32) -> Self {
        let qt = transform.quarter_turns % 4;
        if qt.is_multiple_of(2) {
            let eff_fh = transform.flip_horizontal ^ (qt == 2);
            let eff_fv = transform.flip_vertical ^ (qt == 2);
            let (left, right) = if eff_fh {
                (src_w - self.right, src_w - self.left)
            } else {
                (self.left, self.right)
            };
            let (top, bottom) = if eff_fv {
                (src_h - self.bottom, src_h - self.top)
            } else {
                (self.top, self.bottom)
            };
            Self {
                left,
                top,
                right,
                bottom,
            }
        } else {
            let rev_x = (qt == 1) ^ transform.flip_vertical;
            let rev_y = (qt == 3) ^ transform.flip_horizontal;
            let (left, right) = if rev_x {
                (src_h - self.bottom, src_h - self.top)
            } else {
                (self.top, self.bottom)
            };
            let (top, bottom) = if rev_y {
                (src_w - self.right, src_w - self.left)
            } else {
                (self.left, self.right)
            };
            Self {
                left,
                top,
                right,
                bottom,
            }
        }
    }
}

#[inline(always)]
fn nearest_index(coord: u64, src_len: u32, full_len: u32) -> u32 {
    ((coord * 2 + 1) * u64::from(src_len) / (u64::from(full_len) * 2)).min(u64::from(src_len - 1))
        as u32
}

fn project_axis(
    t0: u32,
    t1: u32,
    trans_len: u32,
    full_len: u32,
    view_origin: u32,
    view_len: u32,
) -> Option<(u32, u32)> {
    if t0 >= t1 || trans_len == 0 || full_len == 0 || view_len == 0 {
        return None;
    }
    if trans_len == full_len {
        let lo = t0.max(view_origin);
        let hi = t1.min(view_origin.saturating_add(view_len));
        return (lo < hi).then(|| (lo - view_origin, hi - view_origin));
    }
    let g_lo = u64::from(view_origin);
    let g_hi = g_lo + u64::from(view_len);
    if nearest_index(g_hi - 1, trans_len, full_len) < t0
        || nearest_index(g_lo, trans_len, full_len) >= t1
    {
        return None;
    }
    let mut start =
        (u64::from(t0) * u64::from(full_len) / u64::from(trans_len)).clamp(g_lo, g_hi - 1);
    while start > g_lo && nearest_index(start - 1, trans_len, full_len) >= t0 {
        start -= 1;
    }
    while start < g_hi && nearest_index(start, trans_len, full_len) < t0 {
        start += 1;
    }
    let mut end = if t1 >= trans_len {
        g_hi
    } else {
        (u64::from(t1) * u64::from(full_len))
            .div_ceil(u64::from(trans_len))
            .clamp(start, g_hi)
    };
    while end < g_hi && nearest_index(end, trans_len, full_len) < t1 {
        end += 1;
    }
    while end > start && nearest_index(end - 1, trans_len, full_len) >= t1 {
        end -= 1;
    }
    (start < end).then_some(((start - g_lo) as u32, (end - g_lo) as u32))
}

#[inline(always)]
fn transform_premul_pixel<const GRAY: bool, const INVERT: bool>(mut pixel: [u8; 4]) -> [u8; 4] {
    if GRAY {
        let a = pixel[3];
        let luma = ((u32::from(pixel[0]) * 114
            + u32::from(pixel[1]) * 587
            + u32::from(pixel[2]) * 299
            + 500)
            / 1000)
            .min(u32::from(a)) as u8;
        let value = if INVERT { a.saturating_sub(luma) } else { luma };
        pixel[0] = value;
        pixel[1] = value;
        pixel[2] = value;
    } else if INVERT {
        let a = pixel[3];
        pixel[0] = a.saturating_sub(pixel[0]);
        pixel[1] = a.saturating_sub(pixel[1]);
        pixel[2] = a.saturating_sub(pixel[2]);
    }
    pixel
}

fn draw_penetrate_border_region(
    dst_pixels: &mut [[u8; 4]],
    view: View,
    full: (u32, u32),
    region: PixelBox,
) {
    let gx0 = view.x.saturating_add(region.left);
    let gx1 = view.x.saturating_add(region.right);
    let gy0 = view.y.saturating_add(region.top);
    let gy1 = view.y.saturating_add(region.bottom);
    let right_edge = full.0.saturating_sub(3);
    let bottom_edge = full.1.saturating_sub(3);
    if gx0 >= 3 && gx1 <= right_edge && gy0 >= 3 && gy1 <= bottom_edge {
        return;
    }
    let width = region.width() as usize;
    let view_w = view.width as usize;
    let left_fill = 3u32.saturating_sub(gx0).min(region.width()) as usize;
    let right_start = right_edge.saturating_sub(gx0).min(region.width()) as usize;
    for vy in region.top..region.bottom {
        let gy = view.y.saturating_add(vy);
        let row_start = vy as usize * view_w + region.left as usize;
        let row = &mut dst_pixels[row_start..row_start + width];
        if gy < 3 || gy >= bottom_edge {
            row.fill(PENETRATE_BORDER);
        } else {
            row[..left_fill].fill(PENETRATE_BORDER);
            row[right_start..].fill(PENETRATE_BORDER);
        }
    }
}

struct NoticeSprite {
    x: i32,
    y: i32,
    pixels: CapturedImage,
}

impl NoticeSprite {
    fn from_straight(mut image: CapturedImage, x: i32, y: i32) -> Self {
        crate::canvas_mark::premultiply_bgra_pixels(&mut image.pixels);
        Self {
            x,
            y,
            pixels: image,
        }
    }

    fn composite_region(&self, dst_pixels: &mut [[u8; 4]], view_w: usize, region: PixelBox) {
        let x0 = self.x.max(region.left as i32);
        let y0 = self.y.max(region.top as i32);
        let x1 = (self.x + self.pixels.width as i32).min(region.right as i32);
        let y1 = (self.y + self.pixels.height as i32).min(region.bottom as i32);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let src_w = self.pixels.width as usize;
        let src_px = self.pixels.pixels.as_chunks::<4>().0;
        let count = (x1 - x0) as usize;
        let sx0 = (x0 - self.x) as usize;
        for dy in y0..y1 {
            let sy = (dy - self.y) as usize;
            let src_row = &src_px[sy * src_w + sx0..sy * src_w + sx0 + count];
            let dst_start = dy as usize * view_w + x0 as usize;
            for (dst, &src) in dst_pixels[dst_start..dst_start + count]
                .iter_mut()
                .zip(src_row)
            {
                let a = u32::from(src[3]);
                if a == 0 {
                    continue;
                }
                if a == 255 {
                    *dst = src;
                    continue;
                }
                let inv = 255 - a;
                for (d, &s) in dst.iter_mut().zip(&src) {
                    *d = (u32::from(s) + (u32::from(*d) * inv + 127) / 255).min(255) as u8;
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Projection {
    transform: PinTransform,
    full: (u32, u32),
    view: View,
    penetrate: bool,
}

impl Projection {
    fn project_box(self, src_box: PixelBox, src_size: (u32, u32)) -> Option<PixelBox> {
        let trans_box = src_box.transform(self.transform, src_size.0, src_size.1);
        let (trans_w, trans_h) = self.transform.dimensions(src_size.0, src_size.1);
        let (left, right) = project_axis(
            trans_box.left,
            trans_box.right,
            trans_w,
            self.full.0,
            self.view.x,
            self.view.width,
        )?;
        let (top, bottom) = project_axis(
            trans_box.top,
            trans_box.bottom,
            trans_h,
            self.full.1,
            self.view.y,
            self.view.height,
        )?;
        Some(PixelBox {
            left,
            top,
            right,
            bottom,
        })
    }

    fn project_region_impl<const GRAY: bool, const INVERT: bool>(
        self,
        frame: &CapturedImage,
        dst_box: PixelBox,
        dst_pixels: &mut [[u8; 4]],
    ) {
        let src_w = frame.width as usize;
        let src_h = frame.height as usize;
        let view_w = self.view.width as usize;
        let box_w = dst_box.width() as usize;
        if src_w == 0 || src_h == 0 || box_w == 0 || dst_box.height() == 0 {
            return;
        }
        let src_px = frame.pixels.as_chunks::<4>().0;
        let (trans_w, trans_h) = self.transform.dimensions(frame.width, frame.height);
        if self.transform.is_identity() && self.full == (frame.width, frame.height) {
            let sx0 = (self.view.x + dst_box.left) as usize;
            for vy in dst_box.top..dst_box.bottom {
                let sy = (self.view.y + vy) as usize;
                let src_start = sy * src_w + sx0;
                let dst_start = vy as usize * view_w + dst_box.left as usize;
                dst_pixels[dst_start..dst_start + box_w]
                    .copy_from_slice(&src_px[src_start..src_start + box_w]);
            }
            return;
        }
        let qt = self.transform.quarter_turns % 4;
        if qt.is_multiple_of(2) {
            let eff_fh = self.transform.flip_horizontal ^ (qt == 2);
            let eff_fv = self.transform.flip_vertical ^ (qt == 2);
            let sx_map: Vec<usize> = (dst_box.left..dst_box.right)
                .map(|vx| {
                    let tx =
                        nearest_index(u64::from(self.view.x + vx), trans_w, self.full.0) as usize;
                    if eff_fh { src_w - 1 - tx } else { tx }
                })
                .collect();
            let mut prev_sy = None;
            for vy in dst_box.top..dst_box.bottom {
                let ty = nearest_index(u64::from(self.view.y + vy), trans_h, self.full.1) as usize;
                let sy = if eff_fv { src_h - 1 - ty } else { ty };
                let dst_start = vy as usize * view_w + dst_box.left as usize;
                if prev_sy == Some(sy) {
                    let prev_start = (vy as usize - 1) * view_w + dst_box.left as usize;
                    dst_pixels.copy_within(prev_start..prev_start + box_w, dst_start);
                    continue;
                }
                prev_sy = Some(sy);
                let src_row = &src_px[sy * src_w..(sy + 1) * src_w];
                for (out, &sx) in dst_pixels[dst_start..dst_start + box_w]
                    .iter_mut()
                    .zip(&sx_map)
                {
                    *out = transform_premul_pixel::<GRAY, INVERT>(src_row[sx]);
                }
            }
        } else {
            let rev_x = (qt == 1) ^ self.transform.flip_vertical;
            let rev_y = (qt == 3) ^ self.transform.flip_horizontal;
            let sy_map: Vec<usize> = (dst_box.left..dst_box.right)
                .map(|vx| {
                    let tx =
                        nearest_index(u64::from(self.view.x + vx), trans_w, self.full.0) as usize;
                    if rev_x { src_h - 1 - tx } else { tx }
                })
                .collect();
            let mut prev_sx = None;
            for vy in dst_box.top..dst_box.bottom {
                let ty = nearest_index(u64::from(self.view.y + vy), trans_h, self.full.1) as usize;
                let sx = if rev_y { src_w - 1 - ty } else { ty };
                let dst_start = vy as usize * view_w + dst_box.left as usize;
                if prev_sx == Some(sx) {
                    let prev_start = (vy as usize - 1) * view_w + dst_box.left as usize;
                    dst_pixels.copy_within(prev_start..prev_start + box_w, dst_start);
                    continue;
                }
                prev_sx = Some(sx);
                for (out, &sy) in dst_pixels[dst_start..dst_start + box_w]
                    .iter_mut()
                    .zip(&sy_map)
                {
                    *out = transform_premul_pixel::<GRAY, INVERT>(src_px[sy * src_w + sx]);
                }
            }
        }
    }

    fn project_region(
        self,
        frame: &CapturedImage,
        notice: Option<&NoticeSprite>,
        dst_box: PixelBox,
        dst_pixels: &mut [[u8; 4]],
    ) {
        match (self.transform.grayscale, self.transform.invert) {
            (false, false) => self.project_region_impl::<false, false>(frame, dst_box, dst_pixels),
            (true, false) => self.project_region_impl::<true, false>(frame, dst_box, dst_pixels),
            (false, true) => self.project_region_impl::<false, true>(frame, dst_box, dst_pixels),
            (true, true) => self.project_region_impl::<true, true>(frame, dst_box, dst_pixels),
        }
        if self.penetrate {
            draw_penetrate_border_region(dst_pixels, self.view, self.full, dst_box);
        }
        if let Some(sprite) = notice {
            sprite.composite_region(dst_pixels, self.view.width as usize, dst_box);
        }
    }
}

fn is_opaque(image: &CapturedImage) -> bool {
    image.pixels.as_chunks::<4>().0.iter().all(|p| p[3] == 255)
}

fn premultiply_image(image: &CapturedImage) -> CapturedImage {
    let mut pixels = image.pixels.clone();
    crate::canvas_mark::premultiply_bgra_pixels(&mut pixels);
    CapturedImage {
        width: image.width,
        height: image.height,
        pixels,
    }
}

fn source_box(b: windows::Win32::Graphics::Direct3D11::D3D11_BOX) -> PixelBox {
    PixelBox {
        left: b.left,
        top: b.top,
        right: b.right,
        bottom: b.bottom,
    }
}

fn restore_regions(frame: &mut CapturedImage, underlay: &CapturedImage, regions: &[PixelBox]) {
    let stride = frame.width as usize * 4;
    for area in regions {
        let x0 = area.left as usize * 4;
        let x1 = area.right as usize * 4;
        for y in area.top as usize..area.bottom as usize {
            let row = y * stride;
            frame.pixels[row + x0..row + x1].copy_from_slice(&underlay.pixels[row + x0..row + x1]);
        }
    }
}

enum Underlay {
    Shared(Arc<CapturedImage>),
    Owned(CapturedImage),
}

impl Underlay {
    fn image(&self) -> &CapturedImage {
        match self {
            Self::Shared(image) => image,
            Self::Owned(image) => image,
        }
    }
}

struct OverlayEntry {
    mark: Mark,
    bounds: Option<PixelBox>,
    label: Option<tiny_skia::Pixmap>,
}

#[derive(Clone, PartialEq)]
struct LabelKey {
    text: String,
    font: FontStyle,
    argb: u32,
}

#[derive(Default)]
struct LabelCache {
    cached: Option<(LabelKey, tiny_skia::Pixmap)>,
}

impl LabelCache {
    fn resolve(&mut self, mark: &Mark) -> Result<Option<&tiny_skia::Pixmap>> {
        let key = match &mark.kind {
            MarkKind::Text { text, .. } => LabelKey {
                text: text.clone(),
                font: mark.style.font.clone(),
                argb: mark.style.argb,
            },
            MarkKind::Arrow {
                comment: Some(comment),
                ..
            }
            | MarkKind::Polyline {
                comment: Some(comment),
                ..
            } if !comment.text.is_empty() => LabelKey {
                text: comment.text.clone(),
                font: comment.font.clone(),
                argb: mark.style.argb,
            },
            _ => {
                self.cached = None;
                return Ok(None);
            }
        };
        if !self.cached.as_ref().is_some_and(|(k, _)| *k == key) {
            let Some(pixmap) = mark_label_bgra(mark)? else {
                self.cached = None;
                return Ok(None);
            };
            self.cached = Some((key, pixmap));
        }
        Ok(self.cached.as_ref().map(|(_, pixmap)| pixmap))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionMode {
    NewMark {
        base_scene_revision: u64,
    },
    EditMark {
        mark_id: u64,
        mark_index: usize,
        mark_count: usize,
    },
}

#[derive(Clone, PartialEq)]
struct SessionKey {
    image_revision: u64,
    transform: PinTransform,
    full_size: (u32, u32),
    view: View,
    penetrate: bool,
    preview_unmasked: bool,
    notice: Option<PrivacyNotice>,
    mode: SessionMode,
}

pub(super) struct PinMarkPreview {
    key: SessionKey,
    projection: Projection,
    underlay: Underlay,
    frame: CapturedImage,
    eraser_source: Option<Arc<CapturedImage>>,
    overlays: Vec<OverlayEntry>,
    label_cache: LabelCache,
    notice: Option<NoticeSprite>,
    prev_regions: Vec<PixelBox>,
    dib: Dib,
}

impl PinMarkPreview {
    pub(super) fn dib(&self) -> &Dib {
        &self.dib
    }

    fn init(
        key: SessionKey,
        underlay: Underlay,
        over: &[Mark],
        notice: Option<NoticeSprite>,
        dib: Dib,
    ) -> Result<Self> {
        let (src_w, src_h) = (underlay.image().width, underlay.image().height);
        let mut overlays = Vec::with_capacity(over.len());
        for mark in over {
            let label = mark_label_bgra(mark)?;
            let bounds = overlay_bounds(
                mark,
                label.as_ref(),
                ui_rect(0., 0., src_w as f64, src_h as f64),
            )
            .map(source_box);
            overlays.push(OverlayEntry {
                mark: mark.clone(),
                bounds,
                label,
            });
        }
        let frame = underlay.image().clone();
        let projection = Projection {
            transform: key.transform,
            full: key.full_size,
            view: key.view,
            penetrate: key.penetrate,
        };
        Ok(Self {
            key,
            projection,
            underlay,
            frame,
            eraser_source: None,
            overlays,
            label_cache: LabelCache::default(),
            notice,
            prev_regions: Vec::new(),
            dib,
        })
    }

    // Repainting translucent upper layers onto a previous frame without
    // first clearing their whole coverage would build up opacity.
    fn restore_overlays(&mut self) {
        for entry in &self.overlays {
            if let Some(b) = entry.bounds {
                restore_regions(&mut self.frame, self.underlay.image(), &[b]);
            }
        }
    }

    fn paint_mark_into_frame(
        &mut self,
        mark: &Mark,
        selected: bool,
    ) -> Result<(Vec<PixelBox>, Vec<PixelBox>)> {
        let clip_size = (self.frame.width, self.frame.height);
        self.restore_overlays();
        let label = self.label_cache.resolve(mark)?;
        let new_regions: Vec<_> = PreviewGeometry {
            mark,
            label,
            selected,
            clip: ui_rect(0., 0., clip_size.0 as f64, clip_size.1 as f64),
        }
        .regions()
        .into_iter()
        .map(source_box)
        .collect();
        let prev = std::mem::take(&mut self.prev_regions);
        if !prev.is_empty() {
            restore_regions(&mut self.frame, self.underlay.image(), &prev);
        }
        if let (Some(original), MarkKind::Eraser { points }) = (&self.eraser_source, &mark.kind) {
            if let Some(area) = new_regions.first() {
                // A new eraser stroke is always above the committed marks.
                let width = area.width();
                let height = area.height();
                let mut mask =
                    tiny_skia::Pixmap::new(width, height).context("Invalid eraser bounds")?;
                let local: Vec<_> = points
                    .iter()
                    .map(|p| Point {
                        x: p.x - f64::from(area.left),
                        y: p.y - f64::from(area.top),
                    })
                    .collect();
                crate::canvas_mark::paint_eraser_mask(&mut mask, &local, &mark.style);
                let stride = self.frame.width as usize;
                let dst = self.frame.pixels.as_chunks_mut::<4>().0;
                let src = original.pixels.as_chunks::<4>().0;
                for (y, row) in mask.pixels().chunks_exact(width as usize).enumerate() {
                    let offset = (area.top as usize + y) * stride + area.left as usize;
                    for (x, pixel) in row.iter().enumerate() {
                        if pixel.alpha() != 0 {
                            let i = offset + x;
                            crate::canvas_mark::erase_pixel(
                                &mut dst[i],
                                &premultiply_bgra(src[i]),
                                pixel.alpha(),
                            );
                        }
                    }
                }
            }
        } else {
            let overlays = self
                .overlays
                .iter()
                .map(|entry| (&entry.mark, entry.label.as_ref()));
            draw_mark_preview_with_overlays_bgra(
                &mut self.frame,
                clip_size,
                mark,
                label,
                overlays,
                selected,
            )?;
        }
        self.prev_regions.clone_from(&new_regions);
        Ok((prev, new_regions))
    }

    fn apply_initial(
        &mut self,
        mark: &Mark,
        selected: bool,
        dib_clean: bool,
        old_close_box: Option<PixelBox>,
    ) -> Result<()> {
        let (_, new_regions) = self.paint_mark_into_frame(mark, selected)?;
        if dib_clean {
            if let Some(sprite) = &self.notice
                && let Some(notice_box) = PixelBox::clip(
                    ui_rect(
                        f64::from(sprite.x),
                        f64::from(sprite.y),
                        f64::from(sprite.pixels.width),
                        f64::from(sprite.pixels.height),
                    ),
                    self.dib.width,
                    self.dib.height,
                )
            {
                let len = self.dib.width as usize * self.dib.height as usize * 4;
                // SAFETY: PinMarkPreview exclusively owns this top-down 32-bit DIB.
                let bytes = unsafe { std::slice::from_raw_parts_mut(self.dib.bits, len) };
                sprite.composite_region(
                    bytes.as_chunks_mut::<4>().0,
                    self.dib.width as usize,
                    notice_box,
                );
            }
            self.project_source_regions(&new_regions, old_close_box);
        } else {
            let full_box = PixelBox {
                left: 0,
                top: 0,
                right: self.dib.width,
                bottom: self.dib.height,
            };
            let len = self.dib.width as usize * self.dib.height as usize * 4;
            // SAFETY: PinMarkPreview exclusively owns this top-down 32-bit DIB.
            let bytes = unsafe { std::slice::from_raw_parts_mut(self.dib.bits, len) };
            self.projection.project_region(
                &self.frame,
                self.notice.as_ref(),
                full_box,
                bytes.as_chunks_mut::<4>().0,
            );
        }
        Ok(())
    }

    fn update(&mut self, mark: &Mark, selected: bool) -> Result<()> {
        let (prev, new_regions) = self.paint_mark_into_frame(mark, selected)?;
        let mut dirty = prev;
        dirty.extend(new_regions);
        self.project_source_regions(&dirty, None);
        Ok(())
    }

    fn clear_active(&mut self) -> Result<()> {
        if self.prev_regions.is_empty() {
            return Ok(());
        }
        let prev = std::mem::take(&mut self.prev_regions);
        restore_regions(&mut self.frame, self.underlay.image(), &prev);
        if !self.overlays.is_empty() {
            let clip_size = (self.frame.width, self.frame.height);
            self.restore_overlays();
            let active = self
                .overlays
                .iter()
                .map(|entry| (&entry.mark, entry.label.as_ref()));
            draw_overlay_marks_bgra(&mut self.frame, clip_size, active)?;
        }
        self.project_source_regions(&prev, None);
        Ok(())
    }

    fn project_source_regions(&mut self, src_regions: &[PixelBox], extra_dst: Option<PixelBox>) {
        let src_size = (self.frame.width, self.frame.height);
        let mut dst_boxes: Vec<PixelBox> = Vec::with_capacity(src_regions.len() + 1);
        for &area in src_regions {
            if let Some(dst_box) = self.projection.project_box(area, src_size)
                && !dst_boxes
                    .iter()
                    .any(|existing| existing.contains_box(dst_box))
            {
                dst_boxes.push(dst_box);
            }
        }
        if let Some(extra) = extra_dst
            && !dst_boxes
                .iter()
                .any(|existing| existing.contains_box(extra))
        {
            dst_boxes.push(extra);
        }
        if dst_boxes.is_empty() {
            return;
        }
        let len = self.dib.width as usize * self.dib.height as usize * 4;
        // SAFETY: PinMarkPreview exclusively owns this top-down 32-bit DIB.
        let bytes = unsafe { std::slice::from_raw_parts_mut(self.dib.bits, len) };
        let pixels = bytes.as_chunks_mut::<4>().0;
        for dst_box in dst_boxes {
            self.projection
                .project_region(&self.frame, self.notice.as_ref(), dst_box, pixels);
        }
    }
}

impl PinState {
    fn build_underlay(&self, under: &[Mark], mode: SessionMode) -> Result<Underlay> {
        if matches!(mode, SessionMode::NewMark { .. })
            && let Some(base) = &self.base_cache
            && base.content.image_revision == self.image_revision
            && base.content.scene_revision == self.scene.revision()
            && base.content.selected.is_none()
            && base.content.highlight_range.is_none()
            && base.content.editor.is_none()
            && base.content.pending_points == 0
        {
            return Ok(if is_opaque(&base.image) {
                Underlay::Shared(Arc::clone(&base.image))
            } else {
                Underlay::Owned(premultiply_image(&base.image))
            });
        }
        if under.is_empty() && is_opaque(&self.image) {
            return Ok(Underlay::Shared(Arc::clone(&self.image)));
        }
        Ok(Underlay::Owned(Scene::render_premultiplied_bgra(
            under,
            &self.image,
            None,
            None,
        )?))
    }

    fn take_session_dib(
        &mut self,
        mode: SessionMode,
        full_size: (u32, u32),
        view: View,
        active_mark: &Mark,
    ) -> Result<(Dib, bool, Option<PixelBox>)> {
        let trans_size = self.image_dimensions();
        let can_reuse_pixels = |key: &PinRenderKey| -> bool {
            key.view == self.viewport
                && key.width == full_size.0
                && key.height == full_size.1
                && key.penetrate == self.info.penetrate
                && key.transform == self.transform
                && key.scene_revision == self.scene.revision()
                && key.highlight_range.is_none()
                && match mode {
                    SessionMode::NewMark { .. } => {
                        full_size == trans_size && key.selected.is_none()
                    }
                    SessionMode::EditMark { mark_id, .. } => {
                        full_size == trans_size
                            && (key.selected.is_none() || key.selected == Some(mark_id))
                    }
                }
        };
        let old_close_box = (|| -> Option<PixelBox> {
            let b = active_mark.mosaic_box()?;
            let visible = Rect::from_points(
                self.screen_mark_point(Point { x: b.x, y: b.y }),
                self.screen_mark_point(Point {
                    x: b.x + b.width,
                    y: b.y + b.height,
                }),
            );
            let close = MaskClose::place(visible, f64::from(full_size.0), f64::from(full_size.1))?;
            let (vx, vy) = self.view_offset();
            PixelBox::clip(
                ui_rect(
                    close.0.x - f64::from(vx) - 13.0,
                    close.0.y - f64::from(vy) - 13.0,
                    27.0,
                    27.0,
                ),
                view.width,
                view.height,
            )
        })();
        if self.render_cache.as_ref().is_some_and(|cache| {
            cache.editor.is_none()
                && cache.pending_points == 0
                && can_reuse_pixels(&cache.key)
                && cache
                    .dib
                    .as_ref()
                    .is_some_and(|d| d.width == view.width && d.height == view.height)
        }) && let Some(cache) = self.render_cache.take()
            && let Some(dib) = cache.dib
        {
            let had_selected = cache.key.selected.is_some();
            self.preview_cache = None;
            return Ok((dib, true, had_selected.then_some(old_close_box).flatten()));
        }
        if self.preview_cache.as_ref().is_some_and(|preview| {
            preview.content.image_revision == self.image_revision
                && preview.content.editor.is_none()
                && preview.content.pending_points == 0
                && can_reuse_pixels(&preview.key)
                && preview.dib.width == view.width
                && preview.dib.height == view.height
        }) && let Some(preview) = self.preview_cache.take()
        {
            let had_selected = preview.key.selected.is_some();
            self.render_cache = None;
            return Ok((
                preview.dib,
                true,
                had_selected.then_some(old_close_box).flatten(),
            ));
        }
        let dib = match self.take_reusable_dib(view.width, view.height) {
            Some(dib) => dib,
            None => Dib::new(view.width, view.height)?,
        };
        Ok((dib, false, None))
    }

    pub(super) fn draw_mark_preview(&mut self, hwnd: HWND) -> Result<()> {
        self.invalidate_stale_privacy();
        if self.collapsed
            || self.target.is_some()
            || self.editor.is_some()
            || self
                .ocr
                .as_ref()
                .is_some_and(|ocr| ocr.selected_range().is_some())
        {
            self.clear_mark_preview();
            return self.draw_edit_feedback(hwnd);
        }
        let full_size = self.expanded_display_size();
        if self
            .viewport
            .is_some_and(|v| v.x + v.width > full_size.0 || v.y + v.height > full_size.1)
        {
            self.clear_mark_preview();
            return self.draw_edit_feedback(hwnd);
        }
        self.info.bounds.width = f64::from(full_size.0);
        self.info.bounds.height = f64::from(full_size.1);
        let view = self.viewport.unwrap_or(View {
            x: 0,
            y: 0,
            width: full_size.0,
            height: full_size.1,
        });
        let notice = self.privacy_notice();

        let (mode, active_mark, selected, edit_index) = if self.edit_drag.is_some() {
            let Some(selected_id) = self.scene.selected() else {
                self.clear_mark_preview();
                return self.draw_edit_feedback(hwnd);
            };
            let display_marks = self.scene.display_marks();
            let Some(index) = display_marks.iter().position(|m| m.id == selected_id) else {
                self.clear_mark_preview();
                return self.draw_edit_feedback(hwnd);
            };
            let mark = &display_marks[index];
            let over = &display_marks[index + 1..];
            if !mark.supports_incremental_preview()
                || !over.iter().all(Mark::supports_preview_overlay)
            {
                self.clear_mark_preview();
                return self.draw_edit_feedback(hwnd);
            }
            (
                SessionMode::EditMark {
                    mark_id: selected_id,
                    mark_index: index,
                    mark_count: display_marks.len(),
                },
                mark.clone(),
                true,
                Some(index),
            )
        } else if !self.mark_points.is_empty() {
            let Some(kind) = self.pending_mark() else {
                if let Some(session) = &mut self.mark_preview {
                    session.clear_active()?;
                    let opacity = self.effective_opacity();
                    if let Some(session) = &self.mark_preview {
                        self.present_static_dib(hwnd, &session.dib, opacity)?;
                    }
                }
                return Ok(());
            };
            let mark = self.scene.pending_mark(kind, self.mark_style());
            if !mark.supports_incremental_preview() && !matches!(mark.kind, MarkKind::Eraser { .. })
            {
                self.clear_mark_preview();
                return self.draw_edit_feedback(hwnd);
            }
            (
                SessionMode::NewMark {
                    base_scene_revision: self.scene.revision(),
                },
                mark,
                false,
                None,
            )
        } else {
            self.clear_mark_preview();
            return self.draw_edit_feedback(hwnd);
        };

        let key = SessionKey {
            image_revision: self.image_revision,
            transform: self.transform,
            full_size,
            view,
            penetrate: self.info.penetrate,
            preview_unmasked: self.scene.preview_unmasked(),
            notice,
            mode,
        };

        if let Some(session) = &mut self.mark_preview
            && session.key == key
        {
            session.update(&active_mark, selected)?;
            let opacity = self.effective_opacity();
            if let Some(session) = &self.mark_preview {
                self.present_static_dib(hwnd, &session.dib, opacity)?;
            }
            return Ok(());
        }

        self.cancel_refine();
        self.clear_mark_preview();
        let display_marks = self.scene.display_marks();
        let (under, over): (&[Mark], &[Mark]) = match edit_index {
            Some(index) => (&display_marks[..index], &display_marks[index + 1..]),
            None => (&display_marks[..], &[][..]),
        };
        let underlay = self.build_underlay(under, mode)?;
        let over_owned = over.to_vec();
        drop(display_marks);
        let notice_sprite = match notice {
            Some(notice) => self
                .build_privacy_notice_badge(notice, view.width, view.height)?
                .map(|(badge, x, y)| NoticeSprite::from_straight(badge, x, y)),
            None => None,
        };
        let (dib, dib_clean, old_close_box) =
            self.take_session_dib(mode, full_size, view, &active_mark)?;
        let mut session = PinMarkPreview::init(key, underlay, &over_owned, notice_sprite, dib)?;
        if matches!(active_mark.kind, MarkKind::Eraser { .. }) {
            session.eraser_source = Some(Arc::clone(&self.image));
        }
        session.apply_initial(&active_mark, selected, dib_clean, old_close_box)?;
        let opacity = self.effective_opacity();
        self.present_static_dib(hwnd, &session.dib, opacity)?;
        self.mark_preview = Some(session);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipped_marks_ignore_offscreen_bands_at_native_scale() {
        assert_eq!(project_axis(1, 40, 4096, 4096, 128, 800), None);
        assert_eq!(project_axis(120, 152, 4096, 4096, 128, 800), Some((0, 24)));
        assert_eq!(
            project_axis(912, 1000, 4096, 4096, 128, 800),
            Some((784, 800))
        );
    }

    fn synthetic_alpha(width: u32, height: u32) -> CapturedImage {
        CapturedImage {
            width,
            height,
            pixels: (0..width * height)
                .flat_map(|i| {
                    let x = i % width;
                    let y = i / width;
                    let a = [0, 64, 128, 200, 255][((x + y * 2) % 5) as usize];
                    [
                        ((x * 13 + y * 7) % 251) as u8,
                        ((x * 5 + y * 19 + 11) % 251) as u8,
                        ((x * 23 + y * 3 + 37) % 251) as u8,
                        a,
                    ]
                })
                .collect(),
        }
    }

    fn render_reference_dib(
        marks: &[Mark],
        source: &CapturedImage,
        selected: Option<u64>,
        projection: Projection,
        notice: Option<&NoticeSprite>,
    ) -> Result<Vec<u8>> {
        let frame = Scene::render_premultiplied_bgra(marks, source, None, selected)?;
        let mut out =
            vec![0u8; projection.view.width as usize * projection.view.height as usize * 4];
        let full_box = PixelBox {
            left: 0,
            top: 0,
            right: projection.view.width,
            bottom: projection.view.height,
        };
        projection.project_region(&frame, notice, full_box, out.as_chunks_mut::<4>().0);
        Ok(out)
    }

    fn dib_bytes(dib: &Dib) -> Vec<u8> {
        let len = dib.width as usize * dib.height as usize * 4;
        unsafe { std::slice::from_raw_parts(dib.bits, len) }.to_vec()
    }

    #[test]
    fn incremental_preview_matches_full_render_across_zorder_alpha_transforms_and_viewport()
    -> Result<()> {
        let source = synthetic_alpha(120, 96);
        let mut scene = Scene::default();
        scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(6.0, 6.0, 48.0, 40.0),
            },
            MarkStyle {
                argb: 0xb03060e0,
                fill: true,
                ..Default::default()
            },
        );
        let active_id = scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(20.0, 18.0, 50.0, 36.0),
            },
            MarkStyle {
                argb: 0x90e03020,
                width: 4.0,
                ..Default::default()
            },
        );
        scene.add(
            MarkKind::Highlighter {
                points: vec![Point { x: 10.0, y: 28.0 }, Point { x: 110.0, y: 42.0 }],
            },
            MarkStyle {
                argb: 0x60ffee33,
                width: 12.0,
                ..Default::default()
            },
        );
        scene.add(
            MarkKind::Sequence {
                center: Point { x: 64.0, y: 38.0 },
                number: 3,
                radius: 10.0,
            },
            MarkStyle {
                argb: 0xd0186a5b,
                ..Default::default()
            },
        );

        let badge = CapturedImage {
            width: 28,
            height: 14,
            pixels: [40, 120, 200, 180].repeat(28 * 14),
        };
        let cases = [
            (
                PinTransform::default(),
                (120, 96),
                View {
                    x: 0,
                    y: 0,
                    width: 120,
                    height: 96,
                },
                false,
                false,
            ),
            (
                PinTransform {
                    quarter_turns: 1,
                    flip_horizontal: true,
                    flip_vertical: false,
                    grayscale: true,
                    invert: true,
                },
                (144, 180),
                View {
                    x: 18,
                    y: 22,
                    width: 104,
                    height: 132,
                },
                true,
                true,
            ),
        ];

        for (transform, full_size, view, penetrate, with_notice) in cases {
            let under = &scene.marks()[..1];
            let over = &scene.marks()[2..];
            let underlay = Underlay::Owned(Scene::render_premultiplied_bgra(
                under, &source, None, None,
            )?);
            let notice = with_notice.then(|| NoticeSprite::from_straight(badge.clone(), 20, 8));
            let key = SessionKey {
                image_revision: 1,
                transform,
                full_size,
                view,
                penetrate,
                preview_unmasked: false,
                notice: None,
                mode: SessionMode::EditMark {
                    mark_id: active_id,
                    mark_index: 1,
                    mark_count: scene.marks().len(),
                },
            };
            let dib = Dib::new(view.width, view.height)?;
            let mut session = PinMarkPreview::init(key, underlay, over, notice, dib)?;
            let initial = scene.marks()[1].clone();
            session.apply_initial(&initial, true, false, None)?;

            let steps = [
                Mark {
                    kind: MarkKind::Rectangle {
                        bounds: ui_rect(48.0, 34.0, 56.0, 42.0),
                    },
                    ..initial.clone()
                },
                Mark {
                    kind: MarkKind::Mosaic {
                        bounds: ui_rect(14.0, 24.0, 72.0, 44.0),
                        mode: MosaicMode::Pixel,
                        strength: 8.0,
                    },
                    ..initial.clone()
                },
                Mark {
                    kind: MarkKind::Mosaic {
                        bounds: ui_rect(36.0, 12.0, 64.0, 52.0),
                        mode: MosaicMode::Gaussian,
                        strength: 6.0,
                    },
                    ..initial.clone()
                },
                Mark {
                    kind: MarkKind::Brush {
                        points: vec![
                            Point { x: 12.0, y: 12.0 },
                            Point { x: 58.0, y: 40.0 },
                            Point { x: 106.0, y: 78.0 },
                        ],
                    },
                    ..initial.clone()
                },
            ];

            let projection = Projection {
                transform,
                full: full_size,
                view,
                penetrate,
            };
            for step in steps {
                session.update(&step, true)?;
                let mut full_marks = Vec::with_capacity(scene.marks().len());
                full_marks.extend_from_slice(under);
                full_marks.push(step);
                full_marks.extend_from_slice(over);
                let expected = render_reference_dib(
                    &full_marks,
                    &source,
                    Some(active_id),
                    projection,
                    session.notice.as_ref(),
                )?;
                let actual = dib_bytes(&session.dib);
                assert!(
                    actual == expected,
                    "first incorrect channel {:?} in {full_size:?}",
                    actual.iter().zip(&expected).position(|(a, b)| a != b)
                );
                // Every pixel in a layered DIB must keep premultiplied channels <= alpha.
                for px in actual.as_chunks::<4>().0 {
                    assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
                }
            }
        }
        Ok(())
    }

    fn send_pointer(hwnd: HWND, message: u32, x: i16, y: i16) {
        let packed = u32::from(x as u16) | (u32::from(y as u16) << 16);
        unsafe {
            let mut keyboard = [0u8; 256];
            GetKeyboardState(&mut keyboard).unwrap();
            SetKeyboardState(&[0; 256]).unwrap();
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
    fn pin_mark_preview_reuses_dib_handles_privacy_cancel_and_settles_crisp() -> Result<()> {
        let _lock = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let dir = std::env::temp_dir().join(format!("orbment-pin-mark-preview-{:?}", unsafe {
            CoCreateGuid()?
        }));
        let mut manager = PinManager::new(&dir, Rc::new(D2dContext::new()?))?;
        let id = manager.image_pin(synthetic_alpha(240, 180), Point { x: 40.0, y: 40.0 })?;
        let _ = manager.poll();
        let hwnd = manager.pins[&id].hwnd;

        // Drawing a new rectangle uses incremental preview, reuses DIB across moves, and settles cleanly.
        manager.pins[&id].state.borrow_mut().tool = "rectangle".into();
        send_pointer(hwnd, WM_LBUTTONDOWN, 20, 20);
        send_pointer(hwnd, WM_MOUSEMOVE, 90, 70);
        let first_bits = {
            let state = manager.pins[&id].state.borrow();
            let preview = state.mark_preview.as_ref().expect("active mark preview");
            preview.dib.bits
        };
        send_pointer(hwnd, WM_MOUSEMOVE, 140, 110);
        {
            let state = manager.pins[&id].state.borrow();
            let preview = state.mark_preview.as_ref().expect("active mark preview");
            assert_eq!(preview.dib.bits, first_bits);
        }
        send_pointer(hwnd, WM_LBUTTONUP, 140, 110);
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.mark_preview.is_none());
            assert!(state.render_cache.is_some());
            assert_eq!(state.scene.marks().len(), 1);
        }

        // Moving/resizing under zoom + rotation uses incremental preview and WM_CANCELMODE restores cleanly.
        let original_bounds = {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.info.scale_pct = 150.0;
            state.transform.change(TransformAction::RotateRight);
            state.draw(hwnd)?;
            state.scene.marks()[0].bounds()
        };
        let drag_start = {
            let state = manager.pins[&id].state.borrow();
            state.screen_mark_point(Point { x: 80.0, y: 65.0 })
        };
        send_pointer(
            hwnd,
            WM_LBUTTONDOWN,
            drag_start.x as i16,
            drag_start.y as i16,
        );
        send_pointer(
            hwnd,
            WM_MOUSEMOVE,
            drag_start.x as i16 + 24,
            drag_start.y as i16 + 18,
        );
        let edit_bits = {
            let state = manager.pins[&id].state.borrow();
            assert!(state.edit_drag.is_some());
            state
                .mark_preview
                .as_ref()
                .expect("edit mark preview")
                .dib
                .bits
        };
        send_pointer(
            hwnd,
            WM_MOUSEMOVE,
            drag_start.x as i16 + 48,
            drag_start.y as i16 + 30,
        );
        assert_eq!(
            manager.pins[&id]
                .state
                .borrow()
                .mark_preview
                .as_ref()
                .unwrap()
                .dib
                .bits,
            edit_bits
        );
        send_pointer(hwnd, WM_CANCELMODE, 0, 0);
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.mark_preview.is_none());
            assert!(state.edit_drag.is_none());
            assert_eq!(state.scene.marks()[0].bounds(), original_bounds);
            assert!(state.render_cache.is_some());
        }

        // Privacy unmasked preview keeps hidden privacy masks out of live preview but intact on export.
        {
            let mut state = manager.pins[&id].state.borrow_mut();
            state.info.scale_pct = 100.0;
            state.transform = PinTransform::default();
            state.scene.add_privacy(
                MarkKind::Mosaic {
                    bounds: ui_rect(10.0, 10.0, 50.0, 30.0),
                    mode: MosaicMode::Solid,
                    strength: 12.0,
                },
                MarkStyle {
                    argb: 0xff204060,
                    ..Default::default()
                },
            );
            state.toggle_privacy(hwnd)?;
            assert!(state.scene.preview_unmasked());
            state.tool = "pen".into();
        }
        send_pointer(hwnd, WM_LBUTTONDOWN, 160, 120);
        send_pointer(hwnd, WM_MOUSEMOVE, 190, 140);
        {
            let state = manager.pins[&id].state.borrow();
            let preview = state.mark_preview.as_ref().expect("unmasked preview");
            assert!(preview.notice.is_some());
            let dib = dib_bytes(&preview.dib);
            assert_ne!(&dib[(15 * 240 + 15) * 4..][..4], &[0x60, 0x40, 0x20, 255]);
        }
        send_pointer(hwnd, WM_LBUTTONUP, 190, 140);
        {
            let state = manager.pins[&id].state.borrow();
            assert!(state.mark_preview.is_none());
            assert_eq!(state.scene.marks().len(), 3);
        }
        let exported = manager.image(&id)?;
        let masked_px = &exported.pixels[(15 * 240 + 15) * 4..][..4];
        assert_eq!(masked_px, &[0x60, 0x40, 0x20, 255]);

        manager.close(&id)?;
        drop(manager);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
