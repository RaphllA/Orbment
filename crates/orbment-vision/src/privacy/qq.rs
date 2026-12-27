//! Light QQ desktop. Identify the two sidebar dividers, search field and
//! conversation header before interpreting either column as private content.
use super::{ImageView, PrivacyRegion, Rgb};
use crate::Rect;

struct Window {
    rail: usize,
    chat: usize,
    top: usize,
    messages: usize,
    input: usize,
    scale: f64,
    list_bg: Rgb,
    chat_bg: Rgb,
}

struct QqScan {
    regions: Vec<PrivacyRegion>,
    sidebar_previews: usize,
    has_title: bool,
    chat_avatars: usize,
    uncertain: bool,
}

fn light(c: Rgb) -> bool {
    c.r > 213 && c.saturation() <= 8
}

fn locate(im: &ImageView<'_>) -> Option<Window> {
    let (w, h) = (im.width, im.height);
    if w < 540 || h < 350 {
        return None;
    }
    // Find thin neutral rules that run down most of the window. Exclude
    // dividers inside the image or a single message.
    let rule = |x: usize, y: usize| {
        let a = im.pixel(x, y);
        let b = im.pixel(x - 1, y);
        light(a) && light(b) && (4..=27).contains(&(i16::from(b.r) - i16::from(a.r)))
    };
    let vertical =
        |x: &usize| rule(*x, h / 2) && (2..16).filter(|i| rule(*x, h * i / 16)).count() >= 11;
    let rail = (24..w / 4).find(vertical)?;
    let chat = (rail + 100..w * 2 / 3).find(vertical)?;
    let top = (0..h / 3).find(|&y| rule(rail, y) && rule(chat, y))?;
    let across = |y: usize| {
        y >= 2
            && (1..12)
                .filter(|&i| {
                    let x = chat + (w - chat) * i / 12;
                    let a = im.pixel(x, y);
                    let b = im.pixel(x, y - 2);
                    a.r > 210
                        && a.saturation() < 18
                        && light(b)
                        && b.r.saturating_sub(a.r.min(a.g).min(a.b)) >= 4
                })
                .count()
                >= 9
    };
    let line = (top + 30..h / 2).find(|&y| across(y))?;
    let scale = (line - top) as f64 / 58.;
    let units = |v: usize| v as f64 / scale;
    if !(0.65..=5.).contains(&scale)
        || !(48.0..=82.).contains(&units(rail))
        || !(172.0..=580.).contains(&units(chat - rail))
        || units(w - chat) < 190.
    {
        return None;
    }
    let search = im.pixel(rail + (chat - rail) / 2, (top + line) / 2);
    let base = im.pixel(rail + (chat - rail) / 2, top + (line - top) / 9);
    if !light(search) || !light(base) || !(4..=26).contains(&base.r.saturating_sub(search.r)) {
        return None;
    }
    let messages = line + scale.ceil() as usize;
    if messages >= h {
        return None;
    }
    let input = ((messages + (40. * scale) as usize).min(h)..h)
        .rev()
        .find(|&y| across(y))
        .unwrap_or(h);

    let (list_bg, list_cov) = im.dominant_color(
        (rail + 4).min(chat),
        messages,
        chat.saturating_sub(4).max(rail + 1).min(w),
        h,
        4,
    );
    let (chat_bg, chat_cov) = im.dominant_color(
        (chat + 6).min(w),
        messages,
        w.saturating_sub(6).max(chat + 1).min(w),
        input,
        6,
    );
    // Keep QQ light distinct from WeChat light, where the chat pane is lighter
    // than the cooler gray session column.
    if !light(list_bg)
        || !light(chat_bg)
        || list_cov < 0.20
        || chat_cov < 0.20
        || chat_bg.r > list_bg.r.saturating_add(4)
    {
        return None;
    }

    Some(Window {
        rail,
        chat,
        top,
        messages,
        input,
        scale,
        list_bg,
        chat_bg,
    })
}

// Collect occupied bands, including the visible ends of clipped list rows.
fn bands(
    start: usize,
    end: usize,
    gap: usize,
    occupied: impl Fn(usize) -> bool,
) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for p in start..end {
        if !occupied(p) {
            continue;
        }
        if let Some(last) = out.last_mut()
            && p - last.1 <= gap
        {
            last.1 = p + 1;
        } else {
            out.push((p, p + 1));
        }
    }
    out
}

fn measure_box(
    im: &ImageView<'_>,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
    bg: Rgb,
    thresh: i32,
) -> Option<(usize, usize, usize, usize, usize)> {
    let mut min_x = usize::MAX;
    let mut max_x = 0usize;
    let mut min_y = usize::MAX;
    let mut max_y = 0usize;
    let mut ink = 0usize;
    for y in y0..y1 {
        for x in x0..x1 {
            if im.pixel(x, y).diff(bg) > thresh {
                min_x = min_x.min(x);
                max_x = max_x.max(x + 1);
                min_y = min_y.min(y);
                max_y = max_y.max(y + 1);
                ink += 1;
            }
        }
    }
    (ink > 0 && max_x > min_x && max_y > min_y).then_some((min_x, min_y, max_x, max_y, ink))
}

fn is_white_bubble(c: Rgb, chat_bg: Rgb) -> bool {
    chat_bg.r <= 248 && c.r >= 251 && c.g >= 251 && c.b >= 251
}

fn is_blue_bubble(c: Rgb) -> bool {
    c.b >= 175 && i32::from(c.b) - i32::from(c.r) >= 55 && c.r <= 125
}

fn has_header_gap_below(
    im: &ImageView<'_>,
    win: &Window,
    start: usize,
    right: usize,
    avatar_top: usize,
) -> bool {
    let u = |v: f64| (v * win.scale).round().max(0.) as usize;
    if avatar_top + u(26.) >= win.input {
        return true;
    }
    let gap_y0 = (avatar_top + u(17.)).min(win.input);
    let gap_y1 = (avatar_top + u(27.)).min(win.input);
    (gap_y0..gap_y1).any(|y| {
        let mut total = 0usize;
        let mut non_bg = 0usize;
        for x in (start..right).step_by(2) {
            total += 1;
            if im.pixel(x, y).diff(win.chat_bg) > 22 {
                non_bg += 1;
            }
        }
        total > 0 && non_bg * 20 <= total * 3
    })
}

fn has_header_tone(
    im: &ImageView<'_>,
    win: &Window,
    start: usize,
    right: usize,
    t: usize,
    end: usize,
) -> bool {
    let mut muted_or_chip = 0usize;
    let mut very_dark = 0usize;
    for y in t..end {
        for x in start..right {
            let c = im.pixel(x, y);
            if c.diff(win.chat_bg) < 24 || is_white_bubble(c, win.chat_bg) {
                continue;
            }
            if c.r < 75 && c.g < 75 && c.b < 75 {
                very_dark += 1;
            } else if ((88..=232).contains(&c.r) && c.saturation() <= 26)
                || (c.saturation() > 16 && c.diff(win.chat_bg) >= 32)
            {
                muted_or_chip += 1;
            }
        }
    }
    muted_or_chip >= 4 && muted_or_chip >= very_dark
}

fn collect(im: &ImageView<'_>, win: &Window) -> QqScan {
    let u = |v: f64| (v * win.scale).round().max(0.) as usize;
    let mut regions = Vec::new();
    let mut has_title = false;
    let mut chat_avatars = 0usize;
    let mut uncertain = false;

    let mut add = |l: usize, t: usize, r: usize, b: usize, avatar: bool| {
        let l = l.min(im.width);
        let r = r.min(im.width);
        let t = t.min(im.height);
        let b = b.min(im.height);
        if r > l && b > t {
            regions.push(PrivacyRegion {
                avatar,
                bounds: Rect {
                    x: l as f64,
                    y: t as f64,
                    width: (r - l) as f64,
                    height: (b - t) as f64,
                },
            });
        }
    };

    let occupied = |y: usize, l: usize, r: usize, bg: Rgb, thresh: i32| {
        let min_hits = u(1.5).max(1);
        (l..r)
            .filter(|&x| im.pixel(x, y).diff(bg) > thresh)
            .nth(min_hits)
            .is_some()
    };

    // 1. Account avatar, name and signature in the title bar and optional rail avatar.
    if (u(31.)..=u(59.)).contains(&win.top) {
        add(win.rail + u(10.), 0, win.rail + u(45.), win.top, true);
        add(win.rail + u(44.), 0, win.chat, win.top, false);
    }
    if win.rail >= u(36.) && win.messages > win.top + u(24.) {
        let (rail_bg, _) = im.dominant_color(
            2.min(win.rail),
            win.messages,
            win.rail.saturating_sub(2).max(3).min(im.width),
            im.height,
            3,
        );
        let rx0 = u(4.).min(win.rail);
        let rx1 = win.rail.saturating_sub(u(4.)).max(rx0);
        let ry0 = (win.top + u(4.)).min(win.messages);
        let ry1 = win.messages.saturating_sub(u(2.)).max(ry0);
        if let Some((ax0, ay0, ax1, ay1, ink)) = measure_box(im, rx0, rx1, ry0, ry1, rail_bg, 32) {
            let bw = ax1 - ax0;
            let bh = ay1 - ay0;
            let blue_button = (ay0..ay1)
                .step_by(2)
                .flat_map(|y| (ax0..ax1).step_by(2).map(move |x| im.pixel(x, y)))
                .filter(|c| c.r < 12 && c.g > 130 && c.b > 244)
                .count()
                * 4
                > bw * bh / 3;
            if !blue_button
                && (u(20.)..=u(48.)).contains(&bw)
                && (u(20.)..=u(48.)).contains(&bh)
                && ink * 10 >= bw * bh * 3
            {
                add(
                    ax0.saturating_sub(u(2.)),
                    ay0.saturating_sub(u(2.)),
                    (ax1 + u(2.)).min(win.rail),
                    (ay1 + u(2.)).min(win.messages),
                    true,
                );
            }
        }
    }

    // 2. Group / conversation title in the right header, clear of call/settings buttons.
    let hdr_bg = {
        let c = im.pixel(
            (win.chat + u(4.)).min(im.width - 1),
            (win.top + u(4.)).min(im.height - 1),
        );
        if light(c) { c } else { win.chat_bg }
    };
    let hy0 = (win.top + u(10.)).min(win.messages);
    let hy1 = win.messages.saturating_sub(u(8.)).max(hy0);
    let hx0 = (win.chat + u(9.)).min(im.width);
    let hx1 = im.width.saturating_sub(u(18.)).max(hx0);
    let heading = bands(hx0, hx1, u(18.), |x| {
        (hy0..hy1).any(|y| im.pixel(x, y).diff(hdr_bg) > 38)
    });
    if let Some(&(l, mut r)) = heading.first()
        && l < win.chat + u(50.)
    {
        let tool_guard = im.width.saturating_sub(u(145.));
        for &(nl, nr) in heading.iter().skip(1) {
            if nl <= r + u(26.) && nr < tool_guard {
                r = nr;
            } else {
                break;
            }
        }
        add(
            l.saturating_sub(u(4.)).max(win.chat + 1),
            win.top + u(10.),
            (r + u(4.)).min(im.width),
            win.messages.saturating_sub(u(8.)),
            false,
        );
        has_title = true;
    }

    // 3. Mask the entire left preview list, including selected rows and clipped rows.
    let av_l_lane = (win.rail + u(7.)).min(win.chat);
    let boundary = (win.rail + u(66.)).min(win.chat.saturating_sub(u(8.)).max(av_l_lane));
    let txt_r_lane = win.chat.saturating_sub(u(5.)).max(boundary);
    let row_state = |y: usize| -> (Rgb, bool) {
        let a = im.pixel((win.rail + u(4.)).min(im.width - 1), y);
        let b = im.pixel(boundary.saturating_sub(u(2.)).min(im.width - 1), y);
        let c = im.pixel(win.chat.saturating_sub(u(4.)).min(im.width - 1), y);
        if b.diff(win.list_bg) > 18 && (b.diff(c) <= 20 || b.diff(a) <= 20) {
            (b, true)
        } else if a.diff(win.list_bg) > 18 && a.diff(c) <= 20 {
            (a, true)
        } else {
            (a, false)
        }
    };
    let mut sidebar_av_rows = 0usize;
    let mut sidebar_txt_rows = 0usize;
    for (l, r, avatar) in [(av_l_lane, boundary, true), (boundary, txt_r_lane, false)] {
        if r <= l {
            continue;
        }
        for (a, b) in bands(win.messages, im.height, u(15.), |y| {
            let (bg, highlighted) = row_state(y);
            highlighted || occupied(y, l, r, bg, 32)
        }) {
            if b - a >= u(10.) {
                if avatar {
                    sidebar_av_rows += 1;
                } else {
                    sidebar_txt_rows += 1;
                }
            }
            add(
                l,
                a.saturating_sub(u(4.)).max(win.messages),
                r,
                (b + u(4.)).min(im.height),
                avatar,
            );
        }
    }
    let sidebar_previews = sidebar_av_rows.min(sidebar_txt_rows);

    // 4. Left-side chat portraits plus optional rank chips (pale or colored) and
    // light-gray nicknames, while preserving white bubbles, prose, and images.
    let lane_l = (win.chat + u(16.)).min(im.width);
    let lane_r = (win.chat + u(62.)).min(im.width);
    if lane_r > lane_l {
        for (a, b) in bands(win.messages, win.input, u(3.), |y| {
            occupied(y, lane_l, lane_r, win.chat_bg, 34)
        }) {
            let Some((av_l, _, av_r, _, ink)) = measure_box(
                im,
                (win.chat + u(14.)).min(lane_r),
                lane_r,
                a,
                b,
                win.chat_bg,
                34,
            ) else {
                continue;
            };
            let h_av = b - a;
            let w_av = av_r - av_l;
            let top_clipped = a <= win.messages + u(3.);
            let bot_clipped = b >= win.input.saturating_sub(u(3.));

            let g0 = (win.chat + u(4.)).min(im.width);
            let g1 = (win.chat + u(12.)).min(av_l).max(g0);
            let gutter_clean = if g1 > g0 {
                let mut total = 0usize;
                let mut clean = 0usize;
                for y in (a..b).step_by(2) {
                    for x in (g0..g1).step_by(2) {
                        total += 1;
                        if im.pixel(x, y).diff(win.chat_bg) <= 28 {
                            clean += 1;
                        }
                    }
                }
                clean * 4 >= total * 3
            } else {
                true
            };

            let area = (w_av * h_av).max(1);
            let valid_full = (u(22.)..=u(52.)).contains(&h_av)
                && (u(22.)..=u(48.)).contains(&w_av)
                && w_av * 10 >= h_av * 6
                && h_av * 10 >= w_av * 6
                && ink * 4 >= area;
            let valid_clipped = (top_clipped || bot_clipped)
                && (u(7.)..=u(52.)).contains(&h_av)
                && (u(20.)..=u(48.)).contains(&w_av)
                && ink * 4 >= area;

            if !gutter_clean || !(valid_full || valid_clipped) {
                if h_av >= u(12.) && w_av >= u(14.) {
                    uncertain = true;
                }
                continue;
            }

            chat_avatars += 1;
            add(
                av_l.saturating_sub(u(3.)).max(win.chat + u(12.)),
                a.saturating_sub(u(3.)).max(win.messages),
                (av_r + u(3.)).min(win.chat + u(65.)),
                (b + u(3.)).min(win.input),
                true,
            );

            if top_clipped && h_av < u(26.) {
                continue;
            }

            let l = (av_r + u(5.)).max(win.chat + u(64.));
            let max_r = (win.chat + u(460.)).min(im.width.saturating_sub(u(40.)));
            let t = a.saturating_sub(u(3.)).max(win.messages);
            let end = (a + u(22.)).min(win.input);
            if l + u(8.) >= max_r || end <= t + u(4.) {
                continue;
            }

            // Skip DM white bubbles starting at the avatar top.
            let probe_r = (l + u(80.)).min(max_r);
            let mut probe_total = 0usize;
            let mut probe_white = 0usize;
            for y in ((t + u(3.)).min(end)..end).step_by(2) {
                for x in (l..probe_r).step_by(2) {
                    probe_total += 1;
                    if is_white_bubble(im.pixel(x, y), win.chat_bg) {
                        probe_white += 1;
                    }
                }
            }
            if probe_total > 0 && probe_white * 100 >= probe_total * 35 {
                continue;
            }

            let min_col_px = if win.scale >= 1.25 { 2 } else { 1 };
            let labels = bands(l, max_r, u(20.), |x| {
                (t..end)
                    .filter(|&y| {
                        let c = im.pixel(x, y);
                        c.diff(win.chat_bg) >= 24 && !is_white_bubble(c, win.chat_bg)
                    })
                    .take(min_col_px)
                    .count()
                    >= min_col_px
            });
            let Some(&(start, right)) = labels.first() else {
                continue;
            };
            if start > l + u(24.) || right - start < u(5.) {
                continue;
            }
            if right + u(2.) >= max_r {
                uncertain = true;
                continue;
            }
            if !has_header_gap_below(im, win, start, right, a)
                || !has_header_tone(im, win, start, right, t, end)
            {
                continue;
            }

            add(
                start.saturating_sub(u(3.)).max(l.saturating_sub(u(2.))),
                t,
                (right + u(5.)).min(im.width),
                end,
                false,
            );
        }
    }

    // 5. Right-side self portraits and optional right-aligned group header.
    let rlane_l = im
        .width
        .saturating_sub(u(68.))
        .max(win.chat + u(120.))
        .min(im.width);
    let rlane_r = im.width.saturating_sub(u(14.)).max(rlane_l);
    if rlane_r > rlane_l + u(22.) {
        for (a, b) in bands(win.messages, win.input, u(3.), |y| {
            occupied(y, rlane_l, rlane_r, win.chat_bg, 34)
        }) {
            let Some((av_l, _, av_r, _, ink)) =
                measure_box(im, rlane_l, rlane_r, a, b, win.chat_bg, 34)
            else {
                continue;
            };
            let h_av = b - a;
            let w_av = av_r - av_l;
            let top_clipped = a <= win.messages + u(3.);
            let bot_clipped = b >= win.input.saturating_sub(u(3.));

            let lg0 = av_l.saturating_sub(u(8.)).max(win.chat);
            let lg1 = av_l.saturating_sub(u(2.)).max(lg0);
            let left_clear = av_l > rlane_l + 1
                && (lg1 <= lg0 || {
                    let mut total = 0usize;
                    let mut clean = 0usize;
                    for y in (a..b).step_by(2) {
                        for x in (lg0..lg1).step_by(2) {
                            total += 1;
                            if im.pixel(x, y).diff(win.chat_bg) <= 28 {
                                clean += 1;
                            }
                        }
                    }
                    clean * 2 >= total
                });
            let area = (w_av * h_av).max(1);
            let valid_full = (u(22.)..=u(52.)).contains(&h_av)
                && (u(22.)..=u(48.)).contains(&w_av)
                && w_av * 10 >= h_av * 6
                && h_av * 10 >= w_av * 6
                && ink * 4 >= area;
            let valid_clipped = (top_clipped || bot_clipped)
                && (u(7.)..=u(52.)).contains(&h_av)
                && (u(20.)..=u(48.)).contains(&w_av)
                && ink * 4 >= area;

            if !(left_clear && (valid_full || valid_clipped)) {
                continue;
            }
            chat_avatars += 1;
            add(
                av_l.saturating_sub(u(3.)).max(win.chat),
                a.saturating_sub(u(3.)).max(win.messages),
                (av_r + u(3.)).min(im.width),
                (b + u(3.)).min(win.input),
                true,
            );

            if top_clipped && h_av < u(26.) {
                continue;
            }

            let r_end = av_l.saturating_sub(u(5.)).max(win.chat);
            let min_l = r_end.saturating_sub(u(400.)).max(win.chat + u(80.));
            let t = a.saturating_sub(u(3.)).max(win.messages);
            let end = (a + u(22.)).min(win.input);
            if r_end <= min_l + u(8.) || end <= t + u(4.) {
                continue;
            }
            let probe_l = r_end.saturating_sub(u(80.)).max(min_l);
            let mut probe_total = 0usize;
            let mut probe_bubble = 0usize;
            for y in ((t + u(3.)).min(end)..end).step_by(2) {
                for x in (probe_l..r_end).step_by(2) {
                    probe_total += 1;
                    let c = im.pixel(x, y);
                    if is_white_bubble(c, win.chat_bg) || is_blue_bubble(c) {
                        probe_bubble += 1;
                    }
                }
            }
            if probe_total > 0 && probe_bubble * 100 >= probe_total * 35 {
                continue;
            }

            let min_col_px = if win.scale >= 1.25 { 2 } else { 1 };
            let labels = bands(min_l, r_end, u(20.), |x| {
                (t..end)
                    .filter(|&y| {
                        let c = im.pixel(x, y);
                        c.diff(win.chat_bg) >= 24
                            && !is_white_bubble(c, win.chat_bg)
                            && !is_blue_bubble(c)
                    })
                    .take(min_col_px)
                    .count()
                    >= min_col_px
            });
            let Some(&(start, right)) = labels.last() else {
                continue;
            };
            if right + u(24.) < r_end || right - start < u(5.) || start <= min_l + u(2.) {
                continue;
            }
            if !has_header_gap_below(im, win, start, right, a)
                || !has_header_tone(im, win, start, right, t, end)
            {
                continue;
            }
            add(
                start.saturating_sub(u(5.)).max(win.chat),
                t,
                (right + u(3.)).min(av_l),
                end,
                false,
            );
        }
    }

    QqScan {
        regions,
        sidebar_previews,
        has_title,
        chat_avatars,
        uncertain,
    }
}

fn has_blue_text_strokes(
    im: &ImageView<'_>,
    scale: f64,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
    masked: &[PrivacyRegion],
) -> bool {
    if x1 <= x0 || y1 <= y0 {
        return false;
    }
    let u = |v: f64| (v * scale).round().max(1.) as usize;
    let step = (scale.round() as usize).clamp(1, 2);
    let max_stroke_h = (22.0 * scale).ceil() as usize;
    let is_blue_text = |c: Rgb| c.b >= 150 && i32::from(c.b) - i32::from(c.r) >= 48 && c.r <= 135;
    let is_light_neutral = |c: Rgb| c.r >= 232 && c.saturation() <= 12;
    let covered = |x: usize, y: usize| {
        let px = x as f64;
        let py = y as f64;
        masked.iter().any(|r| {
            px >= r.bounds.x
                && px < r.bounds.x + r.bounds.width
                && py >= r.bounds.y
                && py < r.bounds.y + r.bounds.height
        })
    };

    for y in (y0..y1).step_by(step * 2) {
        let mut cluster_start = 0usize;
        let mut cluster_end = 0usize;
        let mut cluster_hits = 0usize;
        for x in (x0..x1).step_by(step) {
            if !is_blue_text(im.pixel(x, y)) || covered(x, y) {
                continue;
            }
            // The outgoing bubble itself is blue. Ignore a continuous fill,
            // but keep narrow blue glyphs on an incoming white bubble.
            let r = u(3.);
            if x >= r
                && x + r < im.width
                && (x - r..=x + r).all(|col| is_blue_text(im.pixel(col, y)))
            {
                continue;
            }
            let mut top = y;
            while top > y0 && y - top < max_stroke_h && !is_light_neutral(im.pixel(x, top)) {
                top -= 1;
            }
            let mut bot = y;
            while bot + 1 < y1 && bot - y < max_stroke_h && !is_light_neutral(im.pixel(x, bot)) {
                bot += 1;
            }
            if bot - top > max_stroke_h
                || !is_light_neutral(im.pixel(x, top))
                || !is_light_neutral(im.pixel(x, bot))
            {
                continue;
            }
            if cluster_hits == 0 || x > cluster_end + u(14.) {
                cluster_start = x;
                cluster_hits = 1;
            } else {
                cluster_hits += 1;
            }
            cluster_end = x;
            if cluster_hits >= 4 && cluster_end - cluster_start >= u(10.) {
                return true;
            }
        }
    }
    false
}

// A nested pale-gray reply card inside a white QQ bubble carries the quoted
// sender name and should fall back to OCR in smart mode.
fn has_nested_quote_box(im: &ImageView<'_>, win: &Window) -> bool {
    let u = |v: f64| (v * win.scale).round().max(1.) as usize;
    let x0 = (win.chat + u(66.)).min(im.width);
    let x1 = im.width.saturating_sub(u(66.)).max(x0);
    let y0 = (win.messages + u(8.)).min(win.input);
    let y1 = win.input.saturating_sub(u(8.)).max(y0);
    if x1 <= x0 + u(60.) || y1 <= y0 + u(24.) {
        return false;
    }
    let is_pure_white = |c: Rgb| c.r >= 252 && c.g >= 252 && c.b >= 252;
    let is_quote_fill = |c: Rgb| (230..=245).contains(&c.r) && c.saturation() <= 10;
    let step_y = u(4.);
    let min_w = u(55.);
    let pad = u(5.);

    let mut y = y0;
    while y < y1 {
        let mut x = x0;
        while x < x1 {
            if !is_quote_fill(im.pixel(x, y)) {
                x += 2;
                continue;
            }
            let start = x;
            while x < x1 && is_quote_fill(im.pixel(x, y)) {
                x += 1;
            }
            if x - start < min_w {
                continue;
            }
            let left_ok = start >= x0 + pad && is_pure_white(im.pixel(start - pad, y));
            let right_ok = x + pad < x1 && is_pure_white(im.pixel(x + pad, y));
            if !left_ok || !right_ok {
                continue;
            }
            let mid_x = (start + x) / 2;
            let mut top = y;
            while top > y0 && y - top < u(75.) && !is_pure_white(im.pixel(mid_x, top)) {
                top -= 1;
            }
            let mut bot = y;
            while bot + 1 < y1 && bot - y < u(75.) && !is_pure_white(im.pixel(mid_x, bot)) {
                bot += 1;
            }
            if is_pure_white(im.pixel(mid_x, top))
                && is_pure_white(im.pixel(mid_x, bot))
                && (u(16.)..=u(75.)).contains(&(bot - top))
            {
                return true;
            }
        }
        y += step_y;
    }
    false
}

fn has_ocr_trigger(im: &ImageView<'_>, win: &Window, masked: &[PrivacyRegion]) -> bool {
    let u = |v: f64| (v * win.scale).round().max(1.) as usize;
    // A floating white unread badge sits in the top right. Its blue chevron
    // and count aren't mentions. Require both the inset white surface and its
    // boundary against the chat background before excluding that small area.
    let white = |x: usize, y: usize| {
        let c = im.pixel(
            im.width.saturating_sub(u(x as f64)),
            (win.messages + u(y as f64)).min(win.input - 1),
        );
        c.r >= 252 && c.g >= 252 && c.b >= 252
    };
    let unread = win.input > win.messages + u(54.)
        && [27, 52, 81, 108]
            .iter()
            .all(|&x| white(x, 20) && white(x, 42))
        && !white(65, 8)
        && !white(65, 53);
    let mut visible = Vec::new();
    let masks = if unread {
        visible.extend_from_slice(masked);
        visible.push(PrivacyRegion {
            avatar: false,
            bounds: Rect {
                x: im.width.saturating_sub(u(151.)) as f64,
                y: (win.messages + u(14.)) as f64,
                width: u(150.) as f64,
                height: u(35.) as f64,
            },
        });
        &visible[..]
    } else {
        masked
    };
    // Check the rest of the conversation for mentions and links.
    if has_blue_text_strokes(
        im,
        win.scale,
        (win.chat + u(64.)).min(im.width),
        (win.messages + u(4.)).min(win.input),
        im.width.saturating_sub(u(64.)),
        win.input.saturating_sub(u(4.)),
        masks,
    ) {
        return true;
    }
    // Suspected blue @mention inside the composer draft.
    if win.input + u(44.) < im.height
        && has_blue_text_strokes(
            im,
            win.scale,
            (win.chat + u(10.)).min(im.width),
            win.input + u(34.),
            im.width.saturating_sub(u(14.)),
            im.height.saturating_sub(u(34.)),
            masked,
        )
    {
        return true;
    }

    has_nested_quote_box(im, win)
}

pub(super) fn enhance(im: &ImageView<'_>, out: &mut Vec<PrivacyRegion>) {
    let Some(win) = locate(im) else {
        return;
    };
    let u = |v: f64| (v * win.scale).round().max(0.) as usize;
    // The square add button next to search can look like an account glyph.
    // Exclude only detections fully inside that control, never a search term.
    out.retain(|mark| {
        let b = mark.bounds;
        !(b.x >= win.chat.saturating_sub(u(46.)) as f64
            && b.x + b.width <= win.chat as f64
            && b.y >= win.top as f64
            && b.y + b.height <= win.messages as f64)
    });
    let scan = collect(im, &win);
    out.extend(scan.regions);
}

pub(super) fn regions(im: &ImageView<'_>) -> Option<Vec<PrivacyRegion>> {
    let win = locate(im)?;
    if win.input >= im.height {
        return None;
    }
    let composer_h = (im.height - win.input) as f64 / win.scale;
    if !(65.0..=460.0).contains(&composer_h) {
        return None;
    }
    let scan = collect(im, &win);
    if scan.uncertain || scan.sidebar_previews == 0 || !scan.has_title || scan.chat_avatars == 0 {
        return None;
    }
    if has_ocr_trigger(im, &win, &scan.regions) {
        return None;
    }
    let finalized = super::finalize_regions(scan.regions, im.width as f64, im.height as f64);
    (!finalized.is_empty()).then_some(finalized)
}
