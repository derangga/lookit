//! X11: all coordinates are physical pixels of the root window, origin top-left.

use lookit_core::{CaptureRect, CropInsets, Pointer, ScreenPoint, SourceSize, map_cursor};
use x11rb::atom_manager;
use x11rb::connection::Connection as _;
use x11rb::errors::ReplyError;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, MapState, Window};
use x11rb::rust_connection::RustConnection;

use super::{SourceGone, TargetError, Tracker};
use crate::capture::{CaptureSource, X11Window};

atom_manager! {
    Atoms: AtomsCookie {
        _NET_CLIENT_LIST,
        _NET_WM_NAME,
    }
}

/// `None` where zoom cannot work: Wayland, or no X server.
pub struct X11Tracker(Option<Display>);

struct Display {
    conn: RustConnection,
    // shortcut: only the first X screen, as nobody runs two. RandR monitors are
    // not X screens.
    root: Window,
    atoms: Atoms,
}

#[derive(Debug)]
pub enum X11Bound {
    /// The X server reuses ids, so `class` must still be its own.
    Window {
        id: Window,
        class: Vec<u8>,
        cut: CropInsets,
        border: bool,
    },
    /// OBS keeps capturing the area this monitor had, so it must not change.
    Monitor {
        index: usize,
        area: Area,
        cut: CropInsets,
    },
}

/// Pixels of the root window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Area {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Area {
    /// What is left of it after OBS's own crop.
    fn cut(self, cut: CropInsets) -> Option<CaptureRect> {
        CaptureRect::new(
            self.x + cut.left,
            self.y + cut.top,
            self.width - cut.left - cut.right,
            self.height - cut.top - cut.bottom,
            1.0,
        )
    }
}

/// An X server that runs inside Wayland only sees the cursor over X11 windows.
pub fn is_wayland() -> bool {
    wayland(|name| std::env::var(name).ok())
}

fn wayland(var: impl Fn(&str) -> Option<String>) -> bool {
    var("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || var("XDG_SESSION_TYPE").is_some_and(|v| v == "wayland")
}

impl X11Tracker {
    pub fn new() -> Self {
        Self((!is_wayland()).then(Display::open).flatten())
    }
}

impl Default for X11Tracker {
    fn default() -> Self {
        Self::new()
    }
}

impl Tracker for X11Tracker {
    type Bound = X11Bound;

    fn supported(&self) -> Result<(), TargetError> {
        self.0
            .as_ref()
            .map(|_| ())
            .ok_or(TargetError::UnsupportedSession)
    }

    fn bind(&self, source: &CaptureSource, size: SourceSize) -> Result<X11Bound, TargetError> {
        let display = self.0.as_ref().ok_or(TargetError::UnsupportedSession)?;
        display
            .find(source)
            .filter(|bound| {
                let now = display.locate(bound);
                now.is_ok_and(|(rect, _)| rect.is_some_and(|rect| rect.matches(size)))
            })
            .ok_or(TargetError::SourceNotFound)
    }

    fn sample(&self, bound: &X11Bound) -> Result<Pointer, SourceGone> {
        let display = self.0.as_ref().ok_or(SourceGone)?;
        // Hidden, or an unreadable cursor: hold the shot, it is not gone.
        Ok(match display.locate(bound)? {
            (Some(rect), Some(cursor)) => map_cursor(cursor, rect),
            _ => Pointer::Outside,
        })
    }
}

impl Display {
    fn open() -> Option<Self> {
        let (conn, _) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots.first()?.root;
        let atoms = Atoms::new(&conn).ok()?.reply().ok()?;
        Some(Self { conn, root, atoms })
    }

    fn find(&self, source: &CaptureSource) -> Option<X11Bound> {
        match source {
            CaptureSource::X11Window(wanted) => {
                let id = self.find_window(wanted)?;
                Some(X11Bound::Window {
                    id,
                    class: self.class(id),
                    cut: wanted.cut,
                    border: wanted.border,
                })
            }
            CaptureSource::X11Monitor { index, cut } => Some(X11Bound::Monitor {
                index: *index,
                area: self.monitor(*index).ok()??,
                cut: *cut,
            }),
            _ => None,
        }
    }

    /// OBS's order: the id while it is still listed, then the first window of
    /// that name and class, then the id whatever it is.
    fn find_window(&self, wanted: &X11Window) -> Option<Window> {
        let listed = self.client_list();
        if listed.contains(&wanted.id) {
            return Some(wanted.id);
        }
        let same = |&id: &Window| {
            self.name(id) == wanted.name && first_class(&self.class(id)) == wanted.class
        };
        listed.into_iter().find(same).or(Some(wanted.id))
    }

    fn client_list(&self) -> Vec<Window> {
        self.conn
            .get_property(
                false,
                self.root,
                self.atoms._NET_CLIENT_LIST,
                AtomEnum::ANY,
                0,
                4096,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| Some(reply.value32()?.collect()))
            .unwrap_or_default()
    }

    /// Empty when unset.
    fn property(&self, window: Window, name: Atom) -> Vec<u8> {
        self.conn
            .get_property(false, window, name, AtomEnum::ANY, 0, 4096)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map_or_else(Vec::new, |reply| reply.value)
    }

    fn class(&self, window: Window) -> Vec<u8> {
        self.property(window, AtomEnum::WM_CLASS.into())
    }

    /// shortcut: an old app's non-UTF-8 name only matches by id, decode it as
    /// OBS does if that bites.
    fn name(&self, window: Window) -> String {
        let utf8 = self.property(window, self.atoms._NET_WM_NAME);
        let name = if utf8.is_empty() {
            self.property(window, AtomEnum::WM_NAME.into())
        } else {
            utf8
        };
        or_unknown(&name)
    }

    /// Where a source and the cursor are right now. No rectangle while the
    /// source is there but not showing.
    fn locate(
        &self,
        bound: &X11Bound,
    ) -> Result<(Option<CaptureRect>, Option<ScreenPoint>), SourceGone> {
        match bound {
            X11Bound::Window {
                id,
                class,
                cut,
                border,
            } => self.locate_window(*id, class, *cut, *border),
            X11Bound::Monitor { index, area, cut } => {
                let now = self.monitor(*index).map_err(|_| SourceGone)?;
                if now != Some(*area) {
                    return Err(SourceGone);
                }
                Ok((area.cut(*cut), self.cursor()))
            }
        }
    }

    fn locate_window(
        &self,
        id: Window,
        class: &[u8],
        cut: CropInsets,
        border: bool,
    ) -> Result<(Option<CaptureRect>, Option<ScreenPoint>), SourceGone> {
        // Asked together, so a tick waits for the server once.
        let ask = || -> Result<_, ReplyError> {
            let attributes = self.conn.get_window_attributes(id)?;
            let geometry = self.conn.get_geometry(id)?;
            let origin = self.conn.translate_coordinates(id, self.root, 0, 0)?;
            let owner =
                self.conn
                    .get_property(false, id, AtomEnum::WM_CLASS, AtomEnum::ANY, 0, 4096)?;
            let cursor = self.conn.query_pointer(self.root)?;
            Ok((
                attributes.reply()?,
                geometry.reply()?,
                origin.reply()?,
                owner.reply()?.value,
                cursor.reply()?,
            ))
        };
        let (attributes, geometry, origin, owner, cursor) = ask().map_err(|_| SourceGone)?;
        if owner != class {
            return Err(SourceGone);
        }
        if attributes.map_state != MapState::VIEWABLE {
            return Ok((None, None));
        }
        // The picture starts at the border, which OBS takes off the size only
        // when it is told to include it.
        let edge = f64::from(geometry.border_width);
        let trimmed = if border { 2.0 * edge } else { 0.0 };
        let area = Area {
            x: f64::from(origin.dst_x) - edge,
            y: f64::from(origin.dst_y) - edge,
            width: f64::from(geometry.width) - trimmed,
            height: f64::from(geometry.height) - trimmed,
        };
        Ok((area.cut(cut), Some(point(cursor.root_x, cursor.root_y))))
    }

    /// `None` when there is no such monitor.
    fn monitor(&self, index: usize) -> Result<Option<Area>, ReplyError> {
        let all = self.conn.randr_get_monitors(self.root, true)?.reply()?;
        Ok(all.monitors.get(index).map(|m| Area {
            x: f64::from(m.x),
            y: f64::from(m.y),
            width: f64::from(m.width),
            height: f64::from(m.height),
        }))
    }

    fn cursor(&self) -> Option<ScreenPoint> {
        let at = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        Some(point(at.root_x, at.root_y))
    }
}

fn point(x: i16, y: i16) -> ScreenPoint {
    ScreenPoint {
        x: f64::from(x),
        y: f64::from(y),
    }
}

/// WM_CLASS is two terminated strings, and OBS saves the first.
fn first_class(property: &[u8]) -> String {
    or_unknown(property.split(|&b| b == 0).next().unwrap_or_default())
}

/// What OBS saves for a window that does not say.
fn or_unknown(text: &[u8]) -> String {
    if text.is_empty() {
        "unknown".into()
    } else {
        String::from_utf8_lossy(text).into_owned()
    }
}

/// Only tells "OBS is not running" apart from "its server is off".
pub(crate) fn obs_is_running() -> bool {
    std::fs::read_dir("/proc").is_ok_and(|all| {
        all.flatten()
            .any(|p| std::fs::read(p.path().join("comm")).is_ok_and(|name| name == b"obs\n"))
    })
}

#[cfg(test)]
mod tests {
    use lookit_core::SourcePoint;
    use x11rb::COPY_DEPTH_FROM_PARENT;
    use x11rb::protocol::xproto::{ConfigureWindowAux, CreateWindowAux, PropMode, WindowClass};
    use x11rb::wrapper::ConnectionExt as _;

    use super::*;

    #[test]
    fn wayland_is_told_from_x11() {
        let session = |display: &str, kind: &str| {
            let (display, kind) = (display.to_owned(), kind.to_owned());
            wayland(move |name| match name {
                "WAYLAND_DISPLAY" => Some(display.clone()),
                "XDG_SESSION_TYPE" => Some(kind.clone()),
                _ => None,
            })
        };
        assert!(session("wayland-0", ""));
        assert!(session("", "wayland"));
        assert!(!session("", "x11"));
        assert!(!wayland(|_| None));
    }

    #[test]
    fn without_a_display_zoom_is_unsupported() {
        let tracker = X11Tracker(None);
        assert_eq!(tracker.supported(), Err(TargetError::UnsupportedSession));
    }

    // The live tests move the cursor and open windows of their own.

    const CUT: CropInsets = CropInsets {
        left: 30.0,
        top: 20.0,
        right: 10.0,
        bottom: 5.0,
    };

    fn live() -> X11Tracker {
        let tracker = X11Tracker::new();
        assert_eq!(tracker.supported(), Ok(()));
        tracker
    }

    fn display(tracker: &X11Tracker) -> &Display {
        tracker.0.as_ref().unwrap()
    }

    fn size(width: f64, height: f64) -> SourceSize {
        SourceSize { width, height }
    }

    /// The sample with the cursor put at this pixel of the root window.
    fn at(tracker: &X11Tracker, bound: &X11Bound, x: f64, y: f64) -> Result<Pointer, SourceGone> {
        let Display { conn, root, .. } = display(tracker);
        conn.warp_pointer(x11rb::NONE, *root, 0, 0, 0, 0, x as i16, y as i16)
            .unwrap();
        tracker.sample(bound)
    }

    fn inside(x: f64, y: f64) -> Result<Pointer, SourceGone> {
        Ok(Pointer::Inside(SourcePoint { x, y }))
    }

    /// Listed as a window manager would.
    fn open(tracker: &X11Tracker, name: &str, class: &[u8], border: u16) -> Window {
        let Display { conn, root, atoms } = display(tracker);
        let id = conn.generate_id().unwrap();
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            id,
            *root,
            100,
            80,
            400,
            300,
            border,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().override_redirect(1),
        )
        .unwrap();
        let text = AtomEnum::STRING;
        conn.change_property8(PropMode::REPLACE, id, AtomEnum::WM_CLASS, text, class)
            .unwrap();
        conn.change_property8(
            PropMode::REPLACE,
            id,
            atoms._NET_WM_NAME,
            text,
            name.as_bytes(),
        )
        .unwrap();
        conn.map_window(id).unwrap();
        list(tracker, &[id]);
        id
    }

    fn list(tracker: &X11Tracker, windows: &[Window]) {
        let Display { conn, root, atoms } = display(tracker);
        let list = atoms._NET_CLIENT_LIST;
        conn.change_property32(PropMode::REPLACE, *root, list, AtomEnum::WINDOW, windows)
            .unwrap();
        conn.sync().unwrap();
    }

    fn window(id: Window, name: &str, class: &str, cut: CropInsets) -> X11Window {
        X11Window {
            id,
            name: name.into(),
            class: class.into(),
            cut,
            border: false,
        }
    }

    #[test]
    #[ignore = "needs an X server"]
    fn live_monitors() {
        let tracker = live();
        for index in 0..8 {
            let Some(area) = display(&tracker).monitor(index).unwrap() else {
                assert!(index > 0, "no monitors");
                break;
            };
            println!("{index}: {area:?}");
            let whole = CaptureSource::X11Monitor {
                index,
                cut: CropInsets::default(),
            };
            let full = size(area.width, area.height);
            assert!(
                tracker
                    .bind(&whole, size(area.width / 2.0, area.height))
                    .is_err()
            );
            let bound = tracker.bind(&whole, full).unwrap();
            let sample = at(&tracker, &bound, area.x + 50.0, area.y + 40.0);
            assert_eq!(sample, inside(50.0, 40.0));

            let cut = CaptureSource::X11Monitor { index, cut: CUT };
            assert!(tracker.bind(&cut, full).is_err(), "the crop is in the size");
            let bound = tracker
                .bind(&cut, size(area.width - 40.0, area.height - 25.0))
                .unwrap();
            let sample = at(&tracker, &bound, area.x + 50.0, area.y + 40.0);
            assert_eq!(sample, inside(20.0, 20.0));
            let sample = at(&tracker, &bound, area.x + 10.0, area.y + 40.0);
            assert_eq!(sample, Ok(Pointer::Outside), "in the part cropped off");
        }
        let missing = CaptureSource::X11Monitor {
            index: 99,
            cut: CropInsets::default(),
        };
        assert!(tracker.bind(&missing, size(1.0, 1.0)).is_err());
        let changed = X11Bound::Monitor {
            index: 0,
            area: Area {
                x: 7.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
            cut: CropInsets::default(),
        };
        assert_eq!(tracker.sample(&changed), Err(SourceGone), "rearranged");
    }

    #[test]
    #[ignore = "needs an X server"]
    fn live_window() {
        let tracker = live();
        let conn = &display(&tracker).conn;
        let id = open(&tracker, "Doc", b"app\0App\0", 0);
        let bind = |wanted, size| tracker.bind(&CaptureSource::X11Window(wanted), size);

        let by_id = window(id, "old name", "app", CropInsets::default());
        assert!(bind(by_id.clone(), size(800.0, 300.0)).is_err());
        let bound = bind(by_id, size(400.0, 300.0)).unwrap();
        assert_eq!(at(&tracker, &bound, 150.0, 90.0), inside(50.0, 10.0));
        assert_eq!(at(&tracker, &bound, 90.0, 90.0), Ok(Pointer::Outside));

        // It is followed as it moves.
        conn.configure_window(id, &ConfigureWindowAux::new().x(140))
            .unwrap();
        assert_eq!(at(&tracker, &bound, 150.0, 90.0), inside(10.0, 10.0));

        // A restarted app has another id, so its name and class find it.
        let again = window(1, "Doc", "app", CUT);
        let cut = bind(again, size(360.0, 275.0)).unwrap();
        assert_eq!(at(&tracker, &cut, 180.0, 110.0), inside(10.0, 10.0));
        for other in [window(1, "Doc", "b", CUT), window(1, "New", "app", CUT)] {
            assert!(bind(other, size(360.0, 275.0)).is_err());
        }

        conn.unmap_window(id).unwrap();
        assert_eq!(tracker.sample(&bound), Ok(Pointer::Outside), "minimised");
        conn.map_window(id).unwrap();
        assert_eq!(at(&tracker, &bound, 150.0, 90.0), inside(10.0, 10.0));

        let class = AtomEnum::WM_CLASS;
        conn.change_property8(PropMode::REPLACE, id, class, AtomEnum::STRING, b"b\0B\0")
            .unwrap();
        assert_eq!(tracker.sample(&bound), Err(SourceGone), "the id was reused");
        conn.destroy_window(id).unwrap();
        assert_eq!(tracker.sample(&bound), Err(SourceGone), "closed");
        list(&tracker, &[]);
    }
}
