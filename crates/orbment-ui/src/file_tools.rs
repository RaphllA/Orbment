use crate::{
    D2dContext,
    main_host::{CanvasPainter, SettingsEvent},
    theme::{self, IconKind, Tone},
    treemap::{NestedTreemap, TreemapEvent, bytes},
};
use egui::RichText;
use orbment_analyzer::{
    disk::{DiskEntry, DiskReport, ExtensionStat},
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
    Analyze { target: String, filter: String },
    FilterDisk { target: String, filter: String },
    Duplicates,
    QueryLocks { path: String },
    TerminateLock { lock: FileLock },
    CloseHandle { lock: FileLock },
    Open { path: String },
    Explorer { path: String },
    Terminal { path: String },
    Recycle { path: String },
    Search { query: String },
    Ports { port: u16 },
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

pub(crate) struct DiskPanel {
    pub page: String,
    state: SharedFileToolsState,
    tree: NestedTreemap,
    revision: Option<u64>,
    target: String,
    last_target: String,
    selected_file: Option<String>,
    filter: String,
    pending_filter: Option<PendingDiskFilter>,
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
            revision: None,
            target: String::new(),
            last_target: String::new(),
            selected_file: None,
            filter: String::new(),
            pending_filter: None,
            lock_path: String::new(),
            confirmation: None,
            config,
        }
    }
    pub fn set_page(&mut self, page: &str) {
        if page != self.page && page == "disk_analysis" {
            self.tree.refresh_if_empty();
        }
        self.page = page.into();
    }
    fn update_report(&mut self, report: &SharedDiskReport) {
        self.target = report.target.clone();
        if report.target != self.last_target {
            self.tree.set_root(report.treemap.clone());
            self.last_target = report.target.clone();
            self.selected_file = None;
            self.pending_filter = None;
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
        self.tree.configure_disk(&config);
        self.config = config;
    }
    pub fn canvas(&self, graphics: Rc<D2dContext>) -> Option<(egui::Rect, CanvasPainter)> {
        if self.page == "disk_analysis" && self.confirmation.is_none() {
            self.tree.canvas(graphics)
        } else {
            None
        }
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
                self.pending_filter = None;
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
        theme::page_content_frame().show(ui, |ui| {
            theme::card_frame()
                .inner_margin(egui::Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.target)
                                .hint_text(tr("file_tools.target_hint"))
                                .margin(egui::Margin::symmetric(12, 8))
                                .desired_width((ui.available_width() - 250.0).max(120.0)),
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
                            emit(
                                events,
                                FileToolsAction::Analyze {
                                    target: self.target.trim().into(),
                                    filter: self.filter.clone(),
                                },
                            );
                        }
                        if state.busy {
                            ui.spinner();
                        }
                    });
                    if let Some(report) = &state.disk {
                        ui.add_space(8.0);
                        ui.horizontal_wrapped(|ui| {
                            for (title, value) in [
                                (
                                    tr("file_tools.files_and_folders"),
                                    format!("{} / {}", report.file_count, report.directory_count),
                                ),
                                (tr("file_tools.allocated"), self.size(report.allocated_size)),
                                (tr("file_tools.logical"), self.size(report.logical_size)),
                            ] {
                                stat_pill(ui, &title, &value);
                            }
                        });
                    }
                });
        });
        ui.add_space(2.0);
        let Some(report) = &state.disk else {
            self.pending_filter = None;
            theme::page_content_frame().show(ui, |ui| {
                theme::callout(ui, Tone::Info, tr("file_tools.scan_hint"));
            });
            return;
        };
        let page = self.page.clone();
        match page.as_str() {
            "disk_analysis" => {
                for event in theme::page_content_frame()
                    .show(ui, |ui| self.tree.draw(ui))
                    .inner
                {
                    match event {
                        TreemapEvent::Filter(filter) => {
                            self.filter = filter;
                            self.pending_filter = Some(PendingDiskFilter {
                                target: report.target.clone(),
                                filter: self.filter.clone(),
                                due_at: ui.input(|input| input.time)
                                    + DISK_FILTER_DEBOUNCE.as_secs_f64(),
                            });
                        }
                        TreemapEvent::FileAction(action) => self.dispatch(action, events),
                        _ => {}
                    }
                }
            }
            "disk_top_files" => {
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
                egui::ScrollArea::vertical()
                    .id_salt("disk_top_files")
                    .auto_shrink([false, false])
                    .show_rows(ui, DISK_ROW_HEIGHT, report.top_files.len(), |ui, rows| {
                        theme::page_content_frame().show(ui, |ui| {
                            for index in rows {
                                let entry = &report.top_files[index];
                                let response = disk_file_row(
                                    ui,
                                    entry,
                                    index + 1,
                                    report.logical_size,
                                    &self.config.display_unit,
                                    self.selected_file.as_deref() == Some(&entry.path),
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
                                    path_menu(ui, &entry.path, events, &mut self.confirmation)
                                });
                            }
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
                let total = if self.config.show_allocated_size {
                    report.allocated_size
                } else {
                    report.logical_size
                };
                egui::ScrollArea::vertical()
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
                                        for entry in &report.extensions {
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
        self.flush_pending_filter(ui, Some(report), self.page != "disk_analysis", events);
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

const DISK_ROW_HEIGHT: f32 = 78.0;

fn disk_file_row(
    ui: &mut egui::Ui,
    entry: &DiskEntry,
    rank: usize,
    total: u64,
    unit: &str,
    selected: bool,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), DISK_ROW_HEIGHT),
        egui::Sense::click(),
    );
    if !ui.is_rect_visible(rect) {
        return response;
    }
    ui.painter().rect(
        rect,
        8,
        if selected {
            theme::ACCENT_SOFT
        } else if response.hovered() {
            theme::NAV_HOVER
        } else {
            theme::CARD
        },
        theme::stroke(
            1.0,
            if selected {
                theme::CONTROL_HOVER_BORDER
            } else {
                theme::CARD_BORDER
            },
        ),
        egui::StrokeKind::Inside,
    );
    let logical = crate::treemap::display_bytes(entry.logical_size, unit);
    let allocated = crate::treemap::display_bytes(entry.allocated_size, unit);
    let content = rect.shrink2(egui::vec2(12.0, 8.0));
    // Reserve the size column before allocating any space to untrusted-length paths.
    let sizes = egui::Rect::from_min_max(
        egui::pos2((content.right() - 200.0).max(content.left()), content.top()),
        content.max,
    );
    let mut right = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(sizes)
            .layout(egui::Layout::top_down(egui::Align::RIGHT)),
    );
    right.set_clip_rect(sizes.intersect(ui.clip_rect()));
    right.spacing_mut().item_spacing.y = 2.0;
    right.add(
        egui::Label::new(theme::strong(ui, &logical, 17.0).color(theme::ACCENT_LIGHT)).truncate(),
    );
    right.add(egui::Label::new(theme::muted(format!("分配: {allocated}"))).truncate());
    theme::pill(
        &mut right,
        format!(
            "{:.1}%",
            entry.logical_size as f64 * 100.0 / total.max(1) as f64
        ),
        theme::ACCENT_LIGHT,
        theme::ACCENT_SOFT,
    );
    let text = egui::Rect::from_min_max(
        content.min,
        egui::pos2((sizes.left() - 12.0).max(content.left()), content.bottom()),
    );
    if text.width() > 0.0 {
        let mut left = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(text)
                .layout(egui::Layout::top_down(egui::Align::LEFT)),
        );
        left.set_clip_rect(text.intersect(ui.clip_rect()));
        left.spacing_mut().item_spacing.y = 6.0;
        left.add(
            egui::Label::new(theme::strong(ui, format!("#{rank}  {}", entry.name), 14.0))
                .truncate(),
        );
        let folder = std::path::Path::new(&entry.path)
            .parent()
            .unwrap_or_else(|| std::path::Path::new(&entry.path))
            .to_string_lossy();
        left.add(egui::Label::new(theme::muted(folder)).truncate());
    }
    response.on_hover_text(format!(
        "{}\n{}: {logical}\n{}: {allocated}",
        entry.path,
        tr("file_tools.logical"),
        tr("file_tools.allocated"),
    ))
}

fn stat_pill(ui: &mut egui::Ui, title: &str, value: &str) {
    egui::Frame::new()
        .fill(theme::NAV_BG)
        .stroke(theme::stroke(1.0, theme::CARD_BORDER))
        .corner_radius(14)
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                ui.label(theme::faint(title));
                ui.label(theme::strong(ui, value, 12.5));
            });
        });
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
            for label in ["4.0 GiB", "分配: 4.0 GiB", "50.0%"] {
                let (clip, text) = output
                    .shapes
                    .iter()
                    .find_map(|shape| {
                        let egui::Shape::Text(text) = &shape.shape else {
                            return None;
                        };
                        (text.galley.text() == label).then_some((shape.clip_rect, text))
                    })
                    .expect("size and share labels must remain visible");
                let bounds = text.galley.rect.translate(text.pos.to_vec2());
                assert!(
                    row_rect.contains_rect(bounds),
                    "{width}: {label}: {bounds:?}"
                );
                assert!(clip.contains_rect(bounds), "{width}: {label} was clipped");
            }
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
}
