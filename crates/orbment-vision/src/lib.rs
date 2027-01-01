pub mod geometry;
pub use geometry::{CapturedImage, Point, Rect};
pub mod arrow_comment;
pub mod canvas_mark;
pub mod capture_overlay;
pub mod desktop_toolbar;
pub mod global_mouse;
pub mod long_shot;
pub mod ocr_onnx;
pub mod pin_text_select;
pub mod pin_window;
mod privacy;
pub mod recorder;
pub mod save_template;
pub mod shell_menu;

use anyhow::{Result, ensure};
pub use capture_overlay::CaptureTextKind;
use capture_overlay::{
    CaptureAction, CaptureAndPinWindows, CaptureEvent, RecordingHud, SelectionShape,
};
use desktop_toolbar::{DesktopToolbar, ToolbarAction};
use orbment_core::{config::VisionConfig, ocr::OcrResult};
use orbment_ui::D2dContext;
pub use pin_window::PinInfo;
pub const PIN_ACTION_ADD_TO_COLLAGE: &str = "vision.add_to_collage";
use pin_window::{PinEvent, PinManager};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PinHistoryEntry {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub image_path: Option<PathBuf>,
    pub bounds: Rect,
    pub is_active: bool,
    pub created_at: String,
    pub closed_at: Option<String>,
}

#[derive(Clone, Debug)]
pub enum VisionEvent {
    LongshotRegion(Rect),
    CaptureReady {
        image: CapturedImage,
        rect: Rect,
        action: CaptureAction,
    },
    CaptureCancelled,
    CaptureTextCopied {
        text: String,
        kind: CaptureTextKind,
    },
    PinClosed(String),
    PinAction {
        id: String,
        action: String,
    },
    Action(String),
    RecordBegin {
        region: Rect,
        system_audio: bool,
        microphone: bool,
        encode_format: u32,
    },
    RecordPause(bool),
    RecordStop,
    RecordCancel,
    Error(String),
}

/// UI-thread owner. Capturers and UIA use separate MTA workers; UI resources stay on this thread.
pub struct VisionService {
    graphics: Rc<D2dContext>,
    pins: PinManager,
    capture: Option<CaptureAndPinWindows>,
    preview: Option<CaptureAndPinWindows>,
    toolbar: Option<DesktopToolbar>,
    recording_hud: Option<RecordingHud>,
    config: VisionConfig,
    wake: Option<isize>,
    excluded: bool,
}
impl VisionService {
    pub fn new(data_dir: &Path, graphics: Rc<D2dContext>) -> Result<Self> {
        Ok(Self {
            pins: PinManager::new(data_dir, graphics.clone())?,
            graphics,
            capture: None,
            preview: None,
            toolbar: None,
            recording_hud: None,
            config: VisionConfig::default(),
            wake: None,
            excluded: false,
        })
    }
    pub fn set_privacy_ocr(&mut self, engine: Option<Arc<ocr_onnx::OnnxOcr>>, smart: bool) {
        let reader = PrivacyReader { engine, smart };
        if let Some(capture) = &mut self.capture {
            capture.set_privacy_ocr(reader.clone());
        }
        self.pins.set_privacy_ocr(reader);
    }
    pub fn configure(&mut self, config: &VisionConfig) -> Result<()> {
        self.config = config.clone();
        self.pins.configure(config)?;
        self.configure_toolbar(config.desktop_toolbar_mode as u8)
    }
    pub fn capture(&self, rect: Rect) -> Result<CapturedImage> {
        capture_overlay::capture_rect(rect)
    }
    pub fn begin_longshot_selection(&mut self) -> Result<()> {
        self.begin_capture()?;
        if let Some(capture) = &mut self.capture {
            capture.select_for_longshot();
        }
        Ok(())
    }
    pub fn begin_capture(&mut self) -> Result<()> {
        ensure!(self.capture.is_none(), "Capture selection is already open");
        self.preview = None;
        let mut ignore = self.pins.handles();
        if let Some(toolbar) = &self.toolbar {
            ignore.push(toolbar.hwnd().0 as isize);
        }
        if let Some(hud) = &self.recording_hud {
            ignore.extend(hud.handles());
        }
        let mut capture = CaptureAndPinWindows::capture(self.graphics.clone(), &ignore)?;
        if let Some(wake) = self.wake {
            capture.set_wake_hwnd(wake);
        }
        let config = &self.config.screenshot;
        if config.ratio > 0.0 {
            capture.set_shape(SelectionShape::Ratio {
                width: config.ratio as f64,
                height: 1.0,
            });
        } else if config.enable_round_rect || config.select_mode == "RoundRect" {
            capture.set_shape(SelectionShape::Rounded { radius: 12.0 });
        } else if matches!(config.select_mode.as_str(), "Polygon" | "Freehand") {
            capture.set_shape(SelectionShape::Polygon(Vec::new()));
        }
        capture.set_privacy_ocr(self.pins.privacy_ocr.clone());
        capture.configure(config);
        capture.configure_mark(&self.config.mark);
        self.capture = Some(capture);
        Ok(())
    }
    pub fn set_selection_shape(&mut self, shape: SelectionShape) -> Result<()> {
        self.capture
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("No active capture"))?
            .set_shape(shape);
        Ok(())
    }
    pub fn finish_active_capture_as_pin(&mut self) -> Result<bool> {
        match &mut self.capture {
            Some(capture) => capture.finish_as_pin(),
            None => Ok(false),
        }
    }
    pub fn open_recording_hud(
        &mut self,
        region: Rect,
        system_audio: bool,
        microphone: bool,
        encode_format: u32,
    ) -> Result<()> {
        ensure!(
            self.recording_hud.is_none(),
            "Recording controls are already open"
        );
        self.close_capture();
        self.recording_hud = Some(RecordingHud::new(
            region,
            system_audio,
            microphone,
            encode_format,
            self.wake,
        )?);
        Ok(())
    }
    pub fn set_recording_active(&mut self, active: bool) {
        if let Some(hud) = &mut self.recording_hud {
            hud.set_active(active);
        }
    }
    pub fn close_recording_hud(&mut self) {
        self.recording_hud = None;
    }
    pub fn has_recording_hud(&self) -> bool {
        self.recording_hud.is_some()
    }
    pub fn close_capture(&mut self) {
        self.capture = None;
        self.preview = None;
    }
    pub fn has_active_capture(&self) -> bool {
        self.capture.is_some() || self.preview.is_some()
    }
    pub fn image_ui_visible(&self) -> bool {
        self.has_active_capture() || self.has_recording_hud() || self.pins.any_visible(true)
    }
    pub fn has_hidden_pins(&self) -> bool {
        self.pins.any_visible(false)
    }
    pub fn hidden_pins(&self) -> Vec<PinInfo> {
        self.pins
            .list()
            .into_iter()
            .filter(|pin| !pin.visible)
            .collect()
    }
    pub fn gesture_preview(&mut self, rect: Option<Rect>) -> Result<()> {
        let Some(rect) = rect else {
            self.preview = None;
            return Ok(());
        };
        if self.preview.is_none() {
            self.preview = Some(CaptureAndPinWindows::passive_capture(
                self.graphics.clone(),
                &self.pins.handles(),
            )?);
        }
        if let Some(preview) = &mut self.preview {
            preview.preview(rect);
        }
        Ok(())
    }
    pub fn pin_image(&mut self, image: CapturedImage, position: Point) -> Result<String> {
        let id = self.pins.image_pin(image, position)?;
        self.pins.set_capture_excluded(self.excluded)?;
        Ok(id)
    }
    pub fn pin_text(&mut self, text: String, html: bool, position: Point) -> Result<String> {
        let id = self.pins.text_pin(text, html, position)?;
        self.pins.set_capture_excluded(self.excluded)?;
        Ok(id)
    }
    pub fn pin_color(&mut self, rgb: [u8; 3], position: Point) -> Result<String> {
        let id = self.pins.color_pin(rgb, position)?;
        self.pins.set_capture_excluded(self.excluded)?;
        Ok(id)
    }
    pub fn pin_window(
        &mut self,
        hwnd: isize,
        roi: Option<Rect>,
        position: Point,
    ) -> Result<String> {
        let id = self.pins.window_pin(hwnd, roi, position)?;
        self.pins.set_capture_excluded(self.excluded)?;
        Ok(id)
    }
    pub fn list_pins(&self) -> Vec<PinInfo> {
        self.pins.list()
    }
    pub fn pin_history_revision(&self) -> u64 {
        self.pins.history_revision()
    }
    pub fn pin_history(&self) -> Result<Vec<PinHistoryEntry>> {
        self.pins.history()
    }
    pub fn restore_pin_by_id(&mut self, id: &str) -> Result<String> {
        let id = self.pins.restore_by_id(id)?;
        self.pins.set_capture_excluded(self.excluded)?;
        Ok(id)
    }
    pub fn delete_pin_history(&mut self, id: &str) -> Result<()> {
        self.pins.delete_history(id)
    }
    pub fn close_all_pins(&mut self) -> Result<()> {
        self.pins.close_all()
    }
    pub fn close_pin(&mut self, id: &str) -> Result<()> {
        self.pins.close(id)
    }
    pub fn restore(&mut self) -> Result<usize> {
        let count = self.pins.restore()?;
        self.pins.set_capture_excluded(self.excluded)?;
        Ok(count)
    }
    pub fn restore_last(&mut self) -> Result<Option<String>> {
        let id = self.pins.restore_last()?;
        self.pins.set_capture_excluded(self.excluded)?;
        Ok(id)
    }
    pub fn set_pin_group(&mut self, id: &str, group: &str) -> Result<()> {
        self.pins.set_group(id, group)
    }
    pub fn show_pins(&mut self, group: Option<&str>, visible: bool) -> Result<()> {
        self.pins.show_group(group, visible)
    }
    pub fn set_pin_visible(&mut self, id: &str, visible: bool) -> Result<()> {
        self.pins.set_visible(id, visible)
    }
    pub fn show_hidden_pins(&mut self) -> Result<usize> {
        let ids: Vec<String> = self.hidden_pins().into_iter().map(|pin| pin.id).collect();
        let mut restored = 0;
        let mut first_error = None;
        for id in ids {
            match self.pins.set_visible(&id, true) {
                Ok(()) => restored += 1,
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(restored)
    }
    pub fn set_pin_controls(
        &mut self,
        id: &str,
        topmost: bool,
        locked: bool,
        penetrate: bool,
        thumbnail: bool,
        opacity: f64,
    ) -> Result<()> {
        self.pins
            .set_controls(id, topmost, locked, penetrate, thumbnail, opacity)
    }
    pub fn pin_visible_scene_revision(&self, id: &str) -> Result<Option<u64>> {
        self.pins.visible_scene_revision(id)
    }
    pub fn set_pin_ocr_for_scene(
        &mut self,
        id: &str,
        result: OcrResult,
        scene: Option<u64>,
    ) -> Result<()> {
        self.pins.set_ocr_for_scene(id, result, scene)
    }
    pub fn set_pin_ocr(&mut self, id: &str, result: OcrResult) -> Result<()> {
        self.pins.set_ocr(id, result)
    }
    pub fn set_pin_scene(&mut self, id: &str, scene: canvas_mark::Scene) -> Result<()> {
        self.pins.set_scene(id, scene)
    }
    pub fn pin_image_data(&self, id: &str) -> Result<CapturedImage> {
        self.pins.image(id)
    }
    pub fn pin_ocr_image_data(&self, id: &str) -> Result<CapturedImage> {
        self.pins.ocr_image(id)
    }
    pub fn pin_image_revision(&self, id: &str) -> Result<u64> {
        self.pins.image_revision(id)
    }
    pub fn pin_window_handle(&self, id: &str) -> Result<isize> {
        self.pins.window_handle(id)
    }
    pub fn hide_pin_for_save(&self, id: &str) -> Result<pin_window::PinVisibilityGuard> {
        self.pins.hide_for_save(id)
    }
    pub fn replace_pin_image(&mut self, id: &str, image: CapturedImage) -> Result<()> {
        self.pins.replace_image(id, image)
    }
    pub fn pin_bounds(&self, id: &str) -> Result<Rect> {
        self.pins.bounds(id)
    }
    pub fn begin_pin_annotation(&mut self, id: &str) -> Result<()> {
        self.pins.begin_annotation(id)
    }
    pub fn save_pin(&mut self, id: &str, directory: &Path) -> Result<PathBuf> {
        self.pins.save(id, directory)
    }
    pub fn configure_toolbar(&mut self, mode: u8) -> Result<()> {
        if mode == 2 {
            self.toolbar = None;
            return Ok(());
        }
        if let Some(toolbar) = &mut self.toolbar {
            toolbar.configure(mode)?;
        } else {
            let mut toolbar = DesktopToolbar::new(mode)?;
            if let Some(wake) = self.wake {
                toolbar.set_wake_hwnd(wake);
            }
            self.toolbar = Some(toolbar);
        }
        Ok(())
    }
    pub fn cleanup_shell_menu(&self) -> Result<()> {
        shell_menu::cleanup()
    }
    pub fn set_wake_hwnd(&mut self, hwnd: isize) {
        self.wake = Some(hwnd);
        self.pins.set_wake_hwnd(hwnd);
        if let Some(capture) = &mut self.capture {
            capture.set_wake_hwnd(hwnd);
        }
        if let Some(toolbar) = &mut self.toolbar {
            toolbar.set_wake_hwnd(hwnd);
        }
        if let Some(hud) = &mut self.recording_hud {
            hud.set_wake_hwnd(hwnd);
        }
    }
    pub fn set_capture_excluded(&mut self, excluded: bool) -> Result<()> {
        self.pins.set_capture_excluded(excluded)?;
        self.excluded = excluded;
        Ok(())
    }
    pub fn rebuild_graphics(&mut self, graphics: Rc<D2dContext>) -> Result<()> {
        self.close_capture();
        self.graphics = graphics.clone();
        self.pins.rebuild_graphics(graphics)
    }
    pub fn poll(&mut self) -> Vec<VisionEvent> {
        let mut events = Vec::new();
        if let Some(capture) = &mut self.capture {
            for event in capture.poll() {
                events.push(match event {
                    CaptureEvent::Selected {
                        image,
                        rect,
                        action,
                    } => VisionEvent::CaptureReady {
                        image,
                        rect,
                        action,
                    },
                    CaptureEvent::LongshotRegion(rect) => VisionEvent::LongshotRegion(rect),
                    CaptureEvent::Cancelled => VisionEvent::CaptureCancelled,
                    CaptureEvent::TextCopied { text, kind } => {
                        VisionEvent::CaptureTextCopied { text, kind }
                    }
                    CaptureEvent::Error(error) => VisionEvent::Error(error),
                });
            }
            if capture.finished() {
                self.capture = None;
            }
        }
        if let Some(hud) = &mut self.recording_hud {
            events.extend(hud.poll());
            if hud.closed() {
                self.recording_hud = None;
            }
        }
        for event in self.pins.poll() {
            events.push(match event {
                PinEvent::Closed(id) => VisionEvent::PinClosed(id),
                PinEvent::Action { id, action } => VisionEvent::PinAction { id, action },
                PinEvent::Error(error) => VisionEvent::Error(error),
            });
        }
        let toolbar_events = self
            .toolbar
            .as_mut()
            .map(|toolbar| toolbar.poll())
            .unwrap_or_default();
        for event in toolbar_events {
            let result = match event {
                ToolbarAction::Capture => self.begin_capture(),
                ToolbarAction::Restore => self.restore_last().map(|_| ()),
                ToolbarAction::Record => {
                    events.push(VisionEvent::Action("vision.record_start".into()));
                    Ok(())
                }
                ToolbarAction::TogglePins => {
                    let visible = !self.pins.any_visible(true);
                    self.pins.show_group(None, visible)
                }
            };
            if let Err(error) = result {
                events.push(VisionEvent::Error(error.to_string()));
            }
        }
        events
    }
    pub fn cleanup(&mut self) -> Result<()> {
        self.close_capture();
        self.close_recording_hud();
        self.toolbar = None;
        self.pins.shutdown()
    }
}

/// Native Save As, shared by capture results and annotated pins. Cancellation is
/// an ordinary outcome; overwrite confirmation belongs to the shell dialog.
pub fn save_image_dialog(
    owner: windows::Win32::Foundation::HWND,
    image: &CapturedImage,
) -> Result<Option<PathBuf>> {
    use windows::{
        Win32::{
            Foundation::ERROR_CANCELLED,
            System::{
                Com::{
                    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance,
                    CoInitializeEx, CoTaskMemFree, CoUninitialize,
                },
                SystemInformation::GetLocalTime,
            },
            UI::Shell::{
                Common::COMDLG_FILTERSPEC, FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT,
                FOS_PATHMUSTEXIST, FOS_STRICTFILETYPES, FileSaveDialog, IFileSaveDialog,
                SIGDN_FILESYSPATH,
            },
        },
        core::{HRESULT, PCWSTR, w},
    };
    image.validate()?;
    struct DialogApartment;
    impl Drop for DialogApartment {
        fn drop(&mut self) {
            unsafe {
                CoUninitialize();
            }
        }
    }
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _apartment = DialogApartment;
        let dialog: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(
            dialog.GetOptions()?
                | FOS_FORCEFILESYSTEM
                | FOS_OVERWRITEPROMPT
                | FOS_PATHMUSTEXIST
                | FOS_STRICTFILETYPES,
        )?;
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
            pszName: w!("PNG 图片 (*.png)"),
            pszSpec: w!("*.png"),
        }])?;
        dialog.SetDefaultExtension(w!("png"))?;
        let now = GetLocalTime();
        let filename = capture_overlay::wide(&format!(
            "Orbment_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}.png",
            now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond
        ));
        dialog.SetFileName(PCWSTR(filename.as_ptr()))?;
        if let Err(error) = dialog.Show((!owner.is_invalid()).then_some(owner)) {
            if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(error.into());
        }
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let decoded = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        let path = PathBuf::from(decoded?);
        image.save_png(&path)?;
        Ok(Some(path))
    }
}

const PRIVACY_MOSAIC_STRENGTH: f64 = 12.0;
use orbment_core::config::VisionPrivacyMaskConfig;
pub(crate) use privacy::PrivacyRegion as PrivacyMaskRegion;
pub(crate) const PRIVACY_NOTICE_DURATION_MS: u32 = 2500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrivacyNotice {
    Preview,
    Detecting,
    TouchUp,
    Miss,
    Empty,
    Failed,
}

impl PrivacyNotice {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Preview => "仅预览原图 · 导出仍遮挡 · Esc 恢复",
            Self::Detecting => "正在识别隐私…",
            Self::TouchUp => "点按补遮 · 拖动框选 · Esc 退出",
            Self::Miss => "此处没识别到，请直接拖框",
            Self::Empty => "未自动识别到，仍可能有遗漏 · 点按或拖框补遮",
            Self::Failed => "本地识别失败，请手动遮挡",
        }
    }
}

pub(crate) struct PrivacyResult {
    id: u64,
    outcome: Result<PrivacyScan>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrivacyApply {
    Ignored,
    Stale,
    Applied(usize),
    Empty,
    Failed,
}

struct PrivacyInFlight<S> {
    id: u64,
    snapshot: S,
    image_size: (u32, u32),
    offset: Point,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

type PrivacyTask = Box<dyn FnOnce() -> Result<PrivacyScan> + Send>;
type PrivacyWake = Box<dyn FnOnce() + Send>;

struct PrivacyJob {
    id: u64,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    tx: std::sync::mpsc::Sender<PrivacyResult>,
    run: PrivacyTask,
    wake: Option<PrivacyWake>,
}

struct PrivacyWorkerState {
    running: bool,
    pending: Option<PrivacyJob>,
}

struct PrivacyWorker {
    state: Arc<std::sync::Mutex<PrivacyWorkerState>>,
}

impl PrivacyWorker {
    fn new() -> Self {
        Self {
            state: Arc::new(std::sync::Mutex::new(PrivacyWorkerState {
                running: false,
                pending: None,
            })),
        }
    }

    fn lock_state(
        state: &std::sync::Mutex<PrivacyWorkerState>,
    ) -> std::sync::MutexGuard<'_, PrivacyWorkerState> {
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn clear_pending(&self) {
        let dropped = {
            let mut state = Self::lock_state(&self.state);
            state.pending.take()
        };
        if let Some(job) = dropped {
            job.cancelled
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    fn submit(&self, job: PrivacyJob) -> std::io::Result<()> {
        let (need_spawn, replaced) = {
            let mut state = Self::lock_state(&self.state);
            let replaced = state.pending.replace(job);
            if state.running {
                (false, replaced)
            } else {
                state.running = true;
                (true, replaced)
            }
        };
        if let Some(old) = replaced {
            old.cancelled
                .store(true, std::sync::atomic::Ordering::Release);
        }
        if !need_spawn {
            return Ok(());
        }

        let shared = Arc::clone(&self.state);
        let spawn_result = std::thread::Builder::new()
            .name("orbment-privacy".into())
            .spawn(move || Self::run_loop(shared));
        if let Err(error) = spawn_result {
            let dropped = {
                let mut state = Self::lock_state(&self.state);
                state.running = false;
                state.pending.take()
            };
            drop(dropped);
            return Err(error);
        }
        Ok(())
    }

    fn run_loop(shared: Arc<std::sync::Mutex<PrivacyWorkerState>>) {
        use std::sync::atomic::Ordering;

        struct RunningGuard<'a> {
            state: &'a std::sync::Mutex<PrivacyWorkerState>,
            active: bool,
        }

        impl Drop for RunningGuard<'_> {
            fn drop(&mut self) {
                if !self.active {
                    return;
                }
                let dropped = {
                    let mut state = PrivacyWorker::lock_state(self.state);
                    state.running = false;
                    state.pending.take()
                };
                drop(dropped);
            }
        }

        let mut guard = RunningGuard {
            state: &shared,
            active: true,
        };
        loop {
            let job = {
                let mut state = Self::lock_state(&shared);
                let Some(job) = state.pending.take() else {
                    state.running = false;
                    guard.active = false;
                    break;
                };
                job
            };
            let PrivacyJob {
                id,
                cancelled,
                tx,
                run,
                wake,
            } = job;
            if cancelled.load(Ordering::Acquire) {
                continue;
            }
            let outcome = run();
            if cancelled.load(Ordering::Acquire) {
                continue;
            }
            if tx.send(PrivacyResult { id, outcome }).is_err() || cancelled.load(Ordering::Acquire)
            {
                continue;
            }
            if let Some(wake) = wake {
                wake();
            }
        }
    }

    #[cfg(test)]
    fn is_running(&self) -> bool {
        Self::lock_state(&self.state).running
    }
}

fn wake_privacy_window(wake_hwnd: isize, message: u32) {
    use windows::Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        UI::WindowsAndMessaging::PostMessageW,
    };

    unsafe {
        let _ = PostMessageW(
            Some(HWND(wake_hwnd as *mut _)),
            message,
            WPARAM(0),
            LPARAM(0),
        );
    }
}

fn window_wake(wake_hwnd: isize, message: u32) -> Option<PrivacyWake> {
    if wake_hwnd == 0 {
        return None;
    }
    Some(Box::new(move || wake_privacy_window(wake_hwnd, message)))
}

#[derive(Default, Debug)]
pub(crate) struct PrivacyScan {
    automatic: Vec<PrivacyMaskRegion>,
    targets: Vec<PrivacyMaskRegion>,
}

#[derive(Default)]
struct TouchUp {
    targets: Vec<PrivacyMaskRegion>,
    size: (u32, u32),
    offset: Point,
}

impl TouchUp {
    // A second, vertically distinct portrait confirms this is an avatar column,
    // not two overlapping guesses for the same icon.
    fn in_avatar_column(&self, point: Point) -> bool {
        let mut first: Option<Rect> = None;
        for target in self.targets.iter().filter(|r| r.avatar) {
            let b = target.bounds;
            // Inline reply icons sit in the text column. They must not prevent
            // tapping a nickname at the same x coordinate on another line.
            let edge = b.x.min(f64::from(self.size.0) - b.x - b.width);
            if edge > b.width || point.x < b.x || point.x > b.x + b.width {
                continue;
            }
            if let Some(a) = first {
                if (a.y - b.y).abs() >= a.height.max(b.height) * 0.8
                    && (a.x - b.x).abs() <= a.width * 0.30
                    && (0.7..=1.4).contains(&(b.width / a.width))
                {
                    return true;
                }
            } else {
                first = Some(b);
            }
        }
        false
    }

    fn pick(&self, point: Point) -> Option<PrivacyMaskRegion> {
        // A true portrait hit wins even when an OCR line was queued first.
        if let Some(hit) = self
            .targets
            .iter()
            .find(|m| m.avatar && m.bounds.contains(point))
        {
            return Some(*hit);
        }
        let portrait_only = self.in_avatar_column(point);
        let mut best = None;
        let mut distance = f64::INFINITY;
        for candidate in &self.targets {
            if portrait_only && !candidate.avatar {
                continue;
            }
            let b = candidate.bounds;
            let dx = (b.x - point.x).max(point.x - b.x - b.width).max(0.);
            let dy = (b.y - point.y).max(point.y - b.y - b.height).max(0.);
            let d = dx * dx + dy * dy;
            if d < distance && d <= (b.height * 0.30).clamp(3., 10.).powi(2) {
                best = Some(*candidate);
                distance = d;
                if d == 0. {
                    break;
                }
            }
        }
        best
    }
}

impl<S> PrivacySession<S> {
    fn with_engine(reader: PrivacyReader) -> Self {
        let mut session = Self::default();
        session.reader = reader;
        session
    }
    fn touchup_mark(
        &self,
        first: Point,
        last: Point,
    ) -> Option<(canvas_mark::MarkKind, canvas_mark::MarkStyle)> {
        let touch = &self.touch;
        let local = |p: Point| Point {
            x: p.x - touch.offset.x,
            y: p.y - touch.offset.y,
        };
        let a = local(first);
        let b = local(last);
        let bounds = Rect::from_points(a, b);
        let region = if bounds.width.max(bounds.height) <= 4. {
            touch.pick(a)?
        } else {
            PrivacyMaskRegion {
                bounds,
                avatar: false,
            }
        };
        privacy_mark(region, &self.styles, touch.size, touch.offset)
    }
    fn tap_pixels(
        &self,
        first: Point,
        last: Point,
        source: &CapturedImage,
        source_origin: Point,
    ) -> Option<(canvas_mark::MarkKind, canvas_mark::MarkStyle)> {
        if (first.x - last.x).abs().max((first.y - last.y).abs()) > 4. {
            return None;
        }
        let local = Point {
            x: first.x - source_origin.x,
            y: first.y - source_origin.y,
        };
        let mut found = privacy::at_point(source, local)?;
        let tap = Point {
            x: first.x - self.touch.offset.x,
            y: first.y - self.touch.offset.y,
        };
        if !found.avatar && self.touch.in_avatar_column(tap) {
            return None;
        }
        found.bounds.x += source_origin.x - self.touch.offset.x;
        found.bounds.y += source_origin.y - self.touch.offset.y;
        privacy_mark(found, &self.styles, self.touch.size, self.touch.offset)
    }
    fn end_touchup(&mut self) {
        self.touch = TouchUp::default();
        self.clear_transient_notice();
    }
}
#[derive(Clone, Default)]
pub(crate) struct PrivacyReader {
    engine: Option<Arc<ocr_onnx::OnnxOcr>>,
    smart: bool,
}

pub(crate) struct PrivacySession<S> {
    reader: PrivacyReader,
    touch: TouchUp,
    styles: VisionPrivacyMaskConfig,
    next_id: u64,
    in_flight: Option<PrivacyInFlight<S>>,
    tx: std::sync::mpsc::Sender<PrivacyResult>,
    rx: std::sync::mpsc::Receiver<PrivacyResult>,
    worker: PrivacyWorker,
    notice: Option<PrivacyNotice>,
}

impl<S> Default for PrivacySession<S> {
    fn default() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Self {
            reader: PrivacyReader::default(),
            touch: TouchUp::default(),
            styles: VisionPrivacyMaskConfig::default(),
            next_id: 0,
            in_flight: None,
            tx,
            rx,
            worker: PrivacyWorker::new(),
            notice: None,
        }
    }
}

impl<S> Drop for PrivacySession<S> {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl<S> PrivacySession<S> {
    pub(crate) fn is_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    pub(crate) fn set_notice(&mut self, notice: Option<PrivacyNotice>) {
        self.notice = notice;
    }

    pub(crate) fn clear_transient_notice(&mut self) -> bool {
        if matches!(
            self.notice,
            Some(
                PrivacyNotice::Empty
                    | PrivacyNotice::Failed
                    | PrivacyNotice::TouchUp
                    | PrivacyNotice::Miss
            )
        ) {
            self.notice = None;
            true
        } else {
            false
        }
    }

    pub(crate) fn cancel(&mut self) {
        if let Some(job) = self.in_flight.take() {
            job.cancelled
                .store(true, std::sync::atomic::Ordering::Release);
        }
        self.worker.clear_pending();
        if self.notice == Some(PrivacyNotice::Detecting) {
            self.notice = None;
        }
        while self.rx.try_recv().is_ok() {}
    }

    pub(crate) fn drain(&mut self) -> Vec<PrivacyResult> {
        let mut results = Vec::new();
        while let Ok(item) = self.rx.try_recv() {
            results.push(item);
        }
        results
    }

    #[cfg(test)]
    pub(crate) fn push_synthetic_result(&self, id: u64, outcome: Result<Vec<PrivacyMaskRegion>>) {
        let _ = self.tx.send(PrivacyResult {
            id,
            outcome: outcome.map(|automatic| PrivacyScan {
                automatic,
                ..Default::default()
            }),
        });
    }

    #[cfg(test)]
    fn worker_running(&self) -> bool {
        self.worker.is_running()
    }
}

impl<S: PartialEq> PrivacySession<S> {
    pub(crate) fn is_active_for(&self, snapshot: &S) -> bool {
        self.in_flight
            .as_ref()
            .is_some_and(|job| &job.snapshot == snapshot)
    }

    pub(crate) fn notice_for(&self, current: Option<&S>) -> Option<PrivacyNotice> {
        if self.notice == Some(PrivacyNotice::Detecting) {
            self.in_flight
                .as_ref()
                .is_some_and(|job| current == Some(&job.snapshot))
                .then_some(PrivacyNotice::Detecting)
        } else {
            self.notice
        }
    }

    fn start_job(
        &mut self,
        snapshot: S,
        image_size: (u32, u32),
        offset: Point,
    ) -> Option<(u64, Arc<std::sync::atomic::AtomicBool>)> {
        if self.is_active_for(&snapshot) {
            return None;
        }
        self.cancel();
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.in_flight = Some(PrivacyInFlight {
            id,
            snapshot,
            image_size,
            offset,
            cancelled: Arc::clone(&cancelled),
        });
        self.notice = Some(PrivacyNotice::Detecting);
        Some((id, cancelled))
    }

    fn begin_job<F>(
        &mut self,
        snapshot: S,
        image_size: (u32, u32),
        offset: Point,
        run: F,
        wake: Option<PrivacyWake>,
    ) -> Result<bool>
    where
        F: FnOnce() -> Result<PrivacyScan> + Send + 'static,
    {
        let Some((id, cancelled)) = self.start_job(snapshot, image_size, offset) else {
            return Ok(false);
        };
        let job = PrivacyJob {
            id,
            cancelled,
            tx: self.tx.clone(),
            run: Box::new(run),
            wake,
        };
        if let Err(error) = self.worker.submit(job) {
            self.in_flight = None;
            self.notice = Some(PrivacyNotice::Failed);
            return Err(error.into());
        }
        Ok(true)
    }

    pub(crate) fn begin(
        &mut self,
        snapshot: S,
        image: CapturedImage,
        offset: Point,
        wake_hwnd: isize,
        message: u32,
    ) -> Result<bool> {
        self.begin_with_words(snapshot, image, None, offset, wake_hwnd, message)
    }

    pub(crate) fn begin_with_words(
        &mut self,
        snapshot: S,
        image: CapturedImage,
        cached: Option<Arc<OcrResult>>,
        offset: Point,
        wake_hwnd: isize,
        message: u32,
    ) -> Result<bool> {
        let image_size = (image.width, image.height);
        let PrivacyReader { engine, smart } = self.reader.clone();
        self.begin_job(
            snapshot,
            image_size,
            offset,
            move || {
                // Stay on the worker. A confirmed Discord layout needs no model
                // load in smart mode. Other layouts keep the selected OCR path.
                if smart && let Some(result) = privacy::chat_masks(&image) {
                    return Ok(result);
                }
                // Only Windows words are cached by pin text selection. A detailed
                // privacy request must not silently reuse those lower-detail words.
                if let Some(engine) = engine {
                    let words =
                        engine.recognize_pixels(image.width, image.height, &image.pixels)?;
                    Ok(privacy::scan(&image, &words))
                } else if let Some(words) = cached {
                    Ok(privacy::scan(&image, &words))
                } else {
                    detect_privacy_local(&image)
                }
            },
            window_wake(wake_hwnd, message),
        )
    }

    #[cfg(test)]
    fn begin_with<F, W>(
        &mut self,
        snapshot: S,
        image_size: (u32, u32),
        offset: Point,
        run: F,
        wake: W,
    ) -> Result<bool>
    where
        F: FnOnce() -> Result<Vec<PrivacyMaskRegion>> + Send + 'static,
        W: FnOnce() + Send + 'static,
    {
        self.begin_job(
            snapshot,
            image_size,
            offset,
            move || {
                run().map(|automatic| PrivacyScan {
                    automatic,
                    ..Default::default()
                })
            },
            Some(Box::new(wake)),
        )
    }

    #[cfg(test)]
    pub(crate) fn begin_synthetic(
        &mut self,
        snapshot: S,
        image_size: (u32, u32),
        offset: Point,
    ) -> Option<u64> {
        self.start_job(snapshot, image_size, offset)
            .map(|(id, _)| id)
    }

    pub(crate) fn accept(
        &mut self,
        result: PrivacyResult,
        current: Option<&S>,
        scene: &mut canvas_mark::Scene,
    ) -> PrivacyApply {
        if self
            .in_flight
            .as_ref()
            .is_none_or(|job| job.id != result.id)
        {
            return PrivacyApply::Ignored;
        }
        let job = self.in_flight.take().expect("privacy job present");
        if current != Some(&job.snapshot) {
            job.cancelled
                .store(true, std::sync::atomic::Ordering::Release);
            if self.notice == Some(PrivacyNotice::Detecting) {
                self.notice = None;
            }
            return PrivacyApply::Stale;
        }
        self.touch = TouchUp {
            size: job.image_size,
            offset: job.offset,
            ..Default::default()
        };
        match result.outcome {
            Ok(PrivacyScan {
                automatic: regions,
                targets,
            }) => {
                self.touch.targets = targets;
                let inserted = apply_privacy_regions(
                    scene,
                    &regions,
                    job.image_size,
                    job.offset,
                    &self.styles,
                );
                if inserted > 0 {
                    self.notice = None;
                    PrivacyApply::Applied(inserted)
                } else {
                    self.notice = Some(PrivacyNotice::Empty);
                    PrivacyApply::Empty
                }
            }
            Err(_) => {
                self.notice = Some(PrivacyNotice::Failed);
                PrivacyApply::Failed
            }
        }
    }
}

fn detect_privacy_local(image: &CapturedImage) -> Result<PrivacyScan> {
    let ocr = orbment_core::ocr::WindowsNativeOcr::default().recognize_bgra_in_memory(
        image.width,
        image.height,
        &image.pixels,
    )?;
    Ok(crate::privacy::scan(image, &ocr))
}

fn privacy_mark(
    region: PrivacyMaskRegion,
    styles: &VisionPrivacyMaskConfig,
    image_size: (u32, u32),
    offset: Point,
) -> Option<(canvas_mark::MarkKind, canvas_mark::MarkStyle)> {
    if ![
        region.bounds.x,
        region.bounds.y,
        region.bounds.width,
        region.bounds.height,
    ]
    .iter()
    .all(|v| v.is_finite())
    {
        return None;
    }
    let clipped = region.bounds.intersection(Rect {
        x: 0.0,
        y: 0.0,
        width: f64::from(image_size.0),
        height: f64::from(image_size.1),
    })?;
    if clipped.width < 1.0 || clipped.height < 1.0 {
        return None;
    }
    let bounds = Rect {
        x: clipped.x + offset.x,
        y: clipped.y + offset.y,
        width: clipped.width,
        height: clipped.height,
    };
    let (style, color) = if region.avatar {
        (&styles.avatar_mode, &styles.avatar_color_argb)
    } else {
        (&styles.identity_mode, &styles.identity_color_argb)
    };
    // Detection results always cover the original pixels, including transparent
    // parts of a sticker. Only manual annotations may select a blur.
    let mode = canvas_mark::MosaicMode::from_config_key(style)
        .filter(|m| m.is_opaque_mask())
        .unwrap_or(canvas_mark::MosaicMode::Solid);
    let argb = u32::from_str_radix(color, 16).unwrap_or(0xff26594f) | 0xff00_0000;
    Some((
        canvas_mark::MarkKind::Mosaic {
            bounds,
            mode,
            strength: PRIVACY_MOSAIC_STRENGTH,
        },
        canvas_mark::MarkStyle {
            argb,
            ..Default::default()
        },
    ))
}

fn apply_privacy_regions(
    scene: &mut canvas_mark::Scene,
    regions: &[PrivacyMaskRegion],
    image_size: (u32, u32),
    offset: Point,
    styles: &VisionPrivacyMaskConfig,
) -> usize {
    scene.begin_edit();
    let mut inserted = 0;
    for &region in regions {
        if let Some((kind, style)) = privacy_mark(region, styles, image_size, offset) {
            scene.add_privacy(kind, style);
            inserted += 1;
        }
    }
    if inserted > 0 {
        scene.clear_selection();
    }
    scene.commit_edit();
    inserted
}

#[cfg(test)]
mod privacy_integration_tests {
    use super::*;
    use crate::canvas_mark::{MarkKind, MarkStyle, MosaicMode, Scene};

    #[test]
    fn privacy_regions_insert_independent_mosaics_with_single_batch_undo() {
        let mut scene = Scene::default();
        let mut session = PrivacySession::default();
        let id = session
            .begin_synthetic(1u64, (200, 120), Point::default())
            .expect("first job starts");
        // Duplicate trigger for the same snapshot is ignored.
        assert!(
            session
                .begin_synthetic(1u64, (200, 120), Point::default())
                .is_none()
        );
        assert_eq!(
            session.notice_for(Some(&1u64)),
            Some(PrivacyNotice::Detecting)
        );

        session.push_synthetic_result(
            id,
            Ok(vec![
                PrivacyMaskRegion {
                    bounds: Rect {
                        x: -4.0,
                        y: 10.0,
                        width: 44.0,
                        height: 40.0,
                    },
                    avatar: true,
                },
                PrivacyMaskRegion {
                    bounds: Rect {
                        x: 52.0,
                        y: 16.0,
                        width: 90.0,
                        height: 22.0,
                    },
                    avatar: false,
                },
                PrivacyMaskRegion {
                    bounds: Rect {
                        x: 300.0,
                        y: 10.0,
                        width: 20.0,
                        height: 20.0,
                    },
                    avatar: false,
                },
            ]),
        );
        let results = session.drain();
        assert_eq!(results.len(), 1);
        assert_eq!(
            session.accept(results.into_iter().next().unwrap(), Some(&1u64), &mut scene),
            PrivacyApply::Applied(2)
        );
        assert_eq!(session.notice_for(Some(&1u64)), None);
        assert_eq!(scene.marks().len(), 2);
        assert!(scene.selected().is_none());
        assert_eq!(
            scene.marks()[0].kind,
            MarkKind::Mosaic {
                bounds: Rect {
                    x: 0.0,
                    y: 10.0,
                    width: 40.0,
                    height: 40.0,
                },
                mode: MosaicMode::Sticker,
                strength: PRIVACY_MOSAIC_STRENGTH,
            }
        );
        assert_eq!(
            scene.marks()[1].kind,
            MarkKind::Mosaic {
                bounds: Rect {
                    x: 52.0,
                    y: 16.0,
                    width: 90.0,
                    height: 22.0,
                },
                mode: MosaicMode::Stripe,
                strength: PRIVACY_MOSAIC_STRENGTH,
            }
        );

        // One undo removes the whole batch at once; redo restores both.
        assert!(scene.undo());
        assert!(scene.marks().is_empty());
        assert!(scene.redo());
        assert_eq!(scene.marks().len(), 2);

        // Each inserted box can be selected, moved, and deleted independently.
        let avatar_id = scene.select(Point { x: 20.0, y: 25.0 }, 4.0).unwrap();
        assert_eq!(avatar_id, scene.marks()[0].id);
        scene.edit_selected(|mark| mark.translate(5.0, 3.0));
        assert_eq!(
            scene.mark(avatar_id).unwrap().bounds(),
            Rect {
                x: 5.0,
                y: 13.0,
                width: 40.0,
                height: 40.0,
            }
        );
        scene.delete_selected();
        assert_eq!(scene.marks().len(), 1);

        // Manual mosaic drawing still works normally afterwards.
        scene.add(
            MarkKind::Mosaic {
                bounds: Rect {
                    x: 10.0,
                    y: 70.0,
                    width: 50.0,
                    height: 20.0,
                },
                mode: MosaicMode::Pixel,
                strength: 8.0,
            },
            MarkStyle::default(),
        );
        assert_eq!(scene.marks().len(), 2);
    }

    #[test]
    fn privacy_session_rejects_stale_results_and_surfaces_empty_and_failed_notices() {
        let mut scene = Scene::default();
        let mut session = PrivacySession::default();
        let stale_id = session
            .begin_synthetic(10u64, (100, 100), Point::default())
            .unwrap();
        assert_eq!(session.notice_for(Some(&11u64)), None);
        session.push_synthetic_result(
            stale_id,
            Ok(vec![PrivacyMaskRegion {
                bounds: Rect {
                    x: 10.0,
                    y: 10.0,
                    width: 30.0,
                    height: 20.0,
                },
                avatar: false,
            }]),
        );
        let stale = session.drain().into_iter().next().unwrap();
        assert_eq!(
            session.accept(stale, Some(&11u64), &mut scene),
            PrivacyApply::Stale
        );
        assert!(scene.marks().is_empty());

        let empty_id = session
            .begin_synthetic(11u64, (100, 100), Point::default())
            .unwrap();
        session.push_synthetic_result(empty_id, Ok(Vec::new()));
        let empty = session.drain().into_iter().next().unwrap();
        assert_eq!(
            session.accept(empty, Some(&11u64), &mut scene),
            PrivacyApply::Empty
        );
        assert_eq!(session.notice_for(Some(&11u64)), Some(PrivacyNotice::Empty));
        assert!(session.clear_transient_notice());
        assert_eq!(session.notice_for(Some(&11u64)), None);

        let failed_id = session
            .begin_synthetic(12u64, (100, 100), Point::default())
            .unwrap();
        session.push_synthetic_result(failed_id, Err(anyhow::anyhow!("ocr failed")));
        let failed = session.drain().into_iter().next().unwrap();
        assert_eq!(
            session.accept(failed, Some(&12u64), &mut scene),
            PrivacyApply::Failed
        );
        assert_eq!(
            session.notice_for(Some(&12u64)),
            Some(PrivacyNotice::Failed)
        );
        assert!(session.clear_transient_notice());
    }

    struct DropFlag(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    fn sample_region(x: f64) -> PrivacyMaskRegion {
        PrivacyMaskRegion {
            bounds: Rect {
                x,
                y: 10.0,
                width: 30.0,
                height: 20.0,
            },
            avatar: false,
        }
    }

    fn wait_until(predicate: impl Fn() -> bool, context: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !predicate() {
            assert!(std::time::Instant::now() < deadline, "{context}");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn wait_idle<S>(session: &PrivacySession<S>) {
        wait_until(
            || !session.worker_running(),
            "privacy worker should exit when idle",
        );
    }

    #[test]
    fn privacy_worker_coalesces_pending_drops_stale_image_and_exits_idle() {
        use std::{
            sync::{
                Mutex,
                atomic::{AtomicBool, AtomicUsize, Ordering},
                mpsc,
            },
            time::Duration,
        };

        let mut scene = Scene::default();
        let mut session = PrivacySession::default();
        let active = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let executed = Arc::new(Mutex::new(Vec::new()));
        let (wake_tx, wake_rx) = mpsc::channel();

        let (started1_tx, started1_rx) = mpsc::channel();
        let (release1_tx, release1_rx) = mpsc::channel();
        let img1_dropped = Arc::new(AtomicBool::new(false));
        let img2_dropped = Arc::new(AtomicBool::new(false));
        let img3_dropped = Arc::new(AtomicBool::new(false));
        let dup_dropped = Arc::new(AtomicBool::new(false));

        let active1 = Arc::clone(&active);
        let max1 = Arc::clone(&max_concurrent);
        let executed1 = Arc::clone(&executed);
        let wake1 = wake_tx.clone();
        let flag1 = DropFlag(Arc::clone(&img1_dropped));
        assert!(
            session
                .begin_with(
                    1u64,
                    (120, 80),
                    Point::default(),
                    move || {
                        let _img = flag1;
                        let now = active1.fetch_add(1, Ordering::AcqRel) + 1;
                        max1.fetch_max(now, Ordering::AcqRel);
                        executed1.lock().unwrap().push(1u64);
                        let _ = started1_tx.send(());
                        let _ = release1_rx.recv();
                        active1.fetch_sub(1, Ordering::AcqRel);
                        Ok(vec![sample_region(10.0)])
                    },
                    move || {
                        let _ = wake1.send(1u64);
                    },
                )
                .unwrap()
        );
        started1_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("job 1 should start");

        // Job 2 queues behind job 1 without starting a second concurrent run.
        let executed2 = Arc::clone(&executed);
        let wake2 = wake_tx.clone();
        let flag2 = DropFlag(Arc::clone(&img2_dropped));
        assert!(
            session
                .begin_with(
                    2u64,
                    (120, 80),
                    Point::default(),
                    move || {
                        let _img = flag2;
                        executed2.lock().unwrap().push(2u64);
                        Ok(vec![sample_region(20.0)])
                    },
                    move || {
                        let _ = wake2.send(2u64);
                    },
                )
                .unwrap()
        );
        assert!(!img2_dropped.load(Ordering::Acquire));

        // Job 3 replaces pending job 2 and drops job 2's image immediately.
        let active3 = Arc::clone(&active);
        let max3 = Arc::clone(&max_concurrent);
        let executed3 = Arc::clone(&executed);
        let wake3 = wake_tx.clone();
        let flag3 = DropFlag(Arc::clone(&img3_dropped));
        assert!(
            session
                .begin_with(
                    3u64,
                    (120, 80),
                    Point::default(),
                    move || {
                        let _img = flag3;
                        let now = active3.fetch_add(1, Ordering::AcqRel) + 1;
                        max3.fetch_max(now, Ordering::AcqRel);
                        executed3.lock().unwrap().push(3u64);
                        active3.fetch_sub(1, Ordering::AcqRel);
                        Ok(vec![sample_region(30.0)])
                    },
                    move || {
                        let _ = wake3.send(3u64);
                    },
                )
                .unwrap()
        );
        assert!(img2_dropped.load(Ordering::Acquire));
        assert!(!img1_dropped.load(Ordering::Acquire));
        assert!(!img3_dropped.load(Ordering::Acquire));

        // Duplicate trigger for the latest pending snapshot is ignored and drops immediately.
        let dup_flag = DropFlag(Arc::clone(&dup_dropped));
        assert!(
            !session
                .begin_with(
                    3u64,
                    (120, 80),
                    Point::default(),
                    move || {
                        let _img = dup_flag;
                        Ok(Vec::new())
                    },
                    || {},
                )
                .unwrap()
        );
        assert!(dup_dropped.load(Ordering::Acquire));
        assert_eq!(
            session.notice_for(Some(&3u64)),
            Some(PrivacyNotice::Detecting)
        );

        let _ = release1_tx.send(());
        assert_eq!(
            wake_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("job 3 should wake"),
            3u64
        );
        assert!(wake_rx.try_recv().is_err());
        assert!(img1_dropped.load(Ordering::Acquire));
        assert!(img3_dropped.load(Ordering::Acquire));
        assert_eq!(max_concurrent.load(Ordering::Acquire), 1);
        assert_eq!(*executed.lock().unwrap(), vec![1u64, 3u64]);

        let results = session.drain();
        assert_eq!(results.len(), 1);
        assert_eq!(
            session.accept(results.into_iter().next().unwrap(), Some(&3u64), &mut scene),
            PrivacyApply::Applied(1)
        );
        assert_eq!(session.notice_for(Some(&3u64)), None);
        wait_idle(&session);

        // Next request starts a fresh on-demand worker and exits again once done.
        let wake4 = wake_tx;
        assert!(
            session
                .begin_with(
                    4u64,
                    (120, 80),
                    Point::default(),
                    || Ok(vec![sample_region(40.0)]),
                    move || {
                        let _ = wake4.send(4u64);
                    },
                )
                .unwrap()
        );
        assert_eq!(
            wake_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("job 4 should wake"),
            4u64
        );
        wait_idle(&session);
    }

    #[test]
    fn privacy_cancel_and_drop_release_pending_and_suppress_writeback() {
        use std::{
            sync::{
                atomic::{AtomicBool, Ordering},
                mpsc,
            },
            time::Duration,
        };

        // Cancel clears pending image immediately and suppresses running job writeback.
        let mut session = PrivacySession::default();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let pending_dropped = Arc::new(AtomicBool::new(false));
        let pending_ran = Arc::new(AtomicBool::new(false));
        let woke = Arc::new(AtomicBool::new(false));

        let woke1 = Arc::clone(&woke);
        assert!(
            session
                .begin_with(
                    1u64,
                    (100, 100),
                    Point::default(),
                    move || {
                        let _ = started_tx.send(());
                        let _ = release_rx.recv();
                        Ok(vec![sample_region(10.0)])
                    },
                    move || {
                        woke1.store(true, Ordering::Release);
                    },
                )
                .unwrap()
        );
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("running job should start");

        let flag = DropFlag(Arc::clone(&pending_dropped));
        let ran = Arc::clone(&pending_ran);
        let woke2 = Arc::clone(&woke);
        assert!(
            session
                .begin_with(
                    2u64,
                    (100, 100),
                    Point::default(),
                    move || {
                        let _img = flag;
                        ran.store(true, Ordering::Release);
                        Ok(vec![sample_region(20.0)])
                    },
                    move || {
                        woke2.store(true, Ordering::Release);
                    },
                )
                .unwrap()
        );

        session.cancel();
        assert!(pending_dropped.load(Ordering::Acquire));
        assert!(!session.is_in_flight());
        assert_eq!(session.notice_for(Some(&2u64)), None);

        let _ = release_tx.send(());
        wait_idle(&session);
        assert!(!pending_ran.load(Ordering::Acquire));
        assert!(!woke.load(Ordering::Acquire));
        assert!(session.drain().is_empty());

        // Drop does not block UI, drops pending immediately, and suppresses wake/writeback.
        let mut session = PrivacySession::default();
        let worker_state = Arc::clone(&session.worker.state);
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let drop_pending_freed = Arc::new(AtomicBool::new(false));
        let drop_pending_ran = Arc::new(AtomicBool::new(false));
        let drop_woke = Arc::new(AtomicBool::new(false));

        let woke1 = Arc::clone(&drop_woke);
        assert!(
            session
                .begin_with(
                    10u64,
                    (100, 100),
                    Point::default(),
                    move || {
                        let _ = started_tx.send(());
                        let _ = release_rx.recv();
                        Ok(vec![sample_region(10.0)])
                    },
                    move || {
                        woke1.store(true, Ordering::Release);
                    },
                )
                .unwrap()
        );
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("job before drop should start");

        let flag = DropFlag(Arc::clone(&drop_pending_freed));
        let ran = Arc::clone(&drop_pending_ran);
        let woke2 = Arc::clone(&drop_woke);
        assert!(
            session
                .begin_with(
                    11u64,
                    (100, 100),
                    Point::default(),
                    move || {
                        let _img = flag;
                        ran.store(true, Ordering::Release);
                        Ok(vec![sample_region(20.0)])
                    },
                    move || {
                        woke2.store(true, Ordering::Release);
                    },
                )
                .unwrap()
        );

        drop(session);
        assert!(drop_pending_freed.load(Ordering::Acquire));
        let _ = release_tx.send(());
        wait_until(
            || !PrivacyWorker::lock_state(&worker_state).running,
            "dropped session worker should exit",
        );
        assert!(!drop_pending_ran.load(Ordering::Acquire));
        assert!(!drop_woke.load(Ordering::Acquire));
    }

    #[test]
    fn privacy_different_windows_do_not_drop_requests() {
        use std::{sync::mpsc, time::Duration};

        let mut scene_a = Scene::default();
        let mut scene_b = Scene::default();
        let mut session_a = PrivacySession::default();
        let mut session_b = PrivacySession::default();

        let (started_a_tx, started_a_rx) = mpsc::channel();
        let (release_a_tx, release_a_rx) = mpsc::channel();
        let (wake_tx, wake_rx) = mpsc::channel();

        let wake_a = wake_tx.clone();
        assert!(
            session_a
                .begin_with(
                    1u64,
                    (100, 100),
                    Point::default(),
                    move || {
                        let _ = started_a_tx.send(());
                        let _ = release_a_rx.recv();
                        Ok(vec![sample_region(12.0)])
                    },
                    move || {
                        let _ = wake_a.send(101isize);
                    },
                )
                .unwrap()
        );
        started_a_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("window A job should start");

        // Window B finishes independently without overwriting or waiting on window A.
        let wake_b = wake_tx;
        assert!(
            session_b
                .begin_with(
                    1u64,
                    (100, 100),
                    Point::default(),
                    || Ok(vec![sample_region(24.0)]),
                    move || {
                        let _ = wake_b.send(202isize);
                    },
                )
                .unwrap()
        );
        assert_eq!(
            wake_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("window B should wake"),
            202isize
        );
        let res_b = session_b.drain().into_iter().next().unwrap();
        assert_eq!(
            session_b.accept(res_b, Some(&1u64), &mut scene_b),
            PrivacyApply::Applied(1)
        );

        let _ = release_a_tx.send(());
        assert_eq!(
            wake_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("window A should wake"),
            101isize
        );
        let res_a = session_a.drain().into_iter().next().unwrap();
        assert_eq!(
            session_a.accept(res_a, Some(&1u64), &mut scene_a),
            PrivacyApply::Applied(1)
        );
        assert_eq!(scene_a.marks().len(), 1);
        assert_eq!(scene_b.marks().len(), 1);
        wait_until(
            || !session_a.worker_running() && !session_b.worker_running(),
            "both window workers should exit when idle",
        );
    }

    #[test]
    fn privacy_rapid_churn_has_no_lost_wakeup_or_overwrite() {
        use std::{
            sync::{
                atomic::{AtomicUsize, Ordering},
                mpsc,
            },
            time::Duration,
        };

        let mut scene = Scene::default();
        let mut session = PrivacySession::default();
        let active = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));

        for snap in 1u64..=120 {
            if snap % 17 == 1 {
                session.cancel();
                continue;
            }
            let active = Arc::clone(&active);
            let max_concurrent = Arc::clone(&max_concurrent);
            let started = session
                .begin_with(
                    snap,
                    (120, 80),
                    Point::default(),
                    move || {
                        let now = active.fetch_add(1, Ordering::AcqRel) + 1;
                        max_concurrent.fetch_max(now, Ordering::AcqRel);
                        if snap % 3 == 1 {
                            std::thread::yield_now();
                        }
                        active.fetch_sub(1, Ordering::AcqRel);
                        Ok(vec![sample_region(10.0)])
                    },
                    || {},
                )
                .unwrap();
            assert!(started);
            if snap % 11 == 1 {
                std::thread::yield_now();
            }
        }

        let (final_wake_tx, final_wake_rx) = mpsc::channel();
        let final_snap = 999u64;
        let active_final = Arc::clone(&active);
        let max_final = Arc::clone(&max_concurrent);
        assert!(
            session
                .begin_with(
                    final_snap,
                    (120, 80),
                    Point::default(),
                    move || {
                        let now = active_final.fetch_add(1, Ordering::AcqRel) + 1;
                        max_final.fetch_max(now, Ordering::AcqRel);
                        active_final.fetch_sub(1, Ordering::AcqRel);
                        Ok(vec![sample_region(42.0)])
                    },
                    move || {
                        let _ = final_wake_tx.send(());
                    },
                )
                .unwrap()
        );

        final_wake_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("final job must not suffer a lost wakeup");

        let mut applied = 0;
        for result in session.drain() {
            match session.accept(result, Some(&final_snap), &mut scene) {
                PrivacyApply::Applied(count) => applied += count,
                PrivacyApply::Ignored => {}
                other => panic!("unexpected apply outcome: {other:?}"),
            }
        }
        assert_eq!(applied, 1);
        assert_eq!(scene.marks().len(), 1);
        assert_eq!(
            scene.marks()[0].kind,
            MarkKind::Mosaic {
                bounds: Rect {
                    x: 42.0,
                    y: 10.0,
                    width: 30.0,
                    height: 20.0,
                },
                mode: MosaicMode::Stripe,
                strength: PRIVACY_MOSAIC_STRENGTH,
            }
        );
        assert_eq!(max_concurrent.load(Ordering::Acquire), 1);
        wait_idle(&session);
    }
}
