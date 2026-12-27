use crate::{
    D2dContext,
    main_host::{CanvasPainter, SettingsEvent},
    theme::{self, IconKind, Tone},
    treemap::{NestedTreemap, TreemapEvent, bytes},
};
use egui::RichText;
use orbment_analyzer::{
    disk::{DiskEntry, DiskReport, DiskScopeSummary, ExtensionStat, LocalDrive},
    file_search::SearchResult,
    file_unlock::FileLock,
    treemap::Node,
};
use orbment_core::{config::DiskAnalyzerConfig, i18n::tr};
use std::{
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone, Debug)]
pub enum FileToolsAction {
    Analyze {
        target: String,
        filter: String,
    },
    FilterDisk {
        target: String,
        filter: String,
    },
    ScopeDisk {
        target: String,
        scope: String,
        filter: String,
        revision: u64,
    },
    RefreshDrives,
    Duplicates,
    QueryLocks {
        path: String,
    },
    TerminateLock {
        lock: FileLock,
    },
    CloseHandle {
        lock: FileLock,
    },
    Open {
        path: String,
    },
    Explorer {
        path: String,
    },
    Terminal {
        path: String,
    },
    Recycle {
        path: String,
    },
    Search {
        query: String,
    },
    Ports {
        port: u16,
    },
    DiskOpened,
    DiskClosed,
    SearchOpened,
    SearchClosed,
}

pub struct SharedDiskReport {
    pub target: String,
    pub treemap: Arc<Node>,
    pub top_files: Vec<DiskEntry>,
    pub extensions: Vec<ExtensionStat>,
    pub logical_size: u64,
    pub allocated_size: u64,
    pub file_count: u64,
    pub directory_count: u64,
}

impl From<DiskReport> for SharedDiskReport {
    fn from(mut report: DiskReport) -> Self {
        for child in &mut report.treemap.children {
            if child.id.starts_with("orbment:free-space:") {
                child.label = tr("file_tools.free_space");
            }
        }
        Self {
            target: report.target,
            treemap: Arc::new(report.treemap),
            top_files: report.top_files,
            extensions: report.extensions,
            logical_size: report.logical_size,
            allocated_size: report.allocated_size,
            file_count: report.file_count,
            directory_count: report.directory_count,
        }
    }
}

#[derive(Default)]
pub struct FileToolsState {
    pub disk: Option<SharedDiskReport>,
    pub disk_filter: String,
    pub disk_show_allocated: Option<bool>,
    pub disk_max_top_files: Option<u32>,
    pub disk_scope: Option<DiskScopeSummary>,
    pub disk_scope_revision: u64,
    pub disk_scope_filter: String,
    pub disk_scope_show_allocated: bool,
    pub disk_scope_max_top_files: u32,
    pub disk_drives: Option<Vec<LocalDrive>>,
    pub search_results: Vec<SearchResult>,
    pub search_query: Option<String>,
    pub locks: Vec<FileLock>,
    pub duplicates: Vec<Vec<String>>,
    pub busy: bool,
    pub error: Option<String>,
    pub revision: u64,
    pub disk_revision: u64,
}
pub type SharedFileToolsState = Arc<Mutex<FileToolsState>>;

fn emit(events: &mut Vec<SettingsEvent>, action: FileToolsAction) {
    events.push(SettingsEvent::FileTools(action));
}

const DISK_FILTER_DEBOUNCE: Duration = Duration::from_millis(120);

struct PendingDiskFilter {
    target: String,
    filter: String,
    due_at: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DiskScopeRequest {
    disk_revision: u64,
    root_target: String,
    scope_target: String,
    filter: String,
    show_allocated_size: bool,
    max_top_files: u32,
}

struct ResolvedScope<'a> {
    top_files: &'a [DiskEntry],
    extensions: &'a [ExtensionStat],
    logical_total: u64,
    allocated_total: u64,
    matched_files: u64,
}

fn normalized_scope_key(path: &str) -> String {
    let text = path.replace('/', "\\");
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    text.trim_end_matches('\\').to_lowercase()
}

fn same_scope_path(left: &str, right: &str) -> bool {
    normalized_scope_key(left) == normalized_scope_key(right)
}

fn drive_grid_columns(available_width: f32) -> usize {
    const MIN_CARD_WIDTH: f32 = 248.0;
    const GAP: f32 = 12.0;
    if available_width <= MIN_CARD_WIDTH {
        1
    } else {
        (((available_width + GAP) / (MIN_CARD_WIDTH + GAP)).floor() as usize).clamp(1, 4)
    }
}

const WARM_SURFACE: egui::Color32 = egui::Color32::from_rgb(0xFC, 0xFB, 0xF8);
const WARM_PANEL_BG: egui::Color32 = egui::Color32::from_rgb(0xF6, 0xF4, 0xEF);
const WARM_HEADER_BG: egui::Color32 = egui::Color32::from_rgb(0xF3, 0xF0, 0xE9);
const WARM_ROW_HOVER: egui::Color32 = egui::Color32::from_rgb(0xF1, 0xEE, 0xE7);
const WARM_ROW_SELECTED: egui::Color32 = egui::Color32::from_rgb(0xE6, 0xF1, 0xEE);
const WARM_SELECTED_BORDER: egui::Color32 = egui::Color32::from_rgb(0x88, 0xB8, 0xB0);
const WARM_DIVIDER: egui::Color32 = egui::Color32::from_rgb(0xE5, 0xE0, 0xD6);
const SIZE_BAR_TEAL: egui::Color32 = egui::Color32::from_rgb(0x52, 0x9B, 0x92);
const SIZE_RULER_TICK: egui::Color32 = egui::Color32::from_rgb(0xC9, 0xC2, 0xB6);
const FOLDER_LINE_COLOR: egui::Color32 = egui::Color32::from_rgb(0x7A, 0x6F, 0x5D);
const FILE_LINE_COLOR: egui::Color32 = egui::Color32::from_rgb(0x6D, 0x7A, 0x78);

const GIB_F64: f64 = 1024.0 * 1024.0 * 1024.0;
const DIR_COL_GAP: f32 = 8.0;
const DIR_HEADER_HEIGHT: f32 = 40.0;
const DIR_ROW_HEIGHT: f32 = 36.0;
const DIR_LEFT_ROW_HEIGHT: f32 = 32.0;
const DIR_SIZE_COL_WIDTH: f32 = 82.0;
const TOP_FILE_SIZE_COL_WIDTH: f32 = 104.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DiskViewMode {
    #[default]
    Treemap,
    Directory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirectoryCacheKey {
    root_ptr: usize,
    nav_version: u64,
}

#[derive(Default)]
struct DirectoryIndexCache {
    key: Option<DirectoryCacheKey>,
    entries: Vec<usize>,
    max_bytes: u64,
    folder_count: usize,
    file_count: usize,
    left_dirs: Vec<usize>,
    left_is_parent: bool,
    selected_id: Option<String>,
    selected_child: Option<usize>,
}

impl DirectoryIndexCache {
    fn clear(&mut self) {
        self.key = None;
        self.entries.clear();
        self.max_bytes = 0;
        self.folder_count = 0;
        self.file_count = 0;
        self.left_dirs.clear();
        self.left_is_parent = false;
        self.selected_id = None;
        self.selected_child = None;
    }

    fn sync(&mut self, tree: &NestedTreemap) {
        let Some(root) = tree.root_node() else {
            self.clear();
            return;
        };
        let key = DirectoryCacheKey {
            root_ptr: Arc::as_ptr(root) as usize,
            nav_version: tree.nav_version(),
        };
        if self.key != Some(key) {
            self.entries.clear();
            self.max_bytes = 0;
            self.folder_count = 0;
            self.file_count = 0;
            self.left_dirs.clear();
            self.left_is_parent = false;
            self.selected_id = None;
            self.selected_child = None;

            if let Some(current) = tree.current_node() {
                let mut prev_bytes = u64::MAX;
                let mut sorted = true;
                for (index, child) in current.children.iter().enumerate() {
                    if is_synthetic_free_space(&child.id) {
                        continue;
                    }
                    if child.bytes > prev_bytes {
                        sorted = false;
                    }
                    prev_bytes = child.bytes;
                    self.max_bytes = self.max_bytes.max(child.bytes);
                    if child.children.is_empty() {
                        self.file_count += 1;
                    } else {
                        self.folder_count += 1;
                    }
                    self.entries.push(index);
                }
                if !sorted {
                    self.entries.sort_unstable_by(|&a, &b| {
                        let left = &current.children[a];
                        let right = &current.children[b];
                        right
                            .bytes
                            .cmp(&left.bytes)
                            .then_with(|| left.id.cmp(&right.id))
                    });
                }

                if let Some(parent) = tree.parent_node() {
                    self.left_is_parent = true;
                    for (index, child) in parent.children.iter().enumerate() {
                        if !child.children.is_empty() && !is_synthetic_free_space(&child.id) {
                            self.left_dirs.push(index);
                        }
                    }
                } else {
                    for &index in &self.entries {
                        if !current.children[index].children.is_empty() {
                            self.left_dirs.push(index);
                        }
                    }
                }
            }
            self.key = Some(key);
        }

        let wanted = tree.selected_id();
        if self.selected_id.as_deref() != wanted {
            self.selected_id = wanted.map(str::to_owned);
            self.selected_child = wanted.and_then(|id| {
                let current = tree.current_node()?;
                self.entries
                    .iter()
                    .copied()
                    .find(|&index| current.children[index].id == id)
            });
        }
    }

    fn set_selected_child(&mut self, child_index: usize, id: String) {
        self.selected_id = Some(id);
        self.selected_child = Some(child_index);
    }
}

fn is_synthetic_free_space(id: &str) -> bool {
    id.starts_with("orbment:free-space:")
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct DirectoryColumns {
    left_width: Option<f32>,
    center_width: f32,
    right_width: Option<f32>,
}

fn directory_column_layout(available_width: f32) -> DirectoryColumns {
    if available_width >= 820.0 {
        let left = (available_width * 0.21).clamp(176.0, 220.0);
        let right = (available_width * 0.24).clamp(216.0, 264.0);
        let center = (available_width - left - right - DIR_COL_GAP * 2.0).max(320.0);
        DirectoryColumns {
            left_width: Some(left),
            center_width: center,
            right_width: Some(right),
        }
    } else if available_width >= 600.0 {
        let left = (available_width * 0.27).clamp(164.0, 196.0);
        let center = (available_width - left - DIR_COL_GAP).max(320.0);
        DirectoryColumns {
            left_width: Some(left),
            center_width: center,
            right_width: None,
        }
    } else {
        DirectoryColumns {
            left_width: None,
            center_width: available_width.max(200.0),
            right_width: None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SizeCompareColumns {
    name: egui::Rect,
    bar: egui::Rect,
    size: egui::Rect,
}

fn size_compare_columns(content: egui::Rect, size_col_width: f32) -> SizeCompareColumns {
    let total_w = content.width().max(1.0);
    let size_w = size_col_width.min(total_w * 0.44);
    let gap_right = if total_w >= 360.0 { 10.0 } else { 6.0 };
    let gap_left = if total_w >= 360.0 { 12.0 } else { 8.0 };
    let bar_w = if total_w >= 460.0 {
        (total_w * 0.28).clamp(112.0, 210.0)
    } else if total_w >= 300.0 {
        (total_w * 0.25).clamp(64.0, 112.0)
    } else {
        (total_w * 0.20).clamp(40.0, 64.0)
    };
    let size_left = (content.right() - size_w).max(content.left());
    let bar_right = (size_left - gap_right).max(content.left());
    let bar_left = (bar_right - bar_w).max(content.left());
    let name_right = (bar_left - gap_left).max(content.left());
    SizeCompareColumns {
        name: egui::Rect::from_min_max(content.min, egui::pos2(name_right, content.bottom())),
        bar: egui::Rect::from_min_max(
            egui::pos2(bar_left, content.top()),
            egui::pos2(bar_right, content.bottom()),
        ),
        size: egui::Rect::from_min_max(egui::pos2(size_left, content.top()), content.max),
    }
}

fn linear_bar_width(value: u64, max_bytes: u64, track_width: f32) -> f32 {
    if value == 0 || max_bytes == 0 || track_width <= 0.0 {
        return 0.0;
    }
    let ratio = (value as f64 / max_bytes as f64).clamp(0.0, 1.0) as f32;
    (track_width * ratio).clamp(2.0_f32.min(track_width), track_width)
}

fn format_gib_ruler_tick(value: u64) -> String {
    if value == 0 {
        return "0 GiB".to_owned();
    }
    let gib = value as f64 / GIB_F64;
    if gib >= 100.0 {
        format!("{gib:.0} GiB")
    } else if gib >= 10.0 {
        format!("{gib:.1} GiB")
    } else if gib >= 0.01 {
        format!("{gib:.2} GiB")
    } else {
        "<0.01 GiB".to_owned()
    }
}

enum DirAction {
    Up,
    IntoChild(usize),
    Sibling(usize),
    Select(usize, String),
    File(FileToolsAction),
    CopyPath(String),
}

pub(crate) struct DiskPanel {
    pub page: String,
    state: SharedFileToolsState,
    tree: NestedTreemap,
    view_mode: DiskViewMode,
    dir_cache: DirectoryIndexCache,
    copied_path: Option<String>,
    revision: Option<u64>,
    target: String,
    last_target: String,
    last_scope_path: String,
    selected_file: Option<String>,
    filter: String,
    pending_filter: Option<PendingDiskFilter>,
    requested_scope: Option<DiskScopeRequest>,
    show_drives: bool,
    lock_path: String,
    confirmation: Option<FileToolsAction>,
    config: DiskAnalyzerConfig,
}
impl DiskPanel {
    pub fn new(
        page: &str,
        state: SharedFileToolsState,
        config: DiskAnalyzerConfig,
        context: egui::Context,
    ) -> Self {
        let mut tree = NestedTreemap::new(context);
        tree.configure_disk(&config);
        Self {
            page: page.into(),
            state,
            tree,
            view_mode: DiskViewMode::Treemap,
            dir_cache: DirectoryIndexCache::default(),
            copied_path: None,
            revision: None,
            target: String::new(),
            last_target: String::new(),
            last_scope_path: String::new(),
            selected_file: None,
            filter: String::new(),
            pending_filter: None,
            requested_scope: None,
            show_drives: false,
            lock_path: String::new(),
            confirmation: None,
            config,
        }
    }
    pub fn set_page(&mut self, page: &str) {
        if page != self.page {
            self.show_drives = false;
            if page == "disk_analysis" && self.view_mode == DiskViewMode::Treemap {
                self.tree.refresh_if_empty();
            }
        }
        self.page = page.into();
    }
    fn update_report(&mut self, report: &SharedDiskReport) {
        self.target = report.target.clone();
        self.requested_scope = None;
        if report.target != self.last_target {
            self.tree.set_root(report.treemap.clone());
            self.dir_cache.clear();
            self.copied_path = None;
            self.last_target = report.target.clone();
            self.last_scope_path = report.target.clone();
            self.selected_file = None;
            self.pending_filter = None;
            self.show_drives = false;
        } else {
            self.tree.update_root(report.treemap.clone());
        }
    }
    fn flush_pending_filter(
        &mut self,
        ui: &egui::Ui,
        report: Option<&SharedDiskReport>,
        immediate: bool,
        events: &mut Vec<SettingsEvent>,
    ) {
        let Some(report) = report else {
            self.pending_filter = None;
            return;
        };
        let Some(pending) = self.pending_filter.take() else {
            return;
        };
        if pending.target != report.target {
            return;
        }
        let now = ui.input(|input| input.time);
        if immediate || now >= pending.due_at {
            emit(
                events,
                FileToolsAction::FilterDisk {
                    target: pending.target,
                    filter: pending.filter,
                },
            );
        } else {
            let remaining = (pending.due_at - now).clamp(0.0, DISK_FILTER_DEBOUNCE.as_secs_f64());
            self.pending_filter = Some(pending);
            ui.ctx()
                .request_repaint_after(Duration::from_secs_f64(remaining));
        }
    }
    pub fn sync_config(&mut self, config: DiskAnalyzerConfig) {
        if self.config.show_allocated_size != config.show_allocated_size
            || self.config.max_top_files != config.max_top_files
        {
            self.requested_scope = None;
        }
        self.tree.configure_disk(&config);
        self.config = config;
    }
    fn shows_d2d_canvas(&self) -> bool {
        self.page == "disk_analysis"
            && self.view_mode == DiskViewMode::Treemap
            && self.confirmation.is_none()
            && !self.show_drives
    }
    pub fn canvas(&self, graphics: Rc<D2dContext>) -> Option<(egui::Rect, CanvasPainter)> {
        if self.shows_d2d_canvas() {
            self.tree.canvas(graphics)
        } else {
            None
        }
    }
    fn start_drive_analysis(&mut self, root: &str, events: &mut Vec<SettingsEvent>) {
        self.target = root.to_owned();
        self.pending_filter = None;
        self.requested_scope = None;
        self.show_drives = false;
        emit(
            events,
            FileToolsAction::Analyze {
                target: root.to_owned(),
                filter: self.filter.clone(),
            },
        );
    }
    fn current_scope(&self, report: &SharedDiskReport) -> String {
        self.tree
            .current_path()
            .filter(|path| !path.is_empty())
            .unwrap_or(report.target.as_str())
            .to_owned()
    }
    fn resolve_scope<'a>(
        &mut self,
        state: &'a FileToolsState,
        report: &'a SharedDiskReport,
        current_scope: &str,
        events: &mut Vec<SettingsEvent>,
    ) -> Option<ResolvedScope<'a>> {
        if self.pending_filter.is_some() || self.filter != state.disk_filter {
            return None;
        }
        let is_drilled = !same_scope_path(current_scope, &report.target);
        let config_matches_report = state
            .disk_show_allocated
            .is_none_or(|value| value == self.config.show_allocated_size)
            && state
                .disk_max_top_files
                .is_none_or(|value| value == self.config.max_top_files);
        let needs_scope = is_drilled || !self.filter.trim().is_empty() || !config_matches_report;
        if !needs_scope {
            self.requested_scope = None;
            return Some(ResolvedScope {
                top_files: &report.top_files,
                extensions: &report.extensions,
                logical_total: report.logical_size,
                allocated_total: report.allocated_size,
                matched_files: report.file_count,
            });
        }
        let wanted = DiskScopeRequest {
            disk_revision: state.disk_revision,
            root_target: normalized_scope_key(&report.target),
            scope_target: normalized_scope_key(current_scope),
            filter: self.filter.clone(),
            show_allocated_size: self.config.show_allocated_size,
            max_top_files: self.config.max_top_files,
        };
        if let Some(summary) = state.disk_scope.as_ref().filter(|summary| {
            state.disk_scope_revision == wanted.disk_revision
                && normalized_scope_key(&summary.root_target) == wanted.root_target
                && normalized_scope_key(&summary.scope_target) == wanted.scope_target
                && state.disk_scope_filter == wanted.filter
                && state.disk_scope_show_allocated == wanted.show_allocated_size
                && state.disk_scope_max_top_files == wanted.max_top_files
        }) {
            return Some(ResolvedScope {
                top_files: &summary.top_files,
                extensions: &summary.extensions,
                logical_total: summary.matched_logical_size,
                allocated_total: summary.matched_allocated_size,
                matched_files: summary.matched_file_count,
            });
        }
        if self.requested_scope.as_ref() != Some(&wanted) {
            self.requested_scope = Some(wanted);
            emit(
                events,
                FileToolsAction::ScopeDisk {
                    target: report.target.clone(),
                    scope: current_scope.to_owned(),
                    filter: self.filter.clone(),
                    revision: state.disk_revision,
                },
            );
        }
        None
    }
    fn draw_drives_home(
        &mut self,
        ui: &mut egui::Ui,
        state: &FileToolsState,
        active_target: Option<&str>,
        events: &mut Vec<SettingsEvent>,
    ) {
        let mut clicked_drive = None;
        egui::ScrollArea::vertical()
            .id_salt("disk_local_drives")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                theme::page_content_frame().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(theme::strong(ui, tr("file_tools.drives_title"), 15.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if active_target.is_some()
                                && ui
                                    .add(
                                        theme::secondary_button(tr("file_tools.drives_back"))
                                            .icon(IconKind::Back),
                                    )
                                    .clicked()
                            {
                                self.show_drives = false;
                            }
                            if ui
                                .add_enabled(
                                    !state.busy,
                                    theme::secondary_button(tr("file_tools.drives_refresh"))
                                        .icon(IconKind::Refresh),
                                )
                                .clicked()
                            {
                                emit(events, FileToolsAction::RefreshDrives);
                            }
                        });
                    });
                    ui.add_space(10.0);
                    let Some(drives) = state.disk_drives.as_deref() else {
                        if state.busy {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(theme::muted(tr("file_tools.drives_loading")));
                            });
                        } else {
                            theme::callout(ui, Tone::Info, tr("file_tools.scan_hint"));
                        }
                        return;
                    };
                    if drives.is_empty() {
                        theme::callout(ui, Tone::Info, tr("file_tools.no_fixed_drives"));
                        return;
                    }
                    const GAP: f32 = 12.0;
                    let available = ui.available_width().max(180.0);
                    let columns = match (drive_grid_columns(available), drives.len()) {
                        (3, 4) => 2,
                        (n, count) => n.min(count).max(1),
                    };
                    let card_width = ((available - GAP * (columns.saturating_sub(1) as f32))
                        / columns as f32)
                        .max(160.0);
                    ui.spacing_mut().item_spacing = egui::vec2(GAP, GAP);
                    for row in drives.chunks(columns) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = GAP;
                            for drive in row {
                                let active = active_target
                                    .is_some_and(|target| same_scope_path(target, &drive.root));
                                let response = drive_card(
                                    ui,
                                    drive,
                                    card_width,
                                    &self.config.display_unit,
                                    active,
                                    !state.busy,
                                );
                                if response.clicked() && !state.busy {
                                    clicked_drive = Some(drive.root.clone());
                                }
                            }
                        });
                    }
                });
            });
        if let Some(root) = clicked_drive {
            self.start_drive_analysis(&root, events);
        }
    }
    fn draw_scope_bar(
        &self,
        ui: &mut egui::Ui,
        scope_path: &str,
        is_drilled: bool,
        resolved: Option<&ResolvedScope<'_>>,
    ) -> bool {
        let mut back_to_root = false;
        theme::page_content_frame().show(ui, |ui| {
            egui::Frame::new()
                .fill(theme::NAV_BG)
                .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        theme::icon(
                            ui,
                            IconKind::Folder,
                            if is_drilled {
                                theme::ACCENT
                            } else {
                                theme::TEXT_MUTED
                            },
                        );
                        ui.label(theme::faint(tr("file_tools.scope_label")));
                        let right_reserve = if is_drilled { 126.0 } else { 0.0 };
                        let path_max = (ui.available_width() - right_reserve).max(96.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(path_max, 22.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.add(
                                    egui::Label::new(theme::strong(ui, scope_path, 13.0))
                                        .truncate(),
                                )
                                .on_hover_text(scope_path);
                                if !self.filter.trim().is_empty() {
                                    theme::pill(
                                        ui,
                                        format!(
                                            "{}: {}",
                                            tr("file_tools.scope_filter_tag"),
                                            self.filter.trim()
                                        ),
                                        theme::ACCENT_LIGHT,
                                        theme::ACCENT_SOFT,
                                    );
                                }
                                if let Some(summary) = resolved {
                                    let bytes = if self.config.show_allocated_size {
                                        summary.allocated_total
                                    } else {
                                        summary.logical_total
                                    };
                                    ui.add(
                                        egui::Label::new(theme::muted(format!(
                                            "{} {} · {}",
                                            summary.matched_files,
                                            tr("file_tools.files"),
                                            self.size(bytes),
                                        )))
                                        .truncate(),
                                    );
                                }
                            },
                        );
                        if is_drilled {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add(
                                            theme::secondary_button(tr(
                                                "file_tools.scope_back_root",
                                            ))
                                            .icon(IconKind::Back),
                                        )
                                        .clicked()
                                    {
                                        back_to_root = true;
                                    }
                                },
                            );
                        }
                    });
                });
        });
        back_to_root
    }
    pub fn draw(&mut self, ui: &mut egui::Ui, events: &mut Vec<SettingsEvent>) {
        let shared = self.state.clone();
        let Ok(state) = shared.lock() else {
            theme::page_content_frame().show(ui, |ui| {
                theme::callout(ui, Tone::Danger, tr("file_tools.state_error"));
            });
            return;
        };
        if self.revision != Some(state.disk_revision) {
            if let Some(report) = &state.disk {
                self.update_report(report);
            } else {
                self.dir_cache.clear();
                self.copied_path = None;
                self.pending_filter = None;
                self.requested_scope = None;
                self.show_drives = false;
            }
            self.revision = Some(state.disk_revision);
        }
        if let Some(error) = &state.error {
            theme::page_content_frame().show(ui, |ui| {
                theme::callout(ui, Tone::Danger, error);
            });
        }
        if let Some(action) = self.confirmation.clone() {
            self.flush_pending_filter(ui, state.disk.as_ref(), true, events);
            theme::page_content_frame().show(ui, |ui| {
                confirm(ui, &action, &mut self.confirmation, events);
            });
            return;
        }
        if self.page == "file_unlock" {
            self.flush_pending_filter(ui, state.disk.as_ref(), true, events);
            theme::page_content_frame().show(ui, |ui| {
                lock_toolbar(ui, &mut self.lock_path, state.busy, events);
            });
            lock_rows(ui, &state, &mut self.confirmation, events);
            return;
        }
        let page = self.page.clone();
        let Some(report) = &state.disk else {
            self.draw_compact_scan_bar(ui, &state, events);
            ui.add_space(2.0);
            self.pending_filter = None;
            self.requested_scope = None;
            self.draw_drives_home(ui, &state, None, events);
            return;
        };
        if self.show_drives {
            self.draw_compact_scan_bar(ui, &state, events);
            ui.add_space(2.0);
            self.flush_pending_filter(ui, Some(report), true, events);
            self.draw_drives_home(ui, &state, Some(&report.target), events);
            return;
        }
        if page != "disk_analysis" {
            self.draw_compact_scan_bar(ui, &state, events);
            ui.add_space(2.0);
            self.flush_pending_filter(ui, Some(report), true, events);
        }
        match page.as_str() {
            "disk_analysis" => {
                self.draw_disk_analysis_topbar(ui, &state, report, events);
                ui.add_space(4.0);
                match self.view_mode {
                    DiskViewMode::Treemap => {
                        let treemap_events = theme::page_content_frame()
                            .show(ui, |ui| {
                                let status_h = 22.0;
                                let canvas_h = (ui.available_height() - status_h - 4.0).max(180.0);
                                let emitted = ui
                                    .allocate_ui_with_layout(
                                        egui::vec2(ui.available_width().max(1.0), canvas_h),
                                        egui::Layout::top_down(egui::Align::LEFT),
                                        |ui| self.tree.draw_canvas_only(ui),
                                    )
                                    .inner;
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    if let Some((label, size)) = self.tree.selected_summary() {
                                        theme::pill(ui, "●", SIZE_BAR_TEAL, WARM_ROW_SELECTED);
                                        ui.add(
                                            egui::Label::new(theme::strong(ui, label, 12.5))
                                                .truncate(),
                                        );
                                        ui.label(theme::muted(self.size(size)));
                                    } else {
                                        ui.add(
                                            egui::Label::new(theme::faint(tr(
                                                "file_tools.tree_help",
                                            )))
                                            .truncate(),
                                        );
                                    }
                                });
                                emitted
                            })
                            .inner;
                        for event in treemap_events {
                            if let TreemapEvent::FileAction(action) = event {
                                self.dispatch(action, events);
                            }
                        }
                    }
                    DiskViewMode::Directory => {
                        theme::page_content_frame().show(ui, |ui| {
                            self.draw_directory_view(ui, events);
                        });
                    }
                }
            }
            "disk_top_files" => {
                let mut current_scope = self.current_scope(report);
                if !same_scope_path(&self.last_scope_path, &current_scope) {
                    self.last_scope_path = current_scope.clone();
                    self.selected_file = None;
                }
                let is_drilled = !same_scope_path(&current_scope, &report.target);
                let mut resolved = self.resolve_scope(&state, report, &current_scope, events);
                if self.draw_scope_bar(ui, &current_scope, is_drilled, resolved.as_ref()) {
                    self.tree.set_root(report.treemap.clone());
                    self.selected_file = None;
                    self.requested_scope = None;
                    current_scope = report.target.clone();
                    self.last_scope_path = current_scope.clone();
                    resolved = self.resolve_scope(&state, report, &current_scope, events);
                }
                ui.add_space(4.0);
                theme::page_content_frame().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !state.busy,
                                theme::secondary_button(tr("file_tools.find_duplicates")),
                            )
                            .clicked()
                        {
                            emit(events, FileToolsAction::Duplicates);
                        }
                        ui.label(theme::faint(tr("file_tools.duplicates_hint")));
                    });
                });
                let start = events.len();
                if !state.duplicates.is_empty() {
                    egui::CollapsingHeader::new(tr("file_tools.find_duplicates"))
                        .default_open(true)
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("disk_duplicates")
                                .max_height(160.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    theme::page_content_frame().show(ui, |ui| {
                                        for (index, group) in state.duplicates.iter().enumerate() {
                                            ui.label(theme::muted(format!(
                                                "{} {} · {}",
                                                tr("file_tools.duplicate_group"),
                                                index + 1,
                                                group.len()
                                            )));
                                            for path in group {
                                                let response = ui
                                                    .add(
                                                        egui::Label::new(theme::muted(path))
                                                            .truncate()
                                                            .sense(egui::Sense::click()),
                                                    )
                                                    .on_hover_text(path);
                                                response.context_menu(|ui| {
                                                    path_menu(
                                                        ui,
                                                        path,
                                                        events,
                                                        &mut self.confirmation,
                                                    )
                                                });
                                            }
                                        }
                                    });
                                });
                        });
                }
                let Some(scope) = resolved else {
                    if state.error.is_none() || state.busy {
                        theme::page_content_frame().show(ui, |ui| {
                            ui.add_space(16.0);
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(theme::muted(tr("file_tools.scope_loading")));
                            });
                        });
                    }
                    return;
                };
                if scope.top_files.is_empty() {
                    theme::page_content_frame().show(ui, |ui| {
                        ui.add_space(6.0);
                        theme::callout(ui, Tone::Info, tr("file_tools.scope_empty"));
                    });
                    return;
                }
                let max_bytes = scope
                    .top_files
                    .iter()
                    .map(|entry| {
                        if self.config.show_allocated_size {
                            entry.allocated_size
                        } else {
                            entry.logical_size
                        }
                    })
                    .max()
                    .unwrap_or(0);
                let count_meta =
                    format!("{} {}", scope.top_files.len(), tr("file_tools.item_unit"));
                theme::page_content_frame().show(ui, |ui| {
                    egui::Frame::new()
                        .fill(WARM_SURFACE)
                        .stroke(theme::stroke(1.0, WARM_DIVIDER))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::ZERO)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 0.0;
                            draw_size_compare_header(
                                ui,
                                &tr("file_tools.col_file"),
                                Some(&count_meta),
                                max_bytes,
                                TOP_FILE_SIZE_COL_WIDTH,
                            );
                            egui::ScrollArea::vertical()
                                .id_salt(("disk_top_files", &current_scope))
                                .auto_shrink([false, false])
                                .show_rows(
                                    ui,
                                    DISK_ROW_HEIGHT,
                                    scope.top_files.len(),
                                    |ui, rows| {
                                        ui.spacing_mut().item_spacing.y = 0.0;
                                        for index in rows {
                                            let entry = &scope.top_files[index];
                                            let response = disk_file_row_with_mode(
                                                ui,
                                                entry,
                                                index + 1,
                                                max_bytes,
                                                &self.config.display_unit,
                                                self.selected_file.as_deref() == Some(&entry.path),
                                                self.config.show_allocated_size,
                                            );
                                            if response.clicked() || response.secondary_clicked() {
                                                self.selected_file = Some(entry.path.clone());
                                            }
                                            if response.double_clicked() {
                                                emit(
                                                    events,
                                                    FileToolsAction::Open {
                                                        path: entry.path.clone(),
                                                    },
                                                );
                                            }
                                            response.context_menu(|ui| {
                                                path_menu(
                                                    ui,
                                                    &entry.path,
                                                    events,
                                                    &mut self.confirmation,
                                                )
                                            });
                                        }
                                    },
                                );
                        });
                });
                if let Some(path) = events[start..].iter().find_map(|event| match event {
                    SettingsEvent::FileTools(FileToolsAction::QueryLocks { path }) => {
                        Some(path.clone())
                    }
                    _ => None,
                }) {
                    self.lock_path = path;
                    self.page = "file_unlock".into();
                }
            }
            _ => {
                let mut current_scope = self.current_scope(report);
                if !same_scope_path(&self.last_scope_path, &current_scope) {
                    self.last_scope_path = current_scope.clone();
                    self.selected_file = None;
                }
                let is_drilled = !same_scope_path(&current_scope, &report.target);
                let mut resolved = self.resolve_scope(&state, report, &current_scope, events);
                if self.draw_scope_bar(ui, &current_scope, is_drilled, resolved.as_ref()) {
                    self.tree.set_root(report.treemap.clone());
                    self.selected_file = None;
                    self.requested_scope = None;
                    current_scope = report.target.clone();
                    self.last_scope_path = current_scope.clone();
                    resolved = self.resolve_scope(&state, report, &current_scope, events);
                }
                ui.add_space(4.0);
                let Some(scope) = resolved else {
                    if state.error.is_none() || state.busy {
                        theme::page_content_frame().show(ui, |ui| {
                            ui.add_space(16.0);
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(theme::muted(tr("file_tools.scope_loading")));
                            });
                        });
                    }
                    return;
                };
                if scope.extensions.is_empty() {
                    theme::page_content_frame().show(ui, |ui| {
                        ui.add_space(6.0);
                        theme::callout(ui, Tone::Info, tr("file_tools.scope_empty"));
                    });
                    return;
                }
                let total = if self.config.show_allocated_size {
                    scope.allocated_total
                } else {
                    scope.logical_total
                };
                egui::ScrollArea::vertical()
                    .id_salt(("disk_extensions", &current_scope))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        theme::page_content_frame().show(ui, |ui| {
                            theme::section_card(ui, None, |ui| {
                                egui::Grid::new("disk_extensions")
                                    .num_columns(5)
                                    .spacing([18.0, 8.0])
                                    .show(ui, |ui| {
                                        for key in
                                            ["extensions", "files", "logical", "allocated", "share"]
                                        {
                                            ui.label(theme::muted(tr(&format!(
                                                "file_tools.{key}"
                                            ))));
                                        }
                                        ui.end_row();
                                        for entry in scope.extensions {
                                            let color = crate::treemap::disk_color(
                                                &entry.extension,
                                                &self.config.palette_colors,
                                            );
                                            ui.horizontal(|ui| {
                                                let (dot, _) = ui.allocate_exact_size(
                                                    egui::vec2(10.0, 10.0),
                                                    egui::Sense::hover(),
                                                );
                                                ui.painter().rect_filled(
                                                    dot,
                                                    3,
                                                    egui::Color32::from_rgb(
                                                        color[0], color[1], color[2],
                                                    ),
                                                );
                                                ui.label(if entry.extension.is_empty() {
                                                    tr("file_tools.no_extension")
                                                } else {
                                                    entry.extension.clone()
                                                });
                                            });
                                            ui.label(theme::muted(entry.file_count.to_string()));
                                            ui.label(theme::muted(self.size(entry.logical_size)));
                                            ui.label(theme::muted(self.size(entry.allocated_size)));
                                            let value = if self.config.show_allocated_size {
                                                entry.allocated_size
                                            } else {
                                                entry.logical_size
                                            };
                                            ui.label(theme::muted(format!(
                                                "{:.1}%",
                                                value as f64 * 100.0 / total.max(1) as f64
                                            )));
                                            ui.end_row();
                                        }
                                    });
                            });
                        });
                    });
            }
        }
        if page == "disk_analysis" {
            self.flush_pending_filter(ui, Some(report), false, events);
        }
    }
    fn draw_compact_scan_bar(
        &mut self,
        ui: &mut egui::Ui,
        state: &FileToolsState,
        events: &mut Vec<SettingsEvent>,
    ) {
        theme::page_content_frame().show(ui, |ui| {
            egui::Frame::new()
                .fill(WARM_SURFACE)
                .stroke(theme::stroke(1.0, WARM_DIVIDER))
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let reserve = if state.disk.is_some() { 330.0 } else { 225.0 };
                        ui.add(
                            egui::TextEdit::singleline(&mut self.target)
                                .hint_text(tr("file_tools.target_hint"))
                                .margin(egui::Margin::symmetric(10, 6))
                                .desired_width((ui.available_width() - reserve).max(120.0)),
                        );
                        if ui
                            .add(theme::secondary_button("浏览…").icon(IconKind::Folder))
                            .clicked()
                            && let Some(path) = theme::pick_folder_dialog(Some(&self.target))
                        {
                            self.target = path;
                        }
                        if ui
                            .add_enabled(
                                !state.busy && !self.target.trim().is_empty(),
                                theme::primary_button(tr("file_tools.start_scan"))
                                    .icon(IconKind::Play),
                            )
                            .clicked()
                        {
                            self.pending_filter = None;
                            self.requested_scope = None;
                            self.show_drives = false;
                            emit(
                                events,
                                FileToolsAction::Analyze {
                                    target: self.target.trim().into(),
                                    filter: self.filter.clone(),
                                },
                            );
                        }
                        if state.disk.is_some() {
                            let drives_button = theme::IconButton::new(
                                if self.show_drives {
                                    theme::ButtonKind::ChipSelected
                                } else {
                                    theme::ButtonKind::Secondary
                                },
                                tr("file_tools.drives_button"),
                            )
                            .icon(IconKind::Folder);
                            if ui.add(drives_button).clicked() {
                                self.show_drives = !self.show_drives;
                                if self.show_drives && state.disk_drives.is_none() {
                                    emit(events, FileToolsAction::RefreshDrives);
                                }
                            }
                        }
                        if state.busy {
                            ui.spinner();
                        }
                    });
                });
        });
    }
    fn draw_disk_analysis_topbar(
        &mut self,
        ui: &mut egui::Ui,
        state: &FileToolsState,
        report: &SharedDiskReport,
        events: &mut Vec<SettingsEvent>,
    ) {
        let mut nav_target: Option<usize> = None;
        let mut go_up = false;
        let mut next_depth = None;
        let mut next_mode = self.view_mode;

        theme::page_content_frame().show(ui, |ui| {
            egui::Frame::new()
                .fill(WARM_SURFACE)
                .stroke(theme::stroke(1.0, WARM_DIVIDER))
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let total_width = ui.available_width().max(1.0);
                    let right_reserve = if self.view_mode == DiskViewMode::Treemap {
                        226.0
                    } else {
                        144.0
                    };
                    let nav_width = (total_width - right_reserve - 12.).max(105.0);

                    // Row 1: Current path navigation (up + breadcrumbs) + mode toggle (方格 / 目录).
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.allocate_ui_with_layout(
                            egui::vec2(nav_width, 28.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                ui.set_width(nav_width);
                                let can_up = self.tree.nav_depth() > 0;
                                let up_btn = egui::Button::new(
                                    RichText::new(format!("↑ {}", tr("file_tools.nav_up")))
                                        .size(12.0)
                                        .color(if can_up {
                                            theme::TEXT
                                        } else {
                                            theme::TEXT_FAINT
                                        }),
                                )
                                .fill(WARM_PANEL_BG)
                                .stroke(theme::stroke(1.0, WARM_DIVIDER))
                                .corner_radius(6)
                                .min_size(egui::vec2(0.0, 24.0));
                                if ui.add_enabled(can_up, up_btn).clicked() {
                                    go_up = true;
                                }

                                let crumbs = self.tree.nav_breadcrumbs();
                                let full_path = self
                                    .tree
                                    .current_path()
                                    .unwrap_or(report.target.as_str())
                                    .to_owned();
                                let collapsed = crumbs.len() > 4;
                                for (idx, &(depth, label)) in crumbs.iter().enumerate() {
                                    if collapsed && idx > 0 && idx < crumbs.len() - 2 {
                                        if idx == 1 {
                                            ui.label(theme::faint("›"));
                                            ui.label(theme::faint("…"))
                                                .on_hover_text(full_path.as_str());
                                        }
                                        continue;
                                    }
                                    if idx > 0 {
                                        ui.label(theme::faint("›"));
                                    }
                                    let is_last = idx + 1 == crumbs.len();
                                    let crumb_btn = egui::Button::new(
                                        RichText::new(
                                            if label.chars().count()
                                                > (nav_width / (crumbs.len().min(4) as f32 * 13.))
                                                    .max(5.)
                                                    as usize
                                            {
                                                let limit = (nav_width
                                                    / (crumbs.len().min(4) as f32 * 13.))
                                                    .max(5.)
                                                    as usize;
                                                format!(
                                                    "{}…",
                                                    label
                                                        .chars()
                                                        .take(limit - 2)
                                                        .collect::<String>()
                                                )
                                            } else {
                                                label.to_string()
                                            },
                                        )
                                        .size(12.0)
                                        .color(
                                            if is_last {
                                                theme::TEXT
                                            } else {
                                                theme::TEXT_MUTED
                                            },
                                        ),
                                    )
                                    .fill(if is_last {
                                        WARM_ROW_SELECTED
                                    } else {
                                        WARM_PANEL_BG
                                    })
                                    .stroke(theme::stroke(
                                        1.0,
                                        if is_last {
                                            WARM_SELECTED_BORDER
                                        } else {
                                            WARM_DIVIDER
                                        },
                                    ))
                                    .corner_radius(10)
                                    .min_size(egui::vec2(0.0, 24.0));
                                    if ui
                                        .add(crumb_btn)
                                        .on_hover_text(full_path.as_str())
                                        .clicked()
                                        && !is_last
                                    {
                                        nav_target = Some(depth);
                                    }
                                }
                                if ui.available_size_before_wrap().x > 154.
                                    && let Some(current) = self.tree.current_node()
                                {
                                    let summary =
                                        if self.tree.nav_depth() == 0 && self.filter.is_empty() {
                                            format!(
                                                "{} 个文件 · {} 个目录",
                                                report.file_count, report.directory_count
                                            )
                                        } else {
                                            format!(
                                                "{} 项 · {}",
                                                current.children.len(),
                                                self.size(current.bytes)
                                            )
                                        };
                                    ui.add(egui::Label::new(theme::faint(summary)).truncate())
                                        .on_hover_text(format!(
                                            "分析范围　{}\n实际分配　{}\n逻辑大小　{}",
                                            report.target,
                                            self.size(report.allocated_size),
                                            self.size(report.logical_size)
                                        ));
                                }
                            },
                        );

                        if self.view_mode == DiskViewMode::Treemap {
                            let depth = self.tree.depth();
                            let step = |text: &str| {
                                egui::Button::new(RichText::new(text).size(14.).color(theme::TEXT))
                                    .fill(WARM_PANEL_BG)
                                    .stroke(theme::stroke(1., WARM_DIVIDER))
                                    .min_size(egui::vec2(22., 24.))
                            };
                            if ui.add_enabled(depth > 1, step("−")).clicked() {
                                next_depth = Some(depth - 1);
                            }
                            ui.label(
                                RichText::new(depth.to_string())
                                    .size(12.)
                                    .color(theme::TEXT),
                            )
                            .on_hover_text(tr("analyzer.depth"));
                            if ui.add_enabled(depth < 8, step("+")).clicked() {
                                next_depth = Some(depth + 1);
                            }
                            ui.add_space(6.);
                        }
                        for (kind, label) in [
                            (DiskViewMode::Treemap, "file_tools.view_treemap"),
                            (DiskViewMode::Directory, "file_tools.view_directory"),
                        ] {
                            if mode_segment_button(ui, kind, &tr(label), self.view_mode == kind)
                                .clicked()
                            {
                                next_mode = kind;
                            }
                        }
                    });
                    ui.add_space(5.0);

                    // Row 2: Shared filter + compact target/scan/drives actions + inline summary.
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let filter_width = (total_width * 0.24).clamp(150.0, 220.0);
                        if theme::search_field(
                            ui,
                            &mut self.filter,
                            &tr("file_tools.filter"),
                            filter_width,
                            28.0,
                        )
                        .changed()
                        {
                            self.tree.set_filter(self.filter.clone());
                            self.pending_filter = Some(PendingDiskFilter {
                                target: report.target.clone(),
                                filter: self.filter.clone(),
                                due_at: ui.input(|input| input.time)
                                    + DISK_FILTER_DEBOUNCE.as_secs_f64(),
                            });
                        }

                        let target_width = (ui.available_width() - 320.0).clamp(110.0, 260.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.target)
                                .hint_text(tr("file_tools.target_hint"))
                                .margin(egui::Margin::symmetric(8, 5))
                                .desired_width(target_width),
                        );
                        if ui
                            .add(theme::secondary_button("浏览…").icon(IconKind::Folder))
                            .clicked()
                            && let Some(path) = theme::pick_folder_dialog(Some(&self.target))
                        {
                            self.target = path;
                        }
                        if ui
                            .add_enabled(
                                !state.busy && !self.target.trim().is_empty(),
                                theme::primary_button(tr("file_tools.start_scan"))
                                    .icon(IconKind::Play),
                            )
                            .clicked()
                        {
                            self.pending_filter = None;
                            self.requested_scope = None;
                            self.show_drives = false;
                            emit(
                                events,
                                FileToolsAction::Analyze {
                                    target: self.target.trim().into(),
                                    filter: self.filter.clone(),
                                },
                            );
                        }
                        if ui
                            .add(
                                theme::secondary_button(tr("file_tools.drives_button"))
                                    .icon(IconKind::Folder),
                            )
                            .clicked()
                        {
                            self.show_drives = true;
                            if state.disk_drives.is_none() {
                                emit(events, FileToolsAction::RefreshDrives);
                            }
                        }
                        if state.busy {
                            ui.spinner();
                        }
                    });
                });
        });

        if go_up {
            self.tree.navigate_up();
            self.copied_path = None;
        } else if let Some(depth) = nav_target {
            self.tree.navigate_to_depth(depth);
            self.copied_path = None;
        }
        if let Some(depth) = next_depth {
            self.tree.set_depth(depth);
        }
        if next_mode != self.view_mode {
            self.view_mode = next_mode;
            if next_mode == DiskViewMode::Treemap {
                self.tree.refresh_if_empty();
            } else {
                self.dir_cache.sync(&self.tree);
            }
        }
    }
    fn draw_directory_view(&mut self, ui: &mut egui::Ui, events: &mut Vec<SettingsEvent>) {
        self.dir_cache.sync(&self.tree);
        let available_width = ui.available_width().max(1.0);
        let available_height = ui.available_height().max(220.0);
        let cols = directory_column_layout(available_width);
        let (panel_rect, _) = ui.allocate_exact_size(
            egui::vec2(available_width, available_height),
            egui::Sense::hover(),
        );

        let mut actions = Vec::new();
        {
            let Some(current) = self.tree.current_node() else {
                return;
            };
            let parent = self.tree.parent_node();
            let selected_id = self.tree.selected_id();
            let selected_child = self.dir_cache.selected_child;
            let selected_entry = selected_child.and_then(|idx| current.children.get(idx));
            let unit = self.config.display_unit.as_str();
            let copied_path = self.copied_path.as_deref();

            let mut cursor_x = panel_rect.left();

            if let Some(left_w) = cols.left_width {
                let left_rect = egui::Rect::from_min_size(
                    egui::pos2(cursor_x, panel_rect.top()),
                    egui::vec2(left_w, panel_rect.height()),
                );
                cursor_x = left_rect.right() + DIR_COL_GAP;
                ui.painter().rect(
                    left_rect,
                    8,
                    WARM_PANEL_BG,
                    theme::stroke(1.0, WARM_DIVIDER),
                    egui::StrokeKind::Inside,
                );
                let inner = left_rect.shrink(1.0);
                let mut left_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(inner)
                        .layout(egui::Layout::top_down(egui::Align::LEFT)),
                );
                left_ui.set_clip_rect(inner.intersect(ui.clip_rect()));
                left_ui.spacing_mut().item_spacing.y = 0.0;

                // Left column header.
                let (hdr_rect, _) = left_ui.allocate_exact_size(
                    egui::vec2(inner.width(), DIR_HEADER_HEIGHT),
                    egui::Sense::hover(),
                );
                left_ui.painter().rect_filled(hdr_rect, 0, WARM_HEADER_BG);
                left_ui.painter().line_segment(
                    [
                        egui::pos2(hdr_rect.left(), hdr_rect.bottom() - 0.5),
                        egui::pos2(hdr_rect.right(), hdr_rect.bottom() - 0.5),
                    ],
                    theme::stroke(1.0, WARM_DIVIDER),
                );
                let hdr_inner = hdr_rect.shrink2(egui::vec2(10.0, 4.0));
                let mut hdr_ui = left_ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(hdr_inner)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                hdr_ui.set_clip_rect(hdr_rect.intersect(left_ui.clip_rect()));
                let header_title = if let Some(parent_node) = parent {
                    node_display_name(parent_node)
                } else {
                    tr("file_tools.dir_subfolders")
                };
                let subtitle = if self.dir_cache.left_is_parent {
                    tr("file_tools.dir_siblings")
                } else {
                    node_display_name(current)
                };
                let title_w = (hdr_inner.width()
                    - if self.dir_cache.left_is_parent {
                        28.0
                    } else {
                        0.0
                    })
                .max(40.0);
                hdr_ui.allocate_ui_with_layout(
                    egui::vec2(title_w, hdr_inner.height()),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.add(egui::Label::new(theme::strong(ui, header_title, 12.0)).truncate());
                        ui.add(
                            egui::Label::new(
                                RichText::new(subtitle).size(10.5).color(theme::TEXT_FAINT),
                            )
                            .truncate(),
                        );
                    },
                );
                if self.dir_cache.left_is_parent {
                    hdr_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let up_small = egui::Button::new(
                            RichText::new("↑").size(12.0).color(theme::TEXT_MUTED),
                        )
                        .fill(WARM_SURFACE)
                        .stroke(theme::stroke(1.0, WARM_DIVIDER))
                        .corner_radius(5)
                        .min_size(egui::vec2(22.0, 22.0));
                        if ui
                            .add(up_small)
                            .on_hover_text(tr("file_tools.nav_up"))
                            .clicked()
                        {
                            actions.push(DirAction::Up);
                        }
                    });
                }

                let left_source = parent.unwrap_or(current);
                if self.dir_cache.left_dirs.is_empty() {
                    left_ui.add_space(16.0);
                    left_ui.vertical_centered(|ui| {
                        ui.label(theme::faint(tr("file_tools.dir_no_subfolders")));
                    });
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt(("disk_dir_left", left_source.id.as_str()))
                        .auto_shrink([false, false])
                        .show_rows(
                            &mut left_ui,
                            DIR_LEFT_ROW_HEIGHT,
                            self.dir_cache.left_dirs.len(),
                            |ui, range| {
                                ui.spacing_mut().item_spacing.y = 0.0;
                                for row_idx in range {
                                    let dir_idx = self.dir_cache.left_dirs[row_idx];
                                    let dir = &left_source.children[dir_idx];
                                    let active =
                                        self.dir_cache.left_is_parent && dir.id == current.id;
                                    let response = directory_left_row(ui, dir, active, unit);
                                    if response.clicked() {
                                        if self.dir_cache.left_is_parent {
                                            actions.push(DirAction::Sibling(dir_idx));
                                        } else {
                                            actions.push(DirAction::IntoChild(dir_idx));
                                        }
                                    }
                                    response.context_menu(|ui| {
                                        dir_context_menu(
                                            ui,
                                            &dir.id,
                                            true,
                                            None,
                                            false,
                                            &mut actions,
                                        );
                                    });
                                }
                            },
                        );
                }
            }

            // Center main table.
            let center_rect = egui::Rect::from_min_size(
                egui::pos2(cursor_x, panel_rect.top()),
                egui::vec2(cols.center_width, panel_rect.height()),
            );
            cursor_x = center_rect.right() + DIR_COL_GAP;
            ui.painter().rect(
                center_rect,
                8,
                WARM_SURFACE,
                theme::stroke(1.0, WARM_DIVIDER),
                egui::StrokeKind::Inside,
            );
            let center_inner = center_rect.shrink(1.0);
            let show_bottom_strip = cols.right_width.is_none() && selected_entry.is_some();
            let bottom_strip_h = if show_bottom_strip { 32.0 } else { 0.0 };

            let header_rect = egui::Rect::from_min_size(
                center_inner.min,
                egui::vec2(center_inner.width(), DIR_HEADER_HEIGHT),
            );
            let mut center_hdr_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(header_rect)
                    .layout(egui::Layout::top_down(egui::Align::LEFT)),
            );
            center_hdr_ui.set_clip_rect(header_rect.intersect(ui.clip_rect()));
            let count_meta = format!(
                "{} {} · {} {}",
                self.dir_cache.folder_count,
                tr("file_tools.folder"),
                self.dir_cache.file_count,
                tr("file_tools.kind_file"),
            );
            draw_size_compare_header(
                &mut center_hdr_ui,
                &tr("file_tools.col_name"),
                Some(&count_meta),
                self.dir_cache.max_bytes,
                DIR_SIZE_COL_WIDTH,
            );

            let list_rect = egui::Rect::from_min_max(
                egui::pos2(center_inner.left(), header_rect.bottom()),
                egui::pos2(center_inner.right(), center_inner.bottom() - bottom_strip_h),
            );
            let mut list_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(list_rect)
                    .layout(egui::Layout::top_down(egui::Align::LEFT)),
            );
            list_ui.set_clip_rect(list_rect.intersect(ui.clip_rect()));
            list_ui.spacing_mut().item_spacing.y = 0.0;

            if self.dir_cache.entries.is_empty() {
                list_ui.add_space(24.0);
                list_ui.vertical_centered(|ui| {
                    ui.label(theme::muted(tr("file_tools.dir_empty")));
                });
            } else {
                egui::ScrollArea::vertical()
                    .id_salt(("disk_dir_main", current.id.as_str()))
                    .auto_shrink([false, false])
                    .show_rows(
                        &mut list_ui,
                        DIR_ROW_HEIGHT,
                        self.dir_cache.entries.len(),
                        |ui, range| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            for row_idx in range {
                                let child_idx = self.dir_cache.entries[row_idx];
                                let child = &current.children[child_idx];
                                let is_dir = !child.children.is_empty();
                                let is_selected = selected_id == Some(child.id.as_str());
                                let response = directory_entry_row(
                                    ui,
                                    child,
                                    is_dir,
                                    is_selected,
                                    self.dir_cache.max_bytes,
                                    unit,
                                );
                                if response.clicked() || response.secondary_clicked() {
                                    actions.push(DirAction::Select(child_idx, child.id.clone()));
                                }
                                if response.double_clicked() {
                                    if is_dir {
                                        actions.push(DirAction::IntoChild(child_idx));
                                    } else {
                                        actions.push(DirAction::File(FileToolsAction::Open {
                                            path: child.id.clone(),
                                        }));
                                    }
                                }
                                response.context_menu(|ui| {
                                    dir_context_menu(
                                        ui,
                                        &child.id,
                                        is_dir,
                                        is_dir.then_some(child_idx),
                                        self.dir_cache.left_is_parent,
                                        &mut actions,
                                    );
                                });
                            }
                        },
                    );
            }

            if show_bottom_strip
                && let (Some(entry), Some(child_idx)) = (selected_entry, selected_child)
            {
                let strip_rect = egui::Rect::from_min_max(
                    egui::pos2(center_inner.left(), list_rect.bottom()),
                    center_inner.max,
                );
                ui.painter().rect_filled(strip_rect, 0, WARM_HEADER_BG);
                ui.painter().line_segment(
                    [
                        egui::pos2(strip_rect.left(), strip_rect.top() + 0.5),
                        egui::pos2(strip_rect.right(), strip_rect.top() + 0.5),
                    ],
                    theme::stroke(1.0, WARM_DIVIDER),
                );
                let strip_inner = strip_rect.shrink2(egui::vec2(10.0, 2.0));
                let mut strip_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(strip_inner)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                strip_ui.set_clip_rect(strip_rect.intersect(ui.clip_rect()));
                strip_ui.spacing_mut().item_spacing.x = 6.0;
                let is_dir = !entry.children.is_empty();
                let info_w = (strip_inner.width() - 138.0).max(60.0);
                strip_ui.allocate_ui_with_layout(
                    egui::vec2(info_w, strip_inner.height()),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.add(
                            egui::Label::new(theme::strong(ui, node_display_name(entry), 12.0))
                                .truncate(),
                        );
                        ui.label(theme::muted(crate::treemap::display_bytes(
                            entry.bytes,
                            unit,
                        )));
                    },
                );
                strip_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(tr("file_tools.locate"))
                                    .size(11.5)
                                    .color(theme::TEXT_MUTED),
                            )
                            .fill(WARM_SURFACE)
                            .stroke(theme::stroke(1.0, WARM_DIVIDER))
                            .corner_radius(5),
                        )
                        .clicked()
                    {
                        actions.push(DirAction::File(FileToolsAction::Explorer {
                            path: entry.id.clone(),
                        }));
                    }
                    let primary_label = if is_dir {
                        tr("file_tools.detail_enter")
                    } else {
                        tr("file_tools.open")
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(primary_label).size(11.5).color(theme::TEXT),
                            )
                            .fill(WARM_ROW_SELECTED)
                            .stroke(theme::stroke(1.0, WARM_SELECTED_BORDER))
                            .corner_radius(5),
                        )
                        .clicked()
                    {
                        if is_dir {
                            actions.push(DirAction::IntoChild(child_idx));
                        } else {
                            actions.push(DirAction::File(FileToolsAction::Open {
                                path: entry.id.clone(),
                            }));
                        }
                    }
                });
            }

            // Right optional detail panel.
            if let Some(right_w) = cols.right_width {
                let right_rect = egui::Rect::from_min_size(
                    egui::pos2(cursor_x, panel_rect.top()),
                    egui::vec2(right_w, panel_rect.height()),
                );
                ui.painter().rect(
                    right_rect,
                    8,
                    WARM_PANEL_BG,
                    theme::stroke(1.0, WARM_DIVIDER),
                    egui::StrokeKind::Inside,
                );
                let right_inner = right_rect.shrink(1.0);
                let mut right_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(right_inner)
                        .layout(egui::Layout::top_down(egui::Align::LEFT)),
                );
                right_ui.set_clip_rect(right_inner.intersect(ui.clip_rect()));
                right_ui.spacing_mut().item_spacing.y = 0.0;

                let (detail_target, detail_child_idx) = match (selected_entry, selected_child) {
                    (Some(entry), Some(idx)) => (entry, Some(idx)),
                    _ => (current, None),
                };
                draw_directory_detail_panel(
                    &mut right_ui,
                    detail_target,
                    detail_child_idx,
                    unit,
                    copied_path,
                    &mut actions,
                );
            }
        }

        let mut navigated = false;
        for action in actions {
            match action {
                DirAction::Up => {
                    self.tree.navigate_up();
                    self.copied_path = None;
                    navigated = true;
                }
                DirAction::IntoChild(child_idx) => {
                    if self.tree.navigate_into_child(child_idx) {
                        self.copied_path = None;
                        navigated = true;
                    }
                }
                DirAction::Sibling(sibling_idx) => {
                    if self.tree.navigate_to_sibling(sibling_idx) {
                        self.copied_path = None;
                        navigated = true;
                    }
                }
                DirAction::Select(child_idx, id) => {
                    self.tree.set_selected(Some(id.clone()));
                    self.dir_cache.set_selected_child(child_idx, id);
                    self.copied_path = None;
                }
                DirAction::CopyPath(path) => {
                    ui.ctx().copy_text(path.clone());
                    self.copied_path = Some(path);
                }
                DirAction::File(file_action) => self.dispatch(file_action, events),
            }
        }
        if navigated {
            ui.ctx().request_repaint();
        }
    }
    fn size(&self, value: u64) -> String {
        crate::treemap::display_bytes(value, &self.config.display_unit)
    }
    fn dispatch(&mut self, action: FileToolsAction, events: &mut Vec<SettingsEvent>) {
        match action {
            FileToolsAction::Recycle { .. } => self.confirmation = Some(action),
            FileToolsAction::QueryLocks { ref path } => {
                self.lock_path = path.clone();
                self.page = "file_unlock".into();
                emit(events, action);
            }
            _ => emit(events, action),
        }
    }
}

const DISK_ROW_HEIGHT: f32 = 54.0;
const DRIVE_CARD_HEIGHT: f32 = 86.0;

fn node_display_name(node: &Node) -> String {
    if node.label.is_empty() {
        node.id.clone()
    } else {
        node.label.clone()
    }
}

fn draw_folder_wireframe_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let l = rect.left();
    let t = rect.top();
    let w = rect.width();
    let h = rect.height();
    let stroke = theme::stroke((w * 0.085).clamp(1.2, 1.6), color);
    let points = vec![
        egui::pos2(l + w * 0.12, t + h * 0.24),
        egui::pos2(l + w * 0.42, t + h * 0.24),
        egui::pos2(l + w * 0.52, t + h * 0.35),
        egui::pos2(l + w * 0.88, t + h * 0.35),
        egui::pos2(l + w * 0.88, t + h * 0.80),
        egui::pos2(l + w * 0.12, t + h * 0.80),
    ];
    painter.add(egui::Shape::closed_line(points, stroke));
}

fn draw_file_wireframe_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let l = rect.left();
    let t = rect.top();
    let w = rect.width();
    let h = rect.height();
    let stroke = theme::stroke((w * 0.085).clamp(1.15, 1.5), color);
    let outline = vec![
        egui::pos2(l + w * 0.22, t + h * 0.14),
        egui::pos2(l + w * 0.60, t + h * 0.14),
        egui::pos2(l + w * 0.80, t + h * 0.34),
        egui::pos2(l + w * 0.80, t + h * 0.86),
        egui::pos2(l + w * 0.22, t + h * 0.86),
    ];
    painter.add(egui::Shape::closed_line(outline, stroke));
    painter.line_segment(
        [
            egui::pos2(l + w * 0.60, t + h * 0.14),
            egui::pos2(l + w * 0.60, t + h * 0.34),
        ],
        stroke,
    );
    painter.line_segment(
        [
            egui::pos2(l + w * 0.60, t + h * 0.34),
            egui::pos2(l + w * 0.80, t + h * 0.34),
        ],
        stroke,
    );
    painter.line_segment(
        [
            egui::pos2(l + w * 0.34, t + h * 0.54),
            egui::pos2(l + w * 0.68, t + h * 0.54),
        ],
        stroke,
    );
    painter.line_segment(
        [
            egui::pos2(l + w * 0.34, t + h * 0.68),
            egui::pos2(l + w * 0.58, t + h * 0.68),
        ],
        stroke,
    );
}

fn draw_mode_wireframe_icon(
    painter: &egui::Painter,
    rect: egui::Rect,
    mode: DiskViewMode,
    color: egui::Color32,
) {
    let l = rect.left();
    let t = rect.top();
    let w = rect.width();
    let h = rect.height();
    let stroke = theme::stroke(1.2, color);
    let outer = egui::Rect::from_min_max(
        egui::pos2(l + w * 0.12, t + h * 0.16),
        egui::pos2(l + w * 0.88, t + h * 0.84),
    );
    painter.rect(
        outer,
        2.0,
        egui::Color32::TRANSPARENT,
        stroke,
        egui::StrokeKind::Inside,
    );
    match mode {
        DiskViewMode::Treemap => {
            let split_x = outer.left() + outer.width() * 0.56;
            let split_y = outer.top() + outer.height() * 0.52;
            painter.line_segment(
                [
                    egui::pos2(split_x, outer.top()),
                    egui::pos2(split_x, outer.bottom()),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(split_x, split_y),
                    egui::pos2(outer.right(), split_y),
                ],
                stroke,
            );
        }
        DiskViewMode::Directory => {
            let x1 = outer.left() + outer.width() * 0.32;
            let x2 = outer.left() + outer.width() * 0.68;
            painter.line_segment(
                [egui::pos2(x1, outer.top()), egui::pos2(x1, outer.bottom())],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(x2, outer.top()), egui::pos2(x2, outer.bottom())],
                stroke,
            );
        }
    }
}

fn mode_segment_button(
    ui: &mut egui::Ui,
    mode: DiskViewMode,
    label: &str,
    selected: bool,
) -> egui::Response {
    let text_color = if selected {
        theme::TEXT
    } else {
        theme::TEXT_MUTED
    };
    let font = if selected {
        theme::bold(ui.ctx(), 12.0)
    } else {
        egui::FontId::proportional(12.0)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, text_color);
    let size = egui::vec2((galley.size().x + 30.0).max(58.0), 22.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let (fill, border) = if selected {
            (WARM_SURFACE, WARM_SELECTED_BORDER)
        } else if response.hovered() {
            (WARM_ROW_HOVER, egui::Color32::TRANSPARENT)
        } else {
            (egui::Color32::TRANSPARENT, egui::Color32::TRANSPARENT)
        };
        ui.painter().rect(
            rect,
            5,
            fill,
            if border == egui::Color32::TRANSPARENT {
                egui::Stroke::NONE
            } else {
                theme::stroke(1.0, border)
            },
            egui::StrokeKind::Inside,
        );
        let icon_rect = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 13.0, rect.center().y),
            egui::vec2(13.0, 13.0),
        );
        draw_mode_wireframe_icon(
            ui.painter(),
            icon_rect,
            mode,
            if selected {
                SIZE_BAR_TEAL
            } else {
                theme::TEXT_MUTED
            },
        );
        ui.painter().galley(
            egui::pos2(
                icon_rect.right() + 4.0,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            text_color,
        );
    }
    response
}

fn draw_linear_size_bar(
    painter: &egui::Painter,
    track: egui::Rect,
    value: u64,
    max_bytes: u64,
    bar_height: f32,
) {
    let width = linear_bar_width(value, max_bytes, track.width());
    if width <= 0.0 {
        return;
    }
    let y = track.center().y - bar_height * 0.5;
    let bar = egui::Rect::from_min_size(egui::pos2(track.left(), y), egui::vec2(width, bar_height));
    painter.rect_filled(bar, bar_height * 0.5, SIZE_BAR_TEAL);
}

fn draw_size_compare_header(
    ui: &mut egui::Ui,
    name_title: &str,
    name_meta: Option<&str>,
    max_bytes: u64,
    size_col_width: f32,
) {
    let available = ui.available_width().max(1.0);
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(available, DIR_HEADER_HEIGHT),
        egui::Sense::hover(),
    );
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    painter.rect_filled(rect, 0, WARM_HEADER_BG);
    painter.line_segment(
        [
            egui::pos2(rect.left(), rect.bottom() - 0.5),
            egui::pos2(rect.right(), rect.bottom() - 0.5),
        ],
        theme::stroke(1.0, WARM_DIVIDER),
    );
    let scroll_inset = if ui.style().spacing.scroll.floating {
        0.0
    } else {
        ui.style().spacing.scroll.bar_width + ui.style().spacing.scroll.bar_inner_margin
    };
    let content = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 10.0, rect.top() + 3.0),
        egui::pos2(
            (rect.right() - 10.0 - scroll_inset).max(rect.left() + 10.0),
            rect.bottom() - 3.0,
        ),
    );
    let cols = size_compare_columns(content, size_col_width);
    let title_y = rect.top() + 10.5;

    let name_galley = painter.layout_no_wrap(
        name_title.to_owned(),
        egui::FontId::proportional(11.5),
        theme::TEXT_MUTED,
    );
    let name_w = name_galley.size().x;
    painter
        .with_clip_rect(cols.name.intersect(ui.clip_rect()))
        .galley(
            egui::pos2(cols.name.left(), title_y - name_galley.size().y * 0.5),
            name_galley,
            theme::TEXT_MUTED,
        );
    if let Some(meta) = name_meta
        && cols.name.width() > name_w + 56.0
    {
        let meta_clip = egui::Rect::from_min_max(
            egui::pos2(cols.name.left() + name_w + 8.0, cols.name.top()),
            cols.name.max,
        );
        painter
            .with_clip_rect(meta_clip.intersect(ui.clip_rect()))
            .text(
                egui::pos2(cols.name.left() + name_w + 8.0, title_y),
                egui::Align2::LEFT_CENTER,
                meta,
                egui::FontId::proportional(10.5),
                theme::TEXT_FAINT,
            );
    }

    if cols.bar.width() >= 24.0 {
        let bar_painter = painter.with_clip_rect(
            cols.bar
                .expand2(egui::vec2(2.0, 0.0))
                .intersect(ui.clip_rect()),
        );
        bar_painter.text(
            egui::pos2(cols.bar.left(), title_y),
            egui::Align2::LEFT_CENTER,
            tr("file_tools.col_size_compare"),
            egui::FontId::proportional(11.5),
            theme::TEXT_MUTED,
        );
        let ruler_y = rect.bottom() - 5.0;
        let tick_stroke = theme::stroke(1.0, SIZE_RULER_TICK);
        bar_painter.line_segment(
            [
                egui::pos2(cols.bar.left(), ruler_y),
                egui::pos2(cols.bar.right(), ruler_y),
            ],
            tick_stroke,
        );
        bar_painter.line_segment(
            [
                egui::pos2(cols.bar.left() + 0.5, ruler_y - 3.0),
                egui::pos2(cols.bar.left() + 0.5, ruler_y),
            ],
            tick_stroke,
        );
        bar_painter.line_segment(
            [
                egui::pos2(cols.bar.right() - 0.5, ruler_y - 3.0),
                egui::pos2(cols.bar.right() - 0.5, ruler_y),
            ],
            tick_stroke,
        );
        let tick_font = egui::FontId::proportional(9.5);
        if cols.bar.width() >= 64.0 {
            bar_painter.text(
                egui::pos2(cols.bar.left() + 2.0, ruler_y - 2.0),
                egui::Align2::LEFT_BOTTOM,
                "0",
                tick_font.clone(),
                theme::TEXT_FAINT,
            );
        }
        bar_painter.text(
            egui::pos2(cols.bar.right() - 2.0, ruler_y - 2.0),
            egui::Align2::RIGHT_BOTTOM,
            format_gib_ruler_tick(max_bytes),
            tick_font.clone(),
            theme::TEXT_FAINT,
        );
        if cols.bar.width() >= 160.0 && max_bytes > 0 {
            let mid_x = cols.bar.center().x;
            bar_painter.line_segment(
                [egui::pos2(mid_x, ruler_y - 2.5), egui::pos2(mid_x, ruler_y)],
                tick_stroke,
            );
            bar_painter.text(
                egui::pos2(mid_x, ruler_y - 2.0),
                egui::Align2::CENTER_BOTTOM,
                format_gib_ruler_tick(max_bytes / 2),
                tick_font,
                theme::TEXT_FAINT,
            );
        }
    }

    painter
        .with_clip_rect(cols.size.intersect(ui.clip_rect()))
        .text(
            egui::pos2(cols.size.right(), title_y),
            egui::Align2::RIGHT_CENTER,
            tr("file_tools.col_size"),
            egui::FontId::proportional(11.5),
            theme::TEXT_MUTED,
        );
}

fn directory_left_row(ui: &mut egui::Ui, node: &Node, active: bool, unit: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(1.0), DIR_LEFT_ROW_HEIGHT),
        egui::Sense::click(),
    );
    if !ui.is_rect_visible(rect) {
        return response;
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let painter = ui.painter();
    let fill = if active {
        WARM_ROW_SELECTED
    } else if response.hovered() {
        WARM_ROW_HOVER
    } else {
        WARM_PANEL_BG
    };
    painter.rect_filled(rect, 0, fill);
    if active {
        painter.rect_filled(
            egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height())),
            0,
            SIZE_BAR_TEAL,
        );
    }
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 18.0, rect.center().y),
        egui::vec2(15.0, 15.0),
    );
    draw_folder_wireframe_icon(
        painter,
        icon_rect,
        if active {
            SIZE_BAR_TEAL
        } else {
            FOLDER_LINE_COLOR
        },
    );
    let size_text = crate::treemap::display_bytes(node.bytes, unit);
    let size_rect = painter.text(
        egui::pos2(rect.right() - 8.0, rect.center().y),
        egui::Align2::RIGHT_CENTER,
        size_text,
        egui::FontId::proportional(11.0),
        theme::TEXT_FAINT,
    );
    let text_left = icon_rect.right() + 6.0;
    let text_width = (size_rect.left() - 6.0 - text_left).max(20.0);
    let mut job = egui::text::LayoutJob::simple_singleline(
        node_display_name(node),
        if active {
            theme::bold(ui.ctx(), 12.5)
        } else {
            egui::FontId::proportional(12.5)
        },
        if active {
            theme::TEXT
        } else {
            theme::TEXT_MUTED
        },
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(text_width);
    let galley = ui.fonts(|fonts| fonts.layout_job(job));
    let clip = egui::Rect::from_min_max(
        egui::pos2(text_left, rect.top()),
        egui::pos2(text_left + text_width, rect.bottom()),
    );
    painter
        .with_clip_rect(clip.intersect(ui.clip_rect()))
        .galley(
            egui::pos2(text_left, rect.center().y - galley.size().y * 0.5),
            galley,
            theme::TEXT,
        );
    response.on_hover_text(format!(
        "{}\n{}",
        node.id,
        crate::treemap::display_bytes(node.bytes, unit),
    ))
}

fn directory_entry_row(
    ui: &mut egui::Ui,
    node: &Node,
    is_dir: bool,
    selected: bool,
    max_bytes: u64,
    unit: &str,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(1.0), DIR_ROW_HEIGHT),
        egui::Sense::click(),
    );
    if !ui.is_rect_visible(rect) {
        return response;
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let painter = ui.painter();
    let fill = if selected {
        WARM_ROW_SELECTED
    } else if response.hovered() {
        WARM_ROW_HOVER
    } else {
        WARM_SURFACE
    };
    painter.rect_filled(rect, 0, fill);
    painter.line_segment(
        [
            egui::pos2(rect.left(), rect.bottom() - 0.5),
            egui::pos2(rect.right(), rect.bottom() - 0.5),
        ],
        theme::stroke(1.0, WARM_DIVIDER),
    );
    if selected {
        painter.rect_filled(
            egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height())),
            0,
            SIZE_BAR_TEAL,
        );
    }

    let content = rect.shrink2(egui::vec2(10.0, 4.0));
    let cols = size_compare_columns(content, DIR_SIZE_COL_WIDTH);

    if cols.bar.width() > 4.0 {
        draw_linear_size_bar(painter, cols.bar, node.bytes, max_bytes, 6.0);
    }

    let size_text = crate::treemap::display_bytes(node.bytes, unit);
    painter
        .with_clip_rect(cols.size.intersect(ui.clip_rect()))
        .text(
            egui::pos2(cols.size.right(), rect.center().y),
            egui::Align2::RIGHT_CENTER,
            size_text.clone(),
            egui::FontId::proportional(12.5),
            theme::TEXT,
        );

    if cols.name.width() > 8.0 {
        let icon_rect = egui::Rect::from_center_size(
            egui::pos2(cols.name.left() + 9.0, rect.center().y),
            egui::vec2(16.0, 16.0),
        );
        if is_dir {
            draw_folder_wireframe_icon(
                painter,
                icon_rect,
                if selected {
                    SIZE_BAR_TEAL
                } else {
                    FOLDER_LINE_COLOR
                },
            );
        } else {
            draw_file_wireframe_icon(
                painter,
                icon_rect,
                if selected {
                    SIZE_BAR_TEAL
                } else {
                    FILE_LINE_COLOR
                },
            );
        }

        let text_left = icon_rect.right() + 7.0;
        let mut right_edge = cols.name.right();
        if is_dir && cols.name.width() >= 190.0 {
            let count_text = format!("{} {}", node.children.len(), tr("file_tools.item_unit"));
            let count_rect = painter
                .with_clip_rect(cols.name.intersect(ui.clip_rect()))
                .text(
                    egui::pos2(cols.name.right(), rect.center().y),
                    egui::Align2::RIGHT_CENTER,
                    count_text,
                    egui::FontId::proportional(10.5),
                    theme::TEXT_FAINT,
                );
            right_edge = (count_rect.left() - 6.0).max(text_left);
        }
        let text_w = (right_edge - text_left).max(16.0);
        let mut job = egui::text::LayoutJob::simple_singleline(
            node_display_name(node),
            if is_dir || selected {
                theme::bold(ui.ctx(), 13.0)
            } else {
                egui::FontId::proportional(13.0)
            },
            theme::TEXT,
        );
        job.wrap = egui::text::TextWrapping::truncate_at_width(text_w);
        let galley = ui.fonts(|fonts| fonts.layout_job(job));
        let clip = egui::Rect::from_min_max(
            egui::pos2(text_left, cols.name.top()),
            egui::pos2(text_left + text_w, cols.name.bottom()),
        );
        painter
            .with_clip_rect(clip.intersect(ui.clip_rect()))
            .galley(
                egui::pos2(text_left, rect.center().y - galley.size().y * 0.5),
                galley,
                theme::TEXT,
            );
    }

    response.on_hover_text(format!("{}\n{size_text}", node.id))
}

fn dir_context_menu(
    ui: &mut egui::Ui,
    path: &str,
    is_dir: bool,
    enter_child_idx: Option<usize>,
    can_go_up: bool,
    actions: &mut Vec<DirAction>,
) {
    if is_dir {
        if let Some(child_idx) = enter_child_idx
            && ui.button(tr("file_tools.detail_enter")).clicked()
        {
            actions.push(DirAction::IntoChild(child_idx));
            ui.close_menu();
        }
    } else if ui.button(tr("file_tools.open")).clicked() {
        actions.push(DirAction::File(FileToolsAction::Open {
            path: path.to_owned(),
        }));
        ui.close_menu();
    }
    for (key, action) in [
        (
            "explorer",
            FileToolsAction::Explorer {
                path: path.to_owned(),
            },
        ),
        (
            "terminal",
            FileToolsAction::Terminal {
                path: path.to_owned(),
            },
        ),
        (
            "query_locks",
            FileToolsAction::QueryLocks {
                path: path.to_owned(),
            },
        ),
        (
            "recycle",
            FileToolsAction::Recycle {
                path: path.to_owned(),
            },
        ),
    ] {
        if ui.button(tr(&format!("file_tools.{key}"))).clicked() {
            actions.push(DirAction::File(action));
            ui.close_menu();
        }
    }
    if can_go_up {
        ui.separator();
        if ui.button(tr("file_tools.nav_up")).clicked() {
            actions.push(DirAction::Up);
            ui.close_menu();
        }
    }
}

fn draw_directory_detail_panel(
    ui: &mut egui::Ui,
    node: &Node,
    selected_child_idx: Option<usize>,
    unit: &str,
    copied_path: Option<&str>,
    actions: &mut Vec<DirAction>,
) {
    let is_dir = !node.children.is_empty();
    let is_selected_child = selected_child_idx.is_some();
    let header_title = if is_selected_child {
        tr("file_tools.detail_title")
    } else {
        tr("file_tools.detail_current_dir")
    };

    let (hdr_rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(1.0), DIR_HEADER_HEIGHT),
        egui::Sense::hover(),
    );
    ui.painter().rect_filled(hdr_rect, 0, WARM_HEADER_BG);
    ui.painter().line_segment(
        [
            egui::pos2(hdr_rect.left(), hdr_rect.bottom() - 0.5),
            egui::pos2(hdr_rect.right(), hdr_rect.bottom() - 0.5),
        ],
        theme::stroke(1.0, WARM_DIVIDER),
    );
    ui.painter().text(
        egui::pos2(hdr_rect.left() + 12.0, hdr_rect.center().y),
        egui::Align2::LEFT_CENTER,
        header_title,
        egui::FontId::proportional(12.0),
        theme::TEXT_MUTED,
    );

    let ext = (!is_dir)
        .then(|| {
            std::path::Path::new(&node.id)
                .extension()
                .and_then(|value| value.to_str())
                .filter(|value| !value.is_empty())
                .map(str::to_uppercase)
        })
        .flatten();
    let kind_text = if is_dir {
        tr("file_tools.folder")
    } else if let Some(ext) = ext {
        format!("{} · {ext}", tr("file_tools.kind_file"))
    } else {
        tr("file_tools.kind_file")
    };
    let size_text = crate::treemap::display_bytes(node.bytes, unit);

    egui::ScrollArea::vertical()
        .id_salt(("disk_dir_detail", node.id.as_str()))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::new()
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 10.0;

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        let (icon_box, _) =
                            ui.allocate_exact_size(egui::vec2(38.0, 38.0), egui::Sense::hover());
                        if ui.is_rect_visible(icon_box) {
                            ui.painter().rect(
                                icon_box,
                                8,
                                WARM_SURFACE,
                                theme::stroke(1.0, WARM_DIVIDER),
                                egui::StrokeKind::Inside,
                            );
                            let icon_inner = egui::Rect::from_center_size(
                                icon_box.center(),
                                egui::vec2(20.0, 20.0),
                            );
                            if is_dir {
                                draw_folder_wireframe_icon(ui.painter(), icon_inner, SIZE_BAR_TEAL);
                            } else {
                                draw_file_wireframe_icon(ui.painter(), icon_inner, FILE_LINE_COLOR);
                            }
                        }
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            let name = node_display_name(node);
                            ui.add(egui::Label::new(theme::strong(ui, &name, 13.5)).wrap())
                                .on_hover_text(&name);
                            theme::pill(ui, &kind_text, theme::TEXT_MUTED, WARM_SURFACE);
                        });
                    });

                    egui::Frame::new()
                        .fill(WARM_SURFACE)
                        .stroke(theme::stroke(1.0, WARM_DIVIDER))
                        .corner_radius(8)
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 7.0;
                            detail_kv(ui, &tr("file_tools.detail_size"), &size_text);
                            detail_kv(ui, &tr("file_tools.detail_kind"), &kind_text);
                            if is_dir {
                                detail_kv(
                                    ui,
                                    &tr("file_tools.detail_children"),
                                    &format!(
                                        "{} {}",
                                        node.children.len(),
                                        tr("file_tools.item_unit")
                                    ),
                                );
                            }
                            detail_block(ui, &tr("file_tools.path"), &node.id);
                        });

                    ui.spacing_mut().item_spacing.y = 6.0;
                    let full_w = ui.available_width();
                    if let Some(child_idx) = selected_child_idx.filter(|_| is_dir) {
                        if ui
                            .add(
                                theme::primary_button(tr("file_tools.detail_enter"))
                                    .icon(IconKind::Folder)
                                    .min_size(egui::vec2(full_w, 30.0)),
                            )
                            .clicked()
                        {
                            actions.push(DirAction::IntoChild(child_idx));
                        }
                    } else if !is_dir
                        && ui
                            .add(
                                theme::primary_button(tr("file_tools.open"))
                                    .icon(IconKind::Play)
                                    .min_size(egui::vec2(full_w, 30.0)),
                            )
                            .clicked()
                    {
                        actions.push(DirAction::File(FileToolsAction::Open {
                            path: node.id.clone(),
                        }));
                    }

                    if ui
                        .add(
                            theme::secondary_button(tr("file_tools.explorer"))
                                .icon(IconKind::Folder)
                                .min_size(egui::vec2(full_w, 28.0)),
                        )
                        .clicked()
                    {
                        actions.push(DirAction::File(FileToolsAction::Explorer {
                            path: node.id.clone(),
                        }));
                    }
                    if ui
                        .add(
                            theme::secondary_button(tr("file_tools.terminal"))
                                .icon(IconKind::Terminal)
                                .min_size(egui::vec2(full_w, 28.0)),
                        )
                        .clicked()
                    {
                        actions.push(DirAction::File(FileToolsAction::Terminal {
                            path: node.id.clone(),
                        }));
                    }
                    if ui
                        .add(
                            theme::secondary_button(tr("file_tools.query_locks"))
                                .icon(IconKind::Unlock)
                                .min_size(egui::vec2(full_w, 28.0)),
                        )
                        .clicked()
                    {
                        actions.push(DirAction::File(FileToolsAction::QueryLocks {
                            path: node.id.clone(),
                        }));
                    }
                    let copied = copied_path == Some(node.id.as_str());
                    if ui
                        .add(
                            theme::secondary_button(if copied {
                                tr("file_tools.detail_copied_path")
                            } else {
                                tr("file_tools.detail_copy_path")
                            })
                            .icon(if copied {
                                IconKind::Check
                            } else {
                                IconKind::Copy
                            })
                            .min_size(egui::vec2(full_w, 28.0)),
                        )
                        .clicked()
                    {
                        actions.push(DirAction::CopyPath(node.id.clone()));
                    }
                    if is_selected_child
                        && ui
                            .add(
                                theme::danger_button(tr("file_tools.recycle"))
                                    .min_size(egui::vec2(full_w, 28.0)),
                            )
                            .clicked()
                    {
                        actions.push(DirAction::File(FileToolsAction::Recycle {
                            path: node.id.clone(),
                        }));
                    }
                });
        });
}

fn draw_drive_line_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let w = rect.width();
    let h = rect.height();
    let l = rect.left();
    let t = rect.top();
    let stroke = theme::stroke((w * 0.075).clamp(1.25, 1.8), color);
    let front = egui::Rect::from_min_max(
        egui::pos2(l + w * 0.12, t + h * 0.56),
        egui::pos2(l + w * 0.88, t + h * 0.84),
    );
    painter.rect(
        front,
        2.5,
        egui::Color32::TRANSPARENT,
        stroke,
        egui::StrokeKind::Inside,
    );
    let top_left = egui::pos2(l + w * 0.22, t + h * 0.22);
    let top_right = egui::pos2(l + w * 0.78, t + h * 0.22);
    let mid_left = egui::pos2(l + w * 0.13, t + h * 0.57);
    let mid_right = egui::pos2(l + w * 0.87, t + h * 0.57);
    painter.line_segment([mid_left, top_left], stroke);
    painter.line_segment([top_left, top_right], stroke);
    painter.line_segment([top_right, mid_right], stroke);
    let slot_y = front.center().y;
    painter.line_segment(
        [
            egui::pos2(l + w * 0.24, slot_y),
            egui::pos2(l + w * 0.54, slot_y),
        ],
        stroke,
    );
    painter.circle_filled(
        egui::pos2(l + w * 0.75, slot_y),
        (w * 0.065).clamp(1.3, 2.2),
        color,
    );
}

fn drive_card(
    ui: &mut egui::Ui,
    drive: &LocalDrive,
    width: f32,
    unit: &str,
    active: bool,
    enabled: bool,
) -> egui::Response {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, DRIVE_CARD_HEIGHT), sense);
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let hovered = enabled && response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let (fill, border) = if active {
        (theme::ACCENT_SOFT, theme::ACCENT_BORDER)
    } else if hovered {
        (theme::CARD_HOVER, theme::CONTROL_HOVER_BORDER)
    } else {
        (theme::CARD, theme::CARD_BORDER)
    };
    ui.painter().rect(
        rect,
        10,
        fill,
        theme::stroke(1.0, border),
        egui::StrokeKind::Inside,
    );

    let content = rect.shrink2(egui::vec2(12.0, 11.0));
    let icon_box = egui::Rect::from_min_size(
        egui::pos2(content.left(), content.center().y - 19.0),
        egui::vec2(38.0, 38.0),
    );
    ui.painter().rect(
        icon_box,
        8,
        if active { theme::BG } else { theme::NAV_BG },
        theme::stroke(1.0, theme::CARD_BORDER),
        egui::StrokeKind::Inside,
    );
    draw_drive_line_icon(
        ui.painter(),
        egui::Rect::from_center_size(icon_box.center(), egui::vec2(22.0, 22.0)),
        if active || hovered {
            theme::ACCENT
        } else {
            theme::TEXT_MUTED
        },
    );

    let ratio = drive.used_ratio();
    let pct = (ratio * 100.0).round() as u32;
    let bar_color = if ratio >= 0.90 {
        theme::DANGER
    } else if ratio >= 0.80 {
        theme::WARNING
    } else {
        theme::ACCENT
    };
    let title = if drive.label.is_empty() {
        format!("{} ({}:)", tr("file_tools.local_disk"), drive.letter)
    } else {
        format!("{} ({}:)", drive.label, drive.letter)
    };
    let free_text = crate::treemap::display_bytes(drive.free_bytes, unit);
    let total_text = crate::treemap::display_bytes(drive.total_bytes, unit);
    let used_text = crate::treemap::display_bytes(drive.used_bytes(), unit);
    let space_text = tr("file_tools.drive_space")
        .replace("{free}", &free_text)
        .replace("{total}", &total_text);
    let pct_text = format!("{pct}%");

    let body = egui::Rect::from_min_max(
        egui::pos2(
            (icon_box.right() + 12.0).min(content.right()),
            content.top(),
        ),
        content.max,
    );
    if body.width() > 8.0 {
        let mut right = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(body)
                .layout(egui::Layout::top_down(egui::Align::LEFT)),
        );
        // Text is part of the card's hit target, not an independent selection.
        right.style_mut().interaction.selectable_labels = false;
        right.set_clip_rect(body.intersect(ui.clip_rect()));
        right.spacing_mut().item_spacing.y = 7.0;

        let (header_rect, _) =
            right.allocate_exact_size(egui::vec2(body.width(), 20.0), egui::Sense::hover());
        let pct_color = if ratio >= 0.90 {
            theme::DANGER
        } else if ratio >= 0.80 {
            theme::WARNING
        } else {
            theme::TEXT_MUTED
        };
        let badge_reserve = if active { 96.0 } else { 42.0 };
        let title_rect = egui::Rect::from_min_max(
            header_rect.min,
            egui::pos2(
                (header_rect.right() - badge_reserve).max(header_rect.left()),
                header_rect.bottom(),
            ),
        );
        let mut title_ui = right.new_child(
            egui::UiBuilder::new()
                .max_rect(title_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        title_ui.set_clip_rect(title_rect.intersect(right.clip_rect()));
        title_ui.add(egui::Label::new(theme::strong(&title_ui, title.as_str(), 13.5)).truncate());

        let meta_rect = egui::Rect::from_min_max(
            egui::pos2(title_rect.right(), header_rect.top()),
            header_rect.max,
        );
        let mut meta_ui = right.new_child(
            egui::UiBuilder::new()
                .max_rect(meta_rect)
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
        );
        meta_ui.set_clip_rect(meta_rect.intersect(right.clip_rect()));
        meta_ui.spacing_mut().item_spacing.x = 6.0;
        meta_ui.label(RichText::new(pct_text).size(12.0).color(pct_color));
        if active {
            theme::pill(
                &mut meta_ui,
                tr("file_tools.drive_active"),
                theme::ACCENT_LIGHT,
                theme::BG,
            );
        }

        let (bar_rect, _) =
            right.allocate_exact_size(egui::vec2(body.width(), 7.0), egui::Sense::hover());
        right.painter().rect(
            bar_rect,
            3.5,
            theme::CONTROL,
            theme::stroke(1.0, theme::CARD_BORDER),
            egui::StrokeKind::Inside,
        );
        let filled_width = if drive.used_bytes() == 0 {
            0.0
        } else {
            (bar_rect.width() * ratio).clamp(3.0_f32.min(bar_rect.width()), bar_rect.width())
        };
        if filled_width > 0.0 {
            let filled = egui::Rect::from_min_size(
                bar_rect.min,
                egui::vec2(filled_width, bar_rect.height()),
            );
            right.painter().rect_filled(filled, 3.5, bar_color);
        }

        right.add(egui::Label::new(theme::muted(space_text.as_str())).truncate());
    }

    response.on_hover_text(format!(
        "{title} · {}\n{} · {used_text} / {total_text} ({space_text})\n{}",
        drive.root,
        tr("file_tools.drive_used_pct").replace("{pct}", &pct.to_string()),
        tr("file_tools.drive_click_hint"),
    ))
}

#[cfg_attr(not(test), allow(dead_code))]
fn disk_file_row(
    ui: &mut egui::Ui,
    entry: &DiskEntry,
    rank: usize,
    max_bytes: u64,
    unit: &str,
    selected: bool,
) -> egui::Response {
    disk_file_row_with_mode(ui, entry, rank, max_bytes, unit, selected, false)
}

fn disk_file_row_with_mode(
    ui: &mut egui::Ui,
    entry: &DiskEntry,
    rank: usize,
    max_bytes: u64,
    unit: &str,
    selected: bool,
    show_allocated: bool,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), DISK_ROW_HEIGHT),
        egui::Sense::click(),
    );
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let fill = if selected {
        WARM_ROW_SELECTED
    } else if response.hovered() {
        WARM_ROW_HOVER
    } else {
        WARM_SURFACE
    };
    ui.painter().rect_filled(rect, 0, fill);
    ui.painter().line_segment(
        [
            egui::pos2(rect.left(), rect.bottom() - 0.5),
            egui::pos2(rect.right(), rect.bottom() - 0.5),
        ],
        theme::stroke(1.0, WARM_DIVIDER),
    );
    if selected {
        ui.painter().rect_filled(
            egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height())),
            0,
            SIZE_BAR_TEAL,
        );
    }

    let logical = crate::treemap::display_bytes(entry.logical_size, unit);
    let allocated = crate::treemap::display_bytes(entry.allocated_size, unit);
    let (primary_size, secondary_size, compare_value) = if show_allocated {
        (
            allocated.as_str(),
            format!("逻辑: {logical}"),
            entry.allocated_size,
        )
    } else {
        (
            logical.as_str(),
            format!("分配: {allocated}"),
            entry.logical_size,
        )
    };
    let content = rect.shrink2(egui::vec2(10.0, 6.0));
    let cols = size_compare_columns(content, TOP_FILE_SIZE_COL_WIDTH);

    if cols.bar.width() > 4.0 {
        draw_linear_size_bar(ui.painter(), cols.bar, compare_value, max_bytes, 7.0);
    }

    let mut right = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(cols.size)
            .layout(egui::Layout::top_down(egui::Align::RIGHT)),
    );
    right.set_clip_rect(cols.size.intersect(ui.clip_rect()));
    right.spacing_mut().item_spacing.y = 2.0;
    right.add(egui::Label::new(theme::strong(ui, primary_size, 13.5)).truncate());
    right.add(
        egui::Label::new(
            RichText::new(secondary_size)
                .size(11.0)
                .color(theme::TEXT_MUTED),
        )
        .truncate(),
    );

    if cols.name.width() > 4.0 {
        let mut left = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(cols.name)
                .layout(egui::Layout::top_down(egui::Align::LEFT)),
        );
        left.set_clip_rect(cols.name.intersect(ui.clip_rect()));
        left.spacing_mut().item_spacing.y = 3.0;
        left.add(
            egui::Label::new(theme::strong(ui, format!("#{rank}  {}", entry.name), 13.5))
                .truncate(),
        );
        let folder = std::path::Path::new(&entry.path)
            .parent()
            .unwrap_or_else(|| std::path::Path::new(&entry.path))
            .to_string_lossy();
        left.add(
            egui::Label::new(RichText::new(folder).size(11.5).color(theme::TEXT_MUTED)).truncate(),
        );
    }
    response.on_hover_text(format!(
        "{}\n{}: {logical}\n{}: {allocated}",
        entry.path,
        tr("file_tools.logical"),
        tr("file_tools.allocated"),
    ))
}

fn lock_toolbar(
    ui: &mut egui::Ui,
    lock_path: &mut String,
    busy: bool,
    events: &mut Vec<SettingsEvent>,
) {
    theme::card_frame()
        .inner_margin(egui::Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                let width = (ui.available_width() - 390.0).max(140.0);
                theme::search_field(ui, lock_path, &tr("file_tools.lock_path"), width, 34.0);
                if ui
                    .add(theme::secondary_button("选择文件…").icon(IconKind::Folder))
                    .clicked()
                    && let Some(path) = theme::pick_file_dialog(Some(lock_path), false)
                {
                    *lock_path = path;
                }
                if ui
                    .add(theme::secondary_button("选择文件夹…").icon(IconKind::Folder))
                    .clicked()
                    && let Some(path) = theme::pick_folder_dialog(Some(lock_path))
                {
                    *lock_path = path;
                }
                if ui
                    .add_enabled(
                        !busy && !lock_path.trim().is_empty(),
                        theme::primary_button(tr("file_tools.query_locks")).icon(IconKind::Unlock),
                    )
                    .clicked()
                {
                    emit(
                        events,
                        FileToolsAction::QueryLocks {
                            path: lock_path.trim().into(),
                        },
                    );
                }
                if busy {
                    ui.spinner();
                }
            });
        });
    ui.label(theme::faint(tr("file_tools.lock_hint")));
}

fn lock_rows(
    ui: &mut egui::Ui,
    state: &FileToolsState,
    confirmation: &mut Option<FileToolsAction>,
    events: &mut Vec<SettingsEvent>,
) {
    if state.locks.is_empty() && !state.busy {
        theme::page_content_frame().show(ui, |ui| {
            theme::callout(ui, Tone::Info, tr("file_tools.no_locks"));
        });
    }
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            theme::page_content_frame().show(ui, |ui| {
                for (index, lock) in state.locks.iter().enumerate() {
                    ui.push_id(index, |ui| {
                        theme::list_row_frame().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                theme::pill(
                                    ui,
                                    format!("PID {}", lock.process_id),
                                    theme::ACCENT_LIGHT,
                                    theme::ACCENT_SOFT,
                                );
                                ui.label(theme::strong(ui, &lock.process_name, 14.0));
                                if let Some(handle) = lock.handle {
                                    theme::pill(
                                        ui,
                                        format!("{} 0x{handle:X}", tr("file_tools.handle")),
                                        theme::TEXT_MUTED,
                                        theme::CONTROL,
                                    );
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .add_enabled(
                                                !state.busy,
                                                theme::danger_button(tr("file_tools.terminate")),
                                            )
                                            .clicked()
                                        {
                                            *confirmation = Some(FileToolsAction::TerminateLock {
                                                lock: lock.clone(),
                                            });
                                        }
                                        if ui
                                            .add_enabled(
                                                !state.busy && lock.handle.is_some(),
                                                theme::secondary_button(tr(
                                                    "file_tools.close_handle",
                                                )),
                                            )
                                            .clicked()
                                        {
                                            *confirmation = Some(FileToolsAction::CloseHandle {
                                                lock: lock.clone(),
                                            });
                                        }
                                        if ui
                                            .add(theme::secondary_button(tr("file_tools.locate")))
                                            .clicked()
                                        {
                                            emit(
                                                events,
                                                FileToolsAction::Explorer {
                                                    path: lock.path.clone(),
                                                },
                                            );
                                        }
                                    },
                                );
                            });
                            ui.add(egui::Label::new(theme::faint(lock.path.as_str())).truncate());
                        });
                    });
                }
            });
        });
}
fn confirm(
    ui: &mut egui::Ui,
    action: &FileToolsAction,
    pending: &mut Option<FileToolsAction>,
    events: &mut Vec<SettingsEvent>,
) {
    let (key, target) = match action {
        FileToolsAction::TerminateLock { lock } => (
            "terminate_warning",
            format!(
                "{} · {} {}\n{}",
                lock.process_name,
                tr("file_tools.pid"),
                lock.process_id,
                lock.path
            ),
        ),
        FileToolsAction::CloseHandle { lock } => (
            "handle_warning",
            format!(
                "{} · {} {} · {}: 0x{:X}\n{}",
                lock.process_name,
                tr("file_tools.pid"),
                lock.process_id,
                tr("file_tools.handle"),
                lock.handle.unwrap_or_default(),
                lock.path
            ),
        ),
        FileToolsAction::Recycle { path } => ("recycle_warning", path.clone()),
        _ => return,
    };
    theme::section_card(ui, None, |ui| {
        theme::callout(ui, Tone::Warning, tr(&format!("file_tools.{key}")));
        ui.label(RichText::new(target).monospace().color(theme::TEXT_MUTED));
        ui.horizontal(|ui| {
            if ui
                .add(theme::danger_button(tr("file_tools.confirm_risk")))
                .clicked()
            {
                emit(events, action.clone());
                *pending = None;
            }
            if ui
                .add(theme::secondary_button(tr("settings.cancel")))
                .clicked()
            {
                *pending = None;
            }
        });
    });
}
fn path_menu(
    ui: &mut egui::Ui,
    path: &str,
    events: &mut Vec<SettingsEvent>,
    confirmation: &mut Option<FileToolsAction>,
) {
    for (key, action) in [
        ("open", FileToolsAction::Open { path: path.into() }),
        ("explorer", FileToolsAction::Explorer { path: path.into() }),
        ("terminal", FileToolsAction::Terminal { path: path.into() }),
        (
            "query_locks",
            FileToolsAction::QueryLocks { path: path.into() },
        ),
        ("recycle", FileToolsAction::Recycle { path: path.into() }),
    ] {
        if ui.button(tr(&format!("file_tools.{key}"))).clicked() {
            if matches!(action, FileToolsAction::Recycle { .. }) {
                *confirmation = Some(action);
            } else {
                emit(events, action);
            }
            ui.close_menu();
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum QuickFilter {
    #[default]
    All,
    Files,
    Folders,
    Images,
    Documents,
}

impl QuickFilter {
    const ALL: [Self; 5] = [
        Self::All,
        Self::Files,
        Self::Folders,
        Self::Images,
        Self::Documents,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Files => "文件",
            Self::Folders => "文件夹",
            Self::Images => "图片",
            Self::Documents => "文档",
        }
    }

    fn syntax(self) -> &'static str {
        match self {
            Self::All => "",
            Self::Files => "file:",
            Self::Folders => "folder:",
            Self::Images => "ext:png;jpg;jpeg;webp;gif;bmp;svg;ico;tif;tiff;heic;avif",
            Self::Documents => "ext:pdf;doc;docx;xls;xlsx;ppt;pptx;txt;md;rtf;csv;epub",
        }
    }
}

pub(crate) struct SearchView {
    state: SharedFileToolsState,
    query: String,
    filter: QuickFilter,
    focus: bool,
    selected: usize,
    scroll_to_selected: bool,
    detail_open: bool,
    ime_composing: bool,
    copied_path: Option<String>,
    confirmation: Option<FileToolsAction>,
    show_locks: bool,
}
impl SearchView {
    pub fn new(state: SharedFileToolsState) -> Self {
        Self {
            state,
            query: String::new(),
            filter: QuickFilter::All,
            focus: true,
            selected: 0,
            scroll_to_selected: false,
            detail_open: true,
            ime_composing: false,
            copied_path: None,
            confirmation: None,
            show_locks: false,
        }
    }
    /// Search view with an existing query and highlighted result, for rendered previews.
    pub fn with_query(state: SharedFileToolsState, query: &str, selected: usize) -> Self {
        Self {
            query: query.into(),
            selected,
            ..Self::new(state)
        }
    }
    pub fn draw(&mut self, context: &egui::Context, events: &mut Vec<SettingsEvent>) -> bool {
        let (ime_busy, escape_pressed, enter_pressed) = context.input(|input| {
            let ime_busy = update_ime_state(&mut self.ime_composing, &input.events);
            (
                ime_busy,
                input.key_pressed(egui::Key::Escape),
                input.key_pressed(egui::Key::Enter),
            )
        });
        let popup_open_before = context.memory(|memory| memory.any_popup_open());
        let mut close = false;
        if escape_pressed && !ime_busy && !popup_open_before {
            if self.confirmation.is_some() {
                self.confirmation = None;
            } else {
                close = true;
            }
        }

        let screen_width = context.screen_rect().width();
        let can_show_detail = can_show_detail_panel(screen_width);
        let port_before = parse_port_query(&self.query);
        let can_navigate_list = !ime_busy
            && !popup_open_before
            && self.confirmation.is_none()
            && !self.show_locks
            && port_before.is_none();
        let (nav_down, nav_up, page_down, page_up) = if can_navigate_list {
            context.input_mut(|input| {
                (
                    input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                    input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                    input.consume_key(egui::Modifiers::NONE, egui::Key::PageDown),
                    input.consume_key(egui::Modifiers::NONE, egui::Key::PageUp),
                )
            })
        } else {
            (false, false, false, false)
        };

        let (query_changed, filter_changed, port_query, effective_query) =
            egui::TopBottomPanel::top("file_search_header")
                .resizable(false)
                .show_separator_line(true)
                .frame(
                    egui::Frame::new()
                        .fill(theme::BG)
                        .inner_margin(egui::Margin {
                            left: 14,
                            right: 14,
                            top: 12,
                            bottom: 10,
                        }),
                )
                .show(context, |ui| {
                    let search_id = ui.make_persistent_id("file_search_input");
                    let search_focused = ui.ctx().memory(|memory| memory.has_focus(search_id));
                    let mut query_changed = false;
                    let mut filter_changed = false;
                    let mut cleared = false;
                    let detail_active = self.detail_open && can_show_detail;

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let right_controls = 124.0;
                        let search_width = (ui.available_width() - right_controls).max(160.0);
                        egui::Frame::new()
                            .fill(theme::CONTROL)
                            .stroke(theme::stroke(
                                if search_focused { 1.5 } else { 1.0 },
                                if search_focused {
                                    theme::ACCENT_LIGHT
                                } else {
                                    theme::CONTROL_BORDER
                                },
                            ))
                            .corner_radius(8)
                            .inner_margin(egui::Margin::symmetric(10, 0))
                            .show(ui, |ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2((search_width - 20.0).max(120.0), 38.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        theme::icon(
                                            ui,
                                            IconKind::Search,
                                            if search_focused {
                                                theme::ACCENT_LIGHT
                                            } else {
                                                theme::TEXT_MUTED
                                            },
                                        );
                                        let clear_slot =
                                            if self.query.is_empty() { 0.0 } else { 44.0 };
                                        let edit_width =
                                            (ui.available_width() - clear_slot).max(60.0);
                                        let response = ui.add(
                                            egui::TextEdit::singleline(&mut self.query)
                                                .id(search_id)
                                                .frame(false)
                                                .hint_text(
                                                    RichText::new(tr("file_tools.search_hint"))
                                                        .color(theme::TEXT_FAINT),
                                                )
                                                .font(egui::FontId::proportional(15.0))
                                                .margin(egui::Margin::ZERO)
                                                .desired_width(edit_width),
                                        );
                                        if self.focus {
                                            response.request_focus();
                                            self.focus = false;
                                        }
                                        query_changed = response.changed();
                                        if !self.query.is_empty() {
                                            let clear_response = ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("×")
                                                            .size(15.0)
                                                            .color(theme::TEXT_MUTED),
                                                    )
                                                    .fill(egui::Color32::TRANSPARENT)
                                                    .stroke(egui::Stroke::NONE)
                                                    .corner_radius(8)
                                                    .min_size(egui::vec2(24.0, 24.0)),
                                                )
                                                .on_hover_text("清除搜索");
                                            if clear_response.clicked() {
                                                self.query.clear();
                                                self.focus = true;
                                                cleared = true;
                                            }
                                        }
                                    },
                                );
                            });

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("×").size(16.0).color(theme::TEXT_MUTED),
                                    )
                                    .fill(theme::CONTROL)
                                    .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                                    .corner_radius(8)
                                    .min_size(egui::vec2(30.0, 32.0)),
                                )
                                .on_hover_text(tr("file_tools.close"))
                                .clicked()
                            {
                                close = true;
                            }
                            let detail_button = ui
                                .add_enabled(can_show_detail, detail_toggle_button(detail_active))
                                .on_hover_text(if !can_show_detail {
                                    "窗口较窄，已自动收起详情"
                                } else if detail_active {
                                    "收起右侧详情"
                                } else {
                                    "展开右侧详情"
                                });
                            if detail_button.clicked() {
                                self.detail_open = !self.detail_open;
                            }
                        });
                    });

                    query_changed |= cleared;
                    let port_query = parse_port_query(&self.query);

                    ui.add_space(8.0);
                    let effective_query = ui
                        .horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let filters_enabled =
                                port_query.is_none() && self.confirmation.is_none();
                            ui.add_enabled_ui(filters_enabled, |ui| {
                                for filter in QuickFilter::ALL {
                                    let selected = self.filter == filter;
                                    if filter_chip(ui, filter.label(), selected).clicked()
                                        && !selected
                                    {
                                        self.filter = filter;
                                        filter_changed = true;
                                        self.focus = true;
                                    }
                                }
                            });

                            if query_changed || filter_changed {
                                self.selected = 0;
                                self.scroll_to_selected = true;
                                self.copied_path = None;
                                self.show_locks = false;
                            }
                            let effective_query = compose_search_query(&self.query, self.filter);
                            if (query_changed || filter_changed) && port_query.is_none() {
                                emit(
                                    events,
                                    FileToolsAction::Search {
                                        query: effective_query.clone(),
                                    },
                                );
                            }

                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    if port_query.is_some() {
                                        theme::icon_pill(
                                            ui,
                                            IconKind::Plug,
                                            "端口查询",
                                            theme::ACCENT_LIGHT,
                                            theme::ACCENT_SOFT,
                                        );
                                    } else if let Ok(state) = self.state.lock() {
                                        let loading = search_is_loading(
                                            &state,
                                            &effective_query,
                                            query_changed || filter_changed,
                                        );
                                        if loading {
                                            ui.label(theme::faint(tr("file_tools.busy")));
                                            ui.spinner();
                                        } else if state.error.is_none() {
                                            ui.label(theme::faint(format!(
                                                "{} {}",
                                                state.search_results.len(),
                                                tr("file_tools.result_count")
                                            )));
                                        }
                                    }
                                },
                            );
                            effective_query
                        })
                        .inner;
                    (query_changed, filter_changed, port_query, effective_query)
                })
                .inner;

        egui::TopBottomPanel::bottom("file_search_footer")
            .resizable(false)
            .show_separator_line(true)
            .frame(
                egui::Frame::new()
                    .fill(theme::NAV_BG)
                    .inner_margin(egui::Margin::symmetric(14, 7)),
            )
            .show(context, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    if self.confirmation.is_some() {
                        key_hint(ui, "Esc", "取消");
                    } else if port_query.is_some() {
                        key_hint(ui, "Enter", "查询端口");
                        key_hint(ui, "Esc", "关闭");
                    } else if self.show_locks {
                        key_hint(ui, "Esc", "关闭");
                    } else {
                        key_hint(ui, "↑↓", "选择");
                        key_hint(ui, "Enter", "打开");
                        key_hint(ui, "Esc", "关闭");
                        key_hint(ui, "右键", "更多");
                        if screen_width >= 640.0 {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(theme::faint(":端口 查占用 · ext: 筛后缀"));
                                },
                            );
                        }
                    }
                });
            });

        if let Some(action) = self.confirmation.clone() {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(theme::BG)
                        .inner_margin(egui::Margin::same(14)),
                )
                .show(context, |ui| {
                    confirm(ui, &action, &mut self.confirmation, events);
                });
            return close;
        }

        if let Some(port) = port_query {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(theme::BG)
                        .inner_margin(egui::Margin::same(14)),
                )
                .show(context, |ui| match port {
                    Some(port) => {
                        theme::card_frame()
                            .inner_margin(egui::Margin::same(14))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 3.0;
                                        ui.label(theme::strong(
                                            ui,
                                            format!("{} :{port}", tr("file_tools.port_lookup")),
                                            14.5,
                                        ));
                                        ui.label(theme::muted("查看监听或占用该端口的本地进程"));
                                    });
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add(
                                                    theme::primary_button(format!(
                                                        "{} :{port}",
                                                        tr("file_tools.port_lookup")
                                                    ))
                                                    .icon(IconKind::Plug),
                                                )
                                                .clicked()
                                                || (enter_pressed && !ime_busy && !query_changed)
                                            {
                                                emit(events, FileToolsAction::Ports { port });
                                                close = true;
                                            }
                                        },
                                    );
                                });
                            });
                    }
                    None => theme::callout(ui, Tone::Info, tr("file_tools.port_hint")),
                });
            return close;
        }

        let shared = self.state.clone();
        let Ok(state) = shared.lock() else {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(theme::BG)
                        .inner_margin(egui::Margin::same(14)),
                )
                .show(context, |ui| {
                    theme::callout(ui, Tone::Danger, tr("file_tools.state_error"));
                });
            return close;
        };

        let input_changed = query_changed || filter_changed;
        let results_ready = !input_changed && search_results_ready(&state, &effective_query);
        let loading = search_is_loading(&state, &effective_query, input_changed);

        if state.search_results.is_empty() {
            self.selected = 0;
        } else if self.selected >= state.search_results.len() {
            self.selected = state.search_results.len() - 1;
        }

        if results_ready && !state.search_results.is_empty() {
            let previous = self.selected;
            let last = state.search_results.len() - 1;
            if nav_down {
                self.selected = (self.selected + 1).min(last);
            }
            if nav_up {
                self.selected = self.selected.saturating_sub(1);
            }
            if page_down {
                self.selected = (self.selected + 6).min(last);
            }
            if page_up {
                self.selected = self.selected.saturating_sub(6);
            }
            if self.selected != previous {
                self.scroll_to_selected = true;
                self.copied_path = None;
            }
        }

        if results_ready
            && enter_pressed
            && !ime_busy
            && !self.show_locks
            && !popup_open_before
            && let Some(row) = state.search_results.get(self.selected)
        {
            emit(
                events,
                FileToolsAction::Open {
                    path: row.path.clone(),
                },
            );
            close = true;
        } else if enter_pressed && !close && !ime_busy && !self.show_locks && !popup_open_before {
            self.focus = true;
        }

        let detail_visible = self.detail_open && can_show_detail && !self.show_locks;
        if detail_visible {
            let detail_width = (screen_width * 0.34).clamp(248.0, 300.0);
            egui::SidePanel::right("file_search_detail")
                .resizable(false)
                .show_separator_line(true)
                .exact_width(detail_width)
                .frame(
                    egui::Frame::new()
                        .fill(theme::NAV_BG)
                        .inner_margin(egui::Margin::same(14)),
                )
                .show(context, |ui| {
                    let selected_row = state.search_results.get(self.selected);
                    if draw_detail_panel(
                        ui,
                        selected_row,
                        results_ready,
                        loading,
                        &mut self.copied_path,
                        events,
                    ) {
                        close = true;
                    }
                });
        }

        let highlight_terms = extract_highlight_terms(&self.query);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin {
                        left: 10,
                        right: 10,
                        top: 8,
                        bottom: 8,
                    }),
            )
            .show(context, |ui| {
                if let Some(error) = &state.error {
                    theme::callout(ui, Tone::Danger, error);
                    ui.add_space(6.0);
                }
                if self.show_locks {
                    if ui
                        .add(
                            theme::secondary_button(tr("file_tools.back_results"))
                                .icon(IconKind::Back),
                        )
                        .clicked()
                    {
                        self.show_locks = false;
                    }
                    ui.add_space(6.0);
                    lock_rows(ui, &state, &mut self.confirmation, events);
                    return;
                }
                if loading && state.search_results.is_empty() {
                    search_empty_state(ui, true, None);
                    return;
                }
                if results_ready && state.search_results.is_empty() {
                    if search_empty_state(
                        ui,
                        false,
                        (self.filter != QuickFilter::All).then_some(self.filter.label()),
                    ) {
                        self.filter = QuickFilter::All;
                        self.selected = 0;
                        self.scroll_to_selected = true;
                        self.copied_path = None;
                        self.focus = true;
                        emit(
                            events,
                            FileToolsAction::Search {
                                query: compose_search_query(&self.query, self.filter),
                            },
                        );
                    }
                    return;
                }

                let start = events.len();
                ui.spacing_mut().item_spacing.y = RESULT_ROW_SPACING;
                let scroll_to_selected = std::mem::take(&mut self.scroll_to_selected);
                let selected_index = self.selected;
                egui::ScrollArea::vertical()
                    .id_salt("file_search_results")
                    .auto_shrink([false, false])
                    .show_rows(
                        ui,
                        RESULT_HEIGHT,
                        state.search_results.len(),
                        |ui, range| {
                            if scroll_to_selected && !state.search_results.is_empty() {
                                let stride = RESULT_HEIGHT + RESULT_ROW_SPACING;
                                let origin_y = ui.cursor().top() - (range.start as f32) * stride;
                                let target_y = origin_y + (selected_index as f32) * stride;
                                let target = egui::Rect::from_min_size(
                                    egui::pos2(ui.cursor().left(), target_y),
                                    egui::vec2(ui.available_width().max(1.0), RESULT_HEIGHT),
                                );
                                ui.scroll_to_rect(target, None);
                            }
                            for index in range {
                                let row = &state.search_results[index];
                                let response = result_row(
                                    ui,
                                    row,
                                    self.selected == index,
                                    results_ready,
                                    &highlight_terms,
                                );
                                if results_ready {
                                    if (response.clicked() || response.secondary_clicked())
                                        && self.selected != index
                                    {
                                        self.selected = index;
                                        self.copied_path = None;
                                    }
                                    if response.double_clicked() {
                                        emit(
                                            events,
                                            FileToolsAction::Open {
                                                path: row.path.clone(),
                                            },
                                        );
                                        close = true;
                                    }
                                }
                                response.context_menu(|ui| {
                                    ui.add_enabled_ui(results_ready, |ui| {
                                        if ui.button("复制路径").clicked() {
                                            ui.ctx().copy_text(row.path.clone());
                                            self.copied_path = Some(row.path.clone());
                                            ui.close_menu();
                                        }
                                        ui.separator();
                                        path_menu(ui, &row.path, events, &mut self.confirmation);
                                    });
                                });
                            }
                        },
                    );
                if events[start..].iter().any(|event| {
                    matches!(
                        event,
                        SettingsEvent::FileTools(FileToolsAction::QueryLocks { .. })
                    )
                }) {
                    self.show_locks = true;
                }
            });
        close
    }
}

const DETAIL_MIN_WINDOW_WIDTH: f32 = 620.0;
const RESULT_HEIGHT: f32 = 52.0;
const RESULT_ROW_SPACING: f32 = 4.0;

fn can_show_detail_panel(width: f32) -> bool {
    width >= DETAIL_MIN_WINDOW_WIDTH
}

fn compose_search_query(raw: &str, filter: QuickFilter) -> String {
    let prefix = filter.syntax();
    if prefix.is_empty() {
        return raw.to_owned();
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix} {trimmed}")
    }
}

fn parse_port_query(raw: &str) -> Option<Option<u16>> {
    let query = raw.trim().strip_prefix(':')?;
    let query = query
        .strip_prefix("ports ")
        .or_else(|| query.strip_prefix("port "))
        .unwrap_or(query)
        .trim();
    Some(query.parse::<u16>().ok().filter(|&port| port != 0))
}

fn update_ime_state(composing: &mut bool, events: &[egui::Event]) -> bool {
    let was_composing = *composing;
    let mut had_ime_event = false;
    for event in events {
        match event {
            egui::Event::Ime(ime) => {
                had_ime_event = true;
                match ime {
                    egui::ImeEvent::Enabled => *composing = true,
                    egui::ImeEvent::Preedit(text) => *composing = !text.is_empty(),
                    egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled => *composing = false,
                }
            }
            egui::Event::WindowFocused(false) => *composing = false,
            _ => {}
        }
    }
    was_composing || *composing || had_ime_event
}

fn search_results_ready(state: &FileToolsState, query: &str) -> bool {
    !state.busy && state.error.is_none() && state.search_query.as_deref() == Some(query)
}

fn search_is_loading(state: &FileToolsState, query: &str, changed: bool) -> bool {
    changed || state.busy || (state.error.is_none() && state.search_query.as_deref() != Some(query))
}

fn detail_toggle_button(active: bool) -> theme::IconButton {
    theme::IconButton::new(
        if active {
            theme::ButtonKind::ChipSelected
        } else {
            theme::ButtonKind::Secondary
        },
        "详情",
    )
    .icon(IconKind::Info)
    .min_size(egui::vec2(64.0, 32.0))
}

fn filter_chip(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
    let enabled = ui.is_enabled();
    let text_color = if !enabled {
        theme::TEXT_FAINT
    } else if selected {
        theme::ACCENT_LIGHT
    } else {
        theme::TEXT_MUTED
    };
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        if selected {
            theme::bold(ui.ctx(), 12.5)
        } else {
            egui::FontId::proportional(12.5)
        },
        text_color,
    );
    let size = egui::vec2((galley.size().x + 20.0).max(46.0), 26.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = enabled && response.hovered();
        let (fill, border) = if !enabled {
            (theme::NAV_BG, theme::CARD_BORDER)
        } else if selected {
            (theme::ACCENT_SOFT, theme::ACCENT_LIGHT)
        } else if hovered {
            (theme::NAV_HOVER, theme::CARD_HOVER_BORDER)
        } else {
            (theme::CARD, theme::CARD_BORDER)
        };
        ui.painter().rect(
            rect,
            8,
            fill,
            theme::stroke(1.0, border),
            egui::StrokeKind::Inside,
        );
        ui.painter().galley(
            egui::pos2(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            text_color,
        );
    }
    response
}

fn key_hint(ui: &mut egui::Ui, key: &str, action: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        let galley = ui.painter().layout_no_wrap(
            key.to_owned(),
            egui::FontId::proportional(11.0),
            theme::TEXT,
        );
        let size = egui::vec2(galley.size().x + 10.0, 19.0);
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        if ui.is_rect_visible(rect) {
            ui.painter().rect(
                rect,
                5,
                theme::CONTROL,
                theme::stroke(1.0, theme::CARD_BORDER),
                egui::StrokeKind::Inside,
            );
            ui.painter().galley(
                egui::pos2(
                    rect.center().x - galley.size().x * 0.5,
                    rect.center().y - galley.size().y * 0.5,
                ),
                galley,
                theme::TEXT,
            );
        }
        ui.label(theme::muted(action));
    });
}

fn search_empty_state(ui: &mut egui::Ui, loading: bool, active_filter: Option<&str>) -> bool {
    let mut reset_filter = false;
    ui.add_space(28.0);
    ui.vertical_centered(|ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        if loading {
            ui.spinner();
            ui.label(theme::muted(tr("file_tools.busy")));
        } else {
            theme::icon(ui, IconKind::Search, theme::TEXT_FAINT);
            ui.label(theme::muted(tr("file_tools.no_results")));
            if let Some(filter) = active_filter {
                ui.label(theme::faint(format!("当前筛选：{filter}")));
                if ui.add(theme::secondary_button("查看全部")).clicked() {
                    reset_filter = true;
                }
            }
        }
    });
    reset_filter
}

struct CategoryMeta {
    label: &'static str,
    icon: IconKind,
    fg: egui::Color32,
    bg: egui::Color32,
    ext: Option<String>,
}

fn file_category_meta(row: &SearchResult) -> CategoryMeta {
    if row.is_directory {
        return CategoryMeta {
            label: "文件夹",
            icon: IconKind::Folder,
            fg: theme::WARNING,
            bg: theme::ORANGE_BG,
            ext: None,
        };
    }
    let ext = std::path::Path::new(&row.name)
        .extension()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .map(|value| value.chars().take(6).collect::<String>().to_uppercase());
    let (label, icon, fg, bg) = match ext.as_deref() {
        Some(
            "PNG" | "JPG" | "JPEG" | "WEBP" | "GIF" | "BMP" | "SVG" | "ICO" | "TIF" | "TIFF"
            | "HEIC" | "AVIF",
        ) => ("图片", IconKind::Image, theme::GREEN, theme::GREEN_BG),
        Some(
            "PDF" | "DOC" | "DOCX" | "XLS" | "XLSX" | "PPT" | "PPTX" | "TXT" | "MD" | "RTF" | "CSV"
            | "EPUB",
        ) => ("文档", IconKind::Note, theme::DANGER, theme::DANGER_BG),
        Some(
            "RS" | "TOML" | "PY" | "JS" | "TS" | "TSX" | "JSX" | "CPP" | "CC" | "C" | "H" | "HPP"
            | "JSON" | "YAML" | "YML" | "HTML" | "CSS" | "SQL" | "SH" | "PS1",
        ) => (
            "代码",
            IconKind::Terminal,
            theme::ACCENT_LIGHT,
            theme::ACCENT_SOFT,
        ),
        Some("MP4" | "MKV" | "MOV" | "AVI" | "WEBM" | "WMV") => {
            ("视频", IconKind::Play, theme::PURPLE, theme::PURPLE_BG)
        }
        Some("MP3" | "WAV" | "FLAC" | "AAC" | "OGG" | "M4A") => {
            ("音频", IconKind::Speaker, theme::PURPLE, theme::PURPLE_BG)
        }
        Some("ZIP" | "7Z" | "RAR" | "TAR" | "GZ" | "XZ") => {
            ("压缩包", IconKind::Folder, theme::ORANGE, theme::ORANGE_BG)
        }
        Some("EXE" | "MSI" | "DLL" | "BAT" | "CMD") => {
            ("应用程序", IconKind::Bolt, theme::ORANGE, theme::ORANGE_BG)
        }
        _ => ("文件", IconKind::Note, theme::TEXT_MUTED, theme::TOOL_CHIP),
    };
    CategoryMeta {
        label,
        icon,
        fg,
        bg,
        ext,
    }
}

fn draw_detail_panel(
    ui: &mut egui::Ui,
    row: Option<&SearchResult>,
    results_ready: bool,
    loading: bool,
    copied_path: &mut Option<String>,
    events: &mut Vec<SettingsEvent>,
) -> bool {
    let mut close = false;
    let Some(row) = row else {
        ui.add_space(28.0);
        ui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            if loading {
                ui.spinner();
                ui.label(theme::faint("正在刷新结果…"));
            } else {
                theme::icon(ui, IconKind::Info, theme::TEXT_FAINT);
                ui.label(theme::faint("选择一项查看详情"));
            }
        });
        return false;
    };

    let meta = file_category_meta(row);
    let parent = std::path::Path::new(&row.path)
        .parent()
        .map_or_else(|| row.path.clone(), |parent| parent.display().to_string());
    let category_text = match &meta.ext {
        Some(ext) => format!("{} · {ext}", meta.label),
        None => meta.label.to_owned(),
    };

    egui::ScrollArea::vertical()
        .id_salt("file_search_detail_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 10.0;

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let (icon_rect, _) =
                    ui.allocate_exact_size(egui::vec2(42.0, 42.0), egui::Sense::hover());
                if ui.is_rect_visible(icon_rect) {
                    ui.painter().rect(
                        icon_rect,
                        8,
                        meta.bg,
                        theme::stroke(1.0, theme::CARD_BORDER),
                        egui::StrokeKind::Inside,
                    );
                    theme::draw_icon(
                        ui.painter(),
                        egui::Rect::from_center_size(icon_rect.center(), egui::vec2(18.0, 18.0)),
                        meta.icon,
                        meta.fg,
                    );
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    ui.add(egui::Label::new(theme::strong(ui, &row.name, 14.0)).wrap())
                        .on_hover_text(&row.name);
                    theme::pill(ui, &category_text, meta.fg, meta.bg);
                });
            });

            if !results_ready {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if loading {
                        ui.spinner();
                    }
                    ui.label(theme::faint("正在刷新结果…"));
                });
            }

            egui::Frame::new()
                .fill(theme::BG)
                .stroke(theme::stroke(1.0, theme::CARD_BORDER))
                .corner_radius(8)
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 8.0;
                    detail_kv(ui, "类别", &category_text);
                    if !row.is_directory {
                        detail_kv(ui, "大小", &bytes(row.logical_size));
                    }
                    if !row.is_directory
                        && row.allocated_size > 0
                        && row.allocated_size != row.logical_size
                    {
                        detail_kv(ui, "占用", &bytes(row.allocated_size));
                    }
                    detail_block(ui, "所在位置", &parent);
                    detail_block(ui, "完整路径", &row.path);
                });

            ui.add_enabled_ui(results_ready, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let full_w = ui.available_width();
                if ui
                    .add(
                        theme::primary_button(tr("file_tools.open"))
                            .icon(IconKind::Play)
                            .min_size(egui::vec2(full_w, 32.0)),
                    )
                    .clicked()
                {
                    emit(
                        events,
                        FileToolsAction::Open {
                            path: row.path.clone(),
                        },
                    );
                    close = true;
                }
                if ui
                    .add(
                        theme::secondary_button(tr("file_tools.explorer"))
                            .icon(IconKind::Folder)
                            .min_size(egui::vec2(full_w, 30.0)),
                    )
                    .clicked()
                {
                    emit(
                        events,
                        FileToolsAction::Explorer {
                            path: row.path.clone(),
                        },
                    );
                }
                let copied = copied_path.as_deref() == Some(row.path.as_str());
                if ui
                    .add(
                        theme::secondary_button(if copied {
                            "已复制路径"
                        } else {
                            "复制路径"
                        })
                        .icon(if copied {
                            IconKind::Check
                        } else {
                            IconKind::Copy
                        })
                        .min_size(egui::vec2(full_w, 30.0)),
                    )
                    .clicked()
                {
                    ui.ctx().copy_text(row.path.clone());
                    *copied_path = Some(row.path.clone());
                }
            });
        });
    close
}

fn detail_kv(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(theme::faint(label));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(theme::muted(value)).truncate());
        });
    });
}

fn detail_block(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.label(theme::faint(label));
        ui.add(egui::Label::new(RichText::new(value).size(12.0).color(theme::TEXT_MUTED)).wrap());
    });
}

fn extract_highlight_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut quoted = false;
    let mut current = String::new();
    for ch in query.chars() {
        if ch == '"' {
            quoted = !quoted;
        } else if ch.is_whitespace() && !quoted {
            if !current.is_empty() {
                push_highlight_term(&mut terms, std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        push_highlight_term(&mut terms, current);
    }
    terms
}

fn push_highlight_term(terms: &mut Vec<String>, token: String) {
    if token.starts_with('!') {
        return;
    }
    let lower = token.to_lowercase();
    if lower == "file:"
        || lower == "folder:"
        || lower.starts_with("ext:")
        || lower.starts_with("size:")
        || lower.starts_with("dm:")
        || lower.starts_with("modified:")
        || lower.starts_with("mtime:")
        || lower.starts_with("date:")
        || lower.starts_with(['>', '<', '='])
        || lower.contains(['\\', ':'])
    {
        return;
    }
    for part in token.split(['*', '?']) {
        if !part.is_empty() {
            terms.push(part.to_lowercase());
        }
    }
}

fn find_highlight_spans(text: &str, terms: &[String]) -> Vec<(usize, usize)> {
    if text.is_empty() || terms.is_empty() {
        return Vec::new();
    }
    let chars: Vec<(usize, usize, char)> = text
        .char_indices()
        .map(|(start, ch)| (start, start + ch.len_utf8(), ch))
        .collect();
    let mut spans = Vec::new();
    for term in terms {
        let needle: Vec<char> = term.chars().collect();
        if needle.is_empty() || needle.len() > chars.len() {
            continue;
        }
        let mut idx = 0;
        while idx + needle.len() <= chars.len() {
            let matched = chars[idx..idx + needle.len()]
                .iter()
                .zip(&needle)
                .all(|((_, _, a), b)| a.to_lowercase().eq(b.to_lowercase()));
            if matched {
                spans.push((chars[idx].0, chars[idx + needle.len() - 1].1));
                idx += needle.len();
            } else {
                idx += 1;
            }
        }
    }
    if spans.is_empty() {
        return spans;
    }
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn layout_highlighted_line(
    ui: &egui::Ui,
    text: &str,
    terms: &[String],
    base_color: egui::Color32,
    selected: bool,
    interactive: bool,
    max_width: f32,
) -> Arc<egui::Galley> {
    let font = theme::bold(ui.ctx(), 14.0);
    let mut job = egui::text::LayoutJob {
        wrap: egui::text::TextWrapping::truncate_at_width(max_width.max(1.0)),
        ..Default::default()
    };
    let spans = if interactive {
        find_highlight_spans(text, terms)
    } else {
        Vec::new()
    };
    let normal = egui::TextFormat {
        font_id: font.clone(),
        color: base_color,
        ..Default::default()
    };
    let highlight = egui::TextFormat {
        font_id: font,
        color: theme::ACCENT_LIGHT,
        background: if selected {
            egui::Color32::TRANSPARENT
        } else {
            theme::ACCENT_SOFT
        },
        underline: if selected {
            theme::stroke(1.5, theme::ACCENT_LIGHT)
        } else {
            egui::Stroke::NONE
        },
        ..Default::default()
    };
    let mut cursor = 0;
    for (start, end) in spans {
        if start > cursor {
            job.append(&text[cursor..start], 0.0, normal.clone());
        }
        job.append(&text[start..end], 0.0, highlight.clone());
        cursor = end;
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0, normal);
    }
    ui.fonts(|fonts| fonts.layout_job(job))
}

/// Search result row: type badge, bold highlighted name over parent path, size on the right.
fn result_row(
    ui: &mut egui::Ui,
    row: &SearchResult,
    selected: bool,
    interactive: bool,
    highlight_terms: &[String],
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), RESULT_HEIGHT),
        egui::Sense::click(),
    );
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let painter = ui.painter();
    if selected && interactive {
        painter.rect(
            rect,
            8,
            theme::ACCENT_SOFT,
            theme::stroke(1.0, theme::CARD_HOVER_BORDER),
            egui::StrokeKind::Inside,
        );
        let indicator = egui::Rect::from_min_size(
            egui::pos2(rect.left() + 3.0, rect.top() + 10.0),
            egui::vec2(3.0, rect.height() - 20.0),
        );
        painter.rect_filled(indicator, 2, theme::ACCENT_LIGHT);
    } else if interactive && response.hovered() {
        painter.rect_filled(rect, 8, theme::NAV_HOVER);
    } else if selected {
        painter.rect_filled(rect, 8, theme::CARD);
    }

    let meta = file_category_meta(row);
    let badge = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 34.0, rect.center().y),
        egui::vec2(40.0, 28.0),
    );
    let badge_bg = if interactive { meta.bg } else { theme::CARD };
    let badge_fg = if interactive {
        meta.fg
    } else {
        theme::TEXT_FAINT
    };
    painter.rect_filled(badge, 8, badge_bg);
    if row.is_directory || meta.ext.is_none() {
        theme::draw_icon(
            painter,
            egui::Rect::from_center_size(badge.center(), egui::vec2(14.0, 14.0)),
            meta.icon,
            badge_fg,
        );
    } else if let Some(ext) = &meta.ext {
        let short_ext: String = ext.chars().take(4).collect();
        painter.text(
            badge.center(),
            egui::Align2::CENTER_CENTER,
            short_ext,
            theme::bold(ui.ctx(), 10.5),
            badge_fg,
        );
    }

    let text_left = badge.right() + 12.0;
    let size_text = if row.is_directory {
        tr("file_tools.folder")
    } else {
        bytes(row.logical_size)
    };
    let size_color = if interactive {
        theme::TEXT_MUTED
    } else {
        theme::TEXT_FAINT
    };
    let size = painter.text(
        egui::pos2(rect.right() - 12.0, rect.center().y),
        egui::Align2::RIGHT_CENTER,
        size_text,
        egui::FontId::proportional(12.5),
        size_color,
    );
    let width = (size.left() - 14.0 - text_left).max(40.0);
    let clip = egui::Rect::from_min_max(
        egui::pos2(text_left, rect.top()),
        egui::pos2(text_left + width, rect.bottom()),
    );
    let text_painter = painter.with_clip_rect(clip.intersect(ui.clip_rect()));

    let name_color = if interactive {
        theme::TEXT
    } else {
        theme::TEXT_FAINT
    };
    let name_galley = layout_highlighted_line(
        ui,
        &row.name,
        highlight_terms,
        name_color,
        selected,
        interactive,
        width,
    );
    text_painter.galley(
        egui::pos2(text_left, rect.top() + 8.0),
        name_galley,
        name_color,
    );

    let folder = std::path::Path::new(&row.path)
        .parent()
        .map_or_else(|| row.path.clone(), |parent| parent.display().to_string());
    let mut folder_job = egui::text::LayoutJob::simple_singleline(
        folder,
        egui::FontId::proportional(12.0),
        size_color,
    );
    folder_job.wrap = egui::text::TextWrapping::truncate_at_width(width);
    let folder_galley = ui.fonts(|fonts| fonts.layout_job(folder_job));
    text_painter.galley(
        egui::pos2(text_left, rect.top() + 30.0),
        folder_galley,
        size_color,
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_results(count: usize) -> Vec<SearchResult> {
        (0..count)
            .map(|index| SearchResult {
                path: format!(r"D:\资料\报告\年度报告-{index:02}.pdf"),
                name: format!("年度报告-{index:02}.pdf"),
                logical_size: 1024 * (index as u64 + 1),
                allocated_size: 4096 * (index as u64 + 1),
                is_directory: false,
                score: 500,
            })
            .collect()
    }

    fn run_search_frame(
        context: &egui::Context,
        view: &mut SearchView,
        size: egui::Vec2,
        input_events: Vec<egui::Event>,
    ) -> (bool, Vec<SettingsEvent>, egui::FullOutput) {
        let mut events = Vec::new();
        let mut close = false;
        let output = context.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events: input_events,
                ..Default::default()
            },
            |context| {
                close = view.draw(context, &mut events);
            },
        );
        (close, events, output)
    }

    fn output_contains_text(output: &egui::FullOutput, needle: &str) -> bool {
        output.shapes.iter().any(|shape| match &shape.shape {
            egui::Shape::Text(text) => text.galley.text().contains(needle),
            _ => false,
        })
    }

    #[test]
    fn disk_report_updates_preserve_selection_until_the_scan_target_changes() {
        let mut panel = DiskPanel::new(
            "disk_analysis",
            Default::default(),
            Default::default(),
            egui::Context::default(),
        );
        let mut report = SharedDiskReport {
            target: r"C:\first".into(),
            treemap: Arc::new(Node {
                id: r"C:\first".into(),
                label: "first".into(),
                bytes: 1,
                children: Vec::new(),
            }),
            top_files: Vec::new(),
            extensions: Vec::new(),
            logical_size: 1,
            allocated_size: 1,
            file_count: 1,
            directory_count: 0,
        };
        panel.update_report(&report);
        panel.selected_file = Some("selected".into());
        panel.set_page("disk_top_files");
        panel.update_report(&report);
        panel.set_page("disk_analysis");
        assert_eq!(panel.selected_file.as_deref(), Some("selected"));
        report.target = r"C:\".into();
        panel.update_report(&report);
        assert_eq!(panel.last_target, r"C:\");
        assert!(panel.selected_file.is_none());
    }

    #[test]
    fn top_file_cards_keep_both_sizes_visible_with_very_long_paths() {
        let entry = DiskEntry {
            name: "a-very-long-file-name".repeat(40),
            path: format!(r"C:\{}\file.bin", r"very-long-directory\".repeat(100)),
            logical_size: 4 * 1024 * 1024 * 1024,
            allocated_size: 4 * 1024 * 1024 * 1024,
            is_directory: false,
            file_ref_number: 1,
            volume_serial: 1,
        };
        for width in [280.0, 480.0, 1000.0] {
            let context = egui::Context::default();
            let mut row_rect = egui::Rect::NOTHING;
            let output = context.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 200.0),
                    )),
                    ..Default::default()
                },
                |context| {
                    egui::CentralPanel::default().show(context, |ui| {
                        row_rect =
                            disk_file_row(ui, &entry, 1, entry.logical_size * 2, "Dynamic", true)
                                .rect;
                    });
                },
            );
            assert!(row_rect.right() <= width);
            for label in ["4.0 GiB", "分配: 4.0 GiB"] {
                let (clip, text) = output
                    .shapes
                    .iter()
                    .find_map(|shape| {
                        let egui::Shape::Text(text) = &shape.shape else {
                            return None;
                        };
                        (text.galley.text() == label).then_some((shape.clip_rect, text))
                    })
                    .expect("size labels must remain visible");
                let bounds = text.galley.rect.translate(text.pos.to_vec2());
                assert!(
                    row_rect.contains_rect(bounds),
                    "{width}: {label}: {bounds:?}"
                );
                assert!(clip.contains_rect(bounds), "{width}: {label} was clipped");
            }
            assert!(
                !output_contains_text(&output, "%"),
                "{width}: top file row must not show percentages"
            );
            for shape in &output.shapes {
                if let egui::Shape::Text(text) = &shape.shape {
                    assert!(
                        text.galley.rect.translate(text.pos.to_vec2()).right()
                            <= row_rect.right() + 0.5
                    );
                }
            }
        }
    }

    #[test]
    fn stale_or_failed_search_results_cannot_be_opened() {
        let mut state = FileToolsState {
            search_query: Some("first".into()),
            ..Default::default()
        };
        assert!(search_results_ready(&state, "first"));
        assert!(!search_results_ready(&state, "second"));
        state.error = Some("invalid regex".into());
        assert!(!search_results_ready(&state, "first"));
        state.error = None;
        state.busy = true;
        assert!(!search_results_ready(&state, "first"));
    }

    #[test]
    fn quick_filters_compose_global_search_syntax() {
        assert_eq!(compose_search_query("", QuickFilter::All), "");
        assert_eq!(compose_search_query("报告", QuickFilter::All), "报告");
        assert_eq!(compose_search_query("", QuickFilter::Files), "file:");
        assert_eq!(
            compose_search_query("报告", QuickFilter::Files),
            "file: 报告"
        );
        assert_eq!(
            compose_search_query("项目", QuickFilter::Folders),
            "folder: 项目"
        );
        assert!(compose_search_query("截图", QuickFilter::Images).starts_with("ext:png;jpg;jpeg;"));
        assert!(compose_search_query("合同", QuickFilter::Documents).ends_with(" 合同"));
    }

    #[test]
    fn empty_query_refreshing_avoids_false_no_results_and_blocks_stale_enter() {
        let state = Arc::new(Mutex::new(FileToolsState {
            search_results: Vec::new(),
            search_query: None,
            busy: false,
            ..Default::default()
        }));
        let context = egui::Context::default();
        let mut view = SearchView::new(state.clone());

        let (_, _, loading_output) =
            run_search_frame(&context, &mut view, egui::vec2(900.0, 620.0), Vec::new());
        assert!(search_is_loading(&state.lock().unwrap(), "", false));
        assert!(!output_contains_text(
            &loading_output,
            &tr("file_tools.no_results")
        ));

        state.lock().unwrap().search_query = Some(String::new());
        let (_, _, empty_output) =
            run_search_frame(&context, &mut view, egui::vec2(900.0, 620.0), Vec::new());
        assert!(output_contains_text(
            &empty_output,
            &tr("file_tools.no_results")
        ));

        {
            let mut guard = state.lock().unwrap();
            guard.search_results = sample_results(2);
            guard.search_query = Some("old".into());
        }
        view.query = "new".into();
        let (close, events, _) = run_search_frame(
            &context,
            &mut view,
            egui::vec2(900.0, 620.0),
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: Some(egui::Key::Enter),
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(!close);
        assert!(events.is_empty());
    }

    #[test]
    fn ime_composition_blocks_accidental_enter_and_escape() {
        let state = Arc::new(Mutex::new(FileToolsState {
            search_results: sample_results(3),
            search_query: Some("报告".into()),
            ..Default::default()
        }));
        let context = egui::Context::default();
        let mut view = SearchView::with_query(state.clone(), "报告", 0);

        let key_press = |key| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };

        let (close, events, _) = run_search_frame(
            &context,
            &mut view,
            egui::vec2(900.0, 620.0),
            vec![
                egui::Event::Ime(egui::ImeEvent::Enabled),
                egui::Event::Ime(egui::ImeEvent::Preedit("bao'gao".into())),
                key_press(egui::Key::Enter),
            ],
        );
        assert!(!close);
        assert!(events.is_empty());

        let (close, events, _) = run_search_frame(
            &context,
            &mut view,
            egui::vec2(900.0, 620.0),
            vec![key_press(egui::Key::Escape)],
        );
        assert!(!close);
        assert!(events.is_empty());

        let (close, events, _) = run_search_frame(
            &context,
            &mut view,
            egui::vec2(900.0, 620.0),
            vec![
                egui::Event::Ime(egui::ImeEvent::Commit(String::new())),
                egui::Event::Ime(egui::ImeEvent::Disabled),
                key_press(egui::Key::Enter),
            ],
        );
        assert!(!close);
        assert!(events.is_empty());

        let (close, events, _) = run_search_frame(
            &context,
            &mut view,
            egui::vec2(900.0, 620.0),
            vec![key_press(egui::Key::Enter)],
        );
        assert!(close);
        assert!(matches!(
            events.as_slice(),
            [SettingsEvent::FileTools(FileToolsAction::Open { path })]
                if path == r"D:\资料\报告\年度报告-00.pdf"
        ));
    }

    #[test]
    fn keyboard_navigation_selects_and_opens_target_and_port_query_works() {
        let state = Arc::new(Mutex::new(FileToolsState {
            search_results: sample_results(12),
            search_query: Some("报告".into()),
            ..Default::default()
        }));
        let context = egui::Context::default();
        let mut view = SearchView::with_query(state, "报告", 0);
        view.detail_open = false;
        let key_press = |key| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };

        for _ in 0..10 {
            run_search_frame(
                &context,
                &mut view,
                egui::vec2(900.0, 360.0),
                vec![key_press(egui::Key::ArrowDown)],
            );
        }
        assert_eq!(view.selected, 10);
        let (_, _, scrolled_output) =
            run_search_frame(&context, &mut view, egui::vec2(900.0, 360.0), Vec::new());
        assert!(output_contains_text(&scrolled_output, "年度报告-10.pdf"));

        run_search_frame(
            &context,
            &mut view,
            egui::vec2(900.0, 360.0),
            vec![key_press(egui::Key::ArrowUp)],
        );
        assert_eq!(view.selected, 9);

        let (close, events, _) = run_search_frame(
            &context,
            &mut view,
            egui::vec2(900.0, 360.0),
            vec![key_press(egui::Key::Enter)],
        );
        assert!(close);
        assert!(matches!(
            events.as_slice(),
            [SettingsEvent::FileTools(FileToolsAction::Open { path })]
                if path == r"D:\资料\报告\年度报告-09.pdf"
        ));

        view.query = ":port 8080".into();
        let (close, events, _) = run_search_frame(
            &context,
            &mut view,
            egui::vec2(900.0, 420.0),
            vec![key_press(egui::Key::Enter)],
        );
        assert!(close);
        assert!(matches!(
            events.as_slice(),
            [SettingsEvent::FileTools(FileToolsAction::Ports {
                port: 8080
            })]
        ));
    }

    #[test]
    fn detail_panel_shows_on_wide_screen_and_collapses_on_narrow_screen() {
        let state = Arc::new(Mutex::new(FileToolsState {
            search_results: sample_results(2),
            search_query: Some("报告".into()),
            ..Default::default()
        }));
        let context = egui::Context::default();
        let mut view = SearchView::with_query(state, "报告", 1);

        let (_, _, wide_output) =
            run_search_frame(&context, &mut view, egui::vec2(900.0, 620.0), Vec::new());
        assert!(output_contains_text(&wide_output, "完整路径"));
        assert!(output_contains_text(
            &wide_output,
            r"D:\资料\报告\年度报告-01.pdf"
        ));

        let (_, _, narrow_output) =
            run_search_frame(&context, &mut view, egui::vec2(520.0, 420.0), Vec::new());
        assert!(!can_show_detail_panel(520.0));
        assert!(!output_contains_text(&narrow_output, "完整路径"));
    }

    #[test]
    fn highlight_spans_handles_unicode_and_ignores_search_operators() {
        let terms = extract_highlight_terms(r#"ext:pdf !draft file: "年度" *.rs C:\docs"#);
        assert_eq!(terms, vec!["年度", ".rs"]);
        let spans = find_highlight_spans("2026年度汇总.rs", &terms);
        assert_eq!(spans.len(), 2);
        assert_eq!(&"2026年度汇总.rs"[spans[0].0..spans[0].1], "年度");
        assert_eq!(&"2026年度汇总.rs"[spans[1].0..spans[1].1], ".rs");

        // Multi-byte case-folding characters must never panic on byte offsets.
        let unicode_spans = find_highlight_spans("İstanbul_report.txt", &["report".into()]);
        assert_eq!(unicode_spans.len(), 1);
        assert_eq!(
            &"İstanbul_report.txt"[unicode_spans[0].0..unicode_spans[0].1],
            "report"
        );
    }

    fn sample_disk_report(target: &str) -> SharedDiskReport {
        SharedDiskReport {
            target: target.into(),
            treemap: Arc::new(Node {
                id: target.into(),
                label: target.into(),
                bytes: 4096,
                children: Vec::new(),
            }),
            top_files: Vec::new(),
            extensions: Vec::new(),
            logical_size: 4096,
            allocated_size: 4096,
            file_count: 1,
            directory_count: 1,
        }
    }

    fn run_disk_frame(
        context: &egui::Context,
        panel: &mut DiskPanel,
        time: f64,
        input_events: Vec<egui::Event>,
    ) -> (Vec<SettingsEvent>, egui::FullOutput) {
        let mut events = Vec::new();
        let output = context.run(
            egui::RawInput {
                time: Some(time),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 680.0),
                )),
                events: input_events,
                ..Default::default()
            },
            |context| {
                egui::CentralPanel::default().show(context, |ui| {
                    panel.draw(ui, &mut events);
                });
            },
        );
        (events, output)
    }

    fn text_center(output: &egui::FullOutput, needle: &str) -> egui::Pos2 {
        output
            .shapes
            .iter()
            .find_map(|clipped| {
                let egui::Shape::Text(text) = &clipped.shape else {
                    return None;
                };
                (text.galley.text() == needle)
                    .then(|| egui::Rect::from_min_size(text.pos, text.galley.size()).center())
            })
            .unwrap_or_else(|| panic!("expected UI text {needle:?}"))
    }

    fn click_point(
        context: &egui::Context,
        panel: &mut DiskPanel,
        time: f64,
        position: egui::Pos2,
    ) -> Vec<SettingsEvent> {
        let mut events = Vec::new();
        for (step, pressed) in [true, false].into_iter().enumerate() {
            let (frame_events, _) = run_disk_frame(
                context,
                panel,
                time + step as f64 * 0.005,
                vec![
                    egui::Event::PointerMoved(position),
                    egui::Event::PointerButton {
                        pos: position,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            events.extend(frame_events);
        }
        events
    }

    #[test]
    fn rapid_disk_filter_typing_coalesces_requests_and_wakes_for_last_character() {
        let state = Arc::new(Mutex::new(FileToolsState {
            disk: Some(sample_disk_report(r"C:\work")),
            disk_revision: 1,
            ..Default::default()
        }));
        let context = egui::Context::default();
        let mut panel = DiskPanel::new("disk_analysis", state, Default::default(), context.clone());

        let (events, initial) = run_disk_frame(&context, &mut panel, 0.0, Vec::new());
        assert!(events.is_empty());
        let filter_pos = text_center(&initial, &tr("file_tools.filter"));
        assert!(click_point(&context, &mut panel, 0.01, filter_pos).is_empty());

        for (time, ch) in [(0.02, "m"), (0.08, "p"), (0.13, "4")] {
            let (events, output) = run_disk_frame(
                &context,
                &mut panel,
                time,
                vec![egui::Event::Text(ch.into())],
            );
            assert!(events.is_empty());
            let delay = output
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .unwrap()
                .repaint_delay;
            assert!(delay <= DISK_FILTER_DEBOUNCE);
        }

        // An intermediate repaint before the deadline must re-arm the remaining wakeup delay.
        let (events, mid_output) = run_disk_frame(&context, &mut panel, 0.19, Vec::new());
        assert!(events.is_empty());
        let remaining = mid_output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .unwrap()
            .repaint_delay;
        assert!(remaining <= Duration::from_millis(65));

        let (events, _) = run_disk_frame(&context, &mut panel, 0.26, Vec::new());
        assert!(matches!(
            events.as_slice(),
            [SettingsEvent::FileTools(FileToolsAction::FilterDisk { target, filter })]
                if target == r"C:\work" && filter == "mp4"
        ));

        let (after, _) = run_disk_frame(&context, &mut panel, 0.40, Vec::new());
        assert!(after.is_empty());
    }

    #[test]
    fn switching_disk_pages_flushes_pending_filter_immediately() {
        let state = Arc::new(Mutex::new(FileToolsState {
            disk: Some(sample_disk_report(r"C:\work")),
            disk_revision: 1,
            ..Default::default()
        }));
        let context = egui::Context::default();
        let mut panel = DiskPanel::new("disk_analysis", state, Default::default(), context.clone());

        let (_, initial) = run_disk_frame(&context, &mut panel, 0.0, Vec::new());
        let filter_pos = text_center(&initial, &tr("file_tools.filter"));
        click_point(&context, &mut panel, 0.01, filter_pos);

        let (events, _) = run_disk_frame(
            &context,
            &mut panel,
            0.02,
            vec![egui::Event::Text("log".into())],
        );
        assert!(events.is_empty());
        assert!(panel.pending_filter.is_some());

        panel.set_page("disk_top_files");
        let (events, _) = run_disk_frame(&context, &mut panel, 0.05, Vec::new());
        assert!(matches!(
            events.as_slice(),
            [SettingsEvent::FileTools(FileToolsAction::FilterDisk { target, filter })]
                if target == r"C:\work" && filter == "log"
        ));
        assert!(panel.pending_filter.is_none());

        let unlock_state = Arc::new(Mutex::new(FileToolsState {
            disk: Some(sample_disk_report(r"C:\work")),
            disk_revision: 1,
            ..Default::default()
        }));
        let unlock_context = egui::Context::default();
        let mut unlock_panel = DiskPanel::new(
            "disk_analysis",
            unlock_state,
            Default::default(),
            unlock_context.clone(),
        );
        let (_, unlock_initial) =
            run_disk_frame(&unlock_context, &mut unlock_panel, 0.0, Vec::new());
        let unlock_filter_pos = text_center(&unlock_initial, &tr("file_tools.filter"));
        click_point(&unlock_context, &mut unlock_panel, 0.01, unlock_filter_pos);
        let (events, _) = run_disk_frame(
            &unlock_context,
            &mut unlock_panel,
            0.02,
            vec![egui::Event::Text("tmp".into())],
        );
        assert!(events.is_empty());
        unlock_panel.set_page("file_unlock");
        let (events, _) = run_disk_frame(&unlock_context, &mut unlock_panel, 0.05, Vec::new());
        assert!(matches!(
            events.as_slice(),
            [SettingsEvent::FileTools(FileToolsAction::FilterDisk { target, filter })]
                if target == r"C:\work" && filter == "tmp"
        ));
    }

    #[test]
    fn manual_scan_emits_analyze_and_cancels_pending_debounced_filter() {
        let state = Arc::new(Mutex::new(FileToolsState {
            disk: Some(sample_disk_report(r"C:\work")),
            disk_revision: 1,
            ..Default::default()
        }));
        let context = egui::Context::default();
        let mut panel = DiskPanel::new(
            "disk_analysis",
            state.clone(),
            Default::default(),
            context.clone(),
        );

        let (_, initial) = run_disk_frame(&context, &mut panel, 0.0, Vec::new());
        let filter_pos = text_center(&initial, &tr("file_tools.filter"));
        let scan_pos = text_center(&initial, &tr("file_tools.start_scan"));
        click_point(&context, &mut panel, 0.01, filter_pos);

        let (events, _) = run_disk_frame(
            &context,
            &mut panel,
            0.02,
            vec![egui::Event::Text("rs".into())],
        );
        assert!(events.is_empty());
        assert!(panel.pending_filter.is_some());

        let events = click_point(&context, &mut panel, 0.05, scan_pos);
        assert!(matches!(
            events.as_slice(),
            [SettingsEvent::FileTools(FileToolsAction::Analyze { target, filter })]
                if target == r"C:\work" && filter == "rs"
        ));
        assert!(panel.pending_filter.is_none());

        let (later, _) = run_disk_frame(&context, &mut panel, 0.30, Vec::new());
        assert!(later.is_empty());

        // Switching the active report to a new target drops any pending filter for the old one.
        click_point(&context, &mut panel, 0.31, filter_pos);
        let (events, _) = run_disk_frame(
            &context,
            &mut panel,
            0.32,
            vec![egui::Event::Text("x".into())],
        );
        assert!(events.is_empty());
        assert!(panel.pending_filter.is_some());
        {
            let mut guard = state.lock().unwrap();
            guard.disk = Some(sample_disk_report(r"D:\other"));
            guard.disk_revision += 1;
        }
        let (events, _) = run_disk_frame(&context, &mut panel, 0.50, Vec::new());
        assert!(events.is_empty());
        assert!(panel.pending_filter.is_none());
    }

    #[test]
    fn drilled_top_files_and_extensions_hide_stale_root_emit_scope_once_and_return_to_root() {
        let root_tree = Arc::new(Node {
            id: r"C:\work".into(),
            label: "work".into(),
            bytes: 12_288,
            children: vec![
                Node {
                    id: r"C:\work\root-huge.iso".into(),
                    label: "root-huge.iso".into(),
                    bytes: 8_192,
                    children: Vec::new(),
                },
                Node {
                    id: r"C:\work\sub".into(),
                    label: "sub".into(),
                    bytes: 4_096,
                    children: vec![Node {
                        id: r"C:\work\sub\clip.mp4".into(),
                        label: "clip.mp4".into(),
                        bytes: 4_096,
                        children: Vec::new(),
                    }],
                },
            ],
        });
        let report = SharedDiskReport {
            target: r"C:\work".into(),
            treemap: root_tree,
            top_files: vec![DiskEntry {
                path: r"C:\work\root-huge.iso".into(),
                name: "root-huge.iso".into(),
                logical_size: 8_192,
                allocated_size: 8_192,
                is_directory: false,
                file_ref_number: 1,
                volume_serial: 1,
            }],
            extensions: vec![ExtensionStat {
                extension: "iso".into(),
                file_count: 1,
                logical_size: 8_192,
                allocated_size: 8_192,
            }],
            logical_size: 12_288,
            allocated_size: 12_288,
            file_count: 2,
            directory_count: 2,
        };
        let state = Arc::new(Mutex::new(FileToolsState {
            disk: Some(report),
            disk_revision: 1,
            ..Default::default()
        }));
        let context = egui::Context::default();
        let mut panel = DiskPanel::new(
            "disk_analysis",
            state.clone(),
            Default::default(),
            context.clone(),
        );
        let _ = run_disk_frame(&context, &mut panel, 0.0, Vec::new());

        // Drill into C:\work\sub via treemap root + child lookup.
        let sub_only = Arc::new(Node {
            id: r"C:\work\sub".into(),
            label: "sub".into(),
            bytes: 4_096,
            children: vec![Node {
                id: r"C:\work\sub\clip.mp4".into(),
                label: "clip.mp4".into(),
                bytes: 4_096,
                children: Vec::new(),
            }],
        });
        panel.tree.set_root(sub_only);
        assert_eq!(panel.tree.current_path(), Some(r"C:\work\sub"));

        panel.set_page("disk_top_files");
        let (events, loading_output) = run_disk_frame(&context, &mut panel, 0.1, Vec::new());
        assert!(matches!(
            events.as_slice(),
            [SettingsEvent::FileTools(FileToolsAction::ScopeDisk {
                target,
                scope,
                filter,
                revision: 1,
            })] if target == r"C:\work" && scope == r"C:\work\sub" && filter.is_empty()
        ));
        assert!(output_contains_text(&loading_output, r"C:\work\sub"));
        assert!(!output_contains_text(&loading_output, "root-huge.iso"));

        // Subsequent frames before the worker replies must not re-emit ScopeDisk.
        let (repeat_events, _) = run_disk_frame(&context, &mut panel, 0.2, Vec::new());
        assert!(repeat_events.is_empty());

        // Publishing a matching DiskScopeSummary shows the scoped file and extension.
        {
            let mut guard = state.lock().unwrap();
            guard.disk_scope = Some(DiskScopeSummary {
                root_target: r"C:\work".into(),
                scope_target: r"C:\work\sub".into(),
                top_files: vec![DiskEntry {
                    path: r"C:\work\sub\clip.mp4".into(),
                    name: "clip.mp4".into(),
                    logical_size: 4_096,
                    allocated_size: 4_096,
                    is_directory: false,
                    file_ref_number: 2,
                    volume_serial: 1,
                }],
                extensions: vec![ExtensionStat {
                    extension: "mp4".into(),
                    file_count: 1,
                    logical_size: 4_096,
                    allocated_size: 4_096,
                }],
                logical_size: 4_096,
                allocated_size: 4_096,
                matched_logical_size: 4_096,
                matched_allocated_size: 4_096,
                file_count: 1,
                directory_count: 1,
                matched_file_count: 1,
            });
            guard.disk_scope_revision = 1;
            guard.disk_scope_show_allocated = panel.config.show_allocated_size;
            guard.disk_scope_max_top_files = panel.config.max_top_files;
        }
        let (events, ready_output) = run_disk_frame(&context, &mut panel, 0.3, Vec::new());
        assert!(events.is_empty());
        assert!(output_contains_text(&ready_output, "clip.mp4"));
        assert!(!output_contains_text(&ready_output, "root-huge.iso"));

        panel.set_page("disk_extensions");
        let (events, ext_output) = run_disk_frame(&context, &mut panel, 0.4, Vec::new());
        assert!(events.is_empty());
        assert!(output_contains_text(&ext_output, "mp4"));
        assert!(!output_contains_text(&ext_output, "iso"));

        // Clicking "返回根目录" resets treemap navigation and immediately restores root view.
        let back_pos = text_center(&ext_output, &tr("file_tools.scope_back_root"));
        let _ = click_point(&context, &mut panel, 0.5, back_pos);
        assert_eq!(panel.tree.current_path(), Some(r"C:\work"));
        panel.set_page("disk_top_files");
        let (events, root_output) = run_disk_frame(&context, &mut panel, 0.6, Vec::new());
        assert!(events.is_empty());
        assert!(output_contains_text(&root_output, "root-huge.iso"));
    }

    #[test]
    fn initial_disk_home_shows_fixed_drives_starts_analysis_on_click_and_toggles_after_scan() {
        assert_eq!(drive_grid_columns(220.0), 1);
        assert_eq!(drive_grid_columns(560.0), 2);
        assert_eq!(drive_grid_columns(840.0), 3);
        assert_eq!(drive_grid_columns(1400.0), 4);

        let state = Arc::new(Mutex::new(FileToolsState {
            disk_drives: Some(vec![
                LocalDrive {
                    root: r"C:\".into(),
                    letter: 'C',
                    label: "系统".into(),
                    total_bytes: 500 * 1024 * 1024 * 1024,
                    free_bytes: 120 * 1024 * 1024 * 1024,
                },
                LocalDrive {
                    root: r"D:\".into(),
                    letter: 'D',
                    label: String::new(),
                    total_bytes: 1000 * 1024 * 1024 * 1024,
                    free_bytes: 600 * 1024 * 1024 * 1024,
                },
            ]),
            ..Default::default()
        }));
        let context = egui::Context::default();
        let mut panel = DiskPanel::new(
            "disk_analysis",
            state.clone(),
            Default::default(),
            context.clone(),
        );

        let (events, home_output) = run_disk_frame(&context, &mut panel, 0.0, Vec::new());
        assert!(events.is_empty());
        assert!(output_contains_text(&home_output, "系统 (C:)"));
        let d_title = format!("{} (D:)", tr("file_tools.local_disk"));
        assert!(output_contains_text(&home_output, &d_title));

        let d_pos = text_center(&home_output, &d_title);
        let events = click_point(&context, &mut panel, 0.05, d_pos);
        assert!(matches!(
            events.as_slice(),
            [SettingsEvent::FileTools(FileToolsAction::Analyze { target, filter })]
                if target == r"D:\" && filter.is_empty()
        ));
        assert_eq!(panel.target, r"D:\");

        // Once analyzed, the drive list stays collapsed so the treemap keeps full space,
        // and can be reopened on demand via the toolbar toggle.
        {
            let mut guard = state.lock().unwrap();
            guard.disk = Some(sample_disk_report(r"D:\"));
            guard.disk_revision = 1;
        }
        let (_, analyzed_output) = run_disk_frame(&context, &mut panel, 0.1, Vec::new());
        assert!(!panel.show_drives);
        assert!(!output_contains_text(&analyzed_output, "系统 (C:)"));

        let toggle_pos = text_center(&analyzed_output, &tr("file_tools.drives_button"));
        let _ = click_point(&context, &mut panel, 0.15, toggle_pos);
        assert!(panel.show_drives);
        let (_, reopened_output) = run_disk_frame(&context, &mut panel, 0.2, Vec::new());
        assert!(output_contains_text(&reopened_output, "系统 (C:)"));

        let back_pos = text_center(&reopened_output, &tr("file_tools.drives_back"));
        let _ = click_point(&context, &mut panel, 0.25, back_pos);
        assert!(!panel.show_drives);
    }

    fn run_disk_frame_sized(
        context: &egui::Context,
        panel: &mut DiskPanel,
        time: f64,
        size: egui::Vec2,
        input_events: Vec<egui::Event>,
    ) -> (Vec<SettingsEvent>, egui::FullOutput) {
        let mut events = Vec::new();
        let output = context.run(
            egui::RawInput {
                time: Some(time),
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events: input_events,
                ..Default::default()
            },
            |context| {
                egui::CentralPanel::default().show(context, |ui| {
                    panel.draw(ui, &mut events);
                });
            },
        );
        (events, output)
    }

    fn double_click_point(
        context: &egui::Context,
        panel: &mut DiskPanel,
        time: f64,
        position: egui::Pos2,
    ) -> Vec<SettingsEvent> {
        let mut events = Vec::new();
        for (step, pressed) in [true, false, true, false].into_iter().enumerate() {
            let (frame_events, _) = run_disk_frame(
                context,
                panel,
                time + step as f64 * 0.005,
                vec![
                    egui::Event::PointerMoved(position),
                    egui::Event::PointerButton {
                        pos: position,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            events.extend(frame_events);
        }
        events
    }

    #[test]
    fn size_compare_scale_and_directory_column_breakpoints_match_linear_rules() {
        let gib = 1024_u64 * 1024 * 1024;
        assert_eq!(linear_bar_width(0, 10 * gib, 200.0), 0.0);
        assert_eq!(linear_bar_width(10 * gib, 10 * gib, 200.0), 200.0);
        assert!((linear_bar_width(5 * gib, 10 * gib, 200.0) - 100.0).abs() < 0.01);
        assert_eq!(linear_bar_width(1, 10 * gib, 200.0), 2.0);
        assert_eq!(linear_bar_width(100, 0, 200.0), 0.0);

        assert_eq!(format_gib_ruler_tick(0), "0 GiB");
        assert_eq!(format_gib_ruler_tick(4096), "<0.01 GiB");
        assert_eq!(format_gib_ruler_tick(gib / 2), "0.50 GiB");
        assert_eq!(format_gib_ruler_tick(12 * gib), "12.0 GiB");
        assert_eq!(format_gib_ruler_tick(250 * gib), "250 GiB");

        let narrow = directory_column_layout(520.0);
        assert!(narrow.left_width.is_none());
        assert!(narrow.right_width.is_none());

        let medium = directory_column_layout(720.0);
        assert!(medium.left_width.is_some());
        assert!(medium.right_width.is_none());

        let wide = directory_column_layout(1000.0);
        assert!(wide.left_width.is_some());
        assert!(wide.right_width.is_some());
    }

    #[test]
    fn mode_b_directory_view_shares_path_and_filter_hides_d2d_canvas_and_navigates() {
        let gib = 1024_u64 * 1024 * 1024;
        let treemap = Arc::new(Node {
            id: r"D:\".into(),
            label: r"D:\".into(),
            bytes: 18 * gib,
            children: vec![
                Node {
                    id: r"D:\Games".into(),
                    label: "Games".into(),
                    bytes: 12 * gib,
                    children: vec![
                        Node {
                            id: r"D:\Games\pak0.bin".into(),
                            label: "pak0.bin".into(),
                            bytes: 8 * gib,
                            children: Vec::new(),
                        },
                        Node {
                            id: r"D:\Games\textures.dat".into(),
                            label: "textures.dat".into(),
                            bytes: 4 * gib,
                            children: Vec::new(),
                        },
                    ],
                },
                Node {
                    id: r"D:\Media".into(),
                    label: "Media".into(),
                    bytes: 4 * gib,
                    children: vec![Node {
                        id: r"D:\Media\movie.mkv".into(),
                        label: "movie.mkv".into(),
                        bytes: 4 * gib,
                        children: Vec::new(),
                    }],
                },
                Node {
                    id: r"D:\notes.txt".into(),
                    label: "notes.txt".into(),
                    bytes: 2 * gib,
                    children: Vec::new(),
                },
                Node {
                    id: "orbment:free-space:1".into(),
                    label: tr("file_tools.free_space"),
                    bytes: 200 * gib,
                    children: Vec::new(),
                },
            ],
        });
        let report = SharedDiskReport {
            target: r"D:\".into(),
            treemap,
            top_files: Vec::new(),
            extensions: Vec::new(),
            logical_size: 18 * gib,
            allocated_size: 18 * gib,
            file_count: 4,
            directory_count: 3,
        };
        let state = Arc::new(Mutex::new(FileToolsState {
            disk: Some(report),
            disk_revision: 1,
            ..Default::default()
        }));
        let context = egui::Context::default();
        let mut panel = DiskPanel::new("disk_analysis", state, Default::default(), context.clone());

        // Default mode is A (Treemap) and allows D2D canvas.
        let (_, mode_a_out) = run_disk_frame(&context, &mut panel, 0.0, Vec::new());
        assert_eq!(panel.view_mode, DiskViewMode::Treemap);
        assert!(panel.shows_d2d_canvas());

        // Switch to Mode B ("目录"): D2D canvas must be disabled immediately.
        let dir_btn = text_center(&mode_a_out, &tr("file_tools.view_directory"));
        let _ = click_point(&context, &mut panel, 0.05, dir_btn);
        assert_eq!(panel.view_mode, DiskViewMode::Directory);
        assert!(!panel.shows_d2d_canvas());

        let (_, dir_out) = run_disk_frame(&context, &mut panel, 0.10, Vec::new());
        assert!(output_contains_text(
            &dir_out,
            &tr("file_tools.col_size_compare")
        ));
        assert!(output_contains_text(&dir_out, "12.0 GiB"));
        assert!(!output_contains_text(&dir_out, "%"));
        // Synthetic free-space entry must not pollute Mode B or inflate the linear max.
        assert_eq!(panel.dir_cache.max_bytes, 12 * gib);
        assert!(!output_contains_text(
            &dir_out,
            &tr("file_tools.free_space")
        ));

        // Double-click "Games" in main table to drill down.
        let games_pos = dir_out
            .shapes
            .iter()
            .filter_map(|clipped| {
                let egui::Shape::Text(text) = &clipped.shape else {
                    return None;
                };
                (text.galley.text() == "Games")
                    .then(|| egui::Rect::from_min_size(text.pos, text.galley.size()).center())
            })
            .max_by(|a, b| a.x.total_cmp(&b.x))
            .expect("Games entry in center main table");
        let _ = double_click_point(&context, &mut panel, 0.15, games_pos);
        assert_eq!(panel.tree.current_path(), Some(r"D:\Games"));

        // Click file "pak0.bin" and verify right detail panel shows its full path.
        let (_, games_out) = run_disk_frame(&context, &mut panel, 0.22, Vec::new());
        let pak_pos = text_center(&games_out, "pak0.bin");
        let _ = click_point(&context, &mut panel, 0.25, pak_pos);
        let (_, detail_out) = run_disk_frame(&context, &mut panel, 0.28, Vec::new());
        assert!(output_contains_text(&detail_out, r"D:\Games\pak0.bin"));

        // On narrow screen, right detail collapses while main table remains visible.
        let (_, narrow_out) = run_disk_frame_sized(
            &context,
            &mut panel,
            0.30,
            egui::vec2(520.0, 600.0),
            Vec::new(),
        );
        assert!(output_contains_text(&narrow_out, "pak0.bin"));
        assert!(!output_contains_text(&narrow_out, r"D:\Games\pak0.bin"));

        // Set a filter, switch back to Mode A ("方格"), and confirm path + filter are preserved.
        panel.filter = "*.bin".into();
        panel.tree.set_filter("*.bin".into());
        let (_, wide_again_out) = run_disk_frame(&context, &mut panel, 0.32, Vec::new());
        let tree_btn = text_center(&wide_again_out, &tr("file_tools.view_treemap"));
        let _ = click_point(&context, &mut panel, 0.35, tree_btn);
        assert_eq!(panel.view_mode, DiskViewMode::Treemap);
        assert!(panel.shows_d2d_canvas());
        assert_eq!(panel.tree.current_path(), Some(r"D:\Games"));
        assert_eq!(panel.filter, "*.bin");

        // Switch back to Mode B and click sibling "Media" in left column.
        let (_, back_a_out) = run_disk_frame(&context, &mut panel, 0.40, Vec::new());
        let dir_btn = text_center(&back_a_out, &tr("file_tools.view_directory"));
        let _ = click_point(&context, &mut panel, 0.45, dir_btn);
        let (_, sib_out) = run_disk_frame(&context, &mut panel, 0.50, Vec::new());
        let media_pos = text_center(&sib_out, "Media");
        let _ = click_point(&context, &mut panel, 0.55, media_pos);
        assert_eq!(panel.tree.current_path(), Some(r"D:\Media"));

        // Click "↑ 上一级" to return to root.
        let (_, media_out) = run_disk_frame(&context, &mut panel, 0.60, Vec::new());
        let up_label = format!("↑ {}", tr("file_tools.nav_up"));
        let up_pos = text_center(&media_out, &up_label);
        let _ = click_point(&context, &mut panel, 0.65, up_pos);
        assert_eq!(panel.tree.current_path(), Some(r"D:\"));
    }

    #[test]
    fn top_files_page_uses_shared_linear_size_compare_without_percentages() {
        let gib = 1024_u64 * 1024 * 1024;
        let report = SharedDiskReport {
            target: r"C:\data".into(),
            treemap: Arc::new(Node {
                id: r"C:\data".into(),
                label: "data".into(),
                bytes: 12 * gib,
                children: Vec::new(),
            }),
            top_files: vec![
                DiskEntry {
                    path: r"C:\data\huge.iso".into(),
                    name: "huge.iso".into(),
                    logical_size: 8 * gib,
                    allocated_size: 8 * gib,
                    is_directory: false,
                    file_ref_number: 1,
                    volume_serial: 1,
                },
                DiskEntry {
                    path: r"C:\data\half.iso".into(),
                    name: "half.iso".into(),
                    logical_size: 4 * gib,
                    allocated_size: 4 * gib,
                    is_directory: false,
                    file_ref_number: 2,
                    volume_serial: 1,
                },
            ],
            extensions: Vec::new(),
            logical_size: 12 * gib,
            allocated_size: 12 * gib,
            file_count: 2,
            directory_count: 1,
        };
        let state = Arc::new(Mutex::new(FileToolsState {
            disk: Some(report),
            disk_revision: 1,
            ..Default::default()
        }));
        let context = egui::Context::default();
        let mut panel =
            DiskPanel::new("disk_top_files", state, Default::default(), context.clone());

        let (_, output) = run_disk_frame(&context, &mut panel, 0.0, Vec::new());
        assert!(output_contains_text(
            &output,
            &tr("file_tools.col_size_compare")
        ));
        assert!(output_contains_text(&output, "8.00 GiB"));
        assert!(output_contains_text(&output, "8.0 GiB"));
        assert!(output_contains_text(&output, "4.0 GiB"));
        assert!(!output_contains_text(&output, "%"));
    }
}
