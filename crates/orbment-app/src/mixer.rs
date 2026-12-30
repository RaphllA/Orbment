mod panel;

use anyhow::Result;
use orbment_audio::{AudioService, MixerClient, mixer::MixerSnapshot};
use orbment_ui::{D2dContext, PopupPanel, SettingsEvent, TransientPanelWindow};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{HWND, POINT},
    Graphics::Gdi::{
        GetMonitorInfoW, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    },
    UI::{
        HiDpi::GetDpiForWindow,
        WindowsAndMessaging::{
            GetCursorPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
            SetForegroundWindow, SetWindowPos,
        },
    },
};

// Each surface owns its editing state and one lightweight subscription.
// Both views share the same snapshots and the same MTA sampler.
struct LiveMixer {
    state: panel::PanelState,
    client: MixerClient,
    current: Arc<MixerSnapshot>,
    notice: Option<(String, Instant)>,
}

impl LiveMixer {
    fn connect(service: &AudioService, hwnd: HWND) -> Result<Self> {
        let raw = hwnd.0 as usize;
        let client = service.open_mixer(move || unsafe {
            let _ = InvalidateRect(Some(HWND(raw as *mut _)), None, false);
        })?;
        Ok(Self {
            state: Default::default(),
            client,
            current: Arc::default(),
            notice: None,
        })
    }

    fn frame<R>(
        &mut self,
        ctx: &egui::Context,
        draw: impl FnOnce(
            &mut panel::PanelState,
            &MixerSnapshot,
            Option<&str>,
            &mut Vec<orbment_audio::mixer::MixerAction>,
        ) -> R,
    ) -> R {
        let update = self.client.take_update();
        if let Some(snapshot) = update.snapshot {
            self.current = snapshot;
        }
        if let Some(text) = update.notice {
            self.notice = Some((text, Instant::now() + Duration::from_secs(4)));
        }
        if let Some((_, until)) = self.notice.as_ref() {
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.notice = None;
            } else {
                ctx.request_repaint_after(remaining);
            }
        }
        let mut actions = Vec::new();
        let result = draw(
            &mut self.state,
            &self.current,
            self.notice.as_ref().map(|(s, _)| s.as_str()),
            &mut actions,
        );
        for action in actions {
            if let Err(e) = self.client.apply(action) {
                self.notice = Some((e.to_string(), Instant::now() + Duration::from_secs(4)));
                ctx.request_repaint();
                break;
            }
        }
        result
    }
}

pub(crate) fn inline(
    service: &AudioService,
    hwnd: HWND,
) -> Result<impl FnMut(&mut egui::Ui) + use<>> {
    let mut live = LiveMixer::connect(service, hwnd)?;
    Ok(move |ui: &mut egui::Ui| {
        live.frame(&ui.ctx().clone(), |state, snapshot, notice, actions| {
            state.draw_inline(ui, snapshot, notice, actions);
        });
    })
}

#[derive(Default)]
struct Shared {
    live: RefCell<Option<LiveMixer>>,
    close: Cell<bool>,
}

struct Panel {
    shared: Rc<Shared>,
    wake: HWND,
}
impl PopupPanel for Panel {
    fn title(&self) -> String {
        "Orbment · 应用混音".into()
    }

    fn ui(&mut self, ctx: &egui::Context) {
        if let Some(live) = self.shared.live.borrow_mut().as_mut()
            && live.frame(ctx, |state, snapshot, notice, actions| {
                state.draw(ctx, snapshot, notice, actions)
            })
        {
            self.shared.close.set(true);
            orbment_ui::wake(self.wake);
        }
    }
}

pub(crate) struct MixerWindow {
    win: TransientPanelWindow,
    shared: Rc<Shared>,
}
impl MixerWindow {
    pub(crate) fn open(
        service: &AudioService,
        graphics: Rc<D2dContext>,
        wake: HWND,
    ) -> Result<Self> {
        let shared = Rc::new(Shared::default());
        let panel = Panel {
            shared: shared.clone(),
            wake,
        };
        let win = TransientPanelWindow::new(graphics, wake, Box::new(panel), Instant::now());
        win.set_dismiss_on_blur(true);
        win.prepare_panel()?;
        let hwnd = win.hwnd();
        *shared.live.borrow_mut() = Some(LiveMixer::connect(service, hwnd)?);
        let mixer = Self { win, shared };
        place(hwnd)?;
        mixer.win.request_repaint();
        Ok(mixer)
    }
    pub(crate) fn visible(&self) -> bool {
        self.win.is_visible() && !self.shared.close.get()
    }
    pub(crate) fn events(&self) -> Vec<SettingsEvent> {
        self.win.take_events()
    }
    pub(crate) fn rebuild(&self, graphics: Rc<D2dContext>) -> Result<()> {
        self.win.rebuild_graphics(graphics)
    }
}
impl Drop for MixerWindow {
    fn drop(&mut self) {
        self.shared.live.borrow_mut().take();
        self.win.unload();
    }
}

fn place(hwnd: HWND) -> Result<()> {
    unsafe {
        let mut anchor = POINT::default();
        GetCursorPos(&mut anchor)?;
        let monitor = MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info).ok()?;
        let work = info.rcWork;
        SetWindowPos(
            hwnd,
            None,
            anchor.x,
            anchor.y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )?;
        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let width = (448 * dpi / 96).min(work.right - work.left);
        let height = (590 * dpi / 96).min(work.bottom - work.top);
        let x = (anchor.x - width / 2).clamp(work.left, work.right - width);
        let y = (anchor.y - height / 2).clamp(work.top, work.bottom - height);
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            width,
            height,
            SWP_SHOWWINDOW,
        )?;
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}
