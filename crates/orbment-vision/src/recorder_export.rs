use super::{EffectOptions, ExportFormat, RecordedSession, TICKS_PER_SECOND, TrimRange, effects};
#[cfg(windows)]
use super::{audio, media};
use crate::CapturedImage;
use anyhow::{Context, Result, ensure};
use image::{ExtendedColorType, codecs::webp::WebPEncoder};
use std::{
    fs::{self, File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

fn rgba(image: &CapturedImage) -> Result<Vec<u8>> {
    ensure!(
        image.pixels.len() as u64 == u64::from(image.width) * u64::from(image.height) * 4,
        "invalid export BGRA image"
    );
    let mut output = image.pixels.clone();
    for pixel in output.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        pixel[3] = 255;
    }
    Ok(output)
}

pub fn write_still_webp(path: &Path, image: &CapturedImage) -> Result<()> {
    let file = File::create(path)?;
    WebPEncoder::new_lossless(file).encode(
        &rgba(image)?,
        image.width,
        image.height,
        ExtendedColorType::Rgba8,
    )?;
    Ok(())
}
fn read_still(path: &Path) -> Result<CapturedImage> {
    let decoded = image::open(path)?.to_rgba8();
    let (width, height) = decoded.dimensions();
    let mut pixels = decoded.into_raw();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Ok(CapturedImage {
        width,
        height,
        pixels,
    })
}

#[cfg(windows)]
trait SegmentSource {
    type Reader;
    fn open(&mut self, path: &Path, width: u32, height: u32) -> Result<Self::Reader>;
    fn next(reader: &mut Self::Reader) -> Result<Option<(i64, CapturedImage)>>;
}

#[cfg(windows)]
struct MediaSegmentSource {
    runtime: Option<std::rc::Rc<media::MediaRuntime>>,
}
#[cfg(windows)]
impl MediaSegmentSource {
    fn new() -> Self {
        Self { runtime: None }
    }
}
#[cfg(windows)]
impl SegmentSource for MediaSegmentSource {
    type Reader = media::VideoReader;
    fn open(&mut self, path: &Path, width: u32, height: u32) -> Result<Self::Reader> {
        let runtime = match &self.runtime {
            Some(runtime) => runtime.clone(),
            None => {
                let loaded = media::MediaRuntime::load()?;
                self.runtime = Some(loaded.clone());
                loaded
            }
        };
        media::VideoReader::new(runtime, path, width, height)
    }
    fn next(reader: &mut Self::Reader) -> Result<Option<(i64, CapturedImage)>> {
        reader.next()
    }
}

#[cfg(windows)]
struct SegmentDecoder<S: SegmentSource> {
    source: S,
    session_dir: Option<PathBuf>,
    reader: Option<S::Reader>,
    segment: Option<usize>,
    current: Option<(i64, CapturedImage)>,
    pending: Option<(i64, CapturedImage)>,
    next_pts: Option<i64>,
    at_first_frame: bool,
    ended: bool,
    still: Option<(usize, CapturedImage)>,
}
#[cfg(windows)]
impl<S: SegmentSource> SegmentDecoder<S> {
    fn new(source: S) -> Self {
        Self {
            source,
            session_dir: None,
            reader: None,
            segment: None,
            current: None,
            pending: None,
            next_pts: None,
            at_first_frame: false,
            ended: false,
            still: None,
        }
    }
    fn clear_state(&mut self) {
        self.reader = None;
        self.segment = None;
        self.current = None;
        self.pending = None;
        self.next_pts = None;
        self.at_first_frame = false;
        self.ended = false;
        self.still = None;
    }
    /// Close the active segment file handle while retaining the last decoded frame's validity range
    /// so paused effect edits at the same frame do not reopen the video file.
    fn release_handles(&mut self) {
        self.reader = None;
        if let Some((pts, _)) = self.pending.take() {
            self.next_pts = Some(pts);
        }
    }
    fn reset(&mut self) {
        self.clear_state();
        self.session_dir = None;
    }
    fn at(&mut self, session: &RecordedSession, time: i64) -> Result<CapturedImage> {
        let dir = session.directory.path.as_path();
        if self.session_dir.as_deref() != Some(dir) {
            self.clear_state();
            self.session_dir = Some(dir.to_path_buf());
        }
        let manifest = &session.manifest;
        if manifest.segments.is_empty() {
            let index = manifest
                .still_frames
                .partition_point(|frame| frame.time_100ns <= time)
                .saturating_sub(1);
            if let Some((cached, image)) = &self.still
                && *cached == index
            {
                return Ok(image.clone());
            }
            let frame = manifest
                .still_frames
                .get(index)
                .context("recording contains no video frames")?;
            let image = read_still(&session.directory.path.join(&frame.file))?;
            self.still = Some((index, image.clone()));
            return Ok(image);
        }
        let index = manifest
            .segments
            .partition_point(|segment| segment.start_100ns <= time)
            .saturating_sub(1);
        let segment = &manifest.segments[index];
        let relative = time - segment.start_100ns;
        if self.reader.is_none()
            && self.segment == Some(index)
            && let Some((at, image)) = &self.current
            && (*at <= relative || self.at_first_frame)
            && (self.ended || self.next_pts.is_some_and(|next| relative < next))
        {
            return Ok(image.clone());
        }
        let need_open = self.reader.is_none()
            || self.segment != Some(index)
            || self
                .current
                .as_ref()
                .is_some_and(|(at, _)| *at > relative && !self.at_first_frame);
        if need_open {
            // Release any prior segment handle before opening the next one.
            self.clear_state();
            let path = session.directory.path.join(&segment.file);
            self.reader = Some(self.source.open(&path, manifest.width, manifest.height)?);
            self.segment = Some(index);
        }
        loop {
            if self.pending.is_none() && !self.ended {
                let reader = self.reader.as_mut().context("video reader missing")?;
                match S::next(reader) {
                    Ok(next) => {
                        self.ended = next.is_none();
                        self.next_pts = next.as_ref().map(|(at, _)| *at);
                        self.pending = next;
                    }
                    Err(error) => {
                        self.clear_state();
                        return Err(error);
                    }
                }
            }
            let accept = self
                .pending
                .as_ref()
                .is_some_and(|(at, _)| self.current.is_none() || *at <= relative);
            if accept {
                self.at_first_frame = self.current.is_none();
                self.current = self.pending.take();
            } else {
                break;
            }
        }
        let Some((_, image)) = self.current.as_ref() else {
            self.clear_state();
            anyhow::bail!("video segment has no decodable frames");
        };
        Ok(image.clone())
    }
}

#[cfg(windows)]
pub(super) struct FrameDecoder {
    inner: SegmentDecoder<MediaSegmentSource>,
}
#[cfg(windows)]
impl FrameDecoder {
    pub(super) fn new() -> Self {
        Self {
            inner: SegmentDecoder::new(MediaSegmentSource::new()),
        }
    }
    pub(super) fn at(&mut self, session: &RecordedSession, time: i64) -> Result<CapturedImage> {
        self.inner.at(session, time)
    }
    pub(super) fn release_handles(&mut self) {
        self.inner.release_handles();
    }
    pub(super) fn reset(&mut self) {
        self.inner.reset();
    }
}
#[cfg(windows)]
pub fn read_frame(session: &RecordedSession, time: i64) -> Result<CapturedImage> {
    FrameDecoder::new().at(session, time)
}

/// Only a newly-created destination can be removed on error; user files are never overwritten.
struct ExportDestination {
    path: PathBuf,
    committed: bool,
}
impl Drop for ExportDestination {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}
pub(super) fn validate_destination(path: &Path, session: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure!(
        !fs::canonicalize(parent)?.starts_with(fs::canonicalize(session)?),
        "export must be outside the temporary recording directory"
    );
    Ok(())
}

#[cfg(windows)]
pub fn export(
    session: &RecordedSession,
    path: &Path,
    format: ExportFormat,
    trim: TrimRange,
    options: &EffectOptions,
    cancel: &AtomicBool,
) -> Result<()> {
    let _com = media::ComApartment::new()?;
    validate_destination(path, &session.directory.path)?;
    let reservation = OpenOptions::new().create_new(true).write(true).open(path)?;
    let mut destination = ExportDestination {
        path: path.to_owned(),
        committed: false,
    };
    let duration = trim.end_100ns - trim.start_100ns;
    let manifest = &session.manifest;
    // Browsers lengthen <=10ms animation frames; sample both image formats at <=50fps.
    let fps = match format {
        ExportFormat::Mp4 => manifest.fps,
        ExportFormat::Gif | ExportFormat::WebP => manifest.fps.min(50),
    };
    let scaled = i128::from(duration) * i128::from(fps);
    let frames = if format == ExportFormat::Mp4 {
        (scaled + i128::from(TICKS_PER_SECOND) - 1) / i128::from(TICKS_PER_SECOND)
    } else {
        // Spread the trimmed remainder across frames instead of ending with a <=10ms tail.
        (scaled / i128::from(TICKS_PER_SECOND)).max(1)
    };
    let mut decoder = FrameDecoder::new();
    let mut mixer = audio::TrackMixer::open(
        &session.directory.path,
        options.system_audio_gain,
        options.microphone_gain,
    )?;
    let mut video = None;
    let mut gif = None;
    let mut webp = None;
    match format {
        ExportFormat::Mp4 => {
            drop(reservation);
            video = Some(media::VideoWriter::new(
                media::MediaRuntime::load()?,
                path,
                manifest.width,
                manifest.height,
                fps,
                manifest.bitrate,
                mixer.has_audio(),
            )?);
        }
        ExportFormat::Gif => {
            let mut encoder = image::codecs::gif::GifEncoder::new_with_speed(reservation, 10);
            encoder.set_repeat(image::codecs::gif::Repeat::Infinite)?;
            gif = Some(encoder);
        }
        ExportFormat::WebP => {
            webp = Some(AnimatedWebP::new(
                reservation,
                manifest.width,
                manifest.height,
            )?);
        }
    }
    for index in 0..frames as i64 {
        ensure!(
            !cancel.load(Ordering::Acquire),
            "recording export cancelled"
        );
        let (start, end) = if format == ExportFormat::Mp4 {
            (
                (i128::from(index) * i128::from(TICKS_PER_SECOND) / i128::from(fps)) as i64,
                ((i128::from(index + 1) * i128::from(TICKS_PER_SECOND) / i128::from(fps)) as i64)
                    .min(duration),
            )
        } else {
            (
                (i128::from(index) * i128::from(duration) / frames) as i64,
                (i128::from(index + 1) * i128::from(duration) / frames) as i64,
            )
        };
        let time = trim.start_100ns + start;
        let mut image = decoder.at(session, time)?;
        effects::compose(&mut image, &session.timeline.at(time, options), options)?;
        if let Some(writer) = &video {
            writer.frame(&image, start, end - start)?;
            if mixer.has_audio() {
                let first = (i128::from(time) * 48_000 / i128::from(TICKS_PER_SECOND)) as u64;
                let last = (i128::from(trim.start_100ns + end) * 48_000
                    / i128::from(TICKS_PER_SECOND)) as u64;
                let samples = mixer.read(first, (last - first) as usize)?;
                if !samples.is_empty() {
                    writer.audio(&samples, start)?;
                }
            }
        }
        if let Some(encoder) = &mut gif {
            let pixels = image::RgbaImage::from_raw(image.width, image.height, rgba(&image)?)
                .context("invalid GIF image dimensions")?;
            // Cumulative centisecond rounding avoids systematic 24fps timing drift.
            let delay =
                (((end + 50_000) / 100_000) - ((start + 50_000) / 100_000)).max(2) as u32 * 10;
            encoder.encode_frame(image::Frame::from_parts(
                pixels,
                0,
                0,
                image::Delay::from_numer_denom_ms(delay, 1),
            ))?;
        }
        if let Some(encoder) = &mut webp {
            let delay = (((end + 5_000) / 10_000) - ((start + 5_000) / 10_000)).max(20) as u32;
            encoder.frame(&image, delay)?;
        }
    }
    if let Some(writer) = video {
        writer.finish()?;
    }
    if let Some(encoder) = webp {
        encoder.finish()?;
    }
    drop(gif);
    OpenOptions::new().write(true).open(path)?.sync_all()?;
    destination.committed = true;
    Ok(())
}

/// WebP's small RIFF animation container wraps mature image-webp lossless frame encoding.
/// Frames are opaque full-canvas replacements, so disposal/blending cannot accumulate ghosts.
struct AnimatedWebP {
    file: File,
    width: u32,
    height: u32,
}
impl AnimatedWebP {
    fn new(mut file: File, width: u32, height: u32) -> Result<Self> {
        ensure!(
            width > 0 && height > 0 && width <= 16383 && height <= 16383,
            "WebP canvas exceeds codec limits"
        );
        file.write_all(b"RIFF\0\0\0\0WEBP")?;
        let mut extended = vec![0x02, 0, 0, 0];
        extended.extend_from_slice(&uint24(width - 1));
        extended.extend_from_slice(&uint24(height - 1));
        chunk(&mut file, b"VP8X", &extended)?;
        chunk(&mut file, b"ANIM", &[0, 0, 0, 255, 0, 0])?;
        Ok(Self {
            file,
            width,
            height,
        })
    }
    fn frame(&mut self, image: &CapturedImage, duration_ms: u32) -> Result<()> {
        ensure!(
            image.width == self.width && image.height == self.height && duration_ms <= 0xFF_FFFF,
            "invalid animated WebP frame"
        );
        let mut encoded = Vec::new();
        WebPEncoder::new_lossless(&mut encoded).encode(
            &rgba(image)?,
            image.width,
            image.height,
            ExtendedColorType::Rgba8,
        )?;
        ensure!(
            encoded.len() >= 20 && &encoded[..4] == b"RIFF" && &encoded[8..12] == b"WEBP",
            "WebP codec returned an invalid container"
        );
        let mut payload = vec![0; 6];
        payload.extend_from_slice(&uint24(self.width - 1));
        payload.extend_from_slice(&uint24(self.height - 1));
        payload.extend_from_slice(&uint24(duration_ms));
        payload.push(0x02); // No blending; the next full-canvas frame replaces this one.
        let mut position = 12;
        let mut found = false;
        while position + 8 <= encoded.len() {
            let size = u32::from_le_bytes(encoded[position + 4..position + 8].try_into()?) as usize;
            let end = position
                .checked_add(8 + size + (size & 1))
                .context("WebP chunk length overflow")?;
            ensure!(end <= encoded.len(), "truncated WebP frame chunk");
            let id = &encoded[position..position + 4];
            if id == b"VP8L" || id == b"VP8 " || id == b"ALPH" {
                payload.extend_from_slice(&encoded[position..end]);
                found |= id != b"ALPH";
            }
            position = end;
        }
        ensure!(found, "WebP encoder returned no image payload");
        chunk(&mut self.file, b"ANMF", &payload)?;
        Ok(())
    }
    fn finish(mut self) -> Result<()> {
        let length = self.file.stream_position()?;
        ensure!(
            length >= 12 && length - 8 <= u64::from(u32::MAX),
            "animated WebP exceeds RIFF 4GiB limit"
        );
        self.file.seek(SeekFrom::Start(4))?;
        self.file.write_all(&((length - 8) as u32).to_le_bytes())?;
        self.file.flush()?;
        Ok(())
    }
}
fn uint24(value: u32) -> [u8; 3] {
    [value as u8, (value >> 8) as u8, (value >> 16) as u8]
}
fn chunk(file: &mut File, name: &[u8; 4], payload: &[u8]) -> Result<()> {
    let length = u32::try_from(payload.len())?;
    file.write_all(name)?;
    file.write_all(&length.to_le_bytes())?;
    file.write_all(payload)?;
    if length & 1 != 0 {
        file.write_all(&[0])?;
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::super::{Segment, SessionDirectory, SessionManifest, StillFrame, Timeline};
    use super::*;
    use std::{
        cell::Cell,
        collections::HashMap,
        rc::Rc,
        sync::Mutex,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn solid_bgra(bgra: [u8; 4]) -> CapturedImage {
        CapturedImage {
            width: 2,
            height: 2,
            pixels: bgra.repeat(4),
        }
    }

    fn temp_root(prefix: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn synthetic_manifest(
        duration_100ns: i64,
        segments: Vec<Segment>,
        still_frames: Vec<StillFrame>,
    ) -> SessionManifest {
        SessionManifest {
            width: 2,
            height: 2,
            fps: 2,
            bitrate: 1_000_000,
            origin: [0.0, 0.0],
            duration_100ns,
            quick: false,
            qpc_epoch: 0,
            qpc_frequency: 1,
            audio_sample_rate: 48_000,
            audio_channels: 2,
            segments,
            still_frames,
            media_unavailable: None,
        }
    }

    struct FakeReader {
        frames: Vec<(i64, CapturedImage)>,
        cursor: usize,
        active: Rc<Cell<usize>>,
    }
    impl Drop for FakeReader {
        fn drop(&mut self) {
            self.active.set(self.active.get() - 1);
        }
    }

    struct FakeSegmentSource {
        segments: HashMap<PathBuf, Vec<(i64, CapturedImage)>>,
        opens: Vec<PathBuf>,
        active: Rc<Cell<usize>>,
        max_concurrent: usize,
    }
    impl SegmentSource for FakeSegmentSource {
        type Reader = FakeReader;
        fn open(&mut self, path: &Path, _width: u32, _height: u32) -> Result<Self::Reader> {
            let frames = self
                .segments
                .get(path)
                .cloned()
                .with_context(|| format!("missing synthetic segment {}", path.display()))?;
            self.opens.push(path.to_path_buf());
            let count = self.active.get() + 1;
            self.active.set(count);
            self.max_concurrent = self.max_concurrent.max(count);
            Ok(FakeReader {
                frames,
                cursor: 0,
                active: self.active.clone(),
            })
        }
        fn next(reader: &mut Self::Reader) -> Result<Option<(i64, CapturedImage)>> {
            let item = reader.frames.get(reader.cursor).cloned();
            if item.is_some() {
                reader.cursor += 1;
            }
            Ok(item)
        }
    }

    #[test]
    fn segment_decoder_reuses_reader_handles_cross_segment_backward_seek_and_release() -> Result<()>
    {
        let root = temp_root("orbment-segment-decoder");
        let directory = SessionDirectory::create(&root)?;
        let seg0_path = directory.path.join("video-000000.mp4");
        let seg1_path = directory.path.join("video-000001.mp4");
        let red = [0, 0, 255, 255];
        let green = [0, 255, 0, 255];
        let blue = [255, 0, 0, 255];
        let white = [255, 255, 255, 255];

        let mut segments = HashMap::new();
        segments.insert(
            seg0_path.clone(),
            vec![(0, solid_bgra(red)), (5_000_000, solid_bgra(green))],
        );
        segments.insert(
            seg1_path.clone(),
            vec![(0, solid_bgra(blue)), (5_000_000, solid_bgra(white))],
        );
        let active = Rc::new(Cell::new(0));
        let mut decoder = SegmentDecoder::new(FakeSegmentSource {
            segments,
            opens: Vec::new(),
            active: active.clone(),
            max_concurrent: 0,
        });
        let session = RecordedSession {
            directory,
            manifest: synthetic_manifest(
                20_000_000,
                vec![
                    Segment {
                        file: "video-000000.mp4".into(),
                        start_100ns: 0,
                        end_100ns: 10_000_000,
                    },
                    Segment {
                        file: "video-000001.mp4".into(),
                        start_100ns: 10_000_000,
                        end_100ns: 20_000_000,
                    },
                ],
                Vec::new(),
            ),
            timeline: Timeline::default(),
            exported: false,
        };

        // Continuous forward playback in segment 0 opens once.
        assert_eq!(&decoder.at(&session, 0)?.pixels[..4], &red[..]);
        assert_eq!(&decoder.at(&session, 2_000_000)?.pixels[..4], &red[..]);
        assert_eq!(&decoder.at(&session, 5_000_000)?.pixels[..4], &green[..]);
        assert_eq!(&decoder.at(&session, 9_000_000)?.pixels[..4], &green[..]);
        assert_eq!(decoder.source.opens.len(), 1);
        assert_eq!(active.get(), 1);

        // Cross into segment 1 without overlapping segment handles.
        assert_eq!(&decoder.at(&session, 10_000_000)?.pixels[..4], &blue[..]);
        assert_eq!(&decoder.at(&session, 15_000_000)?.pixels[..4], &white[..]);
        assert_eq!(decoder.source.opens.len(), 2);
        assert_eq!(decoder.source.max_concurrent, 1);
        assert_eq!(active.get(), 1);

        // Backward seek within segment 1 reopens segment 1.
        assert_eq!(&decoder.at(&session, 12_000_000)?.pixels[..4], &blue[..]);
        assert_eq!(decoder.source.opens.len(), 3);
        assert_eq!(decoder.source.opens[2], seg1_path);

        // Backward seek across segments reopens segment 0.
        assert_eq!(&decoder.at(&session, 1_000_000)?.pixels[..4], &red[..]);
        assert_eq!(decoder.source.opens.len(), 4);
        assert_eq!(decoder.source.opens[3], seg0_path);

        // Releasing handles on pause drops the reader while serving edits at the same frame.
        decoder.release_handles();
        assert_eq!(active.get(), 0);
        assert_eq!(&decoder.at(&session, 2_000_000)?.pixels[..4], &red[..]);
        assert_eq!(decoder.source.opens.len(), 4);
        assert_eq!(active.get(), 0);

        // Moving to another frame after pause reopens cleanly.
        assert_eq!(&decoder.at(&session, 6_000_000)?.pixels[..4], &green[..]);
        assert_eq!(decoder.source.opens.len(), 5);
        assert_eq!(active.get(), 1);

        // Full reset drops both reader and cached frame.
        decoder.reset();
        assert_eq!(active.get(), 0);
        assert_eq!(&decoder.at(&session, 6_000_000)?.pixels[..4], &green[..]);
        assert_eq!(decoder.source.opens.len(), 6);
        assert_eq!(decoder.source.max_concurrent, 1);

        drop(decoder);
        assert_eq!(active.get(), 0);
        drop(session);
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn session_preview_switches_gain_works_across_mutex_and_releases_handles_for_export_and_cancel()
    -> Result<()> {
        let root = temp_root("orbment-session-preview");
        let make_session = || -> Result<(RecordedSession, PathBuf)> {
            let directory = SessionDirectory::create(&root)?;
            let dir_path = directory.path.clone();
            write_still_webp(
                &dir_path.join("still-0.webp"),
                &solid_bgra([0, 0, 255, 255]),
            )?;
            write_still_webp(
                &dir_path.join("still-1.webp"),
                &solid_bgra([0, 255, 0, 255]),
            )?;
            let mut system = audio::AudioTrack::create(&dir_path.join("system.f32"))?;
            let mut microphone = audio::AudioTrack::create(&dir_path.join("microphone.f32"))?;
            system.packet(0, &[0.4, 0.2].repeat(64))?;
            microphone.packet(0, &[0.2, 0.6].repeat(64))?;
            system.finish(TICKS_PER_SECOND)?;
            microphone.finish(TICKS_PER_SECOND)?;
            let session = RecordedSession {
                directory,
                manifest: synthetic_manifest(
                    TICKS_PER_SECOND,
                    Vec::new(),
                    vec![
                        StillFrame {
                            file: "still-0.webp".into(),
                            time_100ns: 0,
                            duration_100ns: 5_000_000,
                        },
                        StillFrame {
                            file: "still-1.webp".into(),
                            time_100ns: 5_000_000,
                            duration_100ns: 5_000_000,
                        },
                    ],
                ),
                timeline: Timeline::default(),
                exported: false,
            };
            Ok((session, dir_path))
        };

        // Preview through a Mutex<RecordedSession> without holding any reference across guards.
        let (session, session_dir) = make_session()?;
        let shared = Mutex::new(session);
        let mut preview = shared.lock().unwrap().preview_session()?;
        let mut options = EffectOptions {
            show_pointer: false,
            system_audio_gain: 1.0,
            microphone_gain: 0.0,
            ..Default::default()
        };

        let frame0 = preview.preview_frame(&shared.lock().unwrap(), 0, &options)?;
        assert_eq!(&frame0.pixels[..4], &[0, 0, 255, 255][..]);
        let frame1 = preview.preview_frame(&shared.lock().unwrap(), 5_000_000, &options)?;
        assert_eq!(&frame1.pixels[..4], &[0, 255, 0, 255][..]);

        let audio_sys = preview.preview_audio(&shared.lock().unwrap(), 0, 4, &options)?;
        assert!((audio_sys[0] - 0.4).abs() < 1e-6);
        assert!((audio_sys[1] - 0.2).abs() < 1e-6);

        // Continuous gain switch on the reused mixer.
        options.system_audio_gain = 0.0;
        options.microphone_gain = 1.0;
        let audio_mic = preview.preview_audio(&shared.lock().unwrap(), 1_000, 4, &options)?;
        assert!((audio_mic[0] - 0.2).abs() < 1e-6);
        assert!((audio_mic[1] - 0.6).abs() < 1e-6);

        options.system_audio_gain = 0.5;
        options.microphone_gain = 0.5;
        let audio_mix = preview.preview_audio(&shared.lock().unwrap(), 0, 4, &options)?;
        assert!((audio_mix[0] - 0.3).abs() < 1e-6);
        assert!((audio_mix[1] - 0.4).abs() < 1e-6);

        // Releasing preview handles must allow export and temp-dir cleanup without sharing errors.
        preview.reset();
        let export_path = root.join("preview-export.webp");
        let cancel = AtomicBool::new(false);
        let trim = shared.lock().unwrap().full_range();
        shared.lock().unwrap().export_with_cancel(
            &export_path,
            ExportFormat::WebP,
            trim,
            &options,
            &cancel,
        )?;
        assert!(export_path.exists());
        assert!(!session_dir.exists());

        // Cancel/close path also cleans up cleanly once preview handles are dropped.
        let (mut session2, session2_dir) = make_session()?;
        let _ = preview.preview_frame(&session2, 0, &options)?;
        let _ = preview.preview_audio(&session2, 0, 4, &options)?;
        drop(preview);
        session2.cancel()?;
        assert!(!session2_dir.exists());

        fs::remove_dir_all(&root)?;
        Ok(())
    }
}
