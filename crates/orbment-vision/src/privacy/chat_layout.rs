//! Additional chat geometry for low contrast nameplates and compact quoted messages.
//! Never store the OCR strings here. All positions are relative to the selected bitmap.
use super::{ImageView, PrivacyRegion, Rect, clamp_rect, pad_avatar, pad_text};
use orbment_core::ocr::OcrResult;

fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect {
        x,
        y,
        width: w,
        height: h,
    }
}

// A thin window border may be darker than the highlighted message behind
// an avatar. Sample the gutter just inside it when both margins agree.
fn gutter(im: &ImageView<'_>, y: usize) -> usize {
    if im.width >= 24 {
        let inside = im.pixel(4, y);
        if inside.diff(im.pixel(0, y)) > 34
            && inside.diff(im.pixel(9, y)) <= 12
            && inside.diff(im.pixel(im.width - 5, y)) <= 20
        {
            return 4;
        }
    }
    0
}

fn foreground(im: &ImageView<'_>, x: usize, y: usize) -> bool {
    im.pixel(x, y).diff(im.pixel(gutter(im, y), y)) > 34
}

// Look for a repeated stack of square/circular pictures near the left edge.
// Thin quote connectors and separators must not join consecutive portraits.
fn portrait_column(im: &ImageView<'_>, h: f64) -> Vec<Rect> {
    let end = (im.width / 4).min(238);
    let start_limit = (im.width / 10).min(96);
    if end < 20 || im.height < 18 {
        return Vec::new();
    }
    let min_ink = (0.52 * h).clamp(7., 24.) as usize;
    let mut runs = Vec::new();
    let mut top = 0;
    let mut spans = Vec::new();
    for y in 0..=im.height {
        let row = if y < im.height {
            let margin = gutter(im, y);
            let bg = im.pixel(margin, y);
            let ink = |x| im.pixel(x, y).diff(bg) > 34;
            (margin + 1..start_limit).find(|&x| ink(x)).and_then(|x| {
                let mut stop = x;
                let mut pixels = 0;
                for i in x..end {
                    if ink(i) {
                        stop = i + 1;
                        pixels += 1;
                    } else if i - stop >= 3 {
                        break;
                    }
                }
                (pixels >= min_ink && pixels * 2 >= stop - x).then_some((x, stop))
            })
        } else {
            None
        };
        if let Some(pair) = row {
            if spans.is_empty() {
                top = y;
            }
            spans.push(pair);
        } else if !spans.is_empty() {
            let height = y - top;
            if (6..=204).contains(&height) {
                // Ignore a few outlying rows caused by badges and hair decorations.
                let mut left: Vec<_> = spans.iter().map(|p| p.0).collect();
                let mut right: Vec<_> = spans.iter().map(|p| p.1).collect();
                let l = *left.select_nth_unstable(height / 6).1;
                let r = *right.select_nth_unstable(height * 5 / 6).1;
                if r > l + 13 && r < end && (r - l) as f64 >= h * 1.03 {
                    runs.push(rect(l as f64, top as f64, (r - l) as f64, height as f64));
                }
            }
            spans.clear();
        }
    }
    let mut merged: Vec<Rect> = Vec::new();
    for run in runs {
        if let Some(tail) = merged.last_mut()
            && peers(*tail, run)
            && run.y - tail.y - tail.height < run.width * 0.14
            && run.y + run.height - tail.y <= run.width * 1.15
        {
            *tail = super::union_rect(*tail, run);
        } else {
            merged.push(run);
        }
    }
    merged
}

fn peers(a: Rect, b: Rect) -> bool {
    (a.x + a.width / 2. - b.x - b.width / 2.).abs() <= a.width * 0.29
        && (0.68..=1.45).contains(&(b.width / a.width))
}
fn square(r: Rect) -> bool {
    (0.74..=1.32).contains(&(r.width / r.height))
}

// Project a narrow horizontal band onto the x axis. A rank chip and a
// nickname can form separate runs, even when the OCR sees no characters.
fn runs(im: &ImageView<'_>, area: Rect, gap: usize) -> Vec<(usize, usize)> {
    let area = clamp_rect(area, im.width as f64, im.height as f64);
    let (y0, y1) = (
        area.y as usize,
        ((area.y + area.height) as usize).min(im.height),
    );
    let backgrounds: Vec<_> = (y0..y1).map(|y| im.pixel(gutter(im, y), y)).collect();
    let mut found: Vec<(usize, usize)> = Vec::new();
    for x in area.x as usize..((area.x + area.width) as usize).min(im.width) {
        if (y0..y1)
            .filter(|&y| im.pixel(x, y).diff(backgrounds[y - y0]) > 34)
            .take(2)
            .count()
            < 2
        {
            continue;
        }
        if let Some(last) = found.last_mut()
            && x <= last.1 + gap
        {
            last.1 = x + 1;
        } else {
            found.push((x, x + 1));
        }
    }
    found
}

fn timestamp(ocr: &OcrResult, a: Rect) -> Option<f64> {
    let s = a.width;
    ocr.lines
        .iter()
        .filter_map(|line| {
            let b = line.bounding_box;
            let cy = f64::from(b.y + b.height * 0.5);
            if !(a.y - s * 0.08..a.y + s * 0.57).contains(&cy) {
                return None;
            }
            let i = line
                .words
                .iter()
                .position(|w| w.text.contains([':', '：']))?;
            let mut start = i;
            while start > 0 && i - start < 2 {
                let prev = &line.words[start - 1];
                if !prev.text.chars().all(|c| c.is_ascii_digit()) || prev.text.len() > 2 {
                    break;
                }
                start -= 1;
            }
            let x = f64::from(line.words[start].bounding_box.x);
            let text: String = line.text.chars().filter(|c| !c.is_whitespace()).collect();
            if !text
                .replace('：', ":")
                .split_once(':')
                .is_some_and(|(l, r)| {
                    l.ends_with(|c: char| c.is_ascii_digit())
                        && r.starts_with(|c: char| c.is_ascii_digit())
                })
            {
                return None;
            }
            (x > a.x + 1.46 * s && x < a.x + 9. * s).then_some(x)
        })
        .min_by(f64::total_cmp)
}

// A Discord reply has an elbow leading into a smaller circular image.
// Require the connector and an isolated icon before considering a name.
fn reply(im: &ImageView<'_>, a: Rect) -> Option<(Rect, Rect)> {
    let s = a.width;
    let cx = a.x + s * 0.5;
    if a.x + s * 1.7 >= im.width as f64 {
        return None;
    }
    let y0 = (a.y - 0.63 * s).max(0.) as usize;
    let y1 = (a.y - 0.08 * s).max(0.) as usize;
    let y = (y0..y1).find(|&y| {
        (0..8).all(|i| foreground(im, (cx + s * (0.14 + 0.067 * f64::from(i))) as usize, y))
            && (0..4).any(|i| {
                foreground(
                    im,
                    (cx + f64::from(i) - 2.) as usize,
                    (y + (s * 0.14) as usize).min(im.height - 1),
                )
            })
    })? as f64;
    let band = rect(a.x + s * 1.215, y - s * 0.19, s * 6.5, s * 0.4);
    let spans = runs(im, band, 1);
    let index = spans
        .iter()
        .position(|&(start, end)| (end - start) as f64 >= s * 0.21)?;
    let spans = &spans[index..];
    let &(left, right) = spans.first()?;
    let icon_w = (right - left) as f64;
    if !(0.22 * s..=0.52 * s).contains(&icon_w) || left as f64 > a.x + 1.68 * s {
        return None;
    }
    let icon = rect(left as f64, y - icon_w * 0.53, icon_w, icon_w * 1.08);
    let &(name, mut end) = spans.get(1)?;
    if (name - right) as f64 > s * 0.24 {
        return None;
    }
    for &(start, next) in spans.iter().skip(2) {
        if (start - end) as f64 > s * 0.085 {
            break;
        }
        end = next;
    }
    let label = rect(name as f64, y - s * 0.18, (end - name) as f64, s * 0.38);
    Some((icon, label))
}

// Some OCR engines merge rank, sender and sticker into one tall line. A
// repeated pale rank chip, separate name and content below it can independently
// confirm the column. A stack of app icons with labels alone is insufficient.
fn has_rank_and_name(im: &ImageView<'_>, a: Rect) -> bool {
    // A sticker that touches a portrait can extend its lower rows to the right.
    let side = a.width.min(a.height);
    let bg = im.sample_clamped(0., a.y + side * 0.24);
    if bg.r < 180 || bg.saturation() > 32 || a.x + 3. * side >= im.width as f64 {
        return false;
    }
    let sample = |x: f64, y: f64| im.sample_clamped(a.x + x * side, a.y + y * side);
    let mut pale = 0;
    let mut text = 0;
    let mut gap = 0;
    let mut body = 0;
    for i in 0..20 {
        let step = f64::from(i) * 0.05;
        let chip = sample(1.25 + step, 0.20);
        if chip.saturation() < 25 && (8..=39).contains(&(i32::from(bg.r) - i32::from(chip.r))) {
            pale += 1;
        }
        if bg.diff(sample(1.25 + step, 0.48)) < 24 {
            gap += 1;
        }
        if bg.diff(sample(2.45 + step, 0.25)) > 70 {
            text += 1;
        }
        if bg.diff(sample(1.40 + step, 0.70)) > 24 {
            body += 1;
        }
    }
    pale >= 8 && gap >= 12 && text >= 2 && body >= 6
}

pub(super) fn enhance(
    im: &ImageView<'_>,
    ocr: &OcrResult,
    median: f64,
    out: &mut Vec<PrivacyRegion>,
    hints: &mut Vec<PrivacyRegion>,
) {
    let w = im.width as f64;
    let h = im.height as f64;
    let runs_left = portrait_column(im, median);
    for &b in runs_left.iter().filter(|&&b| square(b)).take(256) {
        hints.push(PrivacyRegion {
            avatar: true,
            bounds: pad_avatar(b, w, h),
        });
    }
    let Some(base) = runs_left
        .iter()
        .copied()
        .filter(|&a| square(a))
        .max_by_key(|&a| {
            runs_left
                .iter()
                .filter(|&&b| square(b) && peers(a, b))
                .count()
        })
    else {
        return;
    };
    let column: Vec<_> = runs_left.into_iter().filter(|&b| peers(base, b)).collect();
    let aligned = column.iter().filter(|&&b| square(b)).count();
    let trusted = out.iter().any(|r| r.avatar && peers(base, r.bounds))
        || column.iter().any(|&a| square(a) && reply(im, a).is_some())
        || (aligned >= 3
            && column
                .iter()
                .filter(|&&a| square(a) && has_rank_and_name(im, a))
                .take(2)
                .count()
                == 2);
    if !trusted || aligned < 2 {
        return;
    }
    let mut widths: Vec<_> = column
        .iter()
        .filter(|b| square(**b))
        .map(|b| b.width.min(b.height))
        .collect();
    let mid = widths.len() / 2;
    let side = *widths.select_nth_unstable_by(mid, f64::total_cmp).1;
    for &original in &column {
        let mut a = original;
        if square(a) && a.width > a.height * 1.12 {
            if a.width > side * 1.12 {
                a.width = a.height;
            } else {
                a.y = (a.y - (a.width - a.height) * 0.5).max(0.);
                a.height = a.width;
            }
        }
        let size = a.width;
        let clipped = (a.y < 4. || a.y + a.height >= h - 4.) && a.height < size * 0.81;
        if !square(a) && !clipped {
            continue;
        }
        let expanded = if !clipped && a.width > a.height * 1.03 {
            let side = side.max(a.width);
            rect(
                a.x - (side - a.width) / 2.,
                a.y - (side - a.height) / 2.,
                side,
                side,
            )
        } else {
            a
        };
        let avatar = PrivacyRegion {
            avatar: true,
            bounds: pad_avatar(expanded, w, h),
        };
        let header_top = a.y - size * 0.006;
        let left = a.x + size * 1.055;
        let axis = rect(a.x + a.width * 0.5 - side / 2., a.y, side, side);
        let quote = reply(im, axis);
        let timestamp = timestamp(ocr, a);
        let dc = quote.is_some() || timestamp.is_some();
        let light = im.sample_clamped(0., a.y).r > 140;
        let region = rect(
            left,
            header_top,
            (timestamp.unwrap_or(left + size * 6.2) - left - 2.).max(0.),
            if dc { size * 0.51 } else { size * 0.485 },
        );
        let spans = runs(im, region, (size * 0.10) as usize);
        let first = spans.first().copied();
        let header =
            first
                .filter(|(x, _)| (*x as f64 - left) < size * 0.48)
                .map(|(x, first_end)| {
                    let mut end = first_end;
                    for &(lo, hi) in spans.iter().skip(1) {
                        if (lo - end) as f64 > size * (if dc { 0.31 } else { 0.13 }) {
                            break;
                        }
                        end = hi;
                    }
                    rect(x as f64, header_top, (end - x) as f64, region.height)
                });
        let confirmed = out
            .iter()
            .any(|m| m.avatar && overlap_fraction(m.bounds, a) > 0.56);
        if !confirmed && !clipped && !dc && !(light && header.is_some() && aligned >= 3) {
            continue;
        }
        // Only promote a single-line heading. Never use a picture or an ordinary
        // white bubble as a sender label in the absence of a nameplate.
        let plausible = header.filter(|b| {
            if dc {
                return true;
            }
            if !light {
                return false;
            }
            let y = (a.y + size * 0.25).min(h - 1.);
            let bg = im.sample_clamped(0., y);
            let samples = (0..24)
                .filter(|i| {
                    let px = im.sample_clamped(b.x + b.width * f64::from(*i) / 24., y);
                    i32::from(bg.r) - i32::from(px.r) > 8
                })
                .count();
            samples >= 4
        });
        if !confirmed && !clipped && !dc && plausible.is_none() {
            continue;
        }
        let mut precise = vec![avatar];
        if let Some(b) = plausible
            && !(clipped && a.y < 4.)
        {
            precise.push(PrivacyRegion {
                avatar: false,
                bounds: pad_text(b, w, h),
            });
        }
        if let Some((icon, name)) = quote {
            let end_y = a.y + a.height * 0.18;
            out.retain(|m| {
                let b = m.bounds;
                let cy = b.y + b.height / 2.;
                let cx = b.x + b.width * 0.5;
                !(cy > icon.y - 4.
                    && cy < end_y
                    && cx > a.x + size * 1.12
                    && cx < a.x + size * 12.0)
            });
            precise.push(PrivacyRegion {
                avatar: true,
                bounds: pad_avatar(icon, w, h),
            });
            precise.push(PrivacyRegion {
                avatar: false,
                bounds: pad_text(name, w, h),
            });
        }
        out.retain(|m| {
            let b = m.bounds;
            let cy = b.y + b.height * 0.5;
            if m.avatar {
                return overlap_fraction(b, a) < 0.5;
            }
            // Replace OCR boxes shifted into the message line by the measured header.
            !(plausible.is_some()
                && cy > a.y - size * 0.08
                && cy < a.y + size * 1.07
                && b.x > left - size * 0.2
                && b.x < left + size * 0.75)
        });
        hints.extend(precise.iter().copied());
        out.extend(precise);
    }
}

fn overlap_fraction(a: Rect, b: Rect) -> f64 {
    a.intersection(b)
        .map_or(0., |i| i.width * i.height / (b.width * b.height).max(1.))
}
