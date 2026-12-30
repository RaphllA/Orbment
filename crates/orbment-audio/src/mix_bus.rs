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

struct Subscriber {
    slot: Slot,
    wake: Wake,
}

impl Subscriber {
    fn send(&self, frame: Option<Arc<MixerSnapshot>>, notice: Option<String>) {
        if frame.is_none() && notice.is_none() {
            return;
        }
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
}

pub(super) struct Stream {
    engine: MixerEngine,
    subscribers: Vec<Subscriber>,
    last: Option<Arc<MixerSnapshot>>,
    next: Instant,
}

impl Stream {
    fn new(slot: Slot, wake: Wake) -> Self {
        Self {
            engine: MixerEngine::default(),
            subscribers: vec![Subscriber { slot, wake }],
            last: None,
            next: Instant::now(),
        }
    }

    fn add(&mut self, slot: Slot, wake: Wake) {
        let sub = Subscriber { slot, wake };
        if let Some(snapshot) = &self.last {
            sub.send(Some(Arc::clone(snapshot)), None);
        }
        self.subscribers.push(sub);
    }

    fn close(&mut self, slot: &Slot) -> bool {
        self.subscribers.retain(|sub| !Arc::ptr_eq(&sub.slot, slot));
        self.subscribers.is_empty()
    }

    fn apply(&mut self, worker: &mut Worker, slot: &Slot, action: MixerAction) {
        let Some(index) = self
            .subscribers
            .iter()
            .position(|sub| Arc::ptr_eq(&sub.slot, slot))
        else {
            return;
        };
        let route = matches!(
            action,
            MixerAction::Route { .. } | MixerAction::DefaultDevice(_)
        );
        if let Err(e) = self.engine.apply(worker, action) {
            self.subscribers[index].send(None, Some(e.to_string()));
            self.last = None;
        }
        if route {
            self.invalidate();
        } else {
            self.next = self.next.min(Instant::now() + Duration::from_millis(16));
        }
    }

    fn broadcast(&self, frame: Option<&Arc<MixerSnapshot>>, notice: Option<&str>) {
        for sub in &self.subscribers {
            sub.send(frame.map(Arc::clone), notice.map(str::to_owned));
        }
    }

    fn refresh(&mut self, worker: &mut Worker) {
        match self.engine.snapshot(worker) {
            Ok(frame) => {
                let active = frame.apps.iter().any(|a| a.peak > 0.0001);
                self.next = Instant::now() + Duration::from_millis(if active { 50 } else { 140 });
                if self.last.as_deref() != Some(&frame) {
                    let snapshot = Arc::new(frame);
                    self.broadcast(Some(&snapshot), None);
                    self.last = Some(snapshot);
                }
            }
            Err(e) => {
                self.next = Instant::now() + Duration::from_secs(1);
                self.last = None;
                let empty = Arc::default();
                let notice = format!("无法读取音频会话 · {e}");
                self.broadcast(Some(&empty), Some(&notice));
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
        Request::Open(slot, wake) => match current {
            Some(stream) => stream.add(slot, wake),
            None => *current = Some(Box::new(Stream::new(slot, wake))),
        },
        Request::Close(slot) => {
            if current.as_mut().is_some_and(|stream| stream.close(&slot)) {
                *current = None;
            }
        }
        Request::Apply(slot, action) => {
            if let Some(stream) = current {
                stream.apply(worker, &slot, action);
            }
        }
        Request::Foreground(pid, op) => {
            let message = mixer::foreground(worker, pid, op).unwrap_or_else(|err| err.to_string());
            worker.emit(AudioEvent::ForegroundVolume(message));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn subscriber() -> (Slot, Wake, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let wake = count.clone();
        (
            Slot::default(),
            Box::new(move || {
                wake.fetch_add(1, Ordering::Relaxed);
            }),
            count,
        )
    }

    #[test]
    fn two_windows_share_snapshots_and_coalesce_wakes_independently() {
        let (one, first, n1) = subscriber();
        let (two, second, n2) = subscriber();
        let mut stream = Stream::new(one.clone(), first);
        let frame = Arc::new(MixerSnapshot::default());
        stream.broadcast(Some(&frame), None);
        stream.last = Some(frame.clone());
        stream.add(two.clone(), second);
        let received = two.lock().unwrap().snapshot.take().unwrap();
        assert!(Arc::ptr_eq(&received, &frame));
        let next = Arc::new(MixerSnapshot::default());
        stream.broadcast(Some(&next), None);
        assert_eq!(n1.load(Ordering::Relaxed), 1);
        assert_eq!(n2.load(Ordering::Relaxed), 2);
        for slot in [one, two] {
            let pending = slot.lock().unwrap().snapshot.take().unwrap();
            assert!(Arc::ptr_eq(&pending, &next));
        }
    }

    #[test]
    fn only_the_last_matching_close_stops_the_engine() {
        let (one, first, n1) = subscriber();
        let (two, second, n2) = subscriber();
        let mut stream = Stream::new(one.clone(), first);
        stream.add(two.clone(), second);
        assert!(!stream.close(&one));
        assert!(!stream.close(&one));
        stream.broadcast(None, Some("notice"));
        assert_eq!(n1.load(Ordering::Relaxed), 0);
        assert_eq!(n2.load(Ordering::Relaxed), 1);
        assert!(stream.close(&two));
    }
}
