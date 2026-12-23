//! The one task that owns all state. It takes one thing at a time, so a release
//! always finishes before anything else starts.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lookit_core::{Direction, InputName, SceneName, next_stop};
use serde::de::IgnoredAny;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, Interval, MissedTickBehavior, interval};

use crate::config::{self, Config, ConfigLoad, ConfigWarning, ConfigWatcher, Hud, Keys, changes};
use crate::held::{DirtyScope, Obs};
use crate::journal::Journal;
use crate::obs::{
    Connection, DisconnectReason, NoBody, ObsEvent, SceneListResponse, SceneRequest,
    VideoSettingsResponse,
};
use crate::resolve::{Requests, Resolved, UnresolvedReason, program_scene, resolve_target};
use crate::tick::TickLoop;
use crate::tracker::Tracker;

/// 30Hz, because the canvas is 30fps.
const TICK: Duration = Duration::from_millis(33);

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    ZoomIn,
    ZoomOut,
    Reset,
    /// A stop picked in the HUD.
    ZoomTo(f64),
    SwitchScene(SceneName),
    /// Where the HUD was dropped.
    MoveHud(Hud),
    /// Which capture to zoom in the current scene, when it has several.
    Choose(InputName),
    ReloadConfig,
    /// Give up on a restore that keeps failing, keeping the capture as it is.
    DiscardSavedLayout,
    Quit,
}

/// What a UI draws.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub connection: Connection,
    /// `None` until the first resolve.
    pub target: Option<Result<InputName, UnresolvedReason>>,
    /// The commanded stop, not the eased value on the way there.
    pub zoom: f64,
    /// One per key.
    pub warnings: Vec<ConfigWarning>,
    /// The hotkeys in force, for the UI to register.
    pub keys: Keys,
    /// Whether [`Command::DiscardSavedLayout`] would be obeyed.
    pub discardable: bool,
    pub stops: Vec<f64>,
    pub hud: Hud,
    /// As OBS shows them, top first. Empty while disconnected.
    pub scenes: Vec<SceneName>,
    /// The program scene.
    pub scene: Option<SceneName>,
    pub canvas: Option<(u32, u32)>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            connection: Connection::Disconnected(DisconnectReason::NotStarted),
            target: None,
            zoom: 1.0,
            warnings: Vec::new(),
            keys: Keys::default(),
            discardable: false,
            stops: Vec::new(),
            hud: Hud::default(),
            scenes: Vec::new(),
            scene: None,
            canvas: None,
        }
    }
}

/// The one line to show, ranked by what is stopping the user first.
pub fn status(snapshot: &Snapshot) -> Option<String> {
    if !snapshot.connection.is_usable() {
        return Some(snapshot.connection.message());
    }
    // An item we could not give back is still cropped, whatever the target says.
    let restore = snapshot.warnings.iter().find(|w| w.key == "restore");
    if restore.is_none()
        && let Some(Err(reason)) = &snapshot.target
    {
        return Some(reason.message());
    }
    let warning = restore.or_else(|| snapshot.warnings.first())?;
    Some(format!("{}: {}", warning.key, warning.detail))
}

/// The config and what loading it had to say, or why the file was refused.
pub fn read_config(path: &Path) -> Result<(Config, Vec<ConfigWarning>), ConfigWarning> {
    match config::load(path) {
        ConfigLoad::Loaded(config, warnings) => Ok((config, warnings)),
        ConfigLoad::Seeded(config) => Ok((config, Vec::new())),
        ConfigLoad::Rejected(detail) => Err(ConfigWarning {
            key: "config".into(),
            detail,
        }),
    }
}

/// What the session needs from outside itself.
pub struct Parts<O, T> {
    pub obs: Arc<O>,
    pub events: mpsc::UnboundedReceiver<ObsEvent>,
    pub connection: watch::Receiver<Connection>,
    pub tracker: T,
    pub journal: Journal,
    pub config: Config,
    /// What loading `config` had to say.
    pub warnings: Vec<ConfigWarning>,
    pub config_path: PathBuf,
    /// Made before `config` was loaded, so no edit is missed.
    pub watcher: ConfigWatcher,
}

struct Session<O: Obs + Requests, T: Tracker> {
    obs: Arc<O>,
    tracker: T,
    config: Config,
    config_path: PathBuf,
    /// Apart from the snapshot's own, so a reload never hides an owed restore.
    config_warnings: Vec<ConfigWarning>,
    scope: DirtyScope<O>,
    /// `Some` while ticking. The scope can stay dirty without it, after a
    /// restore that failed.
    zooming: Option<(TickLoop, T::Bound)>,
    ticks: Interval,
    preferred: HashMap<SceneName, InputName>,
    /// What is not derived from the rest: see `view`.
    snapshot: Snapshot,
}

/// Runs until [`Command::Quit`] or the command sender is dropped, restoring the
/// layout on the way out.
pub async fn run<O: Obs + Requests, T: Tracker>(
    parts: Parts<O, T>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    snapshots: watch::Sender<Snapshot>,
) {
    let Parts {
        obs,
        mut events,
        mut connection,
        tracker,
        journal,
        config,
        warnings,
        config_path,
        mut watcher,
    } = parts;
    // It may be identified already.
    connection.mark_changed();
    let mut ticks = interval(TICK);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut session = Session {
        scope: DirtyScope::new(journal, obs.clone()),
        obs,
        tracker,
        config,
        config_path,
        config_warnings: warnings,
        zooming: None,
        ticks,
        preferred: HashMap::new(),
        snapshot: Snapshot::default(),
    };

    // Even if nothing differs from the default, the UI has keys to register.
    snapshots.send_replace(session.view());

    // Every release and acquire is awaited inside an arm's body, where select!
    // cannot cancel it. A closed channel only disables its own arm.
    loop {
        tokio::select! {
            // In order, so no command can overtake the restore on Identified.
            biased;
            Ok(()) = connection.changed() => {
                let state = connection.borrow_and_update().clone();
                let identified = state.is_usable();
                session.snapshot.connection = state;
                if identified {
                    session.identified().await;
                } else {
                    session.snapshot.scenes.clear();
                    session.snapshot.scene = None;
                }
            }
            () = watcher.changed() => session.reload().await,
            command = commands.recv() => match command {
                Some(Command::ZoomIn) => session.zoom(Some(Direction::In)).await,
                Some(Command::ZoomOut) => session.zoom(Some(Direction::Out)).await,
                Some(Command::Reset) => session.zoom(None).await,
                Some(Command::ZoomTo(stop)) => session.pick(stop).await,
                Some(Command::SwitchScene(scene)) => session.switch_scene(scene).await,
                Some(Command::MoveHud(hud)) => session.move_hud(hud),
                Some(Command::Choose(input)) => session.choose(input).await,
                Some(Command::ReloadConfig) => session.reload().await,
                Some(Command::DiscardSavedLayout) => session.discard().await,
                Some(Command::Quit) | None => break,
            },
            Some(event) = events.recv() => {
                match event {
                    ObsEvent::SceneChanged(scene) => session.scene_changed(scene).await,
                    ObsEvent::SceneListChanged => session.read_scenes().await,
                }
            }
            _ = session.ticks.tick(), if session.zooming.is_some() => session.tick().await,
        }
        session.publish(&snapshots);
    }

    session.release().await;
    session.publish(&snapshots);
}

impl<O: Obs + Requests, T: Tracker> Session<O, T> {
    fn resting(&self) -> f64 {
        self.config.stops.first().copied().unwrap_or(1.0)
    }

    /// Restoring comes before anything else touches the scene. A no-op while
    /// held, so a reconnect does not undo a live zoom.
    async fn identified(&mut self) {
        match self.scope.restore_leftover().await {
            Err(error) => self.warn("restore", error.message()),
            Ok(()) if self.zooming.is_none() => self.restored(),
            Ok(()) => {}
        }
        self.read_canvas().await;
        self.read_scenes().await;
        self.reconcile().await;
    }

    async fn read_canvas(&mut self) {
        let video: Option<VideoSettingsResponse> =
            self.obs.call("GetVideoSettings", NoBody {}).await.ok();
        let side = |n: i64| u32::try_from(n).ok().filter(|n| *n > 0);
        self.snapshot.canvas =
            video.and_then(|v| Some((side(v.base_width)?, side(v.base_height)?)));
    }

    async fn read_scenes(&mut self) {
        let list: Option<SceneListResponse> = self.obs.call("GetSceneList", NoBody {}).await.ok();
        self.snapshot.scenes = list
            .as_ref()
            .map(SceneListResponse::names)
            .unwrap_or_default();
        self.snapshot.scene = list.and_then(|list| list.current());
    }

    /// Resolve, giving a held item back first if it is no longer the Target.
    async fn reconcile(&mut self) {
        let resolved = self.resolve().await;
        let Some(held) = self.zooming.as_ref().and(self.scope.pristine()) else {
            return;
        };
        let moved = match &resolved {
            Ok(found) => (&found.target.scene, found.target.item_id) != (&held.scene, held.item_id),
            Err(_) => program_scene(&*self.obs)
                .await
                .is_ok_and(|scene| scene != held.scene),
        };
        if moved {
            self.release().await;
            let _ = self.resolve().await;
        }
    }

    async fn resolve(&mut self) -> Result<Resolved<T::Bound>, UnresolvedReason> {
        let resolved = resolve_target(&*self.obs, &self.tracker, &self.preferred).await;
        self.snapshot.target = Some(match &resolved {
            Ok(found) => Ok(found.target.input_name.clone()),
            Err(reason) => Err(reason.clone()),
        });
        resolved
    }

    /// `None` is a reset.
    async fn zoom(&mut self, direction: Option<Direction>) {
        let resting = self.resting();
        let current = self
            .zooming
            .as_ref()
            .map_or(resting, |(tick, _)| tick.zoom());
        let next = direction.map_or(resting, |direction| {
            next_stop(&self.config.stops, current, direction)
        });
        self.zoom_to(next).await;
    }

    async fn pick(&mut self, stop: f64) {
        let last = self.config.stops.last().copied().unwrap_or(1.0);
        if stop.is_finite() {
            self.zoom_to(stop.clamp(self.resting(), last)).await;
        }
    }

    async fn zoom_to(&mut self, next: f64) {
        let resting = self.resting();
        if let Some((tick, _)) = &mut self.zooming {
            // Held: what OBS reports now is cropped by us, so nothing is re-read.
            tick.aim(next, Instant::now());
            return;
        }
        if next <= resting {
            // Retries a restore still owed; a no-op when clean.
            self.release().await;
            return;
        }

        // Resolved afresh, so the Pristine is the layout as it is now.
        let Ok(Resolved { target, bound }) = self.resolve().await else {
            return;
        };
        if let Err(error) = self.scope.acquire(target) {
            self.warn("journal", error.message());
            return;
        }
        self.unwarn("journal");
        // The first Pristine, which `target` is not if a restore was still owed.
        let now = Instant::now();
        let Some(mut tick) = self
            .scope
            .pristine()
            .and_then(|held| TickLoop::new(held.transform.clone(), &self.config, now))
        else {
            // A leftover with no source size cannot be zoomed, only given back.
            self.release().await;
            return;
        };
        tick.aim(next, now);
        self.zooming = Some((tick, bound));
        self.ticks.reset_immediately();
    }

    async fn choose(&mut self, input: InputName) {
        // Given back even if the choice then resolves to nothing.
        if self.zooming.is_some()
            && self
                .scope
                .pristine()
                .is_some_and(|held| held.input_name != input)
        {
            self.release().await;
        }
        let Ok(scene) = program_scene(&*self.obs).await else {
            return;
        };
        self.preferred.insert(scene, input);
        self.reconcile().await;
    }

    async fn scene_changed(&mut self, scene: SceneName) {
        // Stale news about the scene already being zoomed.
        if self.zooming.is_some()
            && self
                .scope
                .pristine()
                .is_some_and(|held| held.scene == scene)
        {
            // A zoom can take the new scene's item before this arrives.
            self.snapshot.scene = Some(scene);
            return;
        }
        self.release().await;
        self.read_scenes().await;
        let _ = self.resolve().await;
    }

    /// Nothing is released here: OBS answers with `SceneChanged`, which does.
    async fn switch_scene(&mut self, scene: SceneName) {
        let request = SceneRequest::new(&scene);
        let switched: Result<IgnoredAny, _> =
            self.obs.call("SetCurrentProgramScene", request).await;
        match switched {
            Ok(_) => self.unwarn("scene"),
            Err(error) => self.warn("scene", DisconnectReason::from(error).message()),
        }
    }

    /// Only `hud` changes on disk, so the file is read afresh: it may hold an
    /// edit not reloaded yet. The watcher's reload of this write is a no-op.
    fn move_hud(&mut self, hud: Hud) {
        if [hud.x, hud.y].iter().flatten().any(|v| !v.is_finite()) {
            return;
        }
        self.config.hud = hud;
        let saved = match read_config(&self.config_path) {
            Ok((mut file, warnings)) if warnings.is_empty() => {
                file.hud = hud;
                config::save(&self.config_path, &file)
            }
            // Saving would write the clamped values over what the user typed.
            Ok((_, mut warnings)) => Err(warnings.remove(0)),
            Err(refused) => Err(refused),
        };
        match saved {
            Ok(()) => self.unwarn("hud"),
            Err(why) => self.warn(
                "hud",
                format!("position not saved: {}: {}", why.key, why.detail),
            ),
        }
    }

    /// A refused file leaves the last good config in force.
    async fn reload(&mut self) {
        let (config, warnings) = match read_config(&self.config_path) {
            Ok(read) => read,
            Err(refused) => {
                self.config_warnings = vec![refused];
                return;
            }
        };
        self.config_warnings = warnings;
        let delta = changes(&self.config, &config);
        // On the old connection, while it is still there.
        if delta.obs {
            self.release().await;
        }
        self.config = config;
        if (delta.stops || delta.tuning)
            && let Some((tick, _)) = &mut self.zooming
        {
            tick.retune(&self.config, Instant::now());
        }
        if delta.obs {
            self.obs.reconnect((&self.config.obs).into());
        }
    }

    fn discardable(&self) -> bool {
        self.snapshot.connection.is_usable()
            && self.zooming.is_none()
            && self.snapshot.warnings.iter().any(|w| w.key == "restore")
    }

    async fn discard(&mut self) {
        // The menu that offered it may be stale.
        if !self.discardable() {
            return;
        }
        match self.scope.discard().await {
            Err(error) => self.warn("restore", error.message()),
            Ok(()) => {
                self.restored();
                self.reconcile().await;
            }
        }
    }

    async fn tick(&mut self) {
        let Some((tick, bound)) = &mut self.zooming else {
            return;
        };
        let Ok(pointer) = self.tracker.sample(bound) else {
            self.release().await;
            let _ = self.resolve().await;
            return;
        };
        let (transform, settled) = tick.step(pointer, Instant::now());
        if let Some(frames) = self.scope.frames() {
            frames.post(transform);
        }
        if settled {
            self.release().await;
        }
    }

    /// Stops ticking and gives the item back. A failure stays dirty, to be
    /// retried on the next identify, zoom of the same item, reset or zoom out,
    /// or quit.
    async fn release(&mut self) {
        self.zooming = None;
        let owed = self.scope.pristine().is_some();
        match self.scope.release().await {
            Err(error) => self.warn("restore", error.message()),
            Ok(()) if owed => self.restored(),
            Ok(()) => {}
        }
    }

    /// Nothing is owed, so nothing is left to say about it.
    fn restored(&mut self) {
        self.unwarn("restore");
        self.unwarn("journal");
    }

    fn warn(&mut self, key: &str, detail: String) {
        let warnings = &mut self.snapshot.warnings;
        match warnings.iter_mut().find(|warning| warning.key == key) {
            Some(warning) => warning.detail = detail,
            None => warnings.push(ConfigWarning {
                key: key.into(),
                detail,
            }),
        }
    }

    fn unwarn(&mut self, key: &str) {
        self.snapshot.warnings.retain(|warning| warning.key != key);
    }

    fn view(&self) -> Snapshot {
        let mut view = self.snapshot.clone();
        view.zoom = self
            .zooming
            .as_ref()
            .map_or(self.resting(), |(tick, _)| tick.stop());
        view.warnings.extend_from_slice(&self.config_warnings);
        view.keys = self.config.keys.clone();
        view.discardable = self.discardable();
        view.stops = self.config.stops.clone();
        view.hud = self.config.hud;
        view
    }

    fn publish(&self, snapshots: &watch::Sender<Snapshot>) {
        let next = self.view();
        snapshots.send_if_modified(|last| {
            let changed = *last != next;
            if changed {
                *last = next;
            }
            changed
        });
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use lookit_core::{SceneItemId, ScreenPoint};
    use tokio::time::sleep;

    use super::*;
    use crate::journal::Pristine;
    use crate::journal::tests::TempDir;
    use crate::obs::{ObsError, Transform};
    use crate::preview::{self, Frame};
    use crate::resolve::tests::{BROWSER, Rig, TERMINAL, pristine};

    struct Ui {
        commands: mpsc::UnboundedSender<Command>,
        events: mpsc::UnboundedSender<ObsEvent>,
        connection: watch::Sender<Connection>,
        snapshots: watch::Receiver<Snapshot>,
    }

    impl Ui {
        async fn send(&self, command: Command) {
            self.commands.send(command).unwrap();
            wait(5).await;
        }

        async fn switch(&self, rig: &Rig, scene: &str) {
            rig.state().program = scene.into();
            let scene = SceneName(scene.into());
            self.events.send(ObsEvent::SceneChanged(scene)).unwrap();
            wait(5).await;
        }

        async fn reconnect(&self) {
            let lost = Connection::Disconnected(DisconnectReason::Dropped("gone".into()));
            self.connection.send_replace(lost);
            wait(5).await;
            self.connection.send_replace(Connection::Identified);
            wait(5).await;
        }

        fn snapshot(&self) -> Snapshot {
            self.snapshots.borrow().clone()
        }
    }

    /// The paused clock, so no time really passes.
    async fn wait(ms: u64) {
        sleep(Duration::from_millis(ms)).await;
    }

    fn config() -> Config {
        Config {
            ease_ms: 300,
            pan_rate: 0.0,
            stops: vec![1.0, 2.0, 3.0],
            ..Config::default()
        }
    }

    fn session(rig: &Arc<Rig>, dir: &TempDir) -> (impl Future<Output = ()>, Ui) {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (events, event_rx) = mpsc::unbounded_channel();
        let (connection, connection_rx) = watch::channel(Connection::Identified);
        let (snapshot_tx, snapshots) = watch::channel(Snapshot::default());
        let parts = Parts {
            obs: rig.clone(),
            events: event_rx,
            connection: connection_rx,
            tracker: rig.clone(),
            journal: dir.journal(),
            config: config(),
            warnings: Vec::new(),
            config_path: config_path(dir),
            watcher: ConfigWatcher::new(config_path(dir)),
        };
        let ui = Ui {
            commands,
            events,
            connection,
            snapshots,
        };
        (run(parts, command_rx, snapshot_tx), ui)
    }

    fn config_path(dir: &TempDir) -> PathBuf {
        dir.0.join("config.json")
    }

    /// Write the file the way the user would, and have it read now.
    async fn edit(ui: &Ui, dir: &TempDir, change: impl FnOnce(&mut Config)) {
        let mut edited = config();
        change(&mut edited);
        config::save(&config_path(dir), &edited).unwrap();
        ui.send(Command::ReloadConfig).await;
    }

    fn warned(snapshot: &Snapshot) -> Vec<&str> {
        snapshot.warnings.iter().map(|w| w.key.as_str()).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn an_edit_is_noticed_and_new_hotkeys_show_in_the_snapshot() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-keys"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            wait(5).await;
            assert_eq!(ui.snapshot().keys, Keys::default());
            let mut edited = config();
            edited.keys.zoom_in = "ctrl+z".into();
            config::save(&config_path(&dir), &edited).unwrap();
            wait(1100).await;
            assert_eq!(ui.snapshot().keys.zoom_in, "ctrl+z");
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn an_unchanged_or_refused_reload_keeps_the_zoom_and_the_last_good_config() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-reload"));
        let (running, mut ui) = session(&rig, &dir);
        tokio::join!(running, async {
            edit(&ui, &dir, |_| {}).await;
            ui.send(Command::ZoomIn).await;
            wait(1100).await;
            rig.state().log.clear();
            ui.snapshots.borrow_and_update();

            edit(&ui, &dir, |_| {}).await;
            assert!(!ui.snapshots.has_changed().unwrap());
            assert!(rig.state().log.is_empty());

            fs::write(config_path(&dir), "{ not json").unwrap();
            ui.send(Command::ReloadConfig).await;
            assert_eq!(warned(&ui.snapshot()), ["config"]);
            assert_eq!(ui.snapshot().zoom, 2.0);
            assert!(rig.state().log.is_empty());
            ui.send(Command::ZoomIn).await;
            assert_eq!(ui.snapshot().zoom, 3.0, "the last good stops");

            edit(&ui, &dir, |c| c.ease_ms = 99_999).await;
            assert_eq!(warned(&ui.snapshot()), ["easeMs"]);
            edit(&ui, &dir, |_| {}).await;
            assert_eq!(warned(&ui.snapshot()), [""; 0]);
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn new_obs_settings_restore_before_reconnecting() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-obs"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(100).await;
            rig.state().log.clear();
            edit(&ui, &dir, |c| c.obs.port = 4456).await;

            let log = rig.state().log.clone();
            assert_eq!(log[0].0, "SetSceneItemTransform");
            assert_eq!(
                log[1],
                (
                    "Reconnect".into(),
                    serde_json::json!({ "host": "127.0.0.1", "port": 4456 })
                )
            );
            assert_eq!(rig.transform(BROWSER), pristine());
            assert_eq!(ui.snapshot().zoom, 1.0);
            assert!(!dir.path().exists());
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_release_that_fails_before_reconnecting_is_retried_after() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-obs-owed"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(100).await;
            rig.state().refuse_writes = true;
            edit(&ui, &dir, |c| c.obs.port = 4456).await;
            assert_eq!(warned(&ui.snapshot()), ["restore"]);
            assert!(rig.state().log.iter().any(|entry| entry.0 == "Reconnect"));
            assert!(dir.path().exists());

            // A reload replaces only its own warnings.
            edit(&ui, &dir, |c| c.ease_ms = 99_999).await;
            assert_eq!(warned(&ui.snapshot()), ["restore", "easeMs"]);

            rig.state().refuse_writes = false;
            ui.reconnect().await;
            assert_eq!(rig.transform(BROWSER), pristine());
            assert_eq!(warned(&ui.snapshot()), ["easeMs"]);
            assert!(!dir.path().exists());
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn discard_is_refused_unless_offered() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-discard-held"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(400).await;
            assert!(!ui.snapshot().discardable);
            ui.send(Command::DiscardSavedLayout).await;
            assert!(dir.path().exists(), "held");
            assert_eq!(ui.snapshot().zoom, 2.0);

            // Owed, but zoomed again: still refused.
            rig.state().refuse_writes = true;
            ui.send(Command::Reset).await;
            wait(400).await;
            assert!(ui.snapshot().discardable);
            ui.send(Command::ZoomIn).await;
            assert!(!ui.snapshot().discardable);
            ui.send(Command::DiscardSavedLayout).await;
            assert!(dir.path().exists(), "held again");

            // Owed, but not connected.
            ui.send(Command::Reset).await;
            wait(400).await;
            let lost = Connection::Disconnected(DisconnectReason::Refused);
            ui.connection.send_replace(lost);
            wait(5).await;
            assert!(!ui.snapshot().discardable);
            ui.send(Command::DiscardSavedLayout).await;
            assert!(dir.path().exists(), "disconnected");
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn discard_does_nothing_when_no_restore_has_failed() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-discard-unasked"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            wait(5).await;
            // Left behind without this session having tried it.
            leftover(&dir, pristine());
            assert!(!ui.snapshot().discardable);
            ui.send(Command::DiscardSavedLayout).await;
            assert!(dir.path().exists());
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn discard_unblocks_zoom_after_a_failed_restore_or_a_corrupt_journal() {
        for corrupt in [false, true] {
            let (rig, dir) = (Rig::new(), TempDir::new("session-discard"));
            if corrupt {
                fs::write(dir.path(), "not JSON").unwrap();
            } else {
                // Another scene's item, which OBS will not take back.
                leftover(&dir, pristine());
                rig.state().refuse_writes = true;
                rig.state().program = TERMINAL.into();
            }
            let (running, ui) = session(&rig, &dir);
            tokio::join!(running, async {
                wait(5).await;
                rig.state().refuse_writes = false;
                if corrupt {
                    ui.send(Command::ZoomIn).await;
                    assert_eq!(ui.snapshot().zoom, 1.0, "blocked");
                }
                assert!(ui.snapshot().discardable);
                rig.state().log.clear();

                ui.send(Command::DiscardSavedLayout).await;
                assert!(rig.writes().is_empty(), "the capture is left as it is");
                assert!(!dir.path().exists() && !ui.snapshot().discardable);
                assert_eq!(warned(&ui.snapshot()), [""; 0]);
                ui.send(Command::ZoomIn).await;
                assert_eq!(ui.snapshot().zoom, 2.0);
                drop(ui);
            });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn new_tuning_mid_ease_does_not_jump() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-tuning"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(150).await;
            let reached = *levels(&rig).last().unwrap();
            rig.state().log.clear();

            edit(&ui, &dir, |c| c.ease_ms = 1000).await;
            wait(100).await;
            let after = levels(&rig);
            assert!(
                after
                    .iter()
                    .all(|zoom| *zoom >= reached - 0.01 && *zoom < reached + 0.1),
                "{after:?} from {reached}"
            );
            let reread = rig
                .state()
                .log
                .iter()
                .any(|entry| entry.0 != "SetSceneItemTransform");
            assert!(!reread, "the pristine is not read again");
            wait(1000).await;
            assert!((levels(&rig).last().unwrap() - 2.0).abs() < 0.01);
            ui.send(Command::Reset).await;
            wait(1100).await;
            assert_eq!(rig.transform(BROWSER), pristine());
            drop(ui);
        });
    }

    /// The zoom level a frame's horizontal crop amounts to.
    fn level(transform: &Transform) -> f64 {
        transform.source_width
            / (transform.source_width - transform.crop_left - transform.crop_right)
    }

    fn levels(rig: &Rig) -> Vec<f64> {
        rig.writes().iter().map(|write| level(&write.2)).collect()
    }

    fn zoom_of(name: &str) -> Option<Result<InputName, UnresolvedReason>> {
        Some(Ok(InputName(name.into())))
    }

    #[test]
    fn what_the_hud_says() {
        let connected = Snapshot {
            connection: Connection::Identified,
            target: zoom_of("chrome"),
            ..Snapshot::default()
        };
        assert_eq!(status(&connected), None);

        let disconnected = |reason| Snapshot {
            connection: Connection::Disconnected(reason),
            ..Snapshot::default()
        };
        assert_eq!(
            status(&disconnected(DisconnectReason::ServerDisabled)).unwrap(),
            "Enable OBS → Tools → WebSocket Server Settings"
        );
        assert_eq!(
            status(&disconnected(DisconnectReason::AuthFailed)).unwrap(),
            "Wrong password — fix obs.password in the config"
        );

        let gone = Snapshot {
            target: Some(Err(UnresolvedReason::WindowGone)),
            ..connected.clone()
        };
        assert_eq!(
            status(&gone).unwrap(),
            "The captured window is gone — re-pick it in OBS"
        );

        let warnings = vec![ConfigWarning {
            key: "keys.zoomIn".into(),
            detail: "unknown modifier".into(),
        }];
        let warned = Snapshot {
            warnings: warnings.clone(),
            ..connected.clone()
        };
        assert_eq!(status(&warned).unwrap(), "keys.zoomIn: unknown modifier");

        let connecting = Snapshot {
            connection: Connection::Connecting,
            target: Some(Err(UnresolvedReason::NotConnected)),
            warnings: warnings.clone(),
            ..Snapshot::default()
        };
        assert_eq!(status(&connecting).unwrap(), "Connecting to OBS…");

        let no_capture = Snapshot {
            target: Some(Err(UnresolvedReason::NoCaptureInScene)),
            ..warned
        };
        assert_eq!(
            status(&no_capture).unwrap(),
            "No screen capture in this scene"
        );

        // A restore still owed outranks the target, but not the connection.
        let mut owed = no_capture;
        owed.warnings.push(ConfigWarning {
            key: "restore".into(),
            detail: "still cropped".into(),
        });
        assert_eq!(status(&owed).unwrap(), "restore: still cropped");
        owed.connection = Connection::Connecting;
        assert_eq!(status(&owed).unwrap(), "Connecting to OBS…");
    }

    #[tokio::test(start_paused = true)]
    async fn a_reset_retries_a_restore_still_owed() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-retry"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(400).await;
            rig.state().refuse_writes = true;
            ui.send(Command::Reset).await;
            wait(400).await;
            assert_eq!(ui.snapshot().warnings[0].key, "restore");

            rig.state().refuse_writes = false;
            ui.send(Command::Reset).await;
            assert_eq!(rig.transform(BROWSER), pristine());
            assert_eq!(ui.snapshot().warnings, []);
            assert!(!dir.path().exists());
            drop(ui);
        });
    }

    /// What a run that died mid-zoom leaves behind.
    fn leftover(dir: &TempDir, transform: Transform) {
        let left = Pristine {
            scene: SceneName(BROWSER.into()),
            item_id: SceneItemId(2),
            input_name: InputName("chrome".into()),
            transform,
        };
        dir.journal().write(&left).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_leftover_that_cannot_be_zoomed_is_not_held() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-sizeless"));
        leftover(
            &dir,
            Transform {
                source_width: 0.0,
                source_height: 0.0,
                ..pristine()
            },
        );
        rig.state().refuse_writes = true;
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            wait(5).await;
            rig.state().refuse_writes = false;
            ui.send(Command::ZoomIn).await;
            assert!(!dir.path().exists(), "given back");
            assert_eq!(ui.snapshot().zoom, 1.0);
            assert_eq!(ui.snapshot().warnings, []);
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_command_never_overtakes_the_restore_on_identified() {
        // Repeated, because an unordered select! would only sometimes fail.
        for _ in 0..20 {
            let (rig, dir) = (Rig::new(), TempDir::new("session-order"));
            leftover(&dir, pristine());
            rig.edit(BROWSER, |t| t.crop_left = 700.0);
            let (running, ui) = session(&rig, &dir);
            ui.commands.send(Command::ZoomIn).unwrap();
            tokio::join!(running, async {
                wait(100).await;
                assert_eq!(rig.state().log[0].0, "SetSceneItemTransform");
                assert!(rig.samples() > 0, "and it still ticks");
                drop(ui);
            });
            assert_eq!(rig.transform(BROWSER), pristine());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_choice_that_does_not_resolve_still_gives_the_held_item_back() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-bad-choice"));
        rig.add_second_capture();
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::Choose(InputName("chrome".into()))).await;
            ui.send(Command::ZoomIn).await;
            wait(100).await;
            ui.send(Command::Choose(InputName("nope".into()))).await;
            assert_eq!(rig.transform(BROWSER), pristine());
            assert_eq!(ui.snapshot().zoom, 1.0);
            assert!(matches!(
                ui.snapshot().target,
                Some(Err(UnresolvedReason::Ambiguous(_)))
            ));
            assert!(!dir.path().exists());
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn the_loop_under_scripted_r() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-scripted"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            wait(5).await;
            assert!(rig.writes().is_empty() && rig.samples() == 0, "at rest");

            ui.send(Command::ZoomIn).await;
            assert_eq!(ui.snapshot().zoom, 2.0);
            wait(400).await;
            let zooms = levels(&rig);
            assert!(zooms.len() >= 9, "a frame per tick: {zooms:?}");
            assert!((zooms.last().unwrap() - 2.0).abs() < 0.01);
            let steps: Vec<_> = zooms.windows(2).map(|pair| pair[1] - pair[0]).collect();
            let middle = steps[steps.len() / 2];
            assert!(middle > steps[0] && middle > *steps.last().unwrap());

            let crops: Vec<_> = rig.writes().iter().map(|w| w.2.crop_left).collect();
            assert!(crops[0] < 60.0 && *crops.last().unwrap() > 700.0);
            assert!(crops.windows(2).all(|pair| pair[0] <= pair[1]));

            // Toward a corner, then off the window.
            rig.state().cursor = ScreenPoint {
                x: 1580.0,
                y: 980.0,
            };
            wait(100).await;
            let panned = rig.writes().last().unwrap().2.clone();
            assert!(panned.crop_left > *crops.last().unwrap());
            assert!(panned.crop_right >= 0.0);

            rig.state().cursor = ScreenPoint { x: 5.0, y: 5.0 };
            let sent = rig.writes().len();
            let sampled = rig.samples();
            wait(100).await;
            assert!(rig.samples() > sampled, "still ticking");
            assert_eq!(rig.writes().len(), sent, "and the shot holds exactly still");

            ui.send(Command::ZoomOut).await;
            wait(400).await;
            assert_eq!(ui.snapshot().zoom, 1.0);
            assert!(!dir.path().exists(), "settled and released");
            let sampled = rig.samples();
            wait(1000).await;
            assert_eq!(rig.samples(), sampled, "no ticks at rest");

            let sent = rig.writes().len();
            ui.send(Command::Reset).await;
            ui.send(Command::ZoomOut).await;
            assert_eq!(rig.writes().len(), sent, "clean and at rest writes nothing");

            ui.send(Command::Quit).await;
        });
    }

    #[tokio::test(start_paused = true)]
    async fn the_last_frame_of_a_zoom_out_is_posted_before_the_restore() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-last-frame"));
        // Unbounded, so our uncropped frame differs from the restore.
        rig.edit(BROWSER, |t| t.bounds_type = "OBS_BOUNDS_NONE".into());
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(400).await;
            ui.send(Command::Reset).await;
            wait(400).await;
            let writes = rig.writes();
            let [.., last, restore] = &writes[..] else {
                panic!("{writes:?}")
            };
            assert_eq!(last.2.bounds_type, "OBS_BOUNDS_SCALE_INNER");
            assert_eq!(last.2.crop_left, 0.0);
            assert_eq!(restore.2.bounds_type, "OBS_BOUNDS_NONE");
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_press_mid_ease_starts_from_where_the_zoom_is() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-mid-ease"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(150).await;
            let reached = *levels(&rig).last().unwrap();
            assert!(reached > 1.2 && reached < 1.8, "{reached}");
            let sent = rig.writes().len();

            ui.send(Command::ZoomOut).await;
            assert_eq!(
                ui.snapshot().zoom,
                1.0,
                "the next stop below the eased value"
            );
            wait(40).await;
            for zoom in &levels(&rig)[sent..] {
                assert!(*zoom <= reached && *zoom > 1.2, "{zoom} from {reached}");
            }
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_scene_switch_restores_before_the_new_scene_is_touched() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-switch"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(100).await;
            rig.state().log.clear();
            ui.switch(&rig, TERMINAL).await;

            let log = rig.state().log.clone();
            assert_eq!(log[0].0, "SetSceneItemTransform");
            assert_eq!(log[0].1["sceneName"], BROWSER);
            assert_eq!(rig.writes()[0].2, pristine());
            assert_eq!(log[1].0, "GetSceneList");
            assert_eq!(log[2].0, "GetCurrentProgramScene");
            assert_eq!(ui.snapshot().target, zoom_of("terminal"));
            assert_eq!(ui.snapshot().zoom, 1.0);
            assert!(!dir.path().exists());
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_restore_that_fails_refuses_the_new_item() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-refused"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(100).await;
            rig.state().refuse_writes = true;
            ui.switch(&rig, TERMINAL).await;
            rig.state().log.clear();
            let sampled = rig.samples();

            ui.send(Command::ZoomIn).await;
            wait(100).await;
            assert!(
                rig.writes().is_empty(),
                "nothing of the new item is written"
            );
            assert_eq!(rig.samples(), sampled, "and nothing ticks");
            let snapshot = ui.snapshot();
            assert_eq!(snapshot.zoom, 1.0);
            let keys: Vec<_> = snapshot.warnings.iter().map(|w| w.key.as_str()).collect();
            assert_eq!(keys, ["restore", "journal"]);
            assert_eq!(
                snapshot.warnings[1].detail,
                "Still restoring chrome — not zooming yet"
            );
            assert!(status(&snapshot).unwrap().starts_with("restore: Could not"));

            // Keyed, so it does not grow, and it clears once restored.
            ui.send(Command::ZoomIn).await;
            assert_eq!(ui.snapshot().warnings.len(), 2);
            rig.state().refuse_writes = false;
            ui.reconnect().await;
            assert_eq!(rig.writes().last().unwrap().2, pristine());
            assert!(!dir.path().exists());
            assert_eq!(ui.snapshot().warnings, []);
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_restore_by_release_clears_the_refusal_too() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-unrefused"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(100).await;
            rig.state().refuse_writes = true;
            ui.switch(&rig, TERMINAL).await;
            ui.send(Command::ZoomIn).await;
            assert_eq!(warned(&ui.snapshot()), ["restore", "journal"]);

            rig.state().refuse_writes = false;
            ui.send(Command::Reset).await;
            assert_eq!(warned(&ui.snapshot()), [""; 0]);
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_stops_change_mid_zoom_reaches_the_live_loop() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-stops"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(400).await;
            ui.send(Command::Reset).await;
            wait(100).await;
            edit(&ui, &dir, |c| c.stops = vec![1.5, 3.0]).await;
            assert_eq!(ui.snapshot().zoom, 1.5, "heading to the new rest");
            wait(400).await;
            assert!(!dir.path().exists(), "and it settles there");
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_good_reload_keeps_an_owed_restore() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-owed-reload"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(400).await;
            rig.state().refuse_writes = true;
            ui.send(Command::Reset).await;
            wait(400).await;
            edit(&ui, &dir, |c| c.ease_ms = 200).await;
            assert_eq!(warned(&ui.snapshot()), ["restore"]);
            assert!(ui.snapshot().discardable);
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_deleted_config_is_seeded_with_the_defaults_again() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-reseed"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            edit(&ui, &dir, |c| c.keys.reset = "ctrl+r".into()).await;
            fs::remove_file(config_path(&dir)).unwrap();
            ui.send(Command::ReloadConfig).await;
            assert!(config_path(&dir).exists());
            assert_eq!(ui.snapshot().keys, Keys::default());
            ui.send(Command::ZoomIn).await;
            assert_eq!(ui.snapshot().zoom, 1.5, "the default stops");
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_release_with_nothing_adopted_keeps_an_unreadable_journal_reported() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-unreadable"));
        fs::write(dir.path(), "not JSON").unwrap();
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            wait(5).await;
            for command in [Command::Reset, Command::ZoomOut] {
                ui.send(command).await;
                assert_eq!(warned(&ui.snapshot()), ["restore"]);
                assert!(ui.snapshot().discardable);
            }
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_reconnect_while_zoomed_again_keeps_the_owed_restore() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-owed-held"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(400).await;
            rig.state().refuse_writes = true;
            ui.send(Command::Reset).await;
            wait(400).await;
            rig.state().refuse_writes = false;

            ui.send(Command::ZoomIn).await;
            ui.reconnect().await;
            assert_eq!(ui.snapshot().zoom, 2.0, "held");
            assert_eq!(warned(&ui.snapshot()), ["restore"]);
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn zooming_the_item_still_owed_keeps_its_first_pristine() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-owed"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(400).await;
            rig.state().refuse_writes = true;
            ui.send(Command::Reset).await;
            wait(400).await;
            assert_eq!(ui.snapshot().warnings[0].key, "restore");
            rig.state().refuse_writes = false;

            // OBS still shows our crop, which must not be taken as the layout.
            ui.send(Command::ZoomIn).await;
            wait(100).await;
            ui.send(Command::Quit).await;
            assert_eq!(rig.transform(BROWSER), pristine());
        });
    }

    #[tokio::test(start_paused = true)]
    async fn the_pristine_is_the_layout_at_the_moment_of_zooming() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-fresh"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            wait(5).await;
            assert_eq!(ui.snapshot().target, zoom_of("chrome"));
            rig.edit(BROWSER, |t| t.position_x = 40.0);
            let edited = rig.transform(BROWSER);

            ui.send(Command::ZoomIn).await;
            wait(100).await;
            rig.state().log.clear();
            ui.send(Command::ZoomIn).await;
            let reread = rig
                .state()
                .log
                .iter()
                .any(|entry| entry.0 != "SetSceneItemTransform");
            assert!(!reread, "a held item is not read again");

            ui.send(Command::Reset).await;
            wait(400).await;
            assert_eq!(rig.transform(BROWSER), edited);
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_crash_mid_zoom_is_repaired_before_resolving() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-crash"));
        let (running, ui) = session(&rig, &dir);
        tokio::select! {
            () = running => panic!("ended"),
            () = async {
                ui.send(Command::ZoomIn).await;
                wait(100).await;
            } => {}
        }
        assert!(dir.path().exists());
        assert_ne!(rig.transform(BROWSER), pristine());
        rig.state().log.clear();

        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            wait(5).await;
            assert_eq!(rig.state().log[0].0, "SetSceneItemTransform");
            assert_eq!(rig.transform(BROWSER), pristine());
            assert!(!dir.path().exists());
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_vanished_source_releases_then_resolves_again() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-gone"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(100).await;
            rig.state().log.clear();
            rig.state().window = None;
            wait(50).await;

            assert_eq!(rig.state().log[0].0, "SetSceneItemTransform");
            assert_eq!(rig.transform(BROWSER), pristine());
            assert_eq!(
                ui.snapshot().target,
                Some(Err(UnresolvedReason::WindowGone))
            );
            assert_eq!(ui.snapshot().zoom, 1.0);
            assert!(!dir.path().exists());
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_reconnect_keeps_the_zoom() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-reconnect"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(400).await;
            ui.reconnect().await;
            ui.switch(&rig, BROWSER).await;
            assert_eq!(ui.snapshot().zoom, 2.0);
            assert!((level(&rig.transform(BROWSER)) - 2.0).abs() < 0.01);
            assert!(dir.path().exists());
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_reconnect_on_another_scene_releases_first() {
        // With a capture to resolve there, and without one.
        for capture in [true, false] {
            let (rig, dir) = (Rig::new(), TempDir::new("session-moved"));
            let (running, ui) = session(&rig, &dir);
            tokio::join!(running, async {
                ui.send(Command::ZoomIn).await;
                wait(100).await;
                if !capture {
                    rig.state().items.get_mut(TERMINAL).unwrap().clear();
                }
                rig.state().program = TERMINAL.into();
                ui.reconnect().await;
                assert_eq!(rig.transform(BROWSER), pristine());
                assert_eq!(ui.snapshot().zoom, 1.0);
                assert!(!dir.path().exists());
                drop(ui);
            });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_ambiguity_is_settled_by_choosing() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-choose"));
        rig.add_second_capture();
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            assert!(matches!(
                ui.snapshot().target,
                Some(Err(UnresolvedReason::Ambiguous(_)))
            ));
            assert!(rig.writes().is_empty());
            ui.send(Command::Choose(InputName("terminal".into()))).await;
            assert_eq!(ui.snapshot().target, zoom_of("terminal"));
            ui.send(Command::ZoomIn).await;
            wait(400).await;
            ui.send(Command::Choose(InputName("terminal".into()))).await;
            assert_eq!(ui.snapshot().zoom, 2.0, "choosing the held one keeps it");
            assert!(dir.path().exists());
            // Choosing the other one gives this one back.
            ui.send(Command::Choose(InputName("chrome".into()))).await;
            assert_eq!(rig.transform(BROWSER), pristine());
            assert_eq!(ui.snapshot().zoom, 1.0);
            assert!(!dir.path().exists());
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn quit_and_a_dropped_sender_release_then_end() {
        for quit in [true, false] {
            let (rig, dir) = (Rig::new(), TempDir::new("session-quit"));
            let (running, ui) = session(&rig, &dir);
            tokio::join!(running, async {
                ui.send(Command::ZoomIn).await;
                wait(100).await;
                if quit {
                    ui.commands.send(Command::Quit).unwrap();
                } else {
                    drop(ui);
                }
            });
            assert_eq!(rig.transform(BROWSER), pristine());
            assert!(!dir.path().exists());
        }
    }

    fn scene(name: &str) -> SceneName {
        SceneName(name.into())
    }

    #[tokio::test(start_paused = true)]
    async fn the_snapshot_offers_what_the_hud_draws() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-hud-view"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            wait(5).await;
            let shown = ui.snapshot();
            assert_eq!(shown.stops, [1.0, 2.0, 3.0]);
            assert_eq!(shown.scenes, [scene(BROWSER), scene(TERMINAL)]);
            assert_eq!(shown.scene, Some(scene(BROWSER)));
            assert_eq!(shown.canvas, Some((2992, 1858)));

            let lost = Connection::Disconnected(DisconnectReason::Refused);
            ui.connection.send_replace(lost);
            wait(5).await;
            assert_eq!(ui.snapshot().scenes, []);
            assert_eq!(ui.snapshot().scene, None);

            rig.state().refused = vec!["GetSceneList", "GetVideoSettings"];
            ui.connection.send_replace(Connection::Identified);
            wait(5).await;
            assert_eq!(ui.snapshot().scenes, []);
            assert_eq!(ui.snapshot().scene, None);
            assert_eq!(ui.snapshot().canvas, None);
            assert_eq!(ui.snapshot().target, zoom_of("chrome"));

            rig.state().refused.clear();
            ui.events.send(ObsEvent::SceneListChanged).unwrap();
            wait(5).await;
            assert_eq!(ui.snapshot().scene, Some(scene(BROWSER)));
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_picked_stop_is_gone_to_and_kept_in_range() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-pick"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomTo(3.0)).await;
            assert_eq!(ui.snapshot().zoom, 3.0, "straight there");
            wait(400).await;
            assert!((level(&rig.transform(BROWSER)) - 3.0).abs() < 0.01);
            for ignored in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                ui.send(Command::ZoomTo(ignored)).await;
                assert_eq!(ui.snapshot().zoom, 3.0);
            }
            ui.send(Command::ZoomTo(0.0)).await;
            assert_eq!(ui.snapshot().zoom, 1.0);
            wait(400).await;
            assert_eq!(rig.transform(BROWSER), pristine());
            assert!(!dir.path().exists());
            ui.send(Command::ZoomTo(99.0)).await;
            assert_eq!(ui.snapshot().zoom, 3.0);
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_scene_picked_in_the_hud_is_released_by_obs_answering() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-pick-scene"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(400).await;
            rig.state().log.clear();
            ui.send(Command::SwitchScene(scene(TERMINAL))).await;
            let asked: Vec<_> = rig.state().log.iter().map(|e| e.0.clone()).collect();
            assert_eq!(asked, ["SetCurrentProgramScene"], "nothing else yet");
            assert_eq!(ui.snapshot().zoom, 2.0);
            assert!(dir.path().exists());

            ui.switch(&rig, TERMINAL).await;
            assert_eq!(rig.transform(BROWSER), pristine());
            assert_eq!(ui.snapshot().scene, Some(scene(TERMINAL)));
            assert!(!dir.path().exists());

            rig.state().refused = vec!["SetCurrentProgramScene"];
            ui.send(Command::SwitchScene(scene(BROWSER))).await;
            assert_eq!(warned(&ui.snapshot()), ["scene"]);
            rig.state().refused.clear();
            ui.send(Command::SwitchScene(scene(BROWSER))).await;
            assert_eq!(warned(&ui.snapshot()), [""; 0]);
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_zoom_that_beats_the_scene_event_still_names_the_scene() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-beaten"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            wait(5).await;
            rig.state().program = TERMINAL.into();
            ui.send(Command::ZoomIn).await;
            ui.switch(&rig, TERMINAL).await;
            assert_eq!(ui.snapshot().scene, Some(scene(TERMINAL)));
            assert_eq!(ui.snapshot().zoom, 2.0);
            drop(ui);
        });
    }

    fn dropped_at(x: f64, y: f64) -> Hud {
        Hud {
            x: Some(x),
            y: Some(y),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn moving_the_hud_changes_only_its_place_and_disturbs_nothing() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-hud-move"));
        config::save(&config_path(&dir), &config()).unwrap();
        let (running, mut ui) = session(&rig, &dir);
        tokio::join!(running, async {
            ui.send(Command::ZoomIn).await;
            wait(1100).await;
            // Edited, and not noticed yet.
            let mut edited = config();
            edited.ease_ms = 200;
            config::save(&config_path(&dir), &edited).unwrap();
            ui.send(Command::MoveHud(dropped_at(10.0, -20.0))).await;
            edited.hud = dropped_at(10.0, -20.0);
            assert_eq!(read_config(&config_path(&dir)).unwrap().0, edited);
            assert_eq!(ui.snapshot().hud, edited.hud);

            wait(1100).await;
            rig.state().log.clear();
            ui.snapshots.borrow_and_update();
            ui.send(Command::MoveHud(dropped_at(10.0, -20.0))).await;
            wait(1100).await;
            assert!(!ui.snapshots.has_changed().unwrap());
            assert!(rig.state().log.is_empty(), "no reconnect, no write");
            assert_eq!(ui.snapshot().zoom, 2.0);

            for bad in [dropped_at(f64::NAN, 1.0), dropped_at(1.0, f64::INFINITY)] {
                ui.send(Command::MoveHud(bad)).await;
                assert_eq!(read_config(&config_path(&dir)).unwrap().0, edited);
                assert_eq!(ui.snapshot().hud, edited.hud);
            }
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn moving_the_hud_never_overwrites_a_file_it_cannot_keep_whole() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-hud-refused"));
        let (running, ui) = session(&rig, &dir);
        tokio::join!(running, async {
            for text in ["{ not json", r#"{"easeMs": 99999}"#] {
                fs::write(config_path(&dir), text).unwrap();
                ui.send(Command::MoveHud(dropped_at(1.0, 2.0))).await;
                assert_eq!(fs::read_to_string(config_path(&dir)).unwrap(), text);
                assert!(warned(&ui.snapshot()).contains(&"hud"));
                assert_eq!(ui.snapshot().hud, dropped_at(1.0, 2.0));
            }
            config::save(&config_path(&dir), &config()).unwrap();
            ui.send(Command::MoveHud(dropped_at(3.0, 4.0))).await;
            assert!(!warned(&ui.snapshot()).contains(&"hud"));
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_hanging_screenshot_holds_back_nothing() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-hanging-shot"));
        rig.state().shot_delay = Duration::from_secs(3600);
        let (running, ui) = session(&rig, &dir);
        let (_visible, visible_rx) = watch::channel(true);
        let (frames, _) = watch::channel(Frame::default());
        let feed = preview::feed(rig.clone(), ui.snapshots.clone(), visible_rx, frames);
        tokio::join!(running, feed, async {
            ui.send(Command::ZoomIn).await;
            wait(400).await;
            assert!(rig.state().log.iter().any(|e| e.0 == "GetSourceScreenshot"));
            assert!((level(&rig.transform(BROWSER)) - 2.0).abs() < 0.01);
            ui.send(Command::Reset).await;
            wait(400).await;
            assert_eq!(rig.transform(BROWSER), pristine());
            // The feed ends with the session, mid-request.
            drop(ui);
        });
    }

    #[tokio::test(start_paused = true)]
    async fn closed_obs_channels_neither_spin_nor_panic() {
        let (rig, dir) = (Rig::new(), TempDir::new("session-closed"));
        let (running, ui) = session(&rig, &dir);
        let Ui {
            commands,
            events,
            connection,
            snapshots,
        } = ui;
        tokio::join!(running, async {
            connection.send_replace(Connection::Disconnected(DisconnectReason::AuthFailed));
            drop((events, connection));
            rig.state().fail = Some(ObsError::Dropped("not connected to OBS".into()));
            // A spinning session would never let the paused clock advance.
            wait(1000).await;
            commands.send(Command::ZoomIn).unwrap();
            wait(5).await;
            assert_eq!(
                snapshots.borrow().target,
                Some(Err(UnresolvedReason::NotConnected))
            );
            commands.send(Command::Quit).unwrap();
        });
        assert!(fs::read_dir(&dir.0).unwrap().next().is_none());
    }
}
