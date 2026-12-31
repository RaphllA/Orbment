#![windows_subsystem = "windows"]

mod client;
mod clipboard;
mod collage;
mod elevation;
mod file_tools;
mod memory;
mod mixer;
mod modules;
mod notes;
mod preview;
mod quickask;
mod recording_editor;
mod update;
mod vision;

use anyhow::{Context, Result, bail, ensure};
use clipboard::ClipboardModule;
use file_tools::FileTools;
use memory::MemoryModule;
use modules::{AudioModule, MonitorModule};
use orbment_analyzer::memory::MemoryEvent;
use orbment_audio::AudioEvent;
use orbment_core::{
    action_bus::ActionBus,
    autostart,
    config::{ConfigStore, atomic_write, resolve_data_dir},
    db, diag,
    i18n::{self, tr},
    ipc::{self, PendingRequest, PipeServer, RequestSender},
    lifecycle::{ActivateTrigger, CoreContext, ModuleManager, OrbmentModule, ServiceState},
    logging,
    ocr::OcrDecision,
    single_instance,
};
use orbment_monitor::MonitorUpdate;
use orbment_ui::{
    D2dContext, EventLoop, FileToolsAction, Hotkeys, MainHostWindow, MenuItem, SearchPopupWindow,
    SettingsEvent, Tray, UiEvent, UtilitiesModule, wake,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    path::PathBuf,
    rc::Rc,
    sync::mpsc::{self, Sender},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::HWND,
        UI::Shell::NIN_SELECT,
        UI::WindowsAndMessaging::{
            IDYES, MB_ICONERROR, MB_ICONWARNING, MB_OK, MB_YESNO, MessageBoxW, PostQuitMessage,
            WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_MBUTTONUP,
        },
    },
    core::PCWSTR,
};

// shellapi.h defines this as NIN_SELECT | NINF_KEY; windows-rs omits the macro.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(60);
const IDLE_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(10);
const TRAY_HIDDEN_PIN_INLINE_LIMIT: usize = 8;
const TRAY_HIDDEN_PIN_PAGE_SIZE: usize = 12;
const TRAY_HIDDEN_PIN_INTERNAL_PREFIX: &str = "__tray_internal.";
const TRAY_HIDDEN_PIN_ALL_ACTION: &str = "__tray_internal.hidden_pin.all";
const TRAY_HIDDEN_PIN_ITEM_PREFIX: &str = "__tray_internal.hidden_pin.item.";
const TRAY_HIDDEN_PIN_PAGE_PREFIX: &str = "__tray_internal.hidden_pin.page.";

#[derive(Clone, Copy, Debug, Default)]
struct TrayMenuFlags {
    clipboard: bool,
    vision: bool,
    file_search: bool,
    quick_ask: bool,
    audio: bool,
    memory: bool,
    utilities: bool,
    is_awake: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum TrayMenuAction {
    Command(String),
    RestoreHiddenPin(String),
    RestoreAllHiddenPins,
    ShowHiddenPinsPage(usize),
}

struct TrayMenu {
    items: Vec<MenuItem>,
    hidden_pin_ids: Vec<String>,
}

impl TrayMenu {
    fn resolve(&self, action: String) -> Option<TrayMenuAction> {
        if action == TRAY_HIDDEN_PIN_ALL_ACTION {
            return Some(TrayMenuAction::RestoreAllHiddenPins);
        }
        if let Some(index) = action
            .strip_prefix(TRAY_HIDDEN_PIN_ITEM_PREFIX)
            .and_then(|value| value.parse::<usize>().ok())
        {
            return self
                .hidden_pin_ids
                .get(index)
                .cloned()
                .map(TrayMenuAction::RestoreHiddenPin);
        }
        if let Some(page) = action
            .strip_prefix(TRAY_HIDDEN_PIN_PAGE_PREFIX)
            .and_then(|value| value.parse::<usize>().ok())
        {
            return Some(TrayMenuAction::ShowHiddenPinsPage(page));
        }
        if action.is_empty() || action.starts_with(TRAY_HIDDEN_PIN_INTERNAL_PREFIX) {
            return None;
        }
        Some(TrayMenuAction::Command(action))
    }
}

fn hidden_pin_kind_label(kind: &str) -> &'static str {
    match kind {
        "image" => "图片",
        "text" => "文本",
        "color" => "色卡",
        "window_roi" => "窗口",
        "long_shot" => "长图",
        _ => "贴图",
    }
}

fn hidden_pin_size_label(bounds: orbment_vision::Rect) -> Option<String> {
    if bounds.width.is_finite()
        && bounds.height.is_finite()
        && bounds.width > 0.0
        && bounds.height > 0.0
    {
        let width = bounds.width.round().clamp(1.0, 99_999.0) as u32;
        let height = bounds.height.round().clamp(1.0, 99_999.0) as u32;
        Some(format!("{width}×{height}"))
    } else {
        None
    }
}

fn hidden_pin_short_label(index: usize, pin: &orbment_vision::PinInfo) -> String {
    let ordinal = index + 1;
    let kind = hidden_pin_kind_label(&pin.kind);
    match hidden_pin_size_label(pin.bounds) {
        Some(size) => format!("#{ordinal} {kind} {size}"),
        None => format!("#{ordinal} {kind}"),
    }
}

fn sorted_hidden_pins(pins: &[orbment_vision::PinInfo]) -> Vec<&orbment_vision::PinInfo> {
    let mut hidden: Vec<_> = pins.iter().filter(|pin| !pin.visible).collect();
    hidden.sort_by(|a, b| a.id.cmp(&b.id));
    hidden
}

fn build_tray_menu(flags: TrayMenuFlags, pins: &[orbment_vision::PinInfo]) -> TrayMenu {
    let mut items = Vec::new();
    let add_tr = |items: &mut Vec<MenuItem>, key: &str, action: &str, checked: bool| {
        items.push(MenuItem {
            label: if action.is_empty() {
                "-".into()
            } else {
                tr(key)
            },
            action: action.into(),
            checked,
        });
    };
    add_tr(&mut items, "menu.config", "app.open_config", false);
    add_tr(&mut items, "-", "", false);
    if flags.clipboard {
        add_tr(&mut items, "menu.clipboard", "clipboard.toggle", false);
    }
    if flags.vision {
        add_tr(&mut items, "vision.capture", "vision.capture", false);
        add_tr(
            &mut items,
            "vision.open_history",
            "vision.open_history",
            false,
        );
    }
    add_tr(&mut items, "menu.collage", "collage.open", false);
    if flags.file_search {
        add_tr(&mut items, "file_tools.search", "file_search.toggle", false);
    }
    if flags.quick_ask {
        add_tr(&mut items, "quickask.open", "quick_ask.open", false);
    }
    let hidden = if flags.vision {
        sorted_hidden_pins(pins)
    } else {
        Vec::new()
    };
    let hidden_pin_ids: Vec<String> = hidden.iter().map(|pin| pin.id.clone()).collect();
    if !hidden.is_empty() {
        add_tr(&mut items, "-", "", false);
        if hidden.len() == 1 {
            items.push(MenuItem {
                label: format!("已隐藏贴图：{}", hidden_pin_short_label(0, hidden[0])),
                action: format!("{TRAY_HIDDEN_PIN_ITEM_PREFIX}0"),
                checked: false,
            });
        } else {
            items.push(MenuItem {
                label: format!("已隐藏贴图（{}）· 恢复全部", hidden.len()),
                action: TRAY_HIDDEN_PIN_ALL_ACTION.into(),
                checked: false,
            });
            let inline_count = hidden.len().min(TRAY_HIDDEN_PIN_INLINE_LIMIT);
            for (index, pin) in hidden.iter().take(inline_count).enumerate() {
                items.push(MenuItem {
                    label: format!("恢复 {}", hidden_pin_short_label(index, pin)),
                    action: format!("{TRAY_HIDDEN_PIN_ITEM_PREFIX}{index}"),
                    checked: false,
                });
            }
            if hidden.len() > TRAY_HIDDEN_PIN_INLINE_LIMIT {
                let remaining = hidden.len() - TRAY_HIDDEN_PIN_INLINE_LIMIT;
                items.push(MenuItem {
                    label: format!("更多已隐藏贴图（其余 {remaining} 张）…"),
                    action: format!("{TRAY_HIDDEN_PIN_PAGE_PREFIX}0"),
                    checked: false,
                });
            }
        }
    }
    if flags.audio || flags.memory || flags.utilities {
        add_tr(&mut items, "-", "", false);
    }
    if flags.audio {
        add_tr(
            &mut items,
            "menu.switch_playback",
            "audio.switch_playback",
            false,
        );
        add_tr(&mut items, "menu.audio_mixer", "audio.mixer", false);
    }
    if flags.memory {
        add_tr(&mut items, "menu.memory_clean", "memory.clean", false);
    }
    if flags.utilities {
        add_tr(
            &mut items,
            "menu.keep_awake",
            "utilities.keep_awake",
            flags.is_awake,
        );
    }
    add_tr(&mut items, "-", "", false);
    add_tr(&mut items, "menu.exit", "app.exit", false);
    TrayMenu {
        items,
        hidden_pin_ids,
    }
}

fn build_hidden_pins_page_menu(pins: &[orbment_vision::PinInfo], page: usize) -> Option<TrayMenu> {
    let hidden = sorted_hidden_pins(pins);
    if hidden.is_empty() {
        return None;
    }
    let total = hidden.len();
    let offset_base = if total > TRAY_HIDDEN_PIN_INLINE_LIMIT {
        TRAY_HIDDEN_PIN_INLINE_LIMIT
    } else {
        0
    };
    let overflow_len = total - offset_base;
    let page_count = overflow_len.div_ceil(TRAY_HIDDEN_PIN_PAGE_SIZE);
    let page = page.min(page_count - 1);
    let start = offset_base + page * TRAY_HIDDEN_PIN_PAGE_SIZE;
    let end = (start + TRAY_HIDDEN_PIN_PAGE_SIZE).min(total);
    let hidden_pin_ids: Vec<String> = hidden.iter().map(|pin| pin.id.clone()).collect();
    let mut items = Vec::new();
    if total > 1 {
        items.push(MenuItem {
            label: format!("已隐藏贴图（{total}）· 恢复全部"),
            action: TRAY_HIDDEN_PIN_ALL_ACTION.into(),
            checked: false,
        });
        items.push(MenuItem {
            label: "-".into(),
            action: String::new(),
            checked: false,
        });
    }
    for (index, pin) in hidden.iter().enumerate().take(end).skip(start) {
        let short = hidden_pin_short_label(index, pin);
        items.push(MenuItem {
            label: if total == 1 {
                format!("已隐藏贴图：{short}")
            } else {
                format!("恢复 {short}")
            },
            action: format!("{TRAY_HIDDEN_PIN_ITEM_PREFIX}{index}"),
            checked: false,
        });
    }
    if page_count > 1 {
        items.push(MenuItem {
            label: "-".into(),
            action: String::new(),
            checked: false,
        });
        if page > 0 {
            items.push(MenuItem {
                label: format!("上一页（{page}/{page_count}）"),
                action: format!("{TRAY_HIDDEN_PIN_PAGE_PREFIX}{}", page - 1),
                checked: false,
            });
        }
        if page + 1 < page_count {
            items.push(MenuItem {
                label: format!("下一页（{}/{page_count}）", page + 2),
                action: format!("{TRAY_HIDDEN_PIN_PAGE_PREFIX}{}", page + 1),
                checked: false,
            });
        }
    }
    Some(TrayMenu {
        items,
        hidden_pin_ids,
    })
}

fn checkpoint_if_due(
    last_checkpoint: &mut Instant,
    now: Instant,
    min_interval: Duration,
    run: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    if now.saturating_duration_since(*last_checkpoint) < min_interval {
        return Ok(false);
    }
    run()?;
    *last_checkpoint = now;
    Ok(true)
}

pub enum Event {
    Update(
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        update::Message,
    ),
    Audio(AudioEvent),
    Memory(MemoryEvent),
    Monitor(Box<MonitorUpdate>),
    MonitorPosition(i32, i32),
    MonitorAction(u8),
    MonitorHistory(u64, Result<Value>),
    ActionCompleted(Result<Value>),
}
pub fn send_event(sender: &Sender<Event>, hwnd: usize, event: Event) {
    if sender.send(event).is_ok() {
        wake(HWND(hwnd as *mut std::ffi::c_void));
    }
}
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}
fn show_error(title: &str, error: &anyhow::Error) {
    let title = wide(title);
    let text = wide(&format!("{error:#}"));
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

struct Options {
    data_dir: Option<PathBuf>,
    restart_from: Option<u32>,
    pin_image: Option<PathBuf>,
    render_ui_previews: Option<PathBuf>,
}
impl Options {
    fn parse() -> Result<Self> {
        let mut options = Self {
            data_dir: None,
            restart_from: None,
            pin_image: None,
            render_ui_previews: None,
        };
        let mut args = std::env::args_os().skip(1);
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--data-dir") => {
                    options.data_dir = Some(PathBuf::from(
                        args.next().context("--data-dir requires a path")?,
                    ))
                }
                Some("--pin-image") => {
                    options.pin_image = Some(PathBuf::from(
                        args.next().context("--pin-image requires a path")?,
                    ));
                }
                Some("--render-ui-previews") => {
                    options.render_ui_previews = Some(PathBuf::from(
                        args.next()
                            .context("--render-ui-previews requires an output directory")?,
                    ));
                }
                // Ordinary startup now always runs at the caller's privilege level.
                Some("--no-elevate") => {}
                Some("--restart-from") => {
                    options.restart_from = Some(
                        args.next()
                            .context("--restart-from requires a process ID")?
                            .to_string_lossy()
                            .parse()
                            .context("invalid restart process ID")?,
                    );
                }
                _ => bail!("unknown argument: {}", arg.to_string_lossy()),
            }
        }
        Ok(options)
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct GetConfig {
    path: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetConfig {
    path: String,
    value: Value,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SwitchDevice {
    device_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RouteProcess {
    device_id: String,
    pid: Option<u32>,
    process_path: Option<String>,
    process_name: Option<String>,
    #[serde(default)]
    recording: bool,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TrafficHistory {
    start_date: Option<String>,
    end_date: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    id: String,
}
fn parameters<T: DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(if value.is_null() { json!({}) } else { value })
        .context("invalid action parameters")
}

type Action = (String, Value);
struct App {
    updater: update::Updater,
    store: ConfigStore,
    ctx: CoreContext,
    database: rusqlite::Connection,
    last_checkpoint: Instant,
    last_log_cleanup: Instant,
    manager: ModuleManager,
    audio: Rc<RefCell<AudioModule>>,
    monitor: Rc<RefCell<MonitorModule>>,
    memory: Rc<RefCell<MemoryModule>>,
    clipboard: Rc<RefCell<ClipboardModule>>,
    file_tools: FileTools,
    vision: Rc<RefCell<vision::VisionModule>>,
    quickask: Rc<RefCell<quickask::QuickAskModule>>,
    vision_gestures: Option<orbment_vision::global_mouse::GlobalMouseRegistration>,
    vision_hook_config: Option<Value>,
    search_popup: SearchPopupWindow,
    notes: notes::Notebook,
    collage: collage::Collage,
    mixer: Option<mixer::MixerWindow>,
    utilities: Rc<RefCell<UtilitiesModule>>,
    graphics: Rc<D2dContext>,
    settings: Option<MainHostWindow>,
    history_request: u64,
    pin_revision: Option<u64>,
    hotkeys: Hotkeys,
    hotkey_actions: BTreeMap<i32, Action>,
    hotkey_conflicts: Vec<String>,
    monitor_unavailable: BTreeMap<String, String>,
    tray: Tray,
    audio_tray: Option<Tray>,
    memory_tray: Option<Tray>,
    memory_load: u32,
    last_playback: Option<String>,
    last_recording: Option<String>,
    audio_icon_recording: bool,
    hwnd: HWND,
    autostart_enabled: bool,
    pipe: Option<PipeServer>,
    settings_exchange: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    requests: RequestSender,
    events: Sender<Event>,
}
impl App {
    fn start_modules(&mut self) {
        if let Err(error) = self.vision.borrow_mut().start_service(&self.ctx) {
            self.report(&error);
        }
        if let Err(error) = self.quickask.borrow_mut().start_service(&self.ctx) {
            self.report(&error);
        }
        let audio_result = self.audio.borrow_mut().start_service(&self.ctx);
        if let Err(error) = audio_result {
            self.report(&error);
        }
        let monitor_result = self.monitor.borrow_mut().start_service(&self.ctx);
        if let Err(error) = monitor_result {
            self.report(&error);
        }
        let ui_result = self
            .monitor
            .borrow_mut()
            .open_ui(ActivateTrigger::Action, &self.ctx);
        if let Err(error) = ui_result {
            self.report(&error);
        }
        for result in [
            self.memory.borrow_mut().start_service(&self.ctx),
            self.utilities.borrow_mut().start_service(&self.ctx),
            self.clipboard.borrow_mut().start_service(&self.ctx),
        ] {
            if let Err(error) = result {
                self.report(&error);
            }
        }
        if let Err(error) = self.sync_clipboard_hook() {
            self.report(&error);
        }
        if let Err(error) = self.sync_search_hook() {
            self.report(&error);
        }
        if let Err(error) = self.sync_vision_hook() {
            self.report(&error);
        }
        self.register_hotkeys();
        if let Err(error) = self.refresh_audio_tray() {
            self.report(&error);
        }
        if let Err(error) = self.refresh_memory_tray() {
            self.report(&error);
        }
    }
    fn sync_clipboard_hook(&mut self) -> Result<()> {
        let clipboard = &self.ctx.config.clipboard;
        self.audio
            .borrow_mut()
            .hook
            .set_replace_win_v(clipboard.enabled && clipboard.replace_win_v)
    }
    fn sync_search_hook(&mut self) -> Result<()> {
        let search = &self.ctx.config.file_search;
        self.audio
            .borrow_mut()
            .hook
            .set_double_ctrl(search.enabled && search.hotkey.eq_ignore_ascii_case("DoubleCtrl"))
    }
    fn choose_ocr_engine(&mut self) -> Result<()> {
        if self
            .ctx
            .ocr
            .decision(&self.ctx.config.app.ocr_engine_tier)?
            == OcrDecision::ChooseEngine
        {
            self.prepare_modal()?;
            let chosen = orbment_ui::choose_ocr_engine(self.hwnd, |tier| {
                self.set_config("app.ocr_engine_tier", json!(tier), false)?;
                Ok(())
            })?;
            ensure!(chosen.is_some(), "{}", tr("app.cancelled"));
        }
        Ok(())
    }
    fn sync_vision_hook(&mut self) -> Result<()> {
        let enabled = self.ctx.config.vision.enabled
            && self.vision.borrow().service_state() == ServiceState::Running;
        self.utilities.borrow_mut().set_color_pin_enabled(enabled);
        let config = &self.ctx.config.vision;
        let snapshot = json!({
            "enabled": enabled,
            "global_mouse": config.global_mouse,
            "ignore_process_list": config.ignore_process_list,
            "disable_in_fullscreen_game": config.disable_in_fullscreen_game,
        });
        let mut audio = self.audio.borrow_mut();
        let mut failure = None;
        if self.vision_hook_config.as_ref() != Some(&snapshot) {
            let result = (|| -> Result<()> {
                if let Some(gestures) = &mut self.vision_gestures {
                    gestures.uninstall(&mut audio.hook)?;
                }
                self.vision_gestures = None;
                if enabled && !config.global_mouse.bindings.is_empty() {
                    let hwnd = self.hwnd.0 as usize;
                    self.vision_gestures = Some(
                        orbment_vision::global_mouse::GlobalMouseRegistration::install(
                            &mut audio.hook,
                            config,
                            move || wake(HWND(hwnd as *mut _)),
                        )?,
                    );
                }
                self.vision_hook_config = Some(snapshot);
                Ok(())
            })();
            if let Err(error) = result {
                failure = Some(error);
            }
        }
        if let Err(error) = self
            .vision
            .borrow_mut()
            .sync_recording_hooks(&mut audio.hook, &self.ctx)
        {
            failure.get_or_insert(error);
        }
        failure.map_or(Ok(()), Err)
    }
    fn vision_events(&mut self) -> Vec<Action> {
        let (mut actions, errors) = self.vision.borrow_mut().poll();
        if let Err(error) = self
            .vision
            .borrow_mut()
            .sync_recording_hooks(&mut self.audio.borrow_mut().hook, &self.ctx)
        {
            self.report(&error);
        }
        for error in errors {
            self.report(&error);
        }
        for context in self.vision.borrow_mut().take_quick_contexts() {
            if let Err(error) = self.quickask.borrow_mut().show_context(context, &self.ctx) {
                self.report(&error);
            }
        }
        let collage_images = self.vision.borrow_mut().take_collage_images();
        if !collage_images.is_empty()
            && let Err(error) = self.collage.add(collage_images)
        {
            self.report(&error);
        }
        let device_lost = self.vision.borrow_mut().take_device_lost();
        if device_lost && let Err(error) = self.rebuild_graphics() {
            self.report(&error);
        }
        let events = self
            .vision_gestures
            .as_ref()
            .map(|gestures| gestures.take_events())
            .unwrap_or_default();
        for event in events {
            use orbment_vision::global_mouse::GesturePhase;
            let result = (|| -> Result<()> {
                match event.phase {
                    GesturePhase::DragFinished => {
                        self.vision.borrow_mut().gesture_preview(None)?;
                        let region = orbment_vision::Rect::from_points(event.start, event.current)
                            .validate()?;
                        match event.action.as_str() {
                            "vision.capture_screen" | "vision.pin_last" => {
                                actions.push((
                                    "vision.capture_screen".into(),
                                    json!({"region":region,"pin":true}),
                                ));
                            }
                            "quick_ask.capture" => {
                                actions.push((
                                    "vision.capture_screen".into(),
                                    json!({"region":region}),
                                ));
                                actions.push(("quick_ask.capture".into(), Value::Null));
                            }
                            "vision.ocr" => {
                                actions.push(("vision.ocr_show".into(), json!({"region":region})))
                            }
                            _ => actions.push((event.action, json!({"region":region}))),
                        }
                    }
                    GesturePhase::Click | GesturePhase::DoubleClick | GesturePhase::Wheel => {
                        let action = if event.action == "vision.capture_screen" {
                            "vision.capture"
                        } else {
                            &event.action
                        };
                        actions.push((action.into(), Value::Null));
                    }
                    GesturePhase::Cancelled => self.vision.borrow_mut().gesture_preview(None)?,
                    GesturePhase::DragStarted | GesturePhase::DragUpdated => {
                        if event.show_mask {
                            self.vision.borrow_mut().gesture_preview(Some(
                                orbment_vision::Rect::from_points(event.start, event.current),
                            ))?;
                        }
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                self.report(&error);
            }
        }
        let color = self.utilities.borrow_mut().take_color_pin();
        if let Some((rgb, x, y)) = color
            && let Err(error) = self.vision.borrow_mut().pin_color(rgb, x, y)
        {
            self.report(&error);
        }
        for path in self.vision.borrow_mut().take_exported() {
            if let Err(error) = vision::copy_recording_file(self.hwnd, &path) {
                self.report(&error);
            }
            if let Err(error) = self.tray.notify(
                &tr("vision.recording_exported"),
                &path.display().to_string(),
            ) {
                self.report(&error);
            }
        }
        if let Err(error) = self.sync_pin_history() {
            self.report(&error);
        }
        actions
    }
    fn register_hotkeys(&mut self) {
        let previous_conflicts = std::mem::take(&mut self.hotkey_conflicts);
        let config = &self.ctx.config.audio;
        let mut bindings = vec![
            (
                1,
                config.playback_hotkey.clone(),
                if config.quick_menu_enabled {
                    "audio.quick_menu_playback"
                } else {
                    "audio.switch_playback"
                },
                Value::Null,
            ),
            (
                2,
                config.recording_hotkey.clone(),
                if config.quick_menu_enabled {
                    "audio.quick_menu_recording"
                } else {
                    "audio.switch_recording"
                },
                Value::Null,
            ),
            (
                3,
                config.mute_recording_hotkey.clone(),
                "audio.toggle_mic_mute",
                Value::Null,
            ),
            (4, config.mixer_hotkey.clone(), "audio.mixer", Value::Null),
            (
                5,
                config.foreground_volume_up_hotkey.clone(),
                "audio.foreground_volume_up",
                Value::Null,
            ),
            (
                6,
                config.foreground_volume_down_hotkey.clone(),
                "audio.foreground_volume_down",
                Value::Null,
            ),
            (
                7,
                config.foreground_mute_hotkey.clone(),
                "audio.foreground_mute",
                Value::Null,
            ),
        ];
        for (index, profile) in config
            .profiles
            .iter()
            .filter(|profile| profile.enabled)
            .enumerate()
        {
            if let Some(chord) = &profile.hotkey {
                bindings.push((
                    100 + index as i32,
                    chord.clone(),
                    "audio.apply_profile",
                    json!({"id":profile.id}),
                ));
            }
        }
        if !config.enabled || self.audio.borrow().service_state() != ServiceState::Running {
            bindings.clear();
        }
        if self.ctx.config.memory.enabled {
            bindings.push((
                10,
                self.ctx
                    .config
                    .memory
                    .clean_hotkey
                    .clone()
                    .unwrap_or_default(),
                "memory.clean",
                Value::Null,
            ));
        }
        if self.ctx.config.utilities.enabled {
            let utilities = &self.ctx.config.utilities;
            for (id, chord, action) in [
                (11, &utilities.topmost_hotkey, "utilities.set_topmost"),
                (12, &utilities.color_picker_hotkey, "utilities.pick_color"),
                (13, &utilities.keep_awake_hotkey, "utilities.keep_awake"),
                (
                    14,
                    &utilities.brightness_hotkey_up,
                    "utilities.brightness_up",
                ),
                (
                    15,
                    &utilities.brightness_hotkey_down,
                    "utilities.brightness_down",
                ),
            ] {
                if let Some(chord) = chord {
                    bindings.push((id, chord.clone(), action, Value::Null));
                }
            }
        }
        if self.ctx.config.clipboard.enabled {
            let clipboard = &self.ctx.config.clipboard;
            bindings.push((
                20,
                clipboard.open_clipboard_hotkey.clone(),
                "clipboard.toggle",
                Value::Null,
            ));
            bindings.push((
                30,
                clipboard.open_preference_hotkey.clone(),
                "clipboard.open_settings",
                Value::Null,
            ));
            if clipboard.quick_paste.enabled {
                for index in 1..=9 {
                    bindings.push((
                        20 + index,
                        format!("{}+{index}", clipboard.quick_paste.prefix),
                        "clipboard.quick_paste",
                        json!({"index":index}),
                    ));
                }
            }
        }
        if self.ctx.config.file_search.enabled
            && !self
                .ctx
                .config
                .file_search
                .hotkey
                .eq_ignore_ascii_case("DoubleCtrl")
        {
            bindings.push((
                40,
                self.ctx.config.file_search.hotkey.clone(),
                "file_search.toggle",
                Value::Null,
            ));
        }
        if self.ctx.config.vision.enabled {
            bindings.push((
                470,
                self.ctx.config.vision.pin.note_hotkey.clone(),
                "notes.new",
                Value::Null,
            ));
            for (index, (action, chord)) in self.ctx.config.vision.hotkeys.iter().enumerate() {
                if !self.ctx.config.vision.allow_simple_hotkey
                    && !chord.split('+').any(|key| {
                        ["ctrl", "control", "alt", "shift", "win", "windows", "super"]
                            .iter()
                            .any(|modifier| key.trim().eq_ignore_ascii_case(modifier))
                    })
                    && !chord.is_empty()
                {
                    self.hotkey_conflicts
                        .push(format!("{chord}: simple vision hotkeys are disabled"));
                    continue;
                }
                if let Some(resolved) = vision::hotkey_action(action) {
                    bindings.push((500 + index as i32, chord.clone(), resolved, Value::Null));
                } else {
                    self.hotkey_conflicts
                        .push(format!("Unknown vision hotkey action: {action}"));
                }
            }
        }
        if self.ctx.config.quick_ask.enabled
            && let Some(chord) = &self.ctx.config.quick_ask.hotkey
        {
            bindings.push((450, chord.clone(), "quick_ask.open", Value::Null));
        }
        bindings.retain(|(_, chord, _, _)| !chord.is_empty());
        let droppable_defaults: Vec<i32> = bindings
            .iter()
            .filter_map(|(id, chord, _, _)| {
                audio_mixer_default_spec(*id, chord).map(|spec| spec.id)
            })
            .collect();
        let desired: Vec<_> = bindings
            .iter()
            .map(|(id, chord, _, _)| (*id, chord.as_str()))
            .collect();
        let failures = self
            .hotkeys
            .sync_with_defaults(&desired, &droppable_defaults);
        let mut cleared_defaults = Vec::new();
        self.hotkey_actions
            .retain(|id, _| desired.iter().any(|(wanted, _)| wanted == id));
        for (id, chord, action, params) in bindings {
            if let Some((_, error)) = failures.iter().find(|(failed, _)| *failed == id) {
                if let Some(spec) = audio_mixer_default_spec(id, &chord) {
                    tracing::warn!(
                        id,
                        action,
                        chord,
                        path = spec.config_path,
                        error = %format!("{error:#}"),
                        "Default audio mixer hotkey conflicted and was cleared"
                    );
                    self.hotkey_actions.remove(&id);
                    cleared_defaults.push(spec.config_path);
                    self.hotkey_conflicts
                        .push(default_hotkey_cleared_message(action, &chord, error));
                } else {
                    tracing::warn!(
                        id,
                        action,
                        chord,
                        error = %format!("{error:#}"),
                        "Global hotkey registration failed"
                    );
                    self.hotkey_conflicts
                        .push(hotkey_failure_message(action, &chord, error));
                }
            } else {
                self.hotkey_actions.insert(id, (action.into(), params));
            }
        }
        if !cleared_defaults.is_empty() {
            if let Err(error) = clear_conflicted_audio_hotkeys(
                &mut self.store,
                &mut self.ctx.config.audio,
                &cleared_defaults,
            ) {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "Persisting cleared default audio hotkeys failed"
                );
            }
            if let Err(error) = self.sync_settings("audio") {
                tracing::warn!(
                    error = %format!("{error:#}"),
                    "Syncing cleared default audio hotkeys to settings failed"
                );
            }
        }
        if !self.hotkey_conflicts.is_empty() && self.hotkey_conflicts != previous_conflicts {
            let _ = self.tray.notify(
                &tr("notification.hotkey_conflicts"),
                &self.hotkey_conflicts.join("\n"),
            );
        }
    }
    fn refresh_memory_tray(&mut self) -> Result<()> {
        let config = &self.ctx.config.memory;
        if !config.enabled || !config.tray_icon.enabled {
            self.memory_tray.take();
            return Ok(());
        }
        if self.memory_tray.is_none() {
            self.memory_tray = Some(Tray::new_with_id(self.hwnd, 3)?);
        }
        if let Some(tray) = &mut self.memory_tray {
            tray.set_memory_icon(self.memory_load, &config.tray_icon)?;
            tray.set_tooltip(
                &tr("memory.tray_tooltip").replace("{percent}", &self.memory_load.to_string()),
            )?;
        }
        Ok(())
    }
    fn prepare_modal(&self) -> Result<()> {
        if self.vision.borrow().has_active_capture() {
            self.vision.borrow_mut().close_active_capture();
        }
        self.search_popup.hide();
        self.clipboard.borrow_mut().close_ui(&self.ctx)
    }
    fn confirm(&self, message: &str) -> bool {
        if let Err(error) = self.prepare_modal() {
            self.report(&error);
            return false;
        }
        let title = wide(&tr("app.name"));
        let message = wide(message);
        unsafe {
            MessageBoxW(
                Some(self.hwnd),
                PCWSTR(message.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_YESNO | MB_ICONWARNING,
            ) == IDYES
        }
    }
    fn clean_memory(&mut self, params: Value) -> Result<Value> {
        ensure!(self.ctx.config.memory.enabled, "{}", tr("memory.disabled"));
        if !single_instance::is_elevated()? {
            if self.confirm(&tr("memory.elevation_prompt")) {
                elevation::restart(&self.ctx.data_dir)?;
                unsafe { PostQuitMessage(0) };
            }
            return Ok(json!({"queued":false,"requires_elevation":true}));
        }
        let config = &self.ctx.config.memory;
        let mask = params
            .get("regions_mask")
            .and_then(Value::as_u64)
            .map(|mask| mask as u32)
            .unwrap_or(config.clean_regions_mask);
        let confirmed = params
            .get("confirmed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !confirmed && config.confirm_before_clean && !self.confirm(&tr("memory.confirm_clean")) {
            return Ok(json!({"queued":false}));
        }
        if !confirmed
            && config.warn_on_standby_modified
            && mask & orbment_analyzer::memory_clean::STALL_RISK_MASK != 0
            && !self.confirm(&tr("memory.confirm_expensive"))
        {
            return Ok(json!({"queued":false}));
        }
        self.memory.borrow_mut().queue_clean(mask)?;
        Ok(json!({"queued":true}))
    }
    fn refresh_audio_tray(&mut self) -> Result<()> {
        if self.audio.borrow().service_state() != ServiceState::Running {
            if let Some(host) = &self.settings {
                host.set_audio_devices(Value::Null);
            }
            self.audio_tray.take();
            self.tray.set_icon_path("")?;
            self.tray.set_tooltip(&tr("app.name"))?;
            self.last_playback = None;
            self.last_recording = None;
            return Ok(());
        }
        let snapshot = self.audio.borrow().service()?.snapshot()?;
        let selections_changed = self
            .store
            .save_audio_selections(&snapshot.selected_playback, &snapshot.selected_recording)?;
        if selections_changed {
            self.ctx.config.audio.selected_playback_devices = snapshot.selected_playback.clone();
            self.ctx.config.audio.selected_recording_devices = snapshot.selected_recording.clone();
        }
        if let Some(host) = &self.settings {
            if selections_changed {
                host.sync_module("audio", self.store.get("audio")?);
            }
            if host.settings_page_data() == "audio" {
                host.set_audio_devices(serde_json::to_value(&snapshot)?);
            }
        }
        let config = &self.ctx.config.audio;
        let playback = snapshot
            .playback
            .iter()
            .find(|device| Some(&device.id) == snapshot.default_playback.as_ref());
        let recording = snapshot
            .recording
            .iter()
            .find(|device| Some(&device.id) == snapshot.default_recording.as_ref());
        let playback_text = playback.map(|device| device.name.as_str()).unwrap_or("");
        let recording_text = recording.map(|device| device.name.as_str()).unwrap_or("");
        let tooltip = match config.tooltip_info.as_str() {
            "Playback" => format!("{}: {playback_text}", tr("audio.playback")),
            "Recording" => format!("{}: {recording_text}", tr("audio.recording")),
            "Both" => format!(
                "{}: {playback_text}\n{}: {recording_text}",
                tr("audio.playback"),
                tr("audio.recording")
            ),
            _ => tr("app.name"),
        };
        let recording_changed = snapshot.default_recording != self.last_recording;
        let playback_changed = snapshot.default_playback != self.last_playback;
        if recording_changed || playback_changed {
            self.audio_icon_recording = recording_changed && !playback_changed;
        }
        let use_recording = config.switch_icon_mode == "Recording"
            || (config.switch_icon_mode == "Both" && self.audio_icon_recording);
        let icon_path = if config.switch_icon_mode == "Never" {
            ""
        } else if use_recording {
            snapshot
                .recording_metadata
                .iter()
                .find(|device| Some(&device.id) == snapshot.default_recording.as_ref())
                .and_then(|device| device.icon_path.as_deref())
                .unwrap_or("")
        } else {
            snapshot
                .playback_metadata
                .iter()
                .find(|device| Some(&device.id) == snapshot.default_playback.as_ref())
                .and_then(|device| device.icon_path.as_deref())
                .unwrap_or("")
        };
        if config.tray_icon.enabled {
            if self.audio_tray.is_none() {
                self.audio_tray = Some(Tray::new_with_id(self.hwnd, 2)?);
            }
            self.tray.set_icon_path("")?;
            self.tray.set_tooltip(&tr("app.name"))?;
            if let Some(tray) = &mut self.audio_tray {
                tray.set_icon_path(icon_path)?;
                tray.set_tooltip(&tooltip)?;
            }
        } else {
            self.audio_tray.take();
            self.tray.set_icon_path(icon_path)?;
            self.tray.set_tooltip(&tooltip)?;
        }
        self.last_playback = snapshot.default_playback;
        self.last_recording = snapshot.default_recording;
        Ok(())
    }
    fn report(&self, error: &anyhow::Error) {
        tracing::warn!("{error:#}");
        let _ = self.tray.notify(&tr("app.error"), &format!("{error:#}"));
    }
    fn status(&self) -> Result<Value> {
        let mut status = diag::collect(
            self.manager.snapshot(),
            self.audio.borrow().hook.references(),
        )?;
        status["database_path"] = json!(self.ctx.data_dir.join("orbment.db"));
        status["config_path"] = json!(self.store.path());
        status["mcp_enabled"] = json!(self.ctx.config.mcp.enabled);
        status["hotkey_conflicts"] = json!(self.hotkey_conflicts);
        status["autostart_enabled"] = json!(self.autostart_enabled);
        status["monitor_unavailable"] = json!(self.monitor_unavailable);
        status["file_tools"] = self.file_tools.diagnostics();
        Ok(status)
    }
    fn sync_settings(&self, path: &str) -> Result<()> {
        if let Some(host) = &self.settings {
            if path.is_empty() {
                host.sync_config(self.store.get("")?);
            } else {
                let module = path.split('.').next().expect("module");
                host.sync_module(module, self.store.get(module)?);
            }
        }
        Ok(())
    }
    fn sync_monitor_notices(&self) {
        if let Some(host) = &self.settings {
            host.set_monitor_notices(
                self.monitor_unavailable
                    .values()
                    .map(|key| tr(key))
                    .collect(),
            );
        }
    }
    fn refresh_settings_page(&mut self) -> Result<()> {
        let Some(host) = &self.settings else {
            return Ok(());
        };
        match host.settings_page_data() {
            "audio" => {
                let devices = match self.audio.borrow().service.as_ref() {
                    Some(service) => serde_json::to_value(service.snapshot()?)?,
                    None => Value::Null,
                };
                host.set_audio_devices(devices);
            }
            "diagnostics" => {
                let mut diagnostics = self.hotkey_conflicts.clone();
                diagnostics.push(serde_json::to_string_pretty(&self.status()?)?);
                host.set_diagnostics(diagnostics);
            }
            "vision_pins" => {
                self.pin_revision = None;
                self.sync_pin_history()?;
            }
            _ => {}
        }
        Ok(())
    }
    fn sync_pin_history(&mut self) -> Result<()> {
        let Some(host) = &self.settings else {
            return Ok(());
        };
        if host.settings_page_data() != "vision_pins" {
            return Ok(());
        }
        let mut vision = self.vision.borrow_mut();
        if vision.service_state() != ServiceState::Running {
            self.pin_revision = None;
            host.set_pin_history(json!([]));
            return Ok(());
        }
        let service = vision.service()?;
        let revision = service.pin_history_revision();
        if self.pin_revision != Some(revision) {
            self.pin_revision = Some(revision);
            host.set_pin_history(serde_json::to_value(service.pin_history()?)?);
        }
        Ok(())
    }
    fn show_settings(&mut self) -> Result<()> {
        if self.settings.as_ref().is_some_and(|host| !host.is_alive()) {
            self.settings.take();
            if let Err(error) = self.file_tools.action(FileToolsAction::DiskClosed) {
                self.report(&error);
            }
        }
        if self.settings.is_none() {
            self.history_request = self.history_request.wrapping_add(1);
            self.settings = Some(MainHostWindow::new(
                self.graphics.clone(),
                self.store.get("")?,
                self.hwnd,
            )?);
            if let Some(host) = &self.settings {
                host.set_file_tools_state(self.file_tools.state.clone());
            }
            self.sync_monitor_notices();
            self.sync_update();
        }
        if let Some(host) = &self.settings {
            host.show();
        }
        Ok(())
    }
    fn sync_pipe(&mut self) -> Result<()> {
        if self.ctx.config.mcp.enabled && self.pipe.is_none() {
            let requests = self.requests.clone();
            self.pipe = Some(PipeServer::start(move |request| requests.call(request))?);
        } else if !self.ctx.config.mcp.enabled && self.settings_exchange.is_none() {
            self.pipe.take();
        }
        Ok(())
    }
    fn apply_config(&mut self, path: &str) -> Result<()> {
        self.apply_paths(&[path])
    }

    fn apply_paths(&mut self, paths: &[&str]) -> Result<()> {
        self.ctx.config = self.store.config.clone();
        let affects = |section: &str| {
            paths.iter().any(|&path| {
                path.is_empty()
                    || path == section
                    || path
                        .strip_prefix(section)
                        .is_some_and(|rest| rest.starts_with('.'))
            })
        };
        let app_field = |field: &str| {
            paths
                .iter()
                .any(|&path| path.is_empty() || path == "app" || path == field)
        };
        let ocr = paths
            .iter()
            .any(|&path| path == "app" || path.starts_with("app.ocr_"));
        let mut errors = Vec::new();
        let mut hotkeys_dirty = false;
        if app_field("app.autostart") && self.autostart_enabled != self.ctx.config.app.autostart {
            match autostart::set_enabled(self.ctx.config.app.autostart, &self.ctx.data_dir) {
                Ok(()) => self.autostart_enabled = self.ctx.config.app.autostart,
                Err(error) => errors.push(error),
            }
        }
        if app_field("app.log_level")
            && let Err(error) = logging::set_level(&self.ctx.config.app.log_level)
        {
            errors.push(error);
        }
        if app_field("app.log_retention_days")
            && let Err(error) = logging::cleanup_old_logs(
                &self.ctx.data_dir,
                self.ctx.config.app.log_retention_days,
            )
        {
            errors.push(error);
        }
        if affects("vision") || ocr {
            if let Err(error) = self.notes.configure(self.ctx.config.vision.enabled) {
                errors.push(error);
            }
            if let Err(error) = self.vision.borrow_mut().apply_config(&self.ctx) {
                errors.push(error);
            }
            if let Err(error) = self.sync_vision_hook() {
                errors.push(error);
            }
            hotkeys_dirty = true;
        }
        if affects("quick_ask") {
            if let Err(error) = self.quickask.borrow_mut().start_service(&self.ctx) {
                errors.push(error);
            }
            hotkeys_dirty = true;
        }
        if affects("audio") {
            if !self.ctx.config.audio.enabled {
                self.mixer.take();
            }
            if let Err(error) = self.audio.borrow_mut().apply_config(&self.ctx) {
                errors.push(error);
            }
            hotkeys_dirty = true;
            if let Err(error) = self.refresh_audio_tray() {
                errors.push(error);
            }
        }
        if affects("monitor") {
            self.monitor_unavailable.clear();
            self.sync_monitor_notices();
            if let Err(error) = self.monitor.borrow_mut().apply_config(&self.ctx) {
                errors.push(error);
            }
        }
        if affects("memory") {
            if let Err(error) = self.memory.borrow_mut().apply_config(&self.ctx) {
                errors.push(error);
            }
            if let Err(error) = self.refresh_memory_tray() {
                errors.push(error);
            }
            hotkeys_dirty = true;
        }
        if affects("utilities") {
            if let Err(error) = self.utilities.borrow_mut().apply_config(&self.ctx) {
                errors.push(error);
            }
            hotkeys_dirty = true;
        }
        if affects("clipboard") || affects("quick_ask") || ocr || affects("vision") {
            if let Err(error) = self.clipboard.borrow_mut().apply_config(&self.ctx) {
                errors.push(error);
            }
            if let Err(error) = self.sync_clipboard_hook() {
                errors.push(error);
            }
            hotkeys_dirty = true;
        }
        if affects("file_search") || affects("disk_analyzer") {
            if !self.ctx.config.file_search.enabled {
                self.search_popup.hide();
            }
            if let Err(error) = self.file_tools.configure(
                self.ctx.config.file_search.clone(),
                self.ctx.config.disk_analyzer.clone(),
            ) {
                errors.push(error);
            }
            if let Err(error) = self.sync_search_hook() {
                errors.push(error);
            }
            hotkeys_dirty = true;
        }
        if hotkeys_dirty {
            self.register_hotkeys();
        }
        if let Err(error) = self.sync_pipe() {
            errors.push(error);
        }
        let path = if paths.len() == 1 { paths[0] } else { "" };
        if let Err(error) = self.sync_settings(path) {
            errors.push(error);
        }
        if paths.contains(&"") {
            self.pin_revision = None;
            if self
                .settings
                .as_ref()
                .is_some_and(|host| host.settings_page_data() == "diagnostics")
                && let Err(error) = self.refresh_settings_page()
            {
                errors.push(error);
            }
        }
        if !errors.is_empty() {
            bail!(
                "{}",
                errors
                    .iter()
                    .map(|error| format!("{error:#}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
        Ok(())
    }
    fn codex_settings(&mut self, request: &ipc::ActionRequest) -> Result<Value> {
        let policy = &self.ctx.config.mcp;
        ensure!(
            policy.enabled && policy.allow_codex_settings && request.from_codex_desktop(),
            "仅允许已授权的本机 Codex 桌面端管理设置"
        );
        match request.action.as_str() {
            "codex.settings_search" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Search {
                    #[serde(default)]
                    query: String,
                }
                let q: Search = parameters(request.params.clone())?;
                Ok(Value::Array(orbment_ui::search_settings(
                    &self.store.get("")?,
                    &q.query,
                )))
            }
            "codex.settings_get" => self
                .store
                .get(&parameters::<GetConfig>(request.params.clone())?.path),
            "codex.settings_update" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Update {
                    changes: Vec<orbment_core::config::SettingChange>,
                    #[serde(default)]
                    dry_run: bool,
                }
                let update: Update = parameters(request.params.clone())?;
                let paths = update
                    .changes
                    .iter()
                    .map(|c| c.path.as_str())
                    .collect::<Vec<_>>();
                let before = paths
                    .iter()
                    .map(|path| self.store.get(path))
                    .collect::<Result<Vec<_>>>()?;
                let values = self
                    .store
                    .apply_settings_batch(&update.changes, update.dry_run)?;
                let changed = paths
                    .iter()
                    .zip(&before)
                    .filter_map(|(&path, old)| (values[path] != *old).then_some(path))
                    .collect::<Vec<_>>();
                if !update.dry_run && !changed.is_empty() {
                    if !self.store.config.mcp.enabled {
                        self.settings_exchange = request.exchange_finished();
                    }
                    self.apply_paths(&changed)
                        .context("设置已保存，部分运行时更新失败")?;
                }
                Ok(json!({"dry_run":update.dry_run,"changed":changed,"values":values}))
            }
            _ => bail!("未知的设置请求"),
        }
    }
    fn set_config(&mut self, path: &str, value: Value, external: bool) -> Result<()> {
        if external {
            self.store.set_external(path, value)?;
        } else if !self.store.set_json_if_changed(path, value)? {
            return self.sync_settings(path);
        }
        self.apply_config(path)
    }
    fn request_history(
        &self,
        params: Value,
        complete: impl FnOnce(Result<Value>) + Send + 'static,
    ) {
        let request = match parameters::<TrafficHistory>(params) {
            Ok(request) => request,
            Err(error) => {
                complete(Err(error));
                return;
            }
        };
        if let Some(service) = &self.monitor.borrow().service {
            service.traffic_history_async(request.start_date, request.end_date, move |result| {
                complete(result.and_then(|rows| serde_json::to_value(rows).map_err(Into::into)));
            });
        } else {
            let data_dir = self.ctx.data_dir.clone();
            std::thread::spawn(move || {
                let result = (|| -> Result<Value> {
                    let database = db::open(&data_dir)?;
                    Ok(serde_json::to_value(orbment_monitor::history::query(
                        &database,
                        request.start_date.as_deref(),
                        request.end_date.as_deref(),
                    )?)?)
                })();
                complete(result);
            });
        }
    }

    fn dispatch_request(&mut self, pending: PendingRequest) {
        if pending.is_cancelled() {
            return;
        }
        let action = pending.request.action.as_str();
        if file_tools::is_request(action) {
            self.file_tools.request(pending);
        } else if action == "vision.ocr" {
            let job = (|| -> Result<vision::OcrJob> {
                if pending.request.params.get("engine").is_none() {
                    self.choose_ocr_engine()?;
                }
                self.vision
                    .borrow_mut()
                    .prepare_ocr(pending.request.params.clone(), &self.ctx)
            })();
            match job {
                Ok(job) => self.vision.borrow_mut().request_ocr(job, pending),
                Err(error) => pending.reply(Err(error)),
            }
        } else if action == "vision.capture_screen" {
            let job = self
                .vision
                .borrow_mut()
                .prepare_capture(pending.request.params.clone(), &self.ctx);
            match job {
                Ok(job) => self.vision.borrow_mut().request_capture(job, pending),
                Err(error) => pending.reply(Err(error)),
            }
        } else if matches!(
            action,
            "memory.clean"
                | "memory.overview"
                | "memory.port_lookup"
                | "memory.process_kill"
                | "memory.process_reap_preview"
                | "memory.process_reap"
        ) {
            let config = self.ctx.config.memory.clone();
            std::thread::spawn(move || {
                if !pending.is_cancelled() {
                    let result = memory::execute(
                        &config,
                        &pending.request.action,
                        pending.request.params.clone(),
                    );
                    pending.reply(result);
                }
            });
        } else if matches!(
            action,
            "clipboard.write" | "clipboard.paste" | "clipboard.quick_paste"
        ) {
            self.clipboard.borrow_mut().request(pending, &self.ctx);
        } else if action == "monitor.traffic_history" {
            self.request_history(pending.request.params.clone(), move |result| {
                pending.reply(result)
            });
        } else {
            let result = self.command(&pending.request.action, pending.request.params.clone());
            pending.reply(result);
        }
    }

    fn queue_action(&mut self, action: &str, params: Value) -> Value {
        let events = self.events.clone();
        let hwnd = self.hwnd.0 as usize;
        self.dispatch_request(PendingRequest::new(
            ipc::ActionRequest::new(action, params),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            move |result| send_event(&events, hwnd, Event::ActionCompleted(result)),
        ));
        json!({"queued": true})
    }

    fn external_allowed(&self, action: &str) -> Result<()> {
        orbment_mcp::check_external_action(&self.ctx.config.mcp, action)
    }
    fn tray_menu(&self) -> TrayMenu {
        let hidden_pins = if self.ctx.config.vision.enabled {
            self.vision.borrow().hidden_pins()
        } else {
            Vec::new()
        };
        let flags = TrayMenuFlags {
            clipboard: self.ctx.config.clipboard.enabled,
            vision: self.ctx.config.vision.enabled,
            file_search: self.ctx.config.file_search.enabled,
            quick_ask: self.ctx.config.quick_ask.enabled,
            audio: self.ctx.config.audio.enabled,
            memory: self.ctx.config.memory.enabled,
            utilities: self.ctx.config.utilities.enabled,
            is_awake: self.ctx.config.utilities.enabled && self.utilities.borrow().is_awake(),
        };
        let mut menu = build_tray_menu(flags, &hidden_pins);
        if flags.vision {
            menu.items.insert(
                1,
                MenuItem {
                    label: "新建桌面便签".into(),
                    action: "notes.new".into(),
                    checked: false,
                },
            );
            if self.notes.has_hidden() {
                menu.items.insert(
                    2,
                    MenuItem {
                        label: "恢复隐藏便签".into(),
                        action: "notes.restore".into(),
                        checked: false,
                    },
                );
            }
        }
        menu
    }
    fn restore_hidden_pin(&mut self, id: &str) -> Result<()> {
        if !self.ctx.config.vision.enabled {
            return Ok(());
        }
        self.vision.borrow_mut().restore_hidden_pin(id)?;
        self.sync_pin_history()
    }
    fn restore_all_hidden_pins(&mut self) -> Result<()> {
        if !self.ctx.config.vision.enabled {
            return Ok(());
        }
        self.vision.borrow_mut().restore_all_hidden_pins()?;
        self.sync_pin_history()
    }
    fn command(&mut self, action: &str, params: Value) -> Result<Value> {
        match action {
            "notes.new" | "notes.restore" => {
                ensure!(self.ctx.config.vision.enabled, "请先启用截图、贴图与录屏");
                if action == "notes.new" {
                    self.notes.insert(None, false)?;
                } else {
                    self.notes.restore()?;
                }
                return Ok(json!({"ok":true}));
            }
            "collage.open" => {
                self.collage.open()?;
                return Ok(json!({"ok":true}));
            }
            "vision.open_history" => {
                self.show_settings()?;
                if let Some(host) = &self.settings {
                    host.select_page("vision_pins");
                }
                return Ok(json!({"ok":true}));
            }
            "vision.pin_action" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct PinAction {
                    id: String,
                    action: String,
                }
                let request: PinAction = parameters(params)?;
                if request.action == "vision.pin_precise_ocr" {
                    self.vision
                        .borrow_mut()
                        .read_pin(request.id, true, &self.ctx)?;
                    return Ok(Value::Null);
                }
                if request.action == orbment_vision::PIN_ACTION_ADD_TO_COLLAGE {
                    let image = self
                        .vision
                        .borrow_mut()
                        .service()?
                        .pin_image_data(&request.id)?;
                    self.collage.add(vec![image])?;
                    return Ok(json!({"ok":true}));
                }
                let action = match request.action.as_str() {
                    "copy_image" => "vision.copy_image",
                    "save_image" => "vision.save_image",
                    action => action,
                };
                ensure!(
                    action != "vision.pin_action"
                        && (vision::ACTIONS.contains(&action) || action == "quick_ask.capture"),
                    "Unknown pin action: {}",
                    request.action
                );
                self.vision.borrow_mut().activate_pin(&request.id)?;
                return self.command(action, Value::Null);
            }
            "vision.ocr" => return Ok(self.queue_action(action, params)),
            "vision.pin_history" => {
                let history = self
                    .vision
                    .borrow_mut()
                    .command(action, params, &self.ctx)?;
                if let Some(host) = &self.settings
                    && host.settings_page_data() == "vision_pins"
                {
                    host.set_pin_history(history.clone());
                }
                return Ok(history);
            }
            action if vision::ACTIONS.contains(&action) => {
                if matches!(action, "vision.pin_select_text" | "vision.ocr_show") {
                    self.choose_ocr_engine()?;
                }
                let result = self.vision.borrow_mut().command(action, params, &self.ctx);
                self.vision
                    .borrow_mut()
                    .sync_recording_hooks(&mut self.audio.borrow_mut().hook, &self.ctx)?;
                self.sync_pin_history()?;
                return result;
            }
            "quick_ask.open" => {
                self.quickask
                    .borrow_mut()
                    .open_ui(ActivateTrigger::Action, &self.ctx)?;
            }
            "quick_ask.capture" => {
                self.vision.borrow_mut().request_quick_context(params)?;
            }
            "app.clear_traces" => {
                ensure!(
                    self.confirm(&tr("app.clear_traces_confirm")),
                    "{}",
                    tr("app.cancelled")
                );
                self.vision
                    .borrow_mut()
                    .release_recording_hooks(&mut self.audio.borrow_mut().hook)?;
                self.vision.borrow_mut().clear_traces(&self.ctx)?;
                self.database.execute("DELETE FROM pin_records", [])?;
                self.quickask.borrow_mut().clear_credentials(&self.ctx)?;
                autostart::set_enabled(false, &self.ctx.data_dir)?;
                self.autostart_enabled = false;
                self.store.set_json("app.autostart", json!(false))?;
                self.store
                    .set_json("vision.shell_context_menu", json!(false))?;
                self.sync_settings("app")?;
                self.pin_revision = None;
                self.apply_config("vision")?;
                return Ok(json!({"ok":true}));
            }
            "file_search.toggle" => {
                ensure!(
                    self.ctx.config.file_search.enabled,
                    "{}",
                    tr("file_tools.error.disabled")
                );
                if self.search_popup.is_visible() {
                    self.search_popup.hide();
                } else {
                    self.search_popup.show(&self.ctx.config.file_search)?;
                }
            }
            "disk_analyzer.open" | "disk_analyzer.open_locks" => {
                ensure!(
                    self.ctx.config.disk_analyzer.enabled,
                    "{}",
                    tr("file_tools.error.disabled")
                );
                self.show_settings()?;
                if let Some(host) = &self.settings {
                    host.select_page(if action == "disk_analyzer.open" {
                        "disk_analysis"
                    } else {
                        "file_unlock"
                    });
                }
            }
            action if file_tools::is_request(action) => {
                return Ok(self.queue_action(action, params));
            }
            "app.status" => return self.status(),
            "app.config_get" => return self.store.get(&parameters::<GetConfig>(params)?.path),
            "app.config_set" => {
                let request: SetConfig = parameters(params)?;
                self.set_config(&request.path, request.value, true)?;
                return self.store.get(&request.path);
            }
            "clipboard.write" | "clipboard.paste" | "clipboard.quick_paste" => {
                return Ok(self.queue_action(action, params));
            }
            "clipboard.toggle" | "clipboard.open" => {
                return self
                    .clipboard
                    .borrow_mut()
                    .command(action, params, &self.ctx);
            }
            "memory.clean" => return self.clean_memory(params),
            "memory.toggle_window" => {
                if self
                    .settings
                    .as_ref()
                    .is_some_and(MainHostWindow::memory_ui_visible)
                {
                    self.settings.take();
                    self.file_tools.action(FileToolsAction::DiskClosed)?;
                } else {
                    return self.command("memory.open_analyzer", Value::Null);
                }
            }
            "app.open_task_manager" => {
                std::process::Command::new("taskmgr.exe").spawn()?;
            }
            "memory.overview"
            | "memory.port_lookup"
            | "memory.process_kill"
            | "memory.process_reap_preview"
            | "memory.process_reap" => {
                return Ok(self.queue_action(action, params));
            }
            "memory.open_analyzer"
            | "memory.open_reaper"
            | "memory.open_ports"
            | "utilities.open_status"
            | "clipboard.open_settings" => {
                self.show_settings()?;
                if let Some(host) = &self.settings {
                    host.select_page(match action {
                        "memory.open_reaper" => "memory_reaper",
                        "memory.open_ports" => "memory_ports",
                        "utilities.open_status" => "utilities_status",
                        "clipboard.open_settings" => "clipboard",
                        _ => "memory_analyzer",
                    });
                }
            }
            "memory.elevate" => {
                elevation::restart(&self.ctx.data_dir)?;
                unsafe { PostQuitMessage(0) };
            }
            "utilities.set_topmost"
            | "utilities.pick_color"
            | "utilities.keep_awake"
            | "utilities.display_brightness"
            | "utilities.brightness_up"
            | "utilities.brightness_down" => {
                return self
                    .utilities
                    .borrow_mut()
                    .command(action, params, &self.ctx);
            }
            "audio.mixer" => {
                if !self.mixer.take().is_some_and(|window| window.visible()) {
                    let audio = self.audio.borrow();
                    self.mixer = Some(mixer::MixerWindow::open(
                        audio.service()?,
                        self.graphics.clone(),
                        self.hwnd,
                    )?);
                }
                return Ok(json!({"visible":self.mixer.is_some()}));
            }
            "audio.foreground_volume_up"
            | "audio.foreground_volume_down"
            | "audio.foreground_mute" => {
                use orbment_audio::mixer::ForegroundOp;
                let op = match action {
                    "audio.foreground_volume_up" => ForegroundOp::Up,
                    "audio.foreground_volume_down" => ForegroundOp::Down,
                    _ => ForegroundOp::Mute,
                };
                self.audio.borrow().service()?.foreground_volume(op)?;
                return Ok(json!({"queued":true}));
            }
            "audio.list_devices" => {
                return Ok(serde_json::to_value(
                    self.audio.borrow().service()?.snapshot()?,
                )?);
            }
            "audio.quick_menu_playback" | "audio.quick_menu_recording" => {
                self.audio
                    .borrow()
                    .service()?
                    .request_quick_menu(action == "audio.quick_menu_recording")?;
            }
            "audio.switch_playback" | "audio.switch_recording" => {
                let request: SwitchDevice = parameters(params)?;
                let audio = self.audio.borrow();
                let service = audio.service()?;
                match (action, request.device_id) {
                    ("audio.switch_playback", Some(id)) => service.select_playback(id)?,
                    ("audio.switch_playback", None) => service.switch_playback()?,
                    (_, Some(id)) => service.select_recording(id)?,
                    (_, None) => service.switch_recording()?,
                }
                return Ok(serde_json::to_value(service.snapshot()?)?);
            }
            "audio.toggle_mic_mute" => {
                let audio = self.audio.borrow();
                audio.service()?.toggle_mic_mute()?;
                return Ok(serde_json::to_value(audio.service()?.snapshot()?)?);
            }
            "audio.route_process" => {
                let request: RouteProcess = parameters(params)?;
                ensure!(
                    usize::from(request.pid.is_some())
                        + usize::from(request.process_path.is_some())
                        + usize::from(request.process_name.is_some())
                        <= 1,
                    "pid, process_path and process_name are mutually exclusive"
                );
                self.audio.borrow().service()?.route_process(
                    request.pid,
                    request.process_path,
                    request.process_name,
                    request.device_id,
                    request.recording,
                )?;
            }
            "audio.apply_profile" => {
                self.audio
                    .borrow()
                    .service()?
                    .apply_profile(parameters::<Profile>(params)?.id)?;
            }
            "monitor.snapshot" => {
                return Ok(serde_json::to_value(
                    self.monitor.borrow().service()?.snapshot(),
                )?);
            }
            "monitor.traffic_history" => {
                let events = self.events.clone();
                let hwnd = self.hwnd.0 as usize;
                self.history_request = self.history_request.wrapping_add(1);
                let request = self.history_request;
                self.request_history(params, move |result| {
                    send_event(&events, hwnd, Event::MonitorHistory(request, result));
                });
                return Ok(json!({"queued":true}));
            }
            "audio.toggle_knob_remap" => {
                self.set_config(
                    "audio.knob_remap.intercept_volume_mute",
                    json!(!self.ctx.config.audio.knob_remap.intercept_volume_mute),
                    false,
                )?;
            }
            "monitor.toggle_taskbar" => {
                self.set_config(
                    "monitor.taskbar.enabled",
                    json!(!self.ctx.config.monitor.taskbar.enabled),
                    false,
                )?;
            }
            "monitor.toggle_floating" => {
                self.set_config(
                    "monitor.floating.enabled",
                    json!(!self.ctx.config.monitor.floating.enabled),
                    false,
                )?;
            }
            "monitor.toggle_more_info" => {
                self.set_config(
                    "monitor.floating.show_cpu_memory",
                    json!(!self.ctx.config.monitor.floating.show_cpu_memory),
                    false,
                )?;
            }
            "monitor.open_history" => {
                self.show_settings()?;
                if let Some(host) = &self.settings {
                    host.select_page("history");
                }
            }
            "monitor.open_settings" | "monitor.open_skins" => {
                self.show_settings()?;
                if let Some(host) = &self.settings {
                    host.select_page("monitor");
                }
            }
            "app.open_config" => self.show_settings()?,
            "app.about" => {
                self.show_settings()?;
                if let Some(host) = &self.settings {
                    host.select_page("about");
                }
            }
            "app.reload_config" => {
                self.store.reload()?;
                self.apply_config("")?;
            }
            "app.export_diag" => {
                let path = self.ctx.data_dir.join("diagnostics.json");
                atomic_write(&path, &serde_json::to_vec_pretty(&self.status()?)?)?;
                self.tray.notify(
                    &tr("notification.diag_exported"),
                    &path.display().to_string(),
                )?;
                return Ok(json!({"path":path}));
            }
            "app.toggle_autostart" => {
                self.set_config("app.autostart", json!(!self.autostart_enabled), false)?;
            }
            "app.exit" => unsafe {
                PostQuitMessage(0);
            },
            _ => bail!("unknown action: {action}"),
        }
        Ok(json!({"ok":true}))
    }
    fn event(&mut self, event: Event) -> Result<Option<Action>> {
        match event {
            Event::Update(id, msg) => self.update_message(id, msg),
            Event::MonitorHistory(request, result) => {
                if request == self.history_request
                    && let Some(host) = &self.settings
                    && host.settings_page_data() == "history"
                {
                    host.set_monitor_history(result?);
                }
            }
            Event::ActionCompleted(result) => {
                result?;
            }
            Event::Memory(event) => match event {
                MemoryEvent::Usage { load_pct } => {
                    self.memory_load = load_pct;
                    self.refresh_memory_tray()?;
                }
                MemoryEvent::Cleaned { report, .. } => {
                    if self.ctx.config.memory.show_clean_result_notification {
                        let mut message = tr("memory.clean_result").replace(
                            "{mb}",
                            &format!("{:.1}", report.released_bytes as f64 / 1_048_576.0),
                        );
                        let errors: Vec<_> = report
                            .regions
                            .iter()
                            .filter_map(|region| region.error.as_deref())
                            .collect();
                        if !errors.is_empty() {
                            message.push('\n');
                            message.push_str(&errors.join("\n"));
                        }
                        self.tray.notify_with_sound(
                            &tr("app.name"),
                            &message,
                            self.ctx.config.memory.notification_sound,
                        )?;
                    }
                }
                MemoryEvent::Failed { message, automatic } => {
                    if automatic {
                        tracing::warn!(%message, "Automatic memory cleanup failed");
                    } else {
                        self.tray.notify(&tr("app.error"), &message)?;
                    }
                }
            },
            Event::Audio(event) if self.ctx.config.audio.enabled => match event {
                AudioEvent::Notification(notification) => {
                    let title = tr(notification.title_key);
                    match notification.mode.as_str() {
                        "Banner" => self.audio.borrow_mut().osd.show(
                            &self.ctx.config.audio,
                            &format!("{title} {}", notification.message),
                        )?,
                        "SystemToast" => self.tray.notify(&title, &notification.message)?,
                        "Sound" => orbment_audio::osd::play_notification_sound()?,
                        _ => {}
                    }
                }
                AudioEvent::MicrophoneState { muted, badge_mode } => {
                    self.audio.borrow_mut().osd.set_microphone_state(
                        &self.ctx.config.audio,
                        muted,
                        &badge_mode,
                    )?;
                }
                AudioEvent::QuickMenu { recording, devices } => {
                    let menu = devices
                        .iter()
                        .map(|device| MenuItem {
                            label: device.name.clone(),
                            action: device.id.clone(),
                            checked: false,
                        })
                        .collect::<Vec<_>>();
                    match self.tray.show_menu(&menu) {
                        Ok(Some(id)) => {
                            return Ok(Some((
                                if recording {
                                    "audio.switch_recording"
                                } else {
                                    "audio.switch_playback"
                                }
                                .into(),
                                json!({"device_id":id}),
                            )));
                        }
                        result => {
                            self.audio.borrow().service()?.cancel_quick_menu()?;
                            result?;
                        }
                    }
                }
                AudioEvent::ForegroundVolume(text) => {
                    let mut style = self.ctx.config.audio.clone();
                    style.max_number_notifications = style.max_number_notifications.min(1);
                    style.banner_on_screen_time_ms = 1000;
                    style.banner_display_info = "TextOnly".into();
                    self.audio.borrow_mut().osd.show(&style, &text)?;
                }
                AudioEvent::Switched(_) => {}
                AudioEvent::DevicesChanged => self.refresh_audio_tray()?,
                AudioEvent::Error(error) => self.tray.notify(&tr("app.error"), &error)?,
            },
            Event::Audio(_) => {}
            Event::Monitor(update) => {
                if self.ctx.config.monitor.enabled {
                    if self.monitor_unavailable != update.snapshot.sensors.unavailable {
                        self.monitor_unavailable = update.snapshot.sensors.unavailable.clone();
                        self.sync_monitor_notices();
                    }
                    for alert in &update.alerts {
                        let message = tr(alert.key)
                            .replace("{value}", &format!("{:.1}", alert.value))
                            .replace("{threshold}", &format!("{:.1}", alert.threshold));
                        self.tray.notify(&tr("monitor.alert"), &message)?;
                    }
                    self.monitor.borrow_mut().update(*update)?;
                }
            }
            Event::MonitorPosition(x, y) => {
                let mut config = self.ctx.config.monitor.floating.clone();
                config.pos_x = x;
                config.pos_y = y;
                self.store
                    .set_json("monitor.floating", serde_json::to_value(config)?)?;
                self.ctx.config.monitor = self.store.config.monitor.clone();
                self.sync_settings("monitor")?;
            }
            Event::MonitorAction(action) => {
                let name = match action {
                    1 => "monitor.open_history",
                    2 => "monitor.toggle_more_info",
                    3 => "monitor.open_settings",
                    6 => "monitor.open_skins",
                    _ => return Ok(None),
                };
                return Ok(Some((name.into(), Value::Null)));
            }
        }
        Ok(None)
    }
    fn settings_events(&mut self) {
        let events = self
            .settings
            .as_ref()
            .map(|host| host.take_events())
            .unwrap_or_default();
        let events = events.into_iter().map(|event| (true, event)).chain(
            self.search_popup
                .take_events()
                .into_iter()
                .map(|event| (false, event)),
        );
        for (from_settings, event) in events {
            let result = (|| -> Result<()> {
                match event {
                    SettingsEvent::Action { action, .. }
                        if from_settings && action.starts_with("update.") =>
                    {
                        self.manual_update(&action)?
                    }
                    SettingsEvent::FileTools(action) => self.file_tools_action(action)?,
                    SettingsEvent::QuickAskModels {
                        config,
                        api_key_override,
                        result,
                    } => {
                        let spawn_error = result.clone();
                        if let Err(error) = std::thread::Builder::new()
                            .name("quickask-models".into())
                            .spawn(move || {
                                let models = orbment_quickask::llm_client::fetch_models(
                                    &config,
                                    api_key_override.as_deref(),
                                )
                                .map_err(|error| error.to_string());
                                let _ = result.send(models);
                            })
                        {
                            let _ = spawn_error.send(Err(error.to_string()));
                        }
                    }
                    SettingsEvent::Action { action, .. } if action == "settings.refresh_page" => {
                        self.refresh_settings_page()?;
                    }
                    SettingsEvent::Action { action, .. } if action == "audio.mixer" => {
                        // The explicit settings button always opens the popup. Only the
                        // global shortcut and tray toggle it closed.
                        if !self.mixer.as_ref().is_some_and(mixer::MixerWindow::visible) {
                            self.command(&action, Value::Null)?;
                        }
                    }
                    SettingsEvent::Action { action, params } => {
                        self.command(&action, params)?;
                    }
                    SettingsEvent::ConfigChanged { path, value } => {
                        if let Err(error) = self.set_config(&path, value, false) {
                            self.report(&error);
                            self.sync_settings("")?;
                        }
                    }
                    SettingsEvent::Closed if from_settings => {
                        self.settings.take();
                        self.file_tools.action(FileToolsAction::DiskClosed)?;
                    }
                    SettingsEvent::Closed => {}
                    SettingsEvent::DeviceLost => self.rebuild_graphics()?,
                    SettingsEvent::FilesDropped(paths) => {
                        self.tray.notify(
                            &tr("app.name"),
                            &tr("settings.drop_not_supported")
                                .replace("{count}", &paths.len().to_string()),
                        )?;
                    }
                    SettingsEvent::Error(error) => self.tray.notify(&tr("app.error"), &error)?,
                }
                Ok(())
            })();
            if let Err(error) = result {
                self.report(&error);
            }
        }
    }
    fn file_tools_action(&mut self, action: FileToolsAction) -> Result<()> {
        match &action {
            FileToolsAction::Ports { port } => return self.open_file_tools_ports(*port),
            FileToolsAction::Search { query } => {
                if let Some(port) = query
                    .trim()
                    .strip_prefix(":ports ")
                    .and_then(|value| value.trim().parse::<u16>().ok())
                {
                    return self.open_file_tools_ports(port);
                }
            }
            FileToolsAction::CloseHandle { lock } => {
                ensure!(
                    lock.handle.is_some(),
                    "{}",
                    tr("file_tools.error.unavailable")
                );
            }
            _ => {}
        }
        let opened = matches!(&action, FileToolsAction::Open { .. });
        self.file_tools.action(action)?;
        if opened {
            self.search_popup.hide();
        }
        Ok(())
    }

    fn open_file_tools_ports(&mut self, port: u16) -> Result<()> {
        ensure!(self.ctx.config.memory.enabled, "{}", tr("memory.disabled"));
        self.search_popup.hide();
        self.show_settings()?;
        if let Some(host) = &self.settings {
            host.show_ports(port);
        }
        Ok(())
    }
    fn rebuild_graphics(&mut self) -> Result<()> {
        let graphics = Rc::new(D2dContext::new()?);
        self.audio
            .borrow_mut()
            .rebuild_graphics(graphics.clone(), &self.ctx)?;
        self.monitor
            .borrow_mut()
            .rebuild_graphics(graphics.clone(), &self.ctx)?;
        self.utilities
            .borrow_mut()
            .rebuild_graphics(graphics.clone(), &self.ctx)?;
        self.clipboard
            .borrow_mut()
            .rebuild_graphics(graphics.clone(), &self.ctx)?;
        if let Some(host) = &mut self.settings {
            host.rebuild_graphics(graphics.clone())?;
        }
        self.notes.rebuild(graphics.clone())?;
        self.collage.rebuild(graphics.clone())?;
        if let Some(mixer) = &self.mixer {
            mixer.rebuild(graphics.clone())?;
        }
        self.search_popup.rebuild_graphics(graphics.clone())?;
        self.vision
            .borrow_mut()
            .rebuild_graphics(graphics.clone())?;
        self.quickask
            .borrow_mut()
            .rebuild_graphics(graphics.clone())?;
        self.graphics = graphics;
        Ok(())
    }
    fn checkpoint_database(&mut self, min_interval: Duration) -> Result<()> {
        checkpoint_if_due(
            &mut self.last_checkpoint,
            Instant::now(),
            min_interval,
            || db::checkpoint(&self.database),
        )?;
        Ok(())
    }
    fn maintenance(&mut self) -> Result<()> {
        // A settings call can disable its own server. Let the pipe finish the
        // reply before dropping the worker that is waiting on this UI thread.
        if self
            .settings_exchange
            .as_ref()
            .is_some_and(|done| done.load(std::sync::atomic::Ordering::Acquire))
        {
            self.settings_exchange = None;
            self.sync_pipe()?;
        }
        self.audio.borrow_mut().osd.retain_alive();
        let mut failure = None;
        for result in [
            self.utilities.borrow_mut().maintenance(),
            self.memory.borrow_mut().maintenance(),
            self.clipboard.borrow_mut().maintenance(&self.ctx),
            self.file_tools.maintenance(),
        ] {
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        let mut mixer_device_lost = false;
        if let Some(mixer) = &self.mixer {
            for event in mixer.events() {
                match event {
                    SettingsEvent::DeviceLost => mixer_device_lost = true,
                    SettingsEvent::Error(message) => {
                        failure.get_or_insert(anyhow::anyhow!(message));
                    }
                    _ => {}
                }
            }
            if !mixer.visible() {
                self.mixer.take();
            }
        }
        let note_device_lost = match self.notes.service() {
            Ok(lost) => lost,
            Err(err) => {
                failure.get_or_insert(err);
                false
            }
        };
        let collage_device_lost = match self.collage.service() {
            Ok(lost) => lost,
            Err(err) => {
                failure.get_or_insert(err);
                false
            }
        };
        for (content, append) in self.clipboard.borrow_mut().take_note_requests() {
            if let Err(err) = self.notes.insert(Some(content), append) {
                failure.get_or_insert(err);
            }
        }
        let pending_pins = self.clipboard.borrow_mut().take_pin_requests();
        for params in pending_pins {
            if let Err(error) = self.command("vision.pin_create", params) {
                failure.get_or_insert(error);
            }
        }
        for images in self.clipboard.borrow_mut().take_collage_requests() {
            if let Err(error) = self.collage.add(images) {
                failure.get_or_insert(error);
            }
        }
        self.search_popup
            .tick(u64::from(self.ctx.config.app.idle_destroy_seconds));
        if let Some(host) = &self.settings {
            host.refresh_file_tools();
            let audio = self.audio.borrow();
            if let Err(error) = host.sync_audio_mixer(audio.service.is_some(), |hwnd| {
                mixer::inline(audio.service()?, hwnd)
            }) {
                failure.get_or_insert(error);
            }
        }
        let clipboard_device_lost = self.clipboard.borrow_mut().take_device_lost();
        let quickask_device_lost = self.quickask.borrow_mut().take_device_lost();
        if (mixer_device_lost
            || clipboard_device_lost
            || quickask_device_lost
            || note_device_lost
            || collage_device_lost)
            && let Err(error) = self.rebuild_graphics()
        {
            failure.get_or_insert(error);
        }
        let needs_ocr_choice = self.clipboard.borrow_mut().needs_ocr_choice();
        if needs_ocr_choice {
            match self.choose_ocr_engine() {
                Ok(()) => {
                    if let Err(error) = self.clipboard.borrow_mut().resume_ocr_requests() {
                        failure.get_or_insert(error);
                    }
                }
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        self.memory.borrow_mut().set_ui_visible(
            self.settings
                .as_ref()
                .is_some_and(MainHostWindow::memory_ui_visible),
        );
        if let Some(host) = &self.settings {
            host.set_utilities_status(self.utilities.borrow().status());
        }
        if let Err(error) = self.checkpoint_database(CHECKPOINT_INTERVAL) {
            failure.get_or_insert(error);
        }
        if self.last_log_cleanup.elapsed() >= Duration::from_secs(86_400) {
            if let Err(error) = logging::cleanup_old_logs(
                &self.ctx.data_dir,
                self.ctx.config.app.log_retention_days,
            ) {
                failure.get_or_insert(error);
            }
            self.last_log_cleanup = Instant::now();
        }
        failure.map_or(Ok(()), Err)
    }
}

struct AudioMixerDefaultHotkey {
    id: i32,
    config_path: &'static str,
    default_chord: &'static str,
}

const AUDIO_MIXER_DEFAULT_HOTKEYS: [AudioMixerDefaultHotkey; 4] = [
    AudioMixerDefaultHotkey {
        id: 4,
        config_path: "audio.mixer_hotkey",
        default_chord: orbment_core::config::AudioConfig::DEFAULT_MIXER_HOTKEY,
    },
    AudioMixerDefaultHotkey {
        id: 5,
        config_path: "audio.foreground_volume_up_hotkey",
        default_chord: orbment_core::config::AudioConfig::DEFAULT_FOREGROUND_VOLUME_UP_HOTKEY,
    },
    AudioMixerDefaultHotkey {
        id: 6,
        config_path: "audio.foreground_volume_down_hotkey",
        default_chord: orbment_core::config::AudioConfig::DEFAULT_FOREGROUND_VOLUME_DOWN_HOTKEY,
    },
    AudioMixerDefaultHotkey {
        id: 7,
        config_path: "audio.foreground_mute_hotkey",
        default_chord: orbment_core::config::AudioConfig::DEFAULT_FOREGROUND_MUTE_HOTKEY,
    },
];

fn audio_mixer_default_spec(id: i32, chord: &str) -> Option<&'static AudioMixerDefaultHotkey> {
    AUDIO_MIXER_DEFAULT_HOTKEYS
        .iter()
        .find(|spec| spec.id == id && Hotkeys::chords_match(chord, spec.default_chord))
}

fn clear_audio_hotkey_field(audio: &mut orbment_core::config::AudioConfig, path: &str) {
    match path {
        "audio.mixer_hotkey" => audio.mixer_hotkey.clear(),
        "audio.foreground_volume_up_hotkey" => audio.foreground_volume_up_hotkey.clear(),
        "audio.foreground_volume_down_hotkey" => audio.foreground_volume_down_hotkey.clear(),
        "audio.foreground_mute_hotkey" => audio.foreground_mute_hotkey.clear(),
        _ => {}
    }
}

fn clear_conflicted_audio_hotkeys(
    store: &mut ConfigStore,
    audio: &mut orbment_core::config::AudioConfig,
    paths: &[&str],
) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    for &path in paths {
        clear_audio_hotkey_field(audio, path);
    }
    let changes: Vec<_> = paths
        .iter()
        .map(|&path| orbment_core::config::SettingChange {
            path: path.into(),
            value: json!(""),
        })
        .collect();
    store.apply_settings_batch(&changes, false)?;
    *audio = store.config.audio.clone();
    Ok(())
}

fn hotkey_action_label(action: &str) -> std::borrow::Cow<'static, str> {
    match action {
        "clipboard.toggle" => "剪贴板历史".into(),
        "clipboard.open_settings" => "剪贴板设置".into(),
        "clipboard.quick_paste" => "数字快捷粘贴".into(),
        "vision.capture" | "vision.capture_screen" => "区域截图".into(),
        "notes.new" => "新建桌面便签".into(),
        "vision.pin_last" => "贴图".into(),
        "vision.ocr_capture" | "vision.ocr" => "文字识别".into(),
        "vision.restore_last" => "恢复上一张关闭的贴图".into(),
        "vision.longshot" => "滚动长截图".into(),
        "vision.record_start" => "开始录屏".into(),
        "vision.record_stop" => "停止录屏".into(),
        "vision.record_edit" => "录屏编辑".into(),
        "vision.capture_for_quickask" => "截图提问".into(),
        "audio.switch_playback" | "audio.quick_menu_playback" => "切换播放设备".into(),
        "audio.switch_recording" | "audio.quick_menu_recording" => "切换录音设备".into(),
        "audio.toggle_mic_mute" => "切换麦克风静音".into(),
        "audio.mixer" => tr("audio.action_mixer").into(),
        "audio.foreground_volume_up" => tr("audio.action_foreground_volume_up").into(),
        "audio.foreground_volume_down" => tr("audio.action_foreground_volume_down").into(),
        "audio.foreground_mute" => tr("audio.action_foreground_mute").into(),
        "audio.apply_profile" => "音频配置方案".into(),
        "memory.clean" => "清理内存".into(),
        "utilities.set_topmost" => "窗口置顶".into(),
        "utilities.pick_color" => "屏幕取色".into(),
        "utilities.keep_awake" => "保持唤醒".into(),
        "utilities.brightness_up" => "提高屏幕亮度".into(),
        "utilities.brightness_down" => "降低屏幕亮度".into(),
        "file_search.toggle" => "文件搜索".into(),
        "quick_ask.open" => "快速提问".into(),
        _ => "自定义操作".into(),
    }
}

fn is_hotkey_occupied(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<windows::core::Error>()
        .is_some_and(|error| {
            error.code()
                == windows::core::HRESULT::from_win32(
                    windows::Win32::Foundation::ERROR_HOTKEY_ALREADY_REGISTERED.0,
                )
        })
}

fn is_hotkey_internal_conflict(error: &anyhow::Error) -> bool {
    let detail = error.to_string();
    detail.starts_with("Duplicate hotkey chord:")
        || detail.contains("conflicts with a retained binding")
}

fn hotkey_failure_message(action: &str, chord: &str, error: &anyhow::Error) -> String {
    let label = hotkey_action_label(action);
    let reason = if is_hotkey_occupied(error) {
        "已被其他程序占用"
    } else {
        "注册失败，请检查按键格式、重复绑定或其他程序占用情况"
    };
    format!("「{label}」快捷键 {chord} {reason}")
}

fn default_hotkey_cleared_message(action: &str, chord: &str, error: &anyhow::Error) -> String {
    let label = hotkey_action_label(action);
    let key = if is_hotkey_occupied(error) {
        "notification.hotkey_default_occupied"
    } else if is_hotkey_internal_conflict(error) {
        "notification.hotkey_default_duplicate"
    } else {
        "notification.hotkey_default_failed"
    };
    tr(key).replace("{label}", &label).replace("{chord}", chord)
}

fn tray_left_action(
    message: u32,
    audio_tray: bool,
    memory_tray: bool,
    audio: &orbment_core::config::AudioConfig,
) -> &'static str {
    if memory_tray {
        "memory.open_analyzer"
    } else if audio_tray
        && message == WM_LBUTTONDBLCLK
        && audio.enabled
        && audio.icon_double_click == "SwitchDevice"
    {
        "audio.switch_playback"
    } else {
        "app.open_config"
    }
}

fn main() {
    if let Some(result) = client::run_if_requested() {
        if let Err(error) = result {
            eprintln!("{error:#}");
            std::process::exit(1);
        }
        return;
    }
    let mut pending = None;
    if let Err(error) = run(&mut pending) {
        show_error(&tr("app.startup_error"), &error);
        std::process::exit(1);
    } else if let Some(install) = pending
        && let Err(error) = install.finish()
    {
        show_error("Orbment 更新", &error);
        std::process::exit(1);
    }
}
fn run(pending: &mut Option<update::Install>) -> Result<()> {
    let started = Instant::now();
    let options = Options::parse()?;
    if let Some(out_dir) = &options.render_ui_previews {
        let exe = std::env::current_exe()?;
        i18n::load(
            &exe.parent()
                .context("executable parent")?
                .join("assets/locales/zh-CN.toml"),
        )?;
        return preview::render(out_dir);
    }
    if let Some(pid) = options.restart_from {
        elevation::wait_for_parent(pid)?;
    }
    let Some(_instance) = single_instance::start()? else {
        if let Some(path) = &options.pin_image {
            orbment_ui::send_pin_image(&std::path::absolute(path)?)?;
        }
        return Ok(());
    };
    let exe = std::env::current_exe()?;
    let exe_dir = exe.parent().context("executable parent")?;
    let environment = std::env::var_os("ORBMENT_DATA_DIR").map(PathBuf::from);
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    let data_dir = std::path::absolute(resolve_data_dir(
        exe_dir,
        options.data_dir.as_deref(),
        environment.as_deref(),
        appdata.as_deref(),
    )?)?;
    i18n::load(&exe_dir.join("assets/locales/zh-CN.toml"))?;
    let store = ConfigStore::load(&data_dir)?;
    let _logging = logging::init(
        &data_dir,
        &store.config.app.log_level,
        store.config.app.log_retention_days,
    )?;
    let database = db::open(&data_dir)?;
    let event_loop = EventLoop::new()?;
    let hwnd = event_loop.hwnd();
    let graphics = Rc::new(D2dContext::new()?);
    let (sender, receiver) = mpsc::channel();
    let wake_hwnd = hwnd.0 as usize;
    let (requests, pending_requests) = ipc::request_channel(move || {
        wake(HWND(wake_hwnd as *mut std::ffi::c_void));
    });
    let audio = Rc::new(RefCell::new(AudioModule::new(
        graphics.clone(),
        hwnd,
        sender.clone(),
    )));
    let monitor = Rc::new(RefCell::new(MonitorModule::new(
        graphics.clone(),
        hwnd,
        sender.clone(),
    )));
    let memory_events = sender.clone();
    let memory = Rc::new(RefCell::new(MemoryModule::new(move |event| {
        send_event(&memory_events, wake_hwnd, Event::Memory(event));
    })));
    let utilities = Rc::new(RefCell::new(UtilitiesModule::new(graphics.clone(), hwnd)));
    let clipboard = Rc::new(RefCell::new(ClipboardModule::new(
        graphics.clone(),
        hwnd,
        started,
    )));
    let file_tools = FileTools::new(
        data_dir.clone(),
        store.config.file_search.clone(),
        store.config.disk_analyzer.clone(),
        hwnd,
    )?;
    let search_popup =
        SearchPopupWindow::new(graphics.clone(), hwnd, file_tools.state.clone(), started);
    let vision = Rc::new(RefCell::new(vision::VisionModule::new(
        graphics.clone(),
        hwnd,
    )));
    let quickask = Rc::new(RefCell::new(quickask::QuickAskModule::new(
        graphics.clone(),
        hwnd,
        started,
    )));
    let mut manager = ModuleManager::default();
    manager.register(audio.clone());
    manager.register(monitor.clone());
    manager.register(memory.clone());
    manager.register(utilities.clone());
    manager.register(clipboard.clone());
    manager.register(vision.clone());
    manager.register(quickask.clone());
    for module in file_tools.modules() {
        manager.register(Rc::new(RefCell::new(module)));
    }
    let tray = Tray::new(hwnd)?;
    let mut autostart_enabled = false;
    match autostart::status() {
        Ok(status) => {
            autostart_enabled = status.enabled;
            if store.config.app.autostart
                && (!status.enabled || !status.path_matches)
                && single_instance::is_elevated()?
            {
                match autostart::set_enabled(true, &data_dir) {
                    Ok(()) => autostart_enabled = true,
                    Err(error) => tracing::warn!("autostart registration: {error:#}"),
                }
            } else if status.enabled
                && !status.path_matches
                && let Err(error) =
                    tray.notify(&tr("app.name"), &tr("notification.autostart_moved"))
            {
                tracing::warn!("autostart notification: {error:#}");
            }
        }
        Err(error) => tracing::warn!("autostart status: {error:#}"),
    }
    let ctx = CoreContext {
        config: store.config.clone(),
        data_dir,
        ocr: std::sync::Arc::new(orbment_core::ocr::OcrRouter::default()),
    };
    let mut notes = notes::Notebook::new(&ctx.data_dir, graphics.clone(), hwnd, started);
    if let Err(e) = notes.configure(ctx.config.vision.enabled) {
        tracing::error!(error=%e,"Restoring notes");
    }
    let collage = collage::Collage::new(graphics.clone(), hwnd, started);
    let app = Rc::new(RefCell::new(App {
        updater: update::Updater::default(),
        notes,
        collage,
        mixer: None,
        store,
        ctx,
        database,
        last_checkpoint: Instant::now(),
        last_log_cleanup: Instant::now(),
        manager,
        audio,
        monitor,
        memory,
        clipboard,
        file_tools,
        vision,
        quickask,
        vision_gestures: None,
        vision_hook_config: None,
        search_popup,
        utilities,
        graphics,
        settings: None,
        history_request: 0,
        pin_revision: None,
        hotkeys: Hotkeys::new(hwnd),
        hotkey_actions: BTreeMap::new(),
        hotkey_conflicts: Vec::new(),
        tray,
        hwnd,
        monitor_unavailable: BTreeMap::new(),
        audio_tray: None,
        memory_tray: None,
        memory_load: 0,
        last_playback: None,
        last_recording: None,
        audio_icon_recording: false,
        autostart_enabled,
        pipe: None,
        settings_exchange: None,
        requests,
        events: sender.clone(),
    }));
    app.borrow_mut().start_modules();
    app.borrow_mut().sync_pipe()?;
    if let Some(path) = options.pin_image {
        app.borrow_mut()
            .command("vision.pin_create", json!({"image_path":path}))?;
    }
    let mut bus = ActionBus::default();
    for name in [
        "notes.new",
        "notes.restore",
        "collage.open",
        "app.status",
        "app.config_get",
        "app.config_set",
        "audio.list_devices",
        "audio.mixer",
        "audio.foreground_volume_up",
        "audio.foreground_volume_down",
        "audio.foreground_mute",
        "audio.switch_playback",
        "audio.switch_recording",
        "audio.route_process",
        "audio.toggle_mic_mute",
        "audio.quick_menu_playback",
        "audio.quick_menu_recording",
        "audio.apply_profile",
        "audio.toggle_knob_remap",
        "monitor.snapshot",
        "memory.overview",
        "memory.clean",
        "memory.port_lookup",
        "memory.process_kill",
        "memory.process_reap_preview",
        "memory.process_reap",
        "memory.open_analyzer",
        "memory.open_reaper",
        "memory.open_ports",
        "memory.elevate",
        "memory.toggle_window",
        "app.open_task_manager",
        "utilities.set_topmost",
        "utilities.pick_color",
        "utilities.keep_awake",
        "utilities.display_brightness",
        "utilities.brightness_up",
        "utilities.brightness_down",
        "utilities.open_status",
        "clipboard.toggle",
        "clipboard.open",
        "clipboard.write",
        "clipboard.paste",
        "clipboard.quick_paste",
        "clipboard.open_settings",
        "file_search.toggle",
        "file_search.query",
        "disk_analyzer.open",
        "disk_analyzer.open_locks",
        "disk_analyzer.top_consumers",
        "disk_analyzer.file_lock_query",
        "disk_analyzer.file_unlock",
        "monitor.traffic_history",
        "monitor.toggle_taskbar",
        "monitor.toggle_floating",
        "app.open_config",
        "app.reload_config",
        "monitor.toggle_more_info",
        "monitor.open_history",
        "monitor.open_settings",
        "monitor.open_skins",
        "app.about",
        "app.export_diag",
        "app.toggle_autostart",
        "app.exit",
    ] {
        let app = app.clone();
        bus.register(name, move |params| app.borrow_mut().command(name, params))?;
    }
    for &name in vision::ACTIONS
        .iter()
        .chain(["quick_ask.open", "quick_ask.capture", "app.clear_traces"].iter())
    {
        let app = app.clone();
        bus.register(name, move |params| app.borrow_mut().command(name, params))?;
    }
    event_loop.run(|event| {
        let result = (|| -> Result<()> {
            let audio_tray_event = matches!(&event, UiEvent::AudioTray(_));
            let memory_tray_event = matches!(&event, UiEvent::MemoryTray(_));
            let mut _menu_foreground = None;
            let action = match event {
                UiEvent::Action(action) => Some((action, Value::Null)),
                UiEvent::VolumeMute => orbment_audio::knob::action(&app.borrow().ctx.config.audio)
                    .map(|action| (action.to_owned(), Value::Null)),
                UiEvent::Hotkey(id) => app.borrow().hotkey_actions.get(&id).cloned(),
                UiEvent::TaskbarCreated => {
                    let app = app.borrow();
                    for tray in std::iter::once(&app.tray)
                        .chain(app.audio_tray.iter())
                        .chain(app.memory_tray.iter())
                    {
                        if let Err(error) = tray.readd() {
                            tracing::warn!("tray registration after TaskbarCreated: {error:#}");
                        }
                    }
                    if let Some(window) = &mut app.monitor.borrow_mut().window {
                        window.reattach()?;
                    }
                    None
                }
                UiEvent::DisplayChanged => {
                    app.borrow_mut().utilities.borrow_mut().display_changed()?;
                    None
                }
                UiEvent::Activate => Some(("app.open_config".into(), Value::Null)),
                UiEvent::PinImage(path) => {
                    Some(("vision.pin_create".into(), json!({"image_path":path})))
                }
                UiEvent::Tray(message)
                | UiEvent::AudioTray(message)
                | UiEvent::MemoryTray(message) => match message {
                    WM_CONTEXTMENU => {
                        let selection = {
                            let app = app.borrow();
                            _menu_foreground = app
                                .audio
                                .borrow()
                                .service()
                                .ok()
                                .map(|service| service.capture_menu_foreground());
                            let menu = app.tray_menu();
                            app.tray
                                .show_menu(&menu.items)?
                                .and_then(|action| menu.resolve(action))
                        };
                        match selection {
                            Some(TrayMenuAction::Command(action)) => Some((action, Value::Null)),
                            Some(TrayMenuAction::RestoreHiddenPin(id)) => {
                                app.borrow_mut().restore_hidden_pin(&id)?;
                                None
                            }
                            Some(TrayMenuAction::RestoreAllHiddenPins) => {
                                app.borrow_mut().restore_all_hidden_pins()?;
                                None
                            }
                            Some(TrayMenuAction::ShowHiddenPinsPage(mut page)) => {
                                loop {
                                    let page_selection = {
                                        let app = app.borrow();
                                        let hidden_pins = if app.ctx.config.vision.enabled {
                                            app.vision.borrow().hidden_pins()
                                        } else {
                                            Vec::new()
                                        };
                                        let Some(menu) =
                                            build_hidden_pins_page_menu(&hidden_pins, page)
                                        else {
                                            break;
                                        };
                                        app.tray
                                            .show_menu(&menu.items)?
                                            .and_then(|action| menu.resolve(action))
                                    };
                                    match page_selection {
                                        Some(TrayMenuAction::RestoreHiddenPin(id)) => {
                                            app.borrow_mut().restore_hidden_pin(&id)?;
                                            break;
                                        }
                                        Some(TrayMenuAction::RestoreAllHiddenPins) => {
                                            app.borrow_mut().restore_all_hidden_pins()?;
                                            break;
                                        }
                                        Some(TrayMenuAction::ShowHiddenPinsPage(next)) => {
                                            page = next;
                                        }
                                        Some(TrayMenuAction::Command(_)) | None => break,
                                    }
                                }
                                None
                            }
                            None => None,
                        }
                    }
                    WM_MBUTTONUP if memory_tray_event => {
                        use orbment_core::config::MemoryTrayAction;
                        let action =
                            match app.borrow().ctx.config.memory.tray_icon.middle_click_action {
                                MemoryTrayAction::CleanMemory => "memory.clean",
                                MemoryTrayAction::ToggleWindow => "memory.toggle_window",
                                MemoryTrayAction::OpenTaskMgr => "app.open_task_manager",
                            };
                        Some((action.into(), Value::Null))
                    }
                    // Version 4 sends both button-up and NIN_SELECT for a mouse click.
                    NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONDBLCLK => {
                        let app = app.borrow();
                        Some((
                            tray_left_action(
                                message,
                                audio_tray_event,
                                memory_tray_event,
                                &app.ctx.config.audio,
                            )
                            .into(),
                            Value::Null,
                        ))
                    }
                    // "none" is the settings option that disables the middle-click action.
                    WM_MBUTTONUP => {
                        Some(app.borrow().ctx.config.app.tray_middle_click_action.clone())
                            .filter(|action| action != "none")
                            .map(|action| (action, Value::Null))
                    }
                    _ => None,
                },
                UiEvent::Wake => {
                    while let Ok(event) = receiver.try_recv() {
                        let result = app.borrow_mut().event(event);
                        match result {
                            Ok(Some((action, params))) => {
                                if let Err(error) = bus.call(&action, params) {
                                    app.borrow().report(&error);
                                }
                            }
                            Ok(None) => {}
                            Err(error) => app.borrow().report(&error),
                        }
                    }
                    // Gate on the owning UI thread; blocking analyzer work replies from a worker.
                    while let Ok(pending) = pending_requests.try_recv() {
                        if pending.is_cancelled() {
                            continue;
                        }
                        if pending.request.action.starts_with("codex.") {
                            let result = app.borrow_mut().codex_settings(&pending.request);
                            pending.reply(result);
                            continue;
                        }
                        if let Err(error) = app.borrow().external_allowed(&pending.request.action) {
                            pending.reply(Err(error));
                            continue;
                        }
                        if orbment_mcp::is_history_action(&pending.request.action) {
                            app.borrow().clipboard.borrow().request_history(pending);
                        } else {
                            app.borrow_mut().dispatch_request(pending);
                        }
                    }
                    app.borrow_mut().settings_events();
                    let maintenance = app.borrow_mut().maintenance();
                    if let Err(error) = maintenance {
                        app.borrow().report(&error);
                    }
                    let actions = app.borrow_mut().vision_events();
                    for (action, params) in actions {
                        if let Err(error) = bus.call(&action, params) {
                            app.borrow().report(&error);
                        }
                    }
                    let (quickask, policy) = {
                        let app = app.borrow();
                        (app.quickask.clone(), app.ctx.config.mcp.clone())
                    };
                    if let Err(error) = quickask.borrow_mut().tick(&bus, &policy) {
                        app.borrow().report(&error);
                    }
                    let calls = quickask.borrow_mut().take_tool_calls();
                    for call in calls {
                        let policy = app.borrow().ctx.config.mcp.clone();
                        if let Some(request) = call.into_request(&policy) {
                            app.borrow_mut().dispatch_request(request);
                        }
                    }
                    None
                }
                UiEvent::IdleTimer => {
                    let mut app = app.borrow_mut();
                    let reclaim = {
                        let App { manager, ctx, .. } = &mut *app;
                        manager.reclaim_due(ctx, started.elapsed().as_millis() as u64)
                    };
                    if let Err(error) = reclaim {
                        app.report(&error);
                    }
                    let idle = u64::from(app.ctx.config.app.idle_destroy_seconds);
                    app.search_popup.tick(idle);
                    app.notes.save_due()?;
                    app.checkpoint_database(IDLE_CHECKPOINT_INTERVAL)?;
                    None
                }
            };
            if let Some((action, params)) = action
                && action != "none"
            {
                bus.call(&action, params)?;
            }
            Ok(())
        })();
        {
            let app = app.borrow_mut();
            let now_ms = started.elapsed().as_millis() as u64;
            app.vision.borrow_mut().sync_idle(now_ms);
            let deadline = app
                .manager
                .idle_deadline_ms(&app.ctx)
                .into_iter()
                .chain(app.notes.deadline())
                .chain(
                    app.search_popup
                        .idle_deadline_ms(u64::from(app.ctx.config.app.idle_destroy_seconds)),
                )
                .min();
            event_loop.schedule_idle(deadline, now_ms);
        }
        if let Err(error) = result {
            app.borrow().report(&error);
        }
    })?;
    let mut app = app.borrow_mut();
    app.pipe.take();
    app.mixer.take();
    app.settings.take();
    app.notes.flush()?;
    app.search_popup.hide();
    let audio = app.audio.clone();
    if let Some(gestures) = &mut app.vision_gestures
        && let Err(error) = gestures.uninstall(&mut audio.borrow_mut().hook)
    {
        tracing::error!(%error, "Removing global gestures during shutdown");
    }
    if let Err(error) = app
        .vision
        .borrow_mut()
        .release_recording_hooks(&mut app.audio.borrow_mut().hook)
    {
        tracing::error!(%error, "Removing recording hooks during shutdown");
    }
    let App { manager, ctx, .. } = &mut *app;
    manager.stop_all(ctx)?;
    app.file_tools.shutdown()?;
    if app.updater.installing.is_some() {
        db::checkpoint_truncate(&app.database)?;
        *pending = app.updater.installing.take();
    } else {
        db::checkpoint(&app.database)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbment_core::config::{AudioConfig, VisionConfig};

    #[test]
    fn hotkey_errors_name_the_action_and_chord_without_internal_identifiers() {
        let occupied = anyhow::Error::new(windows::core::Error::from_hresult(
            windows::core::HRESULT::from_win32(
                windows::Win32::Foundation::ERROR_HOTKEY_ALREADY_REGISTERED.0,
            ),
        ))
        .context("RegisterHotKey failed")
        .context("Registering hotkey 500");
        assert_eq!(
            hotkey_failure_message("clipboard.toggle", "Alt+C", &occupied),
            "「剪贴板历史」快捷键 Alt+C 已被其他程序占用"
        );
        assert_eq!(
            hotkey_failure_message("vision.capture", "F1", &occupied),
            "「区域截图」快捷键 F1 已被其他程序占用"
        );
        assert_eq!(
            hotkey_failure_message("audio.switch_playback", "Ctrl+Alt+F11", &occupied),
            "「切换播放设备」快捷键 Ctrl+Alt+F11 已被其他程序占用"
        );
        let invalid = anyhow::anyhow!("Invalid hotkey 20: Ctrl+Unknown");
        let message = hotkey_failure_message("clipboard.toggle", "Ctrl+Unknown", &invalid);
        assert!(message.starts_with("「剪贴板历史」快捷键 Ctrl+Unknown 注册失败"));
        assert!(!message.contains("20"));
        assert!(!message.contains("已被其他程序占用"));
    }

    #[test]
    fn main_tray_always_opens_settings_and_memory_tray_opens_analyzer() {
        let mut audio = AudioConfig::default();
        for enabled in [false, true] {
            audio.enabled = enabled;
            for separate_icon in [false, true] {
                audio.tray_icon.enabled = separate_icon;
                for message in [NIN_SELECT, NIN_KEYSELECT, WM_LBUTTONDBLCLK] {
                    assert_eq!(
                        tray_left_action(message, false, false, &audio),
                        "app.open_config"
                    );
                    assert_eq!(
                        tray_left_action(message, false, true, &audio),
                        "memory.open_analyzer"
                    );
                }
            }
        }
    }

    #[test]
    fn only_audio_icon_double_click_can_switch_devices() {
        let mut audio = AudioConfig {
            enabled: true,
            icon_double_click: "SwitchDevice".into(),
            ..Default::default()
        };
        for message in [NIN_SELECT, NIN_KEYSELECT] {
            assert_eq!(
                tray_left_action(message, true, false, &audio),
                "app.open_config"
            );
        }
        assert_eq!(
            tray_left_action(WM_LBUTTONDBLCLK, true, false, &audio),
            "audio.switch_playback"
        );
        audio.enabled = false;
        assert_eq!(
            tray_left_action(WM_LBUTTONDBLCLK, true, false, &audio),
            "app.open_config"
        );
        audio.enabled = true;
        audio.icon_double_click = "OpenConfig".into();
        assert_eq!(
            tray_left_action(WM_LBUTTONDBLCLK, true, false, &audio),
            "app.open_config"
        );
    }

    #[test]
    fn default_capture_shortcuts_resolve_to_registered_actions() {
        let config = VisionConfig::default();
        assert_eq!(vision::hotkey_action("capture"), Some("vision.capture"));
        assert_eq!(vision::hotkey_action("pin"), Some("vision.pin_last"));
        for action in config.hotkeys.keys() {
            let resolved = vision::hotkey_action(action).expect("default hotkey must resolve");
            assert!(vision::ACTIONS.contains(&resolved));
        }
    }

    #[test]
    fn checkpoint_coalesces_short_intervals_and_preserves_failures() {
        let base = Instant::now();
        let mut last = base;
        let mut runs = 0;

        // Within short cooldown after a previous checkpoint, IdleTimer skips.
        assert!(
            !checkpoint_if_due(
                &mut last,
                base + Duration::from_secs(5),
                IDLE_CHECKPOINT_INTERVAL,
                || {
                    runs += 1;
                    Ok(())
                },
            )
            .unwrap()
        );
        assert_eq!(runs, 0);

        // Failed checkpoint surfaces error and does not advance last_checkpoint.
        let err = checkpoint_if_due(
            &mut last,
            base + Duration::from_secs(20),
            IDLE_CHECKPOINT_INTERVAL,
            || {
                runs += 1;
                bail!("busy")
            },
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "busy");
        assert_eq!(runs, 1);
        assert_eq!(last, base);

        // Successful IdleTimer checkpoint updates last_checkpoint, suppressing near-term maintenance.
        assert!(
            checkpoint_if_due(
                &mut last,
                base + Duration::from_secs(25),
                IDLE_CHECKPOINT_INTERVAL,
                || {
                    runs += 1;
                    Ok(())
                },
            )
            .unwrap()
        );
        assert_eq!(runs, 2);
        assert_eq!(last, base + Duration::from_secs(25));

        assert!(
            !checkpoint_if_due(
                &mut last,
                base + Duration::from_secs(60),
                CHECKPOINT_INTERVAL,
                || {
                    runs += 1;
                    Ok(())
                },
            )
            .unwrap()
        );
        assert_eq!(runs, 2);
    }

    fn test_pin(
        id: &str,
        kind: &str,
        title: &str,
        width: f64,
        height: f64,
        visible: bool,
    ) -> orbment_vision::PinInfo {
        orbment_vision::PinInfo {
            id: id.into(),
            kind: kind.into(),
            group: "secret-group".into(),
            title: title.into(),
            bounds: orbment_vision::Rect {
                x: 0.0,
                y: 0.0,
                width,
                height,
            },
            scale_pct: 100.0,
            opacity_pct: 100.0,
            topmost: true,
            locked: false,
            penetrate: false,
            thumbnail: false,
            visible,
        }
    }

    fn assert_no_adjacent_separators(items: &[MenuItem]) {
        assert!(!items.is_empty());
        assert!(!items.first().unwrap().action.is_empty());
        assert!(!items.last().unwrap().action.is_empty());
        for pair in items.windows(2) {
            assert!(
                !(pair[0].action.is_empty() && pair[1].action.is_empty()),
                "adjacent separators in tray menu"
            );
        }
    }

    #[test]
    fn tray_menu_omits_hidden_pins_when_none_hidden_or_vision_disabled() {
        let visible_only = vec![test_pin("p1", "image", "visible", 400.0, 300.0, true)];
        let hidden = vec![test_pin(
            "p2",
            "text",
            "secret clipboard",
            480.0,
            180.0,
            false,
        )];

        let flags_enabled = TrayMenuFlags {
            vision: true,
            ..Default::default()
        };
        let menu = build_tray_menu(flags_enabled, &visible_only);
        assert_no_adjacent_separators(&menu.items);
        assert!(menu.hidden_pin_ids.is_empty());
        assert!(
            menu.items
                .iter()
                .any(|item| item.action == "vision.capture")
        );
        assert!(
            menu.items
                .iter()
                .any(|item| item.action == "vision.open_history")
        );
        assert!(
            !menu
                .items
                .iter()
                .any(|item| item.label.contains("已隐藏贴图"))
        );

        let flags_disabled = TrayMenuFlags {
            vision: false,
            ..Default::default()
        };
        let menu = build_tray_menu(flags_disabled, &hidden);
        assert_no_adjacent_separators(&menu.items);
        assert!(menu.hidden_pin_ids.is_empty());
        assert!(
            !menu
                .items
                .iter()
                .any(|item| item.label.contains("已隐藏贴图"))
        );
    }

    #[test]
    fn tray_menu_single_and_multiple_hidden_pins_use_safe_labels_and_stable_order() {
        let flags = TrayMenuFlags {
            clipboard: true,
            vision: true,
            audio: true,
            ..Default::default()
        };

        let single = vec![
            test_pin("pin-v", "image", "visible-pin", 200.0, 100.0, true),
            test_pin(
                "pin-secret-guid",
                "text",
                "机密密码 sk-live-12345",
                480.4,
                179.6,
                false,
            ),
        ];
        let single_menu = build_tray_menu(flags, &single);
        assert_no_adjacent_separators(&single_menu.items);
        assert!(
            single_menu
                .items
                .iter()
                .any(|item| item.action == "vision.open_history")
        );
        let hidden_item = single_menu
            .items
            .iter()
            .find(|item| item.label.contains("已隐藏贴图"))
            .expect("single hidden pin entry");
        assert_eq!(hidden_item.label, "已隐藏贴图：#1 文本 480×180");
        assert!(!hidden_item.label.contains("机密密码"));
        assert!(!hidden_item.label.contains("sk-live"));
        assert!(!hidden_item.label.contains("secret-group"));
        assert!(!hidden_item.label.contains("pin-secret-guid"));
        assert!(!hidden_item.action.contains("pin-secret-guid"));
        assert!(!hidden_item.action.contains("机密密码"));
        assert!(!vision::ACTIONS.contains(&hidden_item.action.as_str()));
        assert!(
            !single_menu
                .items
                .iter()
                .any(|item| item.action == TRAY_HIDDEN_PIN_ALL_ACTION)
        );
        assert_eq!(
            single_menu.resolve(hidden_item.action.clone()),
            Some(TrayMenuAction::RestoreHiddenPin("pin-secret-guid".into()))
        );

        let multiple = vec![
            test_pin("pin-c", "color", "#FF00AA", 480.0, 240.0, false),
            test_pin("pin-a", "image", "img", 1280.0, 720.0, false),
            test_pin("pin-b", "window_roi", "win", f64::NAN, 0.0, false),
        ];
        let multi_menu = build_tray_menu(flags, &multiple);
        assert_no_adjacent_separators(&multi_menu.items);
        assert_eq!(
            multi_menu.resolve(TRAY_HIDDEN_PIN_ALL_ACTION.into()),
            Some(TrayMenuAction::RestoreAllHiddenPins)
        );
        let labels: Vec<&str> = multi_menu
            .items
            .iter()
            .filter(|item| item.action.starts_with(TRAY_HIDDEN_PIN_ITEM_PREFIX))
            .map(|item| item.label.as_str())
            .collect();
        assert_eq!(
            labels,
            vec![
                "恢复 #1 图片 1280×720",
                "恢复 #2 窗口",
                "恢复 #3 色卡 480×240"
            ]
        );
        assert_eq!(
            multi_menu.resolve(format!("{TRAY_HIDDEN_PIN_ITEM_PREFIX}0")),
            Some(TrayMenuAction::RestoreHiddenPin("pin-a".into()))
        );
        assert_eq!(
            multi_menu.resolve(format!("{TRAY_HIDDEN_PIN_ITEM_PREFIX}1")),
            Some(TrayMenuAction::RestoreHiddenPin("pin-b".into()))
        );
        assert_eq!(
            multi_menu.resolve(format!("{TRAY_HIDDEN_PIN_ITEM_PREFIX}2")),
            Some(TrayMenuAction::RestoreHiddenPin("pin-c".into()))
        );
        assert_eq!(
            multi_menu.resolve(format!("{TRAY_HIDDEN_PIN_ITEM_PREFIX}99")),
            None
        );
        assert_eq!(multi_menu.resolve("__tray_internal.unknown".into()), None);
        assert_eq!(
            multi_menu.resolve("vision.open_history".into()),
            Some(TrayMenuAction::Command("vision.open_history".into()))
        );
    }

    #[test]
    fn tray_menu_overflow_pagination_keeps_every_hidden_pin_reachable() {
        let pins: Vec<_> = (0..25)
            .map(|index| {
                test_pin(
                    &format!("pin-{index:02}"),
                    "image",
                    &format!("private-note-{index}"),
                    320.0 + index as f64,
                    240.0,
                    false,
                )
            })
            .collect();
        let main_menu = build_tray_menu(
            TrayMenuFlags {
                vision: true,
                ..Default::default()
            },
            &pins,
        );
        assert_no_adjacent_separators(&main_menu.items);

        let mut reachable = Vec::new();
        for item in &main_menu.items {
            assert!(!item.label.contains("private-note"));
            assert!(!item.action.contains("private-note"));
            if let Some(TrayMenuAction::RestoreHiddenPin(id)) =
                main_menu.resolve(item.action.clone())
            {
                reachable.push(id);
            }
        }
        assert_eq!(reachable.len(), TRAY_HIDDEN_PIN_INLINE_LIMIT);
        assert!(
            main_menu
                .items
                .iter()
                .any(|item| item.label == "更多已隐藏贴图（其余 17 张）…")
        );
        assert_eq!(
            main_menu.resolve(format!("{TRAY_HIDDEN_PIN_PAGE_PREFIX}0")),
            Some(TrayMenuAction::ShowHiddenPinsPage(0))
        );

        let mut page = 0;
        loop {
            let page_menu =
                build_hidden_pins_page_menu(&pins, page).expect("overflow page must exist");
            assert_no_adjacent_separators(&page_menu.items);
            assert!(
                page_menu
                    .items
                    .iter()
                    .any(|item| item.action == TRAY_HIDDEN_PIN_ALL_ACTION)
            );
            let mut next_page = None;
            for item in &page_menu.items {
                assert!(!item.label.contains("private-note"));
                match page_menu.resolve(item.action.clone()) {
                    Some(TrayMenuAction::RestoreHiddenPin(id)) => reachable.push(id),
                    Some(TrayMenuAction::ShowHiddenPinsPage(next)) if next > page => {
                        next_page = Some(next);
                    }
                    _ => {}
                }
            }
            if let Some(next) = next_page {
                page = next;
            } else {
                break;
            }
        }

        let expected: Vec<String> = (0..25).map(|index| format!("pin-{index:02}")).collect();
        assert_eq!(reachable, expected);
        assert!(build_hidden_pins_page_menu(&[], 0).is_none());
        let clamped = build_hidden_pins_page_menu(&pins, 99).expect("clamped page");
        assert_no_adjacent_separators(&clamped.items);
    }

    #[test]
    fn tray_menu_always_exposes_collage_without_adjacent_separators() {
        for flags in [
            TrayMenuFlags::default(),
            TrayMenuFlags {
                clipboard: true,
                vision: true,
                audio: true,
                ..Default::default()
            },
        ] {
            let menu = build_tray_menu(flags, &[]);
            assert_no_adjacent_separators(&menu.items);
            assert!(menu.items.iter().any(|item| item.action == "collage.open"));
            assert_eq!(
                menu.resolve("collage.open".into()),
                Some(TrayMenuAction::Command("collage.open".into()))
            );
        }
    }

    #[test]
    fn tray_menu_shows_audio_mixer_near_switch_playback_only_when_audio_enabled() {
        let enabled = build_tray_menu(
            TrayMenuFlags {
                audio: true,
                memory: true,
                ..Default::default()
            },
            &[],
        );
        assert_no_adjacent_separators(&enabled.items);
        let switch_idx = enabled
            .items
            .iter()
            .position(|item| item.action == "audio.switch_playback")
            .expect("switch playback item");
        let mixer_idx = enabled
            .items
            .iter()
            .position(|item| item.action == "audio.mixer")
            .expect("audio mixer item");
        assert_eq!(mixer_idx, switch_idx + 1);
        assert_eq!(enabled.items[mixer_idx].label, tr("menu.audio_mixer"));
        assert_eq!(
            enabled.resolve("audio.mixer".into()),
            Some(TrayMenuAction::Command("audio.mixer".into()))
        );

        let disabled = build_tray_menu(
            TrayMenuFlags {
                audio: false,
                memory: true,
                ..Default::default()
            },
            &[],
        );
        assert_no_adjacent_separators(&disabled.items);
        assert!(
            !disabled
                .items
                .iter()
                .any(|item| item.action == "audio.mixer")
        );
    }

    #[test]
    fn audio_mixer_default_conflict_messages_and_persistence_avoid_retrying() -> Result<()> {
        let occupied = anyhow::Error::new(windows::core::Error::from_hresult(
            windows::core::HRESULT::from_win32(
                windows::Win32::Foundation::ERROR_HOTKEY_ALREADY_REGISTERED.0,
            ),
        ))
        .context("RegisterHotKey failed")
        .context("Registering hotkey 4");
        assert_eq!(
            default_hotkey_cleared_message("audio.mixer", "Ctrl+Alt+M", &occupied),
            "「应用混音」默认快捷键 Ctrl+Alt+M 已被其他程序占用，已自动留空，可在设置中重新指定"
        );
        let duplicate = anyhow::anyhow!("Duplicate hotkey chord: Ctrl+Alt+Up");
        assert_eq!(
            default_hotkey_cleared_message("audio.foreground_volume_up", "Ctrl+Alt+Up", &duplicate),
            "「前台应用音量增大」默认快捷键 Ctrl+Alt+Up 与已有快捷键冲突，已自动留空，可在设置中重新指定"
        );
        assert_eq!(
            hotkey_failure_message("audio.foreground_mute", "Ctrl+Alt+K", &occupied),
            "「前台应用静音切换」快捷键 Ctrl+Alt+K 已被其他程序占用"
        );

        assert!(audio_mixer_default_spec(4, "Alt+Ctrl+M").is_some());
        assert!(audio_mixer_default_spec(4, "Ctrl+Alt+K").is_none());
        assert!(audio_mixer_default_spec(1, "Ctrl+Alt+F11").is_none());

        let dir = std::env::temp_dir().join(format!(
            "orbment-audio-mixer-hotkey-clear-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("config.toml"),
            "# keep comment\n[audio]\nplayback_hotkey = 'Ctrl+Alt+F11'\n",
        )?;
        let mut store = ConfigStore::load(&dir)?;
        let mut audio = store.config.audio.clone();
        clear_conflicted_audio_hotkeys(
            &mut store,
            &mut audio,
            &["audio.mixer_hotkey", "audio.foreground_mute_hotkey"],
        )?;
        assert!(audio.mixer_hotkey.is_empty());
        assert!(audio.foreground_mute_hotkey.is_empty());
        assert_eq!(
            audio.foreground_volume_up_hotkey,
            AudioConfig::DEFAULT_FOREGROUND_VOLUME_UP_HOTKEY
        );
        let reloaded = ConfigStore::load(&dir)?;
        assert!(reloaded.config.audio.mixer_hotkey.is_empty());
        assert!(reloaded.config.audio.foreground_mute_hotkey.is_empty());
        assert_eq!(reloaded.config.audio.playback_hotkey, "Ctrl+Alt+F11");
        assert!(std::fs::read_to_string(reloaded.path())?.contains("# keep comment"));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
