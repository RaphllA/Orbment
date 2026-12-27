use crate::{D2dContext, main_host::CanvasPainter, theme};
use orbment_analyzer::treemap::{
    self, DiskLayout, DiskLayoutOptions, DiskOverflow, DiskPrimitiveMeta, LayoutOptions, Node,
    Primitive, PrimitiveKind, Rect,
};
use orbment_core::i18n::tr;
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::{Arc, mpsc},
    thread,
};
use windows::Win32::Graphics::{
    Direct2D::{Common::*, *},
    DirectWrite::*,
};
use windows_numerics::Vector2;

const CANVAS_BG: egui::Color32 = theme::NAV_BG;
const CONTAINER_BG: egui::Color32 = theme::BG;
const CONTAINER_TITLE: egui::Color32 = theme::CARD_HOVER;
/// Matches `LayoutOptions::default().title_height`.
const TITLE_HEIGHT: f32 = 22.0;
const DISK_TITLE_HEIGHT: f32 = 27.0;
/// Blocks smaller than this (px²) fold into the aggregate "other" block instead of rendering
/// as unreadable slivers.
const MIN_BLOCK_AREA: f32 = 480.0;
/// Low-saturation dashboard hues: blue, cyan, emerald, amber, violet, rose, indigo, teal.
const PALETTE: [[f32; 3]; 8] = [
    [0.231, 0.435, 0.714],
    [0.165, 0.549, 0.620],
    [0.184, 0.620, 0.455],
    [0.718, 0.525, 0.184],
    [0.486, 0.361, 0.769],
    [0.722, 0.361, 0.478],
    [0.310, 0.373, 0.780],
    [0.204, 0.561, 0.518],
];
const AGGREGATE: [f32; 3] = [0.650, 0.630, 0.580];

fn rgba(color: egui::Color32) -> [f32; 4] {
    [
        color.r() as f32 / 255.0,
        color.g() as f32 / 255.0,
        color.b() as f32 / 255.0,
        color.a() as f32 / 255.0,
    ]
}

fn stable_hash(value: &str) -> u64 {
    value.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn memory_category_hue(value: &str) -> Option<usize> {
    let value = value.to_ascii_lowercase();
    match value.as_str() {
        "cache" => return Some(1),
        "pools" => return Some(2),
        _ => {}
    }
    [
        (["processes", "进程"], 0),
        (["standby", "缓存"], 1),
        (["kernel", "内核"], 2),
        (["modified", "修改"], 3),
        (["free", "可用"], 7),
    ]
    .into_iter()
    .find_map(|(names, hue)| {
        names
            .iter()
            .any(|name| value.contains(*name))
            .then_some(hue)
    })
}

/// Colors depend on source identity, never on which siblings survive layout aggregation.
fn assign_hues(primitives: &[Primitive]) -> Vec<Option<(usize, usize)>> {
    let mut hues: HashMap<&str, usize> = HashMap::new();
    primitives
        .iter()
        .map(|primitive| {
            if primitive.depth == 0 || primitive.kind == PrimitiveKind::Aggregate {
                return None;
            }
            let identity = primitive
                .id
                .as_deref()
                .filter(|id| !id.is_empty())
                .unwrap_or(&primitive.label);
            let hash = stable_hash(identity);
            let own_hue = (hash % PALETTE.len() as u64) as usize;
            let hue = match primitive.depth {
                1 => memory_category_hue(identity)
                    .or_else(|| memory_category_hue(&primitive.label))
                    .unwrap_or(own_hue),
                2 => own_hue,
                _ => primitive
                    .parent_id
                    .as_deref()
                    .and_then(|parent| hues.get(parent).copied())
                    .unwrap_or(own_hue),
            };
            if let Some(id) = &primitive.id {
                hues.insert(id, hue);
            }
            Some((hue, ((hash >> 32) % 4) as usize))
        })
        .collect()
}

unsafe fn draw_label(
    target: &ID2D1DeviceContext,
    text: &str,
    format: &IDWriteTextFormat,
    brush: &ID2D1SolidColorBrush,
    rect: D2D_RECT_F,
) {
    if rect.right - rect.left < 8.0 {
        return;
    }
    let text: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        target.DrawText(
            &text,
            format,
            &rect,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NavCrumb {
    id: String,
    label: String,
    index: usize,
}

impl PartialEq<&str> for NavCrumb {
    fn eq(&self, other: &&str) -> bool {
        self.id.as_str() == *other
    }
}

struct Request {
    generation: u64,
    root: Arc<Node>,
    subpath: Option<String>,
    bounds: Rect,
    depth: usize,
    filter: String,
    min_area: f32,
    disk_min_side: Option<f32>,
}

struct LayoutBatch {
    primitives: Vec<Primitive>,
    disk_meta: Vec<DiskPrimitiveMeta>,
    disk_overflows: Vec<Arc<DiskOverflow>>,
}

#[cfg(test)]
impl LayoutBatch {
    fn is_empty(&self) -> bool {
        self.primitives.is_empty()
    }
}

impl From<Vec<Primitive>> for LayoutBatch {
    fn from(primitives: Vec<Primitive>) -> Self {
        Self {
            primitives,
            disk_meta: Vec::new(),
            disk_overflows: Vec::new(),
        }
    }
}

impl From<DiskLayout> for LayoutBatch {
    fn from(layout: DiskLayout) -> Self {
        Self {
            primitives: layout.primitives,
            disk_meta: layout.meta,
            disk_overflows: layout.overflows.into_iter().map(Arc::new).collect(),
        }
    }
}
enum Job {
    Retire(Arc<Node>),
    Layout {
        request: Request,
        path: Vec<NavCrumb>,
    },
    Stop,
}
pub enum TreemapEvent {
    Drill(String),
    Register(String),
    Filter(String),
    FileAction(crate::FileToolsAction),
}
/// The same nested canvas accepts memory, virtual-memory, or future disk trees.
#[derive(Default)]
struct AppIcons {
    paths: HashMap<String, String>,
    // An entry without pixels is pending or the executable has no usable icon.
    pixels: HashMap<String, Option<Vec<u32>>>,
    device: std::rc::Weak<D2dContext>,
    bitmaps: HashMap<String, ID2D1Bitmap>,
}

impl AppIcons {
    fn draw(
        &mut self,
        graphics: &Rc<D2dContext>,
        target: &ID2D1RenderTarget,
        id: &str,
        bounds: D2D_RECT_F,
    ) -> Option<()> {
        let path = self.paths.get(id)?;
        let pixels = self.pixels.get(path)?.as_ref()?;
        if !self.device.ptr_eq(&Rc::downgrade(graphics)) {
            self.bitmaps.clear();
            self.device = Rc::downgrade(graphics);
        }
        let bitmap = if let Some(b) = self.bitmaps.get(path) {
            b
        } else {
            use crate::tray::APP_ICON_SIZE as SIDE;
            let props = D2D1_BITMAP_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.,
                dpiY: 96.,
            };
            let b = unsafe {
                target.CreateBitmap(
                    D2D_SIZE_U {
                        width: SIDE,
                        height: SIDE,
                    },
                    Some(pixels.as_ptr().cast()),
                    SIDE * 4,
                    &props,
                )
            }
            .ok()?;
            self.bitmaps.entry(path.clone()).or_insert(b)
        };
        unsafe {
            target.DrawBitmap(
                bitmap,
                Some(&bounds),
                1.,
                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                None,
            );
        }
        Some(())
    }
}

pub struct NestedTreemap {
    app_icons: Rc<RefCell<AppIcons>>,
    root: Option<Arc<Node>>,
    path: Vec<NavCrumb>,
    selected: Option<String>,
    depth: usize,
    filter: String,
    primitives: Arc<Vec<Primitive>>,
    disk_meta: Arc<Vec<DiskPrimitiveMeta>>,
    disk_overflows: Arc<Vec<Arc<DiskOverflow>>>,
    active_overflow: Option<Arc<DiskOverflow>>,
    context_overflow: Option<Arc<DiskOverflow>>,
    hovered_block: Option<usize>,
    hover_pos: Option<egui::Pos2>,
    bounds: egui::Rect,
    generation: u64,
    minimum_generation: u64,
    nav_version: u64,
    dirty: bool,
    sender: mpsc::Sender<Job>,
    receiver: mpsc::Receiver<(u64, LayoutBatch)>,
    error: Option<String>,
    disk_config: Option<orbment_core::config::DiskAnalyzerConfig>,
}
impl NestedTreemap {
    pub fn new(context: egui::Context) -> Self {
        let (sender, requests) = mpsc::channel();
        let (results, receiver) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("orbment-treemap-layout".into())
            .spawn(move || {
                while let Ok(job) = requests.recv() {
                    let mut latest = None;
                    for job in std::iter::once(job).chain(requests.try_iter()) {
                        match job {
                            Job::Retire(tree) => drop(tree),
                            Job::Layout { request, path } => latest = Some((request, path)),
                            Job::Stop => return,
                        }
                    }
                    let Some((request, path)) = latest else {
                        continue;
                    };
                    let output = layout_batch(&request, &path);
                    if results.send((request.generation, output)).is_err() {
                        break;
                    }
                    context.request_repaint();
                }
            });
        let error = worker.err().map(|error| error.to_string());
        Self {
            root: None,
            app_icons: Default::default(),
            path: Vec::new(),
            selected: None,
            depth: 3,
            filter: String::new(),
            primitives: Arc::new(Vec::new()),
            disk_meta: Arc::new(Vec::new()),
            disk_overflows: Arc::new(Vec::new()),
            active_overflow: None,
            context_overflow: None,
            hovered_block: None,
            hover_pos: None,
            bounds: egui::Rect::NOTHING,
            generation: 0,
            minimum_generation: 0,
            nav_version: 0,
            dirty: true,
            sender,
            receiver,
            error,
            disk_config: None,
        }
    }
    // Deallocating a disk report can take longer than a frame. Reuse the
    // layout worker on replacement and close, without keeping an idle cache.
    fn retire_disk_root(&mut self) {
        if self.disk_config.is_some()
            && let Some(previous) = self.root.take()
        {
            let _ = self.sender.send(Job::Retire(previous));
        }
    }

    pub fn set_root(&mut self, root: impl Into<Arc<Node>>) {
        self.retire_disk_root();
        let root = root.into();
        let apps = root.id == "applications";
        if apps != self.applications() {
            self.depth = if apps { 1 } else { 3 };
        }
        // A process-name filter must not hide all regions in a virtual-memory view.
        if self.disk_config.is_none() && self.root.as_ref().is_some_and(|old| old.id != root.id) {
            self.filter.clear();
        }
        self.root = Some(root);
        self.path.clear();
        self.selected = None;
        self.primitives = Arc::new(Vec::new());
        self.disk_meta = Arc::new(Vec::new());
        self.disk_overflows = Arc::new(Vec::new());
        self.active_overflow = None;
        self.context_overflow = None;
        self.hovered_block = None;
        self.hover_pos = None;
        self.minimum_generation = self.generation + 1;
        self.nav_version = self.nav_version.wrapping_add(1);
        self.dirty = true;
    }
    pub(crate) fn app_icon_paths(&mut self, paths: HashMap<String, String>) -> Vec<String> {
        let mut cache = self.app_icons.borrow_mut();
        let keep: std::collections::HashSet<_> = paths.values().collect();
        cache.bitmaps.retain(|key, _| keep.contains(key));
        cache.pixels.retain(|key, _| keep.contains(key));
        let mut missing = Vec::new();
        for path in paths.values() {
            if !cache.pixels.contains_key(path) {
                cache.pixels.insert(path.clone(), None);
                missing.push(path.clone());
            }
        }
        cache.paths = paths;
        missing
    }

    pub(crate) fn accept_app_icons(&mut self, icons: Vec<(String, Vec<u32>)>) {
        let mut cache = self.app_icons.borrow_mut();
        for (path, pixels) in icons {
            if let Some(slot) = cache.pixels.get_mut(&path)
                && pixels.len() == (crate::tray::APP_ICON_SIZE as usize).pow(2)
            {
                *slot = Some(pixels);
            }
        }
    }

    fn applications(&self) -> bool {
        self.root
            .as_ref()
            .is_some_and(|node| node.id == "applications")
    }

    pub fn configure_disk(&mut self, config: &orbment_core::config::DiskAnalyzerConfig) {
        if self
            .disk_config
            .as_ref()
            .is_none_or(|old| old.default_detail_depth != config.default_detail_depth)
        {
            self.depth = config.default_detail_depth as usize;
        }
        self.disk_config = Some(config.clone());
        self.dirty = true;
    }
    pub fn update_root(&mut self, root: impl Into<Arc<Node>>) {
        let root = root.into();
        let previous_len = self.path.len();
        let (resolved, current) = reconcile_path(&root, &self.path);
        let truncated = resolved.len() != previous_len;
        let keep_selected = !truncated
            && self
                .selected
                .as_ref()
                .is_some_and(|id| find(current, id).is_some());
        self.path = resolved;
        if truncated {
            self.invalidate_navigation();
        } else if !keep_selected {
            self.selected = None;
        }
        self.retire_disk_root();
        self.active_overflow = None;
        self.context_overflow = None;
        self.hovered_block = None;
        self.root = Some(root);
        self.nav_version = self.nav_version.wrapping_add(1);
        self.dirty = true;
    }
    pub fn refresh_if_empty(&mut self) {
        if self.primitives.is_empty() && self.root.is_some() {
            self.dirty = true;
        }
    }
    pub fn current_path(&self) -> Option<&str> {
        self.path
            .last()
            .map(|crumb| crumb.id.as_str())
            .or_else(|| self.root.as_ref().map(|root| root.id.as_str()))
    }
    pub(crate) fn root_node(&self) -> Option<&Arc<Node>> {
        self.root.as_ref()
    }
    pub(crate) fn current_node(&self) -> Option<&Node> {
        let root = self.root.as_deref()?;
        Some(walk_path(root, &self.path))
    }
    pub(crate) fn parent_node(&self) -> Option<&Node> {
        let root = self.root.as_deref()?;
        let parent_len = self.path.len().checked_sub(1)?;
        Some(walk_path(root, &self.path[..parent_len]))
    }
    pub(crate) fn nav_version(&self) -> u64 {
        self.nav_version
    }
    pub(crate) fn nav_depth(&self) -> usize {
        self.path.len()
    }
    pub(crate) fn nav_breadcrumbs(&self) -> Vec<(usize, &str)> {
        let Some(root) = self.root.as_deref() else {
            return Vec::new();
        };
        let root_label = if root.label.is_empty() {
            root.id.as_str()
        } else {
            root.label.as_str()
        };
        let mut crumbs = Vec::with_capacity(self.path.len() + 1);
        crumbs.push((0, root_label));
        for (index, segment) in self.path.iter().enumerate() {
            let label = if segment.label.is_empty() {
                segment.id.as_str()
            } else {
                segment.label.as_str()
            };
            crumbs.push((index + 1, label));
        }
        crumbs
    }
    pub(crate) fn depth(&self) -> usize {
        self.depth
    }
    pub(crate) fn set_depth(&mut self, depth: usize) {
        let clamped = depth.clamp(1, 8);
        if self.depth != clamped {
            self.depth = clamped;
            self.dirty = true;
        }
    }
    pub(crate) fn set_filter(&mut self, filter: String) {
        if self.filter != filter {
            self.filter = filter;
            if self.disk_config.is_none() {
                self.dirty = true;
            }
        }
    }
    pub(crate) fn selected_id(&self) -> Option<&str> {
        self.selected.as_deref()
    }
    pub(crate) fn set_selected(&mut self, id: Option<String>) {
        self.selected = id;
    }
    pub(crate) fn selected_summary(&self) -> Option<(&str, u64)> {
        let selected = self.selected.as_deref()?;
        self.primitives
            .iter()
            .find(|block| block.id.as_deref() == Some(selected))
            .map(|block| (block.label.as_str(), block.bytes))
    }
    pub(crate) fn navigate_up(&mut self) {
        if !self.path.is_empty() {
            self.navigate_back(self.path.len() - 1);
        }
    }
    pub(crate) fn navigate_to_depth(&mut self, length: usize) {
        if length < self.path.len() {
            self.navigate_back(length);
        }
    }
    pub(crate) fn navigate_into_child(&mut self, child_index: usize) -> bool {
        let Some(root) = &self.root else {
            return false;
        };
        let current = walk_path(root, &self.path);
        let Some(child) = current.children.get(child_index) else {
            return false;
        };
        if child.children.is_empty() {
            return false;
        }
        self.path.push(NavCrumb {
            id: child.id.clone(),
            label: child.label.clone(),
            index: child_index,
        });
        self.invalidate_navigation();
        true
    }
    pub(crate) fn navigate_to_sibling(&mut self, sibling_index: usize) -> bool {
        if self.path.is_empty() {
            return self.navigate_into_child(sibling_index);
        }
        let Some(root) = &self.root else {
            return false;
        };
        let parent_len = self.path.len() - 1;
        let parent = walk_path(root, &self.path[..parent_len]);
        let Some(sibling) = parent.children.get(sibling_index) else {
            return false;
        };
        if sibling.children.is_empty() || self.path.last().is_some_and(|last| last.id == sibling.id)
        {
            return false;
        }
        self.path[parent_len] = NavCrumb {
            id: sibling.id.clone(),
            label: sibling.label.clone(),
            index: sibling_index,
        };
        self.invalidate_navigation();
        true
    }
    fn navigate_from_primitives(&mut self, block_index: usize, target_id: &str) -> bool {
        let Some(root) = &self.root else {
            return false;
        };
        let current = walk_path(root, &self.path);
        if current.id == target_id {
            let has_children = !current.children.is_empty();
            if has_children {
                self.invalidate_navigation();
            }
            return true;
        }
        let Some(chain) =
            primitive_ancestor_chain(&self.primitives, block_index, &current.id, target_id)
        else {
            return false;
        };
        let mut node = current;
        let mut added = Vec::with_capacity(chain.len());
        for id in chain {
            let Some((index, child)) = node
                .children
                .iter()
                .enumerate()
                .find(|(_, child)| child.id == id)
            else {
                return false;
            };
            added.push(NavCrumb {
                id: child.id.clone(),
                label: child.label.clone(),
                index,
            });
            node = child;
        }
        let has_children = !node.children.is_empty();
        if has_children {
            self.path.extend(added);
            self.invalidate_navigation();
        }
        true
    }
    fn navigate_to(&mut self, id: &str) {
        let Some(root) = &self.root else {
            return;
        };
        let current = walk_path(root, &self.path);
        if let Some((relative, has_children)) = find_nav_path(current, id) {
            if has_children {
                self.path.extend(relative);
                self.invalidate_navigation();
            }
            return;
        }
        if !self.path.is_empty()
            && let Some((path, true)) = find_nav_path(root, id)
        {
            self.path = path;
            self.invalidate_navigation();
        }
    }
    fn navigate_from_indices(
        &mut self,
        parent_path: &[usize],
        child_index: usize,
    ) -> Option<String> {
        let root = self.root.as_ref()?;
        let mut current = walk_path(root, &self.path);
        let mut added = Vec::with_capacity(parent_path.len() + 1);
        for &index in parent_path {
            let child = current.children.get(index)?;
            added.push(NavCrumb {
                id: child.id.clone(),
                label: child.label.clone(),
                index,
            });
            current = child;
        }
        let target = current.children.get(child_index)?;
        if target.children.is_empty() {
            return None;
        }
        let id = target.id.clone();
        added.push(NavCrumb {
            id: id.clone(),
            label: target.label.clone(),
            index: child_index,
        });
        self.path.extend(added);
        self.invalidate_navigation();
        Some(id)
    }
    fn disk_overflow_at(&self, primitive_index: usize) -> Option<&Arc<DiskOverflow>> {
        let overflow_index = self.disk_meta.get(primitive_index)?.overflow_index?;
        self.disk_overflows.get(overflow_index)
    }
    fn navigate_back(&mut self, length: usize) {
        self.path.truncate(length);
        self.invalidate_navigation();
    }
    fn invalidate_navigation(&mut self) {
        self.selected = None;
        self.primitives = Arc::new(Vec::new());
        self.disk_meta = Arc::new(Vec::new());
        self.disk_overflows = Arc::new(Vec::new());
        self.active_overflow = None;
        self.context_overflow = None;
        self.hovered_block = None;
        self.hover_pos = None;
        self.minimum_generation = self.generation + 1;
        self.nav_version = self.nav_version.wrapping_add(1);
        self.dirty = true;
    }
    fn poll_layout_results(&mut self) {
        while let Ok((generation, batch)) = self.receiver.try_recv() {
            if generation >= self.minimum_generation
                && generation <= self.generation
                && (!batch.primitives.is_empty() || generation == self.generation)
            {
                self.primitives = Arc::new(batch.primitives);
                self.disk_meta = Arc::new(batch.disk_meta);
                self.disk_overflows = Arc::new(batch.disk_overflows);
                self.hovered_block = None;
                self.context_overflow = None;
            }
        }
    }
    pub(crate) fn draw_canvas_only(&mut self, ui: &mut egui::Ui) -> Vec<TreemapEvent> {
        let mut events = Vec::new();
        if let Some(error) = &self.error {
            theme::callout(ui, theme::Tone::Danger, error);
        }
        self.poll_layout_results();
        self.draw_canvas_region(ui, &mut events);
        events
    }
    pub fn draw(&mut self, ui: &mut egui::Ui) -> Vec<TreemapEvent> {
        let mut events = Vec::new();
        if let Some(error) = &self.error {
            theme::callout(ui, theme::Tone::Danger, error);
        }
        self.poll_layout_results();
        let disk = self.disk_config.is_some();
        let apps = self.applications();
        ui.horizontal_wrapped(|ui| {
            egui::Frame::new()
                .fill(theme::CONTROL)
                .stroke(theme::stroke(1.0, theme::CONTROL_BORDER))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(4, 2))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let step = |text: &str| {
                        egui::Button::new(egui::RichText::new(text).size(15.0).color(theme::TEXT))
                            .frame(false)
                            .min_size(egui::vec2(24.0, 24.0))
                    };
                    if ui.add_enabled(self.depth > 1, step("−")).clicked() {
                        self.depth -= 1;
                        self.dirty = true;
                    }
                    ui.label(theme::muted(format!(
                        "{} {}",
                        tr("analyzer.depth"),
                        self.depth
                    )));
                    if ui.add_enabled(self.depth < 8, step("+")).clicked() {
                        self.depth += 1;
                        self.dirty = true;
                    }
                });
            let hint = tr(if disk {
                "file_tools.filter"
            } else {
                "analyzer.filter"
            });
            if theme::search_field(ui, &mut self.filter, &hint, 240.0, 32.0).changed() {
                if disk {
                    events.push(TreemapEvent::Filter(self.filter.clone()));
                } else {
                    self.dirty = true;
                }
            }
            ui.add_space(4.0);
            ui.spacing_mut().item_spacing.x = 4.0;
            let crumb = |ui: &mut egui::Ui, text: &str, last: bool| {
                ui.add(
                    egui::Button::new(egui::RichText::new(text).size(12.5).color(if last {
                        theme::TEXT
                    } else {
                        theme::TEXT_MUTED
                    }))
                    .fill(if last {
                        theme::ACCENT_SOFT
                    } else {
                        theme::CARD
                    })
                    .stroke(theme::stroke(
                        1.0,
                        if last {
                            theme::ACCENT_SOFT
                        } else {
                            theme::CARD_BORDER
                        },
                    ))
                    .corner_radius(12)
                    .min_size(egui::vec2(0.0, 24.0)),
                )
            };
            if ui
                .add_enabled(!self.path.is_empty(), egui::Button::new("⬅ 返回上一级"))
                .clicked()
            {
                self.navigate_back(self.path.len().saturating_sub(1));
            }
            let mut target = None;
            if let Some(root) = &self.root {
                let label = if root.label.is_empty() {
                    &root.id
                } else {
                    &root.label
                };
                if crumb(ui, label, self.path.is_empty()).clicked() {
                    target = Some(0);
                }
                let count = self.path.len();
                for (index, segment) in self.path.iter().enumerate() {
                    ui.label(theme::faint("›"));
                    if crumb(ui, &segment.label, index + 1 == count).clicked() {
                        target = Some(index + 1);
                    }
                }
            }
            if let Some(length) = target {
                self.navigate_back(length);
            }
        });
        ui.horizontal(|ui| {
            let unit = self
                .disk_config
                .as_ref()
                .map_or("Dynamic", |config| config.display_unit.as_str());
            if disk {
                let hovered_idx = ui
                    .input(|i| i.pointer.hover_pos())
                    .filter(|pos| self.bounds.contains(*pos))
                    .and_then(|pos| hit_primitive(&self.primitives, pos).map(|(idx, _)| idx));
                if let Some(idx) = hovered_idx
                    && let Some(overflow) = self.disk_overflow_at(idx)
                {
                    theme::pill(ui, "⋯", theme::TEXT_MUTED, theme::CONTROL);
                    ui.label(theme::strong(
                        ui,
                        format!(
                            "{} · {} {} {}",
                            overflow.parent_label,
                            tr("file_tools.overflow_more"),
                            overflow.items.len(),
                            tr("file_tools.overflow_items")
                        ),
                        13.0,
                    ));
                    ui.label(theme::muted(display_bytes(overflow.bytes, unit)));
                    ui.label(theme::faint(tr("file_tools.overflow_click_hint")));
                } else {
                    let block = hovered_idx
                        .and_then(|idx| self.primitives.get(idx).map(|p| (Some(idx), p)))
                        .or_else(|| {
                            self.selected.as_ref().and_then(|selected| {
                                self.primitives
                                    .iter()
                                    .enumerate()
                                    .find(|(_, block)| block.id.as_ref() == Some(selected))
                                    .map(|(idx, p)| (Some(idx), p))
                            })
                        });
                    if let Some((idx, block)) = block {
                        let is_dir = idx
                            .and_then(|i| self.disk_meta.get(i))
                            .is_some_and(|meta| meta.is_directory)
                            || block.kind == PrimitiveKind::Container;
                        theme::pill(
                            ui,
                            if is_dir {
                                tr("file_tools.folder")
                            } else {
                                "●".into()
                            },
                            if is_dir {
                                theme::TEXT_MUTED
                            } else {
                                theme::ACCENT_LIGHT
                            },
                            if is_dir {
                                theme::CONTROL
                            } else {
                                theme::ACCENT_SOFT
                            },
                        );
                        ui.add(egui::Label::new(theme::strong(ui, &block.label, 13.0)).truncate());
                        ui.label(theme::muted(display_bytes(block.bytes, unit)));
                        if let Some(id) = &block.id
                            && !id.starts_with("orbment:free-space:")
                            && id != &block.label
                        {
                            ui.add(egui::Label::new(theme::faint(id.as_str())).truncate());
                        }
                    } else {
                        ui.label(theme::faint(tr("file_tools.tree_help")));
                    }
                }
            } else {
                let hovered = if apps {
                    ui.input(|i| i.pointer.hover_pos()).and_then(|pos| {
                        self.primitives.iter().rev().find(|block| {
                            block.depth > 0
                                && block.id.is_some()
                                && block.rect.contains(pos.x, pos.y)
                        })
                    })
                } else {
                    None
                };
                let selected = hovered.or_else(|| {
                    self.selected.as_ref().and_then(|selected| {
                        self.primitives
                            .iter()
                            .find(|block| block.id.as_ref() == Some(selected))
                    })
                });
                if let Some(block) = selected {
                    theme::pill(ui, "●", theme::ACCENT_LIGHT, theme::ACCENT_SOFT);
                    ui.label(theme::strong(ui, &block.label, 13.0));
                    ui.label(theme::muted(display_bytes(block.bytes, unit)));
                } else {
                    ui.label(theme::faint(tr(if apps {
                        "analyzer.apps_help"
                    } else {
                        "analyzer.tree_help"
                    })));
                }
            }
        });
        self.draw_canvas_region(ui, &mut events);
        events
    }
    fn draw_canvas_region(&mut self, ui: &mut egui::Ui, events: &mut Vec<TreemapEvent>) {
        let disk = self.disk_config.is_some();
        if disk && self.active_overflow.is_some() && ui.input(|i| i.key_pressed(egui::Key::Escape))
        {
            self.active_overflow = None;
        }
        if disk
            && let Some(overflow) = &self.active_overflow
            && self
                .root
                .as_deref()
                .and_then(|root| resolve_overflow_parent(root, &self.path, overflow))
                .is_none()
        {
            self.active_overflow = None;
        }
        let size = egui::vec2(
            ui.available_width().max(1.0),
            ui.available_height().max(180.0),
        );
        let active_overflow = disk.then(|| self.active_overflow.clone()).flatten();
        let (frame, response, drawer_rect) = if active_overflow.is_some() {
            let (full_rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            let (canvas_rect, drawer_rect) = if size.x >= 560.0 {
                let drawer_w = (size.x * 0.38)
                    .clamp(280.0, 420.0)
                    .min((size.x - 180.0).max(180.0));
                let canvas_right =
                    (full_rect.right() - drawer_w - 8.0).max(full_rect.left() + 80.0);
                (
                    egui::Rect::from_min_max(
                        full_rect.min,
                        egui::pos2(canvas_right, full_rect.bottom()),
                    ),
                    egui::Rect::from_min_max(
                        egui::pos2(canvas_right + 8.0, full_rect.top()),
                        full_rect.max,
                    ),
                )
            } else {
                let drawer_h = (size.y * 0.44)
                    .clamp(150.0, 280.0)
                    .min((size.y - 100.0).max(80.0));
                let canvas_bottom =
                    (full_rect.bottom() - drawer_h - 8.0).max(full_rect.top() + 80.0);
                (
                    egui::Rect::from_min_max(
                        full_rect.min,
                        egui::pos2(full_rect.right(), canvas_bottom),
                    ),
                    egui::Rect::from_min_max(
                        egui::pos2(full_rect.left(), canvas_bottom + 8.0),
                        full_rect.max,
                    ),
                )
            };
            let response = ui.interact(
                canvas_rect,
                ui.id().with("treemap_canvas"),
                egui::Sense::click(),
            );
            (canvas_rect, response, Some(drawer_rect))
        } else {
            let (frame, response) = ui.allocate_exact_size(size, egui::Sense::click());
            (frame, response, None)
        };
        ui.painter().rect(
            frame,
            8,
            CANVAS_BG,
            theme::stroke(1.0, theme::CARD_BORDER),
            egui::StrokeKind::Inside,
        );
        let bounds = frame.shrink(6.0);
        if bounds != self.bounds {
            self.bounds = bounds;
            self.dirty = true;
        }
        if self.dirty {
            if let Some(root) = &self.root {
                self.generation += 1;
                let request = Request {
                    generation: self.generation,
                    root: root.clone(),
                    subpath: self.path.last().map(|crumb| crumb.id.clone()),
                    bounds: Rect {
                        x: bounds.left(),
                        y: bounds.top(),
                        width: bounds.width(),
                        height: bounds.height(),
                    },
                    depth: self.depth,
                    filter: if self.disk_config.is_some() {
                        String::new()
                    } else {
                        self.filter.clone()
                    },
                    min_area: self.disk_config.as_ref().map_or(MIN_BLOCK_AREA, |config| {
                        (config.min_block_pixel_size as f32).powi(2)
                    }),
                    disk_min_side: self
                        .disk_config
                        .as_ref()
                        .map(|config| (config.min_block_pixel_size as f32).clamp(4.0, 48.0)),
                };
                if self
                    .sender
                    .send(Job::Layout {
                        request,
                        path: self.path.clone(),
                    })
                    .is_err()
                {
                    ui.colored_label(theme::DANGER, tr("analyzer.worker_stopped"));
                }
            }
            self.dirty = false;
        }
        if disk {
            let hover_pos = response
                .hover_pos()
                .filter(|pos| self.bounds.contains(*pos));
            let new_hovered =
                hover_pos.and_then(|pos| hit_primitive(&self.primitives, pos).map(|(idx, _)| idx));
            if new_hovered.is_some_and(|idx| self.disk_overflow_at(idx).is_some()) {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if new_hovered != self.hovered_block || hover_pos != self.hover_pos {
                self.hovered_block = new_hovered;
                self.hover_pos = hover_pos;
                ui.ctx().request_repaint();
            }
        }
        if let Some(pos) = response.interact_pointer_pos() {
            if let Some((block_index, block)) = hit_primitive(&self.primitives, pos) {
                if disk && let Some(overflow) = self.disk_overflow_at(block_index).cloned() {
                    self.selected = None;
                    if response.secondary_clicked() {
                        self.context_overflow = Some(overflow);
                    } else if response.clicked() || response.double_clicked() {
                        self.context_overflow = None;
                        self.active_overflow = Some(overflow);
                        ui.ctx().request_repaint();
                    }
                } else if let Some(id) = block.id.clone() {
                    self.context_overflow = None;
                    self.selected = Some(id.clone());
                    if response.double_clicked() {
                        if !self.navigate_from_primitives(block_index, &id) {
                            self.navigate_to(&id);
                        }
                        events.push(TreemapEvent::Drill(id));
                    }
                } else {
                    self.context_overflow = None;
                    self.selected = None;
                }
            } else {
                self.context_overflow = None;
                self.selected = None;
            }
        }
        response.context_menu(|ui| {
            if self.disk_config.is_some() {
                if let Some(overflow) = self.context_overflow.clone() {
                    if ui
                        .button(format!(
                            "{} ({} {})",
                            tr("file_tools.overflow_open_list"),
                            overflow.items.len(),
                            tr("file_tools.overflow_items")
                        ))
                        .clicked()
                    {
                        self.active_overflow = Some(overflow);
                        self.context_overflow = None;
                        ui.close_menu();
                    }
                } else if let Some(id) = self
                    .selected
                    .clone()
                    .filter(|id| !id.starts_with("orbment:free-space:"))
                {
                    for (key, action) in [
                        (
                            "explorer",
                            crate::FileToolsAction::Explorer { path: id.clone() },
                        ),
                        (
                            "terminal",
                            crate::FileToolsAction::Terminal { path: id.clone() },
                        ),
                        (
                            "recycle",
                            crate::FileToolsAction::Recycle { path: id.clone() },
                        ),
                        (
                            "query_locks",
                            crate::FileToolsAction::QueryLocks { path: id },
                        ),
                    ] {
                        if ui.button(tr(&format!("file_tools.{key}"))).clicked() {
                            events.push(TreemapEvent::FileAction(action));
                            ui.close_menu();
                        }
                    }
                }
            } else if ui.button(tr("analyzer.register_family")).clicked() {
                if let Some(id) = &self.selected {
                    events.push(TreemapEvent::Register(id.clone()));
                }
                ui.close_menu();
            }
            if ui
                .add_enabled(
                    !self.path.is_empty(),
                    egui::Button::new(tr("analyzer.zoom_out")),
                )
                .clicked()
            {
                self.navigate_back(self.path.len().saturating_sub(1));
                ui.close_menu();
            }
        });
        let drawer_outcome = if let (Some(overflow), Some(drawer_rect), Some(root), Some(config)) = (
            active_overflow,
            drawer_rect,
            self.root.as_deref(),
            self.disk_config.as_ref(),
        ) && let Some(parent) =
            resolve_overflow_parent(root, &self.path, &overflow)
        {
            Some(draw_overflow_drawer(
                ui,
                drawer_rect,
                parent,
                &overflow,
                config,
                events,
            ))
        } else {
            None
        };
        if let Some(outcome) = drawer_outcome {
            if outcome.close {
                self.active_overflow = None;
                ui.ctx().request_repaint();
            } else if let Some((parent_path, child_index)) = outcome.drill
                && let Some(id) = self.navigate_from_indices(&parent_path, child_index)
            {
                events.push(TreemapEvent::Drill(id));
            }
        }
        if self.dirty {
            ui.ctx().request_repaint();
        }
    }
    pub fn canvas(&self, graphics: Rc<D2dContext>) -> Option<(egui::Rect, CanvasPainter)> {
        if self.primitives.is_empty() || !self.bounds.is_positive() {
            return None;
        }
        if let Some(disk_config) = self.disk_config.clone() {
            let primitives = self.primitives.clone();
            let meta = self.disk_meta.clone();
            let overflows = self.disk_overflows.clone();
            let selected = self.selected.clone();
            let hovered_block = self.hovered_block;
            let hover_pos = self.hover_pos;
            let bounds = self.bounds;
            return Some((
                bounds,
                Box::new(move |target| {
                    paint_disk_canvas(
                        &graphics,
                        target,
                        &DiskPaintInput {
                            primitives: &primitives,
                            meta: &meta,
                            overflows: &overflows,
                            selected: selected.as_deref(),
                            hovered_block,
                            hover_pos,
                            bounds,
                            config: &disk_config,
                        },
                    )
                }),
            ));
        }
        let app_icons = self.applications().then(|| self.app_icons.clone());
        let primitives = self.primitives.clone();
        let selected = self.selected.clone();
        let disk_config = self.disk_config.clone();
        Some((
            self.bounds,
            Box::new(move |target| {
                let format = |size: f32, bold: bool| -> anyhow::Result<IDWriteTextFormat> {
                    let format =
                        graphics.text_format("Microsoft YaHei UI", size, u32::from(bold))?;
                    unsafe {
                        format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
                        format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
                        let sign = graphics
                            .write_factory()
                            .CreateEllipsisTrimmingSign(&format)?;
                        format.SetTrimming(
                            &DWRITE_TRIMMING {
                                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                                delimiter: 0,
                                delimiterCount: 0,
                            },
                            &sign,
                        )?;
                    }
                    Ok(format)
                };
                let title_font = format(9.0, true)?;
                let name_font = format(9.0, true)?;
                let size_font = format(8.25, false)?;
                let big_labels = if app_icons.is_some() {
                    Some((format(12., true)?, format(10., false)?))
                } else {
                    None
                };
                let unit = disk_config
                    .as_ref()
                    .map_or("Dynamic", |config| config.display_unit.as_str());
                let hues = assign_hues(&primitives);
                unsafe {
                    let solid = |color: [f32; 4]| {
                        target.CreateSolidColorBrush(
                            &D2D1_COLOR_F {
                                r: color[0],
                                g: color[1],
                                b: color[2],
                                a: color[3],
                            },
                            None,
                        )
                    };
                    let text = solid(rgba(theme::TEXT))?;
                    let muted = solid(rgba(theme::TEXT_MUTED))?;
                    let container_fill = solid(rgba(CONTAINER_BG))?;
                    let title_fill = solid(rgba(CONTAINER_TITLE))?;
                    let container_edge = solid(rgba(theme::CARD_BORDER))?;
                    let leaf_edge = solid(rgba(theme::CARD_BORDER))?;
                    let mut gradients = std::collections::HashMap::new();
                    for (primitive, hue) in primitives.iter().zip(&hues) {
                        let r = primitive.rect;
                        if r.width < 1.0 || r.height < 1.0 {
                            continue;
                        }
                        let rect = D2D_RECT_F {
                            left: r.x,
                            top: r.y,
                            right: r.x + r.width,
                            bottom: r.y + r.height,
                        };
                        let highlight = primitive.id.is_some() && primitive.id == selected;
                        if primitive.kind == PrimitiveKind::Container {
                            let rounded = D2D1_ROUNDED_RECT {
                                rect,
                                radiusX: 5.0,
                                radiusY: 5.0,
                            };
                            target.FillRoundedRectangle(&rounded, &container_fill);
                            let title = D2D_RECT_F {
                                bottom: (r.y + TITLE_HEIGHT).min(rect.bottom),
                                ..rect
                            };
                            target.FillRoundedRectangle(
                                &D2D1_ROUNDED_RECT {
                                    rect: title,
                                    radiusX: 5.0,
                                    radiusY: 5.0,
                                },
                                &title_fill,
                            );
                            // Accent bars and titles need room; slivers stay plain.
                            let roomy = r.width >= 64.0 && r.height >= 36.0;
                            if let Some(color) = hue
                                .filter(|_| roomy)
                                .map(|(index, _)| PALETTE[index % PALETTE.len()])
                            {
                                let accent = solid([color[0], color[1], color[2], 1.0])?;
                                target.FillRectangle(
                                    &D2D_RECT_F {
                                        left: r.x + 6.0,
                                        top: r.y + 7.0,
                                        right: r.x + 9.0,
                                        bottom: (r.y + TITLE_HEIGHT - 7.0).max(r.y + 8.0),
                                    },
                                    &accent,
                                );
                            }
                            target.DrawRoundedRectangle(
                                &rounded,
                                if highlight { &text } else { &container_edge },
                                if highlight { 2.0 } else { 1.0 },
                                None,
                            );
                            if roomy {
                                let size = display_bytes(primitive.bytes, unit);
                                let size_width =
                                    (size.chars().count() as f32 * 6.4 + 10.0).min(r.width * 0.45);
                                draw_label(
                                    target,
                                    &primitive.label,
                                    &title_font,
                                    &text,
                                    D2D_RECT_F {
                                        left: r.x + 14.0,
                                        top: r.y + 4.0,
                                        right: rect.right - size_width - 6.0,
                                        bottom: r.y + TITLE_HEIGHT,
                                    },
                                );
                                draw_label(
                                    target,
                                    &size,
                                    &size_font,
                                    &muted,
                                    D2D_RECT_F {
                                        left: rect.right - size_width,
                                        top: r.y + 5.0,
                                        right: rect.right - 6.0,
                                        bottom: r.y + TITLE_HEIGHT,
                                    },
                                );
                            }
                            continue;
                        }
                        let base = if primitive.kind == PrimitiveKind::Aggregate {
                            AGGREGATE
                        } else if let Some(config) = &disk_config {
                            let extension = primitive
                                .id
                                .as_deref()
                                .and_then(|path| std::path::Path::new(path).extension())
                                .and_then(|value| value.to_str())
                                .map(str::to_lowercase)
                                .unwrap_or_default();
                            let color = disk_color(&extension, &config.palette_colors);
                            color.map(|channel| channel as f32 / 255.0)
                        } else {
                            let (index, ordinal) = hue.unwrap_or((0, 0));
                            let color = PALETTE[index % PALETTE.len()];
                            let shade = [1.0, 0.9, 1.08, 0.82][ordinal % 4];
                            [color[0] * shade, color[1] * shade, color[2] * shade]
                        };
                        // Preserve category hue while keeping dark labels readable on paper tints.
                        let base = base.map(|channel| 0.70 + 0.30 * channel.min(1.0));
                        let key = base.map(|channel| (channel * 255.0) as u8);
                        let brush: &ID2D1LinearGradientBrush = match gradients.entry(key) {
                            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                let stop = |position: f32, scale: f32| D2D1_GRADIENT_STOP {
                                    position,
                                    color: D2D1_COLOR_F {
                                        r: (base[0] * scale).min(1.0),
                                        g: (base[1] * scale).min(1.0),
                                        b: (base[2] * scale).min(1.0),
                                        a: 1.0,
                                    },
                                };
                                let render_target: &ID2D1RenderTarget = target;
                                let stops = render_target.CreateGradientStopCollection(
                                    &[stop(0.0, 1.025), stop(1.0, 0.985)],
                                    D2D1_GAMMA_2_2,
                                    D2D1_EXTEND_MODE_CLAMP,
                                )?;
                                entry.insert(target.CreateLinearGradientBrush(
                                    &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                                        startPoint: Vector2 { X: 0.0, Y: 0.0 },
                                        endPoint: Vector2 { X: 0.0, Y: 1.0 },
                                    },
                                    None,
                                    &stops,
                                )?)
                            }
                        };
                        brush.SetStartPoint(Vector2 { X: r.x, Y: r.y });
                        brush.SetEndPoint(Vector2 {
                            X: r.x,
                            Y: r.y + r.height,
                        });
                        let inset = if r.width > 4.0 && r.height > 4.0 {
                            1.0
                        } else {
                            0.0
                        };
                        let rounded = D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: rect.left + inset,
                                top: rect.top + inset,
                                right: rect.right - inset,
                                bottom: rect.bottom - inset,
                            },
                            radiusX: 3.0,
                            radiusY: 3.0,
                        };
                        target.FillRoundedRectangle(&rounded, brush);
                        target.DrawRoundedRectangle(
                            &rounded,
                            if highlight { &text } else { &leaf_edge },
                            if highlight { 2.0 } else { 1.0 },
                            None,
                        );
                        let mut left = r.x + 7.;
                        let app = app_icons.is_some()
                            && primitive
                                .id
                                .as_deref()
                                .is_some_and(|id| id.starts_with("family:"));
                        let large = app && r.height >= 50. && r.width >= 130.;
                        if app && r.width >= 24.0 && r.height >= 24.0 {
                            let text_room = r.width >= 78.;
                            let side = if large {
                                28.
                            } else if text_room && r.height >= 46. && r.width >= 114. {
                                24.
                            } else {
                                16.
                            };
                            let x = if text_room {
                                r.x + 6.
                            } else {
                                r.x + (r.width - side) / 2.
                            };
                            let y = if text_room {
                                r.y + if side > 16. { 8. } else { 4. }
                            } else {
                                r.y + (r.height - side) / 2.
                            };
                            if let (Some(icons), Some(id)) = (&app_icons, &primitive.id)
                                && icons
                                    .borrow_mut()
                                    .draw(
                                        &graphics,
                                        target,
                                        id,
                                        D2D_RECT_F {
                                            left: x,
                                            top: y,
                                            right: x + side,
                                            bottom: y + side,
                                        },
                                    )
                                    .is_some()
                            {
                                if !text_room {
                                    continue;
                                }
                                left = x + side + 5.;
                            }
                        }
                        if app && r.width < 52. && r.width >= 22. && r.height >= 23. {
                            if let Some(character) = primitive.label.chars().next() {
                                draw_label(
                                    target,
                                    &character.to_string(),
                                    &name_font,
                                    &text,
                                    D2D_RECT_F {
                                        left: r.x + (r.width - 10.) / 2.,
                                        top: r.y + (r.height - 15.) / 2.,
                                        right: rect.right,
                                        bottom: rect.bottom,
                                    },
                                );
                            }
                            continue;
                        }
                        if r.width >= 52.0 && r.height >= 22.0 {
                            let (label_format, value_format, split) = match &big_labels {
                                Some((big, small)) if large => (big, small, r.y + 25.),
                                _ => (&name_font, &size_font, r.y + 20.),
                            };
                            draw_label(
                                target,
                                &primitive.label,
                                label_format,
                                &text,
                                D2D_RECT_F {
                                    left,
                                    top: r.y + 4.0,
                                    right: rect.right - 5.0,
                                    bottom: split.min(rect.bottom),
                                },
                            );
                            if r.height >= 38.0 {
                                draw_label(
                                    target,
                                    &display_bytes(primitive.bytes, unit),
                                    value_format,
                                    &muted,
                                    D2D_RECT_F {
                                        left,
                                        top: split,
                                        right: rect.right - 5.0,
                                        bottom: (split + 18.0).min(rect.bottom),
                                    },
                                );
                            }
                        }
                    }
                }
                Ok(())
            }),
        ))
    }
}
impl Drop for NestedTreemap {
    fn drop(&mut self) {
        self.retire_disk_root();
        let _ = self.sender.send(Job::Stop);
    }
}
fn layout_batch(request: &Request, path: &[NavCrumb]) -> LayoutBatch {
    if let Some(min_side) = request.disk_min_side {
        let root = if path.is_empty() {
            request
                .subpath
                .as_deref()
                .and_then(|id| find(&request.root, id))
                .unwrap_or(&request.root)
        } else {
            walk_path(&request.root, path)
        };
        LayoutBatch::from(treemap::layout_disk(
            root,
            request.bounds,
            DiskLayoutOptions {
                max_depth: request.depth,
                title_height: DISK_TITLE_HEIGHT,
                min_side,
                min_area: request.min_area,
                ..Default::default()
            },
        ))
    } else if path.is_empty() {
        LayoutBatch::from(layout_request(request))
    } else {
        LayoutBatch::from(layout_request_at(request, path))
    }
}

fn hit_primitive(primitives: &[Primitive], pos: egui::Pos2) -> Option<(usize, &Primitive)> {
    primitives
        .iter()
        .enumerate()
        .rev()
        .find(|(_, block)| block.rect.contains(pos.x, pos.y))
}

fn resolve_overflow_parent<'a>(
    root: &'a Node,
    nav_path: &[NavCrumb],
    overflow: &DiskOverflow,
) -> Option<&'a Node> {
    let mut current = walk_path(root, nav_path);
    for &index in &overflow.parent_path {
        current = current.children.get(index)?;
    }
    (current.id == overflow.parent_id).then_some(current)
}

const OVERFLOW_ROW_HEIGHT: f32 = 46.0;

struct OverflowDrawerOutcome {
    close: bool,
    drill: Option<(Vec<usize>, usize)>,
}

fn draw_overflow_drawer(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    parent: &Node,
    overflow: &DiskOverflow,
    config: &orbment_core::config::DiskAnalyzerConfig,
    events: &mut Vec<TreemapEvent>,
) -> OverflowDrawerOutcome {
    let mut outcome = OverflowDrawerOutcome {
        close: false,
        drill: None,
    };
    let mut drawer_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::LEFT)),
    );
    drawer_ui.set_clip_rect(rect.intersect(ui.clip_rect()));
    egui::Frame::new()
        .fill(theme::CARD)
        .stroke(theme::stroke(1.0, theme::CARD_BORDER))
        .corner_radius(8)
        .inner_margin(egui::Margin::same(10))
        .show(&mut drawer_ui, |ui| {
            ui.set_min_size(ui.available_size());
            let unit = config.display_unit.as_str();
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(theme::strong(
                        ui,
                        format!(
                            "{} · {} {} {}",
                            overflow.parent_label,
                            tr("file_tools.overflow_more"),
                            overflow.items.len(),
                            tr("file_tools.overflow_items")
                        ),
                        13.0,
                    ))
                    .truncate(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("✕").size(13.0).color(theme::TEXT_MUTED),
                            )
                            .frame(false)
                            .min_size(egui::vec2(22.0, 22.0)),
                        )
                        .clicked()
                    {
                        outcome.close = true;
                    }
                });
            });
            ui.horizontal(|ui| {
                theme::pill(
                    ui,
                    display_bytes(overflow.bytes, unit),
                    theme::ACCENT_LIGHT,
                    theme::ACCENT_SOFT,
                );
                ui.add(egui::Label::new(theme::faint(overflow.parent_id.as_str())).truncate())
                    .on_hover_text(&overflow.parent_id);
            });
            ui.add_space(4.0);
            ui.separator();
            egui::ScrollArea::vertical()
                .id_salt(("disk_overflow_list", &overflow.parent_id))
                .auto_shrink([false, false])
                .show_rows(ui, OVERFLOW_ROW_HEIGHT, overflow.items.len(), |ui, rows| {
                    for row in rows {
                        let Some(child_index) = overflow.items.get(row) else {
                            continue;
                        };
                        let Some(child) = parent.children.get(child_index) else {
                            continue;
                        };
                        let is_dir = !child.children.is_empty();
                        let size_text = display_bytes(child.bytes, unit);
                        let (row_rect, _) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), OVERFLOW_ROW_HEIGHT),
                            egui::Sense::hover(),
                        );
                        if !ui.is_rect_visible(row_rect) {
                            continue;
                        }
                        let (body_rect, enter_rect) = if is_dir && row_rect.width() >= 140.0 {
                            let btn_w = 48.0;
                            let btn_h = 24.0;
                            let btn_y = row_rect.center().y - btn_h * 0.5;
                            (
                                egui::Rect::from_min_max(
                                    row_rect.min,
                                    egui::pos2(row_rect.right() - btn_w - 4.0, row_rect.bottom()),
                                ),
                                Some(egui::Rect::from_min_size(
                                    egui::pos2(row_rect.right() - btn_w, btn_y),
                                    egui::vec2(btn_w - 2.0, btn_h),
                                )),
                            )
                        } else {
                            (row_rect, None)
                        };
                        let row_resp = ui.interact(
                            body_rect,
                            ui.id().with(("ov_row", child_index)),
                            egui::Sense::click(),
                        );
                        if row_resp.hovered() {
                            ui.painter().rect_filled(row_rect, 4, theme::NAV_HOVER);
                        }
                        ui.painter().line_segment(
                            [
                                egui::pos2(row_rect.left() + 4.0, row_rect.bottom()),
                                egui::pos2(row_rect.right() - 4.0, row_rect.bottom()),
                            ],
                            theme::stroke(0.8, theme::CARD_BORDER),
                        );
                        let inner = body_rect.shrink2(egui::vec2(6.0, 4.0));
                        let mut body_ui = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(inner)
                                .layout(egui::Layout::top_down(egui::Align::LEFT)),
                        );
                        body_ui.set_clip_rect(inner.intersect(ui.clip_rect()));
                        body_ui.spacing_mut().item_spacing.y = 2.0;
                        body_ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if is_dir {
                                let (icon_rect, _) = ui.allocate_exact_size(
                                    egui::vec2(12.0, 10.0),
                                    egui::Sense::hover(),
                                );
                                let tab =
                                    egui::Rect::from_min_size(icon_rect.min, egui::vec2(5.2, 3.2));
                                let body = egui::Rect::from_min_size(
                                    egui::pos2(icon_rect.left(), icon_rect.top() + 2.2),
                                    egui::vec2(12.0, 7.6),
                                );
                                let stroke =
                                    theme::stroke(1.1, egui::Color32::from_rgb(140, 116, 80));
                                let fill = egui::Color32::from_rgb(248, 241, 228);
                                ui.painter()
                                    .rect(tab, 1, fill, stroke, egui::StrokeKind::Inside);
                                ui.painter()
                                    .rect(body, 1, fill, stroke, egui::StrokeKind::Inside);
                            } else {
                                let ext = std::path::Path::new(&child.label)
                                    .extension()
                                    .and_then(|value| value.to_str())
                                    .map(str::to_lowercase)
                                    .unwrap_or_default();
                                let color = disk_color(&ext, &config.palette_colors);
                                let (dot, _) = ui.allocate_exact_size(
                                    egui::vec2(9.0, 9.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().rect_filled(
                                    dot,
                                    3,
                                    egui::Color32::from_rgb(color[0], color[1], color[2]),
                                );
                            }
                            let size_w = (size_text.chars().count() as f32 * 6.5 + 10.0)
                                .min(ui.available_width() * 0.42);
                            let name_w = (ui.available_width() - size_w - 6.0).max(24.0);
                            ui.add_sized(
                                [name_w, 16.0],
                                egui::Label::new(theme::strong(ui, &child.label, 12.5)).truncate(),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(theme::muted(size_text.as_str()))
                                            .truncate(),
                                    );
                                },
                            );
                        });
                        body_ui.add(egui::Label::new(theme::faint(child.id.as_str())).truncate());
                        if let Some(btn_rect) = enter_rect {
                            let mut btn_ui =
                                ui.new_child(egui::UiBuilder::new().max_rect(btn_rect).layout(
                                    egui::Layout::centered_and_justified(
                                        egui::Direction::LeftToRight,
                                    ),
                                ));
                            btn_ui.set_clip_rect(btn_rect.intersect(ui.clip_rect()));
                            if btn_ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new(tr("file_tools.overflow_enter_folder"))
                                            .size(11.5)
                                            .color(theme::TEXT),
                                    )
                                    .fill(theme::CONTROL)
                                    .stroke(theme::stroke(1.0, theme::CONTROL_BORDER))
                                    .corner_radius(5)
                                    .min_size(egui::vec2(42.0, 22.0)),
                                )
                                .clicked()
                            {
                                outcome.drill = Some((overflow.parent_path.clone(), child_index));
                            }
                        }
                        if is_dir && row_resp.double_clicked() {
                            outcome.drill = Some((overflow.parent_path.clone(), child_index));
                        }
                        let row_resp = row_resp
                            .on_hover_text(format!("{}\n{}\n{}", child.label, child.id, size_text));
                        if !child.id.starts_with("orbment:free-space:") {
                            row_resp.context_menu(|ui| {
                                if is_dir
                                    && ui.button(tr("file_tools.overflow_enter_folder")).clicked()
                                {
                                    outcome.drill =
                                        Some((overflow.parent_path.clone(), child_index));
                                    ui.close_menu();
                                }
                                let id = child.id.clone();
                                for (key, action) in [
                                    (
                                        "explorer",
                                        crate::FileToolsAction::Explorer { path: id.clone() },
                                    ),
                                    (
                                        "terminal",
                                        crate::FileToolsAction::Terminal { path: id.clone() },
                                    ),
                                    (
                                        "recycle",
                                        crate::FileToolsAction::Recycle { path: id.clone() },
                                    ),
                                    (
                                        "query_locks",
                                        crate::FileToolsAction::QueryLocks { path: id },
                                    ),
                                ] {
                                    if ui.button(tr(&format!("file_tools.{key}"))).clicked() {
                                        events.push(TreemapEvent::FileAction(action));
                                        ui.close_menu();
                                    }
                                }
                            });
                        }
                    }
                });
        });
    outcome
}

struct DiskPaintInput<'a> {
    primitives: &'a [Primitive],
    meta: &'a [DiskPrimitiveMeta],
    overflows: &'a [Arc<DiskOverflow>],
    selected: Option<&'a str>,
    hovered_block: Option<usize>,
    hover_pos: Option<egui::Pos2>,
    bounds: egui::Rect,
    config: &'a orbment_core::config::DiskAnalyzerConfig,
}

struct DiskFonts {
    title: IDWriteTextFormat,
    main_title: IDWriteTextFormat,
    name: IDWriteTextFormat,
    compact: IDWriteTextFormat,
    size: IDWriteTextFormat,
    size_right: IDWriteTextFormat,
    micro: IDWriteTextFormat,
    strip: IDWriteTextFormat,
    strip_center: IDWriteTextFormat,
}

struct DiskBrushes {
    text: ID2D1SolidColorBrush,
    muted: ID2D1SolidColorBrush,
    folder_body: [ID2D1SolidColorBrush; 3],
    folder_title: [ID2D1SolidColorBrush; 5],
    light_title: ID2D1SolidColorBrush,
    folder_leaf: ID2D1SolidColorBrush,
    folder_border: ID2D1SolidColorBrush,
    folder_icon_fill: ID2D1SolidColorBrush,
    folder_icon_stroke: ID2D1SolidColorBrush,
    file_edge: ID2D1SolidColorBrush,
    hover_edge: ID2D1SolidColorBrush,
    strip_fill: ID2D1SolidColorBrush,
    strip_hover: ID2D1SolidColorBrush,
    strip_border: ID2D1SolidColorBrush,
    free_space: ID2D1SolidColorBrush,
    tooltip_bg: ID2D1SolidColorBrush,
    tooltip_border: ID2D1SolidColorBrush,
    tooltip_shadow: ID2D1SolidColorBrush,
}

fn paint_disk_canvas(
    graphics: &D2dContext,
    target: &ID2D1DeviceContext,
    input: &DiskPaintInput<'_>,
) -> anyhow::Result<()> {
    let make_format = |size: f32,
                       bold: bool,
                       align: DWRITE_TEXT_ALIGNMENT,
                       valign: DWRITE_PARAGRAPH_ALIGNMENT,
                       ellipsis: bool|
     -> anyhow::Result<IDWriteTextFormat> {
        let format = graphics.text_format("Microsoft YaHei UI", size, u32::from(bold))?;
        unsafe {
            format.SetTextAlignment(align)?;
            format.SetParagraphAlignment(valign)?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            if ellipsis {
                let sign = graphics
                    .write_factory()
                    .CreateEllipsisTrimmingSign(&format)?;
                format.SetTrimming(
                    &DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        delimiter: 0,
                        delimiterCount: 0,
                    },
                    &sign,
                )?;
            }
        }
        Ok(format)
    };
    let fonts = DiskFonts {
        main_title: make_format(
            11.0,
            true,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            true,
        )?,
        title: make_format(
            10.0,
            true,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            true,
        )?,
        name: make_format(
            9.0,
            true,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
            true,
        )?,
        compact: make_format(
            8.0,
            true,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            true,
        )?,
        size: make_format(
            8.0,
            false,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
            true,
        )?,
        size_right: make_format(
            8.0,
            false,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            true,
        )?,
        micro: make_format(
            7.0,
            true,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?,
        strip: make_format(
            8.0,
            true,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            true,
        )?,
        strip_center: make_format(
            7.5,
            true,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?,
    };
    let unit = input.config.display_unit.as_str();
    let warm_paper: [f32; 3] = [0.985, 0.978, 0.962];

    unsafe {
        let solid = |color: [f32; 4]| {
            target.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: color[0],
                    g: color[1],
                    b: color[2],
                    a: color[3],
                },
                None,
            )
        };
        let brushes = DiskBrushes {
            text: solid(rgba(theme::TEXT))?,
            muted: solid(rgba(theme::TEXT_MUTED))?,
            folder_body: [
                solid([0.949, 0.966, 0.950, 1.0])?,
                solid([0.971, 0.980, 0.965, 1.0])?,
                solid([0.987, 0.986, 0.970, 1.0])?,
            ],
            // One green hue, with depth encoded by lightness, never by file extension.
            folder_title: [
                solid([0.133, 0.357, 0.314, 1.0])?,
                solid([0.698, 0.836, 0.787, 1.0])?,
                solid([0.836, 0.909, 0.869, 1.0])?,
                solid([0.898, 0.938, 0.900, 1.0])?,
                solid([0.943, 0.964, 0.934, 1.0])?,
            ],
            light_title: solid([0.996, 1., 0.98, 1.])?,
            folder_leaf: solid([0.893, 0.940, 0.907, 1.0])?,
            folder_border: solid([0.591, 0.718, 0.671, 1.0])?,
            folder_icon_fill: solid([0.859, 0.938, 0.888, 1.0])?,
            folder_icon_stroke: solid([0.155, 0.377, 0.315, 1.0])?,
            file_edge: solid([0.819, 0.847, 0.828, 1.0])?,
            hover_edge: solid([0.102, 0.420, 0.354, 1.0])?,
            strip_fill: solid([0.913, 0.941, 0.909, 1.0])?,
            strip_hover: solid([0.835, 0.903, 0.863, 1.0])?,
            strip_border: solid([0.632, 0.736, 0.678, 1.0])?,
            free_space: solid([0.915, 0.910, 0.898, 1.0])?,
            tooltip_bg: solid([0.992, 0.988, 0.978, 0.97])?,
            tooltip_border: solid([0.740, 0.715, 0.675, 1.0])?,
            tooltip_shadow: solid([0.180, 0.140, 0.100, 0.12])?,
        };
        let mut gradients: HashMap<[u8; 3], ID2D1LinearGradientBrush> = HashMap::new();

        for (index, primitive) in input.primitives.iter().enumerate() {
            let r = primitive.rect;
            if r.width < 1.0 || r.height < 1.0 {
                continue;
            }
            let rect = D2D_RECT_F {
                left: r.x,
                top: r.y,
                right: r.x + r.width,
                bottom: r.y + r.height,
            };
            let meta = input.meta.get(index).copied().unwrap_or_default();
            let highlight = primitive.id.is_some() && primitive.id.as_deref() == input.selected;
            let hovered = input.hovered_block == Some(index);

            if primitive.kind == PrimitiveKind::Container {
                let body_brush = &brushes.folder_body[primitive.depth.min(2)];
                let rounded = D2D1_ROUNDED_RECT {
                    rect,
                    radiusX: 4.5,
                    radiusY: 4.5,
                };
                target.FillRoundedRectangle(&rounded, body_brush);
                let title_bottom = (r.y + DISK_TITLE_HEIGHT).min(rect.bottom);
                let title_rect = D2D_RECT_F {
                    bottom: title_bottom,
                    ..rect
                };
                target.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: title_rect,
                        radiusX: 4.5,
                        radiusY: 4.5,
                    },
                    &brushes.folder_title[primitive.depth.min(4)],
                );
                if title_bottom - r.y > 6.0 {
                    target.FillRectangle(
                        &D2D_RECT_F {
                            left: rect.left,
                            top: title_bottom - 5.0,
                            right: rect.right,
                            bottom: title_bottom,
                        },
                        &brushes.folder_title[primitive.depth.min(4)],
                    );
                }
                if title_bottom < rect.bottom {
                    target.DrawLine(
                        Vector2 {
                            X: rect.left + 1.0,
                            Y: title_bottom,
                        },
                        Vector2 {
                            X: rect.right - 1.0,
                            Y: title_bottom,
                        },
                        &brushes.folder_border,
                        1.0,
                        None,
                    );
                }
                target.DrawRoundedRectangle(
                    &rounded,
                    if highlight {
                        &brushes.text
                    } else if hovered {
                        &brushes.hover_edge
                    } else {
                        &brushes.folder_border
                    },
                    if highlight {
                        2.0
                    } else if hovered {
                        1.5
                    } else {
                        1.15
                    },
                    None,
                );
                if r.width >= 52.0 && title_bottom - r.y >= 16.0 {
                    draw_folder_outline_icon(
                        target,
                        r.x + 6.0,
                        r.y + (title_bottom - r.y - 9.8) * 0.5,
                        if primitive.depth == 0 {
                            &brushes.folder_title[0]
                        } else {
                            &brushes.folder_icon_fill
                        },
                        if primitive.depth == 0 {
                            &brushes.light_title
                        } else {
                            &brushes.folder_icon_stroke
                        },
                    );
                    let size_text = display_bytes(primitive.bytes, unit);
                    let size_w = if r.width >= 115.0 {
                        (size_text.chars().count() as f32 * 5.8 + 10.0).min(r.width * 0.40)
                    } else {
                        0.0
                    };
                    let label_left = r.x + 22.0;
                    let label_right = rect.right - size_w - 6.0;
                    if label_right - label_left >= 12.0 {
                        let title_text = compact_disk_label(
                            &primitive.label,
                            units_for_width(label_right - label_left, 6.2),
                            true,
                        );
                        draw_label(
                            target,
                            &title_text,
                            if primitive.depth <= 1 {
                                &fonts.main_title
                            } else {
                                &fonts.title
                            },
                            if primitive.depth == 0 {
                                &brushes.light_title
                            } else {
                                &brushes.text
                            },
                            D2D_RECT_F {
                                left: label_left,
                                top: r.y + 1.0,
                                right: label_right,
                                bottom: title_bottom - 1.0,
                            },
                        );
                    }
                    if size_w > 0.0 {
                        draw_label(
                            target,
                            &size_text,
                            &fonts.size_right,
                            if primitive.depth == 0 {
                                &brushes.light_title
                            } else {
                                &brushes.muted
                            },
                            D2D_RECT_F {
                                left: rect.right - size_w - 4.0,
                                top: r.y + 1.0,
                                right: rect.right - 6.0,
                                bottom: title_bottom - 1.0,
                            },
                        );
                    }
                }
                continue;
            }

            if primitive.kind == PrimitiveKind::Aggregate {
                let count = meta
                    .overflow_index
                    .and_then(|ov_idx| input.overflows.get(ov_idx))
                    .map_or(0, |ov| ov.items.len());
                let rounded = D2D1_ROUNDED_RECT {
                    rect,
                    radiusX: 3.0,
                    radiusY: 3.0,
                };
                target.FillRoundedRectangle(
                    &rounded,
                    if hovered {
                        &brushes.strip_hover
                    } else {
                        &brushes.strip_fill
                    },
                );
                target.DrawRoundedRectangle(
                    &rounded,
                    if hovered {
                        &brushes.hover_edge
                    } else {
                        &brushes.strip_border
                    },
                    if hovered { 1.4 } else { 1.0 },
                    None,
                );
                let horizontal = r.width >= 48.0;
                if horizontal {
                    let text = if r.width >= 188.0 {
                        format!(
                            "⋯ {} {count} {} · {}  {} ▸",
                            tr("file_tools.overflow_more"),
                            tr("file_tools.overflow_items"),
                            display_bytes(primitive.bytes, unit),
                            tr("file_tools.overflow_view_list")
                        )
                    } else if r.width >= 104.0 {
                        format!(
                            "⋯ +{count} {} · {}",
                            tr("file_tools.overflow_items"),
                            display_bytes(primitive.bytes, unit)
                        )
                    } else {
                        format!("+{count} {}", tr("file_tools.overflow_items"))
                    };
                    draw_label(
                        target,
                        &text,
                        &fonts.strip,
                        &brushes.text,
                        D2D_RECT_F {
                            left: r.x + 6.0,
                            top: r.y + 1.0,
                            right: rect.right - 6.0,
                            bottom: rect.bottom - 1.0,
                        },
                    );
                } else if r.width >= 18.0 && r.height >= 12.0 {
                    draw_label(
                        target,
                        &format!("+{count}"),
                        &fonts.strip_center,
                        &brushes.text,
                        D2D_RECT_F {
                            left: r.x + 1.0,
                            top: r.y + 1.0,
                            right: rect.right - 1.0,
                            bottom: rect.bottom - 1.0,
                        },
                    );
                }
                continue;
            }

            let inset = if r.width > 4.0 && r.height > 4.0 {
                1.0
            } else {
                0.0
            };
            let tile_rect = D2D_RECT_F {
                left: rect.left + inset,
                top: rect.top + inset,
                right: rect.right - inset,
                bottom: rect.bottom - inset,
            };
            let radius = if meta.is_directory { 3.5 } else { 2.8 };
            let rounded = D2D1_ROUNDED_RECT {
                rect: tile_rect,
                radiusX: radius,
                radiusY: radius,
            };

            if meta.is_directory {
                target.FillRoundedRectangle(&rounded, &brushes.folder_leaf);
                if tile_rect.bottom - tile_rect.top >= 15.0 {
                    target.FillRectangle(
                        &D2D_RECT_F {
                            left: tile_rect.left + 1.0,
                            top: tile_rect.top + 1.0,
                            right: tile_rect.right - 1.0,
                            bottom: tile_rect.top + 4.0,
                        },
                        &brushes.folder_title[primitive.depth.min(4)],
                    );
                }
                target.DrawRoundedRectangle(
                    &rounded,
                    if highlight {
                        &brushes.text
                    } else if hovered {
                        &brushes.hover_edge
                    } else {
                        &brushes.folder_border
                    },
                    if highlight {
                        2.0
                    } else if hovered {
                        1.5
                    } else {
                        1.15
                    },
                    None,
                );
            } else if primitive
                .id
                .as_deref()
                .is_some_and(|id| id.starts_with("orbment:free-space:"))
            {
                target.FillRoundedRectangle(&rounded, &brushes.free_space);
                target.DrawRoundedRectangle(
                    &rounded,
                    if highlight {
                        &brushes.text
                    } else if hovered {
                        &brushes.hover_edge
                    } else {
                        &brushes.file_edge
                    },
                    if highlight { 2.0 } else { 1.0 },
                    None,
                );
            } else {
                let extension = std::path::Path::new(&primitive.label)
                    .extension()
                    .and_then(|value| value.to_str())
                    .map(str::to_lowercase)
                    .unwrap_or_default();
                let color = disk_color(&extension, &input.config.palette_colors);
                let base = [
                    warm_paper[0] * 0.77 + (color[0] as f32 / 255.0) * 0.23,
                    warm_paper[1] * 0.77 + (color[1] as f32 / 255.0) * 0.23,
                    warm_paper[2] * 0.77 + (color[2] as f32 / 255.0) * 0.23,
                ];
                let key = base.map(|channel| (channel * 255.0) as u8);
                let brush: &ID2D1LinearGradientBrush = match gradients.entry(key) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let stop = |position: f32, scale: f32| D2D1_GRADIENT_STOP {
                            position,
                            color: D2D1_COLOR_F {
                                r: (base[0] * scale).min(1.0),
                                g: (base[1] * scale).min(1.0),
                                b: (base[2] * scale).min(1.0),
                                a: 1.0,
                            },
                        };
                        let render_target: &ID2D1RenderTarget = target;
                        let stops = render_target.CreateGradientStopCollection(
                            &[stop(0.0, 1.02), stop(1.0, 0.98)],
                            D2D1_GAMMA_2_2,
                            D2D1_EXTEND_MODE_CLAMP,
                        )?;
                        entry.insert(target.CreateLinearGradientBrush(
                            &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                                startPoint: Vector2 { X: 0.0, Y: 0.0 },
                                endPoint: Vector2 { X: 0.0, Y: 1.0 },
                            },
                            None,
                            &stops,
                        )?)
                    }
                };
                brush.SetStartPoint(Vector2 { X: r.x, Y: r.y });
                brush.SetEndPoint(Vector2 {
                    X: r.x,
                    Y: r.y + r.height,
                });
                target.FillRoundedRectangle(&rounded, brush);
                target.DrawRoundedRectangle(
                    &rounded,
                    if highlight {
                        &brushes.text
                    } else if hovered {
                        &brushes.hover_edge
                    } else {
                        &brushes.file_edge
                    },
                    if highlight {
                        2.0
                    } else if hovered {
                        1.4
                    } else {
                        0.9
                    },
                    None,
                );
            }

            draw_disk_leaf_labels(target, primitive, meta, unit, &fonts, &brushes);
        }

        draw_disk_hover_card(target, input, unit, &fonts, &brushes);
    }
    Ok(())
}

unsafe fn draw_folder_outline_icon(
    target: &ID2D1DeviceContext,
    x: f32,
    y: f32,
    fill: &ID2D1SolidColorBrush,
    stroke: &ID2D1SolidColorBrush,
) {
    let tab = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: x,
            top: y,
            right: x + 5.2,
            bottom: y + 3.4,
        },
        radiusX: 1.0,
        radiusY: 1.0,
    };
    let body = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: x,
            top: y + 2.2,
            right: x + 12.0,
            bottom: y + 9.8,
        },
        radiusX: 1.4,
        radiusY: 1.4,
    };
    unsafe {
        target.FillRoundedRectangle(&tab, fill);
        target.DrawRoundedRectangle(&tab, stroke, 1.15, None);
        target.FillRoundedRectangle(&body, fill);
        target.DrawRoundedRectangle(&body, stroke, 1.15, None);
    }
}

unsafe fn draw_disk_leaf_labels(
    target: &ID2D1DeviceContext,
    primitive: &Primitive,
    meta: DiskPrimitiveMeta,
    unit: &str,
    fonts: &DiskFonts,
    brushes: &DiskBrushes,
) {
    let r = primitive.rect;
    let rect = D2D_RECT_F {
        left: r.x,
        top: r.y,
        right: r.x + r.width,
        bottom: r.y + r.height,
    };
    let is_dir = meta.is_directory;
    let mut text_left = r.x + 5.0;
    if is_dir && r.width >= 42.0 && r.height >= 18.0 {
        let icon_y = if r.height >= 34.0 {
            r.y + 6.5
        } else {
            r.y + (r.height - 9.8) * 0.5
        };
        unsafe {
            draw_folder_outline_icon(
                target,
                r.x + 5.0,
                icon_y,
                &brushes.folder_icon_fill,
                &brushes.folder_icon_stroke,
            );
        }
        text_left = r.x + 20.0;
    }
    let avail_w = rect.right - 4.0 - text_left;
    if r.width >= 64.0 && r.height >= 34.0 {
        let title = compact_disk_label(&primitive.label, units_for_width(avail_w, 6.2), is_dir);
        let size_text = display_bytes(primitive.bytes, unit);
        unsafe {
            draw_label(
                target,
                &title,
                &fonts.name,
                &brushes.text,
                D2D_RECT_F {
                    left: text_left,
                    top: r.y + 4.0,
                    right: rect.right - 4.0,
                    bottom: (r.y + 20.0).min(rect.bottom),
                },
            );
            draw_label(
                target,
                &size_text,
                &fonts.size,
                &brushes.muted,
                D2D_RECT_F {
                    left: text_left,
                    top: r.y + 20.0,
                    right: rect.right - 4.0,
                    bottom: (r.y + 35.0).min(rect.bottom),
                },
            );
        }
    } else if r.width >= 82.0 && r.height >= 17.0 {
        let size_text = display_bytes(primitive.bytes, unit);
        let size_w = (size_text.chars().count() as f32 * 5.6 + 8.0).min(avail_w * 0.42);
        let label_right = rect.right - size_w - 6.0;
        if label_right - text_left >= 10.0 {
            let title = compact_disk_label(
                &primitive.label,
                units_for_width(label_right - text_left, 5.6),
                is_dir,
            );
            unsafe {
                draw_label(
                    target,
                    &title,
                    &fonts.compact,
                    &brushes.text,
                    D2D_RECT_F {
                        left: text_left,
                        top: r.y + 1.0,
                        right: label_right,
                        bottom: rect.bottom - 1.0,
                    },
                );
            }
        }
        unsafe {
            draw_label(
                target,
                &size_text,
                &fonts.size_right,
                &brushes.muted,
                D2D_RECT_F {
                    left: rect.right - size_w - 4.0,
                    top: r.y + 1.0,
                    right: rect.right - 4.0,
                    bottom: rect.bottom - 1.0,
                },
            );
        }
    } else if r.width >= 28.0 && r.height >= 15.0 {
        let left = if is_dir && r.width >= 42.0 && r.height >= 18.0 {
            text_left
        } else {
            r.x + 3.0
        };
        let width = rect.right - 3.0 - left;
        let title = compact_disk_label(&primitive.label, units_for_width(width, 5.6), is_dir);
        if r.width >= 40.0 && r.height >= 28.0 {
            let size_text = compact_bytes(primitive.bytes, unit);
            unsafe {
                draw_label(
                    target,
                    &title,
                    &fonts.compact,
                    &brushes.text,
                    D2D_RECT_F {
                        left,
                        top: r.y + 3.0,
                        right: rect.right - 3.0,
                        bottom: (r.y + 16.0).min(rect.bottom),
                    },
                );
                draw_label(
                    target,
                    &size_text,
                    &fonts.size,
                    &brushes.muted,
                    D2D_RECT_F {
                        left,
                        top: r.y + 15.0,
                        right: rect.right - 3.0,
                        bottom: (r.y + 28.0).min(rect.bottom),
                    },
                );
            }
        } else {
            unsafe {
                draw_label(
                    target,
                    &title,
                    &fonts.compact,
                    &brushes.text,
                    D2D_RECT_F {
                        left,
                        top: r.y + 1.0,
                        right: rect.right - 3.0,
                        bottom: rect.bottom - 1.0,
                    },
                );
            }
        }
    } else if r.width >= 14.0 && r.height >= 12.0 {
        let badge = micro_disk_badge(
            &primitive.label,
            meta.sibling_rank,
            units_for_width(r.width - 2.0, 4.8),
        );
        if !badge.is_empty() {
            unsafe {
                draw_label(
                    target,
                    &badge,
                    &fonts.micro,
                    &brushes.text,
                    D2D_RECT_F {
                        left: r.x + 1.0,
                        top: r.y + 1.0,
                        right: rect.right - 1.0,
                        bottom: rect.bottom - 1.0,
                    },
                );
            }
        }
    }
}

unsafe fn draw_disk_hover_card(
    target: &ID2D1DeviceContext,
    input: &DiskPaintInput<'_>,
    unit: &str,
    fonts: &DiskFonts,
    brushes: &DiskBrushes,
) {
    if input.bounds.width() < 96.0 || input.bounds.height() < 48.0 {
        return;
    }
    let (Some(idx), Some(pos)) = (input.hovered_block, input.hover_pos) else {
        return;
    };
    let Some(primitive) = input.primitives.get(idx) else {
        return;
    };
    let meta = input.meta.get(idx).copied().unwrap_or_default();
    if primitive.kind == PrimitiveKind::Container && primitive.rect.width >= 180.0 {
        return;
    }
    let size_text = display_bytes(primitive.bytes, unit);
    let (line1, line2) = if primitive.kind == PrimitiveKind::Aggregate {
        if let Some(ov) = meta
            .overflow_index
            .and_then(|ov_idx| input.overflows.get(ov_idx))
        {
            (
                format!(
                    "{} · {} {} {}",
                    ov.parent_label,
                    tr("file_tools.overflow_more"),
                    ov.items.len(),
                    tr("file_tools.overflow_items")
                ),
                format!("{size_text} · {}", tr("file_tools.overflow_click_hint")),
            )
        } else {
            return;
        }
    } else if meta.is_directory && primitive.kind == PrimitiveKind::Leaf {
        (
            primitive.label.clone(),
            format!(
                "{size_text} · {}",
                tr("file_tools.overflow_double_click_folder")
            ),
        )
    } else {
        (primitive.label.clone(), size_text)
    };
    let max_units = display_units(&line1).max(display_units(&line2));
    let max_w = (input.bounds.width() - 12.0).max(88.0);
    let min_w = 110.0_f32.min(max_w);
    let card_w = (max_units as f32 * 6.4 + 22.0).clamp(min_w, max_w);
    let card_h = 40.0_f32.min(input.bounds.height() - 8.0);
    let mut x = pos.x + 14.0;
    let mut y = pos.y + 16.0;
    if x + card_w > input.bounds.right() - 4.0 {
        x = pos.x - card_w - 10.0;
    }
    if y + card_h > input.bounds.bottom() - 4.0 {
        y = pos.y - card_h - 10.0;
    }
    let min_x = input.bounds.left() + 4.0;
    let max_x = (input.bounds.right() - card_w - 4.0).max(min_x);
    let min_y = input.bounds.top() + 4.0;
    let max_y = (input.bounds.bottom() - card_h - 4.0).max(min_y);
    x = x.clamp(min_x, max_x);
    y = y.clamp(min_y, max_y);
    let card_rect = D2D_RECT_F {
        left: x,
        top: y,
        right: x + card_w,
        bottom: y + card_h,
    };
    let shadow_rect = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: x + 1.5,
            top: y + 2.0,
            right: x + card_w + 1.5,
            bottom: y + card_h + 2.0,
        },
        radiusX: 5.0,
        radiusY: 5.0,
    };
    let card_rounded = D2D1_ROUNDED_RECT {
        rect: card_rect,
        radiusX: 5.0,
        radiusY: 5.0,
    };
    unsafe {
        target.FillRoundedRectangle(&shadow_rect, &brushes.tooltip_shadow);
        target.FillRoundedRectangle(&card_rounded, &brushes.tooltip_bg);
        target.DrawRoundedRectangle(&card_rounded, &brushes.tooltip_border, 1.0, None);
        draw_label(
            target,
            &line1,
            &fonts.name,
            &brushes.text,
            D2D_RECT_F {
                left: x + 8.0,
                top: y + 4.0,
                right: x + card_w - 8.0,
                bottom: (y + 20.0).min(card_rect.bottom),
            },
        );
        draw_label(
            target,
            &line2,
            &fonts.size,
            &brushes.muted,
            D2D_RECT_F {
                left: x + 8.0,
                top: y + 21.0,
                right: x + card_w - 8.0,
                bottom: (y + 36.0).min(card_rect.bottom),
            },
        );
    }
}

fn char_display_units(ch: char) -> usize {
    let code = ch as u32;
    if code >= 0x2E80 || (0xFF00..=0xFFEF).contains(&code) {
        2
    } else {
        1
    }
}

fn display_units(text: &str) -> usize {
    text.chars().map(char_display_units).sum()
}

fn units_for_width(width: f32, unit_px: f32) -> usize {
    if width <= 0.0 || unit_px <= 0.0 {
        0
    } else {
        (width / unit_px).floor() as usize
    }
}

fn split_file_stem(label: &str, is_directory: bool) -> (&str, Option<&str>) {
    if is_directory {
        return (label, None);
    }
    let Some((stem, ext)) = label.rsplit_once('.') else {
        return (label, None);
    };
    if !stem.is_empty() && !ext.is_empty() && ext.len() <= 8 && ext.is_ascii() {
        (stem, Some(ext))
    } else {
        (label, None)
    }
}

fn trailing_digits(text: &str) -> Option<&str> {
    let trimmed = text.trim_end_matches(|c: char| !c.is_alphanumeric());
    let start = trimmed
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_ascii_digit())
        .last()
        .map(|(idx, _)| idx)?;
    let digits = &trimmed[start..];
    (!digits.is_empty()).then_some(digits)
}

fn distinctive_tail(stem: &str) -> Option<&str> {
    let trimmed = stem.trim_end_matches([' ', '-', '_', '.', ')', ']', '）', '】']);
    if let Some((prefix, segment)) = trimmed.rsplit_once(['-', '_', ' ', '.', '(', '[', '（', '【'])
        && !prefix.is_empty()
        && !segment.is_empty()
    {
        return Some(segment);
    }
    trailing_digits(trimmed)
}

fn take_tail_units(text: &str, max_units: usize) -> &str {
    if max_units == 0 {
        return "";
    }
    let mut used = 0usize;
    let mut start = text.len();
    for (idx, ch) in text.char_indices().rev() {
        let w = char_display_units(ch);
        if used + w > max_units {
            break;
        }
        used += w;
        start = idx;
    }
    &text[start..]
}

fn take_head_units(text: &str, max_units: usize) -> &str {
    if max_units == 0 {
        return "";
    }
    let mut used = 0usize;
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        let w = char_display_units(ch);
        if used + w > max_units {
            break;
        }
        used += w;
        end = idx + ch.len_utf8();
    }
    &text[..end]
}

fn compact_disk_label(label: &str, max_units: usize, is_directory: bool) -> String {
    if max_units == 0 || label.is_empty() {
        return String::new();
    }
    if display_units(label) <= max_units {
        return label.to_owned();
    }
    let (stem, _) = split_file_stem(label, is_directory);
    if display_units(stem) <= max_units {
        return stem.to_owned();
    }
    if let Some(tail) = distinctive_tail(stem) {
        let tail_units = display_units(tail);
        if max_units <= 4 || tail_units >= max_units {
            return take_tail_units(tail, max_units).to_owned();
        }
        let budget_after_tail = max_units.saturating_sub(tail_units + 1);
        if budget_after_tail >= 2 {
            let head = take_head_units(stem, budget_after_tail);
            if !head.is_empty() && head.len() + tail.len() < stem.len() {
                return format!("{head}…{tail}");
            }
        }
        if tail_units < max_units {
            return format!("…{tail}");
        }
        return take_tail_units(tail, max_units).to_owned();
    }
    if max_units >= 6 {
        let tail_budget = (max_units - 1).div_ceil(2);
        let head_budget = max_units - 1 - tail_budget;
        let head = take_head_units(stem, head_budget);
        let tail = take_tail_units(stem, tail_budget);
        if !head.is_empty() && !tail.is_empty() && head.len() + tail.len() < stem.len() {
            return format!("{head}…{tail}");
        }
    }
    if max_units >= 3 {
        let tail = take_tail_units(stem, max_units - 1);
        if !tail.is_empty() {
            return format!("…{tail}");
        }
    }
    take_tail_units(stem, max_units).to_owned()
}

fn micro_disk_badge(label: &str, sibling_rank: u32, max_units: usize) -> String {
    if max_units == 0 {
        return String::new();
    }
    let (stem, _) = split_file_stem(label, false);
    if let Some(digits) = trailing_digits(stem) {
        let trimmed = take_tail_units(digits, max_units.min(4));
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if sibling_rank > 0 {
        let text = sibling_rank.to_string();
        if text.len() <= max_units {
            return text;
        }
    }
    String::new()
}

fn compact_bytes(value: u64, unit: &str) -> String {
    if unit != "Dynamic" {
        return display_bytes(value, unit);
    }
    let mut number = value as f64;
    let mut suffix = "B";
    for next in ["K", "M", "G", "T"] {
        if number < 1024.0 {
            break;
        }
        number /= 1024.0;
        suffix = next;
    }
    if number >= 100.0 || suffix == "B" {
        format!("{number:.0}{suffix}")
    } else {
        format!("{number:.1}{suffix}")
    }
}

fn layout_request(request: &Request) -> Vec<Primitive> {
    let root = request
        .subpath
        .as_deref()
        .and_then(|id| find(&request.root, id))
        .unwrap_or(&request.root);
    layout_subtree(request, root)
}

fn layout_request_at(request: &Request, path: &[NavCrumb]) -> Vec<Primitive> {
    let root = walk_path(&request.root, path);
    layout_subtree(request, root)
}

fn layout_subtree(request: &Request, root: &Node) -> Vec<Primitive> {
    let filtered = if request.filter.is_empty() {
        None
    } else {
        filter_node(root, &request.filter.to_lowercase())
    };
    if !request.filter.is_empty() && filtered.is_none() {
        return Vec::new();
    }
    treemap::layout(
        filtered.as_ref().unwrap_or(root),
        request.bounds,
        LayoutOptions {
            max_depth: request.depth,
            min_area: request.min_area,
            ..Default::default()
        },
    )
}

fn resolve_child<'a>(parent: &'a Node, id: &str, index_hint: usize) -> Option<(usize, &'a Node)> {
    if let Some(child) = parent.children.get(index_hint)
        && child.id == id
    {
        return Some((index_hint, child));
    }
    parent
        .children
        .iter()
        .enumerate()
        .find(|(_, child)| child.id == id)
}

fn walk_path<'a>(root: &'a Node, path: &[NavCrumb]) -> &'a Node {
    let mut current = root;
    for crumb in path {
        let Some((_, child)) = resolve_child(current, &crumb.id, crumb.index) else {
            break;
        };
        current = child;
    }
    current
}

fn reconcile_path<'a>(root: &'a Node, path: &[NavCrumb]) -> (Vec<NavCrumb>, &'a Node) {
    let mut current = root;
    let mut resolved = Vec::with_capacity(path.len());
    for crumb in path {
        let Some((index, child)) = resolve_child(current, &crumb.id, crumb.index) else {
            break;
        };
        resolved.push(NavCrumb {
            id: child.id.clone(),
            label: child.label.clone(),
            index,
        });
        current = child;
    }
    (resolved, current)
}

fn primitive_ancestor_chain<'a>(
    primitives: &'a [Primitive],
    start_index: usize,
    origin_id: &str,
    target_id: &'a str,
) -> Option<Vec<&'a str>> {
    let mut chain = vec![target_id];
    let mut parent = primitives.get(start_index)?.parent_id.as_deref()?;
    let mut limit = start_index;
    while parent != origin_id {
        let (index, block) = primitives[..limit]
            .iter()
            .enumerate()
            .rev()
            .find(|(_, item)| item.id.as_deref() == Some(parent))?;
        chain.push(parent);
        parent = block.parent_id.as_deref()?;
        limit = index;
    }
    chain.reverse();
    Some(chain)
}

fn find_nav_path(origin: &Node, id: &str) -> Option<(Vec<NavCrumb>, bool)> {
    fn walk(node: &Node, id: &str, reversed: &mut Vec<NavCrumb>) -> Option<bool> {
        if node.id == id {
            return Some(!node.children.is_empty());
        }
        for (index, child) in node.children.iter().enumerate() {
            if let Some(has_children) = walk(child, id, reversed) {
                if has_children {
                    reversed.push(NavCrumb {
                        id: child.id.clone(),
                        label: child.label.clone(),
                        index,
                    });
                }
                return Some(has_children);
            }
        }
        None
    }

    let mut path = Vec::new();
    let has_children = walk(origin, id, &mut path)?;
    path.reverse();
    Some((path, has_children))
}

fn find<'a>(node: &'a Node, id: &str) -> Option<&'a Node> {
    if node.id == id {
        Some(node)
    } else {
        node.children.iter().find_map(|child| find(child, id))
    }
}
fn filter_node(node: &Node, query: &str) -> Option<Node> {
    if node.label.to_lowercase().contains(query) {
        return Some(node.clone());
    }
    let children: Vec<_> = node
        .children
        .iter()
        .filter_map(|child| filter_node(child, query))
        .collect();
    if children.is_empty() {
        None
    } else {
        Some(Node {
            id: node.id.clone(),
            label: node.label.clone(),
            bytes: children.iter().map(|child| child.bytes).sum(),
            children,
        })
    }
}
pub(crate) fn bytes(value: u64) -> String {
    let mut number = value as f64;
    let mut unit = "B";
    for next in ["KiB", "MiB", "GiB", "TiB"] {
        if number < 1024.0 {
            break;
        }
        number /= 1024.0;
        unit = next;
    }
    format!("{number:.1} {unit}")
}

pub(crate) fn display_bytes(value: u64, unit: &str) -> String {
    let power = match unit {
        "Bytes" => 0,
        "KB" => 1,
        "MB" => 2,
        "GB" => 3,
        "TB" => 4,
        _ => return bytes(value),
    };
    let suffix = tr(&format!("file_tools.unit.{unit}"));
    if power == 0 {
        format!("{value} {suffix}")
    } else {
        format!("{:.2} {suffix}", value as f64 / 1024_f64.powi(power))
    }
}

pub(crate) fn disk_color(extension: &str, palette: &[String]) -> [u8; 3] {
    let index = extension.bytes().fold(0usize, |hash, byte| {
        hash.wrapping_mul(31).wrapping_add(byte as usize)
    });
    palette
        .get(index % palette.len().max(1))
        .and_then(|color| u32::from_str_radix(color.trim_start_matches('#'), 16).ok())
        .map(|value| [(value >> 16) as u8, (value >> 8) as u8, value as u8])
        .unwrap_or([46, 94, 138])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(id: &str, bytes: u64) -> Node {
        Node {
            id: id.into(),
            label: id.into(),
            bytes,
            children: Vec::new(),
        }
    }

    fn colors(primitives: &[Primitive]) -> HashMap<String, (usize, usize)> {
        primitives
            .iter()
            .zip(assign_hues(primitives))
            .filter_map(|(primitive, color)| Some((primitive.id.clone()?, color?)))
            .collect()
    }

    fn disk_root() -> Arc<Node> {
        Arc::new(Node {
            children: vec![
                Node {
                    children: vec![Node {
                        children: vec![leaf("file", 50)],
                        ..leaf("nested", 50)
                    }],
                    ..leaf("directory", 50)
                },
                leaf("sibling", 50),
            ],
            ..leaf(r"C:\", 100)
        })
    }

    fn draw_tree(
        tree: &mut NestedTreemap,
        context: &egui::Context,
        input: Vec<egui::Event>,
    ) -> (egui::FullOutput, Vec<TreemapEvent>) {
        let mut events = Vec::new();
        let output = context.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 700.0),
                )),
                events: input,
                ..Default::default()
            },
            |context| {
                egui::CentralPanel::default().show(context, |ui| events.extend(tree.draw(ui)));
            },
        );
        (output, events)
    }

    #[test]
    fn double_click_drills_into_cached_descendants_without_scanning() {
        let context = egui::Context::default();
        let mut tree = NestedTreemap::new(context.clone());
        tree.configure_disk(&Default::default());
        let root = disk_root();
        tree.set_root(root.clone());
        let (sender, _requests) = mpsc::channel();
        tree.sender = sender;
        let (_results, receiver) = mpsc::channel();
        tree.receiver = receiver;
        let _ = draw_tree(&mut tree, &context, Vec::new());
        let position = tree.bounds.center();
        tree.primitives = Arc::new(vec![Primitive {
            id: Some("nested".into()),
            parent_id: Some("directory".into()),
            label: "nested".into(),
            bytes: 50,
            rect: Rect {
                x: position.x - 50.0,
                y: position.y - 50.0,
                width: 100.0,
                height: 100.0,
            },
            depth: 2,
            kind: PrimitiveKind::Container,
        }]);
        let mut events = Vec::new();
        for pressed in [true, false, true, false] {
            let (_, emitted) = draw_tree(
                &mut tree,
                &context,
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
            events.extend(emitted);
        }
        assert_eq!(tree.path, ["directory", "nested"]);
        assert!(Arc::ptr_eq(tree.root.as_ref().unwrap(), &root));
        assert!(events.iter().any(|event| matches!(
            event, TreemapEvent::Drill(id) if id == "nested"
        )));
        assert!(!events.iter().any(|event| matches!(
            event,
            TreemapEvent::FileAction(crate::FileToolsAction::Analyze { .. })
        )));
        assert!(
            context.has_requested_repaint(),
            "navigation schedules its new layout"
        );
    }

    #[test]
    fn disk_breadcrumbs_and_parent_button_navigate_the_cached_tree() {
        let context = egui::Context::default();
        let root = disk_root();
        let mut tree = NestedTreemap::new(context.clone());
        tree.configure_disk(&Default::default());
        tree.set_root(root.clone());
        for (button, expected) in [
            ("⬅ 返回上一级", vec!["directory"]),
            ("directory", vec!["directory"]),
            (r"C:\", vec![]),
        ] {
            tree.navigate_to("nested");
            assert_eq!(tree.path, ["directory", "nested"]);
            let (output, _) = draw_tree(&mut tree, &context, Vec::new());
            let position = output
                .shapes
                .iter()
                .find_map(|clipped| {
                    let egui::Shape::Text(text) = &clipped.shape else {
                        return None;
                    };
                    (text.galley.text() == button)
                        .then(|| egui::Rect::from_min_size(text.pos, text.galley.size()).center())
                })
                .expect("navigation button");
            for pressed in [true, false] {
                let (_, events) = draw_tree(
                    &mut tree,
                    &context,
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
                assert!(!events.iter().any(|event| matches!(
                    event,
                    TreemapEvent::FileAction(crate::FileToolsAction::Analyze { .. })
                )));
            }
            assert_eq!(tree.path, expected);
            assert!(Arc::ptr_eq(tree.root.as_ref().unwrap(), &root));
        }
    }

    #[test]
    fn refreshing_the_same_tree_keeps_navigation_but_new_scan_resets_it() {
        let mut tree = NestedTreemap::new(egui::Context::default());
        let root = disk_root();
        tree.set_root(root.clone());
        tree.navigate_to("nested");
        tree.update_root(root.clone());
        assert_eq!(tree.path, ["directory", "nested"]);
        tree.set_root(root);
        assert!(tree.path.is_empty());
        tree.navigate_to("file");
        assert!(
            tree.path.is_empty(),
            "leaf files cannot become navigation roots"
        );
    }

    #[test]
    fn completed_layouts_survive_newer_pending_requests_and_reject_previous_roots() {
        let context = egui::Context::default();
        let mut tree = NestedTreemap::new(context.clone());
        let (requests, _) = mpsc::channel();
        tree.sender = requests;
        let (results, receiver) = mpsc::channel();
        tree.receiver = receiver;
        let root = disk_root();
        tree.set_root(root.clone());
        tree.generation = 3;
        let primitives = layout_request(&Request {
            generation: 2,
            root: root.clone(),
            subpath: None,
            bounds: Rect {
                width: 800.0,
                height: 600.0,
                ..Default::default()
            },
            depth: 3,
            filter: String::new(),
            min_area: 0.0,
            disk_min_side: None,
        });
        assert!(!primitives.is_empty());
        results.send((1, Vec::new().into())).unwrap();
        results.send((2, primitives.clone().into())).unwrap();
        let _ = draw_tree(&mut tree, &context, Vec::new());
        assert!(
            !tree.primitives.is_empty(),
            "completed layout must not starve behind requests"
        );
        tree.set_root(root);
        tree.dirty = false;
        tree.refresh_if_empty();
        assert!(
            tree.dirty,
            "returning to an empty canvas schedules a new layout"
        );
        results.send((2, primitives.into())).unwrap();
        let _ = draw_tree(&mut tree, &context, Vec::new());
        assert!(
            tree.primitives.is_empty(),
            "old scan results cannot replace a new root"
        );
    }

    #[test]
    fn shared_root_layout_resolves_only_the_requested_subtree() {
        let root = Arc::new(Node {
            children: vec![
                Node {
                    children: vec![leaf("nested", 50)],
                    ..leaf("directory", 50)
                },
                leaf("sibling", 50),
            ],
            ..leaf("root", 100)
        });
        let request = Request {
            generation: 1,
            root: root.clone(),
            subpath: Some("directory".into()),
            bounds: Rect {
                width: 800.0,
                height: 600.0,
                ..Default::default()
            },
            depth: 3,
            filter: String::new(),
            min_area: 0.0,
            disk_min_side: None,
        };
        let output = layout_request(&request);
        assert!(
            output
                .iter()
                .any(|item| item.id.as_deref() == Some("nested"))
        );
        assert!(
            !output
                .iter()
                .any(|item| item.id.as_deref() == Some("sibling"))
        );
        assert!(Arc::ptr_eq(&root, &request.root));
    }

    #[test]
    fn colors_survive_resize_aggregation_and_sibling_reordering() {
        let mut processes = vec![leaf("process:large", 500)];
        processes.extend((0..30).map(|index| leaf(&format!("process:{index}"), 1)));
        let root = Node {
            children: vec![
                Node {
                    children: processes,
                    ..leaf("processes", 530)
                },
                leaf("cache", 100),
                leaf("pools", 100),
                leaf("modified", 100),
                leaf("free", 100),
            ],
            ..leaf("physical", 930)
        };
        let options = LayoutOptions {
            min_area: MIN_BLOCK_AREA,
            ..Default::default()
        };
        let bounds = Rect {
            width: 1600.0,
            height: 900.0,
            ..Default::default()
        };
        let large = treemap::layout(&root, bounds, options);
        let small = treemap::layout(
            &root,
            Rect {
                width: 350.0,
                height: 240.0,
                ..Default::default()
            },
            options,
        );
        assert!(large.len() > small.len());
        let reference = colors(&large);
        for (id, color) in colors(&small) {
            assert_eq!(reference.get(&id), Some(&color), "{id}");
        }
        for (id, hue) in [
            ("processes", 0),
            ("cache", 1),
            ("pools", 2),
            ("modified", 3),
            ("free", 7),
        ] {
            assert_eq!(reference[id].0, hue);
        }
        let mut reordered = root;
        reordered.children.reverse();
        reordered.children.last_mut().unwrap().children.reverse();
        assert_eq!(
            reference,
            colors(&treemap::layout(&reordered, bounds, options))
        );
    }

    #[test]
    fn deep_nodes_inherit_hue_and_keep_their_identity_based_shade() {
        let root = Node {
            children: vec![Node {
                children: vec![Node {
                    children: vec![leaf("region", 100)],
                    ..leaf("process:42", 100)
                }],
                ..leaf("processes", 100)
            }],
            ..leaf("physical", 100)
        };
        let primitives = treemap::layout(
            &root,
            Rect {
                width: 800.0,
                height: 600.0,
                ..Default::default()
            },
            LayoutOptions::default(),
        );
        let reference = colors(&primitives);
        assert_eq!(reference["region"].0, reference["process:42"].0);
        assert_eq!(
            reference["region"].1,
            ((stable_hash("region") >> 32) % 4) as usize
        );
    }

    #[test]
    fn category_labels_and_missing_ids_use_deterministic_colors() {
        for (label, hue) in [
            ("standby", 1),
            ("kernel", 2),
            ("进程工作集", 0),
            ("系统缓存", 1),
            ("内核与驱动", 2),
            ("已修改内存", 3),
            ("可用内存", 7),
        ] {
            let primitive = Primitive {
                id: None,
                parent_id: Some("physical".into()),
                label: label.into(),
                bytes: 100,
                rect: Rect::default(),
                depth: 1,
                kind: PrimitiveKind::Leaf,
            };
            assert_eq!(assign_hues(&[primitive])[0].unwrap().0, hue);
        }
    }

    #[test]
    fn reordering_siblings_recovers_navigation_path_indices_and_labels() {
        let context = egui::Context::default();
        let mut tree = NestedTreemap::new(context.clone());
        let (sender, requests) = mpsc::channel();
        tree.sender = sender;
        let (_results, receiver) = mpsc::channel();
        tree.receiver = receiver;
        tree.set_root(disk_root());
        tree.navigate_to("nested");
        tree.selected = Some("file".into());
        assert_eq!(tree.path, ["directory", "nested"]);
        assert_eq!(tree.path[0].index, 0);
        assert_eq!(tree.path[1].index, 0);

        let reordered = Arc::new(Node {
            children: vec![
                leaf("sibling", 50),
                Node {
                    children: vec![
                        leaf("other", 20),
                        Node {
                            label: "nested-renamed".into(),
                            children: vec![leaf("file", 50)],
                            ..leaf("nested", 50)
                        },
                    ],
                    ..leaf("directory", 70)
                },
            ],
            ..leaf(r"C:\", 120)
        });
        tree.update_root(reordered);
        assert_eq!(tree.path, ["directory", "nested"]);
        assert_eq!(tree.path[0].index, 1);
        assert_eq!(tree.path[1].index, 1);
        assert_eq!(tree.path[1].label, "nested-renamed");
        assert_eq!(tree.selected.as_deref(), Some("file"));

        let (output, _) = draw_tree(&mut tree, &context, Vec::new());
        assert!(output.shapes.iter().any(|clipped| matches!(
            &clipped.shape,
            egui::Shape::Text(text) if text.galley.text() == "nested-renamed"
        )));
        let Job::Layout { request, path } = requests.try_recv().expect("layout job") else {
            panic!("expected layout job");
        };
        assert_eq!(path, ["directory", "nested"]);
        let primitives = layout_request_at(&request, &path);
        assert!(
            primitives
                .iter()
                .any(|item| item.id.as_deref() == Some("file"))
        );
        assert!(
            !primitives
                .iter()
                .any(|item| item.id.as_deref() == Some("other"))
        );
        assert!(
            !primitives
                .iter()
                .any(|item| item.id.as_deref() == Some("sibling"))
        );
    }

    #[test]
    fn replacing_deleting_or_moving_nodes_never_jumps_to_wrong_branch() {
        let mut tree = NestedTreemap::new(egui::Context::default());
        tree.set_root(disk_root());
        tree.navigate_to("nested");
        tree.selected = Some("file".into());

        // Replacing the child at the same index must truncate instead of entering the new node.
        let replaced = Arc::new(Node {
            children: vec![
                Node {
                    children: vec![Node {
                        children: vec![leaf("other-file", 50)],
                        ..leaf("replaced", 50)
                    }],
                    ..leaf("directory", 50)
                },
                leaf("sibling", 50),
            ],
            ..leaf(r"C:\", 100)
        });
        tree.update_root(replaced);
        assert_eq!(tree.path, ["directory"]);
        assert!(tree.selected.is_none());
        assert!(tree.primitives.is_empty());

        // Moving `nested` under `sibling` must keep the original valid ancestor, not jump branches.
        tree.set_root(disk_root());
        tree.navigate_to("nested");
        tree.selected = Some("file".into());
        let moved_under_sibling = Arc::new(Node {
            children: vec![
                Node {
                    children: vec![leaf("remaining", 10)],
                    ..leaf("directory", 10)
                },
                Node {
                    children: vec![Node {
                        children: vec![leaf("file", 50)],
                        ..leaf("nested", 50)
                    }],
                    ..leaf("sibling", 50)
                },
            ],
            ..leaf(r"C:\", 60)
        });
        tree.update_root(moved_under_sibling);
        assert_eq!(tree.path, ["directory"]);
        assert!(tree.selected.is_none());

        // Hiding/deleting `directory` while another branch has `nested` must reset to root.
        tree.set_root(disk_root());
        tree.navigate_to("nested");
        let moved_without_parent = Arc::new(Node {
            children: vec![Node {
                children: vec![Node {
                    children: vec![leaf("file", 50)],
                    ..leaf("nested", 50)
                }],
                ..leaf("sibling", 50)
            }],
            ..leaf(r"C:\", 50)
        });
        tree.update_root(moved_without_parent);
        assert!(tree.path.is_empty());

        // Moving or removing only the selected item clears selection while keeping the path.
        tree.set_root(disk_root());
        tree.navigate_to("nested");
        tree.selected = Some("file".into());
        let selected_moved = Arc::new(Node {
            children: vec![
                Node {
                    children: vec![Node {
                        children: vec![leaf("other", 50)],
                        ..leaf("nested", 50)
                    }],
                    ..leaf("directory", 50)
                },
                Node {
                    children: vec![leaf("file", 50)],
                    ..leaf("sibling", 50)
                },
            ],
            ..leaf(r"C:\", 100)
        });
        tree.update_root(selected_moved);
        assert_eq!(tree.path, ["directory", "nested"]);
        assert!(tree.selected.is_none());
    }

    #[test]
    fn double_click_follows_primitive_parent_chain_and_ignores_leaves() {
        let context = egui::Context::default();
        let mut tree = NestedTreemap::new(context.clone());
        let (sender, requests) = mpsc::channel();
        tree.sender = sender;
        let (_results, receiver) = mpsc::channel();
        tree.receiver = receiver;
        tree.set_root(disk_root());
        let _ = draw_tree(&mut tree, &context, Vec::new());
        while requests.try_recv().is_ok() {}
        let position = tree.bounds.center();
        let box_rect = Rect {
            x: position.x - 50.0,
            y: position.y - 50.0,
            width: 100.0,
            height: 100.0,
        };
        tree.primitives = Arc::new(vec![
            Primitive {
                id: Some(r"C:\".into()),
                parent_id: None,
                label: r"C:\".into(),
                bytes: 100,
                rect: box_rect,
                depth: 0,
                kind: PrimitiveKind::Container,
            },
            Primitive {
                id: Some("directory".into()),
                parent_id: Some(r"C:\".into()),
                label: "directory".into(),
                bytes: 50,
                rect: box_rect,
                depth: 1,
                kind: PrimitiveKind::Container,
            },
            Primitive {
                id: Some("nested".into()),
                parent_id: Some("directory".into()),
                label: "nested".into(),
                bytes: 50,
                rect: box_rect,
                depth: 2,
                kind: PrimitiveKind::Container,
            },
        ]);
        for pressed in [true, false, true, false] {
            let _ = draw_tree(
                &mut tree,
                &context,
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
        }
        assert_eq!(tree.path, ["directory", "nested"]);
        let _ = draw_tree(&mut tree, &context, Vec::new());
        let Job::Layout { request, path } = requests.try_recv().expect("drilled layout job") else {
            panic!("expected layout job");
        };
        assert_eq!(path, ["directory", "nested"]);
        assert_eq!(request.subpath.as_deref(), Some("nested"));

        // Double-clicking a leaf primitive does not change the current path.
        let leaf_context = egui::Context::default();
        let _ = draw_tree(&mut tree, &leaf_context, Vec::new());
        let leaf_pos = tree.bounds.center();
        let leaf_rect = Rect {
            x: leaf_pos.x - 50.0,
            y: leaf_pos.y - 50.0,
            width: 100.0,
            height: 100.0,
        };
        tree.primitives = Arc::new(vec![
            Primitive {
                id: Some("nested".into()),
                parent_id: None,
                label: "nested".into(),
                bytes: 50,
                rect: leaf_rect,
                depth: 0,
                kind: PrimitiveKind::Container,
            },
            Primitive {
                id: Some("file".into()),
                parent_id: Some("nested".into()),
                label: "file".into(),
                bytes: 50,
                rect: leaf_rect,
                depth: 1,
                kind: PrimitiveKind::Leaf,
            },
        ]);
        let mut leaf_events = Vec::new();
        for pressed in [true, false, true, false] {
            let (_, emitted) = draw_tree(
                &mut tree,
                &leaf_context,
                vec![
                    egui::Event::PointerMoved(leaf_pos),
                    egui::Event::PointerButton {
                        pos: leaf_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            leaf_events.extend(emitted);
        }
        assert!(
            leaf_events
                .iter()
                .any(|event| matches!(event, TreemapEvent::Drill(id) if id == "file"))
        );
        assert_eq!(tree.path, ["directory", "nested"]);
    }

    #[test]
    fn replaced_disk_roots_retire_without_losing_the_next_layout() {
        let context = egui::Context::default();
        let mut tree = NestedTreemap::new(context.clone());
        tree.configure_disk(&Default::default());
        let first = disk_root();
        let weak = Arc::downgrade(&first);
        tree.set_root(first);
        tree.set_root(disk_root());
        let _ = draw_tree(&mut tree, &context, Vec::new());
        let (_, blocks) = tree
            .receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(!blocks.is_empty());
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn application_view_starts_collapsed_and_keeps_drilldown() {
        let mut tree = NestedTreemap::new(egui::Context::default());
        let mut root = Node {
            children: vec![Node {
                children: vec![leaf("process:24", 120), leaf("process:57", 80)],
                ..leaf("family:process:24", 200)
            }],
            ..leaf("applications", 200)
        };
        root.children[0].label = "Example".into();
        tree.set_root(root);
        assert_eq!(tree.depth, 1);
        assert!(tree.applications());
        tree.filter = "Example".into();
        tree.navigate_to("family:process:24");
        assert_eq!(tree.path, ["family:process:24"]);
        tree.navigate_back(0);
        assert!(tree.path.is_empty());
        tree.set_root(leaf("memory", 500));
        assert_eq!(tree.depth, 3);
        assert!(!tree.applications());
        assert!(tree.filter.is_empty());
    }

    #[test]
    fn app_icon_cache_deduplicates_and_ignores_stale_results() {
        let mut tree = NestedTreemap::new(egui::Context::default());
        let groups = HashMap::from([
            ("a".into(), "one.exe".into()),
            ("b".into(), "one.exe".into()),
        ]);
        assert_eq!(tree.app_icon_paths(groups.clone()), ["one.exe"]);
        assert!(tree.app_icon_paths(groups).is_empty());
        tree.app_icon_paths(HashMap::from([("a".into(), "two.exe".into())]));
        let data = vec![u32::MAX; (crate::tray::APP_ICON_SIZE as usize).pow(2)];
        tree.accept_app_icons(vec![
            ("one.exe".into(), data.clone()),
            ("two.exe".into(), data),
        ]);
        let icons = tree.app_icons.borrow();
        assert!(!icons.pixels.contains_key("one.exe"));
        assert!(icons.pixels["two.exe"].is_some());
    }

    #[test]
    fn compact_disk_label_preserves_distinctive_tail_and_chinese() {
        assert_eq!(compact_disk_label("abc-024.mp4", 12, false), "abc-024.mp4");
        assert_eq!(compact_disk_label("abc-024.mp4", 8, false), "abc-024");
        assert_eq!(compact_disk_label("abc-024.mp4", 6, false), "ab…024");
        assert_eq!(compact_disk_label("abc-024.mp4", 5, false), "…024");
        assert_eq!(compact_disk_label("abc-024.mp4", 3, false), "024");
        for width in 3..=8 {
            assert_ne!(
                compact_disk_label("abc-024.mp4", width, false),
                compact_disk_label("abc-025.mp4", width, false),
                "width {width} must distinguish numbered siblings"
            );
        }
        assert_eq!(compact_disk_label("项目素材-024.mp4", 6, false), "项…024");
        assert_eq!(compact_disk_label("设计方案最终版.docx", 6, false), "设…版");
        assert_eq!(micro_disk_badge("abc-024.mp4", 9, 3), "024");
        assert_eq!(micro_disk_badge("readme.md", 7, 3), "7");
    }

    #[test]
    fn disk_overflow_strip_opens_list_drills_folder_and_prevents_accidental_delete() {
        let mut children = vec![
            leaf(r"C:\big-a.mp4", 500_000),
            leaf(r"C:\big-b.mp4", 300_000),
            Node {
                id: r"C:\tiny-dir".into(),
                label: "tiny-dir".into(),
                bytes: 20,
                children: vec![leaf(r"C:\tiny-dir\inner.bin", 20)],
            },
        ];
        for index in 0..4000 {
            children.push(leaf(&format!(r"C:\note-{index:04}.txt"), 10));
        }
        let total_bytes: u64 = children.iter().map(|c| c.bytes).sum();
        let root = Arc::new(Node {
            children,
            ..leaf(r"C:\", total_bytes)
        });

        let context = egui::Context::default();
        let mut tree = NestedTreemap::new(context.clone());
        tree.configure_disk(&Default::default());
        tree.set_root(root.clone());
        let (sender, _requests) = mpsc::channel();
        tree.sender = sender;
        let (_results, receiver) = mpsc::channel();
        tree.receiver = receiver;
        let _ = draw_tree(&mut tree, &context, Vec::new());

        let layout = treemap::layout_disk(
            &root,
            Rect {
                x: tree.bounds.left(),
                y: tree.bounds.top(),
                width: tree.bounds.width(),
                height: tree.bounds.height(),
            },
            DiskLayoutOptions::default(),
        );
        assert_eq!(layout.overflows.len(), 1);
        let strip_rect = layout.primitives[layout.overflows[0].primitive_index].rect;
        let strip_center = egui::pos2(
            strip_rect.x + strip_rect.width * 0.5,
            strip_rect.y + strip_rect.height * 0.5,
        );
        let batch = LayoutBatch::from(layout);
        tree.primitives = Arc::new(batch.primitives);
        tree.disk_meta = Arc::new(batch.disk_meta);
        tree.disk_overflows = Arc::new(batch.disk_overflows);
        tree.selected = Some(r"C:\big-a.mp4".into());

        // Primary-clicking the overflow strip opens the virtualized drawer without overlapping bounds
        // and clears any previously selected real file.
        let full_width = tree.bounds.width();
        for pressed in [true, false] {
            let _ = draw_tree(
                &mut tree,
                &context,
                vec![
                    egui::Event::PointerMoved(strip_center),
                    egui::Event::PointerButton {
                        pos: strip_center,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert!(tree.selected.is_none());
        assert!(tree.active_overflow.is_some());
        let _ = draw_tree(&mut tree, &context, Vec::new());
        assert!(
            tree.bounds.width() < full_width - 100.0,
            "drawer must live outside D2D canvas bounds"
        );

        // Right-clicking the overflow strip clears selected so it can never delete a real file.
        tree.active_overflow = None;
        tree.selected = Some(r"C:\big-a.mp4".into());
        let right_click_context = egui::Context::default();
        let _ = draw_tree(&mut tree, &right_click_context, Vec::new());
        for pressed in [true, false] {
            let (_, events) = draw_tree(
                &mut tree,
                &right_click_context,
                vec![
                    egui::Event::PointerMoved(strip_center),
                    egui::Event::PointerButton {
                        pos: strip_center,
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            assert!(!events.iter().any(|event| matches!(
                event,
                TreemapEvent::FileAction(crate::FileToolsAction::Recycle { .. })
            )));
        }
        assert!(tree.selected.is_none());
        assert!(tree.context_overflow.is_some());

        // Drilling a folder listed inside the overflow drawer resolves exact hierarchy without scanning.
        let overflow = tree.disk_overflows[0].clone();
        let tiny_dir_child_index = overflow.items.get(0).unwrap();
        let drilled = tree
            .navigate_from_indices(&overflow.parent_path, tiny_dir_child_index)
            .expect("tiny-dir must be drillable");
        assert_eq!(drilled, r"C:\tiny-dir");
        assert_eq!(tree.path, [r"C:\tiny-dir"]);
        assert!(tree.active_overflow.is_none());
        assert!(Arc::ptr_eq(tree.root.as_ref().unwrap(), &root));
    }

    #[test]
    fn directory_navigation_helpers_share_path_and_advance_version() {
        let mut tree = NestedTreemap::new(egui::Context::default());
        tree.configure_disk(&Default::default());
        let root = Arc::new(Node {
            children: vec![
                Node {
                    children: vec![
                        Node {
                            children: vec![leaf("deep.bin", 40)],
                            ..leaf("sub_a", 40)
                        },
                        Node {
                            children: vec![leaf("other.bin", 30)],
                            ..leaf("sub_b", 30)
                        },
                        leaf("note.txt", 10),
                    ],
                    ..leaf("alpha", 80)
                },
                Node {
                    children: vec![leaf("beta.bin", 20)],
                    ..leaf("beta", 20)
                },
            ],
            ..leaf(r"C:\", 100)
        });
        tree.set_root(root);
        let v0 = tree.nav_version();
        assert_eq!(tree.current_path(), Some(r"C:\"));
        assert!(tree.parent_node().is_none());
        assert_eq!(tree.nav_breadcrumbs(), vec![(0, r"C:\")]);

        assert!(tree.navigate_into_child(0));
        assert!(tree.nav_version() > v0);
        assert_eq!(tree.current_path(), Some("alpha"));
        assert_eq!(tree.parent_node().map(|n| n.id.as_str()), Some(r"C:\"));

        // Leaf child cannot be drilled into.
        assert!(!tree.navigate_into_child(2));
        assert_eq!(tree.current_path(), Some("alpha"));

        assert!(tree.navigate_into_child(0));
        assert_eq!(tree.current_path(), Some("sub_a"));
        assert_eq!(
            tree.nav_breadcrumbs(),
            vec![(0, r"C:\"), (1, "alpha"), (2, "sub_a")]
        );

        // Switching sibling replaces only the leaf segment of path.
        assert!(tree.navigate_to_sibling(1));
        assert_eq!(tree.current_path(), Some("sub_b"));
        assert_eq!(tree.parent_node().map(|n| n.id.as_str()), Some("alpha"));

        // Navigating up and to root depth preserves cached root.
        tree.navigate_up();
        assert_eq!(tree.current_path(), Some("alpha"));
        tree.navigate_to_depth(0);
        assert_eq!(tree.current_path(), Some(r"C:\"));
        assert!(tree.parent_node().is_none());
    }
}
