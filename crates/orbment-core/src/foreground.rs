use std::ffi::c_void;

use windows::Win32::Foundation::HWND;
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, SW_RESTORE,
    SetForegroundWindow, ShowWindowAsync,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForegroundTarget {
    root: isize,
    pid: u32,
    tid: u32,
}

impl ForegroundTarget {
    pub fn current() -> Option<Self> {
        let hwnd = unsafe { GetForegroundWindow() };
        Self::from_hwnd(hwnd)
    }

    pub fn hwnd(self) -> HWND {
        HWND(self.root as *mut c_void)
    }

    pub fn is_external(self) -> bool {
        self.pid != std::process::id()
    }

    pub fn is_foreground(self) -> bool {
        Self::current() == Some(self) && !self.is_iconic()
    }

    fn from_hwnd(hwnd: HWND) -> Option<Self> {
        if hwnd.0.is_null() {
            return None;
        }
        let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
        if root.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        let tid = unsafe { GetWindowThreadProcessId(root, Some(&mut pid)) };
        if tid == 0 || pid == 0 {
            return None;
        }
        Some(Self {
            root: root.0 as isize,
            pid,
            tid,
        })
    }

    fn is_valid(self) -> bool {
        Self::from_hwnd(self.hwnd()) == Some(self)
    }

    fn is_iconic(self) -> bool {
        unsafe { IsIconic(self.hwnd()).as_bool() }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Ready,
    Pending,
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasteTarget {
    pub window: ForegroundTarget,
    pub popup: Option<isize>,
    pub expected_seq: u32,
}

impl PasteTarget {
    pub fn capture(window: ForegroundTarget, popup: Option<HWND>) -> Self {
        let popup = popup.map(|hwnd| hwnd.0 as isize);
        let expected_seq = unsafe { GetClipboardSequenceNumber() };
        Self {
            window,
            popup,
            expected_seq,
        }
    }

    /// Request activation at most once, while we still own the foreground.
    /// An accepted request does not mean the other thread has processed it.
    pub fn request(self) -> bool {
        if !self.window.is_external() {
            return false;
        }
        let current = ForegroundTarget::current();
        if current == Some(self.window) {
            return !self.window.is_iconic()
                || (self.popup.is_some()
                    && unsafe { ShowWindowAsync(self.window.hwnd(), SW_RESTORE).as_bool() });
        }
        if !self.window.is_valid() || !self.owns_popup(current) {
            return false;
        }
        let hwnd = self.window.hwnd();
        if self.window.is_iconic() {
            // SW_RESTORE also activates the target. Do not race that action
            // with a second foreground request.
            return unsafe { ShowWindowAsync(hwnd, SW_RESTORE).as_bool() };
        }
        unsafe { SetForegroundWindow(hwnd).as_bool() || self.window.is_foreground() }
    }

    fn owns_popup(self, current: Option<ForegroundTarget>) -> bool {
        current.is_some_and(|win| !win.is_external() && self.popup == Some(win.root))
    }

    pub fn focus(self) -> Focus {
        let fg = ForegroundTarget::current();
        self.classify(fg, || self.window.is_valid(), || self.window.is_iconic())
    }

    fn classify(
        self,
        fg: Option<ForegroundTarget>,
        valid: impl FnOnce() -> bool,
        minimized: impl FnOnce() -> bool,
    ) -> Focus {
        if !self.window.is_external() {
            return Focus::Lost;
        }
        if fg == Some(self.window) {
            return if minimized() {
                Focus::Pending
            } else {
                Focus::Ready
            };
        }
        if (fg.is_none() || self.owns_popup(fg)) && valid() {
            Focus::Pending
        } else {
            Focus::Lost
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (PasteTarget, ForegroundTarget) {
        let popup = ForegroundTarget {
            root: 10,
            pid: std::process::id(),
            tid: 2,
        };
        let target = PasteTarget {
            window: ForegroundTarget {
                root: 42,
                pid: popup.pid.wrapping_add(1),
                tid: 3,
            },
            popup: Some(popup.root),
            expected_seq: 45,
        };
        (target, popup)
    }
    #[test]
    fn activation_may_be_asynchronous() {
        let (target, popup) = sample();
        assert!(target.owns_popup(Some(popup)));
        assert!(!target.owns_popup(None));
        for fg in [Some(popup), None] {
            assert_eq!(target.classify(fg, || true, || false), Focus::Pending);
        }
        assert_eq!(
            target.classify(Some(target.window), || true, || true),
            Focus::Pending
        );
        assert_eq!(
            target.classify(Some(target.window), || panic!("duplicate query"), || false),
            Focus::Ready
        );
    }
    #[test]
    fn switched_or_recycled_windows_abort_the_paste() {
        let (target, popup) = sample();
        for other in [
            ForegroundTarget {
                root: 60,
                ..target.window
            },
            ForegroundTarget {
                tid: 9,
                ..target.window
            },
            ForegroundTarget {
                pid: target.window.pid,
                ..popup
            },
            ForegroundTarget { root: 11, ..popup },
        ] {
            assert!(!target.owns_popup(Some(other)));
            assert_eq!(target.classify(Some(other), || true, || false), Focus::Lost);
        }
        assert_eq!(target.classify(None, || false, || false), Focus::Lost);
        assert_eq!(
            target.classify(Some(popup), || false, || false),
            Focus::Lost
        );
    }
}
