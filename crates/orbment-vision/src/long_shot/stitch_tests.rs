use super::*;

const VIEW: u32 = 64;
const CROSS: u32 = 32;

// Render either one viewport or the full expected result independently.
// A fixed toolbar and footer belong only at the outer edges.
fn page(axis: Axis, start: u32, length: u32) -> CapturedImage {
    let (width, height) = match axis {
        Axis::Vertical => (CROSS, length),
        Axis::Horizontal => (length, CROSS),
    };
    let mut pixels = Vec::new();
    for y in 0..height {
        for x in 0..width {
            let (line, col) = match axis {
                Axis::Vertical => (y, x),
                Axis::Horizontal => (x, y),
            };
            let row = if line < 11 {
                10000 + line
            } else if line >= length - 7 {
                20000 + length - line
            } else {
                start + line
            };
            let seed = (row * CROSS + col).wrapping_mul(0x9e3779b9);
            let value = ((seed ^ seed.rotate_left(13)).wrapping_mul(0x85ebca6b) >> 24) as u8;
            pixels.extend_from_slice(&[value, value, value, 255]);
        }
    }
    CapturedImage {
        width,
        height,
        pixels,
    }
}

#[test]
fn review_resume_and_prepend_preserve_exact_pixels() -> Result<()> {
    for axis in [Axis::Vertical, Axis::Horizontal] {
        for crop in [false, true] {
            let mut shot = LongShot::new(page(axis, 12, VIEW), axis, crop)?;
            let mut start = 12;
            let mut furthest = 12;
            let mut previous = 12;
            for offset in [27, 44, 26, 15, 15, 34, 51, 33, 13, 3, 20, 39, 55] {
                let update = shot.push(page(axis, offset, VIEW))?;
                let expected = match offset.cmp(&previous) {
                    std::cmp::Ordering::Less => StitchUpdate::RolledBack {
                        pixels: previous - offset,
                    },
                    std::cmp::Ordering::Greater => StitchUpdate::Advanced {
                        pixels: offset - previous,
                    },
                    std::cmp::Ordering::Equal => StitchUpdate::Unchanged,
                };
                assert_eq!(update, expected, "{axis:?} crop={crop} offset={offset}");
                previous = offset;
                start = start.min(offset);
                furthest = if crop { offset } else { furthest.max(offset) };
                let expected = page(axis, start, VIEW + furthest - start);
                assert!(
                    shot.image().pixels == expected.pixels,
                    "{axis:?} crop={crop} offset={offset}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn bad_and_over_budget_frames_keep_last_good_reference() -> Result<()> {
    for axis in [Axis::Vertical, Axis::Horizontal] {
        let first = page(axis, 0, VIEW);
        let mut shot = LongShot::new(first.clone(), axis, false)?;
        let malformed = CapturedImage {
            width: u32::MAX,
            height: u32::MAX,
            pixels: Vec::new(),
        };
        assert!(overlap_displacement(&malformed, &first, axis).is_err());
        assert!(shot.push(malformed).is_err());
        assert!(shot.push(page(axis, 0, VIEW - 1)).is_err());
        shot.max_pixels = ((VIEW + 10) * CROSS) as usize;
        assert!(shot.push(page(axis, 16, VIEW)).is_err());
        let mut blank = first.clone();
        blank.pixels.fill(255);
        assert_eq!(shot.push(blank)?, StitchUpdate::Unchanged);
        assert_eq!(shot.image().pixels, first.pixels);
        assert_eq!(
            shot.push(page(axis, 10, VIEW))?,
            StitchUpdate::Advanced { pixels: 10 }
        );
        assert_eq!(shot.image().pixels, page(axis, 0, VIEW + 10).pixels);
    }
    Ok(())
}

#[test]
fn vertical_append_reuses_capacity_across_sixty_steps() -> Result<()> {
    let axis = Axis::Vertical;
    let mut shot = LongShot::new(page(axis, 0, VIEW), axis, false)?;
    for step in 1..=60 {
        let capacity = shot.image().pixels.capacity();
        let ptr = shot.image().pixels.as_ptr();
        let offset = step * 9;
        assert_eq!(
            shot.push(page(axis, offset, VIEW))?,
            StitchUpdate::Advanced { pixels: 9 }
        );
        if shot.image().pixels.len() <= capacity {
            assert_eq!(shot.image().pixels.as_ptr(), ptr);
        }
        if matches!(step, 10 | 30 | 60) {
            assert!(shot.image().pixels == page(axis, 0, VIEW + offset).pixels);
        }
    }
    Ok(())
}

fn large_synthetic_page(
    axis: Axis,
    start: u32,
    length: u32,
    cross: u32,
    scrollbar_offset: Option<u32>,
    noise: i16,
) -> CapturedImage {
    let (width, height) = match axis {
        Axis::Vertical => (cross, length),
        Axis::Horizontal => (length, cross),
    };
    let header = 84;
    let footer = 64;
    let sidebar = 128;
    let scrollbar_width = 16;
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    for y in 0..height {
        for x in 0..width {
            let (line, col) = match axis {
                Axis::Vertical => (y, x),
                Axis::Horizontal => (x, y),
            };
            let value = if line < header {
                let bar = ((line * 3 + col / 12) % 29) as u8;
                52 + bar
            } else if line >= length - footer {
                let bar = (((length - line) * 5 + col / 16) % 23) as u8;
                64 + bar
            } else if col >= cross - scrollbar_width {
                if let Some(sb) = scrollbar_offset {
                    let track_span = (length - header - footer).saturating_sub(96).max(1);
                    let thumb_start = header + (sb / 3) % track_span;
                    if line >= thumb_start && line < thumb_start + 96 {
                        128
                    } else {
                        228
                    }
                } else {
                    228
                }
            } else if col < sidebar {
                let stripe = ((col / 16) % 2) as u8 * 14;
                234 - stripe
            } else {
                let doc_line = start + line;
                let doc_col = col - sidebar;
                let block = doc_line / 36;
                let in_block = doc_line % 36;
                if in_block == 0 || in_block == 35 {
                    206
                } else {
                    let seed = block.wrapping_mul(2_654_435_761)
                        ^ (doc_col / 10).wrapping_mul(2_246_822_519);
                    let glyph = (8..26).contains(&in_block)
                        && doc_col % 10 < 6
                        && seed.rotate_left(in_block) & (1 << (doc_col % 10)) != 0;
                    if glyph {
                        28 + ((seed >> 24) % 36) as u8
                    } else {
                        244 - ((block % 3) * 6) as u8
                    }
                }
            };
            let idx = ((y * width + x) * 4) as usize;
            let adjusted = if noise == 0 {
                value
            } else {
                let delta = if (y + x) % 2 == 0 { noise } else { -noise };
                (i16::from(value) + delta).clamp(0, 255) as u8
            };
            pixels[idx..idx + 4].copy_from_slice(&[adjusted, adjusted, adjusted, 255]);
        }
    }
    CapturedImage {
        width,
        height,
        pixels,
    }
}

#[test]
fn large_viewport_fixed_chrome_scrollbar_down_rollback_resume_exact_pixels() -> Result<()> {
    // 1280x900 triggers the two-stage fast path and verifies exact stitching across
    // forward, tiny step, rollback, zero-move, and re-scroll with fixed header/footer/sidebar.
    let view = 900;
    let cross = 1280;
    let mut shot = LongShot::new(
        large_synthetic_page(Axis::Vertical, 0, view, cross, None, 0),
        Axis::Vertical,
        false,
    )?;
    let mut previous = 0u32;
    let mut furthest = 0u32;
    for offset in [217u32, 400, 403, 262, 262, 527] {
        let frame = large_synthetic_page(Axis::Vertical, offset, view, cross, None, 0);
        let update = shot.push(frame)?;
        let expected_update = match offset.cmp(&previous) {
            std::cmp::Ordering::Greater => StitchUpdate::Advanced {
                pixels: offset - previous,
            },
            std::cmp::Ordering::Less => StitchUpdate::RolledBack {
                pixels: previous - offset,
            },
            std::cmp::Ordering::Equal => StitchUpdate::Unchanged,
        };
        assert_eq!(update, expected_update, "offset={offset}");
        previous = offset;
        furthest = furthest.max(offset);
    }
    let expected = large_synthetic_page(Axis::Vertical, 0, view + furthest, cross, None, 0);
    assert!(shot.image().pixels == expected.pixels);

    // Independent moving scrollbar thumb + capture noise must still recover exact shift.
    let f0 = large_synthetic_page(Axis::Vertical, 0, view, cross, Some(0), 0);
    let f1 = large_synthetic_page(Axis::Vertical, 217, view, cross, Some(217), 2);
    let f2 = large_synthetic_page(Axis::Vertical, 220, view, cross, Some(220), -2);
    let f3 = large_synthetic_page(Axis::Vertical, 79, view, cross, Some(79), 1);
    assert_eq!(overlap_displacement(&f0, &f1, Axis::Vertical)?, 217);
    assert_eq!(overlap_displacement(&f1, &f2, Axis::Vertical)?, 3);
    assert_eq!(overlap_displacement(&f2, &f3, Axis::Vertical)?, -141);
    assert_eq!(
        overlap_displacement(
            &f3,
            &large_synthetic_page(Axis::Vertical, 79, view, cross, Some(79), -2),
            Axis::Vertical
        )?,
        0
    );

    // Horizontal large viewport (900x640) also exercises the fast path in both directions.
    let h0 = large_synthetic_page(Axis::Horizontal, 0, 900, 640, Some(0), 0);
    let h1 = large_synthetic_page(Axis::Horizontal, 195, 900, 640, Some(195), 2);
    let h2 = large_synthetic_page(Axis::Horizontal, 60, 900, 640, Some(60), 0);
    assert_eq!(overlap_displacement(&h0, &h1, Axis::Horizontal)?, 195);
    assert_eq!(overlap_displacement(&h1, &h2, Axis::Horizontal)?, -135);
    Ok(())
}

#[test]
fn large_viewport_repeating_sparse_and_small_step_edge_cases() -> Result<()> {
    let length = 480u32;
    let cross = 640u32;

    // Repeating period-48 content on a large viewport must be rejected as ambiguous.
    let repeating = |offset: u32| {
        let mut pixels = Vec::with_capacity((cross * length * 4) as usize);
        for y in 0..length {
            for x in 0..cross {
                let phase = (y + offset) % 48;
                let value = (((phase * 29 + (x % 32) * 7) % 211) + 20) as u8;
                pixels.extend_from_slice(&[value, value, value, 255]);
            }
        }
        CapturedImage {
            width: cross,
            height: length,
            pixels,
        }
    };
    assert!(overlap_displacement(&repeating(0), &repeating(17), Axis::Vertical).is_err());

    // Unrelated jump beyond viewport and flat luminance shifts must fail cleanly.
    let base = large_synthetic_page(Axis::Vertical, 0, length, cross, None, 0);
    let jumped = large_synthetic_page(Axis::Vertical, 520, length, cross, None, 0);
    assert!(overlap_displacement(&base, &jumped, Axis::Vertical).is_err());
    let flat_a = CapturedImage {
        width: cross,
        height: length,
        pixels: vec![80; (cross * length * 4) as usize],
    };
    let flat_b = CapturedImage {
        width: cross,
        height: length,
        pixels: vec![110; (cross * length * 4) as usize],
    };
    assert!(overlap_displacement(&flat_a, &flat_b, Axis::Vertical).is_err());

    // Tiny +/-1 displacement on doubled scanlines at fast-path dimensions.
    let paired = |offset: u32| {
        let mut pixels = Vec::with_capacity((cross * length * 4) as usize);
        for y in 0..length {
            let along = (y + offset) / 2;
            for x in 0..cross {
                let value = ((along * 73 + x * 17 + along * along * 3) % 251) as u8;
                pixels.extend_from_slice(&[value, value, value, 255]);
            }
        }
        CapturedImage {
            width: cross,
            height: length,
            pixels,
        }
    };
    assert_eq!(
        overlap_displacement(&paired(0), &paired(1), Axis::Vertical)?,
        1
    );
    assert_eq!(
        overlap_displacement(&paired(1), &paired(0), Axis::Vertical)?,
        -1
    );

    // Sparse light/dark text with fixed header & footer and capture noise on both axes.
    for axis in [Axis::Vertical, Axis::Horizontal] {
        for dark in [false, true] {
            let sparse_doc = |offset: u32, noise: i16| {
                let (width, height) = match axis {
                    Axis::Vertical => (cross, length),
                    Axis::Horizontal => (length, cross),
                };
                let mut pixels = Vec::with_capacity((width * height * 4) as usize);
                for y in 0..height {
                    for x in 0..width {
                        let (line, col) = match axis {
                            Axis::Vertical => (y, x),
                            Axis::Horizontal => (x, y),
                        };
                        let value: u8 = if line < 48 || line >= length - 48 {
                            if dark { 42 } else { 220 }
                        } else {
                            let along = line + offset;
                            let row = along % 28;
                            let seed = (along / 28).wrapping_mul(2_654_435_761)
                                ^ (col / 10).wrapping_mul(2_246_822_519);
                            let ink = (32..cross - 32).contains(&col)
                                && (6..18).contains(&row)
                                && col % 10 < 6
                                && seed.rotate_left(row) & (1 << (col % 10)) != 0;
                            if ink ^ dark { 24 } else { 245 }
                        };
                        let delta = if (y + x) % 2 == 0 { noise } else { -noise };
                        let adjusted = (i16::from(value) + delta).clamp(0, 255) as u8;
                        pixels.extend_from_slice(&[adjusted, adjusted, adjusted, 255]);
                    }
                }
                CapturedImage {
                    width,
                    height,
                    pixels,
                }
            };
            let first = sparse_doc(0, 0);
            let next = sparse_doc(53, 2);
            let back = sparse_doc(19, 0);
            assert_eq!(overlap_displacement(&first, &next, axis)?, 53);
            assert_eq!(overlap_displacement(&next, &back, axis)?, -34);
        }
    }
    Ok(())
}

fn reference_compute_edges(values: &[u8], length: usize, cross: usize) -> Vec<u8> {
    let mut edges = vec![0u8; values.len()];
    for along in 0..length {
        for across in 0..cross {
            let row = along * cross;
            let v = values[row + across];
            let up = values[along.saturating_sub(1) * cross + across];
            let down = values[(along + 1).min(length - 1) * cross + across];
            let mut e = v.abs_diff(up).max(v.abs_diff(down));
            if cross > 1 {
                let left = values[row + across.saturating_sub(1)];
                let right = values[row + (across + 1).min(cross - 1)];
                e = e.max(v.abs_diff(left)).max(v.abs_diff(right));
            }
            edges[row + across] = e;
        }
    }
    edges
}

fn reference_compute_samples(edges: &[u8], length: usize, cross: usize) -> Vec<usize> {
    if length == 0 || cross == 0 {
        return Vec::new();
    }
    let along_step = (length / 96).max(1);
    let across_step = (cross / 96).max(1);
    let x_bins = cross.div_ceil(across_step);
    let mut samples = Vec::with_capacity(length.div_ceil(along_step) * x_bins);
    for along in (0..length).step_by(along_step) {
        let y_end = (along + along_step).min(length);
        for bin in 0..x_bins {
            let x0 = bin * across_step;
            let x1 = (x0 + across_step).min(cross);
            let mut best_idx = along * cross + x0;
            let mut best_edge = edges[best_idx];
            for y in along..y_end {
                let row_base = y * cross;
                for x in x0..x1 {
                    let idx = row_base + x;
                    let edge = edges[idx];
                    if edge > best_edge {
                        best_edge = edge;
                        best_idx = idx;
                    }
                }
            }
            samples.push(best_idx);
        }
    }
    samples.sort_unstable();
    samples
}

// Exhaustive unpruned reference matcher matching the original full-scan exact semantics.
fn reference_exhaustive_match(
    previous: &CapturedImage,
    next: &CapturedImage,
    axis: Axis,
) -> Result<(i32, u32)> {
    let prev_gray = GrayFrame::new(previous, axis);
    let next_gray = GrayFrame::new(next, axis);
    let (length, cross) = match axis {
        Axis::Vertical => (prev_gray.height, prev_gray.width),
        Axis::Horizontal => (prev_gray.width, prev_gray.height),
    };
    let length = i32::try_from(length)?;
    let length_usize = length as usize;
    let cross = cross as usize;
    let (first, last) = {
        let mut differences = prev_gray
            .pixels
            .iter()
            .zip(&next_gray.pixels)
            .map(|(p, n)| p.abs_diff(*n));
        let Some(first) = differences.position(|delta| delta > 10) else {
            return Ok((0, 0));
        };
        let last = differences
            .rposition(|delta| delta > 10)
            .map_or(first, |i| first + 1 + i);
        (first, last)
    };
    let previous_pixels = &prev_gray.pixels;
    let next_pixels = &next_gray.pixels;
    let prev_edges = reference_compute_edges(previous_pixels, length_usize, cross);
    let next_edges = reference_compute_edges(next_pixels, length_usize, cross);
    let prev_samples = reference_compute_samples(&prev_edges, length_usize, cross);
    let next_samples = reference_compute_samples(&next_edges, length_usize, cross);

    let mut dynamic = vec![0u8; previous_pixels.len()];
    let mut row_counts = vec![0u32; length_usize];
    let mut col_counts = vec![0u32; cross];
    for (along, row_count) in row_counts.iter_mut().enumerate() {
        let row_start = along * cross;
        let prev_row = &previous_pixels[row_start..row_start + cross];
        let next_row = &next_pixels[row_start..row_start + cross];
        let dyn_row = &mut dynamic[row_start..row_start + cross];
        let mut row_sum = 0u32;
        for (((&p, &n), d), col_count) in prev_row
            .iter()
            .zip(next_row)
            .zip(dyn_row)
            .zip(&mut col_counts)
        {
            let changed = u8::from(p.abs_diff(n) > 3);
            *d = changed;
            row_sum += u32::from(changed);
            *col_count += u32::from(changed);
        }
        *row_count = row_sum;
    }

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

    let prev_sample_edges: Vec<u8> = prev_samples.iter().map(|&i| prev_edges[i]).collect();
    let next_sample_edges: Vec<u8> = next_samples.iter().map(|&i| next_edges[i]).collect();
    let prev_prepared = build_prepared(
        &prev_samples,
        &prev_sample_edges,
        previous_pixels,
        next_pixels,
        &row_activity,
        &column_activity,
        cross,
    );
    let next_prepared = build_prepared(
        &next_samples,
        &next_sample_edges,
        next_pixels,
        previous_pixels,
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
    let min_count = (previous_pixels.len() / 4).clamp(4, 32);

    let score_reference = |shift: i32| -> Option<f64> {
        let start = shift.max(0) as usize;
        let stop = (length + shift.min(0)) as usize;
        let n_start = (-shift).max(0) as usize;
        let n_stop = (length - shift.max(0)) as usize;
        let shift_offset = shift as isize * cross as isize;
        let mut mismatches = 0.0;
        let mut weight_sum = 0.0;
        let mut sum = 0.0;
        let mut squared = 0.0;
        let mut count = 0usize;
        for s in &prev_prepared[prev_row_starts[start]..prev_row_starts[stop]] {
            let n = (s.index as isize - shift_offset) as usize;
            if s.is_dyn == 0 && dynamic[n] == 0 {
                continue;
            }
            let shifted = (s.along - shift) as usize;
            let row_weight = s.row_act.min(row_activity[shifted]) + inv_cross;
            let edge_weight = 1.0 + f64::from(s.edge.max(next_edges[n])) * (1.0 / 16.0);
            let weight = row_weight * s.col_act * edge_weight;
            count += 1;
            weight_sum += weight;
            let value = f64::from(s.value);
            sum += value * weight;
            squared += value * value * weight;
            if s.value.abs_diff(next_pixels[n]) > 10 {
                mismatches += weight;
            }
        }
        for s in &next_prepared[next_row_starts[n_start]..next_row_starts[n_stop]] {
            let p = (s.index as isize + shift_offset) as usize;
            if dynamic[p] == 0 && s.is_dyn == 0 {
                continue;
            }
            let along = (s.along + shift) as usize;
            let row_weight = row_activity[along].min(s.row_act) + inv_cross;
            let edge_weight = 1.0 + f64::from(prev_edges[p].max(s.edge)) * (1.0 / 16.0);
            let weight = row_weight * s.col_act * edge_weight;
            count += 1;
            weight_sum += weight;
            let p_val = previous_pixels[p];
            let value = f64::from(p_val);
            sum += value * weight;
            squared += value * value * weight;
            if p_val.abs_diff(s.value) > 10 {
                mismatches += weight;
            }
        }
        if count < min_count || weight_sum == 0.0 {
            return None;
        }
        let mean = sum / weight_sum;
        if squared / weight_sum - mean * mean < 9.0 {
            return None;
        }
        Some(mismatches / weight_sum)
    };

    let mut stationary = 1.0;
    let mut candidates = Vec::new();
    for shift in -effective_max_shift..=effective_max_shift {
        if let Some(ratio) = score_reference(shift) {
            if shift == 0 {
                stationary = ratio;
            }
            candidates.push((ratio, shift));
        }
    }
    let motion = finalize_motion(candidates, stationary, first, last, cross, length)?;
    Ok((motion.shift, motion.seam))
}

fn assert_matches_exhaustive(
    previous: &CapturedImage,
    next: &CapturedImage,
    axis: Axis,
    context: &str,
) {
    let mut p = GrayFrame::new(previous, axis);
    let mut n = GrayFrame::new(next, axis);
    let actual = match_frames(&mut p, &mut n, axis, None).map(|m| (m.shift, m.seam));
    let expected = reference_exhaustive_match(previous, next, axis);
    match (actual, expected) {
        (Ok(got), Ok(want)) => assert_eq!(got, want, "{context}"),
        (Err(_), Err(_)) => {}
        (got, want) => panic!("{context}: actual={got:?}, expected={want:?}"),
    }
}

#[test]
fn periodic_line_pitch_exhausted_promo_budget_matches_exhaustive_and_large_viewports() -> Result<()>
{
    // Steps that are multiples of the 36px line pitch produce many low-ratio periodic
    // coarse candidates and exhaust promo_budget; results must match exhaustive scoring.
    for axis in [Axis::Vertical, Axis::Horizontal] {
        let length = 720;
        let cross = 480;
        let base = large_synthetic_page(axis, 180, length, cross, Some(180), 0);
        for (target, noise) in [
            (360u32, 0i16), // +180 (5 * 36)
            (396, 2),       // +216 (6 * 36) with noise
            (36, -2),       // -144 (-4 * 36) rollback with noise
            (330, 0),       // +150 non-multiple step
            (180, 1),       // stationary with capture noise
            (920, 0),       // jumped beyond overlap -> Err
        ] {
            let next = large_synthetic_page(axis, target, length, cross, Some(target), noise);
            assert_matches_exhaustive(
                &base,
                &next,
                axis,
                &format!("{axis:?} target={target} noise={noise}"),
            );
            let expected_shift = target as i32 - 180;
            if target == 920 {
                assert!(overlap_displacement(&base, &next, axis).is_err());
                let mut shot = LongShot::new(base.clone(), axis, false)?;
                assert_eq!(shot.push(next.clone())?, StitchUpdate::Unchanged);
                assert!(shot.image().pixels == base.pixels);
                assert_eq!(
                    shot.push(large_synthetic_page(axis, 360, length, cross, Some(360), 0))?,
                    StitchUpdate::Advanced { pixels: 180 }
                );
            } else {
                assert_eq!(
                    overlap_displacement(&base, &next, axis)?,
                    expected_shift,
                    "{axis:?} target={target} noise={noise}"
                );
            }
        }
    }

    // 1280x2160 with 36px line pitch, 360px multiple step, 330px step, pause, rollback, resume.
    let view = 2160;
    let cross = 1280;
    let mut shot = LongShot::new(
        large_synthetic_page(Axis::Vertical, 0, view, cross, None, 0),
        Axis::Vertical,
        false,
    )?;
    let mut previous = 0u32;
    let mut furthest = 0u32;
    for offset in [360u32, 690, 690, 510, 870] {
        let frame = large_synthetic_page(Axis::Vertical, offset, view, cross, None, 0);
        let update = shot.push(frame)?;
        let expected_update = match offset.cmp(&previous) {
            std::cmp::Ordering::Greater => StitchUpdate::Advanced {
                pixels: offset - previous,
            },
            std::cmp::Ordering::Less => StitchUpdate::RolledBack {
                pixels: previous - offset,
            },
            std::cmp::Ordering::Equal => StitchUpdate::Unchanged,
        };
        assert_eq!(update, expected_update, "1280x2160 offset={offset}");
        previous = offset;
        furthest = furthest.max(offset);
    }
    let expected = large_synthetic_page(Axis::Vertical, 0, view + furthest, cross, None, 0);
    assert!(shot.image().pixels == expected.pixels);

    // Same 1280x2160 periodic 360px step with moving scrollbar and noise.
    let f0 = large_synthetic_page(Axis::Vertical, 0, view, cross, Some(0), 0);
    let f1 = large_synthetic_page(Axis::Vertical, 360, view, cross, Some(360), 2);
    assert_eq!(overlap_displacement(&f0, &f1, Axis::Vertical)?, 360);
    Ok(())
}

#[test]
fn bounded_scorer_preserves_exact_mathematical_invariants() -> Result<()> {
    let length = 720u32;
    let cross = 480u32;
    let img_a = large_synthetic_page(Axis::Vertical, 0, length, cross, Some(0), 0);
    let img_b = large_synthetic_page(Axis::Vertical, 180, length, cross, Some(180), 2);

    let mut prev_gray = GrayFrame::new(&img_a, Axis::Vertical);
    let mut next_gray = GrayFrame::new(&img_b, Axis::Vertical);
    let length_usize = length as usize;
    let cross_usize = cross as usize;
    prev_gray.ensure_features(length_usize, cross_usize);
    next_gray.ensure_features(length_usize, cross_usize);
    let prev_features = prev_gray.features.as_ref().expect("previous features");
    let next_features = next_gray.features.as_ref().expect("next features");

    let mut row_counts = vec![0u32; length_usize];
    let mut col_counts = vec![0u32; cross_usize];
    for (along, row_count) in row_counts.iter_mut().enumerate() {
        let row_start = along * cross_usize;
        let prev_row = &prev_gray.pixels[row_start..row_start + cross_usize];
        let next_row = &next_gray.pixels[row_start..row_start + cross_usize];
        let mut row_sum = 0u32;
        for ((&p, &n), col_count) in prev_row.iter().zip(next_row).zip(&mut col_counts) {
            let changed = u8::from(p.abs_diff(n) > 3);
            row_sum += u32::from(changed);
            *col_count += u32::from(changed);
        }
        *row_count = row_sum;
    }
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
    let inv_cross = 1.0 / cross_usize as f64;
    let inv_length = 1.0 / f64::from(length);
    let row_activity: Vec<f64> = row_counts
        .iter()
        .map(|&c| f64::from(c) * inv_cross)
        .collect();
    let column_activity: Vec<f64> = col_counts
        .iter()
        .map(|&c| f64::from(c) * inv_length)
        .collect();

    let mut prev_prepared = build_prepared(
        &prev_features.samples,
        &prev_features.sample_edges,
        &prev_gray.pixels,
        &next_gray.pixels,
        &row_activity,
        &column_activity,
        cross_usize,
    );
    let mut next_prepared = build_prepared(
        &next_features.samples,
        &next_features.sample_edges,
        &next_gray.pixels,
        &prev_gray.pixels,
        &row_activity,
        &column_activity,
        cross_usize,
    );
    let prev_row_starts = build_row_starts(&prev_prepared, length_usize, |s| s.along as usize);
    let next_row_starts = build_row_starts(&next_prepared, length_usize, |s| s.along as usize);
    let prev_ub =
        populate_weight_ub_prefix(&mut prev_prepared, inv_cross, &next_features.col_max_edge);
    let next_ub =
        populate_weight_ub_prefix(&mut next_prepared, inv_cross, &prev_features.col_max_edge);
    let scorer = ExactScorer {
        previous: &prev_gray.pixels,
        next: &next_gray.pixels,
        row_activity: &row_activity,
        prev_prepared: &prev_prepared,
        next_prepared: &next_prepared,
        prev_row_starts: &prev_row_starts,
        next_row_starts: &next_row_starts,
        inv_cross,
        length: length as i32,
        length_usize,
        cross: cross_usize,
        min_count: 32,
        active_along_first,
        active_along_last,
    };

    for bound in [0.005, 0.02, 0.08, 0.185, 0.25] {
        for shift in (-540..=540).step_by(9) {
            let exact = scorer.score_unbounded(shift);
            let bounded = scorer.score_bounded(shift, bound, &prev_ub, &next_ub);
            match bounded {
                ExactOutcome::Pruned => {
                    if let Some(r) = exact {
                        assert!(
                            r > bound,
                            "pruned shift={shift} had exact={r} <= bound={bound}"
                        );
                    }
                }
                ExactOutcome::Invalid => {
                    assert!(exact.is_none(), "invalid shift={shift} had exact={exact:?}");
                }
                ExactOutcome::Scored(r_bounded) => {
                    let r_exact = exact.expect("scored shift must also be valid unbounded");
                    assert!(
                        (r_exact - r_bounded).abs() < 1e-12,
                        "shift={shift} exact={r_exact} bounded={r_bounded}"
                    );
                }
            }
            if let Some(r) = exact
                && r <= bound
            {
                assert!(
                    matches!(bounded, ExactOutcome::Scored(_)),
                    "shift={shift} within bound={bound} (exact={r}) was not scored: {bounded:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn ambiguous_and_near_ambiguous_repeated_lists_agree_with_exhaustive_oracle() -> Result<()> {
    let length = 540u32;
    let cross = 480u32;

    // Build a period-36 list with optional unique footer band to break periodicity and optional
    // sparse corruption that lifts identical-period ratios above 0.005 without resolving ambiguity.
    let repeated_list =
        |axis: Axis, offset: u32, unique_band: std::ops::Range<u32>, corrupt_mod: Option<u32>| {
            let (width, height) = match axis {
                Axis::Vertical => (cross, length),
                Axis::Horizontal => (length, cross),
            };
            let mut pixels = Vec::with_capacity((width * height * 4) as usize);
            for y in 0..height {
                for x in 0..width {
                    let (line, col) = match axis {
                        Axis::Vertical => (y, x),
                        Axis::Horizontal => (x, y),
                    };
                    let value = if line < 40 || line >= length - 32 {
                        72 + ((line + col / 16) % 19) as u8
                    } else {
                        let doc_line = line + offset;
                        let in_unique = unique_band.contains(&doc_line);
                        let row = doc_line % 36;
                        let seed = if in_unique {
                            (doc_line / 12).wrapping_mul(2_654_435_761)
                                ^ (col / 8).wrapping_mul(2_246_822_519)
                        } else {
                            row.wrapping_mul(1_597_334_677) ^ (col / 10).wrapping_mul(3_812_015_801)
                        };
                        let ink = (32..cross - 32).contains(&col)
                            && (6..26).contains(&row)
                            && col % 10 < 6
                            && seed.rotate_left(row) & (1 << (col % 10)) != 0;
                        let base: u8 = if ink { 30 } else { 242 };
                        if let Some(m) = corrupt_mod
                            && (line * 31 + col * 17) % m == 0
                        {
                            255 - base
                        } else {
                            base
                        }
                    };
                    pixels.extend_from_slice(&[value, value, value, 255]);
                }
            }
            CapturedImage {
                width,
                height,
                pixels,
            }
        };

    // 1. Pure periodic list: must be rejected as ambiguous on both axes.
    // Use an offset not divisible by the 36px period so the frames differ and have multiple
    // exact periodic matches at 53 +/- 36k.
    for axis in [Axis::Vertical, Axis::Horizontal] {
        let a = repeated_list(axis, 0, 0..0, None);
        let b = repeated_list(axis, 53, 0..0, None);
        assert_matches_exhaustive(&a, &b, axis, "pure periodic list");
        assert!(overlap_displacement(&a, &b, axis).is_err());
    }

    // 2. Noisy periodic list: periodic peaks > 0.005 (no near-zero bailout) yet still ambiguous.
    let noisy_a = repeated_list(Axis::Vertical, 0, 0..0, None);
    let noisy_b = repeated_list(Axis::Vertical, 53, 0..0, Some(29));
    assert_matches_exhaustive(&noisy_a, &noisy_b, Axis::Vertical, "noisy periodic list");
    assert!(overlap_displacement(&noisy_a, &noisy_b, Axis::Vertical).is_err());

    // 3. Almost-repeating list with a unique band breaking ambiguity: must recover exact shift
    //    despite many low-ratio periodic false peaks exhausting promo_budget.
    for axis in [Axis::Vertical, Axis::Horizontal] {
        // A short band near the bottom can be outside a competing overlap.
        // The full scorer still finds that case ambiguous. A broader unique
        // band leaves enough evidence to identify the correct displacement.
        let short_a = repeated_list(axis, 0, 380..470, None);
        let short_b = repeated_list(axis, 53, 380..470, None);
        assert_matches_exhaustive(&short_a, &short_b, axis, "short unique band");
        assert!(overlap_displacement(&short_a, &short_b, axis).is_err());
        let a = repeated_list(axis, 0, 110..435, None);
        let b = repeated_list(axis, 53, 110..435, None);
        assert_matches_exhaustive(&a, &b, axis, "unique-band periodic list");
        assert_eq!(overlap_displacement(&a, &b, axis)?, 53);
    }

    // 4. Low-confidence partial flicker with tiny stationary ratio must fail like exhaustive.
    // Adding +/-4 noise activates dynamic pixels across the frame while staying <= 10 tolerance,
    // so the small inverted patch leaves a tiny non-zero stationary ratio.
    let almost_same_a = large_synthetic_page(Axis::Vertical, 0, length, cross, None, 0);
    let mut almost_same_b = large_synthetic_page(Axis::Vertical, 0, length, cross, None, 4);
    for y in 200..216 {
        for x in 160..320 {
            let idx = ((y * cross + x) * 4) as usize;
            for c in &mut almost_same_b.pixels[idx..idx + 3] {
                *c = 255 - *c;
            }
        }
    }
    assert_matches_exhaustive(
        &almost_same_a,
        &almost_same_b,
        Axis::Vertical,
        "small local flicker",
    );
    assert!(overlap_displacement(&almost_same_a, &almost_same_b, Axis::Vertical).is_err());
    Ok(())
}

#[test]
fn streaming_edges_and_samples_match_full_grid_reference() {
    for (length, cross) in [(1, 1), (1, 17), (17, 1), (64, 32), (213, 197), (480, 640)] {
        let mut values = Vec::with_capacity(length * cross);
        for y in 0..length {
            for x in 0..cross {
                let seed = ((y * 73 + x * 31) as u32).wrapping_mul(0x9e3779b9);
                values.push(((seed ^ seed.rotate_left(11)) >> 24) as u8);
            }
        }
        let ref_edges = reference_compute_edges(&values, length, cross);
        let ref_samples = reference_compute_samples(&ref_edges, length, cross);
        let features = compute_samples_and_edges(&values, length, cross);
        assert_eq!(features.samples, ref_samples, "{length}x{cross} samples");
        let expected_sample_edges: Vec<u8> = ref_samples.iter().map(|&i| ref_edges[i]).collect();
        assert_eq!(
            features.sample_edges, expected_sample_edges,
            "{length}x{cross} sample_edges"
        );
        let mut expected_col_max = vec![0u8; cross];
        for y in 0..length {
            for x in 0..cross {
                let e = ref_edges[y * cross + x];
                expected_col_max[x] = expected_col_max[x].max(e);
                assert_eq!(
                    edge_at(&values, length, cross, y, x),
                    e,
                    "{length}x{cross} edge_at({y},{x})"
                );
            }
        }
        assert_eq!(
            features.col_max_edge, expected_col_max,
            "{length}x{cross} col_max_edge"
        );
    }
}

#[test]
fn find_diff_bounds_matches_linear_scan_across_edge_cases() {
    for len in [1usize, 15, 64, 65, 191, 257] {
        let a: Vec<u8> = (0..len).map(|i| ((i * 29) % 251) as u8).collect();
        assert_eq!(find_diff_bounds(&a, &a), None);

        let mut within_tol = a.clone();
        for v in &mut within_tol {
            *v = v.saturating_add(10);
        }
        assert_eq!(find_diff_bounds(&a, &within_tol), None);

        for pos in [0, len / 2, len - 1] {
            let mut single = a.clone();
            single[pos] = if single[pos] >= 20 {
                single[pos] - 11
            } else {
                single[pos] + 11
            };
            assert_eq!(find_diff_bounds(&a, &single), Some((pos, pos)));
        }

        if len >= 65 {
            let mut two = a.clone();
            let lo = 7;
            let hi = len - 5;
            two[lo] = two[lo].wrapping_add(50);
            two[hi] = two[hi].wrapping_add(50);
            assert_eq!(find_diff_bounds(&a, &two), Some((lo, hi)));
        }
    }
}

#[test]
fn hint_shift_and_manual_review_preserve_exact_results_and_image_revision() -> Result<()> {
    let view = 720;
    let cross = 480;
    let base = large_synthetic_page(Axis::Vertical, 180, view, cross, Some(180), 0);
    let next = large_synthetic_page(Axis::Vertical, 360, view, cross, Some(360), 2);
    let expected = reference_exhaustive_match(&base, &next, Axis::Vertical)?;
    for hint in [None, Some(180), Some(-180), Some(36), Some(-72), Some(500)] {
        let mut p = GrayFrame::new(&base, Axis::Vertical);
        let mut n = GrayFrame::new(&next, Axis::Vertical);
        let m = match_frames(&mut p, &mut n, Axis::Vertical, hint)?;
        assert_eq!((m.shift, m.seam), expected, "hint={hint:?}");
    }

    // Manual scroll: grow -> rollback (no crop) -> re-advance inside known extent ->
    // stationary -> jumped unmatched frame -> grow past extent.
    let mut shot = LongShot::new(
        large_synthetic_page(Axis::Vertical, 0, view, cross, None, 0),
        Axis::Vertical,
        false,
    )?;
    assert_eq!(shot.image_revision, 0);

    assert_eq!(
        shot.push(large_synthetic_page(
            Axis::Vertical,
            360,
            view,
            cross,
            None,
            0
        ))?,
        StitchUpdate::Advanced { pixels: 360 }
    );
    assert_eq!(shot.image_revision, 1);

    // Rollback inside known extent does not modify assembled image pixels or revision.
    assert_eq!(
        shot.push(large_synthetic_page(
            Axis::Vertical,
            144,
            view,
            cross,
            None,
            0
        ))?,
        StitchUpdate::RolledBack { pixels: 216 }
    );
    assert_eq!(shot.image_revision, 1);

    // Re-advancing within known extent keeps revision unchanged and avoids duplication.
    assert_eq!(
        shot.push(large_synthetic_page(
            Axis::Vertical,
            288,
            view,
            cross,
            None,
            0
        ))?,
        StitchUpdate::Advanced { pixels: 144 }
    );
    assert_eq!(shot.image_revision, 1);

    // Stationary and jumped frames keep revision and reference intact.
    assert_eq!(
        shot.push(large_synthetic_page(
            Axis::Vertical,
            288,
            view,
            cross,
            None,
            0
        ))?,
        StitchUpdate::Unchanged
    );
    assert_eq!(shot.image_revision, 1);
    assert_eq!(
        shot.push(large_synthetic_page(
            Axis::Vertical,
            1400,
            view,
            cross,
            None,
            0
        ))?,
        StitchUpdate::Unchanged
    );
    assert_eq!(shot.image_revision, 1);

    // Advancing past the prior furthest extent bumps revision and matches exact pixels.
    assert_eq!(
        shot.push(large_synthetic_page(
            Axis::Vertical,
            540,
            view,
            cross,
            None,
            0
        ))?,
        StitchUpdate::Advanced { pixels: 252 }
    );
    assert_eq!(shot.image_revision, 2);
    let expected_img = large_synthetic_page(Axis::Vertical, 0, view + 540, cross, None, 0);
    assert!(shot.image().pixels == expected_img.pixels);
    Ok(())
}

#[test]
fn preview_resampler_matches_pixel_center_reference_bit_for_bit() {
    for (src_w, src_h, dst_w, dst_h) in [
        (384, 216, 120, 67),
        (128, 90, 53, 37),
        (37, 29, 71, 63),
        (19, 411, 9, 199),
        (1, 1, 1, 1),
    ] {
        let mut pixels = Vec::with_capacity((src_w * src_h * 4) as usize);
        for y in 0..src_h {
            for x in 0..src_w {
                let b = ((x * 37 + y * 13) % 256) as u8;
                let g = ((x * 17 + y * 53) % 256) as u8;
                let r = ((x * 71 + y * 29) % 256) as u8;
                let a = if (x + y) % 5 == 0 {
                    ((x * 19 + y * 41) % 255) as u8
                } else {
                    255
                };
                pixels.extend_from_slice(&[b, g, r, a]);
            }
        }
        let image = CapturedImage {
            width: src_w,
            height: src_h,
            pixels,
        };
        let mut expected = vec![0u8; (dst_w * dst_h * 4) as usize];
        for (index, destination) in expected.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = (2 * (index % dst_w as usize) + 1) * src_w as usize / (2 * dst_w as usize);
            let y = (2 * (index / dst_w as usize) + 1) * src_h as usize / (2 * dst_h as usize);
            let offset = (y * src_w as usize + x) * 4;
            let source = &image.pixels[offset..offset + 4];
            let alpha = u16::from(source[3]);
            *destination = [
                (u16::from(source[2]) * alpha / 255) as u8,
                (u16::from(source[1]) * alpha / 255) as u8,
                (u16::from(source[0]) * alpha / 255) as u8,
                source[3],
            ];
        }
        let mut x_indices = Vec::new();
        fill_preview_x_indices(&mut x_indices, src_w, dst_w);
        let mut actual = vec![0u8; (dst_w * dst_h * 4) as usize];
        resample_preview_rgba(&image, dst_w, dst_h, &x_indices, &mut actual);
        assert_eq!(actual, expected, "{src_w}x{src_h} -> {dst_w}x{dst_h}");
    }
}
