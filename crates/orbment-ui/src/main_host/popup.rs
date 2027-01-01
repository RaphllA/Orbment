use super::*;
use crate::ui_popup::ImageTagTarget;
use anyhow::Context as _;
use orbment_core::foreground::PasteTarget;
use std::collections::BTreeMap;

/// Lazily owns a popup HWND, egui context, swapchain and bounded thumbnail cache.
pub struct TransientPopupWindow {
    graphics: RefCell<Rc<D2dContext>>,
    native: RefCell<Option<MainHostWindow>>,
    lifecycle: Rc<PopupLifecycle>,
    wake_hwnd: HWND,
    tag_statuses: RefCell<BTreeMap<String, String>>,
    tag_target: RefCell<ImageTagTarget>,
}
impl TransientPopupWindow {
    pub fn new(graphics: Rc<D2dContext>, wake_hwnd: HWND, started: Instant) -> Self {
        Self {
            graphics: RefCell::new(graphics),
            native: RefCell::new(None),
            wake_hwnd,
            tag_statuses: RefCell::new(BTreeMap::new()),
            tag_target: RefCell::new(ImageTagTarget::default()),
            lifecycle: Rc::new(PopupLifecycle {
                config: RefCell::new(ClipboardConfig::default()),
                events: RefCell::new(Vec::new()),
                hidden: Cell::new(None),
                last_active: Cell::new(None),
                position: Cell::new(None),
                fixed: Cell::new(false),
                start: started,
                search: false,
                panel: false,
            }),
        }
    }
    pub fn show(&self, config: &ClipboardConfig) -> Result<()> {
        self.lifecycle.remember_foreground(self.hwnd());
        *self.lifecycle.config.borrow_mut() = config.clone();
        if self
            .native
            .borrow()
            .as_ref()
            .is_none_or(|native| !native.is_alive())
        {
            self.native.borrow_mut().take();
            let mut clipboard_view = ClipboardView::new(config.clone());
            clipboard_view.set_tag_target(self.tag_target.borrow().clone());
            clipboard_view.sync_tag_statuses(&self.tag_statuses.borrow());
            let native = MainHostWindow::create(
                self.graphics.borrow().clone(),
                ViewBody::Clipboard(Box::new(clipboard_view)),
                self.wake_hwnd,
                Some(self.lifecycle.clone()),
            )?;
            *self.native.borrow_mut() = Some(native);
        }
        let native = self.native.borrow();
        let native = native.as_ref().context("Popup window was not created")?;
        self.lifecycle.fixed.set(false);
        if let Some(view) = native.0.view.borrow_mut().as_mut()
            && let ViewBody::Clipboard(view) = &mut view.body
        {
            view.set_tag_target(self.tag_target.borrow().clone());
            view.sync_tag_statuses(&self.tag_statuses.borrow());
            view.opened(config);
        }
        native.0.position_popup()?;
        self.lifecycle.hidden.set(None);
        native.show();
        Ok(())
    }
    pub fn hwnd(&self) -> HWND {
        self.native
            .borrow()
            .as_ref()
            .map_or(HWND::default(), MainHostWindow::hwnd)
    }
    pub fn hide(&self) {
        if let Some(native) = self.native.borrow().as_ref() {
            native.0.hide_popup();
        }
    }
    pub fn snapshot_paste_target(&self) -> Option<PasteTarget> {
        if self.ui_state() == UiSurfaceState::Visible {
            self.lifecycle
                .last_active
                .get()
                .map(|window| PasteTarget::capture(window, Some(self.hwnd())))
        } else {
            ForegroundTarget::current()
                .filter(|window| window.is_external())
                .map(|window| PasteTarget::capture(window, None))
        }
    }
    pub fn restore_paste_target(&self, snapshot: Option<PasteTarget>) -> Option<PasteTarget> {
        let target = if self.ui_state() == UiSurfaceState::Visible {
            self.lifecycle
                .restore_snapshot_and_hide(self.hwnd(), snapshot, || self.hide())
        } else {
            snapshot.filter(|target| target.window.is_external())
        };
        if target.is_none() {
            self.lifecycle
                .events
                .borrow_mut()
                .push(ClipboardPopupEvent::Error(orbment_core::i18n::tr(
                    "clipboard.target_unavailable",
                )));
            crate::wake(self.wake_hwnd);
        }
        target
    }
    pub fn restore_last_active(&self) -> Option<PasteTarget> {
        self.restore_paste_target(self.snapshot_paste_target())
    }
    pub fn hidden_since(&self) -> Option<Instant> {
        if self.hwnd().is_invalid() {
            None
        } else {
            self.lifecycle.hidden.get()
        }
    }
    pub fn ui_state(&self) -> UiSurfaceState {
        if self.hwnd().is_invalid() {
            return UiSurfaceState::Unloaded;
        }
        match self.lifecycle.hidden.get() {
            None => UiSurfaceState::Visible,
            Some(hidden) if self.lifecycle.config.borrow().window.lightweight_mode => {
                UiSurfaceState::HiddenIdlePending {
                    hidden_at_ms: hidden.duration_since(self.lifecycle.start).as_millis() as u64,
                }
            }
            Some(_) => UiSurfaceState::HiddenResident,
        }
    }
    pub fn take_events(&self) -> Vec<ClipboardPopupEvent> {
        std::mem::take(&mut *self.lifecycle.events.borrow_mut())
    }
    pub fn reclaim(&self, idle_seconds: u64) -> bool {
        let due = self.lifecycle.config.borrow().window.lightweight_mode
            && self
                .hidden_since()
                .is_some_and(|hidden| hidden.elapsed() >= Duration::from_secs(idle_seconds));
        if due {
            self.unload();
        }
        due
    }
    pub fn unload(&self) {
        // DestroyWindow synchronously enters the WndProc, outside this RefCell borrow.
        let native = self.native.borrow_mut().take();
        drop(native);
    }
    pub fn rebuild_graphics(&self, graphics: Rc<D2dContext>) -> Result<()> {
        if let Some(native) = self.native.borrow().as_ref() {
            native.rebuild_graphics(graphics.clone())?;
        }
        *self.graphics.borrow_mut() = graphics;
        Ok(())
    }
    pub fn sync_config(&self, config: &ClipboardConfig) {
        *self.lifecycle.config.borrow_mut() = config.clone();
        self.with_view(|view| view.config = config.clone());
    }
    pub fn set_first_page(&self, generation: u64, offset: usize, rows: Vec<ClipboardRow>) {
        self.with_view(|view| view.set_first_page(generation, offset, rows));
    }
    pub fn set_total(&self, generation: u64, total: usize) {
        self.with_view(|view| view.set_total(generation, total));
    }
    pub fn set_page(&self, generation: u64, total: usize, offset: usize, rows: Vec<ClipboardRow>) {
        self.with_view(|view| view.set_page(generation, total, offset, rows));
    }
    pub fn query_failed(&self, generation: u64, offset: usize) {
        self.with_view(|view| view.query_failed(generation, offset));
    }
    pub fn set_groups(&self, groups: Vec<ClipboardGroup>) {
        self.with_view(|view| view.set_groups(groups));
    }
    pub fn set_tag_status(&mut self, id: String, status: String) {
        {
            let mut statuses = self.tag_statuses.borrow_mut();
            if status.trim().is_empty() {
                statuses.remove(&id);
            } else {
                if statuses.len() >= 64 && !statuses.contains_key(&id) {
                    statuses.pop_first();
                }
                statuses.insert(id.clone(), status.clone());
            }
        }
        self.with_view(|view| view.set_tag_status(id, status));
    }
    pub fn set_tag_target(&self, target: ImageTagTarget) {
        if *self.tag_target.borrow() == target {
            return;
        }
        *self.tag_target.borrow_mut() = target.clone();
        self.with_view(|view| view.set_tag_target(target));
    }
    pub fn kind_mask(category: &str) -> u8 {
        match category {
            "text" => 1,
            "image" => 2,
            "files" => 4,
            _ => u8::MAX,
        }
    }
    pub fn history_changed(&self, kinds: u8) -> bool {
        let mut active = false;
        self.with_view(|view| active = view.history_changed(kinds));
        active
    }
    pub fn refresh(&self) {
        self.with_view(ClipboardView::refresh);
    }
    fn with_view(&self, update: impl FnOnce(&mut ClipboardView)) {
        if let Some(native) = self.native.borrow().as_ref() {
            if let Some(view) = native.0.view.borrow_mut().as_mut()
                && let ViewBody::Clipboard(view) = &mut view.body
            {
                update(view);
            }
            native.0.request_repaint();
        }
    }
}
impl PopupLifecycle {
    pub(super) fn remember_foreground(&self, popup: HWND) {
        let current = ForegroundTarget::current();
        // A repeat hotkey while active keeps this session's destination. Never
        // reuse an older session's window when a fresh capture fails.
        if self.hidden.get().is_none() && current.is_some_and(|window| window.hwnd() == popup) {
            return;
        }
        self.last_active
            .set(current.filter(|window| window.hwnd() != popup && window.is_external()));
    }

    fn paste_and_hide(&self, popup: HWND, hide: impl FnOnce()) -> Option<PasteTarget> {
        let target = self
            .last_active
            .get()
            .map(|window| PasteTarget::capture(window, Some(popup)));
        self.restore_snapshot_and_hide(popup, target, hide)
    }

    fn restore_snapshot_and_hide(
        &self,
        popup: HWND,
        target: Option<PasteTarget>,
        hide: impl FnOnce(),
    ) -> Option<PasteTarget> {
        handoff(
            &self.fixed,
            target,
            |target| target.window.restore_from(popup),
            hide,
        )
    }

    pub(super) fn restore_and_hide(
        &self,
        popup: HWND,
        hide: impl FnOnce(),
    ) -> Option<ForegroundTarget> {
        handoff(
            &self.fixed,
            self.last_active.get(),
            |target| target.restore_from(popup),
            hide,
        )
    }
}

fn handoff<T>(
    fixed: &Cell<bool>,
    target: Option<T>,
    restore: impl FnOnce(&T) -> bool,
    hide: impl FnOnce(),
) -> Option<T> {
    // Keep activation rights until the handoff. SetForegroundWindow can
    // synchronously send WA_INACTIVE; defer blur dismissal to our one hide.
    struct RestoreFixed<'a> {
        fixed: &'a Cell<bool>,
        previous: bool,
    }
    impl Drop for RestoreFixed<'_> {
        fn drop(&mut self) {
            self.fixed.set(self.previous);
        }
    }
    let _restore_fixed = RestoreFixed {
        fixed,
        previous: fixed.replace(true),
    };
    let restored = target.filter(restore);
    hide();
    restored
}
impl Host {
    pub(super) fn emit_popup(&self, event: ClipboardPopupEvent) {
        if let Some(popup) = &self.popup {
            popup.events.borrow_mut().push(event);
            crate::wake(self.wake_hwnd);
        }
    }
    pub(super) fn hide_popup(&self) {
        let Some(popup) = &self.popup else {
            return;
        };
        if self.hwnd.get().is_invalid() || popup.hidden.get().is_some() {
            return;
        }
        popup.hidden.set(Some(Instant::now()));
        self.ime.finish(self.hwnd.get());
        let mut events = Vec::new();
        let mut commands = Vec::new();
        {
            let mut input = self.input.borrow_mut().take();
            input.time = Some(self.start.elapsed().as_secs_f64());
            input
                .events
                .push(Event::Ime(ImeEvent::Preedit(String::new())));
            input.events.push(Event::Ime(ImeEvent::Disabled));
            if let Some(view) = self.view.borrow_mut().as_mut() {
                let output = view.context.run(input, |context| match &mut view.body {
                    ViewBody::Settings(settings) => settings.draw(context, &mut events),
                    ViewBody::Clipboard(clipboard) => commands = clipboard.draw(context),
                    ViewBody::Search(search) => {
                        search.draw(context, &mut events);
                    }
                    ViewBody::Panel(panel) => panel.borrow_mut().ui(context),
                });
                for (id, delta) in &output.textures_delta.set {
                    if let Err(error) = view.renderer.update(*id, delta) {
                        events.push(SettingsEvent::Error(error.to_string()));
                        break;
                    }
                }
                view.renderer.free(&output.textures_delta.free);
                if let ViewBody::Clipboard(clipboard) = &mut view.body {
                    clipboard.hidden();
                }
            }
        }
        unsafe {
            let _ = KillTimer(Some(self.hwnd.get()), REPAINT_TIMER);
            let _ = ShowWindow(self.hwnd.get(), SW_HIDE);
        }
        self.deadline.set(None);
        *self.input.borrow_mut() = egui::RawInput::default();
        // Dispatch only after releasing view/input borrows and completing the native hide.
        for event in events {
            self.emit(event);
        }
        self.popup_commands(commands);
        if popup.search {
            self.emit(SettingsEvent::FileTools(
                crate::FileToolsAction::SearchClosed,
            ));
        } else if !popup.panel {
            self.emit_popup(ClipboardPopupEvent::Hidden);
        } else {
            crate::wake(self.wake_hwnd);
        }
    }
    pub(super) fn position_popup(&self) -> Result<()> {
        let Some(popup) = &self.popup else {
            return Ok(());
        };
        let config = popup.config.borrow();
        unsafe {
            let mut cursor = POINT::default();
            GetCursorPos(&mut cursor)?;
            let anchor = popup_anchor(&config, popup.position.get(), cursor);
            let monitor = MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            ensure!(
                GetMonitorInfoW(monitor, &mut info).as_bool(),
                "GetMonitorInfoW failed"
            );
            let area = info.rcWork;
            // Move first so the destination monitor supplies the popup DPI.
            SetWindowPos(
                self.hwnd.get(),
                None,
                anchor.x,
                anchor.y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
            let scale = GetDpiForWindow(self.hwnd.get()).max(96) as f32 / 96.0;
            let (width, height) = popup_logical_size(area, scale, POPUP_NARROW_WIDTH, POPUP_HEIGHT);
            let (mut x, mut y) = match config.window.position.as_str() {
                "center" => (
                    area.left + (area.right - area.left - width) / 2,
                    area.top + (area.bottom - area.top - height) / 2,
                ),
                "dock" => match config.window.dock_edge.as_str() {
                    "left" => (area.left, area.top),
                    "top" => (area.left + (area.right - area.left - width) / 2, area.top),
                    "bottom" => (
                        area.left + (area.right - area.left - width) / 2,
                        area.bottom - height,
                    ),
                    _ => (area.right - width, area.top),
                },
                _ => (anchor.x, anchor.y),
            };
            x = x.clamp(area.left, area.right - width);
            y = y.clamp(area.top, area.bottom - height);
            SetWindowPos(
                self.hwnd.get(),
                Some(HWND_TOPMOST),
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE,
            )?;
        }
        Ok(())
    }
    pub(super) fn popup_commands(&self, commands: Vec<PopupCommand>) {
        for command in commands {
            match command {
                PopupCommand::Event(event) => self.emit_popup(event),
                PopupCommand::Hide => self.hide_popup(),
                PopupCommand::Fixed(fixed) => {
                    if let Some(popup) = &self.popup {
                        popup.fixed.set(fixed);
                    }
                }
                PopupCommand::Preview(open) => unsafe {
                    let mut rect = RECT::default();
                    if GetWindowRect(self.hwnd.get(), &mut rect).is_ok() {
                        let scale = GetDpiForWindow(self.hwnd.get()).max(96) as f32 / 96.0;
                        let center = POINT {
                            x: rect.left + (rect.right - rect.left) / 2,
                            y: rect.top + (rect.bottom - rect.top) / 2,
                        };
                        let monitor = MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST);
                        let mut info = MONITORINFO {
                            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                            ..Default::default()
                        };
                        if GetMonitorInfoW(monitor, &mut info).as_bool() {
                            let dock_right = self
                                .popup
                                .as_ref()
                                .is_some_and(|popup| is_right_docked(&popup.config.borrow()));
                            let target =
                                preview_window_rect(rect, info.rcWork, scale, open, dock_right);
                            let _ = SetWindowPos(
                                self.hwnd.get(),
                                None,
                                target.left,
                                target.top,
                                target.right - target.left,
                                target.bottom - target.top,
                                SWP_NOACTIVATE | SWP_NOZORDER,
                            );
                            self.request_repaint();
                        }
                    }
                },
                PopupCommand::FileDrag(paths) => {
                    // OLE pumps messages; run after releasing the view borrow and keep the source alive.
                    let previous = self.popup.as_ref().map(|popup| popup.fixed.replace(true));
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                    let result = crate::ui_popup::start_file_drag(&paths);
                    if let (Some(popup), Some(previous)) = (&self.popup, previous) {
                        popup.fixed.set(previous);
                    }
                    let position = self
                        .view
                        .borrow()
                        .as_ref()
                        .and_then(|view| view.context.input(|input| input.pointer.latest_pos()))
                        .unwrap_or_default();
                    let mut input = self.input.borrow_mut();
                    // OLE consumes the release message; explicitly end egui's drag too.
                    input.events.push(Event::PointerButton {
                        pos: position,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: Modifiers::NONE,
                    });
                    input.events.push(Event::PointerGone);
                    drop(input);
                    if let Err(error) = result {
                        self.emit_popup(ClipboardPopupEvent::Error(error.to_string()));
                    }
                    self.request_repaint();
                }
                PopupCommand::Drag => unsafe {
                    let _ = ReleaseCapture();
                    let _ = PostMessageW(
                        Some(self.hwnd.get()),
                        WM_NCLBUTTONDOWN,
                        WPARAM(HTCAPTION as usize),
                        LPARAM(0),
                    );
                },
                PopupCommand::Paste { id, plain, as_path } => {
                    if let Some(popup) = &self.popup
                        && popup.hidden.get().is_none()
                    {
                        if let Some(target) =
                            popup.paste_and_hide(self.hwnd.get(), || self.hide_popup())
                        {
                            self.emit_popup(ClipboardPopupEvent::Paste {
                                id,
                                plain,
                                as_path,
                                target,
                            });
                        } else {
                            self.emit_popup(ClipboardPopupEvent::Error(orbment_core::i18n::tr(
                                "clipboard.target_unavailable",
                            )));
                        }
                    }
                }
            }
        }
    }
}

const POPUP_NARROW_WIDTH: f32 = 420.0;
const POPUP_WIDE_WIDTH: f32 = 720.0;
const POPUP_HEIGHT: f32 = 620.0;

fn is_right_docked(config: &ClipboardConfig) -> bool {
    config.window.position == "dock"
        && !matches!(config.window.dock_edge.as_str(), "left" | "top" | "bottom")
}

fn popup_logical_size(work: RECT, scale: f32, width: f32, height: f32) -> (i32, i32) {
    let scale = scale.max(1.0);
    let work_width = (work.right - work.left).max(1);
    let work_height = (work.bottom - work.top).max(1);
    (
        ((width * scale).round() as i32).clamp(1, work_width),
        ((height * scale).round() as i32).clamp(1, work_height),
    )
}

fn preview_window_rect(
    current: RECT,
    work: RECT,
    scale: f32,
    open: bool,
    dock_right: bool,
) -> RECT {
    let target_width = if open {
        POPUP_WIDE_WIDTH
    } else {
        POPUP_NARROW_WIDTH
    };
    let (width, _) = popup_logical_size(work, scale, target_width, POPUP_HEIGHT);
    let work_height = (work.bottom - work.top).max(1);
    let height = (current.bottom - current.top).clamp(1, work_height);
    let anchor_right = dock_right || (!open && current.right >= work.right - 1);
    let desired_left = if anchor_right {
        current.right.min(work.right) - width
    } else {
        current.left
    };
    let left = desired_left.clamp(work.left, work.right - width);
    let top = current.top.clamp(work.top, work.bottom - height);
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

fn popup_anchor(config: &ClipboardConfig, remembered: Option<POINT>, cursor: POINT) -> POINT {
    match config.window.position.as_str() {
        "fixed" => POINT {
            x: config.window.pos_x,
            y: config.window.pos_y,
        },
        "remember" => remembered.unwrap_or(cursor),
        _ => cursor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_handoff_defers_reentrant_blur_and_hides_once_before_dispatch() {
        let fixed = Cell::new(false);
        let events = RefCell::new(Vec::new());
        let hide = || events.borrow_mut().push("hidden");
        let target = handoff(
            &fixed,
            Some("editor"),
            |_| {
                events.borrow_mut().push("activate");
                // Simulate WA_INACTIVE from inside SetForegroundWindow.
                if !fixed.get() {
                    hide();
                }
                true
            },
            hide,
        );
        assert!(!fixed.get());
        assert_eq!(target, Some("editor"));
        assert_eq!(events.into_inner(), ["activate", "hidden"]);
    }

    #[test]
    fn handoff_restores_blur_policy_when_activation_or_hide_panics() {
        for panic_in_hide in [false, true] {
            let fixed = Cell::new(false);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handoff(
                    &fixed,
                    Some(()),
                    |_| {
                        assert!(fixed.get());
                        assert!(panic_in_hide);
                        true
                    },
                    || panic!("hide failed"),
                );
            }));
            assert!(result.is_err());
            assert!(!fixed.get());
        }
    }

    #[test]
    fn failed_handoff_closes_even_a_fixed_popup_without_a_paste_target() {
        for target in [None, Some("unavailable")] {
            let fixed = Cell::new(true);
            let hidden = Cell::new(0);
            let result = handoff(&fixed, target, |_| false, || hidden.set(hidden.get() + 1));
            assert!(fixed.get());
            assert_eq!(hidden.get(), 1);
            assert!(result.is_none());
        }
    }

    #[test]
    fn hiding_applies_texture_updates_and_frees_and_reports_update_errors() {
        let graphics = Rc::new(D2dContext::new().unwrap());
        let popup = TransientPopupWindow::new(graphics.clone(), HWND::default(), Instant::now());
        let native = MainHostWindow::build(
            graphics,
            ViewBody::Clipboard(Box::new(ClipboardView::new(ClipboardConfig::default()))),
            HWND::default(),
            Some(popup.lifecycle.clone()),
        )
        .unwrap();
        let context = native.0.view.borrow().as_ref().unwrap().context.clone();
        let image = egui::ColorImage::new([1, 1], egui::Color32::WHITE);
        let options = egui::TextureOptions::LINEAR;
        let freed = context.load_texture("freed-on-hide", image.clone(), options);
        {
            let output = context.run(egui::RawInput::default(), |_| {});
            let mut view = native.0.view.borrow_mut();
            let view = view.as_mut().unwrap();
            for (id, delta) in &output.textures_delta.set {
                view.renderer.update(*id, delta).unwrap();
            }
            view.renderer.free(&output.textures_delta.free);
        }
        let mut retained = context.load_texture("created-on-hide", image.clone(), options);
        let freed_id = freed.id();
        drop(freed);

        native.0.hide_popup();

        let events = popup.take_events();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ClipboardPopupEvent::Hidden))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ClipboardPopupEvent::Error(_)))
        );
        {
            let mut view = native.0.view.borrow_mut();
            let view = view.as_mut().unwrap();
            let patch = egui::epaint::ImageDelta::partial([0, 0], image.clone(), options);
            view.renderer.update(retained.id(), &patch).unwrap();
            assert!(view.renderer.update(freed_id, &patch).is_err());
            view.renderer.free(&[retained.id()]);
        }

        // A lost base image must surface through the same event channel as a paint error.
        retained.set_partial([0, 0], image, options);
        popup.lifecycle.hidden.set(None);
        native.0.hide_popup();
        assert!(popup.take_events().iter().any(|event| matches!(
            event,
            ClipboardPopupEvent::Error(error) if error.contains("Texture patch has no base image")
        )));
        assert!(popup.lifecycle.hidden.get().is_some());
    }

    #[test]
    fn cursor_position_modes_ignore_the_previous_popup_location() {
        let mut config = ClipboardConfig::default();
        let remembered = POINT { x: 10, y: 20 };
        for mode in ["followCursor", "center", "dock", "unknown"] {
            config.window.position = mode.into();
            for cursor in [POINT { x: 100, y: 200 }, POINT { x: -500, y: 50 }] {
                assert_eq!(popup_anchor(&config, Some(remembered), cursor), cursor);
            }
        }
        config.window.position = "remember".into();
        let cursor = POINT { x: 100, y: 200 };
        assert_eq!(popup_anchor(&config, Some(remembered), cursor), remembered);
        assert_eq!(popup_anchor(&config, None, cursor), cursor);
        config.window.position = "fixed".into();
        config.window.pos_x = -1000;
        config.window.pos_y = 40;
        assert_eq!(
            popup_anchor(&config, Some(remembered), cursor),
            POINT { x: -1000, y: 40 },
        );
    }

    #[test]
    fn preview_window_rect_handles_high_dpi_edge_avoidance_and_collapse() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let left_side = RECT {
            left: 200,
            top: 100,
            right: 620,
            bottom: 720,
        };
        let expanded = preview_window_rect(left_side, work, 1.0, true, false);
        assert_eq!((expanded.left, expanded.right), (200, 920));
        assert_eq!((expanded.top, expanded.bottom), (100, 720));
        let collapsed = preview_window_rect(expanded, work, 1.0, false, false);
        assert_eq!((collapsed.left, collapsed.right), (200, 620));

        // Expanding near the right edge avoids overflow, and collapsing stays anchored on the right.
        let near_right = RECT {
            left: 1480,
            top: 100,
            right: 1900,
            bottom: 720,
        };
        let expanded_right = preview_window_rect(near_right, work, 1.0, true, false);
        assert_eq!((expanded_right.left, expanded_right.right), (1200, 1920));
        let collapsed_right = preview_window_rect(expanded_right, work, 1.0, false, false);
        assert_eq!((collapsed_right.left, collapsed_right.right), (1500, 1920));

        // High-DPI (150%) scales 420/720 to 630/1080 and respects right docking.
        let docked = RECT {
            left: 1290,
            top: 0,
            right: 1920,
            bottom: 930,
        };
        let docked_wide = preview_window_rect(docked, work, 1.5, true, true);
        assert_eq!((docked_wide.left, docked_wide.right), (840, 1920));
        let docked_narrow = preview_window_rect(docked_wide, work, 1.5, false, true);
        assert_eq!((docked_narrow.left, docked_narrow.right), (1290, 1920));

        // Secondary monitor with negative coordinates and small work area clamping.
        let left_monitor = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1040,
        };
        let neg_near_right = RECT {
            left: -450,
            top: 50,
            right: -30,
            bottom: 670,
        };
        let neg_wide = preview_window_rect(neg_near_right, left_monitor, 1.0, true, false);
        assert_eq!((neg_wide.left, neg_wide.right), (-720, 0));
        let neg_narrow = preview_window_rect(neg_wide, left_monitor, 1.0, false, false);
        assert_eq!((neg_narrow.left, neg_narrow.right), (-420, 0));

        let tiny = RECT {
            left: 0,
            top: 0,
            right: 600,
            bottom: 500,
        };
        let clamped = preview_window_rect(
            RECT {
                left: 50,
                top: 80,
                right: 470,
                bottom: 700,
            },
            tiny,
            1.0,
            true,
            false,
        );
        assert_eq!(
            (clamped.left, clamped.top, clamped.right, clamped.bottom),
            (0, 0, 600, 500)
        );
    }
}
