use anyhow::{Context, Result, bail, ensure};
use orbment_clipboard::{
    ClipboardQuery, ClipboardService, ClipboardStore, DeleteOptions, WriteContent, WriteOptions,
};
use orbment_core::{
    i18n::tr,
    ipc::{ActionRequest, PendingRequest},
    lifecycle::{ActivateTrigger, CoreContext, OrbmentModule, ServiceState, UiSurfaceState},
    ocr::OcrDecision,
};
use orbment_ui::{
    ClipboardGroup, ClipboardPopupEvent, ClipboardRow, D2dContext, PopupQuery, TransientPopupWindow,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, VecDeque},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU8, AtomicU64, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    time::Instant,
};
use windows::{
    Win32::{
        Foundation::HWND,
        UI::{
            Shell::{SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
    core::{PCWSTR, w},
};

pub struct ClipboardModule {
    service: Option<ClipboardService>,
    popup: TransientPopupWindow,
    state: ServiceState,
    hwnd: usize,
    changed: Arc<AtomicU8>,
    applied_config: Option<Value>,
    query: ClipboardQuery,
    search: Option<PopupSearch>,
    history: Arc<Mutex<HistoryBatch>>,
    ocr_requests: Option<Receiver<i64>>,
    pending_ocr_requests: BTreeSet<i64>,
    ocr_decision: Option<OcrDecision>,
    ocr_prompt_pending: bool,
    operations: Vec<PendingOperation>,
    pin_requests: Vec<Value>,
    note_requests: Vec<(crate::vision::ClipboardPin, bool)>,
    device_lost: bool,
}

enum SearchUpdate {
    Page {
        offset: usize,
        rows: Vec<ClipboardRow>,
        total: Option<usize>,
    },
    Total(usize),
    Groups(Vec<ClipboardGroup>),
}

struct PopupSearch {
    requests: mpsc::Sender<(u64, ClipboardQuery)>,
    results: Receiver<(u64, usize, Result<SearchUpdate>)>,
    latest: Arc<AtomicU64>,
}

impl Drop for PopupSearch {
    fn drop(&mut self) {
        // Generation zero is reserved. Closing the sender also wakes an idle worker.
        self.latest.store(0, Ordering::Release);
    }
}

impl PopupSearch {
    fn start(store: ClipboardStore, hwnd: usize) -> Result<Self> {
        let (requests, queue) = mpsc::channel::<(u64, ClipboardQuery)>();
        let (send, results) = mpsc::channel();
        let latest = Arc::new(AtomicU64::new(0));
        let requested = latest.clone();
        std::thread::Builder::new()
            .name("clipboard-search".into())
            .spawn(move || {
                let active = Arc::new(AtomicU64::new(0));
                let reader = {
                    let active = active.clone();
                    let requested = requested.clone();
                    store.popup_reader(move || {
                        active.load(Ordering::Relaxed) != requested.load(Ordering::Acquire)
                    })
                };
                let mut total = None;
                for (generation, query) in queue {
                    if requested.load(Ordering::Acquire) != generation {
                        continue;
                    }
                    if active.swap(generation, Ordering::Relaxed) != generation {
                        total = None;
                    }
                    let publish = |update| {
                        if requested.load(Ordering::Acquire) == generation
                            && send
                                .send((generation, query.offset as usize, update))
                                .is_ok()
                        {
                            orbment_ui::wake(HWND(hwnd as *mut _));
                        }
                    };
                    let result = (|| -> Result<()> {
                        let store = reader
                            .as_ref()
                            .map_err(|error| anyhow::anyhow!("{error:#}"))?;
                        let rows = popup_rows(store, &query)?;
                        let offset = query.offset as usize;
                        let first = total.is_none();
                        // A short page proves the exact total, except beyond the last row.
                        if first
                            && rows.len() < query.limit as usize
                            && (offset == 0 || !rows.is_empty())
                        {
                            total = Some(offset + rows.len());
                        }
                        publish(Ok(SearchUpdate::Page {
                            offset,
                            rows,
                            total,
                        }));
                        if !first || requested.load(Ordering::Acquire) != generation {
                            return Ok(());
                        }
                        let groups = store
                            .groups()?
                            .into_iter()
                            .map(|group| ClipboardGroup {
                                id: group.id,
                                name: group.name,
                                is_hidden: group.is_hidden,
                            })
                            .collect();
                        publish(Ok(SearchUpdate::Groups(groups)));
                        if total.is_none() && requested.load(Ordering::Acquire) == generation {
                            let count = usize::try_from(store.count(&query)?)?;
                            total = Some(count);
                            publish(Ok(SearchUpdate::Total(count)));
                        }
                        Ok(())
                    })();
                    if let Err(error) = result {
                        publish(Err(error));
                    }
                }
            })?;
        Ok(Self {
            requests,
            results,
            latest,
        })
    }
}

fn popup_rows(store: &ClipboardStore, query: &ClipboardQuery) -> Result<Vec<ClipboardRow>> {
    store
        .query(query)?
        .into_iter()
        .map(|item| {
            Ok(ClipboardRow {
                id: item.seq.to_string(),
                image_path: store.media_path(&item)?,
                content: item.content,
                kind: item.kind,
                summary: item.summary,
                note: item.note,
                is_sensitive: item.is_sensitive,
                is_favorite: item.is_favorite,
                is_pinned: item.is_pinned,
                group_ids: item.group_ids,
                source: item.source_app_name,
                size: item.size.and_then(|size| u64::try_from(size).ok()),
                created_at: Some(item.created_at),
            })
        })
        .collect()
}

struct PendingOperation {
    result: Receiver<Result<()>>,
    request: Option<PendingRequest>,
    value: Value,
    hide_on_success: bool,
    sound_on_success: bool,
}

#[derive(Default)]
struct HistoryBatch {
    running: bool,
    pending: VecDeque<PendingRequest>,
}

struct HistoryRunGuard<'a> {
    batch: &'a Mutex<HistoryBatch>,
    active: bool,
}

impl Drop for HistoryRunGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let mut guard = lock_history(self.batch);
            guard.running = false;
            let remaining = std::mem::take(&mut guard.pending);
            drop(guard);
            fail_history(remaining, tr("clipboard.operation_failed"));
        }
    }
}

fn lock_history(batch: &Mutex<HistoryBatch>) -> MutexGuard<'_, HistoryBatch> {
    batch.lock().unwrap_or_else(PoisonError::into_inner)
}

fn fail_history(pending: VecDeque<PendingRequest>, message: impl std::fmt::Display) {
    for request in pending {
        if !request.is_cancelled() {
            request.reply(Err(anyhow::anyhow!("{message}")));
        }
    }
}

fn abort_history(batch: &Mutex<HistoryBatch>) {
    let pending = std::mem::take(&mut lock_history(batch).pending);
    fail_history(pending, tr("clipboard.error.stopped"));
}

fn enqueue_history<F>(
    batch: &Arc<Mutex<HistoryBatch>>,
    pending: PendingRequest,
    prepare: impl FnOnce() -> F,
) where
    F: FnMut(&ActionRequest) -> Result<Value> + Send + 'static,
{
    if pending.is_cancelled() {
        return;
    }
    let mut guard = lock_history(batch);
    guard.pending.push_back(pending);
    if std::mem::replace(&mut guard.running, true) {
        return;
    }
    drop(guard);
    let mut run = prepare();
    let worker_batch = Arc::clone(batch);
    if let Err(error) = std::thread::Builder::new()
        .name("clipboard-history".into())
        .spawn(move || {
            let mut active = HistoryRunGuard {
                batch: &worker_batch,
                active: true,
            };
            loop {
                let mut guard = lock_history(&worker_batch);
                let Some(pending) = guard.pending.pop_front() else {
                    guard.running = false;
                    active.active = false;
                    return;
                };
                drop(guard);
                if !pending.is_cancelled() {
                    let result = run(&pending.request);
                    if !pending.is_cancelled() {
                        pending.reply(result);
                    }
                }
            }
        })
    {
        let mut guard = lock_history(batch);
        guard.running = false;
        let failed = std::mem::take(&mut guard.pending);
        drop(guard);
        fail_history(
            failed,
            format!("{}: {error}", tr("clipboard.operation_failed")),
        );
    }
}

impl ClipboardModule {
    pub fn new(graphics: Rc<D2dContext>, hwnd: HWND, started: Instant) -> Self {
        Self {
            service: None,
            popup: TransientPopupWindow::new(graphics, hwnd, started),
            state: ServiceState::Disabled,
            hwnd: hwnd.0 as usize,
            changed: Arc::new(AtomicU8::new(0)),
            applied_config: None,
            query: ClipboardQuery::default(),
            search: None,
            history: Arc::new(Mutex::new(HistoryBatch::default())),
            ocr_requests: None,
            pending_ocr_requests: BTreeSet::new(),
            ocr_decision: None,
            ocr_prompt_pending: false,
            operations: Vec::new(),
            pin_requests: Vec::new(),
            note_requests: Vec::new(),
            device_lost: false,
        }
    }

    fn service(&self) -> Result<&ClipboardService> {
        self.service.as_ref().context(tr("clipboard.unavailable"))
    }

    fn reset_history(&mut self) {
        let previous = std::mem::replace(
            &mut self.history,
            Arc::new(Mutex::new(HistoryBatch::default())),
        );
        abort_history(&previous);
    }

    pub fn apply_config(&mut self, ctx: &CoreContext) -> Result<()> {
        if !ctx.config.clipboard.enabled {
            return self.stop_service(ctx);
        }
        let (decision, engine) = ctx.ocr.select(&ctx.config.app.ocr_engine_tier)?;
        let config = &ctx.config.clipboard;
        let content = &config.content;
        // The listener and store own immutable capture, persistence and deletion rules.
        // Presentation, paste preferences and hotkeys use the live config.
        let snapshot = json!({
            "capture": config.capture,
            "filters": config.filters,
            "history": config.history,
            "sensitive": config.sensitive,
            "content": [
                content.delete_confirm,
                content.delete_favorite_items,
                content.delete_favorite_items_confirm,
                content.delete_favorite_items_only_in_fav_group,
                content.delete_pinned_items,
                content.delete_pinned_items_confirm,
                content.auto_favorite,
                content.update_on_reuse,
            ],
            "sort": content.sort,
            "vision_ocr": ctx.config.vision.ocr,
            "ocr_idle_unload_seconds": ctx.config.app.ocr_idle_unload_seconds,
        });
        if self.applied_config.as_ref() == Some(&snapshot)
            && self.ocr_decision == Some(decision)
            && self.service.is_some()
        {
            self.popup.sync_config(config);
            return Ok(());
        }
        let previous_decision = self.ocr_decision;
        let previous_pending = self.pending_ocr_requests.len();
        self.state = ServiceState::Unavailable {
            reason: "clipboard_start_failed",
        };
        self.search = None;
        self.reset_history();
        if let Some(service) = self.service.take() {
            self.pending_ocr_requests.extend(service.stop());
        }
        self.collect_ocr_requests();
        self.ocr_requests.take();
        self.applied_config = None;
        self.ocr_decision = None;
        let service =
            ClipboardService::start_with_ocr(&ctx.data_dir, ctx.config.clipboard.clone(), engine)?;
        let changed = self.changed.clone();
        let hwnd = self.hwnd;
        service.store().set_on_kind_change(Arc::new(move |kind| {
            changed.fetch_or(TransientPopupWindow::kind_mask(kind), Ordering::Release);
            orbment_ui::wake(HWND(hwnd as *mut _));
        }));
        let (sender, receiver) = mpsc::channel();
        service.set_on_ocr_requested(Arc::new(move |seq| {
            if sender.send(seq).is_ok() {
                orbment_ui::wake(HWND(hwnd as *mut _));
            }
        }));
        self.service = Some(service);
        self.ocr_requests = Some(receiver);
        self.ocr_decision = Some(decision);
        if decision == OcrDecision::ChooseEngine
            && (previous_decision != Some(decision)
                || previous_pending != self.pending_ocr_requests.len())
        {
            self.ocr_prompt_pending = !self.pending_ocr_requests.is_empty();
        }
        self.applied_config = Some(snapshot);
        self.state = ServiceState::Running;
        self.popup.sync_config(&ctx.config.clipboard);
        if self.popup.ui_state() == UiSurfaceState::Visible {
            self.popup.refresh();
        }
        Ok(())
    }

    fn collect_ocr_requests(&mut self) {
        let previous = self.pending_ocr_requests.len();
        if let Some(requests) = &self.ocr_requests {
            self.pending_ocr_requests.extend(requests.try_iter());
        }
        let changed = self.pending_ocr_requests.len() != previous;
        if changed && self.ocr_decision == Some(OcrDecision::ChooseEngine) {
            self.ocr_prompt_pending = true;
        }
    }

    pub fn needs_ocr_choice(&mut self) -> bool {
        self.ocr_decision == Some(OcrDecision::ChooseEngine)
            && !self.pending_ocr_requests.is_empty()
            && std::mem::take(&mut self.ocr_prompt_pending)
    }

    pub fn resume_ocr_requests(&mut self) -> Result<()> {
        self.collect_ocr_requests();
        if self.pending_ocr_requests.is_empty()
            || !matches!(
                self.ocr_decision,
                Some(OcrDecision::WindowsNative | OcrDecision::OfflineOnnx)
            )
        {
            return Ok(());
        }
        let service = self.service()?;
        let mut completed = Vec::new();
        let mut failure = None;
        for &seq in &self.pending_ocr_requests {
            match service.resume_image_ocr(seq) {
                Ok(()) => completed.push(seq),
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        for seq in completed {
            self.pending_ocr_requests.remove(&seq);
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub fn take_device_lost(&mut self) -> bool {
        std::mem::take(&mut self.device_lost)
    }

    pub fn rebuild_graphics(&mut self, graphics: Rc<D2dContext>, _: &CoreContext) -> Result<()> {
        self.popup.rebuild_graphics(graphics)
    }

    pub fn command(&mut self, action: &str, params: Value, ctx: &CoreContext) -> Result<Value> {
        ensure!(ctx.config.clipboard.enabled, "{}", tr("clipboard.disabled"));
        self.service()?;
        match action {
            "clipboard.toggle" | "clipboard.open" => {
                let _: EmptyParams = parameters(params)?;
                if action == "clipboard.toggle" && self.popup.ui_state() == UiSurfaceState::Visible
                {
                    self.close_ui(ctx)?;
                } else {
                    self.open_ui(ActivateTrigger::Action, ctx)?;
                }
                Ok(json!({"service_state": self.service_state(), "ui_state": self.ui_state()}))
            }
            _ => bail!(tr("clipboard.invalid_action")),
        }
    }

    // Only the authorized external IPC path dispatches these requests. Never
    // start the listener, read the system clipboard, trigger OCR or record use.
    pub fn request_history(&self, pending: PendingRequest) {
        if pending.is_cancelled() {
            return;
        }
        let service = match self.service() {
            Ok(service) => service,
            Err(error) => return pending.reply(Err(error)),
        };
        enqueue_history(&self.history, pending, || {
            let store = service.store();
            move |request| {
                let params = request.params.clone();
                match request.action.as_str() {
                    "clipboard.history_search" => store.history_search(params),
                    "clipboard.history_get" => store.history_get(params),
                    _ => Err(anyhow::anyhow!("Unknown clipboard history action")),
                }
            }
        });
    }

    pub fn request(&mut self, pending: PendingRequest, ctx: &CoreContext) {
        if pending.is_cancelled() {
            return;
        }
        let action = pending.request.action.clone();
        let params = pending.request.params.clone();
        if matches!(action.as_str(), "clipboard.open" | "clipboard.toggle") {
            pending.reply(self.command(&action, params, ctx));
            return;
        }
        match self.submit_command(&action, params, ctx) {
            Ok((result, value)) => self.operations.push(PendingOperation {
                result,
                request: Some(pending),
                value,
                hide_on_success: false,
                sound_on_success: ctx.config.clipboard.feedback.copy_sound,
            }),
            Err(error) => pending.reply(Err(error)),
        }
    }

    fn submit_command(
        &mut self,
        action: &str,
        params: Value,
        ctx: &CoreContext,
    ) -> Result<(Receiver<Result<()>>, Value)> {
        ensure!(ctx.config.clipboard.enabled, "{}", tr("clipboard.disabled"));
        self.service()?;
        match action {
            "clipboard.write" => {
                let request: WriteParams = parameters(params)?;
                let content = request
                    .into_content()?
                    .context(tr("clipboard.invalid_parameters"))?;
                let result = self.service()?.write(&content, operation_wake(self.hwnd))?;
                Ok((result, json!({"ok": true})))
            }
            "clipboard.paste" => {
                let request: PasteParams = parameters(params)?;
                let content = WriteParams {
                    text: request.text,
                    image_path: request.image_path,
                    files: request.files,
                }
                .into_content()?;
                ensure!(
                    request.id.is_none() || content.is_none(),
                    "{}",
                    tr("clipboard.invalid_parameters")
                );
                let options = WriteOptions {
                    plain_text: request
                        .plain_text
                        .unwrap_or(ctx.config.clipboard.content.paste_plain),
                    files_as_paths: ctx.config.clipboard.content.paste_files_as_path,
                };
                if let Some(content) = content {
                    let content = if options.plain_text || options.files_as_paths {
                        match content {
                            WriteContent::Files(paths) => WriteContent::Text(
                                paths
                                    .iter()
                                    .map(|path| path.to_string_lossy())
                                    .collect::<Vec<_>>()
                                    .join("\r\n"),
                            ),
                            other => other,
                        }
                    } else {
                        content
                    };
                    let target = self.restore_paste_target()?;
                    let result =
                        self.service()?
                            .paste(&content, Some(target), operation_wake(self.hwnd))?;
                    Ok((result, json!({"ok": true})))
                } else {
                    let seq = match request.id {
                        Some(seq) => seq,
                        None => {
                            self.service()?
                                .store()
                                .latest()?
                                .context(tr("clipboard.item_missing"))?
                                .seq
                        }
                    };
                    let result = self.paste_item(seq, options)?;
                    Ok((result, json!({"ok": true, "id": seq})))
                }
            }
            "clipboard.quick_paste" => {
                let request: QuickPasteParams = parameters(params)?;
                ensure!(
                    (1..=9).contains(&request.index),
                    "{}",
                    tr("clipboard.invalid_parameters")
                );
                let mut query = if self.popup.ui_state() == UiSurfaceState::Visible {
                    self.query.clone()
                } else {
                    ClipboardQuery::default()
                };
                query.offset = u32::from(request.index - 1);
                query.limit = 1;
                let item = self
                    .service()?
                    .store()
                    .query(&query)?
                    .into_iter()
                    .next()
                    .context(tr("clipboard.item_missing"))?;
                let result = self.paste_item(
                    item.seq,
                    WriteOptions {
                        plain_text: ctx.config.clipboard.content.paste_plain,
                        files_as_paths: ctx.config.clipboard.content.paste_files_as_path,
                    },
                )?;
                Ok((result, json!({"ok": true, "id": item.seq})))
            }
            _ => bail!(tr("clipboard.invalid_action")),
        }
    }

    fn restore_paste_target(&mut self) -> Result<isize> {
        self.popup
            .restore_last_active()
            .map(|hwnd| hwnd.0 as isize)
            .context(tr("clipboard.invalid_target"))
    }

    fn paste_item(&mut self, seq: i64, options: WriteOptions) -> Result<Receiver<Result<()>>> {
        self.service()?
            .store()
            .get(seq)?
            .context(tr("clipboard.item_missing"))?;
        let target = self.restore_paste_target()?;
        self.service()?
            .paste_item(seq, options, Some(target), operation_wake(self.hwnd))
    }

    fn complete_operations(&mut self) -> Result<()> {
        let mut failure = None;
        for operation in std::mem::take(&mut self.operations) {
            let result = match operation.result.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => {
                    self.operations.push(operation);
                    continue;
                }
                Err(TryRecvError::Disconnected) => {
                    Err(anyhow::anyhow!(tr("clipboard.error.stopped")))
                }
            };
            if result.is_ok() {
                if operation.hide_on_success {
                    self.popup.hide();
                }
                if operation.sound_on_success
                    && let Err(error) = orbment_audio::osd::play_notification_sound()
                {
                    tracing::warn!(%error, "clipboard copy feedback failed");
                }
            }
            if let Some(request) = operation.request {
                request.reply(result.map(|()| operation.value));
            } else if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub fn take_note_requests(&mut self) -> Vec<(crate::vision::ClipboardPin, bool)> {
        std::mem::take(&mut self.note_requests)
    }

    pub fn take_pin_requests(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.pin_requests)
    }

    pub fn maintenance(&mut self, ctx: &CoreContext) -> Result<()> {
        let mut failure = self.complete_operations().err();
        if self.service.is_none() {
            return failure.map_or(Ok(()), Err);
        }
        // Consume the whole batch even if one action fails; later queued UI events remain actionable.
        for event in self.popup.take_events() {
            if let Err(error) = self.handle_event(event, ctx) {
                failure.get_or_insert(error);
            }
        }
        if let Err(error) = self.resume_ocr_requests() {
            failure.get_or_insert(error);
        }
        let changed = self.changed.swap(0, Ordering::AcqRel);
        if self.popup.ui_state() != UiSurfaceState::Visible
            || (changed != 0 && self.popup.history_changed(changed))
        {
            self.search = None;
        } else if let Some(search) = &self.search {
            for (generation, offset, result) in search.results.try_iter() {
                if generation != search.latest.load(Ordering::Acquire) {
                    continue;
                }
                match result {
                    Ok(SearchUpdate::Page {
                        offset,
                        rows,
                        total,
                    }) => match total {
                        Some(total) => self.popup.set_page(generation, total, offset, rows),
                        None => self.popup.set_first_page(generation, offset, rows),
                    },
                    Ok(SearchUpdate::Total(total)) => self.popup.set_total(generation, total),
                    Ok(SearchUpdate::Groups(groups)) => self.popup.set_groups(groups),
                    Err(error) => {
                        self.popup.query_failed(generation, offset);
                        failure.get_or_insert(error);
                    }
                }
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn handle_event(&mut self, event: ClipboardPopupEvent, ctx: &CoreContext) -> Result<()> {
        match event {
            ClipboardPopupEvent::Restored { generation, query } => {
                // Quick paste and favorite-only deletion policy use this query even on a cache hit.
                self.query = store_query(query)?;
                if let Some(search) = &self.search {
                    search.latest.store(generation, Ordering::Release);
                }
            }
            ClipboardPopupEvent::Query { generation, query } => {
                self.query = store_query(query)?;
                if self.search.is_none() {
                    self.search = Some(PopupSearch::start(self.service()?.store(), self.hwnd)?);
                }
                if let Some(search) = &self.search {
                    search.latest.store(generation, Ordering::Release);
                    search
                        .requests
                        .send((generation, self.query.clone()))
                        .map_err(|_| anyhow::anyhow!(tr("clipboard.error.stopped")))?;
                }
            }
            ClipboardPopupEvent::Action { id, action, .. }
                if matches!(action.as_str(), "desktopNote" | "appendNote") =>
            {
                let params = desktop_pin_params(&self.service()?.store(), &id)?;
                let content = if let Some(text) = params["text"].as_str() {
                    crate::vision::ClipboardPin::Text(text.to_owned())
                } else {
                    let path = params["image_path"]
                        .as_str()
                        .context(tr("clipboard.image_unavailable"))?;
                    crate::vision::ClipboardPin::Image(orbment_vision::CapturedImage::load(
                        std::path::Path::new(path),
                    )?)
                };
                self.note_requests.push((content, action == "appendNote"));
            }
            ClipboardPopupEvent::Action { id, action, .. } if action == "desktopPin" => {
                let params = desktop_pin_params(&self.service()?.store(), &id)?;
                self.pin_requests.push(params);
            }
            ClipboardPopupEvent::Action {
                id,
                action,
                value,
                confirmed,
            } => {
                self.popup_action(&id, &action, value.as_deref(), confirmed, ctx)?;
            }
            ClipboardPopupEvent::Paste {
                id,
                plain,
                as_path,
                target,
            } => {
                let seq = item_id(&id)?;
                ensure!(!target.is_invalid(), "{}", tr("clipboard.invalid_target"));
                // The popup restored this exact target before enqueueing its paste event.
                let result = self.service()?.paste_item(
                    seq,
                    WriteOptions {
                        plain_text: plain || ctx.config.clipboard.content.paste_plain,
                        files_as_paths: as_path || ctx.config.clipboard.content.paste_files_as_path,
                    },
                    Some(target.0 as isize),
                    operation_wake(self.hwnd),
                )?;
                self.operations.push(PendingOperation {
                    result,
                    request: None,
                    value: Value::Null,
                    hide_on_success: false,
                    sound_on_success: ctx.config.clipboard.feedback.copy_sound,
                });
            }
            ClipboardPopupEvent::Hidden => self.search = None,
            ClipboardPopupEvent::Reclaimed => {
                self.search = None;
                self.service()?.store().checkpoint()?;
            }
            ClipboardPopupEvent::DeviceLost => self.device_lost = true,
            ClipboardPopupEvent::Error(error) => {
                bail!("{}: {error}", tr("clipboard.operation_failed"));
            }
        }
        Ok(())
    }

    fn popup_action(
        &mut self,
        id: &str,
        action: &str,
        value: Option<&str>,
        confirmed: bool,
        ctx: &CoreContext,
    ) -> Result<()> {
        let store = self.service()?.store();
        match action {
            "createGroup" => {
                store.create_group(value.context(tr("clipboard.invalid_parameters"))?, "")?;
            }
            "renameGroup" | "toggleGroup" => {
                let mut group = store
                    .groups()?
                    .into_iter()
                    .find(|group| group.id == id)
                    .context(tr("clipboard.item_missing"))?;
                if action == "renameGroup" {
                    group.name = value
                        .context(tr("clipboard.invalid_parameters"))?
                        .to_owned();
                } else {
                    group.is_hidden = !group.is_hidden;
                }
                store.save_group(&group)?;
            }
            "deleteGroup" => {
                ensure!(confirmed, "{}", tr("clipboard.confirmation_required"));
                store.delete_group(id)?;
            }
            _ => {
                let seq = item_id(id)?;
                let item = store.get(seq)?.context(tr("clipboard.item_missing"))?;
                match action {
                    "copy" | "copyPlain" => {
                        let result = self.service()?.write_item(
                            seq,
                            WriteOptions {
                                plain_text: action == "copyPlain"
                                    || ctx.config.clipboard.content.copy_plain,
                                files_as_paths: action == "copyPlain" && item.kind == "files",
                            },
                            operation_wake(self.hwnd),
                        )?;
                        self.operations.push(PendingOperation {
                            result,
                            request: None,
                            value: Value::Null,
                            hide_on_success: ctx.config.clipboard.content.copy_then_hide_window,
                            sound_on_success: ctx.config.clipboard.feedback.copy_sound,
                        });
                    }
                    "star" => store.set_favorite(seq, !item.is_favorite)?,
                    "pinItem" => store.set_pinned(seq, !item.is_pinned)?,
                    "note" => {
                        store.set_note(seq, value.context(tr("clipboard.invalid_parameters"))?)?
                    }
                    "moveGroup" => store.set_group(seq, value.filter(|value| !value.is_empty()))?,
                    "addFavoriteGroup" => {
                        let group_id = value
                            .filter(|value| !value.trim().is_empty())
                            .context(tr("clipboard.invalid_parameters"))?;
                        store.add_favorite_group(seq, group_id)?;
                    }
                    "removeFavoriteGroup" => {
                        let group_id = value
                            .filter(|value| !value.trim().is_empty())
                            .context(tr("clipboard.invalid_parameters"))?;
                        store.remove_favorite_group(seq, group_id)?;
                    }
                    "delete" => {
                        store.delete(
                            &[seq],
                            DeleteOptions {
                                confirmed,
                                in_favorites_group: self.query.favorites_only,
                            },
                        )?;
                    }
                    "openLink" => {
                        let link = item.content.trim();
                        ensure!(
                            link.starts_with("https://") || link.starts_with("http://"),
                            "{}",
                            tr("clipboard.invalid_target")
                        );
                        open_uri(link)?;
                    }
                    "sendEmail" => {
                        let address = item.content.trim();
                        ensure!(
                            address.contains('@') && !address.contains(['\r', '\n', '?', '#']),
                            "{}",
                            tr("clipboard.invalid_target")
                        );
                        open_uri(&format!("mailto:{address}"))?;
                    }
                    "reveal" => {
                        let path = if let Some(path) = store.media_path(&item)? {
                            path
                        } else {
                            ensure!(item.kind == "files", "{}", tr("clipboard.invalid_target"));
                            serde_json::from_str::<Vec<PathBuf>>(&item.content)?
                                .into_iter()
                                .next()
                                .context(tr("clipboard.invalid_target"))?
                        };
                        std::process::Command::new("explorer.exe")
                            .arg(format!("/select,{}", path.display()))
                            .spawn()
                            .context(tr("clipboard.operation_failed"))?;
                    }
                    _ => bail!(tr("clipboard.invalid_action")),
                }
            }
        }
        match action {
            "copy" | "copyPlain" if !ctx.config.clipboard.content.update_on_reuse => {}
            _ => self.changed.store(u8::MAX, Ordering::Release),
        }
        Ok(())
    }
}

impl OrbmentModule for ClipboardModule {
    fn id(&self) -> &'static str {
        "clipboard"
    }

    fn service_state(&self) -> ServiceState {
        self.state
    }

    fn ui_state(&self) -> UiSurfaceState {
        self.popup.ui_state()
    }

    fn idle_timeout_seconds(&self, ctx: &CoreContext) -> u32 {
        ctx.config.clipboard.window.idle_destroy_seconds
    }

    fn start_service(&mut self, ctx: &CoreContext) -> Result<()> {
        self.apply_config(ctx)
    }

    fn open_ui(&mut self, _: ActivateTrigger, ctx: &CoreContext) -> Result<()> {
        ensure!(ctx.config.clipboard.enabled, "{}", tr("clipboard.disabled"));
        self.service()?;
        self.popup.show(&ctx.config.clipboard)?;
        self.maintenance(ctx)
    }

    fn close_ui(&mut self, _: &CoreContext) -> Result<()> {
        self.popup.hide();
        Ok(())
    }

    fn reclaim_idle_ui_and_cache(&mut self, ctx: &CoreContext) -> Result<()> {
        self.popup
            .reclaim(u64::from(self.idle_timeout_seconds(ctx)));
        Ok(())
    }

    fn stop_service(&mut self, _: &CoreContext) -> Result<()> {
        self.pin_requests.clear();
        self.note_requests.clear();
        self.popup.unload();
        self.popup.take_events();
        self.device_lost = false;
        self.search = None;
        self.reset_history();
        self.service.take();
        self.ocr_requests.take();
        self.pending_ocr_requests.clear();
        self.ocr_decision = None;
        self.ocr_prompt_pending = false;
        self.applied_config = None;
        self.changed.store(0, Ordering::Release);
        self.state = ServiceState::Disabled;
        self.complete_operations()
    }
}

impl Drop for ClipboardModule {
    fn drop(&mut self) {
        abort_history(&self.history);
    }
}

fn operation_wake(hwnd: usize) -> impl FnOnce() + Send + 'static {
    move || orbment_ui::wake(HWND(hwnd as *mut _))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyParams {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteParams {
    text: Option<String>,
    image_path: Option<PathBuf>,
    files: Option<Vec<PathBuf>>,
}

impl WriteParams {
    fn into_content(self) -> Result<Option<WriteContent>> {
        let count = usize::from(self.text.is_some())
            + usize::from(self.image_path.is_some())
            + usize::from(self.files.is_some());
        ensure!(count <= 1, "{}", tr("clipboard.invalid_parameters"));
        if let Some(text) = self.text {
            Ok(Some(WriteContent::Text(text)))
        } else if let Some(path) = self.image_path {
            ensure!(path.is_file(), "{}", tr("clipboard.invalid_target"));
            Ok(Some(WriteContent::Image(path)))
        } else if let Some(paths) = self.files {
            ensure!(
                !paths.is_empty() && paths.iter().all(|path| path.exists()),
                "{}",
                tr("clipboard.invalid_target")
            );
            Ok(Some(WriteContent::Files(paths)))
        } else {
            Ok(None)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasteParams {
    id: Option<i64>,
    text: Option<String>,
    image_path: Option<PathBuf>,
    files: Option<Vec<PathBuf>>,
    plain_text: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuickPasteParams {
    index: u8,
}

fn parameters<T: DeserializeOwned>(params: Value) -> Result<T> {
    serde_json::from_value(if params.is_null() { json!({}) } else { params })
        .context(tr("clipboard.invalid_parameters"))
}

// Local preview gesture only. Never take text or a media path from an IPC caller.
fn desktop_pin_params(store: &ClipboardStore, id: &str) -> Result<Value> {
    let item = store
        .get(item_id(id)?)?
        .context(tr("clipboard.item_missing"))?;
    ensure!(!item.is_sensitive, "{}", tr("clipboard.sensitive"));
    match item.kind.as_str() {
        "text" => Ok(json!({"text": item.content})),
        "image" => {
            let path = store
                .media_path(&item)?
                .context(tr("clipboard.image_unavailable"))?;
            Ok(json!({"image_path": path}))
        }
        _ => bail!(tr("clipboard.invalid_target")),
    }
}

fn item_id(id: &str) -> Result<i64> {
    id.parse().context(tr("clipboard.invalid_parameters"))
}

fn store_query(query: PopupQuery) -> Result<ClipboardQuery> {
    Ok(ClipboardQuery {
        text: query.text,
        kind: match query.category.as_str() {
            "all" | "favorite" => None,
            "text" | "image" | "files" => Some(query.category.clone()),
            _ => bail!(tr("clipboard.invalid_parameters")),
        },
        favorites_only: query.category == "favorite",
        group_id: query.group_id,
        offset: u32::try_from(query.offset)?,
        limit: u32::try_from(query.limit)?.clamp(1, 128),
    })
}

fn open_uri(uri: &str) -> Result<()> {
    ensure!(!uri.contains('\0'), "{}", tr("clipboard.invalid_target"));
    let uri: Vec<u16> = uri.encode_utf16().chain(Some(0)).collect();
    let mut execute = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpVerb: w!("open"),
        lpFile: PCWSTR(uri.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut execute) }.context(tr("clipboard.operation_failed"))
}

pub fn copy_image(hwnd: HWND, image: &orbment_vision::CapturedImage) -> Result<()> {
    use windows::Win32::{
        Foundation::{GlobalFree, HANDLE, HGLOBAL},
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW,
                SetClipboardData,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        },
    };
    image.validate()?;
    let width = i32::try_from(image.width)?;
    let height = i32::try_from(image.height)?;
    let png = image.png_bytes()?;
    let mut dib = vec![0_u8; 40];
    dib[0..4].copy_from_slice(&40_u32.to_le_bytes());
    dib[4..8].copy_from_slice(&width.to_le_bytes());
    dib[8..12].copy_from_slice(&(-height).to_le_bytes());
    dib[12..14].copy_from_slice(&1_u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32_u16.to_le_bytes());
    dib.extend_from_slice(&image.pixels);
    struct Memory(HGLOBAL);
    impl Drop for Memory {
        fn drop(&mut self) {
            unsafe {
                let _ = GlobalFree(Some(self.0));
            }
        }
    }
    fn allocate(bytes: &[u8]) -> Result<Memory> {
        unsafe {
            let memory = Memory(GlobalAlloc(GMEM_MOVEABLE, bytes.len())?);
            let destination = GlobalLock(memory.0);
            ensure!(
                !destination.is_null(),
                "{}",
                windows::core::Error::from_win32()
            );
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), destination.cast(), bytes.len());
            let _ = GlobalUnlock(memory.0);
            Ok(memory)
        }
    }
    let png = allocate(&png)?;
    let dib = allocate(&dib)?;
    let png_format = unsafe { RegisterClipboardFormatW(windows::core::w!("PNG")) };
    ensure!(png_format != 0, "{}", windows::core::Error::from_win32());
    struct Open;
    impl Drop for Open {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }
    unsafe {
        OpenClipboard(Some(hwnd))?;
        let _clipboard = Open;
        EmptyClipboard()?;
        SetClipboardData(png_format, Some(HANDLE(png.0.0)))?;
        std::mem::forget(png);
        SetClipboardData(8, Some(HANDLE(dib.0.0)))?;
        std::mem::forget(dib);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicBool, AtomicUsize},
        time::Duration,
    };

    fn pending_request(
        action: &str,
        params: Value,
    ) -> (PendingRequest, Arc<AtomicBool>, Receiver<Result<Value>>) {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::sync_channel(1);
        let request = PendingRequest::new(
            ActionRequest::new(action, params),
            Arc::clone(&cancelled),
            move |result| {
                let _ = tx.send(result);
            },
        );
        (request, cancelled, rx)
    }

    fn wait_idle(batch: &Mutex<HistoryBatch>) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while lock_history(batch).running {
            assert!(Instant::now() < deadline, "history worker did not exit");
            std::thread::yield_now();
        }
    }

    #[test]
    fn history_batch_merges_burst_onto_one_worker_and_exits_when_idle() -> Result<()> {
        let batch = Arc::new(Mutex::new(HistoryBatch::default()));
        let starts = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let release_rx = Arc::new(Mutex::new(release_rx));
        let seen_threads = Arc::new(Mutex::new(Vec::new()));

        let make_run =
            |starts: &Arc<AtomicUsize>,
             started_tx: &mpsc::SyncSender<()>,
             release_rx: &Arc<Mutex<Receiver<()>>>,
             seen_threads: &Arc<Mutex<Vec<std::thread::ThreadId>>>| {
                starts.fetch_add(1, Ordering::AcqRel);
                let started_tx = started_tx.clone();
                let release_rx = Arc::clone(release_rx);
                let seen_threads = Arc::clone(seen_threads);
                move |request: &ActionRequest| -> Result<Value> {
                    seen_threads
                        .lock()
                        .unwrap()
                        .push(std::thread::current().id());
                    if request.params["block"] == json!(true) {
                        let _ = started_tx.send(());
                        let _ = release_rx.lock().unwrap().recv();
                    }
                    if request.params["fail"] == json!(true) {
                        bail!("query failed");
                    }
                    Ok(request.params.clone())
                }
            };

        let (r1, _, rx1) =
            pending_request("clipboard.history_search", json!({"id": 1, "block": true}));
        let (r2, _, rx2) = pending_request("clipboard.history_get", json!({"id": 2, "fail": true}));
        let (r3, _, rx3) = pending_request("clipboard.history_get", json!({"id": 3}));

        enqueue_history(&batch, r1, || {
            make_run(&starts, &started_tx, &release_rx, &seen_threads)
        });
        started_rx.recv_timeout(Duration::from_secs(2))?;
        enqueue_history(&batch, r2, || {
            make_run(&starts, &started_tx, &release_rx, &seen_threads)
        });
        enqueue_history(&batch, r3, || {
            make_run(&starts, &started_tx, &release_rx, &seen_threads)
        });
        release_tx.send(())?;

        assert_eq!(rx1.recv_timeout(Duration::from_secs(2))??["id"], 1);
        assert!(rx2.recv_timeout(Duration::from_secs(2))?.is_err());
        assert_eq!(rx3.recv_timeout(Duration::from_secs(2))??["id"], 3);
        assert_eq!(starts.load(Ordering::Acquire), 1);
        {
            let threads = seen_threads.lock().unwrap();
            assert_eq!(threads.len(), 3);
            assert!(threads.iter().all(|id| *id == threads[0]));
        }

        wait_idle(&batch);
        let (r4, _, rx4) = pending_request("clipboard.history_get", json!({"id": 4}));
        enqueue_history(&batch, r4, || {
            make_run(&starts, &started_tx, &release_rx, &seen_threads)
        });
        assert_eq!(rx4.recv_timeout(Duration::from_secs(2))??["id"], 4);
        assert_eq!(starts.load(Ordering::Acquire), 2);
        wait_idle(&batch);
        Ok(())
    }

    #[test]
    fn history_batch_skips_cancelled_requests() -> Result<()> {
        let batch = Arc::new(Mutex::new(HistoryBatch::default()));
        let starts = Arc::new(AtomicUsize::new(0));
        let (r0, cancel0, rx0) = pending_request("clipboard.history_get", json!({"id": 0}));
        cancel0.store(true, Ordering::Release);
        enqueue_history(&batch, r0, || {
            starts.fetch_add(1, Ordering::AcqRel);
            |request: &ActionRequest| Ok(request.params.clone())
        });
        assert_eq!(starts.load(Ordering::Acquire), 0);
        assert!(matches!(rx0.try_recv(), Err(TryRecvError::Disconnected)));

        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let executed = Arc::new(Mutex::new(Vec::new()));
        let executed_worker = Arc::clone(&executed);

        let (r1, _, rx1) = pending_request("clipboard.history_get", json!({"id": 1}));
        let (r2, cancel2, rx2) = pending_request("clipboard.history_get", json!({"id": 2}));
        let (r3, _, rx3) = pending_request("clipboard.history_get", json!({"id": 3}));

        enqueue_history(&batch, r1, || {
            move |request: &ActionRequest| {
                let id = request.params["id"].as_i64().unwrap();
                executed_worker.lock().unwrap().push(id);
                if id == 1 {
                    let _ = started_tx.send(());
                    let _ = release_rx.recv();
                }
                Ok(request.params.clone())
            }
        });
        started_rx.recv_timeout(Duration::from_secs(2))?;
        enqueue_history(&batch, r2, || {
            |_: &ActionRequest| -> Result<Value> { unreachable!() }
        });
        enqueue_history(&batch, r3, || {
            |_: &ActionRequest| -> Result<Value> { unreachable!() }
        });
        cancel2.store(true, Ordering::Release);
        release_tx.send(())?;

        assert_eq!(rx1.recv_timeout(Duration::from_secs(2))??["id"], 1);
        assert_eq!(rx3.recv_timeout(Duration::from_secs(2))??["id"], 3);
        assert!(matches!(rx2.try_recv(), Err(TryRecvError::Disconnected)));
        assert_eq!(*executed.lock().unwrap(), vec![1, 3]);
        wait_idle(&batch);
        Ok(())
    }

    #[test]
    fn history_batch_abort_fails_queued_requests_and_isolates_new_batch() -> Result<()> {
        let old_batch = Arc::new(Mutex::new(HistoryBatch::default()));
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let executed = Arc::new(Mutex::new(Vec::new()));
        let executed_worker = Arc::clone(&executed);

        let (r1, _, rx1) = pending_request("clipboard.history_get", json!({"id": 1}));
        let (r2, _, rx2) = pending_request("clipboard.history_get", json!({"id": 2}));
        let (r3, cancel3, rx3) = pending_request("clipboard.history_get", json!({"id": 3}));

        enqueue_history(&old_batch, r1, || {
            move |request: &ActionRequest| {
                let id = request.params["id"].as_i64().unwrap();
                executed_worker.lock().unwrap().push(id);
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(request.params.clone())
            }
        });
        started_rx.recv_timeout(Duration::from_secs(2))?;
        enqueue_history(&old_batch, r2, || {
            |_: &ActionRequest| -> Result<Value> { unreachable!() }
        });
        enqueue_history(&old_batch, r3, || {
            |_: &ActionRequest| -> Result<Value> { unreachable!() }
        });
        cancel3.store(true, Ordering::Release);

        abort_history(&old_batch);
        assert!(rx2.recv_timeout(Duration::from_secs(2))?.is_err());
        assert!(matches!(rx3.try_recv(), Err(TryRecvError::Disconnected)));

        let new_batch = Arc::new(Mutex::new(HistoryBatch::default()));
        let (r4, _, rx4) = pending_request("clipboard.history_get", json!({"id": 4}));
        enqueue_history(&new_batch, r4, || {
            |request: &ActionRequest| Ok(request.params.clone())
        });
        assert_eq!(rx4.recv_timeout(Duration::from_secs(2))??["id"], 4);

        release_tx.send(())?;
        assert_eq!(rx1.recv_timeout(Duration::from_secs(2))??["id"], 1);
        assert_eq!(*executed.lock().unwrap(), vec![1]);
        wait_idle(&old_batch);
        wait_idle(&new_batch);
        Ok(())
    }

    #[test]
    fn history_batch_recovers_after_worker_panic() -> Result<()> {
        let batch = Arc::new(Mutex::new(HistoryBatch::default()));
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);

        let (r1, _, _rx1) = pending_request("clipboard.history_get", json!({"id": 1}));
        let (r2, _, rx2) = pending_request("clipboard.history_get", json!({"id": 2}));

        enqueue_history(&batch, r1, || {
            move |_: &ActionRequest| -> Result<Value> {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                panic!("boom");
            }
        });
        started_rx.recv_timeout(Duration::from_secs(2))?;
        enqueue_history(&batch, r2, || {
            |_: &ActionRequest| -> Result<Value> { unreachable!() }
        });
        release_tx.send(())?;

        assert!(rx2.recv_timeout(Duration::from_secs(2))?.is_err());
        let (r3, _, rx3) = pending_request("clipboard.history_get", json!({"id": 3}));
        enqueue_history(&batch, r3, || {
            |request: &ActionRequest| Ok(request.params.clone())
        });
        assert_eq!(rx3.recv_timeout(Duration::from_secs(2))??["id"], 3);
        wait_idle(&batch);
        Ok(())
    }

    #[test]
    fn popup_rows_fill_group_ids_and_clamp_page_limit() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "orbment-app-popup-groups-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        let result = (|| -> Result<()> {
            let store =
                ClipboardStore::open(&dir, &orbment_core::config::ClipboardConfig::default())?;
            let g1 = store.create_group("Work", "")?;
            let g2 = store.create_group("Refs", "")?;
            let seq = store.insert_text("popup multi-group row")?.unwrap();
            store.set_group(seq, Some(&g1.id))?;
            store.add_favorite_group(seq, &g2.id)?;

            let clamped = store_query(PopupQuery {
                text: String::new(),
                category: "all".into(),
                group_id: Some(g2.id.clone()),
                offset: 0,
                limit: 512,
            })?;
            assert_eq!(clamped.limit, 128);

            let rows = popup_rows(&store, &clamped)?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].id, seq.to_string());
            assert!(rows[0].is_favorite);
            assert_eq!(rows[0].group_ids, vec![g1.id, g2.id]);
            assert_eq!(
                desktop_pin_params(&store, &rows[0].id)?,
                json!({"text":"popup multi-group row"})
            );
            assert!(desktop_pin_params(&store, "not-an-id").is_err());
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(dir);
        result
    }
}
