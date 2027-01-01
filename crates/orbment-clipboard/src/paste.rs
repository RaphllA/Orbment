use crate::{
    WriteContent,
    native::{
        CF_DIB, CF_HDROP, CF_UNICODETEXT, Clipboard, GlobalLock, GlobalUnlock, Hwnd, INTERNAL,
        decode_image, format, limit, os_error,
    },
    types::StoredImageFormat,
};
use anyhow::{Result, ensure};
use image::ImageFormat;
use orbment_core::{config::ClipboardConfig, foreground::PasteTarget, i18n::tr};
use std::{io::Cursor, mem::size_of, path::Path};

#[link(name = "user32")]
unsafe extern "system" {
    fn EmptyClipboard() -> i32;
    fn SetClipboardData(format: u32, memory: isize) -> isize;
    fn GetClipboardOwner() -> Hwnd;
    fn GetAsyncKeyState(key: i32) -> i16;
    fn SendInput(count: u32, inputs: *const Input, size: i32) -> u32;
}
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalAlloc(flags: u32, size: usize) -> isize;
    fn GlobalFree(memory: isize) -> isize;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct KeyboardInput {
    vk: u16,
    scan: u16,
    flags: u32,
    time: u32,
    extra: usize,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct MouseInput {
    dx: i32,
    dy: i32,
    data: u32,
    flags: u32,
    time: u32,
    extra: usize,
}
#[repr(C)]
union InputData {
    keyboard: KeyboardInput,
    mouse: MouseInput,
}
#[repr(C)]
struct Input {
    kind: u32,
    data: InputData,
}
fn put(format: u32, data: &[u8]) -> Result<()> {
    let memory = unsafe { GlobalAlloc(0x0002, data.len().max(1)) };
    ensure!(
        memory != 0,
        "{}: {}",
        tr("clipboard.error.native"),
        os_error()
    );
    let pointer = unsafe { GlobalLock(memory) };
    if pointer.is_null() {
        unsafe {
            GlobalFree(memory);
        }
        return Err(os_error());
    }
    unsafe {
        std::ptr::copy_nonoverlapping(data.as_ptr(), pointer.cast::<u8>(), data.len());
        GlobalUnlock(memory);
    }
    if unsafe { SetClipboardData(format, memory) } == 0 {
        unsafe {
            GlobalFree(memory);
        }
        return Err(os_error());
    }
    Ok(())
}

fn unicode_bytes(text: &str) -> Result<Vec<u8>> {
    ensure!(
        !text.contains('\0'),
        "{}",
        tr("clipboard.error.invalid_content")
    );
    Ok(text
        .encode_utf16()
        .chain(Some(0))
        .flat_map(u16::to_le_bytes)
        .collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClipboardFormatSpec {
    Named(&'static str),
    Standard(u32),
}

fn normalize_drop_path(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\");
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
    }
}

fn build_image_clipboard_payloads(
    raw: &[u8],
    max: usize,
) -> Result<Vec<(ClipboardFormatSpec, Vec<u8>)>> {
    ensure!(!raw.is_empty(), "{}", tr("clipboard.error.invalid_image"));
    ensure!(raw.len() <= max, "{}", tr("clipboard.error.too_large"));
    let original_format = image::guess_format(raw)
        .ok()
        .and_then(StoredImageFormat::from_image_format);
    let image = decode_image(raw, max)?;
    let width = image.width();
    let height = image.height();
    ensure!(
        width <= i32::MAX as u32 && height <= i32::MAX as u32,
        "{}",
        tr("clipboard.error.invalid_image")
    );
    let static_png = if original_format == Some(StoredImageFormat::Png) {
        raw.to_vec()
    } else {
        let mut png = Cursor::new(Vec::new());
        image.write_to(&mut png, ImageFormat::Png)?;
        png.into_inner()
    };
    let rgba = image.into_rgba8();
    let mut dib = vec![0u8; 40];
    dib[..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&width.to_le_bytes());
    dib[8..12].copy_from_slice(&height.to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    for y in (0..height).rev() {
        for x in 0..width {
            let [r, g, b, a] = rgba.get_pixel(x, y).0;
            dib.extend_from_slice(&[b, g, r, a]);
        }
    }
    let mut payloads = Vec::with_capacity(4);
    match original_format {
        Some(StoredImageFormat::Gif) => {
            payloads.push((ClipboardFormatSpec::Named("GIF"), raw.to_vec()));
            payloads.push((ClipboardFormatSpec::Named("image/gif"), raw.to_vec()));
        }
        Some(StoredImageFormat::Jpeg) => {
            payloads.push((ClipboardFormatSpec::Named("JFIF"), raw.to_vec()));
            payloads.push((ClipboardFormatSpec::Named("image/jpeg"), raw.to_vec()));
        }
        Some(StoredImageFormat::WebP) => {
            payloads.push((ClipboardFormatSpec::Named("image/webp"), raw.to_vec()));
        }
        Some(StoredImageFormat::Png) | None => {}
    }
    payloads.push((ClipboardFormatSpec::Named("PNG"), static_png));
    payloads.push((ClipboardFormatSpec::Standard(CF_DIB), dib));
    Ok(payloads)
}

fn prepare(content: &WriteContent, config: &ClipboardConfig) -> Result<Vec<(u32, Vec<u8>)>> {
    // Encode and validate before EmptyClipboard so failed input never destroys the user's clipboard.
    let formats: Vec<(u32, Vec<u8>)> = match content {
        WriteContent::Text(text) => vec![(CF_UNICODETEXT, unicode_bytes(text)?)],
        WriteContent::Html { plain, raw } => vec![
            (CF_UNICODETEXT, unicode_bytes(plain)?),
            (format("HTML Format")?, raw.clone()),
        ],
        WriteContent::Rtf { plain, raw } => vec![
            (CF_UNICODETEXT, unicode_bytes(plain)?),
            (format("Rich Text Format")?, raw.clone()),
        ],
        WriteContent::Files(paths) => {
            ensure!(
                !paths.is_empty(),
                "{}",
                tr("clipboard.error.invalid_content")
            );
            let mut drop = vec![0u8; 20];
            drop[..4].copy_from_slice(&20u32.to_le_bytes());
            drop[16..20].copy_from_slice(&1u32.to_le_bytes());
            for path in paths {
                ensure!(
                    path.is_absolute(),
                    "{}",
                    tr("clipboard.error.invalid_content")
                );
                drop.extend(unicode_bytes(&normalize_drop_path(path))?);
            }
            drop.extend_from_slice(&[0, 0]);
            vec![(CF_HDROP, drop)]
        }
        WriteContent::Image(path) => {
            let max = limit(config.capture.max_image_mb);
            let metadata = std::fs::metadata(path)?;
            ensure!(
                metadata.len() <= max as u64,
                "{}",
                tr("clipboard.error.too_large")
            );
            let raw = std::fs::read(path)?;
            let payloads = build_image_clipboard_payloads(&raw, max)?;
            let mut resolved = Vec::with_capacity(payloads.len());
            for (spec, data) in payloads {
                let id = match spec {
                    ClipboardFormatSpec::Named(name) => format(name)?,
                    ClipboardFormatSpec::Standard(id) => id,
                };
                resolved.push((id, data));
            }
            resolved
        }
    };
    if !matches!(content, WriteContent::Image(_)) {
        ensure!(
            formats
                .iter()
                .all(|(_, data)| data.len() <= limit(config.capture.max_text_mb)),
            "{}",
            tr("clipboard.error.too_large")
        );
    }
    Ok(formats)
}

fn publish(internal: u32, formats: &[(u32, Vec<u8>)]) -> Result<()> {
    ensure!(
        unsafe { EmptyClipboard() } != 0,
        "{}: {}",
        tr("clipboard.error.native"),
        os_error()
    );
    put(internal, &1u32.to_le_bytes())?;
    for (id, data) in formats {
        put(*id, data)?;
    }
    Ok(())
}

fn sequence() -> u32 {
    unsafe { crate::native::GetClipboardSequenceNumber() }
}

fn clipboard_owner() -> Hwnd {
    unsafe { GetClipboardOwner() }
}

fn verify(focused: bool, expected: u32, current: u32) -> Result<()> {
    ensure!(focused, "{}", tr("clipboard.error.focus"));
    ensure!(
        current == expected,
        "{}",
        tr("clipboard.error.clipboard_changed")
    );
    Ok(())
}

fn verify_owned(focused: bool, owned: bool, expected: u32, current: u32) -> Result<()> {
    ensure!(focused, "{}", tr("clipboard.error.focus"));
    ensure!(
        owned && current == expected,
        "{}",
        tr("clipboard.error.clipboard_changed")
    );
    Ok(())
}

fn guarded_publish(
    expected: u32,
    focused: bool,
    sequence: impl Fn() -> u32,
    publish: impl FnOnce() -> Result<()>,
) -> Result<()> {
    verify(focused, expected, sequence())?;
    publish()
}

fn post_close_sequence(sequence: impl Fn() -> u32, still_owned: impl Fn() -> bool) -> Result<u32> {
    // CloseClipboard can synthesize companion formats (for example CF_TEXT or
    // CF_LOCALE for CF_UNICODETEXT) and increment the clipboard sequence number.
    // Sample after closing while confirming this window owns the clipboard around
    // the read so a competing writer cannot sneak in unobserved.
    ensure!(still_owned(), "{}", tr("clipboard.error.clipboard_changed"));
    let written = sequence();
    ensure!(still_owned(), "{}", tr("clipboard.error.clipboard_changed"));
    Ok(written)
}

pub(crate) fn write(
    hwnd: Hwnd,
    content: &WriteContent,
    config: &ClipboardConfig,
    target: Option<PasteTarget>,
) -> Result<()> {
    let formats = prepare(content, config)?;
    let internal = format(INTERNAL)?;
    let Some(target) = target else {
        let _clipboard = Clipboard::open(hwnd)?;
        return publish(internal, &formats);
    };
    let window = target.window;
    ensure!(
        window.is_external() && window.wait_for_foreground(target.popup),
        "{}",
        tr("clipboard.error.focus")
    );
    {
        // Opening may retry. Check immediately before EmptyClipboard while
        // other writers are excluded, then drop the guard so CloseClipboard
        // completes any format synthesis before sampling the post-write sequence.
        let _clipboard = Clipboard::open(hwnd)?;
        guarded_publish(
            target.expected_seq,
            window.is_foreground(),
            sequence,
            || publish(internal, &formats),
        )?;
    }
    let written_seq = post_close_sequence(sequence, || clipboard_owner() == hwnd)?;
    send_paste(
        |key| unsafe { GetAsyncKeyState(key) } < 0,
        || {
            verify_owned(
                window.is_foreground(),
                clipboard_owner() == hwnd,
                written_seq,
                sequence(),
            )
        },
        |inputs| unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<Input>() as i32,
            )
        },
    )
}

fn send_paste(
    key_down: impl Fn(i32) -> bool,
    check: impl FnOnce() -> Result<()>,
    mut send: impl FnMut(&[Input]) -> u32,
) -> Result<()> {
    let held_ctrl = key_down(0xa2) || key_down(0xa3);
    let modifiers: Vec<u16> = [0xa0, 0xa1, 0xa4, 0xa5, 0x5b, 0x5c]
        .into_iter()
        .filter(|key| key_down(*key as i32))
        .collect();
    let keys = paste_key_sequence(held_ctrl, &modifiers);
    let inputs: Vec<Input> = keys.iter().map(|&(vk, up)| key_input(vk, up)).collect();
    check()?;
    let sent = send(&inputs);
    if sent != inputs.len() as u32 {
        // Release only keys pressed by the delivered prefix that still
        // have a pending key-up. Never release a physically held Ctrl.
        let (delivered, pending) = keys.split_at(sent as usize);
        let recovery: Vec<_> = pending
            .iter()
            .filter(|&&(vk, up)| up && delivered.contains(&(vk, false)))
            .map(|&(vk, _)| key_input(vk, true))
            .collect();
        if !recovery.is_empty() {
            send(&recovery);
        }
        anyhow::bail!(tr("clipboard.error.input_blocked"));
    }
    Ok(())
}

fn key_input(vk: u16, up: bool) -> Input {
    const KEYEVENTF_EXTENDEDKEY: u32 = 1;
    const KEYEVENTF_KEYUP: u32 = 2;
    let mut flags = if up { KEYEVENTF_KEYUP } else { 0 };
    if matches!(vk, 0xa3 | 0xa5 | 0x5b | 0x5c) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    Input {
        kind: 1,
        data: InputData {
            keyboard: KeyboardInput {
                vk,
                scan: 0,
                flags,
                time: 0,
                extra: 0,
            },
        },
    }
}

/// VK values are kept platform-independent so the security-critical injection ordering is testable.
pub fn paste_key_sequence(held_ctrl: bool, held_modifiers: &[u16]) -> Vec<(u16, bool)> {
    let mut sequence = Vec::new();
    if !held_ctrl {
        sequence.push((0x11, false));
    }
    sequence.extend(
        held_modifiers
            .iter()
            .copied()
            .filter(|key| {
                matches!(key, 0x10 | 0x12 | 0xa0..=0xa5 | 0x5b | 0x5c)
                    && !matches!(key, 0xa2 | 0xa3)
            })
            .map(|key| (key, true)),
    );
    sequence.extend([(0x56, false), (0x56, true)]);
    if !held_ctrl {
        sequence.push((0x11, true));
    }
    sequence
}
#[cfg(test)]
mod tests {
    use super::*;
    use image::{Delay, DynamicImage, Frame, Rgba, RgbaImage, codecs::gif::GifEncoder};
    use std::cell::Cell;

    fn synthetic_animated_gif() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut bytes);
            let f1 = RgbaImage::from_pixel(4, 3, Rgba([220, 40, 40, 255]));
            let f2 = RgbaImage::from_pixel(4, 3, Rgba([40, 180, 90, 255]));
            encoder
                .encode_frame(Frame::from_parts(
                    f1,
                    0,
                    0,
                    Delay::from_numer_denom_ms(60, 1),
                ))
                .unwrap();
            encoder
                .encode_frame(Frame::from_parts(
                    f2,
                    0,
                    0,
                    Delay::from_numer_denom_ms(80, 1),
                ))
                .unwrap();
        }
        bytes
    }

    #[test]
    fn stale_clipboard_or_lost_focus_never_empties_the_clipboard() {
        for (focused, current) in [(false, 10), (true, 11)] {
            assert!(
                guarded_publish(
                    10,
                    focused,
                    || current,
                    || { panic!("must not call EmptyClipboard") }
                )
                .is_err()
            );
        }
    }

    #[test]
    fn paste_accepts_post_close_synthesis_and_rejects_external_replacement() {
        for (owned_after_close, changed_before_send) in
            [(true, false), (true, true), (false, false)]
        {
            let seq = Cell::new(10);
            guarded_publish(
                10,
                true,
                || seq.get(),
                || {
                    seq.set(15);
                    Ok(())
                },
            )
            .unwrap();
            // Simulate CloseClipboard synthesizing CF_TEXT/CF_LOCALE and bumping the sequence.
            seq.set(18);
            let post_close = post_close_sequence(|| seq.get(), || owned_after_close);
            if !owned_after_close {
                assert!(post_close.is_err());
                continue;
            }
            let written = post_close.unwrap();
            assert_eq!(written, 18);
            let mut sent = false;
            let result = send_paste(
                |_| {
                    if changed_before_send {
                        seq.set(19);
                    }
                    false
                },
                || verify_owned(true, !changed_before_send, written, seq.get()),
                |batch| {
                    sent = true;
                    batch.len() as u32
                },
            );
            assert_eq!(sent, !changed_before_send);
            assert_eq!(result.is_ok(), !changed_before_send);
        }
    }

    #[test]
    fn post_close_snapshot_rejects_ownership_loss_during_sampling() {
        let checks = Cell::new(0);
        let result = post_close_sequence(
            || 42,
            || {
                let n = checks.get();
                checks.set(n + 1);
                n == 0
            },
        );
        assert!(result.is_err());
        assert_eq!(checks.get(), 2);
    }

    #[test]
    fn focus_lost_during_modifier_sampling_cancels_input() {
        let focused = std::cell::Cell::new(true);
        let result = send_paste(
            |_| {
                focused.set(false);
                false
            },
            || verify(focused.get(), 1, 1),
            |_| panic!("must not inject into the new foreground window"),
        );
        assert!(result.is_err());
    }

    #[test]
    fn either_control_is_preserved_even_on_partial_input() {
        for ctrl in [0xa2, 0xa3] {
            let mut batches = Vec::new();
            let result = send_paste(
                |key| key == ctrl,
                || Ok(()),
                |inputs| {
                    batches.push(key_events(inputs));
                    1
                },
            );
            assert!(result.is_err());
            assert_eq!(batches, [vec![(0x56, 0), (0x56, 2)], vec![(0x56, 2)]]);
        }
    }

    fn key_events(inputs: &[Input]) -> Vec<(u16, u32)> {
        inputs
            .iter()
            .map(|input| {
                // send_paste only builds keyboard inputs.
                let key = unsafe { input.data.keyboard };
                (key.vk, key.flags)
            })
            .collect()
    }

    #[test]
    fn partial_send_only_releases_outstanding_synthetic_keys() {
        for (sent, expected) in [
            (0, vec![]),
            (1, vec![(0x11, 2)]),
            (2, vec![(0x56, 2), (0x11, 2)]),
            (3, vec![(0x11, 2)]),
        ] {
            let mut calls = 0;
            let result = send_paste(
                |_| false,
                || Ok(()),
                |inputs| {
                    calls += 1;
                    if calls == 1 {
                        return sent;
                    }
                    assert_eq!(key_events(inputs), expected);
                    inputs.len() as u32
                },
            );
            assert!(result.is_err());
            assert_eq!(calls, if sent == 0 { 1 } else { 2 });
        }
    }

    #[test]
    fn win_v_and_alt_c_release_either_modifier_before_paste_in_one_batch() {
        for modifier in [0x5b, 0x5c, 0xa4, 0xa5] {
            send_paste(
                |key| key == modifier,
                || Ok(()),
                |inputs| {
                    assert_eq!(
                        key_events(inputs),
                        [
                            (0x11, 0),
                            (modifier as u16, if modifier == 0xa4 { 2 } else { 3 }),
                            (0x56, 0),
                            (0x56, 2),
                            (0x11, 2)
                        ]
                    );
                    inputs.len() as u32
                },
            )
            .unwrap();
        }
    }

    #[test]
    fn paste_masks_menu_modifiers_and_preserves_held_control() {
        assert_eq!(
            paste_key_sequence(false, &[0xa4, 0xa0, 0x5b]),
            vec![
                (0x11, false),
                (0xa4, true),
                (0xa0, true),
                (0x5b, true),
                (0x56, false),
                (0x56, true),
                (0x11, true)
            ]
        );
        assert_eq!(
            paste_key_sequence(true, &[]),
            vec![(0x56, false), (0x56, true)]
        );
    }

    #[test]
    fn image_clipboard_payloads_publish_original_formats_and_static_fallbacks() {
        let gif = synthetic_animated_gif();
        let gif_payloads = build_image_clipboard_payloads(&gif, limit(4)).unwrap();
        let specs: Vec<_> = gif_payloads.iter().map(|(spec, _)| *spec).collect();
        assert_eq!(
            specs,
            vec![
                ClipboardFormatSpec::Named("GIF"),
                ClipboardFormatSpec::Named("image/gif"),
                ClipboardFormatSpec::Named("PNG"),
                ClipboardFormatSpec::Standard(CF_DIB),
            ]
        );
        assert_eq!(gif_payloads[0].1, gif);
        assert_eq!(gif_payloads[1].1, gif);
        assert_eq!(
            image::guess_format(&gif_payloads[2].1).unwrap(),
            ImageFormat::Png
        );
        assert_eq!(gif_payloads[3].1.len(), 40 + 4 * 3 * 4);

        let mut jpg = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(6, 4)
            .write_to(&mut jpg, ImageFormat::Jpeg)
            .unwrap();
        let jpg = jpg.into_inner();
        let jpg_payloads = build_image_clipboard_payloads(&jpg, limit(4)).unwrap();
        assert_eq!(
            jpg_payloads
                .iter()
                .map(|(spec, _)| *spec)
                .collect::<Vec<_>>(),
            vec![
                ClipboardFormatSpec::Named("JFIF"),
                ClipboardFormatSpec::Named("image/jpeg"),
                ClipboardFormatSpec::Named("PNG"),
                ClipboardFormatSpec::Standard(CF_DIB),
            ]
        );
        assert_eq!(jpg_payloads[0].1, jpg);

        let mut webp = Cursor::new(Vec::new());
        DynamicImage::new_rgba8(5, 5)
            .write_to(&mut webp, ImageFormat::WebP)
            .unwrap();
        let webp = webp.into_inner();
        let webp_payloads = build_image_clipboard_payloads(&webp, limit(4)).unwrap();
        assert_eq!(
            webp_payloads
                .iter()
                .map(|(spec, _)| *spec)
                .collect::<Vec<_>>(),
            vec![
                ClipboardFormatSpec::Named("image/webp"),
                ClipboardFormatSpec::Named("PNG"),
                ClipboardFormatSpec::Standard(CF_DIB),
            ]
        );
        assert_eq!(webp_payloads[0].1, webp);

        // Existing PNG keeps exact original bytes without re-encoding.
        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_rgba8(3, 2)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let png = png.into_inner();
        let png_payloads = build_image_clipboard_payloads(&png, limit(4)).unwrap();
        assert_eq!(
            png_payloads
                .iter()
                .map(|(spec, _)| *spec)
                .collect::<Vec<_>>(),
            vec![
                ClipboardFormatSpec::Named("PNG"),
                ClipboardFormatSpec::Standard(CF_DIB),
            ]
        );
        assert_eq!(png_payloads[0].1, png);
    }
}
