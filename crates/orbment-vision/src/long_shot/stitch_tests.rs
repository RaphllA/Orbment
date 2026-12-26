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
