//! The pure core: framing math and target selection. R = never.
//!
//! Every function takes values and returns values. No clock, no I/O, no OBS.
#![forbid(unsafe_code)]

mod ease;
mod map;
mod pan;
mod pick;
mod shapes;
mod zoom;

pub use ease::{Direction, Shot, eased_shot, next_stop};
pub use map::{Pointer, map_cursor};
pub use pan::{chase_fraction, next_pan_center};
pub use pick::{TargetError, pick_capture_item};
pub use shapes::*;
pub use zoom::{crop_insets, visible_region, zoom_crop};

/// A degenerate range collapses to `low`, which happens when the visible region
/// is the whole source. `f64::clamp` would panic there.
fn clamp(value: f64, low: f64, high: f64) -> f64 {
    if high < low {
        low
    } else {
        value.max(low).min(high)
    }
}
