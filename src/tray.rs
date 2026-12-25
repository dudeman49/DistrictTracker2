//! The icon by the clock, and hiding the window there.
//!
//! Windows sends the icon's events to the app's own window, so this needs no
//! thread or window of its own: it handles them before the UI library does.

use std::mem;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

use eframe::egui::IconData;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::UI::Shell::{
    DefSubclassProc, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIcon, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    GetSystemMetrics, HICON, IsWindowVisible, MF_STRING, PostMessageW, RegisterWindowMessageW,
    SC_CLOSE, SC_MINIMIZE, SM_CXSMICON, SW_HIDE, SetForegroundWindow, SetMenuDefaultItem,
    ShowWindow, TPM_NONOTIFY, TPM_RETURNCMD, TrackPopupMenu, WM_APP, WM_CLOSE, WM_LBUTTONUP,
    WM_NCDESTROY, WM_NULL, WM_RBUTTONUP, WM_SYSCOMMAND,
};

use crate::system::{APP_NAME, show_window, wide};

const SUBCLASS_ID: usize = 1;
/// Sent by the icon, with what the mouse did.
const ICON_MESSAGE: u32 = WM_APP + 1;
const MENU_OPEN: usize = 1;
const MENU_QUIT: usize = 2;

static MINIMIZE_TO_TRAY: AtomicBool = AtomicBool::new(false);
static CLOSE_TO_TRAY: AtomicBool = AtomicBool::new(false);
/// Set when the icon must be added again, because the taskbar restarted.
static ICON_LOST: AtomicBool = AtomicBool::new(false);
/// What Windows calls the message about that.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

pub struct Tray {
    window: HWND,
    icon: HICON,
    /// The icon's hover text, while it's shown.
    tip: Option<String>,
}

impl Tray {
    /// Returns `None` if the window can't be found; the app works without.
    pub fn new(window: &impl HasWindowHandle) -> Option<Self> {
        let RawWindowHandle::Win32(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        let window = handle.hwnd.get() as HWND;
        // SAFETY: the window belongs to this thread and `subclass` removes
        // itself when it's destroyed. The other arguments are plain values.
        let icon = unsafe {
            TASKBAR_CREATED.store(
                RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
                Relaxed,
            );
            if SetWindowSubclass(window, Some(subclass), SUBCLASS_ID, 0) == 0 {
                return None;
            }
            create_icon(GetSystemMetrics(SM_CXSMICON).max(16) as u32)
        };
        Some(Self {
            window,
            icon,
            tip: None,
        })
    }

    /// Shows the icon if either is on.
    pub fn set_options(&mut self, minimize: bool, close: bool) {
        MINIMIZE_TO_TRAY.store(minimize, Relaxed);
        CLOSE_TO_TRAY.store(close, Relaxed);
        if minimize || close {
            if self.tip.is_none() {
                self.show_icon(APP_NAME.into());
            }
        } else if self.tip.take().is_some() {
            self.notify(NIM_DELETE, "");
            if self.is_hidden() {
                show_window(self.window);
            }
        }
    }

    /// Changes the hover text, if the icon is shown.
    pub fn set_tip(&mut self, tip: &str) {
        let lost = ICON_LOST.swap(false, Relaxed);
        if self.tip.as_ref().is_some_and(|old| lost || old != tip) {
            self.show_icon(tip.into());
        }
    }

    pub fn is_hidden(&self) -> bool {
        // SAFETY: any handle may be passed.
        unsafe { IsWindowVisible(self.window) == 0 }
    }

    /// Returns whether it did: without an icon there'd be no way back.
    pub fn hide(&self) -> bool {
        if self.tip.is_some() {
            // SAFETY: any handle may be passed.
            unsafe { ShowWindow(self.window, SW_HIDE) };
        }
        self.tip.is_some()
    }

    fn show_icon(&mut self, tip: String) {
        // Adding fails if it's there, changing if it isn't.
        let shown = self.notify(NIM_MODIFY, &tip) || self.notify(NIM_ADD, &tip);
        self.tip = shown.then_some(tip);
        if !shown {
            // Never leave the user without a way to get the window back.
            MINIMIZE_TO_TRAY.store(false, Relaxed);
            CLOSE_TO_TRAY.store(false, Relaxed);
        }
    }

    fn notify(&self, action: u32, tip: &str) -> bool {
        // SAFETY: all fields of this plain struct may be zero.
        let mut data: NOTIFYICONDATAW = unsafe { mem::zeroed() };
        data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        data.hWnd = self.window;
        data.uID = 1;
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = ICON_MESSAGE;
        data.hIcon = self.icon;
        // The last element stays zero, to end the text.
        let room = data.szTip.len() - 1;
        for (to, from) in data.szTip[..room].iter_mut().zip(tip.encode_utf16()) {
            *to = from;
        }
        // SAFETY: `data` is filled in and outlives the call.
        unsafe { Shell_NotifyIconW(action, &data) != 0 }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.notify(NIM_DELETE, "");
        // SAFETY: the icon is this struct's own and no longer shown.
        unsafe { DestroyIcon(self.icon) };
    }
}

/// Sees the window's messages first.
unsafe extern "system" fn subclass(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    // SAFETY: called by Windows with valid arguments, on the window's thread.
    unsafe {
        match message {
            // Only what the user does to the window. `WM_CLOSE` also comes from
            // a newer version taking over or Windows shutting down, and those
            // must close the app.
            WM_SYSCOMMAND => {
                let hide = match wparam as u32 & 0xFFF0 {
                    SC_MINIMIZE => MINIMIZE_TO_TRAY.load(Relaxed),
                    SC_CLOSE => CLOSE_TO_TRAY.load(Relaxed),
                    _ => false,
                };
                if hide {
                    ShowWindow(window, SW_HIDE);
                    return 0;
                }
            }
            ICON_MESSAGE => {
                match lparam as u32 {
                    WM_LBUTTONUP => show_window(window),
                    WM_RBUTTONUP => show_menu(window),
                    _ => {}
                }
                return 0;
            }
            WM_NCDESTROY => {
                RemoveWindowSubclass(window, Some(subclass), SUBCLASS_ID);
            }
            _ if message == TASKBAR_CREATED.load(Relaxed) => {
                ICON_LOST.store(true, Relaxed);
            }
            _ => {}
        }
        DefSubclassProc(window, message, wparam, lparam)
    }
}

/// # Safety
/// `window` must belong to this thread.
unsafe fn show_menu(window: HWND) {
    // SAFETY: the menu is checked and destroyed here; the strings outlive the
    // calls that copy them.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        AppendMenuW(menu, MF_STRING, MENU_OPEN, wide("Open").as_ptr());
        AppendMenuW(menu, MF_STRING, MENU_QUIT, wide("Quit").as_ptr());
        SetMenuDefaultItem(menu, MENU_OPEN as u32, 0);
        let mut at = POINT { x: 0, y: 0 };
        GetCursorPos(&mut at);
        // Without these two, clicking elsewhere wouldn't close the menu.
        SetForegroundWindow(window);
        let flags = TPM_RETURNCMD | TPM_NONOTIFY;
        let chosen = TrackPopupMenu(menu, flags, at.x, at.y, 0, window, ptr::null());
        PostMessageW(window, WM_NULL, 0, 0);
        DestroyMenu(menu);
        match chosen as usize {
            MENU_OPEN => show_window(window),
            MENU_QUIT => {
                PostMessageW(window, WM_CLOSE, 0, 0);
            }
            _ => {}
        }
    }
}

fn create_icon(size: u32) -> HICON {
    let mut pixels = icon(size).rgba;
    // Windows wants blue first.
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    // Unused, as the pixels have their own transparency. Rows are padded to
    // 16 bits.
    let mask = vec![0u8; (size.div_ceil(16) * 2 * size) as usize];
    let size = size as i32;
    // SAFETY: both buffers have the length that the size and depth call for.
    unsafe {
        CreateIcon(
            ptr::null_mut(),
            size,
            size,
            1,
            32,
            mask.as_ptr(),
            pixels.as_ptr(),
        )
    }
}

/// Draws the app's icon: a map pin on a disc in both games' colors.
pub fn icon(size: u32) -> IconData {
    const SAMPLES: u32 = 4;
    let color_at = |x: f32, y: f32| -> Option<[f32; 3]> {
        if x.hypot(y) > 1.0 {
            return None;
        }
        // The pin's round head with a hole, and its point.
        let from_head = x.hypot(y + 0.2);
        let head = (0.17..0.42).contains(&from_head);
        let point = (0.0..0.68).contains(&y) && x.abs() < (0.68 - y) * 0.56 && from_head > 0.17;
        Some(if head || point {
            [255.0; 3]
        } else if x < 0.0 {
            [38.0, 112.0, 178.0]
        } else {
            [168.0, 84.0, 46.0]
        })
    };
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    let step = 2.0 / (size * SAMPLES) as f32;
    for i in 0..size * size {
        let (left, top) = (i % size * SAMPLES, i / size * SAMPLES);
        let mut sum = [0.0; 3];
        let mut covered = 0.0;
        for s in 0..SAMPLES * SAMPLES {
            let x = (left + s % SAMPLES) as f32 + 0.5;
            let y = (top + s / SAMPLES) as f32 + 0.5;
            if let Some(color) = color_at(x * step - 1.0, y * step - 1.0) {
                covered += 1.0;
                sum.iter_mut().zip(color).for_each(|(s, c)| *s += c);
            }
        }
        rgba.extend(sum.map(|s| (s / f32::max(covered, 1.0)) as u8));
        rgba.push((covered * 255.0 / (SAMPLES * SAMPLES) as f32) as u8);
    }
    IconData {
        rgba,
        width: size,
        height: size,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_an_icon() {
        for size in [16, 20, 64] {
            let icon = icon(size);
            assert_eq!(icon.rgba.len(), (size * size * 4) as usize);
            assert_eq!(icon.rgba[3], 0, "the corner is transparent");
            let handle = create_icon(size);
            assert!(!handle.is_null());
            // SAFETY: just created and not used elsewhere.
            unsafe { DestroyIcon(handle) };
        }
    }
}
