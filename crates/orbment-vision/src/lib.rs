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
    Detecting,
    Empty,
    Failed,
}

impl PrivacyNotice {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Detecting => "正在识别隐私…",
            Self::Empty => "没有找到候选位置，请检查后手动补遮",
            Self::Failed => "本地识别失败，请手动遮挡",
        }
    }
}

pub(crate) struct PrivacyResult {
    id: u64,
    outcome: Result<Vec<PrivacyMaskRegion>>,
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

pub(crate) struct PrivacySession<S> {
    styles: VisionPrivacyMaskConfig,
    next_id: u64,
    in_flight: Option<PrivacyInFlight<S>>,
    tx: std::sync::mpsc::Sender<PrivacyResult>,
    rx: std::sync::mpsc::Receiver<PrivacyResult>,
    notice: Option<PrivacyNotice>,
}

impl<S> Default for PrivacySession<S> {
    fn default() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Self {
            styles: VisionPrivacyMaskConfig::default(),
            next_id: 0,
            in_flight: None,
            tx,
            rx,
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
            Some(PrivacyNotice::Empty | PrivacyNotice::Failed)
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
        let _ = self.tx.send(PrivacyResult { id, outcome });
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

    pub(crate) fn begin(
        &mut self,
        snapshot: S,
        image: CapturedImage,
        offset: Point,
        wake_hwnd: isize,
        message: u32,
    ) -> Result<bool> {
        use std::sync::atomic::Ordering;
        use windows::Win32::{
            Foundation::{HWND, LPARAM, WPARAM},
            UI::WindowsAndMessaging::PostMessageW,
        };

        let Some((id, cancelled)) = self.start_job(snapshot, (image.width, image.height), offset)
        else {
            return Ok(false);
        };
        let tx = self.tx.clone();
        let worker = std::thread::Builder::new()
            .name("orbment-privacy".into())
            .spawn(move || {
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                let outcome = detect_privacy_local(&image);
                if cancelled.load(Ordering::Acquire) {
                    return;
                }
                if tx.send(PrivacyResult { id, outcome }).is_ok()
                    && !cancelled.load(Ordering::Acquire)
                    && wake_hwnd != 0
                {
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(wake_hwnd as *mut _)),
                            message,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            });
        if let Err(error) = worker {
            self.in_flight = None;
            self.notice = Some(PrivacyNotice::Failed);
            return Err(error.into());
        }
        Ok(true)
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
        match result.outcome {
            Ok(regions) => {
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

fn bgra_to_software_bitmap(
    image: &CapturedImage,
) -> Result<windows::Graphics::Imaging::SoftwareBitmap> {
    use anyhow::Context;
    use windows::{
        Foundation::IClosable,
        Graphics::Imaging::{
            BitmapAlphaMode, BitmapBufferAccessMode, BitmapPixelFormat, SoftwareBitmap,
        },
        Win32::System::WinRT::IMemoryBufferByteAccess,
        core::Interface,
    };

    image.validate()?;
    let width = i32::try_from(image.width).context("Image width exceeds WinRT range")?;
    let height = i32::try_from(image.height).context("Image height exceeds WinRT range")?;
    let bitmap = SoftwareBitmap::CreateWithAlpha(
        BitmapPixelFormat::Bgra8,
        width,
        height,
        BitmapAlphaMode::Ignore,
    )?;
    let write_result = (|| -> Result<()> {
        let buffer = bitmap.LockBuffer(BitmapBufferAccessMode::Write)?;
        let plane = buffer.GetPlaneDescription(0)?;
        let reference = buffer.CreateReference()?;
        let access: IMemoryBufferByteAccess = reference.cast()?;
        let mut data = std::ptr::null_mut();
        let mut capacity = 0u32;
        unsafe {
            access.GetBuffer(&mut data, &mut capacity)?;
        }
        let copy_result = (|| -> Result<()> {
            let row_bytes = (image.width as usize)
                .checked_mul(4)
                .context("Image row size overflow")?;
            let start =
                usize::try_from(plane.StartIndex).context("Invalid SoftwareBitmap plane start")?;
            let stride =
                usize::try_from(plane.Stride).context("Invalid SoftwareBitmap plane stride")?;
            let rows = image.height as usize;
            ensure!(
                !data.is_null() && stride >= row_bytes,
                "Invalid SoftwareBitmap buffer layout"
            );
            let required = start
                .checked_add(
                    rows.saturating_sub(1)
                        .checked_mul(stride)
                        .and_then(|v| v.checked_add(row_bytes))
                        .context("SoftwareBitmap buffer size overflow")?,
                )
                .context("SoftwareBitmap buffer offset overflow")?;
            ensure!(
                required <= capacity as usize,
                "SoftwareBitmap buffer smaller than image"
            );
            let dst = unsafe { std::slice::from_raw_parts_mut(data, capacity as usize) };
            for (y, src_row) in image.pixels.chunks_exact(row_bytes).enumerate() {
                let offset = start + y * stride;
                dst[offset..offset + row_bytes].copy_from_slice(src_row);
            }
            Ok(())
        })();
        drop(access);
        if let Ok(closable) = reference.cast::<IClosable>() {
            let _ = closable.Close();
        }
        drop(reference);
        let _ = buffer.Close();
        copy_result
    })();
    if let Err(error) = write_result {
        let _ = bitmap.Close();
        return Err(error);
    }
    Ok(bitmap)
}

fn detect_privacy_local(image: &CapturedImage) -> Result<Vec<PrivacyMaskRegion>> {
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};

    struct MtaGuard;
    impl Drop for MtaGuard {
        fn drop(&mut self) {
            unsafe {
                RoUninitialize();
            }
        }
    }
    unsafe {
        RoInitialize(RO_INIT_MULTITHREADED)?;
    }
    let _mta = MtaGuard;
    let bitmap = bgra_to_software_bitmap(image)?;
    let ocr = orbment_core::ocr::WindowsNativeOcr::default().recognize_bitmap(&bitmap);
    let _ = bitmap.Close();
    let ocr = ocr?;
    Ok(crate::privacy::detect(image, &ocr))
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
            scene.add(kind, style);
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
}
