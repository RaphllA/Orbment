use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use orbment_core::{
    config::{AppSoundRule, AudioDeviceSelection},
    i18n::tr,
};
use windows::{
    Win32::{
        Foundation::{S_FALSE, S_OK},
        Media::Audio::{
            AudioSessionStateExpired,
            Endpoints::{IAudioEndpointVolume, IAudioMeterInformation},
            IAudioSessionControl, IAudioSessionControl2, IAudioSessionManager2, ISimpleAudioVolume,
            eRender,
        },
        System::Com::{CLSCTX_ALL, CoTaskMemFree},
    },
    core::{Interface, PWSTR},
};

use crate::{
    Worker,
    app_routing::{AppRouting, PersistedRoute},
    processes,
};

const REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const PEAK_DECAY_TAU_SECS: f32 = 0.25;
const PEAK_FLOOR: f32 = 0.005;
const FOREGROUND_STEP: u8 = 5;
const SYSTEM_SOUNDS_NAME: &str = "系统声音";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForegroundOp {
    Up,
    Down,
    Mute,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MixerAction {
    DeviceVolume { id: String, level: u8 },
    DeviceMute { id: String },
    DefaultDevice(String),
    AppVolume { key: String, level: u8 },
    AppMute { key: String },
    Route { key: String, target: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    Follow,
    Fixed(String),
    Unknown,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    pub id: String,
    pub name: String,
    pub level: u8,
    pub muted: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppRow {
    pub key: String,
    pub name: String,
    pub output_id: String,
    pub route: Route,
    pub level: u8,
    pub muted: bool,
    pub peak: f32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MixerSnapshot {
    pub outputs: Vec<Output>,
    pub default_id: Option<String>,
    pub apps: Vec<AppRow>,
}

struct CachedDevice {
    id: String,
    name: String,
    endpoint_volume: Option<IAudioEndpointVolume>,
    last_level: u8,
    last_muted: bool,
}

struct CachedSession {
    pid: u32,
    control: IAudioSessionControl,
    volume: ISimpleAudioVolume,
    meter: Option<IAudioMeterInformation>,
}

#[derive(Clone)]
enum RowKind {
    SystemSounds,
    Exe { path: String, norm_path: String },
    PidOnly(u32),
    SessionOnly,
}

struct CachedRow {
    key: String,
    name: String,
    has_display_name: bool,
    output_id: String,
    kind: RowKind,
    route: Route,
    sessions: Vec<CachedSession>,
}

#[derive(Default)]
pub(super) struct MixerEngine {
    last_scan: Option<Instant>,
    last_snapshot: Option<Instant>,
    devices: Vec<CachedDevice>,
    rows: Vec<CachedRow>,
    peaks: HashMap<String, f32>,
    routing_unavailable: bool,
    routing: Option<AppRouting>,
    default_id: Option<String>,
}

impl MixerEngine {
    pub(super) fn snapshot(&mut self, worker: &mut Worker) -> Result<MixerSnapshot> {
        if self
            .last_scan
            .is_none_or(|instant| instant.elapsed() >= REFRESH_INTERVAL)
        {
            self.rescan(worker);
        }

        let now = Instant::now();
        let dt = self.last_snapshot.map_or(0.05, |previous| {
            now.saturating_duration_since(previous)
                .as_secs_f32()
                .clamp(0.0, 0.5)
        });
        self.last_snapshot = Some(now);

        let default_id = self.default_id.clone();
        let mut stale = false;
        let mut outputs = Vec::with_capacity(self.devices.len());
        for device in &mut self.devices {
            if let Some(volume) = &device.endpoint_volume {
                match read_endpoint_volume(volume) {
                    Ok((level, muted)) => {
                        device.last_level = level;
                        device.last_muted = muted;
                    }
                    Err(_) => stale = true,
                }
            }
            outputs.push(Output {
                id: device.id.clone(),
                name: device.name.clone(),
                level: device.last_level,
                muted: device.last_muted,
            });
        }

        let mut apps = Vec::with_capacity(self.rows.len());
        for row in &self.rows {
            let Some((level, muted, raw_peak, saw_dead)) = read_row_state(&row.sessions) else {
                stale = true;
                continue;
            };
            if saw_dead {
                stale = true;
            }
            let prev = self.peaks.get(&row.key).copied().unwrap_or(0.0);
            let peak = smooth_peak(prev, raw_peak, dt);
            self.peaks.insert(row.key.clone(), peak);
            apps.push(AppRow {
                key: row.key.clone(),
                name: row.name.clone(),
                output_id: row.output_id.clone(),
                route: row.route.clone(),
                level,
                muted,
                peak,
            });
        }

        // A failing endpoint must not force a full device scan every meter tick.
        if stale
            && self
                .last_scan
                .is_some_and(|t| t.elapsed() >= Duration::from_millis(450))
        {
            self.last_scan = None;
        }
        Ok(MixerSnapshot {
            outputs,
            default_id,
            apps,
        })
    }

    pub(super) fn apply(&mut self, worker: &mut Worker, action: MixerAction) -> Result<()> {
        match action {
            MixerAction::DeviceVolume { id, level } => {
                let volume = self.resolve_device_volume(worker, &id)?;
                unsafe {
                    volume.SetMasterVolumeLevelScalar(level_to_scalar(level), std::ptr::null())
                }
                .context("设置输出设备音量失败")
            }
            MixerAction::DeviceMute { id } => {
                let volume = self.resolve_device_volume(worker, &id)?;
                let muted = unsafe { volume.GetMute() }
                    .context("读取输出设备静音状态失败")?
                    .as_bool();
                unsafe { volume.SetMute(!muted, std::ptr::null()) }
                    .context("切换输出设备静音状态失败")
            }
            MixerAction::DefaultDevice(id) => {
                // Prevent switch_foreground_program from routing the menu foreground app.
                let saved_menu_foreground = worker.menu_foreground.take();
                let result = worker.switch_device(eRender, Some(id), None);
                worker.menu_foreground = saved_menu_foreground;
                result?;
                self.invalidate();
                Ok(())
            }
            MixerAction::AppVolume { key, level } => {
                self.ensure_scanned(worker);
                let row = self
                    .rows
                    .iter()
                    .find(|row| row.key == key)
                    .ok_or_else(|| anyhow!("未找到对应的应用音频会话"))?;
                let scalar = level_to_scalar(level);
                let (succeeded, last_err) = apply_sessions(&row.sessions, |volume| {
                    unsafe { volume.SetMasterVolume(scalar, std::ptr::null()) }
                        .map_err(anyhow::Error::from)
                });
                if let Some(err) = last_err {
                    self.last_scan = None;
                    return Err(err.context("部分会话已失效，请重试"));
                }
                if succeeded == 0 {
                    bail!("当前应用没有可控制的音频会话");
                }
                Ok(())
            }
            MixerAction::AppMute { key } => {
                self.ensure_scanned(worker);
                let row = self
                    .rows
                    .iter()
                    .find(|row| row.key == key)
                    .ok_or_else(|| anyhow!("未找到对应的应用音频会话"))?;
                let (_, muted, _, _) = read_row_state(&row.sessions)
                    .ok_or_else(|| anyhow!("当前应用没有可控制的音频会话"))?;
                let next_muted = !muted;
                let (succeeded, last_err) = apply_sessions(&row.sessions, |volume| {
                    unsafe { volume.SetMute(next_muted, std::ptr::null()) }
                        .map_err(anyhow::Error::from)
                });
                if let Some(err) = last_err {
                    self.last_scan = None;
                    return Err(err.context("部分会话已失效，请重试"));
                }
                if succeeded == 0 {
                    bail!("当前应用没有可控制的音频会话");
                }
                Ok(())
            }
            MixerAction::Route { key, target } => self.route_app(worker, &key, target.as_deref()),
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.last_scan = None;
        self.devices.clear();
        self.rows.clear();
    }

    fn ensure_scanned(&mut self, worker: &mut Worker) {
        if self.last_scan.is_none() {
            self.rescan(worker);
        }
    }

    fn resolve_device_volume(&self, worker: &Worker, id: &str) -> Result<IAudioEndpointVolume> {
        if let Some(device) = self.devices.iter().find(|device| device.id == id)
            && let Some(volume) = &device.endpoint_volume
        {
            return Ok(volume.clone());
        }
        worker.find_device(eRender, id)?;
        worker
            .enumerator
            .volume(id)
            .with_context(|| format!("无法获取输出设备音量控制: {id}"))
    }

    fn route_app(&mut self, worker: &mut Worker, key: &str, target: Option<&str>) -> Result<()> {
        self.ensure_scanned(worker);
        let kind = self
            .rows
            .iter()
            .find(|row| row.key == key)
            .map(|row| row.kind.clone())
            .ok_or_else(|| anyhow!("未找到对应的应用音频会话"))?;

        let (app_path, pids) = match &kind {
            RowKind::SystemSounds => bail!("系统声音不支持切换输出设备"),
            RowKind::SessionOnly => bail!("当前音频会话没有可识别的进程，无法切换输出设备"),
            RowKind::Exe { path, norm_path } => {
                let mut seen = HashSet::new();
                let mut pids = Vec::new();
                for row in &self.rows {
                    if let RowKind::Exe {
                        norm_path: other, ..
                    } = &row.kind
                        && other == norm_path
                    {
                        for session in &row.sessions {
                            if session.pid != 0
                                && is_session_live(&session.control)
                                && seen.insert(session.pid)
                            {
                                pids.push(session.pid);
                            }
                        }
                    }
                }
                (Some(path.clone()), pids)
            }
            RowKind::PidOnly(pid) => {
                let path = (*pid != 0)
                    .then(|| processes::process_path(*pid).ok())
                    .flatten()
                    .filter(|p| !p.is_empty());
                let live = self.rows.iter().any(|row| {
                    row.key == key
                        && row
                            .sessions
                            .iter()
                            .any(|s| s.pid == *pid && is_session_live(&s.control))
                });
                let pids = (*pid != 0 && live).then_some(*pid).into_iter().collect();
                (path, pids)
            }
        };

        if let Some(path) = app_path.as_deref()
            && has_conflicting_playback_rule(&worker.config.app_sound_rules, path, target)
        {
            bail!("该应用已启用固定播放设备规则，请先在设置中修改或停用该规则");
        }

        if let Some(target_id) = target
            && !worker.playback.iter().any(|device| device.id == target_id)
        {
            worker.find_device(eRender, target_id)?;
        }

        if pids.is_empty() {
            bail!("当前应用没有活跃的播放进程，无法切换输出设备");
        }

        if self.routing.is_none() {
            match AppRouting::new() {
                Ok(routing) => {
                    self.routing = Some(routing);
                    self.routing_unavailable = false;
                }
                Err(error) => {
                    self.routing_unavailable = true;
                    return Err(error.context(tr("audio.routing_unavailable")));
                }
            }
        }

        let routing = self.routing.as_ref().expect("routing initialized");
        let communications = worker.config.change_communications;
        let mut succeeded = 0usize;
        let mut first_error = None;
        for pid in pids {
            // A process may have exited between the last snapshot and this click.
            if let Some(path) = &app_path
                && !processes::process_path(pid)
                    .is_ok_and(|current| processes::same_path(&current, path))
            {
                continue;
            }
            let step = match target {
                Some(target_id) => routing
                    .route(pid, eRender, target_id, communications)
                    .and_then(|()| routing.verify(pid, eRender, Some(target_id), communications)),
                None => routing
                    .clear(pid, eRender, communications)
                    .and_then(|()| routing.verify(pid, eRender, None, communications)),
            };
            match step {
                Ok(()) => succeeded += 1,
                Err(error) => {
                    // Ignore an ephemeral subprocess that already exited when another PID succeeded.
                    let vanished = app_path.is_some() && processes::process_path(pid).is_err();
                    if !(vanished && succeeded > 0) && first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }

        self.last_scan = None;
        if let Some(error) = first_error {
            return Err(error.context(tr("audio.routing_failed")));
        }
        if succeeded == 0 {
            bail!("{}", tr("audio.routing_failed"));
        }
        Ok(())
    }

    fn rescan(&mut self, worker: &mut Worker) {
        self.devices.clear();
        self.rows.clear();
        self.default_id = worker.enumerator.default_id(eRender).ok().flatten();

        if self.routing.is_none() && !self.routing_unavailable {
            match AppRouting::new() {
                Ok(routing) => self.routing = Some(routing),
                Err(error) => {
                    tracing::warn!(%error, "AppRouting unavailable for mixer");
                    self.routing_unavailable = true;
                }
            }
        }

        let mut path_cache: HashMap<u32, Option<String>> = HashMap::new();
        let mut row_map: HashMap<String, CachedRow> = HashMap::new();

        for selection in &worker.playback {
            let Ok(device) = worker.enumerator.device(&selection.id) else {
                continue;
            };
            let endpoint_volume =
                unsafe { device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) }.ok();
            let (last_level, last_muted) = endpoint_volume
                .as_ref()
                .and_then(|volume| read_endpoint_volume(volume).ok())
                .unwrap_or((0, false));
            self.devices.push(CachedDevice {
                id: selection.id.clone(),
                name: selection.name.clone(),
                endpoint_volume,
                last_level,
                last_muted,
            });

            let Ok(manager) =
                (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) })
            else {
                continue;
            };
            let Ok(enumerator) = (unsafe { manager.GetSessionEnumerator() }) else {
                continue;
            };
            let Ok(count) = (unsafe { enumerator.GetCount() }) else {
                continue;
            };

            for index in 0..count {
                let Ok(control) = (unsafe { enumerator.GetSession(index) }) else {
                    continue;
                };
                if !is_session_live(&control) {
                    continue;
                }
                let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                let Ok(volume) = control.cast::<ISimpleAudioVolume>() else {
                    continue;
                };
                let meter = control.cast::<IAudioMeterInformation>().ok();

                let hr = unsafe { control2.IsSystemSoundsSession() };
                let is_system = if hr == S_OK {
                    true
                } else if hr == S_FALSE {
                    false
                } else {
                    continue;
                };

                let pid = unsafe { control2.GetProcessId() }.unwrap_or(0);
                let display_name = unsafe { control.GetDisplayName() }
                    .ok()
                    .and_then(|raw| take_pwstr(raw).ok());
                let clean_display = clean_display_name(display_name.as_deref());

                let (key, kind, name) = if is_system {
                    (
                        row_key_system(&selection.id),
                        RowKind::SystemSounds,
                        SYSTEM_SOUNDS_NAME.to_owned(),
                    )
                } else {
                    let path = if pid != 0 {
                        path_cache
                            .entry(pid)
                            .or_insert_with(|| {
                                processes::process_path(pid).ok().filter(|p| !p.is_empty())
                            })
                            .clone()
                    } else {
                        None
                    };
                    if let Some(path) = path {
                        let norm_path = normalize_path(&path);
                        let key = row_key_exe(&selection.id, &norm_path);
                        let name = resolve_app_name(clean_display, Some(&path), pid);
                        (key, RowKind::Exe { path, norm_path }, name)
                    } else if pid != 0 {
                        let key = row_key_pid(&selection.id, pid);
                        let name = resolve_app_name(clean_display, None, pid);
                        (key, RowKind::PidOnly(pid), name)
                    } else {
                        let instance = unsafe { control2.GetSessionInstanceIdentifier() }
                            .ok()
                            .and_then(|raw| take_pwstr(raw).ok())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| index.to_string());
                        let key = row_key_session(&selection.id, &instance);
                        let name = resolve_app_name(clean_display, None, 0);
                        (key, RowKind::SessionOnly, name)
                    }
                };

                let session = CachedSession {
                    pid,
                    control,
                    volume,
                    meter,
                };
                match row_map.get_mut(&key) {
                    Some(existing) => {
                        if !is_system
                            && !existing.has_display_name
                            && let Some(display) = clean_display
                        {
                            existing.name = display.to_owned();
                            existing.has_display_name = true;
                        }
                        existing.sessions.push(session);
                    }
                    None => {
                        row_map.insert(
                            key.clone(),
                            CachedRow {
                                key,
                                name,
                                has_display_name: !is_system && clean_display.is_some(),
                                output_id: selection.id.clone(),
                                kind,
                                route: Route::Unavailable,
                                sessions: vec![session],
                            },
                        );
                    }
                }
            }
        }

        let mut route_cache: HashMap<u32, Route> = HashMap::new();
        let mut rows: Vec<CachedRow> = row_map.into_values().collect();
        for row in &mut rows {
            row.route = resolve_row_route(
                &row.kind,
                &row.sessions,
                self.routing.as_ref(),
                &worker.playback,
                &mut route_cache,
            );
        }
        rows.sort_by_cached_key(|row| {
            (
                matches!(row.kind, RowKind::SystemSounds),
                row.name.to_lowercase(),
                row.output_id.clone(),
                row.key.clone(),
            )
        });

        let active_keys: HashSet<&str> = rows.iter().map(|row| row.key.as_str()).collect();
        self.peaks
            .retain(|key, _| active_keys.contains(key.as_str()));
        self.rows = rows;
        self.last_scan = Some(Instant::now());
    }
}

pub(super) fn foreground(worker: &mut Worker, pid: u32, op: ForegroundOp) -> Result<String> {
    if pid == 0 {
        bail!("{}", tr("audio.no_foreground_process"));
    }
    if worker.playback.is_empty() {
        bail!("{}", tr("audio.no_available_devices"));
    }

    let target_path = processes::process_path(pid).ok().filter(|p| !p.is_empty());
    let target_norm = target_path.as_deref().map(normalize_path);
    let mut path_cache: HashMap<u32, Option<String>> = HashMap::new();
    path_cache.insert(pid, target_norm.clone());

    let mut matched_volumes = Vec::new();
    let mut display_name = None;

    for selection in &worker.playback {
        let Ok(device) = worker.enumerator.device(&selection.id) else {
            continue;
        };
        let Ok(manager) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) })
        else {
            continue;
        };
        let Ok(enumerator) = (unsafe { manager.GetSessionEnumerator() }) else {
            continue;
        };
        let Ok(count) = (unsafe { enumerator.GetCount() }) else {
            continue;
        };

        for index in 0..count {
            let Ok(control) = (unsafe { enumerator.GetSession(index) }) else {
                continue;
            };
            if !is_session_live(&control) {
                continue;
            }
            let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            if unsafe { control2.IsSystemSoundsSession() } != S_FALSE {
                continue;
            }
            let Ok(session_pid) = (unsafe { control2.GetProcessId() }) else {
                continue;
            };
            let matches = if session_pid == pid {
                true
            } else if let Some(expected_norm) = target_norm.as_deref()
                && session_pid != 0
            {
                let session_norm = path_cache.entry(session_pid).or_insert_with(|| {
                    processes::process_path(session_pid)
                        .ok()
                        .filter(|p| !p.is_empty())
                        .map(|p| normalize_path(&p))
                });
                session_norm.as_deref() == Some(expected_norm)
            } else {
                false
            };
            if !matches {
                continue;
            }
            let Ok(volume) = control.cast::<ISimpleAudioVolume>() else {
                continue;
            };
            if display_name.is_none() {
                display_name = unsafe { control.GetDisplayName() }
                    .ok()
                    .and_then(|raw| take_pwstr(raw).ok())
                    .and_then(|raw| clean_display_name(Some(&raw)).map(str::to_owned));
            }
            matched_volumes.push(volume);
        }
    }

    let app_name = resolve_app_name(display_name.as_deref(), target_path.as_deref(), pid);
    if matched_volumes.is_empty() {
        bail!("{app_name} 当前没有可控制的音频会话");
    }

    let mut current_level = 0u8;
    let mut all_muted = true;
    let mut readable = 0usize;
    for volume in &matched_volumes {
        if let (Ok(scalar), Ok(muted)) = (unsafe { volume.GetMasterVolume() }, unsafe {
            volume.GetMute()
        }) {
            current_level = current_level.max(scalar_to_level(scalar));
            all_muted &= muted.as_bool();
            readable += 1;
        }
    }
    if readable == 0 {
        bail!("{app_name} 的音频会话无法读取音量状态");
    }

    let (next_level, next_muted) = match op {
        ForegroundOp::Up | ForegroundOp::Down => (step_volume(current_level, op), all_muted),
        ForegroundOp::Mute => (current_level, !all_muted),
    };

    let mut succeeded = 0usize;
    let mut last_err = None;
    for volume in &matched_volumes {
        let result = match op {
            ForegroundOp::Up | ForegroundOp::Down => {
                unsafe { volume.SetMasterVolume(level_to_scalar(next_level), std::ptr::null()) }
                    .map_err(anyhow::Error::from)
            }
            ForegroundOp::Mute => {
                unsafe { volume.SetMute(next_muted, std::ptr::null()) }.map_err(anyhow::Error::from)
            }
        };
        match result {
            Ok(()) => succeeded += 1,
            Err(error) => last_err = Some(error),
        }
    }
    if succeeded > 0
        && let Some(err) = last_err
    {
        return Err(err.context("部分音频会话未能调整"));
    }
    if succeeded == 0 {
        return Err(last_err
            .unwrap_or_else(|| anyhow!("{app_name} 音量控制失败"))
            .context(format!("{app_name} 音量控制失败")));
    }

    Ok(format_foreground_status(
        &app_name, next_level, next_muted, op,
    ))
}

fn resolve_row_route(
    kind: &RowKind,
    sessions: &[CachedSession],
    routing: Option<&AppRouting>,
    playback: &[AudioDeviceSelection],
    route_cache: &mut HashMap<u32, Route>,
) -> Route {
    if matches!(kind, RowKind::SystemSounds | RowKind::SessionOnly) {
        return Route::Unavailable;
    }
    let Some(routing) = routing else {
        return Route::Unavailable;
    };
    let mut seen = HashSet::new();
    let mut routes = Vec::new();
    for session in sessions {
        if session.pid == 0 || !seen.insert(session.pid) {
            continue;
        }
        let route = route_cache
            .entry(session.pid)
            .or_insert_with(|| match routing.persisted(session.pid, eRender) {
                Ok(PersistedRoute::Follow) => Route::Follow,
                Ok(PersistedRoute::Fixed(id)) => {
                    let canonical = playback
                        .iter()
                        .find(|device| device.id.eq_ignore_ascii_case(&id))
                        .map_or(id, |device| device.id.clone());
                    Route::Fixed(canonical)
                }
                Ok(PersistedRoute::Mixed) | Err(_) => Route::Unknown,
            })
            .clone();
        routes.push(route);
    }
    merge_routes(&routes)
}

fn merge_routes(routes: &[Route]) -> Route {
    let Some(first) = routes.first() else {
        return Route::Unavailable;
    };
    if matches!(first, Route::Unknown | Route::Unavailable) {
        return first.clone();
    }
    for route in &routes[1..] {
        let same = match (first, route) {
            (Route::Follow, Route::Follow) => true,
            (Route::Fixed(a), Route::Fixed(b)) => a.eq_ignore_ascii_case(b),
            _ => false,
        };
        if !same {
            return Route::Unknown;
        }
    }
    first.clone()
}

fn read_endpoint_volume(volume: &IAudioEndpointVolume) -> Result<(u8, bool)> {
    let scalar = unsafe { volume.GetMasterVolumeLevelScalar()? };
    let muted = unsafe { volume.GetMute()? }.as_bool();
    Ok((scalar_to_level(scalar), muted))
}

fn read_row_state(sessions: &[CachedSession]) -> Option<(u8, bool, f32, bool)> {
    let mut live = 0usize;
    let mut saw_dead = false;
    let mut max_level = 0u8;
    let mut all_muted = true;
    let mut max_peak = 0.0f32;
    for session in sessions {
        if !is_session_live(&session.control) {
            saw_dead = true;
            continue;
        }
        let Ok(scalar) = (unsafe { session.volume.GetMasterVolume() }) else {
            saw_dead = true;
            continue;
        };
        let Ok(muted) = (unsafe { session.volume.GetMute() }) else {
            saw_dead = true;
            continue;
        };
        let muted = muted.as_bool();
        live += 1;
        max_level = max_level.max(scalar_to_level(scalar));
        all_muted &= muted;
        if !muted
            && let Some(meter) = &session.meter
            && let Ok(peak) = unsafe { meter.GetPeakValue() }
        {
            max_peak = max_peak.max(sanitize_peak(peak));
        }
    }
    (live > 0).then_some((max_level, all_muted, max_peak, saw_dead))
}

fn apply_sessions(
    sessions: &[CachedSession],
    mut op: impl FnMut(&ISimpleAudioVolume) -> Result<()>,
) -> (usize, Option<anyhow::Error>) {
    let mut succeeded = 0usize;
    let mut last_err = None;
    for session in sessions {
        if !is_session_live(&session.control) {
            continue;
        }
        match op(&session.volume) {
            Ok(()) => succeeded += 1,
            Err(error) => last_err = Some(error),
        }
    }
    (succeeded, last_err)
}

fn is_session_live(control: &IAudioSessionControl) -> bool {
    unsafe { control.GetState() }.is_ok_and(|state| state != AudioSessionStateExpired)
}

fn take_pwstr(text: PWSTR) -> Result<String> {
    if text.0.is_null() {
        return Ok(String::new());
    }
    let result = unsafe { text.to_string() };
    unsafe { CoTaskMemFree(Some(text.0.cast())) };
    Ok(result?)
}

fn normalize_path(path: &str) -> String {
    path.replace('/', "\\").to_lowercase()
}

fn row_key_system(output_id: &str) -> String {
    format!("sys:{output_id}")
}

fn row_key_exe(output_id: &str, norm_path: &str) -> String {
    format!("app:{output_id}:{norm_path}")
}

fn row_key_pid(output_id: &str, pid: u32) -> String {
    format!("pid:{output_id}:{pid}")
}

fn row_key_session(output_id: &str, instance_id: &str) -> String {
    format!("sid:{output_id}:{instance_id}")
}

fn clean_display_name(raw: Option<&str>) -> Option<&str> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.starts_with('@') {
        return None;
    }
    Some(trimmed)
}

fn exe_display_name(path: &str) -> Option<&str> {
    let file = path.rsplit(['\\', '/']).next()?.trim();
    if file.is_empty() {
        return None;
    }
    let stem = file
        .len()
        .checked_sub(4)
        .filter(|&start| {
            file.get(start..)
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case(".exe"))
        })
        .and_then(|start| file.get(..start))
        .unwrap_or(file);
    (!stem.is_empty()).then_some(stem)
}

fn resolve_app_name(display_name: Option<&str>, path: Option<&str>, pid: u32) -> String {
    if let Some(display) = clean_display_name(display_name) {
        return display.to_owned();
    }
    if let Some(stem) = path.and_then(exe_display_name) {
        return stem.to_owned();
    }
    if pid != 0 {
        return format!("PID {pid}");
    }
    "未知应用".to_owned()
}

fn has_conflicting_playback_rule(
    rules: &[AppSoundRule],
    app_path: &str,
    target: Option<&str>,
) -> bool {
    rules.iter().any(|rule| {
        if !rule.enabled || !processes::same_path(&rule.process_path, app_path) {
            return false;
        }
        let Some(rule_device) = rule.playback_device_id.as_deref() else {
            return false;
        };
        match target {
            None => true,
            Some(target_id) => !rule_device.eq_ignore_ascii_case(target_id),
        }
    })
}

fn scalar_to_level(scalar: f32) -> u8 {
    if !scalar.is_finite() {
        return 0;
    }
    (scalar.clamp(0.0, 1.0) * 100.0).round() as u8
}

fn level_to_scalar(level: u8) -> f32 {
    f32::from(level.min(100)) / 100.0
}

fn sanitize_peak(peak: f32) -> f32 {
    if peak.is_finite() {
        peak.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn smooth_peak(previous: f32, raw_peak: f32, dt_secs: f32) -> f32 {
    let prev = sanitize_peak(previous);
    let target = sanitize_peak(raw_peak);
    if target >= prev {
        return target;
    }
    let dt = if dt_secs.is_finite() {
        dt_secs.max(0.0)
    } else {
        0.0
    };
    let decayed = target + (prev - target) * (-dt / PEAK_DECAY_TAU_SECS).exp();
    if decayed < PEAK_FLOOR { 0.0 } else { decayed }
}

fn step_volume(current: u8, op: ForegroundOp) -> u8 {
    match op {
        ForegroundOp::Up => current.min(100).saturating_add(FOREGROUND_STEP).min(100),
        ForegroundOp::Down => current.min(100).saturating_sub(FOREGROUND_STEP),
        ForegroundOp::Mute => current.min(100),
    }
}

fn format_foreground_status(name: &str, level: u8, muted: bool, op: ForegroundOp) -> String {
    match op {
        ForegroundOp::Mute if muted => format!("{name} 已静音"),
        ForegroundOp::Mute => format!("{name} {level}%"),
        ForegroundOp::Up | ForegroundOp::Down if muted => format!("{name} {level}% (已静音)"),
        ForegroundOp::Up | ForegroundOp::Down => format!("{name} {level}%"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_keys_merge_same_device_and_exe_but_isolate_devices_system_and_pathless() {
        let exe_a = row_key_exe("dev-1", &normalize_path(r"C:\Apps\Player.EXE"));
        let exe_b = row_key_exe("dev-1", &normalize_path("c:/apps/player.exe"));
        let exe_other_dev = row_key_exe("dev-2", &normalize_path(r"C:\Apps\player.exe"));
        assert_eq!(exe_a, exe_b);
        assert_ne!(exe_a, exe_other_dev);
        assert_ne!(row_key_system("dev-1"), exe_a);
        assert_ne!(row_key_pid("dev-1", 100), row_key_pid("dev-1", 200));
        assert_ne!(
            row_key_session("dev-1", "inst-1"),
            row_key_session("dev-1", "inst-2")
        );
    }

    #[test]
    fn smooth_peak_uses_fast_attack_and_slow_decay() {
        assert_eq!(smooth_peak(0.1, 0.8, 0.05), 0.8);
        let decayed = smooth_peak(0.8, 0.0, 0.05);
        assert!(decayed > 0.5 && decayed < 0.8);
        assert_eq!(smooth_peak(0.004, 0.0, 0.05), 0.0);
        assert_eq!(smooth_peak(f32::NAN, f32::INFINITY, 0.05), 0.0);
    }

    #[test]
    fn conflicting_playback_rules_block_different_target_and_follow_only() {
        let rules = vec![
            AppSoundRule {
                process_path: r"C:\Apps\Music.exe".into(),
                playback_device_id: Some("dev-a".into()),
                recording_device_id: None,
                enabled: true,
            },
            AppSoundRule {
                process_path: r"C:\Apps\MicOnly.exe".into(),
                playback_device_id: None,
                recording_device_id: Some("mic-1".into()),
                enabled: true,
            },
            AppSoundRule {
                process_path: r"C:\Apps\Disabled.exe".into(),
                playback_device_id: Some("dev-a".into()),
                recording_device_id: None,
                enabled: false,
            },
        ];
        assert!(has_conflicting_playback_rule(
            &rules,
            "c:/apps/music.exe",
            None
        ));
        assert!(has_conflicting_playback_rule(
            &rules,
            r"C:\Apps\Music.exe",
            Some("dev-b")
        ));
        assert!(!has_conflicting_playback_rule(
            &rules,
            r"C:\Apps\Music.exe",
            Some("DEV-A")
        ));
        assert!(!has_conflicting_playback_rule(
            &rules,
            r"C:\Apps\MicOnly.exe",
            None
        ));
        assert!(!has_conflicting_playback_rule(
            &rules,
            r"C:\Apps\Disabled.exe",
            None
        ));
    }

    #[test]
    fn merge_routes_preserves_agreement_and_marks_conflicts_unknown() {
        assert_eq!(merge_routes(&[]), Route::Unavailable);
        assert_eq!(merge_routes(&[Route::Follow, Route::Follow]), Route::Follow);
        assert_eq!(
            merge_routes(&[Route::Fixed("dev-A".into()), Route::Fixed("DEV-a".into())]),
            Route::Fixed("dev-A".into())
        );
        assert_eq!(
            merge_routes(&[Route::Follow, Route::Fixed("dev-a".into())]),
            Route::Unknown
        );
        assert_eq!(
            merge_routes(&[Route::Fixed("dev-a".into()), Route::Fixed("dev-b".into())]),
            Route::Unknown
        );
    }

    #[test]
    fn foreground_step_and_status_clamps_volume_without_mutating_mute() {
        assert_eq!(step_volume(98, ForegroundOp::Up), 100);
        assert_eq!(step_volume(3, ForegroundOp::Down), 0);
        assert_eq!(
            format_foreground_status("Player", 55, true, ForegroundOp::Up),
            "Player 55% (已静音)"
        );
        assert_eq!(
            format_foreground_status("Player", 55, true, ForegroundOp::Mute),
            "Player 已静音"
        );
        assert_eq!(
            format_foreground_status("Player", 55, false, ForegroundOp::Mute),
            "Player 55%"
        );
    }

    #[test]
    fn app_name_skips_indirect_resources_and_handles_utf8_exe_paths() {
        assert_eq!(
            resolve_app_name(
                Some(r"@%SystemRoot%\System32\AudioSrv.Dll,-202"),
                Some(r"C:\音乐\播放器.EXE"),
                42
            ),
            "播放器"
        );
        assert_eq!(resolve_app_name(None, Some(r"C:\音乐播"), 42), "音乐播");
        assert_eq!(
            resolve_app_name(Some("Spotify"), Some(r"C:\s.exe"), 42),
            "Spotify"
        );
        assert_eq!(resolve_app_name(None, None, 42), "PID 42");
    }
}
