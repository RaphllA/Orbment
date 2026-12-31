//! Local, non-modal single-instance image collage workspace.

mod model;
mod project;
mod ui;

use crate::vision::{ClipboardPin, read_clipboard_pin};
use anyhow::{Context, Result, bail};
use orbment_ui::{D2dContext, PopupPanel, SettingsEvent, TransientPanelWindow};
use orbment_vision::CapturedImage;
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    time::Instant,
};
use ui::{AfterSave, CollageState, Intent, PendingConfirm};
use windows::{
    Win32::{
        Foundation::{ERROR_CANCELLED, HWND, LPARAM, POINT, RECT, WPARAM},
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize,
            },
            DataExchange::{
                CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
            },
            SystemInformation::GetLocalTime,
        },
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::ReleaseCapture,
            Shell::{
                Common::COMDLG_FILTERSPEC, DragQueryFileW, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST,
                FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, FOS_STRICTFILETYPES,
                FileOpenDialog, FileSaveDialog, HDROP, IFileOpenDialog, IFileSaveDialog,
                SIGDN_FILESYSPATH,
            },
            WindowsAndMessaging::*,
        },
    },
    core::{HRESULT, PCWSTR, w},
};

const PROJECT_EXT: &str = "orbcollage";
const DEFAULT_WIDTH_DIP: i32 = 1120;
const DEFAULT_HEIGHT_DIP: i32 = 740;
const MIN_WIDTH_DIP: i32 = 720;
const MIN_HEIGHT_DIP: i32 = 480;

struct Panel {
    state: Rc<RefCell<CollageState>>,
    wake: HWND,
}

impl PopupPanel for Panel {
    fn title(&self) -> String {
        "Orbment 拼图".into()
    }

    fn intercept_paste(&mut self) -> bool {
        if let Ok(mut state) = self.state.try_borrow_mut() {
            state.intent = Some(Intent::Paste);
            orbment_ui::wake(self.wake);
        }
        true
    }

    fn ui(&mut self, ctx: &egui::Context) {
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

pub(super) struct Collage {
    wake: HWND,
    state: Rc<RefCell<CollageState>>,
    win: TransientPanelWindow,
    is_open: bool,
    bounds: Option<[i32; 4]>,
    restore_bounds: Option<[i32; 4]>,
}

impl Collage {
    pub fn new(graphics: Rc<D2dContext>, wake: HWND, start: Instant) -> Self {
        let state = Rc::new(RefCell::new(CollageState::default()));
        let panel = Panel {
            state: state.clone(),
            wake,
        };
        let win = TransientPanelWindow::new(graphics, wake, Box::new(panel), start);
        win.set_dismiss_on_blur(false);
        Self {
            wake,
            state,
            win,
            is_open: false,
            bounds: None,
            restore_bounds: None,
        }
    }

    pub fn open(&mut self) -> Result<()> {
        self.show_window(true)
    }

    /// Opens the collage window (if closed) and appends sanitized images.
    pub fn add(&mut self, images: Vec<CapturedImage>) -> Result<()> {
        self.show_window(true)?;
        if !images.is_empty() {
            let incoming: Vec<_> = images.into_iter().map(|img| (img, None)).collect();
            let added = self.state.borrow_mut().append_images(incoming);
            if added > 0 {
                self.state
                    .borrow_mut()
                    .say(format!("已加入 {added} 张图片"));
            }
            self.win.request_repaint();
        }
        Ok(())
    }

    pub fn rebuild(&mut self, graphics: Rc<D2dContext>) -> Result<()> {
        self.win.rebuild_graphics(graphics)
    }

    pub fn unsaved(&self) -> bool {
        self.is_open && self.state.borrow().is_dirty()
    }
    pub fn service(&mut self) -> Result<bool> {
        let mut device_lost = false;
        let mut dropped_paths = Vec::new();
        for event in self.win.take_events() {
            match event {
                SettingsEvent::DeviceLost => device_lost = true,
                SettingsEvent::Error(err) => bail!("{err}"),
                SettingsEvent::FilesDropped(paths) => dropped_paths.extend(paths),
                SettingsEvent::Closed => {}
                _ => {}
            }
        }

        if !self.is_open {
            return Ok(device_lost);
        }

        // Handle OS-initiated close (e.g. Alt+F4 -> WM_CLOSE -> hide_popup).
        if !self.win.is_visible() {
            let dirty = self.state.borrow().is_dirty();
            if dirty {
                self.show_window(true)?;
                self.state.borrow_mut().confirm = Some(PendingConfirm::Close);
                self.win.request_repaint();
            } else {
                self.close_and_release();
            }
            return Ok(device_lost);
        }

        if !dropped_paths.is_empty() {
            self.handle_dropped_paths(dropped_paths)?;
        }

        let intent = self.state.borrow_mut().intent.take();
        if let Some(intent) = intent {
            self.handle_intent(intent)?;
        }

        Ok(device_lost)
    }

    fn show_window(&mut self, activate: bool) -> Result<()> {
        if !self.win.is_visible() {
            self.win.prepare_panel()?;
        }
        self.place()?;
        self.is_open = true;
        if activate {
            unsafe {
                let _ = SetForegroundWindow(self.win.hwnd());
            }
        }
        Ok(())
    }

    fn place(&mut self) -> Result<()> {
        let hwnd = self.win.hwnd();
        unsafe {
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let px = |n: i32| n * dpi / 96;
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

            let [x, y, width, height] = if self.state.borrow().maximized {
                [work.left, work.top, work_w, work_h]
            } else if let Some([bx, by, bw, bh]) = self.bounds {
                let w = bw.max(px(MIN_WIDTH_DIP)).min(work_w);
                let h = bh.max(px(MIN_HEIGHT_DIP)).min(work_h);
                let x = bx.clamp(work.left, work.right - w);
                let y = by.clamp(work.top, work.bottom - h);
                [x, y, w, h]
            } else {
                let w = px(DEFAULT_WIDTH_DIP)
                    .min((work_w as f32 * 0.92) as i32)
                    .max(px(MIN_WIDTH_DIP).min(work_w));
                let h = px(DEFAULT_HEIGHT_DIP)
                    .min((work_h as f32 * 0.90) as i32)
                    .max(px(MIN_HEIGHT_DIP).min(work_h));
                let x = work.left + (work_w - w) / 2;
                let y = work.top + (work_h - h) / 2;
                [x, y, w, h]
            };

            self.bounds = Some([x, y, width, height]);
            SetWindowPos(
                hwnd,
                Some(HWND_NOTOPMOST),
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
        if self.state.borrow().maximized {
            if resize {
                return Ok(());
            }
            self.state.borrow_mut().maximized = false;
            if let Some(prev) = self.restore_bounds.take() {
                self.bounds = Some(prev);
                self.place()?;
            }
        }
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

    fn toggle_maximize(&mut self) -> Result<()> {
        let next = !self.state.borrow().maximized;
        if next {
            self.restore_bounds = self.bounds;
        } else if let Some(prev) = self.restore_bounds.take() {
            self.bounds = Some(prev);
        }
        self.state.borrow_mut().maximized = next;
        self.place()
    }

    fn close_and_release(&mut self) {
        self.is_open = false;
        self.win.unload();
        self.state.borrow_mut().reset_and_release();
    }

    fn handle_intent(&mut self, intent: Intent) -> Result<()> {
        match intent {
            Intent::DragWindow => self.move_or_resize(false)?,
            Intent::ResizeWindow => self.move_or_resize(true)?,
            Intent::ToggleMaximize => self.toggle_maximize()?,
            Intent::RequestClose => {
                if self.state.borrow().is_dirty() {
                    self.state.borrow_mut().confirm = Some(PendingConfirm::Close);
                    self.win.request_repaint();
                } else {
                    self.close_and_release();
                }
            }
            Intent::ConfirmCloseDiscard => {
                self.close_and_release();
            }
            Intent::PickImages => {
                let owner = self.win.hwnd();
                let paths = pick_image_files_dialog(owner)?;
                if !paths.is_empty() {
                    self.load_image_paths(&paths);
                }
            }
            Intent::Paste => {
                self.paste_from_clipboard()?;
            }
            Intent::OpenProject(path_opt) => {
                let owner = self.win.hwnd();
                let path = match path_opt {
                    Some(path) => Some(path),
                    None => open_project_dialog(owner)?,
                };
                if let Some(path) = path {
                    match project::load_project_file(&path) {
                        Ok(loaded) => {
                            let count = loaded.doc.items.len();
                            let mut state = self.state.borrow_mut();
                            state.load_project(loaded.doc, loaded.assets, path);
                            state.say(format!("已打开工程（{count} 张图片）"));
                        }
                        Err(err) => {
                            self.state.borrow_mut().say(format!("打开失败：{err}"));
                        }
                    }
                    self.win.request_repaint();
                }
            }
            Intent::SaveProject { save_as, then } => {
                let saved = self.save_project(save_as)?;
                if saved {
                    match then {
                        AfterSave::None => {}
                        AfterSave::Close => {
                            self.close_and_release();
                            return Ok(());
                        }
                        AfterSave::OpenProject(path) => {
                            self.handle_intent(Intent::OpenProject(path))?;
                        }
                    }
                }
            }
            Intent::CopyComposite => {
                let rendered = {
                    let state = self.state.borrow();
                    project::render_composite(&state.doc, &state.assets)
                };
                match rendered {
                    Ok(image) => {
                        crate::clipboard::copy_image(self.win.hwnd(), &image)?;
                        self.state.borrow_mut().say("成图已复制到剪贴板");
                    }
                    Err(err) => {
                        self.state.borrow_mut().say(format!("{err}"));
                    }
                }
                self.win.request_repaint();
            }
            Intent::ExportPng => {
                let rendered = {
                    let state = self.state.borrow();
                    project::render_composite(&state.doc, &state.assets)
                };
                match rendered {
                    Ok(image) => {
                        let owner = self.win.hwnd();
                        if orbment_vision::save_image_dialog(owner, &image)?.is_some() {
                            self.state.borrow_mut().say("已导出 PNG");
                        }
                    }
                    Err(err) => {
                        self.state.borrow_mut().say(format!("{err}"));
                    }
                }
                self.win.request_repaint();
            }
        }
        Ok(())
    }

    fn save_project(&mut self, save_as: bool) -> Result<bool> {
        let existing = if save_as {
            None
        } else {
            self.state.borrow().project_path.clone()
        };
        let target = match existing {
            Some(path) => Some(path),
            None => save_project_dialog(self.win.hwnd())?,
        };
        let Some(path) = target else {
            return Ok(false);
        };
        let result = {
            let state = self.state.borrow();
            project::save_project_file(&path, &state.doc, &state.assets)
        };
        match result {
            Ok(()) => {
                let mut state = self.state.borrow_mut();
                state.mark_saved(path);
                state.say("工程已保存");
                self.win.request_repaint();
                Ok(true)
            }
            Err(err) => {
                self.state.borrow_mut().say(format!("保存失败：{err}"));
                self.win.request_repaint();
                Ok(false)
            }
        }
    }

    fn handle_dropped_paths(&mut self, paths: Vec<PathBuf>) -> Result<()> {
        if paths.len() == 1 && is_project_path(&paths[0]) {
            let path = paths.into_iter().next().unwrap();
            let mut wake = false;
            self.state
                .borrow_mut()
                .request_open_project(Some(path), &mut wake);
            if wake {
                orbment_ui::wake(self.wake);
            }
            self.win.request_repaint();
            return Ok(());
        }
        self.load_image_paths(&paths);
        Ok(())
    }

    fn load_image_paths(&mut self, paths: &[PathBuf]) {
        let mut loaded = Vec::new();
        let mut skipped = 0usize;
        for path in paths {
            if !path.is_file() || !is_supported_image_path(path) {
                skipped += 1;
                continue;
            }
            match project::load_image_file(path) {
                Ok(img) => loaded.push((img, sanitize_item_name(path))),
                Err(_) => skipped += 1,
            }
        }
        let added = self.state.borrow_mut().append_images(loaded);
        if added > 0 && skipped == 0 {
            self.state
                .borrow_mut()
                .say(format!("已添加 {added} 张图片"));
        } else if added > 0 {
            self.state
                .borrow_mut()
                .say(format!("已添加 {added} 张图片，跳过 {skipped} 个无效文件"));
        } else if skipped > 0 {
            self.state
                .borrow_mut()
                .say("请添加 PNG、JPG、WebP、GIF 或 BMP 图片");
        }
        self.win.request_repaint();
    }

    fn paste_from_clipboard(&mut self) -> Result<()> {
        let hwnd = self.win.hwnd();
        if let Ok(Some(ClipboardPin::Image(image))) = read_clipboard_pin(hwnd) {
            let added = self
                .state
                .borrow_mut()
                .append_images(vec![(image, Some("剪贴板图片".into()))]);
            if added > 0 {
                self.state.borrow_mut().say("已粘贴剪贴板图片");
            }
            self.win.request_repaint();
            return Ok(());
        }
        let files = read_clipboard_image_files(hwnd)?;
        if !files.is_empty() {
            self.load_image_paths(&files);
            return Ok(());
        }
        self.state.borrow_mut().say("剪贴板里没有可粘贴的图片");
        self.win.request_repaint();
        Ok(())
    }
}

fn is_project_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case(PROJECT_EXT))
}

fn is_supported_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp"
            )
        })
}

/// Strips directory paths and control characters so only a short display label enters the project.
fn sanitize_item_name(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_string_lossy();
    let cleaned: String = stem
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '/' | '\\' | ':'))
        .take(32)
        .collect();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn read_clipboard_image_files(hwnd: HWND) -> Result<Vec<PathBuf>> {
    struct Open;
    impl Drop for Open {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }
    unsafe {
        if IsClipboardFormatAvailable(15).is_err() {
            return Ok(Vec::new());
        }
        OpenClipboard(Some(hwnd)).context("剪贴板正被占用，请稍后重试")?;
        let _guard = Open;
        let Ok(handle) = GetClipboardData(15) else {
            return Ok(Vec::new());
        };
        let drop_handle = HDROP(handle.0);
        let count = DragQueryFileW(drop_handle, u32::MAX, None);
        let mut out = Vec::with_capacity(count as usize);
        for index in 0..count {
            let len = DragQueryFileW(drop_handle, index, None);
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; len as usize + 1];
            DragQueryFileW(drop_handle, index, Some(&mut buf));
            let path = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
            if is_supported_image_path(&path) {
                out.push(path);
            }
        }
        Ok(out)
    }
}

struct ComGuard;
impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

fn pick_image_files_dialog(owner: HWND) -> Result<Vec<PathBuf>> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _com = ComGuard;
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(
            dialog.GetOptions()?
                | FOS_FORCEFILESYSTEM
                | FOS_PATHMUSTEXIST
                | FOS_FILEMUSTEXIST
                | FOS_ALLOWMULTISELECT,
        )?;
        dialog.SetFileTypes(&[
            COMDLG_FILTERSPEC {
                pszName: w!("图片文件 (*.png;*.jpg;*.jpeg;*.webp;*.gif;*.bmp)"),
                pszSpec: w!("*.png;*.jpg;*.jpeg;*.webp;*.gif;*.bmp"),
            },
            COMDLG_FILTERSPEC {
                pszName: w!("所有文件"),
                pszSpec: w!("*.*"),
            },
        ])?;
        if let Err(err) = dialog.Show((!owner.is_invalid()).then_some(owner)) {
            if err.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(Vec::new());
            }
            return Err(err.into());
        }
        let items = dialog.GetResults()?;
        let count = items.GetCount()?;
        let mut out = Vec::with_capacity(count as usize);
        for idx in 0..count {
            let name = items.GetItemAt(idx)?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let decoded = name.to_string();
            CoTaskMemFree(Some(name.0.cast()));
            out.push(PathBuf::from(decoded?));
        }
        Ok(out)
    }
}

fn open_project_dialog(owner: HWND) -> Result<Option<PathBuf>> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _com = ComGuard;
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(
            dialog.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_FILEMUSTEXIST,
        )?;
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
            pszName: w!("Orbment 拼图工程 (*.orbcollage)"),
            pszSpec: w!("*.orbcollage"),
        }])?;
        if let Err(err) = dialog.Show((!owner.is_invalid()).then_some(owner)) {
            if err.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(err.into());
        }
        let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let decoded = name.to_string();
        CoTaskMemFree(Some(name.0.cast()));
        Ok(Some(PathBuf::from(decoded?)))
    }
}

fn save_project_dialog(owner: HWND) -> Result<Option<PathBuf>> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _com = ComGuard;
        let dialog: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(
            dialog.GetOptions()?
                | FOS_FORCEFILESYSTEM
                | FOS_OVERWRITEPROMPT
                | FOS_PATHMUSTEXIST
                | FOS_STRICTFILETYPES,
        )?;
        dialog.SetFileTypes(&[COMDLG_FILTERSPEC {
            pszName: w!("Orbment 拼图工程 (*.orbcollage)"),
            pszSpec: w!("*.orbcollage"),
        }])?;
        dialog.SetDefaultExtension(w!("orbcollage"))?;
        let now = GetLocalTime();
        let suggested: Vec<u16> = format!(
            "Orbment_拼图_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}.orbcollage",
            now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond
        )
        .encode_utf16()
        .chain(Some(0))
        .collect();
        dialog.SetFileName(PCWSTR(suggested.as_ptr()))?;
        if let Err(err) = dialog.Show((!owner.is_invalid()).then_some(owner)) {
            if err.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(err.into());
        }
        let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let decoded = name.to_string();
        CoTaskMemFree(Some(name.0.cast()));
        Ok(Some(PathBuf::from(decoded?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_item_name_drops_paths_and_control_chars() {
        assert_eq!(
            sanitize_item_name(Path::new(r"C:\folder\sub\sample_shot.png")).as_deref(),
            Some("sample_shot")
        );
        assert_eq!(
            sanitize_item_name(Path::new("nested/dir/demo\n\tname.webp")).as_deref(),
            Some("demoname")
        );
        assert_eq!(sanitize_item_name(Path::new("")), None);
    }

    #[test]
    fn state_dirty_tracking_and_release_behavior() -> Result<()> {
        let mut state = CollageState::default();
        assert!(!state.is_dirty());

        let img = CapturedImage::from_rgba(4, 4, [255, 120, 40, 255].repeat(16))?;
        assert_eq!(state.append_images(vec![(img, None)]), 1);
        assert!(state.is_dirty());
        assert_eq!(state.assets.len(), 1);

        state.mark_saved(PathBuf::from("synthetic.orbcollage"));
        assert!(!state.is_dirty());

        state.reset_and_release();
        assert!(!state.is_dirty());
        assert!(state.doc.items.is_empty());
        assert!(state.assets.is_empty());
        Ok(())
    }
}
