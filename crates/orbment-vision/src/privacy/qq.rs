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
        (1..12)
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
    let input = (messages + (40. * scale) as usize..h)
        .rev()
        .find(|&y| across(y))
        .unwrap_or(h);
    Some(Window {
        rail,
        chat,
        top,
        messages,
        input,
        scale,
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

pub(super) fn enhance(im: &ImageView<'_>, out: &mut Vec<PrivacyRegion>) {
    let Some(Window {
        rail,
        chat,
        top,
        messages,
        input,
        scale,
    }) = locate(im)
    else {
        return;
    };
    let u = |v: f64| (v * scale).round() as usize;
    // The square add button next to search can look like an account glyph.
    // Exclude only detections fully inside that control, never a search term.
    out.retain(|mark| {
        let b = mark.bounds;
        !(b.x >= (chat - u(46.)) as f64
            && b.x + b.width <= chat as f64
            && b.y >= top as f64
            && b.y + b.height <= messages as f64)
    });
    let mut add = |l: usize, t: usize, r: usize, b: usize, avatar: bool| {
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
    };
    // Account avatar, name and signature in the title bar.
    if (u(31.)..=u(59.)).contains(&top) {
        add(rail + u(10.), 0, rail + u(45.), top, true);
        add(rail + u(44.), 0, chat, top, false);
    }
    let occupied = |y: usize, l: usize, r: usize, bg: Rgb| {
        (l..r)
            .filter(|&x| im.pixel(x, y).diff(bg) > 38)
            .nth(u(1.5))
            .is_some()
    };
    // Keep the title clear of call and settings buttons.
    let heading = bands(chat + u(9.), im.width - u(18.), u(13.), |x| {
        (top + u(11.)..messages - u(9.)).any(|y| im.pixel(x, y).r < 172)
    });
    if let Some(&(l, r)) = heading.first()
        && l < chat + u(48.)
    {
        add(l - u(4.), top + u(10.), r + u(4.), messages - u(8.), false);
    }
    // Mask the entire preview, including the second line and right-hand edge.
    // Split text and pictures separately so a cropped row can't expose a name.
    let boundary = rail + u(66.);
    for (l, r, avatar) in [
        (rail + u(7.), boundary, true),
        (boundary, chat - u(5.), false),
    ] {
        for (a, b) in bands(messages, im.height, u(14.), |y| {
            occupied(y, l, r, im.pixel(rail + u(4.), y))
        }) {
            add(
                l,
                a.saturating_sub(u(4.)).max(messages),
                r,
                (b + u(4.)).min(im.height),
                avatar,
            );
        }
    }
    // The right column starts with a portrait, then a pale rank chip and
    // nickname. Limit sampling to the identity line, above stickers and bubbles.
    let portraits = bands(messages, input, u(3.), |y| {
        occupied(y, chat + u(18.), chat + u(61.), im.pixel(chat + u(9.), y))
    });
    for (a, b) in portraits {
        if !(u(20.)..=u(51.)).contains(&(b - a)) {
            continue;
        }
        let l = chat + u(64.);
        let t = a.saturating_sub(u(3.)).max(messages);
        let end = (a + u(22.)).min(input);
        let muted = |x| {
            (t..end).any(|y| {
                let c = im.pixel(x, y);
                (116..=201).contains(&c.r) && c.saturation() < 15
            })
        };
        let labels = bands(l, (chat + u(405.)).min(im.width), u(18.), muted);
        let Some(&(start, right)) = labels.first() else {
            continue;
        };
        if start > l + u(20.) || right - start < u(5.) {
            continue;
        }
        add(
            chat + u(17.),
            a.saturating_sub(u(4.)),
            chat + u(64.),
            (b + u(4.)).min(input),
            true,
        );
        add(l, t, (right + u(5.)).min(im.width), end, false);
    }
}
