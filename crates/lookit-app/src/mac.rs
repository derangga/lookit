//! The little of AppKit the HUD needs that Rune does not offer. All in AppKit's
//! screen coordinates, which are the config's: points from the primary
//! display's bottom-left, y up.

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSApplication, NSEvent, NSScreen, NSWindow, NSWorkspace};
use objc2_foundation::NSString;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Default)]
pub struct Screens {
    /// Each display's work area, the primary's first.
    pub work: Vec<Rect>,
    pub primary_height: f64,
}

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

pub fn redraw_shadow(window_number: u32) {
    if let Some(window) = window(window_number) {
        window.invalidateShadow();
    }
}

fn window(number: u32) -> Option<Retained<NSWindow>> {
    let app = NSApplication::sharedApplication(MainThreadMarker::new()?);
    app.windowWithWindowNumber(number as isize)
}

pub fn installed(bundle_id: &str) -> bool {
    NSWorkspace::sharedWorkspace()
        .URLForApplicationWithBundleIdentifier(&NSString::from_str(bundle_id))
        .is_some()
}
