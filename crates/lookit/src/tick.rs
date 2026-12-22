//! One frame of the zoom. Pure: the caller brings the pointer and the time.

use std::time::Duration;

use lookit_core::{
    CropInsets, Pointer, SourcePoint, SourceSize, eased, next_pan_center, zoom_crop,
};
use tokio::time::Instant;

use crate::config::Config;
use crate::obs::Transform;

/// The zoom on one held item.
pub struct TickLoop {
    pristine: Transform,
    source: SourceSize,
    center: SourcePoint,
    ease: Duration,
    dead_zone: f64,
    pan_rate: f64,
    resting: f64,
    from: f64,
    to: f64,
    zoom: f64,
    started: Instant,
    /// So the pan advances by real elapsed time, not an assumed 30Hz.
    last_step: Option<Instant>,
}

impl TickLoop {
    /// `None` for a degenerate source.
    pub fn new(pristine: Transform, config: &Config, now: Instant) -> Option<Self> {
        let source = pristine.source_size()?;
        let resting = config.stops.first().copied().unwrap_or(1.0);
        Some(Self {
            pristine,
            source,
            center: source.center(),
            ease: Duration::from_millis(config.ease_ms.max(0) as u64),
            dead_zone: config.dead_zone,
            pan_rate: config.pan_rate,
            resting,
            from: resting,
            to: resting,
            zoom: resting,
            started: now,
            last_step: None,
        })
    }

    /// New tuning and stops, mid-zoom. A shot heading to rest still does, or
    /// it could never settle.
    pub fn retune(&mut self, config: &Config, now: Instant) {
        let resting = config.stops.first().copied().unwrap_or(1.0);
        let to = if self.to <= self.resting || self.to < resting {
            resting
        } else {
            self.to
        };
        let ease = Duration::from_millis(config.ease_ms.max(0) as u64);
        let restart = to != self.to || ease != self.ease;
        (self.ease, self.resting) = (ease, resting);
        (self.dead_zone, self.pan_rate) = (config.dead_zone, config.pan_rate);
        // From where it is, or a new duration would move the eased value.
        if restart {
            self.aim(to, now);
        }
    }

    /// Eases from where the zoom is, never from the stop it was heading for.
    pub fn aim(&mut self, stop: f64, now: Instant) {
        self.from = self.zoom;
        self.to = stop;
        self.started = now;
    }

    /// The eased value right now.
    pub fn zoom(&self) -> f64 {
        self.zoom
    }

    /// The commanded stop.
    pub fn stop(&self) -> f64 {
        self.to
    }

    /// The transform to post, and whether this was the last frame: at rest with
    /// the ease finished.
    pub fn step(&mut self, pointer: Pointer, now: Instant) -> (Transform, bool) {
        let progress = if self.ease.is_zero() {
            1.0
        } else {
            (now - self.started).div_duration_f64(self.ease)
        };
        self.zoom = eased(self.from, self.to, progress);

        // Clamped so a stalled tick cannot close the whole pan in one frame.
        let dt = self
            .last_step
            .map_or(1.0 / 30.0, |last| (now - last).as_secs_f64())
            .clamp(1.0 / 480.0, 1.0 / 20.0);
        self.last_step = Some(now);

        let (center, crop) = framing(
            pointer,
            self.source,
            self.zoom,
            self.center,
            self.dead_zone,
            self.pan_rate,
            dt,
        );
        self.center = center;

        (
            reframed(&self.pristine, crop),
            progress >= 1.0 && self.to <= self.resting,
        )
    }
}

/// Where the shot sits and how the item must be cropped. A pointer outside is
/// Frozen: the shot holds instead of snapping to an edge.
fn framing(
    pointer: Pointer,
    source: SourceSize,
    zoom: f64,
    center: SourcePoint,
    dead_zone: f64,
    pan_rate: f64,
    dt: f64,
) -> (SourcePoint, CropInsets) {
    let center = match pointer {
        Pointer::Inside(cursor) => {
            next_pan_center(cursor, center, source, zoom, dead_zone, pan_rate, dt)
        }
        Pointer::Outside => center,
    };
    (center, zoom_crop(source, zoom, center).1)
}

/// The pristine transform with our crop. Cropping an unbounded item shrinks it
/// on canvas, so bounds are forced on to keep it where the user put it.
fn reframed(pristine: &Transform, crop: CropInsets) -> Transform {
    let mut reframed = Transform {
        crop_left: crop.left,
        crop_top: crop.top,
        crop_right: crop.right,
        crop_bottom: crop.bottom,
        ..pristine.clone()
    };
    if pristine.bounds_type == "OBS_BOUNDS_NONE"
        || pristine.bounds_width <= 0.0
        || pristine.bounds_height <= 0.0
    {
        let display = pristine.display_size();
        reframed.bounds_type = "OBS_BOUNDS_SCALE_INNER".into();
        reframed.bounds_width = display.width;
        reframed.bounds_height = display.height;
    }
    reframed
}

#[cfg(test)]
mod tests {
    use lookit_core::{CaptureRect, ScreenPoint, map_cursor, visible_region};

    use super::*;
    use crate::journal::tests::sample;

    // Measured live: a 1496x929 window on a 2x display.
    const SOURCE: SourceSize = SourceSize {
        width: 2992.0,
        height: 1858.0,
    };
    const MIDDLE: SourcePoint = SourcePoint {
        x: 1496.0,
        y: 929.0,
    };

    fn at(x: f64, y: f64) -> Pointer {
        let rect = CaptureRect::new(100.0, 60.0, 1496.0, 929.0, 2.0).unwrap();
        map_cursor(ScreenPoint { x, y }, rect)
    }

    fn frame(pointer: Pointer, zoom: f64, center: SourcePoint) -> (SourcePoint, CropInsets) {
        framing(pointer, SOURCE, zoom, center, 0.6, 0.0, 0.0)
    }

    #[test]
    fn one_tick_of_framing() {
        let at_rest = frame(at(150.0, 100.0), 1.0, MIDDLE);
        assert_eq!(at_rest.1, CropInsets::default(), "1x crops nothing");

        let off_center = SourcePoint {
            x: 1800.0,
            y: 1000.0,
        };
        let outside = frame(at(5.0, 5.0), 2.0, off_center);
        assert_eq!(outside.0, off_center, "a cursor off the window freezes");

        let dead = frame(at(848.0, 524.0), 2.0, MIDDLE);
        assert_eq!(dead.0, MIDDLE, "inside the dead zone it does not drift");

        let (center, crop) = frame(at(1590.0, 985.0), 2.0, MIDDLE);
        assert!(center.x > MIDDLE.x && center.y > MIDDLE.y, "it follows");
        let region = visible_region(SOURCE, 2.0, center);
        assert!(region.origin.x >= 0.0 && region.origin.y >= 0.0);
        assert!(region.origin.x + region.size.width <= SOURCE.width);
        assert!(region.origin.y + region.size.height <= SOURCE.height);
        assert!(crop.right >= 0.0 && crop.bottom >= 0.0);
    }

    #[test]
    fn reframing_changes_only_the_crop_and_missing_bounds() {
        let crop = CropInsets {
            left: 100.0,
            top: 50.0,
            right: 100.0,
            bottom: 50.0,
        };
        let cropped = |t: &Transform| Transform {
            crop_left: 100.0,
            crop_top: 50.0,
            crop_right: 100.0,
            crop_bottom: 50.0,
            ..t.clone()
        };

        let bounded = sample().transform;
        assert_eq!(reframed(&bounded, crop), cropped(&bounded));

        let unbounded = Transform {
            bounds_type: "OBS_BOUNDS_NONE".into(),
            bounds_width: 0.0,
            bounds_height: 0.0,
            scale_x: 0.5,
            scale_y: 0.5,
            ..bounded
        };
        assert_eq!(
            reframed(&unbounded, crop),
            Transform {
                bounds_type: "OBS_BOUNDS_SCALE_INNER".into(),
                bounds_width: 1470.0,
                bounds_height: 956.0,
                ..cropped(&unbounded)
            },
            "sized to the rectangle it already occupied"
        );

        let flipped = Transform {
            scale_x: -0.5,
            scale_y: -0.5,
            ..unbounded
        };
        let framed = reframed(&flipped, crop);
        assert_eq!((framed.bounds_width, framed.bounds_height), (1470.0, 956.0));
        assert_eq!(
            (framed.scale_x, framed.scale_y),
            (-0.5, -0.5),
            "still flipped"
        );
    }

    /// The horizontal centre after one step that pans 2x toward the right edge.
    fn pan(tick: &mut TickLoop, now: Instant) -> f64 {
        let (transform, _) = tick.step(at(1590.0, 524.0), now);
        (transform.crop_left - transform.crop_right) / 2.0 + tick.source.width / 2.0
    }

    #[test]
    fn dt_is_clamped_and_the_first_step_assumes_30hz() {
        let config = Config {
            ease_ms: 0,
            ..Config::default()
        };
        let mut pristine = sample().transform;
        (pristine.source_width, pristine.source_height) = (SOURCE.width, SOURCE.height);
        let start = Instant::now();
        let mut tick = TickLoop::new(pristine, &config, start).unwrap();
        tick.aim(2.0, start);

        let step = |from: f64, dt: f64| {
            let at_edge = at(1590.0, 524.0);
            let from = SourcePoint {
                x: from,
                y: MIDDLE.y,
            };
            let (center, crop) = framing(at_edge, SOURCE, 2.0, from, 0.6, 12.0, dt);
            (center.x, (crop.left - crop.right) / 2.0 + MIDDLE.x)
        };

        let (center, seen) = step(MIDDLE.x, 1.0 / 30.0);
        assert_eq!(pan(&mut tick, start), seen);
        let (center, seen) = step(center, 1.0 / 20.0);
        assert_eq!(pan(&mut tick, start + Duration::from_secs(1)), seen);
        let (_, seen) = step(center, 1.0 / 480.0);
        assert_eq!(pan(&mut tick, start + Duration::from_secs(1)), seen);
    }

    #[test]
    fn a_shot_heading_to_rest_still_settles_on_new_stops() {
        let config = |stops: &[f64]| Config {
            ease_ms: 100,
            stops: stops.to_vec(),
            ..Config::default()
        };
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        // A floor that drops and one that rises.
        for floor in [1.0, 1.8] {
            let mut tick = TickLoop::new(sample().transform, &config(&[1.5, 3.0]), start).unwrap();
            tick.aim(3.0, start);
            tick.step(Pointer::Outside, after(200));
            tick.aim(1.5, after(200));
            tick.step(Pointer::Outside, after(250));
            let reached = tick.zoom();
            tick.retune(&config(&[floor, 3.0]), after(250));
            assert_eq!(tick.stop(), floor);
            tick.step(Pointer::Outside, after(250));
            assert_eq!(tick.zoom(), reached, "no jump");
            assert!(tick.step(Pointer::Outside, after(400)).1, "floor {floor}");
        }
    }

    #[test]
    fn it_settles_only_at_rest_with_the_ease_finished() {
        let config = Config {
            ease_ms: 100,
            ..Config::default()
        };
        let start = Instant::now();
        let after = |ms| start + Duration::from_millis(ms);
        let mut tick = TickLoop::new(sample().transform, &config, start).unwrap();

        tick.aim(2.0, start);
        assert!(!tick.step(Pointer::Outside, after(200)).1, "zoomed");
        tick.aim(1.0, after(200));
        assert!(!tick.step(Pointer::Outside, after(250)).1, "still easing");
        let (last, settled) = tick.step(Pointer::Outside, after(300));
        assert!(settled);
        assert_eq!(last, sample().transform, "and the last frame is uncropped");
    }
}
