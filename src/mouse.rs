//! Fewer redraws while the mouse moves.
//!
//! The UI library draws a frame for every mouse message, and a gaming mouse
//! sends a thousand per second: nearly a whole CPU core, just for passing over
//! the window.

use std::cell::Cell;
use std::ptr;
use std::time::{Duration, Instant};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::Input::{RAWINPUTDEVICE, RIDEV_REMOVE, RegisterRawInputDevices};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    KillTimer, SetTimer, WM_LBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_NCDESTROY, WM_TIMER,
};

const SUBCLASS_ID: usize = 2;
const TIMER_ID: usize = 0x4D4F;
/// `WM_MOUSELEAVE`, which windows-sys keeps in a module with much else.
const MOUSE_LEAVE: u32 = 0x02A3;

/// Enough for buttons to light up.
const MOVE_INTERVAL: Duration = Duration::from_millis(33);
/// Scrolling should look smooth.
const DRAG_INTERVAL: Duration = Duration::from_millis(16);

type Move = (WPARAM, LPARAM);

thread_local! {
    static LIMITER: Limiter = const { Limiter { passed: Cell::new(None), held: Cell::new(None) } };
}

struct Limiter {
    /// When a move was last let through.
    passed: Cell<Option<Instant>>,
    /// The newest move since then.
    held: Cell<Option<Move>>,
}

impl Limiter {
    /// Returns how long to wait before `release`, or `None` to let the move
    /// through now.
    fn hold(&self, next: Move, now: Instant) -> Option<Duration> {
        // The low bits say which buttons are down.
        let dragging = next.0 & 0x13 != 0;
        let interval = if dragging {
            DRAG_INTERVAL
        } else {
            MOVE_INTERVAL
        };
        let since = self.passed.get().map(|t| now - t);
        if let Some(wait) = since.and_then(|s| interval.checked_sub(s))
            && !wait.is_zero()
        {
            self.held.set(Some(next));
            return Some(wait);
        }
        self.held.set(None);
        self.passed.set(Some(now));
        None
    }

    fn release(&self, now: Instant) -> Option<Move> {
        let held = self.held.take()?;
        self.passed.set(Some(now));
        Some(held)
    }
}

/// Does nothing if the window can't be found; the app works without.
pub fn limit_redraws(window: &impl HasWindowHandle) {
    let Ok(RawWindowHandle::Win32(handle)) = window.window_handle().map(|h| h.as_raw()) else {
        return;
    };
    let mouse = RAWINPUTDEVICE {
        usUsagePage: 1,
        usUsage: 2,
        dwFlags: RIDEV_REMOVE,
        hwndTarget: ptr::null_mut(),
    };
    // SAFETY: the window belongs to this thread and `subclass` removes itself
    // when it's destroyed. `mouse` outlives the call.
    unsafe {
        SetWindowSubclass(handle.hwnd.get() as HWND, Some(subclass), SUBCLASS_ID, 0);
        // The library also asked for raw movement, meant for games. Those would
        // be drawn too, on top of the normal messages.
        RegisterRawInputDevices(&mouse, 1, size_of::<RAWINPUTDEVICE>() as u32);
    }
}

unsafe extern "system" fn subclass(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    let release = || {
        if let Some((wparam, lparam)) = LIMITER.with(|l| l.release(Instant::now())) {
            // SAFETY: a message Windows sent to this window, only later.
            unsafe { DefSubclassProc(window, WM_MOUSEMOVE, wparam, lparam) };
        }
    };
    // SAFETY: called by Windows with valid arguments, on the window's thread.
    unsafe {
        match message {
            WM_MOUSEMOVE => {
                let wait = LIMITER.with(|l| l.hold((wparam, lparam), Instant::now()));
                if let Some(wait) = wait {
                    // So the last position isn't lost when the mouse stops.
                    SetTimer(window, TIMER_ID, wait.as_millis() as u32 + 1, None);
                    return 0;
                }
            }
            WM_TIMER if wparam == TIMER_ID => {
                KillTimer(window, TIMER_ID);
                release();
                return 0;
            }
            // A click counts where the mouse is now.
            WM_LBUTTONDOWN..=WM_MOUSEHWHEEL => release(),
            MOUSE_LEAVE => {
                LIMITER.with(|l| l.held.set(None));
            }
            WM_NCDESTROY => {
                KillTimer(window, TIMER_ID);
                RemoveWindowSubclass(window, Some(subclass), SUBCLASS_ID);
            }
            _ => {}
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_moves_but_keeps_the_last_one() {
        let limiter = Limiter {
            passed: Cell::new(None),
            held: Cell::new(None),
        };
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let passed = (0..1000)
            .filter(|ms| limiter.hold((0, *ms as isize), at(*ms)).is_none())
            .count();
        assert_eq!(passed, 31);
        assert_eq!(limiter.release(at(1000)), Some((0, 999)));
        assert_eq!(limiter.release(at(1000)), None);

        // Dragging is smoother.
        assert!(limiter.hold((0, 1), at(1020)).is_some());
        assert!(limiter.hold((1, 2), at(1020)).is_none());
        assert_eq!(limiter.release(at(1021)), None, "older than that one");
    }
}
