//! The boundary for input settings: OBS JSON to what is captured.

use lookit_core::CropInsets;
use serde_json::Value;

use crate::tracker::TargetError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowId(pub u32);

/// The UUID OBS saved. Unlike a window id it is never recycled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayUuid(pub String);

/// Only what Lookit can zoom, so a bound tracker cannot hold anything else.
#[derive(Clone, Debug, PartialEq)]
pub enum CaptureSource {
    MacWindow(WindowId),
    MacDisplay(DisplayUuid),
    WinWindow(WinWindow),
    WinMonitor(MonitorId),
    X11Window(X11Window),
    /// By its place in RandR's list, which is all OBS saves.
    X11Monitor {
        index: usize,
        cut: CropInsets,
    },
}

/// Linux OBS saves the id, and the name and class to find it again by.
#[derive(Clone, Debug, PartialEq)]
pub struct X11Window {
    pub id: u32,
    pub name: String,
    pub class: String,
    pub cut: CropInsets,
    /// OBS's `include_border`.
    pub border: bool,
}

impl X11Window {
    fn parse(settings: &Value) -> Option<Self> {
        let mut parts = settings.get("capture_window")?.as_str()?.splitn(3, "\r\n");
        // OBS prints the id signed.
        let id = parts.next()?.parse::<i64>().ok()? as u32;
        let mut text = || parts.next().unwrap_or_default().to_owned();
        Some(Self {
            id,
            name: text(),
            class: text(),
            cut: cut(settings),
            border: flag(settings, "include_border"),
        })
    }
}

/// The crop a Linux capture applies itself, before the scene item's.
fn cut(settings: &Value) -> CropInsets {
    let side = |name| settings.get(name).and_then(Value::as_f64).unwrap_or(0.0);
    CropInsets {
        left: side("cut_left"),
        top: side("cut_top"),
        right: side("cut_right"),
        bottom: side("cut_bot"),
    }
}

fn flag(settings: &Value, name: &str) -> bool {
    settings.get(name).and_then(Value::as_bool).unwrap_or(false)
}

/// `unpicked` is the default OBS leaves out.
fn x11_monitor(settings: &Value, unpicked: i64) -> Result<CaptureSource, TargetError> {
    let index = settings.get("screen").map_or(Some(unpicked), Value::as_i64);
    let index = index.and_then(|index| usize::try_from(index).ok());
    index
        .map(|index| CaptureSource::X11Monitor {
            index,
            cut: cut(settings),
        })
        .ok_or(TargetError::SourceNotFound)
}

/// The device interface name OBS saved, or an older OBS's device name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorId(pub String);

/// Windows OBS saves no window id, only what the window looked like. OBS finds
/// it again by these rules, and so must we.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WinWindow {
    pub title: String,
    pub class: String,
    pub exe: String,
    pub priority: WinPriority,
    pub area: WinArea,
}

/// What has to match, in OBS's numbering: 0, 1, 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WinPriority {
    Class,
    Title,
    Exe,
}

/// Which part of the window OBS captures, and in whose pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WinArea {
    /// BitBlt: the client area, in the pixels the window itself draws. OBS
    /// ignores `client_area` for this method.
    Drawn,
    /// Windows Graphics Capture, without the title bar and borders.
    Client,
    /// Windows Graphics Capture, with them.
    Frame,
}

impl WinWindow {
    fn parse(settings: &Value) -> Option<Self> {
        let saved = settings.get("window")?.as_str()?;
        let mut parts = saved.split(':').map(|part| {
            // Decoded in OBS's order.
            part.replace("#3A", ":").replace("#22", "#")
        });
        let (title, class, exe) = (parts.next()?, parts.next()?, parts.next()?);
        let number = |name| settings.get(name).and_then(Value::as_i64).unwrap_or(0);
        let graphics_capture = match number("method") {
            1 => false,
            2 => true,
            _ => auto_uses_graphics_capture(&class),
        };
        // OBS omits defaults, and this one is true.
        let client = settings.get("client_area").and_then(Value::as_bool);
        let area = match (graphics_capture, client.unwrap_or(true)) {
            (false, _) => WinArea::Drawn,
            (true, true) => WinArea::Client,
            (true, false) => WinArea::Frame,
        };
        let priority = match number("priority") {
            1 => WinPriority::Title,
            2 => WinPriority::Exe,
            _ => WinPriority::Class,
        };
        Some(Self {
            title,
            class,
            exe,
            priority,
            area,
        })
    }

    /// OBS's `window_rating`: the lowest wins, and `None` never does.
    pub fn rating(&self, title: &str, class: &str, exe: &str) -> Option<u32> {
        let same_title = self.title.eq_ignore_ascii_case(title);
        let same_exe = self.exe.eq_ignore_ascii_case(exe);
        let generic = ["chrome", "sdl_app"]
            .iter()
            .any(|part| self.class.to_ascii_lowercase().contains(part));
        let uwp = matches!(
            self.class.as_str(),
            "Windows.UI.Core.CoreWindow" | "WinUIDesktopWin32WindowClass"
        );
        let priority = match self.priority {
            WinPriority::Class if generic => WinPriority::Title,
            priority => priority,
        };
        let other_title = u32::from(!same_title);
        if uwp {
            return (same_title && (priority != WinPriority::Exe || same_exe)).then_some(0);
        }
        match priority {
            WinPriority::Class => self
                .class
                .eq_ignore_ascii_case(class)
                .then_some(other_title + if same_exe { 0 } else { 0x1000 }),
            WinPriority::Title => same_title.then_some(0),
            WinPriority::Exe => same_exe.then_some(other_title),
        }
    }
}

/// OBS's automatic method, for a window of this class.
fn auto_uses_graphics_capture(class: &str) -> bool {
    const WHOLE: [&str; 15] = [
        "ApplicationFrameWindow",
        "Windows.UI.Core.CoreWindow",
        "WinUIDesktopWin32WindowClass",
        "GAMINGSERVICESUI_HOSTING_WINDOW_CLASS",
        "XLMAIN",
        "PPTFrameClass",
        "screenClass",
        "PodiumParent",
        "OpusApp",
        "OMain",
        "Framework::CFrame",
        "rctrl_renwnd32",
        "MSWinPub",
        "OfficeApp-Frame",
        "SDL_app",
    ];
    let lower = class.to_ascii_lowercase();
    lower.contains("chrome")
        || lower.contains("mozilla")
        || WHOLE.iter().any(|whole| whole.eq_ignore_ascii_case(class))
}

pub fn capture_source(input_kind: &str, settings: &Value) -> Result<CaptureSource, TargetError> {
    let unsupported = || TargetError::UnsupportedCapture {
        kind: input_kind.to_owned(),
        type_: None,
    };
    match input_kind {
        "monitor_capture" => settings
            .get("monitor_id")
            .and_then(Value::as_str)
            .map(|id| CaptureSource::WinMonitor(MonitorId(id.to_owned())))
            // Never picked, which OBS shows as nothing.
            .ok_or(TargetError::SourceNotFound),
        // macOS had a kind of this name too, which saved a number.
        "window_capture" => WinWindow::parse(settings)
            .map(CaptureSource::WinWindow)
            .ok_or_else(unsupported),
        "game_capture" => Err(unsupported()),
        // Of another X server, where this one's cursor means nothing.
        "xshm_input" | "xshm_input_v2"
            if flag(settings, "advanced") && settings.get("server").is_some_and(|s| s != "") =>
        {
            Err(unsupported())
        }
        "xshm_input" => x11_monitor(settings, 0),
        "xshm_input_v2" => x11_monitor(settings, -1),
        "xcomposite_input" => X11Window::parse(settings)
            .map(CaptureSource::X11Window)
            .ok_or(TargetError::SourceNotFound),
        kind if kind.starts_with("pipewire-") => Err(unsupported()),
        _ => mac_source(input_kind, settings),
    }
}

/// macOS `screen_capture` uses `type` 0 = display, 1 = window, 2 = application.
/// OBS omits defaults, so an absent `type` is a display.
///
/// `input_kind` only names the failure: the settings alone decide, as in the
/// Swift app. Its `application` field is stale after a re-pick and never read.
fn mac_source(input_kind: &str, settings: &Value) -> Result<CaptureSource, TargetError> {
    let type_ = settings.get("type");
    let source = match type_.map_or(Some(0), Value::as_i64) {
        Some(0) => settings
            .get("display_uuid")
            .and_then(Value::as_str)
            .map(|uuid| CaptureSource::MacDisplay(DisplayUuid(uuid.to_owned()))),
        Some(1) => settings
            .get("window")
            .and_then(Value::as_u64)
            .and_then(|id| u32::try_from(id).ok())
            .map(|id| CaptureSource::MacWindow(WindowId(id))),
        _ => None,
    };
    source.ok_or_else(|| TargetError::UnsupportedCapture {
        kind: input_kind.to_owned(),
        type_: type_.and_then(Value::as_i64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(settings: Value) -> Result<CaptureSource, TargetError> {
        capture_source("screen_capture", &settings)
    }
    fn window(id: u32) -> Result<CaptureSource, TargetError> {
        Ok(CaptureSource::MacWindow(WindowId(id)))
    }
    fn display(uuid: &str) -> Result<CaptureSource, TargetError> {
        Ok(CaptureSource::MacDisplay(DisplayUuid(uuid.into())))
    }
    fn unsupported(type_: Option<i64>) -> Result<CaptureSource, TargetError> {
        Err(TargetError::UnsupportedCapture {
            kind: "screen_capture".into(),
            type_,
        })
    }

    fn win(settings: Value) -> WinWindow {
        match capture_source("window_capture", &settings) {
            Ok(CaptureSource::WinWindow(window)) => window,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_windows_monitor_is_known_by_its_interface_name() {
        let id = r"\\?\DISPLAY#DEL4123#5&1a2b&0&UID4352#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}";
        assert_eq!(
            capture_source("monitor_capture", &json!({"monitor_id": id, "method": 2})),
            Ok(CaptureSource::WinMonitor(MonitorId(id.into())))
        );
        assert_eq!(
            capture_source("monitor_capture", &json!({})),
            Err(TargetError::SourceNotFound),
            "never picked"
        );
    }

    #[test]
    fn a_windows_window_is_decoded_with_obs_defaults() {
        let window = win(json!({"window": "a#3Ab #22#223A:Notepad:notepad.exe"}));
        assert_eq!(window.title, "a:b ##3A");
        assert_eq!(
            (window.class.as_str(), window.exe.as_str()),
            ("Notepad", "notepad.exe")
        );
        assert_eq!(window.priority, WinPriority::Class);
        for refused in [json!({"window": "a:b"}), json!({"window": 384}), json!({})] {
            assert!(capture_source("window_capture", &refused).is_err());
        }
        assert!(capture_source("game_capture", &json!({"window": "a:b:c"})).is_err());
    }

    #[test]
    fn the_client_area_setting_only_counts_for_graphics_capture() {
        let area = |class: &str, method: i64, client: Option<bool>| {
            let mut settings = json!({"window": format!("t:{class}:e"), "method": method});
            if let Some(client) = client {
                settings["client_area"] = client.into();
            }
            win(settings).area
        };
        assert_eq!(area("Notepad", 0, None), WinArea::Drawn);
        assert_eq!(area("Notepad", 0, Some(false)), WinArea::Drawn);
        assert_eq!(area("Notepad", 2, None), WinArea::Client, "the default");
        assert_eq!(area("Notepad", 2, Some(false)), WinArea::Frame);
        assert_eq!(area("Chrome_WidgetWin_1", 0, Some(false)), WinArea::Frame);
        assert_eq!(area("Chrome_WidgetWin_1", 1, None), WinArea::Drawn);
        assert_eq!(area("xlmain", 0, None), WinArea::Client);
    }

    #[test]
    fn windows_are_rated_as_obs_rates_them() {
        let rate = |class: &str, priority: i64, other: (&str, &str, &str)| {
            let saved = json!({"window": format!("Doc:{class}:app.exe"), "priority": priority});
            win(saved).rating(other.0, other.1, other.2)
        };
        // By class.
        assert_eq!(rate("Edit", 0, ("doc", "EDIT", "APP.exe")), Some(0));
        assert_eq!(rate("Edit", 0, ("New", "Edit", "app.exe")), Some(1));
        assert_eq!(rate("Edit", 0, ("Doc", "Edit", "b.exe")), Some(0x1000));
        assert_eq!(rate("Edit", 0, ("Doc", "Other", "app.exe")), None);
        // A class many apps share falls back to the title.
        let chrome = "Chrome_WidgetWin_1";
        assert_eq!(rate(chrome, 0, ("New", chrome, "app.exe")), None);
        assert_eq!(rate(chrome, 0, ("Doc", "Other", "b.exe")), Some(0));
        // By title, then by program.
        assert_eq!(rate("Edit", 1, ("Doc", "Other", "b.exe")), Some(0));
        assert_eq!(rate("Edit", 1, ("New", "Edit", "app.exe")), None);
        assert_eq!(rate("Edit", 2, ("New", "Other", "app.exe")), Some(1));
        assert_eq!(rate("Edit", 2, ("Doc", "Edit", "b.exe")), None);
        // UWP is always by title.
        let uwp = "Windows.UI.Core.CoreWindow";
        assert_eq!(rate(uwp, 0, ("New", uwp, "app.exe")), None);
        assert_eq!(rate(uwp, 2, ("Doc", uwp, "b.exe")), None);
        assert_eq!(rate(uwp, 2, ("Doc", uwp, "app.exe")), Some(0));
    }

    #[test]
    fn an_x11_monitor_is_an_index_with_a_crop() {
        let monitor = |index, cut| Ok(CaptureSource::X11Monitor { index, cut });
        let none = CropInsets::default();
        let parse = |settings| capture_source("xshm_input_v2", &settings);
        assert_eq!(parse(json!({"screen": 1})), monitor(1, none));
        let cut = CropInsets {
            left: -4.0,
            top: 3.0,
            right: 2.0,
            bottom: 1.0,
        };
        let settings = json!({"screen": 0, "cut_left": -4, "cut_top": 3,
                              "cut_right": 2, "cut_bot": 1});
        assert_eq!(parse(settings), monitor(0, cut));

        let missing = Err(TargetError::SourceNotFound);
        assert_eq!(parse(json!({})), missing, "never picked");
        assert_eq!(parse(json!({"screen": -1})), missing);
        let old = capture_source("xshm_input", &json!({}));
        assert_eq!(old, monitor(0, none), "the old kind starts at the first");

        assert!(parse(json!({"screen": 0, "advanced": true, "server": ":1"})).is_err());
        // Left over from when "advanced" was on.
        assert!(parse(json!({"screen": 0, "server": ":1"})).is_ok());
        assert!(parse(json!({"screen": 0, "advanced": true, "server": ""})).is_ok());
    }

    #[test]
    fn an_x11_window_is_its_id_name_and_class() {
        let parse = |settings| capture_source("xcomposite_input", &settings);
        let window = |settings| match parse(settings) {
            Ok(CaptureSource::X11Window(window)) => window,
            other => panic!("{other:?}"),
        };
        let saved = "46137347\r\nDoc - a: b\r\nfirefox";
        let found = window(json!({"capture_window": saved, "cut_top": 8}));
        assert_eq!(found.id, 46_137_347);
        assert_eq!((&*found.name, &*found.class), ("Doc - a: b", "firefox"));
        assert_eq!((found.cut.top, found.border), (8.0, false));
        assert!(window(json!({"capture_window": saved, "include_border": true})).border);
        let high = window(json!({"capture_window": "-1\r\na\r\nb"}));
        assert_eq!(high.id, u32::MAX, "printed signed");
        for never in [json!({}), json!({"capture_window": ""})] {
            assert_eq!(parse(never), Err(TargetError::SourceNotFound));
        }
        let pipewire = capture_source("pipewire-screen-capture-source", &json!({}));
        assert!(matches!(
            pipewire,
            Err(TargetError::UnsupportedCapture { .. })
        ));
    }

    #[test]
    fn a_window_capture_yields_its_id() {
        let chrome = json!({"application": "com.google.Chrome", "display_uuid": "37D8",
                            "type": 1, "window": 384});
        assert_eq!(parse(chrome), window(384), "application is ignored");
        assert_eq!(parse(json!({"type": 1, "window": 37})), window(37));
    }

    #[test]
    fn a_display_capture_may_omit_its_type() {
        assert_eq!(
            parse(json!({"type": 0, "display_uuid": "37D8"})),
            display("37D8")
        );
        assert_eq!(parse(json!({"display_uuid": "37D8"})), display("37D8"));
    }

    #[test]
    fn the_rest_is_unsupported_and_says_which_type() {
        assert_eq!(parse(json!({"type": 0})), unsupported(Some(0)));
        assert_eq!(parse(json!({})), unsupported(None));
        assert_eq!(
            parse(json!({"type": 2, "application": "com.apple.Safari"})),
            unsupported(Some(2))
        );
        assert_eq!(parse(json!({"type": 1})), unsupported(Some(1)));
        assert_eq!(
            parse(json!({"type": 1, "window": 4_294_967_296_u64})),
            unsupported(Some(1))
        );
        assert_eq!(
            parse(json!({"type": "1", "display_uuid": "37D8"})),
            unsupported(None),
            "a mistyped type is not the default"
        );
    }
}
