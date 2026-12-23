//! One frame of the zoom. Pure: the caller brings the pointer and the time.

use std::time::Duration;

use lookit_core::{
    CropInsets, Pointer, Shot, SourceSize, eased_shot, next_pan_center, visible_region, zoom_crop,
};
use tokio::time::Instant;

use crate::config::Config;
use crate::obs::Transform;

/// The zoom on one held item.
pub struct TickLoop {
    pristine: Transform,
    source: SourceSize,
    ease: Duration,
    dead_zone: f64,
    pan_rate: f64,
    resting: f64,
    from: Shot,
    /// The commanded stop, centred where the pan wants it.
    to: Shot,
    shot: Shot,
    started: Instant,
    /// The first look at the cursor since `aim`, which says where to go rather
    /// than how far to chase.
    aiming: bool,
    /// So the pan advances by real elapsed time, not an assumed 30Hz.
    last_step: Option<Instant>,
}

impl TickLoop {
    /// `None` for a degenerate source.
    pub fn new(pristine: Transform, config: &Config, now: Instant) -> Option<Self> {
        let source = pristine.source_size()?;
        let resting = config.stops.first().copied().unwrap_or(1.0);
        let shot = Shot {
            zoom: resting,
            center: source.center(),
        };
        Some(Self {
            pristine,
            source,
            ease: Duration::from_millis(config.ease_ms.max(0) as u64),
            dead_zone: config.dead_zone,
            pan_rate: config.pan_rate,
            resting,
            from: shot,
            to: shot,
            shot,
            started: now,
            aiming: true,
            last_step: None,
        })
    }

    /// New tuning and stops, mid-zoom. A shot heading to rest still does, or
    /// it could never settle.
    pub fn retune(&mut self, config: &Config, now: Instant) {
        let resting = config.stops.first().copied().unwrap_or(1.0);
        let stop = self.to.zoom;
        let to = if stop <= self.resting || stop < resting {
            resting
        } else {
            stop
        };
        let ease = Duration::from_millis(config.ease_ms.max(0) as u64);
        let restart = to != stop || ease != self.ease;
        (self.ease, self.resting) = (ease, resting);
        (self.dead_zone, self.pan_rate) = (config.dead_zone, config.pan_rate);
        // From where it is, or a new duration would move the eased value.
        if restart {
            self.aim(to, now);
        }
    }

    /// Eases from where the shot is, never from the stop it was heading for.
    pub fn aim(&mut self, stop: f64, now: Instant) {
        self.from = self.shot;
        self.to = Shot {
            zoom: stop,
            center: visible_region(self.source, stop, self.shot.center).center(),
        };
        self.started = now;
        self.aiming = true;
    }

    /// The eased value right now.
    pub fn zoom(&self) -> f64 {
        self.shot.zoom
    }

    /// The commanded stop.
    pub fn stop(&self) -> f64 {
        self.to.zoom
    }

    /// The transform to post, and whether this was the last frame: at rest with
    /// the ease finished.
    pub fn step(&mut self, pointer: Pointer, now: Instant) -> (Transform, bool) {
        let progress = if self.ease.is_zero() {
            1.0
        } else {
            (now - self.started).div_duration_f64(self.ease)
        };
        // Clamped so a stalled tick cannot close the whole pan in one frame.
        let dt = self
            .last_step
            .map_or(1.0 / 30.0, |last| (now - last).as_secs_f64())
            .clamp(1.0 / 480.0, 1.0 / 20.0);
        self.last_step = Some(now);

        // A pointer outside is Frozen: the shot holds instead of snapping to an edge.
        if let Pointer::Inside(cursor) = pointer {
            let rate = if self.aiming { 0.0 } else { self.pan_rate };
            self.to.center = next_pan_center(
                cursor,
                self.to.center,
                self.source,
                self.to.zoom,
                self.dead_zone,
                rate,
                dt,
            );
            self.aiming = false;
        }
        self.shot = eased_shot(self.from, self.to, progress);

        let crop = zoom_crop(self.source, self.shot.zoom, self.shot.center).1;
        (
            reframed(&self.pristine, crop),
            progress >= 1.0 && self.to.zoom <= self.resting,
        )
    }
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
    // Whole-pixel crops are never quite the box's shape, and fitting them leaves
    // a black line that comes and goes. Not for an item that is letterboxed at
    // rest: it would lose its bars.
    if reframed.bounds_type == "OBS_BOUNDS_SCALE_INNER" && fills(pristine) {
        reframed.bounds_type = "OBS_BOUNDS_STRETCH".into();
    }
    reframed
}

/// Whether the source has its box's shape, to within a few canvas pixels.
fn fills(pristine: &Transform) -> bool {
    let display = pristine.display_size();
    let across = display.width * pristine.source_height;
    let down = display.height * pristine.source_width;
    (across - down).abs() <= 0.002 * down
}

#[cfg(test)]
mod tests {
    use lookit_core::{CaptureRect, ScreenPoint, SourcePoint, map_cursor};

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

    fn zoomed(config: &Config, stop: f64, now: Instant) -> TickLoop {
        let mut pristine = sample().transform;
        (pristine.source_width, pristine.source_height) = (SOURCE.width, SOURCE.height);
        let mut tick = TickLoop::new(pristine, config, now).unwrap();
        tick.aim(stop, now);
        tick
    }

    /// The visible part of the source: left, top, right, bottom.
    fn edges(t: &Transform) -> [f64; 4] {
        let (right, bottom) = (SOURCE.width - t.crop_right, SOURCE.height - t.crop_bottom);
        [t.crop_left, t.crop_top, right, bottom]
    }

    #[test]
    fn a_zoom_moves_each_edge_one_way_and_ends_where_the_pan_rests() {
        let config = Config::default();
        let start = Instant::now();
        for cursor in [at(150.0, 100.0), at(848.0, 524.0), at(1500.0, 300.0)] {
            let mut tick = zoomed(&config, 2.0, start);
            let mut now = start;
            for stop in [2.0, 3.0, 1.5, 1.0] {
                tick.aim(stop, now);
                let mut seen = vec![edges(&tick.step(cursor, now).0)];
                for _ in 0..30 {
                    now += Duration::from_millis(33);
                    seen.push(edges(&tick.step(cursor, now).0));
                }
                let (first, last) = (seen[0], seen[seen.len() - 1]);
                for edge in 0..4 {
                    let way = (last[edge] - first[edge]).signum();
                    for pair in seen.windows(2) {
                        // A crop is whole pixels, so one may round back.
                        let step = (pair[1][edge] - pair[0][edge]) * way;
                        assert!(step >= -1.0, "{stop}x, edge {edge}: {seen:?}");
                    }
                }
                assert!(last[0] >= 0.0 && last[1] >= 0.0);
                assert!(last[2] <= SOURCE.width && last[3] <= SOURCE.height);
                assert_eq!(seen[11], last, "nothing is left to drag after the ease");
            }
        }
    }

    #[test]
    fn a_cursor_off_the_window_freezes_and_the_dead_zone_holds() {
        let config = Config {
            ease_ms: 0,
            ..Config::default()
        };
        let start = Instant::now();
        let mut tick = zoomed(&config, 2.0, start);
        tick.step(at(848.0, 524.0), start);
        assert_eq!(tick.shot.center, MIDDLE, "inside the dead zone");
        tick.step(at(1590.0, 985.0), start);
        let followed = tick.shot.center;
        assert!(followed.x > MIDDLE.x && followed.y > MIDDLE.y, "it follows");
        tick.step(at(5.0, 5.0), start);
        assert_eq!(tick.shot.center, followed, "off the window");
    }

    #[test]
    fn a_capture_that_fills_its_box_is_stretched_to_it() {
        let crop = CropInsets::default();
        let mut item = sample().transform;
        (item.bounds_width, item.bounds_height) = (3000.0, 1882.0);
        (item.source_width, item.source_height) = (3000.0, 1880.0);
        assert_eq!(reframed(&item, crop).bounds_type, "OBS_BOUNDS_STRETCH");

        item.source_height = 1700.0;
        assert_eq!(reframed(&item, crop), item, "letterboxed at rest");
        item.bounds_type = "OBS_BOUNDS_SCALE_OUTER".into();
        item.source_height = 1880.0;
        assert_eq!(reframed(&item, crop), item, "never has bars");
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
                bounds_type: "OBS_BOUNDS_STRETCH".into(),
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

    #[test]
    fn the_pan_chases_by_real_time_within_limits() {
        let config = Config {
            ease_ms: 0,
            ..Config::default()
        };
        let start = Instant::now();
        let mut tick = zoomed(&config, 2.0, start);
        tick.step(at(848.0, 524.0), start);
        let mut chased = |at_edge: Pointer, now: Instant, dt: f64| {
            let Pointer::Inside(cursor) = at_edge else {
                unreachable!()
            };
            let from = tick.shot.center;
            let (slack, rate) = (config.dead_zone, config.pan_rate);
            let expected = next_pan_center(cursor, from, SOURCE, 2.0, slack, rate, dt);
            tick.step(at_edge, now);
            assert_eq!(tick.shot.center, expected);
            assert_ne!(expected, from);
        };
        let later = start + Duration::from_secs(1);
        chased(at(1590.0, 524.0), later, 1.0 / 20.0);
        chased(at(1590.0, 524.0), later, 1.0 / 480.0);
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
