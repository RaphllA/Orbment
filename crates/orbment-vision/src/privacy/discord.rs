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

// Validate the two dots in a narrow separator against the four adjacent digits.
// Working in units of the measured glyph height handles both DPI and app zoom.
fn clocks(im: &ImageView<'_>) -> Vec<Clock> {
    let (w, h) = (im.width, im.height);
    let ink: Vec<u8> = im
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| {
            u8::from(clock_ink(Rgb {
                r: p[2],
                g: p[1],
                b: p[0],
            }))
        })
        .collect();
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
        let y0 = end.saturating_sub(digit + digit / 5 + 1);
        let y1 = (end + 2).min(h);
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
                if delta - from < (digit / 6).max(1) || delta - from > digit {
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
                if (hi * 3 < digit * 2 && !(digit <= 13 && k == 1 && hi >= 3))
                    || hi > digit + digit / 4 + 1
                {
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
        if found
            .last()
            .is_none_or(|last: &Clock| last.y.abs_diff(end) > height / 2)
        {
            found.push(Clock {
                x: first,
                y: end,
                h: height,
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

pub(super) fn regions(im: &ImageView<'_>) -> Option<Vec<PrivacyRegion>> {
    if im.width < 160 || im.height < 90 {
        return None;
    }
    let times = clocks(im);
    if times.len() < 2 {
        return None;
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
    let mut chat = best?;
    let has_reply = chat.marks.len() > 2 * hits;
    if !has_reply && hits < 3 {
        return None;
    }
    chat.fill_missing_replies();
    chat.panels(&edges);
    chat.mentions();
    Some(chat.marks)
}
