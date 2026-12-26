use super::*;
use crate::{FileToolsAction, SharedFileToolsState, file_tools::SearchView};
use orbment_core::{config::FileSearchConfig, i18n::tr};

const SEARCH_LOGICAL_WIDTH: f32 = 900.0;
const SEARCH_LOGICAL_HEIGHT: f32 = 620.0;
const SEARCH_WORK_AREA_MARGIN: i32 = 32;

fn popup_physical_size(dpi: u32, work_width: i32, work_height: i32) -> (i32, i32) {
    let scale = dpi.max(96) as f32 / 96.0;
    let desired_w = (SEARCH_LOGICAL_WIDTH * scale).round() as i32;
    let desired_h = (SEARCH_LOGICAL_HEIGHT * scale).round() as i32;
    let margin = (SEARCH_WORK_AREA_MARGIN as f32 * scale).round() as i32;
    let max_w = (work_width - margin).max(320).min(work_width.max(1));
    let max_h = (work_height - margin).max(280).min(work_height.max(1));
    (desired_w.min(max_w), desired_h.min(max_h))
}

fn fit_popup_to_monitor(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return false;
    }
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if monitor.is_invalid() {
            return false;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return false;
        }
        let work_w = (info.rcWork.right - info.rcWork.left).max(1);
        let work_h = (info.rcWork.bottom - info.rcWork.top).max(1);
        let dpi = GetDpiForWindow(hwnd);
        let (target_w, target_h) = popup_physical_size(dpi, work_w, work_h);
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_ok()
            && rect.right - rect.left == target_w
            && rect.bottom - rect.top == target_h
        {
            return false;
        }
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            target_w,
            target_h,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .is_ok()
    }
}

fn prepare_search_refresh(state: &SharedFileToolsState) {
    if let Ok(mut state) = state.lock() {
        state.search_query = None;
    }
}

/// Search shares the host's IME, popup placement, focus-loss and graphics lifecycle.
pub struct SearchPopupWindow {
    graphics: RefCell<Rc<D2dContext>>,
    native: RefCell<Option<MainHostWindow>>,
    lifecycle: Rc<PopupLifecycle>,
    state: SharedFileToolsState,
    events: RefCell<Vec<SettingsEvent>>,
    wake_hwnd: HWND,
    revision: Cell<Option<u64>>,
}
impl SearchPopupWindow {
    pub fn new(
        graphics: Rc<D2dContext>,
        wake_hwnd: HWND,
        state: SharedFileToolsState,
        started: Instant,
    ) -> Self {
        let mut placement = ClipboardConfig::default();
        placement.window.position = "center".into();
        Self {
            graphics: RefCell::new(graphics),
            native: RefCell::new(None),
            state,
            events: RefCell::new(Vec::new()),
            wake_hwnd,
            revision: Cell::new(None),
            lifecycle: Rc::new(PopupLifecycle {
                config: RefCell::new(placement),
                events: RefCell::new(Vec::new()),
                hidden: Cell::new(Some(Instant::now())),
                last_active: Cell::new(HWND::default()),
                position: Cell::new(None),
                fixed: Cell::new(false),
                start: started,
                search: true,
                panel: false,
            }),
        }
    }
    pub fn show(&self, config: &FileSearchConfig) -> Result<()> {
        anyhow::ensure!(config.enabled, tr("file_tools.disabled"));
        if self.is_visible() {
            if let Some(native) = self.native.borrow().as_ref() {
                native.show();
            }
            return Ok(());
        }
        let foreground = unsafe { GetForegroundWindow() };
        self.lifecycle.last_active.set(foreground);
        if self
            .native
            .borrow()
            .as_ref()
            .is_none_or(|native| !native.is_alive())
        {
            self.unload();
            let native = MainHostWindow::create(
                self.graphics.borrow().clone(),
                ViewBody::Search(Box::new(SearchView::new(self.state.clone()))),
                self.wake_hwnd,
                Some(self.lifecycle.clone()),
            )?;
            *self.native.borrow_mut() = Some(native);
        } else if let Some(native) = self.native.borrow().as_ref()
            && let Some(view) = native.0.view.borrow_mut().as_mut()
        {
            view.body = ViewBody::Search(Box::new(SearchView::new(self.state.clone())));
        }
        let native = self.native.borrow();
        let native = native.as_ref().context("Search popup was not created")?;
        native.0.position_popup()?;
        if fit_popup_to_monitor(native.hwnd()) {
            native.0.position_popup()?;
        }
        prepare_search_refresh(&self.state);
        self.lifecycle.hidden.set(None);
        native
            .0
            .emit(SettingsEvent::FileTools(FileToolsAction::SearchOpened));
        native.show();
        Ok(())
    }
    pub fn hide(&self) {
        if let Some(native) = self.native.borrow().as_ref() {
            native.0.hide_popup();
        }
    }
    pub fn is_visible(&self) -> bool {
        self.lifecycle.hidden.get().is_none()
            && self
                .native
                .borrow()
                .as_ref()
                .is_some_and(MainHostWindow::is_alive)
    }
    pub fn hwnd(&self) -> HWND {
        self.native
            .borrow()
            .as_ref()
            .map_or(HWND::default(), MainHostWindow::hwnd)
    }
    pub fn take_events(&self) -> Vec<SettingsEvent> {
        let mut events = std::mem::take(&mut *self.events.borrow_mut());
        if let Some(native) = self.native.borrow().as_ref() {
            events.extend(native.take_events());
        }
        events
    }
    pub fn hidden_since(&self) -> Option<Instant> {
        if self.hwnd().is_invalid() {
            None
        } else {
            self.lifecycle.hidden.get()
        }
    }
    pub fn idle_deadline_ms(&self, idle_seconds: u64) -> Option<u64> {
        self.hidden_since().map(|hidden| {
            (hidden.duration_since(self.lifecycle.start).as_millis() as u64)
                .saturating_add(idle_seconds.saturating_mul(1000))
        })
    }
    pub fn tick(&self, idle_seconds: u64) {
        if let Some(hidden) = self.hidden_since() {
            if hidden.elapsed() >= Duration::from_secs(idle_seconds) {
                self.unload();
            }
        } else if let Some(native) = self.native.borrow().as_ref() {
            let revision = self.state.lock().ok().map(|state| state.revision);
            if self.revision.replace(revision) != revision {
                native.0.request_repaint();
            }
        }
    }
    fn unload(&self) {
        let native = self.native.borrow_mut().take();
        if let Some(native) = &native {
            self.events.borrow_mut().extend(native.take_events());
        }
        drop(native);
        self.revision.set(None);
    }
    pub fn rebuild_graphics(&self, graphics: Rc<D2dContext>) -> Result<()> {
        if let Some(native) = self.native.borrow().as_ref() {
            native.rebuild_graphics(graphics.clone())?;
        }
        *self.graphics.borrow_mut() = graphics;
        Ok(())
    }
}
impl Drop for SearchPopupWindow {
    fn drop(&mut self) {
        self.hide();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FileToolsState;
    use std::sync::Mutex;

    #[test]
    fn popup_physical_size_scales_for_high_dpi_and_clamps_to_small_work_area() {
        assert_eq!(popup_physical_size(96, 1920, 1040), (900, 620));
        assert_eq!(popup_physical_size(144, 2560, 1380), (1350, 930));
        let (small_w, small_h) = popup_physical_size(144, 1024, 540);
        assert!((320..=1024 - 48).contains(&small_w));
        assert!((280..=540 - 48).contains(&small_h));
        let (hidpi_w, hidpi_h) = popup_physical_size(192, 1280, 720);
        assert!(hidpi_w <= 1280 - 64 && hidpi_h <= 720 - 64);
    }

    #[test]
    fn prepare_search_refresh_clears_stale_query_only() {
        let state = Arc::new(Mutex::new(FileToolsState {
            search_query: Some(String::new()),
            busy: false,
            error: Some("keep-error".into()),
            ..Default::default()
        }));
        prepare_search_refresh(&state);
        let guard = state.lock().unwrap();
        assert!(guard.search_query.is_none());
        assert!(!guard.busy);
        assert_eq!(guard.error.as_deref(), Some("keep-error"));
    }
}
