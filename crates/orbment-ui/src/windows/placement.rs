//! Query only taskbar geometry, off the UI thread, while automatic placement is enabled.
use super::*;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use windows::{
    Win32::{System::Com::*, UI::Accessibility::*},
    core::Interface,
};

pub(super) struct Tracker {
    bounds: Arc<Mutex<Option<Vec<RECT>>>>,
    _stop: mpsc::Sender<()>,
}

use windows::Win32::{
    System::Variant::VARIANT,
    UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
};

// The native tray spans the XAML host. Keep only the shell's button group
// and fixed anchors. Reading their geometry doesn't need any window titles.
struct Buttons {
    root: HWND,
    group: IUIAutomationElement,
    anchors: Vec<IUIAutomationElement>,
    request: IUIAutomationCacheRequest,
    all: IUIAutomationCondition,
    expires: Instant,
}

impl Buttons {
    fn find(automation: &IUIAutomation, root: HWND) -> windows::core::Result<Self> {
        unsafe {
            let host = automation.ElementFromHandle(root)?;
            let request = automation.CreateCacheRequest()?;
            request.SetTreeFilter(&automation.RawViewCondition()?)?;
            request.AddProperty(UIA_BoundingRectanglePropertyId)?;
            let find = |id: &str| -> windows::core::Result<IUIAutomationElement> {
                let by_id = automation
                    .CreatePropertyCondition(UIA_AutomationIdPropertyId, &VARIANT::from(id))?;
                host.FindFirstBuildCache(TreeScope_Descendants, &by_id, &request)
            };
            let group = find("TaskbarFrameRepeater")?;
            let anchors = ["WidgetsButton", "SystemTrayIcon", "NotifyItemIcon"]
                .into_iter()
                .filter_map(|id| find(id).ok())
                .collect();
            Ok(Self {
                root,
                group,
                anchors,
                request,
                all: automation.CreateTrueCondition()?,
                expires: Instant::now() + Duration::from_secs(30),
            })
        }
    }
    fn rectangles(&self) -> windows::core::Result<Vec<RECT>> {
        unsafe {
            let list =
                self.group
                    .FindAllBuildCache(TreeScope_Children, &self.all, &self.request)?;
            let mut result = Vec::new();
            let valid = |r: &RECT| r.left < r.right && r.top < r.bottom;
            for index in 0..list.Length()? {
                if let Ok(rect) = list.GetElement(index)?.CachedBoundingRectangle()
                    && valid(&rect)
                {
                    result.push(rect);
                }
            }
            if result.is_empty()
                && let Ok(rect) = self.group.CurrentBoundingRectangle()
                && valid(&rect)
            {
                result.push(rect)
            }
            for anchor in &self.anchors {
                if let Ok(rect) = anchor.CurrentBoundingRectangle()
                    && valid(&rect)
                {
                    result.push(rect);
                }
            }
            Ok(result)
        }
    }
}

fn button_rects(
    automation: &IUIAutomation,
    hwnd: HWND,
    cache: &mut Option<Buttons>,
) -> windows::core::Result<Vec<RECT>> {
    let root = unsafe {
        FindWindowExW(
            Some(hwnd),
            None,
            w!("Windows.UI.Composition.DesktopWindowContentBridge"),
            None,
        )
    }?;
    if cache
        .as_ref()
        .is_none_or(|buttons| buttons.root != root || buttons.expires <= Instant::now())
    {
        *cache = Some(Buttons::find(automation, root)?);
    }
    let result = cache.as_ref().unwrap().rectangles();
    if !result.as_ref().is_ok_and(|rects| !rects.is_empty()) {
        *cache = None;
    }
    result
}

impl Tracker {
    pub(super) fn start(owner: HWND) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let bounds = Arc::new(Mutex::new(None));
        let result = bounds.clone();
        let owner = owner.0 as usize;
        std::thread::Builder::new()
            .name("orbment-tray-layout".into())
            .spawn(move || unsafe {
                let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let initialized = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
                {
                    let automation: windows::core::Result<IUIAutomation> =
                        CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER);
                    if let Ok(ref uia) = automation
                        && let Ok(options) = uia.cast::<IUIAutomation2>()
                    {
                        let _ = options.SetConnectionTimeout(450);
                        let _ = options.SetTransactionTimeout(450);
                    }
                    let mut last = None;
                    let mut cache = None;
                    loop {
                        if let Ok(hwnd) = FindWindowW(w!("Shell_TrayWnd"), None) {
                            let mut bar = RECT::default();
                            let _ = GetWindowRect(hwnd, &mut bar);
                            let mut tray = RECT::default();
                            if let Ok(notify) =
                                FindWindowExW(Some(hwnd), None, w!("TrayNotifyWnd"), None)
                            {
                                let _ = GetWindowRect(notify, &mut tray);
                            }
                            let mut bounds = Vec::new();
                            if let Ok(ref uia) = automation {
                                match button_rects(uia, hwnd, &mut cache) {
                                    Ok(rects) => bounds = rects,
                                    Err(e) => tracing::debug!(%e,"Taskbar geometry unavailable"),
                                }
                            }
                            // Native widgets such as another monitor can move independently.
                            let mut occupied = Occupied {
                                own: HWND(owner as *mut _),
                                rectangles: Vec::new(),
                            };
                            let _ = EnumChildWindows(
                                Some(hwnd),
                                Some(collect_occupied),
                                LPARAM((&mut occupied as *mut Occupied) as isize),
                            );
                            let native: Vec<_> = occupied
                                .rectangles
                                .into_iter()
                                .filter(|r| r.right - r.left < (bar.right - bar.left) / 2)
                                .collect();
                            let geometry = (bar, tray, native);
                            let mut data = result.lock().unwrap_or_else(|e| e.into_inner());
                            if data.as_ref() != Some(&bounds) {
                                *data = Some(bounds);
                                last = None;
                            }
                            drop(data);
                            if last.as_ref() != Some(&geometry) {
                                last = Some(geometry);
                                if owner != 0 {
                                    let _ = PostMessageW(
                                        Some(HWND(owner as *mut _)),
                                        LAYOUT_MESSAGE,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
                                }
                            }
                        }
                        if !matches!(
                            rx.recv_timeout(Duration::from_secs(2)),
                            Err(mpsc::RecvTimeoutError::Timeout)
                        ) {
                            break;
                        }
                    }
                }
                if initialized {
                    CoUninitialize();
                }
            })?;
        Ok(Self { bounds, _stop: tx })
    }

    pub(super) fn ready(&self) -> bool {
        self.bounds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
    pub(super) fn space(
        &self,
        bar: RECT,
        own: HWND,
        tray: Option<RECT>,
        width: i32,
        left: bool,
        dpi: u32,
    ) -> Option<(i32, i32)> {
        let px = |x: i32| x * dpi as i32 / 96;
        let mut occupied = Occupied {
            own,
            rectangles: Vec::new(),
        };
        unsafe {
            if let Ok(taskbar) = FindWindowW(w!("Shell_TrayWnd"), None) {
                let _ = EnumChildWindows(
                    Some(taskbar),
                    Some(collect_occupied),
                    LPARAM((&mut occupied as *mut Occupied) as isize),
                );
            }
        }
        // Full-width XAML containers aren't buttons. Include small native children
        // (third-party widgets) even when UI Automation cannot see them.
        let mut ranges: Vec<_> = occupied
            .rectangles
            .iter()
            .filter(|r| {
                r.right - r.left < (bar.right - bar.left) / 2
                    && r.top < bar.bottom
                    && r.bottom > bar.top
            })
            .map(|r| (r.left, r.right))
            .collect();
        let data = self.bounds.lock().unwrap_or_else(|e| e.into_inner());
        let data = data.as_deref()?;
        if data.is_empty() {
            ranges.push((bar.left, bar.left + px(150)));
            let mid = bar.left + (bar.right - bar.left) / 2;
            ranges.push((mid - px(210), mid + px(210)));
        } else {
            for r in data.iter().filter(|r| {
                r.top < bar.bottom && r.bottom > bar.top && r.right - r.left < bar.right - bar.left
            }) {
                ranges.push((r.left, r.right));
            }
        }
        let end = tray.map_or(bar.right - px(245), |r| r.left);
        free_span(bar.left, end, &mut ranges, width, left, px(5), px(54))
    }
}

fn free_span(
    start: i32,
    end: i32,
    occupied: &mut [(i32, i32)],
    width: i32,
    left: bool,
    pad: i32,
    min: i32,
) -> Option<(i32, i32)> {
    let mut result = None;
    let mut cursor = start + pad;
    occupied.sort_unstable();
    for (a, b) in occupied.iter().copied().chain(std::iter::once((end, end))) {
        if b <= start || a > end {
            continue;
        }
        let edge = (a - pad).min(end - pad);
        let size = edge - cursor;
        if size >= min {
            let prev = result.map_or(0, |(l, r)| r - l);
            if prev == 0 || size >= width || (size > prev && prev < width) {
                result = Some((cursor, edge));
                if left && size >= width {
                    return result;
                }
            }
        }
        cursor = cursor.max(b + pad);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prefer_free_side_without_overlapping_buttons() {
        let mut busy = [(405, 790), (0, 45), (40, 125), (800, 835)];
        assert_eq!(
            free_span(0, 1200, &mut busy, 260, true, 5, 54),
            Some((130, 400))
        );
        assert_eq!(
            free_span(0, 1200, &mut busy, 260, false, 5, 54),
            Some((840, 1195))
        );
        assert_eq!(
            free_span(0, 910, &mut busy, 390, false, 5, 54),
            Some((130, 400))
        );
        assert_eq!(free_span(0, 830, &mut [(0, 815)], 120, true, 5, 54), None);
    }
}

#[cfg(test)]
#[test]
#[ignore = "Read only test with the Windows taskbar present"]
fn native_placement() -> Result<()> {
    let previous =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let mut bar = RECT::default();
    let hwnd = unsafe { FindWindowW(w!("Shell_TrayWnd"), None)? };
    unsafe {
        GetWindowRect(hwnd, &mut bar)?;
    }
    let mut tray = RECT::default();
    let tray = unsafe {
        FindWindowExW(Some(hwnd), None, w!("TrayNotifyWnd"), None)
            .ok()
            .and_then(|t| GetWindowRect(t, &mut tray).ok().map(|_| tray))
    };
    let started = Instant::now();
    let tracker = Tracker::start(HWND::default())?;
    while !tracker.ready() && started.elapsed() < Duration::from_secs(4) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let elapsed = started.elapsed().as_millis();
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    let space = tracker.space(bar, HWND::default(), tray, 400, false, dpi);
    unsafe {
        let _ = SetThreadDpiAwarenessContext(previous);
    }
    let guard = tracker.bounds.lock().unwrap();
    let data = guard.as_ref().unwrap();
    println!(
        "{} buttons, {}ms initial, bar {:?}, tray {:?}, free {:?}, dpi {}",
        data.len(),
        elapsed,
        (bar.left, bar.right),
        tray.map(|t| t.left),
        space,
        dpi
    );
    assert!(!data.is_empty());
    if let Some((l, r)) = space {
        assert!(
            data.iter()
                .filter(|x| x.bottom > bar.top && x.top < bar.bottom)
                .all(|x| x.left >= r || x.right <= l)
        );
    }
    drop(guard);
    for memory in [true, false] {
        let started = Instant::now();
        let rows = super::detail::ranking(memory)?.lines().count();
        println!(
            "Memory={memory}: {rows} rows, {}ms",
            started.elapsed().as_millis()
        );
        assert!((1..=3).contains(&rows));
    }
    Ok(())
}
