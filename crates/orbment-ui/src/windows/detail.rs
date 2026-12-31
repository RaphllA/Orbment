//! The hover timer runs only while the mouse is over the readout. The expensive
//! ranking query runs off-thread and only for a CPU or memory reading.
use super::*;
use std::{
    collections::HashMap,
    sync::mpsc::{self, Receiver},
    time::Duration,
};
use windows::Win32::System::{
    Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    },
    ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX2},
    Threading::{GetProcessTimes, GetSystemTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
};

pub(super) const TIMER: usize = 11;
#[derive(Default)]
pub(super) struct Hover {
    armed: bool,
    target: Option<(usize, Instant)>,
    popup: Option<NativeWindow>,
    query: Option<Receiver<String>>,
    rank: String,
    last_read: Option<Instant>,
}
impl Hover {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }
}
pub(super) fn arm(surface: &Surface) {
    let Ok(grid) = surface.grid.try_borrow() else {
        return;
    };
    let Some(grid) = grid.as_ref().filter(|g| g.config.show_tool_tip) else {
        return;
    };
    let mut hover = grid.hover.borrow_mut();
    if !hover.armed {
        hover.armed = unsafe { SetTimer(Some(surface.hwnd.get()), TIMER, 100, None) } != 0;
    }
}

pub(super) fn poll(surface: &Surface) {
    let hwnd = surface.hwnd.get();
    let Ok(borrow) = surface.grid.try_borrow() else {
        return;
    };
    if let Some(grid) = borrow.as_ref() {
        let mut hover = grid.hover.borrow_mut();
        match show(surface, grid, &mut hover) {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => tracing::warn!(error=%e,"Taskbar details"),
        }
        hover.clear();
    }
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER);
    }
}
fn show(surface: &Surface, grid: &TaskbarGrid, hover: &mut Hover) -> Result<bool> {
    let hwnd = surface.hwnd.get();
    let mut cursor = POINT::default();
    let mut bounds = RECT::default();
    let dpi = unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return Ok(false);
        }
        GetCursorPos(&mut cursor)?;
        GetWindowRect(hwnd, &mut bounds)?;
        GetDpiForWindow(hwnd).max(96)
    };
    if cursor.x < bounds.left
        || cursor.x >= bounds.right
        || cursor.y < bounds.top
        || cursor.y >= bounds.bottom
    {
        return Ok(false);
    }
    let x = (cursor.x - bounds.left) as f32 * 96. / dpi as f32;
    let positions = grid.readings.positions.borrow();
    let Some(&(_, _, col)) = positions.iter().min_by(|a, b| {
        let dist = |t: &(f32, f32, usize)| (x - (t.0 + t.1) / 2.).abs();
        dist(a).total_cmp(&dist(b))
    }) else {
        return Ok(false);
    };
    let now = Instant::now();
    if hover.target.is_none_or(|(index, _)| index != col) {
        hover.clear();
        hover.armed = true;
        hover.target = Some((col, now));
        return Ok(true);
    }
    if hover
        .target
        .is_some_and(|(_, t)| now.duration_since(t) < Duration::from_millis(300))
    {
        return Ok(true);
    }
    let cache = grid.readings.cached.borrow();
    let Some(metrics) = cache.as_ref() else {
        return Ok(false);
    };
    let overflow = positions.last().is_some_and(|p| p.2 == col) && col + 1 < metrics.columns.len();
    let mut lines = Vec::new();
    let mut rank_bit = 0;
    for (item, &(column, _)) in grid.items.iter().zip(&metrics.slots) {
        if column != col && !(overflow && column > col) {
            continue;
        }
        lines.push(format!("{}    {}", item.name, item.detail));
        if !overflow {
            if let Some(summary) = grid.summary(item.bit) {
                lines.push(summary);
            }
            if matches!(item.bit, 4 | 8) {
                rank_bit = item.bit;
            }
        }
    }
    if rank_bit != 0 {
        if hover
            .last_read
            .is_none_or(|last| now.duration_since(last) > Duration::from_secs(4))
            && hover.query.is_none()
        {
            let (tx, rx) = mpsc::channel();
            std::thread::Builder::new()
                .name("orbment-hover".into())
                .spawn(move || {
                    let _ = tx.send(ranking(rank_bit == 8).unwrap_or_default());
                })?;
            hover.last_read = Some(now);
            hover.query = Some(rx);
        }
        if let Some(rx) = hover.query.as_ref() {
            match rx.try_recv() {
                Ok(data) => {
                    hover.rank = data;
                    hover.query = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => hover.query = None,
                _ => {}
            }
        }
        if !hover.rank.is_empty() {
            lines.push(hover.rank.clone());
        }
    }
    if lines.is_empty() {
        return Ok(false);
    }
    let text = lines.join("\n");
    if hover.popup.is_none() {
        let win = NativeWindow::new(
            surface.context.clone(),
            Appearance {
                text: String::new(),
                font: "Microsoft YaHei UI".into(),
                size: 10.,
                style: 0,
                transparent: None,
                on_left: false,
                snap: false,
                foreground: if grid.light_theme {
                    0x00232a1e
                } else {
                    0x00f6f6f4
                },
                background: if grid.light_theme {
                    0x00f6fafb
                } else {
                    0x00312d27
                },
            },
            false,
        )?;
        hover.popup = Some(win);
    }
    let state = &hover.popup.as_ref().unwrap().0;
    if state.appearance.borrow().text == text {
        return Ok(true);
    }
    state.appearance.borrow_mut().text = text;
    let work = monitor_info(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })?.rcWork;
    let (w, h) = state.dimensions(dpi)?;
    let x = (cursor.x - w / 2).clamp(work.left, (work.right - w).max(work.left));
    let y = if bounds.top - h - 6 >= work.top {
        bounds.top - h - 6
    } else {
        bounds.bottom + 6
    };
    state.position(None, x, y, w, h)?;
    state.paint()?;
    Ok(true)
}

fn ticks(t: FILETIME) -> u64 {
    u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime)
}
fn cpu_total() -> Result<u64> {
    let (mut kernel, mut user) = Default::default();
    unsafe {
        GetSystemTimes(None, Some(&mut kernel), Some(&mut user))?;
    }
    Ok(ticks(kernel) + ticks(user))
}

fn processes(memory: bool) -> Result<HashMap<(u32, u64), (String, u64)>> {
    let mut result = HashMap::new();
    unsafe {
        let list = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut valid = Process32FirstW(list, &mut entry).is_ok();
        while valid {
            let pid = entry.th32ProcessID;
            if pid != 0
                && let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            {
                let (mut created, mut end, mut kernel, mut user) = Default::default();
                let value = if memory {
                    let mut mem = PROCESS_MEMORY_COUNTERS_EX2 {
                        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32,
                        PrivateWorkingSetSize: usize::MAX,
                        ..Default::default()
                    };
                    (GetProcessMemoryInfo(handle, std::ptr::from_mut(&mut mem).cast(), mem.cb)
                        .is_ok()
                        && mem.PrivateWorkingSetSize != usize::MAX)
                        .then_some(mem.PrivateWorkingSetSize as u64)
                } else {
                    GetProcessTimes(handle, &mut created, &mut end, &mut kernel, &mut user)
                        .ok()
                        .map(|_| ticks(kernel) + ticks(user))
                };
                let _ = CloseHandle(handle);
                if let Some(value) = value {
                    let end = entry
                        .szExeFile
                        .iter()
                        .position(|x| *x == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                    result.insert((pid, ticks(created)), (name, value));
                }
            }
            valid = Process32NextW(list, &mut entry).is_ok();
        }
        let _ = CloseHandle(list);
    }
    Ok(result)
}

pub(super) fn ranking(memory: bool) -> Result<String> {
    let mut by_name = HashMap::new();
    let mut add = |name: String, n: u64| *by_name.entry(name).or_insert(0_u64) += n;
    let total = if memory {
        for (_, (name, value)) in processes(true)? {
            add(name, value)
        }
        1
    } else {
        let start = cpu_total()?;
        let first = processes(false)?;
        std::thread::sleep(Duration::from_millis(420));
        for (id, (name, value)) in processes(false)? {
            if let Some((_, last)) = first.get(&id) {
                add(name, value.saturating_sub(*last));
            }
        }
        cpu_total()?.saturating_sub(start).max(1)
    };
    let mut entries: Vec<_> = by_name
        .into_iter()
        .filter(|(_, value)| *value > 0)
        .collect();
    entries.sort_unstable_by_key(|(_, v)| std::cmp::Reverse(*v));
    let mut lines = Vec::new();
    for (name, n) in entries.into_iter().take(3) {
        let display = if memory {
            format!("{:.0} MiB", n as f64 / 1048576.)
        } else {
            format!("{:.1}%", n as f64 * 100. / total as f64)
        };
        lines.push(format!(
            "{}    {display}",
            name.chars().take(32).collect::<String>()
        ));
    }
    Ok(lines.join("\n"))
}
