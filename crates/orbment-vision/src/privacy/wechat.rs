//! Light WeChat desktop layout detection and fast masking.
//! Verify the three-pane chrome, header/composer dividers and sender geometry
//! using scalable proportions before masking without OCR.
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

struct WeChatScan {
    regions: Vec<PrivacyRegion>,
    has_self_avatar: bool,
    has_title: bool,
    sidebar_previews: usize,
    chat_avatars: usize,
    uncertain: bool,
}

fn locate(im: &ImageView<'_>) -> Option<Window> {
    let (w, h) = (im.width, im.height);
    if w < 540 || h < 350 {
        return None;
    }

    let is_rail_edge = |x: usize, y: usize| {
        let a = im.pixel(x - 1, y);
        let b = im.pixel(x, y);
        let list_like = (224..=249).contains(&b.r) && b.saturation() <= 12;
        let light_rail = a.r >= 142 && a.saturation() <= 36 && a.diff(b) >= 6;
        let dark_rail = a.r <= 95 && a.saturation() <= 20;
        list_like && (light_rail || dark_rail)
    };
    let is_chat_edge = |x: usize, y: usize| {
        let a = im.pixel(x - 1, y);
        let b = im.pixel(x, y);
        b.r >= 238
            && b.saturation() <= 10
            && a.r >= 195
            && a.saturation() <= 16
            && i16::from(b.r) - i16::from(a.r) >= 5
    };

    let mut ys = [0usize; 16];
    for (i, slot) in ys.iter_mut().enumerate() {
        *slot = h * (2 + i) / 19;
    }

    let rail_max = (w / 5).min(360);
    let mut rail =
        (26..rail_max).find(|&x| ys.iter().filter(|&&y| is_rail_edge(x, y)).count() >= 10)?;
    for _ in 0..3 {
        if rail + 1 < rail_max && ys.iter().filter(|&&y| is_rail_edge(rail + 1, y)).count() >= 10 {
            rail += 1;
        } else {
            break;
        }
    }

    let chat_min = rail + 100;
    let chat_max = w * 2 / 3;
    if chat_min >= chat_max {
        return None;
    }
    let mut chat =
        (chat_min..chat_max).find(|&x| ys.iter().filter(|&&y| is_chat_edge(x, y)).count() >= 11)?;
    for _ in 0..3 {
        if chat + 1 < chat_max && ys.iter().filter(|&&y| is_chat_edge(chat + 1, y)).count() >= 11 {
            chat += 1;
        } else {
            break;
        }
    }

    let (rail_bg, rail_cov) = im.dominant_color(
        4.min(rail.saturating_sub(1)),
        h / 4,
        rail.saturating_sub(4).max(5).min(w),
        h * 3 / 4,
        3,
    );
    let (list_bg, list_cov) = im.dominant_color(
        (rail + 6).min(chat),
        h / 4,
        chat.saturating_sub(6).max(rail + 7).min(w),
        h * 3 / 4,
        4,
    );
    let (chat_bg, chat_cov) = im.dominant_color(
        (chat + 8).min(w),
        h / 5,
        w.saturating_sub(8).max(chat + 9).min(w),
        h * 4 / 5,
        6,
    );
    // Light WeChat keeps the session column cooler/darker than the chat pane.
    if rail_cov < 0.30
        || rail_bg.saturation() > 39
        || !(rail_bg.r >= 140 || rail_bg.r <= 95)
        || list_cov < 0.25
        || !(224..=249).contains(&list_bg.r)
        || list_bg.saturation() > 12
        || chat_cov < 0.25
        || chat_bg.r < 238
        || chat_bg.saturation() > 10
        || chat_bg.r < list_bg.r.saturating_add(4)
    {
        return None;
    }

    let scale = rail as f64 / 59.0;
    if !(0.65..=4.5).contains(&scale) {
        return None;
    }

    let across = |y: usize| {
        y >= 2
            && (1..12)
                .filter(|&i| {
                    let x = chat + (w - chat) * i / 12;
                    let a = im.pixel(x, y);
                    let above = im.pixel(x, y - 2);
                    a.r >= 195
                        && a.saturation() <= 16
                        && above.r >= 225
                        && above.saturation() <= 14
                        && above.r.max(chat_bg.r).saturating_sub(a.r.min(a.g).min(a.b)) >= 3
                })
                .count()
                >= 7
    };

    let msg_lo = (42.0 * scale).round() as usize;
    let msg_hi = ((118.0 * scale).round() as usize).min(h / 2);
    if msg_lo >= msg_hi {
        return None;
    }
    let mut line = (msg_lo..msg_hi).find(|&y| across(y))?;
    for _ in 0..3 {
        if line + 1 < msg_hi && across(line + 1) {
            line += 1;
        } else {
            break;
        }
    }
    let messages = line + 1;

    let inp_lo = (messages + (120.0 * scale).round() as usize).min(h);
    let inp_hi = h.saturating_sub((60.0 * scale).round() as usize);
    if inp_lo >= inp_hi {
        return None;
    }
    let input = (inp_lo..inp_hi).rev().find(|&y| across(y))?;

    let top_lo = (16.0 * scale).round() as usize;
    let top_hi = messages.saturating_sub((32.0 * scale).round() as usize);
    let top_step = |y: usize| {
        y >= 2
            && y + 2 < h
            && (1..12)
                .filter(|&i| {
                    let x = chat + (w - chat) * i / 12;
                    let above = im.pixel(x, y - 2);
                    let below = im.pixel(x, y + 2);
                    above.diff(chat_bg) >= 10 && below.diff(chat_bg) <= 10
                })
                .count()
                >= 9
    };
    let top = if top_lo < top_hi {
        (top_lo..top_hi).find(|&y| across(y) || top_step(y))
    } else {
        None
    }
    .unwrap_or_else(|| {
        if messages as f64 / scale >= 65.0 {
            messages.saturating_sub((47.5 * scale).round() as usize)
        } else {
            0
        }
    });

    if !(48.0..=115.0).contains(&(messages as f64 / scale))
        || !(155.0..=520.0).contains(&((chat - rail) as f64 / scale))
        || ((w - chat) as f64 / scale) < 220.0
        || !(60.0..=460.0).contains(&((h - input) as f64 / scale))
        || ((input - messages) as f64 / scale) < 130.0
    {
        return None;
    }

    // Confirm neutral search-header chrome in the session column so generic
    // three-column pages with colored banners do not match.
    let sx0 = (rail + (8.0 * scale).round() as usize).min(chat);
    let sx1 = chat.saturating_sub((8.0 * scale).round() as usize).max(sx0);
    let sy0 = (top + (6.0 * scale).round() as usize).min(messages);
    let sy1 = messages
        .saturating_sub((6.0 * scale).round() as usize)
        .max(sy0);
    if sx1 <= sx0 || sy1 <= sy0 {
        return None;
    }
    let (hdr_bg, _) = im.dominant_color(sx0, sy0, sx1, sy1, 3);
    if hdr_bg.saturation() > 16 || hdr_bg.r < 210 {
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

fn is_pure_white_bubble(c: Rgb, chat_bg: Rgb) -> bool {
    chat_bg.r <= 252 && c.r >= 253 && c.g >= 253 && c.b >= 253 && c.r >= chat_bg.r.saturating_add(3)
}

fn is_colon_glyph(
    im: &ImageView<'_>,
    gx0: usize,
    gx1: usize,
    ty0: usize,
    ty1: usize,
    qbg: Rgb,
) -> bool {
    let gw = gx1.saturating_sub(gx0);
    let lh = ty1.saturating_sub(ty0);
    if gw == 0 || lh < 5 {
        return false;
    }
    let max_gw = ((lh as f64 * 0.42).ceil() as usize).max(3);
    if gw > max_gw {
        return false;
    }

    let mut max_diff = 0i32;
    for y in ty0..ty1 {
        for x in gx0..gx1 {
            max_diff = max_diff.max(im.pixel(x, y).diff(qbg));
        }
    }
    if max_diff < 36 {
        return false;
    }
    let core_thresh = (max_diff * 38 / 100).max(26);

    let mut runs: Vec<(usize, usize)> = Vec::new();
    for y in ty0..ty1 {
        let hit = (gx0..gx1).any(|x| im.pixel(x, y).diff(qbg) >= core_thresh);
        if !hit {
            continue;
        }
        if let Some(last) = runs.last_mut()
            && last.1 == y
        {
            last.1 = y + 1;
        } else {
            runs.push((y, y + 1));
        }
    }
    if runs.len() != 2 {
        return false;
    }

    let (t0, t1) = runs[0];
    let (b0, b1) = runs[1];
    let h1 = t1 - t0;
    let h2 = b1 - b0;
    let gap = b0.saturating_sub(t1);
    let span = b1 - t0;
    let max_dot_h = ((lh as f64 * 0.36).ceil() as usize).max(2);

    if h1 == 0
        || h2 == 0
        || h1 > max_dot_h
        || h2 > max_dot_h
        || h1.abs_diff(h2) > (h1.max(h2) / 2).max(2)
        || gw > (h1.max(h2) * 2).max(3)
        || gap < (lh / 10).max(1)
        || span < (lh * 35 / 100).max(4)
        || b1 < ty0 + lh * 60 / 100
        || t0 > ty0 + lh * 55 / 100
    {
        return false;
    }

    let center_x = |y0: usize, y1: usize| -> Option<f64> {
        let mut sx = 0usize;
        let mut n = 0usize;
        for y in y0..y1 {
            for x in gx0..gx1 {
                if im.pixel(x, y).diff(qbg) >= core_thresh {
                    sx += x;
                    n += 1;
                }
            }
        }
        if n == 0 {
            None
        } else {
            Some(sx as f64 / n as f64)
        }
    };
    let (Some(cx1), Some(cx2)) = (center_x(t0, t1), center_x(b0, b1)) else {
        return false;
    };
    (cx1 - cx2).abs() <= 2.0
}

fn push_region(
    out: &mut Vec<PrivacyRegion>,
    im: &ImageView<'_>,
    l: usize,
    t: usize,
    r: usize,
    b: usize,
    avatar: bool,
) {
    let l = l.min(im.width);
    let r = r.min(im.width);
    let t = t.min(im.height);
    let b = b.min(im.height);
    if r > l && b > t {
        out.push(PrivacyRegion {
            avatar,
            bounds: Rect {
                x: l as f64,
                y: t as f64,
                width: (r - l) as f64,
                height: (b - t) as f64,
            },
        });
    }
}

fn collect(im: &ImageView<'_>, win: &Window) -> WeChatScan {
    let u = |v: f64| (v * win.scale).round().max(0.) as usize;
    let mut regions = Vec::new();
    let mut has_self_avatar = false;
    let mut has_title = false;
    let mut chat_avatars = 0usize;
    let mut uncertain = false;

    let occupied = |y: usize, l: usize, r: usize, bg: Rgb, thresh: i32| {
        let min_hits = u(1.5).max(1);
        (l..r)
            .filter(|&x| im.pixel(x, y).diff(bg) > thresh)
            .nth(min_hits)
            .is_some()
    };

    // 1. Personal avatar in the top of the left icon rail.
    let self_x0 = u(5.).min(win.rail);
    let self_x1 = win.rail.saturating_sub(u(5.)).max(self_x0);
    let self_y0 = (win.top + u(2.)).min(im.height);
    let self_y1 = (win.messages + u(2.)).min(im.height);
    if let Some((ax0, ay0, ax1, ay1, ink)) = measure_box(
        im,
        self_x0,
        self_x1,
        self_y0,
        self_y1,
        im.pixel(self_x0, (self_y0 + self_y1) / 2),
        32,
    ) {
        let bw = ax1 - ax0;
        let bh = ay1 - ay0;
        if (u(22.)..=u(48.)).contains(&bw) && (u(22.)..=u(48.)).contains(&bh) && ink * 4 >= bw * bh
        {
            has_self_avatar = true;
            push_region(
                &mut regions,
                im,
                ax0.saturating_sub(u(2.)),
                ay0.saturating_sub(u(2.)),
                (ax1 + u(2.)).min(win.rail),
                (ay1 + u(2.)).min(self_y1),
                true,
            );
        }
    }

    // 2. Group / conversation title in the right header, clear of right-side tool icons.
    let hdr_bg = {
        let c = im.pixel(
            (win.chat + u(4.)).min(im.width - 1),
            (win.top + u(4.)).min(im.height - 1),
        );
        if c.r >= 225 && c.saturation() <= 12 {
            c
        } else {
            win.chat_bg
        }
    };
    let hy0 = (win.top + u(6.)).min(win.messages);
    let hy1 = win.messages.saturating_sub(u(6.)).max(hy0);
    let hx0 = (win.chat + u(8.)).min(im.width);
    let hx1 = im.width.saturating_sub(u(14.)).max(hx0);
    let heading = bands(hx0, hx1, u(20.), |x| {
        (hy0..hy1).any(|y| im.pixel(x, y).diff(hdr_bg) > 36)
    });
    if let Some(&(l, mut r)) = heading.first()
        && l < win.chat + u(48.)
    {
        let tool_guard = im.width.saturating_sub(u(130.));
        for &(nl, nr) in heading.iter().skip(1) {
            if nl <= r + u(26.) && nr < tool_guard {
                r = nr;
            } else {
                break;
            }
        }
        let (ty0, ty1) = measure_box(im, l, r, hy0, hy1, hdr_bg, 36)
            .map_or((hy0, hy1), |(_, y0, _, y1, _)| (y0, y1));
        push_region(
            &mut regions,
            im,
            l.saturating_sub(u(4.)).max(win.chat + 1),
            ty0.saturating_sub(u(4.)).max(win.top),
            (r + u(4.)).min(im.width),
            (ty1 + u(4.)).min(win.messages),
            false,
        );
        has_title = true;
    }

    // 3. All left-sidebar conversation previews below the search bar (including
    // green selected rows and top/bottom clipped rows).
    let av_l_lane = (win.rail + u(8.)).min(win.chat);
    let boundary = (win.rail + u(54.)).min(win.chat.saturating_sub(u(8.)).max(av_l_lane));
    let txt_r_lane = win.chat.saturating_sub(u(4.)).max(boundary);
    let row_state = |y: usize| -> (Rgb, bool) {
        let m1 = im.pixel((win.rail + u(6.)).min(im.width - 1), y);
        let m2 = im.pixel(boundary.saturating_sub(u(2.)).min(im.width - 1), y);
        let m3 = im.pixel(win.chat.saturating_sub(u(8.)).min(im.width - 1), y);
        if m2.diff(win.list_bg) > 18 && (m2.diff(m3) <= 24 || m2.diff(m1) <= 24) {
            (m2, true)
        } else if m1.diff(win.list_bg) > 18 && m1.diff(m3) <= 24 {
            (m1, true)
        } else {
            (win.list_bg, false)
        }
    };
    let mut sidebar_av_rows = 0usize;
    let mut sidebar_txt_rows = 0usize;
    for (l, r, avatar) in [(av_l_lane, boundary, true), (boundary, txt_r_lane, false)] {
        if r <= l {
            continue;
        }
        for (a, b) in bands(win.messages, im.height, u(16.), |y| {
            let (bg, highlighted) = row_state(y);
            highlighted || occupied(y, l, r, bg, 26)
        }) {
            if b - a >= u(10.) {
                if avatar {
                    sidebar_av_rows += 1;
                } else {
                    sidebar_txt_rows += 1;
                }
            }
            push_region(
                &mut regions,
                im,
                l,
                a.saturating_sub(u(4.)).max(win.messages),
                r,
                (b + u(4.)).min(im.height),
                avatar,
            );
        }
    }
    let sidebar_previews = sidebar_av_rows.min(sidebar_txt_rows);

    // 4. Chat area left avatars (including top/bottom clipped) and light-gray nicknames.
    let lane_l = (win.chat + u(14.)).min(im.width);
    let lane_r = (win.chat + u(61.)).min(im.width);
    if lane_r > lane_l {
        for (a, b) in bands(win.messages, win.input, u(3.), |y| {
            occupied(y, lane_l, lane_r, win.chat_bg, 30)
        }) {
            let Some((av_l, _, av_r, _, ink)) =
                measure_box(im, lane_l, lane_r, a, b, win.chat_bg, 30)
            else {
                continue;
            };
            let h_av = b - a;
            let w_av = av_r - av_l;
            let top_clipped = a <= win.messages + u(4.);
            let bot_clipped = b >= win.input.saturating_sub(u(4.));

            // Ensure clean gutter between divider and avatar column.
            let g0 = (win.chat + u(3.)).min(im.width);
            let g1 = (win.chat + u(12.)).min(av_l).max(g0);
            let gutter_clean = if g1 > g0 {
                let mut total = 0usize;
                let mut clean = 0usize;
                for y in (a..b).step_by(2) {
                    for x in (g0..g1).step_by(2) {
                        total += 1;
                        if im.pixel(x, y).diff(win.chat_bg) <= 26 {
                            clean += 1;
                        }
                    }
                }
                clean * 4 >= total * 3
            } else {
                true
            };

            let area = (w_av * h_av).max(1);
            let valid_full = (u(24.)..=u(48.)).contains(&h_av)
                && (u(22.)..=u(46.)).contains(&w_av)
                && w_av * 10 >= h_av * 6
                && h_av * 10 >= w_av * 6
                && ink * 4 >= area;
            let valid_clipped = (top_clipped || bot_clipped)
                && (u(6.)..=u(48.)).contains(&h_av)
                && (u(22.)..=u(46.)).contains(&w_av)
                && ink * 4 >= area;

            if !gutter_clean || !(valid_full || valid_clipped) {
                if h_av >= u(10.) && w_av >= u(14.) {
                    uncertain = true;
                }
                continue;
            }

            chat_avatars += 1;
            push_region(
                &mut regions,
                im,
                av_l.saturating_sub(u(2.5)).max(win.chat + u(10.)),
                a.saturating_sub(u(2.5)).max(win.messages),
                (av_r + u(2.5)).min(win.chat + u(64.)),
                (b + u(2.5)).min(win.input),
                true,
            );

            // Top-clipped avatar's nickname is scrolled off-screen above messages.
            if top_clipped && h_av < u(24.) {
                continue;
            }

            // Light-gray group nickname sitting directly on chat_bg above bubble/image.
            let nick_l = (av_r + u(8.)).max(win.chat + u(64.));
            let nick_max_r = (win.chat + u(420.)).min(im.width.saturating_sub(u(40.)));
            let nick_t = (a + u(1.)).min(win.input);
            let nick_b = (a + u(19.)).min(win.input);
            if nick_l + u(8.) >= nick_max_r || nick_b <= nick_t + u(4.) {
                continue;
            }

            // Reject a white DM bubble starting flush with the avatar top.
            let probe_r = (nick_l + u(70.)).min(nick_max_r);
            let mut probe_total = 0usize;
            let mut probe_white = 0usize;
            for y in ((nick_t + u(2.)).min(nick_b)..nick_b).step_by(2) {
                for x in (nick_l..probe_r).step_by(2) {
                    probe_total += 1;
                    if is_pure_white_bubble(im.pixel(x, y), win.chat_bg) {
                        probe_white += 1;
                    }
                }
            }
            if probe_total > 0 && probe_white * 10 >= probe_total * 3 {
                continue;
            }

            let min_col_px = if win.scale >= 1.25 { 2 } else { 1 };
            let labels = bands(nick_l, nick_max_r, u(18.), |x| {
                (nick_t..nick_b)
                    .filter(|&y| {
                        let c = im.pixel(x, y);
                        c.diff(win.chat_bg) >= 24 && !is_pure_white_bubble(c, win.chat_bg)
                    })
                    .take(min_col_px)
                    .count()
                    >= min_col_px
            });
            let Some(&(start, right)) = labels.first() else {
                continue;
            };
            if start > av_r + u(26.) || right - start < u(5.) || right + u(2.) >= nick_max_r {
                continue;
            }

            // Require a horizontal chat_bg separator below the nickname so DM photos
            // or stickers aligned with the avatar top are preserved.
            if a + u(24.) < win.input {
                let gap_y0 = (a + u(15.)).min(win.input);
                let gap_y1 = (a + u(24.)).min(win.input);
                let has_gap = (gap_y0..gap_y1).any(|y| {
                    let mut total = 0usize;
                    let mut non_bg = 0usize;
                    for x in (start..right).step_by(2) {
                        total += 1;
                        if im.pixel(x, y).diff(win.chat_bg) > 20 {
                            non_bg += 1;
                        }
                    }
                    total > 0 && non_bg * 20 <= total * 3
                });
                if !has_gap {
                    continue;
                }
            }

            // Confirm light-gray nickname tone rather than pitch-black DM prose.
            let mut light_gray = 0usize;
            let mut pitch_dark = 0usize;
            for y in nick_t..nick_b {
                for x in start..right {
                    let c = im.pixel(x, y);
                    if c.diff(win.chat_bg) < 24 || is_pure_white_bubble(c, win.chat_bg) {
                        continue;
                    }
                    if c.r < 75 && c.g < 75 && c.b < 75 {
                        pitch_dark += 1;
                    } else if (105..=232).contains(&c.r) && c.saturation() <= 26 {
                        light_gray += 1;
                    }
                }
            }
            if light_gray < 4 || light_gray < pitch_dark {
                continue;
            }

            let (ty0, ty1) = measure_box(im, start, right, nick_t, nick_b, win.chat_bg, 24)
                .map_or((nick_t, nick_b), |(_, y0, _, y1, _)| (y0, y1));
            push_region(
                &mut regions,
                im,
                start.saturating_sub(u(3.)),
                ty0.saturating_sub(u(2.)).max(win.messages),
                (right + u(4.)).min(im.width),
                (ty1 + u(2.)).min(win.input),
                false,
            );
        }
    }

    // 5. Right-side self avatars in the chat area (green self bubbles stay unmasked).
    let rlane_l = im
        .width
        .saturating_sub(u(66.))
        .max(win.chat + u(120.))
        .min(im.width);
    let rlane_r = im.width.saturating_sub(u(14.)).max(rlane_l);
    if rlane_r > rlane_l + u(22.) {
        for (a, b) in bands(win.messages, win.input, u(3.), |y| {
            occupied(y, rlane_l, rlane_r, win.chat_bg, 30)
        }) {
            let Some((av_l, _, av_r, _, ink)) =
                measure_box(im, rlane_l, rlane_r, a, b, win.chat_bg, 30)
            else {
                continue;
            };
            let h_av = b - a;
            let w_av = av_r - av_l;
            let top_clipped = a <= win.messages + u(4.);
            let bot_clipped = b >= win.input.saturating_sub(u(4.));

            // Verify clean gap to the left so wide images reaching the right side are ignored.
            let lg0 = av_l.saturating_sub(u(8.)).max(win.chat);
            let lg1 = av_l.saturating_sub(u(2.)).max(lg0);
            let left_clear = av_l > rlane_l + 1
                && (lg1 <= lg0 || {
                    let mut total = 0usize;
                    let mut clean = 0usize;
                    for y in (a..b).step_by(2) {
                        for x in (lg0..lg1).step_by(2) {
                            total += 1;
                            if im.pixel(x, y).diff(win.chat_bg) <= 26 {
                                clean += 1;
                            }
                        }
                    }
                    clean * 2 >= total
                });
            let area = (w_av * h_av).max(1);
            let valid_full = (u(24.)..=u(48.)).contains(&h_av)
                && (u(22.)..=u(46.)).contains(&w_av)
                && w_av * 10 >= h_av * 6
                && h_av * 10 >= w_av * 6
                && ink * 4 >= area;
            let valid_clipped = (top_clipped || bot_clipped)
                && (u(6.)..=u(48.)).contains(&h_av)
                && (u(22.)..=u(46.)).contains(&w_av)
                && ink * 4 >= area;
            if left_clear && (valid_full || valid_clipped) {
                chat_avatars += 1;
                push_region(
                    &mut regions,
                    im,
                    av_l.saturating_sub(u(2.5)).max(win.chat),
                    a.saturating_sub(u(2.5)).max(win.messages),
                    (av_r + u(2.5)).min(im.width),
                    (b + u(2.5)).min(win.input),
                    true,
                );
            }
        }
    }

    // 6. Quoted messages: vertical gray bar aligned with the left text column,
    // followed by "Nickname: quoted body". Mask from nickname start through the colon.
    let bar_x0 = (win.chat + u(62.)).min(im.width);
    let bar_x1 = (win.chat + u(80.)).min(im.width);
    let bar_y_min = (win.messages + u(4.)).min(win.input);
    let bar_y_max = win.input.saturating_sub(u(8.)).max(bar_y_min);
    let is_bar_pixel =
        |c: Rgb| c.saturation() <= 16 && c.r >= 90 && win.chat_bg.r.saturating_sub(c.r) >= 14;
    let mut bar_candidates: Vec<(usize, usize, usize, usize)> = Vec::new();
    for x in bar_x0..bar_x1 {
        let mut y = bar_y_min;
        while y < bar_y_max {
            let c0 = im.pixel(x, y);
            if !is_bar_pixel(c0) {
                y += 1;
                continue;
            }
            let start_y = y;
            while y < bar_y_max && is_bar_pixel(im.pixel(x, y)) && im.pixel(x, y).diff(c0) <= 24 {
                y += 1;
            }
            let bh = y - start_y;
            if !(u(11.)..=u(42.)).contains(&bh) {
                continue;
            }
            if let Some(prev) = bar_candidates.iter_mut().find(|b| {
                x <= b.1 && start_y.abs_diff(b.2) <= u(2.).max(2) && y.abs_diff(b.3) <= u(2.).max(2)
            }) {
                prev.1 = prev.1.max(x + 1);
                prev.2 = prev.2.min(start_y);
                prev.3 = prev.3.max(y);
            } else {
                bar_candidates.push((x, x + 1, start_y, y));
            }
        }
    }

    let mut handled_quote_ys: Vec<(usize, usize)> = Vec::new();
    for (bx0, bx1, by0, by1) in bar_candidates {
        if bx1 - bx0 > u(4.5).max(5) {
            continue;
        }
        if handled_quote_ys
            .iter()
            .any(|&(oy0, oy1)| by0 < oy1 && oy0 < by1)
        {
            continue;
        }
        // Reject bars that continue above/below or overlap an already masked region.
        if by0 < win.messages + 2
            || by1 + 2 > win.input
            || is_bar_pixel(im.pixel(bx0, by0 - 2))
            || is_bar_pixel(im.pixel(bx0, by1 + 1))
        {
            continue;
        }
        let bar_rect = Rect {
            x: bx0 as f64,
            y: by0 as f64,
            width: (bx1 - bx0) as f64,
            height: (by1 - by0) as f64,
        };
        if regions
            .iter()
            .any(|r| r.bounds.intersection(bar_rect).is_some())
        {
            continue;
        }

        // Clean light-neutral margin immediately left of the quote bar.
        let l0 = bx0.saturating_sub(u(8.)).max(win.chat);
        let l1 = bx0.saturating_sub(u(2.)).max(l0);
        if l1 > l0 {
            let mut total = 0usize;
            let mut clean = 0usize;
            for y in (by0..by1).step_by(2) {
                for x in (l0..l1).step_by(2) {
                    total += 1;
                    let c = im.pixel(x, y);
                    if c.diff(win.chat_bg) <= 22 || (c.r >= 232 && c.saturation() <= 12) {
                        clean += 1;
                    }
                }
            }
            if clean * 4 < total * 3 {
                continue;
            }
        }

        // Clean uniform background in the gap right of the quote bar; reject pure-white bubbles.
        let gap_l = (bx1 + u(2.)).min(im.width);
        let gap_r = (bx1 + u(7.)).min(im.width);
        let gap_y0 = (by0 + u(2.)).min(by1);
        let gap_y1 = by1.saturating_sub(u(2.)).max(gap_y0);
        if gap_r <= gap_l || gap_y1 <= gap_y0 {
            continue;
        }
        let (qbg, qbg_cov) = im.dominant_color(gap_l, gap_y0, gap_r, gap_y1, 1);
        if qbg_cov < 0.80
            || qbg.r < 224
            || qbg.saturation() > 14
            || qbg.r > win.chat_bg.r.saturating_add(1)
        {
            continue;
        }

        let scan_l = (bx1 + u(5.)).min(im.width);
        let scan_r = (bx1 + u(260.)).min(im.width.saturating_sub(u(20.)));
        let line_y0 = by0;
        let line_y1 = (by0 + u(20.)).min(by1 + u(2.)).min(win.input);
        if scan_r <= scan_l + u(10.) || line_y1 <= line_y0 + u(4.) {
            continue;
        }

        let mut ty0 = usize::MAX;
        let mut ty1 = 0usize;
        for y in line_y0..line_y1 {
            if (scan_l..scan_r)
                .filter(|&x| im.pixel(x, y).diff(qbg) >= 26)
                .nth(1)
                .is_some()
            {
                ty0 = ty0.min(y);
                ty1 = ty1.max(y + 1);
            }
        }
        if ty1 <= ty0 || !(u(5.)..=u(16.)).contains(&(ty1 - ty0)) {
            continue;
        }

        let spans = bands(scan_l, scan_r, 0, |x| {
            (ty0..ty1).any(|y| im.pixel(x, y).diff(qbg) >= 135)
        });
        let Some(&(text_start, _)) = spans.first() else {
            continue;
        };
        if text_start > bx1 + u(22.) {
            continue;
        }

        handled_quote_ys.push((by0, by1));
        let mut found_colon = None;
        for idx in 1..spans.len() {
            if spans[idx].0 > spans[idx - 1].1 + u(22.) {
                break;
            }
            let (gx0, gx1) = spans[idx];
            if gx0 < text_start + u(4.) {
                continue;
            }
            if is_colon_glyph(im, gx0, gx1, ty0, ty1, qbg) {
                found_colon = Some((idx, gx0, gx1));
                break;
            }
        }

        if let Some((idx, cx0, cx1)) = found_colon {
            let next_x = spans.get(idx + 1).map_or(cx1 + 1, |s| s.0);
            let mask_r = cx1.min(next_x.saturating_sub(1)).max(cx0);
            push_region(
                &mut regions,
                im,
                text_start.saturating_sub(u(1.5)).max(bx1 + 1),
                ty0.saturating_sub(u(2.)).max(by0),
                mask_r,
                (ty1 + u(2.)).min(by1 + u(2.)),
                false,
            );
        } else {
            uncertain = true;
        }
    }

    WeChatScan {
        regions,
        has_self_avatar,
        has_title,
        sidebar_previews,
        chat_avatars,
        uncertain,
    }
}

fn has_link_blue_text(im: &ImageView<'_>, win: &Window, masked: &[PrivacyRegion]) -> bool {
    let u = |v: f64| (v * win.scale).round().max(1.) as usize;
    let x0 = (win.chat + u(64.)).min(im.width);
    let x1 = im.width.saturating_sub(u(64.)).max(x0);
    let y0 = (win.messages + u(4.)).min(win.input);
    let y1 = win.input.saturating_sub(u(4.)).max(y0);
    if x1 <= x0 || y1 <= y0 {
        return false;
    }

    let step = (win.scale.round() as usize).clamp(1, 2);
    let max_stroke_h = (22.0 * win.scale).ceil() as usize;
    let is_link_blue =
        |c: Rgb| c.b >= 125 && i32::from(c.b) - i32::from(c.r) >= 30 && c.r <= 135 && c.g <= 175;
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
            if !is_link_blue(im.pixel(x, y)) || covered(x, y) {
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

pub(super) fn enhance(im: &ImageView<'_>, out: &mut Vec<PrivacyRegion>) {
    let Some(win) = locate(im) else {
        return;
    };
    let u = |v: f64| (v * win.scale).round().max(0.) as usize;
    // Drop false positives fully inside the '+' button beside the search field.
    out.retain(|mark| {
        let b = mark.bounds;
        !(b.x >= win.chat.saturating_sub(u(38.)) as f64
            && b.x + b.width <= win.chat as f64
            && b.y >= win.top as f64
            && b.y + b.height <= win.messages as f64)
    });
    let scan = collect(im, &win);
    out.extend(scan.regions);
}

pub(super) fn regions(im: &ImageView<'_>) -> Option<Vec<PrivacyRegion>> {
    let win = locate(im)?;
    let scan = collect(im, &win);
    if scan.uncertain
        || !scan.has_self_avatar
        || !scan.has_title
        || scan.sidebar_previews == 0
        || scan.chat_avatars == 0
    {
        return None;
    }
    if has_link_blue_text(im, &win, &scan.regions) {
        return None;
    }
    let finalized = super::finalize_regions(scan.regions, im.width as f64, im.height as f64);
    (!finalized.is_empty()).then_some(finalized)
}
