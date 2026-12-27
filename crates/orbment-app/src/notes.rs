//! Local, editable desktop notes. Nothing here is published through the history API.
use crate::vision::{ClipboardPin, read_clipboard_pin};
use anyhow::{Result, bail, ensure};
use orbment_core::config::atomic_write;
use orbment_ui::{
    D2dContext, PopupPanel, SettingsEvent, TransientPanelWindow,
    notes::{NoteBlock, NoteEditor},
};
use orbment_vision::CapturedImage;
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        System::DataExchange::{IsClipboardFormatAvailable, RegisterClipboardFormatW},
        UI::{
            HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::ReleaseCapture, WindowsAndMessaging::*,
        },
    },
    core::w,
};

#[derive(Default, Serialize, Deserialize)]
struct FileNote {
    blocks: Vec<NoteBlock>,
    hidden: bool,
    folded: bool,
    bounds: Option<[i32; 4]>,
}

fn image_name(s: &str) -> bool {
    s.strip_suffix(".png")
        .is_some_and(|stem| !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()))
}
fn unique_id() -> Result<String> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_nanos()
        .to_string())
}

fn load(dir: &Path) -> Result<FileNote> {
    let doc: FileNote = serde_json::from_slice(&fs::read(dir.join("note.json"))?)?;
    for block in &doc.blocks {
        if let NoteBlock::Image(name) = block {
            ensure!(image_name(name), "便签图片文件名无效");
        }
    }
    Ok(doc)
}
fn write_image(dir: &Path, image: &CapturedImage) -> Result<NoteBlock> {
    let file = format!("{}.png", unique_id()?);
    atomic_write(&dir.join(&file), &image.png_bytes()?)?;
    Ok(NoteBlock::Image(file))
}
fn save(dir: &Path, doc: &FileNote) -> Result<()> {
    atomic_write(&dir.join("note.json"), &serde_json::to_vec(doc)?)?;
    // Only reclaim files from this note, after its new contents are durable.
    for f in fs::read_dir(dir)? {
        let f = f?;
        let name = f.file_name().to_string_lossy().into_owned();
        if image_name(&name)
            && f.file_type()?.is_file()
            && !doc
                .blocks
                .iter()
                .any(|b| matches!(b,NoteBlock::Image(pic) if pic==&name))
        {
            fs::remove_file(f.path())?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Intent {
    Fold,
    Hide,
    Delete,
    Drag,
    Size,
    PasteImage,
}
struct Sheet {
    editor: NoteEditor,
    folded: bool,
    intent: Option<Intent>,
    save_after: Option<Instant>,
    touched: Instant,
}
struct Panel {
    sheet: Rc<RefCell<Sheet>>,
    wake: HWND,
}
impl PopupPanel for Panel {
    fn title(&self) -> String {
        "Orbment 桌面便签".into()
    }
    fn intercept_paste(&mut self) -> bool {
        let image = unsafe {
            IsClipboardFormatAvailable(2).is_ok()
                || IsClipboardFormatAvailable(RegisterClipboardFormatW(w!("PNG"))).is_ok()
        };
        if image {
            self.sheet.borrow_mut().intent = Some(Intent::PasteImage);
            orbment_ui::wake(self.wake);
        }
        image
    }
    fn ui(&mut self, ctx: &egui::Context) {
        let mut state = self.sheet.borrow_mut();
        let folded = state.folded;
        let action = state.editor.ui(ctx, folded);
        let intent = if action.delete {
            Some(Intent::Delete)
        } else if action.hide {
            Some(Intent::Hide)
        } else if action.fold {
            Some(Intent::Fold)
        } else if action.drag {
            Some(Intent::Drag)
        } else if action.resize && !folded {
            Some(Intent::Size)
        } else {
            None
        };
        if action.changed || ctx.input(|i| i.pointer.any_pressed()) {
            state.touched = Instant::now();
        }
        if action.changed {
            state.save_after = Some(Instant::now() + Duration::from_millis(480));
        }
        if intent.is_some() {
            state.intent = intent;
        }
        if intent.is_some() || action.changed {
            orbment_ui::wake(self.wake);
        }
    }
}

struct Note {
    dir: PathBuf,
    sheet: Rc<RefCell<Sheet>>,
    win: TransientPanelWindow,
    hidden: bool,
    bounds: Option<[i32; 4]>,
}
impl Note {
    fn create(dir: PathBuf, doc: FileNote, book: &Notebook) -> Self {
        let sheet = Rc::new(RefCell::new(Sheet {
            editor: NoteEditor::new(doc.blocks, dir.clone()),
            folded: doc.folded,
            intent: None,
            save_after: None,
            touched: Instant::now(),
        }));
        let panel = Panel {
            sheet: sheet.clone(),
            wake: book.wake,
        };
        let win = TransientPanelWindow::new(
            book.graphics.clone(),
            book.wake,
            Box::new(panel),
            book.start,
        );
        win.set_dismiss_on_blur(false);
        Self {
            dir,
            sheet,
            win,
            hidden: doc.hidden,
            bounds: doc.bounds,
        }
    }
    fn place(&mut self) -> Result<()> {
        let hwnd = self.win.hwnd();
        unsafe {
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let px = |n| n * dpi / 96;
            let [x, y, w, h] = self.bounds.unwrap_or_else(|| {
                let point = GetMessagePos();
                [
                    point as i16 as i32 - px(48),
                    (point >> 16) as i16 as i32 - px(20),
                    px(368),
                    px(288),
                ]
            });
            let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
            let mut m = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            GetMonitorInfoW(monitor, &mut m).ok()?;
            let a = m.rcWork;
            let width = w.max(px(236)).min(a.right - a.left);
            let height = h.max(px(120)).min(a.bottom - a.top);
            let x = x.clamp(a.left, a.right - width);
            let y = y.clamp(a.top, a.bottom - height);
            self.bounds = Some([x, y, width, height]);
            let visible_height = if self.sheet.borrow().folded {
                px(42)
            } else {
                height
            };
            SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                width,
                visible_height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )?;
        }
        self.win.request_repaint();
        Ok(())
    }
    fn open(&mut self, activate: bool) -> Result<()> {
        if !self.win.is_visible() {
            self.win.prepare_panel()?;
        }
        self.place()?;
        self.hidden = false;
        if activate {
            unsafe {
                let _ = SetForegroundWindow(self.win.hwnd());
            }
        }
        Ok(())
    }
    fn flush(&self) -> Result<()> {
        let state = self.sheet.borrow();
        save(
            &self.dir,
            &FileNote {
                blocks: state.editor.blocks().to_vec(),
                hidden: self.hidden,
                folded: state.folded,
                bounds: self.bounds,
            },
        )
    }
    fn commit(&self) -> Result<()> {
        let result = self.flush();
        self.sheet.borrow_mut().save_after = result
            .is_err()
            .then(|| Instant::now() + Duration::from_secs(15));
        result
    }
    fn append(&mut self, block: NoteBlock) -> Result<()> {
        {
            let mut s = self.sheet.borrow_mut();
            s.folded = false;
            s.editor.append(block);
            s.touched = Instant::now();
        }
        self.open(true)?;
        self.commit()
    }
    fn move_or_resize(&mut self, resize: bool) -> Result<()> {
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
        let height = if self.sheet.borrow().folded {
            self.bounds.map_or(280, |b| b[3])
        } else {
            rect.bottom - rect.top
        };
        self.bounds = Some([rect.left, rect.top, rect.right - rect.left, height]);
        self.place()
    }
}

pub(super) struct Notebook {
    root: PathBuf,
    graphics: Rc<D2dContext>,
    wake: HWND,
    start: Instant,
    enabled: bool,
    notes: Vec<Note>,
}
impl Notebook {
    pub fn new(data: &Path, graphics: Rc<D2dContext>, wake: HWND, start: Instant) -> Self {
        Self {
            root: data.join("notes"),
            graphics,
            wake,
            start,
            enabled: false,
            notes: Vec::new(),
        }
    }
    pub fn configure(&mut self, enabled: bool) -> Result<()> {
        if self.enabled == enabled {
            return Ok(());
        }
        if !enabled {
            self.flush()?;
            self.notes.clear();
            self.enabled = false;
            return Ok(());
        }
        if self.root.try_exists()? {
            let mut restored = Vec::new();
            for f in fs::read_dir(&self.root)? {
                let f = f?;
                if !f.file_type()?.is_dir()
                    || !f
                        .file_name()
                        .to_string_lossy()
                        .bytes()
                        .all(|b| b.is_ascii_digit())
                    || !f.path().join("note.json").try_exists()?
                {
                    continue;
                }
                let doc = match load(&f.path()) {
                    Ok(doc) => doc,
                    Err(e) => {
                        tracing::warn!(error=%e,"Cannot load desktop note, kept intact");
                        continue;
                    }
                };
                let mut note = Note::create(f.path(), doc, self);
                if !note.hidden {
                    note.open(false)?;
                }
                restored.push(note);
            }
            self.notes = restored;
        }
        self.enabled = true;
        Ok(())
    }
    pub fn has_hidden(&self) -> bool {
        self.notes.iter().any(|n| n.hidden)
    }
    pub fn restore(&mut self) -> Result<()> {
        for n in self.notes.iter_mut().filter(|n| n.hidden) {
            n.open(false)?;
            n.commit()?;
        }
        Ok(())
    }
    pub fn insert(&mut self, source: Option<ClipboardPin>, append: bool) -> Result<()> {
        ensure!(self.enabled, "请先启用截图、贴图与录屏");
        let current = if append {
            self.notes
                .iter_mut()
                .filter(|n| !n.hidden)
                .max_by_key(|n| n.sheet.borrow().touched)
        } else {
            None
        };
        let dir = if let Some(n) = current.as_ref() {
            n.dir.clone()
        } else {
            fs::create_dir_all(&self.root)?;
            let dir = self.root.join(unique_id()?);
            fs::create_dir(&dir)?;
            dir
        };
        let block = match source {
            Some(ClipboardPin::Text(t)) => NoteBlock::Text(t),
            Some(ClipboardPin::Image(i)) => write_image(&dir, &i)?,
            None => NoteBlock::Text(String::new()),
        };
        if let Some(note) = current {
            return note.append(block);
        }
        let doc = FileNote {
            blocks: vec![block],
            ..Default::default()
        };
        let mut note = Note::create(dir, doc, self);
        note.open(true)?;
        self.notes.push(note);
        self.notes.last().unwrap().commit()
    }
    pub fn rebuild(&mut self, graphics: Rc<D2dContext>) -> Result<()> {
        self.graphics = graphics.clone();
        for note in &self.notes {
            note.win.rebuild_graphics(graphics.clone())?;
        }
        Ok(())
    }
    pub fn service(&mut self) -> Result<bool> {
        let mut device_lost = false;
        for idx in (0..self.notes.len()).rev() {
            let note = &mut self.notes[idx];
            for e in note.win.take_events() {
                match e {
                    SettingsEvent::DeviceLost => device_lost = true,
                    SettingsEvent::Error(s) => bail!("{s}"),
                    _ => {}
                }
            }
            let action = note.sheet.borrow_mut().intent.take();
            if matches!(action, Some(Intent::Delete)) {
                // The UI requires an explicit confirmation. Never touch a clipboard source.
                let dir = note.dir.clone();
                fs::remove_file(dir.join("note.json"))?;
                self.notes.remove(idx);
                for file in fs::read_dir(&dir)? {
                    let file = file?;
                    if file.file_type()?.is_file()
                        && image_name(&file.file_name().to_string_lossy())
                    {
                        fs::remove_file(file.path())?;
                    }
                }
                fs::remove_dir(dir)?;
                continue;
            }
            if note.hidden {
                continue;
            }
            if !note.win.is_visible() || matches!(action, Some(Intent::Hide)) {
                note.hidden = true;
                note.win.unload();
                note.sheet.borrow_mut().editor.unload();
                note.commit()?;
                continue;
            }
            match action {
                Some(Intent::Fold) => {
                    {
                        let mut state = note.sheet.borrow_mut();
                        state.folded = !state.folded;
                    }
                    note.place()?;
                }
                Some(Intent::Drag | Intent::Size) => {
                    note.move_or_resize(matches!(action, Some(Intent::Size)))?
                }
                Some(Intent::PasteImage) => {
                    let Some(ClipboardPin::Image(image)) = read_clipboard_pin(note.win.hwnd())?
                    else {
                        bail!("未读到剪贴板图片")
                    };
                    note.append(write_image(&note.dir, &image)?)?;
                    continue;
                }
                _ => continue,
            }
            note.commit()?;
        }
        Ok(device_lost)
    }
    pub fn deadline(&self) -> Option<u64> {
        self.notes
            .iter()
            .filter_map(|n| n.sheet.borrow().save_after)
            .min()
            .map(|d| d.duration_since(self.start).as_millis() as u64)
    }
    pub fn save_due(&self) -> Result<()> {
        for n in &self.notes {
            if n.sheet
                .borrow()
                .save_after
                .is_some_and(|d| d <= Instant::now())
            {
                n.commit()?;
            }
        }
        Ok(())
    }
    pub fn flush(&self) -> Result<()> {
        for n in &self.notes {
            if n.sheet.borrow().save_after.is_some() {
                n.commit()?;
            }
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_note_keeps_its_own_pixels_and_prunes_only_detached_images() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("orbment-note-{}", unique_id()?));
        fs::create_dir(&dir)?;
        let image = CapturedImage::from_rgba(1, 1, vec![32, 64, 80, 255])?;
        let block = write_image(&dir, &image)?;
        let NoteBlock::Image(ref filename) = block else {
            unreachable!()
        };
        let owned = dir.join(filename);
        fs::write(dir.join("source.png"), b"original")?;
        let mut doc = FileNote {
            blocks: vec![NoteBlock::Text("中文\nabc".into()), block],
            folded: true,
            hidden: true,
            bounds: Some([20, 30, 300, 200]),
        };
        save(&dir, &doc)?;
        let loaded = load(&dir)?;
        assert_eq!(loaded.blocks, doc.blocks);
        assert!(loaded.folded && loaded.hidden);
        assert_eq!(loaded.bounds, doc.bounds);
        assert_eq!(CapturedImage::load(&owned)?.rgba(), image.rgba());
        doc.blocks.pop();
        save(&dir, &doc)?;
        assert!(!owned.exists());
        assert_eq!(fs::read(dir.join("source.png"))?, b"original");
        assert!(!image_name("../1.png"));
        for file in ["source.png", "note.json"] {
            fs::remove_file(dir.join(file))?;
        }
        fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires an isolated desktop with D3D"]
    fn notes_native_restore_and_append() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("orbment-note-ui-{}", unique_id()?));
        let graphics = Rc::new(D2dContext::new()?);
        let mut book = Notebook::new(&dir, graphics.clone(), HWND::default(), Instant::now());
        book.configure(true)?;
        book.insert(None, false)?;
        let paint = |n: &Note| unsafe {
            SendMessageW(n.win.hwnd(), WM_PAINT, Some(WPARAM(0)), Some(LPARAM(0)));
            assert!(n.win.is_visible());
        };
        paint(&book.notes[0]);
        book.insert(Some(ClipboardPin::Text("周末安排".into())), true)?;
        book.insert(
            Some(ClipboardPin::Image(CapturedImage::from_rgba(
                48,
                48,
                [20, 98, 67, 255].repeat(48 * 48),
            )?)),
            true,
        )?;
        paint(&book.notes[0]);
        assert_eq!(book.notes.len(), 1);
        let base = book.notes[0].dir.clone();
        book.notes[0].sheet.borrow_mut().intent = Some(Intent::Fold);
        book.service()?;
        paint(&book.notes[0]);
        let mut r = RECT::default();
        unsafe {
            GetWindowRect(book.notes[0].win.hwnd(), &mut r)?;
        }
        assert!(r.bottom - r.top < book.notes[0].bounds.unwrap()[3]);
        book.notes[0].sheet.borrow_mut().intent = Some(Intent::Hide);
        book.service()?;
        assert!(book.has_hidden() && !book.notes[0].win.is_visible());
        book.configure(false)?;
        book.configure(true)?;
        assert!(book.has_hidden());
        book.restore()?;
        paint(&book.notes[0]);
        book.insert(Some(ClipboardPin::Text("北京".into())), true)?;
        paint(&book.notes[0]);
        book.service()?;
        let loaded = load(&base)?;
        assert!(!loaded.folded && !loaded.hidden);
        assert!(
            matches!(&loaded.blocks[..],[NoteBlock::Text(t),NoteBlock::Image(_),NoteBlock::Text(last)] if t=="周末安排"&&last=="北京")
        );
        book.notes[0].sheet.borrow_mut().intent = Some(Intent::Delete);
        book.service()?;
        assert!(book.notes.is_empty() && !base.exists());
        fs::remove_dir(dir.join("notes"))?;
        fs::remove_dir(dir)?;
        Ok(())
    }
}
