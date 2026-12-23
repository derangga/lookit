//! Win32: all coordinates are physical pixels, origin top-left of the primary
//! display. Every read is made per-monitor DPI aware, or Windows would answer
//! in scaled units.

use std::ffi::c_void;
use std::mem::size_of;

use lookit_core::{CaptureRect, Pointer, ScreenPoint, SourceSize, map_cursor};
use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    ClientToScreen, DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW,
    HDC, HMONITOR, MONITORINFOEXW,
};
use windows_sys::Win32::System::ProcessStatus::K32GetProcessImageFileNameW;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    GetWindowDpiAwarenessContext, SetThreadDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EDD_GET_DEVICE_INTERFACE_NAME, EnumWindows, FindWindowExW, GWL_EXSTYLE, GWL_STYLE,
    GetClassNameW, GetClientRect, GetCursorPos, GetWindowLongW, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, WS_CHILD,
    WS_EX_TOOLWINDOW,
};
use windows_sys::core::BOOL;

use super::{SourceGone, TargetError, Tracker};
use crate::capture::{CaptureSource, WinArea, WinWindow};

pub struct WinTracker;

/// Handles are kept as numbers: the session may move between threads.
#[derive(Clone, Copy, Debug)]
pub enum WinBound {
    /// Windows reuses handles, so `owner` is who must still own it.
    Window {
        handle: isize,
        owner: u32,
        area: WinArea,
    },
    /// Handles change when displays do, so `device` must still be its name.
    Monitor { handle: isize, device: [u16; 32] },
}

impl Tracker for WinTracker {
    type Bound = WinBound;

    fn bind(&self, source: &CaptureSource, size: SourceSize) -> Result<WinBound, TargetError> {
        let _aware = Aware::per_monitor();
        find(source)
            .filter(|bound| {
                rect_now(bound).is_ok_and(|rect| rect.is_some_and(|rect| rect.matches(size)))
            })
            .ok_or(TargetError::SourceNotFound)
    }

    fn sample(&self, bound: &WinBound) -> Result<Pointer, SourceGone> {
        let _aware = Aware::per_monitor();
        // Minimised, or an unreadable cursor: hold the shot, it is not gone.
        Ok(match (rect_now(bound)?, cursor()) {
            (Some(rect), Some(cursor)) => map_cursor(cursor, rect),
            _ => Pointer::Outside,
        })
    }
}

/// Sets how Windows scales what this thread reads, until dropped.
struct Aware(DPI_AWARENESS_CONTEXT);

impl Aware {
    fn per_monitor() -> Self {
        Self::like(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    }

    fn like(context: DPI_AWARENESS_CONTEXT) -> Self {
        // SAFETY: takes any context, and returns null for one it refuses.
        Self(unsafe { SetThreadDpiAwarenessContext(context) })
    }
}

impl Drop for Aware {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the context this thread had before.
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }
}

fn find(source: &CaptureSource) -> Option<WinBound> {
    match source {
        CaptureSource::WinWindow(wanted) => find_window(wanted).map(|window| WinBound::Window {
            handle: window as isize,
            owner: owner(window),
            area: wanted.area,
        }),
        CaptureSource::WinMonitor(id) => {
            let named = || monitors().into_iter().map(|m| (m, monitor_info(m)));
            // OBS falls back to the device name, as older versions saved that.
            named()
                .find(|(_, info)| info.is_some_and(|i| interface_name(&i).as_ref() == Some(&id.0)))
                .or_else(|| {
                    named().find(|(_, info)| info.is_some_and(|i| text(&i.szDevice) == id.0))
                })
                .and_then(|(monitor, info)| {
                    Some(WinBound::Monitor {
                        handle: monitor as isize,
                        device: info?.szDevice,
                    })
                })
        }
        CaptureSource::MacWindow(_) | CaptureSource::MacDisplay(_) => None,
    }
}

/// Where a source is right now. `None` while it is there but not showing.
fn rect_now(bound: &WinBound) -> Result<Option<CaptureRect>, SourceGone> {
    match *bound {
        WinBound::Window {
            handle,
            owner: expected,
            area,
        } => {
            let window = handle as HWND;
            // SAFETY: takes any value, live or not.
            if unsafe { IsWindow(window) } == 0 || owner(window) != expected {
                return Err(SourceGone);
            }
            // SAFETY: as above.
            if unsafe { IsIconic(window) } != 0 {
                return Ok(None);
            }
            Ok(window_rect(window, area))
        }
        WinBound::Monitor { handle, device } => {
            let info = monitor_info(handle as HMONITOR)
                .filter(|info| info.szDevice == device)
                .ok_or(SourceGone)?;
            Ok(rect(info.monitorInfo.rcMonitor, 1.0))
        }
    }
}

fn rect(r: RECT, scale: f64) -> Option<CaptureRect> {
    CaptureRect::new(
        f64::from(r.left),
        f64::from(r.top),
        f64::from(r.right) - f64::from(r.left),
        f64::from(r.bottom) - f64::from(r.top),
        scale,
    )
}

fn window_rect(window: HWND, area: WinArea) -> Option<CaptureRect> {
    if area == WinArea::Frame {
        let mut frame = RECT::default();
        // Not GetWindowRect: that includes the invisible resize borders.
        return attribute(window, DWMWA_EXTENDED_FRAME_BOUNDS, &mut frame)
            .then(|| rect(frame, 1.0))?;
    }
    let client = client_size(window)?;
    let mut origin = POINT::default();
    // SAFETY: `origin` is a valid out-parameter.
    if unsafe { ClientToScreen(window, &mut origin) } == 0 {
        return None;
    }
    let scale = match area {
        // BitBlt copies what the window drew, before Windows scales it up for a
        // window that is not DPI aware.
        WinArea::Drawn => {
            // SAFETY: takes any window.
            let own = unsafe { GetWindowDpiAwarenessContext(window) };
            let _like_window = Aware::like(own);
            f64::from(client_size(window)?.0) / f64::from(client.0)
        }
        _ => 1.0,
    };
    let bounds = RECT {
        left: origin.x,
        top: origin.y,
        right: origin.x + client.0,
        bottom: origin.y + client.1,
    };
    rect(bounds, scale)
}

/// `None` when empty.
fn client_size(window: HWND) -> Option<(i32, i32)> {
    let mut client = RECT::default();
    // SAFETY: `client` is a valid out-parameter.
    let read = unsafe { GetClientRect(window, &mut client) } != 0;
    (read && client.right > 0 && client.bottom > 0).then_some((client.right, client.bottom))
}

fn attribute<T>(window: HWND, which: i32, value: &mut T) -> bool {
    let out: *mut T = value;
    // SAFETY: `out` is as large as it is said to be.
    unsafe { DwmGetWindowAttribute(window, which as u32, out.cast(), size_of::<T>() as u32) >= 0 }
}

/// The window OBS picks: the first best match, in OBS's own search order, which
/// differs between its two capture methods.
fn find_window(wanted: &WinWindow) -> Option<HWND> {
    let windows = match wanted.area {
        WinArea::Drawn => desktop_children(),
        WinArea::Client | WinArea::Frame => top_level_windows(),
    };
    windows
        .into_iter()
        .filter_map(|window| {
            let exe = exe_name(window)?;
            let rating = wanted.rating(&title(window), &class(window), &exe)?;
            Some((rating, window))
        })
        .min_by_key(|(rating, _)| *rating)
        .map(|(_, window)| window)
}

fn top_level_windows() -> Vec<HWND> {
    unsafe extern "system" fn add(window: HWND, list: LPARAM) -> BOOL {
        // SAFETY: the vector below, which outlives the call.
        unsafe { (*(list as *mut Vec<HWND>)).push(window) };
        1
    }
    let mut windows: Vec<HWND> = Vec::new();
    // SAFETY: `add` only runs during the call.
    unsafe { EnumWindows(Some(add), &raw mut windows as LPARAM) };
    windows.retain(|&window| is_candidate(window) && !is_cloaked(window));
    windows
}

fn desktop_children() -> Vec<HWND> {
    children(std::ptr::null_mut())
        .into_iter()
        .filter(|&window| is_candidate(window))
        .map(|window| {
            // A UWP window is a frame around another process's content.
            let framed = matches!(
                class(window).as_str(),
                "ApplicationFrameWindow" | "WinUIDesktopWin32WindowClass"
            );
            let host = owner(window);
            let content = || children(window).into_iter().find(|&c| owner(c) != host);
            framed.then(content).flatten().unwrap_or(window)
        })
        .collect()
}

/// Bounded, because windows may be reordered under the walk.
fn children(parent: HWND) -> Vec<HWND> {
    let none = std::ptr::null();
    // SAFETY: a null parent is the desktop, and null names match anything.
    let next = |after| unsafe { FindWindowExW(parent, after, none, none) };
    let first = Some(next(std::ptr::null_mut())).filter(|w| !w.is_null());
    std::iter::successors(first, |&w| Some(next(w)).filter(|w| !w.is_null()))
        .take(10_000)
        .collect()
}

fn is_candidate(window: HWND) -> bool {
    // SAFETY: both take any window.
    let (visible, style, extended) = unsafe {
        (
            IsWindowVisible(window) != 0,
            GetWindowLongW(window, GWL_STYLE) as u32,
            GetWindowLongW(window, GWL_EXSTYLE) as u32,
        )
    };
    visible && extended & WS_EX_TOOLWINDOW == 0 && style & WS_CHILD == 0
}

fn is_cloaked(window: HWND) -> bool {
    let mut cloaked = 0u32;
    attribute(window, DWMWA_CLOAKED, &mut cloaked) && cloaked != 0
}

fn owner(window: HWND) -> u32 {
    let mut id = 0;
    // SAFETY: `id` is a valid out-parameter.
    unsafe { GetWindowThreadProcessId(window, &mut id) };
    id
}

/// `None` for our own windows, which OBS's equivalent also skips. A process it
/// may not open is "unknown", as in OBS.
fn exe_name(window: HWND) -> Option<String> {
    let id = owner(window);
    // SAFETY: the handle is closed below, and the length is the buffer's.
    unsafe {
        if id == GetCurrentProcessId() {
            return None;
        }
        let mut path = [0; 1024];
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id);
        if !process.is_null() {
            K32GetProcessImageFileNameW(process, path.as_mut_ptr(), path.len() as u32);
            CloseHandle(process);
        }
        let path = text(&path);
        let name = path.rsplit_once('\\').map(|(_, name)| name.to_owned());
        Some(name.unwrap_or_else(|| "unknown".into()))
    }
}

fn title(window: HWND) -> String {
    // SAFETY: the length is the buffer's.
    unsafe {
        let length = GetWindowTextLengthW(window).max(0);
        let mut buffer = vec![0; length as usize + 1];
        GetWindowTextW(window, buffer.as_mut_ptr(), length + 1);
        text(&buffer)
    }
}

fn class(window: HWND) -> String {
    let mut buffer = [0; 256];
    // SAFETY: the length is the buffer's.
    unsafe { GetClassNameW(window, buffer.as_mut_ptr(), buffer.len() as i32) };
    text(&buffer)
}

/// Up to the terminator.
fn text(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

fn monitors() -> Vec<HMONITOR> {
    unsafe extern "system" fn add(monitor: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
        // SAFETY: the vector below, which outlives the call.
        unsafe { (*(list as *mut Vec<HMONITOR>)).push(monitor) };
        1
    }
    let mut monitors: Vec<HMONITOR> = Vec::new();
    let list = &raw mut monitors as LPARAM;
    // SAFETY: `add` only runs during the call.
    unsafe { EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(add), list) };
    monitors
}

/// `None` once the monitor is gone.
fn monitor_info(monitor: HMONITOR) -> Option<MONITORINFOEXW> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let out: *mut MONITORINFOEXW = &mut info;
    // SAFETY: `cbSize` says it is the longer struct.
    (unsafe { GetMonitorInfoW(monitor, out.cast()) } != 0).then_some(info)
}

/// What OBS saves as `monitor_id`.
fn interface_name(info: &MONITORINFOEXW) -> Option<String> {
    let mut device = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    let adapter = info.szDevice.as_ptr();
    // SAFETY: a terminated name, and `cb` is the struct's size.
    let found =
        unsafe { EnumDisplayDevicesW(adapter, 0, &mut device, EDD_GET_DEVICE_INTERFACE_NAME) };
    (found != 0).then(|| text(&device.DeviceID))
}

fn cursor() -> Option<ScreenPoint> {
    let mut point = POINT::default();
    // SAFETY: `point` is a valid out-parameter.
    (unsafe { GetCursorPos(&mut point) } != 0).then(|| ScreenPoint {
        x: f64::from(point.x),
        y: f64::from(point.y),
    })
}

/// Only tells "OBS is not running" apart from "its server is off".
pub(crate) fn obs_is_running() -> bool {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: `dwSize` is the struct's size, and the snapshot is closed below.
    unsafe {
        let all: *mut c_void = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if all == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut more = Process32FirstW(all, &mut entry) != 0;
        let mut found = false;
        while more && !found {
            found = text(&entry.szExeFile).eq_ignore_ascii_case("obs64.exe");
            more = Process32NextW(all, &mut entry) != 0;
        }
        CloseHandle(all);
        found
    }
}

#[cfg(test)]
mod tests {
    use lookit_core::SourcePoint;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_MINIMIZE, SetCursorPos, ShowWindow};

    use super::*;
    use crate::capture::{MonitorId, WinPriority};

    #[test]
    fn a_dead_handle_is_gone() {
        let window = WinBound::Window {
            handle: 0x7fff_fff0,
            owner: 1,
            area: WinArea::Client,
        };
        let monitor = WinBound::Monitor {
            handle: 0x7fff_fff0,
            device: [0; 32],
        };
        for bound in [window, monitor] {
            assert_eq!(WinTracker.sample(&bound), Err(SourceGone));
        }
    }

    fn put_cursor(x: f64, y: f64) {
        let _aware = Aware::per_monitor();
        // SAFETY: takes any point.
        assert_ne!(unsafe { SetCursorPos(x as i32, y as i32) }, 0);
    }

    fn follows_the_cursor(bound: &WinBound, rect: CaptureRect) {
        put_cursor(rect.x + 40.0, rect.y + 30.0);
        let at = |x: f64, y: f64| {
            Ok(Pointer::Inside(SourcePoint {
                x: x * rect.scale,
                y: y * rect.scale,
            }))
        };
        assert_eq!(WinTracker.sample(bound), at(40.0, 30.0));
    }

    fn wrong(size: SourceSize) -> SourceSize {
        SourceSize {
            width: size.width / 2.0,
            ..size
        }
    }

    // The live tests move the cursor and open a window of their own.

    #[test]
    #[ignore = "needs a desktop"]
    fn live_monitors() {
        let _aware = Aware::per_monitor();
        let all = monitors();
        assert!(!all.is_empty());
        for monitor in all {
            let info = monitor_info(monitor).unwrap();
            let rect = rect(info.monitorInfo.rcMonitor, 1.0).unwrap();
            println!("{:?} {rect:?}", interface_name(&info));
            let names = interface_name(&info)
                .into_iter()
                .chain([text(&info.szDevice)]);
            for name in names {
                let source = CaptureSource::WinMonitor(MonitorId(name));
                let size = rect.source_size();
                assert_eq!(
                    WinTracker.bind(&source, wrong(size)).unwrap_err(),
                    TargetError::SourceNotFound
                );
                follows_the_cursor(&WinTracker.bind(&source, size).unwrap(), rect);
            }
        }
    }

    #[test]
    #[ignore = "needs a desktop"]
    fn live_window() {
        let mut app = std::process::Command::new("charmap.exe").spawn().unwrap();
        let _aware = Aware::per_monitor();
        let window = (0..100)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(100));
                let mut all = top_level_windows().into_iter();
                all.find(|&w| owner(w) == app.id() && client_size(w).is_some())
            })
            .expect("a window");
        std::thread::sleep(std::time::Duration::from_secs(1));

        for area in [WinArea::Client, WinArea::Frame, WinArea::Drawn] {
            let rect = window_rect(window, area).unwrap();
            println!("{area:?} {rect:?}");
            let source = CaptureSource::WinWindow(WinWindow {
                title: title(window),
                class: class(window),
                exe: exe_name(window).unwrap(),
                priority: WinPriority::Exe,
                area,
            });
            let size = rect.source_size();
            assert!(WinTracker.bind(&source, wrong(size)).is_err());
            let bound = WinTracker.bind(&source, size).unwrap();
            follows_the_cursor(&bound, rect);
            put_cursor(rect.x - 20.0, rect.y - 20.0);
            assert_eq!(WinTracker.sample(&bound), Ok(Pointer::Outside));
        }

        let client = window_rect(window, WinArea::Client).unwrap();
        let frame = window_rect(window, WinArea::Frame).unwrap();
        assert!(frame.height > client.height, "the title bar");

        let bound = WinBound::Window {
            handle: window as isize,
            owner: app.id(),
            area: WinArea::Client,
        };
        // SAFETY: a live window.
        unsafe { ShowWindow(window, SW_MINIMIZE) };
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert_eq!(WinTracker.sample(&bound), Ok(Pointer::Outside), "minimised");
        app.kill().unwrap();
        app.wait().unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert_eq!(WinTracker.sample(&bound), Err(SourceGone), "closed");
    }
}
