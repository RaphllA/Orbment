use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use crate::{CapturedImage, Point, Rect};
use anyhow::{Result, bail, ensure};

#[cfg(windows)]
use std::{
    cell::RefCell,
    collections::{HashMap, hash_map::Entry},
    thread,
    time::Instant,
};

#[cfg(windows)]
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BeginPaint, EndPaint, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO,
            MonitorFromPoint, PAINTSTRUCT, ScreenToClient,
        },
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentProcessId},
        UI::{HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::{BOOL, w},
};

#[cfg(windows)]
use crate::capture_overlay::{Dib, UiCanvas, ui_rect};
#[cfg(windows)]
use anyhow::Context;
#[cfg(windows)]
mod diagnostics;
#[cfg(windows)]
pub use diagnostics::host_step;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Vertical,
    Horizontal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollChannel {
    Input,
    WindowMessage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StitchUpdate {
    Unchanged,
    Advanced { pixels: u32 },
    RolledBack { pixels: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LongShotAction {
    Copy,
    Pin,
    Save,
    Cancel,
}

#[derive(Clone, Debug)]
pub struct LongShotOutcome {
    /// A cancelled outcome must be discarded, even if it contains accepted frames.
    pub image: CapturedImage,
    pub action: LongShotAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ViewportPosition {
    axis: Axis,
    offset: u32,
    viewport: u32,
    total: u32,
}

impl ViewportPosition {
    fn from_image(image: &CapturedImage, axis: Axis) -> Self {
        let len = extent(image, axis);
        Self {
            axis,
            offset: 0,
            viewport: len,
            total: len,
        }
    }

    fn is_reviewing(self) -> bool {
        self.total > self.viewport && self.offset + self.viewport < self.total
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameObservation {
    IdleTick,
    Stationary,
    Grew,
    Reviewed,
    MatchLost,
}

/// Keeps the current viewport's position separately from the assembled image's extent.
pub struct LongShot {
    axis: Axis,
    auto_crop: bool,
    previous: GrayFrame,
    image: CapturedImage,
    position: i64,
    origin: i64,
    max_pixels: usize,
    last_observation: FrameObservation,
    last_shift: i32,
    #[cfg(any(windows, test))]
    image_revision: u64,
}

impl LongShot {
    const MAX_PIXELS: usize = 128 * 1024 * 1024;

    pub fn new(first: CapturedImage, axis: Axis, auto_crop: bool) -> Result<Self> {
        first.validate()?;
        ensure!(
            first.pixels.len() / 4 <= Self::MAX_PIXELS,
            "long screenshot exceeds pixel budget"
        );
        Ok(Self {
            previous: GrayFrame::new(&first, axis),
            image: first,
            axis,
            auto_crop,
            position: 0,
            origin: 0,
            max_pixels: Self::MAX_PIXELS,
            last_observation: FrameObservation::Stationary,
            last_shift: 0,
            #[cfg(any(windows, test))]
            image_revision: 0,
        })
    }

    pub fn image(&self) -> &CapturedImage {
        &self.image
    }
    pub fn into_image(self) -> CapturedImage {
        self.image
    }

    fn last_observation(&self) -> FrameObservation {
        self.last_observation
    }

    fn viewport_position(&self) -> ViewportPosition {
        let total = extent(&self.image, self.axis);
        let viewport = match self.axis {
            Axis::Vertical => self.previous.height,
            Axis::Horizontal => self.previous.width,
        }
        .min(total);
        let max_offset = total.saturating_sub(viewport);
        let offset = (self.position - self.origin).clamp(0, i64::from(max_offset)) as u32;
        ViewportPosition {
            axis: self.axis,
            offset,
            viewport,
            total,
        }
    }

    pub fn push(&mut self, next: CapturedImage) -> Result<StitchUpdate> {
        next.validate()?;
        ensure!(
            next.width == self.previous.width && next.height == self.previous.height,
            "scroll viewport dimensions changed"
        );
        let mut gray = GrayFrame::new(&next, self.axis);
        let hint = (self.last_shift != 0).then_some(self.last_shift);
        let Ok(motion) = match_frames(&mut self.previous, &mut gray, self.axis, hint) else {
            // Animation or low-texture frames are inconclusive. Keep the last
            // accepted viewport so a later frame can still overlap it.
            self.last_observation = FrameObservation::MatchLost;
            return Ok(StitchUpdate::Unchanged);
        };
        let displacement = motion.shift;
        if displacement == 0 {
            self.previous = gray;
            self.last_observation = FrameObservation::Stationary;
            return Ok(StitchUpdate::Unchanged);
        }
        let new_position = self.position + i64::from(displacement);
        let viewport = i64::from(extent(&next, self.axis));
        let origin = self.origin.min(new_position);
        let old_length = extent(&self.image, self.axis);
        let old_end = self.origin + i64::from(old_length);
        let end = if displacement < 0 && self.auto_crop {
            new_position + viewport
        } else {
            old_end.max(new_position + viewport)
        };
        let length = u32::try_from(end - origin)?;
        let (width, height) = match self.axis {
            Axis::Vertical => (next.width, length),
            Axis::Horizontal => (length, next.height),
        };
        let count = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| anyhow::anyhow!("long screenshot size overflow"))?;
        ensure!(
            count <= self.max_pixels,
            "long screenshot exceeds pixel budget"
        );
        // Revisit a known region without stamping fixed toolbars over the page.
        if origin != self.origin || end != old_end {
            let offset = (new_position - origin) as u32;
            let prepend = (self.origin - origin) as u32;
            let cut = motion.seam;
            if prepend > 0 && self.auto_crop {
                // The new viewport is now both the start and the end.
                self.image = next;
            } else if self.axis == Axis::Vertical && prepend == 0 {
                let stride = width as usize * 4;
                let keep = (offset + cut) as usize * stride;
                let pixels = &mut self.image.pixels;
                reserve_stitch_pixels(pixels, count * 4, self.max_pixels * 4)?;
                pixels.truncate(keep);
                pixels.extend_from_slice(&next.pixels[cut as usize * stride..]);
                self.image.height = height;
            } else {
                let mut pixels = Vec::new();
                pixels.try_reserve_exact(count * 4)?;
                pixels.resize(count * 4, 0);
                let mut image = CapturedImage {
                    width,
                    height,
                    pixels,
                };
                if prepend > 0 {
                    copy_band(&next, &mut image, self.axis, 0..cut, 0);
                    copy_band(
                        &self.image,
                        &mut image,
                        self.axis,
                        cut - prepend..length - prepend,
                        cut,
                    );
                } else {
                    copy_band(&self.image, &mut image, self.axis, 0..offset + cut, 0);
                    copy_band(
                        &next,
                        &mut image,
                        self.axis,
                        cut..viewport as u32,
                        offset + cut,
                    );
                }
                self.image = image;
            }
            #[cfg(any(windows, test))]
            {
                self.image_revision = self.image_revision.wrapping_add(1);
            }
        }
        self.previous = gray;
        self.position = new_position;
        self.origin = origin;
        self.last_shift = displacement;
        let pixels = displacement.unsigned_abs();
        let grew = length > old_length;
        self.last_observation = if grew {
            FrameObservation::Grew
        } else {
            FrameObservation::Reviewed
        };
        Ok(if displacement > 0 {
            StitchUpdate::Advanced { pixels }
        } else {
            StitchUpdate::RolledBack { pixels }
        })
    }
}

// Keep amortized growth on small captures but bound the transient cost when
// a large Vec has to move. Never shrink during scroll-back or reallocate per row.
fn reserve_stitch_pixels(pixels: &mut Vec<u8>, required: usize, limit: usize) -> Result<()> {
    if required > pixels.capacity() {
        let capacity = pixels.capacity();
        let increment = (capacity / 2).min(16 * 1024 * 1024);
        let target = (capacity + increment).min(limit).max(required);
        pixels.try_reserve_exact(target - pixels.len())?;
    }
    Ok(())
}

fn extent(image: &CapturedImage, axis: Axis) -> u32 {
    match axis {
        Axis::Vertical => image.height,
        Axis::Horizontal => image.width,
    }
}

fn copy_band(
    source: &CapturedImage,
    destination: &mut CapturedImage,
    axis: Axis,
    range: std::ops::Range<u32>,
    offset: u32,
) {
    let src_stride = source.width as usize * 4;
    let dst_stride = destination.width as usize * 4;
    if axis == Axis::Vertical {
        let src =
            &source.pixels[range.start as usize * src_stride..range.end as usize * src_stride];
        let start = offset as usize * dst_stride;
        destination.pixels[start..start + src.len()].copy_from_slice(src);
        return;
    }
    let bytes = range.len() * 4;
    for y in 0..source.height as usize {
        let src = y * src_stride + range.start as usize * 4;
        let dst = y * dst_stride + offset as usize * 4;
        destination.pixels[dst..dst + bytes].copy_from_slice(&source.pixels[src..src + bytes]);
    }
}

/// Positive displacement advances down/right. Dynamic row/column activity
/// suppresses fixed chrome; either endpoint's mask admits an overlapping pixel.
pub fn overlap_displacement(
    previous: &CapturedImage,
    next: &CapturedImage,
    axis: Axis,
) -> Result<i32> {
    previous.validate()?;
    next.validate()?;
    ensure!(
        previous.width == next.width && previous.height == next.height,
        "viewport size changed"
    );
    let mut previous = GrayFrame::new(previous, axis);
    let mut next = GrayFrame::new(next, axis);
    Ok(match_frames(&mut previous, &mut next, axis, None)?.shift)
}

#[derive(Clone)]
struct FrameFeatures {
    samples: Vec<usize>,
    sample_edges: Vec<u8>,
    col_max_edge: Vec<u8>,
}

#[derive(Clone)]
struct GrayFrame {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    features: Option<FrameFeatures>,
}

impl GrayFrame {
    fn new(image: &CapturedImage, axis: Axis) -> Self {
        let width = image.width;
        let height = image.height;
        let pixels = match axis {
            Axis::Vertical => image
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&[b, g, r, _]| {
                    ((29 * u16::from(b) + 150 * u16::from(g) + 77 * u16::from(r) + 128) >> 8) as u8
                })
                .collect(),
            Axis::Horizontal => {
                let w = width as usize;
                let h = height as usize;
                let chunks = image.pixels.as_chunks::<4>().0;
                let mut pixels = vec![0u8; w * h];
                const TILE: usize = 16;
                for y0 in (0..h).step_by(TILE) {
                    let y_end = (y0 + TILE).min(h);
                    for x0 in (0..w).step_by(TILE) {
                        let x_end = (x0 + TILE).min(w);
                        for y in y0..y_end {
                            let row = &chunks[y * w..];
                            for x in x0..x_end {
                                let [b, g, r, _] = row[x];
                                pixels[x * h + y] = ((29 * u16::from(b)
                                    + 150 * u16::from(g)
                                    + 77 * u16::from(r)
                                    + 128)
                                    >> 8) as u8;
                            }
                        }
                    }
                }
                pixels
            }
        };
        Self {
            width,
            height,
            pixels,
            features: None,
        }
    }

    fn ensure_features(&mut self, length: usize, cross: usize) {
        if self.features.is_none() {
            self.features = Some(compute_samples_and_edges(&self.pixels, length, cross));
        }
    }
}

fn compute_row_edges(
    values: &[u8],
    length: usize,
    cross: usize,
    along: usize,
    row_edges: &mut [u8],
    col_max_edge: &mut [u8],
) {
    let row = along * cross;
    let up = along.saturating_sub(1) * cross;
    let down = (along + 1).min(length - 1) * cross;
    let cur_row = &values[row..row + cross];
    let up_row = &values[up..up + cross];
    let down_row = &values[down..down + cross];
    if cross == 1 {
        let v = cur_row[0];
        let e = v.abs_diff(up_row[0]).max(v.abs_diff(down_row[0]));
        row_edges[0] = e;
        col_max_edge[0] = col_max_edge[0].max(e);
        return;
    }
    let v0 = cur_row[0];
    let e0 = v0
        .abs_diff(up_row[0])
        .max(v0.abs_diff(down_row[0]))
        .max(v0.abs_diff(cur_row[1]));
    row_edges[0] = e0;
    col_max_edge[0] = col_max_edge[0].max(e0);
    let mid = cross - 2;
    let cur_mid = &cur_row[1..1 + mid];
    let left_mid = &cur_row[..mid];
    let right_mid = &cur_row[2..2 + mid];
    let up_mid = &up_row[1..1 + mid];
    let down_mid = &down_row[1..1 + mid];
    let out_mid = &mut row_edges[1..1 + mid];
    let col_mid = &mut col_max_edge[1..1 + mid];
    for i in 0..mid {
        let v = cur_mid[i];
        let g_v = v.abs_diff(up_mid[i]).max(v.abs_diff(down_mid[i]));
        let g_h = v.abs_diff(left_mid[i]).max(v.abs_diff(right_mid[i]));
        let e = g_v.max(g_h);
        out_mid[i] = e;
        col_mid[i] = col_mid[i].max(e);
    }
    let last = cross - 1;
    let vl = cur_row[last];
    let el = vl
        .abs_diff(up_row[last])
        .max(vl.abs_diff(down_row[last]))
        .max(vl.abs_diff(cur_row[last - 1]));
    row_edges[last] = el;
    col_max_edge[last] = col_max_edge[last].max(el);
}

#[inline]
fn edge_at(values: &[u8], length: usize, cross: usize, along: usize, across: usize) -> u8 {
    let row = along * cross;
    let v = values[row + across];
    let up = along.saturating_sub(1) * cross + across;
    let down = (along + 1).min(length - 1) * cross + across;
    let g_v = v.abs_diff(values[up]).max(v.abs_diff(values[down]));
    if cross == 1 {
        return g_v;
    }
    let left = across.saturating_sub(1);
    let right = (across + 1).min(cross - 1);
    let g_h = v
        .abs_diff(values[row + left])
        .max(v.abs_diff(values[row + right]));
    g_v.max(g_h)
}

// Pick an edge in each sampling cell rather than a fixed grid pixel,
// which can repeatedly land between text rows or on blank backgrounds.
fn compute_samples_and_edges(values: &[u8], length: usize, cross: usize) -> FrameFeatures {
    if length == 0 || cross == 0 {
        return FrameFeatures {
            samples: Vec::new(),
            sample_edges: Vec::new(),
            col_max_edge: vec![0u8; cross],
        };
    }
    let along_step = (length / 96).max(1);
    let across_step = (cross / 96).max(1);
    let x_bins = cross.div_ceil(across_step);
    let total_samples = length.div_ceil(along_step) * x_bins;
    let mut samples = Vec::with_capacity(total_samples);
    let mut sample_edges = Vec::with_capacity(total_samples);
    let mut col_max_edge = vec![0u8; cross];
    let mut row_edges = vec![0u8; cross];
    let mut band_best = vec![(0usize, 0u8); x_bins];
    for along in (0..length).step_by(along_step) {
        let y_end = (along + along_step).min(length);
        for y in along..y_end {
            compute_row_edges(values, length, cross, y, &mut row_edges, &mut col_max_edge);
            let row_base = y * cross;
            if y == along {
                for (bin, slot) in band_best.iter_mut().enumerate() {
                    let x0 = bin * across_step;
                    let x1 = (x0 + across_step).min(cross);
                    let mut best_edge = row_edges[x0];
                    let mut best_idx = row_base + x0;
                    for (offset, &edge) in row_edges[x0 + 1..x1].iter().enumerate() {
                        if edge > best_edge {
                            best_edge = edge;
                            best_idx = row_base + x0 + 1 + offset;
                        }
                    }
                    *slot = (best_idx, best_edge);
                }
            } else {
                for (bin, slot) in band_best.iter_mut().enumerate() {
                    let x0 = bin * across_step;
                    let x1 = (x0 + across_step).min(cross);
                    let (mut best_idx, mut best_edge) = *slot;
                    for (offset, &edge) in row_edges[x0..x1].iter().enumerate() {
                        if edge > best_edge {
                            best_edge = edge;
                            best_idx = row_base + x0 + offset;
                        }
                    }
                    *slot = (best_idx, best_edge);
                }
            }
        }
        // Bands cover disjoint ascending rows, so per-band sorting produces a globally sorted list.
        band_best.sort_unstable_by_key(|&(idx, _)| idx);
        for &(idx, edge) in &band_best {
            samples.push(idx);
            sample_edges.push(edge);
        }
    }
    FrameFeatures {
        samples,
        sample_edges,
        col_max_edge,
    }
}

fn find_diff_bounds(previous: &[u8], next: &[u8]) -> Option<(usize, usize)> {
    const CHUNK: usize = 64;
    let mut first = None;
    for (chunk_idx, (p_chunk, n_chunk)) in
        previous.chunks(CHUNK).zip(next.chunks(CHUNK)).enumerate()
    {
        if p_chunk == n_chunk {
            continue;
        }
        if let Some(pos) = p_chunk
            .iter()
            .zip(n_chunk)
            .position(|(&p, &n)| p.abs_diff(n) > 10)
        {
            first = Some(chunk_idx * CHUNK + pos);
            break;
        }
    }
    let first = first?;
    let total_chunks = previous.len().div_ceil(CHUNK);
    for chunk_idx in (first / CHUNK..total_chunks).rev() {
        let start = chunk_idx * CHUNK;
        let end = (start + CHUNK).min(previous.len());
        let p_chunk = &previous[start..end];
        let n_chunk = &next[start..end];
        if p_chunk == n_chunk {
            continue;
        }
        if let Some(pos) = p_chunk
            .iter()
            .zip(n_chunk)
            .rposition(|(&p, &n)| p.abs_diff(n) > 10)
        {
            return Some((first, start + pos));
        }
    }
    Some((first, first))
}

#[derive(Clone, Copy)]
struct PreparedSample {
    along: i32,
    across: usize,
    index: usize,
    value: u8,
    edge: u8,
    is_dyn: u8,
    row_act: f64,
    col_act: f64,
    max_weight: f64,
    static_max_weight: f64,
}

struct WeightUbPrefix {
    active: Vec<f64>,
    inactive: Vec<f64>,
}

#[derive(Clone, Copy)]
struct StripSample {
    along: i32,
    value: u8,
    row_act: f32,
    col_edge_w: f32,
}

struct StripPlan {
    prev_cols: Vec<(usize, Vec<StripSample>)>,
    next_cols: Vec<(usize, Vec<StripSample>)>,
    total_samples: usize,
}

struct StripScreening {
    lb_mismatches: Vec<f32>,
    lb_weights: Vec<f32>,
    lb_counts: Vec<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ExactOutcome {
    /// Mathematically proven to exceed the active ratio bound (or be invalid).
    Pruned,
    /// Valid overlap below texture/count threshold.
    Invalid,
    /// Exact mismatch ratio.
    Scored(f64),
}

fn build_prepared(
    raw_samples: &[usize],
    sample_edges: &[u8],
    values: &[u8],
    other_values: &[u8],
    row_activity: &[f64],
    column_activity: &[f64],
    cross: usize,
) -> Vec<PreparedSample> {
    let mut out = Vec::with_capacity(raw_samples.len());
    for (&sample, &edge) in raw_samples.iter().zip(sample_edges) {
        let across = sample % cross;
        let col_act = column_activity[across];
        if col_act == 0.0 {
            continue;
        }
        let along = sample / cross;
        let value = values[sample];
        let is_dyn = u8::from(value.abs_diff(other_values[sample]) > 3);
        out.push(PreparedSample {
            along: along as i32,
            across,
            index: sample,
            value,
            edge,
            is_dyn,
            row_act: row_activity[along],
            col_act,
            max_weight: 0.0,
            static_max_weight: 0.0,
        });
    }
    out
}

fn populate_weight_ub_prefix(
    prepared: &mut [PreparedSample],
    inv_cross: f64,
    other_col_max_edge: &[u8],
) -> WeightUbPrefix {
    let mut active = Vec::with_capacity(prepared.len() + 1);
    let mut inactive = Vec::with_capacity(prepared.len() + 1);
    let mut active_total = 0.0;
    let mut inactive_total = 0.0;
    active.push(0.0);
    inactive.push(0.0);
    for s in prepared {
        let max_edge_weight =
            1.0 + f64::from(s.edge.max(other_col_max_edge[s.across])) * (1.0 / 16.0);
        let col_edge = s.col_act * max_edge_weight;
        let active_ub = (s.row_act + inv_cross) * col_edge;
        let inactive_ub = if s.is_dyn != 0 {
            inv_cross * col_edge
        } else {
            0.0
        };
        s.max_weight = active_ub;
        s.static_max_weight = inactive_ub;
        active_total += active_ub;
        inactive_total += inactive_ub;
        active.push(active_total);
        inactive.push(inactive_total);
    }
    WeightUbPrefix { active, inactive }
}

struct ExactScorer<'a> {
    previous: &'a [u8],
    next: &'a [u8],
    row_activity: &'a [f64],
    prev_prepared: &'a [PreparedSample],
    next_prepared: &'a [PreparedSample],
    prev_row_starts: &'a [usize],
    next_row_starts: &'a [usize],
    inv_cross: f64,
    length: i32,
    length_usize: usize,
    cross: usize,
    min_count: usize,
    active_along_first: usize,
    active_along_last: usize,
}

impl ExactScorer<'_> {
    fn sample_ranges(&self, shift: i32) -> (usize, usize, usize, usize) {
        let start = shift.max(0) as usize;
        let stop = (self.length + shift.min(0)) as usize;
        let n_start = (-shift).max(0) as usize;
        let n_stop = (self.length - shift.max(0)) as usize;
        (
            self.prev_row_starts[start],
            self.prev_row_starts[stop],
            self.next_row_starts[n_start],
            self.next_row_starts[n_stop],
        )
    }

    fn weight_upper_bound(
        &self,
        shift: i32,
        prev_ub_prefix: &WeightUbPrefix,
        next_ub_prefix: &WeightUbPrefix,
    ) -> f64 {
        if self.active_along_first > self.active_along_last {
            return 0.0;
        }
        let start = shift.max(0);
        let stop = self.length + shift.min(0);
        let n_start = (-shift).max(0);
        let n_stop = self.length - shift.max(0);
        let prev_lo = self.prev_row_starts[start as usize];
        let prev_hi = self.prev_row_starts[stop as usize];
        let prev_act_lo = self.prev_row_starts
            [(self.active_along_first as i32 + shift).clamp(start, stop) as usize];
        let prev_act_hi = self.prev_row_starts
            [(self.active_along_last as i32 + 1 + shift).clamp(start, stop) as usize];
        let prev_ub = (prev_ub_prefix.inactive[prev_act_lo] - prev_ub_prefix.inactive[prev_lo])
            + (prev_ub_prefix.active[prev_act_hi] - prev_ub_prefix.active[prev_act_lo])
            + (prev_ub_prefix.inactive[prev_hi] - prev_ub_prefix.inactive[prev_act_hi]);

        let next_lo = self.next_row_starts[n_start as usize];
        let next_hi = self.next_row_starts[n_stop as usize];
        let next_act_lo = self.next_row_starts
            [(self.active_along_first as i32 - shift).clamp(n_start, n_stop) as usize];
        let next_act_hi = self.next_row_starts
            [(self.active_along_last as i32 + 1 - shift).clamp(n_start, n_stop) as usize];
        let next_ub = (next_ub_prefix.inactive[next_act_lo] - next_ub_prefix.inactive[next_lo])
            + (next_ub_prefix.active[next_act_hi] - next_ub_prefix.active[next_act_lo])
            + (next_ub_prefix.inactive[next_hi] - next_ub_prefix.inactive[next_act_hi]);
        prev_ub + next_ub
    }

    fn score_unbounded(&self, shift: i32) -> Option<f64> {
        let (prev_lo, prev_hi, next_lo, next_hi) = self.sample_ranges(shift);
        let shift_offset = shift as isize * self.cross as isize;
        let active_rows = self.active_along_first..=self.active_along_last;
        let mut mismatches = 0.0;
        let mut weight_sum = 0.0;
        let mut sum = 0.0;
        let mut squared = 0.0;
        let mut count = 0usize;
        for s in &self.prev_prepared[prev_lo..prev_hi] {
            let shifted = (s.along - shift) as usize;
            let n = (s.index as isize - shift_offset) as usize;
            let n_val = self.next[n];
            if s.is_dyn == 0
                && (!active_rows.contains(&shifted) || self.previous[n].abs_diff(n_val) <= 3)
            {
                continue;
            }
            // One pixel of support admits doubled scanlines; the edge
            // weight keeps sparse glyphs significant on flat backgrounds.
            let row_weight = s.row_act.min(self.row_activity[shifted]) + self.inv_cross;
            let other_edge = if s.edge == u8::MAX {
                u8::MAX
            } else {
                edge_at(self.next, self.length_usize, self.cross, shifted, s.across)
            };
            let edge_weight = 1.0 + f64::from(s.edge.max(other_edge)) * (1.0 / 16.0);
            let weight = row_weight * s.col_act * edge_weight;
            count += 1;
            weight_sum += weight;
            let value = f64::from(s.value);
            sum += value * weight;
            squared += value * value * weight;
            if s.value.abs_diff(n_val) > 10 {
                mismatches += weight;
            }
        }
        for s in &self.next_prepared[next_lo..next_hi] {
            let along = (s.along + shift) as usize;
            let p = (s.index as isize + shift_offset) as usize;
            let p_val = self.previous[p];
            if s.is_dyn == 0 && (!active_rows.contains(&along) || p_val.abs_diff(self.next[p]) <= 3)
            {
                continue;
            }
            let row_weight = self.row_activity[along].min(s.row_act) + self.inv_cross;
            let other_edge = if s.edge == u8::MAX {
                u8::MAX
            } else {
                edge_at(
                    self.previous,
                    self.length_usize,
                    self.cross,
                    along,
                    s.across,
                )
            };
            let edge_weight = 1.0 + f64::from(other_edge.max(s.edge)) * (1.0 / 16.0);
            let weight = row_weight * s.col_act * edge_weight;
            count += 1;
            weight_sum += weight;
            let value = f64::from(p_val);
            sum += value * weight;
            squared += value * value * weight;
            if p_val.abs_diff(s.value) > 10 {
                mismatches += weight;
            }
        }
        if count < self.min_count || weight_sum == 0.0 {
            return None;
        }
        let mean = sum / weight_sum;
        if squared / weight_sum - mean * mean < 9.0 {
            return None;
        }
        Some(mismatches / weight_sum)
    }

    fn score_bounded(
        &self,
        shift: i32,
        max_ratio: f64,
        prev_ub_prefix: &WeightUbPrefix,
        next_ub_prefix: &WeightUbPrefix,
    ) -> ExactOutcome {
        const STRIDE: usize = 128;
        // Conservative margins absorbing f64 summation rounding across all samples.
        const RATIO_EPS: f64 = 1e-9;
        const WEIGHT_ROUNDING_GUARD: f64 = 1.0 + 1e-11;

        let (prev_lo, prev_hi, next_lo, next_hi) = self.sample_ranges(shift);
        let prev_slice = &self.prev_prepared[prev_lo..prev_hi];
        let next_slice = &self.next_prepared[next_lo..next_hi];
        let total_samples = prev_slice.len() + next_slice.len();
        if total_samples < self.min_count {
            return ExactOutcome::Invalid;
        }
        let total_ub = self.weight_upper_bound(shift, prev_ub_prefix, next_ub_prefix);
        if total_ub == 0.0 {
            return ExactOutcome::Invalid;
        }

        let active_rows = self.active_along_first..=self.active_along_last;
        let prune_limit = max_ratio + RATIO_EPS;
        let shift_offset = shift as isize * self.cross as isize;
        let mut mismatches = 0.0;
        let mut weight_sum = 0.0;
        let mut consumed_ub = 0.0;
        let mut sum = 0.0;
        let mut squared = 0.0;
        let mut count = 0usize;
        let mut visited = 0usize;

        let phases = STRIDE.min(prev_slice.len().max(next_slice.len()));
        for phase in 0..phases {
            let mut i = phase;
            while i < prev_slice.len() {
                let s = &prev_slice[i];
                let shifted = (s.along - shift) as usize;
                let target_active = active_rows.contains(&shifted);
                consumed_ub += if target_active {
                    s.max_weight
                } else {
                    s.static_max_weight
                };
                visited += 1;
                if s.is_dyn != 0 || target_active {
                    let n = (s.index as isize - shift_offset) as usize;
                    let n_val = self.next[n];
                    if s.is_dyn != 0 || self.previous[n].abs_diff(n_val) > 3 {
                        let row_weight = s.row_act.min(self.row_activity[shifted]) + self.inv_cross;
                        let other_edge = if s.edge == u8::MAX {
                            u8::MAX
                        } else {
                            edge_at(self.next, self.length_usize, self.cross, shifted, s.across)
                        };
                        let edge_weight = 1.0 + f64::from(s.edge.max(other_edge)) * (1.0 / 16.0);
                        let weight = row_weight * s.col_act * edge_weight;
                        count += 1;
                        weight_sum += weight;
                        let value = f64::from(s.value);
                        sum += value * weight;
                        squared += value * value * weight;
                        if s.value.abs_diff(n_val) > 10 {
                            mismatches += weight;
                        }
                    }
                }
                i += STRIDE;
            }
            let mut j = phase;
            while j < next_slice.len() {
                let s = &next_slice[j];
                let along = (s.along + shift) as usize;
                let target_active = active_rows.contains(&along);
                consumed_ub += if target_active {
                    s.max_weight
                } else {
                    s.static_max_weight
                };
                visited += 1;
                if s.is_dyn != 0 || target_active {
                    let p = (s.index as isize + shift_offset) as usize;
                    let p_val = self.previous[p];
                    if s.is_dyn != 0 || p_val.abs_diff(self.next[p]) > 3 {
                        let row_weight = self.row_activity[along].min(s.row_act) + self.inv_cross;
                        let other_edge = if s.edge == u8::MAX {
                            u8::MAX
                        } else {
                            edge_at(
                                self.previous,
                                self.length_usize,
                                self.cross,
                                along,
                                s.across,
                            )
                        };
                        let edge_weight = 1.0 + f64::from(other_edge.max(s.edge)) * (1.0 / 16.0);
                        let weight = row_weight * s.col_act * edge_weight;
                        count += 1;
                        weight_sum += weight;
                        let value = f64::from(p_val);
                        sum += value * weight;
                        squared += value * value * weight;
                        if p_val.abs_diff(s.value) > 10 {
                            mismatches += weight;
                        }
                    }
                }
                j += STRIDE;
            }
            if count + (total_samples - visited) < self.min_count {
                return ExactOutcome::Invalid;
            }
            let remaining_ub = (total_ub - consumed_ub).max(0.0);
            let upper_total_weight = (weight_sum + remaining_ub) * WEIGHT_ROUNDING_GUARD;
            if mismatches > prune_limit * upper_total_weight {
                return ExactOutcome::Pruned;
            }
        }

        if count < self.min_count || weight_sum == 0.0 {
            return ExactOutcome::Invalid;
        }
        let mean = sum / weight_sum;
        if squared / weight_sum - mean * mean < 9.0 {
            return ExactOutcome::Invalid;
        }
        ExactOutcome::Scored(mismatches / weight_sum)
    }

    fn screen_strips(
        &self,
        plan: &StripPlan,
        row_act_f32: &[f32],
        effective_max_shift: i32,
    ) -> StripScreening {
        let span = (2 * effective_max_shift + 1) as usize;
        let inv_cross_f32 = self.inv_cross as f32;
        let mut lb_mismatches = vec![0.0f32; span];
        let mut lb_weights = vec![0.0f32; span];
        let mut lb_counts = vec![0u16; span];

        if !plan.prev_cols.is_empty() {
            let mut next_cols_rev = vec![0u8; plan.prev_cols.len() * self.length_usize];
            for y in 0..self.length_usize {
                let row = &self.next[y * self.cross..y * self.cross + self.cross];
                let rev_y = self.length_usize - 1 - y;
                for (slot, &(col_x, _)) in plan.prev_cols.iter().enumerate() {
                    next_cols_rev[slot * self.length_usize + rev_y] = row[col_x];
                }
            }
            let mut row_act_rev = row_act_f32.to_vec();
            row_act_rev.reverse();
            for (slot, (_, samples)) in plan.prev_cols.iter().enumerate() {
                let col_rev =
                    &next_cols_rev[slot * self.length_usize..(slot + 1) * self.length_usize];
                for s in samples {
                    let shift_lo = (s.along - (self.length - 1)).max(-effective_max_shift);
                    let shift_hi = s.along.min(effective_max_shift);
                    if shift_lo > shift_hi {
                        continue;
                    }
                    let count = (shift_hi - shift_lo + 1) as usize;
                    let idx_start = (shift_lo + effective_max_shift) as usize;
                    let rev_start = (self.length - 1 - s.along + shift_lo) as usize;
                    let n_slice = &col_rev[rev_start..rev_start + count];
                    let r_slice = &row_act_rev[rev_start..rev_start + count];
                    let mm_slice = &mut lb_mismatches[idx_start..idx_start + count];
                    let wt_slice = &mut lb_weights[idx_start..idx_start + count];
                    let ct_slice = &mut lb_counts[idx_start..idx_start + count];
                    let val = s.value;
                    let s_row = s.row_act;
                    let scale = s.col_edge_w;
                    for i in 0..count {
                        let w = (s_row.min(r_slice[i]) + inv_cross_f32) * scale;
                        wt_slice[i] += w;
                        ct_slice[i] += 1;
                        if val.abs_diff(n_slice[i]) > 10 {
                            mm_slice[i] += w;
                        }
                    }
                }
            }
        }

        if !plan.next_cols.is_empty() {
            let mut prev_cols_buf = vec![0u8; plan.next_cols.len() * self.length_usize];
            for y in 0..self.length_usize {
                let row = &self.previous[y * self.cross..y * self.cross + self.cross];
                for (slot, &(col_x, _)) in plan.next_cols.iter().enumerate() {
                    prev_cols_buf[slot * self.length_usize + y] = row[col_x];
                }
            }
            for (slot, (_, samples)) in plan.next_cols.iter().enumerate() {
                let col_buf =
                    &prev_cols_buf[slot * self.length_usize..(slot + 1) * self.length_usize];
                for s in samples {
                    let shift_lo = (-s.along).max(-effective_max_shift);
                    let shift_hi = (self.length - 1 - s.along).min(effective_max_shift);
                    if shift_lo > shift_hi {
                        continue;
                    }
                    let count = (shift_hi - shift_lo + 1) as usize;
                    let idx_start = (shift_lo + effective_max_shift) as usize;
                    let p_start = (s.along + shift_lo) as usize;
                    let p_slice = &col_buf[p_start..p_start + count];
                    let r_slice = &row_act_f32[p_start..p_start + count];
                    let mm_slice = &mut lb_mismatches[idx_start..idx_start + count];
                    let wt_slice = &mut lb_weights[idx_start..idx_start + count];
                    let ct_slice = &mut lb_counts[idx_start..idx_start + count];
                    let val = s.value;
                    let s_row = s.row_act;
                    let scale = s.col_edge_w;
                    for i in 0..count {
                        let w = (s_row.min(r_slice[i]) + inv_cross_f32) * scale;
                        wt_slice[i] += w;
                        ct_slice[i] += 1;
                        if p_slice[i].abs_diff(val) > 10 {
                            mm_slice[i] += w;
                        }
                    }
                }
            }
        }

        StripScreening {
            lb_mismatches,
            lb_weights,
            lb_counts,
        }
    }
}

struct SearchState {
    max_winner: f64,
    candidates: Vec<(f64, i32)>,
    best: Option<(f64, i32)>,
    near_zero_min_shift: Option<i32>,
    near_zero_max_shift: Option<i32>,
    // Tightest ceiling m where two evaluated shifts > 12 px apart both have ratio <= m.
    // Any winning shift must satisfy ratio < m - 0.005, so shifts > m cannot affect the result.
    ambiguous_pair_ceiling: f64,
}

impl SearchState {
    fn new(stationary: f64, capacity: usize) -> Self {
        Self {
            max_winner: 0.18_f64.min(stationary * 0.85),
            candidates: Vec::with_capacity(capacity),
            best: None,
            near_zero_min_shift: None,
            near_zero_max_shift: None,
            ambiguous_pair_ceiling: f64::INFINITY,
        }
    }

    fn record(&mut self, ratio: f64, shift: i32) {
        if ratio < self.ambiguous_pair_ceiling {
            for &(other_ratio, other_shift) in &self.candidates {
                if other_shift.abs_diff(shift) > 12 {
                    self.ambiguous_pair_ceiling =
                        self.ambiguous_pair_ceiling.min(ratio.max(other_ratio));
                }
            }
        }
        self.candidates.push((ratio, shift));
        let is_better = self.best.is_none_or(|(best_ratio, best_shift)| {
            ratio
                .total_cmp(&best_ratio)
                .then_with(|| shift.abs().cmp(&best_shift.abs()))
                .is_lt()
        });
        if is_better {
            self.best = Some((ratio, shift));
        }
        if ratio <= 0.005 {
            self.near_zero_min_shift = Some(
                self.near_zero_min_shift
                    .map_or(shift, |min_s| min_s.min(shift)),
            );
            self.near_zero_max_shift = Some(
                self.near_zero_max_shift
                    .map_or(shift, |max_s| max_s.max(shift)),
            );
        }
    }

    fn is_proven_ambiguous(&self) -> bool {
        matches!(
            (self.near_zero_min_shift, self.near_zero_max_shift),
            (Some(lo), Some(hi)) if hi.abs_diff(lo) > 12
        )
    }

    fn active_bound(&self) -> f64 {
        let best_limit = self
            .best
            .map_or(self.max_winner, |(r, _)| r.min(self.max_winner));
        (best_limit + 0.005).min(self.ambiguous_pair_ceiling)
    }
}

fn build_row_starts<T>(samples: &[T], length: usize, along_of: impl Fn(&T) -> usize) -> Vec<usize> {
    let mut starts = vec![0usize; length + 1];
    for sample in samples {
        starts[along_of(sample) + 1] += 1;
    }
    for y in 0..length {
        starts[y + 1] += starts[y];
    }
    starts
}

fn thin_column_samples(samples: &mut Vec<StripSample>, cap: usize) {
    if samples.len() <= cap {
        return;
    }
    let len = samples.len();
    let mut kept = Vec::with_capacity(cap);
    for slot in 0..cap {
        let start = slot * len / cap;
        let end = ((slot + 1) * len / cap).max(start + 1);
        let best = samples[start..end]
            .iter()
            .copied()
            .max_by(|a, b| a.col_edge_w.total_cmp(&b.col_edge_w))
            .expect("non-empty sample slice");
        kept.push(best);
    }
    *samples = kept;
}

fn select_strip_samples(
    prev_prepared: &[PreparedSample],
    next_prepared: &[PreparedSample],
    col_rank: &[usize],
    active_cols: usize,
    inv_cross_f32: f32,
    cross: usize,
) -> StripPlan {
    const MAX_COLS: usize = 96;
    const MAX_SAMPLES: usize = 1536;

    if active_cols == 0 || cross == 0 {
        return StripPlan {
            prev_cols: Vec::new(),
            next_cols: Vec::new(),
            total_samples: 0,
        };
    }

    let mut col_score = vec![0.0f32; cross];
    for s in prev_prepared.iter().chain(next_prepared) {
        if s.is_dyn != 0 {
            let edge_w = 1.0 + f32::from(s.edge) * (1.0 / 16.0);
            col_score[s.across] += (s.row_act as f32 + inv_cross_f32) * (s.col_act as f32) * edge_w;
        }
    }

    let bins = active_cols.clamp(1, 32);
    let per_bin = (MAX_COLS / bins).max(1);
    let mut bin_cols: Vec<Vec<(f32, usize)>> = vec![Vec::new(); bins];
    for (x, &score) in col_score.iter().enumerate() {
        if score > 0.0 {
            let bin = (col_rank[x] * bins / active_cols).min(bins - 1);
            bin_cols[bin].push((score, x));
        }
    }

    let mut col_slot = vec![usize::MAX; cross];
    let mut selected_xs = Vec::with_capacity(MAX_COLS);
    for cols in &mut bin_cols {
        cols.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        for &(_, x) in cols.iter().take(per_bin) {
            selected_xs.push(x);
        }
    }
    selected_xs.sort_unstable();
    for (slot, &x) in selected_xs.iter().enumerate() {
        col_slot[x] = slot;
    }

    let mut prev_buckets: Vec<Vec<StripSample>> = vec![Vec::new(); selected_xs.len()];
    for s in prev_prepared {
        if s.is_dyn != 0 {
            let slot = col_slot[s.across];
            if slot != usize::MAX {
                let edge_w = 1.0 + f32::from(s.edge) * (1.0 / 16.0);
                prev_buckets[slot].push(StripSample {
                    along: s.along,
                    value: s.value,
                    row_act: s.row_act as f32,
                    col_edge_w: s.col_act as f32 * edge_w,
                });
            }
        }
    }
    let mut next_buckets: Vec<Vec<StripSample>> = vec![Vec::new(); selected_xs.len()];
    for s in next_prepared {
        if s.is_dyn != 0 {
            let slot = col_slot[s.across];
            if slot != usize::MAX {
                let edge_w = 1.0 + f32::from(s.edge) * (1.0 / 16.0);
                next_buckets[slot].push(StripSample {
                    along: s.along,
                    value: s.value,
                    row_act: s.row_act as f32,
                    col_edge_w: s.col_act as f32 * edge_w,
                });
            }
        }
    }

    let mut prev_cols: Vec<(usize, Vec<StripSample>)> = selected_xs
        .iter()
        .copied()
        .zip(prev_buckets)
        .filter(|(_, samples)| !samples.is_empty())
        .collect();
    let mut next_cols: Vec<(usize, Vec<StripSample>)> = selected_xs
        .iter()
        .copied()
        .zip(next_buckets)
        .filter(|(_, samples)| !samples.is_empty())
        .collect();

    let total_raw: usize = prev_cols
        .iter()
        .chain(&next_cols)
        .map(|(_, s)| s.len())
        .sum();
    if total_raw > MAX_SAMPLES {
        let active_col_groups = (prev_cols.len() + next_cols.len()).max(1);
        let cap_per_col = (MAX_SAMPLES / active_col_groups).max(4);
        for (_, samples) in prev_cols.iter_mut().chain(&mut next_cols) {
            thin_column_samples(samples, cap_per_col);
        }
    }
    let total_samples: usize = prev_cols
        .iter()
        .chain(&next_cols)
        .map(|(_, s)| s.len())
        .sum();
    StripPlan {
        prev_cols,
        next_cols,
        total_samples,
    }
}

fn make_motion(shift: i32, first: usize, last: usize, cross: usize, length: i32) -> Result<Motion> {
    // For jumps over half a viewport, fixed chrome can occupy virtually the
    // entire overlap. Require one of the 32 sampling bands of moving content.
    let active = last / cross + 1 - first / cross;
    let travel = shift.unsigned_abs() as usize;
    ensure!(
        travel <= length as usize / 2 || active.saturating_sub(travel) >= active.div_ceil(32),
        "too little moving content overlaps; use a smaller scroll step"
    );
    // Split halfway through the moving overlap, excluding fixed headers and footers.
    let center = (first / cross + last / cross + 1) as i64;
    let seam = ((center - i64::from(shift)) / 2)
        .clamp(i64::from((-shift).max(0)), i64::from(length - shift.max(0)));
    Ok(Motion {
        shift,
        seam: seam as u32,
    })
}

fn finalize_motion(
    mut candidates: Vec<(f64, i32)>,
    stationary: f64,
    first: usize,
    last: usize,
    cross: usize,
    length: i32,
) -> Result<Motion> {
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.abs().cmp(&b.1.abs())));
    let Some(&(ratio, shift)) = candidates.first() else {
        bail!("scroll overlap has insufficient texture");
    };
    ensure!(
        ratio <= 0.18 && ratio < stationary * 0.85,
        "no reliable scrolling overlap; use a smaller scroll step"
    );
    if let Some(&(runner_up, _)) = candidates
        .iter()
        .find(|(_, other)| (other - shift).abs() > 6)
    {
        ensure!(
            runner_up > ratio + 0.005,
            "ambiguous repeated scroll content"
        );
    }
    make_motion(shift, first, last, cross, length)
}

struct Motion {
    shift: i32,
    // Split in the next viewport, inside the overlapping moving content.
    seam: u32,
}

fn motion_counts(
    previous: &[u8],
    next: &[u8],
    length_usize: usize,
    cross: usize,
) -> (Vec<u32>, Vec<u32>) {
    let mut row_counts = vec![0u32; length_usize];
    let mut col_counts = vec![0u32; cross];
    let mut col_chunk = vec![0u8; cross];
    for block_start in (0..length_usize).step_by(255) {
        let block_end = (block_start + 255).min(length_usize);
        col_chunk.fill(0);
        for (along, row_count) in row_counts[block_start..block_end].iter_mut().enumerate() {
            let row_start = (block_start + along) * cross;
            let prev_row = &previous[row_start..row_start + cross];
            let next_row = &next[row_start..row_start + cross];
            let mut row_sum = 0u32;
            for ((p_chunk, n_chunk), c_chunk) in prev_row
                .chunks(64)
                .zip(next_row.chunks(64))
                .zip(col_chunk.chunks_mut(64))
            {
                let mut chunk_sum = 0u8;
                for ((&p, &n), c) in p_chunk.iter().zip(n_chunk).zip(c_chunk) {
                    let changed = u8::from(p.abs_diff(n) > 3);
                    *c += changed;
                    chunk_sum += changed;
                }
                row_sum += u32::from(chunk_sum);
            }
            *row_count = row_sum;
        }
        for (total, &partial) in col_counts.iter_mut().zip(&col_chunk) {
            *total += u32::from(partial);
        }
    }
    (row_counts, col_counts)
}

fn match_frames(
    previous: &mut GrayFrame,
    next: &mut GrayFrame,
    axis: Axis,
    hint_shift: Option<i32>,
) -> Result<Motion> {
    let (length, cross) = match axis {
        Axis::Vertical => (previous.height, previous.width),
        Axis::Horizontal => (previous.width, previous.height),
    };
    let length = i32::try_from(length)?;
    let length_usize = length as usize;
    let cross = cross as usize;
    let Some((first, last)) = find_diff_bounds(&previous.pixels, &next.pixels) else {
        return Ok(Motion { shift: 0, seam: 0 });
    };
    // Overlap the two independent full-frame passes for large viewports. Both
    // borrow the same pixels and finish here, before either frame can change.
    let (row_counts, col_counts) = if next.pixels.len() >= 2_000_000
        && next.features.is_none()
        && std::thread::available_parallelism().is_ok_and(|n| n.get() > 1)
    {
        std::thread::scope(|scope| {
            let features =
                scope.spawn(|| compute_samples_and_edges(&next.pixels, length_usize, cross));
            previous.ensure_features(length_usize, cross);
            let counts = motion_counts(&previous.pixels, &next.pixels, length_usize, cross);
            next.features = Some(features.join().expect("scroll feature worker"));
            counts
        })
    } else {
        previous.ensure_features(length_usize, cross);
        next.ensure_features(length_usize, cross);
        motion_counts(&previous.pixels, &next.pixels, length_usize, cross)
    };
    let previous_features = previous.features.as_ref().expect("previous features");
    let next_features = next.features.as_ref().expect("next features");
    let previous_samples = &previous_features.samples;
    let next_samples = &next_features.samples;
    let previous_sample_edges = &previous_features.sample_edges;
    let next_sample_edges = &next_features.sample_edges;
    let previous_col_max_edge = &previous_features.col_max_edge;
    let next_col_max_edge = &next_features.col_max_edge;
    let previous = &previous.pixels;
    let next = &next.pixels;

    let inv_cross = 1.0 / cross as f64;
    let inv_length = 1.0 / f64::from(length);
    let row_activity: Vec<f64> = row_counts
        .iter()
        .map(|&c| f64::from(c) * inv_cross)
        .collect();
    let column_activity: Vec<f64> = col_counts
        .iter()
        .map(|&c| f64::from(c) * inv_length)
        .collect();

    let mut active_along_first = length_usize;
    let mut active_along_last = 0usize;
    for (y, &count) in row_counts.iter().enumerate() {
        if count > 0 {
            if active_along_first == length_usize {
                active_along_first = y;
            }
            active_along_last = y;
        }
    }

    let mut col_rank = vec![0usize; cross];
    let mut active_cols = 0usize;
    for (x, &count) in col_counts.iter().enumerate() {
        col_rank[x] = active_cols;
        if count > 0 {
            active_cols += 1;
        }
    }
    let max_col_rank = active_cols.saturating_sub(1);
    for rank in &mut col_rank {
        *rank = (*rank).min(max_col_rank);
    }

    let mut prev_prepared = build_prepared(
        previous_samples,
        previous_sample_edges,
        previous,
        next,
        &row_activity,
        &column_activity,
        cross,
    );
    let mut next_prepared = build_prepared(
        next_samples,
        next_sample_edges,
        next,
        previous,
        &row_activity,
        &column_activity,
        cross,
    );
    let prev_row_starts = build_row_starts(&prev_prepared, length_usize, |s| s.along as usize);
    let next_row_starts = build_row_starts(&next_prepared, length_usize, |s| s.along as usize);

    let minimum = (length / 5).max(8).min(length);
    let max_shift = length - minimum;
    let max_active_shift = (active_along_last as i32)
        .max(length - 1 - active_along_first as i32)
        .max(0);
    let effective_max_shift = max_shift.min(max_active_shift);
    let span = (2 * effective_max_shift + 1) as usize;
    let min_count = (previous.len() / 4).clamp(4, 32);

    let total_prepared = prev_prepared.len() + next_prepared.len();
    if span <= 160 || total_prepared.saturating_mul(span) <= 600_000 {
        let scorer = ExactScorer {
            previous,
            next,
            row_activity: &row_activity,
            prev_prepared: &prev_prepared,
            next_prepared: &next_prepared,
            prev_row_starts: &prev_row_starts,
            next_row_starts: &next_row_starts,
            inv_cross,
            length,
            length_usize,
            cross,
            min_count,
            active_along_first,
            active_along_last,
        };
        let mut stationary = 1.0;
        let mut candidates = Vec::with_capacity(span);
        for shift in -effective_max_shift..=effective_max_shift {
            if let Some(ratio) = scorer.score_unbounded(shift) {
                if shift == 0 {
                    stationary = ratio;
                }
                candidates.push((ratio, shift));
            }
        }
        return finalize_motion(candidates, stationary, first, last, cross, length);
    }

    let prev_ub_prefix =
        populate_weight_ub_prefix(&mut prev_prepared, inv_cross, next_col_max_edge);
    let next_ub_prefix =
        populate_weight_ub_prefix(&mut next_prepared, inv_cross, previous_col_max_edge);
    let scorer = ExactScorer {
        previous,
        next,
        row_activity: &row_activity,
        prev_prepared: &prev_prepared,
        next_prepared: &next_prepared,
        prev_row_starts: &prev_row_starts,
        next_row_starts: &next_row_starts,
        inv_cross,
        length,
        length_usize,
        cross,
        min_count,
        active_along_first,
        active_along_last,
    };

    // Always evaluate shift 0 first so stationary establishes the global acceptance ceiling.
    let mut evaluated = vec![false; span];
    let zero_idx = effective_max_shift as usize;
    evaluated[zero_idx] = true;
    let zero_res = scorer.score_unbounded(0);
    let stationary = zero_res.unwrap_or(1.0);
    if stationary == 0.0 {
        bail!("no reliable scrolling overlap; use a smaller scroll step");
    }

    const PROMOTION_BUDGET: usize = 160;
    let mut state = SearchState::new(stationary, PROMOTION_BUDGET);
    if let Some(ratio) = zero_res {
        state.record(ratio, 0);
    }

    // Probe the prior scroll step (and its exact reversal) first to tighten the
    // exact pruning bound immediately during steady manual or automatic scrolling.
    if let Some(hint) = hint_shift {
        for candidate in [hint, -hint] {
            if candidate != 0 && (-effective_max_shift..=effective_max_shift).contains(&candidate) {
                let idx = (candidate + effective_max_shift) as usize;
                if !evaluated[idx] {
                    evaluated[idx] = true;
                    if let ExactOutcome::Scored(ratio) = scorer.score_bounded(
                        candidate,
                        state.active_bound(),
                        &prev_ub_prefix,
                        &next_ub_prefix,
                    ) {
                        state.record(ratio, candidate);
                        if state.is_proven_ambiguous() {
                            bail!("ambiguous repeated scroll content");
                        }
                    }
                }
            }
        }
    }

    // Stage 1: Cache-linear column-strip lower-bound screening on dynamic samples.
    // Every selected sample is a distinct dynamic subset of exact samples with weight <= exact,
    // so lb_mismatches * 0.999 is a strict mathematical lower bound on exact mismatches.
    let row_act_f32: Vec<f32> = row_activity.iter().map(|&v| v as f32).collect();
    let plan = select_strip_samples(
        &prev_prepared,
        &next_prepared,
        &col_rank,
        active_cols,
        inv_cross as f32,
        cross,
    );
    if plan.total_samples < 64 {
        for shift in -effective_max_shift..=effective_max_shift {
            let idx = (shift + effective_max_shift) as usize;
            if !evaluated[idx] {
                evaluated[idx] = true;
                if let ExactOutcome::Scored(ratio) = scorer.score_bounded(
                    shift,
                    state.active_bound(),
                    &prev_ub_prefix,
                    &next_ub_prefix,
                ) {
                    state.record(ratio, shift);
                    if state.is_proven_ambiguous() {
                        bail!("ambiguous repeated scroll content");
                    }
                }
            }
        }
        return finalize_motion(state.candidates, stationary, first, last, cross, length);
    }

    let screening = scorer.screen_strips(&plan, &row_act_f32, effective_max_shift);
    let initial_bound = state.active_bound();
    let mut survivors: Vec<(f32, i32)> = Vec::with_capacity(256);
    let mut remaining_low_count = 0usize;
    for shift in -effective_max_shift..=effective_max_shift {
        let idx = (shift + effective_max_shift) as usize;
        if evaluated[idx] {
            continue;
        }
        let total_ub = scorer.weight_upper_bound(shift, &prev_ub_prefix, &next_ub_prefix);
        if total_ub == 0.0 {
            evaluated[idx] = true;
            continue;
        }
        let lb_mm = f64::from(screening.lb_mismatches[idx]) * 0.999;
        if lb_mm > (initial_bound + 1e-9) * total_ub {
            evaluated[idx] = true;
            continue;
        }
        let w = screening.lb_weights[idx];
        let est_ratio = if w > 0.0 {
            screening.lb_mismatches[idx] / w
        } else {
            0.0
        };
        if screening.lb_counts[idx] < 48 {
            remaining_low_count += 1;
        }
        survivors.push((est_ratio, shift));
    }
    survivors.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.abs().cmp(&b.1.abs())));

    // Stage 2: Verify surviving shifts in best-estimated-ratio order. Once the true
    // peak tightens state.active_bound(), almost all remaining shifts prune in O(1).
    // A few high-contrast moving columns can skew the estimate. Retain the
    // full promotion budget and the old 0.25 near-match guard before rejecting
    // a large jump. Exact lower bounds may still discard impossible candidates.
    for (rank, (est_ratio, shift)) in survivors.into_iter().enumerate() {
        let no_close_match = state.best.is_none_or(|(r, _)| r > 0.25);
        if rank >= PROMOTION_BUDGET
            && remaining_low_count == 0
            && est_ratio >= 0.45
            && no_close_match
        {
            bail!("no reliable scrolling overlap; use a smaller scroll step");
        }
        let idx = (shift + effective_max_shift) as usize;
        if screening.lb_counts[idx] < 48 {
            remaining_low_count -= 1;
        }
        let bound = if rank < PROMOTION_BUDGET && no_close_match {
            0.25
        } else {
            state.active_bound()
        };
        let total_ub = scorer.weight_upper_bound(shift, &prev_ub_prefix, &next_ub_prefix);
        let lb_mm = f64::from(screening.lb_mismatches[idx]) * 0.999;
        if lb_mm > (bound + 1e-9) * total_ub {
            continue;
        }
        if let ExactOutcome::Scored(ratio) =
            scorer.score_bounded(shift, bound, &prev_ub_prefix, &next_ub_prefix)
        {
            state.record(ratio, shift);
            if state.is_proven_ambiguous() {
                bail!("ambiguous repeated scroll content");
            }
        }
    }
    finalize_motion(state.candidates, stationary, first, last, cross, length)
}

#[derive(Clone, Debug)]
pub struct AutoScrollOptions {
    pub region: Rect,
    pub target: Point,
    pub axis: Axis,
    pub channel: ScrollChannel,
    /// Signed wheel notches: negative moves down, positive moves right.
    pub steps: i16,
    pub settle: Duration,
    pub max_frames: usize,
    pub auto_crop_on_scroll_back: bool,
}

/// Start in automatic mode. Switching to manual keeps capturing until a terminal action.
#[cfg(windows)]
pub fn capture_automatically(
    options: &AutoScrollOptions,
    cancel: &AtomicBool,
    preview: impl FnMut(&CapturedImage, StitchUpdate),
) -> Result<LongShotOutcome> {
    capture_session(options, cancel, preview, ScrollMode::Automatic)
}

/// Observe the desktop without injecting input or changing focus. Only an explicit
/// switch to automatic mode needs a scroll target.
#[cfg(windows)]
pub fn capture_interactively(
    options: &AutoScrollOptions,
    cancel: &AtomicBool,
    preview: impl FnMut(&CapturedImage, StitchUpdate),
) -> Result<LongShotOutcome> {
    capture_session(options, cancel, preview, ScrollMode::Manual)
}

#[cfg(windows)]
fn capture_session(
    options: &AutoScrollOptions,
    cancel: &AtomicBool,
    preview: impl FnMut(&CapturedImage, StitchUpdate),
    mode: ScrollMode,
) -> Result<LongShotOutcome> {
    let mut stats = diagnostics::Session::new();
    stats.begin(options, mode);
    let result = run_session(options, cancel, preview, mode, &mut stats);
    stats.finish(&result);
    result
}

#[cfg(windows)]
fn run_session(
    options: &AutoScrollOptions,
    cancel: &AtomicBool,
    mut preview: impl FnMut(&CapturedImage, StitchUpdate),
    mode: ScrollMode,
    stats: &mut diagnostics::Session,
) -> Result<LongShotOutcome> {
    use crate::capture_overlay::CaptureStream;
    use std::sync::mpsc::{self, RecvTimeoutError};

    const FPS: u32 = 16;
    const POLL: Duration = Duration::from_millis(10);
    ensure!(
        options.max_frames > 0 && options.steps != 0,
        "invalid automatic scroll limits"
    );
    options.region.validate()?;
    let mut shortcuts = ShortcutLatch::new(HudKeys::read());
    let stream =
        CaptureStream::start_for_longshot(options.region, FPS).context("longshot.start_stream")?;
    stats.mark("stream");
    let read_frame = || -> Result<_> {
        if let Some(error) = stream.take_error() {
            bail!("{error}");
        }
        Ok(stream.latest_timed())
    };
    let startup = Instant::now();
    let (mut last_time, first) = loop {
        if let Some(first) = read_frame().context("longshot.read_first_frame")? {
            break first;
        }
        ensure!(
            startup.elapsed() < Duration::from_secs(10),
            "long screenshot first frame timed out"
        );
        thread::sleep(POLL);
    };
    if cancel.load(Ordering::Acquire) {
        return Ok(LongShotOutcome {
            image: first,
            action: LongShotAction::Cancel,
        });
    }
    stats.mark("first_frame");
    let mut shot = LongShot::new(first, options.axis, options.auto_crop_on_scroll_back)
        .context("longshot.prepare_frame")?;
    stats.mark("prepare_frame");
    let mut hud =
        LongShotHud::new_with_axis(options.region, shot.image(), options.axis, mode, stats)
            .context("longshot.hud")?;
    stats.mark("toolbar");
    let started = Instant::now();
    // Allow for buffered GPU readback before judging an injected wheel step.
    let interval = options
        .settle
        .max(Duration::from_secs_f64(5. / f64::from(FPS)));
    let mut target = None;
    let mut wheel_due = None;
    let mut finish = FinishSettle::default();
    thread::scope(|scope| {
        // One outstanding request. The stream retains only the latest frame while
        // matching, and the assembled image moves between threads without copying.
        let (submit, jobs) = mpsc::sync_channel::<(LongShot, CapturedImage)>(1);
        let (done, results) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("orbment-long-shot".into())
            .spawn_scoped(scope, move || {
                while let Ok((mut shot, frame)) = jobs.recv() {
                    let matching = Instant::now();
                    let update = if cancel.load(Ordering::Acquire) {
                        Ok(StitchUpdate::Unchanged)
                    } else {
                        shot.push(frame)
                    };
                    if done.send((shot, update, matching.elapsed())).is_err() {
                        break;
                    }
                }
            })?;
        loop {
            let elapsed = started.elapsed();
            hud.pump(&mut shortcuts, elapsed, cancel)
                .context("longshot.toolbar_input")?;
            let (current_mode, requested) = {
                let state = hud.state.borrow();
                (state.controls.mode, state.controls.action)
            };
            if let FinishDecision::Finish(action) =
                finish.decide(elapsed, current_mode, cancel, requested)
            {
                return Ok(LongShotOutcome {
                    image: shot.into_image(),
                    action,
                });
            }
            let automatic = current_mode == ScrollMode::Automatic;
            if !automatic {
                wheel_due = None;
            } else if let Some(due) = wheel_due {
                if Instant::now() < due {
                    thread::sleep(POLL);
                    continue;
                }
            } else {
                if shortcuts.previous.blocks_scroll() {
                    thread::sleep(POLL);
                    continue;
                }
                let window = match target {
                    Some(window) => window,
                    None => {
                        let window = ScrollTarget::resolve(options.target)?;
                        if options.channel == ScrollChannel::Input {
                            unsafe {
                                let _ = SetForegroundWindow(window.root);
                            }
                        }
                        target = Some(window);
                        window
                    }
                };
                scroll_window(
                    options.target,
                    window,
                    options.axis,
                    options.steps,
                    options.channel,
                )?;
                wheel_due = Some(Instant::now() + interval);
                continue;
            }
            let Some((time, frame)) = read_frame().context("longshot.read_frame")? else {
                thread::sleep(POLL);
                continue;
            };
            let (update, observation) = if time == last_time {
                // A cached WGC frame still counts as one stationary wheel step.
                if !automatic {
                    thread::sleep(POLL);
                    continue;
                }
                (StitchUpdate::Unchanged, FrameObservation::IdleTick)
            } else {
                last_time = time;
                submit
                    .send((shot, frame))
                    .map_err(|_| anyhow::anyhow!("long screenshot worker stopped"))?;
                let (returned, update, match_time) = loop {
                    match results.recv_timeout(POLL) {
                        Ok(result) => break result,
                        Err(RecvTimeoutError::Timeout) => {
                            let elapsed = started.elapsed();
                            hud.pump(&mut shortcuts, elapsed, cancel)
                                .context("longshot.toolbar_input")?;
                            let (current_mode, requested) = {
                                let state = hud.state.borrow();
                                (state.controls.mode, state.controls.action)
                            };
                            let _ = finish.decide(elapsed, current_mode, cancel, requested);
                        }
                        Err(RecvTimeoutError::Disconnected) => {
                            bail!("long screenshot worker stopped")
                        }
                    }
                };
                shot = returned;
                stats.matched(
                    match_time,
                    matches!(update, Ok(StitchUpdate::Advanced { .. })),
                );
                let update = update.context("longshot.stitch");
                let (current_mode, requested) = {
                    let state = hud.state.borrow();
                    (state.controls.mode, state.controls.action)
                };
                match finish.decide(started.elapsed(), current_mode, cancel, requested) {
                    FinishDecision::Finish(LongShotAction::Cancel) => {
                        return Ok(LongShotOutcome {
                            image: shot.into_image(),
                            action: LongShotAction::Cancel,
                        });
                    }
                    FinishDecision::Finish(action) => {
                        let update = update?;
                        if automatic || update != StitchUpdate::Unchanged {
                            preview(shot.image(), update);
                        }
                        return Ok(LongShotOutcome {
                            image: shot.into_image(),
                            action,
                        });
                    }
                    FinishDecision::Continue | FinishDecision::Settle => {
                        (update?, shot.last_observation())
                    }
                }
            };
            wheel_due = None;
            if automatic || update != StitchUpdate::Unchanged {
                preview(shot.image(), update);
            }
            let viewport = shot.viewport_position();
            let (segments, status, redraw_preview) = {
                let mut state = hud.state.borrow_mut();
                let mode_before = state.controls.mode;
                let status_before = state.controls.status;
                let viewport_before = state.controls.viewport;
                state.controls.captured_with(
                    shot.image(),
                    update,
                    observation,
                    viewport,
                    automatic && mode_before == ScrollMode::Automatic,
                    options.max_frames,
                );
                let mode_changed = mode_before != state.controls.mode;
                let status_changed = status_before != state.controls.status;
                let viewport_changed = viewport_before != state.controls.viewport;
                state.dirty |= update != StitchUpdate::Unchanged || mode_changed || status_changed;
                let redraw_preview =
                    update != StitchUpdate::Unchanged || status_changed || viewport_changed;
                (
                    state.controls.segments,
                    state.controls.status,
                    redraw_preview,
                )
            };
            if redraw_preview {
                hud.preview
                    .draw(
                        shot.image(),
                        shot.image_revision,
                        segments,
                        viewport,
                        status,
                    )
                    .context("longshot.draw_preview")?;
            }
            hud.draw().context("longshot.draw_toolbar")?;
        }
    })
}

#[cfg(windows)]
pub fn scroll(target: Point, axis: Axis, steps: i16, channel: ScrollChannel) -> Result<()> {
    let window = ScrollTarget::resolve(target)?;
    if channel == ScrollChannel::Input {
        unsafe {
            let _ = SetForegroundWindow(window.root);
        }
    }
    scroll_window(target, window, axis, steps, channel)
}

#[cfg(test)]
fn capture_frames(
    options: &AutoScrollOptions,
    cancel: &AtomicBool,
    first: CapturedImage,
    mut preview: impl FnMut(&CapturedImage, StitchUpdate),
    mut next_frame: impl FnMut() -> Result<Option<CapturedImage>>,
) -> Result<CapturedImage> {
    let mut shot = LongShot::new(first, options.axis, options.auto_crop_on_scroll_back)?;
    let mut unchanged = 0;
    for _ in 0..options.max_frames {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let Some(frame) = next_frame()? else {
            break;
        };
        let update = shot.push(frame)?;
        preview(shot.image(), update);
        unchanged = if update == StitchUpdate::Unchanged {
            unchanged + 1
        } else {
            0
        };
        if unchanged == 2 {
            break;
        }
    }
    Ok(shot.into_image())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HudCommand {
    TogglePause,
    Finish(LongShotAction),
}

#[derive(Clone, Copy, Default)]
struct HudKeys {
    escape: bool,
    left_button: bool,
    right_button: bool,
    enter: bool,
    f2: bool,
    space: bool,
    s: bool,
    control: bool,
    shift: bool,
    alt: bool,
    meta: bool,
}

impl HudKeys {
    fn blocks_scroll(self) -> bool {
        self.control
            || self.shift
            || self.alt
            || self.meta
            || self.space
            || self.enter
            || self.escape
            || self.f2
            || self.s
            || self.left_button
            || self.right_button
    }

    #[cfg(windows)]
    fn read() -> Self {
        let down = |key: VIRTUAL_KEY| unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 };
        Self {
            escape: down(VK_ESCAPE),
            left_button: down(VK_LBUTTON),
            right_button: down(VK_RBUTTON),
            enter: down(VK_RETURN),
            f2: down(VK_F2),
            space: down(VK_SPACE),
            s: down(VK_S),
            control: down(VK_CONTROL),
            shift: down(VK_SHIFT),
            alt: down(VK_MENU),
            meta: down(VK_LWIN) || down(VK_RWIN),
        }
    }
}

const SHORTCUT_GRACE: Duration = Duration::from_millis(200);
const MANUAL_FINISH_SETTLE: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HudHotkey {
    Escape,
    Enter,
    Space,
    CtrlS,
    F2,
}

const HUD_HOTKEYS: [HudHotkey; 5] = [
    HudHotkey::Escape,
    HudHotkey::Enter,
    HudHotkey::Space,
    HudHotkey::CtrlS,
    HudHotkey::F2,
];

impl HudHotkey {
    fn id(self) -> i32 {
        match self {
            Self::Escape => 1,
            Self::Enter => 2,
            Self::Space => 3,
            Self::CtrlS => 4,
            Self::F2 => 5,
        }
    }

    fn from_id(id: usize) -> Option<Self> {
        match id {
            1 => Some(Self::Escape),
            2 => Some(Self::Enter),
            3 => Some(Self::Space),
            4 => Some(Self::CtrlS),
            5 => Some(Self::F2),
            _ => None,
        }
    }

    fn command(self) -> HudCommand {
        match self {
            Self::Escape => HudCommand::Finish(LongShotAction::Cancel),
            Self::Enter | Self::CtrlS => HudCommand::Finish(LongShotAction::Save),
            Self::Space => HudCommand::TogglePause,
            Self::F2 => HudCommand::Finish(LongShotAction::Pin),
        }
    }

    #[cfg(windows)]
    fn spec(self) -> (HOT_KEY_MODIFIERS, VIRTUAL_KEY) {
        match self {
            Self::Escape => (MOD_NOREPEAT, VK_ESCAPE),
            Self::Enter => (MOD_NOREPEAT, VK_RETURN),
            Self::Space => (MOD_NOREPEAT, VK_SPACE),
            Self::CtrlS => (MOD_CONTROL | MOD_NOREPEAT, VK_S),
            Self::F2 => (MOD_NOREPEAT, VK_F2),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RegisteredHotkeys {
    escape: bool,
    enter: bool,
    space: bool,
    ctrl_s: bool,
    f2: bool,
}

impl RegisteredHotkeys {
    fn contains(self, hotkey: HudHotkey) -> bool {
        match hotkey {
            HudHotkey::Escape => self.escape,
            HudHotkey::Enter => self.enter,
            HudHotkey::Space => self.space,
            HudHotkey::CtrlS => self.ctrl_s,
            HudHotkey::F2 => self.f2,
        }
    }

    fn set(&mut self, hotkey: HudHotkey) {
        match hotkey {
            HudHotkey::Escape => self.escape = true,
            HudHotkey::Enter => self.enter = true,
            HudHotkey::Space => self.space = true,
            HudHotkey::CtrlS => self.ctrl_s = true,
            HudHotkey::F2 => self.f2 = true,
        }
    }
}

#[cfg(windows)]
struct HudHotkeys {
    hwnd: HWND,
    registered: RegisteredHotkeys,
}

#[cfg(windows)]
impl HudHotkeys {
    fn register(hwnd: HWND) -> Self {
        let mut registered = RegisteredHotkeys::default();
        for hotkey in HUD_HOTKEYS {
            let (modifiers, vk) = hotkey.spec();
            if unsafe { RegisterHotKey(Some(hwnd), hotkey.id(), modifiers, u32::from(vk.0)) }
                .is_ok()
            {
                registered.set(hotkey);
            }
        }
        Self { hwnd, registered }
    }
}

#[cfg(windows)]
impl Drop for HudHotkeys {
    fn drop(&mut self) {
        for hotkey in HUD_HOTKEYS {
            if self.registered.contains(hotkey) {
                unsafe {
                    let _ = UnregisterHotKey(Some(self.hwnd), hotkey.id());
                }
            }
        }
    }
}

struct ShortcutLatch {
    previous: HudKeys,
}

impl ShortcutLatch {
    fn new(previous: HudKeys) -> Self {
        Self { previous }
    }

    #[cfg(test)]
    fn poll(&mut self, elapsed: Duration, keys: HudKeys) -> Option<HudCommand> {
        self.poll_with(elapsed, keys, RegisteredHotkeys::default())
    }

    fn hotkey(
        &self,
        elapsed: Duration,
        hotkey: HudHotkey,
        registered: RegisteredHotkeys,
    ) -> Option<HudCommand> {
        (elapsed >= SHORTCUT_GRACE && registered.contains(hotkey)).then(|| hotkey.command())
    }

    fn poll_with(
        &mut self,
        elapsed: Duration,
        keys: HudKeys,
        registered: RegisteredHotkeys,
    ) -> Option<HudCommand> {
        let previous = std::mem::replace(&mut self.previous, keys);
        if elapsed < SHORTCUT_GRACE {
            return None;
        }
        if !registered.escape && keys.escape && !previous.escape {
            return Some(HudCommand::Finish(LongShotAction::Cancel));
        }
        if keys.right_button && !previous.right_button {
            return Some(HudCommand::Finish(LongShotAction::Copy));
        }
        if keys.shift || keys.alt || keys.meta {
            return None;
        }
        if keys.control {
            return (!registered.ctrl_s && keys.s && !previous.s)
                .then_some(HudCommand::Finish(LongShotAction::Save));
        }
        if !registered.f2 && keys.f2 && !previous.f2 {
            Some(HudCommand::Finish(LongShotAction::Pin))
        } else if !registered.enter && keys.enter && !previous.enter {
            Some(HudCommand::Finish(LongShotAction::Save))
        } else if !registered.space && keys.space && !previous.space {
            Some(HudCommand::TogglePause)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FinishDecision {
    Continue,
    Settle,
    Finish(LongShotAction),
}

#[derive(Clone, Copy, Debug, Default)]
struct FinishSettle {
    started: Option<Duration>,
}

impl FinishSettle {
    fn decide(
        &mut self,
        now: Duration,
        mode: ScrollMode,
        cancel: &AtomicBool,
        requested: Option<LongShotAction>,
    ) -> FinishDecision {
        let Some(action) = terminal_action(cancel, requested) else {
            return FinishDecision::Continue;
        };
        if action == LongShotAction::Cancel {
            return FinishDecision::Finish(LongShotAction::Cancel);
        }
        if mode == ScrollMode::Automatic && self.started.is_none() {
            return FinishDecision::Finish(action);
        }
        let since = *self.started.get_or_insert(now);
        if now.saturating_sub(since) >= MANUAL_FINISH_SETTLE {
            FinishDecision::Finish(action)
        } else {
            FinishDecision::Settle
        }
    }
}

fn terminal_action(
    cancel: &AtomicBool,
    requested: Option<LongShotAction>,
) -> Option<LongShotAction> {
    if requested == Some(LongShotAction::Cancel) {
        cancel.store(true, Ordering::Release);
    }
    if cancel.load(Ordering::Acquire) {
        Some(LongShotAction::Cancel)
    } else {
        requested
    }
}

const LOST_MATCH_THRESHOLD: usize = 2;
const HUD_WIDTH: f64 = 640.;
const HUD_HEIGHT: f64 = 90.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrollMode {
    Manual,
    Automatic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StitchStatus {
    Ready,
    Growing,
    Reviewing,
    Stationary,
    MatchLost,
}

#[cfg(windows)]
impl StitchStatus {
    fn cache_index(self) -> usize {
        match self {
            Self::Ready => 0,
            Self::Growing => 1,
            Self::Reviewing => 2,
            Self::Stationary => 3,
            Self::MatchLost => 4,
        }
    }
}

struct CaptureControls {
    width: u32,
    height: u32,
    #[cfg(test)]
    frames: usize,
    segments: usize,
    mode: ScrollMode,
    status: StitchStatus,
    lost_match_streak: usize,
    viewport: ViewportPosition,
    action: Option<LongShotAction>,
    automatic_frames: usize,
    unchanged: usize,
}

impl CaptureControls {
    #[cfg(test)]
    fn new(image: &CapturedImage, mode: ScrollMode) -> Self {
        Self::new_with_axis(image, Axis::Vertical, mode)
    }

    fn new_with_axis(image: &CapturedImage, axis: Axis, mode: ScrollMode) -> Self {
        Self {
            width: image.width,
            height: image.height,
            #[cfg(test)]
            frames: 1,
            segments: 1,
            mode,
            status: StitchStatus::Ready,
            lost_match_streak: 0,
            viewport: ViewportPosition::from_image(image, axis),
            action: None,
            automatic_frames: 0,
            unchanged: 0,
        }
    }

    fn apply(&mut self, command: HudCommand) {
        if command == HudCommand::Finish(LongShotAction::Cancel) {
            self.action = Some(LongShotAction::Cancel);
            return;
        }
        if self.action.is_some() {
            return;
        }
        match command {
            HudCommand::TogglePause => {
                self.mode = match self.mode {
                    ScrollMode::Manual => ScrollMode::Automatic,
                    ScrollMode::Automatic => ScrollMode::Manual,
                };
                self.automatic_frames = 0;
                self.unchanged = 0;
            }
            HudCommand::Finish(action) => self.action = Some(action),
        }
    }

    #[cfg(test)]
    fn captured(
        &mut self,
        image: &CapturedImage,
        update: StitchUpdate,
        automatic: bool,
        limit: usize,
    ) {
        let grew = image.width > self.width || image.height > self.height;
        let observation = match update {
            StitchUpdate::Unchanged => FrameObservation::Stationary,
            StitchUpdate::Advanced { .. } | StitchUpdate::RolledBack { .. } if grew => {
                FrameObservation::Grew
            }
            StitchUpdate::Advanced { .. } | StitchUpdate::RolledBack { .. } => {
                FrameObservation::Reviewed
            }
        };
        let viewport = ViewportPosition::from_image(image, self.viewport.axis);
        self.captured_with(image, update, observation, viewport, automatic, limit);
    }

    fn captured_with(
        &mut self,
        image: &CapturedImage,
        update: StitchUpdate,
        observation: FrameObservation,
        viewport: ViewportPosition,
        automatic: bool,
        limit: usize,
    ) {
        self.width = image.width;
        self.height = image.height;
        self.viewport = viewport;
        #[cfg(test)]
        if update != StitchUpdate::Unchanged {
            self.frames += 1;
        }
        match observation {
            FrameObservation::MatchLost => {
                self.lost_match_streak += 1;
                if self.lost_match_streak >= LOST_MATCH_THRESHOLD {
                    self.status = StitchStatus::MatchLost;
                }
            }
            FrameObservation::Grew => {
                self.lost_match_streak = 0;
                self.segments += 1;
                self.status = StitchStatus::Growing;
            }
            FrameObservation::Reviewed => {
                self.lost_match_streak = 0;
                self.status = StitchStatus::Reviewing;
            }
            FrameObservation::Stationary => {
                self.lost_match_streak = 0;
                self.status = if self.segments == 1 && !viewport.is_reviewing() {
                    StitchStatus::Ready
                } else if viewport.is_reviewing() {
                    StitchStatus::Reviewing
                } else {
                    StitchStatus::Stationary
                };
            }
            FrameObservation::IdleTick => {
                if self.status != StitchStatus::MatchLost {
                    self.lost_match_streak = 0;
                    self.status = if self.segments == 1 && !viewport.is_reviewing() {
                        StitchStatus::Ready
                    } else if viewport.is_reviewing() {
                        StitchStatus::Reviewing
                    } else {
                        StitchStatus::Stationary
                    };
                }
            }
        }
        if automatic {
            self.automatic_frames += 1;
            self.unchanged = if update == StitchUpdate::Unchanged {
                self.unchanged + 1
            } else {
                0
            };
            if self.automatic_frames >= limit || self.unchanged >= 2 {
                self.mode = ScrollMode::Manual;
            }
        }
    }
}

fn hud_mode_label(mode: ScrollMode) -> &'static str {
    match mode {
        ScrollMode::Manual => "手动滚动",
        ScrollMode::Automatic => "自动滚动",
    }
}

fn hud_status_label(mode: ScrollMode, status: StitchStatus) -> &'static str {
    match status {
        StitchStatus::MatchLost => "未匹配",
        StitchStatus::Growing => "增长中",
        StitchStatus::Reviewing => "回看中",
        StitchStatus::Stationary => "已静止",
        StitchStatus::Ready => match mode {
            ScrollMode::Manual => "待滚动",
            ScrollMode::Automatic => "自动中",
        },
    }
}

fn preview_status_badge(status: StitchStatus) -> &'static str {
    match status {
        StitchStatus::MatchLost => "未匹配",
        StitchStatus::Growing => "增长中",
        StitchStatus::Reviewing => "回看中",
        StitchStatus::Stationary => "已静止",
        StitchStatus::Ready => "预览",
    }
}

fn hud_hint_text(mode: ScrollMode, status: StitchStatus, interactive: bool) -> &'static str {
    match status {
        StitchStatus::MatchLost => "往回滚一点，再慢慢往下",
        StitchStatus::Reviewing => {
            if interactive {
                "正在回看，再次向下不重复拼接"
            } else {
                "回看中（不重复）· Enter 保存 · Esc 取消"
            }
        }
        StitchStatus::Growing => match (mode, interactive) {
            (ScrollMode::Manual, true) => "拼接增长中，继续滚动或完成",
            (ScrollMode::Automatic, true) => "自动拼接增长中，Space 可暂停",
            (ScrollMode::Manual, false) => "穿透模式 · 滚轮续拼 · Enter 保存 · Esc 取消",
            (ScrollMode::Automatic, false) => "穿透模式 · 自动增长中 · Space 暂停 · Enter 保存",
        },
        StitchStatus::Stationary => match (mode, interactive) {
            (ScrollMode::Manual, true) => "画面静止，可继续滚动或保存",
            (ScrollMode::Automatic, true) => "画面未变化，Space 切手动或保存",
            (ScrollMode::Manual, false) => "画面静止 · Enter 保存 · 右键复制 · Esc 取消",
            (ScrollMode::Automatic, false) => "画面未变化 · Space 暂停 · Enter 保存 · Esc 取消",
        },
        StitchStatus::Ready => match (mode, interactive) {
            (ScrollMode::Manual, true) => "手动滚动页面即可自动拼接",
            (ScrollMode::Automatic, true) => "正在自动滚动，Space 可暂停",
            (ScrollMode::Manual, false) => "穿透模式 · 滚动拼接 · Space 自动 · Enter 保存",
            (ScrollMode::Automatic, false) => "穿透模式 · 自动滚屏中 · Space 暂停 · Enter 保存",
        },
    }
}

fn hud_control_label(control: HudControl, mode: ScrollMode) -> &'static str {
    match control {
        HudControl::Pause => match mode {
            ScrollMode::Manual => "自动滚 · Space",
            ScrollMode::Automatic => "暂停 · Space",
        },
        HudControl::Copy => "复制 · 右键",
        HudControl::Pin => "贴图 · F2",
        HudControl::Save => "保存 · Enter",
        HudControl::Cancel => "取消 · Esc",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HudControl {
    Pause,
    Copy,
    Pin,
    Save,
    Cancel,
}

impl HudControl {
    fn command(self) -> HudCommand {
        match self {
            Self::Pause => HudCommand::TogglePause,
            Self::Copy => HudCommand::Finish(LongShotAction::Copy),
            Self::Pin => HudCommand::Finish(LongShotAction::Pin),
            Self::Save => HudCommand::Finish(LongShotAction::Save),
            Self::Cancel => HudCommand::Finish(LongShotAction::Cancel),
        }
    }

    fn bounds(self, scale: f64) -> Rect {
        let (x, width) = match self {
            Self::Pause => (10., 136.),
            Self::Copy => (154., 114.),
            Self::Pin => (276., 100.),
            Self::Save => (384., 148.),
            Self::Cancel => (540., 90.),
        };
        Rect {
            x: x * scale,
            y: 50. * scale,
            width: width * scale,
            height: 32. * scale,
        }
    }
}

const HUD_CONTROLS: [HudControl; 5] = [
    HudControl::Pause,
    HudControl::Copy,
    HudControl::Pin,
    HudControl::Save,
    HudControl::Cancel,
];

fn hud_hit(scale: f64, point: Point) -> Option<HudControl> {
    HUD_CONTROLS.into_iter().find(|control| {
        let bounds = control.bounds(scale);
        point.x >= bounds.x
            && point.x < bounds.x + bounds.width
            && point.y >= bounds.y
            && point.y < bounds.y + bounds.height
    })
}

#[cfg(windows)]
#[derive(Clone, Copy)]
struct ScrollTarget {
    hwnd: HWND,
    root: HWND,
    process: u32,
}

#[cfg(windows)]
impl ScrollTarget {
    fn resolve(point: Point) -> Result<Self> {
        ensure!(
            point.x.is_finite() && point.y.is_finite(),
            "invalid scroll target"
        );
        unsafe {
            let point = POINT {
                x: point.x.round() as i32,
                y: point.y.round() as i32,
            };
            let mut hwnd = WindowFromPoint(point);
            let mut process = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut process));
            if !external_process(process, GetCurrentProcessId()) {
                struct Search {
                    point: POINT,
                    hwnd: HWND,
                }
                unsafe extern "system" fn find(hwnd: HWND, data: LPARAM) -> BOOL {
                    unsafe {
                        let search = &mut *(data.0 as *mut Search);
                        let mut process = 0;
                        GetWindowThreadProcessId(hwnd, Some(&mut process));
                        let mut rect = RECT::default();
                        if external_process(process, GetCurrentProcessId())
                            && IsWindowVisible(hwnd).as_bool()
                            && !IsIconic(hwnd).as_bool()
                            && GetWindowRect(hwnd, &mut rect).is_ok()
                            && search.point.x >= rect.left
                            && search.point.x < rect.right
                            && search.point.y >= rect.top
                            && search.point.y < rect.bottom
                            && GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0
                                == 0
                        {
                            search.hwnd = hwnd;
                            return BOOL(0);
                        }
                        BOOL(1)
                    }
                }
                let mut search = Search {
                    point,
                    hwnd: HWND::default(),
                };
                let result = EnumWindows(Some(find), LPARAM(&mut search as *mut _ as isize));
                if search.hwnd.is_invalid() {
                    result?;
                }
                hwnd = search.hwnd;
            }
            ensure!(!hwnd.is_invalid(), "No external scroll window at target");
            loop {
                let mut client = point;
                ensure!(
                    ScreenToClient(hwnd, &mut client).as_bool(),
                    "Cannot locate scroll target"
                );
                let child = ChildWindowFromPointEx(
                    hwnd,
                    client,
                    CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT,
                );
                if child.is_invalid() || child == hwnd {
                    break;
                }
                hwnd = child;
            }
            GetWindowThreadProcessId(hwnd, Some(&mut process));
            ensure!(
                external_process(process, GetCurrentProcessId()),
                "Scroll target belongs to Orbment"
            );
            Ok(Self {
                hwnd,
                root: GetAncestor(hwnd, GA_ROOT),
                process,
            })
        }
    }

    fn validate(self) -> Result<()> {
        unsafe {
            let mut process = 0;
            GetWindowThreadProcessId(self.hwnd, Some(&mut process));
            ensure!(
                IsWindow(Some(self.hwnd)).as_bool()
                    && process == self.process
                    && external_process(process, GetCurrentProcessId()),
                "The locked scroll target no longer exists"
            );
        }
        Ok(())
    }
}

fn external_process(process: u32, current: u32) -> bool {
    process != 0 && process != current
}

#[cfg(windows)]
fn scroll_window(
    target: Point,
    window: ScrollTarget,
    axis: Axis,
    steps: i16,
    channel: ScrollChannel,
) -> Result<()> {
    window.validate()?;
    ensure!(
        target.x.is_finite() && target.y.is_finite(),
        "invalid scroll target"
    );
    let x = target.x.round() as i32;
    let y = target.y.round() as i32;
    let delta = i32::from(steps)
        .checked_mul(120)
        .and_then(|v| i16::try_from(v).ok())
        .ok_or_else(|| anyhow::anyhow!("wheel delta exceeds signed 16-bit range"))?;
    unsafe {
        let mut cursor = POINT::default();
        if channel == ScrollChannel::Input
            && GetCursorPos(&mut cursor).is_ok()
            && GetAncestor(WindowFromPoint(cursor), GA_ROOT) == window.root
            && GetAncestor(GetForegroundWindow(), GA_ROOT) == window.root
        {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        mouseData: delta as i32 as u32,
                        dwFlags: match axis {
                            Axis::Vertical => MOUSEEVENTF_WHEEL,
                            Axis::Horizontal => MOUSEEVENTF_HWHEEL,
                        },
                        ..Default::default()
                    },
                },
            };
            if SendInput(&[input], std::mem::size_of::<INPUT>() as i32) == 1 {
                return Ok(());
            }
        }
        ensure!(
            i16::try_from(x).is_ok() && i16::try_from(y).is_ok(),
            "wheel screen coordinates exceed Win32 signed 16-bit range"
        );
        let packed = u32::from(x as i16 as u16) | (u32::from(y as i16 as u16) << 16);
        let message = match axis {
            Axis::Vertical => WM_MOUSEWHEEL,
            Axis::Horizontal => WM_MOUSEHWHEEL,
        };
        let wparam = WPARAM((delta as u16 as usize) << 16);
        let lparam = LPARAM(packed as i32 as isize);
        // DefWindowProc propagates wheel messages to the parent. Only retry
        // the root if posting to the child fails, avoiding doubled scrolling.
        PostMessageW(Some(window.hwnd), message, wparam, lparam).or_else(|error| {
            if window.hwnd == window.root {
                Err(error)
            } else {
                PostMessageW(Some(window.root), message, wparam, lparam)
            }
        })?;
    }
    Ok(())
}

fn preview_bounds(region: Rect, work: Rect, scale: f64) -> Rect {
    let gap = 12. * scale;
    let right = work.x + work.width;
    let right_space = right - (region.x + region.width + gap);
    let left_space = region.x - gap - work.x;
    let minimum = 180. * scale;
    let (width, x) = if right_space >= minimum {
        (
            (200. * scale).min(right_space),
            region.x + region.width + gap,
        )
    } else if left_space >= minimum {
        let width = (200. * scale).min(left_space);
        (width, region.x - width - gap)
    } else {
        let width = (200. * scale).min(work.width);
        (width, right - width)
    };
    let height = region
        .height
        .clamp(240. * scale, (work.height - 140. * scale).max(240. * scale))
        .min(work.height);
    Rect {
        x: x.clamp(work.x, (right - width).max(work.x)),
        y: region
            .y
            .clamp(work.y, (work.y + work.height - height).max(work.y)),
        width,
        height,
    }
}

fn preview_viewport_rect(thumb: Rect, viewport: ViewportPosition, min_span: f64) -> Rect {
    let total = f64::from(viewport.total.max(1));
    let start_frac = (f64::from(viewport.offset) / total).clamp(0., 1.);
    let span_frac = (f64::from(viewport.viewport.min(viewport.total)) / total).clamp(0., 1.);
    match viewport.axis {
        Axis::Vertical => {
            let height = (thumb.height * span_frac)
                .max(min_span.min(thumb.height))
                .min(thumb.height);
            let y = (thumb.y + thumb.height * start_frac)
                .clamp(thumb.y, (thumb.y + thumb.height - height).max(thumb.y));
            Rect {
                x: thumb.x,
                y,
                width: thumb.width,
                height,
            }
        }
        Axis::Horizontal => {
            let width = (thumb.width * span_frac)
                .max(min_span.min(thumb.width))
                .min(thumb.width);
            let x = (thumb.x + thumb.width * start_frac)
                .clamp(thumb.x, (thumb.x + thumb.width - width).max(thumb.x));
            Rect {
                x,
                y: thumb.y,
                width,
                height: thumb.height,
            }
        }
    }
}

fn hud_bounds(region: Rect, work: Rect, scale: f64) -> Rect {
    let width = (HUD_WIDTH * scale).ceil();
    let height = (HUD_HEIGHT * scale).ceil();
    let gap = 8. * scale;
    let below = region.y + region.height + gap;
    let mut bounds = Rect {
        x: (region.x + region.width - width)
            .clamp(work.x, (work.x + work.width - width).max(work.x)),
        y: work.y,
        width,
        height,
    };
    if below + height <= work.y + work.height {
        bounds.y = below;
    } else if region.y - height - gap >= work.y {
        bounds.y = region.y - height - gap;
    } else if region.x + region.width + gap + width <= work.x + work.width {
        bounds.x = work.x + work.width - width;
        bounds.y = work.y + work.height - height;
    } else if region.x - gap - width >= work.x {
        bounds.x = work.x;
        bounds.y = work.y + work.height - height;
    } else {
        // No margin fits. Keep the keyboard legend away from the right-hand
        // preview and let all pointer input pass through to the application.
        bounds.x = work.x;
        bounds.y = work.y + work.height - height;
    }
    bounds
}

#[cfg(windows)]
const COLOR_PANEL: u32 = 0xfffdfcf9;
#[cfg(windows)]
const COLOR_SIDEBAR: u32 = 0xfff5f3ec;
#[cfg(windows)]
const COLOR_SURFACE_MID: u32 = 0xffeeebe2;
#[cfg(windows)]
const COLOR_TEXT: u32 = 0xff1d2421;
#[cfg(windows)]
const COLOR_TEXT_SUB: u32 = 0xff64706b;
#[cfg(windows)]
const COLOR_ACCENT: u32 = 0xff186a5b;
#[cfg(windows)]
const COLOR_ACCENT_PRESSED: u32 = 0xff125347;
#[cfg(windows)]
const COLOR_SELECTED_BG: u32 = 0xffe6ede6;
#[cfg(windows)]
const COLOR_BORDER: u32 = 0xffe3e4dd;
#[cfg(windows)]
const COLOR_SHADOW_RGB: u32 = 0x001d2421;
#[cfg(windows)]
const COLOR_AMBER_BG: u32 = 0xfffdf3e1;
#[cfg(windows)]
const COLOR_AMBER_BORDER: u32 = 0xffe2be83;
#[cfg(windows)]
const COLOR_AMBER_TEXT: u32 = 0xff9a5b13;
#[cfg(windows)]
const COLOR_VIEWPORT_GROW_FILL: u32 = 0x1c186a5b;
#[cfg(windows)]
const COLOR_VIEWPORT_REVIEW_FILL: u32 = 0x1864706b;
#[cfg(windows)]
const COLOR_VIEWPORT_LOST_FILL: u32 = 0x229a5b13;
#[cfg(windows)]
const CONTROL_RADIUS: f64 = 8.;

#[cfg(windows)]
fn draw_warm_panel(canvas: &mut UiCanvas, rect: Rect, radius: f64, scale: f64) {
    for (spread, alpha) in [(2.0, 10u32), (1.0, 16u32)] {
        let spread = spread * scale;
        canvas.rounded(
            ui_rect(
                rect.x - spread,
                rect.y + 1. * scale - spread,
                rect.width + spread * 2.,
                rect.height + spread * 2.,
            ),
            radius + spread,
            (alpha << 24) | COLOR_SHADOW_RGB,
            None,
        );
    }
    canvas.rounded(rect, radius, COLOR_PANEL, None);
    canvas.rounded(rect, radius, COLOR_BORDER, Some(scale.max(1.) as f32));
}

#[cfg(windows)]
fn render_fitted_text(
    text: &str,
    size_px: f64,
    bold: bool,
    argb: u32,
    max_width: f64,
) -> Result<tiny_skia::Pixmap> {
    use crate::canvas_mark::render_ui_text;
    let pixmap = render_ui_text(text, size_px, bold, argb)?;
    let max_width = max_width.max(1.);
    if f64::from(pixmap.width()) <= max_width {
        return Ok(pixmap);
    }
    let shrunk = (size_px * max_width / f64::from(pixmap.width())).max(8.);
    render_ui_text(text, shrunk, bold, argb)
}

#[cfg(windows)]
fn draw_text_left(canvas: &mut UiCanvas, pixmap: &tiny_skia::Pixmap, rect: Rect) {
    canvas.pixmap(
        pixmap,
        rect.x,
        rect.y + (rect.height - f64::from(pixmap.height())) / 2.,
    );
}

#[cfg(windows)]
fn draw_text_right(canvas: &mut UiCanvas, pixmap: &tiny_skia::Pixmap, rect: Rect) {
    canvas.pixmap(
        pixmap,
        rect.x + rect.width - f64::from(pixmap.width()),
        rect.y + (rect.height - f64::from(pixmap.height())) / 2.,
    );
}

#[cfg(windows)]
fn backdrop_bitmap(region: Rect, monitor: Rect, scale: f64) -> Result<Dib> {
    let (width, height) = (monitor.width as u32, monitor.height as u32);
    let dib = Dib::new(width, height)?;
    // Draw into the sole top-down 32-bit DIB. No second monitor-sized RGBA
    // canvas, full-screen channel swap or copy. This bitmap is not yet displayed.
    let pixels =
        unsafe { std::slice::from_raw_parts_mut(dib.bits, width as usize * height as usize * 4) };
    let mut canvas = tiny_skia::PixmapMut::from_bytes(pixels, width, height)
        .context("Invalid long screenshot backdrop size")?;
    canvas.fill(tiny_skia::Color::TRANSPARENT);
    let left = (region.x - monitor.x) as f32;
    let top = (region.y - monitor.y) as f32;
    let right = left + region.width as f32;
    let bottom = top + region.height as f32;
    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(0, 0, 0, 128);
    let transform = tiny_skia::Transform::identity();
    let (w, h) = (width as f32, height as f32);
    for (x1, y1, x2, y2) in [
        (0., 0., w, top),
        (0., bottom, w, h),
        (0., top, left, bottom),
        (right, top, w, bottom),
    ] {
        if let Some(rect) = tiny_skia::Rect::from_ltrb(x1.max(0.), y1.max(0.), x2.min(w), y2.min(h))
        {
            canvas.fill_rect(rect, &paint, transform, None);
        }
    }
    let border = 2.5 * scale as f32;
    let half = border * 0.5;
    let outline = tiny_skia::Rect::from_ltrb(left - half, top - half, right + half, bottom + half)
        .context("Invalid long screenshot border")?;
    // DIB byte order is BGRA.
    paint.set_color_rgba8(
        COLOR_ACCENT as u8,
        (COLOR_ACCENT >> 8) as u8,
        (COLOR_ACCENT >> 16) as u8,
        255,
    );
    canvas.stroke_path(
        &tiny_skia::PathBuilder::from_rect(outline),
        &paint,
        &tiny_skia::Stroke {
            width: border,
            line_join: tiny_skia::LineJoin::Round,
            ..Default::default()
        },
        transform,
        None,
    );
    Ok(dib)
}

#[cfg(windows)]
struct LongShotWindow(HWND);

#[cfg(windows)]
impl LongShotWindow {
    fn new(bounds: Rect, interactive: bool) -> Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(None).context("GetModuleHandleW")?;
            let class = if interactive {
                w!("OrbmentLongShotHud")
            } else {
                w!("OrbmentLongShotLayer")
            };
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(if interactive {
                    long_shot_hud_proc
                } else {
                    long_shot_layer_proc
                }),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).context("LoadCursorW")?,
                lpszClassName: class,
                ..Default::default()
            });
            let mut style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED;
            if !interactive {
                style |= WS_EX_TRANSPARENT;
            }
            let window = Self(
                CreateWindowExW(
                    style,
                    class,
                    w!("长截图"),
                    WS_POPUP,
                    bounds.x.round() as i32,
                    bounds.y.round() as i32,
                    bounds.width.ceil() as i32,
                    bounds.height.ceil() as i32,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )
                .context("CreateWindowExW")?,
            );
            SetWindowDisplayAffinity(window.0, WDA_EXCLUDEFROMCAPTURE)
                .context("SetWindowDisplayAffinity")?;
            Ok(window)
        }
    }

    fn present(&self, canvas: UiCanvas) -> Result<()> {
        canvas.present_layered(self.0)?;
        unsafe {
            let _ = ShowWindow(self.0, SW_SHOWNOACTIVATE);
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for LongShotWindow {
    fn drop(&mut self) {
        unsafe {
            SetWindowLongPtrW(self.0, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.0);
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn long_shot_layer_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

#[cfg(any(windows, test))]
fn fill_preview_x_indices(x_indices: &mut Vec<usize>, src_width: u32, dst_width: u32) {
    x_indices.clear();
    let dst_w = dst_width as usize;
    x_indices.reserve(dst_w);
    let src_w = u64::from(src_width);
    let denom = 2 * u64::from(dst_width);
    for x_out in 0..dst_w {
        x_indices.push(((2 * x_out as u64 + 1) * src_w / denom) as usize);
    }
}

#[cfg(any(windows, test))]
fn resample_preview_rgba(
    image: &CapturedImage,
    dst_width: u32,
    dst_height: u32,
    x_indices: &[usize],
    dst_rgba: &mut [u8],
) {
    let src_w = image.width as usize;
    let src_h = u64::from(image.height);
    let dst_w = dst_width as usize;
    let dst_h = dst_height as usize;
    let y_denom = 2 * u64::from(dst_height);
    let src_stride = src_w * 4;
    let dst_pixels = dst_rgba.as_chunks_mut::<4>().0;
    let mut prev_y_src: Option<usize> = None;
    for y_out in 0..dst_h {
        let y_src = ((2 * y_out as u64 + 1) * src_h / y_denom) as usize;
        if prev_y_src == Some(y_src) {
            let prev_start = (y_out - 1) * dst_w;
            let cur_start = y_out * dst_w;
            dst_pixels.copy_within(prev_start..prev_start + dst_w, cur_start);
            continue;
        }
        prev_y_src = Some(y_src);
        let src_row = image.pixels[y_src * src_stride..(y_src + 1) * src_stride]
            .as_chunks::<4>()
            .0;
        let dst_row = &mut dst_pixels[y_out * dst_w..(y_out + 1) * dst_w];
        for (destination, &x_idx) in dst_row.iter_mut().zip(x_indices) {
            let [b, g, r, a] = src_row[x_idx];
            *destination = if a == 255 {
                [r, g, b, 255]
            } else {
                let alpha = u16::from(a);
                [
                    (u16::from(r) * alpha / 255) as u8,
                    (u16::from(g) * alpha / 255) as u8,
                    (u16::from(b) * alpha / 255) as u8,
                    a,
                ]
            };
        }
    }
}

#[cfg(windows)]
struct CachedPreviewThumb {
    revision: u64,
    width: u32,
    height: u32,
    pixmap: tiny_skia::Pixmap,
}

#[cfg(windows)]
struct LongShotPreview {
    window: LongShotWindow,
    bounds: Rect,
    scale: f64,
    thumb: Option<CachedPreviewThumb>,
    x_indices: Vec<usize>,
    x_indices_key: (u32, u32),
    badge_cache: [Option<tiny_skia::Pixmap>; 5],
    warn_text: Option<tiny_skia::Pixmap>,
    seg_cache: Option<(usize, tiny_skia::Pixmap)>,
    dim_cache: Option<((u32, u32), tiny_skia::Pixmap)>,
}

#[cfg(windows)]
impl LongShotPreview {
    fn new(
        region: Rect,
        work: Rect,
        scale: f64,
        image: &CapturedImage,
        axis: Axis,
    ) -> Result<Self> {
        let bounds = preview_bounds(region, work, scale);
        let mut preview = Self {
            window: LongShotWindow::new(bounds, false)?,
            bounds,
            scale,
            thumb: None,
            x_indices: Vec::new(),
            x_indices_key: (0, 0),
            badge_cache: [None, None, None, None, None],
            warn_text: None,
            seg_cache: None,
            dim_cache: None,
        };
        preview.draw(
            image,
            0,
            1,
            ViewportPosition::from_image(image, axis),
            StitchStatus::Ready,
        )?;
        Ok(preview)
    }

    fn draw(
        &mut self,
        image: &CapturedImage,
        image_revision: u64,
        segments: usize,
        viewport: ViewportPosition,
        status: StitchStatus,
    ) -> Result<()> {
        let scale = self.scale;
        let width = self.bounds.width.ceil() as u32;
        let height = self.bounds.height.ceil() as u32;
        let mut canvas = UiCanvas::new(width, height)?;
        let panel_w = (f64::from(width) - 6. * scale).max(1.);
        let panel_h = (f64::from(height) - 6. * scale).max(1.);
        draw_warm_panel(
            &mut canvas,
            ui_rect(3. * scale, 3. * scale, panel_w, panel_h),
            10. * scale,
            scale,
        );

        let header = ui_rect(
            9. * scale,
            9. * scale,
            (f64::from(width) - 18. * scale).max(1.),
            44. * scale,
        );
        canvas.rounded(header, CONTROL_RADIUS * scale, COLOR_SIDEBAR, None);
        canvas.rounded(
            header,
            CONTROL_RADIUS * scale,
            COLOR_BORDER,
            Some(scale.max(1.) as f32),
        );

        let (badge_bg, badge_border, badge_fg) = match status {
            StitchStatus::MatchLost => (COLOR_AMBER_BG, Some(COLOR_AMBER_BORDER), COLOR_AMBER_TEXT),
            StitchStatus::Growing => (COLOR_SELECTED_BG, None, COLOR_ACCENT),
            StitchStatus::Reviewing => (COLOR_SURFACE_MID, Some(COLOR_BORDER), COLOR_TEXT),
            StitchStatus::Ready | StitchStatus::Stationary => {
                (COLOR_PANEL, Some(COLOR_BORDER), COLOR_TEXT_SUB)
            }
        };
        let badge_rect = ui_rect(
            header.x + 6. * scale,
            header.y + 4. * scale,
            52. * scale,
            18. * scale,
        );
        canvas.rounded(badge_rect, 6. * scale, badge_bg, None);
        if let Some(border) = badge_border {
            canvas.rounded(badge_rect, 6. * scale, border, Some(scale.max(1.) as f32));
        }
        let badge_slot = &mut self.badge_cache[status.cache_index()];
        let badge_text = match badge_slot {
            Some(pixmap) => pixmap,
            None => badge_slot.insert(render_fitted_text(
                preview_status_badge(status),
                10.5 * scale,
                true,
                badge_fg,
                badge_rect.width - 6. * scale,
            )?),
        };
        canvas.centered(badge_text, badge_rect);

        let seg_rect = ui_rect(
            badge_rect.x + badge_rect.width + 6. * scale,
            header.y + 4. * scale,
            (header.x + header.width - (badge_rect.x + badge_rect.width + 12. * scale)).max(1.),
            18. * scale,
        );
        if !self
            .seg_cache
            .as_ref()
            .is_some_and(|(cached, _)| *cached == segments)
        {
            let seg_label = format!("{segments} 段");
            let pixmap =
                render_fitted_text(&seg_label, 11. * scale, true, COLOR_TEXT, seg_rect.width)?;
            self.seg_cache = Some((segments, pixmap));
        }
        let seg_text = &self.seg_cache.as_ref().expect("segment label").1;
        draw_text_right(&mut canvas, seg_text, seg_rect);

        let dim_rect = ui_rect(
            header.x + 6. * scale,
            header.y + 24. * scale,
            (header.width - 12. * scale).max(1.),
            16. * scale,
        );
        let dims = (image.width, image.height);
        if !self
            .dim_cache
            .as_ref()
            .is_some_and(|(cached, _)| *cached == dims)
        {
            let dim_label = format!("{} × {} px", image.width, image.height);
            let pixmap = render_fitted_text(
                &dim_label,
                10.5 * scale,
                false,
                COLOR_TEXT_SUB,
                dim_rect.width,
            )?;
            self.dim_cache = Some((dims, pixmap));
        }
        let dim_text = &self.dim_cache.as_ref().expect("dimension label").1;
        canvas.centered(dim_text, dim_rect);

        let bottom_reserve = if status == StitchStatus::MatchLost {
            34. * scale
        } else {
            10. * scale
        };
        let content = ui_rect(
            9. * scale,
            59. * scale,
            (f64::from(width) - 18. * scale).max(1.),
            (f64::from(height) - 59. * scale - bottom_reserve).max(1.),
        );
        canvas.rounded(content, CONTROL_RADIUS * scale, COLOR_SURFACE_MID, None);
        canvas.rounded(
            content,
            CONTROL_RADIUS * scale,
            COLOR_BORDER,
            Some(scale.max(1.) as f32),
        );

        let pad = 4. * scale;
        let inner = ui_rect(
            content.x + pad,
            content.y + pad,
            (content.width - pad * 2.).max(1.),
            (content.height - pad * 2.).max(1.),
        );
        let ratio =
            (inner.width / f64::from(image.width)).min(inner.height / f64::from(image.height));
        let thumb_w = (f64::from(image.width) * ratio).floor().max(1.) as u32;
        let thumb_h = (f64::from(image.height) * ratio).floor().max(1.) as u32;
        let thumb_rect = ui_rect(
            inner.x + (inner.width - f64::from(thumb_w)) / 2.,
            inner.y + (inner.height - f64::from(thumb_h)) / 2.,
            f64::from(thumb_w),
            f64::from(thumb_h),
        );
        // Keep redraw cost bounded by the preview, even for a very long page.
        // Sample pixel centres; the full-resolution result stays untouched.
        let thumb_reuse = self.thumb.as_ref().is_some_and(|cached| {
            cached.revision == image_revision && cached.width == thumb_w && cached.height == thumb_h
        });
        if !thumb_reuse {
            if self.x_indices_key != (image.width, thumb_w) {
                fill_preview_x_indices(&mut self.x_indices, image.width, thumb_w);
                self.x_indices_key = (image.width, thumb_w);
            }
            let mut pixmap = match self.thumb.take() {
                Some(cached) if cached.width == thumb_w && cached.height == thumb_h => {
                    cached.pixmap
                }
                _ => tiny_skia::Pixmap::new(thumb_w, thumb_h)
                    .ok_or_else(|| anyhow::anyhow!("cannot allocate long screenshot preview"))?,
            };
            resample_preview_rgba(image, thumb_w, thumb_h, &self.x_indices, pixmap.data_mut());
            self.thumb = Some(CachedPreviewThumb {
                revision: image_revision,
                width: thumb_w,
                height: thumb_h,
                pixmap,
            });
        }
        let thumb_pixmap = &self.thumb.as_ref().expect("preview thumbnail").pixmap;
        canvas.pixmap(thumb_pixmap, thumb_rect.x, thumb_rect.y);
        canvas.rounded(
            thumb_rect,
            2. * scale,
            COLOR_BORDER,
            Some(scale.max(1.) as f32),
        );

        let indicator = preview_viewport_rect(thumb_rect, viewport, 6. * scale);
        let (fill_color, stroke_color) = match status {
            StitchStatus::MatchLost => (COLOR_VIEWPORT_LOST_FILL, COLOR_AMBER_TEXT),
            StitchStatus::Reviewing => (COLOR_VIEWPORT_REVIEW_FILL, COLOR_TEXT_SUB),
            StitchStatus::Stationary if viewport.is_reviewing() => {
                (COLOR_VIEWPORT_REVIEW_FILL, COLOR_TEXT_SUB)
            }
            StitchStatus::Stationary => (0, COLOR_ACCENT),
            StitchStatus::Ready | StitchStatus::Growing => (COLOR_VIEWPORT_GROW_FILL, COLOR_ACCENT),
        };
        if fill_color != 0 {
            canvas.rounded(indicator, 2. * scale, fill_color, None);
        }
        // Thin warm-white contrast halo keeps the viewport frame legible over dark pages.
        canvas.rounded(
            indicator,
            2. * scale,
            0xccf5f3ec,
            Some((2.8 * scale) as f32),
        );
        canvas.rounded(
            indicator,
            2. * scale,
            stroke_color,
            Some((1.6 * scale) as f32),
        );

        if status == StitchStatus::MatchLost {
            let warn_rect = ui_rect(
                9. * scale,
                (f64::from(height) - 29. * scale).max(content.y + content.height + 4. * scale),
                (f64::from(width) - 18. * scale).max(1.),
                20. * scale,
            );
            canvas.rounded(warn_rect, 6. * scale, COLOR_AMBER_BG, None);
            canvas.rounded(
                warn_rect,
                6. * scale,
                COLOR_AMBER_BORDER,
                Some(scale.max(1.) as f32),
            );
            let warn_text = match &mut self.warn_text {
                Some(pixmap) => pixmap,
                slot @ None => slot.insert(render_fitted_text(
                    "往回滚一点再慢移",
                    10.5 * scale,
                    true,
                    COLOR_AMBER_TEXT,
                    warn_rect.width - 8. * scale,
                )?),
            };
            canvas.centered(warn_text, warn_rect);
        }
        self.window.present(canvas)
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct HudTextKey {
    text: &'static str,
    size_bits: u64,
    bold: bool,
    argb: u32,
    max_width_bits: u64,
}

#[cfg(windows)]
fn cached_hud_text<'a>(
    cache: &'a mut HashMap<HudTextKey, tiny_skia::Pixmap>,
    text: &'static str,
    size_px: f64,
    bold: bool,
    argb: u32,
    max_width: f64,
) -> Result<&'a tiny_skia::Pixmap> {
    let key = HudTextKey {
        text,
        size_bits: size_px.to_bits(),
        bold,
        argb,
        max_width_bits: max_width.to_bits(),
    };
    match cache.entry(key) {
        Entry::Occupied(entry) => Ok(&*entry.into_mut()),
        Entry::Vacant(entry) => {
            let pixmap = render_fitted_text(text, size_px, bold, argb, max_width)?;
            Ok(&*entry.insert(pixmap))
        }
    }
}

#[cfg(windows)]
struct HudTextCache {
    labels: HashMap<HudTextKey, tiny_skia::Pixmap>,
    metrics: Option<((usize, u32, u32), tiny_skia::Pixmap)>,
}

#[cfg(windows)]
struct HudState {
    controls: CaptureControls,
    interactive: bool,
    scale: f64,
    dirty: bool,
    pressed: Option<HudControl>,
    right_pressed: bool,
    started: Instant,
}

#[cfg(windows)]
struct LongShotHud {
    hotkeys: HudHotkeys,
    window: LongShotWindow,
    state: Box<RefCell<HudState>>,
    text_cache: RefCell<HudTextCache>,
    preview: LongShotPreview,
    _backdrop: LongShotWindow,
}

#[cfg(windows)]
impl LongShotHud {
    #[cfg(test)]
    fn new(region: Rect, image: &CapturedImage, mode: ScrollMode) -> Result<Self> {
        Self::new_with_axis(
            region,
            image,
            Axis::Vertical,
            mode,
            &mut diagnostics::Session::new(),
        )
    }

    fn new_with_axis(
        region: Rect,
        image: &CapturedImage,
        axis: Axis,
        mode: ScrollMode,
        stats: &mut diagnostics::Session,
    ) -> Result<Self> {
        unsafe {
            let mut monitor = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            ensure!(
                GetMonitorInfoW(
                    MonitorFromPoint(
                        POINT {
                            x: (region.x + region.width / 2.) as i32,
                            y: (region.y + region.height / 2.) as i32
                        },
                        MONITOR_DEFAULTTONEAREST
                    ),
                    &mut monitor
                )
                .as_bool(),
                "Scroll HUD monitor unavailable"
            );
            let to_rect = |rect: RECT| {
                ui_rect(
                    f64::from(rect.left),
                    f64::from(rect.top),
                    f64::from(rect.right - rect.left),
                    f64::from(rect.bottom - rect.top),
                )
            };
            let monitor_bounds = to_rect(monitor.rcMonitor);
            let work = to_rect(monitor.rcWork);
            tracing::info!(target: "orbment::longshot", stage="monitor", width=monitor_bounds.width,
                height=monitor_bounds.height);
            let backdrop = LongShotWindow::new(monitor_bounds, false).context("backdrop.window")?;
            let display_scale = (f64::from(GetDpiForWindow(backdrop.0)) / 96.).max(1.);
            backdrop_bitmap(region, monitor_bounds, display_scale)
                .context("backdrop.bitmap")?
                .present_layered(backdrop.0)
                .context("backdrop.present")?;
            let _ = ShowWindow(backdrop.0, SW_SHOWNOACTIVATE);
            stats.mark("backdrop");
            let preview = LongShotPreview::new(region, work, display_scale, image, axis)
                .context("preview")?;
            stats.mark("preview");
            let scale = display_scale
                .min(work.width / HUD_WIDTH)
                .min(work.height / HUD_HEIGHT);
            let bounds = hud_bounds(region, work, scale);
            let interactive = bounds.intersection(region).is_none();
            let window = LongShotWindow::new(bounds, interactive).context("toolbar.window")?;
            let hwnd = window.0;
            let hotkeys = HudHotkeys::register(hwnd);
            let hud = Self {
                hotkeys,
                window,
                state: Box::new(RefCell::new(HudState {
                    controls: CaptureControls::new_with_axis(image, axis, mode),
                    interactive,
                    scale,
                    dirty: true,
                    pressed: None,
                    right_pressed: false,
                    started: Instant::now(),
                })),
                text_cache: RefCell::new(HudTextCache {
                    labels: HashMap::new(),
                    metrics: None,
                }),
                preview,
                _backdrop: backdrop,
            };
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, &*hud.state as *const _ as isize);
            hud.draw().context("toolbar.present")?;
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            Ok(hud)
        }
    }

    fn draw(&self) -> Result<()> {
        let canvas = {
            let mut state = self.state.borrow_mut();
            if !state.dirty {
                return Ok(());
            }
            let mut text_cache = self.text_cache.borrow_mut();
            let scale = state.scale;
            let width = (HUD_WIDTH * scale).ceil() as u32;
            let height = (HUD_HEIGHT * scale).ceil() as u32;
            let mut canvas = UiCanvas::new(width, height)?;
            let panel = ui_rect(
                2. * scale,
                2. * scale,
                (f64::from(width) - 4. * scale).max(1.),
                (f64::from(height) - 4. * scale).max(1.),
            );
            draw_warm_panel(&mut canvas, panel, 10. * scale, scale);

            let mode = state.controls.mode;
            let status = state.controls.status;

            // Mode badge (Manual vs Automatic)
            let mode_rect = ui_rect(10. * scale, 10. * scale, 82. * scale, 26. * scale);
            let (mode_bg, mode_border, mode_dot, mode_fg) = match mode {
                ScrollMode::Manual => (
                    COLOR_SELECTED_BG,
                    Some(COLOR_BORDER),
                    COLOR_ACCENT,
                    COLOR_ACCENT,
                ),
                ScrollMode::Automatic => (COLOR_ACCENT, None, COLOR_PANEL, COLOR_PANEL),
            };
            canvas.rounded(mode_rect, CONTROL_RADIUS * scale, mode_bg, None);
            if let Some(border) = mode_border {
                canvas.rounded(
                    mode_rect,
                    CONTROL_RADIUS * scale,
                    border,
                    Some(scale.max(1.) as f32),
                );
            }
            canvas.circle(
                mode_rect.x + 11. * scale,
                mode_rect.y + mode_rect.height / 2.,
                3.2 * scale,
                mode_dot,
                None,
            );
            let mode_text_rect = ui_rect(
                mode_rect.x + 18. * scale,
                mode_rect.y,
                mode_rect.width - 22. * scale,
                mode_rect.height,
            );
            let mode_text = cached_hud_text(
                &mut text_cache.labels,
                hud_mode_label(mode),
                11.5 * scale,
                true,
                mode_fg,
                mode_text_rect.width,
            )?;
            canvas.centered(mode_text, mode_text_rect);

            // Center status / restrained amber warning strip
            let center_rect = ui_rect(100. * scale, 10. * scale, 376. * scale, 26. * scale);
            if status == StitchStatus::MatchLost {
                canvas.rounded(center_rect, CONTROL_RADIUS * scale, COLOR_AMBER_BG, None);
                canvas.rounded(
                    center_rect,
                    CONTROL_RADIUS * scale,
                    COLOR_AMBER_BORDER,
                    Some(scale.max(1.) as f32),
                );
                canvas.circle(
                    center_rect.x + 12. * scale,
                    center_rect.y + center_rect.height / 2.,
                    3.2 * scale,
                    COLOR_AMBER_TEXT,
                    None,
                );
                let warn_rect = ui_rect(
                    center_rect.x + 21. * scale,
                    center_rect.y,
                    center_rect.width - 29. * scale,
                    center_rect.height,
                );
                let warn_text = cached_hud_text(
                    &mut text_cache.labels,
                    hud_hint_text(mode, status, state.interactive),
                    12. * scale,
                    true,
                    COLOR_AMBER_TEXT,
                    warn_rect.width,
                )?;
                draw_text_left(&mut canvas, warn_text, warn_rect);
            } else {
                let tag_rect = ui_rect(
                    center_rect.x,
                    center_rect.y + 1. * scale,
                    58. * scale,
                    24. * scale,
                );
                let (tag_bg, tag_border, tag_fg) = match status {
                    StitchStatus::Growing => (COLOR_SELECTED_BG, None, COLOR_ACCENT),
                    StitchStatus::Reviewing => (COLOR_SURFACE_MID, Some(COLOR_BORDER), COLOR_TEXT),
                    StitchStatus::Ready if mode == ScrollMode::Automatic => {
                        (COLOR_SELECTED_BG, None, COLOR_ACCENT)
                    }
                    StitchStatus::Ready | StitchStatus::Stationary | StitchStatus::MatchLost => {
                        (COLOR_SIDEBAR, Some(COLOR_BORDER), COLOR_TEXT_SUB)
                    }
                };
                canvas.rounded(tag_rect, CONTROL_RADIUS * scale, tag_bg, None);
                if let Some(border) = tag_border {
                    canvas.rounded(
                        tag_rect,
                        CONTROL_RADIUS * scale,
                        border,
                        Some(scale.max(1.) as f32),
                    );
                }
                let tag_text = cached_hud_text(
                    &mut text_cache.labels,
                    hud_status_label(mode, status),
                    11. * scale,
                    true,
                    tag_fg,
                    tag_rect.width - 8. * scale,
                )?;
                canvas.centered(tag_text, tag_rect);

                let hint_rect = ui_rect(
                    tag_rect.x + tag_rect.width + 8. * scale,
                    center_rect.y,
                    center_rect.width - tag_rect.width - 8. * scale,
                    center_rect.height,
                );
                let hint_color = if status == StitchStatus::Growing
                    || (status == StitchStatus::Ready && mode == ScrollMode::Automatic)
                {
                    COLOR_TEXT
                } else {
                    COLOR_TEXT_SUB
                };
                let hint_text = cached_hud_text(
                    &mut text_cache.labels,
                    hud_hint_text(mode, status, state.interactive),
                    11.5 * scale,
                    false,
                    hint_color,
                    hint_rect.width,
                )?;
                draw_text_left(&mut canvas, hint_text, hint_rect);
            }

            // Right segment count & dimensions pill
            let metrics_rect = ui_rect(484. * scale, 10. * scale, 146. * scale, 26. * scale);
            canvas.rounded(metrics_rect, CONTROL_RADIUS * scale, COLOR_SIDEBAR, None);
            canvas.rounded(
                metrics_rect,
                CONTROL_RADIUS * scale,
                COLOR_BORDER,
                Some(scale.max(1.) as f32),
            );
            let metrics_key = (
                state.controls.segments,
                state.controls.width,
                state.controls.height,
            );
            if !text_cache
                .metrics
                .as_ref()
                .is_some_and(|(cached, _)| *cached == metrics_key)
            {
                let metrics_label = format!(
                    "{} 段 · {}×{}",
                    state.controls.segments, state.controls.width, state.controls.height
                );
                let pixmap = render_fitted_text(
                    &metrics_label,
                    11.5 * scale,
                    true,
                    COLOR_TEXT,
                    metrics_rect.width - 10. * scale,
                )?;
                text_cache.metrics = Some((metrics_key, pixmap));
            }
            let metrics_text = &text_cache.metrics.as_ref().expect("metrics label").1;
            canvas.centered(metrics_text, metrics_rect);

            // Hairline divider between status row and action bar
            canvas.line(
                &[(10. * scale, 43. * scale), (630. * scale, 43. * scale)],
                COLOR_BORDER,
                scale.max(1.) as f32,
            );

            // Bottom action controls (visual bounds strictly match hud_hit)
            for control in HUD_CONTROLS {
                let bounds = control.bounds(scale);
                let pressed = state.pressed == Some(control);
                let (bg, border, fg) = if state.interactive {
                    match control {
                        HudControl::Save => (
                            if pressed {
                                COLOR_ACCENT_PRESSED
                            } else {
                                COLOR_ACCENT
                            },
                            None,
                            COLOR_PANEL,
                        ),
                        HudControl::Pause if mode == ScrollMode::Automatic => (
                            if pressed {
                                COLOR_SURFACE_MID
                            } else {
                                COLOR_SELECTED_BG
                            },
                            Some(COLOR_ACCENT),
                            COLOR_ACCENT,
                        ),
                        HudControl::Cancel => (
                            if pressed {
                                COLOR_SURFACE_MID
                            } else {
                                COLOR_SIDEBAR
                            },
                            Some(COLOR_BORDER),
                            COLOR_TEXT_SUB,
                        ),
                        _ => (
                            if pressed {
                                COLOR_SELECTED_BG
                            } else {
                                COLOR_SURFACE_MID
                            },
                            Some(COLOR_BORDER),
                            COLOR_TEXT,
                        ),
                    }
                } else {
                    let fg = if control == HudControl::Save {
                        COLOR_ACCENT
                    } else {
                        COLOR_TEXT_SUB
                    };
                    (COLOR_SIDEBAR, Some(COLOR_BORDER), fg)
                };
                canvas.rounded(bounds, CONTROL_RADIUS * scale, bg, None);
                if let Some(border) = border {
                    canvas.rounded(
                        bounds,
                        CONTROL_RADIUS * scale,
                        border,
                        Some(scale.max(1.) as f32),
                    );
                }
                let text = cached_hud_text(
                    &mut text_cache.labels,
                    hud_control_label(control, mode),
                    11.5 * scale,
                    control == HudControl::Save
                        || (control == HudControl::Pause && mode == ScrollMode::Automatic),
                    fg,
                    bounds.width - 12. * scale,
                )?;
                canvas.centered(text, bounds);
            }
            state.dirty = false;
            canvas
        };
        self.window.present(canvas)
    }

    fn pump(
        &self,
        shortcuts: &mut ShortcutLatch,
        elapsed: Duration,
        cancel: &AtomicBool,
    ) -> Result<()> {
        unsafe {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                if message.message == WM_QUIT {
                    cancel.store(true, Ordering::Release);
                } else if message.message == WM_HOTKEY && message.hwnd == self.window.0 {
                    if let Some(command) = HudHotkey::from_id(message.wParam.0).and_then(|hotkey| {
                        shortcuts.hotkey(elapsed, hotkey, self.hotkeys.registered)
                    }) {
                        let mut state = self.state.borrow_mut();
                        state.controls.apply(command);
                        state.dirty = true;
                    }
                } else {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
        {
            let mut state = self.state.borrow_mut();
            if let Some(command) =
                shortcuts.poll_with(elapsed, HudKeys::read(), self.hotkeys.registered)
            {
                state.controls.apply(command);
                state.dirty = true;
            }
            if let Some(action) = terminal_action(cancel, state.controls.action) {
                state.controls.action = Some(action);
            }
        }
        self.draw()
    }
}

#[cfg(windows)]
unsafe extern "system" fn long_shot_hud_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<HudState>;
        let Some(cell) = pointer.as_ref() else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        match message {
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_ERASEBKGND => return LRESULT(1),
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                BeginPaint(hwnd, &mut paint);
                let _ = EndPaint(hwnd, &paint);
                return LRESULT(0);
            }
            _ => {}
        }
        let Ok(mut state) = cell.try_borrow_mut() else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        let point = Point {
            x: f64::from(lparam.0 as u16 as i16),
            y: f64::from((lparam.0 >> 16) as u16 as i16),
        };
        match message {
            WM_LBUTTONDOWN => {
                state.pressed = hud_hit(state.scale, point);
                state.dirty = true;
                drop(state);
                SetCapture(hwnd);
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                let pressed = state.pressed.take();
                if let Some(control) =
                    pressed.filter(|control| Some(*control) == hud_hit(state.scale, point))
                {
                    state.controls.apply(control.command());
                }
                state.dirty = true;
                drop(state);
                let _ = ReleaseCapture();
                return LRESULT(0);
            }
            WM_CAPTURECHANGED => {
                state.pressed = None;
                state.right_pressed = false;
                state.dirty = true;
                return LRESULT(0);
            }
            WM_RBUTTONDOWN => {
                state.right_pressed = state.started.elapsed() >= Duration::from_millis(200);
                return LRESULT(0);
            }
            WM_RBUTTONUP => {
                if std::mem::take(&mut state.right_pressed) {
                    state
                        .controls
                        .apply(HudCommand::Finish(LongShotAction::Copy));
                }
                return LRESULT(0);
            }
            WM_CLOSE => {
                state
                    .controls
                    .apply(HudCommand::Finish(LongShotAction::Cancel));
                return LRESULT(0);
            }
            _ => {}
        }
        drop(state);
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn viewport(offset: u32, axis: Axis) -> CapturedImage {
        let (width, height) = (64, 64);
        let mut pixels = vec![0; width as usize * height as usize * 4];
        for y in 0..height {
            for x in 0..width {
                let (a, b) = match axis {
                    Axis::Vertical => (y + offset, x),
                    Axis::Horizontal => (x + offset, y),
                };
                let index = ((y * width + x) * 4) as usize;
                pixels[index..index + 4].copy_from_slice(&[
                    ((a * 73 + b * 17 + a * a * 3) % 251) as u8,
                    ((a * 13 + b * 41) % 253) as u8,
                    ((a * 43 + b * 7) % 249) as u8,
                    255,
                ]);
            }
        }
        CapturedImage {
            width,
            height,
            pixels,
        }
    }
    #[test]
    fn vertical_growth_keeps_headroom_and_respects_the_pixel_budget() -> Result<()> {
        let mut pixels = vec![0; 1000];
        reserve_stitch_pixels(&mut pixels, 1010, 1600)?;
        assert_eq!(pixels.capacity(), 1500);
        pixels.resize(1010, 1);
        reserve_stitch_pixels(&mut pixels, 1300, 1600)?;
        assert_eq!(pixels.capacity(), 1500);
        reserve_stitch_pixels(&mut pixels, 1501, 1600)?;
        assert_eq!(pixels.capacity(), 1600);
        assert_eq!(pixels.len(), 1010);
        Ok(())
    }

    #[test]
    fn overlap_and_rollback_crop_both_axes() {
        for axis in [Axis::Vertical, Axis::Horizontal] {
            let mut shot = LongShot::new(viewport(0, axis), axis, true).unwrap();
            assert_eq!(
                shot.push(viewport(20, axis)).unwrap(),
                StitchUpdate::Advanced { pixels: 20 }
            );
            assert_eq!(extent(shot.image(), axis), 84);
            assert_eq!(
                shot.push(viewport(7, axis)).unwrap(),
                StitchUpdate::RolledBack { pixels: 13 }
            );
            assert_eq!(extent(shot.image(), axis), 71);
            assert_eq!(
                shot.push(viewport(7, axis)).unwrap(),
                StitchUpdate::Unchanged
            );
        }
    }
    #[test]
    fn rollback_can_preserve_previous_extent() {
        let mut shot = LongShot::new(viewport(0, Axis::Vertical), Axis::Vertical, false).unwrap();
        shot.push(viewport(20, Axis::Vertical)).unwrap();
        shot.push(viewport(4, Axis::Vertical)).unwrap();
        assert_eq!(shot.image().height, 84);
    }

    fn noisy(image: &mut CapturedImage, amount: i16) {
        for (index, pixel) in image.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let noise = if index % 2 == 0 { amount } else { -amount };
            for value in &mut pixel[..3] {
                *value = (i16::from(*value) + noise).clamp(0, 255) as u8;
            }
        }
    }

    fn chrome_viewport(offset: u32, axis: Axis, noise: i16) -> CapturedImage {
        let mut image = viewport(offset, axis);
        for y in 0..image.height {
            for x in 0..image.width {
                let (along, across) = match axis {
                    Axis::Vertical => (y, x),
                    Axis::Horizontal => (x, y),
                };
                if !(14..56).contains(&along) || !(16..48).contains(&across) {
                    let value = (40 + (along * 13 + across * 31) % 170) as u8;
                    let index = ((y * image.width + x) * 4) as usize;
                    image.pixels[index..index + 4].copy_from_slice(&[value, value, value, 255]);
                }
            }
        }
        noisy(&mut image, noise);
        image
    }

    #[test]
    fn fixed_chrome_and_capture_noise_preserve_signed_displacement_both_axes() -> Result<()> {
        for axis in [Axis::Vertical, Axis::Horizontal] {
            let first = chrome_viewport(0, axis, 0);
            let forward = chrome_viewport(20, axis, 2);
            let backward = chrome_viewport(7, axis, 0);
            assert_eq!(overlap_displacement(&first, &forward, axis)?, 20);
            assert_eq!(overlap_displacement(&forward, &backward, axis)?, -13);
            let mut shot = LongShot::new(first, axis, true)?;
            shot.push(forward)?;
            assert_eq!(extent(shot.image(), axis), 84);
            shot.push(backward.clone())?;
            assert_eq!(extent(shot.image(), axis), 71);
            assert_eq!(shot.push(backward)?, StitchUpdate::Unchanged);
        }
        Ok(())
    }

    #[test]
    fn grayscale_tolerance_includes_ten_but_rejects_eleven_and_flat_changes() -> Result<()> {
        for axis in [Axis::Vertical, Axis::Horizontal] {
            let first = viewport(0, axis);
            let mut duplicate = first.clone();
            noisy(&mut duplicate, 10);
            assert_eq!(overlap_displacement(&first, &duplicate, axis)?, 0);
            noisy(&mut duplicate, 1);
            assert!(overlap_displacement(&first, &duplicate, axis).is_err());
            let flat = CapturedImage {
                width: 64,
                height: 64,
                pixels: vec![80; 64 * 64 * 4],
            };
            let changed = CapturedImage {
                pixels: vec![110; 64 * 64 * 4],
                ..flat.clone()
            };
            assert_eq!(overlap_displacement(&flat, &flat, axis)?, 0);
            assert!(overlap_displacement(&flat, &changed, axis).is_err());
        }
        Ok(())
    }

    #[test]
    fn mismatch_ratio_tolerates_sparse_large_errors_both_axes() -> Result<()> {
        for axis in [Axis::Vertical, Axis::Horizontal] {
            let first = viewport(0, axis);
            let mut next = viewport(18, axis);
            for (index, pixel) in next.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                if index % 13 == 0 {
                    for value in &mut pixel[..3] {
                        *value = 255 - *value;
                    }
                }
            }
            assert_eq!(overlap_displacement(&first, &next, axis)?, 18);
        }
        Ok(())
    }

    #[test]
    fn dynamic_mask_accepts_either_endpoint_for_doubled_scanlines() -> Result<()> {
        for axis in [Axis::Vertical, Axis::Horizontal] {
            let paired = |offset: u32| {
                let mut image = viewport(0, axis);
                for y in 0..64 {
                    for x in 0..64 {
                        let (along, across) = match axis {
                            Axis::Vertical => ((y + offset) / 2, x),
                            Axis::Horizontal => ((x + offset) / 2, y),
                        };
                        let value = ((along * 73 + across * 17 + along * along * 3) % 251) as u8;
                        let index = ((y * 64 + x) * 4) as usize;
                        image.pixels[index..index + 4].copy_from_slice(&[value, value, value, 255]);
                    }
                }
                image
            };
            assert_eq!(overlap_displacement(&paired(0), &paired(1), axis)?, 1);
            assert_eq!(overlap_displacement(&paired(1), &paired(0), axis)?, -1);
        }
        Ok(())
    }

    #[test]
    fn unmatched_frames_are_skipped_without_mutating_the_reference_both_axes() -> Result<()> {
        for axis in [Axis::Vertical, Axis::Horizontal] {
            let first = viewport(0, axis);
            let mut shot = LongShot::new(first.clone(), axis, false)?;
            assert_eq!(shot.push(viewport(80, axis))?, StitchUpdate::Unchanged);
            assert_eq!(shot.image().pixels, first.pixels);
            assert_eq!(
                shot.push(viewport(16, axis))?,
                StitchUpdate::Advanced { pixels: 16 }
            );
            let accepted = shot.previous.clone();
            let assembled = shot.image().clone();
            let flat = CapturedImage {
                pixels: vec![255; 64 * 64 * 4],
                ..first.clone()
            };
            assert_eq!(shot.push(flat)?, StitchUpdate::Unchanged);
            assert_eq!(shot.previous.pixels, accepted.pixels);
            assert_eq!(shot.image().pixels, assembled.pixels);
            assert_eq!(
                shot.push(viewport(32, axis))?,
                StitchUpdate::Advanced { pixels: 16 }
            );
            let repeating = |offset: u32| {
                let mut image = viewport(0, axis);
                for y in 0..image.height {
                    for x in 0..image.width {
                        let along = if axis == Axis::Vertical { y } else { x };
                        let value = (((along + offset) % 8) * 31) as u8;
                        let index = ((y * image.width + x) * 4) as usize;
                        image.pixels[index..index + 4].copy_from_slice(&[value, value, value, 255]);
                    }
                }
                image
            };
            assert!(overlap_displacement(&repeating(0), &repeating(3), axis).is_err());
        }
        Ok(())
    }

    #[test]
    fn sparse_text_on_light_and_dark_pages_matches_both_axes() -> Result<()> {
        for axis in [Axis::Vertical, Axis::Horizontal] {
            for dark in [false, true] {
                let document = |offset: u32| {
                    let (width, height) = match axis {
                        Axis::Vertical => (512u32, 384u32),
                        Axis::Horizontal => (384, 512),
                    };
                    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
                    for y in 0..height {
                        for x in 0..width {
                            let (along, across) = match axis {
                                Axis::Vertical => (y + offset, x),
                                Axis::Horizontal => (x + offset, y),
                            };
                            let row = along % 24;
                            let seed = (along / 24).wrapping_mul(2_654_435_761)
                                ^ (across / 9).wrapping_mul(2_246_822_519);
                            let ink = (16..480).contains(&across)
                                && (4..16).contains(&row)
                                && across % 9 < 6
                                && seed.rotate_left(row) & (1 << (across % 9)) != 0;
                            let value = if ink ^ dark { 24 } else { 245 };
                            pixels.extend_from_slice(&[value, value, value, 255]);
                        }
                    }
                    CapturedImage {
                        width,
                        height,
                        pixels,
                    }
                };
                let first = document(0);
                let mut next = document(31);
                noisy(&mut next, 2);
                assert_eq!(overlap_displacement(&first, &next, axis)?, 31);
                assert_eq!(overlap_displacement(&next, &document(8), axis)?, -23);
            }
        }
        Ok(())
    }

    #[test]
    fn invalid_frames_still_fail_without_changing_the_stitch() -> Result<()> {
        let first = viewport(0, Axis::Vertical);
        let mut shot = LongShot::new(first.clone(), Axis::Vertical, false)?;
        let mut malformed = first.clone();
        malformed.pixels.pop();
        assert!(shot.push(malformed).is_err());
        let resized = CapturedImage {
            width: 32,
            height: 64,
            pixels: vec![255; 32 * 64 * 4],
        };
        assert!(shot.push(resized).is_err());
        assert_eq!(
            shot.previous.pixels,
            GrayFrame::new(&first, Axis::Vertical).pixels
        );
        assert_eq!(shot.image().pixels, first.pixels);
        Ok(())
    }

    #[test]
    fn reversals_can_extend_before_origin_and_resume_forward_both_axes() -> Result<()> {
        for axis in [Axis::Vertical, Axis::Horizontal] {
            let mut shot = LongShot::new(viewport(20, axis), axis, false)?;
            assert_eq!(
                shot.push(viewport(0, axis))?,
                StitchUpdate::RolledBack { pixels: 20 }
            );
            assert_eq!(extent(shot.image(), axis), 84);
            assert_eq!(
                shot.push(viewport(30, axis))?,
                StitchUpdate::Advanced { pixels: 30 }
            );
            assert_eq!(extent(shot.image(), axis), 94);
            let expected = viewport(30, axis);
            for y in 0..64 {
                for x in 0..64 {
                    let (dx, dy) = match axis {
                        Axis::Vertical => (x, y + 30),
                        Axis::Horizontal => (x + 30, y),
                    };
                    let actual = ((dy * shot.image().width + dx) * 4) as usize;
                    let wanted = ((y * 64 + x) * 4) as usize;
                    assert_eq!(
                        &shot.image().pixels[actual..actual + 4],
                        &expected.pixels[wanted..wanted + 4]
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn shortcuts_require_new_presses_after_grace_and_do_not_repeat() {
        let defaults = HudKeys::default();
        for (keys, expected) in [
            (
                HudKeys {
                    escape: true,
                    ..defaults
                },
                HudCommand::Finish(LongShotAction::Cancel),
            ),
            (
                HudKeys {
                    right_button: true,
                    ..defaults
                },
                HudCommand::Finish(LongShotAction::Copy),
            ),
            (
                HudKeys {
                    enter: true,
                    ..defaults
                },
                HudCommand::Finish(LongShotAction::Save),
            ),
            (
                HudKeys {
                    f2: true,
                    ..defaults
                },
                HudCommand::Finish(LongShotAction::Pin),
            ),
            (
                HudKeys {
                    s: true,
                    control: true,
                    ..defaults
                },
                HudCommand::Finish(LongShotAction::Save),
            ),
            (
                HudKeys {
                    space: true,
                    ..defaults
                },
                HudCommand::TogglePause,
            ),
        ] {
            let mut latch = ShortcutLatch::new(keys);
            assert_eq!(latch.poll(Duration::from_millis(199), keys), None);
            assert_eq!(latch.poll(Duration::from_millis(200), keys), None);
            assert_eq!(latch.poll(Duration::from_millis(201), defaults), None);
            assert_eq!(latch.poll(Duration::from_millis(202), keys), Some(expected));
            assert_eq!(latch.poll(Duration::from_secs(1), keys), None);
            let mut grace = ShortcutLatch::new(defaults);
            assert_eq!(grace.poll(Duration::from_millis(199), keys), None);
            assert_eq!(grace.poll(Duration::from_millis(200), keys), None);
            let mut ready = ShortcutLatch::new(defaults);
            assert_eq!(ready.poll(Duration::from_millis(200), keys), Some(expected));
        }
    }

    #[test]
    fn shortcut_modifiers_cannot_turn_held_keys_into_commands_or_modified_wheel_input() {
        let elapsed = Duration::from_secs(1);
        let defaults = HudKeys::default();
        let s = HudKeys {
            s: true,
            ..defaults
        };
        let mut latch = ShortcutLatch::new(defaults);
        assert_eq!(latch.poll(elapsed, s), None);
        assert_eq!(latch.poll(elapsed, HudKeys { control: true, ..s }), None);
        for keys in [
            HudKeys {
                f2: true,
                control: true,
                ..defaults
            },
            HudKeys {
                enter: true,
                alt: true,
                ..defaults
            },
            HudKeys {
                space: true,
                shift: true,
                ..defaults
            },
            HudKeys {
                s: true,
                control: true,
                meta: true,
                ..defaults
            },
        ] {
            let mut latch = ShortcutLatch::new(defaults);
            assert!(keys.blocks_scroll());
            assert_eq!(latch.poll(elapsed, keys), None);
            assert_eq!(
                latch.poll(
                    elapsed,
                    HudKeys {
                        control: false,
                        alt: false,
                        shift: false,
                        meta: false,
                        ..keys
                    }
                ),
                None
            );
        }
        assert!(!defaults.blocks_scroll());
    }

    #[test]
    fn manual_capture_waits_through_idle_and_can_retrace_both_axes() -> Result<()> {
        for axis in [Axis::Vertical, Axis::Horizontal] {
            let mut shot = LongShot::new(viewport(0, axis), axis, true)?;
            let mut controls = CaptureControls::new(shot.image(), ScrollMode::Manual);
            for offset in [0, 0, 0, 20, 20, 20, 0, 0, 0, 20] {
                let update = shot.push(viewport(offset, axis))?;
                controls.captured(shot.image(), update, false, 1);
                assert_eq!(controls.mode, ScrollMode::Manual);
                assert_eq!(controls.action, None);
                assert_eq!(controls.automatic_frames, 0);
                assert_eq!(extent(shot.image(), axis), 64 + offset);
            }
            assert_eq!(controls.frames, 4);
            controls.apply(HudCommand::TogglePause);
            assert_eq!(controls.mode, ScrollMode::Automatic);
            controls.captured(shot.image(), StitchUpdate::Unchanged, true, 1);
            assert_eq!(controls.mode, ScrollMode::Manual);
        }
        Ok(())
    }

    #[test]
    fn paused_manual_frames_update_dimensions_and_exhaustion_waits_for_terminal_action()
    -> Result<()> {
        let mut shot = LongShot::new(viewport(0, Axis::Vertical), Axis::Vertical, false)?;
        let mut controls = CaptureControls::new(shot.image(), ScrollMode::Automatic);
        controls.apply(HudCommand::TogglePause);
        assert_eq!(controls.mode, ScrollMode::Manual);
        let update = shot.push(viewport(20, Axis::Vertical))?;
        controls.captured(shot.image(), update, false, 1);
        assert_eq!(
            (controls.width, controls.height, controls.frames),
            (64, 84, 2)
        );
        assert_eq!(controls.mode, ScrollMode::Manual);
        controls.apply(HudCommand::TogglePause);
        assert_eq!(controls.mode, ScrollMode::Automatic);
        for _ in 0..2 {
            controls.captured(shot.image(), StitchUpdate::Unchanged, true, 10);
        }
        assert_eq!(controls.mode, ScrollMode::Manual);
        assert_eq!(controls.frames, 2);
        assert_eq!(controls.action, None);
        controls.apply(HudCommand::TogglePause);
        let update = shot.push(viewport(40, Axis::Vertical))?;
        controls.captured(shot.image(), update, true, 1);
        assert_eq!(controls.mode, ScrollMode::Manual);
        assert_eq!(
            (controls.height, controls.frames, controls.action),
            (104, 3, None)
        );
        controls.apply(HudCommand::Finish(LongShotAction::Save));
        controls.apply(HudCommand::Finish(LongShotAction::Copy));
        assert_eq!(controls.action, Some(LongShotAction::Save));
        Ok(())
    }

    #[test]
    fn cancellation_is_discard_and_overrides_pending_terminal_actions() {
        for action in [
            LongShotAction::Copy,
            LongShotAction::Pin,
            LongShotAction::Save,
        ] {
            let cancel = AtomicBool::new(false);
            assert_eq!(terminal_action(&cancel, Some(action)), Some(action));
            assert!(!cancel.load(Ordering::Acquire));
            cancel.store(true, Ordering::Release);
            assert_eq!(
                terminal_action(&cancel, Some(action)),
                Some(LongShotAction::Cancel)
            );
        }
        let cancel = AtomicBool::new(false);
        assert_eq!(terminal_action(&cancel, None), None);
        assert_eq!(
            terminal_action(&cancel, Some(LongShotAction::Cancel)),
            Some(LongShotAction::Cancel)
        );
        assert!(cancel.load(Ordering::Acquire));
        assert_eq!(terminal_action(&cancel, None), Some(LongShotAction::Cancel));
    }

    #[test]
    fn controls_hit_only_visible_scaled_button_bounds() {
        for scale in [0.75, 1., 1.5, 2.] {
            for control in HUD_CONTROLS {
                let bounds = control.bounds(scale);
                assert_eq!(
                    hud_hit(
                        scale,
                        Point {
                            x: bounds.x + bounds.width / 2.,
                            y: bounds.y + bounds.height / 2.
                        }
                    ),
                    Some(control)
                );
                assert_eq!(
                    hud_hit(
                        scale,
                        Point {
                            x: bounds.x + bounds.width,
                            y: bounds.y
                        }
                    ),
                    None
                );
            }
            assert_eq!(
                hud_hit(
                    scale,
                    Point {
                        x: -1.,
                        y: 70. * scale
                    }
                ),
                None
            );
            assert_eq!(
                hud_hit(
                    scale,
                    Point {
                        x: 200. * scale,
                        y: 20. * scale
                    }
                ),
                None
            );
        }
    }

    #[test]
    fn preview_uses_right_then_left_then_work_area_edge() {
        let work = Rect {
            x: 0.,
            y: 0.,
            width: 1280.,
            height: 800.,
        };
        let region = Rect {
            x: 300.,
            y: 100.,
            width: 400.,
            height: 300.,
        };
        let right = preview_bounds(region, work, 1.);
        assert_eq!(right.x, 712.);
        assert_eq!(right.y, region.y);
        assert_eq!((right.width, right.height), (200., 300.));

        let region = Rect { x: 700., ..region };
        let left = preview_bounds(region, work, 1.);
        assert_eq!(left.x, 488.);
        assert_eq!(left.y, region.y);
        assert!(left.x + left.width < region.x);

        let full = preview_bounds(work, work, 1.);
        assert_eq!(full.x + full.width, work.x + work.width);
        assert_eq!(full.height, 660.);
        assert!(full.y >= work.y && full.y + full.height <= work.y + work.height);
    }

    #[test]
    fn preview_layout_handles_high_dpi_negative_monitors_and_narrow_right_space() {
        let work = Rect {
            x: -2560.,
            y: -200.,
            width: 2560.,
            height: 1440.,
        };
        let region = Rect {
            x: -1700.,
            y: 900.,
            width: 800.,
            height: 200.,
        };
        let bounds = preview_bounds(region, work, 2.);
        assert_eq!(bounds.x, -876.);
        assert_eq!((bounds.width, bounds.height), (400., 480.));
        assert_eq!(bounds.y + bounds.height, work.y + work.height);
        let region = Rect {
            x: -1184.,
            y: 0.,
            ..region
        };
        let bounds = preview_bounds(region, work, 2.);
        assert_eq!(bounds.x, -360.);
        assert_eq!(bounds.width, 360.);
        let left = preview_bounds(
            Rect {
                x: -1183.,
                ..region
            },
            work,
            2.,
        );
        assert_eq!(left.x + left.width + 24., -1183.);
    }

    #[test]
    fn tall_selection_uses_side_margin_or_a_click_through_legend() {
        let work = Rect {
            x: -1920.,
            y: 0.,
            width: 1920.,
            height: 1080.,
        };
        for x in [-1920., -600.] {
            let region = Rect {
                x,
                width: 600.,
                ..work
            };
            assert!(hud_bounds(region, work, 1.).intersection(region).is_none());
        }
        assert!(hud_bounds(work, work, 1.).intersection(work).is_some());
    }

    #[test]
    fn hud_prefers_below_the_selection_then_above() {
        let work = Rect {
            x: 0.,
            y: 0.,
            width: 1280.,
            height: 800.,
        };
        let region = Rect {
            x: 400.,
            y: 100.,
            width: 600.,
            height: 300.,
        };
        let below = hud_bounds(region, work, 1.);
        assert_eq!(below.y, 408.);
        assert_eq!(below.x, 360.);
        let region = Rect { y: 450., ..region };
        let above = hud_bounds(region, work, 1.);
        assert_eq!(above.y + above.height, region.y - 8.);
    }

    #[test]
    #[cfg(windows)]
    fn backdrop_keeps_selection_clear_with_dark_surround_and_accent_outer_border() -> Result<()> {
        let monitor = ui_rect(-100., -50., 100., 80.);
        let region = ui_rect(-80., -30., 40., 30.);
        let image = backdrop_bitmap(region, monitor, 1.)?.image();
        let pixel = |x: usize, y: usize| &image.pixels[(y * image.width as usize + x) * 4..][..4];
        assert_eq!(pixel(5, 5), [0, 0, 0, 128]);
        assert_eq!(pixel(5, 30), [0, 0, 0, 128]);
        assert_eq!(pixel(80, 30), [0, 0, 0, 128]);
        assert_eq!(pixel(50, 70), [0, 0, 0, 128]);
        assert_eq!(pixel(20, 20), [0, 0, 0, 0]);
        assert_eq!(pixel(40, 35), [0, 0, 0, 0]);
        assert_eq!(pixel(59, 49), [0, 0, 0, 0]);
        assert_eq!(pixel(19, 35), [91, 106, 24, 255]);
        Ok(())
    }

    #[test]
    fn target_selection_rejects_current_process_and_missing_process() {
        assert!(!external_process(42, 42));
        assert!(!external_process(0, 42));
        assert!(external_process(43, 42));
    }

    #[test]
    fn cancelling_before_or_during_scrolling_returns_all_accepted_frames() -> Result<()> {
        let options = AutoScrollOptions {
            region: Rect {
                x: 0.,
                y: 0.,
                width: 64.,
                height: 64.,
            },
            target: Point::default(),
            axis: Axis::Vertical,
            channel: ScrollChannel::WindowMessage,
            steps: -1,
            settle: Duration::from_secs(1),
            max_frames: 10,
            auto_crop_on_scroll_back: false,
        };
        for accepted in [0, 1, 3] {
            let cancel = AtomicBool::new(false);
            let mut frames = 0;
            let mut previews = 0;
            let result = capture_frames(
                &options,
                &cancel,
                viewport(0, Axis::Vertical),
                |_, _| previews += 1,
                || {
                    if frames == accepted {
                        cancel.store(true, Ordering::Release);
                        return Ok(None);
                    }
                    frames += 1;
                    Ok(Some(viewport(frames * 20, Axis::Vertical)))
                },
            )?;
            assert!(cancel.load(Ordering::Acquire));
            assert_eq!(previews, accepted);
            assert_eq!(result.height, 64 + 20 * accepted);
        }
        let cancel = AtomicBool::new(true);
        let first = viewport(0, Axis::Vertical);
        let result = capture_frames(
            &options,
            &cancel,
            first.clone(),
            |_, _| panic!("unexpected preview"),
            || panic!("cancelled capture must not scroll"),
        )?;
        assert_eq!(result.pixels, first.pixels);
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn hud_is_interactive_capture_excluded_nonactivating_and_destroyed_on_drop() -> Result<()> {
        let _desktop = crate::pin_window::NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let hud = LongShotHud::new(
            Rect {
                x: 20.,
                y: 20.,
                width: 300.,
                height: 200.,
            },
            &viewport(0, Axis::Vertical),
            ScrollMode::Automatic,
        )?;
        let hwnd = hud.window.0;
        let layers = [hud.preview.window.0, hud._backdrop.0];
        unsafe {
            for layer in layers {
                let mut affinity = 0;
                GetWindowDisplayAffinity(layer, &mut affinity)?;
                assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE.0);
                let style = GetWindowLongPtrW(layer, GWL_EXSTYLE) as u32;
                for flag in [
                    WS_EX_TOPMOST,
                    WS_EX_LAYERED,
                    WS_EX_NOACTIVATE,
                    WS_EX_TRANSPARENT,
                ] {
                    assert_ne!(style & flag.0, 0);
                }
                assert_eq!(
                    SendMessageW(layer, WM_NCHITTEST, None, None).0,
                    HTTRANSPARENT as isize
                );
            }
            let mut affinity = 0;
            GetWindowDisplayAffinity(hwnd, &mut affinity)?;
            assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE.0);
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            assert_eq!(ex & WS_EX_TRANSPARENT.0, 0);
            assert_ne!(ex & WS_EX_TOPMOST.0, 0);
            assert_ne!(ex & WS_EX_NOACTIVATE.0, 0);
            assert_eq!(
                SendMessageW(hwnd, WM_MOUSEACTIVATE, None, None).0,
                MA_NOACTIVATE as isize
            );
            assert!(
                ScrollTarget {
                    hwnd,
                    root: hwnd,
                    process: GetCurrentProcessId()
                }
                .validate()
                .is_err()
            );
        }
        drop(hud);
        assert!(!unsafe { IsWindow(Some(hwnd)).as_bool() });
        for layer in layers {
            assert!(!unsafe { IsWindow(Some(layer)).as_bool() });
        }
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn hud_native_message_pump_dispatches_every_clickable_control() -> Result<()> {
        let _desktop = crate::pin_window::NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        for control in HUD_CONTROLS {
            let hud = LongShotHud::new(
                Rect {
                    x: 20.,
                    y: 20.,
                    width: 300.,
                    height: 200.,
                },
                &viewport(0, Axis::Vertical),
                ScrollMode::Automatic,
            )?;
            let bounds = control.bounds(hud.state.borrow().scale);
            let x = (bounds.x + bounds.width / 2.) as u16;
            let y = (bounds.y + bounds.height / 2.) as u16;
            let pointer = LPARAM((u32::from(x) | (u32::from(y) << 16)) as isize);
            unsafe {
                PostMessageW(Some(hud.window.0), WM_LBUTTONDOWN, WPARAM(0), pointer)?;
                PostMessageW(Some(hud.window.0), WM_LBUTTONUP, WPARAM(0), pointer)?;
            }
            let cancel = AtomicBool::new(false);
            hud.pump(
                &mut ShortcutLatch::new(HudKeys::read()),
                Duration::ZERO,
                &cancel,
            )?;
            match control.command() {
                HudCommand::TogglePause => {
                    assert_eq!(hud.state.borrow().controls.mode, ScrollMode::Manual)
                }
                HudCommand::Finish(action) => {
                    assert_eq!(hud.state.borrow().controls.action, Some(action))
                }
            }
            assert_eq!(
                cancel.load(Ordering::Acquire),
                control == HudControl::Cancel
            );
        }
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn hud_ignores_mouse_release_without_matching_press_and_accepts_cancel_while_paused()
    -> Result<()> {
        let _desktop = crate::pin_window::NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let hud = LongShotHud::new(
            Rect {
                x: 20.,
                y: 20.,
                width: 300.,
                height: 200.,
            },
            &viewport(0, Axis::Vertical),
            ScrollMode::Automatic,
        )?;
        let bounds = HudControl::Copy.bounds(hud.state.borrow().scale);
        let x = (bounds.x + bounds.width / 2.) as u16;
        let y = (bounds.y + bounds.height / 2.) as u16;
        let pointer = LPARAM((u32::from(x) | (u32::from(y) << 16)) as isize);
        unsafe {
            SendMessageW(hud.window.0, WM_LBUTTONUP, None, Some(pointer));
            SendMessageW(hud.window.0, WM_LBUTTONDOWN, None, Some(pointer));
            SendMessageW(hud.window.0, WM_LBUTTONUP, None, Some(LPARAM(0)));
        }
        assert_eq!(hud.state.borrow().controls.action, None);
        hud.state
            .borrow_mut()
            .controls
            .apply(HudCommand::TogglePause);
        let cancel = AtomicBool::new(true);
        hud.pump(
            &mut ShortcutLatch::new(HudKeys::read()),
            Duration::ZERO,
            &cancel,
        )?;
        assert_eq!(
            hud.state.borrow().controls.action,
            Some(LongShotAction::Cancel)
        );
        Ok(())
    }

    #[test]
    fn registered_hotkeys_avoid_poll_duplicates_respect_grace_and_fallback_on_conflict() {
        let mut all = RegisteredHotkeys::default();
        for hotkey in HUD_HOTKEYS {
            assert_eq!(HudHotkey::from_id(hotkey.id() as usize), Some(hotkey));
            all.set(hotkey);
        }
        assert_eq!(HudHotkey::from_id(0), None);
        assert_eq!(HudHotkey::from_id(99), None);

        let defaults = HudKeys::default();
        for (hotkey, keys) in [
            (
                HudHotkey::Escape,
                HudKeys {
                    escape: true,
                    ..defaults
                },
            ),
            (
                HudHotkey::Enter,
                HudKeys {
                    enter: true,
                    ..defaults
                },
            ),
            (
                HudHotkey::Space,
                HudKeys {
                    space: true,
                    ..defaults
                },
            ),
            (
                HudHotkey::CtrlS,
                HudKeys {
                    control: true,
                    s: true,
                    ..defaults
                },
            ),
            (
                HudHotkey::F2,
                HudKeys {
                    f2: true,
                    ..defaults
                },
            ),
        ] {
            let mut latch = ShortcutLatch::new(defaults);
            assert_eq!(latch.hotkey(Duration::from_millis(199), hotkey, all), None);
            assert_eq!(
                latch.hotkey(Duration::from_millis(200), hotkey, all),
                Some(hotkey.command())
            );
            assert_eq!(latch.poll_with(Duration::from_millis(200), keys, all), None);
            assert!(latch.previous.blocks_scroll());
        }

        let mut latch = ShortcutLatch::new(defaults);
        assert_eq!(
            latch.poll_with(
                Duration::from_millis(200),
                HudKeys {
                    right_button: true,
                    ..defaults
                },
                all,
            ),
            Some(HudCommand::Finish(LongShotAction::Copy))
        );

        let mut without_f2 = all;
        without_f2.f2 = false;
        let mut latch = ShortcutLatch::new(defaults);
        assert_eq!(
            latch.hotkey(Duration::from_millis(200), HudHotkey::F2, without_f2),
            None
        );
        assert_eq!(
            latch.poll_with(
                Duration::from_millis(200),
                HudKeys {
                    f2: true,
                    ..defaults
                },
                without_f2,
            ),
            Some(HudCommand::Finish(LongShotAction::Pin))
        );
        for combo in [
            HudKeys {
                enter: true,
                shift: true,
                ..defaults
            },
            HudKeys {
                s: true,
                control: true,
                shift: true,
                ..defaults
            },
            HudKeys {
                f2: true,
                control: true,
                ..defaults
            },
        ] {
            let mut latch = ShortcutLatch::new(defaults);
            assert_eq!(
                latch.poll_with(Duration::from_secs(1), combo, without_f2),
                None
            );
        }
    }

    #[test]
    fn manual_finish_settles_bounded_while_auto_and_cancel_finish_immediately() -> Result<()> {
        for action in [
            LongShotAction::Save,
            LongShotAction::Copy,
            LongShotAction::Pin,
        ] {
            let cancel = AtomicBool::new(false);
            let mut auto = FinishSettle::default();
            assert_eq!(
                auto.decide(
                    Duration::from_secs(1),
                    ScrollMode::Automatic,
                    &cancel,
                    Some(action),
                ),
                FinishDecision::Finish(action)
            );

            let mut manual = FinishSettle::default();
            assert_eq!(
                manual.decide(
                    Duration::from_millis(1000),
                    ScrollMode::Manual,
                    &cancel,
                    Some(action),
                ),
                FinishDecision::Settle
            );
            assert_eq!(
                manual.decide(
                    Duration::from_millis(1199),
                    ScrollMode::Manual,
                    &cancel,
                    Some(action),
                ),
                FinishDecision::Settle
            );
            assert_eq!(
                manual.decide(
                    Duration::from_millis(1200),
                    ScrollMode::Manual,
                    &cancel,
                    Some(action),
                ),
                FinishDecision::Finish(action)
            );

            let mut cancelling = FinishSettle::default();
            assert_eq!(
                cancelling.decide(
                    Duration::from_millis(1000),
                    ScrollMode::Manual,
                    &cancel,
                    Some(action),
                ),
                FinishDecision::Settle
            );
            assert_eq!(
                cancelling.decide(
                    Duration::from_millis(1020),
                    ScrollMode::Manual,
                    &cancel,
                    Some(LongShotAction::Cancel),
                ),
                FinishDecision::Finish(LongShotAction::Cancel)
            );
            assert!(cancel.load(Ordering::Acquire));
        }

        let mut controls = CaptureControls::new(&viewport(0, Axis::Vertical), ScrollMode::Manual);
        controls.apply(HudCommand::Finish(LongShotAction::Save));
        controls.apply(HudCommand::Finish(LongShotAction::Copy));
        controls.apply(HudCommand::TogglePause);
        assert_eq!(controls.action, Some(LongShotAction::Save));
        assert_eq!(controls.mode, ScrollMode::Manual);
        controls.apply(HudCommand::Finish(LongShotAction::Cancel));
        assert_eq!(controls.action, Some(LongShotAction::Cancel));
        Ok(())
    }

    #[test]
    #[cfg(windows)]
    fn hud_registers_hotkeys_pumps_after_grace_and_unregisters_on_drop() -> Result<()> {
        let _desktop = crate::pin_window::NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let hud = LongShotHud::new(
            Rect {
                x: 20.,
                y: 20.,
                width: 300.,
                height: 200.,
            },
            &viewport(0, Axis::Vertical),
            ScrollMode::Manual,
        )?;
        let registered = hud.hotkeys.registered;
        if let Some(hotkey) = HUD_HOTKEYS
            .into_iter()
            .find(|&hotkey| registered.contains(hotkey))
        {
            let (modifiers, vk) = hotkey.spec();
            let probe = unsafe { RegisterHotKey(None, 100, modifiers, u32::from(vk.0)) };
            if probe.is_ok() {
                unsafe {
                    let _ = UnregisterHotKey(None, 100);
                }
            }
            assert!(probe.is_err());

            let cancel = AtomicBool::new(false);
            let mut shortcuts = ShortcutLatch::new(HudKeys::read());
            unsafe {
                PostMessageW(
                    Some(hud.window.0),
                    WM_HOTKEY,
                    WPARAM(hotkey.id() as usize),
                    LPARAM(0),
                )?;
            }
            hud.pump(&mut shortcuts, Duration::from_millis(199), &cancel)?;
            assert_eq!(hud.state.borrow().controls.mode, ScrollMode::Manual);
            assert_eq!(hud.state.borrow().controls.action, None);

            unsafe {
                PostMessageW(
                    Some(hud.window.0),
                    WM_HOTKEY,
                    WPARAM(hotkey.id() as usize),
                    LPARAM(0),
                )?;
            }
            hud.pump(&mut shortcuts, Duration::from_millis(200), &cancel)?;
            match hotkey.command() {
                HudCommand::TogglePause => {
                    assert_eq!(hud.state.borrow().controls.mode, ScrollMode::Automatic);
                }
                HudCommand::Finish(action) => {
                    assert_eq!(hud.state.borrow().controls.action, Some(action));
                }
            }
        }
        drop(hud);
        for hotkey in HUD_HOTKEYS {
            if registered.contains(hotkey) {
                let (modifiers, vk) = hotkey.spec();
                let reacquired =
                    unsafe { RegisterHotKey(None, 100 + hotkey.id(), modifiers, u32::from(vk.0)) };
                if reacquired.is_ok() {
                    unsafe {
                        let _ = UnregisterHotKey(None, 100 + hotkey.id());
                    }
                }
                assert!(reacquired.is_ok());
            }
        }
        Ok(())
    }

    #[test]
    fn viewport_position_and_preview_indicator_track_growth_review_and_prepend_both_axes()
    -> Result<()> {
        let thumb = Rect {
            x: 10.,
            y: 20.,
            width: 120.,
            height: 200.,
        };
        for axis in [Axis::Vertical, Axis::Horizontal] {
            let mut shot = LongShot::new(viewport(20, axis), axis, false)?;
            let initial = shot.viewport_position();
            assert_eq!(
                initial,
                ViewportPosition {
                    axis,
                    offset: 0,
                    viewport: 64,
                    total: 64,
                }
            );
            assert!(!initial.is_reviewing());
            assert_eq!(preview_viewport_rect(thumb, initial, 6.), thumb);

            assert_eq!(
                shot.push(viewport(40, axis))?,
                StitchUpdate::Advanced { pixels: 20 }
            );
            assert_eq!(shot.last_observation(), FrameObservation::Grew);
            let grown = shot.viewport_position();
            assert_eq!(
                grown,
                ViewportPosition {
                    axis,
                    offset: 20,
                    viewport: 64,
                    total: 84,
                }
            );
            assert!(!grown.is_reviewing());
            let grown_rect = preview_viewport_rect(thumb, grown, 6.);
            match axis {
                Axis::Vertical => {
                    assert!(
                        (grown_rect.y + grown_rect.height - (thumb.y + thumb.height)).abs() < 1e-6
                    );
                    assert!(grown_rect.y > thumb.y);
                }
                Axis::Horizontal => {
                    assert!(
                        (grown_rect.x + grown_rect.width - (thumb.x + thumb.width)).abs() < 1e-6
                    );
                    assert!(grown_rect.x > thumb.x);
                }
            }

            assert_eq!(
                shot.push(viewport(25, axis))?,
                StitchUpdate::RolledBack { pixels: 15 }
            );
            assert_eq!(shot.last_observation(), FrameObservation::Reviewed);
            let reviewed = shot.viewport_position();
            assert_eq!(reviewed.offset, 5);
            assert_eq!(reviewed.total, 84);
            assert!(reviewed.is_reviewing());
            let review_rect = preview_viewport_rect(thumb, reviewed, 6.);
            match axis {
                Axis::Vertical => {
                    assert!(review_rect.y > thumb.y);
                    assert!(review_rect.y + review_rect.height < thumb.y + thumb.height);
                }
                Axis::Horizontal => {
                    assert!(review_rect.x > thumb.x);
                    assert!(review_rect.x + review_rect.width < thumb.x + thumb.width);
                }
            }

            assert_eq!(
                shot.push(viewport(0, axis))?,
                StitchUpdate::RolledBack { pixels: 25 }
            );
            assert_eq!(shot.last_observation(), FrameObservation::Grew);
            let prepended = shot.viewport_position();
            assert_eq!(prepended.offset, 0);
            assert_eq!(prepended.total, 104);
            let prepend_rect = preview_viewport_rect(thumb, prepended, 6.);
            match axis {
                Axis::Vertical => assert!((prepend_rect.y - thumb.y).abs() < 1e-6),
                Axis::Horizontal => assert!((prepend_rect.x - thumb.x).abs() < 1e-6),
            }

            let tiny_vp = ViewportPosition {
                axis,
                offset: 19_900,
                viewport: 100,
                total: 20_000,
            };
            let clamped = preview_viewport_rect(thumb, tiny_vp, 6.);
            match axis {
                Axis::Vertical => {
                    assert!((clamped.height - 6.).abs() < 1e-6);
                    assert!(
                        clamped.y >= thumb.y
                            && clamped.y + clamped.height <= thumb.y + thumb.height + 1e-6
                    );
                }
                Axis::Horizontal => {
                    assert!((clamped.width - 6.).abs() < 1e-6);
                    assert!(
                        clamped.x >= thumb.x
                            && clamped.x + clamped.width <= thumb.x + thumb.width + 1e-6
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn match_lost_requires_consecutive_failures_distinct_from_stationary_and_clears_on_recovery()
    -> Result<()> {
        let mut shot = LongShot::new(viewport(0, Axis::Vertical), Axis::Vertical, false)?;
        let mut controls =
            CaptureControls::new_with_axis(shot.image(), Axis::Vertical, ScrollMode::Manual);
        assert_eq!(controls.status, StitchStatus::Ready);

        // Grow by 20px
        let update = shot.push(viewport(20, Axis::Vertical))?;
        controls.captured_with(
            shot.image(),
            update,
            shot.last_observation(),
            shot.viewport_position(),
            false,
            10,
        );
        assert_eq!(controls.status, StitchStatus::Growing);
        assert_eq!(controls.segments, 2);
        let saved_pixels = shot.image().pixels.clone();

        // Stationary screen must never be misclassified as lost match
        for _ in 0..3 {
            let update = shot.push(viewport(20, Axis::Vertical))?;
            assert_eq!(update, StitchUpdate::Unchanged);
            assert_eq!(shot.last_observation(), FrameObservation::Stationary);
            controls.captured_with(
                shot.image(),
                update,
                shot.last_observation(),
                shot.viewport_position(),
                false,
                10,
            );
            assert_eq!(controls.status, StitchStatus::Stationary);
            assert_eq!(controls.lost_match_streak, 0);
        }

        // Single transient unmatched frame keeps previous reference without warning
        let update = shot.push(viewport(200, Axis::Vertical))?;
        assert_eq!(update, StitchUpdate::Unchanged);
        assert_eq!(shot.last_observation(), FrameObservation::MatchLost);
        assert_eq!(shot.image().pixels, saved_pixels);
        controls.captured_with(
            shot.image(),
            update,
            shot.last_observation(),
            shot.viewport_position(),
            false,
            10,
        );
        assert_eq!(controls.lost_match_streak, 1);
        assert_eq!(controls.status, StitchStatus::Stationary);

        // Second consecutive unmatched frame triggers restrained amber guidance
        let blank = CapturedImage {
            width: 64,
            height: 64,
            pixels: vec![255; 64 * 64 * 4],
        };
        let update = shot.push(blank)?;
        assert_eq!(update, StitchUpdate::Unchanged);
        assert_eq!(shot.last_observation(), FrameObservation::MatchLost);
        assert_eq!(shot.image().pixels, saved_pixels);
        controls.captured_with(
            shot.image(),
            update,
            shot.last_observation(),
            shot.viewport_position(),
            false,
            10,
        );
        assert_eq!(controls.lost_match_streak, 2);
        assert_eq!(controls.status, StitchStatus::MatchLost);
        assert_eq!(
            hud_hint_text(ScrollMode::Manual, controls.status, true),
            "往回滚一点，再慢慢往下"
        );

        // An idle auto tick does not falsely clear an active MatchLost warning
        controls.captured_with(
            shot.image(),
            StitchUpdate::Unchanged,
            FrameObservation::IdleTick,
            shot.viewport_position(),
            false,
            10,
        );
        assert_eq!(controls.status, StitchStatus::MatchLost);

        // Scrolling back to overlap the preserved previous viewport clears MatchLost
        let update = shot.push(viewport(35, Axis::Vertical))?;
        assert_eq!(update, StitchUpdate::Advanced { pixels: 15 });
        assert_eq!(shot.last_observation(), FrameObservation::Grew);
        controls.captured_with(
            shot.image(),
            update,
            shot.last_observation(),
            shot.viewport_position(),
            false,
            10,
        );
        assert_eq!(controls.lost_match_streak, 0);
        assert_eq!(controls.status, StitchStatus::Growing);
        assert_eq!(controls.segments, 3);
        assert_eq!(shot.image().height, 99);
        Ok(())
    }

    #[test]
    fn review_and_readvance_distinguish_reviewing_from_growing_without_inflating_segments()
    -> Result<()> {
        let mut shot = LongShot::new(viewport(0, Axis::Vertical), Axis::Vertical, false)?;
        let mut controls =
            CaptureControls::new_with_axis(shot.image(), Axis::Vertical, ScrollMode::Manual);
        let feed =
            |shot: &mut LongShot, controls: &mut CaptureControls, offset: u32| -> Result<()> {
                let update = shot.push(viewport(offset, Axis::Vertical))?;
                controls.captured_with(
                    shot.image(),
                    update,
                    shot.last_observation(),
                    shot.viewport_position(),
                    false,
                    10,
                );
                Ok(())
            };

        feed(&mut shot, &mut controls, 20)?;
        assert_eq!(
            (controls.status, controls.segments, shot.image().height),
            (StitchStatus::Growing, 2, 84)
        );

        // Roll back inside captured range -> Reviewing, no extra segment
        feed(&mut shot, &mut controls, 5)?;
        assert_eq!(
            (controls.status, controls.segments, shot.image().height),
            (StitchStatus::Reviewing, 2, 84)
        );

        // Scroll forward again within captured range -> still Reviewing, no duplicate content
        feed(&mut shot, &mut controls, 15)?;
        assert_eq!(
            (controls.status, controls.segments, shot.image().height),
            (StitchStatus::Reviewing, 2, 84)
        );

        // Stationary while still inside captured range stays Reviewing
        feed(&mut shot, &mut controls, 15)?;
        assert_eq!(
            (controls.status, controls.segments, shot.image().height),
            (StitchStatus::Reviewing, 2, 84)
        );

        // Advance past prior extent -> Growing again
        feed(&mut shot, &mut controls, 35)?;
        assert_eq!(
            (controls.status, controls.segments, shot.image().height),
            (StitchStatus::Growing, 3, 99)
        );
        Ok(())
    }

    #[test]
    fn hud_button_layout_is_compact_disjoint_and_matches_hit_area_at_high_dpi() {
        for scale in [1.0, 1.25, 1.5, 2.0, 2.5] {
            let panel = Rect {
                x: 0.,
                y: 0.,
                width: (HUD_WIDTH * scale).ceil(),
                height: (HUD_HEIGHT * scale).ceil(),
            };
            let rects: Vec<Rect> = HUD_CONTROLS.into_iter().map(|c| c.bounds(scale)).collect();
            for (i, (&control, &rect)) in HUD_CONTROLS.iter().zip(&rects).enumerate() {
                assert!(rect.x >= 0. && rect.y >= 0.);
                assert!(rect.x + rect.width <= panel.width);
                assert!(rect.y + rect.height <= panel.height);
                for (j, &other) in rects.iter().enumerate() {
                    if i != j {
                        assert!(rect.intersection(other).is_none());
                    }
                }
                for point in [
                    Point {
                        x: rect.x + 1.,
                        y: rect.y + 1.,
                    },
                    Point {
                        x: rect.x + rect.width - 1.,
                        y: rect.y + rect.height - 1.,
                    },
                    Point {
                        x: rect.x + rect.width / 2.,
                        y: rect.y + rect.height / 2.,
                    },
                ] {
                    assert_eq!(hud_hit(scale, point), Some(control));
                }
            }
            let work = Rect {
                x: 0.,
                y: 0.,
                width: 1920.,
                height: 1080.,
            };
            assert!(hud_bounds(work, work, scale).intersection(work).is_some());
        }
    }
}

#[cfg(test)]
mod stitch_tests;
