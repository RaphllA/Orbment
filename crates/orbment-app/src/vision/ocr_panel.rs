//! Single-instance, non-blocking popup for interactive screenshot OCR results.

use super::OcrJob;
#[cfg(test)]
use super::VisionModule;
use anyhow::{Result, bail};
use egui::{
    Align, Color32, Context, CursorIcon, FontId, Frame, Id, Key, Layout, Margin, Modifiers, Rect,
    ScrollArea, Sense, TextEdit, Ui, Vec2, pos2, vec2,
};
use orbment_core::OcrResult;
use orbment_ui::{
    D2dContext, PopupPanel, SettingsEvent, TransientPanelWindow,
    theme::{self, IconKind},
};
use orbment_vision::Point;
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
    Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
    UI::{
        HiDpi::GetDpiForWindow,
        Input::KeyboardAndMouse::ReleaseCapture,
        WindowsAndMessaging::{
            GetCursorPos, GetWindowRect, HTCAPTION, HWND_TOPMOST, SC_MOVE, SC_SIZE, SWP_NOACTIVATE,
            SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageW, SetForegroundWindow,
            SetWindowPos, WM_SYSCOMMAND, WMSZ_BOTTOMRIGHT,
        },
    },
};

const DEFAULT_WIDTH_DIP: i32 = 520;
const DEFAULT_HEIGHT_DIP: i32 = 380;
const MIN_WIDTH_DIP: i32 = 360;
const MIN_HEIGHT_DIP: i32 = 240;
const RESIZE_GRIP_SIZE: f32 = 14.0;
const FEEDBACK_DURATION: Duration = Duration::from_millis(2200);
const EMPTY_RESULT_REASON: &str = "未识别到文字，可能是截图区域不含文字、字号过小或对比度偏低。";
const DEFAULT_ERROR_REASON: &str = "文字识别失败，请检查 OCR 引擎状态后重试。";

pub(super) enum OcrPanelAction {
    CopyText(String),
    PinText(String),
    Retry { req_id: u64, job: OcrJob },
}

#[derive(Debug, Default, PartialEq, Eq)]
enum OcrPhase {
    #[default]
    Idle,
    Recognizing,
    Ready(String),
    Empty(String),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Intent {
    CopyText,
    PinText,
    Retry,
    DragWindow,
    ResizeWindow,
    Close,
}

struct Feedback {
    text: String,
    is_error: bool,
    until: Instant,
}

#[derive(Default)]
struct OcrPanelState {
    next_req_id: u64,
    active_req_id: Option<u64>,
    phase: OcrPhase,
    retry_source: Option<OcrJob>,
    intent: Option<Intent>,
    focus_editor: bool,
    feedback: Option<Feedback>,
}

impl OcrPanelState {
    fn next_id(&mut self) -> u64 {
        self.next_req_id = self.next_req_id.wrapping_add(1);
        self.next_req_id
    }

    fn begin(&mut self, source: OcrJob) -> u64 {
        let req_id = self.next_id();
        self.active_req_id = Some(req_id);
        self.phase = OcrPhase::Recognizing;
        self.retry_source = Some(source);
        self.intent = None;
        self.focus_editor = false;
        self.feedback = None;
        req_id
    }

    fn complete(&mut self, req_id: u64, result: Result<OcrResult>) -> bool {
        if self.active_req_id != Some(req_id) || self.phase != OcrPhase::Recognizing {
            return false;
        }
        self.feedback = None;
        match result {
            Ok(ocr) if !ocr.text.trim().is_empty() => {
                self.phase = OcrPhase::Ready(ocr.text);
                self.retry_source = None;
                self.focus_editor = true;
            }
            Ok(_) => {
                self.phase = OcrPhase::Empty(EMPTY_RESULT_REASON.into());
            }
            Err(error) => {
                tracing::warn!("截图文字识别失败: {error:#}");
                let detail = format!("{error:#}");
                let reason = if detail.trim().is_empty() {
                    DEFAULT_ERROR_REASON.into()
                } else {
                    detail
                };
                self.phase = OcrPhase::Failed(reason);
            }
        }
        true
    }

    fn retry(&mut self) -> Option<(u64, OcrJob)> {
        if !matches!(self.phase, OcrPhase::Empty(_) | OcrPhase::Failed(_)) {
            return None;
        }
        let job = self.retry_source.clone()?;
        let req_id = self.next_id();
        self.active_req_id = Some(req_id);
        self.phase = OcrPhase::Recognizing;
        self.intent = None;
        self.focus_editor = false;
        self.feedback = None;
        Some((req_id, job))
    }

    fn close(&mut self) {
        self.active_req_id = None;
        self.phase = OcrPhase::Idle;
        self.retry_source = None;
        self.intent = None;
        self.focus_editor = false;
        self.feedback = None;
    }

    fn copyable_text(&self) -> Option<String> {
        match &self.phase {
            OcrPhase::Ready(text) if !text.is_empty() => Some(text.clone()),
            _ => None,
        }
    }

    fn pinnable_text(&self) -> Option<String> {
        match &self.phase {
            OcrPhase::Ready(text) if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        }
    }

    fn notify(&mut self, text: impl Into<String>, is_error: bool) {
        self.feedback = Some(Feedback {
            text: text.into(),
            is_error,
            until: Instant::now() + FEEDBACK_DURATION,
        });
    }

    fn ui(&mut self, ctx: &Context) -> bool {
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.intent = Some(Intent::Close);
            return true;
        }
        let chrome = || {
            Frame::new()
                .fill(theme::BG)
                .inner_margin(Margin::symmetric(14, 6))
        };
        egui::TopBottomPanel::top("ocr_header")
            .frame(chrome())
            .exact_height(44.)
            .show(ctx, |ui| {
                let drag = ui.interact(ui.max_rect(), ui.id().with("move"), Sense::drag());
                ui.horizontal_centered(|ui| {
                    theme::icon(ui, IconKind::Viewfinder, theme::ACCENT);
                    ui.label(theme::strong(ui, "文字识别", 15.));
                    if let OcrPhase::Ready(text) = &self.phase {
                        ui.label(theme::muted(format!("{} 字", text.chars().count())));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if close_chrome_btn(ui).on_hover_text("关闭 (Esc)").clicked() {
                            self.intent = Some(Intent::Close);
                        }
                    });
                });
                if drag.drag_started() {
                    self.intent = Some(Intent::DragWindow);
                }
            });
        egui::TopBottomPanel::bottom("ocr_actions")
            .frame(chrome())
            .exact_height(50.)
            .show(ctx, |ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let (rect, grip) =
                        ui.allocate_exact_size(Vec2::splat(RESIZE_GRIP_SIZE), Sense::drag());
                    draw_resize_grip(ui.painter(), rect, theme::TEXT_MUTED);
                    if grip.on_hover_cursor(CursorIcon::ResizeNwSe).drag_started() {
                        self.intent = Some(Intent::ResizeWindow);
                    }
                    match &self.phase {
                        OcrPhase::Ready(text) => {
                            if ui
                                .add_enabled(
                                    !text.is_empty(),
                                    theme::primary_button("复制全文").icon(IconKind::Copy),
                                )
                                .clicked()
                            {
                                self.intent = Some(Intent::CopyText);
                            }
                            if ui
                                .add_enabled(
                                    !text.trim().is_empty(),
                                    theme::secondary_button("贴图").icon(IconKind::Pin),
                                )
                                .clicked()
                            {
                                self.intent = Some(Intent::PinText);
                            }
                        }
                        OcrPhase::Empty(_) | OcrPhase::Failed(_)
                            if ui
                                .add(theme::primary_button("重新识别").icon(IconKind::Refresh))
                                .clicked() =>
                        {
                            self.intent = Some(Intent::Retry);
                        }
                        _ => {}
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        if let Some(f) = self.feedback.as_ref().filter(|f| f.until > Instant::now())
                        {
                            ctx.request_repaint_after(
                                f.until.saturating_duration_since(Instant::now()),
                            );
                            let color = if f.is_error {
                                theme::DANGER
                            } else {
                                theme::ACCENT
                            };
                            ui.add(egui::Label::new(theme::muted(&f.text).color(color)).truncate())
                                .on_hover_text(&f.text);
                        } else if matches!(self.phase, OcrPhase::Ready(_)) {
                            ui.add(egui::Label::new(theme::muted("可直接编辑文字")).truncate());
                        }
                    });
                });
            });
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(theme::BG)
                    .inner_margin(Margin::symmetric(14, 2)),
            )
            .show(ctx, |ui| {
                let height = (ui.available_height() - 20.).max(30.);
                Frame::new()
                    .fill(theme::CARD)
                    .stroke(theme::stroke(1., theme::CARD_BORDER))
                    .corner_radius(theme::CONTROL_RADIUS)
                    .inner_margin(Margin::symmetric(12, 9))
                    .show(ui, |ui| {
                        ui.set_min_size(vec2(ui.available_width(), height));
                        match &mut self.phase {
                            OcrPhase::Idle => {}
                            OcrPhase::Recognizing => {
                                ui.vertical_centered(|ui| {
                                    ui.add_space((height * 0.5 - 25.).max(0.));
                                    ui.spinner();
                                    ui.label("正在识别文字…");
                                });
                            }
                            OcrPhase::Ready(text) => {
                                let id = self.active_req_id;
                                ScrollArea::vertical()
                                    .id_salt(("ocr_scroll", id))
                                    .auto_shrink([false, false])
                                    .drag_to_scroll(false)
                                    .show(ui, |ui| {
                                        let edit = TextEdit::multiline(text)
                                            .id(Id::new(("ocr_edit", id)))
                                            .desired_rows((height / 19.) as usize)
                                            .desired_width(f32::INFINITY)
                                            .frame(false)
                                            .font(FontId::proportional(15.))
                                            .text_color(theme::TEXT);
                                        let response = ui.add(edit);
                                        if std::mem::take(&mut self.focus_editor) {
                                            response.request_focus();
                                        }
                                    });
                            }
                            OcrPhase::Failed(reason) | OcrPhase::Empty(reason) => {
                                ScrollArea::vertical().show(ui, |ui| {
                                    ui.add_space(8.);
                                    ui.label(theme::strong(ui, "没有得到识别结果", 15.));
                                    ui.add_space(6.);
                                    ui.label(reason.as_str());
                                    ui.add_space(10.);
                                    ui.label(theme::muted("已保留这次选区，可直接重试。"));
                                });
                            }
                        }
                    });
            });
        self.intent.is_some()
    }
}

struct Panel {
    state: Rc<RefCell<OcrPanelState>>,
    wake: HWND,
}

impl PopupPanel for Panel {
    fn title(&self) -> String {
        "Orbment 文字识别".into()
    }

    fn ui(&mut self, ctx: &Context) {
        let wake = {
            let Ok(mut state) = self.state.try_borrow_mut() else {
                return;
            };
            state.ui(ctx)
        };
        if wake {
            orbment_ui::wake(self.wake);
        }
    }
}

pub(super) struct OcrPanel {
    state: Rc<RefCell<OcrPanelState>>,
    win: TransientPanelWindow,
    is_open: bool,
    bounds: Option<[i32; 4]>,
    device_lost: bool,
}

impl OcrPanel {
    pub(super) fn new(graphics: Rc<D2dContext>, wake: HWND, start: Instant) -> Self {
        let state = Rc::new(RefCell::new(OcrPanelState::default()));
        let panel = Panel {
            state: state.clone(),
            wake,
        };
        let win = TransientPanelWindow::new(graphics, wake, Box::new(panel), start);
        win.set_dismiss_on_blur(false);
        Self {
            state,
            win,
            is_open: false,
            bounds: None,
            device_lost: false,
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.is_open
    }

    pub(super) fn begin(&mut self, source: OcrJob) -> Result<u64> {
        let req_id = self.state.borrow_mut().begin(source);
        if let Err(error) = self.show_window() {
            self.close();
            return Err(error);
        }
        Ok(req_id)
    }

    pub(super) fn complete(&mut self, req_id: u64, result: Result<OcrResult>) {
        if !self.is_open {
            return;
        }
        if self.state.borrow_mut().complete(req_id, result) {
            self.win.request_repaint();
        }
    }

    pub(super) fn tick(&mut self) -> Result<Option<OcrPanelAction>> {
        if !self.is_open {
            return Ok(None);
        }
        let mut error = None;
        for event in self.win.take_events() {
            match event {
                SettingsEvent::DeviceLost => self.device_lost = true,
                SettingsEvent::Error(err) => {
                    error.get_or_insert(err);
                }
                _ => {}
            }
        }
        if let Some(err) = error {
            bail!("{err}");
        }
        if !self.win.is_visible() {
            self.close();
            return Ok(None);
        }

        let intent = self.state.borrow_mut().intent.take();
        match intent {
            Some(Intent::Close) => {
                self.close();
                Ok(None)
            }
            Some(Intent::DragWindow) => {
                self.move_or_resize(false)?;
                Ok(None)
            }
            Some(Intent::ResizeWindow) => {
                self.move_or_resize(true)?;
                Ok(None)
            }
            Some(Intent::CopyText) => Ok(self
                .state
                .borrow()
                .copyable_text()
                .map(OcrPanelAction::CopyText)),
            Some(Intent::PinText) => Ok(self
                .state
                .borrow()
                .pinnable_text()
                .map(OcrPanelAction::PinText)),
            Some(Intent::Retry) => {
                let retry = self.state.borrow_mut().retry();
                if let Some((req_id, job)) = retry {
                    self.win.request_repaint();
                    Ok(Some(OcrPanelAction::Retry { req_id, job }))
                } else {
                    Ok(None)
                }
            }
            None => Ok(None),
        }
    }

    pub(super) fn notify(&self, text: impl Into<String>, is_error: bool) {
        if self.is_open {
            self.state.borrow_mut().notify(text, is_error);
            self.win.request_repaint();
        }
    }

    pub(super) fn pin_position(&self) -> Point {
        match self.bounds {
            Some([x, y, _, _]) => Point {
                x: f64::from(x + 24),
                y: f64::from(y + 24),
            },
            None => Point { x: 80.0, y: 80.0 },
        }
    }

    pub(super) fn close(&mut self) {
        self.is_open = false;
        {
            self.state.borrow_mut().close();
        }
        self.win.unload();
    }

    pub(super) fn reset(&mut self) {
        self.close();
        self.bounds = None;
        self.device_lost = false;
    }

    pub(super) fn take_device_lost(&mut self) -> bool {
        std::mem::take(&mut self.device_lost)
    }

    pub(super) fn rebuild_graphics(&mut self, graphics: Rc<D2dContext>) -> Result<()> {
        self.device_lost = false;
        self.win.rebuild_graphics(graphics)
    }

    fn show_window(&mut self) -> Result<()> {
        if !self.win.is_visible() {
            self.win.prepare_panel()?;
        }
        self.place()?;
        self.is_open = true;
        unsafe {
            let _ = SetForegroundWindow(self.win.hwnd());
        }
        Ok(())
    }

    fn place(&mut self) -> Result<()> {
        let hwnd = self.win.hwnd();
        unsafe {
            let anchor = self.bounds.map_or_else(
                || {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    pt
                },
                |b| POINT {
                    x: b[0] + b[2] / 2,
                    y: b[1] + b[3] / 2,
                },
            );
            let monitor = MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            GetMonitorInfoW(monitor, &mut info).ok()?;
            let work = info.rcWork;
            let work_w = (work.right - work.left).max(1);
            let work_h = (work.bottom - work.top).max(1);

            // Move first so the destination monitor supplies the popup DPI.
            let _ = SetWindowPos(
                hwnd,
                None,
                anchor.x,
                anchor.y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let px = |n: i32| n * dpi / 96;

            let [x, y, width, height] = if let Some([bx, by, bw, bh]) = self.bounds {
                let w = bw.max(px(MIN_WIDTH_DIP)).min(work_w);
                let h = bh.max(px(MIN_HEIGHT_DIP)).min(work_h);
                let x = bx.clamp(work.left, work.right - w);
                let y = by.clamp(work.top, work.bottom - h);
                [x, y, w, h]
            } else {
                let w = px(DEFAULT_WIDTH_DIP).min(work_w);
                let h = px(DEFAULT_HEIGHT_DIP).min(work_h);
                let x = (anchor.x + px(16)).clamp(work.left, work.right - w);
                let y = (anchor.y + px(16)).clamp(work.top, work.bottom - h);
                [x, y, w, h]
            };

            self.bounds = Some([x, y, width, height]);
            SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                width,
                height,
                SWP_SHOWWINDOW,
            )?;
        }
        self.win.request_repaint();
        Ok(())
    }

    fn move_or_resize(&mut self, resize: bool) -> Result<()> {
        let hwnd = self.win.hwnd();
        let mut rect = RECT::default();
        unsafe {
            let _ = ReleaseCapture();
            let part = if resize {
                SC_SIZE as usize + WMSZ_BOTTOMRIGHT as usize
            } else {
                SC_MOVE as usize + HTCAPTION as usize
            };
            SendMessageW(hwnd, WM_SYSCOMMAND, Some(WPARAM(part)), Some(LPARAM(0)));
            if !self.win.is_visible() {
                self.close();
                return Ok(());
            }
            GetWindowRect(hwnd, &mut rect)?;
        }
        self.bounds = Some([
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
        ]);
        self.place()
    }
}

fn close_chrome_btn(ui: &mut Ui) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let fill = if resp.hovered() {
        theme::DANGER_BG
    } else {
        Color32::TRANSPARENT
    };
    let fg = if resp.hovered() {
        theme::DANGER
    } else {
        theme::TEXT_MUTED
    };
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::same(6), fill);
    let c = rect.center();
    let s = theme::stroke(1.5, fg);
    ui.painter()
        .line_segment([c + vec2(-4.5, -4.5), c + vec2(4.5, 4.5)], s);
    ui.painter()
        .line_segment([c + vec2(4.5, -4.5), c + vec2(-4.5, 4.5)], s);
    resp
}

fn draw_resize_grip(painter: &egui::Painter, rect: Rect, color: Color32) {
    let s = theme::stroke(1.2, color);
    for inset in [3.0_f32, 7.0, 11.0] {
        painter.line_segment(
            [
                pos2(rect.right() - inset, rect.bottom() - 2.0),
                pos2(rect.right() - 2.0, rect.bottom() - inset),
            ],
            s,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbment_core::OcrEngine;
    use orbment_vision::CapturedImage;
    use std::{path::Path, sync::Arc};

    struct DummyOcr;
    impl OcrEngine for DummyOcr {
        fn recognize(&self, _: &Path) -> Result<OcrResult> {
            Ok(OcrResult::default())
        }
    }

    fn source_with_image(image: &Arc<CapturedImage>) -> OcrJob {
        OcrJob {
            engine: Arc::new(DummyOcr),
            image: Some(Arc::clone(image)),
            path: VisionModule::ocr_input_path(),
        }
    }

    fn sample_image(seed: u8) -> Arc<CapturedImage> {
        Arc::new(CapturedImage {
            width: 1,
            height: 1,
            pixels: vec![seed, seed, seed, 255],
        })
    }

    #[test]
    fn req_id_isolates_multiple_captures_and_prevents_stale_overwrite() {
        let mut state = OcrPanelState::default();
        let img1 = sample_image(1);
        let img2 = sample_image(2);

        let req1 = state.begin(source_with_image(&img1));
        assert_eq!(state.phase, OcrPhase::Recognizing);
        assert_eq!(Arc::strong_count(&img1), 2);

        let req2 = state.begin(source_with_image(&img2));
        assert_ne!(req1, req2);
        assert_eq!(Arc::strong_count(&img1), 1);
        assert_eq!(Arc::strong_count(&img2), 2);

        assert!(!state.complete(
            req1,
            Ok(OcrResult {
                text: "stale".into(),
                ..Default::default()
            })
        ));
        assert_eq!(state.phase, OcrPhase::Recognizing);
        assert_eq!(Arc::strong_count(&img2), 2);

        assert!(state.complete(
            req2,
            Ok(OcrResult {
                text: "fresh".into(),
                ..Default::default()
            })
        ));
        assert_eq!(state.phase, OcrPhase::Ready("fresh".into()));
        assert_eq!(Arc::strong_count(&img2), 1);
    }

    #[test]
    fn close_invalidates_in_flight_job_and_releases_retained_image() {
        let mut state = OcrPanelState::default();
        let img = sample_image(9);

        let req = state.begin(source_with_image(&img));
        assert_eq!(Arc::strong_count(&img), 2);

        state.close();
        assert_eq!(state.phase, OcrPhase::Idle);
        assert_eq!(Arc::strong_count(&img), 1);

        assert!(!state.complete(
            req,
            Ok(OcrResult {
                text: "late".into(),
                ..Default::default()
            })
        ));
        assert_eq!(state.phase, OcrPhase::Idle);
    }

    #[test]
    fn failure_and_empty_retain_arc_for_retry_and_release_on_success() {
        let mut state = OcrPanelState::default();
        let img = sample_image(7);

        let req1 = state.begin(source_with_image(&img));
        assert!(state.complete(req1, Err(anyhow::anyhow!("onnx failed"))));
        assert_eq!(state.phase, OcrPhase::Failed("onnx failed".into()));
        assert_eq!(Arc::strong_count(&img), 2);

        let (req2, retry_job) = state
            .retry()
            .expect("retry should be available after error");
        assert_ne!(req1, req2);
        assert!(Arc::ptr_eq(retry_job.image.as_ref().unwrap(), &img));
        drop(retry_job);
        assert_eq!(state.phase, OcrPhase::Recognizing);

        assert!(state.complete(
            req2,
            Ok(OcrResult {
                text: "  \n\t ".into(),
                ..Default::default()
            })
        ));
        assert!(matches!(state.phase, OcrPhase::Empty(_)));
        assert_eq!(Arc::strong_count(&img), 2);

        let (req3, retry_job) = state
            .retry()
            .expect("retry should be available after empty");
        assert_ne!(req2, req3);
        assert!(Arc::ptr_eq(retry_job.image.as_ref().unwrap(), &img));
        drop(retry_job);

        assert!(state.complete(
            req3,
            Ok(OcrResult {
                text: "第一行\n第二行".into(),
                ..Default::default()
            })
        ));
        assert_eq!(state.phase, OcrPhase::Ready("第一行\n第二行".into()));
        assert_eq!(Arc::strong_count(&img), 1);
        assert!(state.retry().is_none());
    }

    #[test]
    fn edited_text_drives_copy_and_pin_actions() {
        let mut state = OcrPanelState::default();
        let img = sample_image(3);
        let req = state.begin(source_with_image(&img));
        assert!(state.complete(
            req,
            Ok(OcrResult {
                text: "原始文本".into(),
                ..Default::default()
            })
        ));

        if let OcrPhase::Ready(text) = &mut state.phase {
            *text = "改后第一行\n改后第二行".into();
        }
        assert_eq!(
            state.copyable_text().as_deref(),
            Some("改后第一行\n改后第二行")
        );
        assert_eq!(
            state.pinnable_text().as_deref(),
            Some("改后第一行\n改后第二行")
        );

        if let OcrPhase::Ready(text) = &mut state.phase {
            *text = "   ".into();
        }
        assert_eq!(state.copyable_text().as_deref(), Some("   "));
        assert_eq!(state.pinnable_text(), None);

        if let OcrPhase::Ready(text) = &mut state.phase {
            text.clear();
        }
        assert_eq!(state.copyable_text(), None);
        assert_eq!(state.pinnable_text(), None);
    }
}
