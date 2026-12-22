//! The one task that owns all state. It takes one thing at a time, so a release
//! always finishes before anything else starts.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use lookit_core::{Direction, InputName, SceneName, next_stop};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, Interval, MissedTickBehavior, interval};

use crate::config::{Config, ConfigWarning};
use crate::held::{DirtyScope, Obs};
use crate::journal::Journal;
use crate::obs::{Connection, DisconnectReason, ObsEvent};
use crate::resolve::{Requests, Resolved, UnresolvedReason, program_scene, resolve_target};
use crate::tick::TickLoop;
use crate::tracker::Tracker;

/// 30Hz, because the canvas is 30fps.
const TICK: Duration = Duration::from_millis(33);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    ZoomIn,
    ZoomOut,
    Reset,
    /// Which capture to zoom in the current scene, when it has several.
    Choose(InputName),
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
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            connection: Connection::Disconnected(DisconnectReason::NotStarted),
            target: None,
            zoom: 1.0,
            warnings: Vec::new(),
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

/// What the session needs from outside itself.
pub struct Parts<O, T> {
    pub obs: Arc<O>,
    pub events: mpsc::UnboundedReceiver<ObsEvent>,
    pub connection: watch::Receiver<Connection>,
    pub tracker: T,
    pub journal: Journal,
    pub config: Config,
}

struct Session<O: Obs + Requests, T: Tracker> {
    obs: Arc<O>,
    tracker: T,
    config: Config,
    scope: DirtyScope<O>,
    /// `Some` while ticking. The scope can stay dirty without it, after a
    /// restore that failed.
    zooming: Option<(TickLoop, T::Bound)>,
    ticks: Interval,
    preferred: HashMap<SceneName, InputName>,
    /// `zoom` is filled in on publish.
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
        zooming: None,
        ticks,
        preferred: HashMap::new(),
        snapshot: Snapshot::default(),
    };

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
                }
            }
            command = commands.recv() => match command {
                Some(Command::ZoomIn) => session.zoom(Some(Direction::In)).await,
                Some(Command::ZoomOut) => session.zoom(Some(Direction::Out)).await,
                Some(Command::Reset) => session.zoom(None).await,
                Some(Command::Choose(input)) => session.choose(input).await,
                Some(Command::Quit) | None => break,
            },
            Some(event) = events.recv() => {
                if let ObsEvent::SceneChanged(scene) = event {
                    session.scene_changed(scene).await;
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
            Ok(()) if self.zooming.is_none() => self.unwarn("restore"),
            Ok(()) => {}
        }
        self.reconcile().await;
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
            return;
        }
        self.release().await;
        let _ = self.resolve().await;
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
            Ok(()) if owed => self.unwarn("restore"),
            Ok(()) => {}
        }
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

    fn publish(&self, snapshots: &watch::Sender<Snapshot>) {
        let mut next = self.snapshot.clone();
        next.zoom = self
            .zooming
            .as_ref()
            .map_or(self.resting(), |(tick, _)| tick.stop());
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
        };
        let ui = Ui {
            commands,
            events,
            connection,
            snapshots,
        };
        (run(parts, command_rx, snapshot_tx), ui)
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
            zoom: 1.0,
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
            assert_eq!(log[1].0, "GetCurrentProgramScene");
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
            ui.send(Command::ZoomIn).await;
            assert_eq!(ui.snapshot().warnings, []);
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
