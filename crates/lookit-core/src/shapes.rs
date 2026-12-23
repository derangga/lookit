//! §1 Shapes. See CONTEXT.md for what these words mean.

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SceneName(pub String);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SceneItemId(pub i64);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InputName(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InputKind(pub String);

/// A point in the captured source's own pixel space, origin top-left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourcePoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourceSize {
    pub width: f64,
    pub height: f64,
}

impl SourceSize {
    pub fn center(self) -> SourcePoint {
        SourcePoint {
            x: self.width / 2.0,
            y: self.height / 2.0,
        }
    }
}

/// The portion of the source on screen. At 1x this is the whole source.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourceRegion {
    pub origin: SourcePoint,
    pub size: SourceSize,
}

impl SourceRegion {
    pub fn center(self) -> SourcePoint {
        SourcePoint {
            x: self.origin.x + self.size.width / 2.0,
            y: self.origin.y + self.size.height / 2.0,
        }
    }
}

/// What OBS consumes: how much to trim off each edge of the source.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CropInsets {
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

/// A point in global screen coordinates, origin top-left of the primary display.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenPoint {
    pub x: f64,
    pub y: f64,
}

/// Where a source sits on screen, plus the scale relating those units to source
/// pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CaptureRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
}

impl CaptureRect {
    /// `None` for anything degenerate. This rejection is what lets
    /// `visible_region` treat an empty source as a die.
    pub fn new(x: f64, y: f64, width: f64, height: f64, scale: f64) -> Option<Self> {
        (width > 0.0 && height > 0.0 && scale > 0.0).then_some(Self {
            x,
            y,
            width,
            height,
            scale,
        })
    }

    pub fn source_size(self) -> SourceSize {
        SourceSize {
            width: self.width * self.scale,
            height: self.height * self.scale,
        }
    }

    /// Whether this is plausibly the source OBS is capturing. What OBS saved can
    /// be stale and name someone else's window, and the size is the only
    /// cross-check that needs no permission.
    ///
    /// shortcut: two same-sized windows look identical, upgrade if that bites.
    pub fn matches(self, source: SourceSize) -> bool {
        const TOLERANCE: f64 = 2.0;
        let own = self.source_size();
        (own.width - source.width).abs() <= TOLERANCE
            && (own.height - source.height).abs() <= TOLERANCE
    }
}

/// The minimum needed about a scene item in order to pick a Target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SceneItemSummary {
    pub id: SceneItemId,
    pub input_name: InputName,
    pub kind: InputKind,
}

impl InputKind {
    /// Cameras are excluded by not being listed here, never by name (invariant 3).
    pub fn is_capture(&self) -> bool {
        matches!(
            self.0.as_str(),
            "screen_capture"
                | "display_capture"
                | "window_capture"
                | "monitor_capture"
                | "game_capture"
                | "xshm_input"
                | "xshm_input_v2"
                | "xcomposite_input"
                | "pipewire-screen-capture-source"
                | "pipewire-desktop-capture-source"
                | "pipewire-window-capture-source"
        )
    }
}
