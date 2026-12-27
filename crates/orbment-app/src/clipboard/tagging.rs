use anyhow::{Result, ensure};
use orbment_clipboard::{ClipboardGroup, ClipboardItem, ClipboardStore};
use orbment_core::{
    clipboard_content::is_sensitive_for_export,
    config::{QuickAskConfig, QuickAskProvider, ThinkingEffort},
    db,
    i18n::tr,
    lifecycle::CoreContext,
    ocr::OcrEngine,
};
use orbment_quickask::{
    ContextImage, QuickContext,
    llm_client::{self, Conversation, LlmEvent, LlmJob},
    read_api_key,
};
use orbment_vision::CapturedImage;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
};
use windows::Win32::Foundation::HWND;

pub(crate) const MAX_TAG_IMAGE_EDGE: u32 = 1024;
const MAX_SOURCE_IMAGE_BYTES: u64 = 100 * 1024 * 1024;
const MAX_UPLOAD_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_TAG_OUTPUT_BYTES: usize = 8 * 1024;
const MAX_STORED_TAG_CHARS: usize = 512;
const MAX_USER_TAG_CHARS: usize = 4096;

pub(crate) const IMAGE_TAGGING_PROMPT: &str = "请只根据这张图片的内容输出简洁中文标注，不要输出额外说明或 Markdown 格式：\n第一行：3到5个中文标签，用空格分隔（不带#号）。\n第二行：一句简短中文描述图片主体或场景（不超过40字）。";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TagTrigger {
    Manual,
    Retag,
    Favorite,
    Auto,
}

impl TagTrigger {
    pub(crate) fn is_explicit(self) -> bool {
        matches!(self, Self::Manual | Self::Retag)
    }
}

pub(crate) fn allows_trigger(mode: &str, trigger: TagTrigger) -> bool {
    match trigger {
        TagTrigger::Manual | TagTrigger::Retag => {
            matches!(mode, "manual" | "favorite" | "auto")
        }
        TagTrigger::Favorite => mode == "favorite",
        TagTrigger::Auto => mode == "auto",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaggingConfigSnapshot {
    pub enabled: bool,
    pub mode: String,
    pub daily_limit: u32,
    pub model: String,
    pub excluded_app_ids: Vec<String>,
    pub ocr_engine_tier: String,
    pub active_channel: String,
    pub provider: QuickAskProvider,
    pub base_url: String,
    pub quick_ask_model: String,
    pub credential_target: String,
    pub request_timeout_seconds: u32,
}

impl TaggingConfigSnapshot {
    pub(crate) fn from_core(ctx: &CoreContext) -> Self {
        let clipboard = &ctx.config.clipboard;
        let quick_ask = &ctx.config.quick_ask;
        Self {
            enabled: clipboard.enabled,
            mode: clipboard.image_tags.mode.clone(),
            daily_limit: clipboard.image_tags.daily_limit,
            model: clipboard.image_tags.model.clone(),
            excluded_app_ids: clipboard.filters.excluded_app_ids.clone(),
            ocr_engine_tier: ctx.config.app.ocr_engine_tier.clone(),
            active_channel: quick_ask.active_channel.clone(),
            provider: quick_ask.provider,
            base_url: quick_ask.base_url.clone(),
            quick_ask_model: quick_ask.model.clone(),
            credential_target: quick_ask.credential_target.clone(),
            request_timeout_seconds: quick_ask.request_timeout_seconds,
        }
    }
}

pub(crate) struct TagRequest {
    pub seq: i64,
    pub trigger: TagTrigger,
    pub store: ClipboardStore,
    pub data_dir: PathBuf,
    pub excluded_app_ids: Vec<String>,
    pub daily_limit: u32,
    pub llm_config: QuickAskConfig,
    pub ocr_engine: Option<Arc<dyn OcrEngine>>,
}

pub(crate) enum TagUpdate {
    Status {
        generation: u64,
        seq: i64,
        cancelled: Arc<AtomicBool>,
        status: String,
    },
    Completed {
        generation: u64,
        seq: i64,
        cancelled: Arc<AtomicBool>,
        expected_content: String,
        text: String,
    },
}

struct QueuedJob {
    generation: u64,
    request: TagRequest,
    cancelled: Arc<AtomicBool>,
}

struct WorkerState<J> {
    running: bool,
    active_seq: Option<i64>,
    active_cancelled: Option<Arc<AtomicBool>>,
    active_llm: Option<LlmJob>,
    queue: VecDeque<J>,
}

impl<J> Default for WorkerState<J> {
    fn default() -> Self {
        Self {
            running: false,
            active_seq: None,
            active_cancelled: None,
            active_llm: None,
            queue: VecDeque::new(),
        }
    }
}

struct WorkerRunGuard<'a, J> {
    state: &'a Mutex<WorkerState<J>>,
    active: bool,
}

impl<J> Drop for WorkerRunGuard<'_, J> {
    fn drop(&mut self) {
        if self.active {
            let mut guard = lock_state(self.state);
            guard.running = false;
            guard.active_seq = None;
            guard.active_cancelled = None;
            if let Some(llm) = guard.active_llm.take() {
                llm.cancel();
            }
            guard.queue.clear();
        }
    }
}

fn lock_state<J>(state: &Mutex<WorkerState<J>>) -> MutexGuard<'_, WorkerState<J>> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct ImageTagCoordinator {
    hwnd: usize,
    generation: u64,
    state: Arc<Mutex<WorkerState<QueuedJob>>>,
    updates_tx: Sender<TagUpdate>,
    updates_rx: Receiver<TagUpdate>,
}

impl ImageTagCoordinator {
    pub(crate) fn new(hwnd: usize) -> Self {
        let (updates_tx, updates_rx) = mpsc::channel();
        Self {
            hwnd,
            generation: 1,
            state: Arc::new(Mutex::new(WorkerState::default())),
            updates_tx,
            updates_rx,
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn enqueue(&mut self, request: TagRequest) -> Option<String> {
        let seq = request.seq;
        let trigger = request.trigger;
        let job = QueuedJob {
            generation: self.generation,
            request,
            cancelled: Arc::new(AtomicBool::new(false)),
        };

        let (need_spawn, initial_status) = {
            let mut guard = lock_state(&self.state);
            if guard.active_seq == Some(seq)
                && guard
                    .active_cancelled
                    .as_ref()
                    .is_some_and(|flag| !flag.load(Ordering::Acquire))
            {
                return None;
            }
            if let Some(existing) = guard.queue.iter_mut().find(|queued| {
                queued.request.seq == seq && !queued.cancelled.load(Ordering::Acquire)
            }) {
                if trigger.is_explicit() {
                    existing.request.trigger = trigger;
                }
                return None;
            }
            guard.queue.push_back(job);
            if guard.running {
                (false, "排队打标…".to_owned())
            } else {
                guard.running = true;
                (true, "正在打标…".to_owned())
            }
        };

        if !need_spawn {
            return Some(initial_status);
        }

        let shared = Arc::clone(&self.state);
        let tx = self.updates_tx.clone();
        let hwnd = self.hwnd;
        let spawned = std::thread::Builder::new()
            .name("clipboard-image-tag".into())
            .spawn(move || {
                run_worker_loop(shared, move |job, state| {
                    execute_tag_job(job, state, &tx, hwnd);
                });
            });
        if spawned.is_err() {
            let mut guard = lock_state(&self.state);
            guard.running = false;
            guard.queue.retain(|queued| queued.request.seq != seq);
            return Some("打标失败：无法启动工作线程".into());
        }
        Some(initial_status)
    }

    pub(crate) fn cancel_all(&mut self) -> Vec<i64> {
        self.generation = self.generation.wrapping_add(1).max(1);
        let mut affected = Vec::new();
        let llm_to_cancel = {
            let mut guard = lock_state(&self.state);
            if let Some(seq) = guard.active_seq {
                affected.push(seq);
            }
            if let Some(flag) = &guard.active_cancelled {
                flag.store(true, Ordering::Release);
            }
            let llm = guard.active_llm.take();
            for queued in guard.queue.drain(..) {
                queued.cancelled.store(true, Ordering::Release);
                if !affected.contains(&queued.request.seq) {
                    affected.push(queued.request.seq);
                }
            }
            llm
        };
        if let Some(llm) = llm_to_cancel {
            llm.cancel();
        }
        affected
    }

    pub(crate) fn cancel_seq(&mut self, seq: i64) -> bool {
        let mut matched = false;
        let llm_to_cancel = {
            let mut guard = lock_state(&self.state);
            let mut llm = None;
            if guard.active_seq == Some(seq) {
                matched = true;
                if let Some(flag) = &guard.active_cancelled {
                    flag.store(true, Ordering::Release);
                }
                llm = guard.active_llm.take();
            }
            let mut remaining = VecDeque::with_capacity(guard.queue.len());
            while let Some(queued) = guard.queue.pop_front() {
                if queued.request.seq == seq {
                    queued.cancelled.store(true, Ordering::Release);
                    matched = true;
                } else {
                    remaining.push_back(queued);
                }
            }
            guard.queue = remaining;
            llm
        };
        if let Some(llm) = llm_to_cancel {
            llm.cancel();
        }
        matched
    }

    pub(crate) fn tracked_seqs(&self) -> Vec<i64> {
        let guard = lock_state(&self.state);
        let mut seqs = Vec::new();
        if let Some(seq) = guard.active_seq
            && guard
                .active_cancelled
                .as_ref()
                .is_some_and(|flag| !flag.load(Ordering::Acquire))
        {
            seqs.push(seq);
        }
        for queued in &guard.queue {
            if !queued.cancelled.load(Ordering::Acquire) && !seqs.contains(&queued.request.seq) {
                seqs.push(queued.request.seq);
            }
        }
        seqs
    }

    pub(crate) fn drain(&self) -> Vec<TagUpdate> {
        self.updates_rx.try_iter().collect()
    }
}

impl Drop for ImageTagCoordinator {
    fn drop(&mut self) {
        let _ = self.cancel_all();
    }
}

trait JobMeta {
    fn seq(&self) -> i64;
    fn cancelled(&self) -> &Arc<AtomicBool>;
}

impl JobMeta for QueuedJob {
    fn seq(&self) -> i64 {
        self.request.seq
    }

    fn cancelled(&self) -> &Arc<AtomicBool> {
        &self.cancelled
    }
}

fn run_worker_loop<J: JobMeta>(
    shared: Arc<Mutex<WorkerState<J>>>,
    mut run: impl FnMut(&J, &Arc<Mutex<WorkerState<J>>>),
) {
    let mut guard = WorkerRunGuard {
        state: &shared,
        active: true,
    };
    loop {
        let next = {
            let mut state = lock_state(&shared);
            loop {
                let Some(job) = state.queue.pop_front() else {
                    state.running = false;
                    state.active_seq = None;
                    state.active_cancelled = None;
                    state.active_llm = None;
                    guard.active = false;
                    return;
                };
                if job.cancelled().load(Ordering::Acquire) {
                    continue;
                }
                state.active_seq = Some(job.seq());
                state.active_cancelled = Some(Arc::clone(job.cancelled()));
                state.active_llm = None;
                break job;
            }
        };

        run(&next, &shared);

        let llm_to_drop = {
            let mut state = lock_state(&shared);
            state.active_seq = None;
            state.active_cancelled = None;
            state.active_llm.take()
        };
        drop(llm_to_drop);
    }
}

fn publish_update(tx: &Sender<TagUpdate>, hwnd: usize, update: TagUpdate) {
    if tx.send(update).is_ok() && hwnd != 0 {
        orbment_ui::wake(HWND(hwnd as *mut _));
    }
}

fn send_status(tx: &Sender<TagUpdate>, hwnd: usize, job: &QueuedJob, status: &str) {
    if job.cancelled.load(Ordering::Acquire) {
        return;
    }
    publish_update(
        tx,
        hwnd,
        TagUpdate::Status {
            generation: job.generation,
            seq: job.request.seq,
            cancelled: Arc::clone(&job.cancelled),
            status: status.to_owned(),
        },
    );
}

fn send_skip_or_status(
    tx: &Sender<TagUpdate>,
    hwnd: usize,
    job: &QueuedJob,
    explicit_message: &str,
) {
    if job.request.trigger.is_explicit() {
        send_status(tx, hwnd, job, explicit_message);
    } else {
        send_status(tx, hwnd, job, "");
    }
}

fn execute_tag_job(
    job: &QueuedJob,
    shared: &Arc<Mutex<WorkerState<QueuedJob>>>,
    tx: &Sender<TagUpdate>,
    hwnd: usize,
) {
    let req = &job.request;
    if job.cancelled.load(Ordering::Acquire) {
        return;
    }
    send_status(tx, hwnd, job, "正在打标…");

    // 1. Verify item is still taggable (exists, image, non-sensitive, non-hidden, non-excluded).
    let item = match verify_taggable_item(&req.store, &req.data_dir, req.seq, &req.excluded_app_ids)
    {
        Ok(Some(item)) => item,
        Ok(None) => {
            send_skip_or_status(tx, hwnd, job, "该图片受隐私或分组限制，未发送");
            return;
        }
        Err(_) => {
            send_skip_or_status(tx, hwnd, job, "图片状态校验失败，未发送");
            return;
        }
    };
    let expected_content = item.content.clone();

    // Non-explicit modes never overwrite existing tags.
    if !req.trigger.is_explicit()
        && matches!(
            req.store.image_tags(req.seq),
            Ok(Some((ref content, ref text)))
                if content.as_str() == expected_content && !text.trim().is_empty()
        )
    {
        send_status(tx, hwnd, job, "");
        return;
    }

    let media_path = match req.store.media_path(&item) {
        Ok(Some(path)) if path.is_file() => path,
        _ => {
            send_skip_or_status(tx, hwnd, job, "图片不可用，未发送");
            return;
        }
    };

    if job.cancelled.load(Ordering::Acquire) {
        return;
    }

    // 2. Always run local OCR directly on this temporary worker rather than trusting empty search_text.
    if let Err(reason) = verify_local_ocr_privacy(
        req.ocr_engine.as_ref(),
        &media_path,
        item.search_text.as_deref(),
    ) {
        send_skip_or_status(tx, hwnd, job, reason);
        return;
    }

    if job.cancelled.load(Ordering::Acquire) {
        return;
    }

    // 3. Build a <= 1024px longest-edge, metadata-free PNG (first frame for animated formats).
    let png_bytes = match prepare_image_png(&media_path) {
        Ok(bytes) => bytes,
        Err(_) => {
            send_skip_or_status(tx, hwnd, job, "图片解码或缩放失败，未发送");
            return;
        }
    };

    let context = QuickContext {
        text: String::new(),
        source_title: String::new(),
        image: Some(ContextImage {
            mime_type: "image/png".into(),
            bytes: png_bytes,
        }),
    };
    if req.llm_config.validate().is_err()
        || req.llm_config.chat_endpoint_url().is_err()
        || context.validate().is_err()
    {
        send_status(tx, hwnd, job, "打标模型配置无效");
        return;
    }

    // Verify API key locally before consuming daily quota.
    match read_api_key(&req.llm_config) {
        Ok(Some(key)) if !key.trim().is_empty() => {}
        Ok(_) => {
            send_status(tx, hwnd, job, "未配置 API 密钥");
            return;
        }
        Err(_) => {
            send_status(tx, hwnd, job, "读取 API 密钥失败");
            return;
        }
    }

    if job.cancelled.load(Ordering::Acquire) {
        return;
    }

    // Re-check taggability after OCR and image preprocessing in case the item was hidden or deleted.
    let still_ok = matches!(
        verify_taggable_item(&req.store, &req.data_dir, req.seq, &req.excluded_app_ids),
        Ok(Some(fresh)) if fresh.content == expected_content
    );
    if !still_ok {
        send_skip_or_status(tx, hwnd, job, "该图片已变更或不可打标，未发送");
        return;
    }

    // 4. Reserve local daily quota right before launching the remote request.
    if req.daily_limit == 0 {
        send_skip_or_status(tx, hwnd, job, "打标日额度已禁用");
        return;
    }
    match req.store.reserve_tag_request(req.daily_limit) {
        Ok(true) => {}
        Ok(false) => {
            send_status(tx, hwnd, job, "今日打标额度已用完");
            return;
        }
        Err(_) => {
            send_status(tx, hwnd, job, "检查打标额度失败");
            return;
        }
    }

    if job.cancelled.load(Ordering::Acquire) {
        let _ = req.store.release_tag_request();
        return;
    }

    // 5. Launch isolated single-turn request without tools, history, paths, or custom prompts.
    let (event_tx, event_rx) = mpsc::channel();
    let llm_job = match llm_client::start(
        req.llm_config.clone(),
        context,
        IMAGE_TAGGING_PROMPT.to_owned(),
        Conversation::default(),
        Vec::new(),
        event_tx,
        Arc::new(|| {}),
    ) {
        Ok(llm_job) => llm_job,
        Err(_) => {
            // Local failure before sending the HTTP request: release the reserved quota slot.
            let _ = req.store.release_tag_request();
            send_status(tx, hwnd, job, "启动打标请求失败");
            return;
        }
    };

    // Register handle so cancel_seq/cancel_all aborts the in-flight HTTP request immediately.
    {
        let mut state = lock_state(shared);
        if job.cancelled.load(Ordering::Acquire) {
            drop(state);
            llm_job.cancel();
            return;
        }
        state.active_llm = Some(llm_job);
    }

    let mut raw_output = String::new();
    let mut finished = false;
    let mut failure_status: Option<&'static str> = None;
    while let Ok(event) = event_rx.recv() {
        if job.cancelled.load(Ordering::Acquire) {
            return;
        }
        match event {
            LlmEvent::Text(chunk) => {
                if raw_output.len() < MAX_TAG_OUTPUT_BYTES {
                    let remaining = MAX_TAG_OUTPUT_BYTES - raw_output.len();
                    raw_output.push_str(truncate_utf8(&chunk, remaining));
                }
            }
            LlmEvent::Tool(_) => {
                failure_status = Some("打标失败：返回格式异常");
                break;
            }
            LlmEvent::Finished(_) => {
                finished = true;
                break;
            }
            LlmEvent::Failed(error) => {
                failure_status = Some(sanitize_llm_error(&error));
                break;
            }
        }
    }

    if job.cancelled.load(Ordering::Acquire) {
        return;
    }
    if let Some(status) = failure_status {
        tracing::warn!(seq = req.seq, status, "clipboard image tagging failed");
        send_status(tx, hwnd, job, status);
        return;
    }
    if !finished {
        send_status(tx, hwnd, job, "打标失败：请求中断");
        return;
    }

    let Some(normalized) = normalize_model_tags(&raw_output) else {
        send_status(tx, hwnd, job, "打标失败：返回内容为空");
        return;
    };

    publish_update(
        tx,
        hwnd,
        TagUpdate::Completed {
            generation: job.generation,
            seq: req.seq,
            cancelled: Arc::clone(&job.cancelled),
            expected_content,
            text: normalized,
        },
    );
}

fn verify_taggable_item(
    store: &ClipboardStore,
    data_dir: &Path,
    seq: i64,
    excluded_app_ids: &[String],
) -> Result<Option<ClipboardItem>> {
    let Some(item) = store.taggable_image(seq)? else {
        return Ok(None);
    };
    if item.kind != "image" || item.is_sensitive {
        return Ok(None);
    }
    let groups = store.groups()?;
    if has_hidden_group(&item, &groups) {
        return Ok(None);
    }
    if is_source_excluded(data_dir, &item, excluded_app_ids)? {
        return Ok(None);
    }
    Ok(Some(item))
}

pub(crate) fn has_hidden_group(item: &ClipboardItem, groups: &[ClipboardGroup]) -> bool {
    let is_hidden = |group_id: &str| {
        groups
            .iter()
            .any(|group| group.is_hidden && group.id == group_id)
    };
    item.group_id.as_deref().is_some_and(is_hidden)
        || item.group_ids.iter().any(|group_id| is_hidden(group_id))
}

pub(crate) fn is_source_excluded(
    data_dir: &Path,
    item: &ClipboardItem,
    excluded_app_ids: &[String],
) -> Result<bool> {
    if excluded_app_ids.is_empty() {
        return Ok(false);
    }
    let matches_excluded = |candidate: &str| {
        excluded_app_ids
            .iter()
            .any(|excluded| excluded.eq_ignore_ascii_case(candidate))
    };
    if item.source_app_id.as_deref().is_some_and(matches_excluded)
        || item
            .source_app_name
            .as_deref()
            .is_some_and(matches_excluded)
    {
        return Ok(true);
    }
    let Some(app_id) = item.source_app_id.as_deref() else {
        return Ok(false);
    };
    let db_path = data_dir.join(db::FILE_NAME);
    if !db_path.is_file() {
        return Ok(false);
    }
    let connection = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let row: Option<(Option<String>, Option<String>)> = connection
        .query_row(
            "SELECT bundle_or_exe, name FROM clipboard_apps WHERE id=?1",
            [app_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row.is_some_and(|(exe, name)| {
        exe.as_deref().is_some_and(matches_excluded)
            || name.as_deref().is_some_and(matches_excluded)
    }))
}

pub(crate) fn verify_local_ocr_privacy(
    ocr_engine: Option<&Arc<dyn OcrEngine>>,
    media_path: &Path,
    existing_search_text: Option<&str>,
) -> std::result::Result<(), &'static str> {
    if existing_search_text.is_some_and(is_sensitive_for_export) {
        return Err("检测到敏感内容，未发送");
    }
    let Some(engine) = ocr_engine else {
        return Err("请先完成本地 OCR 设置");
    };
    let ocr = engine
        .recognize(media_path)
        .map_err(|_| "本地 OCR 检查失败，未发送")?;
    if is_sensitive_for_export(&ocr.text) {
        return Err("检测到敏感内容，未发送");
    }
    Ok(())
}

pub(crate) fn build_tagging_llm_config(
    quick_ask: &QuickAskConfig,
    override_model: &str,
) -> Result<QuickAskConfig> {
    let mut config = quick_ask.clone();
    let override_model = override_model.trim();
    if !override_model.is_empty() {
        config.model = override_model.to_owned();
        if let Some(channel) = config.channels.get_mut(&config.active_channel) {
            channel.model = override_model.to_owned();
        }
    }
    // Strict session isolation: never pass custom QuickAsk system prompts, presets, or thinking budget.
    config.system_prompt.clear();
    config.prompts.clear();
    config.thinking_effort = ThinkingEffort::Off;
    if let Some(channel) = config.channels.get_mut(&config.active_channel) {
        channel.thinking_effort = ThinkingEffort::Off;
    }
    config.max_tokens = config.max_tokens.clamp(256, 512);
    config.max_tool_rounds = 1;
    config.validate()?;
    Ok(config)
}

pub(crate) fn target_dimensions(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    debug_assert!(width > 0 && height > 0 && max_edge > 0);
    let longest = width.max(height);
    if longest <= max_edge {
        return (width, height);
    }
    if width >= height {
        let new_h = ((u64::from(height) * u64::from(max_edge) + u64::from(width) / 2)
            / u64::from(width))
        .clamp(1, u64::from(max_edge)) as u32;
        (max_edge, new_h)
    } else {
        let new_w = ((u64::from(width) * u64::from(max_edge) + u64::from(height) / 2)
            / u64::from(height))
        .clamp(1, u64::from(max_edge)) as u32;
        (new_w, max_edge)
    }
}

pub(crate) fn downscale_bgra(
    image: &CapturedImage,
    dst_w: u32,
    dst_h: u32,
) -> Result<CapturedImage> {
    image.validate()?;
    ensure!(dst_w > 0 && dst_h > 0, "invalid target image dimensions");
    if image.width == dst_w && image.height == dst_h {
        return Ok(image.clone());
    }
    let src_w = image.width as usize;
    let src_h = image.height as usize;
    let dst_w_usize = dst_w as usize;
    let dst_h_usize = dst_h as usize;
    let mut pixels = vec![0u8; dst_w_usize * dst_h_usize * 4];

    for dy in 0..dst_h_usize {
        let sy0 = (dy as f64) * (src_h as f64) / (dst_h_usize as f64);
        let sy1 = ((dy + 1) as f64) * (src_h as f64) / (dst_h_usize as f64);
        let y_start = (sy0.floor() as usize).min(src_h - 1);
        let y_end = (sy1.ceil() as usize).clamp(y_start + 1, src_h);

        for dx in 0..dst_w_usize {
            let sx0 = (dx as f64) * (src_w as f64) / (dst_w_usize as f64);
            let sx1 = ((dx + 1) as f64) * (src_w as f64) / (dst_w_usize as f64);
            let x_start = (sx0.floor() as usize).min(src_w - 1);
            let x_end = (sx1.ceil() as usize).clamp(x_start + 1, src_w);

            let mut b_sum = 0.0_f64;
            let mut g_sum = 0.0_f64;
            let mut r_sum = 0.0_f64;
            let mut a_sum = 0.0_f64;
            let mut alpha_weight = 0.0_f64;
            let mut area_sum = 0.0_f64;

            for sy in y_start..y_end {
                let wy = ((sy + 1) as f64).min(sy1) - (sy as f64).max(sy0);
                if wy <= 0.0 {
                    continue;
                }
                let row_offset = sy * src_w;
                for sx in x_start..x_end {
                    let wx = ((sx + 1) as f64).min(sx1) - (sx as f64).max(sx0);
                    let w = wx * wy;
                    if w <= 0.0 {
                        continue;
                    }
                    let offset = (row_offset + sx) * 4;
                    let b = f64::from(image.pixels[offset]);
                    let g = f64::from(image.pixels[offset + 1]);
                    let r = f64::from(image.pixels[offset + 2]);
                    let a = f64::from(image.pixels[offset + 3]);
                    let wa = w * (a / 255.0);
                    b_sum += b * wa;
                    g_sum += g * wa;
                    r_sum += r * wa;
                    a_sum += a * w;
                    alpha_weight += wa;
                    area_sum += w;
                }
            }

            let out = (dy * dst_w_usize + dx) * 4;
            if area_sum > 0.0 {
                let out_a = (a_sum / area_sum).round().clamp(0.0, 255.0) as u8;
                pixels[out + 3] = out_a;
                if alpha_weight > 0.0 {
                    pixels[out] = (b_sum / alpha_weight).round().clamp(0.0, 255.0) as u8;
                    pixels[out + 1] = (g_sum / alpha_weight).round().clamp(0.0, 255.0) as u8;
                    pixels[out + 2] = (r_sum / alpha_weight).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }

    Ok(CapturedImage {
        width: dst_w,
        height: dst_h,
        pixels,
    })
}

/// Decodes an image file (first frame only for animated GIF/WebP), scales the longest edge
/// down to 1024 px, and re-encodes as a clean metadata-free PNG.
pub(crate) fn prepare_image_png(path: &Path) -> Result<Vec<u8>> {
    let metadata = std::fs::metadata(path)?;
    ensure!(
        metadata.is_file() && metadata.len() > 0 && metadata.len() <= MAX_SOURCE_IMAGE_BYTES,
        "invalid source image size"
    );
    let loaded = CapturedImage::load(path)?;
    let (target_w, target_h) = target_dimensions(loaded.width, loaded.height, MAX_TAG_IMAGE_EDGE);
    let resized = downscale_bgra(&loaded, target_w, target_h)?;
    let png = resized.png_bytes()?;
    ensure!(
        !png.is_empty() && png.len() <= MAX_UPLOAD_IMAGE_BYTES,
        "encoded thumbnail exceeds limit"
    );
    Ok(png)
}

pub(crate) fn normalize_model_tags(raw: &str) -> Option<String> {
    let cleaned = raw
        .replace('\0', "")
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut trimmed = cleaned.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let rest = rest.split_once('\n').map_or(rest, |(_, body)| body);
        if let Some(body) = rest.strip_suffix("```") {
            trimmed = body.trim();
        }
    }
    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let joined = lines.join("\n");
    let bounded = truncate_chars(&joined, MAX_STORED_TAG_CHARS);
    (!bounded.is_empty()).then_some(bounded)
}

pub(crate) fn normalize_user_tags(raw: &str) -> String {
    let cleaned = raw
        .replace('\0', "")
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    truncate_chars(trimmed, MAX_USER_TAG_CHARS)
}

pub(crate) fn sanitize_llm_error(raw: &str) -> &'static str {
    let missing_key = tr("quick_ask.missing_api_key");
    if !missing_key.is_empty() && raw.contains(&missing_key) {
        return "未配置 API 密钥";
    }
    let lower = raw.to_ascii_lowercase();
    if lower.contains("timed out") || lower.contains("timeout") {
        return "打标失败：请求超时";
    }
    if raw.contains("HTTP 401") || raw.contains("HTTP 403") {
        return "打标失败：鉴权失败";
    }
    if raw.contains("HTTP 429") {
        return "打标失败：请求过于频繁";
    }
    if raw.contains("HTTP 5") {
        return "打标失败：服务暂时不可用";
    }
    let too_large = tr("quick_ask.response_too_large");
    if !too_large.is_empty() && raw.contains(&too_large) {
        return "打标失败：响应过大";
    }
    "打标失败：网络或服务异常"
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbment_core::ocr::OcrResult;
    use std::{
        sync::atomic::AtomicUsize,
        time::{Duration, Instant},
    };

    struct FakeOcr {
        outcome: std::result::Result<String, &'static str>,
    }

    impl OcrEngine for FakeOcr {
        fn recognize(&self, _image_path: &Path) -> Result<OcrResult> {
            match &self.outcome {
                Ok(text) => Ok(OcrResult {
                    text: text.clone(),
                    lines: Vec::new(),
                }),
                Err(message) => anyhow::bail!("{message}"),
            }
        }
    }

    struct TestJob {
        seq: i64,
        cancelled: Arc<AtomicBool>,
    }

    impl JobMeta for TestJob {
        fn seq(&self) -> i64 {
            self.seq
        }

        fn cancelled(&self) -> &Arc<AtomicBool> {
            &self.cancelled
        }
    }

    fn wait_worker_idle<J>(state: &Mutex<WorkerState<J>>) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while lock_state(state).running {
            assert!(Instant::now() < deadline, "tagging worker did not exit");
            std::thread::yield_now();
        }
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffff_u32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    fn inject_text_chunk(png: &[u8], keyword: &str, value: &str) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(keyword.as_bytes());
        data.push(0);
        data.extend_from_slice(value.as_bytes());
        let mut chunk = Vec::new();
        chunk.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(b"tEXt");
        crc_input.extend_from_slice(&data);
        chunk.extend_from_slice(&crc_input);
        chunk.extend_from_slice(&crc32(&crc_input).to_be_bytes());

        // Insert right before the trailing 12-byte IEND chunk.
        let iend = png.len() - 12;
        let mut out = Vec::with_capacity(png.len() + chunk.len());
        out.extend_from_slice(&png[..iend]);
        out.extend_from_slice(&chunk);
        out.extend_from_slice(&png[iend..]);
        out
    }

    fn png_chunk_types(png: &[u8]) -> Vec<[u8; 4]> {
        let mut types = Vec::new();
        let mut pos = 8;
        while pos + 12 <= png.len() {
            let len = u32::from_be_bytes(png[pos..pos + 4].try_into().unwrap()) as usize;
            let kind: [u8; 4] = png[pos + 4..pos + 8].try_into().unwrap();
            types.push(kind);
            pos += 12 + len;
        }
        types
    }

    #[test]
    fn mode_matrix_enforces_selected_triggers_only() {
        for trigger in [
            TagTrigger::Manual,
            TagTrigger::Retag,
            TagTrigger::Favorite,
            TagTrigger::Auto,
        ] {
            assert!(!allows_trigger("off", trigger));
            assert!(!allows_trigger("invalid", trigger));
        }
        assert!(allows_trigger("manual", TagTrigger::Manual));
        assert!(allows_trigger("manual", TagTrigger::Retag));
        assert!(!allows_trigger("manual", TagTrigger::Favorite));
        assert!(!allows_trigger("manual", TagTrigger::Auto));

        assert!(allows_trigger("favorite", TagTrigger::Manual));
        assert!(allows_trigger("favorite", TagTrigger::Retag));
        assert!(allows_trigger("favorite", TagTrigger::Favorite));
        assert!(!allows_trigger("favorite", TagTrigger::Auto));

        assert!(allows_trigger("auto", TagTrigger::Manual));
        assert!(allows_trigger("auto", TagTrigger::Retag));
        assert!(!allows_trigger("auto", TagTrigger::Favorite));
        assert!(allows_trigger("auto", TagTrigger::Auto));
    }

    #[test]
    fn llm_config_copy_overrides_model_and_isolates_prompt_and_thinking() -> Result<()> {
        let mut quick_ask = QuickAskConfig {
            provider: QuickAskProvider::OpenAiCompatible,
            base_url: "https://gateway.example.test/v1".into(),
            model: "chat-default-model".into(),
            credential_target: "Orbment/QuickAsk/channel-5".into(),
            thinking_effort: ThinkingEffort::High,
            system_prompt: "private system prompt".into(),
            max_tokens: 4096,
            max_tool_rounds: 8,
            ..Default::default()
        };
        quick_ask.sync_active_channel();

        let inherited = build_tagging_llm_config(&quick_ask, "")?;
        assert_eq!(inherited.provider, QuickAskProvider::OpenAiCompatible);
        assert_eq!(inherited.base_url, "https://gateway.example.test/v1");
        assert_eq!(inherited.model, "chat-default-model");
        assert_eq!(inherited.credential_target, "Orbment/QuickAsk/channel-5");
        assert!(inherited.system_prompt.is_empty());
        assert!(inherited.prompts.is_empty());
        assert_eq!(inherited.thinking_effort, ThinkingEffort::Off);
        assert_eq!(inherited.max_tokens, 512);
        assert_eq!(inherited.max_tool_rounds, 1);

        let overridden = build_tagging_llm_config(&quick_ask, "  waa-neon-vision  ")?;
        assert_eq!(overridden.model, "waa-neon-vision");
        assert_eq!(overridden.active_channel_config().model, "waa-neon-vision");
        assert_eq!(overridden.credential_target, "Orbment/QuickAsk/channel-5");
        assert!(build_tagging_llm_config(&quick_ask, "bad\nmodel").is_err());
        Ok(())
    }

    #[test]
    fn thumbnail_resizes_to_1024_and_strips_metadata_chunks() -> Result<()> {
        assert_eq!(target_dimensions(800, 600, 1024), (800, 600));
        assert_eq!(target_dimensions(2048, 1024, 1024), (1024, 512));
        assert_eq!(target_dimensions(1024, 2048, 1024), (512, 1024));
        assert_eq!(target_dimensions(10000, 1, 1024), (1024, 1));

        let dir = std::env::temp_dir().join(format!(
            "orbment-tag-thumb-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir)?;
        let result = (|| -> Result<()> {
            let width = 1600u32;
            let height = 800u32;
            let mut pixels = vec![0u8; (width * height * 4) as usize];
            for px in pixels.as_chunks_mut::<4>().0 {
                px.copy_from_slice(&[40, 120, 200, 255]);
            }
            let raw_png = CapturedImage {
                width,
                height,
                pixels,
            }
            .png_bytes()?;
            let with_meta = inject_text_chunk(&raw_png, "Comment", "secret-path-metadata");
            assert!(png_chunk_types(&with_meta).contains(b"tEXt"));

            let src_path = dir.join("synthetic.png");
            std::fs::write(&src_path, &with_meta)?;
            let prepared = prepare_image_png(&src_path)?;
            let chunks = png_chunk_types(&prepared);
            assert!(!chunks.contains(b"tEXt"));
            assert!(!chunks.contains(b"iTXt"));
            assert!(!chunks.contains(b"zTXt"));
            assert!(!chunks.contains(b"eXIf"));

            let out_path = dir.join("prepared.png");
            std::fs::write(&out_path, &prepared)?;
            let decoded = CapturedImage::load(&out_path)?;
            assert_eq!((decoded.width, decoded.height), (1024, 512));
            assert_eq!(&decoded.pixels[0..4], &[40, 120, 200, 255]);
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(dir);
        result
    }

    #[test]
    fn local_ocr_privacy_gate_rejects_missing_failed_or_sensitive_results() {
        let dummy = Path::new("synthetic.png");
        assert!(verify_local_ocr_privacy(None, dummy, None).is_err());

        let failing: Arc<dyn OcrEngine> = Arc::new(FakeOcr {
            outcome: Err("engine unavailable"),
        });
        assert!(verify_local_ocr_privacy(Some(&failing), dummy, None).is_err());

        let secret_ocr: Arc<dyn OcrEngine> = Arc::new(FakeOcr {
            outcome: Ok("验证码：952711".into()),
        });
        assert!(verify_local_ocr_privacy(Some(&secret_ocr), dummy, None).is_err());

        let clean_ocr: Arc<dyn OcrEngine> = Arc::new(FakeOcr {
            outcome: Ok(String::new()),
        });
        assert!(
            verify_local_ocr_privacy(
                Some(&clean_ocr),
                dummy,
                Some("api_key=synthetic-secret-value")
            )
            .is_err()
        );
        assert!(verify_local_ocr_privacy(Some(&clean_ocr), dummy, Some("")).is_ok());
    }

    #[test]
    fn output_normalization_and_error_sanitization_are_safe() {
        assert_eq!(
            normalize_model_tags("```\n风景 晚霞 海岸\n\n日落时分的金色海边剪影。\n```"),
            Some("风景 晚霞 海岸\n日落时分的金色海边剪影。".into())
        );
        assert_eq!(normalize_model_tags("   \r\n  "), None);
        assert_eq!(normalize_user_tags("  \n "), "");
        assert_eq!(
            normalize_user_tags(" 猫咪\0 窗台\r\n午后晒太阳 "),
            "猫咪 窗台\n午后晒太阳"
        );

        let timeout = sanitize_llm_error(
            "error sending request for url (https://secret.host/v1): operation timed out",
        );
        assert_eq!(timeout, "打标失败：请求超时");
        assert!(!timeout.contains("secret.host"));

        let auth = sanitize_llm_error("request failed: HTTP 401 Unauthorized bearer sk-synthetic");
        assert_eq!(auth, "打标失败：鉴权失败");
        assert!(!auth.contains("sk-synthetic"));

        let generic = sanitize_llm_error("tls error connecting to 10.0.0.1:8443");
        assert_eq!(generic, "打标失败：网络或服务异常");
        assert!(!generic.contains("10.0.0.1"));
    }

    #[test]
    fn serial_worker_runs_in_order_skips_cancelled_and_exits_when_idle() -> Result<()> {
        let state = Arc::new(Mutex::new(WorkerState::<TestJob>::default()));
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let executed = Arc::new(Mutex::new(Vec::new()));
        let threads = Arc::new(Mutex::new(Vec::new()));
        let starts = Arc::new(AtomicUsize::new(0));

        let c1 = Arc::new(AtomicBool::new(false));
        let c2 = Arc::new(AtomicBool::new(false));
        let c3 = Arc::new(AtomicBool::new(false));
        {
            let mut guard = lock_state(&state);
            guard.running = true;
            guard.queue.push_back(TestJob {
                seq: 1,
                cancelled: Arc::clone(&c1),
            });
            guard.queue.push_back(TestJob {
                seq: 2,
                cancelled: Arc::clone(&c2),
            });
            guard.queue.push_back(TestJob {
                seq: 3,
                cancelled: Arc::clone(&c3),
            });
        }
        let shared = Arc::clone(&state);
        let exec_clone = Arc::clone(&executed);
        let threads_clone = Arc::clone(&threads);
        starts.fetch_add(1, Ordering::AcqRel);
        std::thread::spawn(move || {
            run_worker_loop(shared, move |job, _| {
                threads_clone
                    .lock()
                    .unwrap()
                    .push(std::thread::current().id());
                exec_clone.lock().unwrap().push(job.seq);
                if job.seq == 1 {
                    let _ = started_tx.send(());
                    let _ = release_rx.recv();
                }
            });
        });

        started_rx.recv_timeout(Duration::from_secs(2))?;
        c2.store(true, Ordering::Release);
        release_tx.send(())?;
        wait_worker_idle(&state);

        assert_eq!(*executed.lock().unwrap(), vec![1, 3]);
        let seen_threads = threads.lock().unwrap();
        assert_eq!(seen_threads.len(), 2);
        assert_eq!(seen_threads[0], seen_threads[1]);
        assert!(!lock_state(&state).running);
        assert_eq!(starts.load(Ordering::Acquire), 1);
        Ok(())
    }

    #[test]
    fn hidden_group_and_excluded_source_checks_block_restricted_items() -> Result<()> {
        let groups = vec![
            ClipboardGroup {
                id: "g-visible".into(),
                name: "Visible".into(),
                icon: String::new(),
                is_hidden: false,
                sort_order: 0,
            },
            ClipboardGroup {
                id: "g-hidden".into(),
                name: "Hidden".into(),
                icon: String::new(),
                is_hidden: true,
                sort_order: 1,
            },
        ];
        let mut item = ClipboardItem {
            image_tags: None,
            seq: 1,
            id: "id-1".into(),
            kind: "image".into(),
            sub_kind: None,
            group_id: Some("g-visible".into()),
            group_ids: vec!["g-visible".into()],
            source_app_id: Some("app-1".into()),
            content: "media/clipboard_images/a.png".into(),
            raw_payload: None,
            search_text: Some(String::new()),
            summary: None,
            size: Some(10),
            width: Some(10),
            height: Some(10),
            use_count: 1,
            is_favorite: false,
            is_pinned: false,
            is_sensitive: false,
            note: None,
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            source_app_name: Some("SecretApp.exe".into()),
        };
        assert!(!has_hidden_group(&item, &groups));
        item.group_ids.push("g-hidden".into());
        assert!(has_hidden_group(&item, &groups));

        assert!(is_source_excluded(
            Path::new("nonexistent"),
            &item,
            &["secretapp.exe".into()]
        )?);
        assert!(is_source_excluded(
            Path::new("nonexistent"),
            &item,
            &["APP-1".into()]
        )?);
        assert!(!is_source_excluded(
            Path::new("nonexistent"),
            &item,
            &["other.exe".into()]
        )?);
        Ok(())
    }
}
