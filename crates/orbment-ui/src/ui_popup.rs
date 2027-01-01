mod image_tags;
pub use image_tags::ImageTagTarget;

use crate::theme::{self, IconKind};
use egui::{Context, Key};
use orbment_core::foreground::{ForegroundTarget, PasteTarget};
use orbment_core::{
    config::{ClipboardConfig, ClipboardDeletePolicy},
    i18n::tr,
};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct ClipboardRow {
    pub id: String,
    pub kind: String,
    pub content: String,
    pub summary: Option<String>,
    pub note: Option<String>,
    pub image_tags: Option<String>,
    pub is_sensitive: bool,
    pub is_favorite: bool,
    pub is_pinned: bool,
    pub group_ids: Vec<String>,
    pub image_path: Option<PathBuf>,
    /// Display name of the application the item was copied from.
    pub source: Option<String>,
    /// Payload size in bytes as captured.
    pub size: Option<u64>,
    /// RFC 3339 UTC capture time.
    pub created_at: Option<String>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ClipboardGroup {
    pub id: String,
    pub name: String,
    pub is_hidden: bool,
}
#[derive(Clone, Debug, Default)]
pub struct PopupQuery {
    pub text: String,
    pub category: String,
    pub group_id: Option<String>,
    pub offset: usize,
    pub limit: usize,
}
#[derive(Clone, Debug)]
pub enum ClipboardPopupEvent {
    Restored {
        generation: u64,
        query: PopupQuery,
    },
    Query {
        generation: u64,
        query: PopupQuery,
    },
    Action {
        id: String,
        action: String,
        value: Option<String>,
        confirmed: bool,
    },
    Paste {
        id: String,
        plain: bool,
        as_path: bool,
        target: PasteTarget,
    },
    Hidden,
    Reclaimed,
    DeviceLost,
    Error(String),
}

pub(crate) enum PopupCommand {
    Event(ClipboardPopupEvent),
    Hide,
    Paste {
        id: String,
        plain: bool,
        as_path: bool,
    },
    Fixed(bool),
    Preview(bool),
    FileDrag(Vec<PathBuf>),
    Drag,
}

const PAGE: usize = 32;
static NEXT_QUERY: AtomicU64 = AtomicU64::new(1);
const MAX_THUMB_QUEUE: usize = 16;
const MAX_THUMB_RESULTS: usize = 32;
const MAX_THUMB_TEXTURES: usize = 48;
const MAX_PREVIEW_TEXTURES: usize = 6;
const MAX_PREVIEW_BYTES: usize = 32 * 1024 * 1024;
const MAX_GIF_FRAMES: usize = 120;
const MAX_GIF_TOTAL_BYTES: usize = 24 * 1024 * 1024;
const MAX_GIF_CANVAS_BYTES: u64 = 64 * 1024 * 1024;
const MAX_STATIC_GIFS: usize = 64;
const MIN_GIF_DELAY_MS: u64 = 20;
const DEFAULT_GIF_DELAY_MS: u64 = 100;
const MAX_GIF_DELAY_MS: u64 = 5_000;

type ImageKey = (PathBuf, bool);
type ImageDecodeResult = Result<egui::ColorImage, String>;
type DecodedImage = (PathBuf, ImageDecodeResult);

#[derive(Clone, Debug, PartialEq, Eq)]
struct GifTarget {
    path: PathBuf,
    preview: bool,
}

struct GifFrame {
    image: egui::ColorImage,
    delay: Duration,
}

enum GifDecodeOutcome {
    Animated(Vec<GifFrame>),
    Static,
    Cancelled,
}

type GifDecodeResult = Result<GifDecodeOutcome, String>;

struct GifPlayback {
    target: GifTarget,
    frames: Vec<GifFrame>,
    current: usize,
    next_frame_at: Instant,
    texture: egui::TextureHandle,
}

fn is_gif_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gif"))
}

#[derive(Clone, Copy)]
struct ImageLimits {
    max_thumb_queue: usize,
    max_thumb_textures: usize,
    max_preview_textures: usize,
    max_preview_bytes: usize,
}

impl Default for ImageLimits {
    fn default() -> Self {
        Self {
            max_thumb_queue: MAX_THUMB_QUEUE,
            max_thumb_textures: MAX_THUMB_TEXTURES,
            max_preview_textures: MAX_PREVIEW_TEXTURES,
            max_preview_bytes: MAX_PREVIEW_BYTES,
        }
    }
}

struct CachedTexture {
    texture: Option<egui::TextureHandle>,
    bytes: usize,
    last_used: u64,
}

#[derive(Default)]
struct ImageQueueState {
    active_preview: Option<PathBuf>,
    queued_preview: Option<PathBuf>,
    active_gif: Option<GifTarget>,
    queued_gif: Option<GifTarget>,
    thumb_requests: VecDeque<PathBuf>,
    in_flight: Option<ImageKey>,
    gif_in_flight: Option<GifTarget>,
    preview_result: Option<DecodedImage>,
    gif_result: Option<(GifTarget, GifDecodeResult)>,
    thumb_results: VecDeque<DecodedImage>,
    closed: bool,
}

struct ImageQueue {
    state: Mutex<ImageQueueState>,
    wake: Condvar,
}

impl ImageQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(ImageQueueState::default()),
            wake: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ImageQueueState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn decode_image(path: &Path, preview: bool) -> ImageDecodeResult {
    (|| -> anyhow::Result<egui::ColorImage> {
        let mut reader = image::ImageReader::open(path)?.with_guessed_format()?;
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(128 * 1024 * 1024);
        reader.limits(limits);
        let image = reader.decode()?;
        let edge = if preview { 1600 } else { 512 };
        let image = if image.width() > edge || image.height() > edge {
            image.thumbnail(edge, edge).into_rgba8()
        } else {
            image.into_rgba8()
        };
        Ok(egui::ColorImage::from_rgba_unmultiplied(
            [image.width() as usize, image.height() as usize],
            image.as_raw(),
        ))
    })()
    .map_err(|error| error.to_string())
}

fn decode_gif_frames(
    path: &Path,
    preview: bool,
    is_still_active: &dyn Fn() -> bool,
) -> GifDecodeResult {
    use image::{AnimationDecoder, ImageDecoder, codecs::gif::GifDecoder};
    (|| -> anyhow::Result<GifDecodeOutcome> {
        if !is_still_active() {
            return Ok(GifDecodeOutcome::Cancelled);
        }
        let file = std::fs::File::open(path)?;
        let mut decoder = GifDecoder::new(std::io::BufReader::new(file))?;
        let (width, height) = decoder.dimensions();
        anyhow::ensure!(
            width > 0
                && height > 0
                && u64::from(width)
                    .saturating_mul(u64::from(height))
                    .saturating_mul(4)
                    <= MAX_GIF_CANVAS_BYTES,
            "GIF canvas exceeds decode budget"
        );
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(MAX_GIF_CANVAS_BYTES);
        decoder.set_limits(limits)?;

        let edge = if preview { 960 } else { 360 };
        let mut frames = Vec::new();
        let mut total_bytes = 0usize;
        for next in decoder.into_frames() {
            if !is_still_active() {
                return Ok(GifDecodeOutcome::Cancelled);
            }
            let frame = next?;
            let (numer, denom) = frame.delay().numer_denom_ms();
            let raw_ms = if denom == 0 {
                0
            } else {
                u64::from(numer) / u64::from(denom)
            };
            let delay_ms = if raw_ms == 0 {
                DEFAULT_GIF_DELAY_MS
            } else {
                raw_ms.clamp(MIN_GIF_DELAY_MS, MAX_GIF_DELAY_MS)
            };
            let rgba = frame.into_buffer();
            let rgba = if rgba.width() > edge || rgba.height() > edge {
                image::DynamicImage::ImageRgba8(rgba)
                    .thumbnail(edge, edge)
                    .into_rgba8()
            } else {
                rgba
            };
            let color = egui::ColorImage::from_rgba_unmultiplied(
                [rgba.width() as usize, rgba.height() as usize],
                rgba.as_raw(),
            );
            let bytes = image_bytes(&color);
            if !frames.is_empty()
                && (frames.len() >= MAX_GIF_FRAMES
                    || total_bytes.saturating_add(bytes) > MAX_GIF_TOTAL_BYTES)
            {
                break;
            }
            total_bytes = total_bytes.saturating_add(bytes);
            frames.push(GifFrame {
                image: color,
                delay: Duration::from_millis(delay_ms),
            });
        }
        if frames.len() <= 1 {
            Ok(GifDecodeOutcome::Static)
        } else {
            Ok(GifDecodeOutcome::Animated(frames))
        }
    })()
    .map_err(|error| error.to_string())
}

fn image_bytes(image: &egui::ColorImage) -> usize {
    image.size[0]
        .saturating_mul(image.size[1])
        .saturating_mul(4)
}

fn upload_texture(
    context: &Context,
    result: ImageDecodeResult,
) -> (Option<egui::TextureHandle>, usize) {
    match result {
        Ok(image) => {
            let bytes = image_bytes(&image);
            let texture =
                context.load_texture("clipboard-image", image, egui::TextureOptions::LINEAR);
            (Some(texture), bytes)
        }
        Err(_) => (None, 0),
    }
}

fn oldest_evictable_key(cache: &BTreeMap<PathBuf, CachedTexture>, keep: &Path) -> Option<PathBuf> {
    cache
        .iter()
        .filter(|(path, _)| path.as_path() != keep)
        .min_by_key(|(_, entry)| entry.last_used)
        .map(|(path, _)| path.clone())
}

struct Images {
    queue: Arc<ImageQueue>,
    thumbs: BTreeMap<PathBuf, CachedTexture>,
    previews: BTreeMap<PathBuf, CachedTexture>,
    gif_playback: Option<GifPlayback>,
    static_gifs: BTreeSet<PathBuf>,
    preview_bytes: usize,
    access_clock: u64,
    limits: ImageLimits,
    _context: Arc<Context>,
    #[cfg(test)]
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Images {
    fn drop(&mut self) {
        self.gif_playback = None;
        {
            let mut state = self.queue.lock();
            state.closed = true;
            state.active_preview = None;
            state.queued_preview = None;
            state.active_gif = None;
            state.queued_gif = None;
            state.thumb_requests.clear();
            state.preview_result = None;
            state.gif_result = None;
            state.thumb_results.clear();
        }
        self.queue.wake.notify_all();
    }
}

enum DecodeJob {
    Static(ImageKey),
    Gif(GifTarget),
}

impl Images {
    fn new(context: Context) -> anyhow::Result<Self> {
        Self::with_decoders(
            context,
            ImageLimits::default(),
            decode_image,
            decode_gif_frames,
        )
    }

    #[cfg(test)]
    fn with_decoder<F>(context: Context, limits: ImageLimits, decode: F) -> anyhow::Result<Self>
    where
        F: FnMut(&Path, bool) -> ImageDecodeResult + Send + 'static,
    {
        Self::with_decoders(context, limits, decode, decode_gif_frames)
    }

    fn with_decoders<F, G>(
        context: Context,
        limits: ImageLimits,
        mut decode: F,
        mut decode_gif: G,
    ) -> anyhow::Result<Self>
    where
        F: FnMut(&Path, bool) -> ImageDecodeResult + Send + 'static,
        G: FnMut(&Path, bool, &dyn Fn() -> bool) -> GifDecodeResult + Send + 'static,
    {
        let queue = Arc::new(ImageQueue::new());
        let worker_queue = Arc::clone(&queue);
        let context = Arc::new(context);
        let weak_context = Arc::downgrade(&context);
        let worker = std::thread::Builder::new()
            .name("orbment-popup-images".into())
            .spawn(move || {
                loop {
                    let job = {
                        let mut state = worker_queue.lock();
                        loop {
                            if state.closed || weak_context.strong_count() == 0 {
                                return;
                            }
                            if let Some(path) = state.queued_preview.take() {
                                if state.active_preview.as_ref() == Some(&path) {
                                    let key = (path, true);
                                    state.in_flight = Some(key.clone());
                                    break DecodeJob::Static(key);
                                }
                                continue;
                            }
                            if let Some(target) = state.queued_gif.take() {
                                if state.active_gif.as_ref() == Some(&target) {
                                    state.gif_in_flight = Some(target.clone());
                                    break DecodeJob::Gif(target);
                                }
                                continue;
                            }
                            if let Some(path) = state.thumb_requests.pop_front() {
                                let key = (path, false);
                                state.in_flight = Some(key.clone());
                                break DecodeJob::Static(key);
                            }
                            state = worker_queue
                                .wake
                                .wait(state)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                        }
                    };

                    let notify_ui = match job {
                        DecodeJob::Static(key) => {
                            let result = decode(&key.0, key.1);
                            let mut state = worker_queue.lock();
                            if state.in_flight.as_ref() == Some(&key) {
                                state.in_flight = None;
                            }
                            if state.closed || weak_context.strong_count() == 0 {
                                return;
                            }
                            if key.1 {
                                if state.active_preview.as_ref() == Some(&key.0) {
                                    state.preview_result = Some((key.0, result));
                                    true
                                } else {
                                    false
                                }
                            } else {
                                if state.thumb_results.len() >= MAX_THUMB_RESULTS {
                                    state.thumb_results.pop_front();
                                }
                                state.thumb_results.push_back((key.0, result));
                                true
                            }
                        }
                        DecodeJob::Gif(target) => {
                            let still_active = || {
                                let state = worker_queue.lock();
                                !state.closed
                                    && weak_context.strong_count() > 0
                                    && state.active_gif.as_ref() == Some(&target)
                            };
                            let result = decode_gif(&target.path, target.preview, &still_active);
                            let mut state = worker_queue.lock();
                            if state.gif_in_flight.as_ref() == Some(&target) {
                                state.gif_in_flight = None;
                            }
                            if state.closed || weak_context.strong_count() == 0 {
                                return;
                            }
                            if state.active_gif.as_ref() == Some(&target)
                                && !matches!(result, Ok(GifDecodeOutcome::Cancelled))
                            {
                                state.gif_result = Some((target, result));
                                true
                            } else {
                                false
                            }
                        }
                    };

                    if notify_ui && let Some(context) = weak_context.upgrade() {
                        context.request_repaint();
                    }
                }
            })?;
        #[cfg(not(test))]
        let _ = worker;
        Ok(Self {
            queue,
            thumbs: BTreeMap::new(),
            previews: BTreeMap::new(),
            gif_playback: None,
            static_gifs: BTreeSet::new(),
            preview_bytes: 0,
            access_clock: 0,
            limits,
            _context: context,
            #[cfg(test)]
            worker: Some(worker),
        })
    }

    fn next_access(&mut self) -> u64 {
        self.access_clock += 1;
        self.access_clock
    }

    fn clear_preview(&mut self) {
        if self
            .gif_playback
            .as_ref()
            .is_some_and(|playback| playback.target.preview)
        {
            self.gif_playback = None;
        }
        let mut state = self.queue.lock();
        state.active_preview = None;
        state.queued_preview = None;
        state.preview_result = None;
        if state
            .active_gif
            .as_ref()
            .is_some_and(|target| target.preview)
        {
            state.active_gif = None;
            state.queued_gif = None;
            state.gif_result = None;
        }
    }

    fn stop_gif(&mut self) {
        self.gif_playback = None;
        let mut state = self.queue.lock();
        state.active_gif = None;
        state.queued_gif = None;
        state.gif_result = None;
    }

    fn drain_gif_result(&mut self, context: &Context) {
        let ready = {
            let mut state = self.queue.lock();
            state
                .gif_result
                .take()
                .filter(|(target, _)| state.active_gif.as_ref() == Some(target))
        };
        let Some((target, result)) = ready else {
            return;
        };
        match result {
            Ok(GifDecodeOutcome::Animated(frames)) if frames.len() > 1 => {
                let first_delay = frames[0].delay;
                let texture = context.load_texture(
                    "clipboard-gif",
                    frames[0].image.clone(),
                    egui::TextureOptions::LINEAR,
                );
                self.gif_playback = Some(GifPlayback {
                    target,
                    frames,
                    current: 0,
                    next_frame_at: Instant::now() + first_delay,
                    texture,
                });
            }
            Ok(GifDecodeOutcome::Animated(_) | GifDecodeOutcome::Static) | Err(_) => {
                if self.static_gifs.len() >= MAX_STATIC_GIFS {
                    self.static_gifs.clear();
                }
                self.static_gifs.insert(target.path);
            }
            Ok(GifDecodeOutcome::Cancelled) => {}
        }
    }

    fn sync_hover_gif(&mut self, context: &Context, target: Option<GifTarget>) {
        let Some(target) = target else {
            self.stop_gif();
            return;
        };
        if self.static_gifs.contains(&target.path) {
            self.stop_gif();
            return;
        }
        if self
            .gif_playback
            .as_ref()
            .is_some_and(|playback| playback.target != target)
        {
            self.gif_playback = None;
        }
        self.drain_gif_result(context);
        if self
            .gif_playback
            .as_ref()
            .is_some_and(|playback| playback.target == target)
        {
            return;
        }
        let mut state = self.queue.lock();
        if state.closed {
            return;
        }
        state.active_gif = Some(target.clone());
        if state
            .gif_result
            .as_ref()
            .is_some_and(|(ready, _)| ready != &target)
        {
            state.gif_result = None;
        }
        if state.gif_in_flight.as_ref() == Some(&target) {
            state.queued_gif = None;
            return;
        }
        if state.queued_gif.as_ref() != Some(&target) {
            state.queued_gif = Some(target);
            self.queue.wake.notify_one();
        }
    }

    fn gif_texture(
        &mut self,
        context: &Context,
        path: &Path,
        preview: bool,
    ) -> Option<egui::TextureHandle> {
        self.drain_gif_result(context);
        let playback = self.gif_playback.as_mut()?;
        if playback.target.path.as_path() != path || playback.target.preview != preview {
            return None;
        }
        let now = Instant::now();
        if now >= playback.next_frame_at {
            playback.current = (playback.current + 1) % playback.frames.len();
            let frame = &playback.frames[playback.current];
            playback
                .texture
                .set(frame.image.clone(), egui::TextureOptions::LINEAR);
            playback.next_frame_at = now + frame.delay;
        }
        let wait = playback
            .next_frame_at
            .saturating_duration_since(now)
            .max(Duration::from_millis(1));
        context.request_repaint_after(wait);
        Some(playback.texture.clone())
    }

    fn is_failed(&self, path: &Path, preview: bool) -> bool {
        let cache = if preview {
            &self.previews
        } else {
            &self.thumbs
        };
        matches!(cache.get(path), Some(entry) if entry.texture.is_none())
    }

    fn drain_results(&mut self, context: &Context, active_preview: Option<&Path>) {
        let (preview_result, thumb_results) = {
            let mut state = self.queue.lock();
            if let Some(path) = active_preview
                && state.active_preview.as_deref() != Some(path)
            {
                state.active_preview = Some(path.to_path_buf());
                if state.queued_preview.as_deref() != Some(path) {
                    state.queued_preview = None;
                }
                if state
                    .preview_result
                    .as_ref()
                    .is_some_and(|(ready, _)| ready.as_path() != path)
                {
                    state.preview_result = None;
                }
            }
            let preview_result = state
                .preview_result
                .take()
                .filter(|(path, _)| state.active_preview.as_ref() == Some(path));
            let thumb_results = std::mem::take(&mut state.thumb_results);
            (preview_result, thumb_results)
        };
        if let Some((path, result)) = preview_result {
            self.insert_preview(context, path, result);
        }
        for (path, result) in thumb_results {
            self.insert_thumb(context, path, result);
        }
    }

    fn insert_thumb(&mut self, context: &Context, path: PathBuf, result: ImageDecodeResult) {
        let (texture, bytes) = upload_texture(context, result);
        let used = self.next_access();
        self.thumbs.insert(
            path.clone(),
            CachedTexture {
                texture,
                bytes,
                last_used: used,
            },
        );
        let max_thumbs = self.limits.max_thumb_textures.max(1);
        while self.thumbs.len() > max_thumbs {
            let Some(oldest) = oldest_evictable_key(&self.thumbs, &path) else {
                break;
            };
            self.thumbs.remove(&oldest);
        }
    }

    fn insert_preview(&mut self, context: &Context, path: PathBuf, result: ImageDecodeResult) {
        let (texture, bytes) = upload_texture(context, result);
        let used = self.next_access();
        if let Some(previous) = self.previews.insert(
            path.clone(),
            CachedTexture {
                texture,
                bytes,
                last_used: used,
            },
        ) {
            self.preview_bytes = self.preview_bytes.saturating_sub(previous.bytes);
        }
        self.preview_bytes = self.preview_bytes.saturating_add(bytes);
        let max_previews = self.limits.max_preview_textures.max(1);
        while self.previews.len() > max_previews
            || (self.preview_bytes > self.limits.max_preview_bytes && self.previews.len() > 1)
        {
            let Some(oldest) = oldest_evictable_key(&self.previews, &path) else {
                break;
            };
            if let Some(removed) = self.previews.remove(&oldest) {
                self.preview_bytes = self.preview_bytes.saturating_sub(removed.bytes);
            }
        }
    }

    fn enqueue_preview(&mut self, path: &Path) {
        let mut state = self.queue.lock();
        if state.closed {
            return;
        }
        state.active_preview = Some(path.to_path_buf());
        if state
            .preview_result
            .as_ref()
            .is_some_and(|(ready, _)| ready.as_path() == path)
        {
            return;
        }
        if state
            .in_flight
            .as_ref()
            .is_some_and(|(current, is_preview)| *is_preview && current.as_path() == path)
        {
            state.queued_preview = None;
            return;
        }
        if state.queued_preview.as_deref() != Some(path) {
            state.queued_preview = Some(path.to_path_buf());
            self.queue.wake.notify_one();
        }
    }

    fn enqueue_thumb(&mut self, path: &Path) {
        let mut state = self.queue.lock();
        if state.closed {
            return;
        }
        if state
            .in_flight
            .as_ref()
            .is_some_and(|(current, is_preview)| !*is_preview && current.as_path() == path)
            || state
                .thumb_requests
                .iter()
                .any(|queued| queued.as_path() == path)
            || state
                .thumb_results
                .iter()
                .any(|(ready, _)| ready.as_path() == path)
        {
            return;
        }
        if state.thumb_requests.len() < self.limits.max_thumb_queue {
            state.thumb_requests.push_back(path.to_path_buf());
            self.queue.wake.notify_one();
        }
    }

    fn texture(
        &mut self,
        context: &Context,
        path: &Path,
        preview: bool,
    ) -> Option<egui::TextureHandle> {
        self.drain_results(context, preview.then_some(path));
        if preview {
            let used = self.next_access();
            if let Some(entry) = self.previews.get_mut(path) {
                entry.last_used = used;
                return entry.texture.clone();
            }
            self.enqueue_preview(path);
            None
        } else {
            let used = self.next_access();
            if let Some(entry) = self.thumbs.get_mut(path) {
                entry.last_used = used;
                return entry.texture.clone();
            }
            self.enqueue_thumb(path);
            None
        }
    }
}

const TAB_LIMIT: usize = 5;
const TAB_BUDGET: usize = 4 * 1024 * 1024;
const FRAME_GRACE: Duration = Duration::from_millis(100);
const PREVIEW_MAX_CHARS: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TextStats {
    chars: usize,
    bytes: u64,
    approx_tokens: usize,
    truncated: bool,
}

struct CachedPreviewStats {
    row: Rc<ClipboardRow>,
    stats: TextStats,
    label: String,
}

impl TextStats {
    fn estimate(text: &str, full_bytes: Option<u64>) -> Self {
        let mut sample_chars = 0usize;
        let mut non_ascii = 0usize;
        let mut ascii = 0usize;
        for ch in text.chars() {
            sample_chars += 1;
            if ch.is_ascii() {
                ascii += 1;
            } else {
                non_ascii += 1;
            }
        }
        let sample_bytes = text.len() as u64;
        let sample_tokens = if sample_chars == 0 {
            0
        } else {
            non_ascii.saturating_add(ascii.div_ceil(4)).max(1)
        };
        let total_bytes = full_bytes.unwrap_or(sample_bytes).max(sample_bytes);
        if total_bytes > sample_bytes && sample_bytes > 0 {
            let chars = ((sample_chars as u128 * total_bytes as u128) / sample_bytes as u128)
                .max(sample_chars as u128)
                .min(usize::MAX as u128) as usize;
            let approx_tokens = ((sample_tokens as u128 * total_bytes as u128)
                / sample_bytes as u128)
                .max(sample_tokens as u128)
                .min(usize::MAX as u128) as usize;
            Self {
                chars,
                bytes: total_bytes,
                approx_tokens,
                truncated: true,
            }
        } else {
            Self {
                chars: sample_chars,
                bytes: total_bytes,
                approx_tokens: sample_tokens,
                truncated: false,
            }
        }
    }

    fn format_label(&self) -> String {
        let bytes = crate::treemap::bytes(self.bytes);
        if self.truncated {
            format!(
                "约 {} 字符 · {} · 约 {} Token",
                self.chars, bytes, self.approx_tokens
            )
        } else {
            format!(
                "{} 字符 · {} · 约 {} Token",
                self.chars, bytes, self.approx_tokens
            )
        }
    }
}

fn is_text_like(kind: &str) -> bool {
    matches!(kind, "text" | "html" | "rtf")
}

fn preview_excerpt(text: &str, max_chars: usize) -> (&str, bool) {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => (&text[..end], true),
        None => (text, false),
    }
}

/// Only valid for the current search text and history. Never carries disclosure
/// state, decoded pixels, dialogs or a pending operation across filters.
struct RecentTab {
    category: String,
    group: Option<String>,
    selected: usize,
    scroll: f32,
    visible: std::ops::Range<usize>,
    page: Option<RecentPage>,
}
struct RecentPage {
    total: usize,
    rows: BTreeMap<usize, Rc<ClipboardRow>>,
    heights: BTreeMap<usize, f32>,
    layout: Option<[u32; 7]>,
    loaded: BTreeSet<usize>,
    bytes: usize,
}

impl ClipboardRow {
    fn retained_bytes(&self) -> usize {
        let strings = [
            &self.summary,
            &self.note,
            &self.image_tags,
            &self.source,
            &self.created_at,
        ];
        std::mem::size_of::<Self>()
            + 96
            + self.content.capacity()
            + self.id.capacity()
            + self.kind.capacity()
            + strings
                .into_iter()
                .flatten()
                .map(String::capacity)
                .sum::<usize>()
            + self.group_ids.capacity() * std::mem::size_of::<String>()
            + self.group_ids.iter().map(String::capacity).sum::<usize>()
            + self.image_path.as_ref().map_or(0, PathBuf::capacity)
    }
}

pub(crate) struct ClipboardView {
    pub(crate) paste_origin: Option<ForegroundTarget>,
    tabs: VecDeque<RecentTab>,
    scroll_y: f32,
    waiting_for_page: bool,
    hold_until: Option<Instant>,
    pub config: ClipboardConfig,
    query: PopupQuery,
    generation: u64,
    counting: bool,
    failed_pages: BTreeSet<usize>,
    total: usize,
    rows: BTreeMap<usize, Rc<ClipboardRow>>,
    row_heights: BTreeMap<usize, f32>,
    row_geometry: Option<Rc<RowGeometry>>,
    layout_key: Option<[u32; 7]>,
    pending: BTreeSet<usize>,
    loaded_pages: BTreeSet<usize>,
    visible_range: std::ops::Range<usize>,
    groups: Vec<ClipboardGroup>,
    selected: usize,
    multi_selected: Vec<String>,
    scroll_selection: bool,
    focus_search: bool,
    reset_scroll: bool,
    preview_open: bool,
    preview_stats: Option<CachedPreviewStats>,
    #[cfg(test)]
    preview_stats_computes: usize,
    reveal_sensitive_for: Option<String>,
    copied_feedback: Option<(String, Instant)>,
    fixed: bool,
    confirm_delete: Option<Rc<ClipboardRow>>,
    note_editor: Option<(String, String)>,
    tag_confirm: Option<image_tags::TagConfirmDialog>,
    tag_editor: Option<(String, String)>,
    tag_statuses: BTreeMap<String, String>,
    tag_target: ImageTagTarget,
    group_editor: Option<(String, String)>,
    manage_groups: bool,
    images: Option<Images>,
    frame_hovered_gif: Option<GifTarget>,
    commands: Vec<PopupCommand>,
    composing: bool,
}
impl ClipboardView {
    pub fn new(config: ClipboardConfig) -> Self {
        Self {
            config,
            paste_origin: None,
            query: PopupQuery {
                category: "all".into(),
                limit: PAGE,
                ..Default::default()
            },
            tabs: VecDeque::new(),
            scroll_y: 0.,
            waiting_for_page: false,
            hold_until: None,
            generation: 0,
            counting: false,
            failed_pages: BTreeSet::new(),
            total: 0,
            rows: BTreeMap::new(),
            row_heights: BTreeMap::new(),
            row_geometry: None,
            layout_key: None,
            pending: BTreeSet::new(),
            loaded_pages: BTreeSet::new(),
            visible_range: 0..0,
            groups: Vec::new(),
            selected: 0,
            multi_selected: Vec::new(),
            scroll_selection: false,
            focus_search: false,
            reset_scroll: true,
            preview_open: false,
            preview_stats: None,
            #[cfg(test)]
            preview_stats_computes: 0,
            reveal_sensitive_for: None,
            copied_feedback: None,
            fixed: false,
            confirm_delete: None,
            note_editor: None,
            tag_confirm: None,
            tag_editor: None,
            tag_statuses: BTreeMap::new(),
            tag_target: ImageTagTarget::default(),
            group_editor: None,
            manage_groups: false,
            images: None,
            frame_hovered_gif: None,
            commands: Vec::new(),
            composing: false,
        }
    }
    pub fn opened(&mut self, config: &ClipboardConfig) {
        self.config = config.clone();
        self.fixed = false;
        self.focus_search = config.search.default_focus;
        self.reset_scroll = config.window.scroll_to_top_on_open;
        if self.reset_scroll {
            self.selected = 0;
        }
        if config.window.select_category_on_open != "preserve" {
            self.query.category = match config.window.select_category_on_open.as_str() {
                "text" | "image" | "files" => config.window.select_category_on_open.clone(),
                _ => "all".into(),
            };
        }
        if config.window.select_range_on_open == "favorite" {
            self.query.category = "favorite".into();
        } else if config.window.select_range_on_open == "all" && self.query.category == "favorite" {
            self.query.category = "all".into();
        }
        if config.window.select_group_on_open != "preserve" {
            self.query.group_id = if config.window.select_group_on_open == "all"
                || config.window.select_group_on_open.is_empty()
            {
                None
            } else {
                Some(config.window.select_group_on_open.clone())
            };
        }
        self.preview_open = false;
        self.preview_stats = None;
        self.reveal_sensitive_for = None;
        self.multi_selected.clear();

        self.frame_hovered_gif = None;
        if let Some(images) = &mut self.images {
            images.clear_preview();
            images.stop_gif();
        }
        self.reset_results();
    }
    pub fn hidden(&mut self) {
        self.tabs.clear();
        self.hold_until = None;
        if self.config.search.clear_on_hide {
            self.query.text.clear();
        }
        self.preview_open = false;
        self.preview_stats = None;
        self.reveal_sensitive_for = None;
        self.multi_selected.clear();

        self.frame_hovered_gif = None;
        if let Some(images) = &mut self.images {
            images.clear_preview();
            images.stop_gif();
        }
        self.confirm_delete = None;
        self.note_editor = None;
        self.tag_confirm = None;
        self.tag_editor = None;
        self.group_editor = None;
        self.manage_groups = false;
        self.composing = false;
    }

    fn clear_cards(&mut self) {
        self.waiting_for_page = false;
        self.hold_until = None;
        self.rows.clear();
        self.row_heights.clear();
        self.row_geometry = None;
        self.preview_stats = None;
        self.reveal_sensitive_for = None;
        self.confirm_delete = None;
        self.multi_selected.clear();

        self.tag_confirm = None;
        self.scroll_selection = false;
        self.frame_hovered_gif = None;
        if let Some(images) = &mut self.images {
            images.stop_gif();
        }
    }
    fn reset_results(&mut self) {
        self.clear_cards();
        self.tabs.clear();
        if self.reset_scroll {
            self.total = 0;
            self.scroll_y = 0.;
        }
        self.refresh();
    }

    // During an uncached filter switch the new view is already empty and inert.
    // Keep the last presented frame briefly while the reader loads the first page.
    pub(crate) fn defer_present(&self, ctx: &Context) -> bool {
        if let Some(remaining) = self
            .hold_until
            .and_then(|t| t.checked_duration_since(Instant::now()))
        {
            ctx.request_repaint_after(remaining);
            return true;
        }
        false
    }

    fn start_generation(&mut self) {
        self.counting = true;
        self.generation = NEXT_QUERY.fetch_add(1, Ordering::Relaxed);
        self.pending.clear();
        self.failed_pages.clear();
        self.loaded_pages.clear();
        self.commands.retain(|command| {
            !matches!(
                command,
                PopupCommand::Event(
                    ClipboardPopupEvent::Query { .. } | ClipboardPopupEvent::Restored { .. }
                )
            )
        });
    }
    pub fn refresh(&mut self) {
        for tab in &mut self.tabs {
            tab.page = None;
        }
        self.reload_pages();
    }
    pub(crate) fn history_changed(&mut self, kinds: u8) -> bool {
        let affected =
            |category: &str| crate::TransientPopupWindow::kind_mask(category) & kinds != 0;
        for tab in &mut self.tabs {
            if affected(&tab.category) {
                tab.page = None;
            }
        }
        if affected(&self.query.category) {
            let hold = self.reveal_sensitive_for.is_none() && !self.rows.is_empty();
            self.clear_cards();
            self.total = 0;
            self.waiting_for_page = true;
            self.reset_scroll = true;
            if hold {
                self.hold_until = Some(Instant::now() + FRAME_GRACE);
            }
            self.reload_pages();
            return true;
        }
        false
    }
    fn reload_pages(&mut self) {
        self.start_generation();
        if self.reset_scroll && !self.waiting_for_page {
            self.visible_range = 0..0;
        }
        self.request_page(self.visible_range.start);
        if self.visible_range.end > self.visible_range.start {
            self.request_page(self.visible_range.end - 1);
        }
    }
    fn request_page(&mut self, index: usize) {
        let offset = index / PAGE * PAGE;
        if !self.failed_pages.contains(&offset) && self.pending.insert(offset) {
            let mut query = self.query.clone();
            query.offset = offset;
            query.limit = PAGE;
            self.commands
                .push(PopupCommand::Event(ClipboardPopupEvent::Query {
                    generation: self.generation,
                    query,
                }));
        }
    }
    pub fn query_failed(&mut self, generation: u64, offset: usize) {
        if self.generation == generation {
            self.counting = false;
            self.pending.remove(&offset);
            self.failed_pages.insert(offset);
            self.waiting_for_page = false;
            self.hold_until = None;
        }
    }

    pub fn set_first_page(&mut self, generation: u64, offset: usize, rows: Vec<ClipboardRow>) {
        if self.generation != generation {
            return;
        }
        // Keep the previous scroll extent during a same-filter refresh.
        let extent = self.total.max(offset.saturating_add(rows.len()));
        self.set_page(generation, extent, offset, rows);
        self.counting = true;
    }

    pub fn set_total(&mut self, generation: u64, total: usize) {
        if self.generation != generation {
            return;
        }
        self.counting = false;
        self.total = total;
        self.rows.retain(|index, _| *index < total);
        self.row_heights.retain(|index, _| *index < total);
        self.row_geometry = None;
        self.selected = self.selected.min(total.saturating_sub(1));
    }

    pub fn set_page(
        &mut self,
        generation: u64,
        total: usize,
        offset: usize,
        rows: Vec<ClipboardRow>,
    ) {
        if generation != self.generation {
            return;
        }
        self.counting = false;
        self.pending.remove(&offset);
        if self.waiting_for_page {
            self.waiting_for_page = false;
            self.hold_until = None;
            if offset > 0 && rows.is_empty() {
                self.scroll_y = 0.;
                self.selected = 0;
                self.reset_scroll = true;
                if total > 0 {
                    self.request_page(0);
                }
            }
        }
        self.loaded_pages.insert(offset);
        self.total = total;
        self.row_heights.retain(|index, _| *index < total);
        self.selected = self.selected.min(total.saturating_sub(1));
        let end = offset.saturating_add(PAGE).min(total);
        self.rows.retain(|index, _| {
            *index < total
                && !(*index >= offset && *index < end)
                && (self.visible_range.contains(index)
                    || index.abs_diff(self.visible_range.start) < PAGE * 3)
        });
        self.row_heights
            .retain(|index, _| *index < offset || *index >= end);
        self.row_geometry = None;
        for (index, row) in rows
            .into_iter()
            .take(end.saturating_sub(offset))
            .enumerate()
        {
            self.rows.insert(offset + index, Rc::new(row));
        }
    }
    pub fn set_groups(&mut self, groups: Vec<ClipboardGroup>) {
        if self.groups == groups {
            return;
        }
        self.tabs.retain(|tab| {
            tab.group
                .as_ref()
                .is_none_or(|g| groups.iter().any(|group| group.id == *g))
        });
        for tab in &mut self.tabs {
            if let Some(page) = &mut tab.page {
                page.heights.clear();
            }
        }
        let removed_active = self.query.group_id.as_deref().is_some_and(|active| {
            self.groups.iter().any(|group| group.id == active)
                && !groups.iter().any(|group| group.id == active)
        });
        self.groups = groups;
        self.row_heights.clear();
        self.row_geometry = None;
        if removed_active {
            self.query.group_id = None;
            self.selected = 0;
            self.reset_scroll = true;
            self.reset_results();
        }
    }
    fn selected_row(&self) -> Option<Rc<ClipboardRow>> {
        self.rows.get(&self.selected).cloned()
    }
    fn is_multi_selected(&self, row_id: &str) -> bool {
        self.multi_selected.iter().any(|id| id == row_id)
    }
    fn multi_select_position(&self, row_id: &str) -> Option<usize> {
        self.multi_selected.iter().position(|id| id == row_id)
    }
    fn toggle_multi_select(&mut self, row: &ClipboardRow) -> bool {
        if !can_collage_row(row) {
            return false;
        }
        if let Some(pos) = self.multi_select_position(&row.id) {
            self.multi_selected.remove(pos);
        } else {
            self.multi_selected.push(row.id.clone());
        }
        true
    }
    fn collage_targets_for(&self, row: &ClipboardRow) -> Vec<String> {
        if !can_collage_row(row) {
            return Vec::new();
        }
        if self.is_multi_selected(&row.id) {
            self.multi_selected.clone()
        } else {
            vec![row.id.clone()]
        }
    }
    fn emit_collage(&mut self, ids: Vec<String>) {
        let Some(first) = ids.first().cloned() else {
            return;
        };
        let value = Some(ids.join(","));
        self.multi_selected.clear();
        self.emit_action(&first, "addToCollage", value, false);
    }
    fn is_sensitive_redacted(&self, row: &ClipboardRow) -> bool {
        row.is_sensitive
            && self.config.sensitive.redact_secrets
            && self.reveal_sensitive_for.as_deref() != Some(row.id.as_str())
    }
    fn row_has_group(&self, row_id: &str, group_id: &str) -> bool {
        self.rows
            .values()
            .find(|row| row.id == row_id)
            .is_some_and(|row| row.group_ids.iter().any(|id| id == group_id))
    }
    fn row_group_names(&self, row: &ClipboardRow) -> Vec<String> {
        let mut names = Vec::new();
        for group_id in &row.group_ids {
            if let Some(group) = self.groups.iter().find(|group| &group.id == group_id)
                && !names.iter().any(|existing| existing == &group.name)
            {
                names.push(group.name.clone());
            }
        }
        names
    }
    fn toggle_favorite_group(&mut self, row_id: &str, group_id: &str) {
        let is_member = self.row_has_group(row_id, group_id);
        let action = if is_member {
            "removeFavoriteGroup"
        } else {
            "addFavoriteGroup"
        };
        self.emit_action(row_id, action, Some(group_id.to_owned()), false);
        let mut affected = Vec::new();
        for (&index, row) in &mut self.rows {
            if row.id == row_id {
                let mutable = Rc::make_mut(row);
                if is_member {
                    mutable.group_ids.retain(|id| id != group_id);
                } else {
                    if !mutable.group_ids.iter().any(|id| id == group_id) {
                        mutable.group_ids.push(group_id.to_owned());
                    }
                    mutable.is_favorite = true;
                }
                affected.push(index);
            }
        }
        if !affected.is_empty() {
            for index in affected {
                self.row_heights.remove(&index);
            }
            self.row_geometry = None;
        }
    }

    fn remember_tab(&mut self) {
        if self.waiting_for_page || self.generation == 0 {
            return;
        }
        let page = if self.failed_pages.is_empty()
            && !self.counting
            && (self.total == 0
                || self
                    .visible_range
                    .clone()
                    .all(|i| self.rows.contains_key(&i)))
        {
            let first = self.visible_range.start / PAGE * PAGE;
            let last = self.visible_range.end.saturating_sub(1) / PAGE * PAGE;
            let selected = self.selected / PAGE * PAGE;
            let mut rows = std::mem::take(&mut self.rows);
            rows.retain(|i, _| matches!(*i/PAGE*PAGE,x if x==first || x==last || x==selected));
            let mut bytes = rows.values().map(|r| r.retained_bytes()).sum::<usize>()
                + self.row_heights.len() * 48;
            if bytes > TAB_BUDGET {
                // A few large entries must not crowd out a whole visible screen.
                rows.retain(|i, _| self.visible_range.contains(i) || *i == self.selected);
                bytes = rows.values().map(|r| r.retained_bytes()).sum::<usize>()
                    + self.row_heights.len() * 48;
            }
            if bytes <= TAB_BUDGET && (self.total == 0 || rows.contains_key(&self.selected)) {
                let loaded = [first, last, selected]
                    .into_iter()
                    .filter(|i| self.loaded_pages.contains(i))
                    .collect();
                Some(RecentPage {
                    total: self.total,
                    rows,
                    heights: std::mem::take(&mut self.row_heights),
                    layout: self.layout_key,
                    loaded,
                    bytes,
                })
            } else {
                None
            }
        } else {
            None
        };
        self.tabs.push_front(RecentTab {
            category: self.query.category.clone(),
            group: self.query.group_id.clone(),
            selected: self.selected,
            scroll: self.scroll_y,
            visible: self.visible_range.clone(),
            page,
        });
        self.tabs.truncate(TAB_LIMIT);
        let mut remaining = TAB_BUDGET;
        for tab in &mut self.tabs {
            if let Some(p) = &tab.page {
                if p.bytes <= remaining {
                    remaining -= p.bytes;
                } else {
                    tab.page = None;
                }
            }
        }
    }

    fn select_category(&mut self, category: &str) {
        self.switch_filter(category, None);
    }
    fn select_group(&mut self, group_id: String) {
        self.switch_filter("all", Some(group_id));
    }
    fn switch_filter(&mut self, category: &str, group: Option<String>) {
        if self.query.category == category && self.query.group_id == group {
            if !self.failed_pages.is_empty() {
                self.refresh();
            }
            return;
        }
        let cached = self
            .tabs
            .iter()
            .position(|t| t.category == category && t.group == group)
            .and_then(|i| self.tabs.remove(i));
        let can_hold = self.reveal_sensitive_for.is_none()
            && (!self.rows.is_empty() || self.hold_until.is_some());
        self.remember_tab();
        self.query.category = category.to_owned();
        self.query.group_id = group;
        self.clear_cards();
        self.start_generation();
        self.selected = 0;
        self.scroll_y = 0.;
        self.visible_range = 0..0;
        self.reset_scroll = true;
        self.total = 0;
        if let Some(tab) = cached {
            self.scroll_y = tab.scroll;
            self.visible_range = tab.visible;
            self.selected = tab.selected;
            if let Some(page) = tab.page {
                self.total = page.total;
                self.rows = page.rows;
                self.row_heights = page.heights;
                self.layout_key = page.layout;
                self.loaded_pages = page.loaded;
                self.counting = false;
                self.commands
                    .push(PopupCommand::Event(ClipboardPopupEvent::Restored {
                        generation: self.generation,
                        query: self.query.clone(),
                    }));
                return;
            }
        }
        self.waiting_for_page = true;
        if can_hold {
            self.hold_until = Some(Instant::now() + FRAME_GRACE);
        }
        self.request_page(self.visible_range.start);
    }
    fn delete_group(&mut self, group_id: &str) {
        self.emit_action(group_id, "deleteGroup", None, true);
        if self.query.group_id.as_deref() == Some(group_id) {
            self.query.group_id = None;
            self.selected = 0;
            self.reset_scroll = true;
            self.reset_results();
        }
    }
    fn split_visible_groups(
        &self,
        max_inline: usize,
    ) -> (Vec<ClipboardGroup>, Vec<ClipboardGroup>) {
        let visible: Vec<ClipboardGroup> = self
            .groups
            .iter()
            .filter(|group| !group.is_hidden)
            .cloned()
            .collect();
        if max_inline == 0 || visible.len() <= max_inline {
            return (visible, Vec::new());
        }
        let mut inline = visible[..max_inline].to_vec();
        let mut overflow = visible[max_inline..].to_vec();
        if let Some(active) = &self.query.group_id
            && let Some(pos) = overflow.iter().position(|group| &group.id == active)
        {
            let active_group = overflow.remove(pos);
            if let Some(demoted) = inline.pop() {
                overflow.insert(0, demoted);
            }
            inline.push(active_group);
        }
        (inline, overflow)
    }
    fn action(&mut self, row: &Rc<ClipboardRow>, action: &str, confirmed: bool) {
        let action = match action {
            "singleClickPaste" => "paste",
            "singleClickPastePlain" => "pastePlain",
            "singleClickCopy" => "copy",
            "singleClickCopyPlain" => "copyPlain",
            other => other,
        };
        match action {
            "paste" | "pastePlain" | "pastePath" => self.commands.push(PopupCommand::Paste {
                id: row.id.clone(),
                plain: action == "pastePlain" || self.config.content.paste_plain,
                as_path: action == "pastePath" || self.config.content.paste_files_as_path,
            }),
            "note" => {
                self.note_editor = Some((row.id.clone(), row.note.clone().unwrap_or_default()))
            }
            "star" => {
                let next_favorite = !row.is_favorite;
                self.emit_action(&row.id, "star", None, confirmed);
                let mut affected = Vec::new();
                for (&index, cached) in &mut self.rows {
                    if cached.id == row.id {
                        let mutable = Rc::make_mut(cached);
                        mutable.is_favorite = next_favorite;
                        if !next_favorite {
                            mutable.group_ids.clear();
                        }
                        affected.push(index);
                    }
                }
                if !affected.is_empty() {
                    for index in affected {
                        self.row_heights.remove(&index);
                    }
                    self.row_geometry = None;
                }
            }
            "delete" => {
                match self.config.content.delete_policy(
                    row.is_favorite,
                    row.is_pinned,
                    self.query.category == "favorite",
                ) {
                    ClipboardDeletePolicy::Protected => return,
                    ClipboardDeletePolicy::ConfirmationRequired if !confirmed => {
                        self.confirm_delete = Some(row.clone());
                        return;
                    }
                    _ => {}
                }
                self.multi_selected.retain(|id| id != &row.id);
                self.emit_action(&row.id, action, None, confirmed);
            }
            "copy" | "copyPlain" => {
                self.copied_feedback = Some((row.id.clone(), Instant::now()));
                let action = if action == "copyPlain" || self.config.content.copy_plain {
                    "copyPlain"
                } else {
                    "copy"
                };
                self.emit_action(&row.id, action, None, confirmed);
                // The adapter hides only after a successful copy, using copy_then_hide_window.
            }
            "copyFile" => {
                self.copied_feedback = Some((row.id.clone(), Instant::now()));
                self.emit_action(&row.id, "copyFile", None, confirmed);
            }

            "copyClean" | "copySingleLine" => {
                self.copied_feedback = Some((row.id.clone(), Instant::now()));
                self.emit_action(&row.id, action, None, confirmed);
            }
            _ => self.emit_action(&row.id, action, None, confirmed),
        }
    }
    fn emit_action(&mut self, id: &str, action: &str, value: Option<String>, confirmed: bool) {
        self.commands
            .push(PopupCommand::Event(ClipboardPopupEvent::Action {
                id: id.into(),
                action: action.into(),
                value,
                confirmed,
            }));
    }
    pub(crate) fn set_preview_open(&mut self, open: bool) {
        if self.preview_open != open {
            self.preview_open = open;
            if !open {
                self.preview_stats = None;
                self.reveal_sensitive_for = None;
                if let Some(images) = &mut self.images {
                    images.clear_preview();
                }
            }
            self.commands.push(PopupCommand::Preview(open));
        }
    }
    fn ensure_preview_stats(&mut self, row: &Rc<ClipboardRow>) {
        if !is_text_like(&row.kind) {
            self.preview_stats = None;
            return;
        }
        if self
            .preview_stats
            .as_ref()
            .is_some_and(|cached| Rc::ptr_eq(&cached.row, row))
        {
            return;
        }
        let stats = TextStats::estimate(&row.content, row.size);
        let label = stats.format_label();
        #[cfg(test)]
        {
            self.preview_stats_computes += 1;
        }
        self.preview_stats = Some(CachedPreviewStats {
            row: Rc::clone(row),
            stats,
            label,
        });
    }
    /// Sets initial expanded state for offscreen preview captures without queueing a native resize.
    pub(crate) fn with_preview_open(mut self, open: bool) -> Self {
        self.preview_open = open;
        self
    }
    /// Loads a fixed page without the query round-trip, for rendered previews.
    pub fn with_rows(
        config: ClipboardConfig,
        rows: Vec<ClipboardRow>,
        groups: Vec<ClipboardGroup>,
        selected: usize,
    ) -> Self {
        let mut view = Self::new(config);
        view.refresh();
        view.commands.clear();
        view.set_groups(groups);
        let total = rows.len();
        view.set_page(view.generation, total, 0, rows);
        view.selected = selected;
        view
    }
    fn text_layout(&self, context: &Context, row: &ClipboardRow, width: f32) -> Arc<egui::Galley> {
        let lines = if row.kind == "files" {
            self.config.display.file_max_count
        } else {
            self.config.display.text_max_lines
        }
        .clamp(1, 12) as usize;
        let text = if row.kind == "files" {
            file_paths(&row.content)
                .into_iter()
                .take(lines)
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            row.summary
                .as_deref()
                .unwrap_or(&row.content)
                .chars()
                .take(4096)
                .collect()
        };
        let swatch_width = if row.kind == "text" && parse_color(&row.content).is_some() {
            50.0
        } else {
            0.0
        };
        let mut job = egui::text::LayoutJob::simple(
            text,
            egui::FontId::proportional(CARD_FONT),
            theme::TEXT,
            (width - swatch_width).max(40.0),
        );
        job.wrap.max_rows = lines;
        job.wrap.break_anywhere = true;
        context.fonts(|fonts| fonts.layout_job(job))
    }

    fn body_height(&self, context: &Context, row: &ClipboardRow, width: f32) -> f32 {
        let tags_height = if self.row_group_names(row).is_empty() {
            0.0
        } else {
            CARD_TAGS_GAP + CARD_TAGS_HEIGHT
        };
        if row.is_sensitive && self.config.sensitive.redact_secrets {
            return 22.0 + tags_height;
        }
        if row.kind == "image" && self.config.content.show_original_preview {
            return (self.config.display.image_max_height as f32).clamp(96.0, 110.0) + tags_height;
        }
        let line_height =
            context.fonts(|fonts| fonts.row_height(&egui::FontId::proportional(CARD_FONT)));
        let swatch_height = if row.kind == "text" && parse_color(&row.content).is_some() {
            22.0
        } else {
            0.0
        };
        self.text_layout(context, row, width)
            .size()
            .y
            .max(line_height)
            .max(swatch_height)
            + tags_height
    }
    fn draw_favorite_group_picker(
        &mut self,
        ui: &mut egui::Ui,
        row_id: &str,
        in_context_menu: bool,
    ) {
        ui.set_min_width(164.0);
        if !in_context_menu {
            ui.label(theme::strong(ui, "收藏到分组", 12.5));
            ui.add_space(2.0);
        }
        let groups = self.groups.clone();
        if groups.is_empty() {
            ui.label(theme::faint("暂无分组"));
        } else {
            for group in groups {
                let mut checked = self.row_has_group(row_id, &group.id);
                let label = if group.is_hidden {
                    format!("{}（已隐藏）", group.name)
                } else {
                    group.name.clone()
                };
                if ui.checkbox(&mut checked, label).changed() {
                    self.toggle_favorite_group(row_id, &group.id);
                }
            }
        }
        ui.separator();
        if ui.add(theme::small_button("+ 新建分组")).clicked() {
            self.group_editor = Some((String::new(), String::new()));
            if in_context_menu {
                ui.close_menu();
            } else {
                ui.memory_mut(|memory| memory.close_popup());
            }
        }
    }
    fn draw_header(&mut self, context: &Context) {
        egui::TopBottomPanel::top("clipboard-header")
            .show_separator_line(true)
            .frame(
                egui::Frame::new()
                    .fill(theme::NAV_BG)
                    .inner_margin(egui::Margin::symmetric(10, 8)),
            )
            .show(context, |ui| {
                let drag_rect = egui::Rect::from_min_size(
                    ui.min_rect().min,
                    egui::vec2((ui.available_width() - 184.0).max(40.0), 24.0),
                );
                if ui
                    .interact(drag_rect, ui.id().with("header-drag"), egui::Sense::drag())
                    .drag_started()
                {
                    self.commands.push(PopupCommand::Drag);
                }
                ui.horizontal(|ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        theme::icon(ui, IconKind::Clipboard, theme::ACCENT_LIGHT);
                        ui.add(
                            egui::Label::new(theme::strong(ui, tr("clipboard.title"), 14.5))
                                .selectable(false),
                        );
                    });
                    theme::pill(
                        ui,
                        if !self.failed_pages.is_empty() {
                            tr("clipboard.operation_failed").to_string()
                        } else if self.counting {
                            tr("clipboard.loading").to_string()
                        } else {
                            format!("{} {}", self.total, tr("clipboard.count_unit"))
                        },
                        theme::TEXT_MUTED,
                        theme::TOOL_CHIP,
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if ui
                            .add(theme::small_button("×").min_size(egui::vec2(26.0, 24.0)))
                            .on_hover_text(tr("clipboard.close"))
                            .clicked()
                        {
                            self.commands.push(PopupCommand::Hide);
                        }
                        if ui
                            .add(
                                theme::IconButton::new(
                                    if self.manage_groups {
                                        theme::ButtonKind::ChipSelected
                                    } else {
                                        theme::ButtonKind::Small
                                    },
                                    tr("clipboard.groups_short"),
                                )
                                .icon(IconKind::Folder)
                                .min_size(egui::vec2(0.0, 24.0)),
                            )
                            .on_hover_text(tr("clipboard.groups"))
                            .clicked()
                        {
                            self.manage_groups = !self.manage_groups;
                        }
                        if ui
                            .add(
                                theme::IconButton::new(
                                    if self.fixed {
                                        theme::ButtonKind::ChipSelected
                                    } else {
                                        theme::ButtonKind::Small
                                    },
                                    tr("clipboard.fixed_short"),
                                )
                                .icon(IconKind::Pin)
                                .min_size(egui::vec2(0.0, 24.0)),
                            )
                            .on_hover_text(tr("clipboard.fixed"))
                            .clicked()
                        {
                            self.fixed = !self.fixed;
                            self.commands.push(PopupCommand::Fixed(self.fixed));
                        }
                    });
                });
                ui.add_space(6.0);
                let search_id = egui::Id::new("clipboard-search");
                if self.focus_search {
                    ui.memory_mut(|memory| memory.request_focus(search_id));
                    self.focus_search = false;
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let toggle_width = 70.0;
                    let search_width = (ui.available_width() - toggle_width - 6.0).max(120.0);
                    let response = theme::edit_with_icon(
                        ui,
                        egui::TextEdit::singleline(&mut self.query.text)
                            .id(search_id)
                            .hint_text(
                                egui::RichText::new(tr("clipboard.search"))
                                    .color(theme::TEXT_FAINT),
                            )
                            .margin(egui::Margin {
                                left: theme::ICON_GUTTER,
                                right: 10,
                                top: 6,
                                bottom: 6,
                            })
                            .desired_width(
                                (search_width - f32::from(theme::ICON_GUTTER) - 10.0).max(48.0),
                            ),
                        IconKind::Search,
                    );
                    if response.changed() {
                        self.selected = 0;
                        self.reset_scroll = true;
                        self.reset_results();
                    }
                    let toggle_label = if self.preview_open {
                        "收起"
                    } else {
                        "展开"
                    };
                    let toggle_icon = if self.preview_open {
                        IconKind::Back
                    } else {
                        IconKind::ChevronRight
                    };
                    let toggle_kind = if self.preview_open {
                        theme::ButtonKind::ChipSelected
                    } else {
                        theme::ButtonKind::Secondary
                    };
                    if ui
                        .add(
                            theme::IconButton::new(toggle_kind, toggle_label)
                                .icon(toggle_icon)
                                .min_size(egui::vec2(toggle_width, 30.0)),
                        )
                        .on_hover_text(if self.preview_open {
                            "收起详情预览 (Space / Esc)"
                        } else {
                            "展开详情预览 (Space)"
                        })
                        .clicked()
                    {
                        self.set_preview_open(!self.preview_open);
                    }
                });
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
                    for category in ["all", "text", "image", "files", "favorite"] {
                        let label = tr(&format!("clipboard.category.{category}"));
                        let selected =
                            self.query.category == category && self.query.group_id.is_none();
                        let response = if category == "favorite" {
                            theme::icon_chip(ui, IconKind::Star, label, selected)
                        } else {
                            theme::chip(ui, label, selected)
                        };
                        if response.clicked() {
                            self.select_category(category);
                        }
                    }
                    let (inline_groups, overflow_groups) =
                        self.split_visible_groups(MAX_INLINE_GROUPS);
                    for group in inline_groups {
                        let active = self.query.group_id.as_ref() == Some(&group.id);
                        let display = truncate_label(&group.name, 10);
                        let response = theme::chip(ui, display, active).on_hover_text(&group.name);
                        if response.clicked() {
                            self.select_group(group.id.clone());
                        }
                        response.context_menu(|ui| {
                            if ui.button(tr("clipboard.rename_group")).clicked() {
                                self.group_editor = Some((group.id.clone(), group.name.clone()));
                                ui.close_menu();
                            }
                            if ui.button(tr("clipboard.hide_group")).clicked() {
                                self.emit_action(&group.id, "toggleGroup", None, false);
                                ui.close_menu();
                            }
                            if ui.button(tr("clipboard.delete_group")).clicked() {
                                self.delete_group(&group.id);
                                ui.close_menu();
                            }
                        });
                    }
                    if !overflow_groups.is_empty() {
                        let overflow_id = ui.make_persistent_id("clipboard-groups-overflow");
                        let overflow_open = ui.memory(|memory| memory.is_popup_open(overflow_id));
                        let overflow_btn = theme::icon_chip(
                            ui,
                            IconKind::ChevronDown,
                            format!("+{}组", overflow_groups.len()),
                            overflow_open,
                        )
                        .on_hover_text("查看更多分组");
                        if overflow_btn.clicked() {
                            ui.memory_mut(|memory| memory.toggle_popup(overflow_id));
                        }
                        egui::popup_below_widget(
                            ui,
                            overflow_id,
                            &overflow_btn,
                            egui::PopupCloseBehavior::CloseOnClickOutside,
                            |ui| {
                                ui.set_min_width(148.0);
                                for group in &overflow_groups {
                                    let active = self.query.group_id.as_ref() == Some(&group.id);
                                    let item = ui
                                        .selectable_label(active, &group.name)
                                        .on_hover_text(&group.name);
                                    if item.clicked() {
                                        self.select_group(group.id.clone());
                                        ui.memory_mut(|memory| memory.close_popup());
                                    }
                                }
                                ui.separator();
                                if ui
                                    .add(theme::small_button(tr("clipboard.groups")))
                                    .clicked()
                                {
                                    self.manage_groups = true;
                                    ui.memory_mut(|memory| memory.close_popup());
                                }
                            },
                        );
                    }
                    if theme::icon_chip(ui, IconKind::Plus, "新组", false)
                        .on_hover_text(tr("clipboard.create_group"))
                        .clicked()
                    {
                        self.group_editor = Some((String::new(), String::new()));
                    }
                });
                if !self.multi_selected.is_empty() {
                    ui.add_space(6.0);
                    egui::Frame::new()
                        .fill(theme::ACCENT_SOFT)
                        .stroke(theme::stroke(1.0, theme::ACCENT_BORDER))
                        .corner_radius(7)
                        .inner_margin(egui::Margin::symmetric(8, 5))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(theme::strong(
                                    ui,
                                    format!("已选 {} 张图片", self.multi_selected.len()),
                                    12.5,
                                ));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        if ui
                                            .add(
                                                theme::small_button("清空")
                                                    .min_size(egui::vec2(0.0, 24.0)),
                                            )
                                            .clicked()
                                        {
                                            self.multi_selected.clear();
                                        }
                                        if ui
                                            .add(
                                                theme::primary_button("加入拼图")
                                                    .icon(IconKind::Puzzle)
                                                    .min_size(egui::vec2(0.0, 24.0)),
                                            )
                                            .on_hover_text("将选中的图片一并加入拼图画布")
                                            .clicked()
                                        {
                                            let targets = self.multi_selected.clone();
                                            self.emit_collage(targets);
                                        }
                                    },
                                );
                            });
                        });
                }
            });
    }
    fn draw_preview(&mut self, context: &Context) {
        let preview_width = preview_panel_width(context.screen_rect().width());
        egui::SidePanel::right("clipboard-preview")
            .exact_width(preview_width)
            .resizable(false)
            .show_separator_line(true)
            .frame(
                egui::Frame::new()
                    .fill(theme::NAV_BG)
                    .inner_margin(egui::Margin::symmetric(14, 10)),
            )
            .show(context, |ui| {
                let drag_rect = egui::Rect::from_min_size(
                    ui.min_rect().min,
                    egui::vec2((ui.available_width() - 36.0).max(40.0), 24.0),
                );
                if ui
                    .interact(
                        drag_rect,
                        ui.id().with("preview-header-drag"),
                        egui::Sense::drag(),
                    )
                    .drag_started()
                {
                    self.commands.push(PopupCommand::Drag);
                }
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(theme::strong(ui, tr("clipboard.preview"), 14.5))
                            .selectable(false),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(theme::small_button("×").min_size(egui::vec2(26.0, 24.0)))
                            .on_hover_text("收起预览 (Esc)")
                            .clicked()
                        {
                            self.set_preview_open(false);
                        }
                    });
                });
                ui.add_space(6.0);
                let has_preview_image = self.selected_row().is_some_and(|row| {
                    !self.is_sensitive_redacted(&row)
                        && row.kind == "image"
                        && row.image_path.is_some()
                });
                if !has_preview_image && let Some(images) = &mut self.images {
                    images.clear_preview();
                }
                let Some(row) = self.selected_row() else {
                    self.preview_stats = None;
                    ui.add_space(40.0);
                    ui.vertical_centered(|ui| {
                        ui.label(theme::faint(if self.counting || !self.pending.is_empty() {
                            tr("clipboard.loading")
                        } else {
                            "选择一条记录查看详情".to_owned()
                        }));
                    });
                    return;
                };
                let redacted = self.is_sensitive_redacted(&row);
                let text_like = is_text_like(&row.kind);
                if !redacted && text_like {
                    self.ensure_preview_stats(&row);
                } else {
                    self.preview_stats = None;
                }
                let color = (row.kind == "text")
                    .then(|| parse_color(&row.content))
                    .flatten();
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                    kind_badge(ui, &row, color);
                    let mut meta_parts = Vec::new();
                    if let Some(source) = &row.source {
                        meta_parts.push(source.clone());
                    }
                    if (!text_like || redacted)
                        && let Some(size) = metadata(&row)
                    {
                        meta_parts.push(size);
                    }
                    if let Some(time) = row.created_at.as_deref().and_then(local_time_label) {
                        meta_parts.push(time);
                    }
                    if !meta_parts.is_empty() {
                        ui.label(theme::muted(meta_parts.join(" · ")));
                    }
                });
                if let Some(cached) = &self.preview_stats {
                    ui.add_space(4.0);
                    ui.label(theme::muted(cached.label.as_str()));
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if theme::icon_button(
                        ui,
                        IconKind::Star,
                        if row.is_favorite {
                            theme::WARNING
                        } else {
                            theme::TEXT_MUTED
                        },
                        row.is_favorite,
                    )
                    .on_hover_text(action_label("star", &row))
                    .clicked()
                    {
                        self.action(&row, "star", false);
                    }
                    let group_popup_id = ui.make_persistent_id(("preview-fav-groups", &row.id));
                    let group_popup_open = ui.memory(|memory| memory.is_popup_open(group_popup_id));
                    let has_groups = !row.group_ids.is_empty();
                    let group_btn = theme::icon_button(
                        ui,
                        IconKind::Folder,
                        if has_groups || group_popup_open {
                            theme::ACCENT_LIGHT
                        } else {
                            theme::TEXT_MUTED
                        },
                        has_groups || group_popup_open,
                    )
                    .on_hover_text("收藏到分组");
                    if group_btn.clicked() {
                        ui.memory_mut(|memory| memory.toggle_popup(group_popup_id));
                    }
                    egui::popup_below_widget(
                        ui,
                        group_popup_id,
                        &group_btn,
                        egui::PopupCloseBehavior::CloseOnClickOutside,
                        |ui| {
                            self.draw_favorite_group_picker(ui, &row.id, false);
                        },
                    );
                    if theme::icon_button(
                        ui,
                        IconKind::Pin,
                        if row.is_pinned {
                            theme::ACCENT_LIGHT
                        } else {
                            theme::TEXT_MUTED
                        },
                        row.is_pinned,
                    )
                    .on_hover_text(action_label("pinItem", &row))
                    .clicked()
                    {
                        self.action(&row, "pinItem", false);
                    }
                    if theme::icon_button(
                        ui,
                        IconKind::Note,
                        if row.note.is_some() {
                            theme::ACCENT_LIGHT
                        } else {
                            theme::TEXT_MUTED
                        },
                        row.note.is_some(),
                    )
                    .on_hover_text("编辑备注")
                    .clicked()
                    {
                        self.action(&row, "note", false);
                    }
                    if row.kind == "image" && !self.is_sensitive_redacted(&row) {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if ui
                                .add(theme::small_button("打开").min_size(egui::vec2(0.0, 24.0)))
                                .on_hover_text("用系统默认程序打开原件")
                                .clicked()
                            {
                                self.action(&row, "openFile", false);
                            }
                            if ui
                                .add(theme::small_button("原文件").min_size(egui::vec2(0.0, 24.0)))
                                .on_hover_text("复制图片原文件到剪贴板")
                                .clicked()
                            {
                                self.action(&row, "copyFile", false);
                            }
                        });
                    }

                    if !redacted && text_like {
                        let text_menu_id = ui.make_persistent_id(("preview-text-actions", &row.id));
                        let text_menu_open = ui.memory(|memory| memory.is_popup_open(text_menu_id));
                        let text_menu_btn = ui
                            .add(
                                theme::IconButton::new(
                                    if text_menu_open {
                                        theme::ButtonKind::ChipSelected
                                    } else {
                                        theme::ButtonKind::Small
                                    },
                                    "纯文本",
                                )
                                .icon(IconKind::ChevronDown)
                                .min_size(egui::vec2(0.0, 24.0)),
                            )
                            .on_hover_text("纯文本复制与空白处理（仅影响本次复制）");
                        if text_menu_btn.clicked() {
                            ui.memory_mut(|memory| memory.toggle_popup(text_menu_id));
                        }
                        egui::popup_below_widget(
                            ui,
                            text_menu_id,
                            &text_menu_btn,
                            egui::PopupCloseBehavior::CloseOnClickOutside,
                            |ui| {
                                ui.set_min_width(148.0);
                                if matches!(row.kind.as_str(), "html" | "rtf")
                                    && ui.button("仅复制无格式文本").clicked()
                                {
                                    self.action(&row, "copyPlain", false);
                                    ui.memory_mut(|memory| memory.close_popup());
                                }
                                if ui
                                    .button("清理多余空白并复制")
                                    .on_hover_text("保留段落，仅影响本次复制")
                                    .clicked()
                                {
                                    self.action(&row, "copyClean", false);
                                    ui.memory_mut(|memory| memory.close_popup());
                                }
                                if ui
                                    .button("合并为单行并复制")
                                    .on_hover_text("连续空白换一个空格，仅影响本次复制")
                                    .clicked()
                                {
                                    self.action(&row, "copySingleLine", false);
                                    ui.memory_mut(|memory| memory.close_popup());
                                }
                            },
                        );
                    }
                });
                let group_names = self.row_group_names(&row);
                if !group_names.is_empty() {
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                        for name in group_names.iter().take(4) {
                            theme::badge(
                                ui,
                                truncate_label(name, 8),
                                11.5,
                                theme::ACCENT_LIGHT,
                                theme::ACCENT_SOFT,
                                egui::vec2(6.0, 2.0),
                                5,
                            );
                        }
                    });
                }
                ui.add_space(8.0);
                let sep_rect = ui.available_rect_before_wrap();
                ui.painter().hline(
                    sep_rect.left()..=sep_rect.right(),
                    sep_rect.top(),
                    theme::stroke(1.0, theme::NAV_DIVIDER),
                );
                ui.add_space(8.0);
                if redacted {
                    theme::callout(ui, theme::Tone::Warning, tr("clipboard.sensitive"));
                    ui.add_space(8.0);
                    if ui
                        .add(theme::secondary_button(tr("clipboard.reveal_sensitive")))
                        .clicked()
                    {
                        self.reveal_sensitive_for = Some(row.id.clone());
                    }
                } else {
                    let stats_truncated = self
                        .preview_stats
                        .as_ref()
                        .is_some_and(|cached| cached.stats.truncated);
                    let can_collage = can_collage_row(&row);
                    let buttons_height = if can_collage { 70.0 } else { 34.0 };
                    let pin = !row.is_sensitive && (row.kind == "image" || text_like);
                    let buttons = egui::Rect::from_min_size(
                        egui::pos2(
                            ui.min_rect().left(),
                            ui.max_rect().bottom() - buttons_height,
                        ),
                        egui::vec2(ui.available_width(), buttons_height),
                    );
                    let reserve_actions = buttons.top() >= ui.cursor().top() + 45.0;
                    if reserve_actions {
                        let copied = self.copied_feedback.as_ref().is_some_and(|(id, t)| {
                            *id == row.id && t.elapsed() < Duration::from_secs(1)
                        });
                        if can_collage {
                            let top_row = egui::Rect::from_min_size(
                                buttons.min,
                                egui::vec2(buttons.width(), 32.0),
                            );
                            let mut bar = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(top_row)
                                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            );
                            bar.spacing_mut().item_spacing.x = 6.0;
                            let main_width = (top_row.width() - 76.0).max(66.0);
                            if bar
                                .add(
                                    theme::primary_button("粘贴")
                                        .icon(IconKind::Clipboard)
                                        .min_size(egui::vec2(main_width, 32.0)),
                                )
                                .on_hover_text("粘贴到之前的窗口 (Enter)")
                                .clicked()
                            {
                                self.action(&row, "paste", false);
                            }
                            if bar
                                .add(
                                    theme::secondary_button("复制")
                                        .icon(if copied {
                                            IconKind::Check
                                        } else {
                                            IconKind::Copy
                                        })
                                        .min_size(egui::vec2(70.0, 32.0)),
                                )
                                .clicked()
                            {
                                self.action(&row, "copy", false);
                            }

                            let bottom_row = egui::Rect::from_min_size(
                                egui::pos2(buttons.left(), buttons.top() + 38.0),
                                egui::vec2(buttons.width(), 32.0),
                            );
                            let mut row2 = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(bottom_row)
                                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            );
                            row2.spacing_mut().item_spacing.x = 6.0;
                            let collage_targets = self.collage_targets_for(&row);
                            let collage_label = if collage_targets.len() > 1 {
                                format!("加入拼图 ({})", collage_targets.len())
                            } else {
                                "加入拼图".to_owned()
                            };
                            let collage_width = (bottom_row.width() - 76.0).max(88.0);
                            if row2
                                .add(
                                    theme::secondary_button("贴图")
                                        .icon(IconKind::Pin)
                                        .min_size(egui::vec2(70.0, 32.0)),
                                )
                                .on_hover_text("贴到桌面并保存在贴图历史中")
                                .clicked()
                            {
                                self.emit_action(&row.id, "desktopPin", None, false);
                            }
                            if row2
                                .add(
                                    theme::secondary_button(collage_label)
                                        .icon(IconKind::Puzzle)
                                        .min_size(egui::vec2(collage_width, 32.0)),
                                )
                                .on_hover_text("直接送入拼图画布，不覆盖剪贴板")
                                .clicked()
                            {
                                self.emit_collage(collage_targets);
                            }
                        } else {
                            let mut bar = ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(buttons)
                                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            );
                            bar.spacing_mut().item_spacing.x = 6.0;
                            let has_room = pin && buttons.width() >= 222.0;
                            let main_width =
                                (buttons.width() - if has_room { 156.0 } else { 84.0 }).max(66.0);
                            if bar
                                .add(
                                    theme::primary_button("粘贴")
                                        .icon(IconKind::Clipboard)
                                        .min_size(egui::vec2(main_width, 32.0)),
                                )
                                .on_hover_text("粘贴到之前的窗口 (Enter)")
                                .clicked()
                            {
                                self.action(&row, "paste", false);
                            }
                            if bar
                                .add(
                                    theme::secondary_button("复制")
                                        .icon(if copied {
                                            IconKind::Check
                                        } else {
                                            IconKind::Copy
                                        })
                                        .min_size(egui::vec2(70.0, 32.0)),
                                )
                                .clicked()
                            {
                                self.action(&row, "copy", false);
                            }
                            if has_room
                                && bar
                                    .add(
                                        theme::secondary_button("贴图")
                                            .icon(IconKind::Pin)
                                            .min_size(egui::vec2(70.0, 32.0)),
                                    )
                                    .on_hover_text("贴到桌面并保存在贴图历史中")
                                    .clicked()
                            {
                                self.emit_action(&row.id, "desktopPin", None, false);
                            }
                        }
                    }
                    let content_height = if reserve_actions {
                        buttons.top() - ui.cursor().top() - 8.0
                    } else {
                        ui.available_height()
                    };
                    egui::ScrollArea::vertical()
                        .max_height(content_height)
                        .id_salt("clipboard-preview-scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            if let Some(color) = color {
                                let (swatch, _) = ui.allocate_exact_size(
                                    egui::vec2(ui.available_width().min(220.0), 40.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().rect(
                                    swatch,
                                    8,
                                    color,
                                    theme::stroke(1.0, theme::SWATCH_BORDER),
                                    egui::StrokeKind::Inside,
                                );
                                ui.add_space(8.0);
                            }
                            if row.kind == "image" {
                                self.image(ui, &row, true, 1200.0, true);
                                self.draw_preview_image_tags(ui, &row);
                            } else if row.kind == "files" {
                                for path in file_paths(&row.content) {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(path).size(12.5).color(theme::TEXT),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                    ui.add_space(4.0);
                                }
                            } else {
                                let (excerpt, excerpt_truncated) =
                                    preview_excerpt(&row.content, PREVIEW_MAX_CHARS);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(excerpt).size(13.5).color(theme::TEXT),
                                    )
                                    .wrap()
                                    .selectable(true),
                                );
                                if stats_truncated || excerpt_truncated {
                                    ui.add_space(6.0);
                                    ui.label(theme::faint(
                                        "仅展示前段摘要，复制与粘贴仍使用完整原文",
                                    ));
                                }
                            }
                            if let Some(note) =
                                row.note.as_deref().filter(|note| !note.trim().is_empty())
                            {
                                ui.add_space(10.0);
                                egui::Frame::new()
                                    .fill(theme::CARD)
                                    .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                                    .corner_radius(8)
                                    .inner_margin(egui::Margin::same(8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.label(theme::faint("备注"));
                                        ui.add_space(2.0);
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(note)
                                                    .size(12.5)
                                                    .color(theme::TEXT_MUTED),
                                            )
                                            .wrap()
                                            .selectable(true),
                                        );
                                    });
                            }
                        });
                }
            });
    }
    fn finish_frame(&mut self, context: &Context) -> Vec<PopupCommand> {
        self.dialogs(context);
        let modal = self.note_editor.is_some()
            || self.group_editor.is_some()
            || self.confirm_delete.is_some()
            || self.manage_groups;
        let popup_open = context.memory(|memory| memory.any_popup_open());
        let hovered_gif = if modal || popup_open {
            self.frame_hovered_gif = None;
            None
        } else {
            self.frame_hovered_gif.take()
        };
        if let Some(images) = &mut self.images {
            images.sync_hover_gif(context, hovered_gif);
        }
        std::mem::take(&mut self.commands)
    }

    pub fn draw(&mut self, context: &Context) -> Vec<PopupCommand> {
        self.frame_hovered_gif = None;
        if let Some((_, since)) = &self.copied_feedback {
            if since.elapsed() >= Duration::from_secs(1) {
                self.copied_feedback = None;
            } else {
                context
                    .request_repaint_after(Duration::from_secs(1).saturating_sub(since.elapsed()));
            }
        }
        self.keyboard(context);
        // The preview remains in the same native surface so it cannot steal activation.
        // Place it before the header/list so expanding to 720px keeps the 420px list column stable.
        if self.preview_open {
            self.draw_preview(context);
            if context.screen_rect().width() < 600.0 {
                return self.finish_frame(context);
            }
        } else if let Some(images) = &mut self.images {
            images.clear_preview();
        }
        let before_header = self.generation;
        self.draw_header(context);
        if self.generation != before_header && !self.waiting_for_page && !self.counting {
            // The expanded preview and active chip were painted before the click.
            context.request_discard("restore clipboard filter");
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(8, 6)),
            )
            .show(context, |ui| {
                if self.total == 0 {
                    ui.add_space(40.0);
                    ui.vertical_centered(|ui| {
                        ui.label(theme::faint(tr(if !self.failed_pages.is_empty() {
                            "clipboard.operation_failed"
                        } else if self.pending.is_empty() {
                            "clipboard.empty"
                        } else {
                            "clipboard.loading"
                        })));
                    });
                }
                if self.waiting_for_page || self.total == 0 {
                    return;
                }
                let overhead = CARD_PADDING * 2.0 + CARD_HEADER + CARD_BODY_GAP + CARD_GAP;
                ui.spacing_mut().item_spacing.y = 0.0;
                let mut scroll = egui::ScrollArea::vertical()
                    .id_salt("clipboard-list")
                    .auto_shrink([false, false]);
                if self.reset_scroll {
                    scroll = scroll.vertical_scroll_offset(self.scroll_y);
                    self.reset_scroll = false;
                }
                let drawn = scroll.show_viewport(ui, |ui, viewport| {
                    let width = ui.available_width();
                    let line_height = context
                        .fonts(|fonts| fonts.row_height(&egui::FontId::proportional(CARD_FONT)));
                    let layout_key = [
                        width.to_bits(),
                        line_height.to_bits(),
                        self.config.display.text_max_lines,
                        self.config.display.file_max_count,
                        self.config.display.image_max_height,
                        u32::from(self.config.content.show_original_preview),
                        u32::from(self.config.sensitive.redact_secrets),
                    ];
                    if self.layout_key != Some(layout_key) {
                        self.row_heights.clear();
                        self.row_geometry = None;
                        self.layout_key = Some(layout_key);
                    }
                    let mut heights_changed = false;
                    for (&index, row) in &self.rows {
                        if !self.row_heights.contains_key(&index) {
                            let height = overhead
                                + self.body_height(context, row, width - CARD_PADDING * 2.0);
                            self.row_heights.insert(index, height);
                            heights_changed = true;
                        }
                    }
                    let estimated = overhead
                        + line_height * self.config.display.text_max_lines.clamp(1, 12) as f32;
                    let cached = self
                        .row_geometry
                        .as_ref()
                        .filter(|geometry| {
                            !heights_changed
                                && geometry.total == self.total
                                && geometry.estimated.to_bits() == estimated.to_bits()
                        })
                        .cloned();
                    let geometry = cached.unwrap_or_else(|| {
                        let geometry =
                            Rc::new(RowGeometry::new(self.total, estimated, &self.row_heights));
                        self.row_geometry = Some(geometry.clone());
                        geometry
                    });
                    ui.set_height(geometry.offset(self.total));
                    let origin = ui.max_rect().min;
                    if self.scroll_selection && self.total > 0 {
                        let selection = egui::Rect::from_min_max(
                            origin + egui::vec2(0.0, geometry.offset(self.selected)),
                            origin + egui::vec2(width, geometry.offset(self.selected + 1)),
                        );
                        ui.scroll_to_rect(selection, Some(egui::Align::Center));
                        self.scroll_selection = false;
                    }
                    let start = geometry.row_at(viewport.min.y);
                    let end = geometry
                        .row_at(viewport.max.y)
                        .saturating_add(1)
                        .min(self.total);
                    self.visible_range = start..end;
                    let rect = egui::Rect::from_min_max(
                        origin + egui::vec2(0.0, geometry.offset(start)),
                        origin + egui::vec2(width, geometry.offset(end)),
                    );
                    let mut visible = ui.new_child(egui::UiBuilder::new().max_rect(rect));
                    visible.skip_ahead_auto_ids(start);
                    for index in start..end {
                        if !self.loaded_pages.contains(&(index / PAGE * PAGE)) {
                            self.request_page(index);
                        }
                        let row_height = geometry.offset(index + 1) - geometry.offset(index);
                        let Some(row) = self.rows.get(&index).cloned() else {
                            self.request_page(index);
                            visible.allocate_ui(egui::vec2(width, row_height), |ui| {
                                ui.label(theme::faint(tr("clipboard.loading")));
                            });
                            continue;
                        };
                        visible.push_id(&row.id, |ui| {
                            self.card(ui, index, &row, row_height, row_height - overhead);
                        });
                    }
                });
                self.scroll_y = drawn.state.offset.y;
            });
        self.finish_frame(context)
    }
    /// Fixed geometry keeps quick actions and feedback from shifting neighbouring content.
    fn card(
        &mut self,
        ui: &mut egui::Ui,
        index: usize,
        row: &Rc<ClipboardRow>,
        row_height: f32,
        body_height: f32,
    ) {
        let (outer, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), row_height),
            egui::Sense::click_and_drag(),
        );
        let rect = outer.shrink2(egui::vec2(0.0, CARD_GAP * 0.5));
        let is_hovered = ui.rect_contains_pointer(rect);
        let is_selected = index == self.selected;
        let multi_pos = self.multi_select_position(&row.id);
        let is_multi_selected = multi_pos.is_some();
        let folder_popup_id = ui.make_persistent_id(("clip-fav-groups", &row.id));
        let folder_popup_open = ui.memory(|memory| memory.is_popup_open(folder_popup_id));
        let show_actions = is_hovered || is_selected || folder_popup_open;
        let (fill, stroke) = if is_selected || is_multi_selected {
            (
                theme::CARD_SELECTED,
                theme::stroke(1.0, theme::ACCENT_LIGHT),
            )
        } else if is_hovered {
            (
                theme::CARD_HOVER,
                theme::stroke(1.0, theme::CARD_HOVER_BORDER),
            )
        } else {
            (theme::CARD, theme::stroke(1.0, theme::CARD_BORDER))
        };
        ui.painter()
            .rect(rect, 8, fill, stroke, egui::StrokeKind::Inside);
        if is_selected || is_multi_selected {
            let accent_bar = egui::Rect::from_min_max(
                egui::pos2(rect.left() + 1.0, rect.top() + 8.0),
                egui::pos2(rect.left() + 3.5, rect.bottom() - 8.0),
            );
            ui.painter().rect_filled(accent_bar, 2, theme::ACCENT_LIGHT);
        }
        let inner = rect.shrink(CARD_PADDING);
        let mut card = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        card.set_clip_rect(rect.intersect(ui.clip_rect()));
        card.spacing_mut().item_spacing = egui::vec2(8.0, 0.0);
        let color = (row.kind == "text")
            .then(|| parse_color(&row.content))
            .flatten();
        let group_names = self.row_group_names(row);
        let copied = self
            .copied_feedback
            .as_ref()
            .is_some_and(|(id, since)| id == &row.id && since.elapsed() < Duration::from_secs(1));
        let right_reserved = if show_actions {
            let actions_width = 132.0;
            let actions_rect = egui::Rect::from_min_size(
                egui::pos2(inner.right() - actions_width, inner.top()),
                egui::vec2(actions_width, 24.0),
            );
            let mut actions = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(actions_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            actions.spacing_mut().item_spacing.x = 3.0;
            for (action, icon, active, tint) in [
                (
                    "copy",
                    if copied {
                        IconKind::Check
                    } else {
                        IconKind::Copy
                    },
                    copied,
                    theme::SUCCESS,
                ),
                ("star", IconKind::Star, row.is_favorite, theme::WARNING),
            ] {
                let button = theme::icon_button(
                    &mut actions,
                    icon,
                    if active { tint } else { theme::TEXT_FAINT },
                    active,
                )
                .on_hover_text(action_label(action, row));
                if button.clicked() {
                    self.action(row, action, false);
                    ui.ctx().request_repaint();
                }
            }
            let has_groups = !row.group_ids.is_empty();
            let folder_hint = if group_names.is_empty() {
                "收藏到分组".to_owned()
            } else {
                format!("收藏到分组：{}", group_names.join("、"))
            };
            let folder_response = theme::icon_button(
                &mut actions,
                IconKind::Folder,
                if has_groups || folder_popup_open {
                    theme::ACCENT_LIGHT
                } else {
                    theme::TEXT_FAINT
                },
                has_groups || folder_popup_open,
            )
            .on_hover_text(folder_hint);
            if folder_response.clicked() {
                self.selected = index;
                actions.memory_mut(|memory| memory.toggle_popup(folder_popup_id));
            }
            let placement =
                if folder_response.rect.bottom() + 180.0 > actions.ctx().screen_rect().bottom() {
                    egui::AboveOrBelow::Above
                } else {
                    egui::AboveOrBelow::Below
                };
            egui::popup_above_or_below_widget(
                &actions,
                folder_popup_id,
                &folder_response,
                placement,
                egui::PopupCloseBehavior::CloseOnClickOutside,
                |ui| {
                    self.draw_favorite_group_picker(ui, &row.id, false);
                },
            );
            for (action, icon, active, tint) in [
                ("pinItem", IconKind::Pin, row.is_pinned, theme::ACCENT_LIGHT),
                ("delete", IconKind::Trash, false, theme::DANGER),
            ] {
                let button = theme::icon_button(
                    &mut actions,
                    icon,
                    if active { tint } else { theme::TEXT_FAINT },
                    active,
                )
                .on_hover_text(action_label(action, row));
                if button.hovered() && action == "delete" {
                    theme::draw_icon(
                        actions.painter(),
                        button.rect.shrink(4.0),
                        icon,
                        theme::DANGER,
                    );
                }
                if button.clicked() {
                    self.action(row, action, false);
                    ui.ctx().request_repaint();
                }
            }
            actions_width + 6.0
        } else {
            let mut markers = Vec::new();
            if copied {
                markers.push((IconKind::Check, theme::SUCCESS));
            }
            if row.is_pinned {
                markers.push((IconKind::Pin, theme::ACCENT_LIGHT));
            }
            if row.is_favorite {
                markers.push((IconKind::Star, theme::WARNING));
            }
            if markers.is_empty() {
                0.0
            } else {
                let width = markers.len() as f32 * 16.0 + (markers.len() - 1) as f32 * 4.0;
                let mut x = inner.right() - width;
                let center_y = inner.top() + CARD_HEADER * 0.5;
                for (icon, tint) in markers {
                    theme::draw_icon(
                        ui.painter(),
                        egui::Rect::from_center_size(
                            egui::pos2(x + 7.0, center_y),
                            egui::Vec2::splat(12.0),
                        ),
                        icon,
                        tint,
                    );
                    x += 20.0;
                }
                width + 6.0
            }
        };
        let meta_rect = egui::Rect::from_min_max(
            inner.min,
            egui::pos2(
                (inner.right() - right_reserved).max(inner.left() + 40.0),
                inner.top() + CARD_HEADER,
            ),
        );
        let mut meta = card.new_child(
            egui::UiBuilder::new()
                .max_rect(meta_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        meta.set_clip_rect(meta_rect.intersect(ui.clip_rect()));
        kind_badge(&mut meta, row, color);
        if let Some(pos) = multi_pos {
            theme::badge(
                &mut meta,
                format!("已选 {}", pos + 1),
                11.0,
                theme::ACCENT_LIGHT,
                theme::ACCENT_SOFT,
                egui::vec2(5.0, 1.0),
                4,
            );
        }
        let mut details = Vec::new();
        if let Some(source) = &row.source {
            details.push(source.clone());
        }
        if let Some(size) = metadata(row) {
            details.push(size);
        }
        if let Some(time) = row.created_at.as_deref().and_then(local_time_label) {
            details.push(time);
        }
        meta.add(
            egui::Label::new(
                egui::RichText::new(details.join(" · "))
                    .size(12.0)
                    .color(theme::TEXT_MUTED),
            )
            .truncate(),
        );
        card.allocate_space(egui::vec2(inner.width(), CARD_HEADER));
        card.add_space(CARD_BODY_GAP);
        let tags_height = if group_names.is_empty() {
            0.0
        } else {
            CARD_TAGS_GAP + CARD_TAGS_HEIGHT
        };
        let content_body_height = (body_height - tags_height).max(20.0);
        let redacted = row.is_sensitive && self.config.sensitive.redact_secrets;
        if redacted {
            card.horizontal(|ui| {
                theme::icon(ui, IconKind::Lock, theme::TEXT_MUTED);
                ui.label(theme::muted(tr("clipboard.sensitive")));
            });
        } else if row.kind == "image" && self.config.content.show_original_preview {
            let max_height = (self.config.display.image_max_height as f32)
                .clamp(96.0, 110.0)
                .min(content_body_height);
            self.image(&mut card, row, false, max_height, is_hovered);
        } else {
            let swatch_size = egui::vec2(40.0, 22.0);
            let text_left = inner.left() + color.map_or(0.0, |_| swatch_size.x + 10.0);
            let galley = self.text_layout(card.ctx(), row, inner.width());
            // The card reserves exactly its measured content height, with only the shared padding.
            let content_height = galley.size().y.max(color.map_or(0.0, |_| swatch_size.y));
            let top = card.cursor().top() + ((content_body_height - content_height) * 0.5).max(0.0);
            let middle = top + content_height * 0.5;
            if let Some(color) = color {
                card.painter().rect(
                    egui::Rect::from_min_size(
                        egui::pos2(inner.left(), middle - swatch_size.y * 0.5),
                        swatch_size,
                    ),
                    5,
                    color,
                    theme::stroke(1.0, theme::SWATCH_BORDER),
                    egui::StrokeKind::Inside,
                );
            }
            let text_top = middle - galley.size().y * 0.5;
            card.painter()
                .galley(egui::pos2(text_left, text_top), galley, theme::TEXT);
        }
        if !group_names.is_empty() {
            let tags_rect = egui::Rect::from_min_max(
                egui::pos2(inner.left(), inner.bottom() - CARD_TAGS_HEIGHT),
                inner.max,
            );
            let mut tags = card.new_child(
                egui::UiBuilder::new()
                    .max_rect(tags_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            tags.set_clip_rect(tags_rect.intersect(ui.clip_rect()));
            tags.spacing_mut().item_spacing.x = 4.0;
            for name in group_names.iter().take(3) {
                theme::badge(
                    &mut tags,
                    truncate_label(name, 8),
                    11.0,
                    theme::ACCENT_LIGHT,
                    theme::ACCENT_SOFT,
                    egui::vec2(5.0, 1.0),
                    4,
                );
            }
            if group_names.len() > 3 {
                theme::badge(
                    &mut tags,
                    format!("+{}", group_names.len() - 3),
                    11.0,
                    theme::TEXT_MUTED,
                    theme::TOOL_CHIP,
                    egui::vec2(5.0, 1.0),
                    4,
                );
            }
        }
        if response.drag_started() && !redacted {
            let paths = if let Some(path) = &row.image_path {
                vec![path.clone()]
            } else if row.kind == "files" {
                file_paths(&row.content)
                    .into_iter()
                    .map(PathBuf::from)
                    .collect()
            } else {
                Vec::new()
            };
            if !paths.is_empty() {
                self.commands.push(PopupCommand::FileDrag(paths));
            }
        }
        let ctrl_image_click = ui.input(|input| input.modifiers.ctrl) && can_collage_row(row);
        if response.clicked() {
            self.selected = index;
            ui.memory_mut(|memory| memory.surrender_focus(egui::Id::new("clipboard-search")));
            if ctrl_image_click {
                self.toggle_multi_select(row);
            } else {
                if !ui.input(|input| input.modifiers.ctrl) {
                    self.multi_selected.clear();
                }
                match self.config.content.auto_paste.as_str() {
                    "singleClickPaste" => self.action(row, "paste", false),
                    "singleClickCopy" => self.action(row, "copy", false),
                    _ => {}
                }
            }
        }
        if !ctrl_image_click
            && response.double_clicked()
            && self.config.content.auto_paste == "doubleClickPaste"
        {
            self.action(row, "paste", false);
        }
        if !ctrl_image_click
            && response.double_clicked()
            && self.config.content.auto_paste == "doubleClickCopy"
        {
            self.action(row, "copy", false);
        }
        if response.clicked_by(egui::PointerButton::Middle) {
            let action = self.config.content.middle_click.clone();
            if action != "disabled" {
                self.action(row, &action, false);
            }
        }
        response.context_menu(|ui| {
            if !row.is_sensitive && (row.kind == "image" || is_text_like(&row.kind)) {
                if can_collage_row(row) {
                    let targets = self.collage_targets_for(row);
                    let label = if targets.len() > 1 {
                        format!("加入拼图（已选 {} 张）", targets.len())
                    } else {
                        "加入拼图".to_owned()
                    };
                    if ui
                        .button(label)
                        .on_hover_text("直接送入拼图画布，不覆盖剪贴板")
                        .clicked()
                    {
                        self.emit_collage(targets);
                        ui.close_menu();
                    }
                }
                for (label, action) in [
                    ("钉成便签", "desktopNote"),
                    ("追加到当前便签", "appendNote"),
                ] {
                    if ui
                        .button(label)
                        .on_hover_text(if action == "appendNote" {
                            "追加到最近操作的可见便签，没有时新建"
                        } else {
                            "生成可编辑的独立副本"
                        })
                        .clicked()
                    {
                        self.emit_action(&row.id, action, None, false);
                        ui.close_menu();
                    }
                }
                ui.separator();
            }
            for (action, caption) in context_actions(row) {
                if ui.button(caption).clicked() {
                    if action == "preview" {
                        self.selected = index;
                        self.set_preview_open(true);
                    } else {
                        self.action(row, action, false);
                    }
                    ui.close_menu();
                }
            }
            self.draw_image_tag_context_menu(ui, row);
            ui.separator();
            ui.menu_button("收藏到分组", |ui| {
                self.draw_favorite_group_picker(ui, &row.id, true);
            });
            ui.menu_button(
                format!("{}（单组归类）", tr("clipboard.move_group")),
                |ui| {
                    if ui.button(tr("clipboard.category.all")).clicked() {
                        self.emit_action(&row.id, "moveGroup", None, false);
                        ui.close_menu();
                    }
                    for group in self.groups.clone() {
                        if ui.button(&group.name).clicked() {
                            self.emit_action(&row.id, "moveGroup", Some(group.id), false);
                            ui.close_menu();
                        }
                    }
                },
            );
        });
    }
    fn keyboard(&mut self, context: &Context) {
        let editing = context.wants_keyboard_input();
        let popup_open = context.memory(|memory| memory.any_popup_open());
        let events = context.input(|input| input.events.clone());
        let mut ime_commit = false;
        for event in &events {
            if let egui::Event::Ime(event) = event {
                match event {
                    egui::ImeEvent::Enabled | egui::ImeEvent::Preedit(_) => self.composing = true,
                    egui::ImeEvent::Commit(_) => {
                        self.composing = false;
                        ime_commit = true;
                    }
                    egui::ImeEvent::Disabled => self.composing = false,
                }
            }
        }
        let modal = self.note_editor.is_some()
            || self.tag_confirm.is_some()
            || self.tag_editor.is_some()
            || self.group_editor.is_some()
            || self.confirm_delete.is_some()
            || self.manage_groups;
        if !editing
            && !modal
            && !popup_open
            && events.iter().any(|event| {
                matches!(event,
                    egui::Event::Text(text) if !text.trim().is_empty()
                ) || matches!(
                    event,
                    egui::Event::Ime(
                        egui::ImeEvent::Enabled
                            | egui::ImeEvent::Preedit(_)
                            | egui::ImeEvent::Commit(_)
                    )
                )
            })
        {
            self.focus_search = true;
        }
        if self.composing || ime_commit {
            return;
        }
        if context.input_mut(|input| input.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            if popup_open {
                context.memory_mut(|memory| memory.close_popup());
            } else if modal {
                self.note_editor = None;
                self.tag_confirm = None;
                self.tag_editor = None;
                self.group_editor = None;
                self.confirm_delete = None;
                self.manage_groups = false;
            } else if self.preview_open {
                self.set_preview_open(false);
            } else if !self.multi_selected.is_empty() {
                self.multi_selected.clear();
            } else {
                self.commands.push(PopupCommand::Hide);
            }
            return;
        }
        if modal || popup_open {
            return;
        }
        if context.input(|input| input.key_pressed(Key::ArrowDown)) {
            self.selected = self
                .selected
                .saturating_add(1)
                .min(self.total.saturating_sub(1));
            self.scroll_selection = true;
        }
        if context.input(|input| input.key_pressed(Key::ArrowUp)) {
            self.selected = self.selected.saturating_sub(1);
            self.scroll_selection = true;
        }
        if self.scroll_selection && !self.rows.contains_key(&self.selected) {
            self.request_page(self.selected);
        }
        if !editing
            && self.config.preview.space_enabled
            && (self.preview_open || self.rows.contains_key(&self.selected))
            && context.input_mut(|input| input.consume_key(egui::Modifiers::NONE, Key::Space))
        {
            self.set_preview_open(!self.preview_open);
        }
        if let Some(row) = self.rows.get(&self.selected).cloned() {
            if context.input_mut(|input| input.consume_key(egui::Modifiers::NONE, Key::Enter)) {
                self.action(&row, "paste", false);
            }
            if !editing && context.input(|input| input.key_pressed(Key::Delete)) {
                self.action(&row, "delete", false);
            }
        }
    }
    fn image(
        &mut self,
        ui: &mut egui::Ui,
        row: &ClipboardRow,
        preview: bool,
        max_height: f32,
        play_on_hover: bool,
    ) {
        let Some(path) = &row.image_path else {
            ui.label(tr("clipboard.image_unavailable"));
            return;
        };
        if self.images.is_none() {
            match Images::new(ui.ctx().clone()) {
                Ok(images) => self.images = Some(images),
                Err(error) => {
                    ui.label(tr("clipboard.image_unavailable"));
                    self.commands
                        .push(PopupCommand::Event(ClipboardPopupEvent::Error(
                            error.to_string(),
                        )));
                    return;
                }
            }
        }
        let is_gif = is_gif_path(path);
        let static_texture = self
            .images
            .as_mut()
            .and_then(|images| images.texture(ui.ctx(), path, preview));
        let animated_texture = if is_gif && play_on_hover {
            self.images
                .as_mut()
                .and_then(|images| images.gif_texture(ui.ctx(), path, preview))
        } else {
            None
        };
        if let Some(texture) = animated_texture.or(static_texture) {
            let size = texture.size_vec2();
            let factor = (ui.available_width() / size.x)
                .min(max_height.max(1.0) / size.y)
                .min(1.0);
            let widget = egui::Image::new((texture.id(), size * factor))
                .corner_radius(if preview { 8 } else { 6 });
            if preview {
                let response = ui.add(widget.sense(egui::Sense::drag()));
                if response.drag_started() {
                    self.commands
                        .push(PopupCommand::FileDrag(vec![path.clone()]));
                }
                if is_gif && play_on_hover && response.hovered() {
                    self.frame_hovered_gif = Some(GifTarget {
                        path: path.clone(),
                        preview: true,
                    });
                }
            } else {
                ui.add(widget);
                if is_gif && play_on_hover {
                    self.frame_hovered_gif = Some(GifTarget {
                        path: path.clone(),
                        preview: false,
                    });
                }
            }
        } else {
            let failed = self
                .images
                .as_ref()
                .is_some_and(|images| images.is_failed(path, preview));
            ui.label(theme::faint(tr(if failed {
                "clipboard.image_unavailable"
            } else {
                "clipboard.image_loading"
            })));
        }
    }
    fn dialogs(&mut self, context: &Context) {
        if let Some(row) = self.confirm_delete.clone() {
            egui::Window::new(tr("clipboard.delete_confirm"))
                .collapsible(false)
                .show(context, |ui| {
                    ui.label(tr("clipboard.delete_warning"));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(theme::danger_button(tr("clipboard.confirm")))
                            .clicked()
                        {
                            self.action(&row, "delete", true);
                            self.confirm_delete = None;
                        }
                        if ui
                            .add(theme::secondary_button(tr("clipboard.cancel")))
                            .clicked()
                        {
                            self.confirm_delete = None;
                        }
                    });
                });
        }
        if let Some((id, mut note)) = self.note_editor.clone() {
            let mut close = false;
            egui::Window::new(tr("clipboard.action.note"))
                .collapsible(false)
                .show(context, |ui| {
                    ui.text_edit_multiline(&mut note);
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(theme::primary_button(tr("clipboard.save")))
                            .clicked()
                        {
                            self.emit_action(&id, "note", Some(note.clone()), false);
                            close = true;
                        }
                        if ui
                            .add(theme::secondary_button(tr("clipboard.cancel")))
                            .clicked()
                        {
                            close = true;
                        }
                    });
                });
            self.note_editor = if close { None } else { Some((id, note)) };
        }
        if self.manage_groups {
            egui::Window::new(tr("clipboard.groups"))
                .collapsible(false)
                .show(context, |ui| {
                    if ui
                        .add(
                            theme::primary_button(tr("clipboard.create_group"))
                                .icon(IconKind::Plus),
                        )
                        .clicked()
                    {
                        self.group_editor = Some((String::new(), String::new()));
                    }
                    ui.add_space(6.0);
                    for group in self.groups.clone() {
                        ui.horizontal(|ui| {
                            ui.add(egui::Label::new(truncate_label(&group.name, 9)).truncate())
                                .on_hover_text(&group.name);
                            if ui
                                .add(theme::small_button(tr("clipboard.rename_group")))
                                .clicked()
                            {
                                self.group_editor = Some((group.id.clone(), group.name.clone()));
                            }
                            if ui
                                .add(theme::small_button(tr(if group.is_hidden {
                                    "clipboard.show_group"
                                } else {
                                    "clipboard.hide_group"
                                })))
                                .clicked()
                            {
                                self.emit_action(&group.id, "toggleGroup", None, false);
                            }
                            if ui
                                .add(theme::danger_button(tr("clipboard.delete_group")))
                                .clicked()
                            {
                                self.delete_group(&group.id);
                            }
                        });
                    }
                    ui.add_space(6.0);
                    if ui
                        .add(theme::secondary_button(tr("clipboard.close")))
                        .clicked()
                    {
                        self.manage_groups = false;
                    }
                });
        }
        if let Some((id, mut name)) = self.group_editor.clone() {
            let mut close = false;
            egui::Window::new(tr("clipboard.group_name"))
                .collapsible(false)
                .show(context, |ui| {
                    let input = ui.text_edit_singleline(&mut name);
                    let can_save = !name.trim().is_empty();
                    let submit = can_save
                        && input.lost_focus()
                        && ui.input(|input| input.key_pressed(Key::Enter));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let clicked = ui
                            .add_enabled(can_save, theme::primary_button(tr("clipboard.save")))
                            .clicked();
                        if submit || clicked {
                            self.emit_action(
                                &id,
                                if id.is_empty() {
                                    "createGroup"
                                } else {
                                    "renameGroup"
                                },
                                Some(name.trim().into()),
                                false,
                            );
                            close = true;
                        }
                        if ui
                            .add(theme::secondary_button(tr("clipboard.cancel")))
                            .clicked()
                        {
                            close = true;
                        }
                    });
                });
            self.group_editor = if close { None } else { Some((id, name)) };
        }
        self.draw_image_tag_dialogs(context);
    }
}
fn file_paths(content: &str) -> Vec<String> {
    serde_json::from_str(content).unwrap_or_else(|_| vec![content.into()])
}

/// Sparse measured heights preserve virtual scrolling without allocating an entry for every DB row.
struct RowGeometry {
    total: usize,
    estimated: f32,
    corrections: Vec<(usize, f32)>,
}

impl RowGeometry {
    fn new(total: usize, estimated: f32, measured: &BTreeMap<usize, f32>) -> Self {
        let mut delta = 0.0;
        let corrections = measured
            .range(..total)
            .map(|(&index, &height)| {
                delta += height - estimated;
                (index, delta)
            })
            .collect();
        Self {
            total,
            estimated,
            corrections,
        }
    }

    fn offset(&self, index: usize) -> f32 {
        let index = index.min(self.total);
        let count = self.corrections.partition_point(|(row, _)| *row < index);
        index as f32 * self.estimated
            + count
                .checked_sub(1)
                .map_or(0.0, |last| self.corrections[last].1)
    }

    fn row_at(&self, y: f32) -> usize {
        let (mut low, mut high) = (0, self.total);
        while low < high {
            let middle = low + (high - low) / 2;
            if self.offset(middle + 1) <= y {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }
}

const CARD_PADDING: f32 = 7.0;
const CARD_HEADER: f32 = 26.0;
const CARD_BODY_GAP: f32 = 4.0;
const CARD_TAGS_GAP: f32 = 5.0;
const CARD_TAGS_HEIGHT: f32 = 18.0;
const CARD_GAP: f32 = 6.0;
const CARD_FONT: f32 = 14.5;
const MAX_INLINE_GROUPS: usize = 4;

fn preview_panel_width(screen_width: f32) -> f32 {
    if screen_width < 600.0 {
        screen_width
    } else if screen_width >= 660.0 {
        (screen_width - 420.0).clamp(240.0, 300.0)
    } else {
        (screen_width * 0.42).clamp(160.0, 260.0)
    }
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn kind_badge(ui: &mut egui::Ui, row: &ClipboardRow, color: Option<egui::Color32>) {
    let is_gif = row.kind == "image" && row.image_path.as_deref().is_some_and(is_gif_path);
    let (text, fg, bg) = match (row.kind.as_str(), color) {
        (_, Some(_)) => (tr("clipboard.kind_color"), theme::TEXT, theme::TOOL_CHIP),
        ("html", _) => ("HTML".to_owned(), theme::PURPLE, theme::PURPLE_BG),
        ("rtf", _) => ("RTF".to_owned(), theme::PURPLE, theme::PURPLE_BG),
        ("image", _) if is_gif => ("GIF".to_owned(), theme::GREEN, theme::GREEN_BG),
        ("image", _) => (
            tr("clipboard.category.image"),
            theme::GREEN,
            theme::GREEN_BG,
        ),
        ("files", _) => (
            tr("clipboard.category.files"),
            theme::ORANGE,
            theme::ORANGE_BG,
        ),
        _ => (
            tr("clipboard.category.text"),
            theme::ACCENT_LIGHT,
            theme::ACCENT_SOFT,
        ),
    };
    theme::badge(ui, text, 12.5, fg, bg, egui::vec2(6.0, 1.0), 5);
}

fn metadata(row: &ClipboardRow) -> Option<String> {
    match row.kind.as_str() {
        "files" => Some(format!(
            "{} {}",
            file_paths(&row.content).len(),
            tr("clipboard.file_unit")
        )),
        "image" => row.size.map(crate::treemap::bytes),
        _ => {
            if let Some(full_bytes) = row.size.filter(|&bytes| bytes as usize > row.content.len()) {
                Some(crate::treemap::bytes(full_bytes))
            } else {
                Some(format!(
                    "{} {}",
                    row.content.chars().count(),
                    tr("clipboard.char_unit")
                ))
            }
        }
    }
}

fn action_label(action: &str, row: &ClipboardRow) -> String {
    match action {
        "star" if row.is_favorite => tr("clipboard.unstar"),
        "star" => tr("clipboard.star"),
        "pinItem" if row.is_pinned => tr("clipboard.unpin"),
        "pinItem" => tr("clipboard.pin"),
        _ => tr(&format!("clipboard.action.{action}")),
    }
}

/// Recognises `#RGB`, `#RRGGBB`, `#RRGGBBAA` and `rgb(r, g, b)` colour values.
fn parse_color(text: &str) -> Option<egui::Color32> {
    let text = text.trim();
    if let Some(hex) = text.strip_prefix('#') {
        let digits = |range: std::ops::Range<usize>| u8::from_str_radix(hex.get(range)?, 16).ok();
        return match hex.len() {
            3 => {
                let channel = |index: usize| digits(index..index + 1).map(|value| value * 17);
                Some(egui::Color32::from_rgb(
                    channel(0)?,
                    channel(1)?,
                    channel(2)?,
                ))
            }
            6 | 8 => Some(egui::Color32::from_rgb(
                digits(0..2)?,
                digits(2..4)?,
                digits(4..6)?,
            )),
            _ => None,
        };
    }
    let inner = text
        .strip_prefix("rgb(")
        .or_else(|| text.strip_prefix("rgba("))?
        .strip_suffix(')')?;
    let mut channels = inner.split(',').map(|part| part.trim().parse::<u8>().ok());
    Some(egui::Color32::from_rgb(
        channels.next()??,
        channels.next()??,
        channels.next()??,
    ))
}

/// Converts an RFC 3339 UTC timestamp to local "HH:MM", or "MM-DD HH:MM" for other days.
fn local_time_label(created_at: &str) -> Option<String> {
    use windows::Win32::{
        Foundation::SYSTEMTIME,
        System::{SystemInformation::GetLocalTime, Time::SystemTimeToTzSpecificLocalTime},
    };
    let field = |range: std::ops::Range<usize>| created_at.get(range)?.parse::<u16>().ok();
    let utc = SYSTEMTIME {
        wYear: field(0..4)?,
        wMonth: field(5..7)?,
        wDay: field(8..10)?,
        wHour: field(11..13)?,
        wMinute: field(14..16)?,
        wSecond: field(17..19)?,
        ..Default::default()
    };
    let mut local = SYSTEMTIME::default();
    unsafe { SystemTimeToTzSpecificLocalTime(None, &utc, &mut local) }.ok()?;
    let now = unsafe { GetLocalTime() };
    Some(
        if (now.wYear, now.wMonth, now.wDay) == (local.wYear, local.wMonth, local.wDay) {
            format!("{:02}:{:02}", local.wHour, local.wMinute)
        } else {
            format!(
                "{:02}-{:02} {:02}:{:02}",
                local.wMonth, local.wDay, local.wHour, local.wMinute
            )
        },
    )
}

fn can_collage_row(row: &ClipboardRow) -> bool {
    !row.is_sensitive && row.kind == "image" && row.image_path.is_some()
}

fn context_actions(row: &ClipboardRow) -> Vec<(&'static str, String)> {
    let mut actions = match row.kind.as_str() {
        "image" => vec![
            ("preview", "查看大图"),
            ("copyFile", "复制原文件"),
            ("openFile", "打开原件"),
            ("reveal", "打开图片所在文件夹"),
        ],
        "files" => vec![
            ("reveal", "打开文件所在文件夹"),
            ("copyPlain", "复制文件路径"),
        ],
        "text" | "html" | "rtf" => vec![("preview", "查看完整内容")],
        _ => Vec::new(),
    };
    if is_text_like(&row.kind)
        && (row.content.trim_start().starts_with("https://")
            || row.content.trim_start().starts_with("http://"))
    {
        actions.push(("openLink", "在浏览器中打开链接"));
    }
    if matches!(row.kind.as_str(), "html" | "rtf") {
        actions.push(("copyPlain", "仅复制无格式文本"));
    }
    if is_text_like(&row.kind) {
        actions.push(("copyClean", "清理多余空白并复制"));
        actions.push(("copySingleLine", "合并为单行并复制"));
    }
    actions.push(("note", "编辑备注"));
    actions
        .into_iter()
        .map(|(key, label)| (key, label.into()))
        .collect()
}

fn normalize_shell_path(path: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let native = canonical.to_string_lossy().replace('/', "\\");
    if let Some(unc) = native.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else {
        PathBuf::from(native.strip_prefix(r"\\?\").unwrap_or(&native))
    }
}

/// The caller owns the OLE apartment; the returned data object owns its PIDL copies.
fn shell_file_data_object(
    paths: &[PathBuf],
) -> anyhow::Result<windows::Win32::System::Com::IDataObject> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        Win32::UI::Shell::{
            BHID_DataObject, Common::ITEMIDLIST, ILCreateFromPathW, ILFree, IShellItemArray,
            SHCreateShellItemArrayFromIDLists,
        },
        core::PCWSTR,
    };
    struct Pidls(Vec<*const ITEMIDLIST>);
    impl Drop for Pidls {
        fn drop(&mut self) {
            for &pidl in &self.0 {
                unsafe { ILFree(Some(pidl)) };
            }
        }
    }
    anyhow::ensure!(!paths.is_empty(), "没有可拖出的文件");
    unsafe {
        let mut pidls = Pidls(Vec::with_capacity(paths.len()));
        for path in paths {
            anyhow::ensure!(path.exists(), "文件已不存在：{}", path.display());
            let path = normalize_shell_path(path);
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            let pidl = ILCreateFromPathW(PCWSTR(wide.as_ptr()));
            anyhow::ensure!(!pidl.is_null(), "无法创建文件拖放对象：{}", path.display());
            pidls.0.push(pidl);
        }
        let items: IShellItemArray = SHCreateShellItemArrayFromIDLists(&pidls.0)?;
        Ok(items.BindToHandler(None, &BHID_DataObject)?)
    }
}

/// Shell data objects supply CF_HDROP and the other formats expected by Explorer and upload targets.
pub(crate) fn start_file_drag(paths: &[PathBuf]) -> anyhow::Result<()> {
    use windows::Win32::{
        System::Ole::{
            DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, OleInitialize, OleUninitialize,
        },
        UI::{Input::KeyboardAndMouse::ReleaseCapture, Shell::SHDoDragDrop},
    };
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            unsafe { OleUninitialize() };
        }
    }
    unsafe {
        OleInitialize(None)?;
        let _apartment = Apartment;
        let data = shell_file_data_object(paths)?;
        let _ = ReleaseCapture();
        SHDoDragDrop(
            None,
            &data,
            None,
            DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, kind: &str) -> ClipboardRow {
        ClipboardRow {
            id: id.into(),
            kind: kind.into(),
            content: "example".into(),
            summary: None,
            note: None,
            image_tags: None,
            is_sensitive: false,
            is_favorite: false,
            is_pinned: false,
            group_ids: Vec::new(),
            image_path: None,
            source: None,
            size: None,
            created_at: None,
        }
    }

    fn draw_frame(view: &mut ClipboardView, context: &Context, width: f32) {
        drop(context.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 1600.0),
                )),
                ..Default::default()
            },
            |context| drop(view.draw(context)),
        ));
    }

    #[test]
    fn cached_row_heights_follow_width_and_display_settings() {
        let context = Context::default();
        let mut config = ClipboardConfig::default();
        config.display.text_max_lines = 12;
        config.display.file_max_count = 4;
        config.display.image_max_height = 110;
        config.content.show_original_preview = true;
        config.sensitive.redact_secrets = false;
        let mut text = row("text", "text");
        text.content = "word ".repeat(40);
        let mut files = row("files", "files");
        files.content = r#"["first","second","third","fourth"]"#.into();
        let mut secret = row("secret", "text");
        secret.content = "first\nsecond\nthird\nfourth".into();
        secret.is_sensitive = true;
        let mut view = ClipboardView::with_rows(
            config,
            vec![text, files, row("image", "image"), secret],
            vec![],
            0,
        );
        draw_frame(&mut view, &context, 620.0);
        let wide = view.row_heights.clone();
        draw_frame(&mut view, &context, 620.0);
        assert_eq!(view.row_heights, wide);

        draw_frame(&mut view, &context, 260.0);
        let narrow_text = view.row_heights[&0];
        assert!(narrow_text > wide[&0]);
        view.config.sensitive.redact_secrets = true;
        draw_frame(&mut view, &context, 260.0);
        assert!(view.row_heights[&3] < wide[&3]);

        view.config.display.text_max_lines = 1;
        draw_frame(&mut view, &context, 260.0);
        assert!(view.row_heights[&0] < narrow_text);
        view.config.display.file_max_count = 1;
        draw_frame(&mut view, &context, 260.0);
        assert!(view.row_heights[&1] < wide[&1]);

        view.config.display.image_max_height = 96;
        draw_frame(&mut view, &context, 260.0);
        let smaller_image = view.row_heights[&2];
        assert!(smaller_image < wide[&2]);
        view.config.content.show_original_preview = false;
        draw_frame(&mut view, &context, 260.0);
        assert!(view.row_heights[&2] < smaller_image);
    }

    #[test]
    fn refreshed_page_remeasures_changed_content_and_discards_removed_heights() {
        let context = Context::default();
        let mut config = ClipboardConfig::default();
        config.display.text_max_lines = 12;
        let mut view = ClipboardView::with_rows(
            config,
            vec![row("old", "text"), row("removed", "text")],
            vec![],
            0,
        );
        draw_frame(&mut view, &context, 620.0);
        let original = view.row_heights.clone();
        let previous = view.generation;
        view.refresh();
        view.set_page(previous, 0, 0, vec![]);
        assert_eq!(view.row_heights, original);

        let mut changed = row("changed", "text");
        changed.content = "first\nsecond\nthird".into();
        view.set_page(view.generation, 1, 0, vec![changed]);
        assert!(view.row_heights.is_empty());
        draw_frame(&mut view, &context, 620.0);
        assert!(view.row_heights[&0] > original[&0]);
        assert_eq!(view.row_heights.len(), 1);
    }

    #[test]
    fn refreshing_later_pages_preserves_visible_rows_and_geometry() {
        let mut view = ClipboardView::new(ClipboardConfig::default());
        view.reset_scroll = false;
        view.visible_range = PAGE * 4..PAGE * 4 + 8;
        view.set_page(0, PAGE * 8, PAGE * 4, vec![row("visible", "text")]);
        view.row_heights.insert(PAGE * 4, 93.0);
        view.refresh();
        assert!(view.commands.iter().any(|command| matches!(
            command,
            PopupCommand::Event(ClipboardPopupEvent::Query { query, .. })
                if query.offset == PAGE * 4
        )));
        view.set_page(view.generation, PAGE * 8, 0, vec![row("newest", "text")]);
        assert_eq!(view.rows[&(PAGE * 4)].id, "visible");
        assert_eq!(view.row_heights[&(PAGE * 4)], 93.0);
        view.set_page(
            view.generation,
            PAGE * 8,
            PAGE * 4,
            vec![row("updated", "text")],
        );
        assert_eq!(view.rows[&(PAGE * 4)].id, "updated");
        assert!(!view.row_heights.contains_key(&(PAGE * 4)));
    }

    #[test]
    fn recent_filters_restore_scroll_and_selection_without_a_second_read() {
        let mut view = ClipboardView::with_rows(
            ClipboardConfig::default(),
            vec![row("a", "text")],
            vec![],
            0,
        );
        let ctx = Context::default();
        view.select_category("text");
        assert!(view.defer_present(&ctx) && view.selected_row().is_none());
        let g = view.generation;
        view.set_page(
            g,
            PAGE,
            0,
            (0..PAGE).map(|i| row(&i.to_string(), "text")).collect(),
        );
        view.selected = 10;
        view.scroll_y = 780.;
        view.reveal_sensitive_for = Some("10".into());
        draw_frame(&mut view, &ctx, 620.);
        let y = view.scroll_y;
        assert!(y > 0.);
        view.select_category("image");
        let late = view.generation;
        assert!(view.selected_row().is_none() && view.reveal_sensitive_for.is_none());
        assert!(!view.defer_present(&ctx));
        view.select_category("text");
        assert!(
            !view
                .commands
                .iter()
                .any(|c| matches!(c, PopupCommand::Event(ClipboardPopupEvent::Query { .. })))
        );
        assert!(matches!(
            view.commands.last(),
            Some(PopupCommand::Event(ClipboardPopupEvent::Restored { .. }))
        ));
        view.set_page(late, 1, 0, vec![row("late", "image")]);
        assert_eq!(view.selected_row().unwrap().id, "10");
        assert!(view.reveal_sensitive_for.is_none());
        draw_frame(&mut view, &ctx, 620.);
        assert!((view.scroll_y - y).abs() < 1.);
        let generation = view.generation;
        view.select_category("text");
        assert_eq!(generation, view.generation);
        view.select_group("g".into());
        view.set_page(view.generation, 1, 0, vec![row("group-row", "text")]);
        view.select_category("text");
        assert!(!view.history_changed(crate::TransientPopupWindow::kind_mask("image")));
        assert!(view.selected_row().is_some());
        view.select_group("g".into());
        assert!(view.waiting_for_page && view.selected_row().is_none());
        view.set_page(view.generation, 1, 0, vec![row("group-new", "text")]);
        assert!(view.history_changed(u8::MAX));
        view.select_category("text");
        assert!(view.selected_row().is_none() && view.waiting_for_page);
        view.query_failed(view.generation, 0);
        assert!(!view.defer_present(&ctx));
        view.select_category("text");
        assert!(view.pending.contains(&0));
    }
    #[test]
    fn recent_filters_have_bounded_retention_and_clear_on_hide_or_search() {
        let mut view = ClipboardView::new(ClipboardConfig::default());
        for i in 0..16 {
            view.select_group(i.to_string());
            let mut item = row("item", "text");
            item.content = "x".repeat(TAB_BUDGET / 3);
            view.set_page(view.generation, 1, 0, vec![item]);
        }
        assert_eq!(view.tabs.len(), TAB_LIMIT);
        assert!(
            view.tabs
                .iter()
                .filter_map(|t| t.page.as_ref())
                .map(|p| p.bytes)
                .sum::<usize>()
                <= TAB_BUDGET
        );
        view.query.text.push('a');
        view.reset_results();
        assert!(view.tabs.is_empty());
        view.set_page(view.generation, 1, 0, vec![row("item", "text")]);
        view.select_category("text");
        assert!(!view.tabs.is_empty());
        view.hidden();
        assert!(view.tabs.is_empty());
    }

    #[test]
    fn changing_filters_discards_old_cards_and_late_counts() {
        let mut view = ClipboardView::with_rows(
            ClipboardConfig::default(),
            vec![row("old", "text")],
            vec![],
            0,
        );
        let old = view.generation;
        view.query.text = "中文".into();
        view.reset_scroll = true;
        view.reset_results();
        let current = view.generation;
        assert!(view.rows.is_empty());
        view.set_first_page(old, 0, vec![row("late", "text")]);
        assert!(view.rows.is_empty());
        view.set_first_page(current, 0, vec![row("new", "text")]);
        view.set_total(old, 0);
        assert_eq!(view.rows[&0].id, "new");
        assert!(view.counting);
        view.set_total(current, PAGE * 5);
        assert_eq!(view.total, PAGE * 5);
        assert!(!view.counting);

        view.query.text.clear();
        view.reset_results();
        view.query_failed(current, 0);
        assert!(view.pending.contains(&0));
        view.query_failed(view.generation, 0);
        assert!(view.pending.is_empty());
        view.request_page(0);
        assert!(view.pending.is_empty());
        view.refresh();
        assert!(view.pending.contains(&0));
    }

    #[test]
    fn refreshing_keeps_cards_until_current_generation_arrives() {
        let mut view = ClipboardView::with_rows(
            ClipboardConfig::default(),
            vec![row("old", "text"), row("removed", "text")],
            vec![],
            0,
        );
        let old_generation = view.generation;
        view.refresh();
        assert_eq!(view.rows[&0].id, "old");
        assert_eq!(view.total, 2);
        view.set_page(old_generation, 0, 0, vec![]);
        assert_eq!(view.rows.len(), 2);
        view.set_page(view.generation, 1, 0, vec![row("new", "text")]);
        assert_eq!(view.rows.len(), 1);
        assert_eq!(view.rows[&0].id, "new");
    }

    #[test]
    fn copy_feedback_is_local_and_does_not_refresh_or_remove_cards() {
        let mut view = ClipboardView::with_rows(
            ClipboardConfig::default(),
            vec![row("first", "text"), row("second", "text")],
            vec![],
            0,
        );
        let generation = view.generation;
        view.action(&view.rows[&1].clone(), "copy", false);
        assert_eq!(view.copied_feedback.as_ref().unwrap().0, "second");
        assert_eq!(view.rows.len(), 2);
        assert_eq!(view.generation, generation);
        assert!(!view.commands.iter().any(|command| matches!(
            command,
            PopupCommand::Event(ClipboardPopupEvent::Query { .. })
        )));
    }

    #[test]
    fn short_cards_use_content_height_while_images_keep_large_previews() {
        let context = Context::default();
        let view = ClipboardView::new(ClipboardConfig::default());
        let _ = context.run(egui::RawInput::default(), |context| {
            let short = row("short", "text");
            let mut color = row("color", "text");
            color.content = "#3B82F6".into();
            let mut multiline = row("multiline", "text");
            multiline.content = "first\nsecond\nthird".into();
            let short_height = view.body_height(context, &short, 360.0);
            assert!(short_height < 40.0);
            assert!(view.body_height(context, &color, 360.0) < 40.0);
            assert!(view.body_height(context, &multiline, 360.0) > short_height);
            assert!(view.body_height(context, &row("image", "image"), 360.0) >= 96.0);
        });
    }

    #[test]
    fn variable_height_virtual_rows_keep_correct_offsets_and_hit_ranges() {
        let geometry = RowGeometry::new(
            10_000,
            60.0,
            &BTreeMap::from([(0, 70.0), (1, 140.0), (5000, 80.0)]),
        );
        assert_eq!(geometry.offset(0), 0.0);
        assert_eq!(geometry.offset(1), 70.0);
        assert_eq!(geometry.offset(2), 210.0);
        assert_eq!(geometry.row_at(69.0), 0);
        assert_eq!(geometry.row_at(70.0), 1);
        assert_eq!(geometry.row_at(209.0), 1);
        assert_eq!(geometry.row_at(210.0), 2);
        assert_eq!(geometry.offset(10_000), 600_110.0);
        assert_eq!(geometry.row_at(600_110.0), 10_000);
    }

    #[test]
    fn cached_row_geometry_reuses_table_and_invalidates_on_changes() {
        let context = Context::default();
        let mut config = ClipboardConfig::default();
        config.display.text_max_lines = 12;
        let mut long = row("long", "text");
        long.content = "word ".repeat(40);
        let mut view =
            ClipboardView::with_rows(config, vec![long, row("second", "text")], vec![], 1);
        draw_frame(&mut view, &context, 620.0);
        let first = view.row_geometry.clone().unwrap();
        draw_frame(&mut view, &context, 620.0);
        let reused = view.row_geometry.clone().unwrap();
        assert!(Rc::ptr_eq(&first, &reused));

        draw_frame(&mut view, &context, 260.0);
        let narrow = view.row_geometry.clone().unwrap();
        assert!(!Rc::ptr_eq(&first, &narrow));
        assert!(narrow.offset(1) > first.offset(1));

        view.set_total(view.generation, 1);
        assert!(view.row_geometry.is_none());
        assert_eq!(view.selected, 0);
        draw_frame(&mut view, &context, 260.0);
        let shrunk = view.row_geometry.clone().unwrap();
        assert_eq!(shrunk.total, 1);
        assert_eq!(shrunk.offset(1), narrow.offset(1));

        view.set_page(
            view.generation,
            2,
            0,
            vec![row("a", "text"), row("b", "text")],
        );
        assert!(view.row_geometry.is_none());
        draw_frame(&mut view, &context, 260.0);
        assert_eq!(view.row_geometry.as_ref().unwrap().total, 2);

        view.reset_results();
        assert!(view.row_geometry.is_none());
    }

    #[test]
    fn context_menu_only_exposes_actions_meaningful_for_the_payload() {
        let keys = |row: &ClipboardRow| {
            context_actions(row)
                .into_iter()
                .map(|(key, _)| key)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            keys(&row("image", "image")),
            ["preview", "copyFile", "openFile", "reveal", "note"]
        );
        assert_eq!(
            keys(&row("files", "files")),
            ["reveal", "copyPlain", "note"]
        );
        for kind in ["text", "html", "rtf"] {
            let mut item = row(kind, kind);
            let rich = kind != "text";
            assert_eq!(
                keys(&item),
                if rich {
                    vec![
                        "preview",
                        "copyPlain",
                        "copyClean",
                        "copySingleLine",
                        "note",
                    ]
                } else {
                    vec!["preview", "copyClean", "copySingleLine", "note"]
                }
            );
            for url in ["https://example.com", "http://example.com"] {
                item.content = url.into();
                assert_eq!(
                    keys(&item),
                    if rich {
                        vec![
                            "preview",
                            "openLink",
                            "copyPlain",
                            "copyClean",
                            "copySingleLine",
                            "note",
                        ]
                    } else {
                        vec!["preview", "openLink", "copyClean", "copySingleLine", "note"]
                    }
                );
            }
            item.content = "file:///C:/example.txt".into();
            assert!(!keys(&item).contains(&"openLink"));
        }
    }

    #[test]
    fn mixed_separator_media_path_creates_shell_data_object() -> anyhow::Result<()> {
        use windows::Win32::{
            Foundation::S_OK,
            System::{
                Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL},
                Ole::{OleInitialize, OleUninitialize, ReleaseStgMedium},
            },
            UI::Shell::{DragQueryFileW, HDROP},
        };
        struct TempDirectory(PathBuf);
        impl Drop for TempDirectory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                unsafe { OleUninitialize() };
            }
        }
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let root = TempDirectory(std::env::temp_dir().join(format!(
            "orbment-shell-drag-{}-{unique}",
            std::process::id()
        )));
        std::fs::create_dir_all(root.0.join("media").join("sub"))?;
        let mixed = root.0.join("media/sub/test.png");
        std::fs::write(&mixed, b"test image")?;
        assert!(mixed.to_string_lossy().contains('/'));
        let normalized = normalize_shell_path(&mixed);
        assert!(!normalized.to_string_lossy().contains('/'));
        assert!(!normalized.to_string_lossy().starts_with(r"\\?\"));
        assert!(normalized.is_file());
        unsafe { OleInitialize(None)? };
        let _apartment = Apartment;
        let data = shell_file_data_object(&[mixed])?;
        let format = FORMATETC {
            cfFormat: 15, // CF_HDROP
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        unsafe {
            // S_FALSE is a successful HRESULT, but does not advertise CF_HDROP.
            assert_eq!(data.QueryGetData(&format), S_OK);
            let mut medium = data.GetData(&format)?;
            assert_eq!(medium.tymed, TYMED_HGLOBAL.0 as u32);
            let drop = HDROP(medium.u.hGlobal.0);
            let count = DragQueryFileW(drop, u32::MAX, None);
            let length = DragQueryFileW(drop, 0, None);
            let mut path = vec![0u16; length as usize + 1];
            let copied = DragQueryFileW(drop, 0, Some(&mut path));
            ReleaseStgMedium(&mut medium);
            assert_eq!(count, 1);
            assert!(length > 0);
            assert_eq!(copied, length);
            assert_eq!(
                PathBuf::from(String::from_utf16(&path[..copied as usize])?),
                normalized
            );
        }
        Ok(())
    }

    fn key_event(key: Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn draw_with_events(
        view: &mut ClipboardView,
        context: &Context,
        width: f32,
        events: Vec<egui::Event>,
    ) -> Vec<PopupCommand> {
        let mut commands = Vec::new();
        drop(context.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 620.0),
                )),
                events,
                ..Default::default()
            },
            |context| {
                commands = view.draw(context);
            },
        ));
        commands
    }

    #[test]
    fn group_chips_overflow_and_filter_queries() {
        let groups = vec![
            ClipboardGroup {
                id: "g1".into(),
                name: "工作".into(),
                is_hidden: false,
            },
            ClipboardGroup {
                id: "g2".into(),
                name: "代码".into(),
                is_hidden: false,
            },
            ClipboardGroup {
                id: "g3".into(),
                name: "设计".into(),
                is_hidden: false,
            },
            ClipboardGroup {
                id: "g4".into(),
                name: "文案".into(),
                is_hidden: false,
            },
            ClipboardGroup {
                id: "g5".into(),
                name: "常用链接".into(),
                is_hidden: false,
            },
            ClipboardGroup {
                id: "g6".into(),
                name: "归档".into(),
                is_hidden: false,
            },
            ClipboardGroup {
                id: "hidden".into(),
                name: "隐藏组".into(),
                is_hidden: true,
            },
        ];
        let mut view = ClipboardView::with_rows(ClipboardConfig::default(), vec![], groups, 0);
        let (inline, overflow) = view.split_visible_groups(MAX_INLINE_GROUPS);
        assert_eq!(
            inline.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(),
            vec!["g1", "g2", "g3", "g4"]
        );
        assert_eq!(
            overflow.iter().map(|g| g.id.as_str()).collect::<Vec<_>>(),
            vec!["g5", "g6"]
        );

        view.query.text = "关键词".into();
        view.select_group("g5".into());
        assert!(view.commands.iter().any(|command| matches!(
            command,
            PopupCommand::Event(ClipboardPopupEvent::Query { query, .. })
                if query.group_id.as_deref() == Some("g5")
                    && query.category == "all"
                    && query.text == "关键词"
        )));
        let (inline_active, overflow_active) = view.split_visible_groups(MAX_INLINE_GROUPS);
        assert_eq!(
            inline_active
                .iter()
                .map(|g| g.id.as_str())
                .collect::<Vec<_>>(),
            vec!["g1", "g2", "g3", "g5"]
        );
        assert_eq!(
            overflow_active
                .iter()
                .map(|g| g.id.as_str())
                .collect::<Vec<_>>(),
            vec!["g4", "g6"]
        );

        view.commands.clear();
        view.select_category("favorite");
        assert!(view.commands.iter().any(|command| matches!(
            command,
            PopupCommand::Event(ClipboardPopupEvent::Query { query, .. })
                if query.category == "favorite"
                    && query.group_id.is_none()
                    && query.text == "关键词"
        )));

        view.select_group("g5".into());
        view.commands.clear();
        view.delete_group("g5");
        assert!(view.commands.iter().any(|command| matches!(
            command,
            PopupCommand::Event(ClipboardPopupEvent::Action {
                id,
                action,
                confirmed: true,
                ..
            }) if id == "g5" && action == "deleteGroup"
        )));
        assert_eq!(view.query.group_id, None);
    }

    #[test]
    fn favorite_group_toggle_supports_multi_group_and_star_semantics() {
        let groups = vec![
            ClipboardGroup {
                id: "g1".into(),
                name: "工作".into(),
                is_hidden: false,
            },
            ClipboardGroup {
                id: "g2".into(),
                name: "代码".into(),
                is_hidden: false,
            },
        ];
        let mut view = ClipboardView::with_rows(
            ClipboardConfig::default(),
            vec![row("1", "text")],
            groups,
            0,
        );

        view.toggle_favorite_group("1", "g1");
        assert!(matches!(
            view.commands.last(),
            Some(PopupCommand::Event(ClipboardPopupEvent::Action {
                id,
                action,
                value,
                confirmed: false,
            })) if id == "1" && action == "addFavoriteGroup" && value.as_deref() == Some("g1")
        ));
        assert!(view.rows[&0].is_favorite);
        assert_eq!(view.rows[&0].group_ids, vec!["g1"]);

        view.toggle_favorite_group("1", "g2");
        assert!(matches!(
            view.commands.last(),
            Some(PopupCommand::Event(ClipboardPopupEvent::Action {
                id,
                action,
                value,
                confirmed: false,
            })) if id == "1" && action == "addFavoriteGroup" && value.as_deref() == Some("g2")
        ));
        assert_eq!(view.rows[&0].group_ids, vec!["g1", "g2"]);

        view.toggle_favorite_group("1", "g1");
        assert!(matches!(
            view.commands.last(),
            Some(PopupCommand::Event(ClipboardPopupEvent::Action {
                id,
                action,
                value,
                confirmed: false,
            })) if id == "1" && action == "removeFavoriteGroup" && value.as_deref() == Some("g1")
        ));
        assert_eq!(view.rows[&0].group_ids, vec!["g2"]);
        assert!(view.rows[&0].is_favorite);

        view.toggle_favorite_group("1", "g2");
        assert!(view.rows[&0].group_ids.is_empty());
        assert!(view.rows[&0].is_favorite);

        view.toggle_favorite_group("1", "g1");
        let starred = view.rows[&0].clone();
        view.action(&starred, "star", false);
        assert!(matches!(
            view.commands.last(),
            Some(PopupCommand::Event(ClipboardPopupEvent::Action {
                id,
                action,
                value: None,
                confirmed: false,
            })) if id == "1" && action == "star"
        ));
        assert!(!view.rows[&0].is_favorite);
        assert!(view.rows[&0].group_ids.is_empty());
    }

    #[test]
    fn preview_toggle_preserves_state_follows_selection_and_protects_sensitive() {
        let context = Context::default();
        let mut config = ClipboardConfig::default();
        config.sensitive.redact_secrets = true;
        let mut s1 = row("s1", "text");
        s1.is_sensitive = true;
        s1.content = "secret-one".into();
        let mut s2 = row("s2", "text");
        s2.is_sensitive = true;
        s2.content = "secret-two".into();
        let mut view =
            ClipboardView::with_rows(config, vec![row("plain", "text"), s1, s2], vec![], 1);
        view.query.text = "secret".into();
        view.reset_scroll = false;

        view.set_preview_open(true);
        assert!(view.preview_open);
        assert!(
            view.commands
                .iter()
                .any(|command| matches!(command, PopupCommand::Preview(true)))
        );
        assert_eq!(view.query.text, "secret");
        assert_eq!(view.selected, 1);
        assert!(!view.reset_scroll);
        assert_eq!(preview_panel_width(720.0), 300.0);

        draw_frame(&mut view, &context, 720.0);
        assert_eq!(view.selected_row().unwrap().id, "s1");
        assert!(view.is_sensitive_redacted(&view.rows[&1]));
        view.reveal_sensitive_for = Some("s1".into());
        assert!(!view.is_sensitive_redacted(&view.rows[&1]));

        view.selected = 2;
        assert_eq!(view.selected_row().unwrap().id, "s2");
        assert!(view.is_sensitive_redacted(&view.rows[&2]));

        view.set_preview_open(false);
        assert!(!view.preview_open);
        assert!(view.reveal_sensitive_for.is_none());
        assert!(
            view.commands
                .iter()
                .any(|command| matches!(command, PopupCommand::Preview(false)))
        );
        assert_eq!(view.query.text, "secret");
        assert_eq!(view.selected, 2);
        assert!(!view.reset_scroll);
    }

    #[test]
    fn keyboard_handles_navigation_space_enter_escape_and_chinese_ime() {
        let context = Context::default();
        let mut config = ClipboardConfig::default();
        config.preview.space_enabled = true;
        let mut view =
            ClipboardView::with_rows(config, vec![row("1", "text"), row("2", "text")], vec![], 0);
        draw_with_events(&mut view, &context, 420.0, vec![]);

        let commands =
            draw_with_events(&mut view, &context, 420.0, vec![key_event(Key::ArrowDown)]);
        assert_eq!(view.selected, 1);
        assert!(commands.is_empty());

        let commands = draw_with_events(&mut view, &context, 420.0, vec![key_event(Key::ArrowUp)]);
        assert_eq!(view.selected, 0);
        assert!(commands.is_empty());

        let commands = draw_with_events(&mut view, &context, 420.0, vec![key_event(Key::Space)]);
        assert!(view.preview_open);
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, PopupCommand::Preview(true)))
        );

        let commands = draw_with_events(&mut view, &context, 720.0, vec![key_event(Key::Escape)]);
        assert!(!view.preview_open);
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, PopupCommand::Preview(false)))
        );
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, PopupCommand::Hide))
        );

        let commands = draw_with_events(&mut view, &context, 420.0, vec![key_event(Key::Escape)]);
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, PopupCommand::Hide))
        );

        let commands = draw_with_events(&mut view, &context, 420.0, vec![key_event(Key::Enter)]);
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, PopupCommand::Paste { id, .. } if id == "1"))
        );

        // Active IME composition and its commit frame must not trigger Space/Enter/Escape actions.
        let commands = draw_with_events(
            &mut view,
            &context,
            420.0,
            vec![
                egui::Event::Ime(egui::ImeEvent::Preedit("zhong".into())),
                key_event(Key::Space),
                key_event(Key::Enter),
                key_event(Key::Escape),
            ],
        );
        assert!(view.composing);
        assert!(!view.preview_open);
        assert!(!commands.iter().any(|command| matches!(
            command,
            PopupCommand::Paste { .. } | PopupCommand::Hide | PopupCommand::Preview(_)
        )));

        let commands = draw_with_events(
            &mut view,
            &context,
            420.0,
            vec![
                egui::Event::Ime(egui::ImeEvent::Commit("中".into())),
                key_event(Key::Enter),
            ],
        );
        assert!(!view.composing);
        assert_eq!(view.query.text, "中");
        assert!(!commands.iter().any(|command| matches!(
            command,
            PopupCommand::Paste { .. } | PopupCommand::Hide | PopupCommand::Preview(_)
        )));
    }

    fn test_color_image(width: usize, height: usize) -> egui::ColorImage {
        egui::ColorImage::new([width, height], egui::Color32::WHITE)
    }

    fn wait_for_texture(
        images: &mut Images,
        context: &Context,
        path: &Path,
        preview: bool,
    ) -> egui::TextureHandle {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Some(texture) = images.texture(context, path, preview) {
                return texture;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("timed out waiting for texture {path:?} (preview={preview})");
    }

    fn wait_until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if condition() {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("timed out waiting for image worker state");
    }

    #[test]
    fn image_preview_prioritizes_latest_replaces_stale_and_drops_in_flight_stale() {
        let context = Context::default();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut images = Images::with_decoder(
            context.clone(),
            ImageLimits::default(),
            move |path, preview| {
                let _ = started_tx.send((path.to_path_buf(), preview));
                let _ = release_rx.recv();
                Ok(test_color_image(4, 4))
            },
        )
        .unwrap();

        let p0 = PathBuf::from("p0.png");
        assert!(images.texture(&context, &p0, true).is_none());
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (p0.clone(), true)
        );
        release_tx.send(()).unwrap();
        let _ = wait_for_texture(&mut images, &context, &p0, true);

        let p1 = PathBuf::from("p1.png");
        assert!(images.texture(&context, &p1, true).is_none());
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (p1.clone(), true)
        );

        let t1 = PathBuf::from("t1.png");
        let t2 = PathBuf::from("t2.png");
        assert!(images.texture(&context, &t1, false).is_none());
        assert!(images.texture(&context, &t2, false).is_none());
        for index in 2..=8 {
            let next = PathBuf::from(format!("p{index}.png"));
            assert!(images.texture(&context, &next, true).is_none());
        }

        // Release stale p1: it must be discarded, and p8 must jump ahead of queued thumbs.
        release_tx.send(()).unwrap();
        let p8 = PathBuf::from("p8.png");
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (p8.clone(), true)
        );
        images.drain_results(&context, None);
        assert!(!images.previews.contains_key(&p1));
        assert!(images.previews.contains_key(&p0));

        release_tx.send(()).unwrap();
        let _ = wait_for_texture(&mut images, &context, &p8, true);
        assert!(images.previews.contains_key(&p0));
        assert!(images.previews.contains_key(&p8));
        for index in 1..=7 {
            assert!(
                !images
                    .previews
                    .contains_key(&PathBuf::from(format!("p{index}.png")))
            );
        }

        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (t1.clone(), false)
        );
        release_tx.send(()).unwrap();
        let _ = wait_for_texture(&mut images, &context, &t1, false);
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (t2.clone(), false)
        );
        release_tx.send(()).unwrap();
        let _ = wait_for_texture(&mut images, &context, &t2, false);

        drop(release_tx);
        let worker = images.worker.take().unwrap();
        drop(images);
        worker.join().unwrap();
    }

    #[test]
    fn image_preview_stale_wait_does_not_drop_new_or_returned_requests() {
        let context = Context::default();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut images = Images::with_decoder(
            context.clone(),
            ImageLimits::default(),
            move |path, preview| {
                let _ = started_tx.send((path.to_path_buf(), preview));
                let _ = release_rx.recv();
                Ok(test_color_image(4, 4))
            },
        )
        .unwrap();

        // Returning to an in-flight preview reuses its decode and cancels the queued intermediate.
        let p1 = PathBuf::from("a.png");
        let p2 = PathBuf::from("b.png");
        assert!(images.texture(&context, &p1, true).is_none());
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (p1.clone(), true)
        );
        assert!(images.texture(&context, &p2, true).is_none());
        assert!(images.texture(&context, &p1, true).is_none());
        release_tx.send(()).unwrap();
        let _ = wait_for_texture(&mut images, &context, &p1, true);
        assert!(started_rx.try_recv().is_err());
        assert!(!images.previews.contains_key(&p2));

        // A ready but undrained stale preview is dropped on switch without losing the new request
        // or blocking a later retry of the dropped path.
        let p3 = PathBuf::from("c.png");
        let p4 = PathBuf::from("d.png");
        assert!(images.texture(&context, &p3, true).is_none());
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (p3.clone(), true)
        );
        release_tx.send(()).unwrap();
        wait_until(|| {
            images
                .queue
                .lock()
                .preview_result
                .as_ref()
                .is_some_and(|(ready, _)| ready == &p3)
        });
        assert!(images.texture(&context, &p4, true).is_none());
        assert!(!images.previews.contains_key(&p3));
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (p4.clone(), true)
        );
        release_tx.send(()).unwrap();
        let _ = wait_for_texture(&mut images, &context, &p4, true);

        assert!(images.texture(&context, &p3, true).is_none());
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (p3.clone(), true)
        );
        release_tx.send(()).unwrap();
        let _ = wait_for_texture(&mut images, &context, &p3, true);

        drop(release_tx);
        let worker = images.worker.take().unwrap();
        drop(images);
        worker.join().unwrap();
    }

    #[test]
    fn image_cache_handles_back_and_forth_lru_memory_caps_and_thumb_retry() {
        let context = Context::default();
        let decode_count = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&decode_count);
        let mut images = Images::with_decoder(
            context.clone(),
            ImageLimits {
                max_thumb_queue: 2,
                max_thumb_textures: 2,
                max_preview_textures: 3,
                max_preview_bytes: 128,
            },
            move |path, _preview| {
                counter.fetch_add(1, Ordering::Relaxed);
                if path == Path::new("huge.png") {
                    Ok(test_color_image(10, 10))
                } else {
                    Ok(test_color_image(4, 4))
                }
            },
        )
        .unwrap();

        let p1 = PathBuf::from("1.png");
        let p2 = PathBuf::from("2.png");
        let p3 = PathBuf::from("3.png");
        let _ = wait_for_texture(&mut images, &context, &p1, true);
        let _ = wait_for_texture(&mut images, &context, &p2, true);
        let after_two = decode_count.load(Ordering::Relaxed);
        assert_eq!(after_two, 2);
        assert_eq!(images.preview_bytes, 128);

        // Switching back and forth between recent previews hits cache with zero extra decodes.
        assert!(images.texture(&context, &p1, true).is_some());
        assert!(images.texture(&context, &p2, true).is_some());
        assert!(images.texture(&context, &p1, true).is_some());
        assert_eq!(decode_count.load(Ordering::Relaxed), after_two);

        // Memory cap (128B) evicts least recently used p2 while keeping p1 and p3.
        let _ = wait_for_texture(&mut images, &context, &p3, true);
        assert!(images.previews.contains_key(&p1));
        assert!(!images.previews.contains_key(&p2));
        assert!(images.previews.contains_key(&p3));
        assert!(images.preview_bytes <= 128);

        // A single oversized preview still stays cached while evicting older previews.
        let huge = PathBuf::from("huge.png");
        let _ = wait_for_texture(&mut images, &context, &huge, true);
        assert_eq!(images.previews.len(), 1);
        assert!(images.previews.contains_key(&huge));
        assert_eq!(images.preview_bytes, 400);

        // Thumbnail cache evicts by LRU rather than path order and does not touch previews.
        let t1 = PathBuf::from("a_thumb.png");
        let t2 = PathBuf::from("b_thumb.png");
        let t3 = PathBuf::from("c_thumb.png");
        let _ = wait_for_texture(&mut images, &context, &t1, false);
        let _ = wait_for_texture(&mut images, &context, &t2, false);
        assert!(images.texture(&context, &t1, false).is_some());
        let _ = wait_for_texture(&mut images, &context, &t3, false);
        assert!(images.thumbs.contains_key(&t1));
        assert!(!images.thumbs.contains_key(&t2));
        assert!(images.thumbs.contains_key(&t3));
        assert!(images.previews.contains_key(&huge));

        let worker = images.worker.take().unwrap();
        drop(images);
        worker.join().unwrap();

        // Thumbnail requests rejected while the bounded queue is full retry on later frames.
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut bounded = Images::with_decoder(
            context.clone(),
            ImageLimits {
                max_thumb_queue: 2,
                max_thumb_textures: 4,
                max_preview_textures: 2,
                max_preview_bytes: 1024,
            },
            move |path, preview| {
                let _ = started_tx.send((path.to_path_buf(), preview));
                let _ = release_rx.recv();
                Ok(test_color_image(2, 2))
            },
        )
        .unwrap();
        // Preview count cap evicts by LRU even when total memory stays well below the byte limit.
        let c1 = PathBuf::from("c1.png");
        let c2 = PathBuf::from("c2.png");
        let c3 = PathBuf::from("c3.png");
        assert!(bounded.texture(&context, &c1, true).is_none());
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (c1.clone(), true)
        );
        release_tx.send(()).unwrap();
        let _ = wait_for_texture(&mut bounded, &context, &c1, true);
        assert!(bounded.texture(&context, &c2, true).is_none());
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (c2.clone(), true)
        );
        release_tx.send(()).unwrap();
        let _ = wait_for_texture(&mut bounded, &context, &c2, true);
        assert!(bounded.texture(&context, &c1, true).is_some());
        assert!(bounded.texture(&context, &c3, true).is_none());
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (c3.clone(), true)
        );
        release_tx.send(()).unwrap();
        let _ = wait_for_texture(&mut bounded, &context, &c3, true);
        assert!(bounded.previews.contains_key(&c1));
        assert!(!bounded.previews.contains_key(&c2));
        assert!(bounded.previews.contains_key(&c3));

        let q1 = PathBuf::from("q1.png");
        let q2 = PathBuf::from("q2.png");
        let q3 = PathBuf::from("q3.png");
        let q4 = PathBuf::from("q4.png");
        assert!(bounded.texture(&context, &q1, false).is_none());
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (q1.clone(), false)
        );
        assert!(bounded.texture(&context, &q2, false).is_none());
        assert!(bounded.texture(&context, &q3, false).is_none());
        // Queue is now full (q2, q3); q4 is deferred and retried later.
        assert!(bounded.texture(&context, &q4, false).is_none());

        release_tx.send(()).unwrap();
        let _ = wait_for_texture(&mut bounded, &context, &q1, false);
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (q2.clone(), false)
        );
        release_tx.send(()).unwrap();
        let _ = wait_for_texture(&mut bounded, &context, &q2, false);
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (q3.clone(), false)
        );
        release_tx.send(()).unwrap();
        let _ = wait_for_texture(&mut bounded, &context, &q3, false);

        assert!(bounded.texture(&context, &q4, false).is_none());
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (q4.clone(), false)
        );
        release_tx.send(()).unwrap();
        let _ = wait_for_texture(&mut bounded, &context, &q4, false);

        drop(release_tx);
        let worker = bounded.worker.take().unwrap();
        drop(bounded);
        worker.join().unwrap();
    }

    #[test]
    fn image_unavailable_feedback_and_preview_only_when_expanded_and_unredacted() {
        let context = Context::default();
        let (requested_tx, requested_rx) = std::sync::mpsc::channel();
        let mut images = Images::with_decoder(
            context.clone(),
            ImageLimits::default(),
            move |path, preview| {
                let _ = requested_tx.send((path.to_path_buf(), preview));
                if path == Path::new("broken.png") {
                    Err("decode failed".into())
                } else {
                    Ok(test_color_image(4, 4))
                }
            },
        )
        .unwrap();

        let broken = PathBuf::from("broken.png");
        assert!(images.texture(&context, &broken, true).is_none());
        assert!(!images.is_failed(&broken, true));
        assert_eq!(
            requested_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (broken.clone(), true)
        );
        wait_until(|| {
            images.drain_results(&context, None);
            images.is_failed(&broken, true)
        });
        assert!(images.texture(&context, &broken, true).is_none());
        assert!(requested_rx.try_recv().is_err());

        let mut config = ClipboardConfig::default();
        config.content.show_original_preview = true;
        config.sensitive.redact_secrets = true;
        let mut normal = row("img", "image");
        normal.image_path = Some(PathBuf::from("normal.png"));
        let mut secret = row("secret", "image");
        secret.is_sensitive = true;
        secret.image_path = Some(PathBuf::from("secret.png"));
        let mut view = ClipboardView::with_rows(config, vec![normal, secret], vec![], 0);
        view.images = Some(images);

        // Collapsed view only requests thumbnails and never full previews.
        draw_frame(&mut view, &context, 420.0);
        assert_eq!(
            requested_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (PathBuf::from("normal.png"), false)
        );
        assert!(requested_rx.try_recv().is_err());

        // Expanded preview on a redacted sensitive image must not request its full preview.
        view.selected = 1;
        view.set_preview_open(true);
        draw_frame(&mut view, &context, 720.0);
        assert!(requested_rx.try_recv().is_err());

        // Revealing the sensitive image triggers the full preview request; closing cancels it.
        view.reveal_sensitive_for = Some("secret".into());
        draw_frame(&mut view, &context, 720.0);
        assert_eq!(
            requested_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (PathBuf::from("secret.png"), true)
        );
        view.set_preview_open(false);
        assert!(
            view.images
                .as_ref()
                .unwrap()
                .queue
                .lock()
                .active_preview
                .is_none()
        );

        let worker = view.images.as_mut().unwrap().worker.take().unwrap();
        view.images = None;
        worker.join().unwrap();
    }

    #[test]
    fn collage_multi_select_tracks_only_unredacted_images_and_emits_ordered_batch() {
        let context = Context::default();
        let mut img1 = row("10", "image");
        img1.image_path = Some(PathBuf::from("a.png"));
        let mut img2 = row("20", "image");
        img2.image_path = Some(PathBuf::from("b.png"));
        let mut img3 = row("30", "image");
        img3.image_path = Some(PathBuf::from("c.png"));
        let mut secret_img = row("40", "image");
        secret_img.is_sensitive = true;
        secret_img.image_path = Some(PathBuf::from("secret.png"));
        let text = row("50", "text");
        let missing_path_img = row("60", "image");

        let mut view = ClipboardView::with_rows(
            ClipboardConfig::default(),
            vec![
                img1.clone(),
                text.clone(),
                img2.clone(),
                img3.clone(),
                secret_img.clone(),
                missing_path_img.clone(),
            ],
            vec![],
            0,
        );

        // Only non-sensitive image rows with a local image path can join collage.
        assert!(view.toggle_multi_select(&img2));
        assert!(view.toggle_multi_select(&img1));
        assert!(!view.toggle_multi_select(&text));
        assert!(!view.toggle_multi_select(&secret_img));
        assert!(!view.toggle_multi_select(&missing_path_img));
        assert_eq!(view.multi_selected, vec!["20".to_owned(), "10".to_owned()]);

        // Right-clicking/previewing a selected image targets the whole selection in order;
        // an unselected image targets only itself.
        assert_eq!(
            view.collage_targets_for(&img1),
            vec!["20".to_owned(), "10".to_owned()]
        );
        assert_eq!(view.collage_targets_for(&img3), vec!["30".to_owned()]);
        assert!(view.collage_targets_for(&text).is_empty());
        assert!(view.collage_targets_for(&secret_img).is_empty());

        // Header multi-select bar and expanded preview both draw cleanly.
        view.selected = 0;
        view.set_preview_open(true);
        draw_frame(&mut view, &context, 720.0);

        // Escape closes preview first, then clears multi-selection, then hides popup.
        let cmds = draw_with_events(&mut view, &context, 720.0, vec![key_event(Key::Escape)]);
        assert!(!view.preview_open);
        assert_eq!(view.multi_selected, vec!["20".to_owned(), "10".to_owned()]);
        assert!(!cmds.iter().any(|c| matches!(c, PopupCommand::Hide)));

        let cmds = draw_with_events(&mut view, &context, 420.0, vec![key_event(Key::Escape)]);
        assert!(view.multi_selected.is_empty());
        assert!(!cmds.iter().any(|c| matches!(c, PopupCommand::Hide)));

        let cmds = draw_with_events(&mut view, &context, 420.0, vec![key_event(Key::Escape)]);
        assert!(cmds.iter().any(|c| matches!(c, PopupCommand::Hide)));

        // Re-select, toggle one off, then emit collage batch and verify payload & clear.
        assert!(view.toggle_multi_select(&img1));
        assert!(view.toggle_multi_select(&img2));
        assert!(view.toggle_multi_select(&img3));
        assert!(view.toggle_multi_select(&img2));
        let targets = view.collage_targets_for(&img3);
        assert_eq!(targets, vec!["10".to_owned(), "30".to_owned()]);
        view.emit_collage(targets);
        assert!(view.multi_selected.is_empty());
        assert!(view.commands.iter().any(|cmd| matches!(
            cmd,
            PopupCommand::Event(ClipboardPopupEvent::Action {
                id,
                action,
                value,
                confirmed: false,
            }) if id == "10" && action == "addToCollage" && value.as_deref() == Some("10,30")
        )));
    }

    #[test]
    fn gif_decodes_only_on_hover_advances_frames_and_stops_when_hover_leaves() {
        use image::{Delay, Frame, Rgba, RgbaImage, codecs::gif::GifEncoder};

        let dir = std::env::temp_dir().join(format!(
            "orbment-ui-gif-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let gif_path = dir.join("animated.gif");
        {
            let mut bytes = Vec::new();
            {
                let mut encoder = GifEncoder::new(&mut bytes);
                let f1 = RgbaImage::from_pixel(6, 4, Rgba([220, 40, 40, 255]));
                let f2 = RgbaImage::from_pixel(6, 4, Rgba([40, 200, 90, 255]));
                encoder
                    .encode_frame(Frame::from_parts(
                        f1,
                        0,
                        0,
                        Delay::from_numer_denom_ms(40, 1),
                    ))
                    .unwrap();
                encoder
                    .encode_frame(Frame::from_parts(
                        f2,
                        0,
                        0,
                        Delay::from_numer_denom_ms(40, 1),
                    ))
                    .unwrap();
            }
            std::fs::write(&gif_path, bytes).unwrap();
        }
        let static_gif_path = dir.join("single.gif");
        {
            let mut bytes = Vec::new();
            {
                let mut encoder = GifEncoder::new(&mut bytes);
                let f1 = RgbaImage::from_pixel(4, 4, Rgba([30, 60, 200, 255]));
                encoder
                    .encode_frame(Frame::from_parts(
                        f1,
                        0,
                        0,
                        Delay::from_numer_denom_ms(40, 1),
                    ))
                    .unwrap();
            }
            std::fs::write(&static_gif_path, bytes).unwrap();
        }

        // Static thumbnail decoding handles GIF without starting animation.
        let thumb = decode_image(&gif_path, false).unwrap();
        assert_eq!(thumb.size, [6, 4]);

        let context = Context::default();
        let gif_decodes = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&gif_decodes);
        let mut images = Images::with_decoders(
            context.clone(),
            ImageLimits::default(),
            decode_image,
            move |path, preview, active| {
                counter.fetch_add(1, Ordering::Relaxed);
                decode_gif_frames(path, preview, active)
            },
        )
        .unwrap();

        // Requesting thumbnail alone never triggers multi-frame GIF decode.
        let _ = wait_for_texture(&mut images, &context, &gif_path, false);
        assert_eq!(gif_decodes.load(Ordering::Relaxed), 0);
        assert!(images.gif_playback.is_none());

        // Hover starts on-demand multi-frame decoding and playback.
        let target = GifTarget {
            path: gif_path.clone(),
            preview: false,
        };
        images.sync_hover_gif(&context, Some(target.clone()));
        wait_until(|| {
            images.drain_gif_result(&context);
            images.gif_playback.is_some()
        });
        assert_eq!(gif_decodes.load(Ordering::Relaxed), 1);
        assert_eq!(images.gif_playback.as_ref().unwrap().frames.len(), 2);
        assert!(images.gif_texture(&context, &gif_path, false).is_some());

        // Advancing past frame delay switches to frame 1 in place.
        images.gif_playback.as_mut().unwrap().next_frame_at =
            Instant::now() - Duration::from_millis(1);
        assert!(images.gif_texture(&context, &gif_path, false).is_some());
        assert_eq!(images.gif_playback.as_ref().unwrap().current, 1);

        // Leaving hover immediately stops playback and frees decoded frames.
        images.sync_hover_gif(&context, None);
        assert!(images.gif_playback.is_none());
        assert!(images.queue.lock().active_gif.is_none());
        assert!(images.gif_texture(&context, &gif_path, false).is_none());

        // Single-frame GIF is recorded as static and does not keep re-decoding on hover.
        let static_target = GifTarget {
            path: static_gif_path.clone(),
            preview: false,
        };
        images.sync_hover_gif(&context, Some(static_target.clone()));
        wait_until(|| {
            images.drain_gif_result(&context);
            images.static_gifs.contains(&static_gif_path)
        });
        let after_static = gif_decodes.load(Ordering::Relaxed);
        images.sync_hover_gif(&context, Some(static_target));
        assert!(images.gif_playback.is_none());
        assert_eq!(gif_decodes.load(Ordering::Relaxed), after_static);

        let worker = images.worker.take().unwrap();
        drop(images);
        worker.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn text_preview_stats_estimate_locally_and_cache_across_frames() {
        assert_eq!(
            TextStats::estimate("", None),
            TextStats {
                chars: 0,
                bytes: 0,
                approx_tokens: 0,
                truncated: false,
            }
        );
        let mixed = TextStats::estimate("你好 Rust!", None);
        assert_eq!(mixed.chars, 8);
        assert_eq!(mixed.bytes, "你好 Rust!".len() as u64);
        assert_eq!(mixed.approx_tokens, 4);
        assert!(!mixed.truncated);

        let scaled = TextStats::estimate(&"a".repeat(100), Some(1000));
        assert_eq!(scaled.chars, 1000);
        assert_eq!(scaled.bytes, 1000);
        assert_eq!(scaled.approx_tokens, 250);
        assert!(scaled.truncated);

        let context = Context::default();
        let mut config = ClipboardConfig::default();
        config.sensitive.redact_secrets = true;
        let mut first = row("1", "text");
        first.content = "第一条测试内容 hello world".into();
        let mut second = row("2", "html");
        second.content = "第二条富文本".into();
        let mut secret = row("3", "text");
        secret.content = "api_key=synthetic_123456".into();
        secret.is_sensitive = true;

        let mut view = ClipboardView::with_rows(config, vec![first, second, secret], vec![], 0)
            .with_preview_open(true);
        draw_frame(&mut view, &context, 720.0);
        draw_frame(&mut view, &context, 720.0);
        draw_frame(&mut view, &context, 720.0);
        assert_eq!(view.preview_stats_computes, 1);
        assert!(view.preview_stats.is_some());

        // Transform copy actions emit without refreshing or discarding rows.
        let target = view.rows[&1].clone();
        view.action(&target, "copyClean", false);
        view.action(&target, "copySingleLine", false);
        assert!(view.commands.iter().any(|c| matches!(
            c,
            PopupCommand::Event(ClipboardPopupEvent::Action { id, action, .. })
                if id == "2" && action == "copyClean"
        )));
        assert!(view.commands.iter().any(|c| matches!(
            c,
            PopupCommand::Event(ClipboardPopupEvent::Action { id, action, .. })
                if id == "2" && action == "copySingleLine"
        )));

        // Switching selection recomputes once; redacted sensitive rows clear cached stats.
        view.selected = 1;
        draw_frame(&mut view, &context, 720.0);
        draw_frame(&mut view, &context, 720.0);
        assert_eq!(view.preview_stats_computes, 2);

        view.selected = 2;
        draw_frame(&mut view, &context, 720.0);
        assert!(view.preview_stats.is_none());
        assert_eq!(view.preview_stats_computes, 2);

        view.reveal_sensitive_for = Some("3".into());
        draw_frame(&mut view, &context, 720.0);
        assert!(view.preview_stats.is_some());
        assert_eq!(view.preview_stats_computes, 3);

        view.set_preview_open(false);
        assert!(view.preview_stats.is_none());
    }
}
