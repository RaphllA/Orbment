//! Foreground handoff shared by the popup and the clipboard listener.
use std::time::{Duration, Instant};
use windows::Win32::{
    Foundation::HWND,
    System::DataExchange::GetClipboardSequenceNumber,
    UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, SW_RESTORE,
        SetForegroundWindow, ShowWindowAsync,
    },
};

/// Carry the window's identity across the queue, including time spent encoding images.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForegroundTarget {
    root: isize,
    process: u32,
    thread: u32,
}

/// Snapshot at the user's paste gesture, before popup dismissal, event delivery,
/// database access or image preparation can race another copy.
#[derive(Clone, Copy, Debug)]
pub struct PasteTarget {
    pub window: ForegroundTarget,
    pub popup: Option<isize>,
    pub expected_seq: u32,
}

impl PasteTarget {
    pub fn capture(window: ForegroundTarget, popup: Option<HWND>) -> Self {
        Self {
            window,
            popup: popup.map(|hwnd| hwnd.0 as isize),
            expected_seq: unsafe { GetClipboardSequenceNumber() },
        }
    }
}

impl ForegroundTarget {
    fn capture(hwnd: HWND) -> Option<Self> {
        // GA_ROOT includes child controls, but keeps owned dialogs distinct.
        let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
        if root.is_invalid() {
            return None;
        }
        let mut process = 0;
        let thread = unsafe { GetWindowThreadProcessId(root, Some(&mut process)) };
        (thread != 0 && process != 0).then_some(Self {
            root: root.0 as isize,
            process,
            thread,
        })
    }

    pub fn current() -> Option<Self> {
        Self::capture(unsafe { GetForegroundWindow() })
    }

    pub fn hwnd(self) -> HWND {
        HWND(self.root as _)
    }

    pub fn is_external(self) -> bool {
        self.process != std::process::id()
    }

    fn is_minimized(self) -> bool {
        unsafe { IsIconic(self.hwnd()).as_bool() }
    }

    pub fn is_foreground(self) -> bool {
        Self::current() == Some(self) && !self.is_minimized()
    }

    fn can_activate(self, current: Option<Self>, popup: HWND) -> bool {
        self.is_external()
            && current.is_some_and(|window| {
                window == self || (!window.is_external() && window.hwnd() == popup)
            })
    }

    /// Only the foreground popup requests activation. Never take it back from a
    /// different window the user may have selected in the meantime. The caller
    /// must do the eventual observational wait on a worker thread.
    pub fn restore_from(self, popup: HWND) -> bool {
        let target = self.hwnd();
        if Self::capture(target) != Some(self) {
            return false;
        }
        let current = Self::current();
        if !self.can_activate(current, popup) {
            return false;
        }
        let restoring = self.is_minimized();
        if current == Some(self) && !restoring {
            return true;
        }
        let queued = restoring && unsafe { ShowWindowAsync(target, SW_RESTORE).as_bool() };
        if restoring {
            let current = Self::current();
            if !self.can_activate(current, popup) {
                // A restore already in flight may temporarily have no foreground.
                // Do not issue another activation request in that state.
                return queued && current.is_none();
            }
        }
        // A queued restore can finish after SetForegroundWindow returns.
        unsafe { SetForegroundWindow(target).as_bool() || queued || self.is_foreground() }
    }

    /// Observe only: a delayed clipboard write must never steal focus.
    /// `popup` is tolerated while the asynchronous handoff is settling; any
    /// other foreground window aborts immediately.
    pub fn wait_for_foreground(self, popup: Option<isize>) -> bool {
        let start = Instant::now();
        wait_until_foreground(
            self,
            popup,
            || (Self::current(), self.is_minimized()),
            || start.elapsed(),
            std::thread::sleep,
        )
    }
}

fn wait_until_foreground(
    target: ForegroundTarget,
    popup: Option<isize>,
    mut observe: impl FnMut() -> (Option<ForegroundTarget>, bool),
    elapsed: impl Fn() -> Duration,
    mut sleep: impl FnMut(Duration),
) -> bool {
    const TIMEOUT: Duration = Duration::from_millis(400);
    const POLL: Duration = Duration::from_millis(5);
    loop {
        let (current, minimized) = observe();
        match current {
            Some(window) if window == target && !minimized => return true,
            Some(window) if window == target => {}
            Some(window) if !window.is_external() && Some(window.root) == popup => {}
            Some(_) => return false,
            None => {}
        }
        let remaining = TIMEOUT.saturating_sub(elapsed());
        if remaining.is_zero() {
            return false;
        }
        sleep(POLL.min(remaining));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const TARGET: ForegroundTarget = ForegroundTarget {
        root: 1,
        process: 2,
        thread: 3,
    };

    fn popup() -> ForegroundTarget {
        ForegroundTarget {
            root: 8,
            process: std::process::id(),
            thread: 9,
        }
    }

    #[test]
    fn activation_requires_positive_foreground_ownership() {
        let popup = popup();
        assert!(!TARGET.can_activate(None, popup.hwnd()));
        assert!(!TARGET.can_activate(Some(ForegroundTarget { root: 4, ..TARGET }), popup.hwnd()));
        assert!(!popup.can_activate(Some(popup), popup.hwnd()));
        assert!(TARGET.can_activate(Some(popup), popup.hwnd()));
        assert!(TARGET.can_activate(Some(TARGET), popup.hwnd()));
    }

    #[test]
    fn delayed_activation_waits_for_restore_without_blocking_on_immediate_success() {
        for delay in [0, 10, 150, 350, 400] {
            let elapsed = Cell::new(Duration::ZERO);
            let ready_at = Duration::from_millis(delay);
            assert!(wait_until_foreground(
                TARGET,
                Some(popup().root),
                || match elapsed.get() {
                    t if t >= ready_at => (Some(TARGET), false),
                    t if t < Duration::from_millis(10) => (Some(popup()), false),
                    t if t < Duration::from_millis(50) => (None, false),
                    _ => (Some(TARGET), true),
                },
                || elapsed.get(),
                |step| elapsed.set(elapsed.get() + step),
            ));
            assert_eq!(elapsed.get(), ready_at);
        }
    }

    #[test]
    fn missing_foreground_times_out() {
        let elapsed = Cell::new(Duration::ZERO);
        assert!(!wait_until_foreground(
            TARGET,
            None,
            || (None, false),
            || elapsed.get(),
            |step| elapsed.set(elapsed.get() + step),
        ));
        assert_eq!(elapsed.get(), Duration::from_millis(400));
    }

    #[test]
    fn unrelated_foreground_aborts_even_if_target_would_appear_next() {
        let other_dialog = ForegroundTarget { root: 4, ..TARGET };
        let recycled = ForegroundTarget {
            thread: 5,
            ..TARGET
        };
        for other in [
            other_dialog,
            recycled,
            ForegroundTarget { root: 7, ..popup() },
        ] {
            let mut observed = [other, TARGET].into_iter();
            assert!(!wait_until_foreground(
                TARGET,
                Some(popup().root),
                || (observed.next(), false),
                || Duration::ZERO,
                |_| panic!("must abort immediately"),
            ));
        }
    }
}
