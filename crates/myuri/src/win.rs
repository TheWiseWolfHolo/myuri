//! Small Win32 helpers shared by the hook, capture and UI threads.

use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::Instant;

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    ES_PASSWORD, GWL_STYLE, GUITHREADINFO, GetAncestor, GetClassNameW, GetCursorInfo, GetCursorPos,
    GetForegroundWindow, GetGUIThreadInfo, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsZoomed, WindowFromPoint, CURSORINFO, GA_ROOT, WS_POPUP, WS_THICKFRAME,
};
use windows::core::{PCWSTR, PWSTR};

use myuri_core::gesture::Pos;

/// Open a file with its program, like double clicking it.
pub fn shell_open(path: &std::path::Path) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::w;
    unsafe {
        ShellExecuteW(
            HWND::default(),
            w!("open"),
            PCWSTR(wide(&path.to_string_lossy()).as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Show a file selected in Explorer.
pub fn shell_select(path: &std::path::Path) {
    let target = normalize_shell_path(path);
    if open_folder_and_select(&target) {
        return;
    }
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{}\"", target.replace('"', "")))
        .spawn();
}

fn clean_shell_path(raw: &str) -> String {
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(plain) = raw.strip_prefix(r"\\?\") {
        plain.to_string()
    } else {
        raw.to_string()
    };
    stripped.replace('/', "\\")
}

fn normalize_shell_path(path: &std::path::Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    clean_shell_path(&resolved.to_string_lossy())
}

fn open_folder_and_select(path: &str) -> bool {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems};

    let wide_path = wide(path);
    unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let pidl = ILCreateFromPathW(PCWSTR(wide_path.as_ptr()));
        let ok = if pidl.is_null() {
            false
        } else {
            let result = SHOpenFolderAndSelectItems(pidl.cast_const(), None, 0);
            ILFree(Some(pidl.cast_const()));
            result.is_ok()
        };
        if com.is_ok() {
            CoUninitialize();
        }
        ok
    }
}

/// Put the file's picture on the clipboard.
pub fn shell_copy_image(hwnd: isize, path: &std::path::Path) {
    if let Ok(bytes) = std::fs::read(path) {
        crate::clipboard::write_image(HWND(hwnd as *mut std::ffi::c_void), &bytes);
    }
}

/// Reject network shares, device namespaces and cloud placeholders before
/// opening a file. Check ancestors from the drive root out to the selection.
pub fn local_file(path: &std::path::Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    use std::path::{Component, Prefix};
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    let Some(Component::Prefix(prefix)) = path.components().next() else { return false };
    let Prefix::Disk(letter) = prefix.kind() else { return false };
    if !path.is_absolute() {
        return false;
    }
    let root = [u16::from(letter), b':' as u16, b'\\' as u16, 0];
    // Local removable, fixed, optical and RAM drives only.
    if !matches!(unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) }, 2 | 3 | 5 | 6) {
        return false;
    }
    for part in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let Ok(meta) = std::fs::symlink_metadata(part) else { return false };
        if meta.file_attributes() & (0x400 | 0x1000 | 0x40000 | 0x400000) != 0
            || (part == path && !meta.is_file())
        {
            return false;
        }
    }
    true
}

/// Milliseconds on a monotonic clock that starts with the process.
pub fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Standard base64 with padding.
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * index) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// NUL-terminated UTF-16.
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn cursor_pos() -> Pos {
    let mut point = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut point);
    }
    Pos::new(point.x, point.y)
}

/// A top-level window and the process behind it. `hwnd` is kept as an integer
/// so the value can cross threads.
#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub created: u64,
    pub focus: isize,
    pub rule: myuri_core::hotkey::AppRule,
    /// Lowercase file name such as `notepad.exe`; empty when unknown.
    pub exe: String,
    pub class: String,
}

impl WindowInfo {
    pub fn handle(&self) -> HWND {
        HWND(self.hwnd as *mut c_void)
    }
}

pub struct Process {
    pub created: u64,
    pub exe: String,
    /// Runs at a higher integrity level than this process (elevated), or could
    /// not be inspected at all. Input injected by this process never reaches
    /// such a window.
    pub protected: bool,
}

pub fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid
}

pub fn class_name(hwnd: HWND) -> String {
    let mut buffer = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

pub fn root_window_at(pos: Pos) -> HWND {
    unsafe {
        let hwnd = WindowFromPoint(POINT { x: pos.x, y: pos.y });
        if hwnd.0.is_null() { hwnd } else { GetAncestor(hwnd, GA_ROOT) }
    }
}

pub fn inspect_process(pid: u32) -> Process {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return Process { created: 0, exe: String::new(), protected: true };
        };
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let exe = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
        .ok()
        .map(|_| String::from_utf16_lossy(&buffer[..len as usize]))
        .and_then(|path| path.rsplit('\\').next().map(str::to_lowercase))
        .unwrap_or_default();
        let mut birth = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let created = if GetProcessTimes(handle, &mut birth, &mut exit, &mut kernel, &mut user).is_ok() {
            (u64::from(birth.dwHighDateTime) << 32) | u64::from(birth.dwLowDateTime)
        } else {
            0
        };
        let protected = exe.is_empty() || created == 0
            || integrity_level(handle).is_none_or(|level| level >= 0x3000 || level > own_integrity());
        let _ = CloseHandle(handle);
        Process { created, exe, protected }
    }
}

fn gui_thread(hwnd: HWND) -> Option<GUITHREADINFO> {
    unsafe {
        let thread = GetWindowThreadProcessId(hwnd, None);
        if thread == 0 {
            return None;
        }
        let mut info = GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        GetGUIThreadInfo(thread, &mut info).ok()?;
        Some(info)
    }
}

pub fn focused(hwnd: HWND) -> Option<isize> {
    let focus = gui_thread(hwnd)?.hwndFocus;
    if focus.0.is_null() || unsafe { GetAncestor(focus, GA_ROOT) } != hwnd {
        return None;
    }
    Some(focus.0 as isize)
}

/// Only process and window metadata. This runs off the mouse hook.
pub fn describe_window(hwnd: HWND) -> Option<WindowInfo> {
    let pid = window_pid(hwnd);
    if pid == 0 {
        return None;
    }
    let process = inspect_process(pid);
    if process.protected {
        return None;
    }
    Some(WindowInfo {
        hwnd: hwnd.0 as isize,
        pid,
        created: process.created,
        exe: process.exe,
        class: class_name(hwnd),
        focus: 0,
        rule: Default::default(),
    })
}

impl WindowInfo {
    pub fn still_focused(&self) -> bool {
        let hwnd = self.handle();
        if unsafe { GetForegroundWindow() } != hwnd || window_pid(hwnd) != self.pid
            || focused(hwnd) != Some(self.focus)
        {
            return false;
        }
        let process = inspect_process(self.pid);
        let control = HWND(self.focus as _);
        if window_pid(control) != self.pid { return false; }
        let class = class_name(control).to_ascii_lowercase();
        let password = (class == "edit" || class.starts_with("richedit"))
            && unsafe { GetWindowLongW(control, GWL_STYLE) } & ES_PASSWORD != 0;
        !password && !process.protected && process.created == self.created && process.exe == self.exe
            && unsafe { GetForegroundWindow() } == hwnd && focused(hwnd) == Some(self.focus)
    }
}

/// Keyboard invocations belong with the caret or focused application, even
/// when the mouse has been left on another monitor.
pub fn keyboard_anchor(hwnd: HWND) -> Pos {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if let Some(info) = gui_thread(hwnd)
            && !info.hwndCaret.0.is_null()
            && GetAncestor(info.hwndCaret, GA_ROOT) == hwnd
        {
            let mut point = POINT { x: info.rcCaret.left, y: info.rcCaret.bottom };
            if ClientToScreen(info.hwndCaret, &mut point).as_bool()
                && MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) == monitor
            {
                return Pos::new(point.x, point.y);
            }
        }
        if let Some(mut area) = monitor_info(monitor).map(|info| info.rcMonitor) {
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_ok() {
                area.left = area.left.max(rect.left);
                area.right = area.right.min(rect.right);
                area.top = area.top.max(rect.top);
                area.bottom = area.bottom.min(rect.bottom);
            }
            if area.right > area.left && area.bottom > area.top {
                return Pos::new(area.left + (area.right-area.left)/2, area.top + (area.bottom-area.top)/3);
            }
        }
    }
    cursor_pos()
}

fn own_integrity() -> u32 {
    static LEVEL: OnceLock<u32> = OnceLock::new();
    // Medium integrity is the fallback: it errs towards leaving windows alone.
    *LEVEL.get_or_init(|| unsafe { integrity_level(GetCurrentProcess()).unwrap_or(0x2000) })
}

unsafe fn integrity_level(process: HANDLE) -> Option<u32> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
        // u64 storage keeps the pointer inside TOKEN_MANDATORY_LABEL aligned.
        let mut buffer = [0u64; 16];
        let mut len = 0;
        let result = GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buffer.as_mut_ptr().cast()),
            size_of_val(&buffer) as u32,
            &mut len,
        );
        let _ = CloseHandle(token);
        result.ok()?;
        let sid = (*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        (count > 0).then(|| *GetSidSubAuthority(sid, u32::from(count) - 1))
    }
}

/// A window that spans its whole monitor without being maximized: a game, a
/// video or a presentation. Maximized windows also span the monitor when the
/// taskbar auto-hides, which is why `IsZoomed` matters.
pub fn is_fullscreen(target: &WindowInfo) -> bool {
    let hwnd = target.handle();
    unsafe {
        if IsZoomed(hwnd).as_bool() {
            return false;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return false;
        }
        let Some(info) = monitor_info(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)) else {
            return false;
        };
        fullscreen_surface(rect, &info, &target.exe, &target.class, || GetWindowLongW(hwnd, GWL_STYLE) as u32)
    }
}

fn fullscreen_surface(
    rect: RECT,
    info: &MONITORINFO,
    exe: &str,
    class: &str,
    style: impl FnOnce() -> u32,
) -> bool {
    let m = info.rcMonitor;
    if rect.left > m.left || rect.top > m.top || rect.right < m.right || rect.bottom < m.bottom {
        return false;
    }
    // Codex can fill the work area without WS_MAXIMIZE on a display with
    // no reserved taskbar space. Only inspect the style for this candidate.
    if rect == info.rcWork && matches!(exe, "chatgpt.exe" | "codex.exe") && class == "Chrome_WidgetWin_1" {
        return style() & (WS_THICKFRAME.0 | WS_POPUP.0) != WS_THICKFRAME.0;
    }
    true
}

fn monitor_info(monitor: windows::Win32::Graphics::Gdi::HMONITOR) -> Option<MONITORINFO> {
    let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(monitor, &mut info).as_bool().then_some(info) }
}

/// Work area (monitor minus taskbar) of the monitor nearest to `pos`.
pub fn work_area_at(pos: Pos) -> Option<RECT> {
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: pos.x, y: pos.y }, MONITOR_DEFAULTTONEAREST);
        monitor_info(monitor).map(|info| info.rcWork)
    }
}

/// Games that take over the mouse hide the cursor; nothing can be pointed at.
pub fn cursor_hidden() -> bool {
    let mut info = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
    unsafe { GetCursorInfo(&mut info).is_ok() && info.flags.0 == 0 }
}

/// Scale factor of the monitor at `pos`: 1.0 at 100%, 1.25 at 125%.
pub fn scale_at(pos: Pos) -> f32 {
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: pos.x, y: pos.y }, MONITOR_DEFAULTTONEAREST);
        let (mut x, mut y) = (96, 96);
        match GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) {
            Ok(()) => x as f32 / 96.0,
            Err(_) => 1.0,
        }
    }
}

/// A window that exists only to receive messages on the calling thread.
pub fn message_window(
    class: windows::core::PCWSTR,
    procedure: unsafe extern "system" fn(
        HWND,
        u32,
        windows::Win32::Foundation::WPARAM,
        windows::Win32::Foundation::LPARAM,
    ) -> windows::Win32::Foundation::LRESULT,
) -> HWND {
    use windows::Win32::Foundation::HINSTANCE;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, HMENU, HWND_MESSAGE, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE,
        WNDCLASSW,
    };
    unsafe {
        let info =
            WNDCLASSW { lpfnWndProc: Some(procedure), lpszClassName: class, ..Default::default() };
        RegisterClassW(&info);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            class,
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            HMENU::default(),
            HINSTANCE::default(),
            None,
        )
        .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_filling_the_work_area_is_not_a_fullscreen_presentation() {
        let screen = RECT { left: -1920, top: 0, right: 0, bottom: 1080 };
        let mut info = MONITORINFO { rcMonitor: screen, rcWork: screen, ..Default::default() };
        let class = "Chrome_WidgetWin_1";
        let frame = WS_THICKFRAME.0;
        for exe in ["chatgpt.exe", "codex.exe"] {
            assert!(!fullscreen_surface(screen, &info, exe, class, || frame));
            assert!(fullscreen_surface(screen, &info, exe, class, || 0));
            assert!(fullscreen_surface(screen, &info, exe, class, || frame | WS_POPUP.0));
        }
        assert!(fullscreen_surface(screen, &info, "chrome.exe", class, || frame));
        assert!(fullscreen_surface(screen, &info, "codex.exe", "Other", || frame));
        info.rcWork.bottom -= 48;
        assert!(fullscreen_surface(screen, &info, "chatgpt.exe", class, || frame));
        assert!(!fullscreen_surface(info.rcWork, &info, "chatgpt.exe", class, || frame));
    }

    #[test]
    fn clean_shell_path_strips_verbatim_prefixes_and_preserves_spaces() {
        assert_eq!(
            clean_shell_path(r"\\?\C:\Users\Alice Smith\Pictures\Myuri\a b.png"),
            r"C:\Users\Alice Smith\Pictures\Myuri\a b.png"
        );
        assert_eq!(
            clean_shell_path(r"\\?\UNC\files\shared folder\image 1.png"),
            r"\\files\shared folder\image 1.png"
        );
        assert_eq!(
            clean_shell_path("C:/My Folder/sub dir/file.wav"),
            r"C:\My Folder\sub dir\file.wav"
        );
    }
}
