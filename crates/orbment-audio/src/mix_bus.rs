//! Only the open panel owns a session cache. COM objects never cross out of the audio MTA.
use super::{AudioEvent, AudioService, Command, Worker};
use crate::mixer::{self, ForegroundOp, MixerAction, MixerEngine, MixerSnapshot};
use anyhow::{Result, ensure};
use std::{
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId,
};

type Slot = Arc<Mutex<MixerUpdate>>;
#[derive(Default)]
pub struct MixerUpdate {
    pub snapshot: Option<Arc<MixerSnapshot>>,
    pub notice: Option<String>,
}

pub struct MixerClient {
    tx: Sender<Command>,
    slot: Slot,
}

impl MixerClient {
    pub fn take_update(&self) -> MixerUpdate {
        std::mem::take(&mut *self.slot.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn apply(&self, action: MixerAction) -> Result<()> {
        self.tx
            .send(Command::Mixer(Request::Apply(self.slot.clone(), action)))
            .map_err(|_| anyhow::anyhow!("音频服务已停止"))
    }
}
impl Drop for MixerClient {
    fn drop(&mut self) {
        let _ = self
            .tx
            .send(Command::Mixer(Request::Close(self.slot.clone())));
    }
}

type Wake = Box<dyn Fn() + Send>;
pub(super) enum Request {
    Open(Slot, Wake),
    Apply(Slot, MixerAction),
    Close(Slot),
    Foreground(u32, ForegroundOp),
}
impl AudioService {
    pub fn open_mixer(&self, wake: impl Fn() + Send + 'static) -> Result<MixerClient> {
        let slot = Slot::default();
        self.send(Command::Mixer(Request::Open(slot.clone(), Box::new(wake))))?;
        Ok(MixerClient {
            tx: self.sender.clone(),
            slot,
        })
    }

    pub fn foreground_volume(&self, op: ForegroundOp) -> Result<()> {
        // Resolve before posting, so a subsequent focus change cannot redirect the command.
        let hwnd = unsafe { GetForegroundWindow() };
        let mut class = [0u16; 128];
        let n = unsafe { GetClassNameW(hwnd, &mut class) }.max(0) as usize;
        let desktop = matches!(
            String::from_utf16_lossy(&class[..n]).as_str(),
            "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "Progman" | "WorkerW"
        );
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        ensure!(
            !desktop && pid != 0 && pid != std::process::id(),
            "请先切到要调节音量的应用"
        );
        self.send(Command::Mixer(Request::Foreground(pid, op)))
    }
}

pub(super) struct Stream {
    engine: MixerEngine,
    slot: Slot,
    wake: Wake,
    last: Option<Arc<MixerSnapshot>>,
    next: Instant,
}

impl Stream {
    fn send(&self, frame: Option<Arc<MixerSnapshot>>, notice: Option<String>) {
        let mut pending = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        let wake = pending.snapshot.is_none() && pending.notice.is_none();
        if frame.is_some() {
            pending.snapshot = frame;
        }
        if notice.is_some() {
            pending.notice = notice;
        }
        drop(pending);
        if wake {
            (self.wake)();
        }
    }
    fn refresh(&mut self, worker: &mut Worker) {
        match self.engine.snapshot(worker) {
            Ok(frame) => {
                let active = frame.apps.iter().any(|a| a.peak > 0.0001);
                self.next = Instant::now() + Duration::from_millis(if active { 50 } else { 140 });
                if self.last.as_deref() != Some(&frame) {
                    let snapshot = Arc::new(frame);
                    self.last = Some(snapshot.clone());
                    self.send(Some(snapshot), None);
                }
            }
            Err(e) => {
                self.next = Instant::now() + Duration::from_secs(1);
                self.last = None;
                self.send(
                    Some(Arc::default()),
                    Some(format!("无法读取音频会话 · {e}")),
                );
            }
        }
    }
    pub(super) fn invalidate(&mut self) {
        self.engine.invalidate();
        self.next = Instant::now();
    }
    // Use the original blocking receive whenever the mixer is closed.
    pub(super) fn wait(&mut self, worker: &mut Worker, rx: &Receiver<Command>) -> Option<Command> {
        loop {
            if self.next <= Instant::now() {
                self.refresh(worker);
            }
            match rx.recv_timeout(self.next.saturating_duration_since(Instant::now())) {
                Ok(cmd) => return Some(cmd),
                Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

pub(super) fn dispatch(request: Request, current: &mut Option<Box<Stream>>, worker: &mut Worker) {
    match request {
        Request::Open(slot, wake) => {
            *current = Some(Box::new(Stream {
                slot,
                wake,
                engine: MixerEngine::default(),
                last: None,
                next: Instant::now(),
            }));
        }
        Request::Close(slot) => {
            if current
                .as_ref()
                .is_some_and(|s| Arc::ptr_eq(&s.slot, &slot))
            {
                *current = None;
            }
        }
        Request::Apply(slot, action) => {
            if let Some(s) = current
                && Arc::ptr_eq(&s.slot, &slot)
            {
                let route = matches!(
                    action,
                    MixerAction::Route { .. } | MixerAction::DefaultDevice(_)
                );
                if let Err(e) = s.engine.apply(worker, action) {
                    s.send(None, Some(format!("{e}")));
                    s.last = None;
                }
                if route {
                    s.invalidate();
                } else {
                    s.next = s.next.min(Instant::now() + Duration::from_millis(16));
                }
            }
        }
        Request::Foreground(pid, op) => {
            let message = mixer::foreground(worker, pid, op).unwrap_or_else(|err| err.to_string());
            worker.emit(AudioEvent::ForegroundVolume(message));
        }
    }
}
