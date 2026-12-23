//! The little of AppKit the HUD needs that Rune does not offer. All in AppKit's
//! screen coordinates, which are the config's: points from the primary
//! display's bottom-left, y up.

use std::path::PathBuf;
use std::process::Command;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSApplication, NSEvent, NSScreen, NSStatusWindowLevel, NSWindow, NSWindowSharingType,
    NSWorkspace,
};
use objc2_core_foundation::{
    CFRunLoop, CFRunLoopActivity, CFRunLoopObserver, kCFRunLoopCommonModes,
};
use objc2_foundation::NSString;

use crate::hud::{Rect, Screens};

const OBS: &str = "com.obsproject.obs-studio";

/// Empty off the main thread.
pub fn screens() -> Screens {
    let Some(main) = MainThreadMarker::new() else {
        return Screens::default();
    };
    let screens = NSScreen::screens(main);
    Screens {
        work: screens
            .iter()
            .map(|screen| {
                let area = screen.visibleFrame();
                Rect {
                    x: area.origin.x,
                    y: area.origin.y,
                    width: area.size.width,
                    height: area.size.height,
                }
            })
            .collect(),
        primary_height: screens.iter().next().map_or(0.0, |s| s.frame().size.height),
    }
}

/// The pointer, wherever it is: unlike a drag's own coordinates it does not
/// move with the HUD being dragged.
pub fn pointer() -> (f64, f64) {
    let at = NSEvent::mouseLocation();
    (at.x, at.y)
}

/// Rune leaves a window without one.
pub fn dress(window_number: u32) {
    if let Some(window) = window(window_number) {
        window.setHasShadow(true);
    }
}

/// Rune excludes the HUD's own window, but its menus and tooltips are windows
/// AppKit opens, and a recording would show them. AppKit announces neither, so
/// this looks before each time the run loop sleeps, ahead of Core Animation
/// drawing what is new. Common modes, because a menu runs in its own.
///
/// False when it could not be set up, and then the HUD must not show.
pub fn hide_popups_from_capture() -> bool {
    let (Some(main), Some(run_loop)) = (MainThreadMarker::new(), CFRunLoop::main()) else {
        return false;
    };
    let app = NSApplication::sharedApplication(main);
    let hide = RcBlock::new(move |_: *mut CFRunLoopObserver, _: CFRunLoopActivity| {
        for window in app.windows() {
            // The HUD and the menu bar icon are at this level. The icon may show.
            if window.level() != NSStatusWindowLevel
                && window.sharingType() != NSWindowSharingType::None
            {
                window.setSharingType(NSWindowSharingType::None);
            }
        }
    });
    let before = CFRunLoopActivity::BeforeWaiting.0;
    // SAFETY: the default allocator, a block that is copied, and a constant.
    unsafe {
        let observer = CFRunLoopObserver::with_handler(None, before, true, 0, Some(&hide));
        run_loop.add_observer(observer.as_deref(), kCFRunLoopCommonModes);
        observer.is_some()
    }
}

pub fn redraw_shadow(window_number: u32) {
    if let Some(window) = window(window_number) {
        window.invalidateShadow();
    }
}

fn window(number: u32) -> Option<Retained<NSWindow>> {
    let app = NSApplication::sharedApplication(MainThreadMarker::new()?);
    app.windowWithWindowNumber(number as isize)
}

pub fn obs_installed() -> bool {
    NSWorkspace::sharedWorkspace()
        .URLForApplicationWithBundleIdentifier(&NSString::from_str(OBS))
        .is_some()
}

// Both are waited for, so no zombie is left behind.
pub fn open_obs() -> std::io::Result<()> {
    Command::new("open").args(["-b", OBS]).status().map(drop)
}

pub fn edit(file: PathBuf) -> std::io::Result<()> {
    Command::new("open").arg(file).status().map(drop)
}
