use crate::CapturedImage;
use anyhow::{Context, Result, ensure};
use std::{ffi::c_void, mem::MaybeUninit, path::Path, rc::Rc};
use windows::{
    Win32::{
        Foundation::{FreeLibrary, HMODULE},
        Media::MediaFoundation::*,
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
            LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
        },
    },
    core::{GUID, HRESULT, Interface, PCSTR, PCWSTR},
};

type Symbol = unsafe extern "system" fn() -> isize;
type Startup = unsafe extern "system" fn(u32, u32) -> HRESULT;
type Shutdown = unsafe extern "system" fn() -> HRESULT;
type Create = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
type CreateBuffer = unsafe extern "system" fn(u32, *mut *mut c_void) -> HRESULT;
type CreateAttributes = unsafe extern "system" fn(*mut *mut c_void, u32) -> HRESULT;
type CreateWriter =
    unsafe extern "system" fn(PCWSTR, *mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT;
type CreateReader = unsafe extern "system" fn(PCWSTR, *mut c_void, *mut *mut c_void) -> HRESULT;

pub struct ComApartment;
impl ComApartment {
    pub fn new() -> Result<Self> {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        Ok(Self)
    }
}
impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

struct Library(HMODULE);
impl Library {
    fn open(name: &str) -> Result<Self> {
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        Ok(Self(
            unsafe { LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .with_context(|| format!("load {name}; install the Windows Media Feature Pack"))?,
        ))
    }
    fn symbol(&self, name: &'static [u8]) -> Result<unsafe extern "system" fn() -> isize> {
        unsafe { GetProcAddress(self.0, PCSTR(name.as_ptr())) }
            .ok_or_else(|| anyhow::anyhow!("Media Foundation entrypoint unavailable"))
    }
}
impl Drop for Library {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.0);
        }
    }
}

/// Resolve MF lazily so Windows N/KN can still launch and use GIF/WebP recording.
pub struct MediaRuntime {
    shutdown: Option<Shutdown>,
    create_type: Create,
    create_sample: Create,
    create_buffer: CreateBuffer,
    create_attributes: CreateAttributes,
    create_writer: CreateWriter,
    create_reader: CreateReader,
    _platform: Library,
    _readwrite: Library,
}
impl MediaRuntime {
    pub fn load() -> Result<Rc<Self>> {
        let platform = Library::open("mfplat.dll")?;
        let readwrite = Library::open("mfreadwrite.dll")?;
        unsafe {
            let startup: Startup = std::mem::transmute(platform.symbol(b"MFStartup\0")?);
            let shutdown: Shutdown = std::mem::transmute(platform.symbol(b"MFShutdown\0")?);
            let mut runtime = Self {
                shutdown: None,
                create_type: std::mem::transmute::<Symbol, Create>(
                    platform.symbol(b"MFCreateMediaType\0")?,
                ),
                create_sample: std::mem::transmute::<Symbol, Create>(
                    platform.symbol(b"MFCreateSample\0")?,
                ),
                create_buffer: std::mem::transmute::<Symbol, CreateBuffer>(
                    platform.symbol(b"MFCreateMemoryBuffer\0")?,
                ),
                create_attributes: std::mem::transmute::<Symbol, CreateAttributes>(
                    platform.symbol(b"MFCreateAttributes\0")?,
                ),
                create_writer: std::mem::transmute::<Symbol, CreateWriter>(
                    readwrite.symbol(b"MFCreateSinkWriterFromURL\0")?,
                ),
                create_reader: std::mem::transmute::<Symbol, CreateReader>(
                    readwrite.symbol(b"MFCreateSourceReaderFromURL\0")?,
                ),
                _platform: platform,
                _readwrite: readwrite,
            };
            startup(MF_VERSION, MFSTARTUP_FULL).ok()?;
            runtime.shutdown = Some(shutdown);
            Ok(Rc::new(runtime))
        }
    }
    fn media_type(&self) -> Result<IMFMediaType> {
        unsafe {
            let mut raw = std::ptr::null_mut();
            (self.create_type)(&mut raw).ok()?;
            Ok(IMFMediaType::from_raw(raw))
        }
    }
    fn attributes(&self) -> Result<IMFAttributes> {
        unsafe {
            let mut raw = std::ptr::null_mut();
            (self.create_attributes)(&mut raw, 4).ok()?;
            Ok(IMFAttributes::from_raw(raw))
        }
    }
    fn sample_with<F>(
        &self,
        capacity: usize,
        time: i64,
        duration: i64,
        write: F,
    ) -> Result<IMFSample>
    where
        F: FnOnce(&mut [MaybeUninit<u8>]) -> Result<usize>,
    {
        let capacity_u32: u32 = capacity.try_into()?;
        let (sample, buffer) = unsafe {
            let mut raw_sample = std::ptr::null_mut();
            (self.create_sample)(&mut raw_sample).ok()?;
            let sample = IMFSample::from_raw(raw_sample);
            let mut raw_buffer = std::ptr::null_mut();
            (self.create_buffer)(capacity_u32, &mut raw_buffer).ok()?;
            let buffer = IMFMediaBuffer::from_raw(raw_buffer);
            (sample, buffer)
        };
        let written = write_locked_buffer(&buffer, capacity, write)?;
        let written_u32: u32 = written.try_into()?;
        unsafe {
            buffer.SetCurrentLength(written_u32)?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(duration)?;
        }
        Ok(sample)
    }
    fn sample(&self, bytes: &[u8], time: i64, duration: i64) -> Result<IMFSample> {
        self.sample_with(bytes.len(), time, duration, |dst| {
            // SAFETY: `dst` has length `bytes.len()` and does not overlap `bytes`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    dst.as_mut_ptr().cast::<u8>(),
                    bytes.len(),
                );
            }
            Ok(bytes.len())
        })
    }
    fn bgra_frame_sample(
        &self,
        image: &CapturedImage,
        time: i64,
        duration: i64,
    ) -> Result<IMFSample> {
        // VideoWriter checks dimensions before allocating. The copy verifies the
        // source length against the locked destination, including for direct calls.
        // MF RGB32 uses a positive bottom-up stride; captures are top-down BGRA.
        self.sample_with(image.pixels.len(), time, duration, |dst| {
            write_bottom_up_bgra(&image.pixels, image.width, image.height, dst)
        })
    }
}
impl Drop for MediaRuntime {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown {
            unsafe {
                let _ = shutdown();
            }
        }
    }
}

pub struct VideoWriter {
    writer: IMFSinkWriter,
    video: u32,
    audio: Option<u32>,
    width: u32,
    height: u32,
    runtime: Rc<MediaRuntime>,
}
impl VideoWriter {
    pub fn new(
        runtime: Rc<MediaRuntime>,
        path: &Path,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        audio: bool,
    ) -> Result<Self> {
        ensure!(
            width.is_multiple_of(2) && height.is_multiple_of(2),
            "H.264 dimensions must be even"
        );
        let url: Vec<u16> = path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(Some(0))
            .collect();
        unsafe {
            let attrs = runtime.attributes()?;
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
            attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
            let mut raw = std::ptr::null_mut();
            (runtime.create_writer)(
                PCWSTR(url.as_ptr()),
                std::ptr::null_mut(),
                attrs.as_raw(),
                &mut raw,
            )
            .ok()?;
            let writer = IMFSinkWriter::from_raw(raw);
            let output = runtime.media_type()?;
            set_video(&output, &MFVideoFormat_H264, width, height, fps)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            output.SetUINT32(&MF_MT_MAX_KEYFRAME_SPACING, fps)?;
            let video = writer.AddStream(&output)?;
            let input = runtime.media_type()?;
            set_video(&input, &MFVideoFormat_RGB32, width, height, fps)?;
            input.SetUINT32(&MF_MT_DEFAULT_STRIDE, width * 4)?;
            writer.SetInputMediaType(video, &input, None)?;
            let audio = if audio {
                let output = runtime.media_type()?;
                set_audio(&output, &MFAudioFormat_AAC)?;
                output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?;
                output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                output.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
                let stream = writer.AddStream(&output)?;
                let input = runtime.media_type()?;
                set_audio(&input, &MFAudioFormat_PCM)?;
                input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
                input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 192_000)?;
                writer.SetInputMediaType(stream, &input, None)?;
                Some(stream)
            } else {
                None
            };
            writer.BeginWriting()?;
            let mut codec = std::ptr::null_mut();
            writer.GetServiceForStream(video, &GUID::zeroed(), &ICodecAPI::IID, &mut codec)?;
            let codec = ICodecAPI::from_raw(codec);
            let gop = windows::Win32::System::Variant::VARIANT::from(fps);
            codec
                .SetValue(&CODECAPI_AVEncMPVGOPSize, &gop)
                .context("configure H.264 keyframes at most one second apart")?;
            Ok(Self {
                writer,
                video,
                audio,
                width,
                height,
                runtime,
            })
        }
    }
    pub fn frame(&self, image: &CapturedImage, time: i64, duration: i64) -> Result<()> {
        validate_frame_image(self.width, self.height, image)?;
        let sample = self.runtime.bgra_frame_sample(image, time, duration)?;
        unsafe {
            self.writer.WriteSample(self.video, &sample)?;
        }
        Ok(())
    }
    pub fn audio(&self, samples: &[f32], time: i64) -> Result<()> {
        let Some(stream) = self.audio else {
            return Ok(());
        };
        let bytes: Vec<u8> = samples
            .iter()
            .flat_map(|v| ((v.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes())
            .collect();
        let duration = samples.len() as i64 / 2 * 10_000_000 / 48_000;
        let sample = self.runtime.sample(&bytes, time, duration)?;
        unsafe {
            self.writer.WriteSample(stream, &sample)?;
        }
        Ok(())
    }
    pub fn finish(self) -> Result<()> {
        unsafe {
            self.writer.Finalize()?;
        }
        Ok(())
    }
}

unsafe fn set_video(
    media: &IMFMediaType,
    subtype: &GUID,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<()> {
    unsafe {
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        media.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        media.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(width) << 32) | u64::from(height),
        )?;
        media.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps) << 32) | 1)?;
        media.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
    }
    Ok(())
}
unsafe fn set_audio(media: &IMFMediaType, subtype: &GUID) -> Result<()> {
    unsafe {
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        media.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        media.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
        media.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)?;
        media.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
    }
    Ok(())
}

// Media Foundation RGB32 has an unused fourth byte. Make it opaque while
// the row is still in cache instead of walking the full frame a second time.
fn append_rgb32_row(pixels: &mut Vec<u8>, row: &[u8]) {
    let offset = pixels.len();
    pixels.extend_from_slice(row);
    for pixel in pixels[offset..].as_chunks_mut::<4>().0 {
        pixel[3] = 255;
    }
}

pub struct VideoReader {
    reader: IMFSourceReader,
    width: u32,
    height: u32,
    _runtime: Rc<MediaRuntime>,
}
impl VideoReader {
    pub fn new(runtime: Rc<MediaRuntime>, path: &Path, width: u32, height: u32) -> Result<Self> {
        let url: Vec<u16> = path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(Some(0))
            .collect();
        unsafe {
            let attrs = runtime.attributes()?;
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            let mut raw = std::ptr::null_mut();
            (runtime.create_reader)(PCWSTR(url.as_ptr()), attrs.as_raw(), &mut raw).ok()?;
            let reader = IMFSourceReader::from_raw(raw);
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)?;
            let media = runtime.media_type()?;
            media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            media.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            reader.SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                None,
                &media,
            )?;
            Ok(Self {
                reader,
                width,
                height,
                _runtime: runtime,
            })
        }
    }
    pub fn next(&self) -> Result<Option<(i64, CapturedImage)>> {
        unsafe {
            loop {
                let mut flags = 0;
                let mut time = 0;
                let mut sample = None;
                self.reader.ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut time),
                    Some(&mut sample),
                )?;
                if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                    return Ok(None);
                }
                if let Some(sample) = sample {
                    let buffer = sample.ConvertToContiguousBuffer()?;
                    let mut pixels =
                        Vec::with_capacity(self.width as usize * self.height as usize * 4);
                    if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>() {
                        let mut scan = std::ptr::null_mut();
                        let mut pitch = 0;
                        buffer2d.Lock2D(&mut scan, &mut pitch)?;
                        for y in 0..self.height as usize {
                            let row = std::slice::from_raw_parts(
                                scan.offset(y as isize * pitch as isize),
                                self.width as usize * 4,
                            );
                            append_rgb32_row(&mut pixels, row);
                        }
                        buffer2d.Unlock2D()?;
                    } else {
                        let media = self
                            .reader
                            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)?;
                        let stride = media
                            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                            .unwrap_or(self.width * 4) as i32;
                        let mut data = std::ptr::null_mut();
                        let mut len = 0;
                        buffer.Lock(&mut data, None, Some(&mut len))?;
                        let required = stride.unsigned_abs() as usize * self.height as usize;
                        if required > len as usize {
                            buffer.Unlock()?;
                            anyhow::bail!("decoded video buffer is shorter than its stride");
                        }
                        for y in 0..self.height as usize {
                            let source_y = if stride >= 0 {
                                self.height as usize - 1 - y
                            } else {
                                y
                            };
                            let row = std::slice::from_raw_parts(
                                data.add(source_y * stride.unsigned_abs() as usize),
                                self.width as usize * 4,
                            );
                            append_rgb32_row(&mut pixels, row);
                        }
                        buffer.Unlock()?;
                    }
                    return Ok(Some((
                        time,
                        CapturedImage {
                            width: self.width,
                            height: self.height,
                            pixels,
                        },
                    )));
                }
            }
        }
    }
}

trait MediaBufferLock {
    unsafe fn lock_raw(&self) -> Result<(*mut u8, usize)>;
    unsafe fn unlock_raw(&self) -> Result<()>;
}

impl MediaBufferLock for IMFMediaBuffer {
    unsafe fn lock_raw(&self) -> Result<(*mut u8, usize)> {
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut max_len = 0u32;
        unsafe {
            self.Lock(&mut ptr, Some(&mut max_len), None)?;
        }
        Ok((ptr, max_len as usize))
    }

    unsafe fn unlock_raw(&self) -> Result<()> {
        unsafe {
            self.Unlock()?;
        }
        Ok(())
    }
}

struct LockedMediaBuffer<'a, B: MediaBufferLock + ?Sized> {
    buffer: &'a B,
    ptr: *mut u8,
    max_len: usize,
    unlocked: bool,
}

impl<'a, B: MediaBufferLock + ?Sized> LockedMediaBuffer<'a, B> {
    fn lock(buffer: &'a B) -> Result<Self> {
        let (ptr, max_len) = unsafe { buffer.lock_raw() }?;
        Ok(Self {
            buffer,
            ptr,
            max_len,
            unlocked: false,
        })
    }

    fn as_uninit_slice_mut(&mut self, len: usize) -> Result<&mut [MaybeUninit<u8>]> {
        ensure!(
            len <= self.max_len && len <= isize::MAX as usize,
            "Media Foundation buffer capacity is smaller than requested"
        );
        if len == 0 {
            return Ok(&mut []);
        }
        ensure!(
            !self.ptr.is_null(),
            "Media Foundation buffer lock returned null"
        );
        // SAFETY: `lock_raw` guarantees `ptr` points to at least `max_len >= len` writable bytes
        // until `unlock_raw`, and `MaybeUninit<u8>` allows uninitialized memory.
        Ok(unsafe { std::slice::from_raw_parts_mut(self.ptr.cast::<MaybeUninit<u8>>(), len) })
    }

    fn unlock(mut self) -> Result<()> {
        self.unlocked = true;
        unsafe { self.buffer.unlock_raw() }
    }
}

impl<B: MediaBufferLock + ?Sized> Drop for LockedMediaBuffer<'_, B> {
    fn drop(&mut self) {
        if !self.unlocked {
            let _ = unsafe { self.buffer.unlock_raw() };
        }
    }
}

fn write_locked_buffer<B, F>(buffer: &B, capacity: usize, write: F) -> Result<usize>
where
    B: MediaBufferLock + ?Sized,
    F: FnOnce(&mut [MaybeUninit<u8>]) -> Result<usize>,
{
    let mut locked = LockedMediaBuffer::lock(buffer)?;
    let dst = locked.as_uninit_slice_mut(capacity)?;
    let written = write(dst)?;
    ensure!(
        written <= capacity,
        "written Media Foundation sample length exceeds buffer capacity"
    );
    locked.unlock()?;
    Ok(written)
}

fn bgra_byte_len(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 {
        return None;
    }
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
}

fn validate_frame_image(width: u32, height: u32, image: &CapturedImage) -> Result<()> {
    ensure!(
        image.width == width
            && image.height == height
            && bgra_byte_len(width, height) == Some(image.pixels.len()),
        "encoder frame dimensions changed"
    );
    Ok(())
}

fn write_bottom_up_bgra(
    src: &[u8],
    width: u32,
    height: u32,
    dst: &mut [MaybeUninit<u8>],
) -> Result<usize> {
    let total = bgra_byte_len(width, height)
        .filter(|&len| len == src.len())
        .ok_or_else(|| anyhow::anyhow!("invalid BGRA frame dimensions or byte length"))?;
    ensure!(
        dst.len() >= total,
        "target media buffer is smaller than BGRA frame"
    );
    let row_bytes = width as usize * 4;
    for (dst_row, src_row) in src.chunks_exact(row_bytes).rev().enumerate() {
        let dst_offset = dst_row * row_bytes;
        // SAFETY: `dst` has at least `total == height * row_bytes` bytes, `src_row` has
        // `row_bytes` bytes, and `src`/`dst` are non-overlapping slices.
        unsafe {
            std::ptr::copy_nonoverlapping(
                src_row.as_ptr(),
                dst.as_mut_ptr().add(dst_offset).cast::<u8>(),
                row_bytes,
            );
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, UnsafeCell};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    struct FakeBuffer {
        storage: UnsafeCell<Vec<MaybeUninit<u8>>>,
        locks: Cell<usize>,
        unlocks: Cell<usize>,
        fail_lock: bool,
        fail_unlock: bool,
    }

    impl FakeBuffer {
        fn new(len: usize) -> Self {
            Self {
                storage: UnsafeCell::new(vec![MaybeUninit::uninit(); len]),
                locks: Cell::new(0),
                unlocks: Cell::new(0),
                fail_lock: false,
                fail_unlock: false,
            }
        }
    }

    impl MediaBufferLock for FakeBuffer {
        unsafe fn lock_raw(&self) -> Result<(*mut u8, usize)> {
            if self.fail_lock {
                anyhow::bail!("lock failed");
            }
            self.locks.set(self.locks.get() + 1);
            // SAFETY: single-threaded test buffer with no concurrent access while locked.
            let storage = unsafe { &mut *self.storage.get() };
            Ok((storage.as_mut_ptr().cast::<u8>(), storage.len()))
        }

        unsafe fn unlock_raw(&self) -> Result<()> {
            self.unlocks.set(self.unlocks.get() + 1);
            if self.fail_unlock {
                anyhow::bail!("unlock failed");
            }
            Ok(())
        }
    }

    fn synthetic_bgra(width: u32, height: u32) -> (Vec<u8>, Vec<u8>) {
        let mut src = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                src.extend_from_slice(&[
                    (x * 10 + 1) as u8,
                    (y * 50 + 2) as u8,
                    ((y * width + x) * 7 + 3) as u8,
                    200 + (x + y) as u8,
                ]);
            }
        }
        let row = width as usize * 4;
        let mut expected = Vec::with_capacity(src.len());
        for y in (0..height as usize).rev() {
            expected.extend_from_slice(&src[y * row..(y + 1) * row]);
        }
        (src, expected)
    }

    #[test]
    fn rgb32_rows_keep_color_order_and_ignore_unused_alpha() {
        let mut result = Vec::new();
        append_rgb32_row(&mut result, &[1, 2, 3, 0, 4, 5, 6, 178]);
        append_rgb32_row(&mut result, &[7, 8, 9, 255, 10, 11, 12, 64]);
        assert_eq!(
            result,
            [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
        );
    }

    #[test]
    fn bottom_up_bgra_reverses_non_square_rows_byte_for_byte() {
        let (width, height) = (5, 3);
        let (src, expected) = synthetic_bgra(width, height);
        let mut dst = vec![MaybeUninit::<u8>::uninit(); src.len() + 8];
        let written = write_bottom_up_bgra(&src, width, height, &mut dst).unwrap();
        assert_eq!(written, src.len());
        let actual: Vec<u8> = dst[..written]
            .iter()
            .copied()
            .map(|b| unsafe { b.assume_init() })
            .collect();
        assert_eq!(actual, expected);
        let row = width as usize * 4;
        assert_eq!(&actual[..row], &src[2 * row..3 * row]);
        assert_eq!(&actual[2 * row..3 * row], &src[..row]);
    }

    #[test]
    fn bottom_up_bgra_rejects_invalid_dimensions_and_short_buffers() {
        let mut dst = vec![MaybeUninit::<u8>::uninit(); 24];
        assert!(write_bottom_up_bgra(&[], 0, 2, &mut dst).is_err());
        assert!(write_bottom_up_bgra(&[], 2, 0, &mut dst).is_err());
        assert!(write_bottom_up_bgra(&[], u32::MAX, u32::MAX, &mut dst).is_err());
        assert!(write_bottom_up_bgra(&[0u8; 23], 3, 2, &mut dst).is_err());
        let mut dst25 = [MaybeUninit::<u8>::uninit(); 25];
        assert!(write_bottom_up_bgra(&[0u8; 25], 3, 2, &mut dst25).is_err());
        assert!(write_bottom_up_bgra(&[0u8; 24], 3, 2, &mut dst[..23]).is_err());

        let valid = CapturedImage {
            width: 4,
            height: 2,
            pixels: vec![0u8; 32],
        };
        assert!(validate_frame_image(4, 2, &valid).is_ok());
        assert!(validate_frame_image(2, 2, &valid).is_err());
        assert!(validate_frame_image(4, 4, &valid).is_err());
        let short = CapturedImage {
            width: 4,
            height: 2,
            pixels: vec![0u8; 28],
        };
        assert!(validate_frame_image(4, 2, &short).is_err());
    }

    #[test]
    fn locked_buffer_unlocks_on_success_error_and_panic() {
        let (src, expected) = synthetic_bgra(3, 2);

        let ok_buf = FakeBuffer::new(src.len());
        let written = write_locked_buffer(&ok_buf, src.len(), |dst| {
            write_bottom_up_bgra(&src, 3, 2, dst)
        })
        .unwrap();
        assert_eq!(written, src.len());
        assert_eq!((ok_buf.locks.get(), ok_buf.unlocks.get()), (1, 1));
        let actual: Vec<u8> = unsafe { &*ok_buf.storage.get() }
            .iter()
            .copied()
            .map(|b| unsafe { b.assume_init() })
            .collect();
        assert_eq!(actual, expected);

        let err_buf = FakeBuffer::new(src.len());
        assert!(
            write_locked_buffer(&err_buf, src.len(), |_| anyhow::bail!("write error")).is_err()
        );
        assert_eq!((err_buf.locks.get(), err_buf.unlocks.get()), (1, 1));

        let panic_buf = FakeBuffer::new(src.len());
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _ = write_locked_buffer(&panic_buf, src.len(), |_| panic!("write panic"));
        }));
        assert!(panicked.is_err());
        assert_eq!((panic_buf.locks.get(), panic_buf.unlocks.get()), (1, 1));

        let short_buf = FakeBuffer::new(src.len() - 1);
        assert!(write_locked_buffer(&short_buf, src.len(), |_| Ok(src.len())).is_err());
        assert_eq!((short_buf.locks.get(), short_buf.unlocks.get()), (1, 1));

        let over_buf = FakeBuffer::new(src.len());
        assert!(write_locked_buffer(&over_buf, src.len(), |_| Ok(src.len() + 1)).is_err());
        assert_eq!((over_buf.locks.get(), over_buf.unlocks.get()), (1, 1));

        let mut fail_lock = FakeBuffer::new(src.len());
        fail_lock.fail_lock = true;
        assert!(write_locked_buffer(&fail_lock, src.len(), |_| Ok(0)).is_err());
        assert_eq!((fail_lock.locks.get(), fail_lock.unlocks.get()), (0, 0));

        let mut fail_unlock = FakeBuffer::new(src.len());
        fail_unlock.fail_unlock = true;
        assert!(write_locked_buffer(&fail_unlock, src.len(), |_| Ok(0)).is_err());
        assert_eq!((fail_unlock.locks.get(), fail_unlock.unlocks.get()), (1, 1));
    }

    #[test]
    fn mf_bgra_frame_sample_unlocks_sets_length_and_reads_back() {
        let runtime = MediaRuntime::load().expect("load Media Foundation runtime");
        let (width, height) = (4, 3);
        let (pixels, expected) = synthetic_bgra(width, height);
        let image = CapturedImage {
            width,
            height,
            pixels,
        };
        let time = 123_456i64;
        let duration = 333_333i64;
        let sample = runtime
            .bgra_frame_sample(&image, time, duration)
            .expect("create MF BGRA sample");
        unsafe {
            assert_eq!(sample.GetSampleTime().unwrap(), time);
            assert_eq!(sample.GetSampleDuration().unwrap(), duration);
            let buffer = sample.ConvertToContiguousBuffer().unwrap();
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut current_len = 0u32;
            buffer
                .Lock(&mut data, None, Some(&mut current_len))
                .expect("re-lock unlocked MF buffer");
            let readback = if current_len > 0 {
                std::slice::from_raw_parts(data, current_len as usize).to_vec()
            } else {
                Vec::new()
            };
            buffer.Unlock().expect("unlock MF buffer after readback");
            assert_eq!(current_len as usize, expected.len());
            assert_eq!(readback, expected);
        }

        let bad = CapturedImage {
            width,
            height,
            pixels: vec![0u8; expected.len() - 4],
        };
        assert!(runtime.bgra_frame_sample(&bad, time, duration).is_err());

        let mut raw = std::ptr::null_mut();
        unsafe {
            (runtime.create_buffer)(expected.len() as u32, &mut raw)
                .ok()
                .unwrap();
        }
        let buffer = unsafe { IMFMediaBuffer::from_raw(raw) };
        assert!(
            write_locked_buffer(&buffer, expected.len(), |_| anyhow::bail!("write failed"))
                .is_err()
        );
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _ = write_locked_buffer(&buffer, expected.len(), |_| panic!("write panic"));
        }));
        assert!(panicked.is_err());
        unsafe {
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut current_len = 99u32;
            buffer
                .Lock(&mut data, None, Some(&mut current_len))
                .expect("lock MF buffer after error and panic");
            buffer.Unlock().expect("unlock MF buffer");
            assert_eq!(current_len, 0);
        }
    }
}
