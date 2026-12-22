//! How tightly the source is framed. ADR 0001 keeps this part portable.

use crate::{CropInsets, SourcePoint, SourceRegion, SourceSize, clamp};

/// The portion of the source visible at `zoom`, centred as close to `center` as
/// the source edges allow. Zoom below 1x is clamped: there is nothing outside
/// the source to show.
///
/// # Panics
/// On an empty source. The one `die` in the design: the boundary parsers must
/// have rejected it before here.
pub fn visible_region(source: SourceSize, zoom: f64, center: SourcePoint) -> SourceRegion {
    assert!(
        source.width > 0.0 && source.height > 0.0,
        "visible_region: empty source {source:?}, boundary parsing let a bad transform through"
    );
    let zoom = zoom.max(1.0);
    let size = SourceSize {
        width: source.width / zoom,
        height: source.height / zoom,
    };
    let cx = clamp(center.x, size.width / 2.0, source.width - size.width / 2.0);
    let cy = clamp(
        center.y,
        size.height / 2.0,
        source.height - size.height / 2.0,
    );
    SourceRegion {
        origin: SourcePoint {
            x: cx - size.width / 2.0,
            y: cy - size.height / 2.0,
        },
        size,
    }
}

/// OBS crops are whole pixels. Opposite edges are derived by subtraction rather
/// than rounded independently, so the sum is exactly the source size and the
/// aspect ratio does not wobble by a pixel while panning.
pub fn crop_insets(source: SourceSize, region: SourceRegion) -> CropInsets {
    let left = clamp(region.origin.x.round(), 0.0, source.width);
    let top = clamp(region.origin.y.round(), 0.0, source.height);
    let width = clamp(region.size.width.round(), 0.0, source.width - left);
    let height = clamp(region.size.height.round(), 0.0, source.height - top);
    CropInsets {
        left,
        top,
        right: source.width - left - width,
        bottom: source.height - top - height,
    }
}

pub fn zoom_crop(source: SourceSize, zoom: f64, center: SourcePoint) -> (SourceRegion, CropInsets) {
    let region = visible_region(source, zoom, center);
    (region, crop_insets(source, region))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: SourceSize = SourceSize {
        width: 2940.0,
        height: 1912.0,
    };
    const MIDDLE: SourcePoint = SourcePoint {
        x: 1470.0,
        y: 956.0,
    };

    #[test]
    fn one_x_crops_nothing_and_shows_everything() {
        let (region, crop) = zoom_crop(SOURCE, 1.0, MIDDLE);
        assert_eq!(crop, CropInsets::default());
        assert_eq!(region.size, SOURCE);
        assert_eq!(
            zoom_crop(SOURCE, 0.25, MIDDLE).1,
            CropInsets::default(),
            "below 1x clamps"
        );
    }

    #[test]
    fn two_x_centred_is_symmetric() {
        let (_, crop) = zoom_crop(SOURCE, 2.0, MIDDLE);
        assert_eq!(crop.left, 735.0);
        assert_eq!((crop.left, crop.top), (crop.right, crop.bottom));
    }

    #[test]
    fn a_centre_past_an_edge_clamps_flush() {
        let (region, crop) = zoom_crop(SOURCE, 3.0, SourcePoint { x: 0.0, y: 0.0 });
        assert_eq!(region.origin, SourcePoint { x: 0.0, y: 0.0 });
        assert_eq!((crop.left, crop.right), (0.0, 1960.0));
        let (region, _) = zoom_crop(
            SOURCE,
            3.0,
            SourcePoint {
                x: 99_999.0,
                y: 99_999.0,
            },
        );
        assert!((region.origin.x + region.size.width - 2940.0).abs() < 1e-4);
        assert!((region.origin.y + region.size.height - 1912.0).abs() < 1e-4);
    }

    #[test]
    fn odd_sources_still_crop_in_whole_non_negative_pixels() {
        let odd = SourceSize {
            width: 2941.0,
            height: 1913.0,
        };
        let (_, crop) = zoom_crop(odd, 3.0, odd.center());
        for edge in [crop.left, crop.top, crop.right, crop.bottom] {
            assert!(edge >= 0.0 && edge.fract() == 0.0, "{crop:?}");
        }
    }

    #[test]
    #[should_panic(expected = "empty source")]
    fn an_empty_source_dies() {
        visible_region(
            SourceSize {
                width: 0.0,
                height: 10.0,
            },
            2.0,
            MIDDLE,
        );
    }
}
