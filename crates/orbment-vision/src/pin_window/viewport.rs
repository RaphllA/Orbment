//! The pin keeps full, transformed image coordinates. A large layered HWND
//! contains only the current display rectangle plus some room to pan.
use super::*;

impl View {
    fn for_desktop(full: (u32, u32), x: i32, y: i32, screen: RECT, pad: i32) -> Option<Self> {
        if i64::from(full.0) <= i64::from(screen.right - screen.left)
            && i64::from(full.1) <= i64::from(screen.bottom - screen.top)
        {
            return None;
        }
        fn axis(origin: i32, size: u32, lo: i32, hi: i32) -> (u32, u32) {
            // Keep a one-pixel strip on an axis completely outside the desktop.
            let start = (lo - origin).max(0) as u32;
            let start = start.min(size - 1);
            let end = ((hi - origin).max(0) as u32).clamp(start + 1, size);
            (start, end - start)
        }
        let (x, width) = axis(x, full.0, screen.left - pad, screen.right + pad);
        let (y, height) = axis(y, full.1, screen.top - pad, screen.bottom + pad);
        Some(Self {
            x,
            y,
            width,
            height,
        })
    }

    fn covers(self, visible: Self) -> bool {
        self.x <= visible.x
            && self.y <= visible.y
            && self.x + self.width >= visible.x + visible.width
            && self.y + self.height >= visible.y + visible.height
    }
}

impl PinRenderKey {
    pub(super) fn buffer_size(&self) -> (u32, u32) {
        self.view
            .map_or((self.width, self.height), |v| (v.width, v.height))
    }

    pub(super) fn refine(&self, source: &Arc<CapturedImage>) -> Result<Arc<CapturedImage>> {
        if let Some(view) = self.view {
            Ok(Arc::new(scaled::refined(
                source,
                (self.width, self.height),
                view,
                self.penetrate,
            )))
        } else {
            build_refined_image(source, self.width, self.height, self.penetrate)
        }
    }
}

impl PinState {
    pub(super) fn view_offset(&self) -> (i32, i32) {
        self.viewport.map_or((0, 0), |v| (v.x as i32, v.y as i32))
    }

    pub(super) fn visible_view(&self, pad: i32) -> Option<View> {
        if self.collapsed || self.target.is_some() {
            return None;
        }
        let screen = unsafe {
            let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
            RECT {
                left,
                top,
                right: left + GetSystemMetrics(SM_CXVIRTUALSCREEN),
                bottom: top + GetSystemMetrics(SM_CYVIRTUALSCREEN),
            }
        };
        View::for_desktop(
            self.expanded_display_size(),
            self.info.bounds.x as i32,
            self.info.bounds.y as i32,
            screen,
            pad,
        )
    }

    pub(super) fn move_host(&mut self, hwnd: HWND) -> Result<()> {
        if let Some(view) = self.viewport
            && self.visible_view(0).is_none_or(|area| !view.covers(area))
        {
            return self.draw_interactive(hwnd);
        }
        let (x, y) = self.view_offset();
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                self.info.bounds.x as i32 + x,
                self.info.bounds.y as i32 + y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        self.position_toolbar()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn viewport_follows_negative_origins_and_retains_pan_margin() {
        let desk = RECT {
            left: -1920,
            top: -120,
            right: 2560,
            bottom: 1440,
        };
        let full = (30720, 17280);
        assert_eq!(View::for_desktop((512, 400), -120, 40, desk, 192), None);
        let v = View::for_desktop(full, -3050, -1000, desk, 192).unwrap();
        assert_eq!((v.x, v.y, v.width, v.height), (938, 688, 4864, 1944));
        assert!(v.covers(View::for_desktop(full, -3200, -900, desk, 0).unwrap()));
        assert!(!v.covers(View::for_desktop(full, -3300, -900, desk, 0).unwrap()));
        let off = View::for_desktop(full, -40000, 2500, desk, 192).unwrap();
        assert_eq!((off.x, off.y, off.width, off.height), (30719, 0, 1, 1));
    }

    #[test]
    fn clipped_pan_keeps_full_size_origin_pointer_and_export() -> Result<()> {
        let _lock = NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let dir =
            std::env::temp_dir().join(format!("orbment-pin-pan-{:?}", unsafe { CoCreateGuid()? }));
        let mut manager = PinManager::new(&dir, Rc::new(D2dContext::new()?))?;
        let (screen_left, screen_width) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
            )
        };
        let width = (screen_width as u32 / 8) + 128;
        let source = CapturedImage {
            width,
            height: 48,
            pixels: (0..width * 48)
                .flat_map(|i| [i as u8, 80, 120, 255])
                .collect(),
        };
        let id = manager.image_pin(source.clone(), Point { x: 40., y: 40. })?;
        let pin = &manager.pins[&id];
        {
            let mut s = pin.state.borrow_mut();
            s.info.scale_pct = 800.;
            s.info.bounds.x = f64::from(screen_left) - f64::from(width) * 8. + 144.;
            s.info.bounds.y = 20.;
            s.draw_interactive(pin.hwnd)?;
            let view = s.viewport.unwrap();
            assert_eq!(view.width, 144 + PAN_MARGIN as u32);
            assert_eq!(s.info.bounds.width, f64::from(width) * 8.);
            assert_eq!(
                s.source_point(Point { x: 8., y: 8. }).x,
                (view.x + 8) as f64 / 8.
            );
            let pixels = s.preview_cache.as_ref().unwrap().dib.bits;
            s.info.bounds.x += 64.;
            s.move_host(pin.hwnd)?;
            assert_eq!(s.viewport, Some(view));
            assert_eq!(s.preview_cache.as_ref().unwrap().dib.bits, pixels);
            s.info.bounds.x += 240.;
            s.move_host(pin.hwnd)?;
            let next = s.viewport.unwrap();
            assert!(next.x < view.x);
            let mut rect = RECT::default();
            unsafe { GetWindowRect(pin.hwnd, &mut rect)? };
            assert_eq!(rect.left, s.info.bounds.x as i32 + next.x as i32);
            assert_eq!(rect.right - rect.left, next.width as i32);
            s.draw(pin.hwnd)?;
            assert_eq!(s.render_cache.as_ref().unwrap().image.width, next.width);
            assert_eq!(s.info.bounds.width, f64::from(width) * 8.);
        }
        assert_eq!(manager.image(&id)?.pixels, source.pixels);
        manager.close(&id)?;
        drop(manager);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
