use anyhow::{Context, Result, anyhow, bail, ensure};
use orbment_analyzer::{
    disk, file_search, file_unlock, mft_engine::MftEngine, process::ProcessIdentity,
};
use orbment_core::{
    config::{DiskAnalyzerConfig, FileSearchConfig},
    db,
    i18n::tr,
    ipc::PendingRequest,
    lifecycle::{ActivateTrigger, CoreContext, OrbmentModule, ServiceState, UiSurfaceState},
};
use orbment_ui::{FileToolsAction, FileToolsState, SharedFileToolsState, wake};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::HWND,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::{
            Shell::{
                COPYENGINE_E_USER_CANCELLED, FILEOPERATION_FLAGS, FOF_ALLOWUNDO,
                FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOFX_EARLYFAILURE,
                FOFX_RECYCLEONDELETE, FileOperation, IFileOperation, IFileOperationProgressSink,
                IFileOperationProgressSink_Impl, IShellItem, SEE_MASK_NOASYNC,
                SHCreateItemFromParsingName, SHELLEXECUTEINFOW, ShellExecuteExW,
                TSF_DELETE_RECYCLE_IF_POSSIBLE,
            },
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
    core::{BOOL, HRESULT, PCWSTR, Ref, implement, w},
};

#[derive(Default)]
struct Status {
    search_enabled: bool,
    disk_enabled: bool,
    search_open: bool,
    disk_open: bool,
    consumers: usize,
    effective_mode: String,
    loaded: bool,
    warnings: Vec<String>,
    error: Option<String>,
}

enum Work {
    Configure(FileSearchConfig, DiskAnalyzerConfig),
    Ui(FileToolsAction),
    Request(PendingRequest),
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiskQueueEvent {
    Filter,
    Scope,
    Supersede,
    Barrier,
}

#[derive(Default)]
struct QueueState {
    accepting: bool,
    queued: usize,
    idle: bool,
    search_events: usize,
    disk_events: VecDeque<DiskQueueEvent>,
}

fn supersedes_search(action: &FileToolsAction) -> bool {
    matches!(
        action,
        FileToolsAction::Search { .. }
            | FileToolsAction::SearchOpened
            | FileToolsAction::SearchClosed
    )
}

fn disk_queue_event(action: &FileToolsAction) -> Option<DiskQueueEvent> {
    match action {
        FileToolsAction::FilterDisk { .. } => Some(DiskQueueEvent::Filter),
        FileToolsAction::ScopeDisk { .. } => Some(DiskQueueEvent::Scope),
        FileToolsAction::Analyze { .. }
        | FileToolsAction::DiskOpened
        | FileToolsAction::DiskClosed => Some(DiskQueueEvent::Supersede),
        FileToolsAction::Duplicates => Some(DiskQueueEvent::Barrier),
        _ => None,
    }
}

fn normalized_disk_target(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\");
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    text.trim_end_matches('\\').to_lowercase()
}

fn same_disk_target(left: &Path, right: &Path) -> bool {
    normalized_disk_target(left) == normalized_disk_target(right)
}

pub fn is_request(action: &str) -> bool {
    matches!(
        action,
        "file_search.query"
            | "file_search.names"
            | "disk_analyzer.top_consumers"
            | "disk_analyzer.file_lock_query"
            | "disk_analyzer.file_unlock"
    )
}

pub struct FileTools {
    sender: Option<Sender<Work>>,
    thread: Option<JoinHandle<Result<()>>>,
    retiring: Vec<JoinHandle<Result<()>>>,
    queue: Arc<Mutex<QueueState>>,
    pub state: SharedFileToolsState,
    status: Arc<Mutex<Status>>,
    pending: Arc<AtomicUsize>,
    data_dir: PathBuf,
    search: FileSearchConfig,
    disk: DiskAnalyzerConfig,
    hwnd: usize,
}

impl FileTools {
    pub fn new(
        data_dir: PathBuf,
        search: FileSearchConfig,
        disk: DiskAnalyzerConfig,
        hwnd: HWND,
    ) -> Result<Self> {
        let status = Arc::new(Mutex::new(Status {
            search_enabled: search.enabled,
            disk_enabled: disk.enabled,
            effective_mode: if search.enabled && search.backend == "BuiltinMft" {
                search.residency_mode.clone()
            } else {
                "OnDemandOnly".into()
            },
            ..Status::default()
        }));
        let mut tools = Self {
            sender: None,
            thread: None,
            state: Arc::new(Mutex::new(FileToolsState::default())),
            retiring: Vec::new(),
            queue: Arc::new(Mutex::new(QueueState::default())),
            status,
            pending: Arc::new(AtomicUsize::new(0)),
            data_dir,
            search,
            disk,
            hwnd: hwnd.0 as usize,
        };
        if tools.resident() {
            tools.start()?;
        }
        Ok(tools)
    }

    fn resident(&self) -> bool {
        self.search.enabled
            && self.search.backend == "BuiltinMft"
            && self.search.residency_mode == "Resident"
    }

    fn start(&mut self) -> Result<()> {
        if self.sender.is_some() {
            return Ok(());
        }
        let (sender, receiver) = mpsc::channel();
        self.queue = Arc::new(Mutex::new(QueueState {
            accepting: true,
            ..QueueState::default()
        }));
        let data_dir = self.data_dir.clone();
        let mut worker = Worker {
            engine: MftEngine::new(data_dir.join("mft.snapshot"), self.search.clone()),
            search: self.search.clone(),
            disk: self.disk.clone(),
            state: self.state.clone(),
            status: self.status.clone(),
            pending: self.pending.clone(),
            queue: self.queue.clone(),
            hwnd: self.hwnd,
            search_open: false,
            disk_open: false,
            search_ref: false,
            disk_ref: false,
            analysis: None,
            lock_path: None,
            analysis_revision: None,
            analysis_config_dirty: false,
            search_cache: SearchCache::default(),
            scope_cache: DiskScopeCache::default(),
            volume_index: ActiveVolumeIndex::default(),
            list_drives: disk::list_fixed_drives,
        };
        self.thread = Some(
            std::thread::Builder::new()
                .name("orbment-file-tools".into())
                .spawn(move || {
                    let result =
                        match unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok() {
                            Ok(()) => {
                                let _apartment = ComApartment;
                                worker.run(&receiver, &data_dir)
                            }
                            Err(error) => Err(error.into()),
                        };
                    if let Err(error) = &result {
                        let accepting = {
                            let mut queue = worker.queue.lock().unwrap();
                            let accepting = queue.accepting;
                            queue.accepting = false;
                            accepting
                        };
                        for work in receiver.try_iter() {
                            match work {
                                Work::Request(request) => request.reply(Err(anyhow!("{error:#}"))),
                                Work::Ui(_) => {
                                    worker.pending.fetch_sub(1, Ordering::AcqRel);
                                }
                                Work::Configure(_, _) | Work::Shutdown => {}
                            }
                        }
                        {
                            let mut queue = worker.queue.lock().unwrap();
                            queue.queued = 0;
                            queue.search_events = 0;
                            queue.disk_events.clear();
                        }
                        if accepting {
                            worker.publish_status(Some(format!("{error:#}")));
                            worker.finish(Err(anyhow!("{error:#}")));
                        }
                    }
                    worker.wake();
                    result
                })?,
        );
        self.sender = Some(sender);
        Ok(())
    }

    pub fn modules(&self) -> [FileToolsModule; 2] {
        ["file_search", "disk_analyzer"].map(|id| FileToolsModule {
            id,
            status: self.status.clone(),
        })
    }

    pub fn configure(&mut self, search: FileSearchConfig, disk: DiskAnalyzerConfig) -> Result<()> {
        self.search = search;
        self.disk = disk;
        {
            let mut status = self.status.lock().unwrap();
            status.search_enabled = self.search.enabled;
            status.disk_enabled = self.disk.enabled;
        }
        if self.resident() {
            self.start()?;
        }
        if self.sender.is_some() {
            self.send(Work::Configure(self.search.clone(), self.disk.clone()))
                .map_err(|_| anyhow!(tr("file_tools.error.worker_stopped")))?;
        }
        Ok(())
    }

    pub fn action(&mut self, action: FileToolsAction) -> Result<()> {
        if self.sender.is_none()
            && matches!(
                action,
                FileToolsAction::DiskClosed | FileToolsAction::SearchClosed
            )
        {
            return Ok(());
        }
        self.enqueue(Work::Ui(action))
    }

    fn send(&self, work: Work) -> std::result::Result<(), Box<Work>> {
        let mut queue = self.queue.lock().unwrap();
        if !queue.accepting {
            return Err(Box::new(work));
        }
        let search_event = matches!(&work, Work::Ui(action) if supersedes_search(action));
        let disk_event = match &work {
            Work::Ui(action) => disk_queue_event(action),
            _ => None,
        };
        self.sender
            .as_ref()
            .unwrap()
            .send(work)
            .map_err(|error| Box::new(error.0))?;
        queue.search_events += usize::from(search_event);
        if let Some(event) = disk_event {
            queue.disk_events.push_back(event);
        }
        queue.queued += 1;
        queue.idle = false;
        Ok(())
    }

    fn enqueue(&mut self, work: Work) -> Result<()> {
        self.start()?;
        self.pending.fetch_add(1, Ordering::AcqRel);
        {
            let mut state = self.state.lock().unwrap();
            state.busy = true;
            if matches!(
                &work,
                Work::Ui(FileToolsAction::Search { .. } | FileToolsAction::SearchOpened)
            ) {
                state.search_query = None;
            }
            if !matches!(
                &work,
                Work::Ui(
                    FileToolsAction::SearchOpened
                        | FileToolsAction::SearchClosed
                        | FileToolsAction::DiskOpened
                        | FileToolsAction::DiskClosed
                )
            ) {
                state.error = None;
            }
            state.revision = state.revision.wrapping_add(1);
        }
        if self.send(work).is_err() {
            self.pending.fetch_sub(1, Ordering::AcqRel);
            let mut state = self.state.lock().unwrap();
            state.busy = self.pending.load(Ordering::Acquire) != 0;
            state.error = Some(tr("file_tools.error.worker_stopped"));
            state.revision = state.revision.wrapping_add(1);
            bail!(tr("file_tools.error.worker_stopped"));
        }
        Ok(())
    }

    pub fn request(&mut self, request: PendingRequest) {
        if let Err(error) = self.start() {
            request.reply(Err(error));
            return;
        }
        if let Err(error) = self.send(Work::Request(request))
            && let Work::Request(request) = *error
        {
            request.reply(Err(anyhow!(tr("file_tools.error.worker_stopped"))));
        }
    }

    pub fn diagnostics(&self) -> Value {
        let status = self.status.lock().unwrap();
        json!({"consumers": status.consumers, "effective_mode": status.effective_mode,
            "worker_started": self.thread.is_some(),
            "loaded": status.loaded, "warnings": status.warnings, "error": status.error})
    }

    pub fn maintenance(&mut self) -> Result<()> {
        let stop = {
            let mut queue = self.queue.lock().unwrap();
            if self.sender.is_some() && queue.queued == 0 && queue.idle {
                // Only the sender owner retires an idle generation, after all kinds of work.
                queue.accepting = false;
                true
            } else {
                false
            }
        };
        if stop {
            if let Some(sender) = self.sender.take() {
                let _ = sender.send(Work::Shutdown);
            }
            if let Some(thread) = self.thread.take() {
                self.retiring.push(thread);
            }
        } else if self.thread.as_ref().is_some_and(JoinHandle::is_finished) {
            self.sender.take();
            self.retiring.push(self.thread.take().unwrap());
        }
        let mut result = Ok(());
        let mut index = 0;
        while index < self.retiring.len() {
            if self.retiring[index].is_finished() {
                let joined = self
                    .retiring
                    .swap_remove(index)
                    .join()
                    .map_err(|_| anyhow!(tr("file_tools.error.worker_stopped")))
                    .and_then(|result| result);
                if let Err(error) = joined {
                    result = Err(error);
                }
            } else {
                index += 1;
            }
        }
        result
    }

    pub fn shutdown(&mut self) -> Result<()> {
        if let Some(sender) = self.sender.take() {
            self.queue.lock().unwrap().accepting = false;
            let _ = sender.send(Work::Shutdown);
        }
        if let Some(thread) = self.thread.take() {
            self.retiring.push(thread);
        }
        let mut result = Ok(());
        for thread in self.retiring.drain(..) {
            if let Err(error) = thread
                .join()
                .map_err(|_| anyhow!(tr("file_tools.error.worker_stopped")))
                .and_then(|result| result)
            {
                result = Err(error);
            }
        }
        result
    }
}

impl Drop for FileTools {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown() {
            tracing::warn!("file tools shutdown: {error:#}");
        }
    }
}

pub struct FileToolsModule {
    id: &'static str,
    status: Arc<Mutex<Status>>,
}

impl OrbmentModule for FileToolsModule {
    fn id(&self) -> &'static str {
        self.id
    }
    fn service_state(&self) -> ServiceState {
        let status = self.status.lock().unwrap();
        let enabled = if self.id == "file_search" {
            status.search_enabled
        } else {
            status.disk_enabled
        };
        if !enabled {
            ServiceState::Disabled
        } else if status.error.is_some() {
            ServiceState::Unavailable {
                reason: "file_tools.error.unavailable",
            }
        } else {
            ServiceState::Running
        }
    }
    fn ui_state(&self) -> UiSurfaceState {
        let status = self.status.lock().unwrap();
        if if self.id == "file_search" {
            status.search_open
        } else {
            status.disk_open
        } {
            UiSurfaceState::Visible
        } else {
            UiSurfaceState::Unloaded
        }
    }
    fn start_service(&mut self, _: &CoreContext) -> Result<()> {
        Ok(())
    }
    fn open_ui(&mut self, _: ActivateTrigger, _: &CoreContext) -> Result<()> {
        Ok(())
    }
    fn close_ui(&mut self, _: &CoreContext) -> Result<()> {
        Ok(())
    }
    fn reclaim_idle_ui_and_cache(&mut self, _: &CoreContext) -> Result<()> {
        Ok(())
    }
    fn stop_service(&mut self, _: &CoreContext) -> Result<()> {
        // The shared worker is stopped once by App after all module UIs close.
        Ok(())
    }
}

const MAX_SEARCH_CACHE_ENTRIES: usize = 4;
const MAX_DISK_SCOPE_CACHE_ENTRIES: usize = 8;

#[derive(Clone, PartialEq, Eq)]
struct DiskScopeCacheKey {
    engine_revision: u64,
    root_target: String,
    scope_target: String,
    filter: String,
    show_allocated_size: bool,
    max_top_files: u32,
}

struct DiskScopeCacheEntry {
    key: DiskScopeCacheKey,
    summary: disk::DiskScopeSummary,
}

#[derive(Default)]
struct DiskScopeCache {
    entries: Vec<DiskScopeCacheEntry>,
}

impl DiskScopeCache {
    fn clear(&mut self) {
        self.entries.clear();
    }

    fn get(&self, key: &DiskScopeCacheKey) -> Option<disk::DiskScopeSummary> {
        self.entries
            .iter()
            .find(|entry| entry.key == *key)
            .map(|entry| entry.summary.clone())
    }

    fn insert(&mut self, key: DiskScopeCacheKey, summary: disk::DiskScopeSummary) {
        self.entries
            .retain(|entry| entry.key.engine_revision == key.engine_revision && entry.key != key);
        if self.entries.len() >= MAX_DISK_SCOPE_CACHE_ENTRIES {
            self.entries.remove(0);
        }
        self.entries.push(DiskScopeCacheEntry { key, summary });
    }
}

struct ActiveVolumeEntry {
    engine_revision: u64,
    root_target: String,
    index: disk::VolumeIndex,
}

#[derive(Default)]
struct ActiveVolumeIndex {
    entry: Option<ActiveVolumeEntry>,
}

impl ActiveVolumeIndex {
    fn clear(&mut self) {
        self.entry = None;
    }

    fn invalidate_if_stale(&mut self, engine_revision: u64) {
        if self
            .entry
            .as_ref()
            .is_some_and(|entry| entry.engine_revision != engine_revision)
        {
            self.entry = None;
        }
    }

    fn get_valid(
        &mut self,
        engine_revision: u64,
        root_target: &str,
        tree: &orbment_analyzer::mft_engine::MftTree,
    ) -> Option<&disk::VolumeIndex> {
        let valid = self.entry.as_ref().is_some_and(|entry| {
            entry.engine_revision == engine_revision
                && entry.root_target == root_target
                && entry.index.matches_tree(tree)
        });
        if !valid {
            self.entry = None;
        }
        self.entry.as_ref().map(|entry| &entry.index)
    }

    fn replace(&mut self, engine_revision: u64, root_target: String, index: disk::VolumeIndex) {
        self.entry = Some(ActiveVolumeEntry {
            engine_revision,
            root_target,
            index,
        });
    }
}

struct SearchCacheKey {
    revision: u64,
    query: String,
    limit: usize,
    included_drives: Vec<String>,
    exclude_paths: Vec<String>,
    history: HashMap<String, u64>,
}

struct SearchCacheEntry {
    key: SearchCacheKey,
    results: Vec<file_search::SearchResult>,
}

#[derive(Default)]
struct SearchCache {
    entries: Vec<SearchCacheEntry>,
}

impl SearchCache {
    fn clear(&mut self) {
        self.entries.clear();
    }

    fn get(
        &self,
        revision: u64,
        query: &str,
        limit: usize,
        config: &FileSearchConfig,
        history: &HashMap<String, u64>,
    ) -> Option<Vec<file_search::SearchResult>> {
        self.entries
            .iter()
            .find(|entry| {
                entry.key.revision == revision
                    && entry.key.limit == limit
                    && entry.key.query == query
                    && entry.key.included_drives == config.included_drives
                    && entry.key.exclude_paths == config.exclude_paths
                    && entry.key.history == *history
            })
            .map(|entry| entry.results.clone())
    }

    fn insert(&mut self, key: SearchCacheKey, results: Vec<file_search::SearchResult>) {
        self.entries.retain(|entry| {
            entry.key.revision == key.revision
                && !(entry.key.limit == key.limit
                    && entry.key.query == key.query
                    && entry.key.included_drives == key.included_drives
                    && entry.key.exclude_paths == key.exclude_paths
                    && entry.key.history == key.history)
        });
        if self.entries.len() >= MAX_SEARCH_CACHE_ENTRIES {
            self.entries.remove(0);
        }
        self.entries.push(SearchCacheEntry { key, results });
    }
}

struct Worker {
    engine: MftEngine,
    search: FileSearchConfig,
    disk: DiskAnalyzerConfig,
    state: SharedFileToolsState,
    status: Arc<Mutex<Status>>,
    pending: Arc<AtomicUsize>,
    queue: Arc<Mutex<QueueState>>,
    hwnd: usize,
    search_open: bool,
    disk_open: bool,
    search_ref: bool,
    disk_ref: bool,
    analysis: Option<(PathBuf, String)>,
    analysis_revision: Option<u64>,
    analysis_config_dirty: bool,
    lock_path: Option<PathBuf>,
    search_cache: SearchCache,
    scope_cache: DiskScopeCache,
    volume_index: ActiveVolumeIndex,
    list_drives: fn() -> Vec<disk::LocalDrive>,
}

impl Worker {
    fn wake(&self) {
        wake(HWND(self.hwnd as *mut std::ffi::c_void));
    }

    fn publish_status(&self, error: Option<String>) {
        let mut status = self.status.lock().unwrap();
        status.search_enabled = self.search.enabled;
        status.disk_enabled = self.disk.enabled;
        status.search_open = self.search_open;
        status.disk_open = self.disk_open;
        status.consumers = self.engine.consumers();
        status.effective_mode = self.engine.effective_mode().into();
        status.loaded = self.engine.tree().is_some();
        status.warnings = self.engine.warnings().to_vec();
        status.error = error;
    }

    fn finish(&self, result: Result<()>) {
        // UI commands own one pending count; periodic refresh and IPC do not.
        let mut state = self.state.lock().unwrap();
        let busy = self.pending.load(Ordering::Acquire) != 0;
        if let Err(error) = result {
            let message = format!("{}: {error:#}", tr("file_tools.error.operation_failed"));
            if state.busy == busy && state.error.as_ref() == Some(&message) {
                return;
            }
            state.error = Some(message);
        }
        state.busy = busy;
        state.revision = state.revision.wrapping_add(1);
        drop(state);
        self.wake();
    }

    fn run(&mut self, receiver: &Receiver<Work>, data_dir: &Path) -> Result<()> {
        let database = db::open(data_dir)?;
        let mut last_tick = Instant::now() - Duration::from_secs(1);
        let mut last_refresh = Instant::now();
        loop {
            if self
                .engine
                .next_tick_in()
                .is_some_and(|delay| delay.is_zero())
                && last_tick.elapsed() >= Duration::from_secs(1)
            {
                let result = self.engine.tick().map_err(anyhow::Error::msg);
                if self.engine.tree().is_none() {
                    self.search_cache.clear();
                    self.scope_cache.clear();
                    self.volume_index.clear();
                } else {
                    self.volume_index
                        .invalidate_if_stale(self.engine.revision());
                }
                self.publish_status(result.as_ref().err().map(|error| format!("{error:#}")));
                if let Err(error) = result {
                    self.finish(Err(error));
                }
                last_tick = Instant::now();
                if last_refresh.elapsed() >= Duration::from_secs(2)
                    && let Some(result) = self.refresh_analysis()
                {
                    self.finish(result);
                    last_refresh = Instant::now();
                }
            }
            let timeout = self
                .engine
                .next_tick_in()
                .map(|delay| delay.max(Duration::from_secs(1).saturating_sub(last_tick.elapsed())));
            {
                let mut queue = self.queue.lock().unwrap();
                queue.idle = timeout.is_none() && !self.search_open && !self.disk_open;
                if queue.idle {
                    self.wake();
                }
            }
            let received = match timeout {
                Some(timeout) => receiver.recv_timeout(timeout),
                None => receiver
                    .recv()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            };
            let work = match received {
                Ok(work) => work,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            match work {
                Work::Shutdown => break,
                Work::Configure(search, disk) => {
                    // Presentation-only settings are consumed by the UI without rebuilding the report.
                    self.analysis_config_dirty |= self.disk.enabled != disk.enabled
                        || self.disk.show_allocated_size != disk.show_allocated_size
                        || self.disk.show_free_space != disk.show_free_space
                        || self.disk.max_top_files != disk.max_top_files;
                    self.search = search;
                    self.disk = disk;
                    self.search_open &= self.search.enabled;
                    self.disk_open &= self.disk.enabled;
                    self.search_cache.clear();
                    self.engine.configure(self.search.clone());
                    let result = self.sync_refs();
                    if !self.disk_open || !self.disk.enabled || self.engine.tree().is_none() {
                        self.scope_cache.clear();
                        self.volume_index.clear();
                    } else {
                        self.volume_index
                            .invalidate_if_stale(self.engine.revision());
                    }
                    self.publish_status(result.as_ref().err().map(|error| format!("{error:#}")));
                    self.finish(result);
                }
                Work::Request(request) => {
                    if !request.is_cancelled() {
                        let result = self.execute(
                            &database,
                            &request.request.action,
                            request.request.params.clone(),
                        );
                        request.reply(result);
                    }
                    self.publish_status(None);
                }
                Work::Ui(action) => self.process_ui(&database, action),
            }
            {
                let mut queue = self.queue.lock().unwrap();
                queue.queued -= 1;
                queue.idle =
                    self.engine.next_tick_in().is_none() && !self.search_open && !self.disk_open;
                if queue.idle {
                    self.wake();
                }
            }
        }
        self.search_cache.clear();
        self.scope_cache.clear();
        self.volume_index.clear();
        if self.search_ref {
            self.engine.release().map_err(anyhow::Error::msg)?;
        }
        if self.disk_ref {
            self.engine.release().map_err(anyhow::Error::msg)?;
        }
        self.engine.shutdown().map_err(anyhow::Error::msg)?;
        db::checkpoint(&database)?;
        Ok(())
    }

    fn process_ui(&mut self, database: &rusqlite::Connection, action: FileToolsAction) {
        let search_event = supersedes_search(&action);
        let disk_event = disk_queue_event(&action);
        if search_event || disk_event.is_some() {
            let mut queue = self.queue.lock().unwrap();
            if search_event {
                queue.search_events -= 1;
            }
            if disk_event.is_some() {
                let popped = queue.disk_events.pop_front();
                debug_assert_eq!(popped, disk_event);
            }
        }
        let result = self.ui(database, action);
        self.pending.fetch_sub(1, Ordering::AcqRel);
        self.publish_status(None);
        self.finish(result);
    }

    fn refresh_analysis(&mut self) -> Option<Result<()>> {
        if !self.disk_open
            || !self.disk.enabled
            || !self.analysis_config_dirty
            || self.disk_filter_superseded()
        {
            return None;
        }
        let (target, filter) = self.analysis.clone()?;
        Some(self.analyze(&target, &filter, false))
    }

    fn sync_refs(&mut self) -> Result<()> {
        let search = self.search_open && self.search.enabled && self.search.backend == "BuiltinMft";
        let disk = self.disk_open && self.disk.enabled;
        for (wanted, held) in [(search, &mut self.search_ref), (disk, &mut self.disk_ref)] {
            if wanted && !*held {
                self.engine.acquire().map_err(anyhow::Error::msg)?;
                *held = true;
            } else if !wanted && *held {
                self.engine.release().map_err(anyhow::Error::msg)?;
                *held = false;
            }
        }
        if search {
            self.engine.ensure_search().map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }

    fn with_tree<T>(
        &mut self,
        target: Option<&Path>,
        refresh: bool,
        operation: impl FnOnce(&orbment_analyzer::mft_engine::MftTree) -> Result<T>,
    ) -> Result<T> {
        self.engine.acquire().map_err(anyhow::Error::msg)?;
        let result = (|| {
            if let Some(target) = target {
                if refresh {
                    self.engine.refresh_target(target)
                } else {
                    self.engine.ensure_target(target)
                }
                .map_err(anyhow::Error::msg)?;
            } else {
                self.engine.ensure_search().map_err(anyhow::Error::msg)?;
            }
            operation(
                self.engine
                    .tree()
                    .context(tr("file_tools.error.unavailable"))?,
            )
        })();
        let release = self.engine.release().map_err(anyhow::Error::msg);
        match result {
            Ok(value) => {
                release?;
                Ok(value)
            }
            Err(error) => Err(error),
        }
    }

    fn has_pending_search_events(&self) -> bool {
        self.queue.lock().unwrap().search_events != 0
    }

    fn disk_filter_superseded(&self) -> bool {
        matches!(
            self.queue.lock().unwrap().disk_events.front(),
            Some(DiskQueueEvent::Filter | DiskQueueEvent::Supersede)
        )
    }

    fn disk_scope_superseded(&self) -> bool {
        matches!(
            self.queue.lock().unwrap().disk_events.front(),
            Some(DiskQueueEvent::Scope | DiskQueueEvent::Filter | DiskQueueEvent::Supersede)
        )
    }

    fn refresh_drives(&self) {
        let drives = (self.list_drives)();
        self.state.lock().unwrap().disk_drives = Some(drives);
    }

    fn search_builtin_cached(
        &mut self,
        database: &rusqlite::Connection,
        query: &str,
        limit: usize,
        cancellable: bool,
    ) -> Result<Option<Vec<file_search::SearchResult>>> {
        let mut statement =
            database.prepare("SELECT full_path, run_count FROM file_run_history")?;
        let history = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        let config = self.search.clone();
        let queue = self.queue.clone();
        self.engine.acquire().map_err(anyhow::Error::msg)?;
        let result = (|| {
            self.engine.ensure_search().map_err(anyhow::Error::msg)?;
            let revision = self.engine.revision();
            if cancellable && queue.lock().unwrap().search_events != 0 {
                return Ok(None);
            }
            if let Some(cached) = self
                .search_cache
                .get(revision, query, limit, &config, &history)
            {
                return Ok(Some(cached));
            }
            let tree = self
                .engine
                .tree()
                .context(tr("file_tools.error.unavailable"))?;
            let rows = if cancellable {
                query_ui_builtin(tree, &config, query, limit, &history, &queue)
                    .map_err(anyhow::Error::msg)?
            } else {
                Some(
                    file_search::query_builtin(tree, &config, query, limit, &history)
                        .map_err(anyhow::Error::msg)?,
                )
            };
            if let Some(results) = &rows {
                self.search_cache.insert(
                    SearchCacheKey {
                        revision,
                        query: query.to_owned(),
                        limit,
                        included_drives: config.included_drives.clone(),
                        exclude_paths: config.exclude_paths.clone(),
                        history,
                    },
                    results.clone(),
                );
            }
            Ok(rows)
        })();
        let release = self.engine.release().map_err(anyhow::Error::msg);
        match result {
            Ok(value) => {
                release?;
                Ok(value)
            }
            Err(error) => Err(error),
        }
    }

    fn search(
        &mut self,
        database: &rusqlite::Connection,
        query: &str,
        limit: usize,
    ) -> Result<Vec<file_search::SearchResult>> {
        ensure!(self.search.enabled, "{}", tr("file_tools.error.disabled"));
        if self.search.backend == "EverythingBridge" {
            return file_search::query_everything(&self.search, query, limit)
                .map_err(anyhow::Error::msg);
        }
        Ok(self
            .search_builtin_cached(database, query, limit, false)?
            .unwrap_or_default())
    }

    fn build_disk_report(
        &mut self,
        target: &Path,
        filter: &str,
        refresh: bool,
    ) -> Result<disk::DiskReport> {
        ensure!(self.disk.enabled, "{}", tr("file_tools.error.disabled"));
        let config = self.disk.clone();
        self.engine.acquire().map_err(anyhow::Error::msg)?;
        let result = (|| {
            if refresh {
                self.engine.refresh_target(target)
            } else {
                self.engine.ensure_target(target)
            }
            .map_err(anyhow::Error::msg)?;
            let revision = self.engine.revision();
            let root_key = normalized_disk_target(target);
            let tree = self
                .engine
                .tree()
                .context(tr("file_tools.error.unavailable"))?;
            let reusable = self.volume_index.get_valid(revision, &root_key, tree);
            let (report, built_index) =
                disk::analyze_with_index(tree, target, &config, filter, reusable)
                    .map_err(anyhow::Error::msg)?;
            if let Some(index) = built_index {
                self.volume_index.replace(revision, root_key, index);
            }
            Ok(report)
        })();
        let release = self.engine.release().map_err(anyhow::Error::msg);
        if self.engine.tree().is_none() {
            self.volume_index.clear();
        } else {
            self.volume_index
                .invalidate_if_stale(self.engine.revision());
        }
        match result {
            Ok(value) => {
                release?;
                Ok(value)
            }
            Err(error) => Err(error),
        }
    }

    fn commit_disk_report(&mut self, report: disk::DiskReport, filter: &str, clear_error: bool) {
        self.analysis_revision = Some(self.engine.revision());
        self.analysis_config_dirty = false;
        let report = report.into();
        let mut state = self.state.lock().unwrap();
        let old = state.disk.replace(report);
        let old_scope = state.disk_scope.take();
        state.disk_filter = filter.to_owned();
        state.disk_show_allocated = Some(self.disk.show_allocated_size);
        state.disk_max_top_files = Some(self.disk.max_top_files);
        state.disk_scope_revision = 0;
        state.disk_revision = state.disk_revision.wrapping_add(1);
        if clear_error {
            state.error = None;
        }
        // The previous tree may own millions of strings. Drop it outside the UI lock.
        drop(state);
        drop(old);
        drop(old_scope);
    }

    fn analyze(&mut self, target: &Path, filter: &str, refresh: bool) -> Result<()> {
        let report = self.build_disk_report(target, filter, refresh)?;
        self.commit_disk_report(report, filter, false);
        Ok(())
    }

    fn publish_ui_disk_filter(
        &mut self,
        target: PathBuf,
        filter: String,
        report: Result<disk::DiskReport>,
    ) -> Result<()> {
        if self.disk_filter_superseded() {
            return Ok(());
        }
        let report = report?;
        self.commit_disk_report(report, &filter, true);
        self.analysis = Some((target, filter));
        Ok(())
    }

    fn filter_disk_ui(&mut self, target: String, filter: String) -> Result<()> {
        if self.disk_filter_superseded() {
            return Ok(());
        }
        let target = checked_path(&target)?;
        if let Some((active_target, _)) = &self.analysis
            && !same_disk_target(active_target, &target)
        {
            return Ok(());
        }
        let report = self.build_disk_report(&target, &filter, false);
        self.publish_ui_disk_filter(target, filter, report)
    }

    fn build_disk_scope_cached(
        &mut self,
        target: &Path,
        scope: &Path,
        filter: &str,
    ) -> Result<Option<disk::DiskScopeSummary>> {
        ensure!(self.disk.enabled, "{}", tr("file_tools.error.disabled"));
        let config = self.disk.clone();
        self.engine.acquire().map_err(anyhow::Error::msg)?;
        let result = (|| {
            self.engine
                .ensure_target(target)
                .map_err(anyhow::Error::msg)?;
            if self.disk_scope_superseded() {
                return Ok(None);
            }
            let revision = self.engine.revision();
            let key = DiskScopeCacheKey {
                engine_revision: revision,
                root_target: normalized_disk_target(target),
                scope_target: normalized_disk_target(scope),
                filter: filter.to_owned(),
                show_allocated_size: config.show_allocated_size,
                max_top_files: config.max_top_files,
            };
            if let Some(cached) = self.scope_cache.get(&key) {
                return Ok(Some(cached));
            }
            let tree = self
                .engine
                .tree()
                .context(tr("file_tools.error.unavailable"))?;
            let reusable = self
                .volume_index
                .get_valid(revision, &key.root_target, tree);
            let (summary, built_index) =
                disk::analyze_scope_with_index(tree, target, scope, &config, filter, reusable)
                    .map_err(anyhow::Error::msg)?;
            if let Some(index) = built_index {
                self.volume_index
                    .replace(revision, key.root_target.clone(), index);
            }
            self.scope_cache.insert(key, summary.clone());
            Ok(Some(summary))
        })();
        let release = self.engine.release().map_err(anyhow::Error::msg);
        if self.engine.tree().is_none() {
            self.volume_index.clear();
        } else {
            self.volume_index
                .invalidate_if_stale(self.engine.revision());
        }
        match result {
            Ok(value) => {
                release?;
                Ok(value)
            }
            Err(error) => Err(error),
        }
    }

    fn publish_ui_disk_scope(
        &mut self,
        target: &Path,
        filter: String,
        revision: u64,
        summary: Result<Option<disk::DiskScopeSummary>>,
    ) -> Result<()> {
        if self.disk_scope_superseded() {
            return Ok(());
        }
        let Some((active_target, active_filter)) = &self.analysis else {
            return Ok(());
        };
        if !same_disk_target(active_target, target) || active_filter != &filter {
            return Ok(());
        }
        let Some(summary) = summary? else {
            return Ok(());
        };
        let mut state = self.state.lock().unwrap();
        if state.disk_revision != revision {
            return Ok(());
        }
        let old_scope = state.disk_scope.replace(summary);
        state.disk_scope_revision = revision;
        state.disk_scope_filter = filter;
        state.disk_scope_show_allocated = self.disk.show_allocated_size;
        state.disk_scope_max_top_files = self.disk.max_top_files;
        state.error = None;
        drop(state);
        drop(old_scope);
        Ok(())
    }

    fn scope_disk_ui(
        &mut self,
        target: String,
        scope: String,
        filter: String,
        revision: u64,
    ) -> Result<()> {
        if self.disk_scope_superseded() {
            return Ok(());
        }
        let target = checked_path(&target)?;
        let scope = checked_path(&scope)?;
        let Some((active_target, active_filter)) = &self.analysis else {
            return Ok(());
        };
        if !same_disk_target(active_target, &target) || active_filter != &filter {
            return Ok(());
        }
        if self.state.lock().unwrap().disk_revision != revision {
            return Ok(());
        }
        let summary = self.build_disk_scope_cached(&target, &scope, &filter);
        self.publish_ui_disk_scope(&target, filter, revision, summary)
    }

    fn execute(
        &mut self,
        database: &rusqlite::Connection,
        action: &str,
        params: Value,
    ) -> Result<Value> {
        match action {
            "file_search.names" => {
                let args: SearchParams = crate::parameters(params)?;
                ensure!(
                    self.search.enabled && self.search.backend == "BuiltinMft",
                    "Built-in file search is disabled"
                );
                let limit = args.limit.unwrap_or(20);
                let query = file_search::NameSearch::parse(&args.query, limit)
                    .map_err(anyhow::Error::msg)?;
                let config = self.search.clone();
                // Do not expose launch history, size, timestamps, attributes or scores.
                self.with_tree(None, false, |tree| {
                    let rows = query.execute(tree, &config).map_err(anyhow::Error::msg)?;
                    Ok(Value::Array(
                        rows.into_iter()
                            .map(|row| serde_json::json!({"name":row.name,"path":row.path}))
                            .collect(),
                    ))
                })
            }
            "file_search.query" => {
                let args: SearchParams = crate::parameters(params)?;
                Ok(serde_json::to_value(self.search(
                    database,
                    &args.query,
                    args.limit.unwrap_or(100),
                )?)?)
            }
            "disk_analyzer.top_consumers" => {
                ensure!(self.disk.enabled, "{}", tr("file_tools.error.disabled"));
                let args: TopParams = crate::parameters(params)?;
                let target = checked_path(&args.path)?;
                let limit = args.limit.unwrap_or(self.disk.max_top_files as usize);
                let allocated = args.allocated.unwrap_or(self.disk.show_allocated_size);
                let entries = self.with_tree(Some(&target), false, |tree| {
                    disk::top_consumers(tree, &target, limit, allocated).map_err(anyhow::Error::msg)
                })?;
                Ok(serde_json::to_value(entries)?)
            }
            "disk_analyzer.file_lock_query" => {
                ensure!(self.disk.enabled, "{}", tr("file_tools.error.disabled"));
                let args: PathParams = crate::parameters(params)?;
                Ok(serde_json::to_value(
                    file_unlock::query(&checked_path(&args.path)?).map_err(anyhow::Error::msg)?,
                )?)
            }
            "disk_analyzer.file_unlock" => {
                ensure!(self.disk.enabled, "{}", tr("file_tools.error.disabled"));
                let args: UnlockParams = crate::parameters(params)?;
                file_unlock::unlock(
                    ProcessIdentity {
                        pid: args.process_id,
                        creation_time: args.creation_time,
                    },
                    &checked_path(&args.path)?,
                    args.handle,
                )
                .map_err(anyhow::Error::msg)?;
                Ok(json!({"process_id": args.process_id, "handle": args.handle, "unlocked": true}))
            }
            _ => bail!("{action}: {}", tr("file_tools.error.unavailable")),
        }
    }

    fn publish_ui_search(
        &self,
        query: String,
        results: Result<Option<Vec<file_search::SearchResult>>>,
    ) -> Result<()> {
        if !self.has_pending_search_events()
            && let Some(results) = results?
        {
            let mut state = self.state.lock().unwrap();
            state.search_results = results;
            state.search_query = Some(query);
            state.error = None;
        }
        Ok(())
    }

    fn search_ui(&mut self, database: &rusqlite::Connection, query: String) -> Result<()> {
        // Opening the window may have loaded the index while more input arrived.
        // Only the read is disposable. Lifecycle events and IPC always run in order.
        if self.has_pending_search_events() {
            return Ok(());
        }
        self.state.lock().unwrap().search_query = None;
        let results = if !self.search.enabled {
            Err(anyhow!("{}", tr("file_tools.error.disabled")))
        } else if self.search.backend == "EverythingBridge" {
            file_search::query_everything(&self.search, &query, 100)
                .map(Some)
                .map_err(anyhow::Error::msg)
        } else {
            self.search_builtin_cached(database, &query, 100, true)
        };
        self.publish_ui_search(query, results)
    }

    fn ui(&mut self, database: &rusqlite::Connection, action: FileToolsAction) -> Result<()> {
        match action {
            FileToolsAction::SearchOpened => {
                self.search_open = true;
                self.sync_refs()?;
                self.search_ui(database, String::new())?;
            }
            FileToolsAction::SearchClosed => {
                self.search_open = false;
                self.search_cache.clear();
                self.sync_refs()?;
            }
            FileToolsAction::DiskOpened => {
                self.disk_open = true;
                self.sync_refs()?;
                if self.disk.enabled {
                    self.refresh_drives();
                }
                if self.disk.enabled
                    && self.analysis_revision.is_none()
                    && !self.disk_filter_superseded()
                    && let Some((target, filter)) = self.analysis.clone()
                {
                    self.analyze(&target, &filter, false)?;
                }
            }
            FileToolsAction::DiskClosed => {
                self.disk_open = false;
                let old = {
                    let mut state = self.state.lock().unwrap();
                    state.disk_revision = state.disk_revision.wrapping_add(1);
                    state.disk_scope_revision = 0;
                    state.disk_filter.clear();
                    state.disk_show_allocated = None;
                    state.disk_max_top_files = None;
                    state.disk_drives = None;
                    (
                        state.disk.take(),
                        state.disk_scope.take(),
                        std::mem::take(&mut state.duplicates),
                    )
                };
                drop(old);
                self.scope_cache.clear();
                self.volume_index.clear();
                self.analysis_revision = None;
                self.sync_refs()?;
            }
            FileToolsAction::RefreshDrives => {
                ensure!(self.disk.enabled, "{}", tr("file_tools.error.disabled"));
                self.refresh_drives();
            }
            FileToolsAction::Search { query } => self.search_ui(database, query)?,
            FileToolsAction::Analyze { target, filter } => {
                let target = checked_path(&target)?;
                self.scope_cache.clear();
                self.volume_index.clear();
                self.analyze(&target, &filter, true)?;
                self.analysis = Some((target, filter));
                self.state.lock().unwrap().duplicates.clear();
            }
            FileToolsAction::FilterDisk { target, filter } => {
                self.filter_disk_ui(target, filter)?;
            }
            FileToolsAction::ScopeDisk {
                target,
                scope,
                filter,
                revision,
            } => {
                self.scope_disk_ui(target, scope, filter, revision)?;
            }
            FileToolsAction::Duplicates => {
                ensure!(self.disk.enabled, "{}", tr("file_tools.error.disabled"));
                let target = self
                    .analysis
                    .as_ref()
                    .context(tr("file_tools.error.no_analysis"))?
                    .0
                    .clone();
                let entries = self.with_tree(Some(&target), false, |tree| {
                    disk::files_in_subtree(tree, &target).map_err(anyhow::Error::msg)
                })?;
                let groups = disk::find_duplicates(&entries).map_err(anyhow::Error::msg)?;
                self.state.lock().unwrap().duplicates = groups;
            }
            FileToolsAction::QueryLocks { path } => {
                ensure!(self.disk.enabled, "{}", tr("file_tools.error.disabled"));
                let path = checked_path(&path)?;
                let locks = file_unlock::query(&path).map_err(anyhow::Error::msg)?;
                self.lock_path = Some(path);
                self.state.lock().unwrap().locks = locks;
            }
            FileToolsAction::TerminateLock { lock } => {
                self.unlock(&lock, None)?;
            }
            FileToolsAction::CloseHandle { lock } => {
                let handle = lock.handle.context(tr("file_tools.error.unavailable"))?;
                self.unlock(&lock, Some(handle))?;
            }
            FileToolsAction::Open { path } => {
                let path = checked_path(&path)?;
                shell_open(&path)?;
                database.execute("INSERT INTO file_run_history(full_path,run_count,last_run_date) VALUES(?1,1,strftime('%Y-%m-%dT%H:%M:%fZ','now')) ON CONFLICT(full_path) DO UPDATE SET run_count=run_count+1,last_run_date=excluded.last_run_date", [path.to_string_lossy().as_ref()])?;
                self.search_cache.clear();
            }
            FileToolsAction::Explorer { path } => {
                let path = checked_path(&path)?;
                std::process::Command::new("explorer.exe")
                    .arg(format!("/select,{}", path.display()))
                    .spawn()?;
            }
            FileToolsAction::Terminal { path } => {
                let path = checked_path(&path)?;
                let directory = if path.is_dir() {
                    path.as_path()
                } else {
                    path.parent().context(tr("file_tools.error.invalid_path"))?
                };
                std::process::Command::new("wt.exe")
                    .arg("-d")
                    .arg(directory)
                    .spawn()?;
            }
            FileToolsAction::Recycle { path } => {
                recycle(&checked_path(&path)?)?;
            }
            FileToolsAction::Ports { .. } => bail!(tr("file_tools.error.unavailable")),
        }
        Ok(())
    }

    fn unlock(&mut self, lock: &file_unlock::FileLock, handle: Option<u64>) -> Result<()> {
        ensure!(self.disk.enabled, "{}", tr("file_tools.error.disabled"));
        file_unlock::unlock(
            ProcessIdentity {
                pid: lock.process_id,
                creation_time: lock.creation_time,
            },
            &checked_path(&lock.path)?,
            handle,
        )
        .map_err(anyhow::Error::msg)?;
        if let Some(path) = &self.lock_path {
            let locks = file_unlock::query(path).map_err(anyhow::Error::msg)?;
            self.state.lock().unwrap().locks = locks;
        }
        Ok(())
    }
}

fn query_ui_builtin(
    tree: &orbment_analyzer::mft_engine::MftTree,
    config: &FileSearchConfig,
    query: &str,
    limit: usize,
    history: &HashMap<String, u64>,
    queue: &Mutex<QueueState>,
) -> std::result::Result<Option<Vec<file_search::SearchResult>>, String> {
    file_search::query_builtin_cancellable(tree, config, query, limit, history, || {
        queue.lock().unwrap().search_events != 0
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchParams {
    query: String,
    limit: Option<usize>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TopParams {
    path: String,
    limit: Option<usize>,
    allocated: Option<bool>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathParams {
    path: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnlockParams {
    process_id: u32,
    #[serde(with = "orbment_analyzer::process::filetime")]
    creation_time: u64,
    path: String,
    handle: Option<u64>,
}

fn checked_path(path: &str) -> Result<PathBuf> {
    ensure!(
        !path.is_empty() && !path.contains('\0'),
        "{}",
        tr("file_tools.error.invalid_path")
    );
    std::path::absolute(path).context(tr("file_tools.error.invalid_path"))
}

fn shell_open(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut execute = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpVerb: w!("open"),
        lpFile: PCWSTR(path.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut execute) }.context(tr("file_tools.error.operation_failed"))
}

struct ComApartment;

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn recycle_flags() -> FILEOPERATION_FLAGS {
    // NOERRORUI alone ignores errors and continues; EARLYFAILURE stops the operation.
    FOF_ALLOWUNDO
        | FOFX_RECYCLEONDELETE
        | FOF_NOCONFIRMATION
        | FOF_NOERRORUI
        | FOF_SILENT
        | FOFX_EARLYFAILURE
}

#[derive(Default)]
struct RecycleProgress {
    refused: AtomicBool,
    failure: AtomicI32,
}

impl RecycleProgress {
    fn record_result(&self, result: HRESULT) -> windows::core::Result<()> {
        if result.is_err() {
            let _ = self
                .failure
                .compare_exchange(0, result.0, Ordering::AcqRel, Ordering::Acquire);
        }
        result.ok()
    }

    fn complete(
        &self,
        performed: windows::core::Result<()>,
        aborted: windows::core::Result<BOOL>,
    ) -> Result<()> {
        ensure!(
            !self.refused.load(Ordering::Acquire),
            "{}",
            tr("file_tools.error.recycle_unavailable")
        );
        performed.context(tr("file_tools.error.operation_failed"))?;
        HRESULT(self.failure.load(Ordering::Acquire))
            .ok()
            .context(tr("file_tools.error.operation_failed"))?;
        let aborted = aborted.context(tr("file_tools.error.operation_failed"))?;
        ensure!(
            !aborted.as_bool(),
            "{}",
            tr("file_tools.error.operation_failed")
        );
        Ok(())
    }
}

#[implement(IFileOperationProgressSink)]
struct RecycleSink {
    progress: Arc<RecycleProgress>,
}

#[allow(non_snake_case)]
impl IFileOperationProgressSink_Impl for RecycleSink_Impl {
    fn StartOperations(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn FinishOperations(&self, result: HRESULT) -> windows::core::Result<()> {
        self.progress.record_result(result)
    }

    fn PreDeleteItem(&self, flags: u32, _: Ref<'_, IShellItem>) -> windows::core::Result<()> {
        // This flag alone is not a guarantee: RECYCLEONDELETE and EARLYFAILURE are
        // also required. Never approve a callback requesting permanent deletion.
        if self.progress.refused.load(Ordering::Acquire)
            || flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0
        {
            self.progress.refused.store(true, Ordering::Release);
            return Err(windows::core::Error::from_hresult(
                COPYENGINE_E_USER_CANCELLED,
            ));
        }
        Ok(())
    }

    fn PostDeleteItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        result: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        self.progress.record_result(result)
    }

    fn PreRenameItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn PostRenameItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn PreMoveItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn PostMoveItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn PreCopyItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn PostCopyItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn PreNewItem(&self, _: u32, _: Ref<'_, IShellItem>, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }

    fn PostNewItem(
        &self,
        _: u32,
        _: Ref<'_, IShellItem>,
        _: &PCWSTR,
        _: &PCWSTR,
        _: u32,
        _: HRESULT,
        _: Ref<'_, IShellItem>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn UpdateProgress(&self, _: u32, _: u32) -> windows::core::Result<()> {
        Ok(())
    }

    fn ResetTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn PauseTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn ResumeTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
}

fn recycle(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // The worker owns the STA; these interfaces are released before its COM guard.
    let operation: IFileOperation =
        unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER) }
            .context(tr("file_tools.error.operation_failed"))?;
    unsafe { operation.SetOperationFlags(recycle_flags()) }
        .context(tr("file_tools.error.operation_failed"))?;
    let item: IShellItem = unsafe { SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None) }
        .context(tr("file_tools.error.operation_failed"))?;
    let progress = Arc::new(RecycleProgress::default());
    let sink: IFileOperationProgressSink = RecycleSink {
        progress: progress.clone(),
    }
    .into();
    unsafe { operation.DeleteItem(&item, &sink) }
        .context(tr("file_tools.error.operation_failed"))?;
    let performed = unsafe { operation.PerformOperations() };
    // S_OK can still mean an operation was aborted; query even when Perform failed.
    let aborted = unsafe { operation.GetAnyOperationsAborted() };
    progress.complete(performed, aborted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbment_core::ipc::ActionRequest;
    use std::sync::atomic::AtomicBool;

    fn test_worker() -> Worker {
        let search = FileSearchConfig {
            enabled: false,
            ..Default::default()
        };
        let state = Arc::new(Mutex::new(FileToolsState {
            disk_revision: 42,
            ..Default::default()
        }));
        Worker {
            engine: MftEngine::new(PathBuf::new(), search.clone()),
            search,
            disk: DiskAnalyzerConfig {
                enabled: true,
                monitor_fs_changes: true,
                ..Default::default()
            },
            state: state.clone(),
            status: Default::default(),
            pending: Default::default(),
            queue: Default::default(),
            hwnd: 0,
            search_open: false,
            disk_open: true,
            search_ref: false,
            disk_ref: false,
            analysis: Some((PathBuf::from(r"C:\missing-analysis-target"), String::new())),
            analysis_revision: Some(u64::MAX),
            analysis_config_dirty: false,
            lock_path: None,
            search_cache: SearchCache::default(),
            scope_cache: DiskScopeCache::default(),
            volume_index: ActiveVolumeIndex::default(),
            list_drives: Vec::new,
        }
    }

    #[test]
    fn stale_window_reads_skip_search_but_open_and_close_still_run() {
        let mut worker = test_worker();
        let db = rusqlite::Connection::open_in_memory().unwrap();
        worker.queue.lock().unwrap().search_events = 1;
        worker.ui(&db, FileToolsAction::SearchOpened).unwrap();
        assert!(worker.search_open);
        worker.search_ui(&db, "过时".into()).unwrap();
        worker.ui(&db, FileToolsAction::SearchClosed).unwrap();
        assert!(!worker.search_open);
        worker.queue.lock().unwrap().search_events = 0;
        // The newest (cleared) query must actually run and report disabled search.
        assert!(worker.search_ui(&db, String::new()).is_err());
    }

    #[test]
    fn queued_search_or_close_cancels_ui_query_and_suppresses_stale_publish() {
        use orbment_analyzer::mft_engine::{MftNode, MftTree};

        let mut tree = MftTree::default();
        let root = r"C:\";
        tree.nodes.push(MftNode {
            parent_index: u32::MAX,
            name_offset: 0,
            name_len: root.len() as u16,
            flags: 1,
            ..Default::default()
        });
        tree.strings.extend_from_slice(root.as_bytes());
        for i in 0..5000usize {
            let name = format!("doc-{i:04}.txt");
            tree.nodes.push(MftNode {
                parent_index: 0,
                name_offset: tree.strings.len() as u32,
                name_len: name.len() as u16,
                logical_size: i as u64,
                allocated_size: 4096,
                ..Default::default()
            });
            tree.strings.extend_from_slice(name.as_bytes());
        }

        let mut worker = test_worker();
        worker.search = FileSearchConfig {
            enabled: true,
            ..Default::default()
        };
        let history = HashMap::from([(r"C:\doc-3000.txt".to_string(), 2)]);

        // Uncancelled UI read matches query_builtin and publishes results.
        let expected =
            file_search::query_builtin(&tree, &worker.search, "", 100, &history).unwrap();
        let uncancelled =
            query_ui_builtin(&tree, &worker.search, "", 100, &history, &worker.queue).unwrap();
        let results = uncancelled.expect("uncancelled UI read must return results");
        assert_eq!(results.len(), expected.len());
        for (lhs, rhs) in results.iter().zip(&expected) {
            assert_eq!(lhs.path, rhs.path);
            assert_eq!(lhs.name, rhs.name);
            assert_eq!(lhs.score, rhs.score);
        }
        worker
            .publish_ui_search(String::new(), Ok(Some(results)))
            .unwrap();
        {
            let state = worker.state.lock().unwrap();
            assert_eq!(state.search_query.as_deref(), Some(""));
            assert_eq!(state.search_results.len(), expected.len());
            assert_eq!(state.search_results[0].path, expected[0].path);
            assert!(state.error.is_none());
        }

        // Queuing a new search input or window close cancels the UI read and publishes nothing.
        for action in [
            FileToolsAction::Search {
                query: "新键".into(),
            },
            FileToolsAction::SearchClosed,
        ] {
            let mut tools = FileTools::new(
                PathBuf::new(),
                FileSearchConfig {
                    enabled: false,
                    ..Default::default()
                },
                DiskAnalyzerConfig {
                    enabled: false,
                    ..Default::default()
                },
                HWND::default(),
            )
            .unwrap();
            let (sender, _receiver) = mpsc::channel();
            tools.sender = Some(sender);
            tools.queue.lock().unwrap().accepting = true;
            assert!(tools.send(Work::Ui(action)).is_ok());

            worker.queue = tools.queue.clone();
            assert!(
                query_ui_builtin(&tree, &worker.search, "", 100, &history, &worker.queue)
                    .unwrap()
                    .is_none()
            );
            worker.publish_ui_search("过时".into(), Ok(None)).unwrap();
            worker
                .publish_ui_search("过时".into(), Err(anyhow!("stale failure")))
                .unwrap();
            worker
                .publish_ui_search("过时".into(), Ok(Some(Vec::new())))
                .unwrap();
            let state = worker.state.lock().unwrap();
            assert_eq!(state.search_query.as_deref(), Some(""));
            assert_eq!(state.search_results.len(), expected.len());
            assert!(state.error.is_none());
        }

        // When no newer search event is queued, real errors still surface.
        worker.queue = Arc::new(Mutex::new(QueueState::default()));
        assert!(
            worker
                .publish_ui_search("bad".into(), Err(anyhow!("real failure")))
                .is_err()
        );
    }

    #[test]
    fn journal_revision_changes_do_not_rebuild_the_open_analysis() {
        let mut worker = test_worker();
        assert_ne!(worker.analysis_revision, Some(worker.engine.revision()));
        for _ in 0..3 {
            assert!(worker.refresh_analysis().is_none());
        }
        assert_eq!(worker.state.lock().unwrap().disk_revision, 42);
    }

    #[test]
    fn recycle_policy_requires_recycling_and_stops_on_error() {
        use windows::Win32::UI::Shell::FOF_WANTNUKEWARNING;

        let flags = recycle_flags().0;
        for required in [
            FOF_ALLOWUNDO,
            FOFX_RECYCLEONDELETE,
            FOF_NOCONFIRMATION,
            FOF_NOERRORUI,
            FOF_SILENT,
            FOFX_EARLYFAILURE,
        ] {
            assert_eq!(flags & required.0, required.0);
        }
        assert_eq!(flags & FOF_WANTNUKEWARNING.0, 0);
    }

    #[test]
    fn recycle_sink_accepts_recycle_requests_with_other_transfer_flags() {
        let recycle = TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32;
        for flags in [recycle, u32::MAX] {
            let progress = Arc::new(RecycleProgress::default());
            let sink: IFileOperationProgressSink = RecycleSink {
                progress: progress.clone(),
            }
            .into();
            // Invoke only our COM callback; no Shell operation or filesystem access.
            unsafe { sink.PreDeleteItem(flags, None) }.unwrap();
            assert!(!progress.refused.load(Ordering::Acquire));
        }
    }

    #[test]
    fn recycle_sink_refuses_permanent_delete_and_latches_cancellation() {
        let recycle = TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32;
        for flags in [0, !recycle] {
            let progress = Arc::new(RecycleProgress::default());
            let sink: IFileOperationProgressSink = RecycleSink {
                progress: progress.clone(),
            }
            .into();
            let error = unsafe { sink.PreDeleteItem(flags, None) }.unwrap_err();
            assert_eq!(error.code(), COPYENGINE_E_USER_CANCELLED);
            let repeated = unsafe { sink.PreDeleteItem(recycle, None) }.unwrap_err();
            assert_eq!(repeated.code(), COPYENGINE_E_USER_CANCELLED);
            for performed in [Ok(()), Err(error)] {
                let error = progress.complete(performed, Ok(BOOL(1))).unwrap_err();
                assert_eq!(
                    error.to_string(),
                    tr("file_tools.error.recycle_unavailable")
                );
            }
        }
    }

    #[test]
    fn recycle_completion_requires_successful_execution_and_abort_query() {
        use windows::Win32::Foundation::E_FAIL;

        let progress = RecycleProgress::default();
        assert!(progress.complete(Ok(()), Ok(BOOL(0))).is_ok());
        assert!(progress.complete(Ok(()), Ok(BOOL(1))).is_err());
        assert!(progress.complete(Err(E_FAIL.into()), Ok(BOOL(0))).is_err());
        assert!(progress.complete(Ok(()), Err(E_FAIL.into())).is_err());
    }

    #[test]
    fn recycle_completion_preserves_item_failure_even_if_shell_reports_success() {
        use windows::Win32::Foundation::E_ACCESSDENIED;

        let progress = Arc::new(RecycleProgress::default());
        let sink: IFileOperationProgressSink = RecycleSink {
            progress: progress.clone(),
        }
        .into();
        let result = unsafe { sink.PostDeleteItem(0, None, E_ACCESSDENIED, None) };
        assert_eq!(result.unwrap_err().code(), E_ACCESSDENIED);
        unsafe { sink.PostDeleteItem(0, None, HRESULT(0), None) }.unwrap();
        let error = progress.complete(Ok(()), Ok(BOOL(0))).unwrap_err();
        assert_eq!(
            error.downcast_ref::<windows::core::Error>().unwrap().code(),
            E_ACCESSDENIED
        );
    }

    #[test]
    fn unlock_requires_exact_process_identity_and_target() {
        let params = json!({
            "process_id": 42,
            "creation_time": "134000000000000001",
            "path": "C:\\locked.txt",
            "handle": 128,
        });
        let parsed: UnlockParams = serde_json::from_value(params.clone()).unwrap();
        assert_eq!(parsed.creation_time, 134_000_000_000_000_001);
        for missing in ["creation_time", "path"] {
            let mut incomplete = params.clone();
            incomplete.as_object_mut().unwrap().remove(missing);
            assert!(serde_json::from_value::<UnlockParams>(incomplete).is_err());
        }
        let mut rounded = params;
        rounded["creation_time"] = json!(134_000_000_000_000_001_u64);
        assert!(serde_json::from_value::<UnlockParams>(rounded).is_err());
    }

    #[test]
    fn only_window_search_events_supersede_pending_queries() {
        assert!(supersedes_search(&FileToolsAction::SearchOpened));
        assert!(supersedes_search(&FileToolsAction::Search {
            query: "中文".into()
        }));
        assert!(supersedes_search(&FileToolsAction::Search {
            query: String::new()
        }));
        assert!(supersedes_search(&FileToolsAction::SearchClosed));
        assert!(!supersedes_search(&FileToolsAction::Duplicates));
        assert!(!supersedes_search(&FileToolsAction::DiskClosed));
    }

    #[test]
    fn idle_retirement_preserves_queued_configuration_and_request_reply() {
        let search = FileSearchConfig {
            enabled: false,
            ..Default::default()
        };
        let disk = DiskAnalyzerConfig {
            enabled: false,
            ..Default::default()
        };
        let mut tools = FileTools::new(
            PathBuf::new(),
            search.clone(),
            disk.clone(),
            HWND::default(),
        )
        .unwrap();
        let (sender, receiver) = mpsc::channel();
        tools.sender = Some(sender);
        tools.queue.lock().unwrap().accepting = true;
        let (reply, result) = mpsc::channel();
        let request = PendingRequest::new(
            ActionRequest::new("file_search.query", json!({"query": "needle"})),
            Arc::new(AtomicBool::new(false)),
            move |value| {
                let _ = reply.send(value);
            },
        );
        assert!(tools.send(Work::Configure(search, disk)).is_ok());
        assert!(tools.send(Work::Request(request)).is_ok());
        // The UI has no pending commands, but the shared queue is not empty.
        tools.queue.lock().unwrap().idle = true;
        tools.maintenance().unwrap();
        assert!(tools.sender.is_some());
        assert!(matches!(receiver.recv().unwrap(), Work::Configure(_, _)));
        let Work::Request(request) = receiver.recv().unwrap() else {
            panic!("queued request was replaced by shutdown");
        };
        request.reply(Ok(json!(["needle"])));
        assert_eq!(result.recv().unwrap().unwrap(), json!(["needle"]));
        tools.queue.lock().unwrap().queued = 0;
        tools.maintenance().unwrap();
        assert!(tools.sender.is_none());
        assert!(matches!(receiver.recv().unwrap(), Work::Shutdown));
    }

    #[test]
    fn initialization_failure_replies_to_every_submitted_request() {
        let path = std::env::temp_dir().join(format!(
            "orbment-file-tools-init-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, b"not a directory").unwrap();
        let mut tools = FileTools::new(
            path.clone(),
            FileSearchConfig {
                enabled: false,
                ..Default::default()
            },
            DiskAnalyzerConfig {
                enabled: false,
                ..Default::default()
            },
            HWND::default(),
        )
        .unwrap();
        let (reply, results) = mpsc::channel();
        for _ in 0..16 {
            let reply = reply.clone();
            tools.request(PendingRequest::new(
                ActionRequest::new("file_search.query", Value::Null),
                Arc::new(AtomicBool::new(false)),
                move |result| {
                    let _ = reply.send(result);
                },
            ));
        }
        drop(reply);
        for _ in 0..16 {
            assert!(
                results
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .is_err()
            );
        }
        assert!(tools.shutdown().is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn search_cache_hits_on_matching_revision_and_invalidates_reliably() {
        let mut cache = SearchCache::default();
        let config = FileSearchConfig {
            included_drives: vec!["C:".into()],
            exclude_paths: vec![r"C:\Windows".into()],
            ..Default::default()
        };
        let history = HashMap::from([(r"C:\a.rs".to_string(), 2)]);
        let sample = vec![file_search::SearchResult {
            path: r"C:\a.rs".into(),
            name: "a.rs".into(),
            logical_size: 12,
            allocated_size: 4096,
            is_directory: false,
            score: 20_000,
        }];
        cache.insert(
            SearchCacheKey {
                revision: 7,
                query: String::new(),
                limit: 100,
                included_drives: config.included_drives.clone(),
                exclude_paths: config.exclude_paths.clone(),
                history: history.clone(),
            },
            sample.clone(),
        );
        assert_eq!(
            cache.get(7, "", 100, &config, &history).unwrap().len(),
            sample.len()
        );
        // Any change in revision, query, limit, scope or history must miss.
        assert!(cache.get(8, "", 100, &config, &history).is_none());
        assert!(cache.get(7, "orbment", 100, &config, &history).is_none());
        assert!(cache.get(7, "", 20, &config, &history).is_none());
        let mut other_scope = config.clone();
        other_scope.exclude_paths.push(r"C:\Temp".into());
        assert!(cache.get(7, "", 100, &other_scope, &history).is_none());
        let mut other_history = history.clone();
        other_history.insert(r"C:\b.rs".into(), 1);
        assert!(cache.get(7, "", 100, &config, &other_history).is_none());

        // Inserting a newer revision evicts stale-revision entries, and size stays bounded.
        for i in 0..MAX_SEARCH_CACHE_ENTRIES + 2 {
            cache.insert(
                SearchCacheKey {
                    revision: 8,
                    query: format!("q{i}"),
                    limit: 100,
                    included_drives: config.included_drives.clone(),
                    exclude_paths: config.exclude_paths.clone(),
                    history: history.clone(),
                },
                sample.clone(),
            );
        }
        assert_eq!(cache.entries.len(), MAX_SEARCH_CACHE_ENTRIES);
        assert!(cache.entries.iter().all(|entry| entry.key.revision == 8));
        cache.clear();
        assert!(cache.entries.is_empty());
    }

    fn sample_report(target: &str) -> disk::DiskReport {
        disk::DiskReport {
            target: target.into(),
            treemap: orbment_analyzer::treemap::Node {
                id: target.into(),
                label: target.into(),
                bytes: 4096,
                children: Vec::new(),
            },
            top_files: Vec::new(),
            extensions: Vec::new(),
            logical_size: 4096,
            allocated_size: 4096,
            file_count: 1,
            directory_count: 1,
        }
    }

    #[test]
    fn disk_queue_classification_preserves_barriers_and_search_isolation() {
        assert_eq!(
            disk_queue_event(&FileToolsAction::FilterDisk {
                target: r"C:\".into(),
                filter: "mp4".into(),
            }),
            Some(DiskQueueEvent::Filter)
        );
        for action in [
            FileToolsAction::Analyze {
                target: r"C:\".into(),
                filter: String::new(),
            },
            FileToolsAction::DiskOpened,
            FileToolsAction::DiskClosed,
        ] {
            assert_eq!(disk_queue_event(&action), Some(DiskQueueEvent::Supersede));
        }
        assert_eq!(
            disk_queue_event(&FileToolsAction::Duplicates),
            Some(DiskQueueEvent::Barrier)
        );
        for action in [
            FileToolsAction::Search {
                query: "mp4".into(),
            },
            FileToolsAction::Open {
                path: r"C:\a.txt".into(),
            },
            FileToolsAction::Recycle {
                path: r"C:\a.txt".into(),
            },
        ] {
            assert_eq!(disk_queue_event(&action), None);
        }
        assert!(!supersedes_search(&FileToolsAction::FilterDisk {
            target: r"C:\".into(),
            filter: "mp4".into(),
        }));
    }

    #[test]
    fn rapid_disk_filters_skip_superseded_reads_and_keep_queue_and_busy_accurate() {
        let mut tools = FileTools::new(
            PathBuf::new(),
            FileSearchConfig {
                enabled: false,
                ..Default::default()
            },
            DiskAnalyzerConfig {
                enabled: false,
                ..Default::default()
            },
            HWND::default(),
        )
        .unwrap();
        let (sender, receiver) = mpsc::channel();
        tools.sender = Some(sender);
        tools.queue.lock().unwrap().accepting = true;

        let mut worker = test_worker();
        worker.disk.enabled = false;
        worker.state = tools.state.clone();
        worker.pending = tools.pending.clone();
        worker.queue = tools.queue.clone();
        worker.analysis = Some((PathBuf::from(r"C:\work"), String::new()));

        for filter in ["m", "mp", "mp4"] {
            tools
                .action(FileToolsAction::FilterDisk {
                    target: r"C:\work".into(),
                    filter: filter.into(),
                })
                .unwrap();
        }
        assert_eq!(tools.pending.load(Ordering::Acquire), 3);
        assert_eq!(tools.queue.lock().unwrap().queued, 3);
        assert_eq!(tools.queue.lock().unwrap().disk_events.len(), 3);
        assert!(tools.state.lock().unwrap().busy);

        let db = rusqlite::Connection::open_in_memory().unwrap();
        for index in 0..3 {
            let Work::Ui(action) = receiver.recv().unwrap() else {
                panic!("expected queued UI action");
            };
            worker.process_ui(&db, action);
            tools.queue.lock().unwrap().queued -= 1;
            let state = tools.state.lock().unwrap();
            if index < 2 {
                assert!(state.busy);
                assert!(state.error.is_none());
            } else {
                // Only the final filter executes and surfaces the disabled error.
                assert!(!state.busy);
                assert!(state.error.is_some());
            }
        }
        assert_eq!(tools.pending.load(Ordering::Acquire), 0);
        assert_eq!(tools.queue.lock().unwrap().queued, 0);
        assert!(tools.queue.lock().unwrap().disk_events.is_empty());
    }

    #[test]
    fn manual_scan_lifecycle_and_barriers_are_never_skipped_or_reordered() {
        let mut worker = test_worker();
        worker.disk.enabled = false;
        worker.analysis = Some((PathBuf::from(r"C:\work"), String::new()));
        let db = rusqlite::Connection::open_in_memory().unwrap();

        // Filter before manual scan is skipped; manual scan still runs even if a filter follows.
        worker.queue.lock().unwrap().disk_events =
            VecDeque::from([DiskQueueEvent::Supersede, DiskQueueEvent::Filter]);
        assert!(
            worker
                .ui(
                    &db,
                    FileToolsAction::FilterDisk {
                        target: r"C:\work".into(),
                        filter: "old".into(),
                    },
                )
                .is_ok()
        );
        worker.queue.lock().unwrap().disk_events.pop_front();
        assert!(
            worker
                .ui(
                    &db,
                    FileToolsAction::Analyze {
                        target: r"C:\work".into(),
                        filter: "manual".into(),
                    },
                )
                .is_err()
        );

        // A filter preceding Duplicates must not be skipped across the barrier.
        worker.queue.lock().unwrap().disk_events =
            VecDeque::from([DiskQueueEvent::Barrier, DiskQueueEvent::Filter]);
        assert!(!worker.disk_filter_superseded());
        assert!(
            worker
                .ui(
                    &db,
                    FileToolsAction::FilterDisk {
                        target: r"C:\work".into(),
                        filter: "before-dup".into(),
                    },
                )
                .is_err()
        );

        // Two consecutive filters before Duplicates skip only the first.
        worker.queue.lock().unwrap().disk_events =
            VecDeque::from([DiskQueueEvent::Filter, DiskQueueEvent::Barrier]);
        assert!(worker.disk_filter_superseded());

        // Lifecycle actions always run in order; open skips auto-analyze when superseded.
        worker.disk.enabled = true;
        worker.state.lock().unwrap().disk = Some(sample_report(r"C:\work").into());
        worker.queue.lock().unwrap().disk_events = VecDeque::from([DiskQueueEvent::Supersede]);
        worker.ui(&db, FileToolsAction::DiskClosed).unwrap();
        assert!(!worker.disk_open);
        assert!(worker.state.lock().unwrap().disk.is_none());
        assert!(worker.analysis_revision.is_none());

        worker.queue.lock().unwrap().disk_events = VecDeque::from([DiskQueueEvent::Filter]);
        worker.ui(&db, FileToolsAction::DiskOpened).unwrap();
        assert!(worker.disk_open);
        assert!(worker.state.lock().unwrap().disk.is_none());
    }

    #[test]
    fn stale_disk_filter_results_and_target_mismatch_do_not_overwrite_newer_state() {
        let mut worker = test_worker();
        worker.analysis = Some((PathBuf::from(r"C:\active"), "keep".into()));
        worker.state.lock().unwrap().disk = Some(sample_report(r"C:\active").into());
        let db = rusqlite::Connection::open_in_memory().unwrap();

        // Queued newer disk action suppresses both stale reports and stale failures.
        for event in [DiskQueueEvent::Filter, DiskQueueEvent::Supersede] {
            worker.queue.lock().unwrap().disk_events = VecDeque::from([event]);
            worker
                .publish_ui_disk_filter(
                    PathBuf::from(r"C:\active"),
                    "stale".into(),
                    Ok(sample_report(r"C:\stale")),
                )
                .unwrap();
            worker
                .publish_ui_disk_filter(
                    PathBuf::from(r"C:\active"),
                    "stale".into(),
                    Err(anyhow!("stale failure")),
                )
                .unwrap();
            assert_eq!(worker.analysis.as_ref().unwrap().1, "keep");
            let state = worker.state.lock().unwrap();
            assert_eq!(state.disk.as_ref().unwrap().target, r"C:\active");
            assert_eq!(state.disk_revision, 42);
            assert!(state.error.is_none());
        }

        // A filter targeting a previous scan target is ignored after target switching.
        worker.queue.lock().unwrap().disk_events.clear();
        worker
            .ui(
                &db,
                FileToolsAction::FilterDisk {
                    target: r"D:\previous".into(),
                    filter: "old".into(),
                },
            )
            .unwrap();
        assert_eq!(
            worker.analysis.as_ref().unwrap().0,
            PathBuf::from(r"C:\active")
        );
        assert_eq!(worker.state.lock().unwrap().disk_revision, 42);

        // Unsuperseded updates commit (with path normalization) and real errors still surface.
        assert!(same_disk_target(
            Path::new(r"C:\Active\"),
            Path::new(r"\\?\c:/active")
        ));
        worker.state.lock().unwrap().error = Some("previous error".into());
        worker
            .publish_ui_disk_filter(
                PathBuf::from(r"C:\active"),
                "final".into(),
                Ok(sample_report(r"C:\active")),
            )
            .unwrap();
        assert_eq!(worker.analysis.as_ref().unwrap().1, "final");
        {
            let state = worker.state.lock().unwrap();
            assert_eq!(state.disk_revision, 43);
            assert!(state.error.is_none());
        }
        assert!(
            worker
                .publish_ui_disk_filter(
                    PathBuf::from(r"C:\active"),
                    "bad".into(),
                    Err(anyhow!("invalid filter")),
                )
                .is_err()
        );
        assert_eq!(worker.analysis.as_ref().unwrap().1, "final");
    }

    fn sample_scope_summary(root: &str, scope: &str) -> disk::DiskScopeSummary {
        disk::DiskScopeSummary {
            root_target: root.into(),
            scope_target: scope.into(),
            top_files: Vec::new(),
            extensions: Vec::new(),
            logical_size: 1024,
            allocated_size: 4096,
            matched_logical_size: 1024,
            matched_allocated_size: 4096,
            file_count: 1,
            directory_count: 1,
            matched_file_count: 1,
        }
    }

    #[test]
    fn disk_scope_cache_hits_on_matching_key_and_evicts_stale_revisions() {
        let mut cache = DiskScopeCache::default();
        let key = DiskScopeCacheKey {
            engine_revision: 5,
            root_target: "c:".into(),
            scope_target: r"c:\work".into(),
            filter: "*.mp4".into(),
            show_allocated_size: true,
            max_top_files: 100,
        };
        let summary = sample_scope_summary(r"C:\", r"C:\work");
        cache.insert(key.clone(), summary);
        assert!(cache.get(&key).is_some());

        // Any change in revision, scope, filter, or accounting mode misses.
        let mut diff_scope = key.clone();
        diff_scope.scope_target = r"c:\other".into();
        assert!(cache.get(&diff_scope).is_none());

        let mut diff_filter = key.clone();
        diff_filter.filter = "*.rs".into();
        assert!(cache.get(&diff_filter).is_none());

        let mut diff_mode = key.clone();
        diff_mode.show_allocated_size = false;
        assert!(cache.get(&diff_mode).is_none());

        // Newer engine revision evicts older entries and bounds cache length.
        for i in 0..MAX_DISK_SCOPE_CACHE_ENTRIES + 2 {
            let next_key = DiskScopeCacheKey {
                engine_revision: 6,
                scope_target: format!(r"c:\dir-{i}"),
                ..key.clone()
            };
            cache.insert(next_key, sample_scope_summary(r"C:\", r"C:\work"));
        }
        assert_eq!(cache.entries.len(), MAX_DISK_SCOPE_CACHE_ENTRIES);
        assert!(
            cache
                .entries
                .iter()
                .all(|entry| entry.key.engine_revision == 6)
        );
    }

    #[test]
    fn disk_scope_queue_supersedes_old_scopes_without_skipping_filters() {
        assert_eq!(
            disk_queue_event(&FileToolsAction::ScopeDisk {
                target: r"C:\".into(),
                scope: r"C:\work".into(),
                filter: String::new(),
                revision: 1,
            }),
            Some(DiskQueueEvent::Scope)
        );
        assert_eq!(disk_queue_event(&FileToolsAction::RefreshDrives), None);

        let worker = test_worker();
        // A queued ScopeDisk must not cause a preceding FilterDisk to be skipped.
        worker.queue.lock().unwrap().disk_events = VecDeque::from([DiskQueueEvent::Scope]);
        assert!(!worker.disk_filter_superseded());
        assert!(worker.disk_scope_superseded());

        // A queued FilterDisk or Supersede supersedes an older ScopeDisk.
        for event in [DiskQueueEvent::Filter, DiskQueueEvent::Supersede] {
            worker.queue.lock().unwrap().disk_events = VecDeque::from([event]);
            assert!(worker.disk_scope_superseded());
        }
        // Duplicates barrier does not supersede ScopeDisk.
        worker.queue.lock().unwrap().disk_events = VecDeque::from([DiskQueueEvent::Barrier]);
        assert!(!worker.disk_scope_superseded());
    }

    #[test]
    fn stale_disk_scope_results_and_mismatched_revisions_never_pollute_active_state() {
        let mut worker = test_worker();
        worker.analysis = Some((PathBuf::from(r"C:\active"), "mp4".into()));
        worker.state.lock().unwrap().disk = Some(sample_report(r"C:\active").into());

        // Superseded scope results and errors are dropped.
        worker.queue.lock().unwrap().disk_events = VecDeque::from([DiskQueueEvent::Scope]);
        worker
            .publish_ui_disk_scope(
                Path::new(r"C:\active"),
                "mp4".into(),
                42,
                Ok(Some(sample_scope_summary(r"C:\active", r"C:\active\old"))),
            )
            .unwrap();
        worker
            .publish_ui_disk_scope(
                Path::new(r"C:\active"),
                "mp4".into(),
                42,
                Err(anyhow!("stale scope failure")),
            )
            .unwrap();
        assert!(worker.state.lock().unwrap().disk_scope.is_none());

        // Mismatched revision, target, or filter are ignored even when queue is clear.
        worker.queue.lock().unwrap().disk_events.clear();
        for (target, filter, rev) in [
            (r"D:\other", "mp4", 42),
            (r"C:\active", "old", 42),
            (r"C:\active", "mp4", 41),
        ] {
            worker
                .publish_ui_disk_scope(
                    Path::new(target),
                    filter.into(),
                    rev,
                    Ok(Some(sample_scope_summary(target, target))),
                )
                .unwrap();
            assert!(worker.state.lock().unwrap().disk_scope.is_none());
        }

        // Exact matching scope commits cleanly and is cleared by a newer disk report.
        worker
            .publish_ui_disk_scope(
                Path::new(r"C:\active"),
                "mp4".into(),
                42,
                Ok(Some(sample_scope_summary(r"C:\active", r"C:\active\sub"))),
            )
            .unwrap();
        {
            let state = worker.state.lock().unwrap();
            assert_eq!(
                state.disk_scope.as_ref().unwrap().scope_target,
                r"C:\active\sub"
            );
            assert_eq!(state.disk_scope_revision, 42);
            assert_eq!(state.disk_scope_filter, "mp4");
        }
        worker.commit_disk_report(sample_report(r"C:\active"), "mp4", true);
        let state = worker.state.lock().unwrap();
        assert!(state.disk_scope.is_none());
        assert_eq!(state.disk_revision, 43);
    }

    #[test]
    fn disk_open_and_refresh_drives_populate_and_close_clears_drive_cache() {
        fn mock_drives() -> Vec<disk::LocalDrive> {
            vec![disk::LocalDrive {
                root: r"C:\".into(),
                letter: 'C',
                label: "System".into(),
                total_bytes: 500_000,
                free_bytes: 200_000,
            }]
        }

        let mut worker = test_worker();
        worker.analysis = None;
        worker.list_drives = mock_drives;
        let db = rusqlite::Connection::open_in_memory().unwrap();

        worker.ui(&db, FileToolsAction::DiskOpened).unwrap();
        assert_eq!(
            worker
                .state
                .lock()
                .unwrap()
                .disk_drives
                .as_ref()
                .unwrap()
                .len(),
            1
        );

        worker.state.lock().unwrap().disk_drives = None;
        worker.ui(&db, FileToolsAction::RefreshDrives).unwrap();
        assert_eq!(
            worker.state.lock().unwrap().disk_drives.as_ref().unwrap()[0].root,
            r"C:\"
        );

        worker.ui(&db, FileToolsAction::DiskClosed).unwrap();
        let state = worker.state.lock().unwrap();
        assert!(state.disk_drives.is_none());
        assert!(state.disk_scope.is_none());
    }

    #[test]
    fn active_volume_index_is_single_volume_revision_bound_and_released_on_invalidation() {
        use orbment_analyzer::mft_engine::{MftNode, MftTree, MftVolume};

        fn sample_tree(drive: u8, serial: u64, sub_file: &str) -> MftTree {
            let mut tree = MftTree::default();
            let root = format!("{}:\\", drive as char);
            for (name, parent, frn, flags, logical, allocated) in [
                (root.as_str(), u32::MAX, 5u64, 1u16, 0u64, 0u64),
                ("work", 0, 6, 1, 0, 0),
                (sub_file, 1, 7, 0, 256, 4096),
            ] {
                let offset = tree.strings.len() as u32;
                tree.strings.extend_from_slice(name.as_bytes());
                tree.nodes.push(MftNode {
                    file_ref_number: frn,
                    logical_size: logical,
                    allocated_size: allocated,
                    modified_time_ns100: 0,
                    parent_index: parent,
                    name_offset: offset,
                    name_len: name.len() as u16,
                    flags,
                    reserved: 0,
                });
            }
            tree.volumes.push(MftVolume {
                volume_serial: serial,
                usn_journal_id: 0,
                last_usn: 0,
                root_frn: 5,
                first_node_index: 0,
                node_count: tree.nodes.len() as u32,
                drive_letter: u16::from(drive),
                flags: 0,
                reserved: 0,
            });
            tree
        }

        let tree_c = sample_tree(b'C', 101, "clip.mp4");
        let config = DiskAnalyzerConfig {
            show_free_space: false,
            ..Default::default()
        };
        let (_, built_c) =
            disk::analyze_with_index(&tree_c, Path::new(r"C:\"), &config, "", None).unwrap();
        let index_c = built_c.unwrap();

        let mut active = ActiveVolumeIndex::default();
        active.replace(7, normalized_disk_target(Path::new(r"C:\")), index_c);

        // Matching revision, target, and tree reuses the single-volume index for scoped analysis.
        let reusable = active.get_valid(7, &normalized_disk_target(Path::new(r"c:/")), &tree_c);
        assert!(reusable.is_some());
        let (scoped, rebuilt) = disk::analyze_scope_with_index(
            &tree_c,
            Path::new(r"C:\"),
            Path::new(r"C:\work"),
            &config,
            "*.mp4",
            reusable,
        )
        .unwrap();
        assert!(rebuilt.is_none());
        let expected = disk::analyze_scope(
            &tree_c,
            Path::new(r"C:\"),
            Path::new(r"C:\work"),
            &config,
            "*.mp4",
        )
        .unwrap();
        assert_eq!(scoped.scope_target, expected.scope_target);
        assert_eq!(scoped.matched_file_count, expected.matched_file_count);
        assert_eq!(scoped.top_files.len(), expected.top_files.len());
        assert_eq!(scoped.top_files[0].path, expected.top_files[0].path);

        // Mismatched target invalidates and releases the cached volume.
        assert!(active.get_valid(7, "d:", &tree_c).is_none());
        assert!(active.entry.is_none());

        // Mismatched revision invalidates and releases the cached volume.
        let (_, built_c) =
            disk::analyze_with_index(&tree_c, Path::new(r"C:\"), &config, "", None).unwrap();
        active.replace(7, "c:".into(), built_c.unwrap());
        active.invalidate_if_stale(7);
        assert!(active.entry.is_some());
        active.invalidate_if_stale(8);
        assert!(active.entry.is_none());

        // Switching volume replaces rather than accumulating, and DiskClosed releases it.
        let tree_d = sample_tree(b'D', 202, "movie.mp4");
        let (_, built_d) =
            disk::analyze_with_index(&tree_d, Path::new(r"D:\"), &config, "", None).unwrap();
        let mut worker = test_worker();
        worker
            .volume_index
            .replace(9, "d:".into(), built_d.unwrap());
        assert_eq!(
            worker
                .volume_index
                .entry
                .as_ref()
                .unwrap()
                .index
                .volume_serial(),
            202
        );
        let db = rusqlite::Connection::open_in_memory().unwrap();
        worker.ui(&db, FileToolsAction::DiskClosed).unwrap();
        assert!(worker.volume_index.entry.is_none());
    }
}
