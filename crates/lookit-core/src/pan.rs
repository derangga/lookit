//! Where the frame sits as the cursor moves. `dt` is a parameter, not a reading.

use crate::{SourcePoint, SourceSize, clamp, visible_region};

/// Where the visible region should be centred, given where the cursor is.
///
/// - `dead_zone` decides whether to move: how much of the visible region the
///   cursor may roam before the shot follows. 0 tracks it exactly, and 1 pans
///   only to stop it leaving the frame.
/// - `rate` decides how fast, per second. 0 lands on the target this tick.
/// - `dt` is seconds since the last call. The caller clamps it, because a
///   stalled frame must not teleport the shot.
pub fn next_pan_center(
    cursor: SourcePoint,
    current: SourcePoint,
    source: SourceSize,
    zoom: f64,
    dead_zone: f64,
    rate: f64,
    dt: f64,
) -> SourcePoint {
    let region = visible_region(source, zoom, current);
    let slack = clamp(dead_zone, 0.0, 1.0);
    let target_x = nudge(current.x, cursor.x, region.size.width / 2.0 * slack);
    let target_y = nudge(current.y, cursor.y, region.size.height / 2.0 * slack);
    let step = chase_fraction(rate, dt);
    let center = SourcePoint {
        x: current.x + (target_x - current.x) * step,
        y: current.y + (target_y - current.y) * step,
    };
    // Clamped again so the returned centre is one the region can adopt.
    visible_region(source, zoom, center).center()
}

/// The fraction of the remaining distance to cover in `dt` seconds.
///
/// `1 - e^(-rate*dt)` is frame-rate independent: two 16ms steps land where one
/// 33ms step does. A fixed fraction per tick would pan faster at 60Hz.
pub fn chase_fraction(rate: f64, dt: f64) -> f64 {
    if rate > 0.0 && dt > 0.0 && rate.is_finite() && dt.is_finite() {
        clamp(1.0 - (-rate * dt).exp(), 0.0, 1.0)
    } else {
        1.0
    }
}

fn nudge(current: f64, target: f64, slack: f64) -> f64 {
    if target > current + slack {
        target - slack
    } else if target < current - slack {
        target + slack
    } else {
        current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SQUARE: SourceSize = SourceSize {
        width: 1000.0,
        height: 1000.0,
    };

    fn pan(cursor_x: f64, current_x: f64, dead_zone: f64, rate: f64, dt: f64) -> f64 {
        let at = |x| SourcePoint { x, y: 500.0 };
        next_pan_center(
            at(cursor_x),
            at(current_x),
            SQUARE,
            2.0,
            dead_zone,
            rate,
            dt,
        )
        .x
    }

    #[test]
    fn dead_zone() {
        // At 2x the visible region is 500 wide, so 0.6 gives 150 of slack.
        assert_eq!(pan(600.0, 500.0, 0.6, 0.0, 0.0), 500.0, "inside holds");
        assert_eq!(
            pan(700.0, 500.0, 0.6, 0.0, 0.0),
            550.0,
            "past it moves by the minimum"
        );
        assert_eq!(
            pan(990.0, 500.0, 0.6, 0.0, 0.0),
            750.0,
            "stops at the source edge"
        );
        assert_eq!(
            pan(690.0, 550.0, 0.6, 0.0, 0.0),
            550.0,
            "coming back a little holds"
        );
        assert_eq!(pan(510.0, 500.0, 0.0, 0.0, 0.0), 510.0, "0 tracks exactly");
        assert_eq!(
            pan(700.0, 500.0, 1.0, 0.0, 0.0),
            500.0,
            "1 holds anywhere in frame"
        );
        assert_eq!(
            pan(900.0, 500.0, 1.0, 0.0, 0.0),
            650.0,
            "1 still keeps the cursor in frame"
        );
    }

    fn chase(steps: u32, dt: f64) -> f64 {
        (0..steps).fold(500.0, |x, _| pan(700.0, x, 0.6, 12.0, dt))
    }

    #[test]
    fn the_chase_closes_without_overshooting() {
        let mut x = 500.0;
        for _ in 0..60 {
            let next = pan(700.0, x, 0.6, 12.0, 1.0 / 30.0);
            assert!(next >= x - 1e-4 && next <= 550.0 + 1e-4);
            x = next;
        }
        assert!((x - 550.0).abs() < 0.01);
        assert!(
            chase(1, 1.0 / 30.0) < 550.0,
            "one tick covers part of the distance"
        );
    }

    #[test]
    fn the_chase_does_not_care_about_frame_rate() {
        assert!((chase(15, 1.0 / 30.0) - chase(30, 1.0 / 60.0)).abs() < 0.01);
        assert_eq!(
            chase_fraction(0.0, 1.0 / 30.0),
            1.0,
            "rate 0 is no smoothing"
        );
        assert_eq!(chase_fraction(12.0, 0.0), 1.0, "a zero dt lands");
    }
}
