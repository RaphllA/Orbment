use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub(super) const MIN_CROP_EDGE: u32 = 8;
pub(super) const MIN_SCALE: f32 = 0.025;
pub(super) const MAX_SCALE: f32 = 8.0;
pub(super) const SNAP_THRESHOLD_PX: f32 = 8.0;
const MAX_UNDO_DEPTH: usize = 40;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum LayoutMode {
    #[default]
    Free,
    Vertical,
    Horizontal,
    Grid,
}

impl LayoutMode {
    pub(super) const ALL: [Self; 4] = [Self::Free, Self::Vertical, Self::Horizontal, Self::Grid];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Free => "自由",
            Self::Vertical => "竖拼",
            Self::Horizontal => "横拼",
            Self::Grid => "网格",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CropEdge {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct CollageItem {
    pub id: u64,
    pub z: u64,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub crop_l: u32,
    pub crop_r: u32,
    pub crop_t: u32,
    pub crop_b: u32,
    pub x: f32,
    pub y: f32,
    pub scale: f32,
}

impl CollageItem {
    pub(super) fn cropped_w(&self) -> u32 {
        self.width
            .saturating_sub(self.crop_l.saturating_add(self.crop_r))
            .max(1)
    }

    pub(super) fn cropped_h(&self) -> u32 {
        self.height
            .saturating_sub(self.crop_t.saturating_add(self.crop_b))
            .max(1)
    }

    pub(super) fn is_cropped(&self) -> bool {
        self.crop_l > 0 || self.crop_r > 0 || self.crop_t > 0 || self.crop_b > 0
    }

    pub(super) fn clamp_geometry(&mut self) {
        self.width = self.width.max(1);
        self.height = self.height.max(1);
        let min_w = self.width.min(1);
        let min_h = self.height.min(1);
        self.crop_l = self.crop_l.min(self.width.saturating_sub(min_w));
        self.crop_r = self
            .crop_r
            .min(self.width.saturating_sub(self.crop_l + min_w));
        self.crop_t = self.crop_t.min(self.height.saturating_sub(min_h));
        self.crop_b = self
            .crop_b
            .min(self.height.saturating_sub(self.crop_t + min_h));
        if !self.x.is_finite() {
            self.x = 0.0;
        }
        if !self.y.is_finite() {
            self.y = 0.0;
        }
        self.scale = if self.scale.is_finite() {
            self.scale.clamp(MIN_SCALE, MAX_SCALE)
        } else {
            1.0
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LayoutRect {
    pub id: u64,
    pub index: usize,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub scale: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct CanvasBounds {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum SnapGuide {
    Vertical(f32),
    Horizontal(f32),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Document {
    pub mode: LayoutMode,
    pub natural_sizing: bool,
    pub selected: Option<u64>,
    pub next_id: u64,
    pub items: Vec<CollageItem>,
}

impl Default for Document {
    fn default() -> Self {
        Self {
            mode: LayoutMode::Free,
            natural_sizing: false,
            selected: None,
            next_id: 1,
            items: Vec::new(),
        }
    }
}

impl Document {
    pub(super) fn alloc_id(&mut self) -> u64 {
        let id = self.next_id.max(1);
        self.next_id = id + 1;
        id
    }

    pub(super) fn max_z(&self) -> u64 {
        self.items.iter().map(|item| item.z).max().unwrap_or(0)
    }

    pub(super) fn item(&self, id: u64) -> Option<&CollageItem> {
        self.items.iter().find(|item| item.id == id)
    }

    pub(super) fn item_mut(&mut self, id: u64) -> Option<&mut CollageItem> {
        self.items.iter_mut().find(|item| item.id == id)
    }

    pub(super) fn selected_item(&self) -> Option<&CollageItem> {
        self.selected.and_then(|id| self.item(id))
    }

    pub(super) fn bring_to_front(&mut self, id: u64) {
        let top = self.max_z() + 1;
        if let Some(item) = self.item_mut(id) {
            item.z = top;
        }
    }

    pub(super) fn layout(&self) -> Vec<LayoutRect> {
        if self.items.is_empty() {
            return Vec::new();
        }
        match self.mode {
            LayoutMode::Free => {
                let mut order: Vec<usize> = (0..self.items.len()).collect();
                order.sort_by_key(|&idx| self.items[idx].z);
                order
                    .into_iter()
                    .map(|idx| {
                        let item = &self.items[idx];
                        LayoutRect {
                            id: item.id,
                            index: idx,
                            x: item.x,
                            y: item.y,
                            w: item.cropped_w() as f32 * item.scale,
                            h: item.cropped_h() as f32 * item.scale,
                            scale: item.scale,
                        }
                    })
                    .collect()
            }
            LayoutMode::Vertical => {
                let wide = self
                    .items
                    .iter()
                    .map(|item| item.cropped_w() as f32)
                    .fold(1.0_f32, f32::max);
                let mut y = 0.0_f32;
                let mut out = Vec::with_capacity(self.items.len());
                for (index, item) in self.items.iter().enumerate() {
                    let cw = item.cropped_w() as f32;
                    let ch = item.cropped_h() as f32;
                    let mut s = wide / cw;
                    if self.natural_sizing {
                        s = s.min(1.0);
                    }
                    let w = cw * s;
                    let h = ch * s;
                    let x = (wide - w) * 0.5;
                    out.push(LayoutRect {
                        id: item.id,
                        index,
                        x,
                        y,
                        w,
                        h,
                        scale: s,
                    });
                    y += h;
                }
                out
            }
            LayoutMode::Horizontal => {
                let high = self
                    .items
                    .iter()
                    .map(|item| item.cropped_h() as f32)
                    .fold(1.0_f32, f32::max);
                let mut x = 0.0_f32;
                let mut out = Vec::with_capacity(self.items.len());
                for (index, item) in self.items.iter().enumerate() {
                    let cw = item.cropped_w() as f32;
                    let ch = item.cropped_h() as f32;
                    let mut s = high / ch;
                    if self.natural_sizing {
                        s = s.min(1.0);
                    }
                    let w = cw * s;
                    let h = ch * s;
                    let y = (high - h) * 0.5;
                    out.push(LayoutRect {
                        id: item.id,
                        index,
                        x,
                        y,
                        w,
                        h,
                        scale: s,
                    });
                    x += w;
                }
                out
            }
            LayoutMode::Grid => {
                let wide = self
                    .items
                    .iter()
                    .map(|item| item.cropped_w() as f32)
                    .fold(1.0_f32, f32::max);
                let cols = (self.items.len() as f32).sqrt().ceil().max(1.0) as usize;
                let mut x = 0.0_f32;
                let mut y = 0.0_f32;
                let mut row_h = 0.0_f32;
                let mut out = Vec::with_capacity(self.items.len());
                for (index, item) in self.items.iter().enumerate() {
                    if index % cols == 0 && index > 0 {
                        x = 0.0;
                        y += row_h;
                        row_h = 0.0;
                    }
                    let cw = item.cropped_w() as f32;
                    let ch = item.cropped_h() as f32;
                    let s = wide / cw;
                    let w = cw * s;
                    let h = ch * s;
                    out.push(LayoutRect {
                        id: item.id,
                        index,
                        x,
                        y,
                        w,
                        h,
                        scale: s,
                    });
                    x += w;
                    row_h = row_h.max(h);
                }
                out
            }
        }
    }

    pub(super) fn bounds(rects: &[LayoutRect]) -> Option<CanvasBounds> {
        let first = rects.first()?;
        let mut min_x = first.x;
        let mut min_y = first.y;
        let mut max_x = first.x + first.w;
        let mut max_y = first.y + first.h;
        for rect in &rects[1..] {
            min_x = min_x.min(rect.x);
            min_y = min_y.min(rect.y);
            max_x = max_x.max(rect.x + rect.w);
            max_y = max_y.max(rect.y + rect.h);
        }
        Some(CanvasBounds {
            x: min_x,
            y: min_y,
            w: (max_x - min_x).max(1.0),
            h: (max_y - min_y).max(1.0),
        })
    }

    /// Detects whether current items have a >2× spread along the stack axis.
    pub(super) fn should_auto_natural(&self, mode: LayoutMode) -> bool {
        if !matches!(mode, LayoutMode::Vertical | LayoutMode::Horizontal) || self.items.len() < 2 {
            return false;
        }
        let mut min_dim = u32::MAX;
        let mut max_dim = 0u32;
        for item in &self.items {
            let dim = match mode {
                LayoutMode::Vertical => item.cropped_w(),
                LayoutMode::Horizontal => item.cropped_h(),
                _ => unreachable!(),
            };
            min_dim = min_dim.min(dim);
            max_dim = max_dim.max(dim);
        }
        max_dim > min_dim.saturating_mul(2)
    }

    /// Commits the current computed layout into each item's free coordinates and enters Free mode.
    pub(super) fn flatten_to_free(&mut self) -> bool {
        if self.mode == LayoutMode::Free || self.items.is_empty() {
            return false;
        }
        let rects = self.layout();
        for (order, rect) in rects.iter().enumerate() {
            if let Some(item) = self.items.get_mut(rect.index) {
                item.x = rect.x;
                item.y = rect.y;
                item.scale = rect.scale.clamp(MIN_SCALE, MAX_SCALE);
                item.z = order as u64 + 1;
            }
        }
        self.mode = LayoutMode::Free;
        true
    }

    pub(super) fn reorder(&mut self, from_id: u64, to_id: u64) -> bool {
        let Some(from) = self.items.iter().position(|item| item.id == from_id) else {
            return false;
        };
        let Some(to) = self.items.iter().position(|item| item.id == to_id) else {
            return false;
        };
        if from == to {
            return false;
        }
        let moved = self.items.remove(from);
        self.items.insert(to, moved);
        self.selected = Some(from_id);
        true
    }

    pub(super) fn move_item_step(&mut self, id: u64, delta: isize) -> bool {
        let Some(from) = self.items.iter().position(|item| item.id == id) else {
            return false;
        };
        let target = from as isize + delta;
        if target < 0 || target >= self.items.len() as isize {
            return false;
        }
        self.items.swap(from, target as usize);
        self.selected = Some(id);
        true
    }

    pub(super) fn remove_item(&mut self, id: u64) -> bool {
        let Some(index) = self.items.iter().position(|item| item.id == id) else {
            return false;
        };
        self.items.remove(index);
        if self.selected == Some(id) {
            self.selected = self.items.last().map(|item| item.id);
        }
        true
    }

    pub(super) fn restore_crop(&mut self, id: u64) -> bool {
        let Some(item) = self.item_mut(id) else {
            return false;
        };
        if !item.is_cropped() {
            return false;
        }
        item.x -= item.scale * item.crop_l as f32;
        item.y -= item.scale * item.crop_t as f32;
        item.crop_l = 0;
        item.crop_r = 0;
        item.crop_t = 0;
        item.crop_b = 0;
        true
    }

    /// Applies an edge crop drag relative to `orig` at `layout_scale`.
    pub(super) fn apply_crop_drag(
        &mut self,
        id: u64,
        orig: &CollageItem,
        edge: CropEdge,
        dx_world: f32,
        dy_world: f32,
        layout_scale: f32,
    ) {
        let free = self.mode == LayoutMode::Free;
        let Some(item) = self.item_mut(id) else {
            return;
        };
        let scale = layout_scale.max(1e-4);
        let delta_src = match edge {
            CropEdge::Left => dx_world / scale,
            CropEdge::Right => -dx_world / scale,
            CropEdge::Top => dy_world / scale,
            CropEdge::Bottom => -dy_world / scale,
        };
        let min_w = orig.width.clamp(1, MIN_CROP_EDGE);
        let min_h = orig.height.clamp(1, MIN_CROP_EDGE);
        match edge {
            CropEdge::Left => {
                let max_l = orig.width.saturating_sub(orig.crop_r.saturating_add(min_w));
                let next = (orig.crop_l as f32 + delta_src)
                    .round()
                    .clamp(0.0, max_l as f32) as u32;
                item.crop_l = next;
                if free {
                    item.x = orig.x + (next as f32 - orig.crop_l as f32) * orig.scale;
                }
            }
            CropEdge::Right => {
                let max_r = orig.width.saturating_sub(orig.crop_l.saturating_add(min_w));
                item.crop_r = (orig.crop_r as f32 + delta_src)
                    .round()
                    .clamp(0.0, max_r as f32) as u32;
            }
            CropEdge::Top => {
                let max_t = orig
                    .height
                    .saturating_sub(orig.crop_b.saturating_add(min_h));
                let next = (orig.crop_t as f32 + delta_src)
                    .round()
                    .clamp(0.0, max_t as f32) as u32;
                item.crop_t = next;
                if free {
                    item.y = orig.y + (next as f32 - orig.crop_t as f32) * orig.scale;
                }
            }
            CropEdge::Bottom => {
                let max_b = orig
                    .height
                    .saturating_sub(orig.crop_t.saturating_add(min_h));
                item.crop_b = (orig.crop_b as f32 + delta_src)
                    .round()
                    .clamp(0.0, max_b as f32) as u32;
            }
        }
    }

    /// Applies diagonal corner scaling relative to `orig` in Free mode.
    pub(super) fn apply_scale_drag(
        &mut self,
        id: u64,
        orig: &CollageItem,
        dx_world: f32,
        dy_world: f32,
    ) {
        let Some(item) = self.item_mut(id) else {
            return;
        };
        let w = orig.cropped_w() as f32;
        let h = orig.cropped_h() as f32;
        let denom = (w * w + h * h).max(1.0);
        item.scale =
            (orig.scale + (dx_world * w + dy_world * h) / denom).clamp(MIN_SCALE, MAX_SCALE);
    }

    /// Moves `id` in Free mode and snaps edges/centers against other items unless `disable_snap` (Alt).
    pub(super) fn apply_move_drag(
        &mut self,
        id: u64,
        orig: &CollageItem,
        dx_world: f32,
        dy_world: f32,
        zoom: f32,
        disable_snap: bool,
    ) -> Vec<SnapGuide> {
        let Some(idx) = self.items.iter().position(|item| item.id == id) else {
            return Vec::new();
        };
        self.items[idx].x = orig.x + dx_world;
        self.items[idx].y = orig.y + dy_world;
        if disable_snap || self.items.len() < 2 {
            return Vec::new();
        }
        let mut guides = Vec::with_capacity(2);
        let zoom = zoom.max(1e-4);
        if let Some((fix_x, target_x)) = self.find_snap_axis(idx, false, zoom) {
            self.items[idx].x += fix_x;
            guides.push(SnapGuide::Vertical(target_x));
        }
        if let Some((fix_y, target_y)) = self.find_snap_axis(idx, true, zoom) {
            self.items[idx].y += fix_y;
            guides.push(SnapGuide::Horizontal(target_y));
        }
        guides
    }

    fn find_snap_axis(&self, moving_idx: usize, is_y: bool, zoom: f32) -> Option<(f32, f32)> {
        let moving = &self.items[moving_idx];
        let pos = |item: &CollageItem| if is_y { item.y } else { item.x };
        let len = |item: &CollageItem| {
            (if is_y {
                item.cropped_h() as f32
            } else {
                item.cropped_w() as f32
            }) * item.scale
        };
        let m_pos = pos(moving);
        let m_len = len(moving);
        let mut best_screen = SNAP_THRESHOLD_PX;
        let mut best: Option<(f32, f32)> = None;
        const EDGE_TARGETS: &[f32] = &[0.0, 1.0];
        const CENTER_TARGETS: &[f32] = &[0.5];
        for (idx, other) in self.items.iter().enumerate() {
            if idx == moving_idx {
                continue;
            }
            let o_pos = pos(other);
            let o_len = len(other);
            for (p, targets) in [
                (0.0_f32, EDGE_TARGETS),
                (0.5_f32, CENTER_TARGETS),
                (1.0_f32, EDGE_TARGETS),
            ] {
                for &q in targets {
                    let target = o_pos + q * o_len;
                    let delta = target - (m_pos + p * m_len);
                    let screen_dist = (delta * zoom).abs();
                    if screen_dist < best_screen {
                        best_screen = screen_dist;
                        best = Some((delta, target));
                    }
                }
            }
        }
        best
    }
}

/// Metadata-only undo/redo history. Pixel buffers remain in the asset map.
#[derive(Default)]
pub(super) struct History {
    undo: Vec<Document>,
    redo: Vec<Document>,
}

impl History {
    pub(super) fn push(&mut self, snapshot: Document) {
        self.undo.push(snapshot);
        if self.undo.len() > MAX_UNDO_DEPTH {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    pub(super) fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }

    pub(super) fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub(super) fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub(super) fn undo(&mut self, current: &mut Document) -> bool {
        let Some(prev) = self.undo.pop() else {
            return false;
        };
        let displaced = std::mem::replace(current, prev);
        self.redo.push(displaced);
        true
    }

    pub(super) fn redo(&mut self, current: &mut Document) -> bool {
        let Some(next) = self.redo.pop() else {
            return false;
        };
        let displaced = std::mem::replace(current, next);
        self.undo.push(displaced);
        true
    }

    /// Collects all item IDs still reachable from `current`, `undo`, or `redo`.
    pub(super) fn live_item_ids(&self, current: &Document) -> HashSet<u64> {
        let mut live = HashSet::new();
        for doc in std::iter::once(current)
            .chain(self.undo.iter())
            .chain(self.redo.iter())
        {
            for item in &doc.items {
                live.insert(item.id);
            }
        }
        live
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u64, w: u32, h: u32, x: f32, y: f32) -> CollageItem {
        CollageItem {
            id,
            z: id,
            name: format!("图片 {id}"),
            width: w,
            height: h,
            crop_l: 0,
            crop_r: 0,
            crop_t: 0,
            crop_b: 0,
            x,
            y,
            scale: 1.0,
        }
    }

    #[test]
    fn layout_modes_and_preserve_vs_flatten_free_positions() {
        let mut doc = Document {
            mode: LayoutMode::Free,
            natural_sizing: false,
            selected: Some(1),
            next_id: 4,
            items: vec![
                item(1, 200, 100, 15.0, 25.0),
                item(2, 100, 100, 300.0, 40.0),
                item(3, 100, 200, 60.0, 210.0),
            ],
        };

        // Vertical unified width scales 100px items up to 200px.
        doc.mode = LayoutMode::Vertical;
        let v = doc.layout();
        assert_eq!(v.len(), 3);
        assert_eq!((v[0].x, v[0].y, v[0].w, v[0].h), (0.0, 0.0, 200.0, 100.0));
        assert_eq!((v[1].x, v[1].y, v[1].w, v[1].h), (0.0, 100.0, 200.0, 200.0));
        assert_eq!((v[2].x, v[2].y, v[2].w, v[2].h), (0.0, 300.0, 200.0, 400.0));

        // Vertical natural sizing centers narrower images without upscaling.
        doc.natural_sizing = true;
        let vn = doc.layout();
        assert_eq!(
            (vn[1].x, vn[1].y, vn[1].w, vn[1].h),
            (50.0, 100.0, 100.0, 100.0)
        );
        doc.natural_sizing = false;

        // Horizontal unified height scales shorter items to 200px.
        doc.mode = LayoutMode::Horizontal;
        let h = doc.layout();
        assert_eq!((h[0].x, h[0].y, h[0].w, h[0].h), (0.0, 0.0, 400.0, 200.0));
        assert_eq!((h[1].x, h[1].y, h[1].w, h[1].h), (400.0, 0.0, 200.0, 200.0));
        assert_eq!((h[2].x, h[2].y, h[2].w, h[2].h), (600.0, 0.0, 100.0, 200.0));

        // Grid with 3 items uses ceil(sqrt(3)) = 2 columns.
        doc.mode = LayoutMode::Grid;
        let g = doc.layout();
        assert_eq!((g[0].x, g[0].y), (0.0, 0.0));
        assert_eq!((g[1].x, g[1].y), (200.0, 0.0));
        assert_eq!((g[2].x, g[2].y), (0.0, 200.0));

        // Returning directly to Free preserves the original free coordinates.
        doc.mode = LayoutMode::Free;
        assert_eq!(
            (doc.items[0].x, doc.items[0].y, doc.items[0].scale),
            (15.0, 25.0, 1.0)
        );
        assert_eq!(
            (doc.items[1].x, doc.items[1].y, doc.items[1].scale),
            (300.0, 40.0, 1.0)
        );

        // Flatten-to-free writes the computed layout back into free coordinates.
        doc.mode = LayoutMode::Horizontal;
        assert!(doc.flatten_to_free());
        assert_eq!(doc.mode, LayoutMode::Free);
        assert_eq!(
            (doc.items[0].x, doc.items[0].y, doc.items[0].scale),
            (0.0, 0.0, 2.0)
        );
        assert_eq!(
            (doc.items[1].x, doc.items[1].y, doc.items[1].scale),
            (400.0, 0.0, 2.0)
        );
        assert_eq!(
            (doc.items[2].x, doc.items[2].y, doc.items[2].scale),
            (600.0, 0.0, 1.0)
        );
    }

    #[test]
    fn edge_and_center_snapping_respects_alt_bypass() {
        let mut doc = Document {
            mode: LayoutMode::Free,
            natural_sizing: false,
            selected: Some(2),
            next_id: 3,
            items: vec![item(1, 100, 100, 0.0, 0.0), item(2, 100, 100, 150.0, 150.0)],
        };
        let orig = doc.items[1].clone();

        // Near right edge of item 1 (x = 100) and center Y of item 1 (y = 0 -> center 50).
        let guides = doc.apply_move_drag(2, &orig, -46.0, -147.0, 1.0, false);
        assert_eq!(doc.items[1].x, 100.0);
        assert_eq!(doc.items[1].y, 0.0);
        assert!(guides.contains(&SnapGuide::Vertical(100.0)));
        assert!(guides.iter().any(|g| matches!(g, SnapGuide::Horizontal(_))));

        // Holding Alt disables snapping and emits no guides.
        let no_guides = doc.apply_move_drag(2, &orig, -46.0, -147.0, 1.0, true);
        assert_eq!(doc.items[1].x, 104.0);
        assert_eq!(doc.items[1].y, 3.0);
        assert!(no_guides.is_empty());
    }

    #[test]
    fn crop_seam_restore_and_undo_redo_lifecycle() {
        let mut doc = Document {
            mode: LayoutMode::Free,
            natural_sizing: false,
            selected: Some(1),
            next_id: 3,
            items: vec![
                item(1, 200, 120, 40.0, 30.0),
                item(2, 200, 120, 40.0, 200.0),
            ],
        };
        let mut history = History::default();

        // Free-mode left & top crop anchors the opposite edges.
        history.push(doc.clone());
        let orig = doc.items[0].clone();
        doc.apply_crop_drag(1, &orig, CropEdge::Left, 20.0, 0.0, 1.0);
        let after_l = doc.items[0].clone();
        doc.apply_crop_drag(1, &after_l, CropEdge::Top, 0.0, 10.0, 1.0);
        assert_eq!(doc.items[0].crop_l, 20);
        assert_eq!(doc.items[0].crop_t, 10);
        assert_eq!((doc.items[0].x, doc.items[0].y), (60.0, 40.0));
        assert_eq!(
            (doc.items[0].cropped_w(), doc.items[0].cropped_h()),
            (180, 110)
        );

        // Restore crop moves the top-left back to original.
        history.push(doc.clone());
        assert!(doc.restore_crop(1));
        assert_eq!((doc.items[0].crop_l, doc.items[0].crop_t), (0, 0));
        assert_eq!((doc.items[0].x, doc.items[0].y), (40.0, 30.0));

        // Remove item keeps ID live in undo stack until history moves on.
        history.push(doc.clone());
        assert!(doc.remove_item(2));
        assert_eq!(doc.items.len(), 1);
        assert!(history.live_item_ids(&doc).contains(&2));

        // Undo restores deleted item; redo removes it again.
        assert!(history.undo(&mut doc));
        assert_eq!(doc.items.len(), 2);
        assert!(history.redo(&mut doc));
        assert_eq!(doc.items.len(), 1);
    }
}
