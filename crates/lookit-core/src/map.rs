//! Turning "where is the cursor" into an answer.

use crate::{CaptureRect, ScreenPoint, SourcePoint};

/// Where the cursor is relative to the source.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pointer {
    Inside(SourcePoint),
    /// Not an error. This is Frozen: the shot holds its position.
    Outside,
}

pub fn map_cursor(cursor: ScreenPoint, rect: CaptureRect) -> Pointer {
    let (dx, dy) = (cursor.x - rect.x, cursor.y - rect.y);
    if dx >= 0.0 && dy >= 0.0 && dx <= rect.width && dy <= rect.height {
        Pointer::Inside(SourcePoint {
            x: dx * rect.scale,
            y: dy * rect.scale,
        })
    } else {
        Pointer::Outside
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SourceSize;

    const RECT: CaptureRect = CaptureRect {
        x: 100.0,
        y: 50.0,
        width: 1470.0,
        height: 956.0,
        scale: 2.0,
    };

    fn at(x: f64, y: f64) -> Pointer {
        map_cursor(ScreenPoint { x, y }, RECT)
    }

    #[test]
    fn maps_into_source_pixels() {
        assert_eq!(
            at(200.0, 150.0),
            Pointer::Inside(SourcePoint { x: 200.0, y: 200.0 })
        );
        assert_eq!(
            at(100.0, 50.0),
            Pointer::Inside(SourcePoint { x: 0.0, y: 0.0 })
        );
        assert_eq!(
            at(1570.0, 1006.0),
            Pointer::Inside(SourcePoint {
                x: 2940.0,
                y: 1912.0
            })
        );
    }

    #[test]
    fn off_the_source_is_outside() {
        for (x, y) in [
            (99.0, 150.0),
            (2000.0, 150.0),
            (200.0, 49.0),
            (200.0, 1007.0),
        ] {
            assert_eq!(at(x, y), Pointer::Outside);
        }
    }

    #[test]
    fn degenerate_rects_are_rejected() {
        assert!(CaptureRect::new(0.0, 0.0, 0.0, 956.0, 2.0).is_none());
        assert!(CaptureRect::new(0.0, 0.0, 100.0, -5.0, 2.0).is_none());
        assert!(CaptureRect::new(0.0, 0.0, 100.0, 50.0, 0.0).is_none());
    }

    #[test]
    fn a_source_is_matched_by_its_pixel_size() {
        let size = |width, height| SourceSize { width, height };
        let window = CaptureRect::new(100.0, 60.0, 1496.0, 929.0, 2.0).unwrap();
        assert!(window.matches(size(2992.0, 1858.0)));
        assert!(!window.matches(size(1280.0, 800.0)));
        assert!(
            !window.matches(size(0.0, 0.0)),
            "a dead capture matches nothing"
        );
        assert!(
            CaptureRect {
                width: 1496.5,
                ..window
            }
            .matches(size(2992.0, 1858.0))
        );
        assert!(
            !CaptureRect {
                scale: 1.0,
                ..window
            }
            .matches(size(2992.0, 1858.0))
        );
    }
}
