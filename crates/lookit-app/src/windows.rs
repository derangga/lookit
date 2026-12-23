//! The little of Win32 the HUD needs that Rune does not offer. In the config's
//! coordinates: points from the primary display's bottom-left, y up. A point is
//! the primary display's, because that is the scale Rune places a window by.
//!
//! shortcut: on a second display with another scale, the HUD's bottom edge moves
//! when the preview is shown or hidden. Place it in pixels if that bites.

use std::mem::size_of;
use std::path::PathBuf;

use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint,
};
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CWPSTRUCT, CallNextHookEx, GetClassNameW, GetCursorPos, SetWindowDisplayAffinity,
    SetWindowsHookExW, WDA_EXCLUDEFROMCAPTURE, WH_CALLWNDPROC, WM_WINDOWPOSCHANGING,
};
use windows_sys::core::{BOOL, w};

use crate::hud::{Rect, Screens};

fn primary() -> HMONITOR {
    // SAFETY: takes any point. The primary display holds the origin.
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
}

fn info(monitor: HMONITOR) -> Option<MONITORINFO> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `cbSize` is the struct's size.
    (unsafe { GetMonitorInfoW(monitor, &mut info) } != 0).then_some(info)
}

/// The primary display's pixels per point, and its height in points.
fn primary_metrics() -> (f64, f64) {
    let (mut x, mut y) = (0, 0);
    // SAFETY: valid out-parameters.
    let read = unsafe { GetDpiForMonitor(primary(), MDT_EFFECTIVE_DPI, &mut x, &mut y) } >= 0;
    let scale = if read && x > 0 {
        f64::from(x) / 96.0
    } else {
        1.0
    };
    let pixels = info(primary()).map_or(0, |i| i.rcMonitor.bottom - i.rcMonitor.top);
    (scale, f64::from(pixels) / scale)
}

pub fn screens() -> Screens {
    unsafe extern "system" fn add(m: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
        // SAFETY: the vector below, which outlives the call.
        unsafe { (*(list as *mut Vec<HMONITOR>)).push(m) };
        1
    }
    let mut monitors: Vec<HMONITOR> = Vec::new();
    let list = &raw mut monitors as LPARAM;
    // SAFETY: `add` only runs during the call.
    unsafe { EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(add), list) };
    let first = primary();
    monitors.sort_by_key(|&monitor| monitor != first);
    let (scale, primary_height) = primary_metrics();
    Screens {
        work: monitors
            .into_iter()
            .filter_map(info)
            .map(|info| work_area(info.rcWork, scale, primary_height))
            .collect(),
        primary_height,
    }
}

fn work_area(pixels: RECT, scale: f64, primary_height: f64) -> Rect {
    let point = |v: i32| f64::from(v) / scale;
    Rect {
        x: point(pixels.left),
        y: primary_height - point(pixels.bottom),
        width: point(pixels.right - pixels.left),
        height: point(pixels.bottom - pixels.top),
    }
}

pub fn pointer() -> (f64, f64) {
    let mut at = POINT::default();
    // SAFETY: `at` is a valid out-parameter.
    unsafe { GetCursorPos(&mut at) };
    let (scale, height) = primary_metrics();
    (f64::from(at.x) / scale, height - f64::from(at.y) / scale)
}

/// Rune gives a window no number here, and Windows no shadow to redraw.
pub fn dress(_: u32) {}
pub fn redraw_shadow(_: u32) {}

/// Rune excludes the HUD's own window, tooltips included, but a menu is a window
/// of its own that Windows opens. This excludes each one just before it shows.
///
/// False when that is impossible. Before Windows 10 2004 an excluded window is
/// recorded as a black box, so there the HUD must not show at all.
pub fn hide_popups_from_capture() -> bool {
    unsafe extern "system" fn exclude(code: i32, wide: WPARAM, long: LPARAM) -> LRESULT {
        const MENU: &str = "#32768";
        // SAFETY: Windows passes this hook a CWPSTRUCT when `code` is not
        // negative, and the class name's length is the buffer's.
        unsafe {
            if code >= 0 {
                let sent = &*(long as *const CWPSTRUCT);
                if sent.message == WM_WINDOWPOSCHANGING {
                    let mut class = [0; 16];
                    let length = GetClassNameW(sent.hwnd, class.as_mut_ptr(), 16);
                    if class[..length.max(0) as usize]
                        .iter()
                        .copied()
                        .eq(MENU.encode_utf16())
                    {
                        SetWindowDisplayAffinity(sent.hwnd, WDA_EXCLUDEFROMCAPTURE);
                    }
                }
            }
            CallNextHookEx(std::ptr::null_mut(), code, wide, long)
        }
    }
    let mut version = OSVERSIONINFOW {
        dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
        ..Default::default()
    };
    // SAFETY: the size is the struct's. The hook is this thread's only, needs no
    // module, and stays for the life of the app.
    unsafe {
        RtlGetVersion(&mut version);
        version.dwBuildNumber >= 19041
            && !SetWindowsHookExW(
                WH_CALLWNDPROC,
                Some(exclude),
                std::ptr::null_mut(),
                GetCurrentThreadId(),
            )
            .is_null()
    }
}

/// Where OBS's installer says it is.
fn obs() -> Option<PathBuf> {
    let mut path = [0u16; 1024];
    let mut bytes = size_of_val(&path) as u32;
    // SAFETY: `bytes` is the buffer's size.
    let error = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SOFTWARE\\OBS Studio"),
            std::ptr::null(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            path.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    let end = path.iter().position(|&c| c == 0)?;
    let exe = PathBuf::from(String::from_utf16_lossy(&path[..end])).join("bin\\64bit\\obs64.exe");
    (error == 0 && exe.is_file()).then_some(exe)
}

pub fn obs_installed() -> bool {
    obs().is_some()
}

pub fn open_obs() -> std::io::Result<()> {
    let exe = obs().ok_or(std::io::ErrorKind::NotFound)?;
    // It looks for its files from its own folder.
    let folder = exe.parent().map(PathBuf::from).unwrap_or_default();
    std::process::Command::new(&exe)
        .current_dir(folder)
        .spawn()?;
    Ok(())
}

/// Notepad, because nothing may be set to open a .json.
pub fn edit(file: PathBuf) -> std::io::Result<()> {
    std::process::Command::new("notepad").arg(file).spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, EndMenu, FindWindowW,
        GetWindowDisplayAffinity, IsWindowVisible, MF_STRING, SetForegroundWindow, SetTimer,
        TPM_RETURNCMD, TrackPopupMenu, WS_POPUP, WS_VISIBLE,
    };

    use super::*;

    #[test]
    fn work_areas_are_points_from_the_bottom_left() {
        let pixels = RECT {
            left: 0,
            top: 0,
            right: 2880,
            bottom: 1740,
        };
        let area = work_area(pixels, 1.5, 1200.0);
        assert_eq!((area.x, area.y), (0.0, 40.0), "above the taskbar");
        assert_eq!((area.width, area.height), (1920.0, 1160.0));
    }

    /// Opens a real menu and asks Windows whether it is excluded.
    #[test]
    #[ignore = "needs a desktop"]
    fn live_menus_are_excluded_from_capture() {
        use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
        static SEEN: AtomicU32 = AtomicU32::new(u32::MAX);
        unsafe extern "system" fn look(
            _: windows_sys::Win32::Foundation::HWND,
            _: u32,
            _: usize,
            _: u32,
        ) {
            // SAFETY: plain queries on a window of this thread.
            unsafe {
                let menu = FindWindowW(w!("#32768"), std::ptr::null());
                let mut affinity = u32::MAX;
                if !menu.is_null()
                    && IsWindowVisible(menu) != 0
                    && GetWindowDisplayAffinity(menu, &mut affinity) != 0
                {
                    SEEN.store(affinity, SeqCst);
                    EndMenu();
                }
            }
        }
        assert!(hide_popups_from_capture());
        // SAFETY: windows and a menu of this thread, gone with the process.
        unsafe {
            let null = std::ptr::null_mut();
            let style = WS_POPUP | WS_VISIBLE;
            let name = w!("STATIC");
            let window = CreateWindowExW(
                0,
                name,
                name,
                style,
                50,
                50,
                80,
                80,
                null,
                null,
                null,
                std::ptr::null(),
            );
            assert!(!window.is_null());
            SetForegroundWindow(window);
            let menu = CreatePopupMenu();
            AppendMenuW(menu, MF_STRING, 1, w!("One"));
            SetTimer(null, 0, 100, Some(look));
            TrackPopupMenu(menu, TPM_RETURNCMD, 60, 60, 0, window, std::ptr::null());
        }
        assert_eq!(SEEN.load(SeqCst), WDA_EXCLUDEFROMCAPTURE);
    }
}
