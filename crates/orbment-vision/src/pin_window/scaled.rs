use super::{CapturedImage, premultiply_bgra};

const PENETRATE_BORDER: [u8; 4] = [0, 130, 255, 255];
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct View {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[inline(always)]
fn nearest_index(coord: u64, src_len: u32, full_len: u32) -> usize {
    ((coord * 2 + 1) * u64::from(src_len) / (u64::from(full_len) * 2)).min(u64::from(src_len - 1))
        as usize
}

fn draw_border(pixels: &mut [[u8; 4]], full: (u32, u32), view: View) {
    let left = 3u32.saturating_sub(view.x).min(view.width) as usize;
    let right = full
        .0
        .saturating_sub(3)
        .saturating_sub(view.x)
        .min(view.width) as usize;
    let bottom = full.1.saturating_sub(3);
    if left == 0
        && right == view.width as usize
        && view.y >= 3
        && view.y.saturating_add(view.height) <= bottom
    {
        return;
    }
    for (vy, row) in pixels.chunks_exact_mut(view.width as usize).enumerate() {
        let gy = view.y.saturating_add(vy as u32);
        if gy < 3 || gy >= bottom {
            row.fill(PENETRATE_BORDER);
        } else {
            row[..left].fill(PENETRATE_BORDER);
            row[right..].fill(PENETRATE_BORDER);
        }
    }
}

pub(super) fn preview(
    src: &CapturedImage,
    full: (u32, u32),
    view: View,
    penetrate: bool,
    dst: &mut [u8],
) {
    let (src_w, src_h) = (src.width as usize, src.height as usize);
    let (view_w, view_h) = (view.width as usize, view.height as usize);
    if src_w == 0 || src_h == 0 || full.0 == 0 || full.1 == 0 || view_w == 0 || view_h == 0 {
        return;
    }
    assert!(src.pixels.len() >= src_w * src_h * 4);
    assert_eq!(dst.len(), view_w * view_h * 4);

    let src_px = src.pixels.as_chunks::<4>().0;
    let dst_px = dst.as_chunks_mut::<4>().0;
    let x_map: Vec<usize> = (0..view_w)
        .map(|vx| nearest_index(u64::from(view.x) + vx as u64, src.width, full.0))
        .collect();
    let mut prev_sy = None;
    for vy in 0..view_h {
        let sy = nearest_index(u64::from(view.y) + vy as u64, src.height, full.1);
        let row_start = vy * view_w;
        if prev_sy == Some(sy) {
            dst_px.copy_within(row_start - view_w..row_start, row_start);
            continue;
        }
        prev_sy = Some(sy);
        let src_row = &src_px[sy * src_w..(sy + 1) * src_w];
        for (out, &sx) in dst_px[row_start..row_start + view_w].iter_mut().zip(&x_map) {
            *out = premultiply_bgra(src_row[sx]);
        }
    }
    if penetrate {
        draw_border(dst_px, full, view);
    }
}

// Match image::imageops::resize(Triangle) in full-image coordinates. Avoid
// allocating either the full zoomed image or the full f32 intermediate.
struct Tap {
    start: usize,
    weights: Vec<f32>,
}

fn axis(src: u32, full: u32, offset: u32, count: u32) -> Vec<Tap> {
    let ratio = src as f32 / full as f32;
    let support = ratio.max(1.);
    (offset..offset + count)
        .map(|out| {
            let pos = (out as f32 + 0.5) * ratio;
            let start = ((pos - support).floor() as u32).min(src - 1);
            let end = ((pos + support).ceil() as u32).clamp(start + 1, src);
            let mut weights = (start..end)
                .map(|i| (1. - ((i as f32 - (pos - 0.5)) / support).abs()).max(0.))
                .collect::<Vec<_>>();
            let sum: f32 = weights.iter().sum();
            for w in &mut weights {
                *w /= sum;
            }
            Tap {
                start: start as usize,
                weights,
            }
        })
        .collect()
}

pub(super) fn refined(
    src: &CapturedImage,
    full: (u32, u32),
    view: View,
    penetrate: bool,
) -> CapturedImage {
    let (width, height) = (view.width, view.height);
    let mut pixels = vec![0; width as usize * height as usize * 4];
    let output = pixels.as_chunks_mut::<4>().0;
    let input = src.pixels.as_chunks::<4>().0;
    let src_stride = src.width as usize;
    let rows = output.chunks_exact_mut(width as usize);
    if full == (src.width, src.height) {
        for (y, row) in rows.enumerate() {
            let i = (view.y as usize + y) * src_stride + view.x as usize;
            row.copy_from_slice(&input[i..i + row.len()]);
        }
    } else {
        let cols = axis(src.width, full.0, view.x, width);
        let top = axis(src.height, full.1, view.y, height);
        let left = cols[0].start;
        let last = &cols[cols.len() - 1];
        let len = last.start + last.weights.len() - left;
        // Keep fractions through both passes. Rounding the intermediate row
        // makes the same edge change color as a pin moves across monitors.
        let mut tmp = vec![[0f32; 4]; len];
        for (y, row) in top.iter().zip(rows) {
            tmp.fill([0.; 4]);
            for (i, &w) in y.weights.iter().enumerate() {
                if w == 0. {
                    continue;
                }
                let start = (y.start + i) * src_stride + left;
                for (dst, src) in tmp.iter_mut().zip(&input[start..start + len]) {
                    for c in 0..4 {
                        dst[c] += f32::from(src[c]) * w;
                    }
                }
            }
            for (x, dst) in cols.iter().zip(row) {
                let mut sum = [0f32; 4];
                for (p, &w) in tmp[x.start - left..].iter().zip(&x.weights) {
                    for c in 0..4 {
                        sum[c] += p[c] * w;
                    }
                }
                *dst = sum.map(|v| v.round() as u8);
            }
        }
    }
    if penetrate {
        draw_border(output, full, view);
    }
    CapturedImage {
        width,
        height,
        pixels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic(width: u32, height: u32) -> CapturedImage {
        let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height {
            for x in 0..width {
                let a = [0, 64, 128, 200, 255][(x as usize + y as usize * 3) % 5];
                pixels.extend_from_slice(&[
                    ((x * 19 + y * 7) % 256) as u8,
                    ((x * 5 + y * 29) % 256) as u8,
                    ((x * 31 + y * 13) % 256) as u8,
                    a,
                ]);
            }
        }
        CapturedImage {
            width,
            height,
            pixels,
        }
    }

    fn on_border(gx: u32, gy: u32, full: (u32, u32)) -> bool {
        gx < 3 || gy < 3 || gx >= full.0.saturating_sub(3) || gy >= full.1.saturating_sub(3)
    }

    fn reference_refined(
        src: &CapturedImage,
        full: (u32, u32),
        view: View,
        penetrate: bool,
    ) -> Vec<u8> {
        let buf = image::ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(
            src.width,
            src.height,
            &src.pixels,
        )
        .unwrap();
        let raw =
            image::imageops::resize(&buf, full.0, full.1, image::imageops::FilterType::Triangle)
                .into_raw();
        let px = raw.as_chunks::<4>().0;
        let mut out = Vec::with_capacity(view.width as usize * view.height as usize * 4);
        for vy in 0..view.height {
            for vx in 0..view.width {
                let (gx, gy) = (view.x + vx, view.y + vy);
                let p = if penetrate && on_border(gx, gy, full) {
                    PENETRATE_BORDER
                } else {
                    px[gy as usize * full.0 as usize + gx as usize]
                };
                out.extend_from_slice(&p);
            }
        }
        out
    }

    #[test]
    fn viewport_pixels_match_full_image_and_keep_alpha_and_true_edges() {
        let src = synthetic(53, 41);
        for (full, (x, y, width, height)) in [
            ((23, 19), (5, 4, 13, 11)),
            ((23, 19), (0, 0, 10, 8)),
            ((53, 41), (7, 9, 21, 17)),
            ((137, 109), (40, 30, 50, 40)),
            ((424, 328), (380, 290, 44, 38)),
            ((140, 19), (30, 2, 40, 12)),
            ((19, 140), (1, 100, 18, 40)),
            ((1, 1), (0, 0, 1, 1)),
        ] {
            let view = View {
                x,
                y,
                width,
                height,
            };
            for penetrate in [false, true] {
                let expected = reference_refined(&src, full, view, penetrate);
                assert_eq!(refined(&src, full, view, penetrate).pixels, expected);
                let mut buf = vec![0; width as usize * height as usize * 4];
                preview(&src, full, view, penetrate, &mut buf);
                for (i, &pixel) in buf.as_chunks::<4>().0.iter().enumerate() {
                    let (gx, gy) = (x + i as u32 % width, y + i as u32 / width);
                    let sx = ((gx as f64 + 0.5) * src.width as f64 / full.0 as f64) as u32;
                    let sy = ((gy as f64 + 0.5) * src.height as f64 / full.1 as f64) as u32;
                    let sample = src.pixels.as_chunks::<4>().0[(sy * src.width + sx) as usize];
                    assert_eq!(
                        pixel,
                        if penetrate && on_border(gx, gy, full) {
                            PENETRATE_BORDER
                        } else {
                            premultiply_bgra(sample)
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn huge_view_does_not_allocate_the_whole_image_or_draw_a_false_border() {
        let src = CapturedImage {
            width: 1,
            height: 1,
            pixels: vec![20, 130, 240, 128],
        };
        let full = (30_720, 17_280);
        let area = View {
            x: 24_000,
            y: 14_000,
            width: 48,
            height: 32,
        };
        let small = refined(&src, full, area, true);
        assert_eq!(small.pixels.len(), 48 * 32 * 4);
        assert!(
            small
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| p == &[20, 130, 240, 128])
        );
    }
}
