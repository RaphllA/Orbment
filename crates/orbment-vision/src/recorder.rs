use crate::{CapturedImage, Rect};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(windows)]
#[path = "recorder_audio.rs"]
mod audio;
#[path = "recorder_effects.rs"]
mod effects;
#[path = "recorder_export.rs"]
mod export;
#[cfg(windows)]
#[path = "recorder_media.rs"]
mod media;
#[cfg(windows)]
#[path = "recorder_video.rs"]
mod video;
pub use effects::{EffectOptions, KeyBubble, KeyCategory, PointerVisual, Timeline, VisualFrame};

pub const TICKS_PER_SECOND: i64 = 10_000_000;

#[derive(Clone, Debug)]
pub struct RecordingOptions {
    pub region: Rect,
    pub fps: u32,
    pub bitrate: u32,
    pub system_audio: bool,
    pub microphone: bool,
    /// Bake the native cursor into frames; leave disabled for editable pointer tracks.
    pub show_cursor: bool,
    pub record_mouse: bool,
    pub record_keyboard: bool,
    pub quick: bool,
}
impl Default for RecordingOptions {
    fn default() -> Self {
        Self {
            region: Rect {
                x: 0.0,
                y: 0.0,
                width: 1280.0,
                height: 720.0,
            },
            fps: 24,
            bitrate: 8_000_000,
            system_audio: true,
            microphone: false,
            show_cursor: false,
            record_mouse: true,
            record_keyboard: true,
            quick: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub enum PointerAction {
    Move,
    Down(PointerButton),
    Up(PointerButton),
    Wheel { delta: i16, horizontal: bool },
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum InputEvent {
    Pointer {
        x: f64,
        y: f64,
        action: PointerAction,
    },
    /// Modifier bits: Ctrl=1, Shift=2, Alt=4, Win=8. Labels are resolved off the hook thread.
    Key {
        virtual_key: u32,
        scan_code: u32,
        down: bool,
        modifiers: u8,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TimedEvent {
    pub time_100ns: i64,
    pub event: InputEvent,
}

#[derive(Clone, Copy, Debug)]
pub struct Clock {
    epoch: i64,
    frequency: i64,
}
impl Clock {
    #[cfg(windows)]
    pub fn start() -> Result<Self> {
        use windows::Win32::System::Performance::{
            QueryPerformanceCounter, QueryPerformanceFrequency,
        };
        let mut epoch = 0;
        let mut frequency = 0;
        unsafe {
            QueryPerformanceFrequency(&mut frequency)?;
            QueryPerformanceCounter(&mut epoch)?;
        }
        ensure!(frequency > 0, "invalid QPC frequency");
        Ok(Self { epoch, frequency })
    }
    #[cfg(windows)]
    pub fn now(self) -> Result<i64> {
        let mut tick = 0;
        unsafe {
            windows::Win32::System::Performance::QueryPerformanceCounter(&mut tick)?;
        }
        Ok(
            ((i128::from(tick - self.epoch) * i128::from(TICKS_PER_SECOND))
                / i128::from(self.frequency)) as i64,
        )
    }
    pub fn epoch_100ns(self) -> i64 {
        (i128::from(self.epoch) * i128::from(TICKS_PER_SECOND) / i128::from(self.frequency)) as i64
    }
}

#[derive(Clone)]
pub struct EventSink {
    sender: SyncSender<TimedEvent>,
    clock: Clock,
    dropped: Arc<AtomicU64>,
    paused: Arc<AtomicBool>,
    mouse: bool,
    keyboard: bool,
}
impl EventSink {
    /// Safe in the shared low-level hook: QPC plus bounded nonblocking enqueue only.
    #[cfg(windows)]
    pub fn record(&self, event: InputEvent) -> bool {
        if self.paused.load(Ordering::Acquire) {
            return true;
        }
        if !match event {
            InputEvent::Pointer { .. } => self.mouse,
            InputEvent::Key { .. } => self.keyboard,
        } {
            return true;
        }
        let Ok(time_100ns) = self.clock.now() else {
            return false;
        };
        if self
            .sender
            .try_send(TimedEvent { time_100ns, event })
            .is_err()
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            false
        } else {
            true
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum ExportFormat {
    Mp4,
    Gif,
    WebP,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct TrimRange {
    pub start_100ns: i64,
    pub end_100ns: i64,
}
impl TrimRange {
    fn validate(self, duration: i64) -> Result<()> {
        ensure!(
            self.start_100ns >= 0
                && self.start_100ns < self.end_100ns
                && self.end_100ns <= duration,
            "trim must be a nonempty range within the recording"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Segment {
    file: String,
    start_100ns: i64,
    end_100ns: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct StillFrame {
    file: String,
    time_100ns: i64,
    duration_100ns: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SessionManifest {
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    origin: [f64; 2],
    duration_100ns: i64,
    quick: bool,
    qpc_epoch: i64,
    qpc_frequency: i64,
    audio_sample_rate: u32,
    audio_channels: u16,
    segments: Vec<Segment>,
    still_frames: Vec<StillFrame>,
    media_unavailable: Option<String>,
}

struct SessionDirectory {
    path: PathBuf,
    lock: Option<File>,
}
impl SessionDirectory {
    #[cfg(windows)]
    fn create(root: &Path) -> Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(root)?;
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = root.join(format!(
            "recording-{}-{timestamp}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path)?;
        let lock = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(path.join("active.lock"))
        {
            Ok(lock) => lock,
            Err(error) => {
                let _ = fs::remove_dir(&path);
                return Err(error.into());
            }
        };
        Ok(Self {
            path,
            lock: Some(lock),
        })
    }
    fn cleanup(&mut self) -> Result<()> {
        self.lock.take();
        if self.path.exists() {
            fs::remove_dir_all(&self.path)?;
        }
        Ok(())
    }
}
impl Drop for SessionDirectory {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

/// Call once at startup. An exclusive lease protects recordings in another live instance.
#[cfg(windows)]
pub fn cleanup_stale_sessions(root: &Path) -> Result<usize> {
    use std::os::windows::fs::OpenOptionsExt;
    if !root.exists() {
        return Ok(0);
    }
    let mut removed = 0;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir()
            || !entry
                .file_name()
                .to_string_lossy()
                .starts_with("recording-")
        {
            continue;
        }
        match OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(entry.path().join("active.lock"))
        {
            Ok(lock) => {
                drop(lock);
                fs::remove_dir_all(entry.path())?;
                removed += 1;
            }
            Err(error) if error.raw_os_error() == Some(32) || error.raw_os_error() == Some(33) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(removed)
}

pub struct RecordingSession {
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    directory: PathBuf,
    worker: Option<JoinHandle<Result<RecordedSession>>>,
    events: EventSink,
}
impl RecordingSession {
    #[cfg(windows)]
    pub fn start(root: &Path, options: RecordingOptions) -> Result<Self> {
        Self::start_with_wake(root, options, || {})
    }
    #[cfg(windows)]
    pub fn start_with_wake(
        root: &Path,
        options: RecordingOptions,
        wake: impl FnOnce() + Send + 'static,
    ) -> Result<Self> {
        ensure!(
            options.fps >= 1 && options.fps <= 240 && options.bitrate >= 100_000,
            "invalid recording frame rate or bitrate"
        );
        ensure!(
            [
                options.region.x,
                options.region.y,
                options.region.width,
                options.region.height
            ]
            .iter()
            .all(|v| v.is_finite()),
            "nonfinite recording region"
        );
        ensure!(
            options.region.width >= 2.0
                && options.region.height >= 2.0
                && options.region.width <= 16384.0
                && options.region.height <= 16384.0,
            "recording region dimensions out of range"
        );
        let directory = SessionDirectory::create(root)?;
        let directory_path = directory.path.clone();
        let (sender, receiver) = mpsc::sync_channel(8192);
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let paused = Arc::new(AtomicBool::new(false));
        let worker_paused = paused.clone();
        let finished = Arc::new(AtomicBool::new(false));
        let worker_finished = finished.clone();
        let dropped = Arc::new(AtomicU64::new(0));
        let worker_dropped = dropped.clone();
        let tracks = EventTrackConfig::from_options(&options);
        let worker = thread::Builder::new()
            .name("orbment-recorder".into())
            .spawn(move || {
                let result = record_worker(
                    directory,
                    options,
                    receiver,
                    worker_stop,
                    worker_paused,
                    worker_dropped,
                    &ready_sender,
                );
                if let Err(error) = &result {
                    let _ = ready_sender.try_send(Err(format!("{error:#}")));
                }
                worker_finished.store(true, Ordering::Release);
                wake();
                result
            })?;
        match ready_receiver.recv() {
            Ok(Ok(clock)) => Ok(Self {
                stop,
                paused: paused.clone(),
                finished,
                directory: directory_path,
                worker: Some(worker),
                events: EventSink {
                    sender,
                    clock,
                    dropped,
                    paused,
                    mouse: tracks.pointer,
                    keyboard: tracks.keyboard,
                },
            }),
            error => {
                stop.store(true, Ordering::Release);
                worker.thread().unpark();
                let result = worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("recording initialization panicked"))?;
                result?;
                bail!("recording initialization failed: {error:?}")
            }
        }
    }
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }
    pub fn event_sink(&self) -> EventSink {
        self.events.clone()
    }
    #[cfg(windows)]
    pub fn record_event(&self, event: InputEvent) -> bool {
        self.events.record(event)
    }
    pub fn stop(mut self) -> Result<RecordedSession> {
        self.stop.store(true, Ordering::Release);
        let result = self
            .worker
            .take()
            .context("recording already stopped")
            .and_then(|worker| {
                worker.thread().unpark();
                worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("recording worker panicked"))?
            });
        if let Err(error) = result {
            // Retry after joining, when all worker-owned file handles have been released.
            if let Err(cleanup) = fs::remove_dir_all(&self.directory)
                && cleanup.kind() != std::io::ErrorKind::NotFound
            {
                return Err(error.context(format!(
                    "Remove failed recording session {}: {cleanup}",
                    self.directory.display()
                )));
            }
            return Err(error);
        }
        result
    }
    pub fn cancel(self) -> Result<()> {
        let mut recorded = self.stop()?;
        recorded.cancel()
    }
}
impl Drop for RecordingSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

pub struct RecordedSession {
    directory: SessionDirectory,
    manifest: SessionManifest,
    timeline: Timeline,
    exported: bool,
}
impl RecordedSession {
    pub fn duration_100ns(&self) -> i64 {
        self.manifest.duration_100ns
    }
    pub fn full_range(&self) -> TrimRange {
        TrimRange {
            start_100ns: 0,
            end_100ns: self.duration_100ns(),
        }
    }
    pub fn timeline(&self) -> &Timeline {
        &self.timeline
    }
    pub fn media_unavailable(&self) -> Option<&str> {
        self.manifest.media_unavailable.as_deref()
    }
    pub fn dimensions(&self) -> (u32, u32) {
        (self.manifest.width, self.manifest.height)
    }
    pub fn session_directory(&self) -> &Path {
        &self.directory.path
    }
    pub fn cancel(&mut self) -> Result<()> {
        self.directory.cleanup()?;
        self.exported = true;
        Ok(())
    }

    #[cfg(windows)]
    fn validate_preview_frame(&self, time_100ns: i64, options: &EffectOptions) -> Result<()> {
        ensure!(
            !self.exported,
            "recording session already exported or cancelled"
        );
        ensure!(
            time_100ns >= 0 && time_100ns < self.duration_100ns(),
            "preview timestamp outside recording"
        );
        options.validate()?;
        Ok(())
    }
    #[cfg(windows)]
    fn validate_preview_audio(
        &self,
        time_100ns: i64,
        frames: usize,
        options: &EffectOptions,
    ) -> Result<()> {
        ensure!(
            !self.exported && !self.manifest.quick,
            "no editable audio tracks in this session"
        );
        ensure!(
            time_100ns >= 0 && time_100ns < self.duration_100ns() && frames <= 480_000,
            "preview audio request exceeds recording or ten-second buffer limit"
        );
        options.validate()?;
        Ok(())
    }

    /// Create thread-affine reusable preview state (COM MTA scope, video decoder, audio mixer).
    #[cfg(windows)]
    pub fn preview_session(&self) -> Result<SessionPreview> {
        ensure!(
            !self.exported,
            "recording session already exported or cancelled"
        );
        SessionPreview::new()
    }

    /// Runs on an MTA worker. Preview and export use the identical effect compositor.
    #[cfg(windows)]
    pub fn preview_frame(&self, time_100ns: i64, options: &EffectOptions) -> Result<CapturedImage> {
        self.validate_preview_frame(time_100ns, options)?;
        let _com = media::ComApartment::new()?;
        let mut image = export::read_frame(self, time_100ns)?;
        effects::compose(&mut image, &self.timeline.at(time_100ns, options), options)?;
        Ok(image)
    }

    /// Preview a frame using a reusable `SessionPreview` without borrowing `RecordedSession`.
    #[cfg(windows)]
    pub fn preview_frame_with(
        &self,
        preview: &mut SessionPreview,
        time_100ns: i64,
        options: &EffectOptions,
    ) -> Result<CapturedImage> {
        if self.exported {
            preview.reset();
        }
        self.validate_preview_frame(time_100ns, options)?;
        let mut image = preview.decoder.at(self, time_100ns)?;
        effects::compose(&mut image, &self.timeline.at(time_100ns, options), options)?;
        Ok(image)
    }

    /// Stereo f32/48k blocks for the playback surface's audio renderer.
    #[cfg(windows)]
    pub fn preview_audio(
        &self,
        time_100ns: i64,
        frames: usize,
        options: &EffectOptions,
    ) -> Result<Vec<f32>> {
        self.validate_preview_audio(time_100ns, frames, options)?;
        let first = (i128::from(time_100ns) * 48_000 / i128::from(TICKS_PER_SECOND)) as u64;
        audio::TrackMixer::open(
            &self.directory.path,
            options.system_audio_gain,
            options.microphone_gain,
        )?
        .read(first, frames)
    }

    /// Preview audio using a reusable `SessionPreview` without reopening track files per chunk.
    #[cfg(windows)]
    pub fn preview_audio_with(
        &self,
        preview: &mut SessionPreview,
        time_100ns: i64,
        frames: usize,
        options: &EffectOptions,
    ) -> Result<Vec<f32>> {
        if self.exported {
            preview.reset();
        }
        self.validate_preview_audio(time_100ns, frames, options)?;
        let first = (i128::from(time_100ns) * 48_000 / i128::from(TICKS_PER_SECOND)) as u64;
        let dir = self.directory.path.as_path();
        let need_open = preview
            .mixer
            .as_ref()
            .is_none_or(|(path, _)| path.as_path() != dir);
        if need_open {
            preview.mixer = None;
            let mixer =
                audio::TrackMixer::open(dir, options.system_audio_gain, options.microphone_gain)?;
            preview.mixer = Some((dir.to_path_buf(), mixer));
        }
        let (_, mixer) = preview.mixer.as_mut().expect("preview mixer opened");
        mixer.set_gains(options.system_audio_gain, options.microphone_gain)?;
        match mixer.read(first, frames) {
            Ok(samples) => Ok(samples),
            Err(error) => {
                preview.mixer = None;
                Err(error)
            }
        }
    }
    #[cfg(windows)]
    pub fn export(
        &mut self,
        path: &Path,
        format: ExportFormat,
        trim: TrimRange,
        options: &EffectOptions,
    ) -> Result<()> {
        self.export_with_cancel(path, format, trim, options, &AtomicBool::new(false))
    }
    #[cfg(windows)]
    pub fn export_with_cancel(
        &mut self,
        path: &Path,
        format: ExportFormat,
        trim: TrimRange,
        options: &EffectOptions,
        cancel: &AtomicBool,
    ) -> Result<()> {
        ensure!(
            !self.exported && !self.manifest.quick,
            "recording is unavailable for recomposition; quick recordings use direct export"
        );
        trim.validate(self.duration_100ns())?;
        options.validate()?;
        let result = export::export(self, path, format, trim, options, cancel);
        if cancel.load(Ordering::Acquire) {
            self.cancel()?;
        }
        result?;
        self.directory.cleanup()?;
        self.exported = true;
        Ok(())
    }
    pub fn export_quick(&mut self, path: &Path) -> Result<()> {
        ensure!(
            !self.exported && self.manifest.quick,
            "not an active quick recording"
        );
        ensure!(!path.exists(), "export destination already exists");
        export::validate_destination(path, &self.directory.path)?;
        let source = self.directory.path.join("quick.mp4");
        let mut output = OpenOptions::new().write(true).create_new(true).open(path)?;
        let result = (|| -> Result<()> {
            std::io::copy(&mut File::open(source)?, &mut output)?;
            output.flush()?;
            output.sync_all()?;
            Ok(())
        })();
        drop(output);
        if result.is_err() {
            let _ = fs::remove_file(path);
        }
        result?;
        self.directory.cleanup()?;
        self.exported = true;
        Ok(())
    }
}

/// Reusable thread-affine preview state (COM MTA scope, video decoder, and audio mixer).
/// Holds no reference to `RecordedSession`, so callers can pass a fresh `&RecordedSession` per
/// call (including from a `MutexGuard`) and release file handles on pause, edit, or before export.
#[cfg(windows)]
pub struct SessionPreview {
    mixer: Option<(PathBuf, audio::TrackMixer)>,
    decoder: export::FrameDecoder,
    // Drop COM last so Media Foundation objects in `decoder` are released while COM is active.
    _com: media::ComApartment,
}
#[cfg(windows)]
impl SessionPreview {
    pub fn new() -> Result<Self> {
        let _com = media::ComApartment::new()?;
        Ok(Self {
            mixer: None,
            decoder: export::FrameDecoder::new(),
            _com,
        })
    }
    /// Close active video/audio file handles while retaining the COM scope, Media Foundation
    /// runtime, and last decoded frame for paused effect edits.
    pub fn release_handles(&mut self) {
        self.mixer = None;
        self.decoder.release_handles();
    }
    /// Close open audio track handles (e.g. when preview audio is paused or muted).
    pub fn release_audio(&mut self) {
        self.mixer = None;
    }
    /// Close all file handles and clear cached frame state (e.g. before export or after errors).
    pub fn reset(&mut self) {
        self.mixer = None;
        self.decoder.reset();
    }
    pub fn preview_frame(
        &mut self,
        session: &RecordedSession,
        time_100ns: i64,
        options: &EffectOptions,
    ) -> Result<CapturedImage> {
        session.preview_frame_with(self, time_100ns, options)
    }
    pub fn preview_audio(
        &mut self,
        session: &RecordedSession,
        time_100ns: i64,
        frames: usize,
        options: &EffectOptions,
    ) -> Result<Vec<f32>> {
        session.preview_audio_with(self, time_100ns, frames, options)
    }
}

#[cfg(windows)]
pub fn hide_from_capture(hwnd: isize) -> Result<()> {
    use windows::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE},
    };
    unsafe {
        SetWindowDisplayAffinity(HWND(hwnd as *mut _), WDA_EXCLUDEFROMCAPTURE)?;
    }
    Ok(())
}

#[cfg(windows)]
fn record_worker(
    directory: SessionDirectory,
    options: RecordingOptions,
    events: Receiver<TimedEvent>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
    ready: &SyncSender<std::result::Result<Clock, String>>,
) -> Result<RecordedSession> {
    use crate::capture_overlay::{CaptureSource, CaptureStream};
    let _com = media::ComApartment::new()?;
    let (runtime, media_unavailable) = match media::MediaRuntime::load() {
        Ok(runtime) => (Some(runtime), None),
        Err(error) if !options.quick => (None, Some(format!("{error:#}"))),
        Err(error) => {
            return Err(
                error.context("quick MP4 recording requires the Windows Media Feature Pack")
            );
        }
    };
    // H.264 requires even sizes. Crop only the final right/bottom pixel, never rescale.
    let width = options.region.width.floor() as u32 & !1;
    let height = options.region.height.floor() as u32 & !1;
    let region = Rect {
        x: options.region.x.floor(),
        y: options.region.y.floor(),
        width: f64::from(width),
        height: f64::from(height),
    };
    let writer = if let Some(runtime) = &runtime {
        Some(media::VideoWriter::new(
            runtime.clone(),
            &directory.path.join(if options.quick {
                "quick.mp4"
            } else {
                "video-000000.mp4"
            }),
            width,
            height,
            options.fps,
            options.bitrate,
            options.quick && (options.system_audio || options.microphone),
        )?)
    } else {
        None
    };
    let clock = Clock::start()?;
    let capture = CaptureStream::start_for_recorder(
        CaptureSource::Desktop(region),
        options.fps,
        options.show_cursor,
        thread::current(),
        paused.clone(),
    )?;
    let system = if options.system_audio {
        Some(audio::AudioCapture::start(true, clock).context("start system loopback audio")?)
    } else {
        None
    };
    let microphone = if options.microphone {
        Some(audio::AudioCapture::start(false, clock).context("start microphone audio")?)
    } else {
        None
    };
    let mut system_track = if options.system_audio && !options.quick {
        Some(audio::AudioTrack::create(
            &directory.path.join("system.f32"),
        )?)
    } else {
        None
    };
    let mut microphone_track = if options.microphone && !options.quick {
        Some(audio::AudioTrack::create(
            &directory.path.join("microphone.f32"),
        )?)
    } else {
        None
    };
    let mut live_mix = audio::LiveMixer::new();
    let tracks = EventTrackConfig::from_options(&options);
    let mut event_tracks = EventTrackWriters::create(&directory.path, tracks)?;
    let manifest = SessionManifest {
        width,
        height,
        fps: options.fps,
        bitrate: options.bitrate,
        origin: [region.x, region.y],
        duration_100ns: 0,
        quick: options.quick,
        qpc_epoch: clock.epoch,
        qpc_frequency: clock.frequency,
        audio_sample_rate: 48_000,
        audio_channels: 2,
        segments: Vec::new(),
        still_frames: Vec::new(),
        media_unavailable,
    };
    let mut video = video::VideoTrack::new(&directory.path, manifest, runtime, writer);
    let mut recorded_events = Vec::new();
    if tracks.pointer {
        let mut point = windows::Win32::Foundation::POINT::default();
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut point)?;
        }
        let event = TimedEvent {
            time_100ns: 0,
            event: InputEvent::Pointer {
                x: f64::from(point.x) - region.x,
                y: f64::from(point.y) - region.y,
                action: PointerAction::Move,
            },
        };
        if event_tracks.write(&event)? {
            recorded_events.push(event);
        }
    }
    let pacer = WorkerPacer::new(
        options.fps,
        options.system_audio || options.microphone,
        tracks.any(),
    );
    let mut announced = false;
    let mut pause_started = None;
    let mut paused_ticks = 0;
    let mut resumed_at = 0;
    loop {
        let raw_now = clock.now()?;
        if let Some(error) = capture.take_error() {
            bail!("screen capture stopped: {error}");
        }
        if paused.load(Ordering::Acquire) {
            pause_started.get_or_insert(raw_now);
            let _ = capture.latest_timed();
            for source in [&system, &microphone].into_iter().flatten() {
                source.drain(|_, _| Ok(()))?;
            }
            events.try_iter().for_each(drop);
            if stop.load(Ordering::Acquire) {
                break;
            }
            if !paused.load(Ordering::Acquire) {
                continue;
            }
            park_wait(pacer.paused_wait());
            continue;
        }
        if let Some(started) = pause_started.take() {
            paused_ticks += raw_now - started;
            resumed_at = raw_now;
        }
        let now = raw_now - paused_ticks;
        if let Some((captured_at, image)) = capture.latest_timed() {
            let time = captured_at - clock.epoch_100ns();
            if time >= resumed_at {
                video.push(time - paused_ticks, image)?;
            }
        }
        if !announced && video.has_frame() {
            ready
                .send(Ok(clock))
                .map_err(|_| anyhow::anyhow!("recording startup receiver disappeared"))?;
            announced = true;
        }
        ensure!(
            video.has_frame() || now < pacer.initial_deadline(),
            "screen capture produced no initial frame before its staging deadline"
        );
        video.advance_static(now)?;
        for (source, track) in [
            (&system, &mut system_track),
            (&microphone, &mut microphone_track),
        ] {
            if let Some(source) = source {
                source.drain(|time, samples| {
                    if time < resumed_at {
                        return Ok(());
                    }
                    let time = time - paused_ticks;
                    if options.quick {
                        live_mix.packet(time, samples)
                    } else if let Some(track) = track {
                        track.packet(time, samples)
                    } else {
                        Ok(())
                    }
                })?;
            }
        }
        if options.quick
            && video.has_frame()
            && (options.system_audio || options.microphone)
            && let Some((time, samples)) = live_mix.take_until(now - 1_000_000)
        {
            video.audio(&samples, time)?;
        }
        for mut event in events.try_iter() {
            if event.time_100ns < resumed_at {
                continue;
            }
            event.time_100ns -= paused_ticks;
            if let InputEvent::Pointer { x, y, .. } = &mut event.event {
                *x -= region.x;
                *y -= region.y;
                if !x.is_finite() || !y.is_finite() {
                    continue;
                }
            }
            if event_tracks.write(&event)? {
                recorded_events.push(event);
            }
        }
        ensure!(
            dropped.load(Ordering::Relaxed) == 0,
            "recording input event queue overflowed; no incomplete event track will be exported"
        );
        if stop.load(Ordering::Acquire) && video.has_frame() {
            break;
        }
        if paused.load(Ordering::Acquire) {
            continue;
        }
        let after_now = clock.now()? - paused_ticks;
        let wait = pacer.active_wait(now, after_now, video.has_frame());
        park_wait(Some(wait));
    }
    let raw_end = clock.now()?;
    let duration = video.end_time(pause_started.unwrap_or(raw_end) - paused_ticks);
    if options.quick
        && (options.system_audio || options.microphone)
        && let Some((time, samples)) = live_mix.take_until(duration)
    {
        video.audio(&samples, time)?;
    }
    let manifest = video.finish(duration)?;
    if let Some(track) = system_track {
        track.finish(duration)?;
    }
    if let Some(track) = microphone_track {
        track.finish(duration)?;
    }
    event_tracks.flush()?;
    write_session_manifest(&directory.path, &manifest, tracks)?;
    Ok(RecordedSession {
        directory,
        manifest,
        timeline: Timeline::new(recorded_events),
        exported: false,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EventTrackConfig {
    pointer: bool,
    keyboard: bool,
}
impl EventTrackConfig {
    #[cfg(windows)]
    fn from_options(options: &RecordingOptions) -> Self {
        Self {
            pointer: options.record_mouse && !options.quick,
            keyboard: options.record_keyboard && !options.quick,
        }
    }
    #[cfg(windows)]
    fn any(self) -> bool {
        self.pointer || self.keyboard
    }
}

#[cfg(windows)]
struct EventTrackWriters {
    pointer: Option<BufWriter<File>>,
    keyboard: Option<BufWriter<File>>,
}
#[cfg(windows)]
impl EventTrackWriters {
    fn create(directory: &Path, config: EventTrackConfig) -> Result<Self> {
        let pointer = if config.pointer {
            Some(BufWriter::new(File::create(
                directory.join("pointer.jsonl"),
            )?))
        } else {
            None
        };
        let keyboard = if config.keyboard {
            Some(BufWriter::new(File::create(
                directory.join("keyboard.jsonl"),
            )?))
        } else {
            None
        };
        Ok(Self { pointer, keyboard })
    }
    fn write(&mut self, event: &TimedEvent) -> Result<bool> {
        let output = match event.event {
            InputEvent::Pointer { .. } => self.pointer.as_mut(),
            InputEvent::Key { .. } => self.keyboard.as_mut(),
        };
        let Some(output) = output else {
            return Ok(false);
        };
        serde_json::to_writer(&mut *output, event)?;
        output.write_all(b"\n")?;
        Ok(true)
    }
    fn flush(&mut self) -> Result<()> {
        if let Some(pointer) = &mut self.pointer {
            pointer.flush()?;
        }
        if let Some(keyboard) = &mut self.keyboard {
            keyboard.flush()?;
        }
        Ok(())
    }
}

#[cfg(windows)]
#[derive(Serialize)]
struct PersistedSessionManifest<'a> {
    #[serde(flatten)]
    manifest: &'a SessionManifest,
    pointer_track: bool,
    keyboard_track: bool,
}

#[derive(Deserialize)]
struct PersistedEventTracks {
    #[serde(default)]
    pointer_track: Option<bool>,
    #[serde(default)]
    keyboard_track: Option<bool>,
}

#[cfg(windows)]
fn write_session_manifest(
    directory: &Path,
    manifest: &SessionManifest,
    tracks: EventTrackConfig,
) -> Result<()> {
    serde_json::to_writer_pretty(
        File::create(directory.join("session.json"))?,
        &PersistedSessionManifest {
            manifest,
            pointer_track: tracks.pointer,
            keyboard_track: tracks.keyboard,
        },
    )?;
    Ok(())
}

fn expected_event_tracks(directory: &Path) -> Result<EventTrackConfig> {
    match File::open(directory.join("session.json")) {
        Ok(file) => {
            let meta: PersistedEventTracks = serde_json::from_reader(BufReader::new(file))
                .context("parse recording session manifest for event tracks")?;
            Ok(EventTrackConfig {
                pointer: meta.pointer_track.unwrap_or(true),
                keyboard: meta.keyboard_track.unwrap_or(true),
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(EventTrackConfig {
            pointer: true,
            keyboard: true,
        }),
        Err(error) => Err(error).context("open recording session manifest for event tracks"),
    }
}

#[cfg(windows)]
const AUDIO_DRAIN_INTERVAL_100NS: i64 = 500_000;
#[cfg(windows)]
const EVENT_DRAIN_INTERVAL_100NS: i64 = 1_000_000;
#[cfg(windows)]
const MIN_FRAME_FALLBACK_100NS: i64 = 500_000;
#[cfg(windows)]
const MAX_FRAME_FALLBACK_100NS: i64 = TICKS_PER_SECOND;

#[cfg(windows)]
fn ticks_to_duration(ticks: i64) -> Duration {
    if ticks <= 0 {
        Duration::ZERO
    } else {
        Duration::from_nanos((ticks as u64).saturating_mul(100))
    }
}

#[cfg(windows)]
fn park_wait(wait: Option<Duration>) {
    match wait {
        None => thread::park(),
        Some(duration) if !duration.is_zero() => thread::park_timeout(duration),
        Some(_) => {}
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, Debug)]
struct WorkerPacer {
    initial_deadline: i64,
    active_fallback: i64,
    has_audio: bool,
    has_events: bool,
}
#[cfg(windows)]
impl WorkerPacer {
    fn new(fps: u32, has_audio: bool, has_events: bool) -> Self {
        let fps = i64::from(fps.max(1));
        let frame_period = TICKS_PER_SECOND / fps;
        let mut active_fallback = frame_period
            .saturating_mul(2)
            .clamp(MIN_FRAME_FALLBACK_100NS, MAX_FRAME_FALLBACK_100NS);
        if has_audio {
            active_fallback = active_fallback.min(AUDIO_DRAIN_INTERVAL_100NS);
        }
        if has_events {
            active_fallback = active_fallback.min(EVENT_DRAIN_INTERVAL_100NS);
        }
        Self {
            initial_deadline: 20_000_000 + 4 * frame_period,
            active_fallback,
            has_audio,
            has_events,
        }
    }
    fn initial_deadline(&self) -> i64 {
        self.initial_deadline
    }
    fn paused_wait(&self) -> Option<Duration> {
        self.has_audio
            .then(|| ticks_to_duration(AUDIO_DRAIN_INTERVAL_100NS))
    }
    fn active_wait(&self, now_start: i64, now_end: i64, has_frame: bool) -> Duration {
        let wake_at = if !has_frame {
            let mut deadline = self.initial_deadline;
            if self.has_audio {
                deadline = deadline.min(now_start + AUDIO_DRAIN_INTERVAL_100NS);
            }
            if self.has_events {
                deadline = deadline.min(now_start + EVENT_DRAIN_INTERVAL_100NS);
            }
            deadline
        } else {
            now_start + self.active_fallback
        };
        ticks_to_duration(wake_at - now_end)
    }
}

/// Read persisted event tracks for an external playback surface; no hooks are needed during replay.
pub fn read_event_tracks(directory: &Path) -> Result<Timeline> {
    let tracks = expected_event_tracks(directory)?;
    let mut events = Vec::new();
    for (enabled, name) in [
        (tracks.pointer, "pointer.jsonl"),
        (tracks.keyboard, "keyboard.jsonl"),
    ] {
        if !enabled {
            continue;
        }
        for line in BufReader::new(File::open(directory.join(name))?).lines() {
            events.push(serde_json::from_str::<TimedEvent>(&line?)?);
        }
    }
    Ok(Timeline::new(events))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::{os::windows::fs::OpenOptionsExt, time::Instant};

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(label: &str) -> Result<Self> {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "orbment-recorder-{label}-{}-{}-{}",
                std::process::id(),
                SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir_all(&path)?;
            Ok(Self(path))
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_manifest(quick: bool) -> SessionManifest {
        SessionManifest {
            width: 1280,
            height: 720,
            fps: 24,
            bitrate: 8_000_000,
            origin: [0.0, 0.0],
            duration_100ns: TICKS_PER_SECOND,
            quick,
            qpc_epoch: 0,
            qpc_frequency: TICKS_PER_SECOND,
            audio_sample_rate: 48_000,
            audio_channels: 2,
            segments: Vec::new(),
            still_frames: Vec::new(),
            media_unavailable: None,
        }
    }

    fn sample_pointer(time_100ns: i64) -> TimedEvent {
        TimedEvent {
            time_100ns,
            event: InputEvent::Pointer {
                x: 12.0,
                y: 34.0,
                action: PointerAction::Down(PointerButton::Left),
            },
        }
    }

    fn sample_key(time_100ns: i64) -> TimedEvent {
        TimedEvent {
            time_100ns,
            event: InputEvent::Key {
                virtual_key: 0x41,
                scan_code: 0x1E,
                down: true,
                modifiers: 0,
            },
        }
    }

    #[test]
    fn cancelling_failed_recording_retries_cleanup_after_worker_handles_close() {
        let root = std::env::temp_dir().join(format!(
            "orbment-recording-cancel-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let directory = SessionDirectory::create(&root).unwrap();
        let path = directory.path.clone();
        let worker_path = path.clone();
        let worker = thread::spawn(move || -> Result<RecordedSession> {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(0)
                .open(worker_path.join("video.mp4"))
                .unwrap();
            drop(directory);
            assert!(worker_path.exists());
            drop(file);
            bail!("capture failed");
        });
        let (sender, _receiver) = mpsc::sync_channel(1);
        let session = RecordingSession {
            stop: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            finished: Arc::new(AtomicBool::new(false)),
            directory: path.clone(),
            worker: Some(worker),
            events: EventSink {
                sender,
                clock: Clock {
                    epoch: 0,
                    frequency: 1,
                },
                dropped: Arc::new(AtomicU64::new(0)),
                paused: Arc::new(AtomicBool::new(false)),
                mouse: false,
                keyboard: false,
            },
        };
        let error = session.cancel().unwrap_err();
        assert_eq!(error.to_string(), "capture failed");
        assert!(!path.exists());
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn paused_recording_discards_hook_events_and_resumes_enqueueing() -> Result<()> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let paused = Arc::new(AtomicBool::new(false));
        let session = RecordingSession {
            stop: Arc::new(AtomicBool::new(false)),
            paused: paused.clone(),
            finished: Arc::new(AtomicBool::new(false)),
            directory: PathBuf::new(),
            worker: None,
            events: EventSink {
                sender,
                clock: Clock::start()?,
                dropped: Arc::new(AtomicU64::new(0)),
                paused,
                mouse: true,
                keyboard: true,
            },
        };
        let event = InputEvent::Pointer {
            x: 20.,
            y: 30.,
            action: PointerAction::Move,
        };
        session.set_paused(true);
        for _ in 0..10 {
            assert!(session.record_event(event.clone()));
        }
        assert!(session.is_paused());
        assert!(receiver.try_recv().is_err());
        session.set_paused(false);
        assert!(session.record_event(event.clone()));
        assert_eq!(receiver.try_recv()?.event, event);
        assert_eq!(session.events.dropped.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[test]
    fn pacer_adapts_to_low_and_high_fps_and_audio_or_event_budgets() {
        let init = WorkerPacer::new(1, false, false);
        let deadline = init.initial_deadline();
        assert_eq!(deadline, 60_000_000);
        assert_eq!(init.active_wait(0, 0, false), Duration::from_secs(6));
        assert_eq!(
            init.active_wait(deadline - 15_000, deadline - 15_000, false),
            Duration::from_micros(1500)
        );
        assert_eq!(init.active_wait(deadline, deadline, false), Duration::ZERO);

        let init_audio = WorkerPacer::new(1, true, false);
        assert_eq!(
            init_audio.active_wait(0, 0, false),
            Duration::from_millis(50)
        );
        assert_eq!(
            init_audio.active_wait(deadline - 15_000, deadline - 15_000, false),
            Duration::from_micros(1500)
        );

        let init_events = WorkerPacer::new(1, false, true);
        assert_eq!(
            init_events.active_wait(0, 0, false),
            Duration::from_millis(100)
        );

        let low_idle = WorkerPacer::new(1, false, false);
        assert_eq!(low_idle.active_wait(0, 0, true), Duration::from_secs(1));
        assert_eq!(low_idle.paused_wait(), None);

        let low_events = WorkerPacer::new(1, false, true);
        assert_eq!(
            low_events.active_wait(0, 0, true),
            Duration::from_millis(100)
        );
        assert_eq!(low_events.paused_wait(), None);

        let low_audio = WorkerPacer::new(1, true, true);
        assert_eq!(low_audio.active_wait(0, 0, true), Duration::from_millis(50));
        assert_eq!(low_audio.paused_wait(), Some(Duration::from_millis(50)));

        let default_idle = WorkerPacer::new(24, false, false);
        assert_eq!(
            default_idle.active_wait(0, 0, true),
            Duration::from_nanos(83_333_200)
        );
        let default_audio = WorkerPacer::new(24, true, true);
        assert_eq!(
            default_audio.active_wait(0, 0, true),
            Duration::from_millis(50)
        );

        let high = WorkerPacer::new(240, true, true);
        assert_eq!(high.initial_deadline(), 20_166_664);
        assert_eq!(high.active_wait(0, 10_000, true), Duration::from_millis(49));
        assert_eq!(high.active_wait(0, 600_000, true), Duration::ZERO);

        let high_idle = WorkerPacer::new(240, false, false);
        assert_eq!(high_idle.active_wait(0, 0, true), Duration::from_millis(50));
        assert_eq!(high_idle.paused_wait(), None);
    }

    #[test]
    fn pause_resume_stop_and_drop_unpark_recording_worker() -> Result<()> {
        let spawn_synthetic = |dir: PathBuf| -> (
            RecordingSession,
            mpsc::Receiver<&'static str>,
            Arc<AtomicU64>,
        ) {
            let stop = Arc::new(AtomicBool::new(false));
            let paused = Arc::new(AtomicBool::new(false));
            let wakeups = Arc::new(AtomicU64::new(0));
            let (state_tx, state_rx) = mpsc::channel();
            let (worker_stop, worker_paused, worker_wakeups) =
                (stop.clone(), paused.clone(), wakeups.clone());
            let worker = thread::spawn(move || -> Result<RecordedSession> {
                let pacer = WorkerPacer::new(1, false, false);
                let mut now = 0i64;
                loop {
                    worker_wakeups.fetch_add(1, Ordering::Relaxed);
                    if worker_paused.load(Ordering::Acquire) {
                        let _ = state_tx.send("paused");
                        if worker_stop.load(Ordering::Acquire) {
                            bail!("synthetic stop");
                        }
                        if !worker_paused.load(Ordering::Acquire) {
                            continue;
                        }
                        park_wait(pacer.paused_wait());
                        continue;
                    }
                    let _ = state_tx.send("active");
                    if worker_stop.load(Ordering::Acquire) {
                        bail!("synthetic stop");
                    }
                    if worker_paused.load(Ordering::Acquire) {
                        continue;
                    }
                    let wait = pacer.active_wait(now, now, true);
                    now += 10_000;
                    park_wait(Some(wait));
                }
            });
            let (sender, _receiver) = mpsc::sync_channel(1);
            let session = RecordingSession {
                stop,
                paused: paused.clone(),
                finished: Arc::new(AtomicBool::new(false)),
                directory: dir,
                worker: Some(worker),
                events: EventSink {
                    sender,
                    clock: Clock {
                        epoch: 0,
                        frequency: 1,
                    },
                    dropped: Arc::new(AtomicU64::new(0)),
                    paused,
                    mouse: false,
                    keyboard: false,
                },
            };
            (session, state_rx, wakeups)
        };

        let stop_dir = TestDir::new("unpark-stop")?;
        let (session, states, wakeups) = spawn_synthetic(stop_dir.path().to_path_buf());
        assert_eq!(states.recv_timeout(Duration::from_millis(400))?, "active");
        thread::sleep(Duration::from_millis(15));

        let t = Instant::now();
        session.set_paused(true);
        assert_eq!(states.recv_timeout(Duration::from_millis(400))?, "paused");
        assert!(t.elapsed() < Duration::from_millis(400));
        thread::sleep(Duration::from_millis(15));

        let t = Instant::now();
        session.set_paused(false);
        assert_eq!(states.recv_timeout(Duration::from_millis(400))?, "active");
        assert!(t.elapsed() < Duration::from_millis(400));
        thread::sleep(Duration::from_millis(15));

        session.set_paused(true);
        assert_eq!(states.recv_timeout(Duration::from_millis(400))?, "paused");
        thread::sleep(Duration::from_millis(15));

        let t = Instant::now();
        let error = session
            .stop()
            .err()
            .expect("failed worker must report its error");
        assert_eq!(error.to_string(), "synthetic stop");
        assert!(t.elapsed() < Duration::from_millis(400));
        assert!(wakeups.load(Ordering::Relaxed) <= 10);

        let drop_dir = TestDir::new("unpark-drop")?;
        let (session, states, _) = spawn_synthetic(drop_dir.path().to_path_buf());
        assert_eq!(states.recv_timeout(Duration::from_millis(400))?, "active");
        session.set_paused(true);
        assert_eq!(states.recv_timeout(Duration::from_millis(400))?, "paused");
        thread::sleep(Duration::from_millis(15));

        let t = Instant::now();
        drop(session);
        assert!(t.elapsed() < Duration::from_millis(400));
        Ok(())
    }

    #[test]
    fn capture_frame_delivery_and_error_unpark_active_and_paused_worker() -> Result<()> {
        use crate::capture_overlay::CaptureStream;

        let sample_frame = |timestamp: i64| {
            (
                timestamp,
                CapturedImage {
                    width: 1,
                    height: 1,
                    pixels: vec![0, 0, 0, 255],
                },
            )
        };

        let paused = Arc::new(AtomicBool::new(false));
        let wakeups = Arc::new(AtomicU64::new(0));
        let (pub_tx, pub_rx) = mpsc::sync_channel(1);
        let (event_tx, event_rx) = mpsc::channel();
        let (worker_paused, worker_wakeups) = (paused.clone(), wakeups.clone());
        let worker = thread::spawn(move || -> Result<()> {
            let (capture, publisher) =
                CaptureStream::synthetic_for_recorder(thread::current(), worker_paused.clone());
            pub_tx.send(publisher).expect("send synthetic publisher");
            let pacer = WorkerPacer::new(1, false, false);
            let mut has_frame = false;
            loop {
                worker_wakeups.fetch_add(1, Ordering::Relaxed);
                if let Some(error) = capture.take_error() {
                    bail!("screen capture stopped: {error}");
                }
                if worker_paused.load(Ordering::Acquire) {
                    let _ = capture.latest_timed();
                    let _ = event_tx.send(("paused", 0));
                    if !worker_paused.load(Ordering::Acquire) {
                        continue;
                    }
                    park_wait(pacer.paused_wait());
                    continue;
                }
                if let Some((captured_at, _)) = capture.latest_timed() {
                    has_frame = true;
                    let _ = event_tx.send(("frame", captured_at));
                }
                if worker_paused.load(Ordering::Acquire) {
                    continue;
                }
                let wait = pacer.active_wait(0, 0, has_frame);
                park_wait(Some(wait));
            }
        });
        let publisher = pub_rx.recv_timeout(Duration::from_millis(400))?;
        thread::sleep(Duration::from_millis(15));

        let t = Instant::now();
        publisher.publish_frame(sample_frame(100));
        assert_eq!(
            event_rx.recv_timeout(Duration::from_millis(400))?,
            ("frame", 100)
        );
        assert!(t.elapsed() < Duration::from_millis(400));
        thread::sleep(Duration::from_millis(15));

        let t = Instant::now();
        publisher.publish_frame(sample_frame(200));
        assert_eq!(
            event_rx.recv_timeout(Duration::from_millis(400))?,
            ("frame", 200)
        );
        assert!(t.elapsed() < Duration::from_millis(400));
        thread::sleep(Duration::from_millis(15));

        // While paused with no audio, new frames must not unpark the worker.
        paused.store(true, Ordering::Release);
        worker.thread().unpark();
        assert_eq!(
            event_rx.recv_timeout(Duration::from_millis(400))?,
            ("paused", 0)
        );
        thread::sleep(Duration::from_millis(15));
        let wakeups_while_paused = wakeups.load(Ordering::Relaxed);
        for ts in [300, 400, 500] {
            publisher.publish_frame(sample_frame(ts));
        }
        thread::sleep(Duration::from_millis(20));
        assert_eq!(wakeups.load(Ordering::Relaxed), wakeups_while_paused);

        // Capture errors must still unpark the paused worker from infinite park.
        let t = Instant::now();
        publisher.publish_error("device lost".into());
        let error = worker
            .join()
            .expect("worker panicked")
            .expect_err("capture error must stop paused worker");
        assert_eq!(error.to_string(), "screen capture stopped: device lost");
        assert!(t.elapsed() < Duration::from_millis(400));

        // Capture errors also unpark an active worker waiting on a long fallback.
        let active_paused = Arc::new(AtomicBool::new(false));
        let (active_pub_tx, active_pub_rx) = mpsc::sync_channel(1);
        let active_worker = thread::spawn(move || -> Result<()> {
            let (capture, publisher) =
                CaptureStream::synthetic_for_recorder(thread::current(), active_paused);
            active_pub_tx
                .send(publisher)
                .expect("send active synthetic publisher");
            let pacer = WorkerPacer::new(1, false, false);
            loop {
                if let Some(error) = capture.take_error() {
                    bail!("screen capture stopped: {error}");
                }
                let wait = pacer.active_wait(0, 0, true);
                park_wait(Some(wait));
            }
        });
        let active_publisher = active_pub_rx.recv_timeout(Duration::from_millis(400))?;
        thread::sleep(Duration::from_millis(15));

        let t = Instant::now();
        active_publisher.publish_error("active failure".into());
        let error = active_worker
            .join()
            .expect("active worker panicked")
            .expect_err("capture error must stop active worker");
        assert_eq!(error.to_string(), "screen capture stopped: active failure");
        assert!(t.elapsed() < Duration::from_millis(400));
        Ok(())
    }

    #[test]
    fn event_tracks_skip_disabled_and_quick_files_and_keep_empty_enabled_tracks() -> Result<()> {
        let pointer = sample_pointer(100);
        let key = sample_key(200);

        let quick_dir = TestDir::new("tracks-quick")?;
        let quick_options = RecordingOptions {
            quick: true,
            record_mouse: true,
            record_keyboard: true,
            ..Default::default()
        };
        let quick_tracks = EventTrackConfig::from_options(&quick_options);
        assert_eq!(
            quick_tracks,
            EventTrackConfig {
                pointer: false,
                keyboard: false,
            }
        );
        let mut writers = EventTrackWriters::create(quick_dir.path(), quick_tracks)?;
        assert!(!writers.write(&pointer)?);
        assert!(!writers.write(&key)?);
        writers.flush()?;
        drop(writers);
        write_session_manifest(quick_dir.path(), &sample_manifest(true), quick_tracks)?;
        assert!(!quick_dir.path().join("pointer.jsonl").exists());
        assert!(!quick_dir.path().join("keyboard.jsonl").exists());
        assert!(read_event_tracks(quick_dir.path())?.events().is_empty());

        let mouse_only_dir = TestDir::new("tracks-mouse-only")?;
        let mouse_only = EventTrackConfig::from_options(&RecordingOptions {
            record_mouse: true,
            record_keyboard: false,
            quick: false,
            ..Default::default()
        });
        let mut writers = EventTrackWriters::create(mouse_only_dir.path(), mouse_only)?;
        assert!(writers.write(&pointer)?);
        assert!(!writers.write(&key)?);
        writers.flush()?;
        drop(writers);
        write_session_manifest(mouse_only_dir.path(), &sample_manifest(false), mouse_only)?;
        assert!(mouse_only_dir.path().join("pointer.jsonl").exists());
        assert!(!mouse_only_dir.path().join("keyboard.jsonl").exists());
        let timeline = read_event_tracks(mouse_only_dir.path())?;
        assert_eq!(timeline.events().len(), 1);
        assert_eq!(timeline.events()[0].event, pointer.event);

        let empty_key_dir = TestDir::new("tracks-empty-key")?;
        let key_only = EventTrackConfig::from_options(&RecordingOptions {
            record_mouse: false,
            record_keyboard: true,
            quick: false,
            ..Default::default()
        });
        let mut writers = EventTrackWriters::create(empty_key_dir.path(), key_only)?;
        writers.flush()?;
        drop(writers);
        write_session_manifest(empty_key_dir.path(), &sample_manifest(false), key_only)?;
        assert!(!empty_key_dir.path().join("pointer.jsonl").exists());
        assert!(empty_key_dir.path().join("keyboard.jsonl").exists());
        assert!(read_event_tracks(empty_key_dir.path())?.events().is_empty());
        Ok(())
    }

    #[test]
    fn read_event_tracks_keeps_legacy_compat_and_rejects_missing_corrupt_or_locked_files()
    -> Result<()> {
        let pointer = sample_pointer(100);
        let key = sample_key(200);
        let both = EventTrackConfig {
            pointer: true,
            keyboard: true,
        };

        // Legacy session.json without track flags still requires and loads both tracks.
        let legacy_dir = TestDir::new("tracks-legacy")?;
        let mut writers = EventTrackWriters::create(legacy_dir.path(), both)?;
        assert!(writers.write(&pointer)?);
        assert!(writers.write(&key)?);
        writers.flush()?;
        drop(writers);
        serde_json::to_writer_pretty(
            File::create(legacy_dir.path().join("session.json"))?,
            &sample_manifest(false),
        )?;
        assert_eq!(read_event_tracks(legacy_dir.path())?.events().len(), 2);

        // Missing file in a legacy session must not be silently ignored.
        fs::remove_file(legacy_dir.path().join("keyboard.jsonl"))?;
        assert!(read_event_tracks(legacy_dir.path()).is_err());

        // Legacy directory without session.json loads both tracks, and fails if one disappears.
        let no_manifest_dir = TestDir::new("tracks-no-manifest")?;
        let mut writers = EventTrackWriters::create(no_manifest_dir.path(), both)?;
        assert!(writers.write(&pointer)?);
        assert!(writers.write(&key)?);
        writers.flush()?;
        drop(writers);
        assert_eq!(read_event_tracks(no_manifest_dir.path())?.events().len(), 2);
        fs::remove_file(no_manifest_dir.path().join("keyboard.jsonl"))?;
        assert!(read_event_tracks(no_manifest_dir.path()).is_err());

        // Missing enabled track in a new session must fail.
        let missing_enabled_dir = TestDir::new("tracks-missing-enabled")?;
        write_session_manifest(
            missing_enabled_dir.path(),
            &sample_manifest(false),
            EventTrackConfig {
                pointer: true,
                keyboard: false,
            },
        )?;
        assert!(read_event_tracks(missing_enabled_dir.path()).is_err());

        // Corrupted track jsonl must fail.
        let corrupt_track_dir = TestDir::new("tracks-corrupt-jsonl")?;
        fs::write(corrupt_track_dir.path().join("pointer.jsonl"), "{corrupt\n")?;
        write_session_manifest(
            corrupt_track_dir.path(),
            &sample_manifest(false),
            EventTrackConfig {
                pointer: true,
                keyboard: false,
            },
        )?;
        assert!(read_event_tracks(corrupt_track_dir.path()).is_err());

        // Corrupted session.json must fail.
        let corrupt_manifest_dir = TestDir::new("tracks-corrupt-manifest")?;
        fs::write(corrupt_manifest_dir.path().join("session.json"), "{broken")?;
        assert!(read_event_tracks(corrupt_manifest_dir.path()).is_err());

        // Unreadable / exclusively locked track or manifest must fail.
        let locked_dir = TestDir::new("tracks-locked")?;
        let mouse_only = EventTrackConfig {
            pointer: true,
            keyboard: false,
        };
        let mut writers = EventTrackWriters::create(locked_dir.path(), mouse_only)?;
        assert!(writers.write(&pointer)?);
        writers.flush()?;
        drop(writers);
        write_session_manifest(locked_dir.path(), &sample_manifest(false), mouse_only)?;

        let lock_pointer = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(locked_dir.path().join("pointer.jsonl"))?;
        assert!(read_event_tracks(locked_dir.path()).is_err());
        drop(lock_pointer);

        let lock_manifest = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(locked_dir.path().join("session.json"))?;
        assert!(read_event_tracks(locked_dir.path()).is_err());
        drop(lock_manifest);
        Ok(())
    }
}
