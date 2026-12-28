use crate::arrow_comment::{
    ArrowComment, ArrowCommentEditor, CommentPlacement, FontStyle, distance, placement,
};
use crate::{CapturedImage, Point, Rect};
use anyhow::{Context, Result, ensure};
use orbment_core::ocr::OcrResult;
use serde::{Deserialize, Serialize};
use tiny_skia::{
    FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, PixmapMut, PixmapPaint, Stroke,
    Transform,
};
use windows::{
    Win32::{
        Foundation::{COLORREF, RECT},
        Graphics::Gdi::*,
    },
    core::PCWSTR,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MosaicMode {
    Pixel,
    Gaussian,
    Solid,
    Stripe,
    Dot,
    Grid,
    Sticker,
}

impl MosaicMode {
    pub const ALL: [Self; 7] = [
        Self::Pixel,
        Self::Gaussian,
        Self::Solid,
        Self::Stripe,
        Self::Dot,
        Self::Grid,
        Self::Sticker,
    ];

    pub fn from_config_key(value: &str) -> Option<Self> {
        Some(match value {
            "Pixel" => Self::Pixel,
            "Blur" | "Gaussian" => Self::Gaussian,
            "Solid" => Self::Solid,
            "Stripe" => Self::Stripe,
            "Dot" => Self::Dot,
            "Grid" => Self::Grid,
            "Sticker" => Self::Sticker,
            _ => return None,
        })
    }

    pub fn config_key(self) -> &'static str {
        match self {
            Self::Pixel => "Pixel",
            Self::Gaussian => "Blur",
            Self::Solid => "Solid",
            Self::Stripe => "Stripe",
            Self::Dot => "Dot",
            Self::Grid => "Grid",
            Self::Sticker => "Sticker",
        }
    }

    pub fn is_opaque_mask(self) -> bool {
        !matches!(self, Self::Pixel | Self::Gaussian)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MosaicSettings {
    pub(crate) mode: MosaicMode,
    pub(crate) pixel_strength: f64,
    pub(crate) blur_strength: f64,
    pub(crate) pattern_strength: f64,
}

impl Default for MosaicSettings {
    fn default() -> Self {
        Self {
            mode: MosaicMode::Pixel,
            pixel_strength: 16.0,
            blur_strength: 12.0,
            pattern_strength: 20.0,
        }
    }
}

impl MosaicSettings {
    pub(crate) fn from_config(config: &orbment_core::config::VisionMosaicConfig) -> Self {
        let mut settings = Self::default();
        settings.apply_config(config);
        settings
    }

    pub(crate) fn apply_config(&mut self, config: &orbment_core::config::VisionMosaicConfig) {
        let mode = MosaicMode::from_config_key(&config.mode).unwrap_or(MosaicMode::Pixel);
        self.mode = mode;
        let strength = f64::from(config.strength);
        if strength.is_finite() && strength > 0.0 {
            self.set_strength_for(mode, strength);
        }
    }

    pub(crate) fn strength_for(self, mode: MosaicMode) -> f64 {
        match mode {
            MosaicMode::Pixel => self.pixel_strength,
            MosaicMode::Gaussian => self.blur_strength,
            _ => self.pattern_strength,
        }
    }

    pub(crate) fn strength(self) -> f64 {
        self.strength_for(self.mode)
    }

    pub(crate) fn set_strength_for(&mut self, mode: MosaicMode, strength: f64) {
        if !strength.is_finite() {
            return;
        }
        match mode {
            MosaicMode::Pixel => self.pixel_strength = strength.clamp(4.0, 64.0),
            MosaicMode::Gaussian => self.blur_strength = strength.clamp(2.0, 48.0),
            MosaicMode::Solid => {}
            _ => self.pattern_strength = strength.clamp(12.0, 48.0),
        }
    }

    fn step_bounds(mode: MosaicMode) -> Option<(f64, f64, f64)> {
        match mode {
            MosaicMode::Pixel => Some((4.0, 64.0, 4.0)),
            MosaicMode::Gaussian => Some((2.0, 48.0, 2.0)),
            MosaicMode::Solid => None,
            _ => Some((12.0, 48.0, 4.0)),
        }
    }

    pub(crate) fn can_step(self, delta: i32) -> bool {
        let Some((min, max, _)) = Self::step_bounds(self.mode) else {
            return false;
        };
        let current = self.strength();
        if delta < 0 {
            current > min + 1e-6
        } else if delta > 0 {
            current < max - 1e-6
        } else {
            false
        }
    }

    pub(crate) fn step(&mut self, delta: i32) -> bool {
        let Some((min, max, step)) = Self::step_bounds(self.mode) else {
            return false;
        };
        let current = self.strength();
        let next = (current.round() + f64::from(delta) * step).clamp(min, max);
        if (next - current).abs() < 1e-6 {
            return false;
        }
        self.set_strength_for(self.mode, next);
        true
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MarkStyle {
    pub argb: u32,
    pub width: f64,
    pub fill: bool,
    pub font: FontStyle,
}
impl Default for MarkStyle {
    fn default() -> Self {
        Self {
            argb: 0xff5e91e6,
            width: 3.0,
            fill: false,
            font: FontStyle::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum MarkKind {
    Rectangle {
        bounds: Rect,
    },
    RoundedRectangle {
        bounds: Rect,
        radius: f64,
    },
    Ellipse {
        bounds: Rect,
    },
    Spotlight {
        bounds: Rect,
        outside_argb: u32,
    },
    Brush {
        points: Vec<Point>,
    },
    Highlighter {
        points: Vec<Point>,
    },
    Arrow {
        points: Vec<Point>,
        comment: Option<ArrowComment>,
    },
    Polyline {
        points: Vec<Point>,
        comment: Option<ArrowComment>,
    },
    Magnifier {
        center: Point,
        radius: f64,
        zoom: f64,
        source: Point,
    },
    Text {
        position: Point,
        text: String,
        angle: f64,
    },
    /// Variables are expanded once at insertion, so restored pins retain their timestamp.
    Watermark {
        bounds: Rect,
        text: String,
        angle: f64,
        spacing: f64,
    },
    Sequence {
        center: Point,
        number: u32,
        radius: f64,
    },
    Mosaic {
        bounds: Rect,
        mode: MosaicMode,
        strength: f64,
    },
    AutoMosaic {
        regions: Vec<Rect>,
        mode: MosaicMode,
        strength: f64,
    },
    Eraser {
        points: Vec<Point>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Mark {
    /// Only a privacy-tool mask can be temporarily omitted from the editor.
    /// Legacy marks and ordinary mosaic strokes are always visible.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) privacy: bool,
    pub id: u64,
    pub kind: MarkKind,
    pub style: MarkStyle,
}

impl Mark {
    pub(crate) fn mosaic_box(&self) -> Option<Rect> {
        match self.kind {
            MarkKind::Mosaic { bounds, .. } => Some(bounds),
            _ => None,
        }
    }

    pub(crate) fn supports_incremental_preview(&self) -> bool {
        matches!(
            self.kind,
            MarkKind::Rectangle { .. }
                | MarkKind::RoundedRectangle { .. }
                | MarkKind::Ellipse { .. }
                | MarkKind::Brush { .. }
                | MarkKind::Highlighter { .. }
                | MarkKind::Arrow { .. }
                | MarkKind::Polyline { .. }
                | MarkKind::Text { .. }
                | MarkKind::Mosaic { .. }
        )
    }

    pub(crate) fn supports_preview_overlay(&self) -> bool {
        matches!(
            self.kind,
            MarkKind::Rectangle { .. }
                | MarkKind::RoundedRectangle { .. }
                | MarkKind::Ellipse { .. }
                | MarkKind::Spotlight { .. }
                | MarkKind::Brush { .. }
                | MarkKind::Highlighter { .. }
                | MarkKind::Arrow { .. }
                | MarkKind::Polyline { .. }
                | MarkKind::Text { .. }
                | MarkKind::Sequence { .. }
        )
    }

    pub fn points(&self) -> Option<&[Point]> {
        match &self.kind {
            MarkKind::Arrow { points, .. }
            | MarkKind::Polyline { points, .. }
            | MarkKind::Brush { points }
            | MarkKind::Highlighter { points }
            | MarkKind::Eraser { points } => Some(points),
            _ => None,
        }
    }
    pub fn points_mut(&mut self) -> Option<&mut Vec<Point>> {
        match &mut self.kind {
            MarkKind::Arrow { points, .. }
            | MarkKind::Polyline { points, .. }
            | MarkKind::Brush { points }
            | MarkKind::Highlighter { points }
            | MarkKind::Eraser { points } => Some(points),
            _ => None,
        }
    }
    pub fn translate(&mut self, dx: f64, dy: f64) {
        let shift = |p: &mut Point| {
            p.x += dx;
            p.y += dy;
        };
        let rect_shift = |r: &mut Rect| {
            r.x += dx;
            r.y += dy;
        };
        match &mut self.kind {
            MarkKind::Arrow { points, .. }
            | MarkKind::Polyline { points, .. }
            | MarkKind::Brush { points }
            | MarkKind::Highlighter { points }
            | MarkKind::Eraser { points } => points.iter_mut().for_each(shift),
            MarkKind::Rectangle { bounds }
            | MarkKind::RoundedRectangle { bounds, .. }
            | MarkKind::Ellipse { bounds }
            | MarkKind::Spotlight { bounds, .. }
            | MarkKind::Mosaic { bounds, .. }
            | MarkKind::Watermark { bounds, .. } => rect_shift(bounds),
            MarkKind::AutoMosaic { regions, .. } => regions.iter_mut().for_each(rect_shift),
            MarkKind::Magnifier { center, .. } | MarkKind::Sequence { center, .. } => shift(center),
            MarkKind::Text { position, .. } => shift(position),
        }
    }
    pub fn bounds(&self) -> Rect {
        match &self.kind {
            MarkKind::Rectangle { bounds }
            | MarkKind::RoundedRectangle { bounds, .. }
            | MarkKind::Ellipse { bounds }
            | MarkKind::Spotlight { bounds, .. }
            | MarkKind::Mosaic { bounds, .. }
            | MarkKind::Watermark { bounds, .. } => *bounds,
            MarkKind::AutoMosaic { regions, .. } => {
                regions.iter().copied().reduce(union).unwrap_or_default()
            }
            MarkKind::Magnifier { center, radius, .. }
            | MarkKind::Sequence { center, radius, .. } => Rect {
                x: center.x - radius,
                y: center.y - radius,
                width: radius * 2.0,
                height: radius * 2.0,
            },
            MarkKind::Text { position, text, .. } => Rect {
                x: position.x,
                y: position.y,
                width: text.chars().count() as f64 * self.style.font.size,
                height: self.style.font.size * 1.5,
            },
            _ => self
                .points()
                .unwrap_or_default()
                .iter()
                .map(|p| Rect {
                    x: p.x,
                    y: p.y,
                    width: 0.0,
                    height: 0.0,
                })
                .reduce(union)
                .unwrap_or_default(),
        }
    }
    /// Clockwise box handles start at the top-left; paths expose their vertices.
    pub fn control_points(&self) -> Vec<Point> {
        match &self.kind {
            MarkKind::Arrow { points, .. } | MarkKind::Polyline { points, .. } => points.clone(),
            MarkKind::Magnifier { center, radius, .. }
            | MarkKind::Sequence { center, radius, .. } => vec![Point {
                x: center.x + radius,
                y: center.y,
            }],
            _ => {
                let bounds = self.bounds();
                let xs = [
                    bounds.x,
                    bounds.x + bounds.width * 0.5,
                    bounds.x + bounds.width,
                ];
                let ys = [
                    bounds.y,
                    bounds.y + bounds.height * 0.5,
                    bounds.y + bounds.height,
                ];
                [
                    (0, 0),
                    (1, 0),
                    (2, 0),
                    (2, 1),
                    (2, 2),
                    (1, 2),
                    (0, 2),
                    (0, 1),
                ]
                .map(|(x, y)| Point { x: xs[x], y: ys[y] })
                .to_vec()
            }
        }
    }
    pub fn handle_at(&self, point: Point, tolerance: f64) -> Option<usize> {
        self.control_points()
            .iter()
            .enumerate()
            .map(|(index, handle)| (index, distance(*handle, point)))
            .filter(|(_, distance)| *distance <= tolerance)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(index, _)| index)
    }
    pub fn resize_by_handle(&mut self, handle: usize, point: Point) {
        let _ = self.resize_by_handle_tracking(handle, point);
    }
    pub(crate) fn resize_by_handle_tracking(&mut self, handle: usize, point: Point) -> usize {
        let before = self.bounds();
        match &mut self.kind {
            MarkKind::Arrow { points, .. } | MarkKind::Polyline { points, .. } => {
                if let Some(vertex) = points.get_mut(handle) {
                    *vertex = point;
                }
                handle
            }
            MarkKind::Magnifier { center, radius, .. }
            | MarkKind::Sequence { center, radius, .. } => {
                if handle == 0 {
                    *radius = distance(*center, point).clamp(8.0, 400.0);
                }
                handle
            }
            _ if handle >= 8 => handle,
            MarkKind::Rectangle { bounds }
            | MarkKind::RoundedRectangle { bounds, .. }
            | MarkKind::Ellipse { bounds }
            | MarkKind::Mosaic { bounds, .. }
            | MarkKind::Spotlight { bounds, .. }
            | MarkKind::Watermark { bounds, .. } => {
                let (next, active) = resize_rect_by_handle(*bounds, handle, point, 2.0, None);
                *bounds = next;
                active
            }
            MarkKind::Text { position, text, .. } => {
                let target = resized_bounds_clamped(before, handle, point);
                let scale = match handle {
                    1 | 5 => target.height / before.height.max(1.0),
                    3 | 7 => target.width / before.width.max(1.0),
                    _ => (target.width / before.width.max(1.0))
                        .min(target.height / before.height.max(1.0)),
                };
                self.style.font.size = (self.style.font.size * scale).clamp(2.0, 400.0);
                let width = text.chars().count() as f64 * self.style.font.size;
                let height = self.style.font.size * 1.5;
                position.x = if matches!(handle, 0 | 6 | 7) {
                    before.x + before.width - width
                } else {
                    before.x
                };
                position.y = if matches!(handle, 0..=2) {
                    before.y + before.height - height
                } else {
                    before.y
                };
                handle
            }
            MarkKind::Brush { points }
            | MarkKind::Highlighter { points }
            | MarkKind::Eraser { points } => {
                let target = resized_bounds_clamped(before, handle, point);
                for vertex in points {
                    *vertex = remap_point(*vertex, before, target);
                }
                handle
            }
            MarkKind::AutoMosaic { regions, .. } => {
                let target = resized_bounds_clamped(before, handle, point);
                for region in regions {
                    let origin = remap_point(
                        Point {
                            x: region.x,
                            y: region.y,
                        },
                        before,
                        target,
                    );
                    region.x = origin.x;
                    region.y = origin.y;
                    region.width *= target.width / before.width.max(1.0);
                    region.height *= target.height / before.height.max(1.0);
                }
                handle
            }
        }
    }
    pub fn hit_test(&self, p: Point, tolerance: f64) -> bool {
        let tolerance = tolerance + self.style.width * 0.5;
        if let Some(points) = self.points() {
            if points.len() == 1 {
                return distance(points[0], p) <= tolerance;
            }
            return points
                .windows(2)
                .any(|pair| segment_distance(p, pair[0], pair[1]) <= tolerance);
        }
        let bounds = self.bounds();
        if !expand(bounds, tolerance).contains(p) {
            return false;
        }
        match self.kind {
            MarkKind::Rectangle { .. } if !self.style.fill => {
                !expand(bounds, -tolerance).contains(p)
            }
            MarkKind::RoundedRectangle { radius, .. } => {
                let radius = radius.clamp(0.0, bounds.width.min(bounds.height) * 0.5);
                let dx =
                    (p.x - bounds.x - bounds.width * 0.5).abs() - (bounds.width * 0.5 - radius);
                let dy =
                    (p.y - bounds.y - bounds.height * 0.5).abs() - (bounds.height * 0.5 - radius);
                let edge = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius;
                if self.style.fill {
                    edge <= tolerance
                } else {
                    edge.abs() <= tolerance
                }
            }
            MarkKind::Ellipse { .. } => {
                let rx = bounds.width * 0.5;
                let ry = bounds.height * 0.5;
                if rx <= 0.0 || ry <= 0.0 {
                    return false;
                }
                let norm = ((p.x - bounds.x - rx) / rx).hypot((p.y - bounds.y - ry) / ry);
                if self.style.fill {
                    norm <= 1.0 + tolerance / rx.min(ry)
                } else {
                    (norm - 1.0).abs() <= tolerance / rx.min(ry)
                }
            }
            MarkKind::AutoMosaic { ref regions, .. } => {
                regions.iter().any(|r| expand(*r, tolerance).contains(p))
            }
            _ => true,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Scene {
    marks: Vec<Mark>,
    /// Display only. Undo snapshots and persisted documents always contain all masks.
    #[serde(skip)]
    preview_unmasked: bool,
    #[serde(skip)]
    revision: u64,
    #[serde(skip)]
    selected: Option<u64>,
    #[serde(skip)]
    undo: Vec<Vec<Mark>>,
    #[serde(skip)]
    redo: Vec<Vec<Mark>>,
    #[serde(skip)]
    transaction: Option<Vec<Mark>>,
}

impl Scene {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }
    pub fn marks(&self) -> &[Mark] {
        &self.marks
    }
    pub fn mark(&self, id: u64) -> Option<&Mark> {
        self.marks.iter().find(|mark| mark.id == id)
    }
    pub(crate) fn has_privacy_masks(&self) -> bool {
        self.marks.iter().any(|mark| mark.privacy)
    }
    pub(crate) fn preview_unmasked(&self) -> bool {
        self.preview_unmasked
    }
    pub(crate) fn privacy_label(&self) -> &'static str {
        if self.preview_unmasked {
            "恢复隐私遮挡"
        } else if self.has_privacy_masks() {
            "临时隐藏遮挡（导出仍遮挡）"
        } else {
            "隐私遮挡"
        }
    }
    pub(crate) fn toggle_privacy_preview(&mut self) -> bool {
        if !self.has_privacy_masks() {
            return false;
        }
        self.clear_selection();
        self.preview_unmasked = !self.preview_unmasked;
        self.revision = self.revision.wrapping_add(1);
        true
    }
    pub(crate) fn restore_privacy_preview(&mut self) -> bool {
        if !self.preview_unmasked {
            return false;
        }
        self.preview_unmasked = false;
        self.revision = self.revision.wrapping_add(1);
        true
    }
    pub(crate) fn display_marks(&self) -> std::borrow::Cow<'_, [Mark]> {
        if self.preview_unmasked {
            std::borrow::Cow::Owned(self.marks.iter().filter(|m| !m.privacy).cloned().collect())
        } else {
            std::borrow::Cow::Borrowed(&self.marks)
        }
    }
    pub(crate) fn render_editor(
        &self,
        image: &CapturedImage,
        editor: Option<&ArrowCommentEditor>,
        pending: Option<&Mark>,
        selected: Option<u64>,
    ) -> Result<CapturedImage> {
        Self::render_marks(&self.display_marks(), image, editor, pending, selected)
    }
    pub fn selected(&self) -> Option<u64> {
        self.selected
    }
    pub fn selected_mark(&self) -> Option<&Mark> {
        self.selected.and_then(|id| self.mark(id))
    }
    pub fn clear_selection(&mut self) {
        self.selected = None;
    }
    pub fn hit_test_or_selected(&self, point: Point, tolerance: f64) -> Option<u64> {
        self.marks
            .iter()
            .rev()
            .filter(|mark| !self.preview_unmasked || !mark.privacy)
            .find(|mark| {
                mark.hit_test(point, tolerance)
                    || (self.selected == Some(mark.id) && mark.bounds().contains(point))
            })
            .map(|mark| mark.id)
    }
    fn checkpoint(&mut self) {
        // A transaction suppresses undo checkpoints, but each drag step changes the preview.
        self.revision = self.revision.wrapping_add(1);
        if self.transaction.is_some() {
            return;
        }
        self.undo.push(self.marks.clone());
        if self.undo.len() > 100 {
            self.undo.remove(0);
        }
        self.redo.clear();
    }
    pub(crate) fn pending_mark(&self, mut kind: MarkKind, style: MarkStyle) -> Mark {
        let id = self.marks.iter().map(|mark| mark.id).max().unwrap_or(0) + 1;
        if let MarkKind::Watermark { text, .. } = &mut kind {
            *text = crate::save_template::expand_text(
                text,
                &crate::save_template::SaveTemplateContext::now("", id),
            );
        }
        Mark {
            id,
            kind,
            style,
            privacy: false,
        }
    }
    pub(crate) fn add_privacy(&mut self, kind: MarkKind, style: MarkStyle) -> u64 {
        debug_assert!(matches!(kind, MarkKind::Mosaic { .. }));
        let mut mark = self.pending_mark(kind, style);
        mark.privacy = true;
        self.insert_mark(mark)
    }
    pub fn add(&mut self, kind: MarkKind, style: MarkStyle) -> u64 {
        self.insert_mark(self.pending_mark(kind, style))
    }
    fn insert_mark(&mut self, mark: Mark) -> u64 {
        let id = mark.id;
        self.checkpoint();
        self.marks.push(mark);
        self.selected = Some(id);
        id
    }
    pub fn add_sequence(&mut self, center: Point, radius: f64, style: MarkStyle) -> u64 {
        let number = self
            .marks
            .iter()
            .filter_map(|m| match m.kind {
                MarkKind::Sequence { number, .. } => Some(number),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            + 1;
        self.add(
            MarkKind::Sequence {
                center,
                number,
                radius,
            },
            style,
        )
    }
    pub fn auto_mosaic(
        &mut self,
        result: &OcrResult,
        region: Option<Rect>,
        mode: MosaicMode,
        strength: f64,
    ) -> Option<u64> {
        let regions: Vec<_> = result
            .lines
            .iter()
            .map(|line| {
                let b = line.bounding_box;
                expand(
                    Rect {
                        x: b.x as f64,
                        y: b.y as f64,
                        width: b.width as f64,
                        height: b.height as f64,
                    },
                    2.0,
                )
            })
            .filter_map(|r| region.map_or(Some(r), |limit| intersection(r, limit)))
            .collect();
        if regions.is_empty() {
            None
        } else {
            Some(self.add(
                MarkKind::AutoMosaic {
                    regions,
                    mode,
                    strength,
                },
                MarkStyle::default(),
            ))
        }
    }
    pub fn highlight(&mut self, regions: &[Rect], argb: u32) {
        self.begin_edit();
        for r in regions {
            self.add(
                MarkKind::Highlighter {
                    points: vec![
                        Point {
                            x: r.x,
                            y: r.y + r.height * 0.5,
                        },
                        Point {
                            x: r.x + r.width,
                            y: r.y + r.height * 0.5,
                        },
                    ],
                },
                MarkStyle {
                    argb,
                    width: r.height,
                    ..Default::default()
                },
            );
        }
        self.commit_edit();
    }
    pub fn select(&mut self, point: Point, tolerance: f64) -> Option<u64> {
        self.selected = self.hit_test_or_selected(point, tolerance);
        self.selected
    }
    pub fn edit_selected(&mut self, edit: impl FnOnce(&mut Mark)) {
        if let Some(index) = self
            .selected
            .and_then(|id| self.marks.iter().position(|m| m.id == id))
        {
            self.checkpoint();
            edit(&mut self.marks[index]);
        }
    }
    /// Bracket a drag gesture to make all of its pointer moves one undo step.
    pub fn begin_edit(&mut self) {
        if self.transaction.is_none() {
            self.transaction = Some(self.marks.clone());
        }
    }
    pub fn commit_edit(&mut self) {
        if let Some(before) = self.transaction.take()
            && before != self.marks
        {
            self.undo.push(before);
            if self.undo.len() > 100 {
                self.undo.remove(0);
            }
            self.redo.clear();
        }
    }
    pub fn cancel_edit(&mut self) {
        if let Some(before) = self.transaction.take() {
            self.revision = self.revision.wrapping_add(1);
            self.marks = before;
        }
    }
    pub fn delete_selected(&mut self) {
        if let Some(id) = self.selected.take() {
            self.checkpoint();
            self.marks.retain(|m| m.id != id);
        }
    }
    pub fn erase(&mut self, point: Point, radius: f64) {
        let hit = |m: &Mark| (!self.preview_unmasked || !m.privacy) && m.hit_test(point, radius);
        if self.marks.iter().any(hit) {
            self.checkpoint();
            let hidden = self.preview_unmasked;
            self.marks
                .retain(|m| (hidden && m.privacy) || !m.hit_test(point, radius));
            self.selected = None;
        }
    }
    pub fn undo(&mut self) -> bool {
        self.restore_privacy_preview();
        self.cancel_edit();
        if let Some(before) = self.undo.pop() {
            self.revision = self.revision.wrapping_add(1);
            self.redo.push(std::mem::replace(&mut self.marks, before));
            self.selected = None;
            true
        } else {
            false
        }
    }
    pub fn redo(&mut self) -> bool {
        self.restore_privacy_preview();
        self.cancel_edit();
        if let Some(after) = self.redo.pop() {
            self.revision = self.revision.wrapping_add(1);
            self.undo.push(std::mem::replace(&mut self.marks, after));
            self.selected = None;
            true
        } else {
            false
        }
    }
    pub fn double_click_comment(
        &mut self,
        point: Point,
        tolerance: f64,
        enabled: bool,
    ) -> Option<ArrowCommentEditor> {
        if !enabled {
            return None;
        }
        let mark = self.marks.iter().rev().find(|m| {
            matches!(m.kind, MarkKind::Arrow { .. } | MarkKind::Polyline { .. })
                && m.hit_test(point, tolerance)
        })?;
        let comment = match &mark.kind {
            MarkKind::Arrow { comment, .. } | MarkKind::Polyline { comment, .. } => {
                comment.clone().unwrap_or_default()
            }
            _ => unreachable!(),
        };
        self.selected = Some(mark.id);
        Some(ArrowCommentEditor::new(mark.id, comment))
    }
    pub fn double_click_text(
        &mut self,
        point: Point,
        tolerance: f64,
    ) -> Option<ArrowCommentEditor> {
        let mark = self.marks.iter().rev().find(|mark| {
            matches!(
                mark.kind,
                MarkKind::Text { .. } | MarkKind::Watermark { .. }
            ) && mark.hit_test(point, tolerance)
        })?;
        let text = match &mark.kind {
            MarkKind::Text { text, .. } | MarkKind::Watermark { text, .. } => text.clone(),
            _ => unreachable!(),
        };
        let comment = ArrowComment {
            text,
            orientation: crate::arrow_comment::Orientation::Flat,
            font: mark.style.font.clone(),
        };
        self.selected = Some(mark.id);
        Some(ArrowCommentEditor::new(mark.id, comment))
    }
    pub fn apply_comment(&mut self, id: u64, comment: ArrowComment) {
        let Some(index) = self.marks.iter().position(|m| m.id == id) else {
            return;
        };
        match &self.marks[index].kind {
            MarkKind::Arrow { comment: value, .. } | MarkKind::Polyline { comment: value, .. } => {
                if value.as_ref() == Some(&comment)
                    || (value.is_none() && comment == ArrowComment::default())
                {
                    return;
                }
            }
            MarkKind::Text { text, .. } | MarkKind::Watermark { text, .. } => {
                if *text == comment.text && self.marks[index].style.font == comment.font {
                    return;
                }
            }
            _ => return,
        }
        self.checkpoint();
        let mark = &mut self.marks[index];
        match &mut mark.kind {
            MarkKind::Arrow { comment: value, .. } | MarkKind::Polyline { comment: value, .. } => {
                *value = Some(comment)
            }
            MarkKind::Text { text, .. } | MarkKind::Watermark { text, .. } => {
                *text = comment.text;
                mark.style.font = comment.font;
            }
            _ => {}
        }
    }
    pub fn render(&self, image: &CapturedImage) -> Result<CapturedImage> {
        self.render_preview(image, None)
    }
    pub fn render_preview(
        &self,
        image: &CapturedImage,
        editor: Option<&ArrowCommentEditor>,
    ) -> Result<CapturedImage> {
        self.render_scene(image, editor, None, None)
    }
    pub fn render_with_selection(
        &self,
        image: &CapturedImage,
        editor: Option<&ArrowCommentEditor>,
    ) -> Result<CapturedImage> {
        self.render_scene(image, editor, None, self.selected)
    }
    /// Desktop captures are opaque, so marks can be painted directly in the
    /// native BGRA layout. Preserve the order of earlier annotation layers.
    pub(crate) fn render_opaque(
        marks: &[Mark],
        image: CapturedImage,
        selected: Option<u64>,
    ) -> Result<CapturedImage> {
        Self::render_opaque_scene(marks, image, None, None, selected)
    }

    pub(crate) fn render_opaque_scene(
        marks: &[Mark],
        mut image: CapturedImage,
        editor: Option<&ArrowCommentEditor>,
        pending: Option<&Mark>,
        selected: Option<u64>,
    ) -> Result<CapturedImage> {
        image.validate()?;
        if marks.is_empty() && pending.is_none() && selected.is_none() {
            return Ok(image);
        }
        let clip_size = (image.width, image.height);
        let original = marks
            .iter()
            .chain(pending)
            .any(|m| matches!(m.kind, MarkKind::Eraser { .. }))
            .then(|| image.pixels.clone());
        let mut canvas = PixmapMut::from_bytes(&mut image.pixels, image.width, image.height)
            .context("Invalid opaque BGRA scene buffer")?;
        let mut selection = None;
        for mark in marks.iter().chain(pending) {
            let mark = resolve_mark(mark, editor);
            draw_mark(
                &mut canvas,
                original.as_deref(),
                &mark,
                clip_size,
                None,
                true,
            )?;
            if selected == Some(mark.id) {
                selection = Some(mark);
            }
        }
        if let Some(mark) = selection {
            draw_selection_on(&mut canvas, &mark, true);
        }
        Ok(image)
    }

    /// Premultiplies `image` into BGRA and renders `marks` directly in premultiplied BGRA.
    pub(crate) fn render_premultiplied_bgra(
        marks: &[Mark],
        image: &CapturedImage,
        editor: Option<&ArrowCommentEditor>,
        selected: Option<u64>,
    ) -> Result<CapturedImage> {
        image.validate()?;
        let mut pixels = image.pixels.clone();
        premultiply_bgra_pixels(&mut pixels);
        Self::render_opaque_scene(
            marks,
            CapturedImage {
                width: image.width,
                height: image.height,
                pixels,
            },
            editor,
            None,
            selected,
        )
    }

    pub(crate) fn render_scene(
        &self,
        image: &CapturedImage,
        editor: Option<&ArrowCommentEditor>,
        pending: Option<&Mark>,
        selected: Option<u64>,
    ) -> Result<CapturedImage> {
        Self::render_marks(&self.marks, image, editor, pending, selected)
    }

    fn render_marks(
        marks: &[Mark],
        image: &CapturedImage,
        editor: Option<&ArrowCommentEditor>,
        pending: Option<&Mark>,
        selected: Option<u64>,
    ) -> Result<CapturedImage> {
        image.validate()?;
        if marks.is_empty() && pending.is_none() && selected.is_none() {
            return Ok(image.clone());
        }
        if image.pixels.as_chunks::<4>().0.iter().all(|p| p[3] == 255) {
            return Self::render_opaque_scene(marks, image.clone(), editor, pending, selected);
        }
        let mut rgba = image.pixels.clone();
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
            let alpha = pixel[3];
            if alpha == 255 {
                continue;
            }
            if alpha == 0 {
                pixel[0] = 0;
                pixel[1] = 0;
                pixel[2] = 0;
                continue;
            }
            for channel in &mut pixel[..3] {
                *channel = ((*channel as u32 * alpha as u32 + 127) / 255) as u8;
            }
        }
        let mut canvas = Pixmap::from_vec(
            rgba,
            tiny_skia::IntSize::from_wh(image.width, image.height)
                .context("Invalid scene dimensions")?,
        )
        .context("Cannot allocate scene")?;
        let clip_size = (image.width, image.height);
        let marks = marks.iter().chain(pending);
        let original = marks
            .clone()
            .any(|m| matches!(m.kind, MarkKind::Eraser { .. }))
            .then(|| canvas.data().to_vec());
        let mut selection = None;
        for mark in marks {
            let mark = resolve_mark(mark, editor);
            draw_mark(
                &mut canvas.as_mut(),
                original.as_deref(),
                &mark,
                clip_size,
                None,
                false,
            )?;
            if selected == Some(mark.id) {
                selection = Some(mark);
            }
        }
        if let Some(mark) = selection {
            draw_selection_on(&mut canvas.as_mut(), &mark, false);
        }
        let mut pixels = canvas.take();
        for pixel in pixels.as_chunks_mut::<4>().0 {
            let alpha = pixel[3];
            if alpha != 255 && alpha != 0 {
                let a = alpha as u32;
                let half = a / 2;
                for channel in &mut pixel[..3] {
                    *channel = ((*channel as u32 * 255 + half) / a).min(255) as u8;
                }
            }
            pixel.swap(0, 2);
        }
        Ok(CapturedImage {
            width: image.width,
            height: image.height,
            pixels,
        })
    }
}

pub(crate) fn resolve_mark<'a>(
    mark: &'a Mark,
    editor: Option<&ArrowCommentEditor>,
) -> std::borrow::Cow<'a, Mark> {
    editor
        .filter(|editor| editor.mark_id == mark.id)
        .map(|editor| {
            let mut mark = mark.clone();
            let preview = editor.preview();
            match &mut mark.kind {
                MarkKind::Arrow { comment, .. } | MarkKind::Polyline { comment, .. } => {
                    *comment = Some(preview)
                }
                MarkKind::Text { text, .. } | MarkKind::Watermark { text, .. } => {
                    *text = preview.text;
                    mark.style.font = preview.font;
                }
                _ => {}
            }
            mark
        })
        .map_or(std::borrow::Cow::Borrowed(mark), std::borrow::Cow::Owned)
}

pub(crate) fn arrow_head_points(points: &[Point], width: f64) -> Option<[Point; 3]> {
    let pair = points
        .windows(2)
        .rev()
        .find(|p| distance(p[0], p[1]) > 0.01)?;
    let angle = (pair[1].y - pair[0].y).atan2(pair[1].x - pair[0].x);
    let length = (width * 4.0).max(10.0);
    let end = pair[1];
    let left = Point {
        x: end.x - length * (angle - 0.5).cos(),
        y: end.y - length * (angle - 0.5).sin(),
    };
    let right = Point {
        x: end.x - length * (angle + 0.5).cos(),
        y: end.y - length * (angle + 0.5).sin(),
    };
    Some([left, end, right])
}

pub(crate) fn mark_label_bgra(mark: &Mark) -> Result<Option<Pixmap>> {
    match &mark.kind {
        MarkKind::Text { text, .. } => Ok(Some(text_bitmap(
            text,
            &mark.style.font,
            mark.style.argb,
            true,
        )?)),
        MarkKind::Arrow {
            comment: Some(comment),
            ..
        }
        | MarkKind::Polyline {
            comment: Some(comment),
            ..
        } if !comment.text.is_empty() => Ok(Some(text_bitmap(
            &comment.text,
            &comment.font,
            mark.style.argb,
            true,
        )?)),
        MarkKind::Sequence { number, radius, .. } => {
            let mut font = mark.style.font.clone();
            font.size = radius * 1.2;
            font.bold = true;
            Ok(Some(text_bitmap(
                &number.to_string(),
                &font,
                0xffffffff,
                true,
            )?))
        }
        _ => Ok(None),
    }
}

pub(crate) fn draw_overlay_marks_bgra<'a>(
    image: &mut CapturedImage,
    clip_size: (u32, u32),
    overlays: impl IntoIterator<Item = (&'a Mark, Option<&'a Pixmap>)>,
) -> Result<()> {
    let mut canvas = PixmapMut::from_bytes(&mut image.pixels, image.width, image.height)
        .context("Cannot wrap BGRA overlay buffer")?;
    for (mark, label) in overlays {
        debug_assert!(mark.supports_preview_overlay());
        draw_mark(&mut canvas, None, mark, clip_size, label, true)?;
    }
    Ok(())
}

pub(crate) fn draw_mark_preview_with_overlays_bgra<'a>(
    image: &mut CapturedImage,
    clip_size: (u32, u32),
    mark: &Mark,
    label: Option<&Pixmap>,
    overlays: impl IntoIterator<Item = (&'a Mark, Option<&'a Pixmap>)>,
    selected: bool,
) -> Result<()> {
    debug_assert!(mark.supports_incremental_preview());
    let mut canvas = PixmapMut::from_bytes(&mut image.pixels, image.width, image.height)
        .context("Cannot wrap BGRA preview buffer")?;
    draw_mark(&mut canvas, None, mark, clip_size, label, true)?;
    for (overlay, overlay_label) in overlays {
        debug_assert!(overlay.supports_preview_overlay());
        draw_mark(&mut canvas, None, overlay, clip_size, overlay_label, true)?;
    }
    if selected {
        draw_selection_on(&mut canvas, mark, true);
    }
    Ok(())
}

pub(crate) fn draw_mark_preview_bgra(
    image: &mut CapturedImage,
    clip_size: (u32, u32),
    mark: &Mark,
    label: Option<&Pixmap>,
    selected: bool,
) -> Result<()> {
    draw_mark_preview_with_overlays_bgra(
        image,
        clip_size,
        mark,
        label,
        std::iter::empty(),
        selected,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AxisSide {
    Min,
    None,
    Max,
}

fn handle_sides(handle: usize) -> (AxisSide, AxisSide) {
    match handle {
        0 => (AxisSide::Min, AxisSide::Min),
        1 => (AxisSide::None, AxisSide::Min),
        2 => (AxisSide::Max, AxisSide::Min),
        3 => (AxisSide::Max, AxisSide::None),
        4 => (AxisSide::Max, AxisSide::Max),
        5 => (AxisSide::None, AxisSide::Max),
        6 => (AxisSide::Min, AxisSide::Max),
        7 => (AxisSide::Min, AxisSide::None),
        _ => (AxisSide::None, AxisSide::None),
    }
}

fn sides_to_handle(x: AxisSide, y: AxisSide) -> usize {
    match (x, y) {
        (AxisSide::Min, AxisSide::Min) => 0,
        (AxisSide::None, AxisSide::Min) => 1,
        (AxisSide::Max, AxisSide::Min) => 2,
        (AxisSide::Max, AxisSide::None) => 3,
        (AxisSide::Max, AxisSide::Max) => 4,
        (AxisSide::None, AxisSide::Max) => 5,
        (AxisSide::Min, AxisSide::Max) => 6,
        (AxisSide::Min, AxisSide::None) => 7,
        (AxisSide::None, AxisSide::None) => 0,
    }
}

fn resize_axis(
    min: f64,
    max: f64,
    side: AxisSide,
    target: f64,
    min_size: f64,
    limits: Option<(f64, f64)>,
) -> (f64, f64, AxisSide) {
    let (anchor, initial_max) = match side {
        AxisSide::None => return (min, max, AxisSide::None),
        AxisSide::Min => (max, false),
        AxisSide::Max => (min, true),
    };
    let target = match limits {
        Some((d_min, d_max)) => target.clamp(d_min, d_max),
        None => target,
    };
    let want_max = if target > anchor {
        true
    } else if target < anchor {
        false
    } else {
        initial_max
    };
    let go_max = match limits {
        Some((d_min, d_max)) => {
            if want_max {
                anchor + min_size <= d_max || anchor - min_size < d_min
            } else {
                anchor - min_size < d_min && anchor + min_size <= d_max
            }
        }
        None => want_max,
    };
    if go_max {
        let mut end = target.max(anchor + min_size);
        let mut start = anchor;
        if let Some((d_min, d_max)) = limits {
            end = end.min(d_max);
            start = start.min(end - min_size).max(d_min);
        }
        (start, end, AxisSide::Max)
    } else {
        let mut start = target.min(anchor - min_size);
        let mut end = anchor;
        if let Some((d_min, d_max)) = limits {
            start = start.max(d_min);
            end = end.max(start + min_size).min(d_max);
        }
        (start, end, AxisSide::Min)
    }
}

pub(crate) fn resize_rect_by_handle(
    bounds: Rect,
    handle: usize,
    point: Point,
    min_size: f64,
    limits: Option<Rect>,
) -> (Rect, usize) {
    if handle >= 8 {
        return (bounds, handle);
    }
    let (x_side, y_side) = handle_sides(handle);
    let (left, right, next_x) = resize_axis(
        bounds.x,
        bounds.x + bounds.width,
        x_side,
        point.x,
        min_size,
        limits.map(|r| (r.x, r.x + r.width)),
    );
    let (top, bottom, next_y) = resize_axis(
        bounds.y,
        bounds.y + bounds.height,
        y_side,
        point.y,
        min_size,
        limits.map(|r| (r.y, r.y + r.height)),
    );
    (
        Rect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        },
        sides_to_handle(next_x, next_y),
    )
}

fn resized_bounds_clamped(bounds: Rect, handle: usize, point: Point) -> Rect {
    let mut left = bounds.x;
    let mut top = bounds.y;
    let mut right = left + bounds.width;
    let mut bottom = top + bounds.height;
    if matches!(handle, 0 | 6 | 7) {
        left = point.x.min(right - 2.0);
    }
    if matches!(handle, 2..=4) {
        right = point.x.max(left + 2.0);
    }
    if matches!(handle, 0..=2) {
        top = point.y.min(bottom - 2.0);
    }
    if matches!(handle, 4..=6) {
        bottom = point.y.max(top + 2.0);
    }
    Rect {
        x: left,
        y: top,
        width: (right - left).max(2.0),
        height: (bottom - top).max(2.0),
    }
}

fn remap_point(point: Point, before: Rect, after: Rect) -> Point {
    Point {
        x: after.x + (point.x - before.x) * after.width / before.width.max(1.0),
        y: after.y + (point.y - before.y) * after.height / before.height.max(1.0),
    }
}

fn rounded_path(bounds: Rect, radius: f64) -> Option<tiny_skia::Path> {
    let rect = skia_rect(bounds)?;
    let radius = (radius as f32).clamp(0.0, rect.width().min(rect.height()) * 0.5);
    let control = radius * 0.552_284_8;
    let (left, top, right, bottom) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    let mut path = PathBuilder::new();
    path.move_to(left + radius, top);
    path.line_to(right - radius, top);
    path.cubic_to(
        right - radius + control,
        top,
        right,
        top + radius - control,
        right,
        top + radius,
    );
    path.line_to(right, bottom - radius);
    path.cubic_to(
        right,
        bottom - radius + control,
        right - radius + control,
        bottom,
        right - radius,
        bottom,
    );
    path.line_to(left + radius, bottom);
    path.cubic_to(
        left + radius - control,
        bottom,
        left,
        bottom - radius + control,
        left,
        bottom - radius,
    );
    path.line_to(left, top + radius);
    path.cubic_to(
        left,
        top + radius - control,
        left + radius - control,
        top,
        left + radius,
        top,
    );
    path.close();
    path.finish()
}

/// Display-space control. It never becomes part of the mark or the exported pixels.
#[derive(Clone, Copy)]
pub(crate) struct MaskClose(pub Point);

impl MaskClose {
    pub(crate) fn place(b: Rect, width: f64, height: f64) -> Option<Self> {
        let right = b.x + b.width;
        let top = b.y;
        if width < 24.
            || height < 24.
            || right <= 0.
            || top >= height
            || b.x >= width
            || top + b.height <= 0.
        {
            return None;
        }
        // Keep the upper-right resize grip reachable. At an image edge try a
        // different side first, then a free spot just inside the mask.
        let xs = [b.x, b.x + b.width * 0.5, right];
        let ys = [top, top + b.height * 0.5, top + b.height];
        for (x, y) in [
            (right + 16., top - 16.),
            (right + 22., top),
            (right, top - 22.),
            (right - 18., top + 18.),
            (right, top + b.height + 22.),
            (b.x - 22., top),
            (b.x + b.width * 0.75, top + 22.),
            (b.x + b.width * 0.25, top + 22.),
        ] {
            let p = Point {
                x: x.round().clamp(12., width - 12.),
                y: y.round().clamp(12., height - 12.),
            };
            if xs.iter().enumerate().all(|(i, &x)| {
                ys.iter().enumerate().all(|(j, &y)| {
                    (i == 1 && j == 1) || (p.x - x).powi(2) + (p.y - y).powi(2) >= 20. * 20.
                })
            }) {
                return Some(Self(p));
            }
        }
        None
    }

    pub(crate) fn contains(self, p: Point) -> bool {
        distance(self.0, p) <= 11.
    }

    pub(crate) fn paint(self, bgra: &mut [u8], width: u32, height: u32) {
        let Some(mut canvas) = PixmapMut::from_bytes(bgra, width, height) else {
            return;
        };
        let x = self.0.x as f32;
        let y = self.0.y as f32;
        let white = paint_for(0xffffffff, true);
        if let Some(circle) = PathBuilder::from_circle(x, y, 10.) {
            canvas.fill_path(
                &circle,
                &paint_for(0xffb03d44, true),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
            canvas.stroke_path(
                &circle,
                &white,
                &Stroke {
                    width: 1.5,
                    ..Default::default()
                },
                Transform::identity(),
                None,
            );
        }
        let mut cross = PathBuilder::new();
        for sign in [-1., 1.] {
            cross.move_to(x - 3.4, y - sign * 3.4);
            cross.line_to(x + 3.4, y + sign * 3.4);
        }
        if let Some(cross) = cross.finish() {
            canvas.stroke_path(
                &cross,
                &white,
                &Stroke {
                    width: 2.,
                    line_cap: LineCap::Round,
                    ..Default::default()
                },
                Transform::identity(),
                None,
            );
        }
    }
}

fn draw_selection_on(canvas: &mut PixmapMut<'_>, mark: &Mark, swap_rb: bool) {
    let blue = paint_for(0xff1677ff, swap_rb);
    let white = paint_for(0xffffffff, swap_rb);
    let outline = Stroke {
        width: 1.0,
        dash: tiny_skia::StrokeDash::new(vec![4.0, 3.0], 0.0),
        ..Default::default()
    };
    if !matches!(
        mark.kind,
        MarkKind::Arrow { .. } | MarkKind::Polyline { .. }
    ) && let Some(rect) = skia_rect(mark.bounds())
    {
        canvas.stroke_path(
            &PathBuilder::from_rect(rect),
            &blue,
            &outline,
            Transform::identity(),
            None,
        );
    }
    let stroke = Stroke {
        width: 1.5,
        ..Default::default()
    };
    for point in mark.control_points() {
        if let Some(rect) =
            tiny_skia::Rect::from_xywh(point.x as f32 - 4.0, point.y as f32 - 4.0, 8.0, 8.0)
        {
            let path = PathBuilder::from_rect(rect);
            canvas.fill_path(
                &path,
                &white,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
            canvas.stroke_path(&path, &blue, &stroke, Transform::identity(), None);
        }
    }
}

fn draw_shape_mark(canvas: &mut PixmapMut<'_>, mark: &Mark, swap_rb: bool) {
    let path = match mark.kind {
        MarkKind::Rectangle { bounds } => skia_rect(bounds).map(PathBuilder::from_rect),
        MarkKind::RoundedRectangle { bounds, radius } => {
            skia_rect(bounds).and_then(|_| rounded_path(bounds, radius))
        }
        MarkKind::Ellipse { bounds } => skia_rect(bounds).and_then(PathBuilder::from_oval),
        _ => None,
    };
    let Some(path) = path else {
        return;
    };
    let paint = paint_for(mark.style.argb, swap_rb);
    if mark.style.fill {
        canvas.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    } else {
        let stroke = mark_stroke(&mark.style);
        canvas.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

pub(crate) fn premultiply_bgra_pixels(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let alpha = pixel[3];
        if alpha == 255 {
            continue;
        }
        if alpha == 0 {
            pixel[0] = 0;
            pixel[1] = 0;
            pixel[2] = 0;
            continue;
        }
        for channel in &mut pixel[..3] {
            *channel = ((u32::from(*channel) * u32::from(alpha) + 127) / 255) as u8;
        }
    }
}

pub(crate) fn paint_eraser_mask(mask: &mut Pixmap, points: &[Point], style: &MarkStyle) {
    draw_path(
        &mut mask.as_mut(),
        points,
        &paint_for(0xffffffff, false),
        &mark_stroke(style),
    );
}

#[inline]
pub(crate) fn erase_pixel(dst: &mut [u8; 4], src: &[u8; 4], alpha: u8) {
    if alpha == 0 {
        return;
    }
    if alpha == 255 {
        *dst = *src;
        return;
    }
    let a = u32::from(alpha);
    for c in 0..4 {
        dst[c] = ((u32::from(dst[c]) * (255 - a) + u32::from(src[c]) * a + 127) / 255) as u8;
    }
}

fn draw_mark(
    canvas: &mut PixmapMut<'_>,
    original: Option<&[u8]>,
    mark: &Mark,
    clip_size: (u32, u32),
    precomputed_label: Option<&Pixmap>,
    swap_rb: bool,
) -> Result<()> {
    let style = &mark.style;
    let paint = paint_for(style.argb, swap_rb);
    let stroke = mark_stroke(style);
    match &mark.kind {
        MarkKind::Rectangle { .. }
        | MarkKind::RoundedRectangle { .. }
        | MarkKind::Ellipse { .. } => draw_shape_mark(canvas, mark, swap_rb),
        MarkKind::Spotlight {
            bounds,
            outside_argb,
        } => {
            let whole = Rect {
                x: 0.0,
                y: 0.0,
                width: clip_size.0 as f64,
                height: clip_size.1 as f64,
            };
            let mut builder = PathBuilder::new();
            if let Some(rect) = skia_rect(whole) {
                builder.push_rect(rect);
            }
            if let Some(rect) = skia_rect(*bounds) {
                builder.push_rect(rect);
            }
            if let Some(path) = builder.finish() {
                canvas.fill_path(
                    &path,
                    &paint_for(*outside_argb, swap_rb),
                    FillRule::EvenOdd,
                    Transform::identity(),
                    None,
                );
            }
        }
        MarkKind::Brush { points }
        | MarkKind::Highlighter { points }
        | MarkKind::Eraser { points } => {
            let mut color = style.argb;
            if matches!(mark.kind, MarkKind::Highlighter { .. }) {
                color = (color & 0xffffff) | ((color >> 24).min(90) << 24);
            }
            if matches!(mark.kind, MarkKind::Eraser { .. }) {
                let original = original.context("Missing eraser source image")?;
                let mut mask = Pixmap::new(canvas.width(), canvas.height())
                    .context("Cannot allocate eraser mask")?;
                paint_eraser_mask(&mut mask, points, style);
                for ((dst, src), alpha) in canvas
                    .data_mut()
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(original.as_chunks::<4>().0)
                    .zip(mask.data().as_chunks::<4>().0)
                {
                    erase_pixel(dst, src, alpha[3]);
                }
            } else {
                draw_path(canvas, points, &paint_for(color, swap_rb), &stroke);
            }
        }
        MarkKind::Arrow { points, comment } | MarkKind::Polyline { points, comment } => {
            let owned_label = if precomputed_label.is_some() {
                None
            } else {
                comment
                    .as_ref()
                    .filter(|c| !c.text.is_empty())
                    .map(|c| text_bitmap(&c.text, &c.font, style.argb, swap_rb))
                    .transpose()?
            };
            let label = precomputed_label.or(owned_label.as_ref());
            let pos = comment
                .as_ref()
                .and_then(|c| placement(points, c.orientation));
            if let (Some(label), Some(pos)) = (label, pos) {
                // Cut the shaft only where it intersects the rotated label box.
                for pair in points.windows(2) {
                    draw_gapped_segment(
                        canvas,
                        pair[0],
                        pair[1],
                        pos,
                        (label.width() as f64 + 8.0, label.height() as f64 + 4.0),
                        &paint,
                        &stroke,
                    );
                }
            } else {
                draw_path(canvas, points, &paint, &stroke);
            }
            if matches!(mark.kind, MarkKind::Arrow { .. })
                && let Some(head) = arrow_head_points(points, style.width)
            {
                draw_path(canvas, &head, &paint, &stroke);
            }
            if let (Some(label), Some(pos)) = (label, pos) {
                draw_label(canvas, label, pos.center, pos.angle);
            }
        }
        MarkKind::Magnifier {
            center,
            radius,
            zoom,
            source,
        } => {
            let before = canvas.data_mut().to_vec();
            let bounds = Rect {
                x: center.x - radius,
                y: center.y - radius,
                width: radius * 2.0,
                height: radius * 2.0,
            };
            let (x0, y0, x1, y1) = pixel_bounds(bounds, clip_size.0, clip_size.1);
            let width = canvas.width() as usize;
            let max_x = clip_size.0.saturating_sub(1) as f64;
            let max_y = clip_size.1.saturating_sub(1) as f64;
            for y in y0..y1 {
                for x in x0..x1 {
                    if (x as f64 - center.x).hypot(y as f64 - center.y) > *radius {
                        continue;
                    }
                    let sx = (source.x + (x as f64 - center.x) / zoom.max(1.0)).clamp(0.0, max_x)
                        as usize;
                    let sy = (source.y + (y as f64 - center.y) / zoom.max(1.0)).clamp(0.0, max_y)
                        as usize;
                    let src = (sy * width + sx) * 4;
                    let dst = (y * width + x) * 4;
                    canvas.data_mut()[dst..dst + 4].copy_from_slice(&before[src..src + 4]);
                }
            }
            if let Some(rect) = skia_rect(bounds)
                && let Some(path) = PathBuilder::from_oval(rect)
            {
                canvas.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
            }
        }
        MarkKind::Text {
            position,
            text,
            angle,
        } => {
            let owned_label;
            let label = match precomputed_label {
                Some(label) => label,
                None => {
                    owned_label = text_bitmap(text, &style.font, style.argb, swap_rb)?;
                    &owned_label
                }
            };
            draw_label(
                canvas,
                label,
                Point {
                    x: position.x + label.width() as f64 * 0.5,
                    y: position.y + label.height() as f64 * 0.5,
                },
                *angle,
            );
        }
        MarkKind::Watermark {
            bounds,
            text,
            angle,
            spacing,
        } => {
            let label = text_bitmap(text, &style.font, style.argb, swap_rb)?;
            let step_x = label.width() as f64 + spacing.max(1.0);
            let step_y = label.height() as f64 + spacing.max(1.0);
            let mut layer = Pixmap::new(canvas.width(), canvas.height())
                .context("Cannot allocate watermark")?;
            let (x0, y0, x1, y1) = pixel_bounds(*bounds, clip_size.0, clip_size.1);
            let mut y = y0 as f64;
            while y < y1 as f64 {
                let mut x = x0 as f64;
                while x < x1 as f64 {
                    draw_label(
                        &mut layer.as_mut(),
                        &label,
                        Point {
                            x: x + label.width() as f64 * 0.5,
                            y: y + label.height() as f64 * 0.5,
                        },
                        *angle,
                    );
                    x += step_x;
                }
                y += step_y;
            }
            let width = canvas.width() as usize;
            for y in y0..y1 {
                for x in x0..x1 {
                    let i = (y * width + x) * 4;
                    composite(&mut canvas.data_mut()[i..i + 4], &layer.data()[i..i + 4]);
                }
            }
        }
        MarkKind::Sequence {
            center,
            number,
            radius,
        } => {
            if let Some(path) =
                PathBuilder::from_circle(center.x as f32, center.y as f32, *radius as f32)
            {
                canvas.fill_path(
                    &path,
                    &paint,
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
            }
            let owned_label;
            let label = match precomputed_label {
                Some(label) => label,
                None => {
                    let mut font = style.font.clone();
                    font.size = radius * 1.2;
                    font.bold = true;
                    owned_label = text_bitmap(&number.to_string(), &font, 0xffffffff, swap_rb)?;
                    &owned_label
                }
            };
            draw_label(canvas, label, *center, 0.0);
        }
        MarkKind::Mosaic {
            bounds,
            mode,
            strength,
        } => mosaic(
            canvas, *bounds, *mode, *strength, style.argb, clip_size, swap_rb,
        ),
        MarkKind::AutoMosaic {
            regions,
            mode,
            strength,
        } => {
            for bounds in regions {
                mosaic(
                    canvas, *bounds, *mode, *strength, style.argb, clip_size, swap_rb,
                );
            }
        }
    }
    Ok(())
}

fn mark_stroke(style: &MarkStyle) -> Stroke {
    Stroke {
        width: style.width.max(0.1) as f32,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Default::default()
    }
}

fn paint_for(argb: u32, swap_rb: bool) -> Paint<'static> {
    let (r, g, b, a) = (
        (argb >> 16) as u8,
        (argb >> 8) as u8,
        argb as u8,
        (argb >> 24) as u8,
    );
    let mut paint = Paint::default();
    if swap_rb {
        paint.set_color_rgba8(b, g, r, a);
    } else {
        paint.set_color_rgba8(r, g, b, a);
    }
    paint
}

fn skia_rect(r: Rect) -> Option<tiny_skia::Rect> {
    tiny_skia::Rect::from_xywh(r.x as f32, r.y as f32, r.width as f32, r.height as f32)
}
fn draw_path(canvas: &mut PixmapMut<'_>, points: &[Point], paint: &Paint<'_>, stroke: &Stroke) {
    if let Some(first) = points.first() {
        if points.len() == 1 {
            if let Some(path) =
                PathBuilder::from_circle(first.x as f32, first.y as f32, stroke.width * 0.5)
            {
                canvas.fill_path(&path, paint, FillRule::Winding, Transform::identity(), None);
            }
            return;
        }
        let mut path = PathBuilder::new();
        path.move_to(first.x as f32, first.y as f32);
        for point in &points[1..] {
            path.line_to(point.x as f32, point.y as f32);
        }
        if let Some(path) = path.finish() {
            canvas.stroke_path(&path, paint, stroke, Transform::identity(), None);
        }
    }
}
fn draw_gapped_segment(
    canvas: &mut PixmapMut<'_>,
    a: Point,
    b: Point,
    placement: CommentPlacement,
    size: (f64, f64),
    paint: &Paint<'_>,
    stroke: &Stroke,
) {
    let CommentPlacement { center, angle, .. } = placement;
    let (width, height) = size;
    let local = |p: Point| Point {
        x: (p.x - center.x) * angle.cos() + (p.y - center.y) * angle.sin(),
        y: -(p.x - center.x) * angle.sin() + (p.y - center.y) * angle.cos(),
    };
    let (p, q) = (local(a), local(b));
    let mut enter: f64 = 0.0;
    let mut exit: f64 = 1.0;
    for (start, delta, half) in [
        (p.x, q.x - p.x, width * 0.5),
        (p.y, q.y - p.y, height * 0.5),
    ] {
        if delta.abs() < 1e-9 {
            if start.abs() > half {
                draw_path(canvas, &[a, b], paint, stroke);
                return;
            }
        } else {
            let u = (-half - start) / delta;
            let v = (half - start) / delta;
            enter = enter.max(u.min(v));
            exit = exit.min(u.max(v));
        }
    }
    if enter >= exit {
        draw_path(canvas, &[a, b], paint, stroke);
        return;
    }
    let at = |t: f64| Point {
        x: a.x + (b.x - a.x) * t,
        y: a.y + (b.y - a.y) * t,
    };
    if enter > 0.0 {
        draw_path(canvas, &[a, at(enter)], paint, stroke);
    }
    if exit < 1.0 {
        draw_path(canvas, &[at(exit), b], paint, stroke);
    }
}
fn draw_label(canvas: &mut PixmapMut<'_>, label: &Pixmap, center: Point, angle: f64) {
    let (sin, cos) = angle.sin_cos();
    let x = label.width() as f64 * 0.5;
    let y = label.height() as f64 * 0.5;
    let transform = Transform::from_row(
        cos as f32,
        sin as f32,
        -sin as f32,
        cos as f32,
        (center.x - x * cos + y * sin) as f32,
        (center.y - x * sin - y * cos) as f32,
    );
    canvas.draw_pixmap(
        0,
        0,
        label.as_ref(),
        &PixmapPaint {
            quality: tiny_skia::FilterQuality::Bilinear,
            ..Default::default()
        },
        transform,
        None,
    );
}

pub(crate) fn render_ui_text(text: &str, size_px: f64, bold: bool, argb: u32) -> Result<Pixmap> {
    let bitmap = text_bitmap(
        text,
        &FontStyle {
            family: "Microsoft YaHei UI".into(),
            size: size_px,
            bold,
            ..Default::default()
        },
        argb,
        false,
    )?;
    let (mut left, mut top, mut right, mut bottom) = (bitmap.width(), bitmap.height(), 0, 0);
    for (index, pixel) in bitmap.pixels().iter().enumerate() {
        if pixel.alpha() != 0 {
            let x = index as u32 % bitmap.width();
            let y = index as u32 / bitmap.width();
            left = left.min(x);
            top = top.min(y);
            right = right.max(x + 1);
            bottom = bottom.max(y + 1);
        }
    }
    if right == 0 {
        return Pixmap::new(1, 1).context("Cannot allocate empty text");
    }
    bitmap
        .clone_rect(
            tiny_skia::IntRect::from_xywh(left as i32, top as i32, right - left, bottom - top)
                .context("Invalid text bounds")?,
        )
        .context("Cannot crop UI text")
}

/// GDI supplies system font fallback and shaping; the grayscale mask is composed
/// into premultiplied pixels, so text never relies on GDI's undefined DIB alpha.
fn text_bitmap(text: &str, style: &FontStyle, argb: u32, swap_rb: bool) -> Result<Pixmap> {
    if text.is_empty() {
        return Pixmap::new(1, 1).context("Cannot allocate empty text bitmap");
    }
    struct Resources {
        dc: HDC,
        font: HFONT,
        bitmap: HBITMAP,
        old_font: HGDIOBJ,
        old_bitmap: HGDIOBJ,
    }
    impl Drop for Resources {
        fn drop(&mut self) {
            unsafe {
                if !self.old_font.is_invalid() {
                    SelectObject(self.dc, self.old_font);
                }
                if !self.old_bitmap.is_invalid() {
                    SelectObject(self.dc, self.old_bitmap);
                }
                if !self.font.is_invalid() {
                    let _ = DeleteObject(self.font.into());
                }
                if !self.bitmap.is_invalid() {
                    let _ = DeleteObject(self.bitmap.into());
                }
                let _ = DeleteDC(self.dc);
            }
        }
    }
    unsafe {
        let dc = CreateCompatibleDC(None);
        ensure!(!dc.is_invalid(), "CreateCompatibleDC failed");
        let mut resources = Resources {
            dc,
            font: HFONT::default(),
            bitmap: HBITMAP::default(),
            old_font: HGDIOBJ::default(),
            old_bitmap: HGDIOBJ::default(),
        };
        let face: Vec<u16> = style.family.encode_utf16().chain(Some(0)).collect();
        resources.font = CreateFontW(
            -((style.size.clamp(1.0, 512.0) * 2.0).round() as i32),
            0,
            0,
            0,
            if style.bold {
                FW_SEMIBOLD.0 as i32
            } else {
                FW_NORMAL.0 as i32
            },
            u32::from(style.italic),
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            0,
            PCWSTR(face.as_ptr()),
        );
        ensure!(!resources.font.is_invalid(), "CreateFontW failed");
        resources.old_font = SelectObject(dc, resources.font.into());
        let mut utf16: Vec<u16> = text.encode_utf16().collect();
        let mut bounds = RECT::default();
        DrawTextW(dc, &mut utf16, &mut bounds, DT_CALCRECT | DT_NOPREFIX);
        let padding = (style.outline.clamp(0.0, 16.0).ceil() as i32 + 3) * 2;
        // Even high-resolution bounds make every output pixel an exact 2×2 box average.
        let width = ((bounds.right + padding * 2 + 1).clamp(2, 32768) & !1) as u32;
        let height = ((bounds.bottom + padding * 2 + 1).clamp(2, 16384) & !1) as u32;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        resources.bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
        resources.old_bitmap = SelectObject(dc, resources.bitmap.into());
        let mask =
            std::slice::from_raw_parts_mut(bits.cast::<u8>(), width as usize * height as usize * 4);
        mask.fill(0);
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00ffffff));
        bounds = RECT {
            left: padding,
            top: padding,
            right: width as i32 - padding,
            bottom: height as i32 - padding,
        };
        DrawTextW(dc, &mut utf16, &mut bounds, DT_NOPREFIX);
        GdiFlush().ok()?;
        let mut output = Pixmap::new(width, height).context("Cannot allocate text bitmap")?;
        if let Some(background) = style.background_argb {
            let (r, g, b, a) = (
                (background >> 16) as u8,
                (background >> 8) as u8,
                background as u8,
                (background >> 24) as u8,
            );
            let color = if swap_rb {
                tiny_skia::Color::from_rgba8(b, g, r, a)
            } else {
                tiny_skia::Color::from_rgba8(r, g, b, a)
            };
            output.fill(color);
        }
        let radius = (style.outline.clamp(0.0, 16.0) * 2.0).ceil() as i32;
        for y in 0..height as i32 {
            for x in 0..width as i32 {
                let index = (y as usize * width as usize + x as usize) * 4;
                if radius > 0 {
                    let mut coverage = 0;
                    for dy in -radius..=radius {
                        for dx in -radius..=radius {
                            if dx * dx + dy * dy > radius * radius {
                                continue;
                            }
                            let (sx, sy) = (x + dx, y + dy);
                            if sx >= 0 && sy >= 0 && sx < width as i32 && sy < height as i32 {
                                coverage = coverage
                                    .max(mask[(sy as usize * width as usize + sx as usize) * 4]);
                            }
                        }
                    }
                    blend_color(
                        &mut output.data_mut()[index..index + 4],
                        style.outline_argb,
                        coverage,
                        swap_rb,
                    );
                }
                blend_color(
                    &mut output.data_mut()[index..index + 4],
                    argb,
                    mask[index],
                    swap_rb,
                );
            }
        }
        let mut downsampled =
            Pixmap::new(width / 2, height / 2).context("Cannot allocate supersampled text")?;
        for y in 0..height as usize / 2 {
            for x in 0..width as usize / 2 {
                let source = (y * 2 * width as usize + x * 2) * 4;
                let target = (y * (width as usize / 2) + x) * 4;
                for channel in 0..4 {
                    let row = width as usize * 4;
                    let sum = u16::from(output.data()[source + channel])
                        + u16::from(output.data()[source + 4 + channel])
                        + u16::from(output.data()[source + row + channel])
                        + u16::from(output.data()[source + row + 4 + channel]);
                    downsampled.data_mut()[target + channel] = ((sum + 2) / 4) as u8;
                }
            }
        }
        Ok(downsampled)
    }
}
fn blend_color(dst: &mut [u8], argb: u32, coverage: u8, swap_rb: bool) {
    let alpha = (argb >> 24) * coverage as u32 / 255;
    let r = (((argb >> 16) & 255) * alpha / 255) as u8;
    let g = (((argb >> 8) & 255) * alpha / 255) as u8;
    let b = ((argb & 255) * alpha / 255) as u8;
    let source = if swap_rb {
        [b, g, r, alpha as u8]
    } else {
        [r, g, b, alpha as u8]
    };
    composite(dst, &source);
}
fn composite(dst: &mut [u8], source: &[u8]) {
    let inverse = 255 - source[3] as u32;
    for c in 0..4 {
        dst[c] = (source[c] as u32 + (dst[c] as u32 * inverse + 127) / 255).min(255) as u8;
    }
}
fn pixel_bounds(rect: Rect, width: u32, height: u32) -> (usize, usize, usize, usize) {
    (
        rect.x.floor().clamp(0.0, width as f64) as usize,
        rect.y.floor().clamp(0.0, height as f64) as usize,
        (rect.x + rect.width).ceil().clamp(0.0, width as f64) as usize,
        (rect.y + rect.height).ceil().clamp(0.0, height as f64) as usize,
    )
}
#[derive(Clone, Copy)]
struct PixelRect {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

impl PixelRect {
    fn width(self) -> usize {
        self.x1 - self.x0
    }
    fn height(self) -> usize {
        self.y1 - self.y0
    }
}

fn adaptive_mosaic_factor(width: usize, height: usize) -> f64 {
    let short_side = width.min(height) as f64;
    if short_side > 160.0 {
        (1.0 + (short_side - 160.0) / 480.0).min(2.5)
    } else {
        1.0
    }
}

fn pack_opaque_pixel(rgb: [u8; 3], swap_rb: bool) -> [u8; 4] {
    if swap_rb {
        [rgb[2], rgb[1], rgb[0], 255]
    } else {
        [rgb[0], rgb[1], rgb[2], 255]
    }
}

fn mix_rgb(a: [u8; 3], b: [u8; 3], t_256: u32) -> [u8; 3] {
    let inv = 256 - t_256;
    [
        ((u32::from(a[0]) * inv + u32::from(b[0]) * t_256 + 128) >> 8) as u8,
        ((u32::from(a[1]) * inv + u32::from(b[1]) * t_256 + 128) >> 8) as u8,
        ((u32::from(a[2]) * inv + u32::from(b[2]) * t_256 + 128) >> 8) as u8,
    ]
}

fn color_distance_sq(a: [u8; 3], b: [u8; 3]) -> i32 {
    let dr = i32::from(a[0]) - i32::from(b[0]);
    let dg = i32::from(a[1]) - i32::from(b[1]);
    let db = i32::from(a[2]) - i32::from(b[2]);
    dr * dr + dg * dg + db * db
}

fn blit_tiled_pattern(
    pixels: &mut [[u8; 4]],
    stride: usize,
    rect: PixelRect,
    tile: &[[u8; 4]],
    tile_size: (usize, usize),
) {
    let (tile_w, tile_h) = tile_size;
    for y in rect.y0..rect.y1 {
        let ty = y % tile_h;
        let tile_row = &tile[ty * tile_w..(ty + 1) * tile_w];
        let dst_row = &mut pixels[y * stride + rect.x0..y * stride + rect.x1];
        let mut x = rect.x0;
        let mut written = 0;
        while x < rect.x1 {
            let tx = x % tile_w;
            let chunk = (tile_w - tx).min(rect.x1 - x);
            dst_row[written..written + chunk].copy_from_slice(&tile_row[tx..tx + chunk]);
            x += chunk;
            written += chunk;
        }
    }
}

fn star5_sdf(dx: f64, dy: f64, r_out: f64, r_in: f64) -> f64 {
    let r = dx.hypot(dy);
    let half_sector = std::f64::consts::PI / 5.0;
    if r <= 1e-9 {
        return -r_in * half_sector.cos();
    }
    let sector = std::f64::consts::TAU / 5.0;
    let mut angle = (dy.atan2(dx) + std::f64::consts::FRAC_PI_2).rem_euclid(sector);
    if angle > half_sector {
        angle = sector - angle;
    }
    let qx = r * angle.cos();
    let qy = r * angle.sin();
    let ax = r_out;
    let ay = 0.0;
    let bx = r_in * half_sector.cos();
    let by = r_in * half_sector.sin();
    let ex = bx - ax;
    let ey = by - ay;
    let wx = qx - ax;
    let wy = qy - ay;
    let t = ((wx * ex + wy * ey) / (ex * ex + ey * ey)).clamp(0.0, 1.0);
    let dist = (wx - ex * t).hypot(wy - ey * t);
    let cross = ex * wy - ey * wx;
    if cross >= 0.0 { -dist } else { dist }
}

fn fill_opaque_pattern(
    pixels: &mut [[u8; 4]],
    stride: usize,
    rect: PixelRect,
    mode: MosaicMode,
    strength: f64,
    argb: u32,
    swap_rb: bool,
) {
    let base = [
        ((argb >> 16) & 0xff) as u8,
        ((argb >> 8) & 0xff) as u8,
        (argb & 0xff) as u8,
    ];
    let base_px = pack_opaque_pixel(base, swap_rb);
    if mode == MosaicMode::Solid {
        for y in rect.y0..rect.y1 {
            pixels[y * stride + rect.x0..y * stride + rect.x1].fill(base_px);
        }
        return;
    }
    let luma =
        (u32::from(base[0]) * 299 + u32::from(base[1]) * 587 + u32::from(base[2]) * 114) / 1000;
    let contrast = if luma >= 145 {
        [29u8, 36, 33]
    } else {
        [252u8, 250, 245]
    };
    match mode {
        MosaicMode::Stripe => {
            let period = strength.round().clamp(10.0, 48.0) as usize;
            let band = (period * 3 / 8).max(3);
            let stripe_px = pack_opaque_pixel(mix_rgb(base, contrast, 88), swap_rb);
            for y in rect.y0..rect.y1 {
                let row = &mut pixels[y * stride + rect.x0..y * stride + rect.x1];
                let mut rem = (rect.x0 + y) % period;
                for px in row {
                    *px = if rem < band { stripe_px } else { base_px };
                    rem += 1;
                    if rem == period {
                        rem = 0;
                    }
                }
            }
        }
        MosaicMode::Dot => {
            let step = ((strength.round().clamp(10.0, 48.0) as usize + 1) & !1).max(10);
            let tile_w = step;
            let tile_h = step * 2;
            let dot_rgb = mix_rgb(base, contrast, 118);
            let radius = (step as f64 * 0.27).max(2.2);
            let half = step as f64 * 0.5;
            let mut tile = vec![base_px; tile_w * tile_h];
            for ty in 0..tile_h {
                let shifted = ty >= step;
                let cy = if shifted { half + step as f64 } else { half };
                for tx in 0..tile_w {
                    let px = tx as f64 + 0.5;
                    let py = ty as f64 + 0.5;
                    let dx = if shifted {
                        if px > half { step as f64 - px } else { px }
                    } else {
                        px - half
                    };
                    let dist = dx.hypot(py - cy);
                    let coverage = ((radius + 0.6 - dist) / 1.2).clamp(0.0, 1.0);
                    if coverage > 0.0 {
                        let t = (coverage * 256.0).round() as u32;
                        tile[ty * tile_w + tx] =
                            pack_opaque_pixel(mix_rgb(base, dot_rgb, t), swap_rb);
                    }
                }
            }
            blit_tiled_pattern(pixels, stride, rect, &tile, (tile_w, tile_h));
        }
        MosaicMode::Grid => {
            let cell = strength.round().clamp(10.0, 48.0) as usize;
            let line = (cell / 7).clamp(1, 3);
            let line_px = pack_opaque_pixel(mix_rgb(base, contrast, 74), swap_rb);
            let cross_px = pack_opaque_pixel(mix_rgb(base, contrast, 132), swap_rb);
            let mut tile = vec![base_px; cell * cell];
            for ty in 0..cell {
                let on_h = ty < line;
                for tx in 0..cell {
                    let on_v = tx < line;
                    tile[ty * cell + tx] = match (on_h, on_v) {
                        (true, true) => cross_px,
                        (true, false) | (false, true) => line_px,
                        (false, false) => base_px,
                    };
                }
            }
            blit_tiled_pattern(pixels, stride, rect, &tile, (cell, cell));
        }
        MosaicMode::Sticker => {
            let cell = (((strength * 1.4).round().clamp(22.0, 56.0) as usize) + 1) & !1;
            let tile_w = cell * 2;
            let tile_h = cell * 2;
            let primary_star = if luma < 145 {
                [255u8, 224, 122]
            } else {
                [245u8, 176, 52]
            };
            let star_rgb = if color_distance_sq(base, primary_star) >= 8_100 {
                primary_star
            } else if luma < 145 {
                [255u8, 246, 214]
            } else {
                [38u8, 152, 136]
            };
            let outline_rgb = mix_rgb(star_rgb, contrast, 88);
            let spark_rgb = mix_rgb(base, star_rgb, 180);
            let half = cell as f64 * 0.5;
            let r_out = cell as f64 * 0.34;
            let r_in = r_out * 0.50;
            let round = (r_out * 0.12).max(0.6);
            let hole_r = (r_out * 0.21).max(1.2);
            let r_spark = (cell as f64 * 0.17).max(2.6);
            let stars = [(half, half), (cell as f64 + half, cell as f64 + half)];
            let sparks = [(cell as f64 + half, half), (half, cell as f64 + half)];
            let mut tile = vec![base_px; tile_w * tile_h];
            for ty in 0..tile_h {
                let py = ty as f64 + 0.5;
                for tx in 0..tile_w {
                    let px = tx as f64 + 0.5;
                    let mut rgb = base;
                    for (cx, cy) in stars {
                        let dx = px - cx;
                        let dy = py - cy;
                        if dx.abs() > r_out + 2.0 || dy.abs() > r_out + 2.0 {
                            continue;
                        }
                        let sdf = star5_sdf(dx, dy, r_out - round, r_in - round) - round;
                        if sdf <= 0.8 {
                            let outer = ((0.8 - sdf) / 1.6).clamp(0.0, 1.0);
                            let inner = ((-0.6 - sdf) / 1.2).clamp(0.0, 1.0);
                            let star_tone =
                                mix_rgb(outline_rgb, star_rgb, (inner * 256.0).round() as u32);
                            // Keep any decorative inner cutout filled with the opaque base color.
                            let hole_t = ((hole_r + 0.6 - dx.hypot(dy)) / 1.2).clamp(0.0, 1.0);
                            let sticker_rgb =
                                mix_rgb(star_tone, base, (hole_t * 256.0).round() as u32);
                            rgb = mix_rgb(rgb, sticker_rgb, (outer * 256.0).round() as u32);
                        }
                    }
                    for (cx, cy) in sparks {
                        let dx = (px - cx).abs();
                        let dy = (py - cy).abs();
                        if dx > r_spark + 1.0 || dy > r_spark + 1.0 {
                            continue;
                        }
                        let metric = (dx / r_spark).sqrt() + (dy / r_spark).sqrt();
                        let cov = ((1.06 - metric) / 0.24).clamp(0.0, 1.0);
                        if cov > 0.0 {
                            rgb = mix_rgb(rgb, spark_rgb, (cov * 256.0).round() as u32);
                        }
                    }
                    tile[ty * tile_w + tx] = pack_opaque_pixel(rgb, swap_rb);
                }
            }
            blit_tiled_pattern(pixels, stride, rect, &tile, (tile_w, tile_h));
        }
        _ => {}
    }
}

fn box_radii_for_sigma(sigma: f64) -> [usize; 3] {
    let n = 3.0;
    let w_ideal = (12.0 * sigma * sigma / n + 1.0).sqrt();
    let mut wl = w_ideal.floor() as usize;
    if (wl & 1) == 0 {
        wl = wl.saturating_sub(1);
    }
    let wl = wl.max(1);
    let wu = wl + 2;
    let m_ideal = (12.0 * sigma * sigma - n * (wl * wl) as f64 - 4.0 * n * wl as f64 - 3.0 * n)
        / (-4.0 * wl as f64 - 4.0);
    let m = m_ideal.round().clamp(0.0, n) as usize;
    let mut radii = [0usize; 3];
    for (i, slot) in radii.iter_mut().enumerate() {
        let w = if i < m { wl } else { wu };
        *slot = w / 2;
    }
    if radii == [0, 0, 0] {
        radii[0] = 1;
    }
    radii
}

#[inline]
fn box_blur_recip_q24(window: u32) -> u32 {
    (1u64 << 24).div_ceil(u64::from(window)) as u32
}

#[inline]
fn box_blur_finish_pixel(sum: [u32; 4], half: u32, recip: u32) -> [u8; 4] {
    [
        (((sum[0] + half) * recip) >> 24) as u8,
        (((sum[1] + half) * recip) >> 24) as u8,
        (((sum[2] + half) * recip) >> 24) as u8,
        (((sum[3] + half) * recip) >> 24) as u8,
    ]
}

fn box_blur_horizontal(
    src: &[[u8; 4]],
    dst: &mut [[u8; 4]],
    width: usize,
    height: usize,
    radius: usize,
) {
    if radius == 0 {
        dst.copy_from_slice(src);
        return;
    }
    let window = (radius * 2 + 1) as u32;
    let half = window / 2;
    let last = width - 1;
    let init_left = (radius + 1) as u32;
    if window <= 256 && width > radius * 2 + 1 {
        let recip = box_blur_recip_q24(window);
        let mid_end = width - 1 - radius;
        for (row, out) in src.chunks_exact(width).zip(dst.chunks_exact_mut(width)) {
            let first = row[0];
            let mut sum = [
                u32::from(first[0]) * init_left,
                u32::from(first[1]) * init_left,
                u32::from(first[2]) * init_left,
                u32::from(first[3]) * init_left,
            ];
            for &p in &row[1..=radius] {
                sum[0] += u32::from(p[0]);
                sum[1] += u32::from(p[1]);
                sum[2] += u32::from(p[2]);
                sum[3] += u32::from(p[3]);
            }
            for (out_px, &add) in out[..radius]
                .iter_mut()
                .zip(&row[radius + 1..radius * 2 + 1])
            {
                *out_px = box_blur_finish_pixel(sum, half, recip);
                sum[0] = sum[0] + u32::from(add[0]) - u32::from(first[0]);
                sum[1] = sum[1] + u32::from(add[1]) - u32::from(first[1]);
                sum[2] = sum[2] + u32::from(add[2]) - u32::from(first[2]);
                sum[3] = sum[3] + u32::from(add[3]) - u32::from(first[3]);
            }
            for ((out_px, &remove), &add) in out[radius..mid_end]
                .iter_mut()
                .zip(&row[..mid_end - radius])
                .zip(&row[radius * 2 + 1..width])
            {
                *out_px = box_blur_finish_pixel(sum, half, recip);
                sum[0] = sum[0] + u32::from(add[0]) - u32::from(remove[0]);
                sum[1] = sum[1] + u32::from(add[1]) - u32::from(remove[1]);
                sum[2] = sum[2] + u32::from(add[2]) - u32::from(remove[2]);
                sum[3] = sum[3] + u32::from(add[3]) - u32::from(remove[3]);
            }
            let tail = row[last];
            for (out_px, &remove) in out[mid_end..last]
                .iter_mut()
                .zip(&row[mid_end - radius..last - radius])
            {
                *out_px = box_blur_finish_pixel(sum, half, recip);
                sum[0] = sum[0] + u32::from(tail[0]) - u32::from(remove[0]);
                sum[1] = sum[1] + u32::from(tail[1]) - u32::from(remove[1]);
                sum[2] = sum[2] + u32::from(tail[2]) - u32::from(remove[2]);
                sum[3] = sum[3] + u32::from(tail[3]) - u32::from(remove[3]);
            }
            out[last] = box_blur_finish_pixel(sum, half, recip);
        }
        return;
    }
    for y in 0..height {
        let row = &src[y * width..(y + 1) * width];
        let out = &mut dst[y * width..(y + 1) * width];
        let first = row[0];
        let mut sum = [
            u32::from(first[0]) * init_left,
            u32::from(first[1]) * init_left,
            u32::from(first[2]) * init_left,
            u32::from(first[3]) * init_left,
        ];
        for k in 1..=radius {
            let p = row[k.min(last)];
            sum[0] += u32::from(p[0]);
            sum[1] += u32::from(p[1]);
            sum[2] += u32::from(p[2]);
            sum[3] += u32::from(p[3]);
        }
        for x in 0..width {
            out[x] = [
                ((sum[0] + half) / window) as u8,
                ((sum[1] + half) / window) as u8,
                ((sum[2] + half) / window) as u8,
                ((sum[3] + half) / window) as u8,
            ];
            if x + 1 < width {
                let remove = row[x.saturating_sub(radius)];
                let add = row[(x + 1 + radius).min(last)];
                sum[0] = sum[0] + u32::from(add[0]) - u32::from(remove[0]);
                sum[1] = sum[1] + u32::from(add[1]) - u32::from(remove[1]);
                sum[2] = sum[2] + u32::from(add[2]) - u32::from(remove[2]);
                sum[3] = sum[3] + u32::from(add[3]) - u32::from(remove[3]);
            }
        }
    }
}

fn blur_vertical_step(out: &mut [u8], sum: &mut [u32], remove: &[u8], add: &[u8], window: u32) {
    let n = out.len();
    let sum = &mut sum[..n];
    let remove = &remove[..n];
    let add = &add[..n];
    let half = window / 2;
    if window <= 256 {
        let recip = box_blur_recip_q24(window);
        for (((dst, acc), &rem), &inc) in out.iter_mut().zip(sum).zip(remove).zip(add) {
            let cur = *acc;
            *dst = (((cur + half) * recip) >> 24) as u8;
            *acc = cur + u32::from(inc) - u32::from(rem);
        }
    } else {
        for (((dst, acc), &rem), &inc) in out.iter_mut().zip(sum).zip(remove).zip(add) {
            let cur = *acc;
            *dst = ((cur + half) / window) as u8;
            *acc = cur + u32::from(inc) - u32::from(rem);
        }
    }
}

fn blur_vertical_finish(out: &mut [u8], sum: &[u32], window: u32) {
    let n = out.len();
    let sum = &sum[..n];
    let half = window / 2;
    if window <= 256 {
        let recip = box_blur_recip_q24(window);
        for (dst, &acc) in out.iter_mut().zip(sum) {
            *dst = (((acc + half) * recip) >> 24) as u8;
        }
    } else {
        for (dst, &acc) in out.iter_mut().zip(sum) {
            *dst = ((acc + half) / window) as u8;
        }
    }
}

fn box_blur_vertical(
    src: &[[u8; 4]],
    dst: &mut [[u8; 4]],
    sum_row: &mut [[u32; 4]],
    size: (usize, usize),
    radius: usize,
) {
    if radius == 0 {
        dst.copy_from_slice(src);
        return;
    }
    let (width, height) = size;
    let window = (radius * 2 + 1) as u32;
    let last_y = height - 1;
    let init_top = (radius + 1) as u32;
    let sum_flat = sum_row.as_flattened_mut();
    let first_flat = src[..width].as_flattened();
    for (acc, &p) in sum_flat.iter_mut().zip(first_flat) {
        *acc = u32::from(p) * init_top;
    }
    for k in 1..=radius {
        let row_y = k.min(last_y);
        let row_flat = src[row_y * width..(row_y + 1) * width].as_flattened();
        for (acc, &p) in sum_flat.iter_mut().zip(row_flat) {
            *acc += u32::from(p);
        }
    }
    for y in 0..last_y {
        let out_flat = dst[y * width..(y + 1) * width].as_flattened_mut();
        let remove_y = y.saturating_sub(radius);
        let add_y = (y + 1 + radius).min(last_y);
        let remove_flat = src[remove_y * width..(remove_y + 1) * width].as_flattened();
        let add_flat = src[add_y * width..(add_y + 1) * width].as_flattened();
        blur_vertical_step(out_flat, sum_flat, remove_flat, add_flat, window);
    }
    let out_flat = dst[last_y * width..height * width].as_flattened_mut();
    blur_vertical_finish(out_flat, sum_flat, window);
}

fn box_blur_3pass(buf: &mut [[u8; 4]], width: usize, height: usize, sigma: f64) {
    let radii = box_radii_for_sigma(sigma);
    let mut tmp = vec![[0u8; 4]; width * height];
    let mut sum_row = vec![[0u32; 4]; width];
    for radius in radii {
        if radius == 0 {
            continue;
        }
        box_blur_horizontal(buf, &mut tmp, width, height, radius);
        box_blur_vertical(&tmp, buf, &mut sum_row, (width, height), radius);
    }
}

fn downsample_box(
    pixels: &[[u8; 4]],
    stride: usize,
    rect: PixelRect,
    scale: usize,
) -> (Vec<[u8; 4]>, usize, usize) {
    let width = rect.width();
    let height = rect.height();
    let dw = width.div_ceil(scale);
    let dh = height.div_ceil(scale);
    let mut small = vec![[0u8; 4]; dw * dh];
    let mut sum_row = vec![[0u32; 4]; dw];
    let full_dx = width / scale;
    let rem_x = width - full_dx * scale;
    for dy in 0..dh {
        let sy0 = rect.y0 + dy * scale;
        let sy1 = (sy0 + scale).min(rect.y1);
        let rows = sy1 - sy0;
        sum_row.fill([0; 4]);
        for sy in sy0..sy1 {
            let row = &pixels[sy * stride + rect.x0..sy * stride + rect.x1];
            match scale {
                4 => {
                    for (acc, chunk) in sum_row[..full_dx].iter_mut().zip(row.as_chunks::<4>().0) {
                        acc[0] += u32::from(chunk[0][0])
                            + u32::from(chunk[1][0])
                            + u32::from(chunk[2][0])
                            + u32::from(chunk[3][0]);
                        acc[1] += u32::from(chunk[0][1])
                            + u32::from(chunk[1][1])
                            + u32::from(chunk[2][1])
                            + u32::from(chunk[3][1]);
                        acc[2] += u32::from(chunk[0][2])
                            + u32::from(chunk[1][2])
                            + u32::from(chunk[2][2])
                            + u32::from(chunk[3][2]);
                        acc[3] += u32::from(chunk[0][3])
                            + u32::from(chunk[1][3])
                            + u32::from(chunk[2][3])
                            + u32::from(chunk[3][3]);
                    }
                }
                2 => {
                    for (acc, chunk) in sum_row[..full_dx].iter_mut().zip(row.as_chunks::<2>().0) {
                        acc[0] += u32::from(chunk[0][0]) + u32::from(chunk[1][0]);
                        acc[1] += u32::from(chunk[0][1]) + u32::from(chunk[1][1]);
                        acc[2] += u32::from(chunk[0][2]) + u32::from(chunk[1][2]);
                        acc[3] += u32::from(chunk[0][3]) + u32::from(chunk[1][3]);
                    }
                }
                _ => {
                    for (acc, chunk) in sum_row[..full_dx].iter_mut().zip(row.chunks_exact(scale)) {
                        for &p in chunk {
                            acc[0] += u32::from(p[0]);
                            acc[1] += u32::from(p[1]);
                            acc[2] += u32::from(p[2]);
                            acc[3] += u32::from(p[3]);
                        }
                    }
                }
            }
            if rem_x > 0 {
                let acc = &mut sum_row[full_dx];
                for &p in &row[full_dx * scale..] {
                    acc[0] += u32::from(p[0]);
                    acc[1] += u32::from(p[1]);
                    acc[2] += u32::from(p[2]);
                    acc[3] += u32::from(p[3]);
                }
            }
        }
        let out_row = &mut small[dy * dw..(dy + 1) * dw];
        if rows == scale && scale == 4 {
            for (out, &acc) in out_row[..full_dx]
                .as_flattened_mut()
                .iter_mut()
                .zip(sum_row[..full_dx].as_flattened())
            {
                *out = ((acc + 8) >> 4) as u8;
            }
        } else if rows == scale && scale == 2 {
            for (out, &acc) in out_row[..full_dx]
                .as_flattened_mut()
                .iter_mut()
                .zip(sum_row[..full_dx].as_flattened())
            {
                *out = ((acc + 2) >> 2) as u8;
            }
        } else {
            let count = (scale * rows) as u32;
            let half = count / 2;
            for (out, &acc) in out_row[..full_dx]
                .as_flattened_mut()
                .iter_mut()
                .zip(sum_row[..full_dx].as_flattened())
            {
                *out = ((acc + half) / count) as u8;
            }
        }
        if rem_x > 0 {
            let count = (rem_x * rows) as u32;
            let half = count / 2;
            let acc = sum_row[full_dx];
            out_row[full_dx] = [
                ((acc[0] + half) / count) as u8,
                ((acc[1] + half) / count) as u8,
                ((acc[2] + half) / count) as u8,
                ((acc[3] + half) / count) as u8,
            ];
        }
    }
    (small, dw, dh)
}

#[inline]
fn scale_pixel_u16<const K: u16>(p: [u8; 4]) -> [u16; 4] {
    [
        u16::from(p[0]) * K,
        u16::from(p[1]) * K,
        u16::from(p[2]) * K,
        u16::from(p[3]) * K,
    ]
}

#[inline]
fn mix_pixel_u16<const W0: u16, const W1: u16>(a: [u8; 4], b: [u8; 4]) -> [u16; 4] {
    [
        u16::from(a[0]) * W0 + u16::from(b[0]) * W1,
        u16::from(a[1]) * W0 + u16::from(b[1]) * W1,
        u16::from(a[2]) * W0 + u16::from(b[2]) * W1,
        u16::from(a[3]) * W0 + u16::from(b[3]) * W1,
    ]
}

fn upsample_horiz_4x(src_row: &[[u8; 4]], dst: &mut [[u16; 4]]) {
    let width = dst.len();
    let dw = src_row.len();
    if dw <= 1 || width <= 2 {
        dst.fill(scale_pixel_u16::<8>(src_row[0]));
        return;
    }
    let first = scale_pixel_u16::<8>(src_row[0]);
    dst[0] = first;
    dst[1] = first;
    let full_pairs = ((width - 2) / 4).min(dw - 1);
    for (out, pair) in dst[2..2 + full_pairs * 4]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src_row.windows(2))
    {
        let a = pair[0];
        let b = pair[1];
        out[0] = mix_pixel_u16::<7, 1>(a, b);
        out[1] = mix_pixel_u16::<5, 3>(a, b);
        out[2] = mix_pixel_u16::<3, 5>(a, b);
        out[3] = mix_pixel_u16::<1, 7>(a, b);
    }
    let pos = 2 + full_pairs * 4;
    if pos < width {
        if full_pairs < dw - 1 {
            let a = src_row[full_pairs];
            let b = src_row[full_pairs + 1];
            let tail = [
                mix_pixel_u16::<7, 1>(a, b),
                mix_pixel_u16::<5, 3>(a, b),
                mix_pixel_u16::<3, 5>(a, b),
            ];
            let rem = width - pos;
            dst[pos..width].copy_from_slice(&tail[..rem]);
        } else {
            dst[pos..width].fill(scale_pixel_u16::<8>(src_row[dw - 1]));
        }
    }
}

fn upsample_horiz_2x(src_row: &[[u8; 4]], dst: &mut [[u16; 4]]) {
    let width = dst.len();
    let dw = src_row.len();
    if dw <= 1 || width <= 1 {
        dst.fill(scale_pixel_u16::<4>(src_row[0]));
        return;
    }
    dst[0] = scale_pixel_u16::<4>(src_row[0]);
    let full_pairs = ((width - 1) / 2).min(dw - 1);
    for (out, pair) in dst[1..1 + full_pairs * 2]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(src_row.windows(2))
    {
        let a = pair[0];
        let b = pair[1];
        out[0] = mix_pixel_u16::<3, 1>(a, b);
        out[1] = mix_pixel_u16::<1, 3>(a, b);
    }
    let pos = 1 + full_pairs * 2;
    if pos < width {
        if full_pairs < dw - 1 {
            dst[pos] = mix_pixel_u16::<3, 1>(src_row[full_pairs], src_row[full_pairs + 1]);
        } else {
            dst[pos..width].fill(scale_pixel_u16::<4>(src_row[dw - 1]));
        }
    }
}

fn blend_u16_rows<const WY0: u16, const WY1: u16, const ROUND: u16, const SHIFT: u32>(
    h0: &[u16],
    h1: &[u16],
    dst: &mut [u8],
) {
    let n = dst.len();
    let h0 = &h0[..n];
    let h1 = &h1[..n];
    for ((out, &a), &b) in dst.iter_mut().zip(h0).zip(h1) {
        *out = ((a * WY0 + b * WY1 + ROUND) >> SHIFT) as u8;
    }
}

fn finish_u16_row<const ROUND: u16, const SHIFT: u32>(h0: &[u16], dst: &mut [u8]) {
    let n = dst.len();
    let h0 = &h0[..n];
    for (out, &a) in dst.iter_mut().zip(h0) {
        *out = ((a + ROUND) >> SHIFT) as u8;
    }
}

struct HorizRowCache {
    row_a: Vec<[u16; 4]>,
    row_b: Vec<[u16; 4]>,
    idx_a: Option<usize>,
    idx_b: Option<usize>,
}

impl HorizRowCache {
    fn new(width: usize) -> Self {
        Self {
            row_a: vec![[0u16; 4]; width],
            row_b: vec![[0u16; 4]; width],
            idx_a: None,
            idx_b: None,
        }
    }

    fn single(&mut self, iy: usize, fill: impl Fn(usize, &mut [[u16; 4]])) -> &[u16] {
        if self.idx_a == Some(iy) {
            return self.row_a.as_flattened();
        }
        if self.idx_b == Some(iy) {
            return self.row_b.as_flattened();
        }
        fill(iy, &mut self.row_a);
        self.idx_a = Some(iy);
        self.row_a.as_flattened()
    }

    fn pair(
        &mut self,
        iy0: usize,
        iy1: usize,
        fill: impl Fn(usize, &mut [[u16; 4]]),
    ) -> (&[u16], &[u16]) {
        if self.idx_a == Some(iy0) && self.idx_b == Some(iy1) {
            return (self.row_a.as_flattened(), self.row_b.as_flattened());
        }
        if self.idx_b == Some(iy0) {
            std::mem::swap(&mut self.row_a, &mut self.row_b);
            std::mem::swap(&mut self.idx_a, &mut self.idx_b);
        } else if self.idx_a != Some(iy0) {
            fill(iy0, &mut self.row_a);
            self.idx_a = Some(iy0);
        }
        if self.idx_b != Some(iy1) {
            fill(iy1, &mut self.row_b);
            self.idx_b = Some(iy1);
        }
        (self.row_a.as_flattened(), self.row_b.as_flattened())
    }
}

fn upsample_bilinear(
    src: &[[u8; 4]],
    src_size: (usize, usize),
    pixels: &mut [[u8; 4]],
    stride: usize,
    rect: PixelRect,
    scale: usize,
) {
    let (dw, dh) = src_size;
    let width = rect.width();
    let height = rect.height();
    let mut cache = HorizRowCache::new(width);
    if scale == 4 {
        let fill = |iy: usize, dst: &mut [[u16; 4]]| {
            upsample_horiz_4x(&src[iy * dw..(iy + 1) * dw], dst);
        };
        for y in 0..height {
            let row_start = (rect.y0 + y) * stride;
            let dst = pixels[row_start + rect.x0..row_start + rect.x1].as_flattened_mut();
            if dh <= 1 || y < 2 {
                let h0 = cache.single(0, fill);
                finish_u16_row::<4, 3>(h0, dst);
                continue;
            }
            let num = y - 2;
            let iy0 = num / 4;
            if iy0 >= dh - 1 {
                let h0 = cache.single(dh - 1, fill);
                finish_u16_row::<4, 3>(h0, dst);
                continue;
            }
            let (h0, h1) = cache.pair(iy0, iy0 + 1, fill);
            match num & 3 {
                0 => blend_u16_rows::<7, 1, 32, 6>(h0, h1, dst),
                1 => blend_u16_rows::<5, 3, 32, 6>(h0, h1, dst),
                2 => blend_u16_rows::<3, 5, 32, 6>(h0, h1, dst),
                _ => blend_u16_rows::<1, 7, 32, 6>(h0, h1, dst),
            }
        }
        return;
    }
    if scale == 2 {
        let fill = |iy: usize, dst: &mut [[u16; 4]]| {
            upsample_horiz_2x(&src[iy * dw..(iy + 1) * dw], dst);
        };
        for y in 0..height {
            let row_start = (rect.y0 + y) * stride;
            let dst = pixels[row_start + rect.x0..row_start + rect.x1].as_flattened_mut();
            if dh <= 1 || y == 0 {
                let h0 = cache.single(0, fill);
                finish_u16_row::<2, 2>(h0, dst);
                continue;
            }
            let num = y - 1;
            let iy0 = num / 2;
            if iy0 >= dh - 1 {
                let h0 = cache.single(dh - 1, fill);
                finish_u16_row::<2, 2>(h0, dst);
                continue;
            }
            let (h0, h1) = cache.pair(iy0, iy0 + 1, fill);
            if (num & 1) == 0 {
                blend_u16_rows::<3, 1, 8, 4>(h0, h1, dst);
            } else {
                blend_u16_rows::<1, 3, 8, 4>(h0, h1, dst);
            }
        }
        return;
    }
    let scale_f = scale as f64;
    let max_x = (dw - 1) as f64;
    let max_y = (dh - 1) as f64;
    let x_lut: Vec<(usize, usize, u16, u16)> = (0..width)
        .map(|x| {
            let fx = ((x as f64 + 0.5) / scale_f - 0.5).clamp(0.0, max_x);
            let ix0 = fx.floor() as usize;
            let ix1 = (ix0 + 1).min(dw - 1);
            let wx1 = ((fx - ix0 as f64) * 256.0).round().clamp(0.0, 256.0) as u16;
            (ix0, ix1, 256 - wx1, wx1)
        })
        .collect();
    let fill = |iy: usize, dst: &mut [[u16; 4]]| {
        let src_row = &src[iy * dw..(iy + 1) * dw];
        for (out, &(ix0, ix1, wx0, wx1)) in dst.iter_mut().zip(&x_lut) {
            let p0 = src_row[ix0];
            let p1 = src_row[ix1];
            *out = [
                u16::from(p0[0]) * wx0 + u16::from(p1[0]) * wx1,
                u16::from(p0[1]) * wx0 + u16::from(p1[1]) * wx1,
                u16::from(p0[2]) * wx0 + u16::from(p1[2]) * wx1,
                u16::from(p0[3]) * wx0 + u16::from(p1[3]) * wx1,
            ];
        }
    };
    for y in 0..height {
        let fy = ((y as f64 + 0.5) / scale_f - 0.5).clamp(0.0, max_y);
        let iy0 = fy.floor() as usize;
        let iy1 = (iy0 + 1).min(dh - 1);
        let wy1 = ((fy - iy0 as f64) * 256.0).round().clamp(0.0, 256.0) as u32;
        let wy0 = 256 - wy1;
        let row_start = (rect.y0 + y) * stride;
        let dst = pixels[row_start + rect.x0..row_start + rect.x1].as_flattened_mut();
        if iy0 == iy1 || wy1 == 0 {
            let h0 = cache.single(iy0, fill);
            for (out, &a) in dst.iter_mut().zip(h0) {
                *out = ((u32::from(a) + 128) >> 8) as u8;
            }
        } else if wy0 == 0 {
            let h1 = cache.single(iy1, fill);
            for (out, &b) in dst.iter_mut().zip(h1) {
                *out = ((u32::from(b) + 128) >> 8) as u8;
            }
        } else {
            let (h0, h1) = cache.pair(iy0, iy1, fill);
            let n = dst.len();
            for ((out, &a), &b) in dst.iter_mut().zip(&h0[..n]).zip(&h1[..n]) {
                *out = ((u32::from(a) * wy0 + u32::from(b) * wy1 + 32_768) >> 16) as u8;
            }
        }
    }
}

fn gaussian_blur_region(pixels: &mut [[u8; 4]], stride: usize, rect: PixelRect, sigma: f64) {
    let width = rect.width();
    let height = rect.height();
    if sigma >= 10.0 && width >= 64 && height >= 64 {
        let scale = if sigma >= 24.0 && width >= 128 && height >= 128 {
            4
        } else {
            2
        };
        let (mut small, dw, dh) = downsample_box(pixels, stride, rect, scale);
        box_blur_3pass(&mut small, dw, dh, sigma / scale as f64);
        upsample_bilinear(&small, (dw, dh), pixels, stride, rect, scale);
        return;
    }
    if rect.x0 == 0 && rect.x1 == stride {
        box_blur_3pass(
            &mut pixels[rect.y0 * stride..rect.y1 * stride],
            width,
            height,
            sigma,
        );
        return;
    }
    let mut region = Vec::with_capacity(width * height);
    for y in rect.y0..rect.y1 {
        region.extend_from_slice(&pixels[y * stride + rect.x0..y * stride + rect.x1]);
    }
    box_blur_3pass(&mut region, width, height, sigma);
    for (dy, y) in (rect.y0..rect.y1).enumerate() {
        let src = &region[dy * width..(dy + 1) * width];
        pixels[y * stride + rect.x0..y * stride + rect.x1].copy_from_slice(src);
    }
}

fn mosaic(
    canvas: &mut PixmapMut<'_>,
    bounds: Rect,
    mode: MosaicMode,
    strength: f64,
    argb: u32,
    clip_size: (u32, u32),
    swap_rb: bool,
) {
    let max_w = clip_size.0.min(canvas.width());
    let max_h = clip_size.1.min(canvas.height());
    let (x0, y0, x1, y1) = pixel_bounds(bounds, max_w, max_h);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let rect = PixelRect { x0, y0, x1, y1 };
    let stride = canvas.width() as usize;
    let pixels = canvas.data_mut().as_chunks_mut::<4>().0;
    let strength = if strength.is_finite() { strength } else { 12.0 };
    if mode.is_opaque_mask() {
        fill_opaque_pattern(pixels, stride, rect, mode, strength, argb, swap_rb);
        return;
    }
    let factor = adaptive_mosaic_factor(rect.width(), rect.height());
    match mode {
        MosaicMode::Pixel => {
            let size = (strength.clamp(2.0, 256.0) * factor)
                .round()
                .clamp(2.0, 256.0) as usize;
            for y in (y0..y1).step_by(size) {
                for x in (x0..x1).step_by(size) {
                    let end_x = (x + size).min(x1);
                    let end_y = (y + size).min(y1);
                    // One mean per block. Even a 256 x 256 block fits in u32.
                    let mut sum = [0u32; 4];
                    for sy in y..end_y {
                        for pixel in &pixels[sy * stride + x..sy * stride + end_x] {
                            for (channel, &value) in sum.iter_mut().zip(pixel) {
                                *channel += u32::from(value);
                            }
                        }
                    }
                    let count = ((end_x - x) * (end_y - y)) as u32;
                    let color = sum.map(|value| (value / count) as u8);
                    for sy in y..end_y {
                        pixels[sy * stride + x..sy * stride + end_x].fill(color);
                    }
                }
            }
        }
        MosaicMode::Gaussian => {
            let sigma = (strength.clamp(0.5, 64.0) * factor).clamp(0.5, 80.0);
            gaussian_blur_region(pixels, stride, rect, sigma);
        }
        _ => {}
    }
}
fn segment_distance(p: Point, a: Point, b: Point) -> f64 {
    let length = (b.x - a.x).powi(2) + (b.y - a.y).powi(2);
    let t = if length > 0.0 {
        (((p.x - a.x) * (b.x - a.x) + (p.y - a.y) * (b.y - a.y)) / length).clamp(0.0, 1.0)
    } else {
        0.0
    };
    distance(
        p,
        Point {
            x: a.x + t * (b.x - a.x),
            y: a.y + t * (b.y - a.y),
        },
    )
}
fn expand(rect: Rect, amount: f64) -> Rect {
    Rect {
        x: rect.x - amount,
        y: rect.y - amount,
        width: (rect.width + amount * 2.0).max(0.0),
        height: (rect.height + amount * 2.0).max(0.0),
    }
}
fn union(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect {
        x,
        y,
        width: (a.x + a.width).max(b.x + b.width) - x,
        height: (a.y + a.height).max(b.y + b.height) - y,
    }
}
fn intersection(a: Rect, b: Rect) -> Option<Rect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = (a.x + a.width).min(b.x + b.width);
    let bottom = (a.y + a.height).min(b.y + b.height);
    (right > x && bottom > y).then_some(Rect {
        x,
        y,
        width: right - x,
        height: bottom - y,
    })
}

#[cfg(test)]
mod text_tests {
    use super::*;

    #[test]
    fn ui_text_uses_measured_ink_bounds_and_antialiased_premultiplied_pixels() -> Result<()> {
        let narrow = render_ui_text("iii", 24., true, 0xffffffff)?;
        let wide = render_ui_text("WWW", 24., true, 0xffffffff)?;
        assert!(wide.width() > narrow.width() * 2);
        let text = render_ui_text("录屏 Capture", 20., true, 0xff1677ff)?;
        assert!(
            text.pixels()
                .iter()
                .any(|p| p.alpha() > 0 && p.alpha() < 255)
        );
        assert!(
            text.pixels()
                .iter()
                .all(|p| p.red() <= p.alpha() && p.green() <= p.alpha() && p.blue() <= p.alpha())
        );
        let pixels = text.pixels();
        let width = text.width() as usize;
        assert!(pixels[..width].iter().any(|p| p.alpha() != 0));
        assert!(
            pixels[pixels.len() - width..]
                .iter()
                .any(|p| p.alpha() != 0)
        );
        assert!((0..text.height() as usize).any(|y| pixels[y * width].alpha() != 0));
        assert!((0..text.height() as usize).any(|y| pixels[y * width + width - 1].alpha() != 0));
        Ok(())
    }
}

#[cfg(test)]
mod editing_tests {
    use super::*;

    #[test]
    fn empty_scene_preserves_straight_alpha_pixels_in_exports_and_previews() -> Result<()> {
        let image = CapturedImage {
            width: 4,
            height: 1,
            pixels: vec![
                17, 83, 149, 0, 17, 83, 149, 1, 23, 95, 167, 7, 31, 127, 213, 255,
            ],
        };
        let scene = Scene::default();
        for rendered in [
            scene.render(&image)?,
            scene.render_preview(&image, None)?,
            scene.render_with_selection(&image, None)?,
        ] {
            assert_eq!(
                (rendered.width, rendered.height),
                (image.width, image.height)
            );
            assert_eq!(rendered.pixels, image.pixels);
        }
        Ok(())
    }

    #[test]
    fn empty_scene_still_rejects_invalid_images() {
        let scene = Scene::default();
        for image in [
            CapturedImage {
                width: 0,
                height: 1,
                pixels: Vec::new(),
            },
            CapturedImage {
                width: 1,
                height: 1,
                pixels: vec![255; 3],
            },
            CapturedImage {
                width: u32::MAX,
                height: u32::MAX,
                pixels: Vec::new(),
            },
        ] {
            assert!(scene.render_preview(&image, None).is_err());
            assert!(scene.render_with_selection(&image, None).is_err());
        }
    }

    fn bounds() -> Rect {
        Rect {
            x: 20.0,
            y: 30.0,
            width: 80.0,
            height: 60.0,
        }
    }

    fn mark(kind: MarkKind) -> Mark {
        Mark {
            privacy: false,
            id: 1,
            kind,
            style: MarkStyle::default(),
        }
    }

    #[test]
    fn privacy_preview_does_not_change_export_history_or_regular_masks() -> Result<()> {
        let image = CapturedImage {
            width: 120,
            height: 60,
            pixels: vec![255; 120 * 60 * 4],
        };
        let mut scene = Scene::default();
        let mask = |x| MarkKind::Mosaic {
            bounds: Rect {
                x,
                y: 10.,
                width: 30.,
                height: 30.,
            },
            mode: MosaicMode::Solid,
            strength: 10.,
        };
        let style = MarkStyle {
            argb: 0xff26594f,
            ..Default::default()
        };
        scene.add(mask(10.), style.clone());
        let normal = scene.render(&image)?;
        assert!(!scene.toggle_privacy_preview());
        scene.add_privacy(mask(70.), style);
        let redacted = scene.render(&image)?;
        assert_ne!(normal.pixels, redacted.pixels);
        assert!(scene.toggle_privacy_preview());
        assert_eq!(
            scene.render_editor(&image, None, None, None)?.pixels,
            normal.pixels
        );
        assert_eq!(scene.render_preview(&image, None)?.pixels, redacted.pixels);
        assert_eq!(scene.select(Point { x: 80., y: 24. }, 2.), None);
        scene.erase(Point { x: 80., y: 24. }, 2.);
        assert_eq!(scene.marks().len(), 2);
        let restored: Scene = serde_json::from_str(&serde_json::to_string(&scene)?)?;
        assert!(!restored.preview_unmasked() && restored.has_privacy_masks());
        assert_eq!(restored.render(&image)?.pixels, redacted.pixels);
        assert!(scene.undo());
        assert!(!scene.preview_unmasked());
        assert_eq!(scene.render(&image)?.pixels, normal.pixels);
        assert!(scene.redo());
        assert_eq!(scene.render(&image)?.pixels, redacted.pixels);
        Ok(())
    }

    #[test]
    fn small_marks_choose_the_nearest_overlapping_handle() {
        for size in [2.0, 10.0] {
            let mark = mark(MarkKind::Rectangle {
                bounds: Rect {
                    x: 20.0,
                    y: 30.0,
                    width: size,
                    height: size,
                },
            });
            for (index, point) in mark.control_points().into_iter().enumerate() {
                assert_eq!(mark.handle_at(point, 8.0), Some(index));
            }
        }
    }

    #[test]
    fn text_selection_tracks_live_editor_geometry_without_changing_export() -> Result<()> {
        let image = CapturedImage {
            width: 240,
            height: 120,
            pixels: vec![255; 240 * 120 * 4],
        };
        let mut scene = Scene::default();
        let id = scene.add(
            MarkKind::Text {
                position: Point { x: 20.0, y: 30.0 },
                text: String::new(),
                angle: 0.0,
            },
            MarkStyle::default(),
        );
        let exported = scene.render(&image)?;
        let comment = ArrowComment {
            text: "Preview".into(),
            font: FontStyle {
                size: 24.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let editor = ArrowCommentEditor::new(id, comment.clone());
        let preview = scene.render_with_selection(&image, Some(&editor))?;
        assert_eq!(scene.render(&image)?.pixels, exported.pixels);
        scene.apply_comment(id, comment);
        assert_eq!(
            scene.render_with_selection(&image, None)?.pixels,
            preview.pixels
        );
        Ok(())
    }

    #[test]
    fn area_marks_have_clockwise_handles_and_resize_all_edges() {
        let kinds = [
            MarkKind::Rectangle { bounds: bounds() },
            MarkKind::RoundedRectangle {
                bounds: bounds(),
                radius: 12.0,
            },
            MarkKind::Ellipse { bounds: bounds() },
            MarkKind::Spotlight {
                bounds: bounds(),
                outside_argb: 0x80000000,
            },
            MarkKind::Mosaic {
                bounds: bounds(),
                mode: MosaicMode::Pixel,
                strength: 8.0,
            },
            MarkKind::Watermark {
                bounds: bounds(),
                text: "test".into(),
                angle: 0.0,
                spacing: 10.0,
            },
        ];
        let points = [
            (20.0, 30.0),
            (60.0, 30.0),
            (100.0, 30.0),
            (100.0, 60.0),
            (100.0, 90.0),
            (60.0, 90.0),
            (20.0, 90.0),
            (20.0, 60.0),
        ]
        .map(|(x, y)| Point { x, y });
        for kind in kinds {
            let original = mark(kind);
            assert_eq!(original.control_points(), points);
            for (handle, point) in points.iter().enumerate() {
                assert_eq!(original.handle_at(*point, 8.0), Some(handle));
                let mut resized = original.clone();
                resized.resize_by_handle(
                    handle,
                    Point {
                        x: point.x + 5.0,
                        y: point.y + 6.0,
                    },
                );
                let result = resized.bounds();
                let left = if matches!(handle, 0 | 6 | 7) {
                    25.0
                } else {
                    20.0
                };
                let top = if matches!(handle, 0..=2) { 36.0 } else { 30.0 };
                let right = if matches!(handle, 2..=4) {
                    105.0
                } else {
                    100.0
                };
                let bottom = if matches!(handle, 4..=6) { 96.0 } else { 90.0 };
                assert_eq!(
                    result,
                    Rect {
                        x: left,
                        y: top,
                        width: right - left,
                        height: bottom - top
                    }
                );
            }
            let mut flipped = original.clone();
            assert_eq!(
                flipped.resize_by_handle_tracking(0, Point { x: 500.0, y: 500.0 }),
                4
            );
            assert_eq!(
                flipped.bounds(),
                Rect {
                    x: 100.0,
                    y: 90.0,
                    width: 400.0,
                    height: 410.0
                }
            );
            assert_eq!(flipped.resize_by_handle_tracking(99, Point::default()), 99);
            assert_eq!(flipped.bounds().width, 400.0);
        }
    }

    #[test]
    fn area_marks_flip_across_all_eight_handles_without_anchor_drift() {
        let original_bounds = bounds(); // x: [20, 100], y: [30, 90]
        let kinds = [
            MarkKind::Rectangle {
                bounds: original_bounds,
            },
            MarkKind::RoundedRectangle {
                bounds: original_bounds,
                radius: 12.0,
            },
            MarkKind::Ellipse {
                bounds: original_bounds,
            },
            MarkKind::Spotlight {
                bounds: original_bounds,
                outside_argb: 0x80000000,
            },
            MarkKind::Mosaic {
                bounds: original_bounds,
                mode: MosaicMode::Pixel,
                strength: 8.0,
            },
            MarkKind::Watermark {
                bounds: original_bounds,
                text: "test".into(),
                angle: 0.0,
                spacing: 10.0,
            },
        ];
        for kind in kinds {
            let base = mark(kind);
            // Bottom-left handle (6) keeps top-right anchor (100, 30) fixed across quadrants.
            for (target, expected_rect, expected_handle) in [
                (
                    Point { x: 140.0, y: 80.0 },
                    Rect {
                        x: 100.0,
                        y: 30.0,
                        width: 40.0,
                        height: 50.0,
                    },
                    4,
                ),
                (
                    Point { x: 140.0, y: 10.0 },
                    Rect {
                        x: 100.0,
                        y: 10.0,
                        width: 40.0,
                        height: 20.0,
                    },
                    2,
                ),
                (
                    Point { x: 50.0, y: 10.0 },
                    Rect {
                        x: 50.0,
                        y: 10.0,
                        width: 50.0,
                        height: 20.0,
                    },
                    0,
                ),
                (
                    Point { x: 100.5, y: 30.5 },
                    Rect {
                        x: 100.0,
                        y: 30.0,
                        width: 2.0,
                        height: 2.0,
                    },
                    4,
                ),
                (
                    Point { x: 99.5, y: 29.5 },
                    Rect {
                        x: 98.0,
                        y: 28.0,
                        width: 2.0,
                        height: 2.0,
                    },
                    0,
                ),
                (
                    Point { x: 100.0, y: 30.0 },
                    Rect {
                        x: 98.0,
                        y: 30.0,
                        width: 2.0,
                        height: 2.0,
                    },
                    6,
                ),
                (Point { x: 20.0, y: 90.0 }, original_bounds, 6),
            ] {
                let mut resized = base.clone();
                assert_eq!(
                    resized.resize_by_handle_tracking(6, target),
                    expected_handle
                );
                assert_eq!(resized.bounds(), expected_rect);
                assert_eq!(
                    resized.handle_at(resized.control_points()[expected_handle], 8.0),
                    Some(expected_handle)
                );
            }

            // Repeated crossings across every corner and edge handle keep opposite anchors fixed.
            for handle in 0..8 {
                let (x_side, y_side) = handle_sides(handle);
                let anchor_x = match x_side {
                    AxisSide::Min => 100.0,
                    AxisSide::Max => 20.0,
                    AxisSide::None => 0.0,
                };
                let anchor_y = match y_side {
                    AxisSide::Min => 90.0,
                    AxisSide::Max => 30.0,
                    AxisSide::None => 0.0,
                };
                for (dx, dy) in [
                    (-45.0, -35.0),
                    (-0.5, -0.5),
                    (0.0, 0.0),
                    (0.5, 0.5),
                    (45.0, 35.0),
                    (-0.25, 40.0),
                    (40.0, -0.25),
                    (-25.0, 25.0),
                ] {
                    let point = Point {
                        x: if x_side == AxisSide::None {
                            dx * 10.0
                        } else {
                            anchor_x + dx
                        },
                        y: if y_side == AxisSide::None {
                            dy * 10.0
                        } else {
                            anchor_y + dy
                        },
                    };
                    let mut resized = base.clone();
                    let active = resized.resize_by_handle_tracking(handle, point);
                    let r = resized.bounds();
                    assert!(r.width >= 2.0 && r.height >= 2.0);
                    let (ax, ay) = handle_sides(active);
                    match x_side {
                        AxisSide::None => {
                            assert_eq!((r.x, r.width), (20.0, 80.0));
                            assert_eq!(ax, AxisSide::None);
                        }
                        _ => {
                            let fixed_edge = if ax == AxisSide::Max {
                                r.x
                            } else {
                                r.x + r.width
                            };
                            assert_eq!(fixed_edge, anchor_x);
                        }
                    }
                    match y_side {
                        AxisSide::None => {
                            assert_eq!((r.y, r.height), (30.0, 60.0));
                            assert_eq!(ay, AxisSide::None);
                        }
                        _ => {
                            let fixed_edge = if ay == AxisSide::Max {
                                r.y
                            } else {
                                r.y + r.height
                            };
                            assert_eq!(fixed_edge, anchor_y);
                        }
                    }
                }
            }
        }

        // Arrow endpoints remain free vertices and text remains upright when pulled past opposite corner.
        let mut arrow = mark(MarkKind::Arrow {
            points: vec![Point { x: 20.0, y: 30.0 }, Point { x: 80.0, y: 90.0 }],
            comment: None,
        });
        assert_eq!(
            arrow.resize_by_handle_tracking(1, Point { x: 5.0, y: 10.0 }),
            1
        );
        assert_eq!(
            arrow.points().unwrap(),
            &[Point { x: 20.0, y: 30.0 }, Point { x: 5.0, y: 10.0 }]
        );

        let mut text = mark(MarkKind::Text {
            position: Point { x: 20.0, y: 30.0 },
            text: "Hello".into(),
            angle: 0.0,
        });
        let text_before = text.bounds();
        assert_eq!(
            text.resize_by_handle_tracking(6, Point { x: 300.0, y: 0.0 }),
            6
        );
        assert!(text.style.font.size >= 2.0);
        assert!(text.bounds().width > 0.0 && text.bounds().height > 0.0);
        assert_eq!(
            text.bounds().x + text.bounds().width,
            text_before.x + text_before.width
        );
        assert_eq!(text.bounds().y, text_before.y);
    }

    #[test]
    fn line_vertices_and_radius_handles_resize_without_moving_other_anchors() {
        let points = vec![Point { x: 10.0, y: 20.0 }, Point { x: 60.0, y: 70.0 }];
        for kind in [
            MarkKind::Arrow {
                points: points.clone(),
                comment: None,
            },
            MarkKind::Polyline {
                points: points.clone(),
                comment: None,
            },
        ] {
            let mut line = mark(kind);
            assert_eq!(line.control_points(), points);
            line.resize_by_handle(1, Point { x: 80.0, y: 90.0 });
            assert_eq!(
                line.points().unwrap(),
                &[points[0], Point { x: 80.0, y: 90.0 }]
            );
            line.resize_by_handle(8, Point::default());
            assert_eq!(line.points().unwrap()[0], points[0]);
        }
        let center = Point { x: 40.0, y: 50.0 };
        for kind in [
            MarkKind::Sequence {
                center,
                number: 1,
                radius: 20.0,
            },
            MarkKind::Magnifier {
                center,
                radius: 20.0,
                zoom: 2.0,
                source: center,
            },
        ] {
            let mut circle = mark(kind);
            assert_eq!(circle.control_points(), vec![Point { x: 60.0, y: 50.0 }]);
            circle.resize_by_handle(0, center);
            assert_eq!(circle.bounds().width, 16.0);
            circle.resize_by_handle(0, Point { x: 40.0, y: 550.0 });
            assert_eq!(circle.bounds().width, 800.0);
            assert_eq!(circle.bounds().x + 400.0, center.x);
        }
    }

    #[test]
    fn text_and_brush_resize_and_translate_as_whole_objects() {
        let mut text = mark(MarkKind::Text {
            position: Point::default(),
            text: "Hello".into(),
            angle: 0.0,
        });
        let size = text.style.font.size;
        let before = text.bounds();
        text.resize_by_handle(
            4,
            Point {
                x: before.width * 2.0,
                y: before.height * 2.0,
            },
        );
        assert_eq!(text.style.font.size, size * 2.0);
        text.translate(12.0, -4.0);
        assert_eq!(text.bounds().x, 12.0);
        assert_eq!(text.bounds().y, -4.0);
        let mut brush = mark(MarkKind::Brush {
            points: vec![Point { x: 10.0, y: 10.0 }, Point { x: 20.0, y: 30.0 }],
        });
        brush.resize_by_handle(4, Point { x: 30.0, y: 50.0 });
        assert_eq!(brush.points().unwrap()[1], Point { x: 30.0, y: 50.0 });
    }

    #[test]
    fn selected_interior_drags_and_delete_are_undoable_transactions() {
        let mut scene = Scene::default();
        let id = scene.add(
            MarkKind::RoundedRectangle {
                bounds: bounds(),
                radius: 12.0,
            },
            MarkStyle::default(),
        );
        let inside = Point { x: 60.0, y: 60.0 };
        assert!(!scene.mark(id).unwrap().hit_test(inside, 8.0));
        assert_eq!(scene.select(inside, 8.0), Some(id));
        let before = scene.mark(id).unwrap().clone();
        scene.begin_edit();
        scene.edit_selected(|mark| mark.translate(3.0, 4.0));
        scene.edit_selected(|mark| mark.translate(7.0, 6.0));
        scene.commit_edit();
        assert_eq!(scene.mark(id).unwrap().bounds().x, before.bounds().x + 10.0);
        assert!(scene.undo());
        assert_eq!(scene.mark(id), Some(&before));
        assert!(scene.redo());
        assert_eq!(scene.select(Point { x: 70.0, y: 40.0 }, 8.0), Some(id));
        scene.delete_selected();
        assert!(scene.marks().is_empty());
        assert_eq!(scene.selected(), None);
        assert!(scene.undo());
        assert_eq!(scene.marks().len(), 1);
        scene.clear_selection();
        assert_eq!(scene.select(Point { x: 70.0, y: 70.0 }, 8.0), None);
    }

    #[test]
    fn rounded_rectangle_is_one_object_and_selection_never_leaks_into_exports() -> Result<()> {
        let image = CapturedImage {
            width: 140,
            height: 120,
            pixels: vec![255; 140 * 120 * 4],
        };
        let mut scene = Scene::default();
        let style = MarkStyle {
            argb: 0xffff0000,
            fill: true,
            ..Default::default()
        };
        scene.add(
            MarkKind::RoundedRectangle {
                bounds: bounds(),
                radius: 20.0,
            },
            style,
        );
        let exported = scene.render(&image)?;
        let restored: Scene = serde_json::from_str(&serde_json::to_string(&scene)?)?;
        assert_eq!(restored.marks(), scene.marks());
        assert_eq!(restored.selected(), None);
        assert_eq!(restored.render(&image)?.pixels, exported.pixels);
        let preview = scene.render_with_selection(&image, None)?;
        assert_ne!(preview.pixels, exported.pixels);
        assert_eq!(scene.render_preview(&image, None)?.pixels, exported.pixels);
        let pixel = |x: usize, y: usize| &exported.pixels[(y * 140 + x) * 4..(y * 140 + x + 1) * 4];
        assert_eq!(pixel(21, 31), &[255, 255, 255, 255]);
        assert_eq!(pixel(60, 60), &[0, 0, 255, 255]);
        scene.clear_selection();
        assert_eq!(scene.render(&image)?.pixels, exported.pixels);
        assert_eq!(
            scene.render_with_selection(&image, None)?.pixels,
            exported.pixels
        );
        assert!(scene.undo());
        assert!(scene.marks().is_empty());
        Ok(())
    }
}
#[cfg(test)]
mod bgra_preview_tests {
    use super::*;

    #[test]
    fn native_rectangles_match_export_for_opaque_nonuniform_bgra() -> Result<()> {
        let base = CapturedImage {
            width: 48,
            height: 40,
            pixels: (0u32..48 * 40)
                .flat_map(|i| [(i * 5) as u8, (i * 7) as u8, (i * 3 + 45) as u8, 255])
                .collect(),
        };
        for fill in [false, true] {
            let mut scene = Scene::default();
            let bounds = Rect {
                x: -2.,
                y: 4.,
                width: 43.,
                height: 30.,
            };
            for kind in [
                MarkKind::Rectangle { bounds },
                MarkKind::RoundedRectangle {
                    bounds: Rect {
                        x: 13.,
                        y: 18.,
                        ..bounds
                    },
                    radius: 9.,
                },
            ] {
                let id = scene.add(
                    kind,
                    MarkStyle {
                        fill,
                        argb: 0x9bdb3319,
                        width: 3.5,
                        ..Default::default()
                    },
                );
                for selected in [None, Some(id)] {
                    let expected = scene.render_scene(&base, None, None, selected)?;
                    let actual = Scene::render_opaque(scene.marks(), base.clone(), selected)?;
                    assert_eq!(actual.pixels, expected.pixels);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn layered_preview_preserves_z_order_and_rejects_backdrop_dependent_overlays() -> Result<()> {
        let base = CapturedImage {
            width: 96,
            height: 72,
            pixels: (0u32..96 * 72)
                .flat_map(|i| [(i * 7) as u8, (i * 11 + 19) as u8, (i * 5 + 41) as u8, 255])
                .collect(),
        };
        let mut scene = Scene::default();
        scene.add(
            MarkKind::Rectangle {
                bounds: Rect {
                    x: 4.,
                    y: 4.,
                    width: 40.,
                    height: 36.,
                },
            },
            MarkStyle {
                argb: 0xc02040d0,
                fill: true,
                ..Default::default()
            },
        );
        let mid_id = scene.add(
            MarkKind::Rectangle {
                bounds: Rect {
                    x: 16.,
                    y: 12.,
                    width: 56.,
                    height: 40.,
                },
            },
            MarkStyle {
                argb: 0x90e03020,
                fill: true,
                width: 4.,
                ..Default::default()
            },
        );
        scene.add(
            MarkKind::Rectangle {
                bounds: Rect {
                    x: 34.,
                    y: 22.,
                    width: 44.,
                    height: 34.,
                },
            },
            MarkStyle {
                argb: 0x8020c050,
                fill: true,
                ..Default::default()
            },
        );
        scene.add(
            MarkKind::Highlighter {
                points: vec![Point { x: 12., y: 30. }, Point { x: 84., y: 34. }],
            },
            MarkStyle {
                argb: 0x60ffee33,
                width: 10.,
                ..Default::default()
            },
        );
        scene.add(
            MarkKind::Sequence {
                center: Point { x: 52., y: 32. },
                number: 7,
                radius: 11.,
            },
            MarkStyle {
                argb: 0xcc186a5b,
                ..Default::default()
            },
        );
        scene.add(
            MarkKind::Arrow {
                points: vec![Point { x: 14., y: 56. }, Point { x: 82., y: 18. }],
                comment: Some(ArrowComment {
                    text: "Hi".into(),
                    ..Default::default()
                }),
            },
            MarkStyle {
                argb: 0xb0aa22dd,
                width: 3.,
                ..Default::default()
            },
        );

        let marks = scene.marks();
        let (under, rest) = marks.split_at(1);
        let (mid, over) = rest.split_first().unwrap();
        assert!(mid.supports_incremental_preview());
        assert!(over.iter().all(Mark::supports_preview_overlay));

        let mut actual = Scene::render_opaque(under, base.clone(), None)?;
        let mid_label = mark_label_bgra(mid)?;
        let over_labels: Vec<_> = over.iter().map(mark_label_bgra).collect::<Result<_>>()?;
        draw_mark_preview_with_overlays_bgra(
            &mut actual,
            (base.width, base.height),
            mid,
            mid_label.as_ref(),
            over.iter()
                .zip(&over_labels)
                .map(|(m, label)| (m, label.as_ref())),
            true,
        )?;
        let expected = scene.render_scene(&base, None, None, Some(mid_id))?;
        assert_eq!(actual.pixels, expected.pixels);

        // Lifting the dragged semi-transparent mark to the top must differ.
        let mut wrong_order = marks.to_vec();
        let lifted = wrong_order.remove(1);
        wrong_order.push(lifted);
        let lifted_render = Scene::render_opaque(&wrong_order, base, Some(mid_id))?;
        assert_ne!(lifted_render.pixels, expected.pixels);

        for kind in [
            MarkKind::Mosaic {
                bounds: Rect {
                    x: 0.,
                    y: 0.,
                    width: 10.,
                    height: 10.,
                },
                mode: MosaicMode::Pixel,
                strength: 4.,
            },
            MarkKind::AutoMosaic {
                regions: vec![Rect {
                    x: 0.,
                    y: 0.,
                    width: 10.,
                    height: 10.,
                }],
                mode: MosaicMode::Gaussian,
                strength: 3.,
            },
            MarkKind::Eraser {
                points: vec![Point { x: 2., y: 2. }, Point { x: 8., y: 8. }],
            },
            MarkKind::Magnifier {
                center: Point { x: 20., y: 20. },
                radius: 10.,
                zoom: 2.,
                source: Point { x: 10., y: 10. },
            },
            MarkKind::Watermark {
                bounds: Rect {
                    x: 0.,
                    y: 0.,
                    width: 20.,
                    height: 20.,
                },
                text: "W".into(),
                angle: 0.,
                spacing: 4.,
            },
        ] {
            let mark = Mark {
                privacy: false,
                id: 99,
                kind,
                style: MarkStyle::default(),
            };
            assert!(!mark.supports_preview_overlay());
        }
        Ok(())
    }
}

#[cfg(test)]
mod mosaic_tests {
    use super::*;

    #[test]
    fn mosaic_mode_serialization_preserves_legacy_and_supports_opaque_modes() -> Result<()> {
        assert_eq!(serde_json::to_string(&MosaicMode::Pixel)?, "\"Pixel\"");
        assert_eq!(
            serde_json::to_string(&MosaicMode::Gaussian)?,
            "\"Gaussian\""
        );
        for mode in [
            MosaicMode::Pixel,
            MosaicMode::Gaussian,
            MosaicMode::Solid,
            MosaicMode::Stripe,
            MosaicMode::Dot,
            MosaicMode::Grid,
            MosaicMode::Sticker,
        ] {
            let encoded = serde_json::to_string(&mode)?;
            let decoded: MosaicMode = serde_json::from_str(&encoded)?;
            assert_eq!(decoded, mode);
        }
        Ok(())
    }

    #[test]
    fn opaque_mosaic_and_auto_mosaic_cover_backdrop_completely_and_repeat_uniformly() -> Result<()>
    {
        let (width, height) = (120u32, 96u32);
        let backdrop_a = CapturedImage {
            width,
            height,
            pixels: (0u32..width * height)
                .flat_map(|i| {
                    let alpha = match i % 4 {
                        0 => 0,
                        1 => 64,
                        2 => 180,
                        _ => 255,
                    };
                    [
                        (i * 13) as u8,
                        (i * 29 + 7) as u8,
                        (i * 43 + 91) as u8,
                        alpha,
                    ]
                })
                .collect(),
        };
        let backdrop_b = CapturedImage {
            width,
            height,
            pixels: vec![0; (width * height) as usize * 4],
        };
        let bounds = Rect {
            x: 12.0,
            y: 10.0,
            width: 96.0,
            height: 76.0,
        };
        // Low alpha in style.argb must still produce a fully opaque mask.
        let style = MarkStyle {
            argb: 0x35186a5b,
            ..Default::default()
        };
        let expected_base = [0x5bu8, 0x6a, 0x18, 255];

        for mode in [
            MosaicMode::Solid,
            MosaicMode::Stripe,
            MosaicMode::Dot,
            MosaicMode::Grid,
            MosaicMode::Sticker,
        ] {
            let mut single = Scene::default();
            single.add(
                MarkKind::Mosaic {
                    bounds,
                    mode,
                    strength: 18.0,
                },
                style.clone(),
            );
            let out_a = single.render(&backdrop_a)?;
            let out_b = single.render(&backdrop_b)?;
            let mut auto = Scene::default();
            auto.add(
                MarkKind::AutoMosaic {
                    regions: vec![bounds],
                    mode,
                    strength: 18.0,
                },
                style.clone(),
            );
            let out_auto = auto.render(&backdrop_a)?;
            assert_eq!(out_auto.pixels, out_a.pixels, "mode={mode:?}");

            let mut left_non_base = 0usize;
            let mut right_non_base = 0usize;
            for y in 0..height as usize {
                for x in 0..width as usize {
                    let i = (y * width as usize + x) * 4;
                    let pa = &out_a.pixels[i..i + 4];
                    let pb = &out_b.pixels[i..i + 4];
                    if (12..108).contains(&x) && (10..86).contains(&y) {
                        assert_eq!(pa, pb, "backdrop leaked at ({x},{y}) mode={mode:?}");
                        assert_eq!(pa[3], 255, "alpha not opaque at ({x},{y}) mode={mode:?}");
                        if mode == MosaicMode::Solid {
                            assert_eq!(pa, expected_base);
                        } else if pa != expected_base {
                            if x < 60 {
                                left_non_base += 1;
                            } else {
                                right_non_base += 1;
                            }
                        }
                    } else {
                        // Compare the visible premultiplied colors. Fully transparent RGB
                        // is discarded by the compositor, even outside the mark.
                        let src = &backdrop_a.pixels[i..i + 4];
                        assert_eq!(pa[3], src[3]);
                        let premul = |v: u8| (u32::from(v) * u32::from(src[3]) + 127) / 255;
                        for ch in 0..3 {
                            assert_eq!(premul(pa[ch]), premul(src[ch]));
                        }
                        if pa[3] == 0 {
                            assert_eq!(pa, [0; 4]);
                        }
                    }
                }
            }
            if mode != MosaicMode::Solid {
                assert!(left_non_base > 0 && right_non_base > 0, "mode={mode:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn gaussian_blur_preserves_alpha_invariants_and_adapts_for_large_regions() -> Result<()> {
        let (width, height) = (268u32, 140u32);
        let mut pixels = Vec::with_capacity((width * height) as usize * 4);
        for y in 0..height {
            for x in 0..width {
                if x < 140 {
                    // Transparent pixels with high hidden RGB must not bleed into neighbors.
                    pixels.extend_from_slice(&[240, 15, 250, 0]);
                } else if x < 200 {
                    pixels.extend_from_slice(&[30, 120, 40, 120]);
                } else {
                    let stripe = if (x + y) % 8 < 4 { 20 } else { 220 };
                    pixels.extend_from_slice(&[stripe, 180, 60, 255]);
                }
            }
        }
        let image = CapturedImage {
            width,
            height,
            pixels,
        };
        for strength in [4.0, 26.0] {
            let mut scene = Scene::default();
            scene.add(
                MarkKind::Mosaic {
                    bounds: Rect {
                        x: 10.0,
                        y: 10.0,
                        width: 248.0,
                        height: 120.0,
                    },
                    mode: MosaicMode::Gaussian,
                    strength,
                },
                MarkStyle::default(),
            );
            let out = scene.render(&image)?;
            // Pixels far inside the transparent left zone stay transparent.
            let left_idx = (70 * width as usize + 12) * 4;
            assert_eq!(out.pixels[left_idx + 3], 0);
            // Boundary between transparent (dirty red=250) and semi-transparent (red=40)
            // must not pick up the hidden dirty red channel.
            let edge_idx = (70 * width as usize + 142) * 4;
            assert!(
                out.pixels[edge_idx + 2] < 100,
                "dirty transparent RGB leaked: {:?}",
                &out.pixels[edge_idx..edge_idx + 4]
            );
            // A transparent pixel stays invisible and its hidden color is sanitized.
            assert_eq!(&out.pixels[..4], &[0; 4]);
            let last = image.pixels.len() - 4;
            assert_eq!(&out.pixels[last..], &image.pixels[last..]);
        }

        // Large-region adaptive boost enlarges pixel blocks relative to a small region.
        let checker = |w: u32, h: u32| CapturedImage {
            width: w,
            height: h,
            pixels: (0..w * h)
                .flat_map(|i| {
                    let x = i % w;
                    let v = if ((x / 8) & 1) == 0 { 20 } else { 230 };
                    [v, v, v, 255]
                })
                .collect(),
        };
        let small_img = checker(80, 60);
        let mut small_scene = Scene::default();
        small_scene.add(
            MarkKind::Mosaic {
                bounds: Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 80.0,
                    height: 60.0,
                },
                mode: MosaicMode::Pixel,
                strength: 8.0,
            },
            MarkStyle::default(),
        );
        let small_out = small_scene.render(&small_img)?;
        assert_ne!(small_out.pixels[0], small_out.pixels[8 * 4]);

        let large_img = checker(360, 320);
        let mut large_scene = Scene::default();
        large_scene.add(
            MarkKind::Mosaic {
                bounds: Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 360.0,
                    height: 320.0,
                },
                mode: MosaicMode::Pixel,
                strength: 8.0,
            },
            MarkStyle::default(),
        );
        let large_out = large_scene.render(&large_img)?;
        // With adaptive factor > 1.0, block width > 8 so pixels at x=0 and x=8 share one block.
        assert_eq!(large_out.pixels[0], large_out.pixels[8 * 4]);
        Ok(())
    }

    #[test]
    fn mosaic_is_cross_boundary_safe_and_matches_incremental_preview() -> Result<()> {
        let base = CapturedImage {
            width: 84,
            height: 68,
            pixels: (0u32..84 * 68)
                .flat_map(|i| [(i * 5) as u8, (i * 11 + 23) as u8, (i * 7 + 61) as u8, 255])
                .collect(),
        };
        let style = MarkStyle {
            argb: 0xffd9483b,
            ..Default::default()
        };
        let rects = [
            Rect {
                x: -14.0,
                y: -9.0,
                width: 48.0,
                height: 36.0,
            },
            Rect {
                x: 56.0,
                y: 44.0,
                width: 60.0,
                height: 50.0,
            },
            Rect {
                x: -40.0,
                y: -40.0,
                width: 12.0,
                height: 12.0,
            },
            Rect {
                x: 20.0,
                y: 20.0,
                width: 0.0,
                height: 10.0,
            },
        ];
        for mode in [
            MosaicMode::Pixel,
            MosaicMode::Gaussian,
            MosaicMode::Solid,
            MosaicMode::Stripe,
            MosaicMode::Dot,
            MosaicMode::Grid,
            MosaicMode::Sticker,
        ] {
            for bounds in rects {
                let mut scene = Scene::default();
                let id = scene.add(
                    MarkKind::Mosaic {
                        bounds,
                        mode,
                        strength: 14.0,
                    },
                    style.clone(),
                );
                let mark = scene.mark(id).unwrap().clone();
                let exported = scene.render(&base)?;
                let mut preview = base.clone();
                draw_mark_preview_bgra(
                    &mut preview,
                    (base.width, base.height),
                    &mark,
                    None,
                    false,
                )?;
                assert_eq!(
                    preview.pixels, exported.pixels,
                    "mode={mode:?} bounds={bounds:?}"
                );

                let selected_export = scene.render_with_selection(&base, None)?;
                let mut selected_preview = base.clone();
                draw_mark_preview_bgra(
                    &mut selected_preview,
                    (base.width, base.height),
                    &mark,
                    None,
                    true,
                )?;
                assert_eq!(
                    selected_preview.pixels, selected_export.pixels,
                    "selected mode={mode:?} bounds={bounds:?}"
                );
            }
            // Non-finite strength is clamped safely without panicking.
            let mut scene = Scene::default();
            scene.add(
                MarkKind::Mosaic {
                    bounds: Rect {
                        x: 4.0,
                        y: 4.0,
                        width: 30.0,
                        height: 24.0,
                    },
                    mode,
                    strength: f64::NAN,
                },
                style.clone(),
            );
            let _ = scene.render(&base)?;
        }
        Ok(())
    }

    #[test]
    fn opaque_mosaic_marks_are_individually_selectable_and_deletable() {
        let mut scene = Scene::default();
        let a = scene.add(
            MarkKind::Mosaic {
                bounds: Rect {
                    x: 10.0,
                    y: 10.0,
                    width: 40.0,
                    height: 30.0,
                },
                mode: MosaicMode::Solid,
                strength: 16.0,
            },
            MarkStyle::default(),
        );
        let b = scene.add(
            MarkKind::Mosaic {
                bounds: Rect {
                    x: 80.0,
                    y: 10.0,
                    width: 40.0,
                    height: 30.0,
                },
                mode: MosaicMode::Sticker,
                strength: 20.0,
            },
            MarkStyle::default(),
        );
        assert_eq!(scene.select(Point { x: 25.0, y: 20.0 }, 4.0), Some(a));
        scene.delete_selected();
        assert_eq!(scene.marks().len(), 1);
        assert_eq!(scene.marks()[0].id, b);
        assert!(scene.undo());
        assert_eq!(scene.marks().len(), 2);
    }

    #[test]
    fn gaussian_separable_upsample_matches_reference_bilinear_across_scales_and_edges() {
        fn reference_upsample(
            src: &[[u8; 4]],
            src_size: (usize, usize),
            dst: &mut [[u8; 4]],
            stride: usize,
            rect: PixelRect,
            scale: usize,
        ) {
            let (dw, dh) = src_size;
            let scale_f = scale as f64;
            let max_x = (dw - 1) as f64;
            let max_y = (dh - 1) as f64;
            for y in 0..rect.height() {
                let fy = ((y as f64 + 0.5) / scale_f - 0.5).clamp(0.0, max_y);
                let iy0 = fy.floor() as usize;
                let iy1 = (iy0 + 1).min(dh - 1);
                let wy1 = ((fy - iy0 as f64) * 256.0).round().clamp(0.0, 256.0) as u32;
                let wy0 = 256 - wy1;
                for x in 0..rect.width() {
                    let fx = ((x as f64 + 0.5) / scale_f - 0.5).clamp(0.0, max_x);
                    let ix0 = fx.floor() as usize;
                    let ix1 = (ix0 + 1).min(dw - 1);
                    let wx1 = ((fx - ix0 as f64) * 256.0).round().clamp(0.0, 256.0) as u32;
                    let wx0 = 256 - wx1;
                    let p00 = src[iy0 * dw + ix0];
                    let p01 = src[iy0 * dw + ix1];
                    let p10 = src[iy1 * dw + ix0];
                    let p11 = src[iy1 * dw + ix1];
                    let w00 = wx0 * wy0;
                    let w01 = wx1 * wy0;
                    let w10 = wx0 * wy1;
                    let w11 = wx1 * wy1;
                    dst[(rect.y0 + y) * stride + rect.x0 + x] = [
                        ((u32::from(p00[0]) * w00
                            + u32::from(p01[0]) * w01
                            + u32::from(p10[0]) * w10
                            + u32::from(p11[0]) * w11
                            + 32_768)
                            >> 16) as u8,
                        ((u32::from(p00[1]) * w00
                            + u32::from(p01[1]) * w01
                            + u32::from(p10[1]) * w10
                            + u32::from(p11[1]) * w11
                            + 32_768)
                            >> 16) as u8,
                        ((u32::from(p00[2]) * w00
                            + u32::from(p01[2]) * w01
                            + u32::from(p10[2]) * w10
                            + u32::from(p11[2]) * w11
                            + 32_768)
                            >> 16) as u8,
                        ((u32::from(p00[3]) * w00
                            + u32::from(p01[3]) * w01
                            + u32::from(p10[3]) * w10
                            + u32::from(p11[3]) * w11
                            + 32_768)
                            >> 16) as u8,
                    ];
                }
            }
        }

        let cases: [(usize, usize, usize); 12] = [
            (4, 1, 1),
            (4, 2, 3),
            (4, 5, 6),
            (4, 17, 13),
            (4, 18, 14),
            (4, 19, 15),
            (4, 20, 16),
            (2, 1, 1),
            (2, 3, 4),
            (2, 15, 11),
            (2, 16, 12),
            (3, 10, 11),
        ];
        for (scale, width, height) in cases {
            let dw = width.div_ceil(scale);
            let dh = height.div_ceil(scale);
            let src: Vec<[u8; 4]> = (0..dw * dh)
                .map(|i| {
                    let a = ((i * 53 + 17) % 256) as u8;
                    [
                        ((i * 29 + 3) % (usize::from(a) + 1)) as u8,
                        ((i * 71 + 11) % (usize::from(a) + 1)) as u8,
                        ((i * 97 + 5) % (usize::from(a) + 1)) as u8,
                        a,
                    ]
                })
                .collect();
            let stride = width + 7;
            let total_h = height + 5;
            let rect = PixelRect {
                x0: 3,
                y0: 2,
                x1: 3 + width,
                y1: 2 + height,
            };
            let sentinel = [0xaa, 0x55, 0x33, 0xff];
            let mut fast = vec![sentinel; stride * total_h];
            let mut expected = vec![sentinel; stride * total_h];
            upsample_bilinear(&src, (dw, dh), &mut fast, stride, rect, scale);
            reference_upsample(&src, (dw, dh), &mut expected, stride, rect, scale);
            assert_eq!(
                fast, expected,
                "scale={scale} size={width}x{height} src={dw}x{dh}"
            );
        }
    }

    #[test]
    fn gaussian_fast_downsample_and_box_blur_match_exact_integer_reference() {
        for window in (1u32..=255).step_by(2) {
            let half = window / 2;
            let recip = box_blur_recip_q24(window);
            let max_sum = 255 * window;
            for sum in [
                0,
                1,
                half,
                window.saturating_sub(1),
                window,
                max_sum.saturating_sub(window),
                max_sum.saturating_sub(half + 1),
                max_sum.saturating_sub(1),
                max_sum,
            ] {
                let got = (((sum + half) * recip) >> 24) as u8;
                let want = ((sum + half) / window) as u8;
                assert_eq!(got, want, "window={window} sum={sum}");
            }
            // Worst-case rounding boundary for every quotient near upper range.
            for q in 250u32..=254 {
                let sum = q * window + (window - 1) - half;
                let got = (((sum + half) * recip) >> 24) as u8;
                assert_eq!(got, q as u8, "window={window} q={q}");
            }
        }

        let stride = 31;
        let total_h = 25;
        let canvas: Vec<[u8; 4]> = (0..stride * total_h)
            .map(|i| {
                [
                    (i * 19 + 5) as u8,
                    (i * 37 + 13) as u8,
                    (i * 61 + 29) as u8,
                    (i * 11 + 41) as u8,
                ]
            })
            .collect();
        let rect = PixelRect {
            x0: 3,
            y0: 2,
            x1: 26,
            y1: 21,
        };
        for scale in [2usize, 3, 4] {
            let (got, dw, dh) = downsample_box(&canvas, stride, rect, scale);
            assert_eq!(
                (dw, dh),
                (rect.width().div_ceil(scale), rect.height().div_ceil(scale))
            );
            for dy in 0..dh {
                let sy0 = rect.y0 + dy * scale;
                let sy1 = (sy0 + scale).min(rect.y1);
                for dx in 0..dw {
                    let sx0 = rect.x0 + dx * scale;
                    let sx1 = (sx0 + scale).min(rect.x1);
                    let mut sum = [0u32; 4];
                    for sy in sy0..sy1 {
                        for &p in &canvas[sy * stride + sx0..sy * stride + sx1] {
                            sum[0] += u32::from(p[0]);
                            sum[1] += u32::from(p[1]);
                            sum[2] += u32::from(p[2]);
                            sum[3] += u32::from(p[3]);
                        }
                    }
                    let count = ((sx1 - sx0) * (sy1 - sy0)) as u32;
                    let half = count / 2;
                    let want = [
                        ((sum[0] + half) / count) as u8,
                        ((sum[1] + half) / count) as u8,
                        ((sum[2] + half) / count) as u8,
                        ((sum[3] + half) / count) as u8,
                    ];
                    assert_eq!(got[dy * dw + dx], want, "scale={scale} cell=({dx},{dy})");
                }
            }
        }

        // Solid premultiplied color stays exact across all blur tiers.
        let solid = [42u8, 84, 120, 160];
        for (w, h, sigma) in [(19, 13, 3.5), (75, 69, 14.0), (141, 135, 30.0)] {
            let mut buf = vec![solid; w * h];
            gaussian_blur_region(
                &mut buf,
                w,
                PixelRect {
                    x0: 0,
                    y0: 0,
                    x1: w,
                    y1: h,
                },
                sigma,
            );
            assert!(
                buf.iter().all(|&p| p == solid),
                "solid drift for {w}x{h} sigma={sigma}"
            );
        }
    }

    #[test]
    fn gaussian_mosaic_preserves_alpha_and_export_parity_across_tiers() -> Result<()> {
        // Exercises scale=1 (sigma < 10), scale=2 (10..24), and scale=4 (>= 24)
        // including non-multiple-of-4 dimensions and full-width spans.
        let cases = [
            (
                148u32,
                140u32,
                Rect {
                    x: 0.0,
                    y: 4.0,
                    width: 148.0,
                    height: 132.0,
                },
                3.0,
            ),
            (
                156,
                144,
                Rect {
                    x: 7.0,
                    y: 5.0,
                    width: 135.0,
                    height: 129.0,
                },
                14.0,
            ),
            (
                268,
                180,
                Rect {
                    x: 11.0,
                    y: 9.0,
                    width: 245.0,
                    height: 161.0,
                },
                28.0,
            ),
        ];
        for (width, height, bounds, strength) in cases {
            let opaque = CapturedImage {
                width,
                height,
                pixels: (0..width * height)
                    .flat_map(|i| {
                        let x = i % width;
                        let y = i / width;
                        let band = if (((x / 6) + (y / 6)) & 1) == 0 {
                            24
                        } else {
                            232
                        };
                        [band, ((x * 3) % 256) as u8, ((y * 5) % 256) as u8, 255]
                    })
                    .collect(),
            };
            let mut scene = Scene::default();
            let id = scene.add(
                MarkKind::Mosaic {
                    bounds,
                    mode: MosaicMode::Gaussian,
                    strength,
                },
                MarkStyle::default(),
            );
            let mark = scene.mark(id).unwrap().clone();
            let exported = scene.render(&opaque)?;
            let mut preview = opaque.clone();
            draw_mark_preview_bgra(&mut preview, (width, height), &mark, None, false)?;
            assert_eq!(
                preview.pixels, exported.pixels,
                "preview/export mismatch size={width}x{height} strength={strength}"
            );

            // Alpha scene: transparent left half with dirty RGB must stay clean.
            let half_x = width / 2;
            let mut alpha_pixels = Vec::with_capacity((width * height) as usize * 4);
            for y in 0..height {
                for x in 0..width {
                    if x < half_x {
                        alpha_pixels.extend_from_slice(&[250, 10, 240, 0]);
                    } else {
                        let v = if (((x + y) / 4) & 1) == 0 { 40 } else { 210 };
                        alpha_pixels.extend_from_slice(&[v, 110, 60, 180]);
                    }
                }
            }
            let alpha_img = CapturedImage {
                width,
                height,
                pixels: alpha_pixels,
            };
            let alpha_out = scene.render(&alpha_img)?;
            let probe_y = (height / 2) as usize;
            let far_left = (probe_y * width as usize + (bounds.x as usize).max(2)) * 4;
            assert_eq!(alpha_out.pixels[far_left + 3], 0);
            assert_eq!(&alpha_out.pixels[far_left..far_left + 4], &[0; 4]);
        }

        // Higher strength must smooth high-frequency stripes more strongly.
        let (w, h) = (180u32, 160u32);
        let stripes = CapturedImage {
            width: w,
            height: h,
            pixels: (0..w * h)
                .flat_map(|i| {
                    let x = i % w;
                    let v = if ((x / 4) & 1) == 0 { 16 } else { 240 };
                    [v, v, v, 255]
                })
                .collect(),
        };
        let bounds = Rect {
            x: 8.0,
            y: 8.0,
            width: 164.0,
            height: 144.0,
        };
        let contrast = |strength: f64| -> Result<u32> {
            let mut scene = Scene::default();
            scene.add(
                MarkKind::Mosaic {
                    bounds,
                    mode: MosaicMode::Gaussian,
                    strength,
                },
                MarkStyle::default(),
            );
            let out = scene.render(&stripes)?;
            let row = (h / 2) as usize * w as usize;
            // Measure residual stripe contrast at the source frequency. Whole-row
            // extrema also count the slow brightness ramp from clamping edge pixels.
            let at = |x: usize| i32::from(out.pixels[(row + x) * 4]);
            let contrast = (42..130)
                .step_by(8)
                .map(|x| 2 * at(x + 4) - at(x) - at(x + 8))
                .sum::<i32>();
            Ok(contrast.unsigned_abs())
        };
        let low = contrast(6.0)?;
        let high = contrast(28.0)?;
        assert!(high < low, "expected stronger blur: high={high} low={low}");
        Ok(())
    }
}
