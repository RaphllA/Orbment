use crate::{Point, Rect};
use orbment_core::ocr::{OcrBoundingBox, OcrLine, OcrResult, OcrWord};
use std::ops::Range;

#[derive(Clone, Debug)]
pub struct CachedCharacter {
    pub text: Range<usize>,
    pub bounds: Rect,
    pub line: usize,
    pub word: usize,
    /// Native Windows OCR only supplies word boxes; subdivisions are estimates.
    pub estimated: bool,
}

#[derive(Clone, Debug)]
pub struct CachedWord {
    pub bounds: Rect,
    pub characters: Range<usize>,
}

#[derive(Clone, Debug)]
pub struct CachedLine {
    pub bounds: Rect,
    pub text: Range<usize>,
    pub words: Range<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerAction {
    MovePin,
    SelectText,
    SelectionMenu,
    None,
}

#[derive(Clone, Copy, Debug)]
struct ColumnSpan {
    band: usize,
    column: u8,
    min_x: f64,
    max_x: f64,
}

/// One cache per image revision. Coordinates remain image pixels; window zoom
/// and DPI conversion belong at the pointer boundary, never in the OCR cache.
#[derive(Clone, Debug, Default)]
pub struct PinTextSelection {
    text: String,
    pub lines: Vec<CachedLine>,
    pub words: Vec<CachedWord>,
    pub characters: Vec<CachedCharacter>,
    line_columns: Vec<Option<ColumnSpan>>,
    anchor: Option<usize>,
    focus: Option<usize>,
    dragging: bool,
    drag_origin: Option<Point>,
    drag_moved: bool,
    move_pin: bool,
}

impl PinTextSelection {
    pub fn new(result: OcrResult) -> Self {
        let mut cache = Self::default();
        if result.lines.is_empty() {
            cache.text = normalize_plain_text(&result.text);
            return cache;
        }
        let (ordered_lines, line_columns) = reorder_columns(result.lines);
        cache.line_columns = line_columns;
        for (line_index, line) in ordered_lines.iter().enumerate() {
            if line_index > 0 {
                cache.text.push('\n');
            }
            let line_start = cache.text.len();
            let word_start = cache.words.len();
            let matched = match_words_in_text(&line.text, &line.words);
            let (normalized, byte_map) = normalize_line_text(&line.text, &line.words, &matched);
            cache.text.push_str(&normalized);
            for (word_idx, orig_range) in &matched {
                let norm_start = byte_map[orig_range.start];
                let norm_end = byte_map[orig_range.end];
                let word_text = &normalized[norm_start..norm_end];
                if word_text.is_empty() {
                    continue;
                }
                let first_character = cache.characters.len();
                let bounds = rect(line.words[*word_idx].bounding_box);
                let word_index = cache.words.len();
                let estimated = word_text.chars().count() > 1;
                cache.push_sliced_chars(
                    word_text,
                    line_start + norm_start,
                    bounds,
                    line_index,
                    word_index,
                    estimated,
                );
                cache.words.push(CachedWord {
                    bounds,
                    characters: first_character..cache.characters.len(),
                });
            }
            // Some engines return only line boxes. Preserve selection without
            // inventing word boundaries; character boxes are explicitly estimated.
            if cache.words.len() == word_start && !normalized.is_empty() {
                let bounds = rect(line.bounding_box);
                let first = cache.characters.len();
                cache.push_sliced_chars(
                    &normalized,
                    line_start,
                    bounds,
                    line_index,
                    word_start,
                    true,
                );
                cache.words.push(CachedWord {
                    bounds,
                    characters: first..cache.characters.len(),
                });
            }
            cache.lines.push(CachedLine {
                bounds: rect(line.bounding_box),
                text: line_start..cache.text.len(),
                words: word_start..cache.words.len(),
            });
        }
        cache
    }

    pub fn all_text(&self) -> &str {
        &self.text
    }

    pub fn hit_test(&self, point: Point, alt: bool) -> Option<usize> {
        if alt || self.characters.is_empty() {
            return None;
        }
        // Prefer exact containment, breaking ties on overlapping high-density
        // boxes by closest glyph center.
        let exact = self
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.bounds.contains(point))
            .filter_map(|(index, _)| self.line_char_range(index))
            .flatten()
            .filter(|&i| self.characters[i].bounds.contains(point))
            .min_by(|&a, &b| {
                center_distance_sq(point, self.characters[a].bounds)
                    .total_cmp(&center_distance_sq(point, self.characters[b].bounds))
            });
        if exact.is_some() {
            return exact;
        }
        // High-density screenshots have tight boxes and inter-word spaces; allow
        // modest padding and normal word gaps without stealing blank margins.
        let mut best: Option<(f64, f64, usize)> = None;
        for (line_idx, line) in self.lines.iter().enumerate() {
            let Some(chars) = self.line_char_range(line_idx) else {
                continue;
            };
            let vertical = line.bounds.height > line.bounds.width * 1.8 && chars.len() > 1;
            let glyph_size = if vertical {
                line.bounds.width
            } else {
                line.bounds.height
            }
            .max(1.0);
            let pad_y = (glyph_size * 0.2).clamp(1.5, 4.0);
            let pad_x = (glyph_size * 0.35).clamp(2.0, 6.0);
            let y_range = (line.bounds.y - pad_y)..=(line.bounds.y + line.bounds.height + pad_y);
            let x_range = (line.bounds.x - pad_x)..=(line.bounds.x + line.bounds.width + pad_x);
            if !y_range.contains(&point.y) || !x_range.contains(&point.x) {
                continue;
            }
            if !self.point_near_line_words(line_idx, point, glyph_size, (pad_x, pad_y), vertical) {
                continue;
            }
            let Some(nearest_char) = chars.min_by(|&a, &b| {
                distance_to_rect(point, self.characters[a].bounds)
                    .total_cmp(&distance_to_rect(point, self.characters[b].bounds))
                    .then_with(|| {
                        center_distance_sq(point, self.characters[a].bounds)
                            .total_cmp(&center_distance_sq(point, self.characters[b].bounds))
                    })
            }) else {
                continue;
            };
            let line_dy = axis_distance(point.y, line.bounds.y, line.bounds.y + line.bounds.height);
            let char_dist = distance_to_rect(point, self.characters[nearest_char].bounds);
            let replace = best.is_none_or(|(best_dy, best_dist, _)| {
                line_dy
                    .total_cmp(&best_dy)
                    .then_with(|| char_dist.total_cmp(&best_dist))
                    .is_lt()
            });
            if replace {
                best = Some((line_dy, char_dist, nearest_char));
            }
        }
        best.map(|(_, _, index)| index)
    }

    pub fn text_cursor(&self, point: Point, alt: bool) -> bool {
        self.hit_test(point, alt).is_some()
    }

    pub fn pointer_down(&mut self, point: Point, alt: bool) -> PointerAction {
        self.dragging = false;
        self.move_pin = alt;
        self.drag_origin = None;
        self.drag_moved = false;
        if alt {
            return PointerAction::MovePin;
        }
        if let Some(index) = self.hit_test(point, false) {
            self.anchor = Some(index);
            self.focus = Some(index);
            self.dragging = true;
            self.drag_origin = Some(point);
            PointerAction::SelectText
        } else {
            self.clear();
            self.move_pin = true;
            PointerAction::MovePin
        }
    }

    /// Once Alt starts a pin drag, releasing Alt must not steal that gesture.
    pub fn pointer_move(&mut self, point: Point, alt: bool) -> PointerAction {
        if self.move_pin || alt {
            self.dragging = false;
            self.move_pin = true;
            return PointerAction::MovePin;
        }
        if !self.dragging {
            return PointerAction::None;
        }
        self.focus = self.drag_focus(point);
        self.drag_moved |= self.focus != self.anchor
            || self
                .drag_origin
                .is_some_and(|origin| (point.x - origin.x).hypot(point.y - origin.y) >= 2.0);
        PointerAction::SelectText
    }

    pub fn pointer_up(&mut self) -> PointerAction {
        let result = if self.move_pin {
            PointerAction::MovePin
        } else if self.dragging && self.drag_moved && self.selected_range().is_some() {
            PointerAction::SelectionMenu
        } else {
            PointerAction::None
        };
        if self.dragging && !self.drag_moved {
            self.anchor = None;
            self.focus = None;
        }
        self.drag_origin = None;
        self.drag_moved = false;
        self.move_pin = false;
        self.dragging = false;
        result
    }

    pub fn select_word(&mut self, point: Point, alt: bool) -> PointerAction {
        if alt {
            return PointerAction::MovePin;
        }
        if let Some(index) = self.hit_test(point, false) {
            let (start, end) = self.word_bounds_around(index);
            self.anchor = Some(start);
            self.focus = Some(end);
            self.dragging = false;
            self.drag_origin = None;
            self.drag_moved = false;
            self.move_pin = false;
            PointerAction::SelectionMenu
        } else {
            PointerAction::None
        }
    }

    pub fn selected_range(&self) -> Option<Range<usize>> {
        let (a, b) = (self.anchor?, self.focus?);
        Some(self.characters[a.min(b)].text.start..self.characters[a.max(b)].text.end)
    }

    pub fn selected_text(&self) -> &str {
        self.selected_range().map_or("", |range| &self.text[range])
    }

    pub fn copy_selected(&self, owner: isize) -> anyhow::Result<()> {
        orbment_core::utilities::copy_text(owner, self.selected_text())
    }

    pub fn copy_all(&self, owner: isize) -> anyhow::Result<()> {
        orbment_core::utilities::copy_text(owner, self.all_text())
    }

    pub fn highlight_rects(&self) -> Vec<Rect> {
        let (Some(anchor), Some(focus)) = (self.anchor, self.focus) else {
            return Vec::new();
        };
        let mut result: Vec<Rect> = Vec::new();
        let mut last_word = None;
        for glyph in &self.characters[anchor.min(focus)..=anchor.max(focus)] {
            if last_word == Some(glyph.word) {
                let last = result.last_mut().expect("highlight group exists");
                let right = (last.x + last.width).max(glyph.bounds.x + glyph.bounds.width);
                let bottom = (last.y + last.height).max(glyph.bounds.y + glyph.bounds.height);
                last.x = last.x.min(glyph.bounds.x);
                last.y = last.y.min(glyph.bounds.y);
                last.width = right - last.x;
                last.height = bottom - last.y;
            } else {
                result.push(glyph.bounds);
            }
            last_word = Some(glyph.word);
        }
        result
    }

    pub fn clear(&mut self) {
        self.anchor = None;
        self.focus = None;
        self.dragging = false;
    }

    fn line_char_range(&self, line_idx: usize) -> Option<Range<usize>> {
        let words = &self.lines[line_idx].words;
        if words.is_empty() {
            return None;
        }
        let start = self.words[words.start].characters.start;
        let end = self.words[words.end - 1].characters.end;
        (start < end).then_some(start..end)
    }

    fn point_near_line_words(
        &self,
        line_idx: usize,
        point: Point,
        glyph_size: f64,
        (pad_x, pad_y): (f64, f64),
        vertical: bool,
    ) -> bool {
        let words = &self.words[self.lines[line_idx].words.clone()];
        for word in words {
            let b = word.bounds;
            if ((b.x - pad_x)..=(b.x + b.width + pad_x)).contains(&point.x)
                && ((b.y - pad_y)..=(b.y + b.height + pad_y)).contains(&point.y)
            {
                return true;
            }
        }
        if vertical {
            return false;
        }
        let max_word_gap = glyph_size * 1.6;
        for pair in words.windows(2) {
            let left_end = pair[0].bounds.x + pair[0].bounds.width;
            let right_start = pair[1].bounds.x;
            let gap = right_start - left_end;
            if (0.0..=max_word_gap).contains(&gap) && (left_end..=right_start).contains(&point.x) {
                let top = pair[0].bounds.y.min(pair[1].bounds.y) - pad_y;
                let bottom = (pair[0].bounds.y + pair[0].bounds.height)
                    .max(pair[1].bounds.y + pair[1].bounds.height)
                    + pad_y;
                if (top..=bottom).contains(&point.y) {
                    return true;
                }
            }
        }
        false
    }

    fn drag_focus(&self, point: Point) -> Option<usize> {
        if let Some(index) = self.hit_test(point, false) {
            return Some(index);
        }
        let target_line = self.drag_target_line(point)?;
        let chars = self.line_char_range(target_line)?;
        let line_bounds = self.lines[target_line].bounds;
        let vertical = line_bounds.height > line_bounds.width * 1.8 && chars.len() > 1;
        chars.min_by(|&a, &b| {
            let ra = self.characters[a].bounds;
            let rb = self.characters[b].bounds;
            let da = if vertical {
                axis_distance(point.y, ra.y, ra.y + ra.height)
            } else {
                axis_distance(point.x, ra.x, ra.x + ra.width)
            };
            let db = if vertical {
                axis_distance(point.y, rb.y, rb.y + rb.height)
            } else {
                axis_distance(point.x, rb.x, rb.x + rb.width)
            };
            da.total_cmp(&db).then_with(|| {
                center_distance_sq(point, ra).total_cmp(&center_distance_sq(point, rb))
            })
        })
    }

    fn drag_target_line(&self, point: Point) -> Option<usize> {
        let populated: Vec<usize> = (0..self.lines.len())
            .filter(|&i| self.line_char_range(i).is_some())
            .collect();
        if populated.is_empty() {
            return None;
        }
        let restricted = self.column_restricted_lines(point, &populated);
        let pool = if restricted.is_empty() {
            &populated
        } else {
            &restricted
        };
        let mut covering = pool.iter().copied().filter(|&i| {
            let b = self.lines[i].bounds;
            (b.y..=(b.y + b.height)).contains(&point.y)
        });
        if let Some(first) = covering.next() {
            return std::iter::once(first).chain(covering).min_by(|&a, &b| {
                let ba = self.lines[a].bounds;
                let bb = self.lines[b].bounds;
                axis_distance(point.x, ba.x, ba.x + ba.width)
                    .total_cmp(&axis_distance(point.x, bb.x, bb.x + bb.width))
                    .then_with(|| {
                        (point.y - (ba.y + ba.height * 0.5))
                            .abs()
                            .total_cmp(&(point.y - (bb.y + bb.height * 0.5)).abs())
                    })
            });
        }
        pool.iter().copied().min_by(|&a, &b| {
            let ba = self.lines[a].bounds;
            let bb = self.lines[b].bounds;
            axis_distance(point.y, ba.y, ba.y + ba.height)
                .total_cmp(&axis_distance(point.y, bb.y, bb.y + bb.height))
                .then_with(|| {
                    axis_distance(point.x, ba.x, ba.x + ba.width).total_cmp(&axis_distance(
                        point.x,
                        bb.x,
                        bb.x + bb.width,
                    ))
                })
        })
    }

    fn column_restricted_lines(&self, point: Point, populated: &[usize]) -> Vec<usize> {
        let mut active_band: Option<usize> = None;
        let mut band_idx = 0usize;
        loop {
            let mut min_y = f64::INFINITY;
            let mut max_y = f64::NEG_INFINITY;
            let mut found = false;
            for &i in populated {
                if let Some(span) = self.line_columns.get(i).copied().flatten()
                    && span.band == band_idx
                {
                    let b = self.lines[i].bounds;
                    min_y = min_y.min(b.y);
                    max_y = max_y.max(b.y + b.height);
                    found = true;
                }
            }
            if !found {
                break;
            }
            if (min_y..=max_y).contains(&point.y) {
                active_band = Some(band_idx);
                break;
            }
            band_idx += 1;
        }
        let Some(band) = active_band else {
            return Vec::new();
        };
        let mut col0: Option<(f64, f64)> = None;
        let mut col1: Option<(f64, f64)> = None;
        for &i in populated {
            if let Some(span) = self.line_columns.get(i).copied().flatten()
                && span.band == band
            {
                if span.column == 0 {
                    col0 = Some((span.min_x, span.max_x));
                } else {
                    col1 = Some((span.min_x, span.max_x));
                }
            }
        }
        let (Some((l_min, l_max)), Some((r_min, r_max))) = (col0, col1) else {
            return Vec::new();
        };
        let left_dx = axis_distance(point.x, l_min, l_max);
        let right_dx = axis_distance(point.x, r_min, r_max);
        let target_col = u8::from(left_dx > right_dx);
        populated
            .iter()
            .copied()
            .filter(|&i| {
                self.line_columns
                    .get(i)
                    .copied()
                    .flatten()
                    .is_some_and(|span| span.band == band && span.column == target_col)
            })
            .collect()
    }

    fn char_at(&self, index: usize) -> char {
        self.text[self.characters[index].text.clone()]
            .chars()
            .next()
            .unwrap_or('\0')
    }

    fn chars_contiguous(&self, left: usize, right: usize) -> bool {
        self.characters[left].line == self.characters[right].line
            && self.characters[left].text.end == self.characters[right].text.start
    }

    fn is_word_connector(&self, index: usize) -> bool {
        let ch = self.char_at(index);
        let has_left = index > 0 && self.chars_contiguous(index - 1, index);
        let has_right =
            index + 1 < self.characters.len() && self.chars_contiguous(index, index + 1);
        let left_ch = has_left.then(|| self.char_at(index - 1));
        let right_ch = has_right.then(|| self.char_at(index + 1));
        let left_word = left_ch.is_some_and(is_word_char);
        let right_word = right_ch.is_some_and(is_word_char);
        match ch {
            '@' => {
                let at_start = left_ch.is_none_or(|c| !is_word_char(c));
                right_word && (left_word || at_start)
            }
            '.' | '-' => left_word && right_word,
            ',' | ':' => {
                left_ch.is_some_and(|c| c.is_ascii_digit())
                    && right_ch.is_some_and(|c| c.is_ascii_digit())
            }
            _ => false,
        }
    }

    fn word_bounds_around(&self, index: usize) -> (usize, usize) {
        let ch = self.char_at(index);
        let mut start = index;
        let mut end = index;
        if is_cjk(ch) {
            while start > 0
                && self.chars_contiguous(start - 1, start)
                && is_cjk(self.char_at(start - 1))
            {
                start -= 1;
            }
            while end + 1 < self.characters.len()
                && self.chars_contiguous(end, end + 1)
                && is_cjk(self.char_at(end + 1))
            {
                end += 1;
            }
        } else if is_word_char(ch) || self.is_word_connector(index) {
            while start > 0
                && self.chars_contiguous(start - 1, start)
                && (is_word_char(self.char_at(start - 1)) || self.is_word_connector(start - 1))
            {
                start -= 1;
            }
            while end + 1 < self.characters.len()
                && self.chars_contiguous(end, end + 1)
                && (is_word_char(self.char_at(end + 1)) || self.is_word_connector(end + 1))
            {
                end += 1;
            }
        } else if ch.is_whitespace() {
            while start > 0
                && self.chars_contiguous(start - 1, start)
                && self.char_at(start - 1).is_whitespace()
            {
                start -= 1;
            }
            while end + 1 < self.characters.len()
                && self.chars_contiguous(end, end + 1)
                && self.char_at(end + 1).is_whitespace()
            {
                end += 1;
            }
        } else {
            while start > 0
                && self.chars_contiguous(start - 1, start)
                && self.char_at(start - 1) == ch
            {
                start -= 1;
            }
            while end + 1 < self.characters.len()
                && self.chars_contiguous(end, end + 1)
                && self.char_at(end + 1) == ch
            {
                end += 1;
            }
        }
        (start, end)
    }

    fn push_sliced_chars(
        &mut self,
        text: &str,
        base_offset: usize,
        bounds: Rect,
        line: usize,
        word: usize,
        estimated: bool,
    ) {
        let count = text.chars().count();
        if count == 0 {
            return;
        }
        let vertical = bounds.height > bounds.width * 1.8 && count > 1;
        if vertical {
            for (ordinal, (offset, ch)) in text.char_indices().enumerate() {
                let y0 = bounds.y + bounds.height * ordinal as f64 / count as f64;
                let y1 = bounds.y + bounds.height * (ordinal + 1) as f64 / count as f64;
                self.characters.push(CachedCharacter {
                    text: base_offset + offset..base_offset + offset + ch.len_utf8(),
                    bounds: Rect {
                        x: bounds.x,
                        y: y0,
                        width: bounds.width,
                        height: (y1 - y0).max(0.0),
                    },
                    line,
                    word,
                    estimated,
                });
            }
            return;
        }
        let total_weight: f64 = text.chars().map(char_width_weight).sum();
        let mut cursor = 0.0;
        for (ordinal, (offset, ch)) in text.char_indices().enumerate() {
            let weight = char_width_weight(ch);
            let x0 = bounds.x + bounds.width * (cursor / total_weight);
            cursor += weight;
            let x1 = if ordinal + 1 == count {
                bounds.x + bounds.width
            } else {
                bounds.x + bounds.width * (cursor / total_weight)
            };
            self.characters.push(CachedCharacter {
                text: base_offset + offset..base_offset + offset + ch.len_utf8(),
                bounds: Rect {
                    x: x0,
                    y: bounds.y,
                    width: (x1 - x0).max(0.0),
                    height: bounds.height,
                },
                line,
                word,
                estimated,
            });
        }
    }
}

fn char_width_weight(ch: char) -> f64 {
    if is_cjk(ch) || is_fullwidth_punct(ch) {
        return 1.8;
    }
    match ch {
        'i' | 'l' | 'I' | '|' | '!' | '.' | ',' | ':' | ';' | '\'' | '`' => 0.45,
        'f' | 'j' | 'r' | 't' | '(' | ')' | '[' | ']' | '{' | '}' | '/' | '\\' | '"' | '-'
        | ' ' => 0.6,
        'm' | 'w' | '%' | '&' => 1.45,
        'M' | 'W' | '@' => 1.65,
        'A'..='Z' => 1.2,
        _ => 1.0,
    }
}

fn match_words_in_text(text: &str, words: &[OcrWord]) -> Vec<(usize, Range<usize>)> {
    let mut matched = Vec::with_capacity(words.len());
    let mut search_from = 0;
    for (word_idx, word) in words.iter().enumerate() {
        if word.text.is_empty() {
            continue;
        }
        // Advance a forward cursor so repeated words map to distinct occurrences.
        let Some(relative) = text[search_from..].find(&word.text) else {
            continue;
        };
        let start = search_from + relative;
        let end = start + word.text.len();
        search_from = end;
        matched.push((word_idx, start..end));
    }
    matched
}

fn normalize_line_text(
    raw: &str,
    words: &[OcrWord],
    matched: &[(usize, Range<usize>)],
) -> (String, Vec<usize>) {
    let mut wide_gaps = Vec::new();
    for pair in matched.windows(2) {
        let (prev_idx, prev_range) = &pair[0];
        let (next_idx, next_range) = &pair[1];
        if next_range.start == prev_range.end + 1 && raw.as_bytes()[prev_range.end] == b' ' {
            let a = words[*prev_idx].bounding_box;
            let b = words[*next_idx].bounding_box;
            let h = f64::from(a.height.max(b.height));
            let gap = f64::from(b.x - (a.x + a.width));
            if h > 0.0 && gap > h * 1.5 {
                wide_gaps.push(prev_range.end);
            }
        }
    }
    let chars: Vec<(usize, char)> = raw.char_indices().collect();
    let mut normalized = String::with_capacity(raw.len());
    let mut byte_map = vec![0usize; raw.len() + 1];
    for (idx, &(byte_pos, ch)) in chars.iter().enumerate() {
        byte_map[byte_pos] = normalized.len();
        let drop_space = ch == ' '
            && idx > 0
            && idx + 1 < chars.len()
            && !wide_gaps.contains(&byte_pos)
            && should_drop_cjk_space(chars[idx - 1].1, chars[idx + 1].1);
        if !drop_space {
            normalized.push(ch);
        }
    }
    byte_map[raw.len()] = normalized.len();
    (normalized, byte_map)
}

fn normalize_plain_text(raw: &str) -> String {
    let mut output = String::with_capacity(raw.len());
    for (idx, line) in raw.split('\n').enumerate() {
        if idx > 0 {
            output.push('\n');
        }
        let (normalized, _) = normalize_line_text(line, &[], &[]);
        output.push_str(&normalized);
    }
    output
}

fn should_drop_cjk_space(prev: char, next: char) -> bool {
    if prev.is_whitespace() || next.is_whitespace() {
        return false;
    }
    let prev_cjk = is_cjk(prev);
    let next_cjk = is_cjk(next);
    if prev_cjk && next_cjk {
        return true;
    }
    if (prev_cjk && is_cjk_attached_punct(next)) || (is_cjk_attached_punct(prev) && next_cjk) {
        return true;
    }
    if is_fullwidth_punct(prev) && is_fullwidth_punct(next) {
        return true;
    }
    if is_fullwidth_opening_punct(prev)
        || is_fullwidth_closing_punct(next)
        || is_fullwidth_mid_punct(prev)
        || is_fullwidth_mid_punct(next)
    {
        return true;
    }
    if prev_cjk && matches!(next, ',' | ';' | ':' | '!' | '?' | ')' | ']') {
        return true;
    }
    if matches!(prev, '(' | '[') && next_cjk {
        return true;
    }
    false
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch,
        '\u{3040}'..='\u{30FF}'
            | '\u{3100}'..='\u{312F}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{F900}'..='\u{FAFF}'
    )
}

fn is_fullwidth_opening_punct(ch: char) -> bool {
    matches!(
        ch,
        '（' | '【' | '《' | '「' | '『' | '〈' | '〔' | '｛' | '［'
    )
}

fn is_fullwidth_closing_punct(ch: char) -> bool {
    matches!(
        ch,
        '）' | '】' | '》' | '」' | '』' | '〉' | '〕' | '｝' | '］'
    )
}

fn is_fullwidth_mid_punct(ch: char) -> bool {
    matches!(ch, '，' | '。' | '！' | '？' | '；' | '：' | '、')
}

fn is_fullwidth_punct(ch: char) -> bool {
    is_fullwidth_opening_punct(ch)
        || is_fullwidth_closing_punct(ch)
        || is_fullwidth_mid_punct(ch)
        || matches!(
            ch,
            '\u{3001}'..='\u{303F}'
                | '\u{FF01}'..='\u{FF0F}'
                | '\u{FF1A}'..='\u{FF20}'
                | '\u{FF3B}'..='\u{FF40}'
                | '\u{FF5B}'..='\u{FF65}'
        )
}

fn is_cjk_attached_punct(ch: char) -> bool {
    is_fullwidth_punct(ch) || matches!(ch, '“' | '”' | '‘' | '’' | '—' | '…' | '·')
}

fn is_word_char(ch: char) -> bool {
    (!is_cjk(ch) && ch.is_alphanumeric()) || ch == '_'
}

#[derive(Clone, Copy)]
enum LineColumnClass {
    Left,
    Right,
    Split(usize),
    Spanning,
}

struct EvaluatedBand {
    left_min_x: f64,
    left_max_x: f64,
    right_min_x: f64,
    right_max_x: f64,
    gutter: f64,
    left: Vec<OcrLine>,
    right: Vec<OcrLine>,
}

fn reorder_columns(lines: Vec<OcrLine>) -> (Vec<OcrLine>, Vec<Option<ColumnSpan>>) {
    let mut heights: Vec<f64> = lines
        .iter()
        .filter(|line| !line.text.trim().is_empty() && line.bounding_box.height > 0.0)
        .map(|line| f64::from(line.bounding_box.height))
        .collect();
    if heights.len() < 3 {
        let len = lines.len();
        return (lines, vec![None; len]);
    }
    heights.sort_by(f64::total_cmp);
    let median_h = heights[heights.len() / 2];
    let min_gutter = (median_h * 1.8).max(16.0);

    let mut order: Vec<usize> = (0..lines.len()).collect();
    order.sort_by(|&a, &b| {
        let ba = lines[a].bounding_box;
        let bb = lines[b].bounding_box;
        f64::from(ba.y + ba.height * 0.5)
            .total_cmp(&f64::from(bb.y + bb.height * 0.5))
            .then_with(|| f64::from(ba.x).total_cmp(&f64::from(bb.x)))
    });

    let candidates = collect_gutter_candidates(&lines, min_gutter, median_h);
    let mut best_split: Option<(usize, f64, f64)> = None;
    for split_x in candidates {
        let (valid_lines, gutter_sum) =
            score_column_split(&lines, &order, split_x, min_gutter, median_h);
        if valid_lines == 0 {
            continue;
        }
        let better = best_split.is_none_or(|(best_lines, best_gutter, _)| {
            valid_lines > best_lines || (valid_lines == best_lines && gutter_sum > best_gutter)
        });
        if better {
            best_split = Some((valid_lines, gutter_sum, split_x));
        }
    }
    let Some((_, _, split_x)) = best_split else {
        let len = lines.len();
        return (lines, vec![None; len]);
    };

    let classes: Vec<LineColumnClass> = order
        .iter()
        .map(|&idx| classify_line_for_gutter(&lines[idx], split_x, min_gutter))
        .collect();
    let mut output = Vec::with_capacity(lines.len());
    let mut spans = Vec::with_capacity(lines.len());
    let mut band_id = 0usize;
    let mut pos = 0usize;
    while pos < order.len() {
        if matches!(classes[pos], LineColumnClass::Spanning) {
            output.push(lines[order[pos]].clone());
            spans.push(None);
            pos += 1;
            continue;
        }
        let start = pos;
        while pos < order.len() && !matches!(classes[pos], LineColumnClass::Spanning) {
            pos += 1;
        }
        if let Some(mut band) = evaluate_band(
            &lines,
            &order[start..pos],
            &classes[start..pos],
            min_gutter,
            median_h,
        ) {
            sort_lines_by_y(&mut band.left);
            sort_lines_by_y(&mut band.right);
            let left_span = Some(ColumnSpan {
                band: band_id,
                column: 0,
                min_x: band.left_min_x,
                max_x: band.left_max_x,
            });
            let right_span = Some(ColumnSpan {
                band: band_id,
                column: 1,
                min_x: band.right_min_x,
                max_x: band.right_max_x,
            });
            for line in band.left {
                output.push(line);
                spans.push(left_span);
            }
            for line in band.right {
                output.push(line);
                spans.push(right_span);
            }
            band_id += 1;
        } else {
            for &idx in &order[start..pos] {
                output.push(lines[idx].clone());
                spans.push(None);
            }
        }
    }
    (output, spans)
}

fn collect_gutter_candidates(lines: &[OcrLine], min_gutter: f64, median_h: f64) -> Vec<f64> {
    let mut raw = Vec::new();
    for line in lines {
        for pair in line.words.windows(2) {
            let left_end = f64::from(pair[0].bounding_box.x + pair[0].bounding_box.width);
            let right_start = f64::from(pair[1].bounding_box.x);
            if right_start - left_end >= min_gutter {
                raw.push((left_end + right_start) * 0.5);
            }
        }
    }
    let y_tol = median_h * 0.25;
    // Sweep the rows in top-edge order. Only horizontally separated runs
    // that overlap in y can provide evidence for a gutter.
    let mut sorted: Vec<_> = lines.iter().map(|l| l.bounding_box).collect();
    sorted.sort_unstable_by(|a, b| a.y.total_cmp(&b.y));
    for (i, a) in sorted.iter().enumerate() {
        for b in &sorted[i + 1..] {
            if f64::from(b.y) > f64::from(a.y + a.height) + y_tol {
                break;
            }
            let (l, r) = if a.x <= b.x { (a, b) } else { (b, a) };
            let end = f64::from(l.x + l.width);
            if f64::from(r.x) - end >= min_gutter {
                raw.push((end + f64::from(r.x)) * 0.5);
            }
        }
    }
    raw.sort_by(f64::total_cmp);
    let mut clusters = Vec::<(f64, usize)>::new();
    for x in raw {
        if let Some((center, n)) = clusters.last_mut()
            && (x - *center).abs() < median_h * 0.4
        {
            *n += 1;
            *center += (x - *center) / (*n as f64);
        } else {
            clusters.push((x, 1));
        }
    }
    // Avoid rescoring every possible gap in dense, irregular documents.
    clusters.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
    clusters.into_iter().take(12).map(|(x, _)| x).collect()
}

fn count_aligned(a: &[OcrBoundingBox], b: &[OcrBoundingBox], tolerance: f64) -> usize {
    // Sort intervals rather than comparing every left line with every right one.
    let mut intervals = b.to_vec();
    intervals.sort_unstable_by(|x, y| x.y.total_cmp(&y.y));
    let mut bottom = f64::NEG_INFINITY;
    let ends: Vec<_> = intervals
        .iter()
        .map(|r| {
            bottom = bottom.max(f64::from(r.y + r.height));
            bottom
        })
        .collect();
    a.iter()
        .filter(|r| {
            let end = intervals
                .partition_point(|s| f64::from(s.y) <= f64::from(r.y + r.height) + tolerance);
            end > 0 && ends[end - 1] >= f64::from(r.y) - tolerance
        })
        .count()
}

fn classify_line_for_gutter(line: &OcrLine, split_x: f64, min_gutter: f64) -> LineColumnClass {
    let left = f64::from(line.bounding_box.x);
    let right = f64::from(line.bounding_box.x + line.bounding_box.width);
    if right <= split_x {
        LineColumnClass::Left
    } else if left >= split_x {
        LineColumnClass::Right
    } else if let Some(split_idx) = find_word_split(line, split_x, min_gutter) {
        LineColumnClass::Split(split_idx)
    } else {
        LineColumnClass::Spanning
    }
}

fn find_word_split(line: &OcrLine, split_x: f64, min_gutter: f64) -> Option<usize> {
    if line.words.len() < 2 {
        return None;
    }
    let split_idx = line
        .words
        .iter()
        .position(|word| f64::from(word.bounding_box.x) >= split_x)?;
    if split_idx == 0 {
        return None;
    }
    let mut left_max = f64::NEG_INFINITY;
    for word in &line.words[..split_idx] {
        let right = f64::from(word.bounding_box.x + word.bounding_box.width);
        if right > split_x {
            return None;
        }
        left_max = left_max.max(right);
    }
    let mut right_min = f64::INFINITY;
    for word in &line.words[split_idx..] {
        let left = f64::from(word.bounding_box.x);
        if left < split_x {
            return None;
        }
        right_min = right_min.min(left);
    }
    (right_min - left_max >= min_gutter).then_some(split_idx)
}

fn split_line_at_word(line: &OcrLine, split_idx: usize) -> (OcrLine, OcrLine) {
    let matched = match_words_in_text(&line.text, &line.words);
    let right_byte = matched
        .iter()
        .find(|(word_idx, _)| *word_idx == split_idx)
        .map(|(_, range)| range.start);
    let left_words = line.words[..split_idx].to_vec();
    let right_words = line.words[split_idx..].to_vec();
    let (left_text, right_text) = if let Some(split_byte) = right_byte {
        (
            line.text[..split_byte].trim_end().to_string(),
            line.text[split_byte..].trim_start().to_string(),
        )
    } else {
        (
            left_words
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            right_words
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        )
    };
    let left_box = left_words
        .iter()
        .map(|word| word.bounding_box)
        .reduce(union_bbox)
        .unwrap_or(line.bounding_box);
    let right_box = right_words
        .iter()
        .map(|word| word.bounding_box)
        .reduce(union_bbox)
        .unwrap_or(line.bounding_box);
    (
        OcrLine {
            text: left_text,
            bounding_box: left_box,
            words: left_words,
        },
        OcrLine {
            text: right_text,
            bounding_box: right_box,
            words: right_words,
        },
    )
}

fn score_column_split(
    lines: &[OcrLine],
    order: &[usize],
    split_x: f64,
    min_gutter: f64,
    median_h: f64,
) -> (usize, f64) {
    let classes: Vec<LineColumnClass> = order
        .iter()
        .map(|&idx| classify_line_for_gutter(&lines[idx], split_x, min_gutter))
        .collect();
    let mut valid_lines = 0usize;
    let mut gutter_sum = 0.0;
    let mut pos = 0usize;
    while pos < order.len() {
        if matches!(classes[pos], LineColumnClass::Spanning) {
            pos += 1;
            continue;
        }
        let start = pos;
        while pos < order.len() && !matches!(classes[pos], LineColumnClass::Spanning) {
            pos += 1;
        }
        if let Some(band) = evaluate_band(
            lines,
            &order[start..pos],
            &classes[start..pos],
            min_gutter,
            median_h,
        ) {
            valid_lines += band.left.len() + band.right.len();
            gutter_sum += band.gutter;
        }
    }
    (valid_lines, gutter_sum)
}

fn evaluate_band(
    lines: &[OcrLine],
    indices: &[usize],
    classes: &[LineColumnClass],
    min_gutter: f64,
    median_h: f64,
) -> Option<EvaluatedBand> {
    let mut left = Vec::new();
    let mut right = Vec::new();
    for (&idx, &class) in indices.iter().zip(classes) {
        match class {
            LineColumnClass::Left => left.push(lines[idx].clone()),
            LineColumnClass::Right => right.push(lines[idx].clone()),
            LineColumnClass::Split(split_idx) => {
                let (l, r) = split_line_at_word(&lines[idx], split_idx);
                left.push(l);
                right.push(r);
            }
            LineColumnClass::Spanning => return None,
        }
    }
    if left.len() < 3 || right.len() < 3 {
        return None;
    }
    let (left_min_x, left_max_x) = horizontal_span(&left);
    let (right_min_x, right_max_x) = horizontal_span(&right);
    let gutter = right_min_x - left_max_x;
    if gutter < min_gutter {
        return None;
    }
    // Require genuine side-by-side row overlap so alternating dialogue bubbles
    // are never reordered into columns.
    let y_tol = median_h * 0.25;
    let lboxes: Vec<_> = left.iter().map(|l| l.bounding_box).collect();
    let rboxes: Vec<_> = right.iter().map(|r| r.bounding_box).collect();
    let left_aligned = count_aligned(&lboxes, &rboxes, y_tol);
    let right_aligned = count_aligned(&rboxes, &lboxes, y_tol);
    if left_aligned < 3
        || right_aligned < 3
        || left_aligned * 5 < left.len() * 3
        || right_aligned * 5 < right.len() * 3
    {
        return None;
    }
    // Reject 3+ column tables where either side itself splits cleanly.
    if has_internal_column_gutter(&left, min_gutter, median_h)
        || has_internal_column_gutter(&right, min_gutter, median_h)
    {
        return None;
    }
    // Reject 2-column key-value / data tables using column width balance and
    // prose line density on both sides.
    let left_width = left_max_x - left_min_x;
    let right_width = right_max_x - right_min_x;
    if left_width < median_h * 4.0 || right_width < median_h * 4.0 {
        return None;
    }
    if left_width.min(right_width) < left_width.max(right_width) * 0.3 {
        return None;
    }
    let left_prose = left.iter().filter(|l| is_prose_line(&l.text)).count();
    let right_prose = right.iter().filter(|r| is_prose_line(&r.text)).count();
    if left_prose < 2
        || right_prose < 2
        || left_prose * 5 < left.len() * 3
        || right_prose * 5 < right.len() * 3
    {
        return None;
    }
    Some(EvaluatedBand {
        left_min_x,
        left_max_x,
        right_min_x,
        right_max_x,
        gutter,
        left,
        right,
    })
}

fn has_internal_column_gutter(items: &[OcrLine], min_gutter: f64, median_h: f64) -> bool {
    if items.len() < 3 {
        return false;
    }
    let y_tol = median_h * 0.25;
    for split_x in collect_gutter_candidates(items, min_gutter, median_h) {
        let mut left = Vec::new();
        let mut right = Vec::new();
        let mut spanning = 0usize;
        for item in items {
            match classify_line_for_gutter(item, split_x, min_gutter) {
                LineColumnClass::Left => left.push(item.bounding_box),
                LineColumnClass::Right => right.push(item.bounding_box),
                LineColumnClass::Split(split_idx) => {
                    let (l, r) = split_line_at_word(item, split_idx);
                    left.push(l.bounding_box);
                    right.push(r.bounding_box);
                }
                LineColumnClass::Spanning => spanning += 1,
            }
        }
        if spanning > 1 || left.len() < 3 || right.len() < 3 {
            continue;
        }
        let left_max = left
            .iter()
            .map(|b| f64::from(b.x + b.width))
            .fold(f64::NEG_INFINITY, f64::max);
        let right_min = right
            .iter()
            .map(|b| f64::from(b.x))
            .fold(f64::INFINITY, f64::min);
        if right_min - left_max < min_gutter {
            continue;
        }
        let aligned = count_aligned(&left, &right, y_tol);
        if aligned >= 3 && aligned * 5 >= left.len() * 3 {
            return true;
        }
    }
    false
}

fn is_prose_line(text: &str) -> bool {
    let mut cjk = 0usize;
    let mut alpha = 0usize;
    let mut digits = 0usize;
    for ch in text.chars() {
        if is_cjk(ch) {
            cjk += 1;
        } else if ch.is_alphabetic() {
            alpha += 1;
        } else if ch.is_ascii_digit() {
            digits += 1;
        }
    }
    if cjk == 0 && alpha < digits {
        return false;
    }
    let latin_words = text
        .split_whitespace()
        .filter(|token| token.chars().any(|ch| !is_cjk(ch) && ch.is_alphabetic()))
        .count();
    let eff = cjk * 2 + alpha + digits;
    cjk >= 5 || (latin_words >= 3 && eff >= 12) || (cjk >= 3 && eff >= 12)
}

fn horizontal_span(lines: &[OcrLine]) -> (f64, f64) {
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    for line in lines {
        min_x = min_x.min(f64::from(line.bounding_box.x));
        max_x = max_x.max(f64::from(line.bounding_box.x + line.bounding_box.width));
    }
    (min_x, max_x)
}

fn sort_lines_by_y(lines: &mut [OcrLine]) {
    lines.sort_by(|a, b| {
        f64::from(a.bounding_box.y + a.bounding_box.height * 0.5)
            .total_cmp(&f64::from(b.bounding_box.y + b.bounding_box.height * 0.5))
            .then_with(|| f64::from(a.bounding_box.x).total_cmp(&f64::from(b.bounding_box.x)))
    });
}

fn union_bbox(a: OcrBoundingBox, b: OcrBoundingBox) -> OcrBoundingBox {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    OcrBoundingBox {
        x,
        y,
        width: (a.x + a.width).max(b.x + b.width) - x,
        height: (a.y + a.height).max(b.y + b.height) - y,
    }
}

fn rect(bounds: OcrBoundingBox) -> Rect {
    Rect {
        x: bounds.x as f64,
        y: bounds.y as f64,
        width: bounds.width as f64,
        height: bounds.height as f64,
    }
}

fn axis_distance(value: f64, min: f64, max: f64) -> f64 {
    if value < min {
        min - value
    } else if value > max {
        value - max
    } else {
        0.0
    }
}

fn center_distance_sq(point: Point, rect: Rect) -> f64 {
    let dx = point.x - (rect.x + rect.width * 0.5);
    let dy = point.y - (rect.y + rect.height * 0.5);
    dx * dx + dy * dy
}

fn distance_to_rect(point: Point, rect: Rect) -> f64 {
    let dx = (rect.x - point.x)
        .max(0.0)
        .max(point.x - rect.x - rect.width);
    let dy = (rect.y - point.y)
        .max(0.0)
        .max(point.y - rect.y - rect.height);
    dx * dx + dy * dy
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bbox(x: f32, y: f32, width: f32, height: f32) -> OcrBoundingBox {
        OcrBoundingBox {
            x,
            y,
            width,
            height,
        }
    }

    fn word(text: &str, x: f32, y: f32, width: f32, height: f32) -> OcrWord {
        OcrWord {
            text: text.into(),
            bounding_box: bbox(x, y, width, height),
        }
    }

    fn line_from_words(text: &str, words: Vec<OcrWord>) -> OcrLine {
        let bounding_box = words
            .iter()
            .map(|w| w.bounding_box)
            .reduce(union_bbox)
            .unwrap_or_default();
        OcrLine {
            text: text.into(),
            bounding_box,
            words,
        }
    }

    fn cache() -> PinTextSelection {
        let bounds = bbox(10.0, 20.0, 40.0, 10.0);
        PinTextSelection::new(OcrResult {
            text: "中文ab".into(),
            lines: vec![OcrLine {
                text: "中文ab".into(),
                bounding_box: bounds,
                words: vec![OcrWord {
                    text: "中文ab".into(),
                    bounding_box: bounds,
                }],
            }],
        })
    }

    #[test]
    fn hit_selection_preserves_unicode_and_reverse_drag() {
        let mut cache = cache();
        assert_eq!(
            cache.pointer_down(Point { x: 45.0, y: 25.0 }, false),
            PointerAction::SelectText
        );
        cache.pointer_move(Point { x: 25.0, y: 25.0 }, false);
        assert_eq!(cache.pointer_up(), PointerAction::SelectionMenu);
        assert_eq!(cache.selected_text(), "文ab");
        let rects = cache.highlight_rects();
        assert_eq!(rects.len(), 1);
        assert!(rects[0].x > 20.0);
        assert!((rects[0].x + rects[0].width - 50.0).abs() < 1e-6);
        assert!((rects[0].y - 20.0).abs() < 1e-6);
        assert!((rects[0].height - 10.0).abs() < 1e-6);
        assert!(!cache.text_cursor(Point { x: 5.0, y: 5.0 }, false));
    }

    #[test]
    fn a_click_does_not_open_selection_menu_but_a_drag_within_one_character_does() {
        let mut cache = cache();
        let point = Point { x: 15.0, y: 25.0 };
        cache.pointer_down(point, false);
        cache.pointer_move(point, false);
        assert_eq!(cache.pointer_up(), PointerAction::None);
        assert_eq!(cache.selected_text(), "");
        cache.pointer_down(point, false);
        cache.pointer_move(Point { x: 18.0, y: 25.0 }, false);
        assert_eq!(cache.pointer_up(), PointerAction::SelectionMenu);
        assert_eq!(cache.selected_text(), "中");
    }

    #[test]
    fn alt_bypasses_text_and_latches_pin_drag() {
        let mut cache = cache();
        let point = Point { x: 15.0, y: 25.0 };
        assert!(!cache.text_cursor(point, true));
        assert_eq!(cache.pointer_down(point, true), PointerAction::MovePin);
        assert_eq!(cache.pointer_move(point, false), PointerAction::MovePin);
        assert_eq!(cache.pointer_up(), PointerAction::MovePin);
        assert_eq!(cache.selected_text(), "");
    }

    #[test]
    fn proportional_slicing_matches_narrow_and_wide_latin_glyphs() {
        let bounds = bbox(0.0, 0.0, 30.0, 14.0);
        let mut selection = PinTextSelection::new(OcrResult {
            text: "Will".into(),
            lines: vec![OcrLine {
                text: "Will".into(),
                bounding_box: bounds,
                words: vec![OcrWord {
                    text: "Will".into(),
                    bounding_box: bounds,
                }],
            }],
        });
        assert_eq!(selection.characters.len(), 4);
        assert!(selection.characters[0].bounds.width > selection.characters[1].bounds.width * 3.0);
        // Right half of 'W' (x = 12 of 30) would mis-hit 'i' under uniform slicing.
        selection.pointer_down(Point { x: 12.0, y: 7.0 }, false);
        selection.pointer_move(Point { x: 14.5, y: 7.0 }, false);
        assert_eq!(selection.pointer_up(), PointerAction::SelectionMenu);
        assert_eq!(selection.selected_text(), "W");
    }

    #[test]
    fn cjk_space_cleanup_preserves_accounts_numbers_english_and_repeated_words() {
        let line1 = line_from_words(
            "账 号 ： user_01 共 42 个 ， hello world hello",
            vec![
                word("账", 0.0, 0.0, 12.0, 14.0),
                word("号", 13.0, 0.0, 12.0, 14.0),
                word("：", 26.0, 0.0, 10.0, 14.0),
                word("user_01", 37.0, 0.0, 50.0, 14.0),
                word("共", 92.0, 0.0, 12.0, 14.0),
                word("42", 108.0, 0.0, 16.0, 14.0),
                word("个", 128.0, 0.0, 12.0, 14.0),
                word("，", 141.0, 0.0, 10.0, 14.0),
                word("hello", 152.0, 0.0, 32.0, 14.0),
                word("world", 190.0, 0.0, 34.0, 14.0),
                word("hello", 230.0, 0.0, 32.0, 14.0),
            ],
        );
        let line2 = line_from_words(
            "名 称 状 态",
            vec![
                word("名", 0.0, 20.0, 12.0, 14.0),
                word("称", 13.0, 20.0, 12.0, 14.0),
                word("状", 120.0, 20.0, 12.0, 14.0),
                word("态", 133.0, 20.0, 12.0, 14.0),
            ],
        );
        let mut selection = PinTextSelection::new(OcrResult {
            text: String::new(),
            lines: vec![line1, line2],
        });
        assert_eq!(
            selection.all_text(),
            "账号：user_01 共 42 个，hello world hello\n名称 状态"
        );
        // Repeated second "hello" keeps its own forward cursor offset.
        selection.pointer_down(Point { x: 232.0, y: 7.0 }, false);
        selection.pointer_move(Point { x: 260.0, y: 7.0 }, false);
        assert_eq!(selection.pointer_up(), PointerAction::SelectionMenu);
        assert_eq!(selection.selected_text(), "hello");
        let second_range = selection.selected_range().unwrap();
        assert_eq!(
            second_range.start,
            "账号：user_01 共 42 个，hello world ".len()
        );
    }

    #[test]
    fn dense_hit_test_and_line_locked_drag_avoid_jumping_lines() {
        let line1 = line_from_words(
            "Hi there",
            vec![
                word("Hi", 10.0, 10.0, 14.0, 12.0),
                word("there", 29.0, 10.0, 34.0, 12.0),
            ],
        );
        let line2 = line_from_words(
            "Longer second line underneath",
            vec![
                word("Longer", 10.0, 24.0, 44.0, 12.0),
                word("second", 60.0, 24.0, 44.0, 12.0),
                word("line", 110.0, 24.0, 24.0, 12.0),
                word("underneath", 140.0, 24.0, 72.0, 12.0),
            ],
        );
        let mut selection = PinTextSelection::new(OcrResult {
            text: String::new(),
            lines: vec![line1, line2],
        });
        // Space between words on a dense line keeps the text cursor active.
        assert!(selection.text_cursor(Point { x: 26.0, y: 16.0 }, false));
        // Dragging past the end of short line 1 stays on line 1 instead of jumping to line 2.
        selection.pointer_down(Point { x: 12.0, y: 16.0 }, false);
        selection.pointer_move(Point { x: 160.0, y: 16.0 }, false);
        assert_eq!(selection.pointer_up(), PointerAction::SelectionMenu);
        assert_eq!(selection.selected_text(), "Hi there");
    }

    #[test]
    fn bilingual_two_column_reorders_both_split_and_merged_lines() {
        let lines = vec![
            line_from_words(
                "中 文 第 一 行 内 容 English first column line",
                vec![
                    word("中", 10.0, 10.0, 14.0, 14.0),
                    word("文", 25.0, 10.0, 14.0, 14.0),
                    word("第", 40.0, 10.0, 14.0, 14.0),
                    word("一", 55.0, 10.0, 14.0, 14.0),
                    word("行", 70.0, 10.0, 14.0, 14.0),
                    word("内", 85.0, 10.0, 14.0, 14.0),
                    word("容", 100.0, 10.0, 14.0, 14.0),
                    word("English", 180.0, 10.0, 48.0, 14.0),
                    word("first", 234.0, 10.0, 28.0, 14.0),
                    word("column", 268.0, 10.0, 46.0, 14.0),
                    word("line", 320.0, 10.0, 24.0, 14.0),
                ],
            ),
            OcrLine {
                text: "中 文 第 二 行 内 容".into(),
                bounding_box: bbox(10.0, 30.0, 104.0, 14.0),
                words: vec![
                    word("中", 10.0, 30.0, 14.0, 14.0),
                    word("文", 25.0, 30.0, 14.0, 14.0),
                    word("第", 40.0, 30.0, 14.0, 14.0),
                    word("二", 55.0, 30.0, 14.0, 14.0),
                    word("行", 70.0, 30.0, 14.0, 14.0),
                    word("内", 85.0, 30.0, 14.0, 14.0),
                    word("容", 100.0, 30.0, 14.0, 14.0),
                ],
            },
            OcrLine {
                text: "English second column line".into(),
                bounding_box: bbox(180.0, 30.0, 174.0, 14.0),
                words: vec![
                    word("English", 180.0, 30.0, 48.0, 14.0),
                    word("second", 234.0, 30.0, 44.0, 14.0),
                    word("column", 284.0, 30.0, 46.0, 14.0),
                    word("line", 336.0, 30.0, 24.0, 14.0),
                ],
            },
            OcrLine {
                text: "中 文 第 三 行 内 容".into(),
                bounding_box: bbox(10.0, 50.0, 104.0, 14.0),
                words: vec![
                    word("中", 10.0, 50.0, 14.0, 14.0),
                    word("文", 25.0, 50.0, 14.0, 14.0),
                    word("第", 40.0, 50.0, 14.0, 14.0),
                    word("三", 55.0, 50.0, 14.0, 14.0),
                    word("行", 70.0, 50.0, 14.0, 14.0),
                    word("内", 85.0, 50.0, 14.0, 14.0),
                    word("容", 100.0, 50.0, 14.0, 14.0),
                ],
            },
            OcrLine {
                text: "English third column line".into(),
                bounding_box: bbox(180.0, 50.0, 164.0, 14.0),
                words: vec![
                    word("English", 180.0, 50.0, 48.0, 14.0),
                    word("third", 234.0, 50.0, 34.0, 14.0),
                    word("column", 274.0, 50.0, 46.0, 14.0),
                    word("line", 326.0, 50.0, 24.0, 14.0),
                ],
            },
        ];
        let mut selection = PinTextSelection::new(OcrResult {
            text: String::new(),
            lines,
        });
        assert_eq!(
            selection.all_text(),
            concat!(
                "中文第一行内容\n",
                "中文第二行内容\n",
                "中文第三行内容\n",
                "English first column line\n",
                "English second column line\n",
                "English third column line",
            )
        );
        selection.pointer_down(Point { x: 14.0, y: 16.0 }, false);
        selection.pointer_move(Point { x: 108.0, y: 56.0 }, false);
        assert_eq!(selection.pointer_up(), PointerAction::SelectionMenu);
        assert_eq!(
            selection.selected_text(),
            "中文第一行内容\n中文第二行内容\n中文第三行内容"
        );
    }

    #[test]
    fn dialogue_and_tables_are_not_reordered_as_two_columns() {
        let chat = PinTextSelection::new(OcrResult {
            text: String::new(),
            lines: vec![
                OcrLine {
                    text: "今天晚上有空一起吃饭吗？".into(),
                    bounding_box: bbox(10.0, 10.0, 160.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "可以呀，七点老地方见吧。".into(),
                    bounding_box: bbox(240.0, 38.0, 160.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "那我先去提前占个位置。".into(),
                    bounding_box: bbox(10.0, 66.0, 150.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "好的，我下班马上出发。".into(),
                    bounding_box: bbox(240.0, 94.0, 150.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "路上慢点，不用太着急。".into(),
                    bounding_box: bbox(10.0, 122.0, 150.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "收到，大概十分钟就到。".into(),
                    bounding_box: bbox(240.0, 150.0, 150.0, 14.0),
                    words: Vec::new(),
                },
            ],
        });
        assert_eq!(
            chat.all_text(),
            concat!(
                "今天晚上有空一起吃饭吗？\n",
                "可以呀，七点老地方见吧。\n",
                "那我先去提前占个位置。\n",
                "好的，我下班马上出发。\n",
                "路上慢点，不用太着急。\n",
                "收到，大概十分钟就到。",
            )
        );

        let kv_table = PinTextSelection::new(OcrResult {
            text: String::new(),
            lines: vec![
                OcrLine {
                    text: "名称".into(),
                    bounding_box: bbox(10.0, 10.0, 40.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "状态".into(),
                    bounding_box: bbox(180.0, 10.0, 40.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "用户数".into(),
                    bounding_box: bbox(10.0, 30.0, 50.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "1,240".into(),
                    bounding_box: bbox(180.0, 30.0, 45.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "延迟".into(),
                    bounding_box: bbox(10.0, 50.0, 40.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "12ms".into(),
                    bounding_box: bbox(180.0, 50.0, 45.0, 14.0),
                    words: Vec::new(),
                },
            ],
        });
        assert_eq!(kv_table.all_text(), "名称\n状态\n用户数\n1,240\n延迟\n12ms");

        let three_col_table = PinTextSelection::new(OcrResult {
            text: String::new(),
            lines: vec![
                OcrLine {
                    text: "项目第一栏说明内容".into(),
                    bounding_box: bbox(10.0, 10.0, 120.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "项目第二栏说明内容".into(),
                    bounding_box: bbox(170.0, 10.0, 120.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "项目第三栏说明内容".into(),
                    bounding_box: bbox(330.0, 10.0, 120.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "记录第一栏说明内容".into(),
                    bounding_box: bbox(10.0, 30.0, 120.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "记录第二栏说明内容".into(),
                    bounding_box: bbox(170.0, 30.0, 120.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "记录第三栏说明内容".into(),
                    bounding_box: bbox(330.0, 30.0, 120.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "明细第一栏说明内容".into(),
                    bounding_box: bbox(10.0, 50.0, 120.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "明细第二栏说明内容".into(),
                    bounding_box: bbox(170.0, 50.0, 120.0, 14.0),
                    words: Vec::new(),
                },
                OcrLine {
                    text: "明细第三栏说明内容".into(),
                    bounding_box: bbox(330.0, 50.0, 120.0, 14.0),
                    words: Vec::new(),
                },
            ],
        });
        assert_eq!(
            three_col_table.all_text(),
            concat!(
                "项目第一栏说明内容\n",
                "项目第二栏说明内容\n",
                "项目第三栏说明内容\n",
                "记录第一栏说明内容\n",
                "记录第二栏说明内容\n",
                "记录第三栏说明内容\n",
                "明细第一栏说明内容\n",
                "明细第二栏说明内容\n",
                "明细第三栏说明内容",
            )
        );
    }

    #[test]
    fn select_word_handles_cjk_phrases_punctuation_accounts_and_line_only_ocr() {
        let line1 = line_from_words(
            "中 文 测 试 ， (hello) @alice_01 alice@example.com 1,234.56",
            vec![
                word("中", 0.0, 0.0, 12.0, 14.0),
                word("文", 13.0, 0.0, 12.0, 14.0),
                word("测", 26.0, 0.0, 12.0, 14.0),
                word("试", 39.0, 0.0, 12.0, 14.0),
                word("，", 52.0, 0.0, 10.0, 14.0),
                word("(hello)", 64.0, 0.0, 42.0, 14.0),
                word("@alice_01", 112.0, 0.0, 66.0, 14.0),
                word("alice@example.com", 184.0, 0.0, 120.0, 14.0),
                word("1,234.56", 310.0, 0.0, 56.0, 14.0),
            ],
        );
        let line2 = OcrLine {
            text: "first second".into(),
            bounding_box: bbox(0.0, 24.0, 84.0, 14.0),
            words: Vec::new(),
        };
        let mut selection = PinTextSelection::new(OcrResult {
            text: String::new(),
            lines: vec![line1, line2],
        });

        assert_eq!(
            selection.select_word(Point { x: 18.0, y: 7.0 }, false),
            PointerAction::SelectionMenu
        );
        assert_eq!(selection.selected_text(), "中文测试");

        selection.select_word(Point { x: 85.0, y: 7.0 }, false);
        assert_eq!(selection.selected_text(), "hello");

        selection.select_word(Point { x: 140.0, y: 7.0 }, false);
        assert_eq!(selection.selected_text(), "@alice_01");

        selection.select_word(Point { x: 240.0, y: 7.0 }, false);
        assert_eq!(selection.selected_text(), "alice@example.com");

        selection.select_word(Point { x: 335.0, y: 7.0 }, false);
        assert_eq!(selection.selected_text(), "1,234.56");

        selection.select_word(Point { x: 64.0, y: 30.0 }, false);
        assert_eq!(selection.selected_text(), "second");
    }
}
