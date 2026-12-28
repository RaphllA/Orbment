use crate::i18n::tr;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, RwLock};
use windows::{
    Foundation::IClosable,
    Globalization::Language,
    Graphics::Imaging::{
        BitmapAlphaMode, BitmapBuffer, BitmapBufferAccessMode, BitmapDecoder, BitmapPixelFormat,
        SoftwareBitmap,
    },
    Media::Ocr::OcrEngine as NativeOcrEngine,
    Storage::{FileAccessMode, StorageFile},
    Win32::System::WinRT::{
        IMemoryBufferByteAccess, RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize,
    },
    core::{HSTRING, Interface},
};

/// Implementations run synchronously on the caller's background worker. Only pure
/// data crosses the service boundary; native apartment-bound objects stay local.
pub trait OcrEngine: Send + Sync {
    /// Whether the engine's required local assets are available without loading it.
    fn is_ready(&self) -> bool {
        true
    }

    fn recognize(&self, image_path: &Path) -> Result<OcrResult>;

    /// Optional in-memory recognition for tightly packed top-down BGRA8 pixels.
    /// Engines that require a file path return `None` so callers fall back to `recognize`.
    fn recognize_bgra(&self, _width: u32, _height: u32, _bgra: &[u8]) -> Option<Result<OcrResult>> {
        None
    }
}

/// Decisions are separate from recognition; missing offline assets use Windows
/// OCR without prompting or starting a model download on a worker thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OcrDecision {
    ChooseEngine,
    WindowsNative,
    OfflineOnnx,
}

type OfflineSlot = Arc<RwLock<Option<Arc<dyn OcrEngine>>>>;

fn read_ready_offline(slot: &OfflineSlot) -> Option<Arc<dyn OcrEngine>> {
    let engine = slot.read().expect("OCR registration lock poisoned").clone();
    engine.filter(|engine| engine.is_ready())
}

// The clipboard holds its engine for a long time. Resolve the current
// offline registration only on errors, without keeping the model alive.
struct SmartFallbackOcr {
    primary: Arc<dyn OcrEngine>,
    offline: OfflineSlot,
}

impl SmartFallbackOcr {
    fn fallback(
        &self,
        error: anyhow::Error,
        run: impl FnOnce(&dyn OcrEngine) -> Option<Result<OcrResult>>,
    ) -> Result<OcrResult> {
        let Some(result) =
            read_ready_offline(&self.offline).and_then(|engine| run(engine.as_ref()))
        else {
            return Err(error.context("Windows 文字识别失败，离线模型不可用"));
        };
        result.with_context(|| format!("Windows 文字识别失败（{error:#}），离线重试也失败"))
    }
}

impl OcrEngine for SmartFallbackOcr {
    fn recognize(&self, image_path: &Path) -> Result<OcrResult> {
        self.primary
            .recognize(image_path)
            .or_else(|error| self.fallback(error, |engine| Some(engine.recognize(image_path))))
    }

    fn recognize_bgra(&self, width: u32, height: u32, bgra: &[u8]) -> Option<Result<OcrResult>> {
        let recognize = |engine: &dyn OcrEngine| engine.recognize_bgra(width, height, bgra);
        Some(recognize(self.primary.as_ref())?.or_else(|error| self.fallback(error, recognize)))
    }
}

#[derive(Default)]
pub struct OcrRouter {
    offline: OfflineSlot,
}

impl OcrRouter {
    pub fn register_offline(&self, engine: std::sync::Arc<dyn OcrEngine>) {
        *self
            .offline
            .write()
            .expect("OCR registration lock poisoned") = Some(engine);
    }

    pub fn unregister_offline(&self) {
        *self
            .offline
            .write()
            .expect("OCR registration lock poisoned") = None;
    }

    pub fn offline_ready(&self) -> bool {
        self.offline
            .read()
            .expect("OCR registration lock poisoned")
            .as_ref()
            .is_some_and(|engine| engine.is_ready())
    }

    /// Keep the decision and the exact engine checked together for this update only.
    pub fn select(
        &self,
        configured_tier: &str,
    ) -> Result<(OcrDecision, Option<std::sync::Arc<dyn OcrEngine>>)> {
        match configured_tier {
            "Ask" | "OfflineOnnx" => {
                let engine = self
                    .offline
                    .read()
                    .expect("OCR registration lock poisoned")
                    .clone();
                if let Some(engine) = engine.filter(|engine| engine.is_ready()) {
                    return Ok(if configured_tier == "Ask" {
                        (OcrDecision::ChooseEngine, None)
                    } else {
                        (OcrDecision::OfflineOnnx, Some(engine))
                    });
                }
            }
            "SmartOcr" => {
                return Ok((
                    OcrDecision::WindowsNative,
                    Some(Arc::new(SmartFallbackOcr {
                        primary: Arc::new(WindowsNativeOcr::default()),
                        offline: self.offline.clone(),
                    })),
                ));
            }
            "WindowsNative" => {}
            _ => anyhow::bail!("Invalid OCR tier: {configured_tier}"),
        }
        Ok((
            OcrDecision::WindowsNative,
            Some(std::sync::Arc::new(WindowsNativeOcr::default())),
        ))
    }

    /// Explicit extraction and privacy scans prefer the offline model in Smart mode.
    /// Background indexing and interactive text selection use select() directly.
    pub fn detailed_tier(tier: &str) -> &str {
        if tier == "SmartOcr" {
            "OfflineOnnx"
        } else {
            tier
        }
    }

    pub fn decision(&self, configured_tier: &str) -> Result<OcrDecision> {
        Ok(self.select(configured_tier)?.0)
    }

    /// The UI persists the user's choice before retrying.
    pub fn resolve(&self, configured_tier: &str) -> Result<std::sync::Arc<dyn OcrEngine>> {
        self.select(configured_tier)?
            .1
            .context(tr("ocr.choose_engine"))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct OcrBoundingBox {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl OcrBoundingBox {
    fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self {
            x,
            y,
            width: (self.x + self.width).max(other.x + other.width) - x,
            height: (self.y + self.height).max(other.y + other.height) - y,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct OcrWord {
    pub text: String,
    pub bounding_box: OcrBoundingBox,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct OcrLine {
    pub text: String,
    pub bounding_box: OcrBoundingBox,
    pub words: Vec<OcrWord>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct OcrResult {
    pub text: String,
    /// Coordinates are physical pixels in the decoded bitmap, with no resizing.
    pub lines: Vec<OcrLine>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct OcrLanguage {
    pub language_tag: String,
    pub display_name: String,
}

/// Construction is inert: Windows OCR is activated only when requested, even
/// when the vision module is disabled. `None` uses the Windows user languages.
#[derive(Clone, Debug, Default)]
pub struct WindowsNativeOcr {
    language: Option<String>,
}

impl WindowsNativeOcr {
    pub fn new(language: Option<String>) -> Self {
        Self { language }
    }

    pub fn available_languages() -> Result<Vec<OcrLanguage>> {
        let _apartment = OcrApartment::initialize()?;
        Self::installed_languages()
    }

    fn installed_languages() -> Result<Vec<OcrLanguage>> {
        NativeOcrEngine::AvailableRecognizerLanguages()
            .with_context(|| tr("ocr.language_detection_failed"))?
            .into_iter()
            .map(|language| {
                Ok(OcrLanguage {
                    language_tag: language.LanguageTag()?.to_string(),
                    display_name: language.DisplayName()?.to_string(),
                })
            })
            .collect()
    }

    fn create_engine(&self) -> Result<NativeOcrEngine> {
        let installed = Self::installed_languages()?;
        let tags = installed
            .iter()
            .map(|language| language.language_tag.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        ensure!(!installed.is_empty(), "{}", tr("ocr.language_pack_missing"));
        if let Some(tag) = &self.language {
            let language = Language::CreateLanguage(&HSTRING::from(tag))
                .with_context(|| format!("{}: {tag}", tr("ocr.invalid_language")))?;
            ensure!(
                NativeOcrEngine::IsLanguageSupported(&language)?,
                "{}: {tag}; [{tags}]",
                tr("ocr.language_pack_missing")
            );
            NativeOcrEngine::TryCreateFromLanguage(&language)
                .with_context(|| format!("{}: {tag}", tr("ocr.engine_creation_failed")))
        } else {
            NativeOcrEngine::TryCreateFromUserProfileLanguages()
                .with_context(|| format!("{}: [{tags}]", tr("ocr.user_language_pack_missing")))
        }
    }

    /// Recognize an already decoded bitmap on a background MTA thread. This does
    /// not take ownership or close the caller's bitmap.
    pub fn recognize_bitmap(&self, bitmap: &SoftwareBitmap) -> Result<OcrResult> {
        let _apartment = OcrApartment::initialize()?;
        let engine = self.create_engine()?;
        let width = u32::try_from(bitmap.PixelWidth()?)
            .with_context(|| tr("ocr.image_dimensions_unsupported"))?;
        let height = u32::try_from(bitmap.PixelHeight()?)
            .with_context(|| tr("ocr.image_dimensions_unsupported"))?;
        Self::check_dimensions(width, height)?;
        if bitmap.BitmapPixelFormat()? == BitmapPixelFormat::Bgra8
            && bitmap.BitmapAlphaMode()? == BitmapAlphaMode::Ignore
        {
            return Self::recognize_native(&engine, bitmap);
        }
        let converted = OwnedSoftwareBitmap(
            SoftwareBitmap::ConvertWithAlpha(
                bitmap,
                BitmapPixelFormat::Bgra8,
                BitmapAlphaMode::Ignore,
            )
            .with_context(|| tr("ocr.decode_failed"))?,
        );
        Self::recognize_native(&engine, &converted.0)
    }

    pub fn recognize_bgra_in_memory(
        &self,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> Result<OcrResult> {
        validate_bgra_input(width, height, bgra)?;
        let _apartment = OcrApartment::initialize()?;
        Self::check_dimensions(width, height)?;
        let bitmap = bgra_to_software_bitmap(width, height, bgra)?;
        self.recognize_bitmap(&bitmap.0)
    }

    fn check_dimensions(width: u32, height: u32) -> Result<()> {
        let maximum = NativeOcrEngine::MaxImageDimension().context("无法访问 Windows OCR 组件")?;
        ensure!(
            width > 0 && height > 0 && width <= maximum && height <= maximum,
            "{}: {width}x{height}; {maximum}",
            tr("ocr.image_dimensions_unsupported")
        );
        Ok(())
    }

    fn recognize_native(engine: &NativeOcrEngine, bitmap: &SoftwareBitmap) -> Result<OcrResult> {
        let result = engine
            .RecognizeAsync(bitmap)
            .with_context(|| tr("ocr.recognition_failed"))?
            .get()
            .with_context(|| tr("ocr.recognition_failed"))?;
        let mut lines = Vec::new();
        for line in result.Lines()? {
            let mut words = Vec::new();
            for word in line.Words()? {
                let rect = word.BoundingRect()?;
                words.push(OcrWord {
                    text: word.Text()?.to_string(),
                    bounding_box: OcrBoundingBox {
                        x: rect.X,
                        y: rect.Y,
                        width: rect.Width,
                        height: rect.Height,
                    },
                });
            }
            // Windows supplies word rectangles, not a line rectangle. The union
            // retains the original image coordinates, including interword gaps.
            let bounding_box = words
                .iter()
                .map(|word| word.bounding_box)
                .reduce(OcrBoundingBox::union)
                .unwrap_or_default();
            lines.push(OcrLine {
                text: line.Text()?.to_string(),
                bounding_box,
                words,
            });
        }
        Ok(OcrResult {
            text: result.Text()?.to_string(),
            lines,
        })
    }
}

impl OcrEngine for WindowsNativeOcr {
    fn recognize(&self, image_path: &Path) -> Result<OcrResult> {
        let _apartment = OcrApartment::initialize()?;
        let engine = self.create_engine()?;
        let path = std::path::absolute(image_path)
            .with_context(|| format!("{}: {}", tr("ocr.open_failed"), image_path.display()))?;
        let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path.as_os_str()))?
            .get()
            .with_context(|| format!("{}: {}", tr("ocr.open_failed"), path.display()))?;
        let stream = file.OpenAsync(FileAccessMode::Read)?.get()?;
        let decoder = BitmapDecoder::CreateAsync(&stream)?
            .get()
            .with_context(|| tr("ocr.decode_failed"))?;
        // Reject oversized decoded images before allocating their pixel buffer.
        Self::check_dimensions(decoder.PixelWidth()?, decoder.PixelHeight()?)?;
        let bitmap = OwnedSoftwareBitmap(
            decoder
                .GetSoftwareBitmapConvertedAsync(BitmapPixelFormat::Bgra8, BitmapAlphaMode::Ignore)?
                .get()
                .with_context(|| tr("ocr.decode_failed"))?,
        );
        Self::recognize_native(&engine, &bitmap.0)
    }

    fn recognize_bgra(&self, width: u32, height: u32, bgra: &[u8]) -> Option<Result<OcrResult>> {
        Some(self.recognize_bgra_in_memory(width, height, bgra))
    }
}

struct OwnedSoftwareBitmap(SoftwareBitmap);

impl Drop for OwnedSoftwareBitmap {
    fn drop(&mut self) {
        let _ = self.0.Close();
    }
}

fn validate_bgra_input(width: u32, height: u32, bgra: &[u8]) -> Result<(i32, i32, usize)> {
    ensure!(
        width > 0 && height > 0,
        "{}: {width}x{height}",
        tr("ocr.image_dimensions_unsupported")
    );
    let width_i32 = i32::try_from(width).context("Image width exceeds WinRT range")?;
    let height_i32 = i32::try_from(height).context("Image height exceeds WinRT range")?;
    let row_bytes = (width as usize)
        .checked_mul(4)
        .context("Image row size overflow")?;
    let expected = row_bytes
        .checked_mul(height as usize)
        .context("Image buffer size overflow")?;
    ensure!(
        bgra.len() == expected,
        "Invalid BGRA buffer length: got {}, expected {expected} ({width}x{height})",
        bgra.len()
    );
    Ok((width_i32, height_i32, row_bytes))
}

fn copy_bgra_to_plane(
    src: &[u8],
    width: u32,
    height: u32,
    dst: &mut [u8],
    start_index: i32,
    stride: i32,
) -> Result<()> {
    let (_, _, row_bytes) = validate_bgra_input(width, height, src)?;
    let start = usize::try_from(start_index).context("Invalid SoftwareBitmap plane start")?;
    let stride = usize::try_from(stride).context("Invalid SoftwareBitmap plane stride")?;
    let rows = height as usize;
    ensure!(stride >= row_bytes, "Invalid SoftwareBitmap buffer layout");
    let required = start
        .checked_add(
            rows.saturating_sub(1)
                .checked_mul(stride)
                .and_then(|value| value.checked_add(row_bytes))
                .context("SoftwareBitmap buffer size overflow")?,
        )
        .context("SoftwareBitmap buffer offset overflow")?;
    ensure!(
        required <= dst.len(),
        "SoftwareBitmap buffer smaller than image"
    );
    for (y, src_row) in src.chunks_exact(row_bytes).enumerate() {
        let offset = start + y * stride;
        dst[offset..offset + row_bytes].copy_from_slice(src_row);
    }
    Ok(())
}

fn copy_bgra_into_bitmap(
    bitmap: &SoftwareBitmap,
    width: u32,
    height: u32,
    bgra: &[u8],
) -> Result<()> {
    struct LockedBuffer(BitmapBuffer);
    impl Drop for LockedBuffer {
        fn drop(&mut self) {
            let _ = self.0.Close();
        }
    }

    struct ClosableGuard<T: Interface>(T);
    impl<T: Interface> Drop for ClosableGuard<T> {
        fn drop(&mut self) {
            if let Ok(closable) = self.0.cast::<IClosable>() {
                let _ = closable.Close();
            }
        }
    }

    let buffer = LockedBuffer(bitmap.LockBuffer(BitmapBufferAccessMode::Write)?);
    let plane = buffer.0.GetPlaneDescription(0)?;
    let reference = ClosableGuard(buffer.0.CreateReference()?);
    let access: IMemoryBufferByteAccess = reference.0.cast()?;
    let mut data = std::ptr::null_mut();
    let mut capacity = 0u32;
    unsafe {
        access.GetBuffer(&mut data, &mut capacity)?;
    }
    ensure!(!data.is_null(), "Invalid SoftwareBitmap buffer layout");
    let dst = unsafe { std::slice::from_raw_parts_mut(data, capacity as usize) };
    copy_bgra_to_plane(bgra, width, height, dst, plane.StartIndex, plane.Stride)
}

fn bgra_to_software_bitmap(width: u32, height: u32, bgra: &[u8]) -> Result<OwnedSoftwareBitmap> {
    let (width_i32, height_i32, _) = validate_bgra_input(width, height, bgra)?;
    let bitmap = OwnedSoftwareBitmap(
        SoftwareBitmap::CreateWithAlpha(
            BitmapPixelFormat::Bgra8,
            width_i32,
            height_i32,
            BitmapAlphaMode::Ignore,
        )
        .with_context(|| tr("ocr.decode_failed"))?,
    );
    copy_bgra_into_bitmap(&bitmap.0, width, height, bgra)?;
    Ok(bitmap)
}

struct OcrApartment;

impl OcrApartment {
    fn initialize() -> Result<Self> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
            .with_context(|| tr("ocr.background_thread_required"))?;
        Ok(Self)
    }
}

impl Drop for OcrApartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct OfflineEngine(Arc<AtomicBool>);

    impl OcrEngine for OfflineEngine {
        fn is_ready(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }

        fn recognize(&self, _: &Path) -> Result<OcrResult> {
            Ok(OcrResult::default())
        }
    }

    #[test]
    fn smart_ocr_retries_only_errors_with_current_engine_and_same_input() {
        struct Stub(&'static str);
        impl OcrEngine for Stub {
            fn recognize(&self, path: &Path) -> Result<OcrResult> {
                assert_eq!(path, Path::new("abc.png"));
                ensure!(self.0 != "missing", "no OCR component");
                Ok(OcrResult {
                    text: self.0.into(),
                    lines: Vec::new(),
                })
            }
            fn recognize_bgra(&self, w: u32, h: u32, b: &[u8]) -> Option<Result<OcrResult>> {
                assert_eq!((w, h), (1, 1));
                assert_eq!(b, [1, 2, 3, 255]);
                Some(self.recognize(Path::new("abc.png")))
            }
        }
        let router = OcrRouter::default();
        let mut smart = SmartFallbackOcr {
            primary: Arc::new(Stub("missing")),
            offline: router.offline.clone(),
        };
        let path = Path::new("abc.png");
        assert!(smart.recognize(path).is_err());
        router.register_offline(Arc::new(Stub("offline")));
        assert_eq!(smart.recognize(path).unwrap().text, "offline");
        assert_eq!(
            smart
                .recognize_bgra(1, 1, &[1, 2, 3, 255])
                .unwrap()
                .unwrap()
                .text,
            "offline"
        );
        smart.primary = Arc::new(Stub(""));
        assert_eq!(smart.recognize(path).unwrap().text, "");
        router.unregister_offline();
        smart.primary = Arc::new(Stub("missing"));
        assert!(smart.recognize(path).is_err());
    }

    #[test]
    fn missing_offline_assets_fall_back_without_prompting() {
        let router = OcrRouter::default();
        for tier in ["Ask", "OfflineOnnx"] {
            assert_eq!(router.decision(tier).unwrap(), OcrDecision::WindowsNative);
            assert!(router.resolve(tier).is_ok());
        }
        let ready = Arc::new(AtomicBool::new(false));
        let engine: Arc<dyn OcrEngine> = Arc::new(OfflineEngine(ready.clone()));
        router.register_offline(engine.clone());
        for tier in ["Ask", "OfflineOnnx"] {
            assert_eq!(router.decision(tier).unwrap(), OcrDecision::WindowsNative);
            assert!(router.resolve(tier).is_ok());
        }
        ready.store(true, Ordering::Relaxed);
        assert_eq!(router.decision("Ask").unwrap(), OcrDecision::ChooseEngine);
        assert!(router.resolve("Ask").is_err());
        assert_eq!(
            router.decision("OfflineOnnx").unwrap(),
            OcrDecision::OfflineOnnx
        );
        assert!(Arc::ptr_eq(
            &router.resolve("OfflineOnnx").unwrap(),
            &engine
        ));
        router.unregister_offline();
        assert_eq!(
            router.decision("OfflineOnnx").unwrap(),
            OcrDecision::WindowsNative
        );
        assert!(router.decision("invalid").is_err());
    }

    #[test]
    fn default_recognize_bgra_returns_none_for_path_only_engines() {
        let engine = OfflineEngine(Arc::new(AtomicBool::new(true)));
        assert!(engine.recognize_bgra(1, 1, &[1, 2, 3, 255]).is_none());
    }

    #[test]
    fn copy_bgra_to_plane_respects_start_offset_stride_and_rejects_invalid_layouts() {
        let src: Vec<u8> = (1_u8..=16).collect();
        let mut dst = [0xAA_u8; 24];
        copy_bgra_to_plane(&src, 2, 2, &mut dst, 4, 12).unwrap();
        assert_eq!(&dst[0..4], &[0xAA; 4]);
        assert_eq!(&dst[4..12], &src[0..8]);
        assert_eq!(&dst[12..16], &[0xAA; 4]);
        assert_eq!(&dst[16..24], &src[8..16]);

        let mut exact = [0_u8; 16];
        assert!(copy_bgra_to_plane(&src, 0, 2, &mut exact, 0, 8).is_err());
        assert!(copy_bgra_to_plane(&src[..12], 2, 2, &mut exact, 0, 8).is_err());
        assert!(copy_bgra_to_plane(&src, 2, 2, &mut exact, -1, 8).is_err());
        assert!(copy_bgra_to_plane(&src, 2, 2, &mut exact, 0, 4).is_err());
        assert!(copy_bgra_to_plane(&src, 2, 2, &mut exact[..15], 0, 8).is_err());
    }

    #[test]
    fn windows_native_ocr_validates_bgra_input_and_creates_software_bitmap_on_mta() {
        let ocr = WindowsNativeOcr::default();
        assert!(ocr.recognize_bgra(0, 1, &[]).unwrap().is_err());
        assert!(ocr.recognize_bgra(2, 2, &[0; 12]).unwrap().is_err());

        std::thread::spawn(|| -> Result<()> {
            let _apartment = OcrApartment::initialize()?;
            let pixels = [10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255];
            let bitmap = bgra_to_software_bitmap(3, 1, &pixels)?;
            assert_eq!(bitmap.0.PixelWidth()?, 3);
            assert_eq!(bitmap.0.PixelHeight()?, 1);
            assert_eq!(bitmap.0.BitmapPixelFormat()?, BitmapPixelFormat::Bgra8);
            assert_eq!(bitmap.0.BitmapAlphaMode()?, BitmapAlphaMode::Ignore);
            Ok(())
        })
        .join()
        .unwrap()
        .unwrap();
    }
}
