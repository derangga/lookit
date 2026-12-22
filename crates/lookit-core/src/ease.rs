//! Movement between zoom stops. The caller owns elapsed time.

use crate::clamp;

/// Smoothstep. `progress` is clamped, so overrunning lands exactly on `to`.
pub fn eased(from: f64, to: f64, progress: f64) -> f64 {
    let t = clamp(progress, 0.0, 1.0);
    from + (to - from) * (t * t * (3.0 - 2.0 * t))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    In,
    Out,
}

/// The next stop from the current value, not from an index, so a press during
/// an ease advances from where the zoom is. `stops` must be sorted.
pub fn next_stop(stops: &[f64], current: f64, direction: Direction) -> f64 {
    const EPSILON: f64 = 0.001;
    let (found, end) = match direction {
        Direction::In => (stops.iter().find(|s| **s > current + EPSILON), stops.last()),
        Direction::Out => (
            stops.iter().rfind(|s| **s < current - EPSILON),
            stops.first(),
        ),
    };
    found.or(end).copied().unwrap_or(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Direction::{In, Out};

    #[test]
    fn stops() {
        let stops = [1.0, 1.5, 2.0, 3.0];
        let cases = [
            (1.0, In, 1.5),
            (2.0, In, 3.0),
            (3.0, In, 3.0),
            (1.7, In, 2.0),
            (1.0, Out, 1.0),
            (3.0, Out, 2.0),
            (1.7, Out, 1.5),
        ];
        for (from, direction, want) in cases {
            assert_eq!(
                next_stop(&stops, from, direction),
                want,
                "{direction:?} from {from}"
            );
        }
        assert_eq!(next_stop(&[], 2.0, In), 2.0, "no stops is a no-op");
    }

    #[test]
    fn easing() {
        for (progress, want) in [(0.0, 1.0), (0.5, 2.0), (1.0, 3.0), (5.0, 3.0), (-1.0, 1.0)] {
            assert_eq!(eased(1.0, 3.0, progress), want);
        }
    }
}
