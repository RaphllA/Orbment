use crate::{
    WriteContent,
    native::{
        CF_DIB, CF_HDROP, CF_UNICODETEXT, Clipboard, GetClipboardSequenceNumber, GlobalLock,
        GlobalUnlock, Hwnd, INTERNAL, decode_image, format, limit, os_error,
    },
    types::StoredImageFormat,
};
use anyhow::{Result, ensure};
use image::ImageFormat;
use orbment_core::{config::ClipboardConfig, foreground::PasteTarget, i18n::tr};
use std::sync::atomic::{AtomicBool, Ordering};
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

fn sequence() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// Consecutive queued gestures can share a snapshot. Only the exact sequence
/// published by our last successful paste can advance it, never an external copy.
#[derive(Default)]
pub(crate) struct Writes {
    last: Option<(u32, u32)>,
}
impl Writes {
    fn matches(&self, expected: u32, current: u32, owned: impl FnOnce() -> bool) -> bool {
        expected == current || (self.last == Some((expected, current)) && owned())
    }

    pub(crate) fn write(
        &mut self,
        hwnd: Hwnd,
        content: &WriteContent,
        config: &ClipboardConfig,
        target: Option<PasteTarget>,
        stopping: &AtomicBool,
    ) -> Result<()> {
        let owned = || unsafe { GetClipboardOwner() == hwnd };
        let check = || -> Result<()> {
            ensure!(
                !stopping.load(Ordering::Acquire),
                "{}",
                tr("clipboard.error.stopped")
            );
            if let Some(t) = target {
                ensure!(
                    self.matches(t.expected_seq, sequence(), owned),
                    "{}",
                    tr("clipboard.error.clipboard_changed")
                );
            }
            Ok(())
        };
        // The listener has already confirmed the foreground. Reject stale
        // gestures before reading an image, and again under the clipboard lock.
        check()?;
        let formats = prepare(content, config)?;
        let internal = format(INTERNAL)?;
        {
            let _clipboard = Clipboard::open(hwnd)?;
            check()?;
            if let Some(t) = target {
                ensure!(t.window.is_foreground(), "{}", tr("clipboard.error.focus"));
            }
            self.last = None;
            ensure!(
                unsafe { EmptyClipboard() } != 0,
                "{}: {}",
                tr("clipboard.error.native"),
                os_error()
            );
            put(internal, &1u32.to_le_bytes())?;
            // Release each payload as soon as its native copy is handed off.
            for (id, data) in formats {
                put(id, &data)?;
            }
        }
        if let Some(t) = target {
            // Windows may synthesize formats while closing the clipboard.
            let written = sequence();
            send_paste(|| {
                ensure!(
                    !stopping.load(Ordering::Acquire),
                    "{}",
                    tr("clipboard.error.stopped")
                );
                ensure!(t.window.is_foreground(), "{}", tr("clipboard.error.focus"));
                ensure!(
                    owned() && sequence() == written,
                    "{}",
                    tr("clipboard.error.clipboard_changed")
                );
                Ok(())
            })?;
            self.last = Some((t.expected_seq, written));
        }
        Ok(())
    }
}

fn send_paste(check: impl FnOnce() -> Result<()>) -> Result<()> {
    let held_ctrl = unsafe { GetAsyncKeyState(0x11) } < 0;
    let modifiers: Vec<u16> = [0xa0, 0xa1, 0xa4, 0xa5, 0x5b, 0x5c]
        .into_iter()
        .filter(|key| unsafe { GetAsyncKeyState(*key as i32) } < 0)
        .collect();
    let sequence = paste_key_sequence(held_ctrl, &modifiers);
    let inputs: Vec<Input> = sequence
        .iter()
        .map(|(vk, up)| Input {
            kind: 1,
            data: InputData {
                keyboard: KeyboardInput {
                    vk: *vk,
                    scan: 0,
                    flags: if *up { 2 } else { 0 },
                    time: 0,
                    extra: 0,
                },
            },
        })
        .collect();
    check()?;
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<Input>() as i32,
        )
    };
    if sent != inputs.len() as u32 {
        // A partial batch must not strand synthetic Ctrl or V in the down state.
        let mut recovery = vec![Input {
            kind: 1,
            data: InputData {
                keyboard: KeyboardInput {
                    vk: 0x56,
                    scan: 0,
                    flags: 2,
                    time: 0,
                    extra: 0,
                },
            },
        }];
        if !held_ctrl {
            recovery.push(Input {
                kind: 1,
                data: InputData {
                    keyboard: KeyboardInput {
                        vk: 0x11,
                        scan: 0,
                        flags: 2,
                        time: 0,
                        extra: 0,
                    },
                },
            });
        }
        unsafe {
            SendInput(
                recovery.len() as u32,
                recovery.as_ptr(),
                size_of::<Input>() as i32,
            );
        }
        anyhow::bail!(tr("clipboard.error.input_blocked"));
    }
    Ok(())
}
/// VK values are kept platform-independent so the security-critical injection ordering is testable.
pub fn paste_key_sequence(held_ctrl: bool, held_modifiers: &[u16]) -> Vec<(u16, bool)> {
    let mut sequence = vec![(0x11, false)];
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
    fn queued_pastes_accept_only_the_last_own_write() {
        let mut writes = Writes::default();
        assert!(writes.matches(100, 100, || panic!(
            "no ownership query on a fresh snapshot"
        )));
        assert!(!writes.matches(100, 101, || true));
        writes.last = Some((100, 101));
        assert!(writes.matches(100, 101, || true));
        assert!(!writes.matches(100, 101, || false));
        assert!(!writes.matches(100, 102, || true));
        assert!(!writes.matches(99, 101, || true));
    }

    #[test]
    fn stale_input_stops_before_sending_keys() {
        let result = send_paste(|| anyhow::bail!("focus changed"));
        assert_eq!(result.unwrap_err().to_string(), "focus changed");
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
            vec![(0x11, false), (0x56, false), (0x56, true)]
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
