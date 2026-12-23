//! CoreGraphics: all coordinates are global points, origin top-left. Needs no
//! permission and no main thread (so no NSScreen).

use std::ptr::NonNull;

use lookit_core::{CaptureRect, Pointer, ScreenPoint, SourceSize, map_cursor};
use objc2_core_foundation::{
    CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType, CFUUID, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGError, CGEvent,
    CGGetActiveDisplayList, CGMainDisplayID, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGWindowBounds, kCGWindowOwnerPID,
};

use super::{SourceGone, TargetError, Tracker};
use crate::capture::{CaptureSource, DisplayUuid, WindowId};

type WindowInfo = CFDictionary<CFString, CFType>;

pub struct MacTracker;

#[derive(Debug)]
pub struct MacBound {
    source: CaptureSource,
    /// macOS reuses window ids, so this is who must still own it. `None` for a
    /// display.
    owner: Option<i32>,
}

/// Where a source is right now.
#[derive(Clone, Copy)]
struct Located {
    rect: CaptureRect,
    owner: Option<i32>,
}

#[derive(Clone, Copy)]
struct Display {
    bounds: CGRect,
    scale: f64,
}

impl Display {
    /// The scale comes from the mode: a "more space" mode renders above the
    /// panel's native size, and the rendered size is what OBS is handed.
    fn new(bounds: CGRect, point_width: usize, pixel_width: usize) -> Option<Self> {
        (point_width > 0 && pixel_width > 0).then(|| Self {
            bounds,
            scale: pixel_width as f64 / point_width as f64,
        })
    }
}

impl Tracker for MacTracker {
    type Bound = MacBound;

    fn bind(&self, source: &CaptureSource, size: SourceSize) -> Result<MacBound, TargetError> {
        bind_found(source, locate(source), size)
    }

    fn sample(&self, bound: &MacBound) -> Result<Pointer, SourceGone> {
        sample_found(bound, locate(&bound.source), cursor())
    }
}

fn bind_found(
    source: &CaptureSource,
    found: Option<Located>,
    size: SourceSize,
) -> Result<MacBound, TargetError> {
    found
        .filter(|found| found.rect.matches(size))
        .map(|found| MacBound {
            source: source.clone(),
            owner: found.owner,
        })
        .ok_or(TargetError::SourceNotFound)
}

fn sample_found(
    bound: &MacBound,
    found: Option<Located>,
    cursor: Option<ScreenPoint>,
) -> Result<Pointer, SourceGone> {
    let found = found
        .filter(|found| found.owner == bound.owner)
        .ok_or(SourceGone)?;
    // An unreadable cursor holds the shot: the source is not gone.
    Ok(cursor.map_or(Pointer::Outside, |cursor| map_cursor(cursor, found.rect)))
}

fn locate(source: &CaptureSource) -> Option<Located> {
    match source {
        CaptureSource::MacWindow(id) => locate_window(*id),
        CaptureSource::MacDisplay(uuid) => locate_display(uuid),
        CaptureSource::WinWindow(_) | CaptureSource::WinMonitor(_) => None,
    }
}

fn locate_window(id: WindowId) -> Option<Located> {
    let (bounds, owner) = parse_window(&*window_info(id)?)?;
    let displays: Vec<_> = active_displays().into_iter().filter_map(display).collect();
    let on = display_holding(bounds, &displays).or_else(|| display(CGMainDisplayID()))?;
    Some(Located {
        rect: rect(bounds, on.scale)?,
        owner: Some(owner),
    })
}

fn locate_display(uuid: &DisplayUuid) -> Option<Located> {
    let wanted = CFUUID::from_string(None, Some(&CFString::from_str(&uuid.0)))?;
    let id = active_displays()
        .into_iter()
        .find(|&id| display_uuid(id).is_some_and(|uuid| uuid == wanted))?;
    let found = display(id)?;
    Some(Located {
        rect: rect(found.bounds, found.scale)?,
        owner: None,
    })
}

fn rect(bounds: CGRect, scale: f64) -> Option<CaptureRect> {
    CaptureRect::new(
        bounds.origin.x,
        bounds.origin.y,
        bounds.size.width,
        bounds.size.height,
        scale,
    )
}

/// The display showing most of the window, which may hang off an edge. `None`
/// when it is on no display.
fn display_holding(window: CGRect, displays: &[Display]) -> Option<Display> {
    let shared = |display: &Display| {
        let span = |a: f64, a_len: f64, b: f64, b_len: f64| {
            ((a + a_len).min(b + b_len) - a.max(b)).max(0.0)
        };
        let (a, b) = (window, display.bounds);
        span(a.origin.x, a.size.width, b.origin.x, b.size.width)
            * span(a.origin.y, a.size.height, b.origin.y, b.size.height)
    };
    displays
        .iter()
        .copied()
        .filter(|display| shared(display) > 0.0)
        .max_by(|a, b| shared(a).total_cmp(&shared(b)))
}

/// Bounds and owner pid. `None` unless both are readable.
fn parse_window(info: &WindowInfo) -> Option<(CGRect, i32)> {
    // SAFETY: CoreGraphics initialises these keys before any code runs.
    let (bounds_key, owner_key) = unsafe { (kCGWindowBounds, kCGWindowOwnerPID) };
    let owner = info.get(owner_key)?.downcast_ref::<CFNumber>()?.as_i32()?;
    let bounds = info.get(bounds_key)?;
    // Not CGRectMakeWithDictionaryRepresentation: it throws on a wrongly typed
    // value instead of failing.
    // SAFETY: documented to be a dictionary keyed by strings; each value's type
    // is checked below.
    let bounds: &WindowInfo = unsafe { bounds.downcast_ref::<CFDictionary>()?.cast_unchecked() };
    let number = |key| {
        bounds
            .get(&CFString::from_static_str(key))?
            .downcast_ref::<CFNumber>()?
            .as_f64()
    };
    let rect = CGRect::new(
        CGPoint::new(number("X")?, number("Y")?),
        CGSize::new(number("Width")?, number("Height")?),
    );
    Some((rect, owner))
}

fn window_info(id: WindowId) -> Option<CFRetained<WindowInfo>> {
    let list = CGWindowListCopyWindowInfo(CGWindowListOption::OptionIncludingWindow, id.0)?;
    // SAFETY: documented to be an array of dictionaries keyed by strings.
    let list = unsafe { CFRetained::cast_unchecked::<CFArray<WindowInfo>>(list) };
    list.get(0)
}

fn active_displays() -> Vec<CGDirectDisplayID> {
    let mut ids = [0; 32];
    let mut count = 0;
    // SAFETY: `ids` holds the 32 entries we allow it to write.
    let error = unsafe { CGGetActiveDisplayList(32, ids.as_mut_ptr(), &mut count) };
    if error != CGError::Success {
        return Vec::new();
    }
    ids[..count as usize].to_vec()
}

fn display(id: CGDirectDisplayID) -> Option<Display> {
    let mode = CGDisplayCopyDisplayMode(id)?;
    Display::new(
        CGDisplayBounds(id),
        CGDisplayMode::width(Some(&mode)),
        CGDisplayMode::pixel_width(Some(&mode)),
    )
}

// Public API that objc2-core-graphics does not bind: it lives in ColorSync.
#[link(name = "ColorSync", kind = "framework")]
unsafe extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(display: CGDirectDisplayID) -> Option<NonNull<CFUUID>>;
}

fn display_uuid(id: CGDirectDisplayID) -> Option<CFRetained<CFUUID>> {
    // SAFETY: takes any id, and returns null or a UUID.
    let uuid = unsafe { CGDisplayCreateUUIDFromDisplayID(id) }?;
    // SAFETY: Create rule, so we own the one reference and release it on drop.
    Some(unsafe { CFRetained::from_raw(uuid) })
}

fn cursor() -> Option<ScreenPoint> {
    let event = CGEvent::new(None)?;
    let point = CGEvent::location(Some(&event));
    Some(ScreenPoint {
        x: point.x,
        y: point.y,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use lookit_core::SourcePoint;

    const WINDOW: CaptureSource = CaptureSource::MacWindow(WindowId(384));
    const SIZE: SourceSize = SourceSize {
        width: 2992.0,
        height: 1858.0,
    };

    fn found(x: f64, owner: Option<i32>) -> Option<Located> {
        let rect = CaptureRect::new(x, 60.0, 1496.0, 929.0, 2.0)?;
        Some(Located { rect, owner })
    }
    fn at(x: f64, y: f64) -> Option<ScreenPoint> {
        Some(ScreenPoint { x, y })
    }
    fn bound() -> MacBound {
        bind_found(&WINDOW, found(100.0, Some(742)), SIZE).unwrap()
    }

    #[test]
    fn bind_refuses_a_missing_or_differently_sized_source() {
        let refused = |found, size| bind_found(&WINDOW, found, size).unwrap_err();
        assert_eq!(refused(None, SIZE), TargetError::SourceNotFound);
        for (width, height) in [(1280.0, 800.0), (1496.0, 929.0), (0.0, 0.0)] {
            assert_eq!(
                refused(found(100.0, Some(742)), SourceSize { width, height }),
                TargetError::SourceNotFound
            );
        }
        assert_eq!(bound().owner, Some(742));
    }

    #[test]
    fn a_closed_or_recycled_window_is_gone() {
        let cursor = at(200.0, 160.0);
        for lookup in [None, found(100.0, Some(743)), found(100.0, None)] {
            assert_eq!(sample_found(&bound(), lookup, cursor), Err(SourceGone));
        }
    }

    #[test]
    fn an_unplugged_display_is_gone() {
        let source = CaptureSource::MacDisplay(DisplayUuid("37D8".into()));
        assert_eq!(
            bind_found(&source, None, SIZE).unwrap_err(),
            TargetError::SourceNotFound
        );
        let display = bind_found(&source, found(0.0, None), SIZE).unwrap();
        assert_eq!(sample_found(&display, None, at(1.0, 1.0)), Err(SourceGone));
    }

    #[test]
    fn a_sample_follows_the_window() {
        let sample = |x| sample_found(&bound(), found(x, Some(742)), at(200.0, 160.0));
        let inside = |x| Ok(Pointer::Inside(SourcePoint { x, y: 200.0 }));
        assert_eq!(sample(100.0), inside(200.0));
        assert_eq!(sample(150.0), inside(100.0), "moved");
        assert_eq!(sample(300.0), Ok(Pointer::Outside), "moved past it");
        assert_eq!(
            sample_found(&bound(), found(100.0, Some(742)), None),
            Ok(Pointer::Outside)
        );
    }

    fn dictionary(entries: &[(&str, &CFType)]) -> CFRetained<WindowInfo> {
        let keys: Vec<_> = entries.iter().map(|e| CFString::from_str(e.0)).collect();
        let keys: Vec<&CFString> = keys.iter().map(|key| &**key).collect();
        let values: Vec<&CFType> = entries.iter().map(|e| e.1).collect();
        CFDictionary::from_slices(&keys, &values)
    }

    fn parse(bounds: &[(&str, &CFType)], owner: Option<&CFType>) -> Option<(CGRect, i32)> {
        let bounds = dictionary(bounds);
        let bounds: &CFType = bounds.as_ref();
        let mut info = vec![("kCGWindowBounds", bounds)];
        info.extend(owner.map(|owner| ("kCGWindowOwnerPID", owner)));
        parse_window(&dictionary(&info))
    }

    #[test]
    fn window_info_is_parsed_or_rejected() {
        let n = CFNumber::new_f64;
        let (x, y, width, height) = (n(100.0), n(50.0), n(1470.0), n(956.0));
        let (x, y): (&CFType, &CFType) = (x.as_ref(), y.as_ref());
        let (width, height): (&CFType, &CFType) = (width.as_ref(), height.as_ref());
        let pid = CFNumber::new_i32(742);
        let pid: Option<&CFType> = Some(pid.as_ref());
        let all = [("X", x), ("Y", y), ("Width", width), ("Height", height)];

        let (bounds, owner) = parse(&all, pid).unwrap();
        assert_eq!(owner, 742);
        let parsed = rect(bounds, 2.0).unwrap();
        assert_eq!(parsed.x, 100.0, "top-left points pass through");
        assert_eq!(parsed.source_size().width, 2940.0);

        assert!(parse(&all, None).is_none(), "no owner");
        assert!(parse(&[all[0], all[2], all[3]], pid).is_none(), "no Y");
        let text = CFString::from_str("100");
        let text: &CFType = text.as_ref();
        assert!(parse(&[("X", text), all[1], all[2], all[3]], pid).is_none());
    }

    #[test]
    fn degenerate_bounds_are_rejected() {
        let bounds = |width, height| CGRect::new(CGPoint::ZERO, CGSize::new(width, height));
        assert!(rect(bounds(0.0, 956.0), 2.0).is_none());
        assert!(rect(bounds(100.0, -5.0), 2.0).is_none());
        assert!(rect(bounds(100.0, 50.0), 0.0).is_none());
    }

    fn cg(x: f64, y: f64, width: f64, height: f64) -> CGRect {
        CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
    }

    #[test]
    fn a_window_takes_the_scale_of_the_display_showing_most_of_it() {
        // A Retina main display with a 1x external on its right.
        let displays = [
            Display::new(cg(0.0, 0.0, 1470.0, 956.0), 1470, 2940).unwrap(),
            Display::new(cg(1470.0, 0.0, 1920.0, 1080.0), 1920, 1920).unwrap(),
        ];
        let scale =
            |x, y| display_holding(cg(x, y, 800.0, 600.0), &displays).map(|display| display.scale);
        assert_eq!(scale(100.0, 100.0), Some(2.0), "fully on the main");
        assert_eq!(scale(2000.0, 100.0), Some(1.0), "fully on the external");
        assert_eq!(scale(-300.0, 100.0), Some(2.0), "off the left edge");
        assert_eq!(
            scale(2000.0, -300.0),
            Some(1.0),
            "origin above the external"
        );
        assert_eq!(scale(3000.0, 700.0), Some(1.0), "off the far corner");
        assert_eq!(
            scale(1170.0, 100.0),
            Some(1.0),
            "500 of 800 on the external"
        );
        assert_eq!(scale(970.0, 100.0), Some(2.0), "500 of 800 on the main");
        assert_eq!(scale(-900.0, 100.0), None, "on no display");
        assert_eq!(scale(100.0, 2000.0), None, "below both");
    }

    #[test]
    fn a_display_takes_its_scale_from_its_mode() {
        let retina = Display::new(cg(0.0, 0.0, 1512.0, 982.0), 1512, 3024).unwrap();
        assert_eq!(retina.scale, 2.0);
        let parsed = rect(retina.bounds, retina.scale).unwrap();
        assert_eq!(parsed.source_size().width, 3024.0, "the captured pixels");
        assert_eq!((parsed.x, parsed.y), (0.0, 0.0));
        let left = rect(cg(-1920.0, 40.0, 1920.0, 1080.0), 1.0).unwrap();
        assert_eq!((left.x, left.y), (-1920.0, 40.0), "nothing is flipped");

        assert!(Display::new(retina.bounds, 0, 3024).is_none());
        assert!(Display::new(retina.bounds, 1512, 0).is_none());
        assert!(rect(cg(0.0, 0.0, 0.0, 982.0), 2.0).is_none());
    }

    // The live tests only read. They print ids, numbers and nothing that names
    // an app or a window.

    fn pixels(id: CGDirectDisplayID) -> SourceSize {
        let mode = CGDisplayCopyDisplayMode(id).unwrap();
        SourceSize {
            width: CGDisplayMode::pixel_width(Some(&mode)) as f64,
            height: CGDisplayMode::pixel_height(Some(&mode)) as f64,
        }
    }

    /// Runs on a thread of its own, like the session, and retries if the cursor
    /// moved between the two reads.
    fn check_live(source: CaptureSource, size: SourceSize) {
        std::thread::spawn(move || {
            let bound = MacTracker.bind(&source, size).expect("bind");
            let rect = locate(&source).unwrap().rect;
            for _ in 0..50 {
                let before = cursor().unwrap();
                let pointer = MacTracker.sample(&bound).expect("sample");
                if cursor() != Some(before) {
                    continue;
                }
                println!("size {size:?}\nrect {rect:?}\ncursor {before:?}\n{pointer:?}");
                assert_eq!(pointer, map_cursor(before, rect));
                return time(&bound);
            }
            panic!("the cursor never held still");
        })
        .join()
        .unwrap();
    }

    fn time(bound: &MacBound) {
        const CALLS: u32 = 3000;
        let start = std::time::Instant::now();
        for _ in 0..CALLS {
            MacTracker.sample(bound).expect("sample");
        }
        println!("mean of {CALLS} samples: {:?}", start.elapsed() / CALLS);
    }

    #[test]
    #[ignore = "needs a window server"]
    fn live_displays() {
        for id in active_displays() {
            let uuid = display_uuid(id).unwrap();
            let uuid = CFUUID::new_string(None, Some(&uuid)).unwrap().to_string();
            println!("display {id}, main {}", id == CGMainDisplayID());
            let source = CaptureSource::MacDisplay(DisplayUuid(uuid));
            let size = pixels(id);
            assert_eq!(
                MacTracker
                    .bind(
                        &source,
                        SourceSize {
                            width: size.width / 2.0,
                            ..size
                        }
                    )
                    .unwrap_err(),
                TargetError::SourceNotFound
            );
            check_live(source, size);
        }
    }

    #[test]
    #[ignore = "needs a window server and an open window"]
    fn live_window() {
        let option =
            CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
        let list = CGWindowListCopyWindowInfo(option, 0).unwrap();
        // SAFETY: as in `window_info`.
        let list = unsafe { CFRetained::cast_unchecked::<CFArray<WindowInfo>>(list) };
        let at = cursor().unwrap();
        // SAFETY: CoreGraphics initialises these keys before any code runs.
        let (number, layer) = unsafe {
            (
                objc2_core_graphics::kCGWindowNumber,
                objc2_core_graphics::kCGWindowLayer,
            )
        };
        let read = |info: &WindowInfo, key| info.get(key)?.downcast_ref::<CFNumber>()?.as_i64();
        // Normal windows, front to back.
        let windows: Vec<_> = list
            .iter()
            .filter(|info| read(info, layer) == Some(0))
            .filter_map(|info| {
                let (bounds, _) = parse_window(&info)?;
                Some((read(&info, number)? as u32, bounds))
            })
            .filter(|(_, b)| b.size.width >= 100.0 && b.size.height >= 100.0)
            .collect();
        let under_cursor = windows
            .iter()
            .find(|(_, b)| matches!(map_cursor(at, rect(*b, 1.0).unwrap()), Pointer::Inside(_)));
        let &(id, bounds) = under_cursor.or(windows.first()).expect("an open window");
        println!("window {id}, under cursor {}", under_cursor.is_some());

        let source = CaptureSource::MacWindow(WindowId(id));
        let scale = locate(&source).unwrap().rect.scale;
        let size = SourceSize {
            width: bounds.size.width * scale,
            height: bounds.size.height * scale,
        };
        check_live(source, size);
    }
}
