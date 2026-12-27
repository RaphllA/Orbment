mod chat_layout;
mod discord;
mod qq;
mod wechat;
use crate::{CapturedImage, Rect};
use orbment_core::ocr::{OcrBoundingBox, OcrLine, OcrResult, OcrWord};
use std::collections::VecDeque;

const MAX_AVATARS: usize = 256;
const MAX_REGIONS: usize = 1024;
const MAX_ROIS_PER_SIDE: usize = 256;
const MAX_ROI_GRID_CELLS: usize = 180_000;
const MAX_TILED_ROIS: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PrivacyRegion {
    pub(crate) bounds: Rect,
    pub(crate) avatar: bool,
}

#[cfg(test)]
pub(crate) fn detect(image: &CapturedImage, ocr: &OcrResult) -> Vec<PrivacyRegion> {
    scan(image, ocr).automatic
}

pub(super) fn chat_masks(image: &CapturedImage) -> Option<super::PrivacyScan> {
    image.validate().ok()?;
    let view = ImageView::new(image);
    // Cheap window separators first, before scanning every pixel for clocks.
    let automatic = qq::regions(&view)
        .or_else(|| wechat::regions(&view))
        .or_else(|| discord::regions(&view))?;
    Some(super::PrivacyScan {
        targets: automatic.clone(),
        automatic,
    })
}

pub(super) fn scan(image: &CapturedImage, ocr: &OcrResult) -> super::PrivacyScan {
    if image.width == 0 || image.height == 0 {
        return super::PrivacyScan::default();
    }
    let img_w = image.width as f64;
    let img_h = image.height as f64;
    let valid_pixels = image.validate().is_ok();

    let view = valid_pixels.then(|| ImageView::new(image));
    let char_lines = build_char_lines(ocr, img_w, img_h, view.as_ref());
    let median_h = estimate_median_line_height(&char_lines);
    let rows = build_visual_rows(&char_lines, median_h);
    let mut blocks = build_message_blocks(&rows, median_h);

    let mut raw_regions = Vec::new();
    let mut chat_confirmed = false;
    let mut avatars = Vec::new();

    if let Some(view) = &view
        && !blocks.is_empty()
    {
        avatars = detect_avatars(view, &char_lines, &rows, &mut blocks, median_h);
        chat_confirmed = !avatars.is_empty();
        for avatar in &avatars {
            raw_regions.push(PrivacyRegion {
                bounds: pad_avatar(avatar.bounds, img_w, img_h),
                avatar: true,
            });
        }
        let nicknames = detect_nicknames(view, &char_lines, &rows, &blocks, &avatars, median_h);
        for bounds in nicknames {
            raw_regions.push(PrivacyRegion {
                bounds: pad_text(bounds, img_w, img_h),
                avatar: false,
            });
        }
    }

    // Refine sender geometry before adding explicit account tokens: a quoted
    // message can contain its own @mentions outside the sender label.
    let mut targets = Vec::new();
    if let Some(view) = &view {
        chat_layout::enhance(view, ocr, median_h, &mut raw_regions, &mut targets);
        qq::enhance(view, &mut raw_regions);
        wechat::enhance(view, &mut raw_regions);
        chat_confirmed |= raw_regions.iter().any(|region| region.avatar);
    }
    for line in &char_lines {
        if is_consumed_monogram(line, &avatars) {
            continue;
        }
        for bounds in detect_line_tokens(line, chat_confirmed) {
            raw_regions.push(PrivacyRegion {
                bounds: pad_text(bounds, img_w, img_h),
                avatar: false,
            });
        }
    }

    let automatic = finalize_regions(raw_regions, img_w, img_h);
    targets.extend_from_slice(&automatic);
    // Keep rectangles only, never the unredacted text. A manual tap may select
    // an isolated short run even when there's too little evidence for auto masking.
    for line in &char_lines {
        let b = line.bounds;
        if b.width < b.height * 8. && line.non_space_char_count() <= 22 {
            targets.push(PrivacyRegion {
                avatar: false,
                bounds: pad_text(b, img_w, img_h),
            });
        }
        if targets.len() >= 4096 {
            break;
        }
    }
    for word in ocr.lines.iter().flat_map(|l| &l.words) {
        if targets.len() >= 4096 {
            break;
        }
        let b = rect_from_ocr(word.bounding_box);
        if b.width >= 2. && b.height >= 3. {
            targets.push(PrivacyRegion {
                avatar: false,
                bounds: pad_text(b, img_w, img_h),
            });
        }
    }
    super::PrivacyScan { automatic, targets }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Rgb {
    r: u8,
    g: u8,
    b: u8,
}

impl Rgb {
    fn diff(self, other: Self) -> i32 {
        (self.r as i32 - other.r as i32).abs()
            + (self.g as i32 - other.g as i32).abs()
            + (self.b as i32 - other.b as i32).abs()
    }

    fn saturation(self) -> i32 {
        self.r.max(self.g).max(self.b) as i32 - self.r.min(self.g).min(self.b) as i32
    }
}

struct ImageView<'a> {
    width: usize,
    height: usize,
    pixels: &'a [u8],
}

impl<'a> ImageView<'a> {
    fn new(image: &'a CapturedImage) -> Self {
        Self {
            width: image.width as usize,
            height: image.height as usize,
            pixels: &image.pixels,
        }
    }

    #[inline]
    fn pixel(&self, x: usize, y: usize) -> Rgb {
        let idx = (y * self.width + x) * 4;
        Rgb {
            b: self.pixels[idx],
            g: self.pixels[idx + 1],
            r: self.pixels[idx + 2],
        }
    }

    fn sample_clamped(&self, x: f64, y: f64) -> Rgb {
        let xi = (x.round() as isize).clamp(0, self.width as isize - 1) as usize;
        let yi = (y.round() as isize).clamp(0, self.height as isize - 1) as usize;
        self.pixel(xi, yi)
    }

    fn dominant_color(
        &self,
        x0: usize,
        y0: usize,
        x1: usize,
        y1: usize,
        step: usize,
    ) -> (Rgb, f32) {
        let step = step.max(1);
        let mut bins = [0u32; 512];
        let mut total = 0u32;
        let mut y = y0;
        while y < y1 {
            let mut x = x0;
            while x < x1 {
                let c = self.pixel(x, y);
                let bin = (((c.r >> 5) as usize) << 6)
                    | (((c.g >> 5) as usize) << 3)
                    | ((c.b >> 5) as usize);
                bins[bin] += 1;
                total += 1;
                x += step;
            }
            y += step;
        }
        if total == 0 {
            return (Rgb::default(), 0.0);
        }
        let best_bin = bins
            .iter()
            .enumerate()
            .max_by_key(|&(_, &count)| count)
            .map_or(0, |(idx, _)| idx);
        let center = Rgb {
            r: (((best_bin >> 6) & 7) as u8) * 32 + 16,
            g: (((best_bin >> 3) & 7) as u8) * 32 + 16,
            b: ((best_bin & 7) as u8) * 32 + 16,
        };
        let (mut sr, mut sg, mut sb, mut matched) = (0u64, 0u64, 0u64, 0u64);
        let mut y = y0;
        while y < y1 {
            let mut x = x0;
            while x < x1 {
                let c = self.pixel(x, y);
                if c.diff(center) <= 66 {
                    sr += c.r as u64;
                    sg += c.g as u64;
                    sb += c.b as u64;
                    matched += 1;
                }
                x += step;
            }
            y += step;
        }
        if matched == 0 {
            return (center, 0.0);
        }
        (
            Rgb {
                r: (sr / matched) as u8,
                g: (sg / matched) as u8,
                b: (sb / matched) as u8,
            },
            matched as f32 / total as f32,
        )
    }

    fn estimate_row_bg(&self, bounds: Rect) -> Rgb {
        let mut samples = Vec::with_capacity(48);
        let left = (bounds.x - 3.0).max(0.0);
        let right = (bounds.x + bounds.width + 3.0).min(self.width as f64 - 1.0);
        let top = (bounds.y - 2.0).max(0.0);
        let bottom = (bounds.y + bounds.height + 2.0).min(self.height as f64 - 1.0);

        let steps = 10usize;
        for i in 0..=steps {
            let t = i as f64 / steps as f64;
            let x = left + (right - left) * t;
            samples.push(self.sample_clamped(x, top));
            samples.push(self.sample_clamped(x, bottom));
        }
        for i in 1..4 {
            let t = i as f64 / 4.0;
            let y = top + (bottom - top) * t;
            samples.push(self.sample_clamped(left, y));
            samples.push(self.sample_clamped(right, y));
        }
        median_rgb(&samples)
    }

    fn estimate_text_fg(&self, bounds: Rect, bg: Rgb) -> Option<Rgb> {
        let x0 = (bounds.x.floor() as isize).clamp(0, self.width as isize - 1) as usize;
        let y0 = (bounds.y.floor() as isize).clamp(0, self.height as isize - 1) as usize;
        let x1 = ((bounds.x + bounds.width).ceil() as isize).clamp(0, self.width as isize) as usize;
        let y1 =
            ((bounds.y + bounds.height).ceil() as isize).clamp(0, self.height as isize) as usize;
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let step = if (x1 - x0) * (y1 - y0) > 6000 { 2 } else { 1 };
        let mut fg = Vec::new();
        let mut y = y0;
        while y < y1 {
            let mut x = x0;
            while x < x1 {
                let c = self.pixel(x, y);
                let d = c.diff(bg);
                if d >= 38 {
                    fg.push((d, c));
                }
                x += step;
            }
            y += step;
        }
        if fg.len() < 4 {
            return None;
        }
        fg.sort_by_key(|&(d, _)| std::cmp::Reverse(d));
        let take = (fg.len() / 3).clamp(4, fg.len());
        let (mut sr, mut sg, mut sb) = (0u64, 0u64, 0u64);
        for &(_, c) in &fg[..take] {
            sr += c.r as u64;
            sg += c.g as u64;
            sb += c.b as u64;
        }
        Some(Rgb {
            r: (sr / take as u64) as u8,
            g: (sg / take as u64) as u8,
            b: (sb / take as u64) as u8,
        })
    }
}

fn median_rgb(samples: &[Rgb]) -> Rgb {
    if samples.is_empty() {
        return Rgb::default();
    }
    let mut rs: Vec<u8> = samples.iter().map(|c| c.r).collect();
    let mut gs: Vec<u8> = samples.iter().map(|c| c.g).collect();
    let mut bs: Vec<u8> = samples.iter().map(|c| c.b).collect();
    let mid = samples.len() / 2;
    rs.select_nth_unstable(mid);
    gs.select_nth_unstable(mid);
    bs.select_nth_unstable(mid);
    Rgb {
        r: rs[mid],
        g: gs[mid],
        b: bs[mid],
    }
}

#[derive(Clone, Debug)]
struct CharLine {
    chars: Vec<char>,
    rects: Vec<Option<Rect>>,
    bounds: Rect,
}

impl CharLine {
    fn text(&self) -> String {
        self.chars.iter().collect()
    }

    fn sub_rect(&self, start: usize, end: usize) -> Option<Rect> {
        self.rects[start..end]
            .iter()
            .flatten()
            .copied()
            .reduce(union_rect)
    }

    fn non_space_char_count(&self) -> usize {
        self.chars.iter().filter(|c| !c.is_whitespace()).count()
    }
}

fn build_char_lines(
    ocr: &OcrResult,
    img_w: f64,
    img_h: f64,
    view: Option<&ImageView<'_>>,
) -> Vec<CharLine> {
    let mut result = Vec::with_capacity(ocr.lines.len());
    for line in &ocr.lines {
        push_char_lines_from_ocr(line, img_w, img_h, view, &mut result);
    }
    result.sort_by(|a, b| {
        a.bounds
            .y
            .total_cmp(&b.bounds.y)
            .then_with(|| a.bounds.x.total_cmp(&b.bounds.x))
    });
    result
}

fn push_char_lines_from_ocr(
    line: &OcrLine,
    img_w: f64,
    img_h: f64,
    view: Option<&ImageView<'_>>,
    out: &mut Vec<CharLine>,
) {
    let mut words: Vec<&OcrWord> = line
        .words
        .iter()
        .filter(|w| !w.text.is_empty() && w.bounding_box.width > 0.0 && w.bounding_box.height > 0.0)
        .collect();
    words.sort_by(|a, b| a.bounding_box.x.total_cmp(&b.bounding_box.x));

    if !words.is_empty() {
        let mut seg_start = 0usize;
        for idx in 1..words.len() {
            if should_split_ocr_words(&words, seg_start, idx) {
                if let Some(built) =
                    build_char_line_from_words(&words[seg_start..idx], img_w, img_h, view)
                {
                    out.push(built);
                }
                seg_start = idx;
            }
        }
        if let Some(built) = build_char_line_from_words(&words[seg_start..], img_w, img_h, view) {
            out.push(built);
        }
        return;
    }

    if !line.text.trim().is_empty()
        && line.bounding_box.width > 0.0
        && line.bounding_box.height > 0.0
    {
        let mut chars = Vec::new();
        let mut rects = Vec::new();
        let bounds = clamp_rect(rect_from_ocr(line.bounding_box), img_w, img_h);
        push_word_chars(line.text.trim(), bounds, &mut chars, &mut rects);
        if let Some(bounds) = rects.iter().flatten().copied().reduce(union_rect)
            && bounds.width >= 1.0
            && bounds.height >= 1.0
        {
            out.push(CharLine {
                chars,
                rects,
                bounds,
            });
        }
    }
}

fn build_char_line_from_words(
    words: &[&OcrWord],
    img_w: f64,
    img_h: f64,
    view: Option<&ImageView<'_>>,
) -> Option<CharLine> {
    let mut chars = Vec::new();
    let mut rects = Vec::new();

    for (idx, word) in words.iter().enumerate() {
        if idx > 0 {
            let prev = words[idx - 1];
            if should_insert_space(prev, word) {
                let joined = chars
                    .iter()
                    .rev()
                    .take(64)
                    .take_while(|&&ch| ch == '@' || is_ascii_handle_char(ch))
                    .any(|&ch| ch == '@')
                    && word.text.starts_with(is_ascii_handle_char)
                    && view.is_some_and(|img| {
                        has_underline(img, prev.bounding_box, word.bounding_box)
                    });
                chars.push(if joined { '_' } else { ' ' });
                rects.push(None);
            }
        }
        push_word_chars(
            &word.text,
            clamp_rect(rect_from_ocr(word.bounding_box), img_w, img_h),
            &mut chars,
            &mut rects,
        );
    }

    let bounds = rects.iter().flatten().copied().reduce(union_rect)?;
    if bounds.width < 1.0 || bounds.height < 1.0 {
        return None;
    }
    Some(CharLine {
        chars,
        rects,
        bounds,
    })
}

fn should_split_ocr_words(words: &[&OcrWord], seg_start: usize, idx: usize) -> bool {
    let prev = words[idx - 1];
    let next = words[idx];
    let gap = (next.bounding_box.x - (prev.bounding_box.x + prev.bounding_box.width)) as f64;
    let ref_h = prev
        .bounding_box
        .height
        .max(next.bounding_box.height)
        .max(8.0) as f64;
    let prev_cy = prev.bounding_box.y as f64 + prev.bounding_box.height as f64 * 0.5;
    let next_cy = next.bounding_box.y as f64 + next.bounding_box.height as f64 * 0.5;
    if (prev_cy - next_cy).abs() > ref_h * 0.75 {
        return true;
    }

    // Separate an isolated 1-2 char avatar monogram from the message text to its right.
    if gap > ref_h * 1.15 && is_isolated_monogram_prefix(&words[seg_start..idx], ref_h) {
        return true;
    }

    if gap <= ref_h * 2.6 {
        return false;
    }

    // Keep right-aligned timestamp tokens attached within the same column or bubble.
    if gap <= ref_h * 4.5 && is_trailing_timestamp_run(words, idx, ref_h) {
        return false;
    }

    true
}

fn is_isolated_monogram_prefix(seg: &[&OcrWord], ref_h: f64) -> bool {
    let Some(first) = seg.first() else {
        return false;
    };
    let Some(last) = seg.last() else {
        return false;
    };
    let seg_w = (last.bounding_box.x + last.bounding_box.width - first.bounding_box.x) as f64;
    if seg_w > ref_h * 2.2 {
        return false;
    }
    let text: String = seg
        .iter()
        .flat_map(|w| w.text.chars())
        .filter(|c| !c.is_whitespace())
        .collect();
    if !(1..=2).contains(&text.chars().count()) {
        return false;
    }
    if text
        .chars()
        .any(|c| matches!(c, '@' | ':' | '：' | '=' | '#' | '/' | '.' | ',' | '，'))
    {
        return false;
    }
    !matches!(
        text.to_ascii_lowercase().as_str(),
        "qq" | "dc"
            | "tg"
            | "wx"
            | "id"
            | "q号"
            | "微信"
            | "电报"
            | "账号"
            | "帐号"
            | "群号"
            | "昵称"
    )
}

fn is_trailing_timestamp_run(words: &[&OcrWord], start: usize, ref_h: f64) -> bool {
    let mut end = start;
    let mut has_core = false;
    while end < words.len() && end - start < 4 {
        if end > start {
            let prev = words[end - 1];
            let curr = words[end];
            let gap =
                (curr.bounding_box.x - (prev.bounding_box.x + prev.bounding_box.width)) as f64;
            if gap > ref_h * 2.6 {
                break;
            }
        }
        let text = words[end].text.as_str();
        if !(is_time_token(text)
            || is_meridiem(text)
            || is_date_qualifier(text)
            || is_full_date_token(text))
        {
            return false;
        }
        if is_time_token(text) || is_full_date_token(text) {
            has_core = true;
        }
        end += 1;
    }
    if !has_core {
        return false;
    }
    if end < words.len() {
        let prev = words[end - 1];
        let next = words[end];
        let gap = (next.bounding_box.x - (prev.bounding_box.x + prev.bounding_box.width)) as f64;
        return gap > ref_h * 2.6;
    }
    true
}

// Windows OCR can split an @handle at an underscore without returning
// the underscore. Only bridge a gap when the source pixels show a stroke.
fn has_underline(img: &ImageView<'_>, left: OcrBoundingBox, right: OcrBoundingBox) -> bool {
    let start = (left.x + left.width).ceil().max(0.) as usize;
    let stop = (right.x.floor() as usize).min(img.width);
    let h = left.height.max(right.height).clamp(6., 120.) as usize;
    let gap = stop.saturating_sub(start);
    if gap < 3 || gap > h || (left.y - right.y).abs() > h as f32 * 0.5 {
        return false;
    }
    let bottom = (left.y + left.height).max(right.y + right.height) as usize;
    if bottom > img.height || bottom < h / 2 {
        return false;
    }
    let top = bottom.saturating_sub(h / 3);
    let last = (bottom + h / 2).min(img.height);
    let threshold = (gap * 3).div_ceil(5);
    let baseline = bottom - h / 2;
    (top..last).any(|y| {
        (start..stop)
            .filter(|&x| img.pixel(x, y).diff(img.pixel(x, baseline)) > 100)
            .nth(threshold - 1)
            .is_some()
    })
}

fn should_insert_space(prev: &OcrWord, next: &OcrWord) -> bool {
    let gap = (next.bounding_box.x - (prev.bounding_box.x + prev.bounding_box.width)) as f64;
    let ref_h = prev
        .bounding_box
        .height
        .max(next.bounding_box.height)
        .max(8.0) as f64;
    let prev_last = prev.text.chars().last();
    let next_first = next.text.chars().next();

    let is_join_punct = |c: char| matches!(c, '@' | '#' | '_' | '-' | '.' | '/' | ':' | '：');
    if prev_last.is_some_and(is_join_punct) || next_first.is_some_and(is_join_punct) {
        return gap > ref_h * 0.38;
    }
    if prev_last.is_some_and(is_cjk) && next_first.is_some_and(is_cjk) {
        return gap > ref_h * 0.28;
    }
    gap > ref_h * 0.22
}

fn push_word_chars(text: &str, bounds: Rect, chars: &mut Vec<char>, rects: &mut Vec<Option<Rect>>) {
    let word_chars: Vec<char> = text.chars().collect();
    if word_chars.is_empty() {
        return;
    }
    let weights: Vec<f64> = word_chars.iter().map(|&c| char_width_weight(c)).collect();
    let total_w: f64 = weights.iter().sum::<f64>().max(1.0);
    let mut cursor = 0.0;
    for (ch, w) in word_chars.into_iter().zip(weights) {
        let x = bounds.x + bounds.width * (cursor / total_w);
        let width = bounds.width * (w / total_w);
        cursor += w;
        chars.push(ch);
        if ch.is_whitespace() {
            rects.push(None);
        } else {
            rects.push(Some(Rect {
                x,
                y: bounds.y,
                width: width.max(1.0),
                height: bounds.height,
            }));
        }
    }
}

fn char_width_weight(c: char) -> f64 {
    if is_cjk(c) || ('\u{FF01}'..='\u{FF60}').contains(&c) {
        2.0
    } else if matches!(
        c,
        '.' | ',' | ':' | ';' | '!' | '|' | '\'' | 'i' | 'l' | 'I' | '1'
    ) {
        0.65
    } else if c.is_whitespace() {
        0.55
    } else {
        1.0
    }
}

fn estimate_median_line_height(lines: &[CharLine]) -> f64 {
    let mut heights: Vec<f64> = lines
        .iter()
        .map(|l| l.bounds.height)
        .filter(|&h| (8.0..=72.0).contains(&h))
        .collect();
    if heights.is_empty() {
        return 18.0;
    }
    heights.sort_by(f64::total_cmp);
    heights[heights.len() / 2].clamp(10.0, 56.0)
}

#[derive(Clone, Debug)]
struct VisualRow {
    line_indices: Vec<usize>,
    bounds: Rect,
}

fn build_visual_rows(lines: &[CharLine], median_h: f64) -> Vec<VisualRow> {
    let mut rows: Vec<VisualRow> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        // Windows sometimes reports the entire icon as a single "0". Joining
        // that box to the sender's row would make the avatar gutter disappear.
        let b = line.bounds;
        if b.height >= median_h * 1.55
            && (0.8..=1.25).contains(&(b.width / b.height))
            && line.non_space_char_count() <= 2
        {
            continue;
        }
        let center_y = line.bounds.y + line.bounds.height * 0.5;
        let target = rows.iter_mut().find(|row| {
            let row_cy = row.bounds.y + row.bounds.height * 0.5;
            let h_ref = row.bounds.height.max(line.bounds.height).max(median_h);
            let same_y = (center_y - row_cy).abs() <= h_ref * 0.52;
            let gap_x = line.bounds.x - (row.bounds.x + row.bounds.width);
            // Keep isolated 1-2 char monogram glyphs separate from message lines to their right.
            let prev_is_tiny_left = row.line_indices.len() == 1
                && lines[row.line_indices[0]].non_space_char_count() <= 2
                && gap_x > h_ref * 0.85;
            same_y && !prev_is_tiny_left && (-h_ref * 0.5..=h_ref * 2.4).contains(&gap_x)
        });
        if let Some(row) = target {
            row.line_indices.push(idx);
            row.bounds = union_rect(row.bounds, line.bounds);
        } else {
            rows.push(VisualRow {
                line_indices: vec![idx],
                bounds: line.bounds,
            });
        }
    }
    rows.sort_by(|a, b| {
        a.bounds
            .y
            .total_cmp(&b.bounds.y)
            .then_with(|| a.bounds.x.total_cmp(&b.bounds.x))
    });
    rows
}

#[derive(Clone, Debug)]
struct MessageBlock {
    row_indices: Vec<usize>,
    bounds: Rect,
}

fn build_message_blocks(rows: &[VisualRow], median_h: f64) -> Vec<MessageBlock> {
    let mut blocks: Vec<MessageBlock> = Vec::new();
    for (row_idx, row) in rows.iter().enumerate() {
        let mut best: Option<(usize, f64)> = None;
        for (block_idx, block) in blocks.iter().enumerate() {
            let last_row = &rows[*block.row_indices.last().expect("block has rows")];
            let gap_y = row.bounds.y - (last_row.bounds.y + last_row.bounds.height);
            let h_ref = last_row.bounds.height.max(row.bounds.height).max(median_h);
            if !(-h_ref * 0.25..=h_ref * 1.55).contains(&gap_y) {
                continue;
            }
            let horiz_overlap = horizontal_overlap(block.bounds, row.bounds);
            let left_aligned = (block.bounds.x - row.bounds.x).abs() <= h_ref * 1.8;
            let right_aligned =
                ((block.bounds.x + block.bounds.width) - (row.bounds.x + row.bounds.width)).abs()
                    <= h_ref * 1.8;
            if horiz_overlap > 0.0 && (left_aligned || right_aligned) {
                let score = gap_y.abs();
                if best.is_none_or(|(_, best_score)| score < best_score) {
                    best = Some((block_idx, score));
                }
            }
        }
        if let Some((block_idx, _)) = best {
            blocks[block_idx].row_indices.push(row_idx);
            blocks[block_idx].bounds = union_rect(blocks[block_idx].bounds, row.bounds);
        } else {
            blocks.push(MessageBlock {
                row_indices: vec![row_idx],
                bounds: row.bounds,
            });
        }
    }
    blocks
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug)]
struct AvatarCandidate {
    bounds: Rect,
    side: Side,
    is_circle: bool,
    has_detail: bool,
    gutter_bg: Rgb,
    block_index: usize,
    score: f32,
}

#[derive(Clone, Copy, Debug)]
struct VerifiedAvatar {
    bounds: Rect,
    is_circle: bool,
    has_detail: bool,
    score: f32,
}

#[derive(Clone, Copy, Debug)]
struct SearchRoi {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    side: Side,
}

fn detect_avatars(
    view: &ImageView<'_>,
    lines: &[CharLine],
    rows: &[VisualRow],
    blocks: &mut Vec<MessageBlock>,
    median_h: f64,
) -> Vec<AvatarCandidate> {
    let min_side = (median_h * 1.15).max(20.0);
    let max_side = (median_h * 4.5).clamp(48.0, 160.0);
    let strip_w = (median_h * 5.6).clamp(72.0, 260.0);
    let step = if view.width > 1600 || view.height > 1600 {
        2usize
    } else {
        1usize
    };

    let mut raw_rois = Vec::new();
    for block in blocks.iter() {
        // Ignore isolated tiny 1-2 char blocks (potential monograms inside an avatar).
        if block.row_indices.len() == 1
            && is_monogram_row(&rows[block.row_indices[0]], lines, median_h)
        {
            continue;
        }
        let y0 = (block.bounds.y - max_side * 0.65).max(0.0).floor() as usize;
        let y1 = (block.bounds.y + block.bounds.height + max_side * 0.65)
            .min(view.height as f64)
            .ceil() as usize;
        if y1 <= y0 + 16 {
            continue;
        }
        let (left_limit, right_limit) =
            neighbor_x_bounds(block, rows, lines, median_h, min_side, max_side);
        // Left gutter ROI
        let lx1 = (block.bounds.x - 2.0).max(0.0).floor() as usize;
        let lx0 = (block.bounds.x - strip_w).max(left_limit).max(0.0).floor() as usize;
        if lx1 > lx0 + min_side as usize {
            raw_rois.push(SearchRoi {
                x0: lx0,
                y0,
                x1: lx1,
                y1,
                side: Side::Left,
            });
        }
        // Right gutter ROI
        let rx0 = (block.bounds.x + block.bounds.width + 2.0)
            .min(view.width as f64)
            .ceil() as usize;
        let rx1 = (block.bounds.x + block.bounds.width + strip_w)
            .min(right_limit)
            .min(view.width as f64)
            .ceil() as usize;
        if rx1 > rx0 + min_side as usize {
            raw_rois.push(SearchRoi {
                x0: rx0,
                y0,
                x1: rx1,
                y1,
                side: Side::Right,
            });
        }
    }

    let max_merge_w = (strip_w.ceil() as usize + 64).max(320);
    let rois = tile_search_rois(merge_search_rois(raw_rois, max_merge_w), step, max_side);
    let mut candidates = Vec::new();

    for roi in rois {
        let (gutter_bg, bg_ratio) = view.dominant_color(roi.x0, roi.y0, roi.x1, roi.y1, step);
        if bg_ratio < 0.28 {
            continue;
        }
        let blobs = extract_foreground_blobs(view, roi, gutter_bg, step, min_side, max_side);
        for blob in blobs {
            let Some(verified) = verify_avatar_shape(view, blob, gutter_bg, min_side, max_side)
            else {
                continue;
            };
            if overlaps_non_monogram_text(verified.bounds, lines) {
                continue;
            }
            let Some((block_index, align_score)) =
                match_avatar_to_block(verified.bounds, roi.side, blocks, rows, lines, median_h)
            else {
                continue;
            };
            candidates.push(AvatarCandidate {
                bounds: verified.bounds,
                side: roi.side,
                is_circle: verified.is_circle,
                has_detail: verified.has_detail,
                gutter_bg,
                block_index,
                score: verified.score + align_score,
            });
        }
    }

    let candidates = deduplicate_avatars(candidates);
    let mut candidates = filter_horizontal_toolbars(candidates);
    *blocks = split_blocks_by_avatars(rows, std::mem::take(blocks), &mut candidates);
    filter_chat_corroborated_avatars(view, candidates, lines, rows, blocks)
}

fn is_monogram_row(row: &VisualRow, lines: &[CharLine], median_h: f64) -> bool {
    let total_chars: usize = row
        .line_indices
        .iter()
        .map(|&i| lines[i].non_space_char_count())
        .sum();
    total_chars <= 2 && row.bounds.width < median_h * 2.2
}

fn neighbor_x_bounds(
    block: &MessageBlock,
    rows: &[VisualRow],
    lines: &[CharLine],
    median_h: f64,
    min_side: f64,
    max_side: f64,
) -> (f64, f64) {
    let y0 = block.bounds.y - max_side * 0.5;
    let y1 = block.bounds.y + block.bounds.height + max_side * 0.5;
    let block_right = block.bounds.x + block.bounds.width;
    let mut left_limit = 0.0f64;
    let mut right_limit = f64::INFINITY;

    for row in rows {
        let row_bottom = row.bounds.y + row.bounds.height;
        if row_bottom < y0 || row.bounds.y > y1 || is_monogram_row(row, lines, median_h) {
            continue;
        }
        let row_right = row.bounds.x + row.bounds.width;
        if row_right <= block.bounds.x - min_side * 0.75 {
            left_limit = left_limit.max(row_right + 2.0);
        } else if row.bounds.x >= block_right + min_side * 0.75 {
            right_limit = right_limit.min(row.bounds.x - 2.0);
        }
    }
    (left_limit, right_limit)
}

fn merge_search_rois(mut rois: Vec<SearchRoi>, max_merge_w: usize) -> Vec<SearchRoi> {
    rois.sort_by_key(|r| (r.side as u8, r.x0, r.y0));
    let mut merged: Vec<SearchRoi> = Vec::new();
    for roi in rois {
        let combined = merged.iter_mut().find(|existing| {
            existing.side == roi.side
                && existing.x0 <= roi.x1 + 8
                && roi.x0 <= existing.x1 + 8
                && existing.y0 <= roi.y1 + 12
                && roi.y0 <= existing.y1 + 12
                && (existing.x1.max(roi.x1) - existing.x0.min(roi.x0)) <= max_merge_w
        });
        if let Some(existing) = combined {
            existing.x0 = existing.x0.min(roi.x0);
            existing.y0 = existing.y0.min(roi.y0);
            existing.x1 = existing.x1.max(roi.x1);
            existing.y1 = existing.y1.max(roi.y1);
        } else {
            let count_same_side = merged.iter().filter(|r| r.side == roi.side).count();
            if count_same_side < MAX_ROIS_PER_SIDE {
                merged.push(roi);
            }
        }
    }
    merged
}

fn tile_search_rois(rois: Vec<SearchRoi>, step: usize, max_side: f64) -> Vec<SearchRoi> {
    let overlap = (max_side * 1.35).ceil() as usize;
    let preferred_h = (max_side * 8.0).clamp(640.0, 1280.0) as usize;
    let mut tiled = Vec::with_capacity(rois.len());

    for roi in rois {
        let w = roi.x1.saturating_sub(roi.x0);
        let h = roi.y1.saturating_sub(roi.y0);
        if w < 4 || h < 4 {
            continue;
        }
        let gw = w.div_ceil(step).max(1);
        let max_gh = (MAX_ROI_GRID_CELLS / gw).max(1);
        let max_tile_h = (max_gh * step).min(preferred_h);
        if h <= max_tile_h {
            tiled.push(roi);
        } else {
            let stride = max_tile_h
                .saturating_sub(overlap)
                .max(max_tile_h / 2)
                .max(1);
            let mut y = roi.y0;
            while y < roi.y1 && tiled.len() < MAX_TILED_ROIS {
                let y1 = (y + max_tile_h).min(roi.y1);
                tiled.push(SearchRoi {
                    x0: roi.x0,
                    y0: y,
                    x1: roi.x1,
                    y1,
                    side: roi.side,
                });
                if y1 >= roi.y1 {
                    break;
                }
                y += stride;
            }
        }
        if tiled.len() >= MAX_TILED_ROIS {
            break;
        }
    }
    tiled
}

fn extract_foreground_blobs(
    view: &ImageView<'_>,
    roi: SearchRoi,
    bg: Rgb,
    step: usize,
    min_side: f64,
    max_side: f64,
) -> Vec<Rect> {
    let gw = (roi.x1 - roi.x0).div_ceil(step);
    let gh = (roi.y1 - roi.y0).div_ceil(step);
    if gw < 4 || gh < 4 || gw * gh > MAX_ROI_GRID_CELLS {
        return Vec::new();
    }
    let mut fg = vec![false; gw * gh];
    for gy in 0..gh {
        let py = (roi.y0 + gy * step).min(view.height - 1);
        for gx in 0..gw {
            let px = (roi.x0 + gx * step).min(view.width - 1);
            if view.pixel(px, py).diff(bg) > 28 {
                fg[gy * gw + gx] = true;
            }
        }
    }

    let mut visited = vec![false; gw * gh];
    let mut queue = VecDeque::new();
    let mut blobs = Vec::new();

    for sy in 0..gh {
        for sx in 0..gw {
            let start = sy * gw + sx;
            if !fg[start] || visited[start] {
                continue;
            }
            visited[start] = true;
            queue.push_back((sx, sy));
            let (mut min_x, mut max_x, mut min_y, mut max_y) = (sx, sx, sy, sy);
            let mut count = 0usize;

            while let Some((cx, cy)) = queue.pop_front() {
                count += 1;
                min_x = min_x.min(cx);
                max_x = max_x.max(cx);
                min_y = min_y.min(cy);
                max_y = max_y.max(cy);

                let neighbors = [
                    (cx.wrapping_sub(1), cy, cx > 0),
                    (cx + 1, cy, cx + 1 < gw),
                    (cx, cy.wrapping_sub(1), cy > 0),
                    (cx, cy + 1, cy + 1 < gh),
                ];
                for (nx, ny, ok) in neighbors {
                    if ok {
                        let nidx = ny * gw + nx;
                        if fg[nidx] && !visited[nidx] {
                            visited[nidx] = true;
                            queue.push_back((nx, ny));
                        }
                    }
                }
            }

            let bx0 = (roi.x0 + min_x * step) as f64;
            let by0 = (roi.y0 + min_y * step) as f64;
            let bx1 = ((roi.x0 + (max_x + 1) * step).min(roi.x1)) as f64;
            let by1 = ((roi.y0 + (max_y + 1) * step).min(roi.y1)) as f64;
            let bw = bx1 - bx0;
            let bh = by1 - by0;
            let cell_area = ((max_x - min_x + 1) * (max_y - min_y + 1)) as f64;
            let fill = count as f64 / cell_area.max(1.0);

            if bw >= min_side * 0.85
                && bh >= min_side * 0.85
                && bw <= max_side * 1.15
                && bh <= max_side * 1.15
                && (0.72..=1.38).contains(&(bw / bh))
                && fill >= 0.42
            {
                blobs.push(Rect {
                    x: bx0,
                    y: by0,
                    width: bw,
                    height: bh,
                });
            }
        }
    }
    blobs
}

fn verify_avatar_shape(
    view: &ImageView<'_>,
    blob: Rect,
    bg: Rgb,
    min_side: f64,
    max_side: f64,
) -> Option<VerifiedAvatar> {
    // Refine blob bounds at full pixel resolution within +/- 3px.
    let rx0 = (blob.x - 3.0).max(0.0).floor() as usize;
    let ry0 = (blob.y - 3.0).max(0.0).floor() as usize;
    let rx1 = (blob.x + blob.width + 3.0).min(view.width as f64).ceil() as usize;
    let ry1 = (blob.y + blob.height + 3.0).min(view.height as f64).ceil() as usize;

    let (mut min_x, mut max_x) = (rx1, rx0);
    let (mut min_y, mut max_y) = (ry1, ry0);
    for y in ry0..ry1 {
        for x in rx0..rx1 {
            if view.pixel(x, y).diff(bg) > 28 {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x >= max_x || min_y >= max_y {
        return None;
    }
    let rect = Rect {
        x: min_x as f64,
        y: min_y as f64,
        width: (max_x - min_x + 1) as f64,
        height: (max_y - min_y + 1) as f64,
    };
    if rect.width < min_side
        || rect.height < min_side
        || rect.width > max_side
        || rect.height > max_side
        || !(0.78..=1.28).contains(&(rect.width / rect.height))
    {
        return None;
    }

    // Check outer halo cleanliness (at least 3 of 4 in-bounds sides match gutter bg).
    let halo_margin = (rect.width * 0.08).clamp(3.0, 6.0);
    let mut clean_sides = 0usize;
    let mut checked_sides = 0usize;
    let side_checks = [
        (
            rect.y >= halo_margin,
            rect.x,
            rect.y - halo_margin,
            rect.x + rect.width,
            rect.y - halo_margin,
        ),
        (
            rect.y + rect.height + halo_margin < view.height as f64,
            rect.x,
            rect.y + rect.height + halo_margin,
            rect.x + rect.width,
            rect.y + rect.height + halo_margin,
        ),
        (
            rect.x >= halo_margin,
            rect.x - halo_margin,
            rect.y,
            rect.x - halo_margin,
            rect.y + rect.height,
        ),
        (
            rect.x + rect.width + halo_margin < view.width as f64,
            rect.x + rect.width + halo_margin,
            rect.y,
            rect.x + rect.width + halo_margin,
            rect.y + rect.height,
        ),
    ];
    for (in_bounds, sx0, sy0, sx1, sy1) in side_checks {
        if !in_bounds {
            continue;
        }
        checked_sides += 1;
        let samples = 12usize;
        let mut bg_hits = 0usize;
        for i in 0..=samples {
            let t = i as f64 / samples as f64;
            let c = view.sample_clamped(sx0 + (sx1 - sx0) * t, sy0 + (sy1 - sy0) * t);
            if c.diff(bg) <= 32 {
                bg_hits += 1;
            }
        }
        // A scan restricted to the avatar gutter can clip the end of a
        // chat bubble into a square. Its inner edge continues into the text.
        if sx0 == sx1 && bg_hits * 4 < samples + 1 {
            return None;
        }
        if bg_hits * 10 >= (samples + 1) * 7 {
            clean_sides += 1;
        }
    }
    if checked_sides < 3 || clean_sides < checked_sides.saturating_sub(1).max(3) {
        return None;
    }

    // Evaluate circle vs rounded-square geometry.
    let cx = rect.x + rect.width * 0.5;
    let cy = rect.y + rect.height * 0.5;
    let rx = rect.width * 0.5;
    let ry = rect.height * 0.5;

    let (mut circle_in_fg, mut circle_in_total) = (0usize, 0usize);
    let (mut corner_bg, mut corner_total) = (0usize, 0usize);
    let (mut box_in_fg, mut box_in_total) = (0usize, 0usize);
    let mut colors = Vec::new();

    let grid = 12usize;
    for iy in 0..grid {
        let ny = ((iy as f64 + 0.5) / grid as f64) * 2.0 - 1.0;
        let py = cy + ny * ry;
        for ix in 0..grid {
            let nx = ((ix as f64 + 0.5) / grid as f64) * 2.0 - 1.0;
            let px = cx + nx * rx;
            let c = view.sample_clamped(px, py);
            let is_fg = c.diff(bg) > 28;
            let r2 = nx * nx + ny * ny;
            if r2 <= 0.72 {
                circle_in_total += 1;
                if is_fg {
                    circle_in_fg += 1;
                    colors.push(c);
                }
            } else if r2 >= 1.15 {
                corner_total += 1;
                if !is_fg {
                    corner_bg += 1;
                }
            }
            if nx.abs() <= 0.82 && ny.abs() <= 0.82 {
                box_in_total += 1;
                if is_fg {
                    box_in_fg += 1;
                }
            }
        }
    }

    let circle_fill = circle_in_fg as f32 / circle_in_total.max(1) as f32;
    let corner_bg_ratio = corner_bg as f32 / corner_total.max(1) as f32;
    let box_fill = box_in_fg as f32 / box_in_total.max(1) as f32;

    let is_circle = circle_fill >= 0.58 && corner_bg_ratio >= 0.62;
    let is_square = box_fill >= 0.66;
    if !is_circle && !is_square {
        return None;
    }

    let internal_contrast = interior_color_spread(&colors);
    // Reject flat empty monochrome square checkboxes/swatches when not circular.
    if !is_circle && internal_contrast < 10.0 && box_fill < 0.92 {
        return None;
    }

    let shape_score = if is_circle {
        1.2 + circle_fill * 0.5 + corner_bg_ratio * 0.3
    } else {
        0.9 + box_fill * 0.4 + (internal_contrast / 80.0).min(0.4)
    };
    Some(VerifiedAvatar {
        bounds: rect,
        is_circle,
        has_detail: internal_contrast >= 10.0,
        score: shape_score,
    })
}

fn interior_color_spread(colors: &[Rgb]) -> f32 {
    if colors.len() < 4 {
        return 0.0;
    }
    let mean = Rgb {
        r: (colors.iter().map(|c| c.r as u32).sum::<u32>() / colors.len() as u32) as u8,
        g: (colors.iter().map(|c| c.g as u32).sum::<u32>() / colors.len() as u32) as u8,
        b: (colors.iter().map(|c| c.b as u32).sum::<u32>() / colors.len() as u32) as u8,
    };
    let total_diff: i32 = colors.iter().map(|&c| c.diff(mean)).sum();
    total_diff as f32 / colors.len() as f32
}

fn overlaps_non_monogram_text(avatar: Rect, lines: &[CharLine]) -> bool {
    for line in lines {
        let Some(inter) = avatar.intersection(line.bounds) else {
            continue;
        };
        let line_area = (line.bounds.width * line.bounds.height).max(1.0);
        let inter_area = inter.width * inter.height;
        if inter_area / line_area < 0.25 {
            continue;
        }
        // Allow 1-2 char centered monogram initials inside an avatar.
        let monogram = line.non_space_char_count() <= 2
            && ((line.bounds.width <= avatar.width * 0.78
                && line.bounds.height <= avatar.height * 0.78)
                || ((0.85..=1.12).contains(&(line.bounds.width / avatar.width))
                    && (0.85..=1.12).contains(&(line.bounds.height / avatar.height))))
            && inter_area / line_area >= 0.75;
        if !monogram {
            return true;
        }
    }
    false
}

fn is_consumed_monogram(line: &CharLine, avatars: &[AvatarCandidate]) -> bool {
    if line.non_space_char_count() > 2 {
        return false;
    }
    avatars.iter().any(|avatar| {
        avatar
            .bounds
            .intersection(line.bounds)
            .is_some_and(|inter| {
                let line_area = (line.bounds.width * line.bounds.height).max(1.0);
                (inter.width * inter.height) / line_area >= 0.7
            })
    })
}

fn match_avatar_to_block(
    avatar: Rect,
    side: Side,
    blocks: &[MessageBlock],
    rows: &[VisualRow],
    lines: &[CharLine],
    median_h: f64,
) -> Option<(usize, f32)> {
    let side_len = avatar.width.max(avatar.height);
    let mut best: Option<(usize, f32)> = None;

    for (block_idx, block) in blocks.iter().enumerate() {
        // Skip blocks that are just a monogram inside this avatar.
        if block.row_indices.len() == 1 {
            let row = &rows[block.row_indices[0]];
            let is_inside = avatar.intersection(row.bounds).is_some_and(|inter| {
                let area = (row.bounds.width * row.bounds.height).max(1.0);
                (inter.width * inter.height) / area >= 0.5
            });
            let chars: usize = row
                .line_indices
                .iter()
                .map(|&i| lines[i].non_space_char_count())
                .sum();
            if is_inside && chars <= 2 {
                continue;
            }
        }

        let gap_x = match side {
            Side::Left => block.bounds.x - (avatar.x + avatar.width),
            Side::Right => avatar.x - (block.bounds.x + block.bounds.width),
        };
        if !(-2.0..=side_len * 2.2 + median_h).contains(&gap_x) {
            continue;
        }

        let top_diff = (avatar.y - block.bounds.y).abs();
        let bottom_diff =
            ((avatar.y + avatar.height) - (block.bounds.y + block.bounds.height)).abs();
        let avatar_cy = avatar.y + avatar.height * 0.5;
        let within_y = (block.bounds.y - side_len * 0.55
            ..=block.bounds.y + block.bounds.height + side_len * 0.55)
            .contains(&avatar_cy);

        let aligned = top_diff <= side_len * 0.95 || bottom_diff <= side_len * 0.95 || within_y;
        if !aligned {
            continue;
        }
        let row_top_diff = block
            .row_indices
            .iter()
            .map(|&ri| (avatar.y - rows[ri].bounds.y).abs())
            .fold(f64::INFINITY, f64::min);
        let align_err = top_diff.min(bottom_diff).min(row_top_diff);
        let score = 1.0
            - (align_err / (side_len * 2.0)).min(0.6) as f32
            - (gap_x.max(0.0) / (side_len * 4.0)).min(0.3) as f32;
        if best.is_none_or(|(_, best_score)| score > best_score) {
            best = Some((block_idx, score));
        }
    }
    best
}

fn deduplicate_avatars(mut candidates: Vec<AvatarCandidate>) -> Vec<AvatarCandidate> {
    candidates.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<AvatarCandidate> = Vec::new();
    for cand in candidates {
        let duplicate = kept.iter().any(|k| {
            let (iou, min_cov) = overlap_metrics(k.bounds, cand.bounds);
            let cx_diff = ((k.bounds.x + k.bounds.width * 0.5)
                - (cand.bounds.x + cand.bounds.width * 0.5))
                .abs();
            let cy_diff = ((k.bounds.y + k.bounds.height * 0.5)
                - (cand.bounds.y + cand.bounds.height * 0.5))
                .abs();
            let min_s = k.bounds.width.min(cand.bounds.width);
            iou >= 0.25 || min_cov >= 0.5 || (cx_diff < min_s * 0.6 && cy_diff < min_s * 0.6)
        });
        if !duplicate {
            kept.push(cand);
            if kept.len() >= MAX_AVATARS {
                break;
            }
        }
    }
    kept
}

fn filter_horizontal_toolbars(candidates: Vec<AvatarCandidate>) -> Vec<AvatarCandidate> {
    candidates
        .iter()
        .copied()
        .filter(|cand| {
            let s = cand.bounds.width.max(cand.bounds.height);
            let cy = cand.bounds.y + cand.bounds.height * 0.5;
            let column_peers = candidates
                .iter()
                .filter(|other| {
                    other.side == cand.side
                        && (other.bounds.x - cand.bounds.x).abs() <= s * 0.45
                        && (0.75..=1.33).contains(&(other.bounds.width / cand.bounds.width))
                })
                .count();
            let max_dx = if column_peers >= 2 { s * 2.8 } else { s * 8.0 };
            let same_row_count = candidates
                .iter()
                .filter(|other| {
                    let ocy = other.bounds.y + other.bounds.height * 0.5;
                    (cy - ocy).abs() <= s * 0.4 && (cand.bounds.x - other.bounds.x).abs() <= max_dx
                })
                .count();
            same_row_count < 3
        })
        .collect()
}

fn split_blocks_by_avatars(
    rows: &[VisualRow],
    blocks: Vec<MessageBlock>,
    avatars: &mut [AvatarCandidate],
) -> Vec<MessageBlock> {
    let mut attached: Vec<Vec<usize>> = vec![Vec::new(); blocks.len()];
    for (av_idx, av) in avatars.iter().enumerate() {
        if av.block_index < blocks.len() {
            attached[av.block_index].push(av_idx);
        }
    }

    let mut new_blocks = Vec::with_capacity(blocks.len());
    for (block_idx, block) in blocks.into_iter().enumerate() {
        let av_indices = &attached[block_idx];
        if block.row_indices.len() <= 1 || av_indices.len() <= 1 {
            let new_idx = new_blocks.len();
            for &av_idx in av_indices {
                avatars[av_idx].block_index = new_idx;
            }
            new_blocks.push(block);
            continue;
        }

        let mut sorted_avs = av_indices.clone();
        sorted_avs.sort_by(|&a, &b| avatars[a].bounds.y.total_cmp(&avatars[b].bounds.y));
        let primary_side = avatars[sorted_avs[0]].side;

        let mut starts = vec![0usize];
        let mut matched_starts: Vec<(usize, usize)> = Vec::new();
        for &av_idx in &sorted_avs {
            let av = avatars[av_idx];
            if av.side != primary_side {
                continue;
            }
            let s = av.bounds.width.max(av.bounds.height);
            let best_row_pos = block
                .row_indices
                .iter()
                .enumerate()
                .map(|(pos, &ri)| (pos, (av.bounds.y - rows[ri].bounds.y).abs()))
                .min_by(|a, b| a.1.total_cmp(&b.1));
            if let Some((pos, diff)) = best_row_pos
                && diff <= s * 0.85
            {
                starts.push(pos);
                matched_starts.push((av_idx, pos));
            }
        }
        starts.sort_unstable();
        starts.dedup();

        if starts.len() <= 1 {
            let new_idx = new_blocks.len();
            for &av_idx in av_indices {
                avatars[av_idx].block_index = new_idx;
            }
            new_blocks.push(block);
            continue;
        }

        let base_new_idx = new_blocks.len();
        for (win_idx, &from) in starts.iter().enumerate() {
            let to = starts
                .get(win_idx + 1)
                .copied()
                .unwrap_or(block.row_indices.len());
            let sub_rows = block.row_indices[from..to].to_vec();
            let bounds = sub_rows
                .iter()
                .map(|&ri| rows[ri].bounds)
                .reduce(union_rect)
                .expect("sub-block has at least one row");
            new_blocks.push(MessageBlock {
                row_indices: sub_rows,
                bounds,
            });
        }

        let end_new_idx = new_blocks.len();
        for &av_idx in av_indices {
            if let Some(&(_, pos)) = matched_starts.iter().find(|&&(idx, _)| idx == av_idx)
                && let Ok(offset) = starts.binary_search(&pos)
            {
                avatars[av_idx].block_index = base_new_idx + offset;
                continue;
            }
            let av = avatars[av_idx];
            let best_sub = (base_new_idx..end_new_idx)
                .min_by(|&a, &b| {
                    let da = (av.bounds.y - new_blocks[a].bounds.y).abs();
                    let db = (av.bounds.y - new_blocks[b].bounds.y).abs();
                    da.total_cmp(&db)
                })
                .unwrap_or(base_new_idx);
            avatars[av_idx].block_index = best_sub;
        }
    }

    new_blocks
}

fn avatar_block_has_chat_signal(
    view: &ImageView<'_>,
    cand: AvatarCandidate,
    lines: &[CharLine],
    rows: &[VisualRow],
    blocks: &[MessageBlock],
) -> bool {
    let block = &blocks[cand.block_index];
    if block.row_indices.len() >= 2 {
        return true;
    }
    let first_row = &rows[block.row_indices[0]];
    let first_bg = view.estimate_row_bg(first_row.bounds);
    if first_bg.diff(cand.gutter_bg) >= 14 {
        return true;
    }
    let first_text = row_joined_text(first_row, lines);
    strip_row_timestamps(&first_text).1
}

fn filter_chat_corroborated_avatars(
    view: &ImageView<'_>,
    candidates: Vec<AvatarCandidate>,
    lines: &[CharLine],
    rows: &[VisualRow],
    blocks: &[MessageBlock],
) -> Vec<AvatarCandidate> {
    if candidates.is_empty() {
        return candidates;
    }
    let has_left_right_pair = candidates.iter().any(|c| c.side == Side::Left)
        && candidates.iter().any(|c| c.side == Side::Right);
    let block_signals: Vec<bool> = candidates
        .iter()
        .map(|&cand| avatar_block_has_chat_signal(view, cand, lines, rows, blocks))
        .collect();

    candidates
        .iter()
        .copied()
        .filter(|&cand| {
            let s = cand.bounds.width.max(cand.bounds.height);
            let mut column_peers = 0usize;
            let mut column_has_chat_signal = false;
            for (other_idx, other) in candidates.iter().enumerate() {
                if other.side == cand.side
                    && (other.bounds.x - cand.bounds.x).abs() <= s * 0.45
                    && (0.75..=1.33).contains(&(other.bounds.width / cand.bounds.width))
                {
                    column_peers += 1;
                    if block_signals[other_idx] {
                        column_has_chat_signal = true;
                    }
                }
            }
            if column_peers >= 2
                && (cand.has_detail || column_has_chat_signal || has_left_right_pair)
            {
                return true;
            }
            if has_left_right_pair
                && candidates.iter().any(|other| {
                    other.side != cand.side
                        && (0.75..=1.33).contains(&(other.bounds.width / cand.bounds.width))
                })
            {
                return true;
            }

            // Single-avatar partial screenshot corroboration.
            let block = &blocks[cand.block_index];
            let first_row = &rows[block.row_indices[0]];
            let first_text = row_joined_text(first_row, lines);
            let first_bg = view.estimate_row_bg(first_row.bounds);
            let has_bubble = block.row_indices.iter().any(|&ri| {
                let rbg = view.estimate_row_bg(rows[ri].bounds);
                rbg.diff(cand.gutter_bg) >= 14
            });
            let has_header_ts = strip_row_timestamps(&first_text).1;
            let multi_line_chat =
                block.row_indices.len() >= 2 && (first_bg.diff(cand.gutter_bg) < 14 || has_bubble);
            let top_or_bottom_tight = (cand.bounds.y - block.bounds.y).abs() <= s * 0.7
                || ((cand.bounds.y + cand.bounds.height) - (block.bounds.y + block.bounds.height))
                    .abs()
                    <= s * 0.7;

            if has_bubble && top_or_bottom_tight {
                return true;
            }
            cand.is_circle && (has_header_ts || multi_line_chat) && top_or_bottom_tight
        })
        .collect()
}

fn detect_nicknames(
    view: &ImageView<'_>,
    lines: &[CharLine],
    rows: &[VisualRow],
    blocks: &[MessageBlock],
    avatars: &[AvatarCandidate],
    median_h: f64,
) -> Vec<Rect> {
    let mut results = Vec::new();
    let mut handled_blocks = vec![false; blocks.len()];

    for avatar in avatars {
        let top_block_idx = resolve_sender_top_block(view, avatar, rows, blocks, avatars, median_h);
        if handled_blocks[top_block_idx] {
            continue;
        }
        let block = &blocks[top_block_idx];
        let header_row_idx = block.row_indices[0];
        let header_row = &rows[header_row_idx];
        let header_bg = view.estimate_row_bg(header_row.bounds);
        let on_canvas = header_bg.diff(avatar.gutter_bg) < 14;

        let next_row = block.row_indices.get(1).map(|&idx| &rows[idx]).or_else(|| {
            on_canvas
                .then(|| find_adjacent_body_row(header_row, avatar, rows, median_h))
                .flatten()
        });
        let is_nickname_header = if on_canvas {
            is_canvas_nickname_header(view, header_row, next_row, avatar, lines)
        } else {
            is_in_bubble_nickname_header(view, header_row, next_row, header_bg, lines)
        };

        if is_nickname_header && let Some(nick_rect) = nickname_rect_for_row(header_row, lines) {
            handled_blocks[top_block_idx] = true;
            results.push(nick_rect);
        }
    }
    results
}

fn find_adjacent_body_row<'a>(
    header_row: &VisualRow,
    avatar: &AvatarCandidate,
    rows: &'a [VisualRow],
    median_h: f64,
) -> Option<&'a VisualRow> {
    let header_bottom = header_row.bounds.y + header_row.bounds.height;
    let s = avatar.bounds.width.max(avatar.bounds.height);
    rows.iter()
        .filter(|row| {
            let gap_y = row.bounds.y - header_bottom;
            if !(0.0..=median_h * 2.2).contains(&gap_y) {
                return false;
            }
            match avatar.side {
                Side::Left => {
                    let gap_x = row.bounds.x - (avatar.bounds.x + avatar.bounds.width);
                    (-2.0..=s * 2.5 + median_h).contains(&gap_x)
                }
                Side::Right => {
                    let gap_x = avatar.bounds.x - (row.bounds.x + row.bounds.width);
                    (-2.0..=s * 3.5 + median_h * 2.0).contains(&gap_x)
                }
            }
        })
        .min_by(|a, b| a.bounds.y.total_cmp(&b.bounds.y))
}

fn resolve_sender_top_block(
    view: &ImageView<'_>,
    avatar: &AvatarCandidate,
    rows: &[VisualRow],
    blocks: &[MessageBlock],
    avatars: &[AvatarCandidate],
    median_h: f64,
) -> usize {
    let mut current = avatar.block_index;
    let s = avatar.bounds.width.max(avatar.bounds.height);
    let cur_bounds = blocks[current].bounds;
    let top_diff = (avatar.bounds.y - cur_bounds.y).abs();
    let bottom_diff =
        ((avatar.bounds.y + avatar.bounds.height) - (cur_bounds.y + cur_bounds.height)).abs();
    let first_row_bg = view.estimate_row_bg(rows[blocks[current].row_indices[0]].bounds);
    let in_bubble = first_row_bg.diff(avatar.gutter_bg) >= 14;

    // Walk upward only for bottom-aligned avatars attached to a chat bubble
    // (Telegram consecutive bubbles from the same sender).
    if !(in_bubble && bottom_diff <= s * 0.75 && bottom_diff <= top_diff + 8.0) {
        return current;
    }

    loop {
        let cur_bounds = blocks[current].bounds;
        let prev = blocks
            .iter()
            .enumerate()
            .filter(|&(idx, b)| {
                if idx == current {
                    return false;
                }
                let gap_y = cur_bounds.y - (b.bounds.y + b.bounds.height);
                let aligned_x = match avatar.side {
                    Side::Left => (b.bounds.x - cur_bounds.x).abs() <= median_h * 1.5,
                    Side::Right => {
                        ((b.bounds.x + b.bounds.width) - (cur_bounds.x + cur_bounds.width)).abs()
                            <= median_h * 1.5
                    }
                };
                let owned_by_other = avatars
                    .iter()
                    .any(|other| other.block_index == idx && other.block_index != current);
                (0.0..=median_h * 2.6).contains(&gap_y) && aligned_x && !owned_by_other
            })
            .min_by(|(_, a), (_, b)| {
                let ga = cur_bounds.y - (a.bounds.y + a.bounds.height);
                let gb = cur_bounds.y - (b.bounds.y + b.bounds.height);
                ga.total_cmp(&gb)
            })
            .map(|(idx, _)| idx);

        match prev {
            Some(prev_idx) => current = prev_idx,
            None => break,
        }
    }
    current
}

fn is_canvas_nickname_header(
    view: &ImageView<'_>,
    header_row: &VisualRow,
    next_row: Option<&VisualRow>,
    avatar: &AvatarCandidate,
    lines: &[CharLine],
) -> bool {
    let text = row_joined_text(header_row, lines);
    let (stripped, had_timestamp) = strip_row_timestamps(&text);
    let name_len = stripped.chars().count();
    if !(1..=36).contains(&name_len) || looks_like_date_divider(&text) {
        return false;
    }

    if let Some(body) = next_row {
        let body_bg = view.estimate_row_bg(body.bounds);
        // QQ group header on canvas directly above a distinct bubble.
        if body_bg.diff(avatar.gutter_bg) >= 14 {
            return true;
        }
        // Discord header on canvas with timestamp or short non-sentence name above body.
        if had_timestamp {
            return true;
        }
        let body_fg = view.estimate_text_fg(body.bounds, body_bg);
        let head_fg = view.estimate_text_fg(header_row.bounds, avatar.gutter_bg);
        let distinct_color = match (head_fg, body_fg) {
            (Some(h), Some(b)) => h.diff(b) >= 42 || (h.saturation() - b.saturation()).abs() >= 25,
            _ => false,
        };
        return distinct_color || (!ends_with_sentence_punct(&stripped) && name_len <= 24);
    }

    had_timestamp && !ends_with_sentence_punct(&stripped)
}

fn is_in_bubble_nickname_header(
    view: &ImageView<'_>,
    header_row: &VisualRow,
    next_row: Option<&VisualRow>,
    header_bg: Rgb,
    lines: &[CharLine],
) -> bool {
    // Inside a bubble, a nickname header must have at least one body row below it.
    let Some(body) = next_row else {
        return false;
    };
    let text = row_joined_text(header_row, lines);
    let (stripped, _) = strip_row_timestamps(&text);
    let name_len = stripped.chars().count();
    if !(1..=28).contains(&name_len) || ends_with_sentence_punct(&stripped) {
        return false;
    }

    let body_bg = view.estimate_row_bg(body.bounds);
    let head_fg = view.estimate_text_fg(header_row.bounds, header_bg);
    let body_fg = view.estimate_text_fg(body.bounds, body_bg);
    let distinct_color = match (head_fg, body_fg) {
        (Some(h), Some(b)) => h.diff(b) >= 45 || h.saturation() - b.saturation() >= 28,
        _ => false,
    };
    if distinct_color {
        return true;
    }
    // Fallback for monochrome themes: clearly shorter non-wrapped header above a wider body line.
    header_row.bounds.width < body.bounds.width * 0.62 && name_len <= 18
}

fn nickname_rect_for_row(row: &VisualRow, lines: &[CharLine]) -> Option<Rect> {
    let mut kept_rects = Vec::new();
    for &line_idx in &row.line_indices {
        let line = &lines[line_idx];
        let trimmed = strip_line_timestamp_range(line);
        if let Some((start, end)) = trimmed
            && let Some(r) = line.sub_rect(start, end)
        {
            kept_rects.push(r);
        }
    }
    kept_rects.into_iter().reduce(union_rect)
}

fn row_joined_text(row: &VisualRow, lines: &[CharLine]) -> String {
    row.line_indices
        .iter()
        .map(|&i| lines[i].text())
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_line_timestamp_range(line: &CharLine) -> Option<(usize, usize)> {
    let spans = split_word_spans(&line.chars);
    if spans.is_empty() {
        return None;
    }
    let mut start_idx = 0usize;
    let mut end_idx = spans.len();

    // Strip trailing timestamp/date/AM-PM tokens (e.g. "今天 14:30", "Today at 2:30 PM").
    let mut stripped_time = false;
    while end_idx > start_idx {
        let tok: String = line.chars[spans[end_idx - 1].0..spans[end_idx - 1].1]
            .iter()
            .collect();
        if is_time_token(&tok) || is_meridiem(&tok) || is_full_date_token(&tok) {
            stripped_time = true;
            end_idx -= 1;
        } else if stripped_time && is_date_qualifier(&tok) {
            end_idx -= 1;
        } else {
            break;
        }
    }

    // Strip leading timestamp/date tokens (right-side classic layouts).
    let mut lead_time = false;
    while start_idx < end_idx {
        let tok: String = line.chars[spans[start_idx].0..spans[start_idx].1]
            .iter()
            .collect();
        if is_full_date_token(&tok) || is_date_qualifier(&tok) {
            // Only consume leading qualifier if a time token follows it.
            let next_is_time = start_idx + 1 < end_idx && {
                let next: String = line.chars[spans[start_idx + 1].0..spans[start_idx + 1].1]
                    .iter()
                    .collect();
                is_time_token(&next) || is_date_qualifier(&next)
            };
            if is_full_date_token(&tok) || next_is_time {
                lead_time = true;
                start_idx += 1;
                continue;
            }
            break;
        } else if is_time_token(&tok) || (lead_time && is_meridiem(&tok)) {
            lead_time = true;
            start_idx += 1;
        } else {
            break;
        }
    }

    if start_idx >= end_idx {
        return None;
    }
    Some((spans[start_idx].0, spans[end_idx - 1].1))
}

fn strip_row_timestamps(text: &str) -> (String, bool) {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.is_empty() {
        return (String::new(), false);
    }
    let mut start = 0usize;
    let mut end = tokens.len();
    let mut removed = false;

    let mut seen_time = false;
    while end > start {
        let tok = tokens[end - 1];
        if is_time_token(tok) || is_meridiem(tok) || is_full_date_token(tok) {
            seen_time = true;
            removed = true;
            end -= 1;
        } else if seen_time && is_date_qualifier(tok) {
            removed = true;
            end -= 1;
        } else {
            break;
        }
    }
    let mut lead_time = false;
    while start < end {
        let tok = tokens[start];
        let date_prefix = is_date_qualifier(tok)
            && start + 1 < end
            && (is_time_token(tokens[start + 1]) || is_date_qualifier(tokens[start + 1]));
        if is_full_date_token(tok)
            || is_time_token(tok)
            || (lead_time && is_meridiem(tok))
            || date_prefix
        {
            lead_time = true;
            removed = true;
            start += 1;
        } else {
            break;
        }
    }
    (tokens[start..end].join(" "), removed)
}

fn split_word_spans(chars: &[char]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() {
            i += 1;
        }
        if start < i {
            spans.push((start, i));
        }
    }
    spans
}

fn is_time_token(token: &str) -> bool {
    let t = token.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | '，'));
    let parts: Vec<&str> = t.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return false;
    }
    let Ok(hour) = parts[0].parse::<u32>() else {
        return false;
    };
    let Ok(min) = parts[1].parse::<u32>() else {
        return false;
    };
    if hour > 23 || min > 59 || parts[1].len() != 2 {
        return false;
    }
    if parts.len() == 3 {
        let Ok(sec) = parts[2].parse::<u32>() else {
            return false;
        };
        if sec > 59 || parts[2].len() != 2 {
            return false;
        }
    }
    true
}

fn is_meridiem(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "am" | "pm" | "a.m." | "p.m." | "上午" | "下午" | "晚上" | "凌晨"
    )
}

fn is_date_qualifier(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "今天"
            | "昨天"
            | "前天"
            | "今日"
            | "昨日"
            | "today"
            | "yesterday"
            | "at"
            | "上午"
            | "下午"
            | "晚上"
            | "凌晨"
    ) || is_full_date_token(token)
}

fn is_full_date_token(token: &str) -> bool {
    let t = token.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | '，'));
    for sep in ['/', '-'] {
        let parts: Vec<&str> = t.split(sep).collect();
        if (2..=3).contains(&parts.len())
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.len() <= 4 && p.chars().all(|c| c.is_ascii_digit()))
            && parts.iter().any(|p| p.len() == 4 || parts.len() == 3)
        {
            return true;
        }
    }
    t.ends_with('日') && t.contains('月') && t.chars().any(|c| c.is_ascii_digit())
}

fn looks_like_date_divider(text: &str) -> bool {
    let (stripped, removed) = strip_row_timestamps(text);
    removed && stripped.trim().is_empty()
}

fn ends_with_sentence_punct(text: &str) -> bool {
    text.trim_end()
        .chars()
        .last()
        .is_some_and(|c| matches!(c, '。' | '！' | '？' | '，' | '；' | '!' | '?' | ';' | ','))
}

// ============================================================================
// Token-level privacy detection
// ============================================================================

fn detect_line_tokens(line: &CharLine, chat_confirmed: bool) -> Vec<Rect> {
    let mut regions = Vec::new();
    let chars = &line.chars;

    detect_at_mentions(line, chars, chat_confirmed, &mut regions);
    detect_discord_tags(line, chars, &mut regions);
    detect_telegram_links(line, chars, &mut regions);
    detect_labeled_accounts(line, chars, chat_confirmed, &mut regions);

    regions
}

fn detect_at_mentions(line: &CharLine, chars: &[char], chat_confirmed: bool, out: &mut Vec<Rect>) {
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '@' {
            i += 1;
            continue;
        }
        // Reject email addresses like alice@example.com.
        if i > 0 && is_email_local_char(chars[i - 1]) {
            i += 1;
            continue;
        }
        if i + 1 >= chars.len() || chars[i + 1].is_whitespace() {
            i += 1;
            continue;
        }

        let start = i;
        let first = chars[i + 1];
        let mut end = i + 1;

        if first.is_ascii_alphanumeric() || first == '_' {
            while end < chars.len() && is_ascii_handle_char(chars[end]) {
                end += 1;
            }
            while end > start + 1 && matches!(chars[end - 1], '.' | '-') {
                end -= 1;
            }
            // Reject code decorator calls like @decorator(arg) outside confirmed chat.
            if !chat_confirmed && end < chars.len() && matches!(chars[end], '(' | '{' | '<') {
                i = end;
                continue;
            }
            let handle: String = chars[start + 1..end].iter().collect();
            let valid_len = handle.chars().count() >= 2;
            let has_non_digit = handle.chars().any(|c| !c.is_ascii_digit());
            if valid_len
                && has_non_digit
                && !is_non_privacy_at_keyword(&handle)
                && let Some(r) = line.sub_rect(start, end)
            {
                out.push(r);
            }
        } else if is_cjk(first) {
            while end < chars.len()
                && end - (start + 1) < 14
                && (is_cjk(chars[end])
                    || chars[end].is_ascii_alphanumeric()
                    || matches!(chars[end], '_' | '-'))
            {
                end += 1;
            }
            while end > start + 1 && chars[end - 1] == '-' {
                end -= 1;
            }
            let handle: String = chars[start + 1..end].iter().collect();
            let count = handle.chars().count();
            let min_cjk = if chat_confirmed { 1 } else { 2 };
            if count >= min_cjk
                && !matches!(handle.as_str(), "全体成员" | "所有人" | "全员" | "频道成员")
                && let Some(r) = line.sub_rect(start, end)
            {
                out.push(r);
            }
        }
        i = end.max(start + 1);
    }
}

fn is_non_privacy_at_keyword(handle: &str) -> bool {
    let lower = handle.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "everyone"
            | "here"
            | "all"
            | "channel"
            | "override"
            | "deprecated"
            | "param"
            | "return"
            | "returns"
            | "throws"
            | "author"
            | "since"
            | "see"
            | "version"
            | "todo"
            | "fixme"
            | "media"
            | "import"
            | "keyframes"
            | "charset"
            | "supports"
            | "layer"
            | "font-face"
            | "property"
            | "staticmethod"
            | "classmethod"
            | "dataclass"
            | "abstractmethod"
            | "pytest"
            | "click"
            | "submit"
            | "input"
            | "change"
            | "model"
            | "tailwind"
            | "apply"
            | "screen"
            | "cfg"
            | "derive"
            | "allow"
            | "warn"
            | "deny"
            | "test"
            | "inline"
            | "must_use"
            | "nullable"
            | "nonnull"
            | "notnull"
            | "autowired"
            | "component"
            | "service"
            | "controller"
            | "repository"
            | "bean"
            | "value"
            | "requestmapping"
            | "getmapping"
            | "postmapping"
            | "suppresswarnings"
            | "functionalinterface"
            | "type"
            | "typedef"
            | "template"
            | "example"
            | "link"
            | "ts-ignore"
            | "ts-expect-error"
            | "ts-nocheck"
    )
}

fn detect_discord_tags(line: &CharLine, chars: &[char], out: &mut Vec<Rect>) {
    let n = chars.len();
    for (i, &ch) in chars.iter().enumerate() {
        if ch != '#' || i + 5 > n {
            continue;
        }
        let digits_ok = chars[i + 1..i + 5].iter().all(char::is_ascii_digit);
        if !digits_ok {
            continue;
        }
        let all_zero = chars[i + 1..i + 5].iter().all(|&c| c == '0');
        let next_invalid = i + 5 < n
            && (chars[i + 5].is_ascii_alphanumeric() || matches!(chars[i + 5], '_' | '-'));
        if all_zero || next_invalid {
            continue;
        }

        // Walk backward to gather the username immediately before '#'.
        let mut start = i;
        while start > 0 && is_discord_name_char(chars[start - 1]) && i - start < 32 {
            start -= 1;
        }
        while start < i && matches!(chars[start], '.' | '-') {
            start += 1;
        }
        let name_len = i - start;
        if name_len < 2 {
            continue;
        }
        // Reject URL fragments like example.com/page#1234.
        if start > 0 && matches!(chars[start - 1], '/' | ':') {
            continue;
        }
        let has_letter_or_cjk = chars[start..i]
            .iter()
            .any(|&c| c.is_ascii_alphabetic() || is_cjk(c));
        if !has_letter_or_cjk {
            continue;
        }
        if let Some(r) = line.sub_rect(start, i + 5) {
            out.push(r);
        }
    }
}

fn detect_telegram_links(line: &CharLine, chars: &[char], out: &mut Vec<Rect>) {
    let lower: Vec<char> = chars.iter().map(|c| c.to_ascii_lowercase()).collect();
    let prefixes: [&[char]; 2] = [
        &['t', '.', 'm', 'e', '/'],
        &['t', 'e', 'l', 'e', 'g', 'r', 'a', 'm', '.', 'm', 'e', '/'],
    ];

    let mut i = 0;
    while i < lower.len() {
        let matched = prefixes.iter().find_map(|prefix| {
            let plen = prefix.len();
            if i + plen < lower.len()
                && lower[i..i + plen] == **prefix
                && (i == 0 || !lower[i - 1].is_ascii_alphanumeric())
            {
                Some(plen)
            } else {
                None
            }
        });
        let Some(plen) = matched else {
            i += 1;
            continue;
        };
        let mut handle_start = i + plen;
        if handle_start + 2 < lower.len()
            && lower[handle_start] == 's'
            && lower[handle_start + 1] == '/'
        {
            handle_start += 2;
        }
        let mut end = handle_start;
        while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
            end += 1;
        }
        let handle_len = end - handle_start;
        if (5..=32).contains(&handle_len)
            && chars[handle_start].is_ascii_alphabetic()
            && let Some(r) = line.sub_rect(i, end)
        {
            out.push(r);
        }
        i = end.max(i + 1);
    }
}

#[derive(Clone, Copy)]
enum LabelKind {
    NumericOnly,
    IdOrHandle,
    StrictColonIdOrHandle,
    HandleOrId,
    NicknameField,
}

fn detect_labeled_accounts(
    line: &CharLine,
    chars: &[char],
    chat_confirmed: bool,
    out: &mut Vec<Rect>,
) {
    const LABELS: &[(&str, LabelKind)] = &[
        ("qq账号", LabelKind::NumericOnly),
        ("qq帐号", LabelKind::NumericOnly),
        ("qq群号", LabelKind::NumericOnly),
        ("qq群", LabelKind::NumericOnly),
        ("qq号", LabelKind::NumericOnly),
        ("企鹅号", LabelKind::NumericOnly),
        ("群号", LabelKind::NumericOnly),
        ("q号", LabelKind::NumericOnly),
        ("qq", LabelKind::NumericOnly),
        ("discord id", LabelKind::IdOrHandle),
        ("user id", LabelKind::IdOrHandle),
        ("userid", LabelKind::IdOrHandle),
        ("用户id", LabelKind::IdOrHandle),
        ("dc id", LabelKind::IdOrHandle),
        ("uid", LabelKind::IdOrHandle),
        ("账号", LabelKind::IdOrHandle),
        ("帐号", LabelKind::IdOrHandle),
        ("id", LabelKind::StrictColonIdOrHandle),
        ("discord", LabelKind::HandleOrId),
        ("telegram", LabelKind::HandleOrId),
        ("wechat", LabelKind::HandleOrId),
        ("微信号", LabelKind::HandleOrId),
        ("微信", LabelKind::HandleOrId),
        ("电报", LabelKind::HandleOrId),
        ("username", LabelKind::HandleOrId),
        ("用户名", LabelKind::HandleOrId),
        ("handle", LabelKind::HandleOrId),
        ("dc", LabelKind::HandleOrId),
        ("tg", LabelKind::HandleOrId),
        ("wx", LabelKind::HandleOrId),
        ("群昵称", LabelKind::NicknameField),
        ("群名片", LabelKind::NicknameField),
        ("昵称", LabelKind::NicknameField),
    ];

    let lower: Vec<char> = chars.iter().map(|c| c.to_ascii_lowercase()).collect();
    let mut i = 0;
    while i < lower.len() {
        let mut matched_label: Option<(usize, LabelKind)> = None;
        for &(label, kind) in LABELS {
            let lchars: Vec<char> = label.chars().collect();
            let llen = lchars.len();
            if i + llen > lower.len() || lower[i..i + llen] != lchars[..] {
                continue;
            }
            let ascii_label = lchars[0].is_ascii_alphabetic();
            if ascii_label && i > 0 && lower[i - 1].is_ascii_alphanumeric() {
                continue;
            }
            if lchars[llen - 1].is_ascii_alphabetic()
                && i + llen < lower.len()
                && lower[i + llen].is_ascii_alphanumeric()
            {
                continue;
            }
            matched_label = Some((llen, kind));
            break;
        }

        let Some((llen, kind)) = matched_label else {
            i += 1;
            continue;
        };

        let mut pos = i + llen;
        let mut saw_explicit_sep = false;
        while pos < chars.len()
            && (chars[pos].is_whitespace() || matches!(chars[pos], ':' | '：' | '=' | '#'))
        {
            if matches!(chars[pos], ':' | '：' | '=' | '#') {
                saw_explicit_sep = true;
            }
            pos += 1;
        }
        if pos >= chars.len() {
            i += llen;
            continue;
        }

        match kind {
            LabelKind::NumericOnly => {
                if let Some(end) = match_numeric_id(chars, pos, 5, 12, false) {
                    if let Some(r) = line.sub_rect(pos, end) {
                        out.push(r);
                    }
                    i = end;
                    continue;
                }
            }
            LabelKind::IdOrHandle | LabelKind::StrictColonIdOrHandle => {
                let need_sep = matches!(kind, LabelKind::StrictColonIdOrHandle);
                if !need_sep || saw_explicit_sep {
                    if let Some(end) = match_numeric_id(chars, pos, 5, 20, true) {
                        if let Some(r) = line.sub_rect(pos, end) {
                            out.push(r);
                        }
                        i = end;
                        continue;
                    }
                    if saw_explicit_sep && let Some(end) = match_account_handle(chars, pos) {
                        if let Some(r) = line.sub_rect(pos, end) {
                            out.push(r);
                        }
                        i = end;
                        continue;
                    }
                }
            }
            LabelKind::HandleOrId => {
                if saw_explicit_sep || chars[pos] == '@' {
                    if let Some(end) = match_account_handle(chars, pos)
                        .or_else(|| match_numeric_id(chars, pos, 5, 20, true))
                    {
                        if let Some(r) = line.sub_rect(pos, end) {
                            out.push(r);
                        }
                        i = end;
                        continue;
                    }
                } else if let Some(end) = match_numeric_id(chars, pos, 5, 20, false) {
                    if let Some(r) = line.sub_rect(pos, end) {
                        out.push(r);
                    }
                    i = end;
                    continue;
                }
            }
            LabelKind::NicknameField => {
                if saw_explicit_sep {
                    let mut end = pos;
                    while end < chars.len()
                        && end - pos < 24
                        && !matches!(chars[end], ',' | '，' | ';' | '；' | '|' | '｜')
                    {
                        end += 1;
                    }
                    while end > pos && chars[end - 1].is_whitespace() {
                        end -= 1;
                    }
                    if end > pos
                        && let Some(r) = line.sub_rect(pos, end)
                    {
                        out.push(r);
                        i = end;
                        continue;
                    }
                }
            }
        }
        i += llen;
    }

    // In confirmed chat context, also detect parenthesized QQ numbers like "张三(123456789)".
    if chat_confirmed {
        for (idx, &ch) in chars.iter().enumerate() {
            if !matches!(ch, '(' | '（') || idx == 0 {
                continue;
            }
            let prev_name = chars[idx - 1].is_ascii_alphanumeric()
                || is_cjk(chars[idx - 1])
                || (idx >= 2 && chars[idx - 1].is_whitespace() && is_cjk(chars[idx - 2]));
            if !prev_name {
                continue;
            }
            let start = idx + 1;
            if let Some(end) = match_numeric_id(chars, start, 5, 11, false)
                && end < chars.len()
                && matches!(chars[end], ')' | '）')
                && let Some(r) = line.sub_rect(start, end)
            {
                out.push(r);
            }
        }
    }
}

fn match_numeric_id(
    chars: &[char],
    start: usize,
    min_len: usize,
    max_len: usize,
    allow_leading_zero: bool,
) -> Option<usize> {
    if start >= chars.len() || !chars[start].is_ascii_digit() {
        return None;
    }
    if !allow_leading_zero && chars[start] == '0' {
        return None;
    }
    let mut end = start;
    while end < chars.len() && chars[end].is_ascii_digit() {
        end += 1;
    }
    let len = end - start;
    if !(min_len..=max_len).contains(&len) {
        return None;
    }
    if end < chars.len() {
        let next = chars[end];
        if next.is_ascii_alphabetic() || matches!(next, '.' | ':' | '%' | '_' | '/' | '\\') {
            return None;
        }
    }
    Some(end)
}

fn match_account_handle(chars: &[char], start: usize) -> Option<usize> {
    if start >= chars.len() {
        return None;
    }
    let mut end = start;
    if chars[end] == '@' {
        end += 1;
    }
    let body_start = end;
    while end < chars.len() && (is_ascii_handle_char(chars[end]) || chars[end] == '#') {
        end += 1;
    }
    while end > body_start && matches!(chars[end - 1], '.' | '-' | '#') {
        end -= 1;
    }
    let body_len = end - body_start;
    if !(3..=36).contains(&body_len) {
        return None;
    }
    let text: String = chars[body_start..end].iter().collect();
    if is_generic_non_account_word(&text) {
        return None;
    }
    if !text.chars().any(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some(end)
}

fn is_generic_non_account_word(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "true"
            | "false"
            | "null"
            | "none"
            | "auto"
            | "default"
            | "unknown"
            | "error"
            | "success"
            | "failed"
            | "enabled"
            | "disabled"
            | "http"
            | "https"
            | "localhost"
    )
}

fn is_email_local_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-')
}

fn is_ascii_handle_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')
}

fn is_discord_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || is_cjk(c) || matches!(c, '_' | '.' | '-')
}

fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF
    )
}

// ============================================================================
// Geometry & Post-Processing
// ============================================================================

fn rect_from_ocr(bounds: OcrBoundingBox) -> Rect {
    Rect {
        x: bounds.x as f64,
        y: bounds.y as f64,
        width: bounds.width as f64,
        height: bounds.height as f64,
    }
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = (a.x + a.width).max(b.x + b.width);
    let bottom = (a.y + a.height).max(b.y + b.height);
    Rect {
        x,
        y,
        width: right - x,
        height: bottom - y,
    }
}

fn horizontal_overlap(a: Rect, b: Rect) -> f64 {
    (a.x + a.width).min(b.x + b.width) - a.x.max(b.x)
}

fn clamp_rect(rect: Rect, max_w: f64, max_h: f64) -> Rect {
    let x0 = rect.x.clamp(0.0, max_w);
    let y0 = rect.y.clamp(0.0, max_h);
    let x1 = (rect.x + rect.width).clamp(0.0, max_w);
    let y1 = (rect.y + rect.height).clamp(0.0, max_h);
    Rect {
        x: x0,
        y: y0,
        width: (x1 - x0).max(0.0),
        height: (y1 - y0).max(0.0),
    }
}

fn pad_avatar(rect: Rect, max_w: f64, max_h: f64) -> Rect {
    let pad = (rect.width.max(rect.height) * 0.06).clamp(2.0, 6.0);
    clamp_rect(
        Rect {
            x: rect.x - pad,
            y: rect.y - pad,
            width: rect.width + pad * 2.0,
            height: rect.height + pad * 2.0,
        },
        max_w,
        max_h,
    )
}

fn pad_text(rect: Rect, max_w: f64, max_h: f64) -> Rect {
    let pad_x = (rect.height * 0.14).clamp(2.0, 6.0);
    let pad_y = (rect.height * 0.12).clamp(2.0, 5.0);
    clamp_rect(
        Rect {
            x: rect.x - pad_x,
            y: rect.y - pad_y,
            width: rect.width + pad_x * 2.0,
            height: rect.height + pad_y * 2.0,
        },
        max_w,
        max_h,
    )
}

fn overlap_metrics(a: Rect, b: Rect) -> (f64, f64) {
    let Some(inter) = a.intersection(b) else {
        return (0.0, 0.0);
    };
    let inter_area = inter.width * inter.height;
    let area_a = (a.width * a.height).max(1.0);
    let area_b = (b.width * b.height).max(1.0);
    let union_area = (area_a + area_b - inter_area).max(1.0);
    let min_area = area_a.min(area_b);
    (inter_area / union_area, inter_area / min_area)
}

fn finalize_regions(raw: Vec<PrivacyRegion>, img_w: f64, img_h: f64) -> Vec<PrivacyRegion> {
    let mut merged: Vec<PrivacyRegion> = Vec::new();
    for mut item in raw {
        item.bounds = clamp_rect(item.bounds, img_w, img_h);
        if item.bounds.width < 2.0 || item.bounds.height < 2.0 {
            continue;
        }
        let existing = merged.iter_mut().find(|other| {
            if other.avatar != item.avatar {
                return false;
            }
            let (iou, min_cov) = overlap_metrics(other.bounds, item.bounds);
            iou >= 0.45 || min_cov >= 0.72
        });
        if let Some(other) = existing {
            other.bounds = clamp_rect(union_rect(other.bounds, item.bounds), img_w, img_h);
        } else {
            merged.push(item);
        }
    }

    merged.sort_by(|a, b| {
        a.bounds
            .y
            .total_cmp(&b.bounds.y)
            .then_with(|| a.bounds.x.total_cmp(&b.bounds.x))
            .then_with(|| b.avatar.cmp(&a.avatar))
    });
    merged.truncate(MAX_REGIONS);
    merged
}

/// Last resort for a manual tap on a label or icon that the recognizer skipped.
/// Look only in the immediate neighbourhood. Never expand to a whole paragraph.
pub(super) fn at_point(image: &CapturedImage, point: crate::Point) -> Option<PrivacyRegion> {
    let view = ImageView::new(image);
    let x = point.x as usize;
    let y = point.y as usize;
    if x >= view.width || y >= view.height {
        return None;
    }
    let top = y.saturating_sub(112);
    let bottom = (y + 113).min(view.height);
    let left = x.saturating_sub(160);
    let right = (x + 161).min(view.width);
    let (bg, coverage) = view.dominant_color(left, top, right, bottom, 3);
    if coverage < 0.32 {
        return None;
    }
    let ink = |x, y| view.pixel(x, y).diff(bg) > 60;
    // Find the contiguous span around the clicked glyph, bridging antialiasing gaps.
    fn span(
        min: usize,
        max: usize,
        pos: usize,
        gap: usize,
        occupied: impl Fn(usize) -> bool,
    ) -> Option<(usize, usize)> {
        let near = (pos.saturating_sub(6).max(min)..(pos + 7).min(max))
            .filter(|&i| occupied(i))
            .min_by_key(|&i| pos.abs_diff(i))?;
        let mut a = near;
        let mut b = near + 1;
        for i in (min..near).rev() {
            if a - i > gap + 1 {
                break;
            }
            if occupied(i) {
                a = i;
            }
        }
        for i in (near + 1)..max {
            if i - b > gap {
                break;
            }
            if occupied(i) {
                b = i + 1;
            }
        }
        Some((a, b))
    }
    let col =
        |l: usize, r: usize| move |row| (l..r).filter(|&xx| ink(xx, row)).take(2).count() >= 2;
    let (y0, y1) = span(
        top,
        bottom,
        y,
        3,
        col(x.saturating_sub(12), (x + 13).min(view.width)),
    )?;
    let height = y1 - y0;
    if !(6..=162).contains(&height) {
        return None;
    }
    let (x0, x1) = span(left, right, x, (height / 3).clamp(3, 12), |xx| {
        (y0..y1).filter(|&yy| ink(xx, yy)).take(2).count() >= 2
    })?;
    // Reaching a search-window edge is not a detected boundary. In particular
    // a row highlight near the image edge can be narrower than the size limit.
    if x1 <= x0 + 2
        || x1 - x0 >= 310
        || (x0 == left && left > 0)
        || (x1 == right && right < view.width)
        || (x0 == 0 && x1 == view.width)
    {
        return None;
    }
    let (y0, y1) = span(top, bottom, y, 3, col(x0, x1))?;
    if (y0 == top && top > 0) || (y1 == bottom && bottom < view.height) {
        return None;
    }
    let b = Rect {
        x: x0 as f64,
        y: y0 as f64,
        width: (x1 - x0) as f64,
        height: (y1 - y0) as f64,
    };
    if b.height > 166. || b.width > b.height * 14. {
        return None;
    }
    let avatar = b.height >= 18. && (0.75..=1.35).contains(&(b.width / b.height));
    let pad = if avatar { pad_avatar } else { pad_text };
    Some(PrivacyRegion {
        avatar,
        bounds: pad(b, view.width as f64, view.height as f64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Canvas {
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    }

    impl Canvas {
        fn new(width: u32, height: u32, bg: (u8, u8, u8)) -> Self {
            let mut pixels = vec![0u8; width as usize * height as usize * 4];
            for px in pixels.as_chunks_mut::<4>().0 {
                px[0] = bg.2;
                px[1] = bg.1;
                px[2] = bg.0;
                px[3] = 255;
            }
            Self {
                width,
                height,
                pixels,
            }
        }

        fn set(&mut self, x: i32, y: i32, rgb: (u8, u8, u8)) {
            if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
                return;
            }
            let idx = (y as usize * self.width as usize + x as usize) * 4;
            self.pixels[idx] = rgb.2;
            self.pixels[idx + 1] = rgb.1;
            self.pixels[idx + 2] = rgb.0;
            self.pixels[idx + 3] = 255;
        }

        fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: (u8, u8, u8)) {
            for py in y..y + h {
                for px in x..x + w {
                    self.set(px, py, rgb);
                }
            }
        }

        fn fill_rounded_avatar(
            &mut self,
            x: i32,
            y: i32,
            size: i32,
            base: (u8, u8, u8),
            accent: (u8, u8, u8),
        ) {
            let r = (size / 6).max(3);
            for dy in 0..size {
                for dx in 0..size {
                    let cx = if dx < r {
                        r - dx
                    } else if dx >= size - r {
                        dx - (size - r - 1)
                    } else {
                        0
                    };
                    let cy = if dy < r {
                        r - dy
                    } else if dy >= size - r {
                        dy - (size - r - 1)
                    } else {
                        0
                    };
                    if cx * cx + cy * cy <= r * r {
                        let color = if dy > size / 2 && (dx - size / 2).abs() < size / 3 {
                            accent
                        } else {
                            base
                        };
                        self.set(x + dx, y + dy, color);
                    }
                }
            }
        }

        fn fill_circle_avatar(
            &mut self,
            x: i32,
            y: i32,
            size: i32,
            base: (u8, u8, u8),
            accent: (u8, u8, u8),
        ) {
            let radius = size as f64 * 0.5;
            let cx = x as f64 + radius;
            let cy = y as f64 + radius;
            for py in y..y + size {
                for px in x..x + size {
                    let dx = px as f64 + 0.5 - cx;
                    let dy = py as f64 + 0.5 - cy;
                    let dist = dx.hypot(dy);
                    if dist <= radius {
                        let color = if dist < radius * 0.45 { accent } else { base };
                        self.set(px, py, color);
                    }
                }
            }
        }

        fn paint_text_strokes(&mut self, rect: Rect, fg: (u8, u8, u8)) {
            let x0 = rect.x.round() as i32;
            let y0 = rect.y.round() as i32;
            let x1 = (rect.x + rect.width).round() as i32;
            let y1 = (rect.y + rect.height).round() as i32;
            for py in (y0 + 3..y1 - 3).step_by(2) {
                for px in (x0 + 2..x1 - 2).step_by(3) {
                    self.set(px, py, fg);
                }
            }
        }

        fn into_image(self) -> CapturedImage {
            CapturedImage {
                width: self.width,
                height: self.height,
                pixels: self.pixels,
            }
        }
    }

    fn ocr_word(text: &str, x: f32, y: f32, width: f32, height: f32) -> OcrWord {
        OcrWord {
            text: text.into(),
            bounding_box: OcrBoundingBox {
                x,
                y,
                width,
                height,
            },
        }
    }

    fn ocr_line(words: Vec<OcrWord>) -> OcrLine {
        let text = words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let mut iter = words.iter().map(|w| w.bounding_box);
        let first = iter.next().unwrap_or_default();
        let bounding_box = iter.fold(first, |acc, b| {
            let x = acc.x.min(b.x);
            let y = acc.y.min(b.y);
            let right = (acc.x + acc.width).max(b.x + b.width);
            let bottom = (acc.y + acc.height).max(b.y + b.height);
            OcrBoundingBox {
                x,
                y,
                width: right - x,
                height: bottom - y,
            }
        });
        OcrLine {
            text,
            bounding_box,
            words,
        }
    }

    fn has_region_covering(
        regions: &[PrivacyRegion],
        avatar: bool,
        target: Rect,
        min_coverage: f64,
    ) -> bool {
        regions.iter().any(|r| {
            r.avatar == avatar
                && r.bounds.intersection(target).is_some_and(|inter| {
                    (inter.width * inter.height) / (target.width * target.height).max(1.0)
                        >= min_coverage
                })
        })
    }

    fn overlaps_any(regions: &[PrivacyRegion], target: Rect) -> bool {
        regions
            .iter()
            .any(|r| r.bounds.intersection(target).is_some())
    }

    #[test]
    fn desktop_composer_is_independent_of_call_panel_and_skips_drafts() {
        for text in [Some((108, 109, 118)), Some((246, 246, 246)), None] {
            let mut c = Canvas::new(1620, 1080, (18, 18, 20));
            c.fill_rect(440, 58, 1180, 1022, (26, 26, 30));
            c.fill_rect(128, 58, 2, 780, (44, 44, 49));
            c.fill_rect(13, 838, 411, 228, (41, 41, 46));
            c.fill_rect(454, 964, 1152, 102, (34, 35, 39));
            if let Some(fg) = text {
                c.fill_rect(568, 1002, 355, 27, fg);
            }
            for y in [190, 390, 590] {
                c.fill_circle_avatar(470, y - 28, 70, (145, 75, 133), (227, 175, 190));
                c.fill_rect(570, y - 20, 142, 22, (215, 112, 48));
                c.fill_rect(570, y + 25, 430, 25, (245, 245, 245));
                for x in [730, 743, 761, 774] {
                    c.fill_rect(x, y - 17, 9, 17, (129, 130, 138));
                }
                for dy in [-11, -3] {
                    c.fill_rect(756, y + dy, 2, 3, (129, 130, 138));
                }
            }
            let masks = chat_masks(&c.into_image()).unwrap().automatic;
            let covered = |x, y| {
                masks
                    .iter()
                    .any(|b| b.bounds.contains(crate::Point { x, y }))
            };
            assert!(covered(128., 888.) && covered(128., 1007.));
            assert_eq!(covered(825., 1013.), text == Some((108, 109, 118)));
            assert!(!covered(680., 422.) && !covered(1495., 1015.));
        }
    }

    #[test]
    fn light_qq_masks_profile_header_previews_and_ranked_sender_only() {
        let mut c = Canvas::new(1130, 820, (245, 245, 245));
        let line = (235, 235, 235);
        c.fill_rect(0, 0, 1130, 43, (200, 200, 200));
        c.fill_rect(56, 43, 1, 777, line);
        c.fill_rect(368, 43, 2, 777, line);
        c.fill_rect(370, 101, 760, 1, line);
        c.fill_rect(370, 645, 760, 1, line);
        c.fill_rect(74, 57, 243, 32, line);
        c.fill_rect(390, 65, 189, 16, (0, 0, 0));
        c.fill_rect(71, 140, 45, 45, (65, 71, 117));
        c.fill_rect(132, 143, 150, 16, (0, 0, 0));
        c.fill_rect(132, 174, 203, 12, (154, 154, 154));
        c.fill_rect(390, 221, 36, 36, (95, 108, 138));
        c.fill_rect(436, 221, 68, 18, (229, 229, 229));
        c.fill_rect(440, 226, 58, 11, (161, 161, 161));
        c.fill_rect(514, 223, 58, 14, (154, 154, 154));
        c.fill_rect(436, 245, 200, 73, (255, 255, 255));
        c.fill_rect(449, 265, 140, 22, (0, 0, 0));
        let mut masks = vec![PrivacyRegion {
            avatar: false,
            bounds: Rect {
                x: 332.,
                y: 65.,
                width: 15.,
                height: 16.,
            },
        }];
        qq::enhance(&ImageView::new(&c.into_image()), &mut masks);
        let covered = |x, y| {
            masks
                .iter()
                .any(|b| b.bounds.contains(crate::Point { x, y }))
        };
        for (x, y) in [
            (80., 20.),
            (120., 20.),
            (533., 70.),
            (98., 157.),
            (230., 145.),
            (330., 180.),
            (419., 238.),
            (568., 232.),
        ] {
            assert!(covered(x, y), "missed {x} {y}");
        }
        assert!(
            !covered(477., 268.)
                && !covered(341., 72.)
                && !covered(124., 70.)
                && !covered(530., 698.)
        );
    }

    #[test]
    fn desktop_chat_prefers_sender_lane_over_server_strip_and_ignores_body() {
        let mut c = Canvas::new(1520, 940, (18, 18, 20));
        c.fill_rect(442, 58, 1078, 882, (26, 26, 30));
        c.fill_rect(131, 58, 2, 745, (55, 55, 63));
        let gray = (129, 130, 138);
        for y in [201, 388, 605] {
            c.fill_circle_avatar(30, y - 25, 70, (96, 77, 202), (210, 210, 55));
            c.fill_rect(178, y - 32, 160, 26, (179, 182, 185));
            // Narrow transparent sprite in one row and full circle in others.
            if y == 201 {
                c.fill_rect(502, y - 19, 15, 61, (208, 190, 154));
            } else {
                c.fill_circle_avatar(471, y - 28, 70, (145, 75, 133), (227, 175, 190));
            }
            c.fill_rect(570, y - 20, 142, 22, (215, 112, 48));
            c.fill_rect(570, y + 25, 430, 25, (245, 245, 245));
            for x in [730, 743, 761, 774] {
                c.fill_rect(x, y - 17, 9, 17, gray);
            }
            for start in [y - 11, y - 3] {
                c.fill_rect(756, start, 2, 3, gray);
            }
        }
        c.fill_rect(570, 670, 217, 41, (38, 41, 71));
        let input = c.into_image();
        let result = chat_masks(&input).expect("repeated chat layout");
        for y in [201., 388., 605.] {
            let hit = |x, dy, icon| {
                result
                    .automatic
                    .iter()
                    .any(|b| b.avatar == icon && b.bounds.contains(crate::Point { x, y: y + dy }))
            };
            assert!(
                hit(510., 12., true) && hit(602., -9., false),
                "{:?}",
                result.automatic
            );
            assert!(hit(59., 7., true) && hit(232., -20., false));
            assert!(!hit(697., 35., false) && !hit(754., -12., false));
        }
        assert!(
            result
                .automatic
                .iter()
                .any(|b| b.bounds.contains(crate::Point { x: 689., y: 691. }))
        );
    }

    #[test]
    fn repeated_rank_chips_confirm_chat_without_ocr_but_icons_alone_do_not() {
        for ranks in [false, true] {
            let mut c = Canvas::new(920, 630, (245, 245, 245));
            for y in [40, 245, 440] {
                c.fill_rounded_avatar(20, y, 80, (40, 120, 165), (250, 180, 70));
                if ranks {
                    c.fill_rect(113, y + 3, 99, 32, (228, 228, 228));
                    c.fill_rect(126, y + 10, 24, 15, (155, 155, 155));
                }
                c.fill_rect(222, y + 6, 49, 23, (161, 161, 161));
                c.fill_rect(113, y + 46, 245, 80, (255, 255, 255));
                if y > 40 {
                    // A dark sticker touches the lower part of the portrait.
                    c.fill_rect(100, y + 48, 21, 25, (30, 30, 30));
                }
            }
            let result = detect(&c.into_image(), &OcrResult::default());
            if ranks {
                assert_eq!(result.iter().filter(|m| m.avatar).count(), 3);
                for y in [40., 245., 440.] {
                    assert!(
                        has_region_covering(
                            &result,
                            false,
                            Rect {
                                x: 222.,
                                y: y + 6.,
                                width: 49.,
                                height: 23.
                            },
                            0.94
                        ),
                        "{result:?}"
                    );
                    assert!(!overlaps_any(
                        &result,
                        Rect {
                            x: 118.,
                            y: y + 55.,
                            width: 220.,
                            height: 55.
                        }
                    ));
                }
            } else {
                assert!(result.is_empty());
            }
        }
    }

    #[test]
    fn dark_reply_connectors_separate_identity_from_body_even_when_ocr_skips_a_name() {
        let mut c = Canvas::new(820, 520, (32, 33, 38));
        let mut lines = vec![];
        for y in [72, 242, 412] {
            c.fill_circle_avatar(18, y, 80, (115, 72, 222), (240, 221, 100));
            c.fill_rect(58, y - 24, 2, 23, (91, 96, 103));
            c.fill_rect(58, y - 24, 56, 3, (91, 96, 103));
            c.fill_circle_avatar(120, y - 38, 30, (201, 135, 77), (96, 63, 45));
            c.fill_rect(158, y - 35, 93, 21, (135, 160, 212));
            c.fill_rect(269, y - 35, 200, 21, (240, 240, 241));
            c.fill_rect(120, y + 6, 63, 25, (221, 130, 44));
            c.fill_rect(198, y + 8, 55, 21, (79, 83, 88));
            c.fill_rect(265, y + 11, 43, 15, (146, 147, 150));
            c.fill_rect(120, y + 50, 310, 26, (235, 234, 230));
            lines.push(ocr_line(vec![
                ocr_word("user", 158., (y - 34) as f32, 93., 20.),
                ocr_word("quote content", 269., (y - 34) as f32, 200., 20.),
                ocr_word("@cobalt", 503., (y - 34) as f32, 86., 20.),
            ]));
            lines.push(ocr_line(vec![ocr_word(
                "12:31",
                265.,
                (y + 11) as f32,
                43.,
                15.,
            )]));
            lines.push(ocr_line(vec![ocr_word(
                "ordinary message",
                120.,
                (y + 50) as f32,
                310.,
                26.,
            )]));
        }
        let image = c.into_image();
        let m = detect(
            &image,
            &OcrResult {
                lines,
                ..Default::default()
            },
        );
        for y in [72., 242., 412.] {
            let at = |x, y| m.iter().any(|r| r.bounds.contains(crate::Point { x, y }));
            assert!(
                at(58., y + 40.) && at(133., y - 22.) && at(187., y - 22.) && at(146., y + 16.),
                "{m:?}"
            );
            assert!(at(534., y - 23.), "{m:?}");
            assert!(!at(320., y - 23.) && !at(189., y + 63.), "{m:?}");
        }
    }

    #[test]
    fn tapped_avatar_in_bordered_highlight_is_not_a_whole_row() {
        let mut c = Canvas::new(1049, 655, (26, 26, 30));
        c.fill_rect(2, 6, 1047, 172, (41, 41, 46));
        c.fill_rect(0, 0, 2, 655, (18, 18, 20));
        for y in [68, 229, 389] {
            c.fill_circle_avatar(36, y, 88, (110, 66, 102), (95, 175, 161));
            c.fill_rect(159, y + 4, 142, 34, (178, 160, 109));
            c.fill_rect(159, y + 59, 301, 31, (242, 241, 241));
        }
        let image = c.into_image();
        let mut scan = scan(&image, &OcrResult::default());
        // An OCR rectangle can include the portrait, timestamp and message.
        scan.targets.insert(
            0,
            PrivacyRegion {
                bounds: Rect {
                    x: 0.,
                    y: 15.,
                    width: 226.,
                    height: 168.,
                },
                avatar: false,
            },
        );
        let mut touch = crate::TouchUp {
            targets: scan.targets,
            size: (1049, 655),
            offset: crate::Point::default(),
        };
        for (x, y) in [(67., 88.), (80., 110.), (99., 134.)] {
            let got = touch.pick(crate::Point { x, y }).expect("portrait");
            assert!(got.avatar, "{got:?}");
            assert!(got.bounds.x + got.bounds.width < 155. && got.bounds.height <= 110.);
            assert!(got.bounds.contains(crate::Point { x: 80., y: 110. }));
        }
        // If the portrait itself goes undetected, do not accept a whole-row box.
        touch.targets.retain(|m| !m.avatar || m.bounds.y > 150.);
        assert!(touch.pick(crate::Point { x: 80., y: 110. }).is_none());
        // A column of reply icons elsewhere does not hide this row's text target.
        touch.targets.clear();
        for y in [14., 245.] {
            touch.targets.push(PrivacyRegion {
                avatar: true,
                bounds: Rect {
                    x: 155.,
                    y,
                    width: 40.,
                    height: 40.,
                },
            });
        }
        touch.targets.push(PrivacyRegion {
            avatar: false,
            bounds: Rect {
                x: 155.,
                y: 130.,
                width: 138.,
                height: 28.,
            },
        });
        assert!(
            !touch
                .pick(crate::Point { x: 178., y: 146. })
                .unwrap()
                .avatar
        );
    }

    #[test]
    fn tapping_an_unbounded_background_band_never_masks_the_row() {
        let mut c = Canvas::new(900, 400, (23, 23, 26));
        c.fill_rect(0, 130, 900, 70, (90, 91, 97));
        let image = c.into_image();
        assert!(at_point(&image, crate::Point { x: 66., y: 160. }).is_none());
    }

    #[test]
    fn touchup_finds_only_nearby_pixels_and_leaves_blank_space_alone() {
        let mut c = Canvas::new(600, 250, (244, 244, 244));
        c.fill_rect(102, 50, 86, 21, (126, 126, 126));
        c.fill_rect(220, 50, 78, 21, (126, 126, 126));
        c.fill_circle_avatar(28, 45, 50, (210, 144, 81), (150, 80, 90));
        let image = c.into_image();
        let picked = at_point(&image, crate::Point { x: 145., y: 60. }).unwrap();
        assert!(!picked.avatar && picked.bounds.contains(crate::Point { x: 104., y: 62. }));
        assert!(!picked.bounds.contains(crate::Point { x: 230., y: 58. }));
        assert!(
            at_point(&image, crate::Point { x: 52., y: 63. })
                .unwrap()
                .avatar
        );
        assert!(at_point(&image, crate::Point { x: 500., y: 190. }).is_none());
    }

    #[test]
    fn ocr_dropped_underscore_requires_an_actual_stroke() {
        let line = ocr_line(vec![
            ocr_word("@cloud", 20., 8., 82., 20.),
            ocr_word("example", 115., 8., 86., 20.),
            ocr_word("tomorrow", 215., 8., 116., 20.),
        ]);
        let ocr = OcrResult {
            text: String::new(),
            lines: vec![line],
        };
        let mut img = Canvas::new(350, 60, (249, 249, 249));
        let plain = detect(&Canvas::new(350, 60, (249, 249, 249)).into_image(), &ocr);
        assert!(plain.iter().all(|m| m.bounds.x + m.bounds.width < 115.));
        img.fill_rect(104, 31, 10, 1, (28, 28, 28));
        let joined = detect(&img.into_image(), &ocr);
        assert!(
            joined
                .iter()
                .any(|m| m.bounds.x <= 20. && m.bounds.x + m.bounds.width >= 201.)
        );
        assert!(joined.iter().all(|m| m.bounds.x + m.bounds.width < 215.));
    }

    #[test]
    fn detects_discord_dark_avatars_nicknames_mentions_and_tags() {
        let mut canvas = Canvas::new(560, 220, (49, 51, 56));
        canvas.fill_circle_avatar(20, 24, 40, (88, 101, 242), (240, 242, 255));
        canvas.fill_circle_avatar(20, 128, 40, (59, 165, 93), (235, 250, 240));

        let line1 = ocr_line(vec![
            ocr_word("Alice", 76.0, 24.0, 48.0, 20.0),
            ocr_word("今天", 136.0, 24.0, 32.0, 20.0),
            ocr_word("14:30", 174.0, 24.0, 48.0, 20.0),
        ]);
        let line2 = ocr_line(vec![
            ocr_word("请", 76.0, 50.0, 18.0, 20.0),
            ocr_word("@", 102.0, 50.0, 14.0, 20.0),
            ocr_word("bob_dev", 117.0, 50.0, 68.0, 20.0),
            ocr_word("看下第120行", 196.0, 50.0, 96.0, 20.0),
        ]);
        let line3 = ocr_line(vec![
            ocr_word("联系", 76.0, 76.0, 34.0, 20.0),
            ocr_word("charlie", 118.0, 76.0, 54.0, 20.0),
            ocr_word("#", 173.0, 76.0, 10.0, 20.0),
            ocr_word("4821", 184.0, 76.0, 36.0, 20.0),
            ocr_word("确认", 230.0, 76.0, 36.0, 20.0),
        ]);
        let line4 = ocr_line(vec![
            ocr_word("Bob", 76.0, 128.0, 36.0, 20.0),
            ocr_word("Today", 122.0, 128.0, 46.0, 20.0),
            ocr_word("at", 174.0, 128.0, 18.0, 20.0),
            ocr_word("2:35", 198.0, 128.0, 34.0, 20.0),
            ocr_word("PM", 238.0, 128.0, 24.0, 20.0),
        ]);
        let line5 = ocr_line(vec![ocr_word(
            "收到，14:40前回复",
            76.0,
            154.0,
            150.0,
            20.0,
        )]);

        canvas.paint_text_strokes(rect_from_ocr(line1.words[0].bounding_box), (235, 140, 60));
        canvas.paint_text_strokes(rect_from_ocr(line2.bounding_box), (220, 222, 226));
        canvas.paint_text_strokes(rect_from_ocr(line3.bounding_box), (220, 222, 226));
        canvas.paint_text_strokes(rect_from_ocr(line4.words[0].bounding_box), (110, 210, 160));
        canvas.paint_text_strokes(rect_from_ocr(line5.bounding_box), (220, 222, 226));

        let ocr = OcrResult {
            text: String::new(),
            lines: vec![line1, line2, line3, line4, line5],
        };
        let regions = detect(&canvas.into_image(), &ocr);

        assert!(has_region_covering(
            &regions,
            true,
            Rect {
                x: 20.0,
                y: 24.0,
                width: 40.0,
                height: 40.0,
            },
            0.95,
        ));
        assert!(has_region_covering(
            &regions,
            true,
            Rect {
                x: 20.0,
                y: 128.0,
                width: 40.0,
                height: 40.0,
            },
            0.95,
        ));
        assert!(has_region_covering(
            &regions,
            false,
            Rect {
                x: 76.0,
                y: 24.0,
                width: 48.0,
                height: 20.0,
            },
            0.95,
        ));
        assert!(has_region_covering(
            &regions,
            false,
            Rect {
                x: 76.0,
                y: 128.0,
                width: 36.0,
                height: 20.0,
            },
            0.95,
        ));
        // Split @bob_dev and charlie#4821 masked only on their tokens.
        assert!(has_region_covering(
            &regions,
            false,
            Rect {
                x: 102.0,
                y: 50.0,
                width: 83.0,
                height: 20.0,
            },
            0.95,
        ));
        assert!(has_region_covering(
            &regions,
            false,
            Rect {
                x: 118.0,
                y: 76.0,
                width: 102.0,
                height: 20.0,
            },
            0.95,
        ));
        // Prose, plain numbers, and timestamps remain unmasked.
        assert!(!overlaps_any(
            &regions,
            Rect {
                x: 196.0,
                y: 50.0,
                width: 96.0,
                height: 20.0,
            },
        ));
        assert!(!overlaps_any(
            &regions,
            Rect {
                x: 174.0,
                y: 24.0,
                width: 48.0,
                height: 20.0,
            },
        ));
        assert!(!overlaps_any(
            &regions,
            Rect {
                x: 76.0,
                y: 154.0,
                width: 150.0,
                height: 20.0,
            },
        ));
    }

    #[test]
    fn detects_qq_light_both_sides_group_cards_qq_id_and_cjk_mention() {
        let mut canvas = Canvas::new(520, 230, (242, 242, 242));
        // Left rounded-square avatar + white bubble
        canvas.fill_rounded_avatar(16, 24, 42, (95, 145, 225), (245, 215, 195));
        canvas.fill_rect(70, 48, 280, 58, (255, 255, 255));
        // Right rounded-square avatar + blue self bubble
        canvas.fill_rounded_avatar(460, 126, 42, (230, 125, 155), (255, 240, 220));
        canvas.fill_rect(276, 150, 172, 42, (0, 153, 255));

        let left_card = ocr_line(vec![
            ocr_word("LV12", 72.0, 24.0, 34.0, 18.0),
            ocr_word("小", 112.0, 24.0, 18.0, 18.0),
            ocr_word("青", 131.0, 24.0, 18.0, 18.0),
        ]);
        let left_body1 = ocr_line(vec![
            ocr_word("QQ号:", 82.0, 56.0, 48.0, 18.0),
            ocr_word("123456789", 136.0, 56.0, 86.0, 18.0),
            ocr_word("有空加我", 232.0, 56.0, 72.0, 18.0),
        ]);
        let left_body2 = ocr_line(vec![
            ocr_word("手机", 82.0, 80.0, 36.0, 18.0),
            ocr_word("138-1234-5678", 126.0, 80.0, 118.0, 18.0),
        ]);
        let right_card = ocr_line(vec![
            ocr_word("晴", 408.0, 126.0, 18.0, 18.0),
            ocr_word("晴", 427.0, 126.0, 18.0, 18.0),
        ]);
        let right_body = ocr_line(vec![
            ocr_word("好的", 290.0, 162.0, 36.0, 18.0),
            ocr_word("@", 336.0, 162.0, 14.0, 18.0),
            ocr_word("小", 351.0, 162.0, 18.0, 18.0),
            ocr_word("红", 370.0, 162.0, 18.0, 18.0),
            ocr_word("也", 400.0, 162.0, 18.0, 18.0),
            ocr_word("来", 419.0, 162.0, 18.0, 18.0),
        ]);

        canvas.paint_text_strokes(rect_from_ocr(left_card.bounding_box), (110, 110, 110));
        canvas.paint_text_strokes(rect_from_ocr(left_body1.bounding_box), (30, 30, 30));
        canvas.paint_text_strokes(rect_from_ocr(left_body2.bounding_box), (30, 30, 30));
        canvas.paint_text_strokes(rect_from_ocr(right_card.bounding_box), (110, 110, 110));
        canvas.paint_text_strokes(rect_from_ocr(right_body.bounding_box), (255, 255, 255));

        let ocr = OcrResult {
            text: String::new(),
            lines: vec![left_card, left_body1, left_body2, right_card, right_body],
        };
        let regions = detect(&canvas.into_image(), &ocr);

        assert!(has_region_covering(
            &regions,
            true,
            Rect {
                x: 16.0,
                y: 24.0,
                width: 42.0,
                height: 42.0,
            },
            0.95,
        ));
        assert!(has_region_covering(
            &regions,
            true,
            Rect {
                x: 460.0,
                y: 126.0,
                width: 42.0,
                height: 42.0,
            },
            0.95,
        ));
        // Both group cards covered.
        assert!(has_region_covering(
            &regions,
            false,
            Rect {
                x: 72.0,
                y: 24.0,
                width: 77.0,
                height: 18.0,
            },
            0.95,
        ));
        assert!(has_region_covering(
            &regions,
            false,
            Rect {
                x: 408.0,
                y: 126.0,
                width: 37.0,
                height: 18.0,
            },
            0.95,
        ));
        // Explicit QQ ID and split CJK @小红 masked cleanly.
        assert!(has_region_covering(
            &regions,
            false,
            Rect {
                x: 136.0,
                y: 56.0,
                width: 86.0,
                height: 18.0,
            },
            0.95,
        ));
        // An unrelated number in the message is not a user ID.
        assert!(!overlaps_any(
            &regions,
            Rect {
                x: 126.,
                y: 80.,
                width: 118.,
                height: 18.
            }
        ));
        assert!(has_region_covering(
            &regions,
            false,
            Rect {
                x: 336.0,
                y: 162.0,
                width: 52.0,
                height: 18.0,
            },
            0.95,
        ));
        // Message prose preserved.
        assert!(!overlaps_any(
            &regions,
            Rect {
                x: 232.0,
                y: 56.0,
                width: 72.0,
                height: 18.0,
            },
        ));
        assert!(!overlaps_any(
            &regions,
            Rect {
                x: 400.0,
                y: 162.0,
                width: 37.0,
                height: 18.0,
            },
        ));
    }

    #[test]
    fn detects_telegram_dark_bottom_aligned_monogram_consecutive_bubbles_and_tg_link() {
        let mut canvas = Canvas::new(480, 170, (14, 22, 33));
        // Consecutive bubbles from the same sender: Bubble 1 has colored name,
        // Bubble 2 carries the bottom-aligned avatar.
        canvas.fill_rect(68, 18, 290, 56, (24, 37, 51));
        canvas.fill_rect(68, 82, 230, 42, (24, 37, 51));
        canvas.fill_circle_avatar(16, 82, 40, (92, 142, 198), (245, 250, 255));

        let sender = ocr_line(vec![
            ocr_word("Alice", 80.0, 24.0, 44.0, 18.0),
            ocr_word("Chen", 130.0, 24.0, 42.0, 18.0),
        ]);
        let bubble1_body = ocr_line(vec![
            ocr_word("频道", 80.0, 48.0, 36.0, 18.0),
            ocr_word("t", 126.0, 48.0, 8.0, 18.0),
            ocr_word(".", 135.0, 48.0, 5.0, 18.0),
            ocr_word("me", 141.0, 48.0, 22.0, 18.0),
            ocr_word("/", 164.0, 48.0, 7.0, 18.0),
            ocr_word("alice_tg", 172.0, 48.0, 68.0, 18.0),
            ocr_word("14:30", 294.0, 50.0, 44.0, 14.0),
        ]);
        let monogram = ocr_line(vec![ocr_word("A", 29.0, 93.0, 14.0, 18.0)]);
        let bubble2_body = ocr_line(vec![
            ocr_word("第二条连续消息", 80.0, 94.0, 126.0, 18.0),
            ocr_word("14:31", 238.0, 96.0, 44.0, 14.0),
        ]);

        canvas.paint_text_strokes(rect_from_ocr(sender.bounding_box), (100, 181, 239));
        canvas.paint_text_strokes(rect_from_ocr(bubble1_body.bounding_box), (240, 240, 240));
        canvas.paint_text_strokes(rect_from_ocr(bubble2_body.bounding_box), (240, 240, 240));

        let ocr = OcrResult {
            text: String::new(),
            lines: vec![sender, bubble1_body, monogram, bubble2_body],
        };
        let regions = detect(&canvas.into_image(), &ocr);

        assert!(has_region_covering(
            &regions,
            true,
            Rect {
                x: 16.0,
                y: 82.0,
                width: 40.0,
                height: 40.0,
            },
            0.95,
        ));
        assert!(has_region_covering(
            &regions,
            false,
            Rect {
                x: 80.0,
                y: 24.0,
                width: 92.0,
                height: 18.0,
            },
            0.95,
        ));
        assert!(has_region_covering(
            &regions,
            false,
            Rect {
                x: 126.0,
                y: 48.0,
                width: 114.0,
                height: 18.0,
            },
            0.95,
        ));
        // Second bubble body and timestamps stay unmasked.
        assert!(!overlaps_any(
            &regions,
            Rect {
                x: 80.0,
                y: 94.0,
                width: 126.0,
                height: 18.0,
            },
        ));
        assert!(!overlaps_any(
            &regions,
            Rect {
                x: 294.0,
                y: 50.0,
                width: 44.0,
                height: 14.0,
            },
        ));
    }

    #[test]
    fn avoids_false_positives_on_non_chat_ui_code_files_and_plain_numbers() {
        let mut canvas = Canvas::new(620, 260, (30, 30, 30));
        // Horizontal toolbar of 4 icons (should be ignored as toolbar, not avatars).
        for idx in 0..4 {
            canvas.fill_rounded_avatar(80 + idx * 34, 16, 26, (90, 90, 110), (190, 190, 210));
        }
        // Small 16x16 file icons next to filenames.
        canvas.fill_rect(20, 74, 16, 16, (100, 160, 220));
        canvas.fill_rect(20, 102, 16, 16, (100, 160, 220));

        let lines = vec![
            ocr_line(vec![
                ocr_word("Toolbar", 214.0, 21.0, 74.0, 18.0),
                ocr_word("View", 298.0, 21.0, 44.0, 18.0),
            ]),
            ocr_line(vec![
                ocr_word("IMG_13812345678.png", 46.0, 72.0, 180.0, 18.0),
                ocr_word("2026/12/27", 250.0, 72.0, 90.0, 18.0),
                ocr_word("14:30", 350.0, 72.0, 48.0, 18.0),
            ]),
            ocr_line(vec![
                ocr_word("report_2026.pdf", 46.0, 100.0, 140.0, 18.0),
                ocr_word("1024", 250.0, 100.0, 44.0, 18.0),
                ocr_word("KB", 300.0, 100.0, 24.0, 18.0),
            ]),
            ocr_line(vec![
                ocr_word("@Override", 46.0, 136.0, 86.0, 18.0),
                ocr_word("fn", 142.0, 136.0, 20.0, 18.0),
                ocr_word("id", 170.0, 136.0, 20.0, 18.0),
                ocr_word("99800", 198.0, 136.0, 52.0, 18.0),
            ]),
            ocr_line(vec![
                ocr_word("contact:", 46.0, 164.0, 72.0, 18.0),
                ocr_word("alice@example.com", 126.0, 164.0, 160.0, 18.0),
                ocr_word("#1234", 296.0, 164.0, 48.0, 18.0),
                ocr_word("#123456", 354.0, 164.0, 68.0, 18.0),
            ]),
            ocr_line(vec![
                ocr_word("@param", 46.0, 192.0, 64.0, 18.0),
                ocr_word("port", 118.0, 192.0, 38.0, 18.0),
                ocr_word("8080", 164.0, 192.0, 42.0, 18.0),
                ocr_word("2026-12-27", 216.0, 192.0, 96.0, 18.0),
            ]),
        ];

        let ocr = OcrResult {
            text: String::new(),
            lines,
        };
        let regions = detect(&canvas.into_image(), &ocr);
        assert!(regions.is_empty(), "unexpected regions: {regions:?}");
    }

    #[test]
    fn preserves_single_line_dm_bubble_body_and_handles_empty_image() {
        let empty = CapturedImage {
            width: 0,
            height: 0,
            pixels: Vec::new(),
        };
        assert!(detect(&empty, &OcrResult::default()).is_empty());

        // Partial cropped QQ DM: avatar + single-line bubble with no nickname header.
        let mut canvas = Canvas::new(360, 96, (242, 242, 242));
        canvas.fill_circle_avatar(14, 24, 40, (80, 140, 220), (240, 220, 200));
        canvas.fill_rect(66, 24, 210, 40, (255, 255, 255));
        let dm_line = ocr_line(vec![ocr_word(
            "晚上七点一起吃饭吗？",
            78.0,
            35.0,
            180.0,
            18.0,
        )]);
        canvas.paint_text_strokes(rect_from_ocr(dm_line.bounding_box), (30, 30, 30));

        let regions = detect(
            &canvas.into_image(),
            &OcrResult {
                text: String::new(),
                lines: vec![dm_line],
            },
        );
        assert_eq!(regions.len(), 1);
        assert!(regions[0].avatar);
        assert!(!overlaps_any(
            &regions,
            Rect {
                x: 78.0,
                y: 35.0,
                width: 180.0,
                height: 18.0,
            },
        ));
    }

    #[test]
    fn detects_four_column_4k_merged_ocr_rows_avatars_nicknames_and_tokens() {
        let mut canvas = Canvas::new(3840, 2160, (49, 51, 56));
        let mut lines = Vec::new();
        let mut avatar_targets = Vec::new();
        let mut nick_targets = Vec::new();
        let mut token_targets = Vec::new();
        let mut preserved_targets = Vec::new();

        for row in 0..19usize {
            let mut nick_words = Vec::new();
            let mut body_words = Vec::new();
            let avatar_y = 22 + 110 * row as i32;
            let nick_y = avatar_y as f32;
            let body_y = (avatar_y + 40) as f32;

            for col in 0..4usize {
                let base_x = 925 * col as i32;
                let avatar_x = 25 + base_x;
                let text_x = (100 + base_x) as f32;

                let (base_rgb, accent_rgb) = if row & 1 == 0 {
                    ((88, 101, 242), (235, 242, 255))
                } else {
                    ((59, 165, 93), (59, 165, 93))
                };
                canvas.fill_circle_avatar(avatar_x, avatar_y, 52, base_rgb, accent_rgb);
                avatar_targets.push(Rect {
                    x: avatar_x as f64,
                    y: avatar_y as f64,
                    width: 52.0,
                    height: 52.0,
                });

                if row % 3 == 2 {
                    // Windows OCR can mistake the entire circle for a digit.
                    lines.push(ocr_line(vec![ocr_word(
                        "0",
                        avatar_x as f32,
                        avatar_y as f32,
                        52.,
                        51.,
                    )]));
                }
                if matches!(row, 0 | 5 | 10 | 15) && col == 0 {
                    nick_words.push(ocr_word(
                        "U",
                        (avatar_x + 18) as f32,
                        (avatar_y + 12) as f32,
                        16.0,
                        24.0,
                    ));
                }

                let nick_word =
                    ocr_word(&format!("UserC{col}R{row:02}"), text_x, nick_y, 130.0, 28.0);
                let ts_word = ocr_word(
                    &format!("14:{:02}", row + 10),
                    text_x + 144.0,
                    nick_y,
                    68.0,
                    28.0,
                );
                canvas.paint_text_strokes(rect_from_ocr(nick_word.bounding_box), (235, 160, 80));
                canvas.paint_text_strokes(rect_from_ocr(ts_word.bounding_box), (150, 155, 165));
                nick_targets.push(rect_from_ocr(nick_word.bounding_box));
                preserved_targets.push(rect_from_ocr(ts_word.bounding_box));
                nick_words.push(nick_word);
                nick_words.push(ts_word);

                let (lead, token, prose) = if (col + row) & 1 == 0 {
                    (
                        ocr_word("请看", text_x, body_y, 70.0, 28.0),
                        ocr_word(
                            &format!("@dev_c{col}_r{row:02}"),
                            text_x + 82.0,
                            body_y,
                            168.0,
                            28.0,
                        ),
                        ocr_word(
                            "下午同步进展并整理记录",
                            text_x + 264.0,
                            body_y,
                            266.0,
                            28.0,
                        ),
                    )
                } else {
                    (
                        ocr_word("QQ号:", text_x, body_y, 76.0, 28.0),
                        ocr_word(
                            &(10_000_000 + col * 1000 + row).to_string(),
                            text_x + 86.0,
                            body_y,
                            144.0,
                            28.0,
                        ),
                        ocr_word(
                            "确认版本内容后直接发出",
                            text_x + 244.0,
                            body_y,
                            286.0,
                            28.0,
                        ),
                    )
                };
                canvas.paint_text_strokes(rect_from_ocr(lead.bounding_box), (220, 222, 226));
                canvas.paint_text_strokes(rect_from_ocr(token.bounding_box), (220, 222, 226));
                canvas.paint_text_strokes(rect_from_ocr(prose.bounding_box), (220, 222, 226));
                token_targets.push(rect_from_ocr(token.bounding_box));
                preserved_targets.push(rect_from_ocr(prose.bounding_box));
                body_words.push(lead);
                body_words.push(token);
                body_words.push(prose);
            }

            // Simulate Windows OCR merging same-y words across all 4 columns into one line.
            lines.push(ocr_line(nick_words));
            lines.push(ocr_line(body_words));
        }

        let regions = detect(
            &canvas.into_image(),
            &OcrResult {
                text: String::new(),
                lines,
            },
        );
        let avatar_count = regions.iter().filter(|r| r.avatar).count();
        assert_eq!(avatar_count, 76);

        for target in avatar_targets {
            assert!(
                has_region_covering(&regions, true, target, 0.90),
                "missing avatar {target:?}"
            );
        }
        for target in nick_targets {
            assert!(
                has_region_covering(&regions, false, target, 0.90),
                "missing nickname {target:?}"
            );
        }
        for target in token_targets {
            assert!(
                has_region_covering(&regions, false, target, 0.90),
                "missing account/mention token {target:?}"
            );
        }
        for target in preserved_targets {
            assert!(
                !overlaps_any(&regions, target),
                "unexpected overlap on preserved text {target:?}"
            );
        }
    }

    #[test]
    fn avoids_false_positives_on_multi_column_tables_and_documents() {
        let mut canvas = Canvas::new(1600, 440, (248, 248, 248));
        let mut lines = Vec::new();

        for row in 0..10usize {
            let y = 24 + 38 * row as i32;
            let text_y = (y + 3) as f32;
            let mut row_words = Vec::new();

            for col in 0..3usize {
                let col_x = 40 + 480 * col as i32;
                // Flat monochrome status dots in dense single-line table rows.
                canvas.fill_circle_avatar(col_x, y, 24, (64, 175, 96), (64, 175, 96));

                let word = match col {
                    0 => ocr_word("QQ", (col_x + 36) as f32, text_y, 34.0, 18.0),
                    1 => ocr_word(
                        &(1234_5600 + row).to_string(),
                        (col_x + 36) as f32,
                        text_y,
                        86.0,
                        18.0,
                    ),
                    _ if row & 1 == 0 => ocr_word(
                        "alice@example.com",
                        (col_x + 36) as f32,
                        text_y,
                        160.0,
                        18.0,
                    ),
                    _ => ocr_word("@Override", (col_x + 36) as f32, text_y, 88.0, 18.0),
                };
                canvas.paint_text_strokes(rect_from_ocr(word.bounding_box), (40, 40, 40));
                row_words.push(word);
            }

            lines.push(ocr_line(row_words));
        }

        let regions = detect(
            &canvas.into_image(),
            &OcrResult {
                text: String::new(),
                lines,
            },
        );
        assert!(regions.is_empty(), "unexpected regions: {regions:?}");
    }

    fn build_qq_light_canvas() -> Canvas {
        let mut c = Canvas::new(1130, 820, (245, 245, 245));
        let line = (235, 235, 235);
        c.fill_rect(0, 0, 1130, 43, (200, 200, 200));
        c.fill_rect(56, 43, 1, 777, line);
        c.fill_rect(368, 43, 2, 777, line);
        c.fill_rect(370, 101, 760, 1, line);
        c.fill_rect(370, 645, 760, 1, line);
        // Left icon rail personal avatar aligned with search bar.
        c.fill_circle_avatar(11, 56, 34, (75, 130, 210), (240, 225, 210));
        // Search box & '+' button.
        c.fill_rect(74, 57, 243, 32, line);
        c.fill_rect(330, 62, 22, 22, (232, 232, 232));
        // Group title & right-side toolbar buttons.
        c.fill_rect(390, 65, 190, 16, (25, 25, 25));
        c.fill_rect(1040, 65, 16, 16, (95, 95, 95));
        c.fill_rect(1080, 65, 16, 16, (95, 95, 95));
        // Left sidebar previews: normal row + highlighted selected row.
        c.fill_rect(71, 128, 45, 45, (65, 71, 117));
        c.fill_rect(132, 132, 148, 15, (20, 20, 20));
        c.fill_rect(132, 160, 198, 12, (154, 154, 154));
        c.fill_rect(58, 198, 309, 68, (0, 153, 255));
        c.fill_rect(71, 210, 45, 45, (220, 145, 85));
        c.fill_rect(132, 214, 140, 15, (255, 255, 255));
        c.fill_rect(132, 242, 185, 12, (230, 244, 255));
        // Message 1: colored rank chip + full light-gray nickname + white bubble.
        c.fill_rounded_avatar(390, 150, 38, (95, 108, 138), (235, 205, 190));
        c.fill_rect(436, 150, 56, 18, (255, 192, 72));
        c.fill_rect(443, 155, 42, 9, (255, 255, 255));
        c.fill_rect(502, 152, 78, 14, (152, 152, 152));
        c.fill_rect(436, 174, 230, 64, (255, 255, 255));
        c.fill_rect(450, 194, 165, 18, (25, 25, 25));
        // Message 2: plain light-gray nickname (no rank chip) + white bubble.
        c.fill_rounded_avatar(390, 280, 38, (130, 165, 110), (240, 235, 215));
        c.fill_rect(436, 282, 84, 14, (156, 156, 156));
        c.fill_rect(436, 304, 220, 56, (255, 255, 255));
        c.fill_rect(450, 322, 150, 18, (25, 25, 25));
        // Message 3: right-side self avatar + blue bubble.
        c.fill_rounded_avatar(1072, 410, 38, (195, 105, 130), (250, 235, 225));
        c.fill_rect(860, 412, 200, 46, (0, 153, 255));
        c.fill_rect(878, 426, 140, 16, (255, 255, 255));
        // Composer draft prose (must stay unmasked).
        c.fill_rect(392, 692, 180, 16, (30, 30, 30));
        c
    }

    #[test]
    fn light_qq_chat_masks_covers_identities_and_falls_back_on_mentions_or_non_chat() {
        let base = build_qq_light_canvas();
        let masks = chat_masks(&base.into_image())
            .expect("confirmed light QQ layout should skip OCR")
            .automatic;
        let covered = |x, y| {
            masks
                .iter()
                .any(|b| b.bounds.contains(crate::Point { x, y }))
        };
        for (x, y) in [
            (28., 72.),    // left rail personal avatar
            (80., 20.),    // title bar personal avatar
            (130., 20.),   // title bar personal name
            (485., 72.),   // group title
            (92., 150.),   // sidebar preview 1 avatar
            (210., 140.),  // sidebar preview 1 name
            (280., 165.),  // sidebar preview 1 snippet
            (92., 230.),   // selected sidebar preview avatar
            (220., 225.),  // selected sidebar preview name
            (408., 168.),  // message 1 avatar
            (462., 159.),  // message 1 colored rank chip
            (545., 159.),  // message 1 nickname after colored rank chip
            (408., 298.),  // message 2 avatar
            (476., 289.),  // message 2 plain light-gray nickname
            (1090., 428.), // right-side self avatar
        ] {
            assert!(covered(x, y), "missed QQ identity at ({x}, {y})");
        }
        for (x, y) in [
            (160., 72.),  // search box
            (1048., 72.), // right header tool button
            (520., 202.), // message 1 prose
            (520., 330.), // message 2 prose
            (940., 434.), // self blue bubble prose
            (470., 700.), // composer input prose
        ] {
            assert!(!covered(x, y), "unexpected QQ mask at ({x}, {y})");
        }

        // Suspected blue @mention inside a white bubble must fall back to OCR.
        let mut with_mention = build_qq_light_canvas();
        with_mention.fill_rect(450, 192, 60, 22, (255, 255, 255));
        for dx in (0..42).step_by(3) {
            with_mention.fill_rect(456 + dx, 197, 2, 11, (0, 148, 255));
        }
        let mention_img = with_mention.into_image();
        assert!(chat_masks(&mention_img).is_none());

        // Detailed/fallback scan with OCR still masks both QQ layout and @mention.
        let ocr = OcrResult {
            text: String::new(),
            lines: vec![ocr_line(vec![
                ocr_word("@alice_dev", 454., 195., 82., 16.),
                ocr_word("看看这个", 544., 195., 66., 16.),
            ])],
        };
        let fallback = scan(&mention_img, &ocr).automatic;
        assert!(
            fallback
                .iter()
                .any(|b| b.bounds.contains(crate::Point { x: 472., y: 202. }))
        );
        assert!(
            fallback
                .iter()
                .any(|b| b.bounds.contains(crate::Point { x: 545., y: 159. }))
        );

        // Non-chat view (no chat avatars in right pane) must not take the fast path.
        let mut non_chat = build_qq_light_canvas();
        non_chat.fill_rect(372, 104, 756, 538, (245, 245, 245));
        assert!(chat_masks(&non_chat.into_image()).is_none());
    }

    fn build_wechat_light_canvas(scale: f64, include_quote_colon: bool) -> Canvas {
        let px = |v: f64| (v * scale).round() as i32;
        let w = px(1158.) as u32;
        let h = px(732.) as u32;
        let mut c = Canvas::new(w, h, (250, 250, 250));
        let top = px(31.);
        let rail = px(59.);
        let chat = px(299.);
        let messages = px(78.);
        let input = px(585.);

        // Three-pane chrome: icon rail, cooler gray session column, near-white chat pane.
        c.fill_rect(0, 0, rail, h as i32, (232, 232, 234));
        c.fill_rect(rail, 0, chat - rail, h as i32, (238, 238, 240));
        c.fill_rect(0, 0, w as i32, top, (242, 242, 244));
        c.fill_rect(chat, messages - 1, w as i32 - chat, 1, (228, 228, 228));
        c.fill_rect(chat, input, w as i32 - chat, 1, (228, 228, 228));

        // Left personal avatar in icon rail.
        c.fill_rounded_avatar(
            px(12.),
            top + px(10.),
            px(35.),
            (82, 138, 198),
            (242, 222, 205),
        );
        // Search box in session header.
        c.fill_rect(
            rail + px(12.),
            top + px(12.),
            chat - rail - px(46.),
            messages - top - px(24.),
            (226, 226, 228),
        );
        // Right group name & far-right tool icons.
        c.fill_rect(
            chat + px(16.),
            top + px(16.),
            px(244.),
            px(14.),
            (25, 25, 25),
        );
        for offset in [115., 75., 35.] {
            c.fill_rect(
                w as i32 - px(offset),
                top + px(16.),
                px(14.),
                px(14.),
                (92, 92, 92),
            );
        }

        // Sidebar session previews from messages downward, including green selected row.
        for row in 0u8..3 {
            let ry = messages + px(65. * f64::from(row));
            let selected = row == 1;
            if selected {
                c.fill_rect(rail, ry, chat - rail, px(65.), (7, 193, 96));
            }
            c.fill_rounded_avatar(
                rail + px(12.),
                ry + px(14.),
                px(36.),
                (110 + row * 30, 95, 165),
                (235, 220, 195),
            );
            let name_fg = if selected {
                (255, 255, 255)
            } else {
                (30, 30, 30)
            };
            let sub_fg = if selected {
                (230, 250, 238)
            } else {
                (155, 155, 155)
            };
            c.fill_rect(rail + px(58.), ry + px(16.), px(112.), px(12.), name_fg);
            c.fill_rect(rail + px(58.), ry + px(38.), px(152.), px(10.), sub_fg);
        }

        // Top-clipped left avatar + image beside it (image must stay unmasked).
        c.fill_rect(
            chat + px(20.),
            messages + 1,
            px(36.),
            px(11.),
            (120, 105, 150),
        );
        c.fill_rect(
            chat + px(70.),
            messages + px(6.),
            px(145.),
            px(88.),
            (88, 160, 128),
        );

        // Three full left avatars with light-gray nicknames and white bubbles below.
        for av_y in [px(234.), px(414.), px(516.)] {
            c.fill_rounded_avatar(
                chat + px(20.),
                av_y,
                px(36.),
                (95, 130, 175),
                (242, 224, 200),
            );
            c.fill_rect(
                chat + px(70.),
                av_y + px(4.5),
                px(36.),
                px(10.),
                (162, 162, 162),
            );
            c.fill_rect(
                chat + px(70.),
                av_y + px(21.),
                px(185.),
                px(34.),
                (255, 255, 255),
            );
            c.fill_rect(
                chat + px(82.),
                av_y + px(31.),
                px(135.),
                px(13.),
                (25, 25, 25),
            );
        }

        // Right-side self avatar + green self bubble.
        c.fill_rounded_avatar(
            w as i32 - px(56.),
            px(320.),
            px(36.),
            (188, 108, 128),
            (250, 236, 220),
        );
        c.fill_rect(
            w as i32 - px(212.),
            px(322.),
            px(142.),
            px(34.),
            (149, 236, 105),
        );
        c.fill_rect(
            w as i32 - px(198.),
            px(332.),
            px(108.),
            px(13.),
            (22, 22, 22),
        );

        // Quoted message: vertical gray bar + spaced English name (with 'i') + ':' + body.
        let bar_x = chat + px(70.);
        let bar_y0 = px(480.);
        let bar_h = px(17.);
        c.fill_rect(bar_x, bar_y0, px(2.).max(2), bar_h, (195, 195, 195));
        let q_fg = (135, 135, 135);
        let ty0 = px(484.);
        let lh = px(10.).max(8);
        let qx0 = bar_x + px(11.);
        // Word 1: 'A', 'l', 'i' (testing that 'i' is not mistaken for ':').
        c.fill_rect(qx0, ty0, px(6.).max(4), lh, q_fg);
        c.fill_rect(qx0 + px(8.).max(6), ty0, px(4.).max(3), lh, q_fg);
        let ix = qx0 + px(14.).max(11);
        let dot_h = ((lh as f64 * 0.22).round() as i32).max(2);
        c.fill_rect(ix, ty0, px(1.5).max(2), dot_h, q_fg);
        c.fill_rect(
            ix,
            ty0 + dot_h + (lh / 5).max(2),
            px(1.5).max(2),
            lh - dot_h - (lh / 5).max(2),
            q_fg,
        );
        // Space + Word 2: 'B', 'o'.
        let w2 = ix + px(9.).max(7);
        c.fill_rect(w2, ty0, px(7.).max(5), lh, q_fg);
        c.fill_rect(
            w2 + px(9.).max(7),
            ty0 + lh / 4,
            px(6.).max(4),
            lh - lh / 4,
            q_fg,
        );
        // Colon ':' right after Word 2.
        let colon_x = w2 + px(17.).max(13);
        if include_quote_colon {
            let cw = px(1.5).max(2);
            c.fill_rect(colon_x, ty0 + (lh * 2) / 10, cw, dot_h, q_fg);
            c.fill_rect(colon_x, ty0 + (lh * 7) / 10, cw, dot_h, q_fg);
        }
        // Quoted message body after colon (must stay unmasked).
        let body_x = colon_x + px(8.).max(6);
        c.fill_rect(body_x, ty0, px(86.), lh, q_fg);

        // Composer input draft (must stay unmasked).
        c.fill_rect(
            chat + px(22.),
            input + px(42.),
            px(160.),
            px(14.),
            (28, 28, 28),
        );
        c
    }

    #[test]
    fn light_wechat_chat_masks_scales_cleanly_and_masks_quote_nickname_to_colon() {
        for scale in [1.0, 1.75] {
            let px = |v: f64| v * scale;
            let canvas = build_wechat_light_canvas(scale, true);
            let w = canvas.width as f64;
            let masks = chat_masks(&canvas.into_image())
                .expect("confirmed light WeChat layout should skip OCR")
                .automatic;
            let covered = |x, y| {
                masks
                    .iter()
                    .any(|b| b.bounds.contains(crate::Point { x, y }))
            };
            let chat = px(299.);
            let rail = px(59.);
            let top = px(31.);
            let messages = px(78.);
            let input = px(585.);

            // Personal avatar, group title, sidebar rows (including green selected row),
            // top-clipped avatar, 3 full avatars & light-gray nicknames, self avatar,
            // and spaced quoted nickname up to colon.
            for (x, y) in [
                (px(28.), top + px(26.)),               // left personal avatar
                (chat + px(120.), top + px(22.)),       // right group title
                (rail + px(28.), messages + px(30.)),   // sidebar row 0 avatar
                (rail + px(110.), messages + px(22.)),  // sidebar row 0 name
                (rail + px(28.), messages + px(95.)),   // green selected row avatar
                (rail + px(120.), messages + px(106.)), // green selected row snippet
                (chat + px(38.), messages + px(6.)),    // top-clipped left avatar
                (chat + px(38.), px(250.)),             // full left avatar 1
                (chat + px(86.), px(243.)),             // light-gray nickname 1
                (chat + px(38.), px(430.)),             // full left avatar 2
                (chat + px(86.), px(423.)),             // light-gray nickname 2
                (chat + px(38.), px(532.)),             // full left avatar 3
                (chat + px(86.), px(525.)),             // light-gray nickname 3
                (w - px(38.), px(338.)),                // right self avatar
                (chat + px(84.), px(489.)),             // quoted nickname word 1
                (chat + px(107.), px(489.)),            // quoted nickname word 2 before colon
            ] {
                assert!(
                    covered(x, y),
                    "scale {scale}: missed WeChat identity at ({x}, {y})"
                );
            }

            // Preserved: tool icons, image beside clipped avatar, bubble prose,
            // green self bubble prose, quoted body after colon, and composer input.
            for (x, y) in [
                (w - px(108.), top + px(22.)),         // right tool icon 1
                (w - px(28.), top + px(22.)),          // right tool icon 3
                (chat + px(130.), messages + px(42.)), // image beside clipped avatar
                (chat + px(135.), px(270.)),           // white bubble prose 1
                (chat + px(135.), px(450.)),           // white bubble prose 2
                (w - px(140.), px(338.)),              // green self bubble prose
                (chat + px(165.), px(489.)),           // quoted body after colon
                (chat + px(90.), input + px(48.)),     // composer input draft
            ] {
                assert!(
                    !covered(x, y),
                    "scale {scale}: unexpected WeChat mask at ({x}, {y})"
                );
            }
        }
    }

    #[test]
    fn light_wechat_rejects_generic_webpage_and_falls_back_when_uncertain() {
        // Generic three-column documentation webpage must never trigger chat_masks.
        let mut web = Canvas::new(1280, 800, (255, 255, 255));
        web.fill_rect(0, 0, 260, 800, (244, 245, 247));
        web.fill_rect(0, 0, 1280, 56, (250, 250, 252));
        web.fill_rect(0, 56, 1280, 1, (226, 228, 232));
        web.fill_rect(260, 56, 1, 744, (226, 228, 232));
        web.fill_rect(320, 120, 620, 32, (28, 32, 38));
        web.fill_rect(320, 180, 740, 240, (240, 244, 248));
        assert!(chat_masks(&web.into_image()).is_none());

        // Quote bar without a detectable colon falls back to OCR in smart mode.
        let uncertain_quote = build_wechat_light_canvas(1.5, false);
        assert!(chat_masks(&uncertain_quote.into_image()).is_none());

        // Link-blue text inside a white bubble also falls back to OCR.
        let mut with_link = build_wechat_light_canvas(1.0, true);
        with_link.fill_rect(299 + 80, 234 + 28, 60, 18, (255, 255, 255));
        for dx in (0..48).step_by(3) {
            with_link.fill_rect(299 + 84 + dx, 234 + 32, 2, 10, (87, 107, 149));
        }
        assert!(chat_masks(&with_link.into_image()).is_none());
    }
}
