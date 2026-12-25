//! Windows-specific pieces: finding games, starting with Windows, and
//! keeping to one copy of the app.

use std::ffi::OsString;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::{env, io, mem, ptr};

use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GetLastError, HWND, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetWindowThreadProcessId, IsIconic, PostMessageW, SW_RESTORE, SW_SHOW,
    SW_SHOWNORMAL, SetForegroundWindow, ShowWindow, WM_CLOSE,
};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

use crate::games::Game;

pub const APP_NAME: &str = "District Tracker";
/// What winit names its windows' class.
const WINDOW_CLASS: &str = "Window Class";
/// How long an older copy gets to close.
const CLOSE_TIMEOUT_MS: u32 = 5_000;
/// Passed when Windows starts the app, so it doesn't open in your face.
pub const MINIMIZED_ARG: &str = "--minimized";

/// A running game. Checking whether it still runs is nearly free, unlike
/// looking for it.
pub struct GameProcess {
    pub dir: PathBuf,
    alive: Box<dyn Fn() -> bool + Send>,
}

impl GameProcess {
    pub fn new(dir: PathBuf, alive: impl Fn() -> bool + Send + 'static) -> Self {
        Self {
            dir,
            alive: Box::new(alive),
        }
    }

    pub fn is_alive(&self) -> bool {
        (self.alive)()
    }
}

/// Finds the game among the running processes, optionally only if it runs
/// from a given folder.
pub fn find_game(game: Game, within: Option<&Path>) -> Option<GameProcess> {
    let within = match within {
        Some(dir) => Some(dir.canonicalize().ok()?),
        None => None,
    };
    process_ids(|name| game.is_exe(name))
        .into_iter()
        .find_map(|id| {
            let (exe, handle) = open_process(id)?;
            let dir = exe.parent()?.to_path_buf();
            let matches = match &within {
                Some(within) => dir.canonicalize().ok()?.starts_with(within),
                None => dir.join("logs").is_dir(),
            };
            matches.then(|| {
                GameProcess::new(dir, move || {
                    // SAFETY: the handle is owned by this closure.
                    unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) == WAIT_TIMEOUT }
                })
            })
        })
}

fn process_ids(wanted: impl Fn(&str) -> bool) -> Vec<u32> {
    let mut ids = Vec::new();
    // SAFETY: the snapshot handle is checked before it is owned and used, and
    // `entry` is a valid struct with its size set, as the API requires.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return ids;
        }
        let snapshot = OwnedHandle::from_raw_handle(snapshot);
        let mut entry: PROCESSENTRY32W = mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot.as_raw_handle(), &mut entry);
        while more != 0 {
            let name = &entry.szExeFile;
            let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
            if wanted(&String::from_utf16_lossy(&name[..len])) {
                ids.push(entry.th32ProcessID);
            }
            more = Process32NextW(snapshot.as_raw_handle(), &mut entry);
        }
    }
    ids
}

fn open_process(id: u32) -> Option<(PathBuf, OwnedHandle)> {
    let mut path = [0u16; 1024];
    let mut len = path.len() as u32;
    // SAFETY: the handle is checked before it is owned, and `len` holds the
    // size of the buffer it is passed with.
    unsafe {
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
        let handle = OpenProcess(access, 0, id);
        if handle.is_null() {
            return None;
        }
        let handle = OwnedHandle::from_raw_handle(handle);
        let ok = QueryFullProcessImageNameW(handle.as_raw_handle(), 0, path.as_mut_ptr(), &mut len);
        (ok != 0).then(|| (OsString::from_wide(&path[..len as usize]).into(), handle))
    }
}

/// Finds where a game is installed: where Windows says it is, then the usual
/// places, then where the original tool had to be put.
pub fn find_install(game: Game) -> Option<PathBuf> {
    let usual = ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(env::var_os)
        .map(|base| PathBuf::from(base).join(game.install_folder()));
    let beside = [env::current_exe().ok(), env::current_dir().ok()]
        .into_iter()
        .flatten()
        .filter_map(|p| {
            if p.is_dir() {
                Some(p)
            } else {
                p.parent().map(Path::to_path_buf)
            }
        });
    registered_dirs(game)
        .into_iter()
        .chain(usual)
        .chain(beside)
        .find(|dir| game.is_dir(dir))
}

/// Folders from the list of installed programs.
fn registered_dirs(game: Game) -> Vec<PathBuf> {
    const UNINSTALL: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
    const UNINSTALL_32: &str = r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall";
    let mut dirs = Vec::new();
    for (hive, path) in [
        (HKEY_CURRENT_USER, UNINSTALL),
        (HKEY_LOCAL_MACHINE, UNINSTALL),
        (HKEY_LOCAL_MACHINE, UNINSTALL_32),
    ] {
        let Ok(list) = RegKey::predef(hive).open_subkey(path) else {
            continue;
        };
        for key in list.enum_keys().flatten() {
            let Ok(entry) = list.open_subkey(&key) else {
                continue;
            };
            let name: String = entry.get_value("DisplayName").unwrap_or_default();
            if !name.starts_with(game.name()) && !key.starts_with(game.name()) {
                continue;
            }
            let value = |name| entry.get_value::<String, _>(name).ok();
            dirs.extend(value("InstallLocation").map(|v| PathBuf::from(v.trim_matches('"'))));
            // Not every installer fills that in, but these name a file in it.
            for name in ["DisplayIcon", "UninstallString"] {
                dirs.extend(value(name).and_then(|v| Some(quoted_path(&v).parent()?.into())));
            }
        }
    }
    dirs
}

/// The path in values such as `"C:\Game\uninstall.exe" /S` or `C:\a.exe,0`.
fn quoted_path(value: &str) -> &Path {
    let path = match value.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(rest),
        None => value.split(',').next().unwrap_or(value),
    };
    Path::new(path)
}

/// Adds or removes the app from the programs that start with Windows.
pub fn set_start_with_windows(enabled: bool) -> io::Result<()> {
    let run = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(run)?;
    if enabled {
        let command = format!("\"{}\" {MINIMIZED_ARG}", env::current_exe()?.display());
        if key.get_value::<String, _>(APP_NAME).ok().as_ref() != Some(&command) {
            key.set_value(APP_NAME, &command)?;
        }
        return Ok(());
    }
    match key.delete_value(APP_NAME) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Returns whether this copy should run. Opening the app again just brings its
/// window forward, but a different exe, such as an update, takes over.
pub fn claim_single_instance(config_dir: &Path) -> bool {
    let mut hasher = DefaultHasher::new();
    config_dir.hash(&mut hasher);
    let name = wide(&format!("DistrictTracker-{:x}", hasher.finish()));
    let title = wide(APP_NAME);
    // SAFETY: all strings are null-terminated and outlive the calls. The mutex
    // handle is deliberately kept open until the app exits.
    unsafe {
        let mutex = CreateMutexW(ptr::null(), 0, name.as_ptr());
        if mutex.is_null() || GetLastError() != ERROR_ALREADY_EXISTS {
            return true;
        }
        // The class rules out others, like a folder window with this title.
        let window = FindWindowW(wide(WINDOW_CLASS).as_ptr(), title.as_ptr());
        if window.is_null() {
            return false;
        }
        if replace_other_version(window) {
            return true;
        }
        show_window(window);
        false
    }
}

/// Closes the running copy if it is a different exe, like its close button
/// does, so it still clears its text files. Returns whether it is gone.
fn replace_other_version(window: HWND) -> bool {
    let mut id = 0;
    // SAFETY: `id` is a valid place for the result.
    unsafe { GetWindowThreadProcessId(window, &mut id) };
    let Some((exe, process)) = open_process(id) else {
        return false;
    };
    let same = |own: PathBuf| own.canonicalize().ok() == exe.canonicalize().ok();
    if env::current_exe().map_or(true, same) {
        return false;
    }
    // SAFETY: the process handle is owned by `process`; a window that has
    // closed meanwhile only makes the message fail.
    unsafe {
        PostMessageW(window, WM_CLOSE, 0, 0);
        WaitForSingleObject(process.as_raw_handle(), CLOSE_TIMEOUT_MS) == WAIT_OBJECT_0
    }
}

/// Opens a web page in the user's browser. Returns whether that worked.
pub fn open_page(url: &str) -> bool {
    let (open, url) = (wide("open"), wide(url));
    // SAFETY: both strings outlive the call; the other pointers may be null.
    let result = unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            open.as_ptr(),
            url.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    result as usize > 32
}

/// Brings a window to the front, also if it's hidden or minimized.
pub fn show_window(window: HWND) {
    // SAFETY: any handle may be passed.
    unsafe {
        ShowWindow(window, SW_SHOW);
        if IsIconic(window) != 0 {
            ShowWindow(window, SW_RESTORE);
        }
        SetForegroundWindow(window);
    }
}

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_paths_from_uninstall_entries() {
        for value in [
            r#""C:\My Game\uninstall.exe""#,
            r#""C:\My Game\uninstall.exe" /S"#,
            r"C:\My Game\launcher.exe,0",
            r"C:\My Game\launcher.exe",
        ] {
            let dir = quoted_path(value).parent().unwrap();
            assert_eq!(dir, Path::new(r"C:\My Game"), "{value}");
        }
    }

    #[test]
    fn opens_a_running_process() {
        let (exe, _) = open_process(std::process::id()).unwrap();
        assert_eq!(exe, env::current_exe().unwrap());
        let name = exe.file_name().unwrap().to_string_lossy().into_owned();
        assert!(process_ids(|n| n == name).contains(&std::process::id()));
    }
}
