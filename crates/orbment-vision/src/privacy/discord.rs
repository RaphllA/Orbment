//! Discord desktop messages have repeated header clocks and a fixed gutter.
//! Fit a column to those clocks before treating a stack of icons as senders.
use super::{ImageView, PrivacyRegion, Rgb};
use crate::Rect;

#[derive(Clone, Copy, Debug)]
struct Clock {
    x: usize,
    y: usize,
    h: usize,
}

fn clock_ink(c: Rgb) -> bool {
    (75..=180).contains(&c.r) && c.saturation() < 22
}

fn clock_ink_single(c: Rgb) -> bool {
    (70..=195).contains(&c.r) && c.saturation() < 28
}

// Validate the two dots in a narrow separator against the four adjacent digits.
// Working in units of the measured glyph height handles both DPI and app zoom.
fn clocks(im: &ImageView<'_>) -> Vec<Clock> {
    scan_clocks::<false>(im, 1)
}

fn scan_clocks<const RELAXED: bool>(im: &ImageView<'_>, scale: usize) -> Vec<Clock> {
    let (w, h) = (im.width / scale, im.height / scale);
    if w < 40 || h < 20 {
        return Vec::new();
    }
    let pred = if RELAXED { clock_ink_single } else { clock_ink };
    let ink: Vec<u8> = if scale == 1 {
        im.pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| {
                u8::from(pred(Rgb {
                    r: p[2],
                    g: p[1],
                    b: p[0],
                }))
            })
            .collect()
    } else {
        let mut buf = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                buf.push(u8::from(pred(im.pixel(x * scale, y * scale))));
            }
        }
        buf
    };
    let mut found = Vec::new();
    for (i, &v) in ink.iter().enumerate().skip(w) {
        if v == 0 || ink[i - w] != 0 || ink[i - 1] != 0 {
            continue;
        }
        let (x, y) = (i % w, i / w);
        if x < 20 || x + 12 >= w || y + 5 >= h {
            continue;
        }
        let dw = (x..x + 12).take_while(|&c| ink[y * w + c] != 0).count();
        if !(1..=10).contains(&dw) {
            continue;
        }
        let cx = x + dw / 2;
        let row = |r: usize| ink[r * w + cx] != 0;
        let t = (y..(y + 12).min(h)).take_while(|&r| row(r)).count();
        if !(1..=10).contains(&t) || dw > t + 3 {
            continue;
        }
        let Some(next) = (y + t..(y + 5 * t + 5).min(h)).find(|&r| row(r)) else {
            continue;
        };
        if next < y + t + 1 {
            continue;
        }
        let end = next
            + (next..(next + t + 4).min(h))
                .take_while(|&r| row(r))
                .count();
        if (end - next).abs_diff(t) > 2 || !(6..=38).contains(&(end - y)) {
            continue;
        }
        let digit = (end - y) * 14 / 10;
        if end <= digit || x < digit * 3 {
            continue;
        }
        let y0 = end.saturating_sub(digit + if RELAXED { digit * 2 / 5 } else { digit / 5 } + 1);
        let y1 = (end + if RELAXED { digit / 5 + 2 } else { 2 }).min(h);
        let col = |c: usize| (y0..y1).any(|r| ink[r * w + c] != 0);
        let mut first = cx;
        let mut heights = [0; 4];
        let mut n = 0;
        for sign in [-1isize, 1] {
            let mut delta = 1;
            while delta <= digit * 2
                && cx
                    .checked_add_signed(sign * delta as isize)
                    .is_some_and(|j| j < w && col(j))
            {
                delta += 1;
            }
            if delta > digit / 4 + 1 {
                break;
            }
            for k in 0..2 {
                let active = |d: usize| {
                    d < digit * 23 / 10
                        && cx
                            .checked_add_signed(sign * d as isize)
                            .is_some_and(|j| j < w && col(j))
                };
                while delta < digit * 23 / 10 && !active(delta) {
                    delta += 1;
                }
                let from = delta;
                while active(delta) {
                    delta += 1;
                }
                let min_w = (digit / if RELAXED { 8 } else { 6 }).max(1);
                if delta - from < min_w || delta - from > digit {
                    break;
                }
                let start = if sign < 0 { cx + 1 - delta } else { cx + from };
                let occupied =
                    |r: &usize| ink[r * w + start..r * w + start + delta - from].contains(&1);
                let mut ys = (y0..y1).filter(occupied);
                let Some(top) = ys.next() else {
                    break;
                };
                let hi = ys.next_back().unwrap_or(top) + 1 - top;
                let max_hi = digit + if RELAXED { digit * 2 / 5 } else { digit / 4 } + 1;
                if (hi * 3 < digit * 2 && !(digit <= 13 && k == 1 && hi >= 3)) || hi > max_hi {
                    break;
                }
                first = first.min(start);
                heights[n] = hi;
                n += 1;
            }
        }
        if n != 4 {
            continue;
        }
        heights.sort_unstable();
        let height = heights[2];
        if (cx - first) * 10 < height * 10 || (cx - first) * 10 > height * 20 {
            continue;
        }
        let (fx, fy, fh) = (first * scale, end * scale, height * scale);
        if found.last().is_none_or(|last: &Clock| {
            last.y.abs_diff(fy) > fh / 2 || (RELAXED && last.x.abs_diff(fx) > fh)
        }) {
            found.push(Clock {
                x: fx,
                y: fy,
                h: fh,
            });
        }
    }
    found
}

fn separators(im: &ImageView<'_>) -> Vec<usize> {
    let (w, h) = (im.width, im.height);
    let step = (h / 90).max(1);
    let mut edges = vec![0];
    for x in 1..(w * 2 / 3) {
        let mut count = 0;
        for y in (0..h).step_by(step) {
            if im.pixel(x, y).diff(im.pixel(x - 1, y)) >= 12 {
                count += 1;
            }
        }
        if count * 3 > h.div_ceil(step) * 2 {
            edges.push(x);
        }
    }
    edges
}

struct Chat<'a, 'img> {
    im: &'a ImageView<'img>,
    left: f64,
    unit: f64,
    marks: Vec<PrivacyRegion>,
}
impl Chat<'_, '_> {
    fn add(&mut self, l: f64, t: f64, r: f64, b: f64, avatar: bool) {
        let x = l.max(0.);
        let y = t.max(0.);
        let width = r.min(self.im.width as f64) - x;
        let height = b.min(self.im.height as f64) - y;
        if width >= 2. && height >= 2. {
            self.marks.push(PrivacyRegion {
                avatar,
                bounds: Rect {
                    x,
                    y,
                    width,
                    height,
                },
            });
        }
    }
    fn at(&self, x: f64, y: f64) -> Rgb {
        self.im.sample_clamped(x, y)
    }

    // A crop may remove part of the left gutter. The far end of a reply
    // connector stays aligned with the text, even for transparent avatars.
    fn align_crop(&mut self, times: &[Clock]) {
        if self.left > self.unit {
            return;
        }
        let u = self.unit;
        let mut origins = Vec::new();
        for c in times.iter().take(32) {
            let y = c.y as f64;
            let mut found = None;
            for j in (y - 4.05 * u).max(0.) as usize..(y - 2.94 * u).max(0.) as usize {
                let bg = self.at(self.left + 0.12 * u, j as f64);
                let mut start = None;
                for col in 1..((10. * u) as usize).min(self.im.width) {
                    let ink = self.im.pixel(col, j);
                    if ink.diff(bg) > 32 && ink.saturation() < 24 && ink.r < 142 {
                        start.get_or_insert(col);
                    } else if let Some(l) = start.take() {
                        let length = (col - l) as f64;
                        if (2.45 * u..3.85 * u).contains(&length)
                            && (4.5 * u..9.4 * u).contains(&(col as f64))
                        {
                            found = Some(col as f64 - 7.05 * u);
                            break;
                        }
                    }
                }
                if found.is_some() {
                    break;
                }
            }
            if let Some(v) = found {
                origins.push(v);
            }
        }
        if !origins.is_empty() {
            origins.sort_by(f64::total_cmp);
            self.left = origins[origins.len() / 2];
        }
    }

    fn row(&mut self, clock: Clock) -> bool {
        let u = self.unit;
        let x = self.left;
        let end = clock.x as f64;
        let y = clock.y as f64;
        if !(x + 8.3 * u..x + 56. * u).contains(&end) || end > x + (self.im.width as f64 - x) * 0.91
        {
            return false;
        }
        let bg = self.at(x + 0.6 * u, y - 0.6 * u);
        if bg.r > 103 || bg.saturation() > 30 {
            return false;
        }
        let signal = |x: f64, y: f64| self.at(x, y).diff(bg) > 60;
        // Require ink in both the sender and portrait bands, but allow a thin
        // transparent portrait or a decoration outside the nominal circle.
        let mut icon = 0;
        let mut name = 0;
        for j in 0..14 {
            for i in 0..14 {
                let dx = i as f64 * 0.3;
                let dy = j as f64 * 0.3;
                icon += usize::from(signal(x + (1.7 + dx) * u, y + (dy - 1.6) * u));
                let px = x + (7.4 + dx) * u;
                name += usize::from(px < end - 0.2 * u && signal(px, y + (dy * 0.45 - 1.4) * u));
            }
        }
        if icon < 10 || name < 3 {
            return false;
        }
        self.add(x + 1.05 * u, y - 2.12 * u, x + 6.43 * u, y + 3.06 * u, true);
        self.add(
            x + 7.1 * u,
            y - 1.94 * u,
            end - 0.13 * u,
            y + 0.61 * u,
            false,
        );
        self.reply(y);
        true
    }

    // Group visible ink into separate rows. An item can be toggled or corrected
    // without removing an entire column, and untouched margins stay visible.
    fn list(&mut self, left: f64, right: f64, top: f64, bottom: f64, icon: bool) {
        let u = self.unit;
        let x0 = left.max(0.) as usize;
        let x1 = (right as usize).min(self.im.width);
        let y0 = top.max(0.) as usize;
        let y1 = (bottom as usize).min(self.im.height);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let bg = self.at(right + u * 0.2, top + u);
        let threshold = if icon { 36 } else { 112 };
        let gap = (u * if icon { 0.21 } else { 0.45 }).max(1.) as usize;
        let mut rows: Vec<(usize, usize, usize, usize)> = vec![];
        for y in y0..y1 {
            let mut ink = (x0..x1).filter(|&x| self.im.pixel(x, y).diff(bg) > threshold);
            let Some(l) = ink.next() else {
                continue;
            };
            let Some(r) = ink.next_back() else {
                continue;
            };
            if r - l < (u * 0.18) as usize {
                continue;
            }
            if let Some(prev) = rows.last_mut()
                && y <= prev.3 + gap
            {
                prev.0 = prev.0.min(l);
                prev.1 = prev.1.max(r);
                prev.3 = y;
            } else {
                rows.push((l, r, y, y));
            }
        }
        for (l, r, t, b) in rows {
            if b - t < (u * 0.4) as usize || r - l < (u * 0.6) as usize {
                continue;
            }
            let pad = u * 0.25;
            self.add(
                if icon { left } else { l as f64 - pad },
                t as f64 - pad,
                if icon { right } else { r as f64 + pad },
                b as f64 + pad,
                icon,
            );
        }
    }

    // The voice panel can extend the account card upward. Locate the message
    // field from its own inset surface, independent of the left sidebar.
    fn composer(&mut self) -> Option<f64> {
        let (u, x, w, h) = (self.unit, self.left, self.im.width as f64, self.im.height);
        if w - x < 24. * u || (h as f64) < 9. * u {
            return None;
        }
        // Probe the empty padding on either side of the plus and the far end.
        let surface = |y: usize| {
            let y = y as f64;
            let bg = self.at(x + 1.55 * u, y);
            bg.r < 105
                && bg.saturation() < 28
                && (13..=132).contains(&bg.diff(self.at(x + 0.35 * u, y)))
                && bg.diff(self.at(x + 5.65 * u, y)) < 14
                && bg.diff(self.at(w - 1.55 * u, y)) < 14
        };
        let bottom = (h - (2. * u) as usize..h).rev().find(|&y| surface(y))?;
        let top = (h - (9. * u) as usize..bottom)
            .rev()
            .find(|&y| !surface(y))?
            + 1;
        if !(4.6 * u..7.4 * u).contains(&((bottom - top) as f64)) {
            return None;
        }
        let cy = (top + bottom) as f64 * 0.5;
        let bg = self.at(x + 1.55 * u, cy);
        // A placeholder starts with muted text. Ignore a bright draft or an
        // empty field. Stop at the gap before the gift and emoji controls.
        let start = (x + 7. * u) as usize;
        let end = (w - 2. * u) as usize;
        let mut right = start;
        let mut muted = 0;
        let mut bright = 0;
        for px in start..end {
            if px - right > (1.85 * u) as usize {
                break;
            }
            for py in (cy - 1.25 * u) as usize..(cy + 1.25 * u) as usize {
                let c = self.im.pixel(px, py);
                if c.diff(bg) > 82 {
                    right = px;
                    if px < start + (2.65 * u) as usize {
                        muted += usize::from(clock_ink(c));
                        bright += usize::from(c.r.min(c.g).min(c.b) > 183);
                    }
                }
            }
        }
        if muted > (u * u * 0.13) as usize
            && bright < (u * u * 0.09) as usize
            && right - start > (3. * u) as usize
        {
            self.add(
                start as f64,
                cy - 1.3 * u,
                right as f64 + 0.32 * u,
                cy + 1.3 * u,
                false,
            );
        }
        Some(top as f64)
    }

    fn panels(&mut self, edges: &[usize]) {
        let (u, left, w, h) = (
            self.unit,
            self.left,
            self.im.width as f64,
            self.im.height as f64,
        );
        let composer = self.composer();
        if left < 13. * u {
            return;
        }
        let Some(&rail) = edges
            .iter()
            .filter(|&&x| (5.5 * u..9.6 * u).contains(&(x as f64)) && (x as f64) < left - 5. * u)
            .min_by_key(|&&x| x.abs_diff((u * 7.5).round() as usize))
        else {
            return;
        };
        let rail = rail as f64;
        let split = left as usize;
        let divided = |y| self.im.pixel(split - 1, y).diff(self.im.pixel(split, y)) >= 12;
        let top = (0..self.im.height)
            .find(|&y| divided(y) && divided((y + 3).min(self.im.height - 1)))
            .unwrap_or(0) as f64;
        // The account panel crosses the rail divider; a crop may not include it.
        let mut account = h;
        let mut run = 0;
        for y in (self.im.height.saturating_sub((22. * u) as usize)..self.im.height).rev() {
            // Fractional scaling can spread a one-pixel divider across several columns.
            let radius = (0.16 * u).ceil() as usize;
            let mid = rail as usize;
            let stripe = (mid - radius..=mid + radius)
                .any(|x| self.im.pixel(x - 1, y).diff(self.im.pixel(x, y)) >= 12);
            run = if stripe { run + 1 } else { 0 };
            if run >= (2. * u) as usize {
                let edge = (y + run) as f64;
                if (3. * u..19. * u).contains(&(h - edge)) {
                    account = edge;
                }
                break;
            }
        }
        self.list(0.38 * u, rail - 0.42 * u, top, account, true);
        self.list(rail + 0.9 * u, left - 1.1 * u, top, account, false);
        if account < h {
            // A connected call shows another identity across the divider.
            let profile = if h - account > 10. * u {
                h - 6.85 * u
            } else {
                account
            };
            if profile > account {
                self.add(1.35 * u, account, left - u, profile, false);
            }
            let account = profile;
            self.add(
                1.35 * u,
                account + 0.62 * u,
                5.95 * u,
                (account + 5.32 * u).min(h),
                true,
            );
            self.add(
                5.9 * u,
                account + 0.6 * u,
                (left - 2. * u).min(15.2 * u),
                account + 5.27 * u,
                false,
            );
        }
        if top > 1.7 * u {
            self.list(w * 0.28, w * 0.72, 2., top - 0.15 * u, false);
        }
        let header = top + 5.0 * u;
        if top > 0. && header < h {
            // Channel heading and search placeholder repeat the two sidebar names.
            self.list(
                left + 4.4 * u,
                left + (w - left) * 0.54,
                top + 0.3 * u,
                header - 0.32 * u,
                false,
            );
            if w - left > 46. * u {
                self.list(
                    w - 26.1 * u,
                    w - 2.8 * u,
                    top + 0.7 * u,
                    header - 0.7 * u,
                    false,
                );
            }
        }
        if let Some(account) =
            composer.or_else(|| (account < h && h - account <= 10. * u).then_some(account))
        {
            // A typing indicator can repeat users even after their header is masked.
            let dots = (0..3)
                .filter(|&i| {
                    self.at(left + (2.85 + 0.89 * f64::from(i)) * u, account - 1.33 * u)
                        .diff(self.at(left + 0.5 * u, account - 1.33 * u))
                        > 100
                })
                .count();
            if dots >= 2 {
                self.add(
                    left + 7.2 * u,
                    account - 2.05 * u,
                    left + 19. * u,
                    account - 0.5 * u,
                    false,
                );
            }
        }
    }

    fn mentions(&mut self) {
        // Discord's highlighted @-runs are a single tinted background even if
        // the display name includes spaces or punctuation.
        let u = self.unit;
        let im = self.im;
        let x0 = (self.left + 6.75 * u) as usize;
        let tinted = |x: usize, y: usize| {
            let c = im.pixel(x, y);
            (28..=80).contains(&c.r)
                && (22..=57).contains(&(i32::from(c.b) - i32::from(c.r)))
                && c.r.abs_diff(c.g) <= 10
        };
        let mut blocks: Vec<(usize, usize, usize, usize)> = Vec::new();
        let step = (u / 5.).max(1.) as usize;
        for y in (0..im.height).step_by(step) {
            let mut x = x0;
            while x < im.width {
                if !tinted(x, y) {
                    x += step;
                    continue;
                }
                let start = x;
                let mut end = x;
                let mut count = 0;
                while x < im.width && x - end <= (u * 0.9) as usize {
                    if tinted(x, y) {
                        end = x;
                        count += 1;
                    }
                    x += 1;
                }
                if end - start < (u * 2.) as usize || count * 3 < end - start {
                    continue;
                }
                if let Some(b) = blocks
                    .iter_mut()
                    .rev()
                    .take(6)
                    .find(|b| b.3 + step * 2 >= y && b.0 <= end && b.1 >= start)
                {
                    b.0 = b.0.min(start);
                    b.1 = b.1.max(end);
                    b.3 = y;
                } else {
                    blocks.push((start, end, y, y));
                }
            }
        }
        for (start, end, top, bot) in blocks {
            if (u * 1.1..u * 3.15).contains(&((bot - top) as f64))
                && ((end - start) as f64) < 34. * u
            {
                self.add(
                    start as f64 - u * 0.35,
                    top as f64 - u * 0.36,
                    end as f64 + u * 0.35,
                    bot as f64 + u * 0.36,
                    false,
                );
            }
        }
    }

    // A sticker or an existing mask can hide a clock while the reply elbow
    // and both sender bands are still visible. Only repair an established column.
    fn fill_missing_replies(&mut self) {
        let (x, u) = (self.left, self.unit);
        let mut last = 0.;
        let w = self.im.width as f64;
        for j in 0..self.im.height {
            let cy = j as f64;
            if cy < last || cy + u * 2. > self.im.height as f64 {
                continue;
            }
            let bg = self.at(x + 0.8 * u, cy);
            let line = self.at(x + 5.3 * u, cy);
            if line.diff(bg) < 37 || line.saturation() > 22 || line.r > 140 {
                continue;
            }
            if !(0..9).all(|i| self.at(x + (4.35 + f64::from(i) * 0.31) * u, cy).diff(line) <= 18)
                || self.at(x + 5.3 * u, cy - 0.3 * u).diff(bg) > 22
                || self.at(x + 5.3 * u, cy + 0.3 * u).diff(bg) > 22
                || !(0..10).any(|i| {
                    self.at(x + (3.25 + f64::from(i) * 0.1) * u, cy + 0.6 * u)
                        .diff(bg)
                        > 36
                })
            {
                continue;
            }
            last = cy + u * 4.;
            let y = cy + 3.5 * u;
            if self
                .marks
                .iter()
                .any(|r| r.avatar && (r.bounds.y + 0.5 * r.bounds.height - y).abs() < 2.2 * u)
            {
                continue;
            }
            let mut right = None;
            for col in (x + 7.2 * u) as usize..(x + 34. * u).min(w) as usize {
                if (0..12)
                    .filter(|k| {
                        self.at(col as f64, y + (-1.45 + f64::from(*k) * 0.15) * u)
                            .diff(bg)
                            > 46
                    })
                    .take(2)
                    .count()
                    >= 2
                {
                    if right.is_some_and(|p| col - p > (u * 0.95) as usize) {
                        break;
                    }
                    right = Some(col);
                }
            }
            if let Some(end) = right {
                self.row(Clock {
                    x: end + (u * 0.32) as usize,
                    y: y as usize,
                    h: u as usize,
                });
            }
        }
    }

    fn reply(&mut self, y: f64) {
        let u = self.unit;
        let x = self.left;
        if y < 2.8 * u {
            return;
        }
        let Some(line) = ((y - 3.9 * u).max(0.) as usize..(y - 3.1 * u) as usize).find(|&yy| {
            let bg = self.at(x + 0.8 * u, yy as f64);
            (0..10).all(|i| {
                self.at(x + (4.1 + f64::from(i) * 0.29) * u, yy as f64)
                    .diff(bg)
                    > 36
            }) && (0..10).any(|i| {
                self.at(x + (3.25 + f64::from(i) * 0.10) * u, yy as f64 + u * 0.6)
                    .diff(bg)
                    > 36
            })
        }) else {
            return;
        };
        let cy = line as f64 + 0.08 * u;
        let start = x + 9.45 * u;
        let bg = self.at(x + 0.8 * u, cy);
        let mut last = None;
        let top = (cy - 0.78 * u).max(0.) as usize;
        let bot = ((cy + 0.86 * u) as usize).min(self.im.height);
        // Reply author and optional server tag precede the brighter message.
        for col in start as usize..((start + u * 25.) as usize).min(self.im.width) {
            let mut bright = 0;
            let mut count = 0;
            for j in top..bot {
                let c = self.im.pixel(col, j);
                if c.diff(bg) > 38 {
                    count += 1;
                }
                if c.r.min(c.g).min(c.b) >= 208 && c.saturation() < 38 {
                    bright += 1;
                }
            }
            if bright >= (u * 0.12).round().max(2.) as usize {
                // Back up over the anti-aliased edge into the gap before the message.
                if let Some(gap) =
                    (col.saturating_sub((0.44 * u) as usize)..col)
                        .rev()
                        .find(|&xx| {
                            (top..bot)
                                .filter(|&yy| self.im.pixel(xx, yy).diff(bg) > 38)
                                .take(2)
                                .count()
                                < 2
                        })
                {
                    last = Some(gap.saturating_sub((u * 0.18) as usize));
                }
                break;
            }
            if count >= 2 {
                if last.is_some_and(|v| col - v > (u * 0.86) as usize) {
                    break;
                }
                last = Some(col);
            }
        }
        self.add(
            x + 7.12 * u,
            cy - 1.04 * u,
            x + 9.35 * u,
            cy + 1.06 * u,
            true,
        );
        if let Some(right) = last {
            self.add(
                start,
                cy - 1.07 * u,
                right as f64 + u * 0.18,
                cy + 1.07 * u,
                false,
            );
        }
    }
}

fn bg_ratio(
    im: &ImageView<'_>,
    bg: Rgb,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    step: usize,
) -> f32 {
    let step = step.max(1);
    let (mut total, mut clean) = (0u32, 0u32);
    for y in (y0..y1).step_by(step) {
        for x in (x0..x1).step_by(step) {
            total += 1;
            clean += u32::from(im.pixel(x, y).diff(bg) <= 28);
        }
    }
    if total == 0 {
        0.0
    } else {
        clean as f32 / total as f32
    }
}

fn refine_clock(im: &ImageView<'_>, clock: Clock, bg: Rgb) -> Option<(usize, usize, usize, usize)> {
    let h = clock.h.max(6);
    let sy0 = clock.y.saturating_sub(h * 15 / 10);
    let sy1 = (clock.y + h * 4 / 10).min(im.height);
    if sy1 <= sy0 + 4 || clock.x >= im.width {
        return None;
    }
    let is_clk = |c: Rgb| c.diff(bg) >= 36 && clock_ink_single(c);
    let col_hit = |x: usize| (sy0..sy1).any(|y| is_clk(im.pixel(x, y)));
    let seed = (clock.x..(clock.x + (h / 3).max(4)).min(im.width)).find(|&x| col_hit(x))?;
    let mut x0 = seed;
    let min_x = seed.saturating_sub((h / 4).max(3));
    while x0 > min_x && col_hit(x0 - 1) {
        x0 -= 1;
    }
    let mut last_x = seed;
    let max_gap = (h * 7 / 10).max(4);
    for x in seed + 1..(seed + h * 45 / 10).min(im.width) {
        if col_hit(x) {
            last_x = x;
        } else if x - last_x > max_gap {
            break;
        }
    }
    let x1 = last_x + 1;
    let mut ys = (sy0..sy1).filter(|&y| (x0..x1).any(|x| is_clk(im.pixel(x, y))));
    let y0 = ys.next()?;
    let y1 = ys.next_back().unwrap_or(y0) + 1;
    let (cw, ch) = (x1 - x0, y1 - y0);
    if ch < 7 || cw * 10 < ch * 18 || cw * 10 > ch * 46 {
        return None;
    }
    let (mut fg, mut gray, mut color, mut bright) = (0u32, 0u32, 0u32, 0u32);
    for y in (y0..y1).step_by((ch / 16).max(1)) {
        for x in (x0..x1).step_by((ch / 16).max(1)) {
            let c = im.pixel(x, y);
            if c.diff(bg) >= 36 {
                fg += 1;
                gray += u32::from(clock_ink_single(c) && c.r >= bg.r.saturating_add(25));
                color += u32::from(c.saturation() >= 42);
                bright += u32::from(c.r.min(c.g).min(c.b) >= 205);
            }
        }
    }
    (fg >= 10 && gray * 10 >= fg * 5 && color * 10 <= fg && bright * 5 <= fg)
        .then_some((x0, x1, y0, y1))
}

// High-confidence single-message Discord fallback for zoomed crops and isolated
// messages (dark or highlighted backgrounds, gradient/badge/APP header rows).
fn try_single_clock(im: &ImageView<'_>, clock: Clock) -> Option<Vec<PrivacyRegion>> {
    let h = clock.h.max(6);
    let (bg, ratio) = im.dominant_color(
        0,
        clock.y.saturating_sub(h * 3),
        im.width,
        (clock.y + h * 3).min(im.height),
        (h / 4).clamp(1, 8),
    );
    if ratio < 0.25 || bg.r > 105 || bg.g > 105 || bg.b > 105 || bg.saturation() > 48 {
        return None;
    }
    let (clk_x0, _, clk_y0, clk_y1) = refine_clock(im, clock, bg)?;
    let (ch, clk_cy) = (clk_y1 - clk_y0, (clk_y0 + clk_y1) / 2);

    // Skip an optional full-height left highlight stripe (e.g. mention bar).
    let bar_max = (ch * 8 / 10).min(im.width);
    let bar_step = (im.height / 24).max(1);
    let mut scan_x0 = (0..bar_max)
        .take_while(|&x| {
            let (mut tot, mut hit) = (0usize, 0usize);
            for y in (0..im.height).step_by(bar_step) {
                tot += 1;
                hit += usize::from(im.pixel(x, y).diff(bg) > 28);
            }
            hit * 4 >= tot * 3
        })
        .count();
    if scan_x0 == bar_max {
        scan_x0 = 0;
    }

    let search_x1 = clk_x0.saturating_sub(ch * 2);
    if search_x1 <= scan_x0 + ch * 3 {
        return None;
    }
    let (band_y0, band_y1) = (
        clk_cy.saturating_sub(ch * 23 / 10),
        (clk_cy + ch * 43 / 10).min(im.height),
    );
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let merge_gap = (ch / 3).max(2);
    for x in scan_x0..search_x1 {
        let active = (band_y0..band_y1)
            .step_by((ch / 10).max(1))
            .filter(|&y| im.pixel(x, y).diff(bg) > 28)
            .take(2)
            .count()
            >= 2;
        if active {
            if let Some(last) = runs.last_mut()
                && x <= last.1 + merge_gap
            {
                last.1 = x + 1;
            } else {
                runs.push((x, x + 1));
            }
        }
    }

    let rx_step = (ch / 32).max(1);
    let row_has_fg = |y: usize, x0: usize, x1: usize| {
        let mut hits = 0usize;
        for x in (x0..x1).step_by(rx_step) {
            let d = im.pixel(x, y).diff(bg);
            if d > 55 {
                return true;
            }
            hits += usize::from(d > 30);
            if hits >= 2 {
                return true;
            }
        }
        false
    };

    for (av_x0, av_x1) in runs {
        let av_w = av_x1 - av_x0;
        if av_w * 10 < ch * 30 || av_w * 10 > ch * 65 || clk_x0 - av_x1 > ch * 55 {
            continue;
        }
        let sx = (av_w / 40).max(1);
        let mut ys = (band_y0..band_y1).filter(|&y| {
            (av_x0..av_x1)
                .step_by(sx)
                .filter(|&x| im.pixel(x, y).diff(bg) > 28)
                .take(3)
                .count()
                >= 3
        });
        let Some(av_y0) = ys.next() else {
            continue;
        };
        let av_y1 = ys.next_back().unwrap_or(av_y0) + 1;
        let (av_h, av_cy) = (av_y1 - av_y0, (av_y0 + av_y1) / 2);
        if av_h * 10 < ch * 28
            || av_h * 10 > ch * 65
            || av_w * 4 > av_h * 5
            || av_h * 4 > av_w * 5
            || av_cy <= clk_cy
            || (av_cy - clk_cy) * 10 < ch * 2
            || (av_cy - clk_cy) * 10 > ch * 20
            || av_y0 > clk_y0 + ch / 3
            || clk_cy.saturating_sub(av_y0) * 10 > ch * 26
        {
            continue;
        }

        // Circular avatar check: >=3/4 outer corners match bg, inner disk filled.
        let (cx, cy, r) = (
            (av_x0 + av_x1) as f64 * 0.5,
            (av_y0 + av_y1) as f64 * 0.5,
            av_w.min(av_h) as f64 * 0.5,
        );
        let clean_corners = [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)]
            .into_iter()
            .filter(|&(sx_s, sy_s)| {
                (-1..=1)
                    .flat_map(|dy| (-1..=1).map(move |dx| (dx, dy)))
                    .filter(|&(dx, dy)| {
                        im.sample_clamped(
                            cx + (sx_s * 0.85 + f64::from(dx) * 0.06) * r,
                            cy + (sy_s * 0.85 + f64::from(dy) * 0.06) * r,
                        )
                        .diff(bg)
                            <= 28
                    })
                    .count()
                    >= 7
            })
            .count();
        if clean_corners < 3 {
            continue;
        }
        let (mut in_tot, mut in_fg, mut quads) = (0usize, 0usize, 0u8);
        for iy in -4..=4 {
            for ix in -4..=4 {
                let (nx, ny) = (f64::from(ix) * 0.18, f64::from(iy) * 0.18);
                if nx * nx + ny * ny <= 0.61 {
                    in_tot += 1;
                    if im.sample_clamped(cx + nx * r, cy + ny * r).diff(bg) > 24 {
                        in_fg += 1;
                        quads |= 1 << (usize::from(ix >= 0) + 2 * usize::from(iy >= 0));
                    }
                }
            }
        }
        if in_tot == 0 || in_fg * 100 < in_tot * 45 || quads.count_ones() < 3 {
            continue;
        }

        // Empty gutter below avatar (when visible) and clean vertical gap to text column.
        let (below_y0, below_y1) = (
            av_y1 + (ch * 4 / 10).max(2),
            (av_y1 + ch * 18 / 10).min(im.height),
        );
        if below_y1 >= below_y0 + (ch / 2).max(4)
            && bg_ratio(im, bg, av_x0, below_y0, av_x1, below_y1, (ch / 6).max(1)) < 0.82
        {
            continue;
        }
        let (col_y0, col_y1) = (clk_y0.min(av_y0), (av_y1 + ch).min(im.height));
        let Some(col_x) = (av_x1..(av_x1 + ch * 32 / 10).min(clk_x0)).find(|&x| {
            (col_y0..col_y1)
                .step_by((ch / 12).max(1))
                .filter(|&y| im.pixel(x, y).diff(bg) > 30)
                .take(2)
                .count()
                >= 2
        }) else {
            continue;
        };
        let gap = col_x - av_x1;
        let gpad = (gap / 6).max(1);
        if gap < (ch / 2).max(3)
            || gap * 100 < av_w * 12
            || gap * 100 > av_w * 75
            || (av_x1 + gpad < col_x.saturating_sub(gpad)
                && bg_ratio(
                    im,
                    bg,
                    av_x1 + gpad,
                    av_y0,
                    col_x - gpad,
                    (av_y1 + ch * 2).min(im.height),
                    (ch / 8).max(1),
                ) < 0.90)
        {
            continue;
        }

        // First-line identity (name + emoji + role/APP badges) and vertical gap to body.
        let name_limit_x = clk_x0.saturating_sub((ch * 15 / 100).max(2));
        if name_limit_x <= col_x + ch
            || (clk_y0..clk_y1)
                .filter(|&y| row_has_fg(y, col_x, name_limit_x))
                .count()
                * 10
                < ch * 3
        {
            continue;
        }
        let mut name_y0 = clk_cy;
        let mut blanks = 0;
        for y in (av_y0.saturating_sub(ch / 2)..=clk_cy).rev() {
            if row_has_fg(y, col_x, name_limit_x) {
                name_y0 = y;
                blanks = 0;
            } else {
                blanks += 1;
                if blanks >= (ch / 4).max(3) {
                    break;
                }
            }
        }
        let Some(gap_y0) = (clk_y1.saturating_sub(ch / 6)..(clk_y1 + ch * 14 / 10).min(im.height))
            .find(|&y| !row_has_fg(y, col_x, name_limit_x))
        else {
            continue;
        };
        let Some(name_y1) = (name_y0..gap_y0)
            .rev()
            .find(|&y| row_has_fg(y, col_x, name_limit_x))
            .map(|y| y + 1)
        else {
            continue;
        };
        let name_h = name_y1 - name_y0;
        if name_h * 10 < ch * 7 || name_h * 10 > ch * 33 {
            continue;
        }
        let col_name = |x: usize| {
            (name_y0..name_y1)
                .step_by((name_h / 24).max(1))
                .any(|y| im.pixel(x, y).diff(bg) > 30)
        };
        let Some(name_x0) = (col_x..name_limit_x).find(|&x| col_name(x)) else {
            continue;
        };
        let Some(name_x1) = (name_x0..name_limit_x)
            .rev()
            .find(|&x| col_name(x))
            .map(|x| x + 1)
        else {
            continue;
        };
        let clk_gap = clk_x0.saturating_sub(name_x1);
        if name_x0 > col_x + (ch * 8 / 10).max(4)
            || name_x1 - name_x0 < ch
            || clk_gap < (ch * 15 / 100).max(2)
            || clk_gap * 10 > ch * 32
        {
            continue;
        }

        // Verify a left-aligned body line below both the vertical gap and clock baseline.
        let body_search_x0 = col_x.saturating_sub(ch / 3);
        let body_start = gap_y0.max(clk_y1) + 1;
        let Some(body_y0) = (body_start..(gap_y0 + ch * 16 / 10).min(im.height))
            .find(|&y| row_has_fg(y, body_search_x0, im.width))
        else {
            continue;
        };
        let body_y1 = (body_y0 + ch * 26 / 10).min(im.height);
        if (body_y0..body_y1)
            .filter(|&y| row_has_fg(y, body_search_x0, im.width))
            .count()
            < (ch * 3 / 10).max(2)
        {
            continue;
        }
        let col_body = |x: usize| {
            (body_y0..body_y1)
                .step_by(((body_y1 - body_y0) / 24).max(1))
                .any(|y| im.pixel(x, y).diff(bg) > 30)
        };
        let Some(body_x0) = (body_search_x0..im.width).find(|&x| col_body(x)) else {
            continue;
        };
        let Some(body_x1) = (body_x0..im.width)
            .rev()
            .find(|&x| col_body(x))
            .map(|x| x + 1)
        else {
            continue;
        };
        if body_x0.abs_diff(name_x0) > (ch * 8 / 10).max(6) || (body_x1 - body_x0) * 10 < ch * 8 {
            continue;
        }

        let av_pad = (ch as f64 * 0.18).max(2.0);
        let av_l = (av_x0 as f64 - av_pad).max(scan_x0 as f64);
        let av_t = (av_y0 as f64 - av_pad).max(0.0);
        let av_r = (av_x1 as f64 + av_pad).min(col_x as f64 - gap as f64 * 0.25);
        let av_b = (av_y1 as f64 + av_pad).min(im.height as f64);

        let (pad_x, pad_y) = ((ch as f64 * 0.16).max(2.0), (ch as f64 * 0.14).max(2.0));
        let id_l = (name_x0.min(col_x) as f64 - pad_x).max(av_x1 as f64 + gap as f64 * 0.5);
        let id_t = (name_y0 as f64 - pad_y).max(0.0);
        let id_r = (name_x1 as f64 + pad_x).min(clk_x0 as f64 - (ch as f64 * 0.12).max(2.0));
        let id_b = (name_y1 as f64 + pad_y)
            .min((name_y1 as f64 + body_y0 as f64) * 0.5)
            .max(name_y1 as f64)
            .min(body_y0 as f64 - 0.5);
        if av_r - av_l < 2.0 || av_b - av_t < 2.0 || id_r - id_l < 2.0 || id_b - id_t < 2.0 {
            continue;
        }
        return Some(vec![
            PrivacyRegion {
                avatar: true,
                bounds: Rect {
                    x: av_l,
                    y: av_t,
                    width: av_r - av_l,
                    height: av_b - av_t,
                },
            },
            PrivacyRegion {
                avatar: false,
                bounds: Rect {
                    x: id_l,
                    y: id_t,
                    width: id_r - id_l,
                    height: id_b - id_t,
                },
            },
        ]);
    }
    None
}

fn single_message(im: &ImageView<'_>, initial: &[Clock]) -> Option<Vec<PrivacyRegion>> {
    for &c in initial {
        if let Some(found) = try_single_clock(im, c) {
            return Some(found);
        }
    }
    for scale in [2usize, 4, 1] {
        if (scale == 2 && (im.width < 480 || im.height < 160))
            || (scale == 4 && (im.width < 960 || im.height < 280))
        {
            continue;
        }
        for c in scan_clocks::<true>(im, scale) {
            if let Some(found) = try_single_clock(im, c) {
                return Some(found);
            }
        }
    }
    None
}

pub(super) fn regions(im: &ImageView<'_>) -> Option<Vec<PrivacyRegion>> {
    if im.width < 160 || im.height < 90 {
        return None;
    }
    let times = clocks(im);
    if times.len() < 2 {
        return single_message(im, &times);
    }
    let mut sizes: Vec<_> = times.iter().map(|t| t.h).collect();
    let mid = sizes.len() / 2;
    let unit = *sizes.select_nth_unstable(mid).1 as f64;
    let edges = separators(im);
    let mut best = None;
    let mut hits = 1;
    for &edge in edges.iter().rev().take(16) {
        let mut chat = Chat {
            im,
            left: edge as f64,
            unit,
            marks: vec![],
        };
        if let Some(rail) = edges
            .iter()
            .filter(|&&r| (r as f64 - 7.5 * unit).abs() < unit * 0.62 && edge as f64 > 13. * unit)
            .min_by_key(|&&r| r.abs_diff((unit * 7.5).round() as usize))
        {
            chat.unit = (*rail as f64) / 7.5;
        }
        chat.align_crop(&times);

        let mut n = 0;
        for (i, clock) in times.iter().copied().enumerate() {
            if (clock.h as f64 - unit).abs() > unit * 0.18
                || times.get(i + 1).is_some_and(|next| {
                    next.y.abs_diff(clock.y) < (unit * 5.5) as usize
                        && (next.h as f64 - unit).abs() < (clock.h as f64 - unit).abs()
                })
            {
                continue;
            }
            n += usize::from(chat.row(clock));
        }
        if n > hits {
            hits = n;
            best = Some(chat);
        }
    }
    let Some(mut chat) = best else {
        return single_message(im, &times);
    };
    let has_reply = chat.marks.len() > 2 * hits;
    if !has_reply && hits < 3 {
        return None;
    }
    chat.fill_missing_replies();
    chat.panels(&edges);
    chat.mentions();
    Some(chat.marks)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Canvas {
        width: usize,
        height: usize,
        pixels: Vec<u8>,
    }

    impl Canvas {
        fn new(width: usize, height: usize, bg: Rgb) -> Self {
            let mut pixels = Vec::with_capacity(width * height * 4);
            for _ in 0..width * height {
                pixels.extend_from_slice(&[bg.b, bg.g, bg.r, 255]);
            }
            Self {
                width,
                height,
                pixels,
            }
        }

        fn view(&self) -> ImageView<'_> {
            ImageView {
                width: self.width,
                height: self.height,
                pixels: &self.pixels,
            }
        }

        fn put(&mut self, x: usize, y: usize, c: Rgb) {
            if x < self.width && y < self.height {
                let idx = (y * self.width + x) * 4;
                self.pixels[idx] = c.b;
                self.pixels[idx + 1] = c.g;
                self.pixels[idx + 2] = c.r;
            }
        }

        fn fill_rect(&mut self, x0: usize, y0: usize, x1: usize, y1: usize, c: Rgb) {
            for y in y0.min(self.height)..y1.min(self.height) {
                for x in x0.min(self.width)..x1.min(self.width) {
                    self.put(x, y, c);
                }
            }
        }

        fn fill_circle(&mut self, cx: i32, cy: i32, r: i32, c: Rgb) {
            let r2 = r * r;
            let y0 = (cy - r).max(0) as usize;
            let y1 = ((cy + r + 1).max(0) as usize).min(self.height);
            let x0 = (cx - r).max(0) as usize;
            let x1 = ((cx + r + 1).max(0) as usize).min(self.width);
            for y in y0..y1 {
                let dy = y as i32 - cy;
                for x in x0..x1 {
                    let dx = x as i32 - cx;
                    if dx * dx + dy * dy <= r2 {
                        self.put(x, y, c);
                    }
                }
            }
        }

        fn draw_clock(&mut self, x0: usize, y0: usize, px: usize, text: &str, c: Rgb) {
            let mut cursor = x0;
            for ch in text.chars() {
                if ch == ':' {
                    self.fill_rect(cursor, y0 + px, cursor + px, y0 + 2 * px, c);
                    self.fill_rect(cursor, y0 + 5 * px, cursor + px, y0 + 6 * px, c);
                    cursor += 2 * px;
                    continue;
                }
                let glyph: [u8; 7] = match ch {
                    '0' => [0b0110, 0b1001, 0b1001, 0b1001, 0b1001, 0b1001, 0b0110],
                    '1' => [0b0010, 0b0110, 0b0010, 0b0010, 0b0010, 0b0010, 0b0111],
                    '2' => [0b0110, 0b1001, 0b0001, 0b0010, 0b0100, 0b1000, 0b1111],
                    '3' => [0b1110, 0b0001, 0b0001, 0b0110, 0b0001, 0b0001, 0b1110],
                    '4' => [0b1001, 0b1001, 0b1001, 0b1111, 0b0001, 0b0001, 0b0001],
                    '5' => [0b1111, 0b1000, 0b1110, 0b0001, 0b0001, 0b1001, 0b0110],
                    _ => [0b1111, 0b1001, 0b1001, 0b1111, 0b1001, 0b1001, 0b1111],
                };
                for (row, bits) in glyph.into_iter().enumerate() {
                    for col in 0..4 {
                        if (bits >> (3 - col)) & 1 != 0 {
                            self.fill_rect(
                                cursor + col * px,
                                y0 + row * px,
                                cursor + (col + 1) * px,
                                y0 + (row + 1) * px,
                                c,
                            );
                        }
                    }
                }
                cursor += 5 * px;
            }
        }
    }

    fn covers(outer: Rect, x0: f64, y0: f64, x1: f64, y1: f64) -> bool {
        outer.x <= x0
            && outer.y <= y0
            && outer.x + outer.width >= x1
            && outer.y + outer.height >= y1
    }

    fn build_standard_single(
        scale: usize,
        square_avatar: bool,
        clock_color: Rgb,
        bg: Rgb,
    ) -> Canvas {
        let mut c = Canvas::new(720 * scale, 220 * scale, bg);
        let av = Rgb {
            r: 225,
            g: 215,
            b: 198,
        };
        if square_avatar {
            c.fill_rect(23 * scale, 13 * scale, 89 * scale, 79 * scale, av);
        } else {
            c.fill_circle(56 * scale as i32, 46 * scale as i32, 33 * scale as i32, av);
        }
        // Username + blurple APP badge on the first line.
        let name = Rgb {
            r: 232,
            g: 235,
            b: 240,
        };
        for i in 0..6 {
            let x = (112 + i * 20) * scale;
            c.fill_rect(x, 20 * scale, x + 14 * scale, 44 * scale, name);
        }
        let blurple = Rgb {
            r: 88,
            g: 101,
            b: 242,
        };
        c.fill_rect(242 * scale, 22 * scale, 314 * scale, 42 * scale, blurple);
        c.fill_rect(
            254 * scale,
            27 * scale,
            302 * scale,
            37 * scale,
            Rgb {
                r: 255,
                g: 255,
                b: 255,
            },
        );
        c.draw_clock(330 * scale, 26 * scale, 2 * scale, "14:25", clock_color);
        // Body lines below vertical gap (y = 44..51).
        let body = Rgb {
            r: 219,
            g: 222,
            b: 225,
        };
        c.fill_rect(112 * scale, 51 * scale, 520 * scale, 69 * scale, body);
        c.fill_rect(112 * scale, 80 * scale, 460 * scale, 98 * scale, body);
        c
    }

    #[test]
    fn single_zoomed_highlighted_discord_message() {
        let bg = Rgb {
            r: 44,
            g: 38,
            b: 27,
        };
        let mut c = Canvas::new(2340, 858, bg);
        // Left gold mention bar.
        c.fill_rect(
            0,
            0,
            12,
            858,
            Rgb {
                r: 228,
                g: 178,
                b: 64,
            },
        );
        // Bright circular avatar (x 75..323, y 14..262).
        c.fill_circle(
            199,
            138,
            124,
            Rgb {
                r: 242,
                g: 238,
                b: 226,
            },
        );
        c.fill_circle(
            199,
            138,
            72,
            Rgb {
                r: 95,
                g: 132,
                b: 196,
            },
        );
        // First line: gradient nickname + emoji + role badge (x 400..1598, y 24..138).
        for x in 400..1240 {
            let t = (x - 400) as f32 / 840.0;
            let col = Rgb {
                r: (240.0 - 110.0 * t) as u8,
                g: (120.0 + 100.0 * t) as u8,
                b: (185.0 + 55.0 * t) as u8,
            };
            if (x - 400) % 72 < 54 {
                c.fill_rect(x, 34, x + 1, 128, col);
            }
        }
        c.fill_circle(
            1317,
            81,
            57,
            Rgb {
                r: 248,
                g: 206,
                b: 84,
            },
        );
        c.fill_rect(
            1396,
            38,
            1598,
            124,
            Rgb {
                r: 88,
                g: 101,
                b: 242,
            },
        );
        // Single grey HH:MM (x 1651..1819, y 61..117).
        c.draw_clock(
            1651,
            61,
            8,
            "15:04",
            Rgb {
                r: 148,
                g: 155,
                b: 164,
            },
        );
        // Second line starting at y 149 (emoji) + subsequent body lines and buttons.
        c.fill_rect(
            400,
            149,
            900,
            277,
            Rgb {
                r: 235,
                g: 198,
                b: 88,
            },
        );
        c.fill_rect(
            400,
            320,
            1580,
            396,
            Rgb {
                r: 220,
                g: 222,
                b: 226,
            },
        );
        c.fill_rect(
            400,
            470,
            760,
            550,
            Rgb {
                r: 78,
                g: 80,
                b: 88,
            },
        );

        let view = c.view();
        assert!(clocks(&view).is_empty());
        let found = regions(&view).expect("zoomed single Discord message should be detected");
        assert_eq!(found.len(), 2);
        let avatar = found.iter().find(|r| r.avatar).unwrap().bounds;
        let header = found.iter().find(|r| !r.avatar).unwrap().bounds;

        assert!(covers(avatar, 75.0, 14.0, 323.0, 262.0));
        assert!(avatar.x + avatar.width < header.x);
        assert!(covers(header, 400.0, 24.0, 1598.0, 138.0));
        // Timestamp and message body remain completely uncovered.
        assert!(header.x + header.width < 1651.0);
        assert!(header.y + header.height < 149.0);
    }

    #[test]
    fn single_dark_message_with_app_badge_scales() {
        let bg = Rgb {
            r: 49,
            g: 51,
            b: 56,
        };
        let clk = Rgb {
            r: 148,
            g: 155,
            b: 164,
        };
        for scale in [1usize, 2] {
            let c = build_standard_single(scale, false, clk, bg);
            let found = regions(&c.view()).expect("dark single message with APP badge");
            assert_eq!(found.len(), 2);
            let avatar = found.iter().find(|r| r.avatar).unwrap().bounds;
            let header = found.iter().find(|r| !r.avatar).unwrap().bounds;
            let s = scale as f64;
            assert!(covers(avatar, 23.0 * s, 13.0 * s, 89.0 * s, 79.0 * s));
            assert!(avatar.x + avatar.width < header.x);
            assert!(covers(header, 112.0 * s, 20.0 * s, 314.0 * s, 44.0 * s));
            assert!(header.x + header.width < 330.0 * s);
            assert!(header.y + header.height < 51.0 * s);
        }
    }

    #[test]
    fn single_message_rejects_non_discord_layouts() {
        let bg = Rgb {
            r: 49,
            g: 51,
            b: 56,
        };
        let clk = Rgb {
            r: 148,
            g: 155,
            b: 164,
        };

        // Square thumbnail/icon instead of circular avatar.
        let square = build_standard_single(1, true, clk, bg);
        assert!(regions(&square.view()).is_none());

        // Light webpage background.
        let light = build_standard_single(
            1,
            false,
            clk,
            Rgb {
                r: 242,
                g: 244,
                b: 247,
            },
        );
        assert!(regions(&light.view()).is_none());

        // Bright white text clock instead of muted grey Discord timestamp.
        let white_clk = build_standard_single(
            1,
            false,
            Rgb {
                r: 242,
                g: 244,
                b: 246,
            },
            bg,
        );
        assert!(regions(&white_clk.view()).is_none());

        // No vertical gap between header and body (solid banner/photo block).
        let mut no_gap = build_standard_single(1, false, clk, bg);
        no_gap.fill_rect(
            112,
            40,
            310,
            55,
            Rgb {
                r: 190,
                g: 195,
                b: 205,
            },
        );
        assert!(regions(&no_gap.view()).is_none());

        // Misaligned body column (not left-aligned under sender header).
        let mut misaligned = build_standard_single(1, false, clk, bg);
        misaligned.fill_rect(112, 51, 520, 98, bg);
        misaligned.fill_rect(
            260,
            51,
            520,
            69,
            Rgb {
                r: 219,
                g: 222,
                b: 225,
            },
        );
        assert!(regions(&misaligned.view()).is_none());
    }
}
