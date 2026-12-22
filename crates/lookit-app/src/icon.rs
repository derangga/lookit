//! A magnifier with a plus, drawn here: an exported SF Symbol's license does not
//! allow embedding it.

use rune::TrayIcon;

/// Twice the menubar's 22 points.
const SIDE: u32 = 44;

/// Black with coverage as alpha, which is all a template image reads.
fn pixels() -> Vec<u8> {
    let distance = |p: (f32, f32), a: (f32, f32), b: (f32, f32)| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let length = dx * dx + dy * dy;
        let along = (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / length).clamp(0.0, 1.0);
        (p.0 - a.0 - along * dx).hypot(p.1 - a.1 - along * dy)
    };
    let alpha = |x: u32, y: u32| {
        let p = (x as f32 + 0.5, y as f32 + 0.5);
        // How far inside each stroke: its half width less the distance to it.
        let ring = 2.0 - ((p.0 - 18.0).hypot(p.1 - 18.0) - 13.0).abs();
        let handle = 3.0 - distance(p, (28.0, 28.0), (39.0, 39.0));
        let across = 1.75 - distance(p, (12.0, 18.0), (24.0, 18.0));
        let down = 1.75 - distance(p, (18.0, 12.0), (18.0, 24.0));
        let inside = ring.max(handle).max(across).max(down);
        ((inside + 0.5).clamp(0.0, 1.0) * 255.0) as u8
    };
    (0..SIDE * SIDE)
        .flat_map(|i| [0, 0, 0, alpha(i % SIDE, i / SIDE)])
        .collect()
}

pub fn icon() -> TrayIcon {
    TrayIcon::rgba(SIDE, SIDE, pixels()).template(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_strokes_are_opaque_and_the_rest_is_clear() {
        let pixels = pixels();
        assert_eq!(pixels.len(), 44 * 44 * 4);
        let alpha = |x: usize, y: usize| pixels[(y * 44 + x) * 4 + 3];
        assert_eq!(
            (alpha(18, 18), alpha(18, 5), alpha(34, 34)),
            (255, 255, 255)
        );
        assert_eq!((alpha(0, 0), alpha(12, 12), alpha(43, 0)), (0, 0, 0));
    }
}
