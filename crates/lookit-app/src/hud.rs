//! The HUD: the preview or what is wrong, over one row of chips. Its handlers
//! only send on channels and move the HUD.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use lookit::config;
use lookit::obs::ObsClient;
use lookit::preview::{self, Frame};
use lookit::session::{Command, Snapshot, status};
use lookit_core::SceneName;
use rune::{
    Align, AppHandle, Color, Cx, Drag, El, Icon, ImageLimits, KeyPolicy, MacVisualEffectMaterial,
    MaterialParams, OverlayHandle, OverlayInput, OverlayOptions, OverlayPlacement, OverlaySpec,
    OverlaySupport, Phase, Pixels, PopupItem, PopupMenu, Spring, SurfaceFit, SystemMaterial,
    TextStyle, Tx, col, el, icon, oklcha, row, text,
};
use tokio::sync::{mpsc, watch};

use crate::State;
use crate::native;

const PREVIEW_WIDTH: f32 = 280.0;
const CHIP: f32 = 32.0;
const SCENE_WIDTH: f32 = 46.0;
/// Fixed, so that 1x and 1.5x do not shuffle the row under the pointer.
const ZOOM_WIDTH: f32 = 50.0;
const WIDTH: f32 = PREVIEW_WIDTH + 2.0 * 10.0;
const TOP: f32 = 8.0;
const BOTTOM: f32 = 6.0;
const SPACE: f32 = 4.0;

/// Springs, so that a second click turns the motion around where it is. Closing
/// is quicker: by then the user is done with the preview.
const OPEN_MOTION: Spring = Spring::new(0.28, 0.0);
const CLOSE_MOTION: Spring = Spring::new(0.22, 0.0);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Default)]
pub struct Screens {
    /// Each display's work area, the primary's first.
    pub work: Vec<Rect>,
    pub primary_height: f64,
}

/// What the preview box holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Preview {
    image: bool,
    dimmed: bool,
    cut: u64,
}

/// `decoded` is how the frame's JPEG went, if it was a new one.
fn next_preview(last: Preview, frame: &Frame, decoded: Option<bool>) -> Preview {
    let cut = frame.cut;
    if frame.jpeg.is_none() {
        return Preview {
            cut,
            ..Preview::default()
        };
    }
    Preview {
        // A picture from before a cut never comes back.
        image: last.image && last.cut == cut || decoded == Some(true),
        dimmed: frame.stale || decoded == Some(false),
        cut,
    }
}

/// `None` if a newer frame arrived meanwhile: this picture may be of a scene
/// already left.
async fn decode(
    frames: &watch::Receiver<Frame>,
    jpeg: Arc<[u8]>,
) -> Option<Result<(u32, u32, Vec<u8>), impl std::fmt::Display>> {
    // Twice the box, for Retina, and for a canvas taller than wide.
    let image = rune::decode_rgba_scaled(jpeg, 1120, ImageLimits::default()).await;
    (!frames.has_changed().unwrap_or(false)).then_some(image)
}

pub struct HudState {
    snapshot: Snapshot,
    pixels: Pixels,
    preview: Preview,
    expanded: bool,
    /// Collapsed, but still moving: the window keeps its full size until then.
    closing: bool,
    /// Counts the presses, so only the last one's motion settles.
    toggles: u32,
    number: Option<u32>,
    /// Capture exclusion is in force: without it the HUD never shows.
    allowed: bool,
    placed: bool,
    /// Where the user put it, which may be on a display that is gone for now.
    saved: Option<(f64, f64)>,
    /// The bottom-left corner now.
    origin: (f64, f64),
    /// The pointer and the origin at the press.
    drag: Option<((f64, f64), (f64, f64))>,
    obs_installed: bool,
    commands: mpsc::UnboundedSender<Command>,
    visible: watch::Sender<bool>,
    window: Arc<OnceLock<OverlayHandle<HudState>>>,
}

impl HudState {
    fn new(
        commands: mpsc::UnboundedSender<Command>,
        visible: watch::Sender<bool>,
        pixels: Pixels,
    ) -> Self {
        Self {
            snapshot: Snapshot::default(),
            pixels,
            preview: Preview::default(),
            expanded: true,
            closing: false,
            toggles: 0,
            number: None,
            allowed: false,
            placed: false,
            saved: None,
            origin: (0.0, 0.0),
            drag: None,
            obs_installed: true,
            commands,
            visible,
            window: Arc::default(),
        }
    }

    fn size(&self) -> (f32, f32) {
        self.size_with(self.expanded)
    }

    /// The window's own size does not animate: the HUD moves inside it.
    fn window_size(&self) -> (f32, f32) {
        self.size_with(self.expanded || self.closing)
    }

    fn size_with(&self, preview: bool) -> (f32, f32) {
        let height = if preview {
            TOP + preview_height(self.snapshot.canvas) + SPACE + CHIP + BOTTOM
        } else {
            TOP + CHIP + BOTTOM
        };
        (WIDTH, height)
    }

    /// Put the HUD where `origin` says, at the size it is now.
    fn place(&self, screens: &Screens) {
        if let Some(window) = self.window.get() {
            let rect = placement(self.origin, self.window_size(), screens.primary_height);
            window.set_placement(Some(rect));
        }
    }

    fn settle(&mut self, screens: &Screens) {
        let size = self.size();
        let size = (f64::from(size.0), f64::from(size.1));
        self.origin = hud_origin(self.saved, &screens.work, size);
        self.place(screens);
    }

    fn shown(&self) -> bool {
        self.allowed && self.placed
    }

    fn show_if_ready(&self) {
        if !self.shown() {
            return;
        }
        // Only now: the feed takes no screenshot for a HUD nobody can see.
        self.visible.send_replace(self.expanded);
        if let Some(window) = self.window.get() {
            window.show();
        }
    }

    /// The first Snapshot carries the saved position.
    pub fn draw(&mut self, snapshot: Snapshot) {
        let resized = self.snapshot.canvas != snapshot.canvas;
        self.snapshot = snapshot;
        if !self.placed {
            let at = self.snapshot.hud;
            self.saved = at.x.zip(at.y);
            self.placed = true;
            self.settle(&native::screens());
            self.show_if_ready();
        } else if resized {
            self.place(&native::screens());
        }
    }

    fn connected(&self) -> bool {
        self.snapshot.connection.is_usable()
    }

    fn send(&self, command: Command) {
        // A session that is gone has already quit the app.
        let _ = self.commands.send(command);
    }

    fn toggle_preview(&mut self) {
        self.expanded = !self.expanded;
        self.closing = !self.expanded;
        self.toggles += 1;
        if self.expanded {
            self.visible.send_replace(self.shown());
            self.place(&native::screens());
        }
        if let Some(window) = self.window.get() {
            follow(window.clone(), self.toggles, self.motion());
        }
    }

    fn motion(&self) -> Spring {
        if self.expanded {
            OPEN_MOTION
        } else {
            CLOSE_MOTION
        }
    }

    /// The motion of press `toggle` is over. Until now a closing preview stayed
    /// live, so it leaves as a picture and not as an empty box.
    fn settled(&mut self, toggle: u32) {
        if toggle == self.toggles && self.closing {
            self.closing = false;
            self.visible.send_replace(false);
            self.place(&native::screens());
        }
    }

    fn displays_changed(&mut self, screens: &Screens) {
        // A drag still holds the old origin, maybe on the display that left.
        self.drag = None;
        if self.placed {
            self.settle(screens);
        }
    }

    /// It follows the pointer. Its new position is sent once, on release.
    fn dragged(&mut self, phase: Phase, cancelled: bool, pointer: (f64, f64)) {
        if phase == Phase::Down {
            self.drag = Some((pointer, self.origin));
            return;
        }
        let Some((start, from)) = self.drag else {
            return;
        };
        let to = if cancelled {
            from
        } else {
            (from.0 + pointer.0 - start.0, from.1 + pointer.1 - start.1)
        };
        if to != self.origin {
            self.origin = to;
            self.place(&native::screens());
        }
        if phase == Phase::Up {
            self.drag = None;
            if to != from {
                self.saved = Some(to);
                self.send(Command::MoveHud(config::Hud {
                    x: Some(to.0),
                    y: Some(to.1),
                }));
            }
        }
    }
}

/// The preview takes the canvas's shape, 16:9 until OBS says.
fn preview_height(canvas: Option<(u32, u32)>) -> f32 {
    let (width, height) = canvas.filter(|c| c.0 > 0 && c.1 > 0).unwrap_or((16, 9));
    (PREVIEW_WIDTH * height as f32 / width as f32).round()
}

/// The saved position while it is mostly on a display, otherwise the bottom
/// right of the primary's work area, which `screens` lists first.
fn hud_origin(saved: Option<(f64, f64)>, screens: &[Rect], size: (f64, f64)) -> (f64, f64) {
    const MARGIN: f64 = 24.0;
    let on = |(x, y): &(f64, f64)| {
        screens.iter().any(|s| {
            (s.x - size.0 + MARGIN..=s.x + s.width - MARGIN).contains(x)
                && (s.y - size.1 + MARGIN..=s.y + s.height - MARGIN).contains(y)
        })
    };
    saved.filter(on).unwrap_or_else(|| {
        screens.first().map_or((MARGIN, MARGIN), |s| {
            (s.x + s.width - size.0 - MARGIN, s.y + MARGIN)
        })
    })
}

/// The one conversion: from a bottom-left corner, y up, to Rune's points from
/// the primary display's top-left.
fn placement(origin: (f64, f64), size: (f32, f32), primary_height: f64) -> OverlayPlacement {
    OverlayPlacement::Rect {
        x: origin.0 as f32,
        y: (primary_height - origin.1) as f32 - size.1,
        width: size.0,
        height: size.1,
    }
}

/// `1`, `1.5`, `2`.
fn stop_label(stop: f64) -> String {
    if stop == stop.round() {
        format!("{stop:.0}")
    } else {
        format!("{stop:.1}")
    }
}

fn zoom_title(stop: f64) -> String {
    stop_label(stop) + "x"
}

/// Nearest rather than exact, so a stops reload never leaves nothing ticked.
fn nearest_stop_index(stops: &[f64], current: f64) -> Option<usize> {
    (0..stops.len()).min_by(|&a, &b| {
        (stops[a] - current)
            .abs()
            .total_cmp(&(stops[b] - current).abs())
    })
}

fn zoom_menu(stops: &[f64], current: f64) -> PopupMenu {
    let ticked = nearest_stop_index(stops, current);
    let header = PopupItem::new("header", "Zoom level").enabled(false);
    PopupMenu::new()
        .item(header)
        .items(stops.iter().enumerate().map(|(index, &stop)| {
            PopupItem::new(stop.to_string(), zoom_title(stop)).checked(Some(index) == ticked)
        }))
}

const OPEN: &str = "open";
const SCENE: &str = "scene:";

fn scene_menu(scenes: &[SceneName], current: Option<&SceneName>) -> PopupMenu {
    let mut menu = PopupMenu::new();
    if !scenes.is_empty() {
        menu = menu
            .item(PopupItem::new("header", "Scene").enabled(false))
            .items(scenes.iter().map(|scene| {
                PopupItem::new(format!("{SCENE}{}", scene.0), scene.0.clone())
                    .checked(current == Some(scene))
            }))
            .separator();
    }
    menu.item(PopupItem::new(OPEN, "Open OBS"))
}

/// AppKit draws the shadow from the window's pixels, but only looks again when
/// the window resizes, which it does not while the HUD moves inside it.
fn follow(window: OverlayHandle<HudState>, toggle: u32, motion: Spring) {
    std::thread::spawn(move || {
        let length = motion.settling_duration(0.002) + 0.05;
        let end = Instant::now() + Duration::from_secs_f32(length);
        while Instant::now() < end {
            std::thread::sleep(Duration::from_millis(16));
            window.update_if(|hud: &mut HudState, _| {
                hud.number.inspect(|number| native::redraw_shadow(*number));
                false
            });
        }
        window.update(move |hud: &mut HudState, tx| {
            tx.instant();
            hud.settled(toggle);
        });
    });
}

fn open_obs() {
    std::thread::spawn(|| {
        if let Err(error) = native::open_obs() {
            eprintln!("lookit: could not open OBS: {error}");
        }
    });
}

// Drawn here: an exported SF Symbol's license does not allow embedding it.
macro_rules! icons {
    ($($name:ident = $body:literal;)*) => {$(
        static $name: Icon = Icon { name: stringify!($name), view: 16.0, body: $body };
    )*};
}

icons! {
    QUIT = r#"<path d="M3.5 3.5L12.5 12.5M12.5 3.5L3.5 12.5" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"/>"#;
    EYE = r#"<path d="M1 8C2.6 5 5 3.5 8 3.5S13.4 5 15 8C13.4 11 11 12.5 8 12.5S2.6 11 1 8Z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" fill="none"/><circle cx="8" cy="8" r="2.2" fill="currentColor"/>"#;
    EYE_OFF = r#"<path d="M1 8C2.6 5 5 3.5 8 3.5S13.4 5 15 8C13.4 11 11 12.5 8 12.5S2.6 11 1 8Z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" fill="none"/><circle cx="8" cy="8" r="2.2" fill="currentColor"/><path d="M2.5 13.5L13.5 2.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>"#;
    CAMERA = r#"<rect x="1" y="4" width="9.5" height="8" rx="2" fill="currentColor"/><path d="M11.5 7L15 4.8V11.2L11.5 9Z" fill="currentColor"/>"#;
    RESET = r#"<path d="M3.8 5.2A5 5 0 1 0 8 3H5.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" fill="none"/><path d="M7.3 0.8L5 3L7.3 5.2" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
    CHEVRON = r#"<path d="M3 6L8 11L13 6" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#;
}

/// The text colour at some strength, for the appearance in force.
fn ink(dark: bool, alpha: f32) -> Color {
    oklcha(if dark { 1.0 } else { 0.0 }, 0.0, 0.0, alpha)
}

fn chip(dark: bool, key: &'static str, width: f32, enabled: bool, help: String) -> El {
    let chip = row()
        .key(key)
        .size(width, CHIP)
        .radius(8.0)
        .center()
        .gap(3.0)
        .fill(ink(dark, 0.08))
        .border(1.0, ink(dark, 0.18))
        .help(help)
        .disabled(!enabled);
    if enabled {
        chip.press_fill(ink(dark, 0.18)).press_scale(0.97)
    } else {
        chip.opacity(0.4)
    }
}

fn glyph(dark: bool, which: &'static Icon, size: f32) -> El {
    icon(which, size).color(ink(dark, 0.85))
}

fn view(hud: &HudState, cx: &mut Cx<HudState>) -> El {
    let dark = cx.system_dark();
    let status = status(&hud.snapshot);
    let (width, height) = hud.size();
    let motion = hud.motion();

    let material = MaterialParams::new().macos_material(MacVisualEffectMaterial::HudWindow);
    let mut body = col()
        .key("body")
        .w(width)
        .animated_height(height, motion)
        .justify_end()
        .px(10.0)
        .pb(BOTTOM)
        .gap(SPACE)
        .radius(12.0)
        .clip_rounded(12.0)
        .system_material_with(SystemMaterial::Popover, material)
        .on_drag(|hud: &mut HudState, drag: &mut Drag, _: &mut Tx| {
            hud.dragged(drag.phase, drag.cancelled(), native::pointer());
        });
    if cfg!(windows) {
        // There the material is a build option of Rune's, and draws nothing.
        body = body.fill(oklcha(if dark { 0.27 } else { 0.95 }, 0.0, 0.0, 1.0));
    }
    if hud.expanded || hud.closing {
        // It stays where it is and the top edge moves over it, while it shrinks a
        // little toward the row that brings it back.
        let shown = if hud.expanded { 1.0 } else { 0.0 };
        body = body.child(
            preview(hud, dark, status.as_deref())
                .origin(0.5, 1.0)
                .scale(0.96 + 0.04 * shown)
                .scale_motion(motion)
                .opacity(shown)
                .opacity_motion(motion),
        );
    }
    let body = body.child(controls(hud, dark, status));
    // The bottom edge is the fixed one.
    col().w_full().h_full().justify_end().child(body)
}

/// The picture and what is wrong share one box: when there is something to say,
/// there is no picture worth showing.
fn preview(hud: &HudState, dark: bool, status: Option<&str>) -> El {
    let height = preview_height(hud.snapshot.canvas);
    let well = row()
        .key("preview")
        .size(PREVIEW_WIDTH, height)
        .radius(8.0)
        .center()
        .fill(oklcha(0.6, 0.0, 0.0, 0.22));
    match status {
        Some(status) => well.child(
            text(status.to_string())
                .w(PREVIEW_WIDTH - 16.0)
                .font(TextStyle::new(11.0, 400.0))
                .color(ink(dark, 0.75))
                .align(Align::Center)
                .max_lines(3)
                .help(status),
        ),
        None if hud.preview.image => well.child(
            el().size(PREVIEW_WIDTH, height)
                .radius(8.0)
                .pixels_fit(&hud.pixels, SurfaceFit::Fit)
                .opacity(if hud.preview.dimmed { 0.4 } else { 1.0 }),
        ),
        None => well,
    }
}

fn controls(hud: &HudState, dark: bool, status: Option<String>) -> El {
    let connected = hud.connected();
    let eye = if hud.expanded {
        "Hide preview".into()
    } else {
        // Collapsed, the box that says what is wrong is not on screen.
        status.unwrap_or_else(|| "Show preview".into())
    };
    let scene = match &hud.snapshot.scene {
        Some(scene) => format!("Scene: {}", scene.0),
        None => "Scene".into(),
    };

    let quit = chip(dark, "quit", CHIP, true, "Quit Lookit".into())
        .child(glyph(dark, &QUIT, 13.0))
        .on_press(|hud: &mut HudState, _: &mut Tx| hud.send(Command::Quit));
    let hide = chip(dark, "eye", CHIP, true, eye)
        .child(glyph(
            dark,
            if hud.expanded { &EYE } else { &EYE_OFF },
            16.0,
        ))
        .on_press(|hud: &mut HudState, tx: &mut Tx| {
            tx.animated();
            hud.toggle_preview();
        });
    let scenes = chip(dark, "scene", SCENE_WIDTH, hud.obs_installed, scene)
        .child(glyph(dark, &CAMERA, 16.0))
        .child(glyph(dark, &CHEVRON, 8.0))
        .on_press(|hud: &mut HudState, tx: &mut Tx| {
            if !hud.obs_installed {
                return;
            }
            let menu = scene_menu(&hud.snapshot.scenes, hud.snapshot.scene.as_ref());
            tx.popup_menu(
                menu,
                "scene",
                |hud: &mut HudState, picked, _| match picked {
                    Some(OPEN) => open_obs(),
                    Some(id) => {
                        if let Some(name) = id.strip_prefix(SCENE) {
                            hud.send(Command::SwitchScene(SceneName(name.into())));
                        }
                    }
                    None => {}
                },
            );
        });
    let reset = chip(dark, "reset", CHIP, connected, "reset".into())
        .child(glyph(dark, &RESET, 15.0))
        .on_press(|hud: &mut HudState, _: &mut Tx| {
            if hud.connected() {
                hud.send(Command::Reset);
            }
        });
    let zoom = chip(dark, "zoom", ZOOM_WIDTH, connected, "Zoom level".into())
        .child(
            text(zoom_title(hud.snapshot.zoom))
                .font(TextStyle::new(12.0, 500.0).features("tnum"))
                .color(ink(dark, 0.85)),
        )
        .child(glyph(dark, &CHEVRON, 8.0))
        .on_press(|hud: &mut HudState, tx: &mut Tx| {
            if !hud.connected() {
                return;
            }
            let menu = zoom_menu(&hud.snapshot.stops, hud.snapshot.zoom);
            tx.popup_menu(menu, "zoom", |hud: &mut HudState, picked, _| {
                if let Some(stop) = picked.and_then(|id| id.parse().ok()) {
                    hud.send(Command::ZoomTo(stop));
                }
            });
        });

    // The gap keeps Quit away from the chips pressed mid-demo.
    row()
        // Or it is a new row, fading in, whenever the preview above comes or goes.
        .key("controls")
        .size(PREVIEW_WIDTH, CHIP)
        .gap(8.0)
        .child(quit)
        .child(hide)
        .child(el().grow(1.0))
        .child(scenes)
        .child(reset)
        .child(zoom)
}

/// What the session's thread holds of the HUD.
pub struct HudEnd {
    window: OverlayHandle<HudState>,
    pixels: Pixels,
    visible: watch::Receiver<bool>,
}

pub fn start(app: &AppHandle<State>, commands: mpsc::UnboundedSender<Command>) -> HudEnd {
    // Makes it visible to a screenshot, for the verification script only.
    let capturable = std::env::var("LOOKIT_HUD_CAPTURABLE").is_ok_and(|v| v == "1");
    let (visible, visible_rx) = watch::channel(false);
    let pixels = Pixels::new();
    HudEnd {
        window: open(app, commands, visible, pixels.clone(), capturable),
        pixels,
        visible: visible_rx,
    }
}

impl HudEnd {
    pub fn draw(&self, snapshot: Snapshot) {
        self.window.update(move |hud, tx| {
            // Rune would animate the change, on a HUD that resizes at once.
            tx.instant();
            hud.draw(snapshot);
        });
    }

    /// Ends once the session drops its sender.
    pub async fn show_previews(&self, obs: Arc<ObsClient>, snapshots: watch::Receiver<Snapshot>) {
        let (frame_tx, frames) = watch::channel(Frame::default());
        tokio::join!(
            preview::feed(obs, snapshots, self.visible.clone(), frame_tx),
            show_frames(frames, self.pixels.clone(), self.window.clone()),
        );
    }
}

/// Created hidden. `capturable` is for the verification script only.
fn open(
    app: &AppHandle<State>,
    commands: mpsc::UnboundedSender<Command>,
    visible: watch::Sender<bool>,
    pixels: Pixels,
    capturable: bool,
) -> OverlayHandle<HudState> {
    let slot = Arc::new(OnceLock::new());
    let shared = slot.clone();
    let window = app.overlay(move || {
        let popups_hidden = capturable || native::hide_popups_from_capture();
        let options = OverlayOptions {
            exclude_from_capture: !capturable,
            // A click never focuses or activates.
            keys: KeyPolicy::None,
            input: OverlayInput::All,
            // Without this a hidden window is not created until it shows,
            // and whether it may show is only known once it is created.
            prewarm: true,
            ..OverlayOptions::default()
        };
        let mut hud = HudState::new(commands, visible, pixels);
        hud.obs_installed = native::obs_installed();
        hud.window = shared.clone();
        let spec = OverlaySpec::new("Lookit HUD", hud.size(), view)
            .interactive(true)
            .options(options)
            .on_displays(|hud: &mut HudState, _, _, _| hud.displays_changed(&native::screens()))
            .on_created(move |created| {
                if let Some(number) = created.window_number {
                    native::dress(number);
                }
                let exclusion = created.capabilities.capture_exclusion;
                let allowed =
                    capturable || (popups_hidden && exclusion == OverlaySupport::Requested);
                if !allowed {
                    eprintln!(
                        "lookit: no HUD, it could appear in the capture ({exclusion:?}). \
                         The tray and hotkeys still work"
                    );
                }
                if let Some(window) = shared.get() {
                    let number = created.window_number;
                    window.update(move |hud: &mut HudState, _| {
                        hud.number = number;
                        hud.allowed = allowed;
                        hud.show_if_ready();
                    });
                }
            });
        (spec, hud)
    });
    // Before the event loop builds the window.
    let _ = slot.set(window.clone());
    window
}

/// Decodes off the main thread, into the one image the HUD draws. Ends once the
/// feed drops its sender.
async fn show_frames(
    mut frames: watch::Receiver<Frame>,
    pixels: Pixels,
    window: OverlayHandle<HudState>,
) {
    let mut preview = Preview::default();
    let mut last: Option<Arc<[u8]>> = None;
    while frames.changed().await.is_ok() {
        let frame = frames.borrow_and_update().clone();
        let mut decoded = None;
        if let Some(jpeg) = frame.jpeg.clone()
            && (last.as_ref() != Some(&jpeg) || frame.cut != preview.cut)
        {
            let Some(image) = decode(&frames, jpeg).await else {
                continue;
            };
            decoded = Some(image.is_ok());
            match image {
                Ok((width, height, rgba)) => pixels.set(width, height, rgba),
                Err(error) => eprintln!("lookit: could not decode the preview: {error}"),
            }
        }
        last = frame.jpeg.clone();
        preview = next_preview(preview, &frame, decoded);
        // `Pixels::set` redraws by itself; the view only reads the two flags.
        window.update_if(move |hud: &mut HudState, tx| {
            tx.instant();
            let changed = hud.preview != preview;
            hud.preview = preview;
            changed
        });
    }
}

#[cfg(test)]
mod tests {
    use lookit::obs::Connection;
    use rune::{Env, PopupEntry, Runtime};

    use super::*;

    const DISPLAY: Rect = Rect {
        x: 0.0,
        y: 0.0,
        width: 1440.0,
        height: 900.0,
    };
    const SIZE: (f64, f64) = (168.0, 56.0);

    fn origin(saved: Option<(f64, f64)>, screens: &[Rect]) -> (f64, f64) {
        hud_origin(saved, screens, SIZE)
    }

    #[test]
    fn the_hud_comes_back_when_its_display_is_gone() {
        let corner = origin(None, &[DISPLAY]);
        assert_eq!(corner, (1248.0, 24.0), "bottom right, clear of the edge");
        assert_eq!(origin(Some((300.0, 400.0)), &[DISPLAY]), (300.0, 400.0));
        assert_eq!(origin(Some((5000.0, 3000.0)), &[DISPLAY]), corner);
        assert_eq!(origin(Some((-500.0, 400.0)), &[DISPLAY]), corner);
        assert_eq!(
            origin(Some((-140.0, 400.0)), &[DISPLAY]),
            (-140.0, 400.0),
            "mostly on screen is kept"
        );

        let second = Rect {
            x: 1440.0,
            width: 1920.0,
            height: 1080.0,
            ..DISPLAY
        };
        assert_eq!(origin(None, &[second]).0, 3168.0, "relative to the display");
        let there = Some((2000.0, 500.0));
        assert_eq!(origin(there, &[DISPLAY, second]), (2000.0, 500.0));
        assert_eq!(origin(there, &[DISPLAY]), corner);
    }

    #[test]
    fn the_config_position_is_the_bottom_left_with_y_up() {
        assert_eq!(
            placement((100.0, 24.0), (300.0, 200.0), 900.0),
            OverlayPlacement::Rect {
                x: 100.0,
                y: 676.0,
                width: 300.0,
                height: 200.0
            }
        );
    }

    #[test]
    fn stops_are_labelled_and_the_nearest_is_ticked() {
        assert_eq!(
            (stop_label(1.0), stop_label(1.5)),
            ("1".into(), "1.5".into())
        );
        assert_eq!(
            (zoom_title(1.0), zoom_title(1.5)),
            ("1x".into(), "1.5x".into())
        );
        let stops = [1.0, 1.5, 2.0, 3.0];
        assert_eq!(nearest_stop_index(&stops, 1.0), Some(0));
        assert_eq!(nearest_stop_index(&stops, 2.0), Some(2));
        assert_eq!(nearest_stop_index(&stops, 1.9), Some(2));
        assert_eq!(nearest_stop_index(&[], 1.0), None);
    }

    /// Id, title, enabled and checked.
    fn items(menu: &PopupMenu) -> Vec<(String, String, bool, bool)> {
        menu.entries()
            .iter()
            .filter_map(|entry| match entry {
                PopupEntry::Item(i) => Some((
                    i.id().into(),
                    i.title().into(),
                    i.is_enabled(),
                    i.is_checked(),
                )),
                _ => None,
            })
            .collect()
    }

    fn item(id: &str, title: &str, enabled: bool, checked: bool) -> (String, String, bool, bool) {
        (id.into(), title.into(), enabled, checked)
    }

    #[test]
    fn the_menus_tick_what_is_live_and_obs_is_always_offered() {
        assert_eq!(
            items(&zoom_menu(&[1.0, 1.5], 1.5)),
            [
                item("header", "Zoom level", false, false),
                item("1", "1x", true, false),
                item("1.5", "1.5x", true, true),
            ]
        );
        let scenes = [SceneName("A".into()), SceneName("open".into())];
        assert_eq!(
            items(&scene_menu(&scenes, Some(&scenes[1]))),
            [
                item("header", "Scene", false, false),
                item("scene:A", "A", true, false),
                item("scene:open", "open", true, true),
                item("open", "Open OBS", true, false),
            ]
        );
        assert_eq!(
            items(&scene_menu(&[], None)),
            [item("open", "Open OBS", true, false)]
        );
    }

    #[test]
    fn a_bad_or_stale_frame_is_dimmed_and_no_frame_clears() {
        let frame = |stale| Frame {
            jpeg: Some(vec![0].into()),
            stale,
            cut: 0,
        };
        let none = Preview::default();
        let live = next_preview(none, &frame(false), Some(true));
        assert_eq!((live.image, live.dimmed), (true, false));
        let stale = next_preview(live, &frame(true), None);
        assert_eq!((stale.image, stale.dimmed), (true, true));
        let broken = next_preview(live, &frame(false), Some(false));
        assert_eq!(
            (broken.image, broken.dimmed),
            (true, true),
            "the last stays"
        );
        assert!(!next_preview(none, &frame(false), Some(false)).image);
        assert_eq!(next_preview(stale, &Frame::default(), None), none);
        // The clear between the two was never seen.
        let after = Frame {
            cut: 1,
            ..frame(false)
        };
        assert!(!next_preview(live, &after, Some(false)).image);
        assert!(next_preview(live, &after, Some(true)).image);
    }

    #[tokio::test]
    async fn a_decode_overtaken_by_a_newer_frame_is_dropped() {
        let (frames, mut seen) = watch::channel(Frame::default());
        let jpeg: Arc<[u8]> = vec![0].into();
        frames.send_modify(|f| f.cut = 1);
        assert!(decode(&seen, jpeg.clone()).await.is_none());
        seen.borrow_and_update();
        assert!(decode(&seen, jpeg).await.is_some());
    }

    #[test]
    fn the_feed_looks_only_while_the_hud_is_shown() {
        let (mut hud, _, seen) = state();
        hud.draw(Snapshot::default());
        hud.show_if_ready();
        hud.toggle_preview();
        hud.toggle_preview();
        assert!(!*seen.borrow(), "placed, but not allowed to show");
        hud.allowed = true;
        hud.show_if_ready();
        assert!(*seen.borrow());
        hud.toggle_preview();
        assert!(*seen.borrow(), "still leaving");
        hud.settled(hud.toggles);
        assert!(!*seen.borrow(), "collapsed");
        hud.toggle_preview();
        assert!(*seen.borrow());
    }

    #[test]
    fn a_second_click_turns_the_motion_around() {
        let (mut hud, _, seen) = state();
        (hud.allowed, hud.placed) = (true, true);
        hud.show_if_ready();
        let (full, small) = (hud.size(), (300.0, 46.0));
        hud.toggle_preview();
        assert_eq!((hud.size(), hud.window_size()), (small, full));
        let closed = hud.toggles;
        hud.toggle_preview();
        hud.settled(closed);
        assert_eq!(hud.window_size(), full, "the first press ended too late");
        assert!(*seen.borrow());
        hud.toggle_preview();
        hud.settled(hud.toggles);
        assert_eq!(hud.window_size(), small);
    }

    #[test]
    fn a_display_change_ends_the_drag() {
        let (mut hud, mut sent, _) = state();
        hud.placed = true;
        hud.saved = Some((2000.0, 500.0));
        hud.origin = (2000.0, 500.0);
        let at = (2100.0, 600.0);
        drag(&mut hud, &[(Phase::Down, false, at)]);
        // The display it was on is gone.
        hud.displays_changed(&Screens {
            work: vec![DISPLAY],
            primary_height: 900.0,
        });
        let back = hud.origin;
        assert!(back.0 < DISPLAY.width);
        drag(
            &mut hud,
            &[(Phase::Move, false, at), (Phase::Up, true, (2200.0, 600.0))],
        );
        assert_eq!(hud.origin, back);
        assert!(sent.try_recv().is_err());
    }

    type Commands = mpsc::UnboundedReceiver<Command>;

    fn state() -> (HudState, Commands, watch::Receiver<bool>) {
        let (commands, sent) = mpsc::unbounded_channel();
        let (visible, seen) = watch::channel(false);
        (HudState::new(commands, visible, Pixels::new()), sent, seen)
    }

    fn drag(hud: &mut HudState, phases: &[(Phase, bool, (f64, f64))]) {
        for &(phase, cancelled, pointer) in phases {
            hud.dragged(phase, cancelled, pointer);
        }
    }

    #[test]
    fn one_move_per_drag_and_none_for_a_click_or_a_cancel() {
        let (mut hud, mut sent, _) = state();
        hud.origin = (100.0, 100.0);
        let at = (500.0, 500.0);

        drag(
            &mut hud,
            &[(Phase::Down, false, at), (Phase::Up, false, at)],
        );
        assert!(sent.try_recv().is_err(), "a click moves nothing");

        drag(
            &mut hud,
            &[
                (Phase::Down, false, at),
                (Phase::Move, false, (600.0, 400.0)),
                (Phase::Up, true, (600.0, 400.0)),
            ],
        );
        assert_eq!(hud.origin, (100.0, 100.0), "a cancel puts it back");
        assert!(sent.try_recv().is_err());

        drag(
            &mut hud,
            &[
                (Phase::Down, false, at),
                (Phase::Move, false, (400.0, 700.0)),
                (Phase::Move, false, (510.0, 490.0)),
                (Phase::Up, false, (520.0, 480.0)),
            ],
        );
        let moved = config::Hud {
            x: Some(120.0),
            y: Some(80.0),
        };
        assert_eq!(sent.try_recv(), Ok(Command::MoveHud(moved)));
        assert!(sent.try_recv().is_err(), "one per drag");
    }

    /// Long enough for Rune to finish moving whatever changed.
    fn settle(rt: &mut Runtime<HudState>) {
        rt.set_viewport(rt.state.window_size(), 2.0);
        rt.update(|_, _| {});
        for _ in 0..120 {
            rt.frame(1.0 / 60.0);
        }
    }

    /// Clicks the middle of each chip.
    fn press(rt: &mut Runtime<HudState>, x: f32) {
        let y = rt.state.size().1 - BOTTOM - CHIP / 2.0;
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    const QUIT_AT: f32 = 26.0;
    const EYE_AT: f32 = 66.0;
    const RESET_AT: f32 = 216.0;

    #[test]
    fn chips_send_their_command_and_reset_needs_only_a_connection() {
        let (hud, mut sent, seen) = state();
        let size = hud.size();
        assert_eq!(size, (300.0, 208.0), "16:9 until the canvas is known");
        let mut rt = Runtime::new(hud, view, size, Env::new(true, 2.0));
        (rt.state.allowed, rt.state.placed) = (true, true);
        rt.frame(0.0);

        press(&mut rt, RESET_AT);
        assert!(sent.try_recv().is_err(), "not connected");
        press(&mut rt, QUIT_AT);
        assert_eq!(sent.try_recv(), Ok(Command::Quit));

        // Connected with no target: a press resolves again.
        rt.state.snapshot.connection = Connection::Identified;
        rt.state.snapshot.canvas = Some((1000, 1000));
        assert_eq!(rt.state.size(), (300.0, 330.0));
        settle(&mut rt);
        press(&mut rt, RESET_AT);
        assert_eq!(sent.try_recv(), Ok(Command::Reset));

        press(&mut rt, EYE_AT);
        rt.state.settled(rt.state.toggles);
        assert!(!*seen.borrow(), "the feed is told");
        assert_eq!(rt.state.window_size(), (300.0, 46.0));
        settle(&mut rt);
        press(&mut rt, EYE_AT);
        assert!(*seen.borrow());
        assert!(sent.try_recv().is_err(), "no drag came of the presses");
    }
}
